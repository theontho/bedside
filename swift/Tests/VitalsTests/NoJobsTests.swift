import XCTest
@testable import vitals_swift

/// Why there are no jobs (jobs view) and the privacy-2 tailnet label, as Zig.
final class NoJobsTests: XCTestCase {
    func testJobsViewSaysWhyThereAreNoJobs() {
        let s = Screen()
        s.resize(100, 6)
        let v = JobsView()
        v.draw(s, "mac", true, false, nil, "$")
        XCTAssertTrue(screenText(s).contains("does not track agent-coord jobs (an older version)"))
        XCTAssertFalse(screenText(s).contains("no agent-coord jobs running"))
        v.off = true
        s.clear()
        v.draw(s, "mac", true, false, nil, "$")
        XCTAssertTrue(screenText(s).contains("job tracking is off on this host"))
        v.off = false
        s.clear()
        v.draw(s, "mac", true, nil, nil, "$")
        XCTAssertTrue(screenText(s).contains("loading"))
        v.onJobs(Array("{\"live\":[],\"done\":[]}".utf8))
        s.clear()
        v.draw(s, "gpu-box", true, true, nil, "$")
        XCTAssertTrue(screenText(s).contains("no agent-coord jobs running"))
        // no state.json: agent-coord is not installed (an answer without the key: found)
        v.onJobs(Array("{\"live\":[],\"done\":[],\"agent_coord\":false}".utf8))
        s.clear()
        v.draw(s, "gpu-box", true, true, nil, "$")
        XCTAssertTrue(screenText(s).contains("agent-coord not found on this host"))
        XCTAssertFalse(screenText(s).contains("no agent-coord jobs running"))
    }

    func testPrivacy2ShowsTheTailnetTrafficAsVpn() {
        let p0 = gPrivacy
        defer { gPrivacy = p0 }
        let st = fakeState(false)
        st.info.setText("host=box\nos=linux\ncpu=Ryzen 9\ncores=4\ninterval=2\nif.eno1=ether\nif.tailscale0=tailscale\n")
        var names: [(String, UInt32)] = [("cpu", 10), ("mem.used", 1), ("mem.total", 1), ("n.eno1.rx", 1), ("n.eno1.tx", 1),
                                         ("n.tailscale0.rx", 1), ("n.tailscale0.tx", 1), ("p.pkg", 10), ("load1", 100)]
        for c in 0..<4 { names.append(("c.\(c)", 10)) }
        st.dir.setAll(names)
        for i in st.dir.vals.indices { st.dir.vals[i] = 500 }
        st.tracks.sync(st.dir.names)
        let s = Screen()
        s.resize(200, 55)
        for sty in [ViewStyle.btop, ViewStyle.classic] {
            st.style = sty
            for lvl: UInt8 in [0, 1, 2] {
                gPrivacy = lvl
                s.clear()
                st.draw(s)
                let t = screenText(s)
                XCTAssertEqual(t.contains("tailscale"), lvl < 2, "\(sty) \(lvl)")
                XCTAssertEqual(t.contains("vpn ▼"), lvl >= 2, "\(sty) \(lvl)")
            }
        }
    }
}
