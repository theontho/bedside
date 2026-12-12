//go:build windows

package proto

import (
	"errors"
	"io"
	"net"
	"os"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unsafe"
)

var (
	modKernel32               = syscall.NewLazyDLL("kernel32.dll")
	procCreateNamedPipeW      = modKernel32.NewProc("CreateNamedPipeW")
	procConnectNamedPipe      = modKernel32.NewProc("ConnectNamedPipe")
	procWaitNamedPipeW        = modKernel32.NewProc("WaitNamedPipeW")
	procCreateEventW          = modKernel32.NewProc("CreateEventW")
	procSetEvent              = modKernel32.NewProc("SetEvent")
	procResetEvent            = modKernel32.NewProc("ResetEvent")
	procWaitForMultipleObject = modKernel32.NewProc("WaitForMultipleObjects")
	procCancelIoEx            = modKernel32.NewProc("CancelIoEx")
	procGetOverlappedResult   = modKernel32.NewProc("GetOverlappedResult")
	procReadFile              = modKernel32.NewProc("ReadFile")
	procWriteFile             = modKernel32.NewProc("WriteFile")
	procCreateFileW           = modKernel32.NewProc("CreateFileW")
)

const (
	pipePrefix = `\\.\pipe\`

	pipeAccessDuplex         = 0x00000003
	fileFlagOverlapped       = 0x40000000
	fileFlagFirstPipeInst    = 0x00080000
	pipeTypeByte             = 0x00000000
	pipeReadmodeByte         = 0x00000000
	pipeWait                 = 0x00000000
	pipeRejectRemoteClients  = 0x00000008
	pipeUnlimitedInstances   = 255
	pipeBufSize              = 64 * 1024

	genericRead  = 0x80000000
	genericWrite = 0x40000000
	openExisting = 3

	waitObject0 = 0x00000000
	waitTimeout = 0x00000102
	waitInf     = 0xFFFFFFFF

	errHandleEOF       = syscall.Errno(38)
	errBrokenPipe      = syscall.Errno(109)
	errPipeBusy        = syscall.Errno(231)
	errPipeNotConn     = syscall.Errno(233)
	errPipeConnected   = syscall.Errno(535)
	errOperationAbort  = syscall.Errno(995)
	errIOPending       = syscall.Errno(997)
)

// PipeName converts a local socket path to a Windows named pipe path.
// \\.\pipe\NAME is kept as given; any other path is mapped to
// \\.\pipe\vitals-go-<sanitized>.
func PipeName(addr string) string {
	p := strings.TrimPrefix(addr, "unix:")
	if len(p) >= len(pipePrefix) && strings.EqualFold(p[:len(pipePrefix)], pipePrefix) {
		return p
	}
	var b strings.Builder
	b.WriteString(pipePrefix)
	b.WriteString("vitals-go-")
	n := 0
	for _, r := range p {
		if n >= 200 {
			break
		}
		if r == '\\' || r == '/' || r == ':' {
			b.WriteByte('-')
		} else {
			b.WriteRune(r)
		}
		n++
	}
	return b.String()
}

func createEvent(manualReset bool) (syscall.Handle, error) {
	mr := uintptr(0)
	if manualReset {
		mr = 1
	}
	r1, _, err := procCreateEventW.Call(0, mr, 0, 0)
	if r1 == 0 {
		return 0, err
	}
	return syscall.Handle(r1), nil
}

func setEvent(h syscall.Handle)   { procSetEvent.Call(uintptr(h)) }
func resetEvent(h syscall.Handle) { procResetEvent.Call(uintptr(h)) }

func cancelIoEx(h syscall.Handle, ov *syscall.Overlapped) {
	procCancelIoEx.Call(uintptr(h), uintptr(unsafe.Pointer(ov)))
}

func getOverlappedResult(h syscall.Handle, ov *syscall.Overlapped, wait bool) (uint32, error) {
	var n uint32
	w := uintptr(0)
	if wait {
		w = 1
	}
	r1, _, err := procGetOverlappedResult.Call(uintptr(h), uintptr(unsafe.Pointer(ov)), uintptr(unsafe.Pointer(&n)), w)
	if r1 == 0 {
		return n, err
	}
	return n, nil
}

func waitForTwo(h1, h2 syscall.Handle, timeoutMs uint32) uint32 {
	hs := [2]syscall.Handle{h1, h2}
	r1, _, _ := procWaitForMultipleObject.Call(2, uintptr(unsafe.Pointer(&hs[0])), 0, uintptr(timeoutMs))
	return uint32(r1)
}

type pipeAddr string

func (a pipeAddr) Network() string { return "pipe" }
func (a pipeAddr) String() string  { return string(a) }

// pipeConn implements net.Conn over an overlapped Win32 named pipe handle.
type pipeConn struct {
	h       syscall.Handle
	closeEv syscall.Handle
	rEv     syscall.Handle
	wEv     syscall.Handle
	closed  atomic.Bool
	rDL     atomic.Int64
	wDL     atomic.Int64
	rMu     sync.Mutex
	wMu     sync.Mutex
	addr    pipeAddr
}

func newPipeConn(h syscall.Handle, name string) (*pipeConn, error) {
	closeEv, err := createEvent(true)
	if err != nil {
		syscall.CloseHandle(h)
		return nil, err
	}
	rEv, err := createEvent(true)
	if err != nil {
		syscall.CloseHandle(closeEv)
		syscall.CloseHandle(h)
		return nil, err
	}
	wEv, err := createEvent(true)
	if err != nil {
		syscall.CloseHandle(rEv)
		syscall.CloseHandle(closeEv)
		syscall.CloseHandle(h)
		return nil, err
	}
	return &pipeConn{
		h:       h,
		closeEv: closeEv,
		rEv:     rEv,
		wEv:     wEv,
		addr:    pipeAddr(name),
	}, nil
}

func isPipeEOF(err error) bool {
	return errors.Is(err, errBrokenPipe) || errors.Is(err, errPipeNotConn) || errors.Is(err, errHandleEOF)
}

func deadlineWaitMs(dl int64) (uint32, bool) {
	if dl == 0 {
		return waitInf, false
	}
	rem := dl - time.Now().UnixNano()
	if rem <= 0 {
		return 0, true
	}
	ms := rem / 1_000_000
	if ms < 1 {
		ms = 1
	}
	if ms > 0x7FFFFFFF {
		ms = 0x7FFFFFFF
	}
	return uint32(ms), false
}

func (c *pipeConn) Read(b []byte) (int, error) {
	if len(b) == 0 {
		return 0, nil
	}
	c.rMu.Lock()
	defer c.rMu.Unlock()
	if c.closed.Load() {
		return 0, net.ErrClosed
	}
	waitMs, expired := deadlineWaitMs(c.rDL.Load())
	if expired {
		return 0, os.ErrDeadlineExceeded
	}
	resetEvent(c.rEv)
	var ov syscall.Overlapped
	ov.HEvent = c.rEv
	var done uint32
	r1, _, err := procReadFile.Call(
		uintptr(c.h),
		uintptr(unsafe.Pointer(&b[0])),
		uintptr(len(b)),
		uintptr(unsafe.Pointer(&done)),
		uintptr(unsafe.Pointer(&ov)),
	)
	if r1 != 0 {
		return int(done), nil
	}
	if err != errIOPending {
		if isPipeEOF(err) {
			return 0, io.EOF
		}
		if c.closed.Load() {
			return 0, net.ErrClosed
		}
		return 0, err
	}
	w := waitForTwo(c.rEv, c.closeEv, waitMs)
	if w == waitTimeout {
		cancelIoEx(c.h, &ov)
		n, gerr := getOverlappedResult(c.h, &ov, true)
		if gerr == nil && n > 0 {
			return int(n), nil
		}
		return 0, os.ErrDeadlineExceeded
	}
	if w != waitObject0 {
		cancelIoEx(c.h, &ov)
		_, _ = getOverlappedResult(c.h, &ov, true)
		return 0, net.ErrClosed
	}
	n, gerr := getOverlappedResult(c.h, &ov, true)
	if gerr != nil {
		if isPipeEOF(gerr) {
			return int(n), io.EOF
		}
		if c.closed.Load() || errors.Is(gerr, errOperationAbort) {
			return int(n), net.ErrClosed
		}
		return int(n), gerr
	}
	return int(n), nil
}

func (c *pipeConn) Write(b []byte) (int, error) {
	if len(b) == 0 {
		return 0, nil
	}
	c.wMu.Lock()
	defer c.wMu.Unlock()
	if c.closed.Load() {
		return 0, net.ErrClosed
	}
	waitMs, expired := deadlineWaitMs(c.wDL.Load())
	if expired {
		return 0, os.ErrDeadlineExceeded
	}
	resetEvent(c.wEv)
	var ov syscall.Overlapped
	ov.HEvent = c.wEv
	var done uint32
	r1, _, err := procWriteFile.Call(
		uintptr(c.h),
		uintptr(unsafe.Pointer(&b[0])),
		uintptr(len(b)),
		uintptr(unsafe.Pointer(&done)),
		uintptr(unsafe.Pointer(&ov)),
	)
	if r1 != 0 {
		return int(done), nil
	}
	if err != errIOPending {
		if c.closed.Load() {
			return 0, net.ErrClosed
		}
		return 0, err
	}
	w := waitForTwo(c.wEv, c.closeEv, waitMs)
	if w == waitTimeout {
		cancelIoEx(c.h, &ov)
		n, gerr := getOverlappedResult(c.h, &ov, true)
		if gerr == nil && n > 0 {
			return int(n), nil
		}
		return 0, os.ErrDeadlineExceeded
	}
	if w != waitObject0 {
		cancelIoEx(c.h, &ov)
		_, _ = getOverlappedResult(c.h, &ov, true)
		return 0, net.ErrClosed
	}
	n, gerr := getOverlappedResult(c.h, &ov, true)
	if gerr != nil {
		if c.closed.Load() || errors.Is(gerr, errOperationAbort) {
			return int(n), net.ErrClosed
		}
		return int(n), gerr
	}
	return int(n), nil
}

func (c *pipeConn) Close() error {
	if c.closed.Swap(true) {
		return nil
	}
	setEvent(c.closeEv)
	cancelIoEx(c.h, nil)
	c.rMu.Lock()
	c.wMu.Lock()
	err := syscall.CloseHandle(c.h)
	syscall.CloseHandle(c.rEv)
	syscall.CloseHandle(c.wEv)
	syscall.CloseHandle(c.closeEv)
	c.wMu.Unlock()
	c.rMu.Unlock()
	return err
}

func (c *pipeConn) LocalAddr() net.Addr  { return c.addr }
func (c *pipeConn) RemoteAddr() net.Addr { return c.addr }

func (c *pipeConn) SetDeadline(t time.Time) error {
	_ = c.SetReadDeadline(t)
	_ = c.SetWriteDeadline(t)
	return nil
}

func (c *pipeConn) SetReadDeadline(t time.Time) error {
	if t.IsZero() {
		c.rDL.Store(0)
	} else {
		c.rDL.Store(t.UnixNano())
	}
	return nil
}

func (c *pipeConn) SetWriteDeadline(t time.Time) error {
	if t.IsZero() {
		c.wDL.Store(0)
	} else {
		c.wDL.Store(t.UnixNano())
	}
	return nil
}

// pipeListener implements net.Listener over Win32 named pipes.
type pipeListener struct {
	name     string
	nameUTF  *uint16
	closeEv  syscall.Handle
	acceptEv syscall.Handle
	closed   atomic.Bool
	mu       sync.Mutex
	nextH    syscall.Handle
}

func createPipeInstance(nameUTF *uint16, first bool) (syscall.Handle, error) {
	openMode := uintptr(pipeAccessDuplex | fileFlagOverlapped)
	if first {
		openMode |= fileFlagFirstPipeInst
	}
	pipeMode := uintptr(pipeTypeByte | pipeReadmodeByte | pipeWait | pipeRejectRemoteClients)
	r1, _, err := procCreateNamedPipeW.Call(
		uintptr(unsafe.Pointer(nameUTF)),
		openMode,
		pipeMode,
		pipeUnlimitedInstances,
		pipeBufSize,
		pipeBufSize,
		0,
		0,
	)
	h := syscall.Handle(r1)
	if h == syscall.InvalidHandle {
		return syscall.InvalidHandle, err
	}
	return h, nil
}

// ListenLocal binds a Win32 named pipe for path.
func ListenLocal(path string) (net.Listener, string, error) {
	name := PipeName(path)
	nameUTF, err := syscall.UTF16PtrFromString(name)
	if err != nil {
		return nil, "", err
	}
	h, err := createPipeInstance(nameUTF, true)
	if err != nil {
		return nil, "", err
	}
	closeEv, err := createEvent(true)
	if err != nil {
		syscall.CloseHandle(h)
		return nil, "", err
	}
	acceptEv, err := createEvent(true)
	if err != nil {
		syscall.CloseHandle(closeEv)
		syscall.CloseHandle(h)
		return nil, "", err
	}
	return &pipeListener{
		name:     name,
		nameUTF:  nameUTF,
		closeEv:  closeEv,
		acceptEv: acceptEv,
		nextH:    h,
	}, "", nil
}

func (l *pipeListener) Accept() (net.Conn, error) {
	for {
		l.mu.Lock()
		if l.closed.Load() {
			l.mu.Unlock()
			return nil, net.ErrClosed
		}
		h := l.nextH
		l.nextH = syscall.InvalidHandle
		l.mu.Unlock()

		if h == syscall.InvalidHandle {
			var err error
			h, err = createPipeInstance(l.nameUTF, false)
			if err != nil {
				if l.closed.Load() {
					return nil, net.ErrClosed
				}
				return nil, err
			}
		}

		resetEvent(l.acceptEv)
		var ov syscall.Overlapped
		ov.HEvent = l.acceptEv
		r1, _, err := procConnectNamedPipe.Call(uintptr(h), uintptr(unsafe.Pointer(&ov)))
		connected := r1 != 0 || err == errPipeConnected
		if !connected {
			if err != errIOPending {
				syscall.CloseHandle(h)
				if l.closed.Load() {
					return nil, net.ErrClosed
				}
				continue
			}
			w := waitForTwo(l.acceptEv, l.closeEv, waitInf)
			if w != waitObject0 {
				cancelIoEx(h, &ov)
				_, _ = getOverlappedResult(h, &ov, true)
				syscall.CloseHandle(h)
				return nil, net.ErrClosed
			}
			if _, gerr := getOverlappedResult(h, &ov, true); gerr != nil {
				syscall.CloseHandle(h)
				if l.closed.Load() {
					return nil, net.ErrClosed
				}
				continue
			}
		}

		// Pre-create the next instance immediately so concurrent clients never
		// see ERROR_FILE_NOT_FOUND between accepts.
		if !l.closed.Load() {
			if nh, nerr := createPipeInstance(l.nameUTF, false); nerr == nil {
				l.mu.Lock()
				if !l.closed.Load() && l.nextH == syscall.InvalidHandle {
					l.nextH = nh
				} else {
					syscall.CloseHandle(nh)
				}
				l.mu.Unlock()
			}
		}

		return newPipeConn(h, l.name)
	}
}

func (l *pipeListener) Close() error {
	if l.closed.Swap(true) {
		return nil
	}
	setEvent(l.closeEv)
	l.mu.Lock()
	if l.nextH != syscall.InvalidHandle {
		syscall.CloseHandle(l.nextH)
		l.nextH = syscall.InvalidHandle
	}
	l.mu.Unlock()
	return nil
}

func (l *pipeListener) Addr() net.Addr { return pipeAddr(l.name) }

// DialLocal connects to a Win32 named pipe for path.
func DialLocal(path string, timeout time.Duration) (net.Conn, error) {
	name := PipeName(path)
	nameUTF, err := syscall.UTF16PtrFromString(name)
	if err != nil {
		return nil, err
	}
	deadline := time.Now().Add(timeout)
	for {
		r1, _, err := procCreateFileW.Call(
			uintptr(unsafe.Pointer(nameUTF)),
			genericRead|genericWrite,
			0,
			0,
			openExisting,
			fileFlagOverlapped,
			0,
		)
		h := syscall.Handle(r1)
		if h != syscall.InvalidHandle {
			return newPipeConn(h, name)
		}
		if err != errPipeBusy {
			return nil, err
		}
		rem := time.Until(deadline)
		if rem <= 0 {
			return nil, os.ErrDeadlineExceeded
		}
		ms := uint32(rem / time.Millisecond)
		if ms < 1 {
			ms = 1
		}
		procWaitNamedPipeW.Call(uintptr(unsafe.Pointer(nameUTF)), uintptr(ms))
	}
}
