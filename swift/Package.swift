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
            ]
        ),
        .testTarget(
            name: "VitalsTests",
            dependencies: ["vitals-swift"],
            path: "Tests/VitalsTests"
        ),
    ]
)
