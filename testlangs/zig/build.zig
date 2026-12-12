const std = @import("std");

pub fn build(b: *std.Build) void {
    const target = b.standardTargetOptions(.{});
    const optimize = b.standardOptimizeOption(.{ .preferred_optimize_mode = .safe });

    const exe = b.addExecutable(.{ .name = "vitals-zig", .root_module = mainModule(b, target, optimize) });
    b.installArtifact(exe);

    if (target.result.os.tag != .windows) {
        const rapl = b.addExecutable(.{
            .name = "vitals-rapl",
            .root_module = b.createModule(.{
                .root_source_file = b.path("src/rapl_helper.zig"),
                .target = target,
                .optimize = optimize,
                .link_libc = true,
                .strip = optimize != .debug,
            }),
        });
        b.installArtifact(rapl);
    }

    const run = b.addRunArtifact(exe);
    run.step.dependOn(b.getInstallStep());
    b.step("run", "Run vitals").dependOn(&run.step);

    const tests = b.addTest(.{ .root_module = mainModule(b, target, .debug) });
    const run_tests = b.addRunArtifact(tests);
    b.step("test", "Run unit tests").dependOn(&run_tests.step);

    // `zig build release` cross-compiles the Linux binaries (the macOS one needs
    // the macOS SDK frameworks, so build it natively on a Mac).
    const rel = b.step("release", "Build x86_64-linux-gnu release binaries into zig-out/release");
    const linux = b.resolveTargetQuery(.{ .cpu_arch = .x86_64, .os_tag = .linux, .abi = .gnu });
    const lexe = b.addExecutable(.{ .name = "vitals-zig", .root_module = mainModule(b, linux, .safe) });
    rel.dependOn(&b.addInstallArtifact(lexe, .{ .dest_dir = .{ .override = .{ .custom = "release/x86_64-linux" } } }).step);
    const lrapl = b.addExecutable(.{
        .name = "vitals-rapl",
        .root_module = b.createModule(.{
            .root_source_file = b.path("src/rapl_helper.zig"),
            .target = linux,
            .optimize = .small,
            .link_libc = true,
            .strip = true,
        }),
    });
    rel.dependOn(&b.addInstallArtifact(lrapl, .{ .dest_dir = .{ .override = .{ .custom = "release/x86_64-linux" } } }).step);
}

fn mainModule(b: *std.Build, target: std.Build.ResolvedTarget, optimize: std.builtin.Optimize) *std.Build.Module {
    const m = b.createModule(.{
        .root_source_file = b.path("src/main.zig"),
        .target = target,
        .optimize = optimize,
        .link_libc = true,
        .strip = if (optimize == .debug) null else true,
    });
    if (target.result.os.tag == .macos) {
        m.linkFramework("IOKit", .{});
        m.linkFramework("CoreFoundation", .{});
    } else if (target.result.os.tag == .windows) {
        m.linkSystemLibrary("ws2_32", .{});
        m.linkSystemLibrary("iphlpapi", .{});
        m.linkSystemLibrary("advapi32", .{});
        m.linkSystemLibrary("powrprof", .{});
        m.linkSystemLibrary("ntdll", .{});
    }
    return m;
}
