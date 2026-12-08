// swift-tools-version:5.10
// vitals-swift: a Swift port of vitals (system stats daemon, columnar store, TUI).
// Standard library + libc (Darwin/Glibc/Musl) + macOS frameworks only; no Foundation.
import PackageDescription

let package = Package(
    name: "vitals-swift",
    platforms: [.macOS(.v13)],
    targets: [
        .executableTarget(
            name: "vitals-swift",
            path: "Sources/vitals-swift",
            linkerSettings: [
                .linkedFramework("IOKit", .when(platforms: [.macOS])),
                .linkedFramework("CoreFoundation", .when(platforms: [.macOS])),
                // Linux release builds link the Swift runtime statically and
                // carried 9 MB of symbols and debug info: strip at link time
                // (17.8 MB -> 8.7 MB). The macOS build is unchanged.
                .unsafeFlags(["-Xlinker", "--strip-all"], .when(platforms: [.linux], configuration: .release)),
            ]
        ),
        .testTarget(
            name: "VitalsTests",
            dependencies: ["vitals-swift"],
            path: "Tests/VitalsTests"
        ),
    ]
)
