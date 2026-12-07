// STUB (replaced by the TUI port): options and entry point.
struct TUIOptions {
    var dumpSpec: String? = nil
    var dumpAnsi = false
    var dumpZoom: UInt8 = 0
    var dumpJobs = false
    var style: String? = nil
    var privacy: UInt8 = 0
    var fleet = false
}

func tuiMain(_ cfg: Config, _ host: String?, _ opts: TUIOptions) -> Int32 {
    elog("TUI not ported yet")
    return 1
}
