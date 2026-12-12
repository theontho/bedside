//go:build windows

package collect

import (
	"fmt"
	"syscall"
	"unsafe"
)

var (
	modKernel32FS               = syscall.NewLazyDLL("kernel32.dll")
	procGetLogicalDriveStringsW = modKernel32FS.NewProc("GetLogicalDriveStringsW")
	procGetDriveTypeW           = modKernel32FS.NewProc("GetDriveTypeW")
	procGetDiskFreeSpaceExW     = modKernel32FS.NewProc("GetDiskFreeSpaceExW")
	procGetVolumeInformationW   = modKernel32FS.NewProc("GetVolumeInformationW")
)

const driveFixed = 3

// fsList returns fixed Windows drives with a drive letter; the volume serial
// number is the key.
func fsList() []fsMnt {
	var buf [512]uint16
	r1, _, _ := procGetLogicalDriveStringsW.Call(uintptr(len(buf)), uintptr(unsafe.Pointer(&buf[0])))
	n := int(r1)
	if n == 0 || n > len(buf) {
		return nil
	}
	var out []fsMnt
	for i := 0; i < n && len(out) < fsMax; {
		j := i
		for j < n && buf[j] != 0 {
			j++
		}
		if j == i {
			break
		}
		rootPtr := &buf[i]
		mount := syscall.UTF16ToString(buf[i:j])
		i = j + 1

		dt, _, _ := procGetDriveTypeW.Call(uintptr(unsafe.Pointer(rootPtr)))
		if dt != driveFixed {
			continue
		}
		var avail, total, free uint64
		ok, _, _ := procGetDiskFreeSpaceExW.Call(
			uintptr(unsafe.Pointer(rootPtr)),
			uintptr(unsafe.Pointer(&avail)),
			uintptr(unsafe.Pointer(&total)),
			uintptr(unsafe.Pointer(&free)),
		)
		if ok == 0 {
			continue
		}
		var serial uint32
		procGetVolumeInformationW.Call(
			uintptr(unsafe.Pointer(rootPtr)),
			0, 0,
			uintptr(unsafe.Pointer(&serial)),
			0, 0, 0, 0,
		)
		key := mount
		if serial != 0 {
			key = fmt.Sprintf("%08x", serial)
		}
		out = append(out, fsMnt{
			key:   key,
			mount: mount,
			size:  total,
			avail: avail,
			used:  satSubU(total, free),
		})
	}
	return out
}

func fsDevs(key string, isZfs bool) string { return "" }
