// Daemon wire protocol (read-only), docs/PROTOCOL.md.
// Frame: u32 LE length N, then N bytes: u8 type, payload.
#pragma once

#include <string>
#include <string_view>
#include <vector>

#include "store.hpp"
#include "util.hpp"

namespace vitals {

inline constexpr size_t kMaxFrame = size_t{16} << 20;
inline constexpr int kProtoVersion = 1;

// Builds one frame: FrameBuilder f(buf, 'R'); put_*(buf, ...); f.end();
// (end() patches the length; it is also called by the destructor.)
class FrameBuilder {
public:
    FrameBuilder(std::string& b, char type);
    ~FrameBuilder() { end(); }
    FrameBuilder(const FrameBuilder&) = delete;
    FrameBuilder& operator=(const FrameBuilder&) = delete;
    void end();

private:
    std::string& b_;
    size_t at_;
    bool done_ = false;
};

void encode_result(std::string& b, const QueryResult& res);  // whole 'R' frame
void encode_query(std::string& b, int64_t start, int64_t stop, uint32_t step, std::span<const std::string_view> names);

struct Bucket {
    int32_t n = 0, min = 0, avg = 0, max = 0;
};

struct RSeries {
    std::string name;
    uint32_t scale = 1;
    std::vector<Bucket> b;  // nb buckets
};

// Decoded 'R' frame (owns its strings).
struct RFrame {
    int64_t start = 0;
    uint32_t step = 1, nb = 0;
    std::string tier;
    std::vector<RSeries> series;

    // Payload after the type byte; nullopt when truncated or malformed.
    static std::optional<RFrame> decode(std::string_view payload);
    // Convert a local query result (as the daemon would have sent it).
    static RFrame from_result(const QueryResult& res);
    [[nodiscard]] const RSeries* find(std::string_view name) const;
};

// Connect to "unix:/path", "/path", "\\.\pipe\name" or "host:port" (default port 7777).
Result<SockFd> proto_connect(std::string_view addr);

// One received frame; views are valid until the next fill()/poll().
struct Frame {
    char type = 0;
    std::string_view payload;
};

enum class Fill { Data, Eof, Error, Timeout };

// Blocking frame reader/writer for clients.
class Conn {
public:
    Conn() = default;
    explicit Conn(SockFd fd) : fd_(std::move(fd)) {}
    [[nodiscard]] bool open() const { return fd_.valid(); }
    [[nodiscard]] RawSock fd() const { return fd_.get(); }
    void close();
    Result<> send(std::string_view bytes);
    // A complete buffered frame, nullopt when more bytes are needed;
    // sets corrupt() on an oversized frame.
    std::optional<Frame> poll();
    [[nodiscard]] bool corrupt() const { return corrupt_; }
    // A write failed (EPIPE: the daemon closed first): the connection is
    // lost even if nothing has been read from it yet.
    [[nodiscard]] bool broken() const { return broken_; }
    Fill fill(int timeout_ms);
    // Wait for a frame of type want (skipping others) and return a copy of its
    // payload. An 'E' frame yields Error{msg = its text}.
    Result<std::string> await(char want, int timeout_ms);

private:
    SockFd fd_;
    std::string in_;
    size_t start_ = 0;
    bool corrupt_ = false;
    bool broken_ = false;
};

}  // namespace vitals
