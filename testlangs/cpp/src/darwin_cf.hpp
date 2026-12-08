// RAII owners for the macOS handles the collector uses: CoreFoundation
// objects (CFRelease), IOKit objects (IOObjectRelease), an AppleSMC user
// client connection (IOServiceClose), dlopen handles (dlclose), notify(3)
// tokens (notify_cancel) and Mach send rights (mach_port_deallocate).
//
// The rule they encode is CoreFoundation's "Create Rule": a reference
// returned by a function with Create or Copy in its name is owned and goes
// into a CF<T> straight away (CF<T>::adopt); a reference returned by a Get
// function is borrowed and stays a plain pointer. Every handle is move-only,
// so ownership is visible in the types and released on every path.
#pragma once

#include <CoreFoundation/CoreFoundation.h>
#include <IOKit/IOKitLib.h>
#include <dlfcn.h>
#include <mach/mach.h>
#include <notify.h>

#include <cstring>
#include <optional>
#include <span>
#include <string>
#include <string_view>
#include <utility>

namespace vitals::darwin {

// An owned CoreFoundation reference (any CF type, including the opaque
// IOReport subscription and IOHIDEventSystemClient, which are CF objects).
template <class T>
class CF {
public:
    CF() = default;
    // Take ownership of a +1 reference (from a Create/Copy function).
    static CF adopt(T r) { return CF(r); }
    // Retain a borrowed (+0) reference.
    static CF retain(T r) {
        if (r) CFRetain(static_cast<CFTypeRef>(r));
        return CF(r);
    }
    CF(const CF&) = delete;
    CF& operator=(const CF&) = delete;
    CF(CF&& o) noexcept : r_(std::exchange(o.r_, nullptr)) {}
    CF& operator=(CF&& o) noexcept {
        if (this != &o) reset(std::exchange(o.r_, nullptr));
        return *this;
    }
    ~CF() { reset(); }

    void reset(T r = nullptr) {
        if (r_) CFRelease(static_cast<CFTypeRef>(r_));
        r_ = r;
    }
    [[nodiscard]] T get() const { return r_; }
    explicit operator bool() const { return r_ != nullptr; }

private:
    explicit CF(T r) : r_(r) {}
    T r_ = nullptr;
};

template <class T>
CF<T> adopt(T r) {
    return CF<T>::adopt(r);
}

// An owned IOKit object (service, registry entry or iterator).
class IOObj {
public:
    IOObj() = default;
    explicit IOObj(io_object_t o) : o_(o) {}
    IOObj(const IOObj&) = delete;
    IOObj& operator=(const IOObj&) = delete;
    IOObj(IOObj&& o) noexcept : o_(std::exchange(o.o_, 0)) {}
    IOObj& operator=(IOObj&& o) noexcept {
        if (this != &o) reset(std::exchange(o.o_, 0));
        return *this;
    }
    ~IOObj() { reset(); }
    void reset(io_object_t o = 0) {
        if (o_) IOObjectRelease(o_);
        o_ = o;
    }
    [[nodiscard]] io_object_t get() const { return o_; }
    explicit operator bool() const { return o_ != 0; }

private:
    io_object_t o_ = 0;
};

// An open IOKit user-client connection.
class IOConn {
public:
    IOConn() = default;
    explicit IOConn(io_connect_t c) : c_(c) {}
    IOConn(const IOConn&) = delete;
    IOConn& operator=(const IOConn&) = delete;
    IOConn(IOConn&& o) noexcept : c_(std::exchange(o.c_, 0)) {}
    IOConn& operator=(IOConn&& o) noexcept {
        if (this != &o) {
            close();
            c_ = std::exchange(o.c_, 0);
        }
        return *this;
    }
    ~IOConn() { close(); }
    void close() {
        if (c_) IOServiceClose(c_);
        c_ = 0;
    }
    [[nodiscard]] io_connect_t get() const { return c_; }
    explicit operator bool() const { return c_ != 0; }

private:
    io_connect_t c_ = 0;
};

// A dlopen handle with typed symbol lookup.
class DlLib {
public:
    DlLib() = default;
    explicit DlLib(const char* path) : h_(dlopen(path, RTLD_LAZY)) {}
    DlLib(const DlLib&) = delete;
    DlLib& operator=(const DlLib&) = delete;
    DlLib(DlLib&& o) noexcept : h_(std::exchange(o.h_, nullptr)) {}
    DlLib& operator=(DlLib&& o) noexcept {
        if (this != &o) {
            close();
            h_ = std::exchange(o.h_, nullptr);
        }
        return *this;
    }
    ~DlLib() { close(); }
    void close() {
        if (h_) dlclose(h_);
        h_ = nullptr;
    }
    explicit operator bool() const { return h_ != nullptr; }
    // Resolve `name` into the function pointer `fn`; false when missing.
    template <class F>
    bool sym(const char* name, F& fn) const {
        static_assert(sizeof(F) == sizeof(void*));
        if (!h_) return false;
        void* p = dlsym(h_, name);
        if (!p) return false;
        std::memcpy(&fn, &p, sizeof p);  // POSIX guarantees object->function pointer conversion
        return true;
    }

private:
    void* h_ = nullptr;
};

// A notify(3) registration.
class NotifyToken {
public:
    NotifyToken() = default;
    explicit NotifyToken(const char* name) {
        int t = 0;
        if (notify_register_check(name, &t) == NOTIFY_STATUS_OK) tok_ = t;
    }
    NotifyToken(const NotifyToken&) = delete;
    NotifyToken& operator=(const NotifyToken&) = delete;
    ~NotifyToken() {
        if (tok_) notify_cancel(*tok_);
    }
    [[nodiscard]] std::optional<uint64_t> state() const {
        uint64_t st = 0;
        if (!tok_ || notify_get_state(*tok_, &st) != NOTIFY_STATUS_OK) return std::nullopt;
        return st;
    }

private:
    std::optional<int> tok_;
};

// A Mach send right (mach_host_self() returns one each call).
class MachPort {
public:
    explicit MachPort(mach_port_t p) : p_(p) {}
    MachPort(const MachPort&) = delete;
    MachPort& operator=(const MachPort&) = delete;
    ~MachPort() {
        if (p_ != MACH_PORT_NULL) mach_port_deallocate(mach_task_self(), p_);
    }
    [[nodiscard]] mach_port_t get() const { return p_; }

private:
    mach_port_t p_;
};

// ------------------------------------------------------------ value helpers

// A CFString made from UTF-8 text (owned).
inline CF<CFStringRef> cfstr(const char* s) {
    return adopt(CFStringCreateWithCString(nullptr, s, kCFStringEncodingUTF8));
}

// The UTF-8 text of a CFString, or "" for null, non-strings and strings that
// do not fit in `buf` with a NUL (as Zig's cfToStr with a fixed buffer). The
// view points into `buf` or into the string's own storage, so use it while
// both live.
inline std::string_view cf_str(CFTypeRef v, std::span<char> buf) {
    if (!v || buf.empty() || CFGetTypeID(v) != CFStringGetTypeID()) return {};
    auto s = static_cast<CFStringRef>(v);
    if (const char* p = CFStringGetCStringPtr(s, kCFStringEncodingUTF8)) {
        std::string_view sv(p);
        return sv.size() < buf.size() ? sv : std::string_view{};
    }
    if (!CFStringGetCString(s, buf.data(), static_cast<CFIndex>(buf.size()), kCFStringEncodingUTF8)) return {};
    return {buf.data(), std::strlen(buf.data())};
}

// A CFNumber or CFBoolean as an integer.
inline std::optional<int64_t> cf_to_i64(CFTypeRef v) {
    if (!v) return std::nullopt;
    CFTypeID t = CFGetTypeID(v);
    if (t == CFBooleanGetTypeID()) return CFBooleanGetValue(static_cast<CFBooleanRef>(v)) ? 1 : 0;
    if (t != CFNumberGetTypeID()) return std::nullopt;
    int64_t out = 0;
    if (!CFNumberGetValue(static_cast<CFNumberRef>(v), kCFNumberSInt64Type, &out)) return std::nullopt;
    return out;
}

inline std::optional<int64_t> dict_i64(CFDictionaryRef d, CFStringRef key) {
    return cf_to_i64(CFDictionaryGetValue(d, key));
}

inline bool is_dict(CFTypeRef v) { return v && CFGetTypeID(v) == CFDictionaryGetTypeID(); }
inline bool is_array(CFTypeRef v) { return v && CFGetTypeID(v) == CFArrayGetTypeID(); }

}  // namespace vitals::darwin
