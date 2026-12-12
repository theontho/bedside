//go:build windows

package collect

import (
	"syscall"
	"unicode/utf16"
	"unsafe"

	"vitals/internal/procs"
)

var (
	modProcKernel32 = syscall.NewLazyDLL("kernel32.dll")
	modProcAdvapi32 = syscall.NewLazyDLL("advapi32.dll")
	modProcNtdll    = syscall.NewLazyDLL("ntdll.dll")

	procOpenProcess               = modProcKernel32.NewProc("OpenProcess")
	procOpenProcessToken          = modProcAdvapi32.NewProc("OpenProcessToken")
	procGetTokenInformation       = modProcAdvapi32.NewProc("GetTokenInformation")
	procGetLengthSid              = modProcAdvapi32.NewProc("GetLengthSid")
	procLookupAccountSidW         = modProcAdvapi32.NewProc("LookupAccountSidW")
	procNtQueryInformationProcess = modProcNtdll.NewProc("NtQueryInformationProcess")
)

const (
	processQueryLimitedInfo     = 0x1000
	tokenQuery                  = 0x0008
	tokenUserClass              = 1
	processCommandLineInfoClass = 60
)

type procOS struct {
	buf      []uint64
	sidNames map[string]string
}

func (s *ProcScanner) initOS() {
	s.os.sidNames = map[string]string{}
}

func (s *ProcScanner) netOK() bool                   { return false }
func (s *ProcScanner) closeFds(m map[int32]procPrev) {}
func (s *ProcScanner) OpenFds() int                  { return 0 }
func (s *ProcScanner) afterScan(nowNs uint64)        {}
func (s *ProcScanner) WantNet(nowNs uint64)          {}

func (s *ProcScanner) scanOS(dt, _ float64, _ bool) {
	winScanProcs(&s.os.buf, func(wp winProc) {
		pid := int32(wp.pid)
		p := procs.Proc{
			Pid: pid,
			Mem: procs.Some(float64(wp.mem)),
		}
		p.SetName(wp.name)
		np := procPrev{
			start:  wp.start,
			cpu:    wp.cpuNs,
			rd:     wp.rd,
			wr:     wp.wr,
			hasIo:  true,
			statFd: -1,
			ioFd:   -1,
		}
		if old, ok := s.prev[pid]; ok && old.start == np.start && dt > 0 {
			p.CPU = procs.Some(procs.F32(float64(satSubU(wp.cpuNs, old.cpu)) / 1e9 / dt * 100))
			p.Rd = procs.Some(float64(satSubU(wp.rd, old.rd)) / dt)
			p.Wr = procs.Some(float64(satSubU(wp.wr, old.wr)) / dt)
		}
		s.next[pid] = np
		s.list = append(s.list, p)
	})
}

func (s *ProcScanner) details(p *procs.Proc, wantArgs bool) (string, string) {
	r1, _, _ := procOpenProcess.Call(processQueryLimitedInfo, 0, uintptr(uint32(p.Pid)))
	if r1 == 0 {
		return "", ""
	}
	h := syscall.Handle(r1)
	defer syscall.CloseHandle(h)

	user := s.winUserOf(h)
	args := ""
	if wantArgs {
		args = winCmdLineOf(h)
	}
	return user, args
}

func (s *ProcScanner) winUserOf(procH syscall.Handle) string {
	var tok syscall.Handle
	r1, _, _ := procOpenProcessToken.Call(uintptr(procH), tokenQuery, uintptr(unsafe.Pointer(&tok)))
	if r1 == 0 {
		return ""
	}
	defer syscall.CloseHandle(tok)

	var buf [64]uint64
	var ret uint32
	r1, _, _ = procGetTokenInformation.Call(
		uintptr(tok),
		tokenUserClass,
		uintptr(unsafe.Pointer(&buf[0])),
		uintptr(len(buf)*8),
		uintptr(unsafe.Pointer(&ret)),
	)
	if r1 == 0 {
		return ""
	}
	// TOKEN_USER starts with SID_AND_ATTRIBUTES { PSID Sid; DWORD Attributes; }
	sidPtr := *(*uintptr)(unsafe.Pointer(&buf[0]))
	if sidPtr == 0 {
		return ""
	}
	slen, _, _ := procGetLengthSid.Call(sidPtr)
	if slen == 0 || slen > 512 {
		return ""
	}
	key := string(unsafe.Slice((*byte)(unsafe.Pointer(sidPtr)), int(slen)))
	if name, ok := s.os.sidNames[key]; ok {
		return name
	}
	var nameBuf [128]uint16
	var domBuf [128]uint16
	nn, dn := uint32(len(nameBuf)), uint32(len(domBuf))
	var use uint32
	r1, _, _ = procLookupAccountSidW.Call(
		0,
		sidPtr,
		uintptr(unsafe.Pointer(&nameBuf[0])),
		uintptr(unsafe.Pointer(&nn)),
		uintptr(unsafe.Pointer(&domBuf[0])),
		uintptr(unsafe.Pointer(&dn)),
		uintptr(unsafe.Pointer(&use)),
	)
	if r1 == 0 {
		return ""
	}
	name := utf8PrefixZ(syscall.UTF16ToString(nameBuf[:nn]), 23)
	if len(s.os.sidNames) >= 64 {
		clear(s.os.sidNames)
	}
	s.os.sidNames[key] = name
	return name
}

func winCmdLineOf(procH syscall.Handle) string {
	var buf [1024]uint64
	var ret uint32
	st, _, _ := procNtQueryInformationProcess.Call(
		uintptr(procH),
		processCommandLineInfoClass,
		uintptr(unsafe.Pointer(&buf[0])),
		uintptr(len(buf)*8),
		uintptr(unsafe.Pointer(&ret)),
	)
	if st != 0 {
		return ""
	}
	us := (*unicodeString)(unsafe.Pointer(&buf[0]))
	if us.Buffer == nil || us.Length == 0 {
		return ""
	}
	u16 := unsafe.Slice(us.Buffer, int(us.Length)/2)
	s := string(utf16.Decode(u16))
	if len(s) > 512 {
		s = s[:512]
	}
	return s
}
