// STUB (replaced by the jobs/plug port).
final class JobTracker {
    init(_ cfg: Config) throws {}
    func tick(_ now: Int64, _ col: Collector) {}
    func writeJSON(_ out: inout String, _ since: Int64) { out += "{\"live\":[],\"done\":[]}" }
    func series(_ key: String) -> QueryResult { QueryResult([], 0, 0, 2, "job") }
    func shutdown() {}
    var jobCount: Int { 0 }
}

final class Plug {
    init(_ cfg: PlugConfig, _ reg: Registry) throws {}
    func sample(_ s: Sample) {}
}

/// Summaries of finished jobs from jobs/YYYY-MM.jsonl since `since`, as JSON objects joined by commas.
func appendSummaries(_ dir: String, _ since: Int64, _ out: inout String) {}
/// A job's series from jobs/*.vjs.
func readJobSeries(_ dir: String, _ key: String, _ startHint: Int64) -> QueryResult { QueryResult([], 0, 0, 2, "job") }
