// Daemon client limits (Z2, Z3, Z4), CLI argument handling and the other
// zig-fixes behaviours ported from Zig main.
#include "util.hpp"
#if VITALS_WINDOWS
#include <winsock2.h>
#include <ws2tcpip.h>
#else
#include <fcntl.h>
#include <sys/socket.h>
#include <unistd.h>
#endif

#include <csignal>

#include "cli.hpp"
#include "daemon.hpp"
#include "fs.hpp"
#include "nvml.hpp"
#include "proto.hpp"
#include "series.hpp"
#include "test.hpp"

using namespace vitals;
using namespace vitals::daemon_detail;

namespace {

std::pair<SockFd, SockFd> pair_fds() {
#if VITALS_WINDOWS
    sock_init();
    SockFd lfd(::socket(AF_INET, SOCK_STREAM, 0));
    CHECK(lfd.valid());
    int buf_sz = 4096;
    ::setsockopt(lfd.get(), SOL_SOCKET, SO_RCVBUF, reinterpret_cast<const char*>(&buf_sz), sizeof buf_sz);
    sockaddr_in sa{};
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    CHECK_EQ(::bind(lfd.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa), 0);
    CHECK_EQ(::listen(lfd.get(), 1), 0);
    int sl = sizeof sa;
    CHECK_EQ(::getsockname(lfd.get(), reinterpret_cast<sockaddr*>(&sa), &sl), 0);
    SockFd a(::socket(AF_INET, SOCK_STREAM, 0));
    CHECK(a.valid());
    ::setsockopt(a.get(), SOL_SOCKET, SO_SNDBUF, reinterpret_cast<const char*>(&buf_sz), sizeof buf_sz);
    ::setsockopt(a.get(), SOL_SOCKET, SO_RCVBUF, reinterpret_cast<const char*>(&buf_sz), sizeof buf_sz);
    CHECK_EQ(::connect(a.get(), reinterpret_cast<sockaddr*>(&sa), sizeof sa), 0);
    SockFd b(::accept(lfd.get(), nullptr, nullptr));
    CHECK(b.valid());
    ::setsockopt(b.get(), SOL_SOCKET, SO_SNDBUF, reinterpret_cast<const char*>(&buf_sz), sizeof buf_sz);
    ::setsockopt(b.get(), SOL_SOCKET, SO_RCVBUF, reinterpret_cast<const char*>(&buf_sz), sizeof buf_sz);
    return {std::move(a), std::move(b)};
#else
    int fds[2] = {-1, -1};
    CHECK_EQ(::socketpair(AF_UNIX, SOCK_STREAM, 0, fds), 0);
    return {SockFd(fds[0]), SockFd(fds[1])};
#endif
}

}  // namespace

TEST(daemon_idle_clients_are_closed_and_evicted) {
    // regression: 64 idle connections locked every other client out
#if !VITALS_WINDOWS
    ::signal(SIGPIPE, SIG_IGN);
#endif
    std::vector<std::unique_ptr<Client>> cl;
    std::vector<SockFd> peers;
    for (size_t i = 0; i < kMaxClients; i++) {
        auto [a, b] = pair_fds();
        peers.push_back(std::move(b));
        CHECK(add_client(cl, std::move(a), true, 1000 + i));
    }
    // the TUI keeps its subscription however long it is quiet
    cl[0]->subscribed = true;
    const RawSock sub_fd = cl[0]->fd.get();
    const RawSock oldest_idle_fd = cl[1]->fd.get();
    {
        auto [a, b] = pair_fds();
        peers.push_back(std::move(b));
        CHECK(add_client(cl, std::move(a), true, 5000));
    }
    CHECK_EQ(cl.size(), kMaxClients);
    bool have_sub = false;
    for (auto& c : cl) {
        CHECK(c->fd.get() != oldest_idle_fd);
        if (c->fd.get() == sub_fd) have_sub = true;
    }
    CHECK(have_sub);
    // every slot subscribed: the newcomer is refused, nobody is evicted
    for (auto& c : cl) c->subscribed = true;
    {
        auto [a, b] = pair_fds();
        peers.push_back(std::move(b));
        CHECK(!add_client(cl, std::move(a), true, 6000));
    }
    CHECK_EQ(cl.size(), kMaxClients);
    // idle sweep: only clients without a subscription
    for (auto& c : cl)
        if (c->fd.get() != sub_fd) c->subscribed = false;
    sweep_idle(cl, 5000 + kIdleNs - 1);
    reap(cl);
    // left: the subscriber and the newest client (active at 5000)
    CHECK_EQ(cl.size(), size_t{2});
    sweep_idle(cl, 5000 + kIdleNs);
    reap(cl);
    CHECK_EQ(cl.size(), size_t{1});
    CHECK_EQ(cl[0]->fd.get(), sub_fd);
    sweep_idle(cl, UINT64_MAX);
    reap(cl);
    CHECK_EQ(cl.size(), size_t{1});
}

TEST(daemon_request_of_exactly_1mib_is_served) {
    // regression: the buffered frame, header included, was compared to 1 MiB
    for (size_t len : {kMaxReq, kMaxReq + 1}) {
        std::vector<std::unique_ptr<Client>> cl;
        auto [a, b] = pair_fds();
        sock_set_nonblock(b.get(), true);
        CHECK(add_client(cl, std::move(a), false, 0));
        Client& c = *cl.back();
        std::string frame(4 + len, '\0');
        wr_le32(frame.data(), static_cast<uint32_t>(len));
        frame[4] = 'i';
        size_t sent = 0;
        std::optional<ReqFrame> got;
        while (!c.dead && !got) {
            if (sent < frame.size()) {
                const ssize_t n = sock_write(b.get(), frame.data() + sent, frame.size() - sent);
                if (n > 0) sent += static_cast<size_t>(n);
            }
            read_input(c);
            got = next_frame(c);
        }
        if (len == kMaxReq) {
            CHECK(!c.dead);
            CHECK(got && got->type == 'i');
            if (got) {
                CHECK_EQ(got->payload.size(), kMaxReq - 1);
                consume(c, *got);
            }
            CHECK_EQ(c.in.size(), size_t{0});
        } else {
            CHECK(c.dead);
        }
    }
}

TEST(daemon_answer_over_the_backlog_is_delivered) {
    // regression: an 8-16 MiB answer the socket could not take at once
    // dropped the client without an R or E frame
#if !VITALS_WINDOWS
    ::signal(SIGPIPE, SIG_IGN);
#endif
    std::vector<std::unique_ptr<Client>> cl;
    auto [a, b] = pair_fds();
    CHECK(add_client(cl, std::move(a), false, 0));
    Client& c = *cl[0];
    // an 11 MB answer (65 535 one-letter names over 10 buckets) passes check_query
    std::vector<std::string_view> names(65535, "x");
    CHECK(check_query(0, 10, 1, names) == nullptr);
    const size_t answer_len = size_t{11} << 20;
    c.out.append(answer_len, 'R');
    // a second request is already buffered
    CHECK_EQ(sock_write(b.get(), "\x01\x00\x00\x00i", 5), ssize_t{5});
    read_input(c);
    flush_client(c);
    CHECK(!c.dead);
    CHECK(c.pending() > kMaxOut);
    CHECK(!next_frame(c));
    // the client reads its answer; then the next request is answered
    sock_set_nonblock(b.get(), true);
    std::string buf(65536, '\0');
    size_t got = 0;
    while (got < answer_len) {
        const ssize_t n = sock_read(b.get(), buf.data(), buf.size());
        if (n > 0) got += static_cast<size_t>(n);
        flush_client(c);
        CHECK(!c.dead);
        if (c.dead) break;
    }
    read_input(c);
    auto f = next_frame(c);
    CHECK(f && f->type == 'i');
    // past the hard cap (a client that never reads) it is dropped
    c.out.append(kMaxOutHard + (size_t{4} << 20), 'L');
    flush_client(c);
    CHECK(c.dead);
}

TEST(check_query_limits) {
    const std::string_view names[] = {"cpu", "mem.used"};
    CHECK(check_query(1800000000, 1800003600, 1, names) == nullptr);
    CHECK_EQ(std::string_view(check_query(INT64_MIN, INT64_MAX, 1, names)), std::string_view("BadRange"));
    CHECK_EQ(std::string_view(check_query(0, 200001, 1, names)), std::string_view("BadRange"));
    std::vector<std::string_view> many(80, "x");
    CHECK_EQ(std::string_view(check_query(0, 200000, 1, many)), std::string_view("TooLarge"));
    CHECK(check_query(0, 3600, 1, many) == nullptr);
    // export without names: only the range is checked
    const int64_t now = now_s();
    CHECK_EQ(std::string_view(check_query(now - 999999999999LL * 86400, now, 1, {})), std::string_view("BadRange"));
}

TEST(cli_command_found_after_options) {
    // regression: `vitals --data D daemon` started the TUI
    std::string_view bad;
    auto split = [&](std::initializer_list<std::string_view> l) {
        std::vector<std::string_view> v(l);
        return split_args(v, bad);
    };
    auto p = split({"--data", "D", "daemon"});
    CHECK(p && p->size() == 1 && (*p)[0] == "daemon");
    p = split({"--config=X", "status"});
    CHECK(p && (*p)[0] == "status");
    p = split({"import-host-telemetry", "--data", "D", "DIR"});
    CHECK(p && p->size() == 2 && (*p)[1] == "DIR");
    p = split({"--data", "D", "import-host-telemetry", "DIR"});
    CHECK(p && (*p)[0] == "import-host-telemetry" && (*p)[1] == "DIR");
    p = split({"--dump", "80x24", "--host", "h", "--keys", "q", "--scroll", "3", "--no-mouse"});
    CHECK(p && p->empty());
    p = split({"status", "--nope"});
    CHECK(!p);
    CHECK_EQ(bad, std::string_view("--nope"));
}

TEST(cli_dump_size) {
    auto sz = parse_dump_size("120x40");
    CHECK(sz && sz->first == 120 && sz->second == 40);
    sz = parse_dump_size("0x0");
    CHECK(sz && sz->first == 0 && sz->second == 0);
    for (std::string_view b : {"x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001"}) CHECK(!parse_dump_size(b));
}

TEST(fs_label_suffix_fits_80_bytes) {
    // regression (Zig): "{label}-2" did not fit in 80 bytes and the suffix was dropped
    const std::string longl(80, 'L');
    const std::string s = fs_detail::suffixed(longl, 2);
    CHECK_EQ(s.size(), size_t{80});
    CHECK(s.ends_with("L-2"));
    CHECK_EQ(fs_detail::suffixed("data", 12), std::string("data-12"));
    const std::string path = "/" + std::string(79, 'm');
    std::vector<fs_detail::Mnt> mnts(2);
    for (size_t i = 0; i < 2; i++) {
        mnts[i].key = i == 0 ? "/dev/sda1" : "/dev/sdb1";
        mnts[i].mount = path;
        mnts[i].size = uint64_t{2} << 30;
        mnts[i].avail = mnts[i].used = uint64_t{1} << 30;
    }
    auto picks = fs_detail::pick_all(mnts);
    CHECK_EQ(picks.size(), size_t{2});
    CHECK(picks[0].label != picks[1].label);
    CHECK(picks[1].label.ends_with("-2"));
    CHECK(picks[1].label.size() <= 80);
}

TEST(fs_three_filesystems_at_one_path) {
    // regression: the third was labelled data-2-3
    std::vector<fs_detail::Mnt> mnts(4);
    for (size_t i = 0; i < 4; i++) {
        mnts[i].key = std::format("/dev/sd{}1", static_cast<char>('a' + i));
        mnts[i].mount = "/data";
        mnts[i].size = uint64_t{2} << 30;
        mnts[i].avail = mnts[i].used = uint64_t{1} << 30;
    }
    auto picks = fs_detail::pick_all(mnts);
    CHECK_EQ(picks.size(), size_t{4});
    CHECK_EQ(picks[0].label, std::string("data"));
    CHECK_EQ(picks[1].label, std::string("data-2"));
    CHECK_EQ(picks[2].label, std::string("data-3"));
    CHECK_EQ(picks[3].label, std::string("data-4"));
}

TEST(fs_long_mount_paths_are_skipped) {
    // regression (Zig): the path was cut to 1024 bytes before statfs
    std::string text = "/dev/nvme0n1p2 / ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sda1 /mnt/";
    text += std::string(1100, 'x') + " xfs rw 0 0\n";
    text += "/dev/sdb1 /mnt/a\\040b" + std::string(1020 - 8, 'y') + " ext4 rw 0 0\n";
    text += "tank/home /home zfs rw 0 0\n";
    std::vector<size_t> seen;
    auto m = fs_detail::parse_mounts(text, [&](const std::string& p) -> std::optional<fs_detail::Space> {
        seen.push_back(p.size());
        return fs_detail::Space{4096, 0, uint64_t{1} << 20, uint64_t{1} << 19, uint64_t{1} << 19};
    });
    CHECK_EQ(m.size(), size_t{3});
    CHECK_EQ(seen.size(), size_t{3});
    if (m.size() == 3) {
        CHECK_EQ(m[0].mount, std::string("/"));
        CHECK_EQ(m[1].mount.size(), size_t{1020});
        CHECK(m[1].mount.starts_with("/mnt/a b"));
        CHECK_EQ(m[2].key, std::string("tank"));
        CHECK(m[2].zfs);
    }
    for (size_t l : seen) CHECK(l < 1100);
}

TEST(fs_udev_records_match_per_line) {
    std::string rec;
    for (int i = 0; i < 120; i++) rec += std::format("S:disk/by-id/wwn-0x5000c500{:08}-part1\n", i);
    rec += "E:ID_FS_TYPE=zfs_member\n";
    const std::string pool(200, 'p');
    rec += "E:ID_FS_LABEL=" + pool + "\n";
    CHECK(rec.size() > 4096);
    CHECK(fs_detail::zfs_member_of(rec, pool));
    CHECK(!fs_detail::zfs_member_of(rec, "p"));
    CHECK(!fs_detail::zfs_member_of("E:ID_FS_LABEL=tank\n", "tank"));
    CHECK(fs_detail::zfs_member_of("E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank", "tank"));
}

TEST(nvml_maps_path_keeps_spaces) {
    CHECK_EQ(Nvml::maps_path("7f0000000000-7f0000100000 r-xp 00000000 08:01 1234                       /opt/my libs/libnvidia-ml.so.1"),
             std::string_view("/opt/my libs/libnvidia-ml.so.1"));
    CHECK_EQ(Nvml::maps_path("7f0000100000-7f0001300000 rw-p 00000000 00:00 0 "), std::string_view(""));
    CHECK_EQ(Nvml::maps_path("7f0000100000-7f0001300000 rw-p 00000000 00:00 0"), std::string_view(""));
    CHECK_EQ(Nvml::maps_path("55d0-55e0 rw-p 00000000 00:00 0      [heap]"), std::string_view("[heap]"));
}

TEST(conn_send_to_a_closed_peer_marks_it_broken) {
    // regression (Zig): the TUI died of SIGPIPE when the daemon closed first
#if !VITALS_WINDOWS
    ::signal(SIGPIPE, SIG_IGN);
#endif
    auto [a, b] = pair_fds();
#if VITALS_WINDOWS
    linger lg{1, 0};
    ::setsockopt(b.get(), SOL_SOCKET, SO_LINGER, reinterpret_cast<const char*>(&lg), sizeof lg);
    b.reset();
    sleep_ms(10);
#else
    b.reset();
#endif
    Conn cn(std::move(a));
    CHECK(!cn.send(std::string_view("\x01\x00\x00\x00i", 5)));
    CHECK(cn.broken());
}

TEST(units_of_sensor_series) {
    CHECK(unit_of("batt.w") == Unit::Watts);
    CHECK(unit_of("fan.0") == Unit::Rpm);
    CHECK(unit_of("t.board") == Unit::Celsius);
    CHECK_EQ(unit_suffix(Unit::Rpm), std::string_view("rpm"));
}
