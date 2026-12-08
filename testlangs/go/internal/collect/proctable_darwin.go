//go:build darwin

package collect

/*
#include <stdlib.h>
#include "macos_darwin.h"
*/
import "C"

import "unsafe"

// KinfoAll reads the process table (sysctl KERN_PROC_ALL, an array of struct
// kinfo_proc) into buf, growing it as needed; it returns the bytes read.
func KinfoAll(buf *[]byte) ([]byte, bool) {
	const kp = 648
	for tries := 0; tries < 4; tries++ {
		if len(*buf) < 64*kp {
			var need C.size_t
			if C.vg_kinfo_all(nil, &need) != 0 {
				return nil, false
			}
			*buf = make([]byte, int(need)+int(need)/4+16*kp)
		}
		n := C.size_t(len(*buf))
		if C.vg_kinfo_all(unsafe.Pointer(&(*buf)[0]), &n) != 0 {
			// ENOMEM: the table grew past the buffer
			var need C.size_t
			if C.vg_kinfo_all(nil, &need) != 0 {
				return nil, false
			}
			*buf = make([]byte, max(int(need)+int(need)/4, len(*buf)*2))
			continue
		}
		return (*buf)[:int(n)], true
	}
	return nil, false
}

// Rusage reads proc_pid_rusage of the given flavor: the 80 u64 fields after
// the 16-byte uuid.
func Rusage(pid int32, flavor int, f *[80]uint64) bool {
	var cf [80]C.uint64_t
	if C.vg_rusage(C.int(pid), C.int(flavor), &cf[0]) != 0 {
		return false
	}
	for i := range cf {
		f[i] = uint64(cf[i])
	}
	return true
}

// Timebase is mach_timebase_info (mach units to ns), 1/1 if unknown.
func Timebase() (num, den uint64) {
	var n, d C.uint32_t
	if C.vg_timebase(&n, &d) != 0 {
		return 1, 1
	}
	return uint64(n), uint64(d)
}
