//! Platform collector selection.
const sys = @import("sys.zig");

pub const Collector = if (sys.is_linux)
    @import("collect_linux.zig").Linux
else if (sys.is_macos)
    @import("collect_macos.zig").Mac
else if (sys.is_windows)
    @import("collect_windows.zig").Win
else
    @compileError("vitals supports Linux, macOS and Windows");
