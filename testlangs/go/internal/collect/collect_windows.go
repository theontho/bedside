//go:build windows

package collect

// Native Windows collector using Win32 and Native APIs via syscall.NewLazyDLL
// (modeled on src/collect/windows.rs; no WMI, no PDH, no admin rights):
// - CPU per logical processor: NtQuerySystemInformation(SystemProcessorPerformanceInformation)
// - Load average & process/agent counts: NtQuerySystemInformation(SystemProcessInformation)
// - Memory & swap: GlobalMemoryStatusEx, K32GetPerformanceInfo, SystemPageFileInformation
// - Disks: IOCTL_DISK_PERFORMANCE on \\.\PhysicalDrive0..15
// - Network: GetIfTable2 / GetIfEntry2 (physical adapters + Tailscale)
// - Filesystems: fixed drives (fs_windows.go)
// - Battery: GetSystemPowerStatus
// - CPU clock: CallNtPowerInformation(ProcessorInformation)

import (
	"fmt"
	"math"
	"net"
	"strings"
	"syscall"
	"unicode/utf16"
	"unsafe"

	"vitals/internal/codec"
	"vitals/internal/series"
	"vitals/internal/sys"
)

var (
	modWinKernel32 = syscall.NewLazyDLL("kernel32.dll")
	modWinNtdll    = syscall.NewLazyDLL("ntdll.dll")
	modWinPowrprof = syscall.NewLazyDLL("powrprof.dll")
	modWinIphlpapi = syscall.NewLazyDLL("iphlpapi.dll")

	procGetTickCount64            = modWinKernel32.NewProc("GetTickCount64")
	procGetActiveProcessorCount   = modWinKernel32.NewProc("GetActiveProcessorCount")
	procGlobalMemoryStatusEx      = modWinKernel32.NewProc("GlobalMemoryStatusEx")
	procK32GetPerformanceInfo     = modWinKernel32.NewProc("K32GetPerformanceInfo")
	procGetSystemPowerStatus      = modWinKernel32.NewProc("GetSystemPowerStatus")
	procCreateFileWWin            = modWinKernel32.NewProc("CreateFileW")
	procDeviceIoControl           = modWinKernel32.NewProc("DeviceIoControl")
	procNtQuerySystemInformation  = modWinNtdll.NewProc("NtQuerySystemInformation")
	procCallNtPowerInformation    = modWinPowrprof.NewProc("CallNtPowerInformation")
	procGetIfTable2               = modWinIphlpapi.NewProc("GetIfTable2")
	procGetIfEntry2               = modWinIphlpapi.NewProc("GetIfEntry2")
	procFreeMibTable              = modWinIphlpapi.NewProc("FreeMibTable")
)

const (
	winMaxCores = 1024
	winMaxDisks = 16
	winMaxNets  = 16
	winRescanNs = 60_000_000_000
	winMediumNs = 5_000_000_000
	winLoadNs   = 5_000_000_000

	sysProcessInfo              = 5
	sysProcessorPerfInfo        = 8
	sysPageFileInfo             = 18
	statusInfoLengthMismatch    = 0xC0000004
	processorPowerInfoLevel     = 11
	ioctlDiskPerformance        = 0x00070020
	fileShareReadWrite          = 0x00000001 | 0x00000002
	openExistingWin             = 3
)

type sysProcessorPerfInfoStruct struct {
	IdleTime       int64
	KernelTime     int64
	UserTime       int64
	DpcTime        int64
	InterruptTime  int64
	InterruptCount uint32
	_pad           uint32
}

type memoryStatusEx struct {
	Length               uint32
	MemoryLoad           uint32
	TotalPhys            uint64
	AvailPhys            uint64
	TotalPageFile        uint64
	AvailPageFile        uint64
	TotalVirtual         uint64
	AvailVirtual         uint64
	AvailExtendedVirtual uint64
}

type performanceInformation struct {
	Cb                uint32
	_pad0             uint32
	CommitTotal       uintptr
	CommitLimit       uintptr
	CommitPeak        uintptr
	PhysicalTotal     uintptr
	PhysicalAvailable uintptr
	SystemCache       uintptr
	KernelTotal       uintptr
	KernelPaged       uintptr
	KernelNonpaged    uintptr
	PageSize          uintptr
	HandleCount       uint32
	ProcessCount      uint32
	ThreadCount       uint32
	_pad1             uint32
}

type processorPowerInformation struct {
	Number           uint32
	MaxMhz           uint32
	CurrentMhz       uint32
	MhzLimit         uint32
	MaxIdleState     uint32
	CurrentIdleState uint32
}

type systemPowerStatus struct {
	ACLineStatus        byte
	BatteryFlag         byte
	BatteryLifePercent  byte
	SystemStatusFlag    byte
	BatteryLifeTime     uint32
	BatteryFullLifeTime uint32
}

type diskPerformance struct {
	BytesRead           int64
	BytesWritten        int64
	ReadTime            int64
	WriteTime           int64
	IdleTime            int64
	ReadCount           uint32
	WriteCount          uint32
	QueueDepth          uint32
	SplitCount          uint32
	QueryTime           int64
	StorageDeviceNumber uint32
	StorageManagerName  [8]uint16
	_pad                uint32
}

type winGUID struct {
	D1 uint32
	D2 uint16
	D3 uint16
	D4 [8]byte
}

// mibIfRow2 matches Windows MIB_IF_ROW2 on amd64/arm64 (1352 bytes).
type mibIfRow2 struct {
	InterfaceLuid               uint64
	InterfaceIndex              uint32
	InterfaceGuid               winGUID
	Alias                       [257]uint16
	Description                 [257]uint16
	PhysicalAddressLength       uint32
	PhysicalAddress             [32]byte
	PermanentPhysicalAddress    [32]byte
	Mtu                         uint32
	Type                        uint32
	TunnelType                  uint32
	MediaType                   uint32
	PhysicalMediumType          uint32
	AccessType                  uint32
	DirectionType               uint32
	InterfaceAndOperStatusFlags byte
	_pad0                       [3]byte
	OperStatus                  uint32
	AdminStatus                 uint32
	MediaConnectState           uint32
	NetworkGuid                 winGUID
	ConnectionType              uint32
	_pad1                       uint32
	TransmitLinkSpeed           uint64
	ReceiveLinkSpeed            uint64
	InOctets                    uint64
	InUcastPkts                 uint64
	InNUcastPkts                uint64
	InDiscards                  uint64
	InErrors                    uint64
	InUnknownProtos             uint64
	InUcastOctets               uint64
	InMulticastOctets           uint64
	InBroadcastOctets           uint64
	OutOctets                   uint64
	OutUcastPkts                uint64
	OutNUcastPkts               uint64
	OutDiscards                 uint64
	OutErrors                   uint64
	OutUcastOctets              uint64
	OutMulticastOctets          uint64
	OutBroadcastOctets          uint64
	OutQLen                     uint64
}

type mibIfTable2 struct {
	NumEntries uint32
	_pad       uint32
	Table      [1]mibIfRow2
}

type unicodeString struct {
	Length        uint16
	MaximumLength uint16
	_pad          uint32
	Buffer        *uint16
}

// sysProcessInfoStruct matches SYSTEM_PROCESS_INFORMATION on 64-bit Windows (256 bytes).
type sysProcessInfoStruct struct {
	NextEntryOffset              uint32
	NumberOfThreads              uint32
	WorkingSetPrivateSize        int64
	HardFaultCount               uint32
	NumberOfThreadsHighWatermark uint32
	CycleTime                    uint64
	CreateTime                   int64
	UserTime                     int64
	KernelTime                   int64
	ImageName                    unicodeString
	BasePriority                 int32
	_pad0                        uint32
	UniqueProcessId              uintptr
	InheritedFromUniqueProcessId uintptr
	HandleCount                  uint32
	SessionId                    uint32
	UniqueProcessKey             uintptr
	PeakVirtualSize              uintptr
	VirtualSize                  uintptr
	PageFaultCount               uint32
	_pad1                        uint32
	PeakWorkingSetSize           uintptr
	WorkingSetSize               uintptr
	QuotaPeakPagedPoolUsage      uintptr
	QuotaPagedPoolUsage          uintptr
	QuotaPeakNonPagedPoolUsage   uintptr
	QuotaNonPagedPoolUsage       uintptr
	PagefileUsage                uintptr
	PeakPagefileUsage            uintptr
	PrivatePageCount             uintptr
	ReadOperationCount           int64
	WriteOperationCount          int64
	OtherOperationCount          int64
	ReadTransferCount            int64
	WriteTransferCount           int64
	OtherTransferCount           int64
}

// sysThreadInfoStruct matches SYSTEM_THREAD_INFORMATION on 64-bit Windows (80 bytes).
type sysThreadInfoStruct struct {
	KernelTime      int64
	UserTime        int64
	CreateTime      int64
	WaitTime        uint32
	_pad0           uint32
	StartAddress    uintptr
	UniqueProcess   uintptr
	UniqueThread    uintptr
	Priority        int32
	BasePriority    int32
	ContextSwitches uint32
	ThreadState     uint32
	WaitReason      uint32
	_pad1           uint32
}

type winProc struct {
	pid      uint32
	ppid     uint32
	name     string
	start    uint64
	cpuNs    uint64
	mem      uint64
	rd       uint64
	wr       uint64
	threads  uint32
	handles  uint32
	state    byte
	runnable uint32
}

// winScanProcs invokes NtQuerySystemInformation(SystemProcessInformation) and
// calls fn for every process (excluding PID 0).
func winScanProcs(buf *[]uint64, fn func(winProc)) bool {
	if len(*buf) == 0 {
		*buf = make([]uint64, 64*1024)
	}
	ok := false
	for range 5 {
		var ret uint32
		st, _, _ := procNtQuerySystemInformation.Call(
			sysProcessInfo,
			uintptr(unsafe.Pointer(&(*buf)[0])),
			uintptr(len(*buf)*8),
			uintptr(unsafe.Pointer(&ret)),
		)
		if uint32(st) == statusInfoLengthMismatch {
			need := max(int(ret), len(*buf)*8) * 5 / 4
			*buf = make([]uint64, (need+7)/8)
			continue
		}
		ok = st == 0
		break
	}
	if !ok {
		return false
	}
	base := unsafe.Pointer(&(*buf)[0])
	total := len(*buf) * 8
	pSz := int(unsafe.Sizeof(sysProcessInfoStruct{}))
	tSz := int(unsafe.Sizeof(sysThreadInfoStruct{}))
	for off := 0; off+pSz <= total; {
		e := (*sysProcessInfoStruct)(unsafe.Add(base, off))
		pid := uint32(e.UniqueProcessId)
		if pid != 0 {
			name := ""
			if e.ImageName.Buffer != nil && e.ImageName.Length > 0 {
				u16 := unsafe.Slice(e.ImageName.Buffer, int(e.ImageName.Length)/2)
				name = string(utf16.Decode(u16))
			}
			state := byte('S')
			var runnable uint32
			n := int(e.NumberOfThreads)
			t0 := off + pSz
			if n > 0 && t0+n*tSz <= total {
				suspended := 0
				for k := 0; k < n; k++ {
					th := (*sysThreadInfoStruct)(unsafe.Add(base, t0+k*tSz))
					switch th.ThreadState {
					case 1, 2, 7:
						state = 'R'
						runnable++
					case 5:
						if th.WaitReason == 5 {
							suspended++
						}
					}
				}
				if state != 'R' && suspended == n {
					state = 'T'
				}
			}
			fn(winProc{
				pid:      pid,
				ppid:     uint32(e.InheritedFromUniqueProcessId),
				name:     name,
				start:    uint64(e.CreateTime),
				cpuNs:    (uint64(e.UserTime) + uint64(e.KernelTime)) * 100,
				mem:      uint64(max(e.WorkingSetPrivateSize, 0)),
				rd:       uint64(max(e.ReadTransferCount, 0)),
				wr:       uint64(max(e.WriteTransferCount, 0)),
				threads:  e.NumberOfThreads,
				handles:  e.HandleCount,
				state:    state,
				runnable: runnable,
			})
		}
		if e.NextEntryOffset == 0 {
			break
		}
		off += int(e.NextEntryOffset)
	}
	return true
}

type winDisk struct {
	name    string
	h       syscall.Handle
	r, w, u uint32
	prev    [4]uint64
	hasPrev bool
}

type winNet struct {
	luid         uint64
	index        uint32
	name         string
	kind         string
	rx, tx       uint32
	rxt, txt     uint32
	prev         [2]uint64
	hasPrev      bool
	seen         bool
}

var winProfNames = []string{"cpu", "procs", "mem", "disk+net", "other"}

// Win is the native Windows collector.
type Win struct {
	reg    *series.Registry
	shared Shared

	idCPU, idUsr, idSys             uint32
	idLoad1, idLoad5, idLoad15      uint32
	idRun, idProcs                  uint32
	idMTotal, idMAvail, idMUsed     uint32
	idMCache, idMFree, idMWired     uint32
	idMApp, idSwUsed, idSwTotal     uint32
	idAg                            [3]uint32
	idCMax, idCBusy, idMhz          uint32
	hasBatt                         bool
	idBatt, idAC, idBattMin         uint32

	coreIDs []uint32
	prev    []sysProcessorPerfInfoStruct
	cur     []sysProcessorPerfInfoStruct
	ncores  int
	busy    []float64

	prevNs     uint64
	lastScan   uint64
	lastMedium uint64
	lastLoad   uint64
	mhzLast    float64
	hasMhz     bool

	disks   []winDisk
	nets    []winNet
	fs      Fs
	cpuName string
	boot    int64
	load    [3]float64
	hasLoad bool

	procBuf []uint64
	pfBuf   []uint64
	profNs  [5]uint64
}

func winNetName(alias string) string {
	var b strings.Builder
	for _, r := range alias {
		switch {
		case r >= 'A' && r <= 'Z':
			b.WriteByte(byte(r + 'a' - 'A'))
		case (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') || r == '_' || r == '-':
			b.WriteByte(byte(r))
		default:
			if b.Len() > 0 && b.String()[b.Len()-1] != '-' {
				b.WriteByte('-')
			}
		}
	}
	t := strings.Trim(b.String(), "-")
	if t == "" {
		return "if"
	}
	if len(t) > 32 {
		t = t[:32]
	}
	return t
}

func winCleanCPUName(raw string) string {
	s := strings.TrimSpace(raw)
	for _, drop := range []string{"(R)", "(TM)", "(tm)", "CPU", "Processor"} {
		s = strings.ReplaceAll(s, drop, "")
	}
	if i := strings.Index(s, " @ "); i >= 0 {
		s = s[:i]
	}
	return strings.Join(strings.Fields(s), " ")
}

func winReadRegCPUName() string {
	sub, err := syscall.UTF16PtrFromString(`HARDWARE\DESCRIPTION\System\CentralProcessor\0`)
	if err != nil {
		return "CPU"
	}
	var h syscall.Handle
	if syscall.RegOpenKeyEx(syscall.HKEY_LOCAL_MACHINE, sub, 0, syscall.KEY_READ, &h) != nil {
		return "CPU"
	}
	defer syscall.RegCloseKey(h)
	val, err := syscall.UTF16PtrFromString("ProcessorNameString")
	if err != nil {
		return "CPU"
	}
	var typ uint32
	var buf [256]uint16
	n := uint32(len(buf) * 2)
	if syscall.RegQueryValueEx(h, val, nil, &typ, (*byte)(unsafe.Pointer(&buf[0])), &n) != nil {
		return "CPU"
	}
	s := winCleanCPUName(syscall.UTF16ToString(buf[:n/2]))
	if s == "" {
		return "CPU"
	}
	return s
}

func winAgentKind(name string) int {
	n := strings.ToLower(strings.TrimSuffix(name, ".exe"))
	switch n {
	case "claude":
		return 0
	case "codex":
		return 1
	case "node", "nodejs", "bun", "deno":
		return 2
	}
	return -1
}

func winDamp(load *[3]float64, n, dt float64) {
	periods := [3]float64{60, 300, 900}
	for i, p := range periods {
		e := math.Exp(-dt / p)
		load[i] = load[i]*e + n*(1-e)
	}
}

func winTickCount64() uint64 {
	r1, _, _ := procGetTickCount64.Call()
	return uint64(r1)
}

func New(reg *series.Registry) (Collector, error) {
	w := &Win{
		reg:     reg,
		cpuName: winReadRegCPUName(),
		boot:    sys.Now() - int64(winTickCount64()/1000),
	}
	w.idCPU = reg.Add("cpu", 10)
	w.idUsr = reg.Add("cpu.usr", 1)
	w.idSys = reg.Add("cpu.sys", 1)
	w.idLoad1 = reg.Add("load1", 100)
	w.idLoad5 = reg.Add("load5", 100)
	w.idLoad15 = reg.Add("load15", 100)
	w.idRun = reg.Add("procs.run", 1)
	w.idMTotal = reg.Add("mem.total", 1)
	w.idMAvail = reg.Add("mem.avail", 1)
	w.idMUsed = reg.Add("mem.used", 1)
	w.idMCache = reg.Add("mem.cache", 1)
	w.idMFree = reg.Add("mem.free", 1)
	w.idMWired = reg.Add("mem.wired", 1)
	w.idMApp = reg.Add("mem.app", 1)
	w.idSwUsed = reg.Add("swap.used", 1)
	w.idSwTotal = reg.Add("swap.total", 1)
	w.idProcs = reg.Add("procs", 1)
	w.idAg = [3]uint32{reg.Add("ag.claude", 1), reg.Add("ag.codex", 1), reg.Add("ag.node", 1)}
	w.idCMax = reg.Add("cpu.max", 10)
	w.idCBusy = reg.Add("cpu.nbusy", 1)
	w.idMhz = reg.Add("cpu.mhz", 1)

	var ps systemPowerStatus
	if r1, _, _ := procGetSystemPowerStatus.Call(uintptr(unsafe.Pointer(&ps))); r1 != 0 && ps.BatteryFlag != 128 && ps.BatteryFlag != 255 {
		w.hasBatt = true
		w.idBatt = reg.Add("batt", 1)
		w.idAC = reg.Add("ac", 1)
		w.idBattMin = reg.Add("batt.min", 1)
	}
	w.scanDisks()
	w.lastScan = sys.MonoNs()
	return w, nil
}

func (w *Win) Close() {
	for i := range w.disks {
		if w.disks[i].h != 0 && w.disks[i].h != syscall.InvalidHandle {
			syscall.CloseHandle(w.disks[i].h)
			w.disks[i].h = 0
		}
	}
	w.disks = nil
}

func (w *Win) Shared() *Shared              { return &w.shared }
func (w *Win) Profile() ([]string, []uint64) { return winProfNames, w.profNs[:] }

func (w *Win) mark(slot int, t *uint64) {
	now := sys.MonoNs()
	if now > *t {
		w.profNs[slot] += now - *t
	}
	*t = now
}

func winDiskPerf(h syscall.Handle) (diskPerformance, bool) {
	var p diskPerformance
	var ret uint32
	r1, _, _ := procDeviceIoControl.Call(
		uintptr(h),
		ioctlDiskPerformance,
		0, 0,
		uintptr(unsafe.Pointer(&p)),
		unsafe.Sizeof(p),
		uintptr(unsafe.Pointer(&ret)),
		0,
	)
	return p, r1 != 0
}

func (w *Win) scanDisks() {
	for n := 0; n < winMaxDisks; n++ {
		name := fmt.Sprintf("disk%d", n)
		exists := false
		for i := range w.disks {
			if w.disks[i].name == name {
				exists = true
				break
			}
		}
		if exists {
			continue
		}
		pathUTF, err := syscall.UTF16PtrFromString(fmt.Sprintf(`\\.\PhysicalDrive%d`, n))
		if err != nil {
			continue
		}
		r1, _, _ := procCreateFileWWin.Call(
			uintptr(unsafe.Pointer(pathUTF)),
			0,
			fileShareReadWrite,
			0,
			openExistingWin,
			0,
			0,
		)
		h := syscall.Handle(r1)
		if h == syscall.InvalidHandle {
			continue
		}
		if _, ok := winDiskPerf(h); !ok {
			syscall.CloseHandle(h)
			continue
		}
		w.disks = append(w.disks, winDisk{
			name: name,
			h:    h,
			r:    w.reg.Add("d."+name+".r", 1),
			w:    w.reg.Add("d."+name+".w", 1),
			u:    w.reg.Add("d."+name+".u", 1),
		})
	}
}

func (w *Win) Sample(s *series.Sample) error {
	nowNs := sys.MonoNs()
	pt := nowNs
	rescan := nowNs-w.lastScan >= winRescanNs
	if rescan {
		w.scanDisks()
		w.lastScan = nowNs
	}
	dt := 0.0
	if w.prevNs != 0 && nowNs > w.prevNs {
		dt = float64(nowNs-w.prevNs) / 1e9
	}
	w.shared.DtS = dt

	w.sampleCPU(s)
	w.mark(0, &pt)

	if w.lastLoad == 0 || nowNs-w.lastLoad >= winLoadNs {
		ldt := 0.0
		if w.lastLoad != 0 && nowNs > w.lastLoad {
			ldt = float64(nowNs-w.lastLoad) / 1e9
		}
		w.lastLoad = nowNs
		w.sampleProcs(s, ldt)
	}
	if w.hasLoad {
		s.SetF(w.idLoad1, 100, w.load[0])
		s.SetF(w.idLoad5, 100, w.load[1])
		s.SetF(w.idLoad15, 100, w.load[2])
	}
	w.mark(1, &pt)

	w.sampleMem(s)
	w.mark(2, &pt)

	w.sampleDisks(s, dt)
	w.sampleNets(s, dt, rescan || w.prevNs == 0)
	w.mark(3, &pt)

	if w.lastMedium == 0 || nowNs-w.lastMedium >= winMediumNs {
		w.lastMedium = nowNs
		if v, ok := winCPUMhz(max(w.ncores, 1)); ok {
			w.mhzLast, w.hasMhz = v, true
		}
	}
	if w.hasMhz {
		s.SetF(w.idMhz, 1, w.mhzLast)
	}
	w.sampleBattery(s)
	w.fs.Sample(w.reg, s, nowNs)
	w.mark(4, &pt)
	w.prevNs = nowNs
	return nil
}

func (w *Win) sampleCPU(s *series.Sample) {
	w.shared.BusyUs = 0
	r1, _, _ := procGetActiveProcessorCount.Call(0xFFFF)
	n := max(1, min(int(r1), winMaxCores))
	if len(w.cur) < n {
		w.cur = make([]sysProcessorPerfInfoStruct, n)
	}
	sz := unsafe.Sizeof(sysProcessorPerfInfoStruct{})
	var ret uint32
	st, _, _ := procNtQuerySystemInformation.Call(
		sysProcessorPerfInfo,
		uintptr(unsafe.Pointer(&w.cur[0])),
		uintptr(n)*sz,
		uintptr(unsafe.Pointer(&ret)),
	)
	if st != 0 {
		return
	}
	n = min(int(uintptr(ret)/sz), n)
	for len(w.coreIDs) < n {
		w.coreIDs = append(w.coreIDs, w.reg.Addf(1, "c.%d", len(w.coreIDs)))
	}
	if len(w.prev) == n {
		var tot, idle, user uint64
		w.busy = w.busy[:0]
		for i := 0; i < n; i++ {
			c, p := w.cur[i], w.prev[i]
			di := uint64(max(c.IdleTime-p.IdleTime, 0))
			dk := uint64(max(c.KernelTime-p.KernelTime, 0))
			du := uint64(max(c.UserTime-p.UserTime, 0))
			t := dk + du // KernelTime includes IdleTime
			tot += t
			idle += min(di, t)
			user += du
			if t > 0 {
				b := 100.0 * float64(t-min(di, t)) / float64(t)
				s.SetF(w.coreIDs[i], 1, b)
				w.busy = append(w.busy, b)
			}
		}
		if tot > 0 {
			b := float64(tot - idle)
			s.SetF(w.idCPU, 10, 100.0*b/float64(tot))
			s.SetF(w.idUsr, 1, 100.0*float64(user)/float64(tot))
			s.SetF(w.idSys, 1, 100.0*max(b-float64(user), 0)/float64(tot))
			w.shared.BusyUs = b / 10.0
		}
		if len(w.busy) > 0 {
			mx := 0.0
			var nb int64
			for _, b := range w.busy {
				if b > mx {
					mx = b
				}
				if b >= 50.0 {
					nb++
				}
			}
			s.SetF(w.idCMax, 10, mx)
			s.Set(w.idCBusy, nb)
		}
	}
	w.ncores = n
	w.prev = append(w.prev[:0], w.cur[:n]...)
}

func (w *Win) sampleProcs(s *series.Sample, dt float64) {
	var n int64
	var run uint32
	var ag [3]int64
	ok := winScanProcs(&w.procBuf, func(p winProc) {
		n++
		run += p.runnable
		if k := winAgentKind(p.name); k >= 0 {
			ag[k]++
		}
	})
	if len(w.procBuf) > 4<<20 {
		w.procBuf = nil
	}
	if !ok {
		return
	}
	s.Set(w.idProcs, n)
	s.Set(w.idRun, int64(run))
	for i := range w.idAg {
		s.Set(w.idAg[i], ag[i])
	}
	r := float64(run)
	if !w.hasLoad {
		w.load = [3]float64{r, r, r}
		w.hasLoad = true
	} else if dt > 0 {
		winDamp(&w.load, r, dt)
	}
}

func (w *Win) sampleMem(s *series.Sample) {
	var m memoryStatusEx
	m.Length = uint32(unsafe.Sizeof(m))
	var pi performanceInformation
	pi.Cb = uint32(unsafe.Sizeof(pi))
	okM, _, _ := procGlobalMemoryStatusEx.Call(uintptr(unsafe.Pointer(&m)))
	okPI, _, _ := procK32GetPerformanceInfo.Call(uintptr(unsafe.Pointer(&pi)), uintptr(pi.Cb))
	mib := func(b uint64) int64 { return int64((b + (1 << 19)) >> 20) }
	if okM != 0 {
		used := satSubU(m.TotalPhys, m.AvailPhys)
		s.Set(w.idMTotal, mib(m.TotalPhys))
		s.Set(w.idMAvail, mib(m.AvailPhys))
		s.Set(w.idMUsed, mib(used))
		if okPI != 0 {
			page := uint64(pi.PageSize)
			wired := uint64(pi.KernelNonpaged) * page
			cache := uint64(pi.SystemCache) * page
			s.Set(w.idMWired, mib(wired))
			s.Set(w.idMCache, mib(cache))
			s.Set(w.idMFree, mib(satSubU(m.AvailPhys, cache)))
			s.Set(w.idMApp, mib(satSubU(used, wired)))
		}
	}
	if total, used, ok := w.pagefiles(); ok {
		s.Set(w.idSwTotal, mib(total))
		s.Set(w.idSwUsed, mib(used))
	}
}

func (w *Win) pagefiles() (uint64, uint64, bool) {
	if len(w.pfBuf) == 0 {
		w.pfBuf = make([]uint64, 512)
	}
	var ret uint32
	st, _, _ := procNtQuerySystemInformation.Call(
		sysPageFileInfo,
		uintptr(unsafe.Pointer(&w.pfBuf[0])),
		uintptr(len(w.pfBuf)*8),
		uintptr(unsafe.Pointer(&ret)),
	)
	if st != 0 {
		return 0, 0, false
	}
	const page = 4096
	base := unsafe.Pointer(&w.pfBuf[0])
	var total, used uint64
	for off := 0; off+16 <= int(ret); {
		f := unsafe.Slice((*uint32)(unsafe.Add(base, off)), 4)
		total += uint64(f[1]) * page
		used += uint64(f[2]) * page
		if f[0] == 0 {
			break
		}
		off += int(f[0])
	}
	return total, used, true
}

func (w *Win) sampleDisks(s *series.Sample, dt float64) {
	for i := range w.disks {
		d := &w.disks[i]
		p, ok := winDiskPerf(d.h)
		if !ok {
			continue
		}
		cur := [4]uint64{uint64(p.BytesRead), uint64(p.BytesWritten), uint64(p.IdleTime), uint64(p.QueryTime)}
		if d.hasPrev && dt > 0 {
			s.SetF(d.r, 1, Sig(float64(satSubU(cur[0], d.prev[0]))/1024/dt, 2))
			s.SetF(d.w, 1, Sig(float64(satSubU(cur[1], d.prev[1]))/1024/dt, 2))
			q := satSubU(cur[3], d.prev[3])
			if q > 0 {
				idle := min(satSubU(cur[2], d.prev[2]), q)
				s.SetF(d.u, 1, 100.0*float64(q-idle)/float64(q))
			}
		}
		d.prev, d.hasPrev = cur, true
	}
}

func (w *Win) scanNets() {
	var t *mibIfTable2
	r1, _, _ := procGetIfTable2.Call(uintptr(unsafe.Pointer(&t)))
	if r1 != 0 || t == nil {
		return
	}
	defer procFreeMibTable.Call(uintptr(unsafe.Pointer(t)))
	rows := unsafe.Slice(&t.Table[0], int(t.NumEntries))
	for i := range rows {
		if len(w.nets) == winMaxNets {
			break
		}
		r := &rows[i]
		dup := false
		for j := range w.nets {
			if w.nets[j].luid == r.InterfaceLuid {
				dup = true
				break
			}
		}
		if dup {
			continue
		}
		alias := syscall.UTF16ToString(r.Alias[:])
		hw := r.InterfaceAndOperStatusFlags&1 != 0
		filter := r.InterfaceAndOperStatusFlags&2 != 0
		kind := ""
		switch {
		case strings.HasPrefix(strings.ToLower(alias), "tailscale"):
			kind = "tailscale"
		case !hw || filter:
			continue
		case r.Type == 71:
			kind = "wifi"
		case r.Type == 6:
			kind = "ether"
		default:
			continue
		}
		name := winNetName(alias)
		for j := range w.nets {
			if w.nets[j].name == name {
				name = fmt.Sprintf("%s-%d", name, r.InterfaceIndex)
				break
			}
		}
		w.nets = append(w.nets, winNet{
			luid:  r.InterfaceLuid,
			index: r.InterfaceIndex,
			name:  name,
			kind:  kind,
			rx:    w.reg.Add("n."+name+".rx", 1),
			tx:    w.reg.Add("n."+name+".tx", 1),
			rxt:   w.reg.Add("n."+name+".rxtot", 1),
			txt:   w.reg.Add("n."+name+".txtot", 1),
		})
	}
}

func (w *Win) sampleNets(s *series.Sample, dt float64, rescan bool) {
	if rescan {
		w.scanNets()
	}
	for i := range w.nets {
		n := &w.nets[i]
		var row mibIfRow2
		row.InterfaceLuid = n.luid
		r1, _, _ := procGetIfEntry2.Call(uintptr(unsafe.Pointer(&row)))
		n.seen = r1 == 0
		if !n.seen {
			n.hasPrev = false
			continue
		}
		if n.hasPrev && dt > 0 && row.InOctets >= n.prev[0] && row.OutOctets >= n.prev[1] {
			s.SetF(n.rx, 1, Sig(float64(row.InOctets-n.prev[0])/1024/dt, 2))
			s.SetF(n.tx, 1, Sig(float64(row.OutOctets-n.prev[1])/1024/dt, 2))
		}
		n.prev, n.hasPrev = [2]uint64{row.InOctets, row.OutOctets}, true
		s.Set(n.rxt, int64(row.InOctets>>20))
		s.Set(n.txt, int64(row.OutOctets>>20))
	}
}

func (w *Win) sampleBattery(s *series.Sample) {
	if !w.hasBatt {
		return
	}
	var ps systemPowerStatus
	if r1, _, _ := procGetSystemPowerStatus.Call(uintptr(unsafe.Pointer(&ps))); r1 == 0 {
		return
	}
	if ps.BatteryLifePercent <= 100 {
		s.Set(w.idBatt, int64(ps.BatteryLifePercent))
	}
	if ps.ACLineStatus <= 1 {
		s.Set(w.idAC, int64(ps.ACLineStatus))
	}
	if ps.BatteryLifeTime != 0xFFFFFFFF && ps.ACLineStatus == 0 {
		s.Set(w.idBattMin, int64(ps.BatteryLifeTime/60))
	}
}

func winCPUMhz(n int) (float64, bool) {
	v := make([]processorPowerInformation, n)
	sz := uintptr(n) * unsafe.Sizeof(processorPowerInformation{})
	st, _, _ := procCallNtPowerInformation.Call(
		processorPowerInfoLevel,
		0, 0,
		uintptr(unsafe.Pointer(&v[0])),
		sz,
	)
	if st != 0 {
		return 0, false
	}
	sum, k := 0.0, 0
	for _, p := range v {
		if p.CurrentMhz > 0 {
			sum += float64(p.CurrentMhz)
			k++
		}
	}
	if k == 0 {
		return 0, false
	}
	return sum / float64(k), true
}

func (w *Win) SensorList(out *codec.Buf, s *series.Sample) {}

func (w *Win) Info(b *codec.Buf) {
	b.String("os=windows\n")
	w.fs.Info(b)
	b.String(fmt.Sprintf("cpu=%s\ncores=%d\nboot=%d\n", w.cpuName, w.ncores, w.boot))
	for i := range w.nets {
		n := &w.nets[i]
		if !n.seen {
			continue
		}
		b.String("if." + n.name + "=" + n.kind + "\n")
		if ifc, err := net.InterfaceByIndex(int(n.index)); err == nil {
			if addrs, err := ifc.Addrs(); err == nil {
				for _, a := range addrs {
					if ipn, ok := a.(*net.IPNet); ok {
						if v4 := ipn.IP.To4(); v4 != nil {
							b.String("addr." + n.name + "=" + v4.String() + "\n")
							break
						}
					}
				}
			}
		}
	}
}
