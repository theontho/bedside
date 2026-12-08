// The C library module for this platform: Darwin on macOS, Glibc on Linux
// (dynamic builds, needed for dlopen of NVML), Musl for the static Linux SDK.
#if canImport(Darwin)
@_exported import Darwin
#elseif canImport(Glibc)
@_exported import Glibc
#elseif canImport(Musl)
@_exported import Musl
#endif

#if canImport(Glibc)
let rlimitNofile = __rlimit_resource_t(RLIMIT_NOFILE.rawValue)
#elseif canImport(Musl)
let rlimitNofile = RLIMIT_NOFILE
#endif
