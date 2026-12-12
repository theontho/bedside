//go:build windows

package sys

import (
	"errors"
	"io"
	"os"
	"slices"
	"syscall"
	"unsafe"
)

var (
	modKernel32    = syscall.NewLazyDLL("kernel32.dll")
	procLockFileEx = modKernel32.NewProc("LockFileEx")
)

const (
	lockfileFailImmediately = 0x00000001
	lockfileExclusiveLock   = 0x00000002
)

// OpenRead opens path read-only.
func OpenRead(path string) (*os.File, error) {
	return os.Open(path)
}

// ReadOnce opens path, makes one read into buf and closes it.
func ReadOnce(path string, buf []byte) ([]byte, bool) {
	f, err := os.Open(path)
	if err != nil {
		return nil, false
	}
	defer f.Close()
	k, err := f.Read(buf)
	if err != nil && !errors.Is(err, io.EOF) {
		return nil, false
	}
	return buf[:k], true
}

// ReadInto reads path from the start into buf until buf is full or EOF.
func ReadInto(path string, buf []byte) ([]byte, bool) {
	f, err := os.Open(path)
	if err != nil {
		return nil, false
	}
	defer f.Close()
	n := 0
	for n < len(buf) {
		k, err := f.Read(buf[n:])
		n += k
		if err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, false
		}
		if k == 0 {
			break
		}
	}
	return buf[:n], true
}

// ReadFileMax reads a whole file, failing when it exceeds max bytes.
func ReadFileMax(path string, max int64) ([]byte, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	buf := make([]byte, 0, 65536)
	for {
		if cap(buf)-len(buf) < 65536 {
			buf = slices.Grow(buf, 65536)
		}
		n, err := f.Read(buf[len(buf):cap(buf)])
		if n > 0 {
			buf = buf[:len(buf)+n]
			if int64(len(buf)) > max {
				return nil, ErrTooBig
			}
		}
		if err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, err
		}
		if n == 0 {
			break
		}
	}
	return buf, nil
}

// Exists reports whether path exists.
func Exists(path string) bool {
	_, err := os.Stat(path)
	return err == nil
}

// LockFile takes a non-blocking exclusive lock on f using Win32 LockFileEx.
func LockFile(f *os.File) error {
	var ol syscall.Overlapped
	r1, _, err := procLockFileEx.Call(
		f.Fd(),
		uintptr(lockfileExclusiveLock|lockfileFailImmediately),
		0,
		1,
		0,
		uintptr(unsafe.Pointer(&ol)),
	)
	if r1 == 0 {
		return err
	}
	return nil
}
