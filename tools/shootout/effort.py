#!/usr/bin/env python3
"""Per-port agent effort from Claude Code session logs.

usage: effort.py SESSION_DIR [--csv OUT]
SESSION_DIR is ~/.claude/projects/<project>/<session-id>; reads its
subagents/agent-*.jsonl and .meta.json. Each tool call (and the tokens of the
message that made it) is attributed to the port its input mentions most
(paths, worktree names, binary names); calls that name none go to the agent's
main port. Active time sums the gaps between an agent's log events, counting
at most 5 minutes per gap, so waits for builds, leases and pauses don't count.
"""
import collections, glob, json, os, re, sys
from datetime import datetime

# Kotlin/Native and Kotlin/JVM are one codebase (testlangs/kotlin), so both
# count as "kt".
PORTS = ["zig", "rust", "c", "cpp", "odin", "go", "nim", "swift", "objc", "python", "ts",
         "java", "cs", "kt", "lisp"]
ALIAS = {"rs": "rust", "py": "python", "rust": "rust", "python": "python",
         "csharp": "cs", "kotlin": "kt", "ktjvm": "kt"}
PAT = [
    (re.compile(r"worktrees/(zig|rust|rs|c|cpp|odin|go|nim|swift|objc|python|py|ts)[-_/]"), None),
    (re.compile(r"/work/vitals/(rust|c|cpp|odin|go|nim|swift|objc|python|ts)/"), None),
    (re.compile(r"testlangs/(zig|rust|c|cpp|odin|go|nim|swift|objc|python|ts|java|csharp|kotlin|lisp)/"), None),
    (re.compile(r"(?<![\w-])(rust|c|cpp|odin|go|nim|swift|objc|python|ts|java|csharp|kotlin|lisp)/(src|tests?|Sources|Tests|internal|cmd|vitals_py|docs|README|Makefile|build|Cargo|Package|mk\.sh|build\.sh)"), None),
    (re.compile(r"/work/vitals-(rs|c|cpp|odin|go|nim|swift|objc|py|ts)\b"), None),
    (re.compile(r"\bvitals-(zig|rs|c|cpp|odin|go|nim|swift|objc|py|ts|java|cs|ktjvm|kt|lisp)\b"), None),
    # the new ports' scratch dirs (port brief: scratchpad/<dir>/ on the Mac,
    # ~/.cache/shootout-ports/<dir>/ on Linux)
    (re.compile(r"(?:scratchpad|shootout-ports)/(java|csharp|kotlin|lisp)/"), None),
    (re.compile(r"/work/vitals/(src|build\.zig)"), "zig"),
    (re.compile(r"worktrees/(zig)-"), None),
    (re.compile(r"\bzig build\b"), "zig"),
    (re.compile(r"\bcargo\b"), "rust"),
    (re.compile(r"\bswift build\b|\bswift test\b"), "swift"),
    (re.compile(r"\bgo (build|test|vet)\b"), "go"),
    (re.compile(r"\bnim c\b|\bnimble\b"), "nim"),
    (re.compile(r"\bodin (build|test|run|check)\b"), "odin"),
    (re.compile(r"\bbun (test|build|run)\b|\btsc\b"), "ts"),
    (re.compile(r"\bjavac\b"), "java"),
    (re.compile(r"\bdotnet\b"), "cs"),
    (re.compile(r"\bgradlew?\b"), "kt"),
    (re.compile(r"\bsbcl\b"), "lisp"),
]
CAP = 300.0


def port_votes(text):
    v = collections.Counter()
    for rx, fixed in PAT:
        for m in rx.finditer(text):
            p = fixed or m.group(1)
            v[ALIAS.get(p, p)] += 1
    return v


def ts(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00")).timestamp()


NOT_VITALS = re.compile(r"telemetry deep dive|AI token usage|agent-coord|macmon|host telemetry tool", re.I)
# agents that write the shootout site itself, not the ports
NOT_PORT_WORK = re.compile(r"^dev page|round-2 report", re.I)
# Work across every port (measuring all of them, auditing all at once) is
# nobody's port effort: it all goes to "shared".
SHARED_WORK = re.compile(r"re-measurement|shootout runtime measurement|hot-path methods across", re.I)


def phase_of(desc, prompt):
    d = desc.lower()
    if re.search(r"audit|bug hunt|map zig fix commits|diagnose|shootout", d):
        return "audit/QA"
    # leveling after the first versions: "Even out Go hot paths", "Swift: import,
    # export, TUI gaps", "Kotlin evenness fixes", "Frozen Rust port: create and level"
    if re.search(r"\bgaps?\b|even out|evenness|\blevel", d):
        return "fixes"
    if re.search(r"catch-up|catch up|bring c port up|port zig features to vitals-rs|finish go port", d):
        return "catch-up"
    if re.search(r"^zig (sensors|mouse|process scan|adaptive)|^btop-style|^implement fleet|own daemon", d):
        return "features"
    if re.search(r"fix|copy", d):
        return "fixes"
    if re.search(r"write|port|build|tui|collector|fork", d):
        return "first version"
    return "other"


def main():
    sess = sys.argv[1]
    files = sorted(glob.glob(os.path.join(sess, "subagents", "agent-*.jsonl")))
    agents = {}
    for f in files:
        aid = os.path.basename(f)[6:-6]
        meta = {}
        mp = f[:-6] + ".meta.json"
        if os.path.exists(mp):
            meta = json.load(open(mp))
        events = []
        for line in open(f, errors="replace"):
            try:
                events.append(json.loads(line))
            except ValueError:
                pass
        prompt = ""
        for e in events:
            if e.get("type") == "user":
                c = e["message"]["content"]
                prompt = c if isinstance(c, str) else " ".join(x.get("text", "") for x in c if isinstance(x, dict))
                break
        if NOT_VITALS.search(meta.get("description", "")) or NOT_PORT_WORK.search(meta.get("description", "")):
            continue
        agents[aid] = dict(meta=meta, events=events, prompt=prompt)
    # main port per agent: most votes over all its tool inputs + prompt
    rows = []
    for aid, a in agents.items():
        allv = port_votes(a["prompt"])
        msgs = []
        times = sorted(ts(e["timestamp"]) for e in a["events"] if e.get("timestamp"))
        for e in a["events"]:
            if e.get("type") != "assistant":
                continue
            m = e["message"]
            u = m.get("usage") or {}
            calls = [x for x in (m.get("content") or []) if isinstance(x, dict) and x.get("type") == "tool_use"]
            v = collections.Counter()
            for c in calls:
                v.update(port_votes(json.dumps(c.get("input", {}))))
            allv.update(v)
            msgs.append((v, len(calls), u, e.get("timestamp")))
        main_port = allv.most_common(1)[0][0] if allv else "shared"
        desc = a["meta"].get("description", "")
        ph = phase_of(desc, a["prompt"])
        par = a["meta"].get("parentAgentId")
        while ph != "audit/QA" and par in agents:
            ph = phase_of(agents[par]["meta"].get("description", ""), "")
            par = agents[par]["meta"].get("parentAgentId")
        # active time per message: gap from previous event, capped
        tl = {}
        prev = None
        for t in times:
            pass
        evt = [ts(e["timestamp"]) for e in a["events"] if e.get("timestamp")]
        evt.sort()
        active = sum(min(b - a_, CAP) for a_, b in zip(evt, evt[1:]))
        span = (evt[-1] - evt[0]) if len(evt) > 1 else 0
        tot_calls = sum(n for _, n, _, _ in msgs) or 1
        for v, n, u, t in msgs:
            port = "shared" if SHARED_WORK.search(desc) else (v.most_common(1)[0][0] if v else main_port)
            out = u.get("output_tokens", 0) or 0
            inp = (u.get("input_tokens", 0) or 0) + (u.get("cache_creation_input_tokens", 0) or 0) + (u.get("cache_read_input_tokens", 0) or 0)
            rows.append(dict(agent=aid, desc=desc, phase=ph, port=port, calls=n, out=out, inp=inp,
                             active=active * (n / tot_calls) if tot_calls else 0, span=span,
                             depth=a["meta"].get("spawnDepth", 1)))
    agg = collections.defaultdict(lambda: collections.Counter())
    agents_per = collections.defaultdict(set)
    for r in rows:
        k = (r["port"], r["phase"])
        agg[k]["calls"] += r["calls"]; agg[k]["out"] += r["out"]; agg[k]["inp"] += r["inp"]; agg[k]["active"] += r["active"]
        agents_per[k].add(r["agent"])
    phases = ["first version", "features", "catch-up", "fixes", "audit/QA", "other"]
    out = []
    for p in PORTS + ["shared"]:
        tot = collections.Counter()
        line = {"port": p}
        for ph in phases:
            c = agg.get((p, ph), collections.Counter())
            line[ph + " calls"] = c["calls"]; line[ph + " active_h"] = round(c["active"] / 3600, 2)
            tot.update(c)
        line.update({"total calls": tot["calls"], "total active_h": round(tot["active"] / 3600, 2),
                     "output Mtok": round(tot["out"] / 1e6, 2), "processed Mtok": round(tot["inp"] / 1e6, 1),
                     "agents": len(set().union(*[agents_per.get((p, ph), set()) for ph in phases]))})
        out.append(line)
    keys = list(out[0].keys())
    if "--csv" in sys.argv:
        import csv
        with open(sys.argv[sys.argv.index("--csv") + 1], "w", newline="") as fh:
            w = csv.DictWriter(fh, keys); w.writeheader(); w.writerows(out)
    print("\t".join(keys))
    for l in out:
        print("\t".join(str(l[k]) for k in keys))
    mc = mo = mi = 0; mt = []
    for line in open(sess + ".jsonl", errors="replace"):
        try: e = json.loads(line)
        except ValueError: continue
        if e.get("timestamp"): mt.append(ts(e["timestamp"]))
        if e.get("type") == "assistant":
            m = e["message"]; u = m.get("usage") or {}
            mc += sum(1 for x in (m.get("content") or []) if isinstance(x, dict) and x.get("type") == "tool_use")
            mo += u.get("output_tokens", 0) or 0
            mi += (u.get("input_tokens", 0) or 0) + (u.get("cache_creation_input_tokens", 0) or 0) + (u.get("cache_read_input_tokens", 0) or 0)
    mt.sort(); mact = sum(min(b - a_, CAP) for a_, b in zip(mt, mt[1:]))
    print(f"coordinator (main session): {mc} calls, {mact/3600:.2f} active h, {mo/1e6:.2f} M output tok, {mi/1e6:.1f} M processed tok, span {(mt[-1]-mt[0])/3600:.1f} h")
    print(f"\n{len(agents)} agent logs, {sum(r['calls'] for r in rows)} tool calls")


if __name__ == "__main__":
    main()
