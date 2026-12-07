// vitals-cpp: entry point and command-line parsing (same CLI as vitals).
#include <unistd.h>

#include <csignal>

#include <algorithm>
#include <array>

#include "config.hpp"
#include "daemon.hpp"
#include "dev.hpp"
#include "jobs.hpp"
#include "report.hpp"
#include "status.hpp"
#include "tui.hpp"

using namespace vitals;

namespace {

constexpr std::string_view kUsage =
    "vitals: compact system stats daemon and TUI\n"
    "\n"
    "usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)\n"
    "       vitals --version | --help\n"
    "              [--style btop|classic]                   TUI look (b toggles it; config: style)\n"
    "              [--privacy 1|2]                          for screenshots: 1 hides host names and\n"
    "                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)\n"
    "              [--fleet]                                every host at once (f toggles it)\n"
    "       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API\n"
    "              [--listen ADDR[,ADDR]|none]              TCP listeners (replaces [api] listen)\n"
    "       vitals status                                     daemon and storage status\n"
    "       vitals summary --since 7d [--json]                metric statistics, power and cost\n"
    "       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency\n"
    "       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv\n"
    "       vitals fsck                                       verify stored chunks\n"
    "       vitals import-host-telemetry DIR                  import host-telemetry archives\n";

class Args {
public:
    Args(int argc, char** argv) : list_(argv + 1, argv + argc) {}
    // Value of --name (or --name=value) anywhere in the arguments.
    [[nodiscard]] std::optional<std::string> opt(std::string_view name) const {
        for (size_t i = 0; i < list_.size(); i++) {
            const std::string_view x = list_[i];
            if (x == name && i + 1 < list_.size()) return std::string(list_[i + 1]);
            if (x.size() > name.size() && x.starts_with(name) && x[name.size()] == '=') return std::string(x.substr(name.size() + 1));
        }
        return std::nullopt;
    }
    [[nodiscard]] bool flag(std::string_view name) const {
        return std::ranges::any_of(list_, [&](std::string_view x) { return x == name; });
    }
    [[nodiscard]] const std::vector<std::string_view>& list() const { return list_; }
    [[nodiscard]] std::string_view at(size_t i) const { return i < list_.size() ? list_[i] : std::string_view(); }

private:
    std::vector<std::string_view> list_;
};

// Reject unknown options rather than ignoring them (an unknown flag used to
// fall through to the TUI, which then ran without a terminal).
bool check_options(const Args& args) {
    static constexpr std::array<std::string_view, 21> kWithValue = {
        "--by",       "--config", "--data",  "--dump",  "--dump-ansi", "--host",  "--interval", "--metrics", "--since", "--sleep-ms", "--socket",
        "--step",     "--style",  "--privacy", "--until", "--zoom",    "-n",      "--listen",   "--out",     "--seed",  "--from"};
    static constexpr std::array<std::string_view, 5> kFlags = {"--jobs", "--json", "--wall", "--csv", "--fleet"};
    const auto& l = args.list();
    for (size_t i = 0; i < l.size(); i++) {
        const std::string_view x = l[i];
        if (x.size() < 2 || x[0] != '-') continue;
        const std::string_view name = x.substr(0, x.find('='));
        bool known = false;
        for (auto o : kWithValue)
            if (o == name) {
                known = true;
                if (name.size() == x.size()) i++;  // skip its value
            }
        for (auto o : kFlags) known = known || o == x;
        if (!known) {
            eprint("vitals: unknown option {}\n\n{}", x, kUsage);
            return false;
        }
    }
    return true;
}

uint64_t opt_u64(const Args& a, std::string_view name, uint64_t dflt) {
    auto v = a.opt(name);
    return v ? parse_u64(*v).value_or(dflt) : dflt;
}

}  // namespace

int main(int argc, char** argv) {
    // as Zig's runtime: a closed pipe is a write error, not a kill
    ::signal(SIGPIPE, SIG_IGN);
    const Args args(argc, argv);
    if (args.flag("-h") || args.flag("--help")) {
        out_write(kUsage);
        out_flush();
        return 0;
    }
    if (args.flag("-V") || args.flag("--version")) {
        out("vitals {} (vitals-cpp)\n", kVersion);
        out_flush();
        return 0;
    }
    if (!check_options(args)) return 2;
    const auto cfg_path = args.opt("--config");
    auto loaded = Config::load(cfg_path ? &*cfg_path : nullptr);
    if (!loaded) {
        eprint("vitals: config: {}\n", loaded.error().msg);
        return 2;
    }
    Config& cfg = *loaded;
    if (auto v = args.opt("--data")) cfg.data_dir = *v;
    if (auto v = args.opt("--socket")) cfg.socket = *v;
    if (auto v = args.opt("--listen")) {
        // vitals-c/-cpp extension: lets a second daemon use its own port
        // without touching the shared config
        cfg.listen.clear();
        Split it(*v, ',');
        while (auto t = it.next())
            if (!t->empty() && *t != "none") cfg.listen.emplace_back(*t);
    }
    if (auto v = args.opt("--interval")) {
        // 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
        auto iv = parse_u64(*v);
        const uint64_t n = iv && *iv <= 0xFFFFFFFFu ? *iv : cfg.interval;
        cfg.interval = static_cast<uint32_t>(std::clamp<uint64_t>(n, 1, 3600));
        cfg.tiers.raw.interval = cfg.interval;
    }
    const std::string_view cmd = argc > 1 && argv[1][0] != '-' ? std::string_view(argv[1]) : "tui";
    const auto host = args.opt("--host");
    int rc = 0;
    if (cmd == "tui") {
        TuiOpts o;
        o.dump = args.opt("--dump");
        o.dump_ansi = args.opt("--dump-ansi").has_value();
        if (!o.dump) o.dump = args.opt("--dump-ansi");
        if (!o.dump && (!::isatty(0) || !::isatty(1))) {
            eprint("vitals: the TUI needs a terminal (use --dump WxH for text output)\n");
            return 2;
        }
        if (auto z = args.opt("--zoom")) {
            const uint64_t zv = parse_u64(*z).value_or(0);
            o.zoom = zv > 255 ? 0 : static_cast<int>(zv);
            constexpr int kModes = 5;  // live, hour, day, week, month (tui kModeSpan)
            if (o.zoom >= kModes) {
                eprint("vitals: --zoom takes 0 to {}\n", kModes - 1);
                return 2;
            }
        }
        o.jobs = args.flag("--jobs");
        o.style = args.opt("--style");
        if (auto pv = args.opt("--privacy")) {
            auto p = parse_u64(*pv);
            o.privacy = !p || *p > 255 ? 1 : static_cast<int>(std::min<uint64_t>(*p, 2));
        }
        o.fleet = args.flag("--fleet");
        rc = tui_main(cfg, host, o);
    } else if (cmd == "daemon") {
        rc = daemon_main(cfg);
    } else if (cmd == "summary") {
        rc = cmd_summary(cfg, host, args.opt("--since"), args.flag("--json"));
    } else if (cmd == "jobs") {
        rc = cmd_jobs(cfg, host, args.opt("--since"), args.opt("--by"), args.flag("--json"));
    } else if (cmd == "export") {
        rc = cmd_export(cfg, host, args.opt("--since"), args.opt("--until"), args.opt("--step"), args.opt("--metrics"), args.flag("--wall"));
    } else if (cmd == "import-host-telemetry") {
        if (argc < 3 || argv[2][0] == '-') {
            eprint("usage: vitals import-host-telemetry DIR [--data DIR]\n");
            return 2;
        }
        eprint("vitals: import-host-telemetry is not supported in vitals-cpp (use vitals-zig)\n");
        rc = 2;
    } else if (cmd == "chunk-stats") {
        rc = cmd_chunk_stats(std::string(args.at(1)));
    } else if (cmd == "bench-jobs") {
        tracker_bench(cfg, static_cast<int>(std::min<uint64_t>(opt_u64(args, "-n", 20), 1000000)));
    } else if (cmd == "bench-sample") {
        rc = dev_bench_sample(opt_u64(args, "-n", 20), static_cast<unsigned>(std::min<uint64_t>(opt_u64(args, "--sleep-ms", 100), 60000)));
    } else if (cmd == "status") {
        rc = cmd_status(cfg);
    } else if (cmd == "fsck") {
        rc = cmd_fsck(cfg) > 0 ? 1 : 0;
    } else if (cmd == "recode") {
        rc = argc > 3 ? dev_recode(argv[2], argv[3]) : 2;
    } else if (cmd == "rebuild-rollups") {
        rc = argc > 3 ? dev_rebuild_rollups(cfg, argv[2], argv[3]) : 2;
    } else if (cmd == "fuzz-chunks") {
        rc = dev_fuzz_chunks(args.opt("--from"), args.opt("--out"), opt_u64(args, "-n", 10000), opt_u64(args, "--seed", 7));
    } else if (cmd == "fuzz-wal") {
        rc = dev_fuzz_wal(opt_u64(args, "-n", 2000), opt_u64(args, "--seed", 7));
    } else if (cmd == "fuzz-parsers") {
        rc = dev_fuzz_parsers(opt_u64(args, "-n", 30000), opt_u64(args, "--seed", 7));
    } else {
        eprint("vitals: unknown command '{}'\n\n{}", cmd, kUsage);
        rc = 2;
    }
    out_flush();
    return rc;
}
