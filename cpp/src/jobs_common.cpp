// Job summaries shared by the tracker and the local `vitals jobs` report:
// month file names and the monthly JSONL summary files.
#include <algorithm>

#include "jobs.hpp"

namespace vitals {

namespace {

// civil from days (Howard Hinnant)
void civil(int64_t days, int64_t& y, unsigned& m, unsigned& d) {
    days += 719468;
    const int64_t era = (days >= 0 ? days : days - 146096) / 146097;
    const auto doe = static_cast<unsigned>(days - era * 146097);
    const unsigned yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    const int64_t yy = static_cast<int64_t>(yoe) + era * 400;
    const unsigned doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    const unsigned mp = (5 * doy + 2) / 153;
    d = doy - (153 * mp + 2) / 5 + 1;
    m = mp < 10 ? mp + 3 : mp - 9;
    y = yy + (m <= 2);
}

}  // namespace

// Latest time month_name handles: the end of year 9999 (a client's `since`
// can be anything).
constexpr int64_t kMaxMonthTs = 253402300799;

std::string month_name(int64_t ts) {
    ts = std::clamp<int64_t>(ts, 0, kMaxMonthTs);
    int64_t y = 0;
    unsigned m = 0, d = 0;
    civil(ts / 86400, y, m, d);
    return std::format("{:04}-{:02}", y, m);
}

int64_t jobs_month_start(int64_t y, int64_t m) {
    // days from civil (Howard Hinnant)
    const int64_t yy = m <= 2 ? y - 1 : y;
    const int64_t era = div_floor(yy, 400);
    const int64_t yoe = yy - era * 400;
    const int64_t mp = mod_floor(m + 9, 12);
    const int64_t doy = div_floor(153 * mp + 2, 5);
    const int64_t doe = yoe * 365 + div_floor(yoe, 4) - div_floor(yoe, 100) + doy;
    return (era * 146097 + doe - 719468) * 86400;
}

void append_summaries(const std::string& dir, int64_t since, std::string& out) {
    auto names = list_dir(dir).value_or(std::vector<std::string>{});
    // directory order depends on the filesystem: sort for stable output
    std::ranges::sort(names);
    const std::string since_month = month_name(since);
    bool first = true;
    for (const auto& name : names) {
        if (name.size() != 13 || !name.ends_with(".jsonl")) continue;
        if (name.compare(0, 7, since_month) < 0) continue;
        auto data = read_file(dir + "/" + name, size_t{256} << 20);
        if (!data) continue;
        Lines ls(*data);
        while (auto line = ls.next()) {
            if (line->size() < 2 || line->front() != '{' || line->back() != '}') continue;
            const size_t k = line->find("\"end\":");
            if (k == std::string_view::npos) continue;
            size_t q = k + 6, qe = q;
            while (qe < line->size() && (((*line)[qe] >= '0' && (*line)[qe] <= '9') || (*line)[qe] == '-')) qe++;
            if (qe == q) continue;
            auto end = parse_i64(line->substr(q, qe - q));
            if (!end || *end < since) continue;
            if (!first) out.push_back(',');
            first = false;
            out.append(*line);
        }
    }
}

}  // namespace vitals
