#+build windows
// Native Windows fixed-drive filesystem listing via Win32 API.
package vitals

import "core:strings"
import win "core:sys/windows"

foreign import win_fs_kernel32 "system:kernel32.lib"
@(default_calling_convention = "system")
foreign win_fs_kernel32 {
	@(link_name = "GetLogicalDriveStringsW")
	win_GetLogicalDriveStringsW :: proc(nBufferLength: win.DWORD, lpBuffer: [^]u16) -> win.DWORD ---
	@(link_name = "GetDriveTypeW")
	win_GetDriveTypeW :: proc(lpRootPathName: win.LPCWSTR) -> win.UINT ---
	@(link_name = "GetDiskFreeSpaceExW")
	win_GetDiskFreeSpaceExW :: proc(
		lpDirectoryName: win.LPCWSTR,
		lpFreeBytesAvailableToCaller: ^u64,
		lpTotalNumberOfBytes: ^u64,
		lpTotalNumberOfFreeBytes: ^u64,
	) -> win.BOOL ---
}

@(private = "file")
DRIVE_FIXED :: win.UINT(3)

fs_list_windows :: proc() -> []FsMnt {
	out := make([dynamic]FsMnt, context.temp_allocator)
	buf: [512]u16
	n := win_GetLogicalDriveStringsW(len(buf), &buf[0])
	if n == 0 || n > len(buf) do return out[:]
	i := 0
	for i < int(n) && buf[i] != 0 {
		start := i
		for i < int(n) && buf[i] != 0 do i += 1
		root_w := win.LPCWSTR(&buf[start])
		if win_GetDriveTypeW(root_w) == DRIVE_FIXED {
			avail, total, free_b: u64
			if win_GetDiskFreeSpaceExW(root_w, &avail, &total, &free_b) {
				root := win_from_wide(buf[start:i], context.temp_allocator)
				key := strings.to_lower(root, context.temp_allocator)
				append(&out, FsMnt {
					key   = key,
					mount = root,
					size  = total,
					avail = avail,
					used  = sat_sub_u64(total, free_b),
				})
			}
		}
		i += 1
	}
	return out[:]
}
