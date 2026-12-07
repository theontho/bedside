// STUB: CLI commands not ported yet.
func summary(_ cfg: Config, _ host: String?, _ since: String?, _ json: Bool) throws {}
func jobsReport(_ cfg: Config, _ host: String?, _ since: String?, _ by: String?, _ json: Bool) throws {}
func exportCsv(_ cfg: Config, _ host: String?, _ since: String?, _ until: String?, _ step: String?, _ metrics: String?, _ wall: Bool) throws {}
func importHostTelemetry(_ cfg: Config, _ dir: String) throws {}
func chunkStats(_ path: String) throws {}
func recode(_ a: String, _ b: String) -> Int32 { 1 }
func rebuildRollups(_ a: String, _ b: String, _ cfg: Config) -> Int32 { 1 }
func fuzzChunks(_ args: Args) -> Int32 { 1 }
func fuzzWal(_ args: Args) -> Int32 { 1 }
func benchSample(_ args: Args) -> Int32 { 1 }
func benchJobs(_ cfg: Config, _ args: Args) -> Int32 { 1 }
func status(_ cfg: Config) throws {}
func fsck(_ cfg: Config) throws -> Int { 0 }
