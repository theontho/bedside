//! Platform collector selection.
const sys = @import("sys.zig");

pub const Collector = if (sys.is_linux)
    @import("collect_linux.zig").Linux
else if (sys.is_macos)
    @import("collect_macos.zig").Mac
else
    @compileError("vitals supports Linux and macOS");
