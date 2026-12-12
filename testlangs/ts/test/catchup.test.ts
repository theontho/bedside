// Tests for the behaviours ported from Zig main after 8ac1005 (fix-ups,
// process and sensors boxes, mouse and touch). Each mirrors a Zig test.
import { test, expect } from "bun:test";
import * as fs from "node:fs";
import * as net from "node:net";
import * as os from "node:os";
import { splitArgs, UnknownOption } from "../src/args.ts";
import * as btop from "../src/btop.ts";
import * as config from "../src/config.ts";
import { Daemon, MAX_CLIENTS, MAX_OUT, MAX_REQ } from "../src/daemon.ts";
import * as fleet from "../src/fleet.ts";
import * as fsm from "../src/fs.ts";
import * as jobsview from "../src/jobsview.ts";
import * as pbox from "../src/panels.ts";
import * as procs from "../src/procs.ts";
import * as proto from "../src/proto.ts";
import { jobRows } from "../src/report.ts";
import * as sensors from "../src/sensors.ts";
import * as sys from "../src/sys.ts";
import * as term from "../src/term.ts";
import * as tui from "../src/tui.ts";

const enc = (s: string) => new Uint8Array(Buffer.from(s, "latin1"));

// ---------------------------------------------------------------- CLI

test("the command is found after options", () => {
  expect(splitArgs(["--data", "D", "daemon"])).toEqual(["daemon"]);
  expect(splitArgs(["--config=X", "status"])[0]).toBe("status");
  expect(splitArgs(["import-host-telemetry", "--data", "D", "DIR"])).toEqual(["import-host-telemetry", "DIR"]);
  expect(splitArgs(["--data", "D", "import-host-telemetry", "DIR"])).toEqual(["import-host-telemetry", "DIR"]);
  expect(splitArgs(["--dump", "80x24", "--host", "h"])).toEqual([]);
  expect(splitArgs(["--keys", "o", "--scroll", "3", "--no-mouse"])).toEqual([]);
  let idx = -1;
  try {
    splitArgs(["status", "--nope"]);
  } catch (e) {
    if (e instanceof UnknownOption) idx = e.index;
  }
  expect(idx).toBe(1);
});

test("parseDumpSize", () => {
  expect(tui.parseDumpSize("120x40")).toEqual([120, 40]);
  expect(tui.parseDumpSize("0x0")).toEqual([0, 0]);
  for (const b of ["x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001"]) expect(tui.parseDumpSize(b)).toBeNull();
});

test("a jobs reply that is not a JSON object is Corrupt", () => {
  for (const t of ["[]", "1", "null", "\"x\"", "{", ""]) expect(() => jobRows(t, null)).toThrow("Corrupt");
  expect(jobRows('{"live":[],"done":[{"label":"a","wall":10}]}', null).length).toBe(1);
});

test("queries are checked before any allocation", () => {
  expect(() => proto.checkQuery(-(1n << 62n) - 1n, 0n, 1, [])).toThrow("BadRange");
  expect(() => proto.checkQuery(0n, 1_000_000n, 1, [])).toThrow("BadRange");
  expect(() => proto.checkQuery(0n, 200_000n, 1, ["a", "b", "c", "d", "e", "f"])).toThrow("TooLarge");
  proto.checkQuery(0n, 3600n, 1, ["cpu"]);
});

// ---------------------------------------------------------------- fs labels

test("label suffixes always fit and number in order", () => {
  const long = "x".repeat(80);
  expect(fsm.suffixed(long, 2)).toBe("x".repeat(78) + "-2");
  expect(Buffer.byteLength(fsm.suffixed(long, 123))).toBe(80);
  expect(fsm.suffixed("data", 3)).toBe("data-3");
});

test("disk lists hold more than a dozen disks", () => {
  const out: string[] = [];
  for (let i = 0; i < 40; i++) fsm.appendDisk(out, `nvme${i}n1`);
  fsm.appendDisk(out, "nvme3n1");
  expect(out.length).toBe(40);
  expect(out.join(",").endsWith(",nvme39n1")).toBe(true);
});

test("udev records past 4 KiB and long pool names still match", () => {
  let rec = "";
  for (let i = 0; i < 120; i++) rec += `S:disk/by-id/wwn-0x5000c500${String(i).padStart(8, "0")}-part1\n`;
  rec += "E:ID_FS_TYPE=zfs_member\n";
  const pool = "p".repeat(200);
  rec += `E:ID_FS_LABEL=${pool}\n`;
  expect(rec.length > 4096).toBe(true);
  expect(fsm.zfsMemberOf(rec, pool)).toBe(true);
  expect(fsm.zfsMemberOf(rec, "p")).toBe(false);
  expect(fsm.zfsMemberOf("E:ID_FS_LABEL=tank\n", "tank")).toBe(false);
});

test("mount paths over 1024 bytes are skipped, not cut", () => {
  expect(fsm.unescape("/mnt/a\\040b")).toBe("/mnt/a b");
  expect(fsm.unescape("/" + "a".repeat(1024))).toBeNull();
  expect(fsm.unescape("/" + "a".repeat(1023))).not.toBeNull();
});

// ---------------------------------------------------------------- processes and sensors

test("process rows round trip; scanner sees this process", () => {
  const sc = new procs.Scanner();
  try {
    sc.scan(sys.monoNs(), null);
    const b = new (require("../src/codec.ts").Buf)(4096);
    sc.write(b, procs.Key.mem, 500, true);
    const r = procs.parse(sys.zdec(b.toBytes()), 500);
    expect(r.hdr.procs).toBeGreaterThan(1);
    expect(r.rows.length).toBeGreaterThan(0);
    expect(r.hdr.keys[procs.Key.cpu]).toBe(true);
    expect(r.rows.some((x) => x.pid === process.pid)).toBe(true);
  } finally {
    sc.close();
  }
});

test("sensor rows: format, parse, battery", () => {
  expect(sensors.row("cpu", "k10temp Tctl", "C", 71.5, 95)).toBe("cpu\tk10temp Tctl\tC\t71.50\t95.00\n");
  expect(sensors.row("voltage", "in0", "V", 1.2184, null)).toBe("voltage\tin0\tV\t1.218\n");
  expect(sensors.row("fans", "fan1", "rpm", null, 2000)).toBe("");
  const e = sensors.parse("t=1\n\nfans\tFan 1\trpm\t1200\t5000\nbattery\tState\t\tcharging\n", 10);
  expect(e.length).toBe(2);
  expect(e[0]!.max).toBe(5000);
  expect(e[1]!.value).toBeNull();
  expect(e[1]!.text).toBe("charging");
  const b = sensors.parseUevent("POWER_SUPPLY_STATUS=Discharging\nPOWER_SUPPLY_CAPACITY=80\nPOWER_SUPPLY_ENERGY_NOW=40000000\nPOWER_SUPPLY_ENERGY_FULL=50000000\nPOWER_SUPPLY_ENERGY_FULL_DESIGN=60000000\nPOWER_SUPPLY_POWER_NOW=10000000\n");
  expect(b.state).toBe("discharging");
  expect(b.watts).toBe(-10);
  expect(b.minutes).toBe(240);
  expect(Math.round(b.health!)).toBe(83);
  expect(sensors.hwmonFile("temp3_input")).toEqual({ kind: sensors.Kind.temp, n: 3 });
  expect(sensors.hwmonFile("power1_average")).toEqual({ kind: sensors.Kind.power, n: 1 });
  expect(sensors.hwmonFile("temp1_average")).toBeNull();
  expect(sensors.hwmonFile("temp_input")).toBeNull();
});

test("command line tail drops the program path", () => {
  expect(pbox.argsTail("bun", "/opt/bin/bun --x 1")).toBe("--x 1");
  expect(pbox.argsTail("corespotlightd", "/System/Library/corespotlightd")).toBe("");
  expect(pbox.argsTail("2.1.337", "claude --flag")).toBe("claude --flag");
  expect(pbox.argsTail("MainThread", "/usr/bin/node a.js")).toBe("node a.js");
  expect(pbox.argsTail("identityservice", "/System/x/identityservicesd -l")).toBe("-l");
  expect(pbox.argsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu")).toBe("--type=gpu");
});

test("sort keys: only offered keys respond", () => {
  const info = new tui.Info();
  info.setStr("host=x\nprocs=cpu,mem,disk,energy\n");
  const st = new pbox.State();
  expect(st.onKey(0x6d, info)).toBe(true);
  expect(st.key).toBe(procs.Key.mem);
  expect(st.onKey(0x6e, info)).toBe(false);
  expect(st.key).toBe(procs.Key.mem);
  expect(st.onKey(0x78, info)).toBe(false);
  info.setStr("host=x\n");
  expect(st.onKey(0x63, info)).toBe(false);
  expect(pbox.supportsProcs(info) || pbox.supportsSensors(info)).toBe(false);
});

test("requests reach only daemons that offer them", () => {
  const sent: Uint8Array[] = [];
  const cn = { send: (b: Uint8Array) => void sent.push(b.slice()) };
  const st = new pbox.State();
  st.want_procs = true;
  st.want_sensors = true;
  const info = new tui.Info();
  info.setStr("host=x\nproto=1\n");
  st.maybeRequest(cn, info, 1);
  expect(sent.length).toBe(0);
  info.setStr("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n");
  st.onKey(0x6d, info);
  st.maybeRequest(cn, info, 1);
  expect(sent.length).toBe(2);
  expect(sent[0]![4]).toBe(0x70);
  expect(sent[0]![5]).toBe(procs.Key.mem);
  expect(sent[0]![6]! | (sent[0]![7]! << 8)).toBeGreaterThanOrEqual(40);
  expect(sent[1]![4]).toBe(0x6e);
  st.onProcs("sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n");
  expect(st.nrows).toBe(1);
  expect(st.rows[0]!.name).toBe("init");
  expect(st.rows[0]!.mem).toBe(4096);
  expect(st.rows[0]!.rd).toBeNull();
  // within the interval nothing is asked again
  st.maybeRequest(cn, info, 2);
  expect(sent.length).toBe(2);
});

// ---------------------------------------------------------------- layouts

test("plan: boxes tile the screen with the process and sensors boxes", () => {
  const sizes = [
    [200, 55], [160, 50], [120, 40], [80, 30], [40, 60], [60, 40], [100, 24], [150, 24], [200, 10], [160, 12], [120, 16], [60, 20], [24, 50], [34, 40], [30, 12],
  ] as const;
  for (const [w, h] of sizes) {
    for (const o0 of [{ has_power: true, procs: true, sensors: true }, { procs: true }, { has_power: true, sensors: true }]) {
      for (const flip of [false, true]) {
        const p = btop.planWith(w, h, { ...o0, flip });
        const cover = new Uint8Array(w * p.footer_y);
        for (const r of [p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors]) {
          if (r.h === 0 || r.w === 0) continue;
          expect(r.w >= 4 && r.h >= 3).toBe(true);
          expect(r.x + r.w <= w && r.y + r.h <= p.footer_y).toBe(true);
          for (let y = r.y; y < r.y + r.h; y++) for (let x = r.x; x < r.x + r.w; x++) cover[y * w + x]!++;
        }
        for (const c of cover) expect(c).toBe(1);
        const on = p.procs.h > 0 || p.sensors.h > 0;
        if (p.kind === "wide") expect(on).toBe(!flip);
        else if (p.kind === "medium") expect(on).toBe(flip);
        else if (flip) expect(on).toBe(false);
      }
    }
  }
  expect(btop.planWith(60, 40, { has_power: true, procs: true, sensors: true }).procs.h).toBeGreaterThanOrEqual(6);
  const sp = btop.planWith(200, 14, { has_power: true, procs: true, sensors: true });
  expect(sp.procs.h > 0 && sp.sensors.h > 0).toBe(true);
});

test("fleet scroll math: every host reachable, cards never squeezed", () => {
  const sizes = [[40, 80], [80, 24], [120, 40], [200, 60], [50, 100], [60, 40], [100, 10], [30, 5]] as const;
  for (const n of [1, 16, 40, 100]) {
    for (const [w, h] of sizes) {
      const g0 = fleet.gridFor(w, h, n, 0);
      expect(g0.vis >= 1 && g0.vis <= g0.rows).toBe(true);
      let sum = 0;
      for (let r = 0; r < g0.vis; r++) sum += g0.rowH(r);
      expect(sum).toBe(g0.avail);
      if (g0.scrolls()) {
        if (g0.avail >= fleet.CARD_MIN) expect(g0.rowH(g0.vis - 1)).toBeGreaterThanOrEqual(fleet.CARD_MIN);
        expect(g0.footer).toBe(true);
        const ge = fleet.gridFor(w, h, n, 1 << 20);
        expect(ge.first).toBe(ge.rows - ge.vis);
        expect(ge.below(n)).toBe(0);
      }
    }
  }
  const g = fleet.gridFor(80, 24, 100, 0);
  expect(g.cols).toBe(1);
  expect(g.vis).toBe(4);
  expect(fleet.gridFor(80, 24, 100, 99).first).toBe(96);
  expect(fleet.gridFor(200, 60, 100, 0).cols).toBe(2);
});

// ---------------------------------------------------------------- keys and mouse

test("escape sequences are parsed whole", () => {
  const k = (s: string) => tui.parseKey(enc(s));
  expect(k("\x1bOQ").key).toEqual({ t: "ss3", f: 0x51 });
  expect(k("\x1bOQq").len).toBe(3);
  const sr = k("\x1b[1;2Cx");
  expect(sr.len).toBe(6);
  expect(sr.key).toEqual({ t: "csi", params: "1;2", final: 0x43 });
  expect(k("\x1b[15~").len).toBe(5);
  expect(k("\x1b[1;").key.t).toBe("incomplete");
  expect(k("\x1bO").key.t).toBe("incomplete");
  expect(k("\x1bq").len).toBe(2);
  expect(k("\x1b\x1b[C").len).toBe(1);
  expect(k("q").key).toEqual({ t: "byte", b: 0x71 });
});

test("mouse reports: SGR and legacy, releases, big coordinates", () => {
  const m = (s: string) => {
    const r = tui.parseKey(enc(s));
    return r.key.t === "mouse" ? r.key.m : null;
  };
  const p = tui.parseKey(enc("\x1b[<0;12;5Mq"));
  expect(p.len).toBe(10);
  expect(m("\x1b[<0;12;5M")).toEqual({ ev: "press", button: 0, x: 11, y: 4 });
  expect(m("\x1b[<0;12;5m")).toEqual({ ev: "release", button: 0, x: 11, y: 4 });
  expect(m("\x1b[<64;1;1M")!.ev).toBe("wheel_up");
  expect(m("\x1b[<65;1;1M")!.ev).toBe("wheel_down");
  expect(m("\x1b[<69;1;1M")!.ev).toBe("wheel_down");
  expect(m("\x1b[<32;3;8M")).toEqual({ ev: "drag", button: 0, x: 2, y: 7 });
  expect(m("\x1b[<2;3;8m")!.ev).toBe("release");
  expect(m("\x1b[<0;300;250M")).toEqual({ ev: "press", button: 0, x: 299, y: 249 });
  for (const b of ["\x1b[<0;1M", "\x1b[<0;1;2;3M", "\x1b[<;1;1M", "\x1b[<99999999999;1;1M"]) {
    const r = tui.parseKey(enc(b));
    expect(r.key.t).toBe("ignored");
    expect(r.len).toBe(b.length);
  }
  expect(tui.parseKey(enc("\x1b[<0;12")).key.t).toBe("incomplete");
  const x = tui.parseKey(enc("\x1b[M" + String.fromCharCode(32, 42, 37) + "z"));
  expect(x.len).toBe(6);
  expect(m("\x1b[M" + String.fromCharCode(32, 42, 37))).toEqual({ ev: "press", button: 0, x: 9, y: 4 });
  expect(m("\x1b[M" + String.fromCharCode(35, 33, 33))!.ev).toBe("release");
  expect(m("\x1b[M" + String.fromCharCode(97, 33, 33))!.ev).toBe("wheel_down");
  expect(tui.parseKey(enc("\x1b[M ")).key.t).toBe("incomplete");
  expect(tui.parseKey(enc("\x1b[M")).key.t).toBe("incomplete");
});

test("hint line: clickable hints, pinned scroll counts", () => {
  const s = new term.Screen();
  s.resize(30, 1);
  s.clear();
  const hits = new tui.Hits();
  const segs: tui.Hint[] = [{ t: "q quits" }, { t: "b classic", act: { key: 0x62 } }, { t: "p privacy", act: { key: 0x70 } }, { t: "▼ 5 more", act: { nav: "page_down" } }];
  tui.hintLine(s, 0, 30, segs, 3, hits);
  const line = Array.from(s.ch.subarray(0, 30), (c) => String.fromCodePoint(c)).join("");
  expect(line.endsWith("▼ 5 more")).toBe(true);
  expect(line.startsWith("q quits · b classic   ▼")).toBe(true);
  expect(hits.has({ key: 0x70 })).toBe(false);
  expect(hits.at(10, 0)).toEqual({ key: 0x62 });
  expect(hits.at(29, 0)).toEqual({ nav: "page_down" });
  expect(hits.at(0, 0)).toBeNull();
  const h2 = new tui.Hits();
  h2.dy = 10;
  h2.clip_h = 5;
  expect(h2.add(0, 8, 10, 4, { procs: true })).toBe(true);
  expect(h2.add(0, 20, 10, 4, { key: 0x63 })).toBe(false);
  expect(h2.n).toBe(1);
  expect(h2.at(3, 1)).toEqual({ procs: true });
  expect(h2.at(3, 2)).toBeNull();
});

test("terminal modes: mouse on only on a terminal, always off on leave", () => {
  const dir = fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-term-`);
  const path = `${dir}/out`;
  const fd = fs.openSync(path, "w+");
  try {
    const t = new term.Term();
    t.fdOut = fd;
    t.rawIn = false;
    t.mouse = true;
    const read = () => {
      const s = fs.readFileSync(path, "latin1");
      fs.ftruncateSync(fd, 0);
      return s;
    };
    const pos0 = () => fs.writeSync(fd, "", 0);
    pos0();
    t.enterTty(true);
    expect(read()).toBe(term.SCREEN_ON + term.MOUSE_ON);
    t.leave();
    expect(fs.readFileSync(path, "latin1").endsWith(term.MOUSE_OFF + term.SCREEN_OFF)).toBe(true);
    read();
    t.leave(); // a second leave writes nothing
    expect(read()).toBe("");
    t.enterTty(false);
    t.leave();
    expect(fs.readFileSync(path, "latin1").includes("\x1b[?1000h")).toBe(false);
    t.mouse = false;
    t.enterTty(true);
    expect(t.mouseActive).toBe(false);
    t.leave();
  } finally {
    fs.closeSync(fd);
    fs.rmSync(dir, { recursive: true, force: true });
  }
});

// ---------------------------------------------------------------- the TUI with fake data

function fakeApp(): tui.App {
  const cfg = config.defaults();
  const app = new tui.App(cfg);
  app.hosts.push({ name: "local", addr: "/nonexistent-vitals-ts" });
  app.info.setStr("host=gpu-box\nos=linux\ncpu=Ryzen 5 5600X\ncores=12\ninterval=1\nprocs=cpu,mem,disk,energy\nsensors=1\n");
  app.haveData = true;
  app.loaded = 0;
  let p = "sort=cpu\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=37\nwindow=2.00\n\n";
  for (let i = 0; i < 60; i++) p += `${1000 + i}\tsecretuser\t${99 - i}.5\t${(60 - i) * 1048576}\t${i * 4096}\t${i * 512}\t-\t-\t${i % 7}.25\tsshd-session\t/usr/sbin/sshd-session --token=hunter2 -D\n`;
  app.pv.onProcs(p);
  app.pv.onSensors("t=1\n\ncpu\tk10temp Tctl\tC\t71.50\t95\nfans\tnct6798 fan2\trpm\t1203\t2400\n");
  return app;
}

function row(s: term.Screen, y: number): string {
  return Array.from(s.ch.subarray(y * s.w, (y + 1) * s.w), (c) => String.fromCodePoint(c)).join("");
}
function screenHas(s: term.Screen, t: string): boolean {
  for (let y = 0; y < s.h; y++) if (row(s, y).includes(t)) return true;
  return false;
}
async function keys(app: tui.App, s: string): Promise<boolean> {
  return app.onKeys(enc(s));
}
async function click(app: tui.App, x: number, y: number): Promise<boolean> {
  let c = await keys(app, `\x1b[<0;${x + 1};${y + 1}M`);
  c = (await keys(app, `\x1b[<0;${x + 1};${y + 1}m`)) || c;
  app.draw();
  return c;
}
function hitOf(app: tui.App, a: tui.Act): tui.Hit | null {
  for (const h of app.hits.items) if (tui.actEq(h.act, a)) return h;
  return null;
}

test("btop layout with panels stays inside its boxes; privacy hides owners, args, names", async () => {
  const app = fakeApp();
  const sizes = [[200, 55], [160, 50], [120, 40], [80, 30], [40, 60], [60, 40], [100, 24], [150, 24], [200, 10], [16, 30], [30, 12], [120, 4]] as const;
  for (const flip of [false, true]) {
    app.panels_flip = flip;
    for (const [w, h] of sizes) {
      app.scr.resize(w, h);
      app.vscroll = 0;
      for (;;) {
        app.scr.clipped = 0;
        app.draw();
        expect(app.scr.clipped).toBe(0);
        if (app.vscroll >= app.vmax) break;
        app.vscroll = Math.min(app.vscroll + 3, app.vmax);
      }
    }
  }
  app.panels_flip = false;
  app.scr.resize(200, 55);
  app.draw();
  expect(screenHas(app.scr, "c cpu")).toBe(true);
  expect(screenHas(app.scr, "e energy")).toBe(true);
  expect(screenHas(app.scr, "n net")).toBe(false);
  expect(screenHas(app.scr, "W est")).toBe(true);
  expect(screenHas(app.scr, "37 other users")).toBe(true);
  expect(screenHas(app.scr, "secretus")).toBe(true);
  expect(screenHas(app.scr, "--token")).toBe(true);
  const priv0 = tui.privacy;
  try {
    for (let lvl = 1; lvl <= 2; lvl++) {
      await keys(app, "p");
      app.draw();
      expect(screenHas(app.scr, "secretus")).toBe(false);
      expect(screenHas(app.scr, "--token")).toBe(false);
      if (lvl === 2) expect(screenHas(app.scr, "sshd")).toBe(false);
    }
  } finally {
    while (tui.privacy !== priv0) await keys(app, "p");
  }
});

test("F1, F2 and modified arrows are not read as their bytes; split sequences join", async () => {
  const app = fakeApp();
  app.hosts.push({ name: "two", addr: "/nonexistent-2" }, { name: "five", addr: "/nonexistent-5" });
  const priv0 = tui.privacy;
  for (const seq of ["\x1bOP", "\x1bOQ", "\x1bOS", "\x1b[1;2C", "\x1b[1;5C", "\x1b[15~", "\x1b[2~", "\x1b[1;2D"]) {
    await keys(app, seq);
    expect(tui.privacy).toBe(priv0);
    expect(app.hostI).toBe(0);
    expect(app.mode).toBe(0);
    expect(app.netSync).toBe(false);
  }
  await keys(app, "\x1b[1;");
  await keys(app, "2Q");
  expect(tui.privacy).toBe(priv0);
  await keys(app, "\x1b[D");
  expect(app.mode).toBe(1);
  app.mode = 0;
  await keys(app, "\x1bOD");
  expect(app.mode).toBe(1);
});

test("mouse reports never act as keys, split or in bursts", async () => {
  const app = fakeApp();
  app.hosts.push({ name: "two", addr: "/nonexistent-2" });
  app.scr.resize(120, 40);
  app.draw();
  const priv0 = tui.privacy;
  const rep = "\x1b[<65;21;13M";
  for (let cut = 1; cut < rep.length; cut++) {
    await keys(app, rep.slice(0, cut));
    await keys(app, rep.slice(cut));
    expect(app.keyPend.length).toBe(0);
  }
  const leg = "\x1b[Mq2p";
  for (let cut = 1; cut < leg.length; cut++) {
    await keys(app, leg.slice(0, cut));
    await keys(app, leg.slice(cut));
  }
  let burst = "";
  while (burst.length + rep.length <= tui.READ_MAX) burst += rep;
  burst = burst.padEnd(tui.READ_MAX, "x");
  burst = burst.slice(0, tui.READ_MAX - 1) + "\x1b";
  await keys(app, burst);
  expect(app.keyPend.length).toBe(1);
  await keys(app, rep.slice(1));
  expect(app.keyPend.length).toBe(0);
  expect(tui.privacy).toBe(priv0);
  expect(app.hostI).toBe(0);
  // a typed ESC is dropped when the next key comes later: that key works
  await keys(app, "\x1b");
  expect(app.keyPend.length).toBe(1);
  app.keyPendNs -= 2 * tui.ESC_JOIN_NS;
  await keys(app, "p");
  expect(tui.privacy).toBe((priv0 + 1) % 3);
  while (tui.privacy !== priv0) await keys(app, "p");
});

test("clicks: sort tags, footer keys, nothing else; drags do not click", async () => {
  const app = fakeApp();
  const priv0 = tui.privacy;
  app.scr.resize(200, 55);
  app.draw();
  const m = hitOf(app, { key: 0x6d })!;
  expect(m).not.toBeNull();
  expect(m.y < app.scr.h - 1).toBe(true);
  expect(await click(app, m.x + 1, m.y)).toBe(true);
  expect(app.pv.key).toBe(procs.Key.mem);
  const ph = hitOf(app, { key: 0x70 })!;
  expect(ph.y).toBe(app.scr.h - 1);
  expect(await click(app, ph.x, ph.y)).toBe(true);
  expect(tui.privacy).toBe((priv0 + 1) % 3);
  const bh = hitOf(app, { key: 0x62 })!;
  await keys(app, "\x1b[<0;1;1M");
  await keys(app, `\x1b[<0;${bh.x + 1};${bh.y + 1}M\x1b[<32;${bh.x + 1};${bh.y}M\x1b[<0;${bh.x + 1};${bh.y + 1}m`);
  expect(app.style).toBe("btop");
  await keys(app, `\x1b[<0;${bh.x + 1};${bh.y + 1}M\x1b[<0;${ph.x + 1};${ph.y + 1}m`);
  expect(app.style).toBe("btop");
  expect(await click(app, bh.x, bh.y)).toBe(true);
  expect(app.style).toBe("classic");
  expect(await click(app, 0, app.scr.h - 1)).toBe(false);
  expect(await click(app, Math.floor(app.scr.w / 2), Math.floor(app.scr.h / 2))).toBe(false);
  while (tui.privacy !== priv0) await keys(app, "p");
});

test("scrolling back stops at the longest retention", async () => {
  const app = fakeApp();
  app.mode = 4;
  for (let i = 0; i < 1000; i++) await keys(app, "h");
  expect(app.offset).toBe(app.cfg.tiers.m15.retention);
  await keys(app, "l");
  expect(app.offset < app.cfg.tiers.m15.retention).toBe(true);
  for (let i = 0; i < 1000; i++) await keys(app, "l");
  expect(app.offset).toBe(0);
});

test("host view: a narrow window too short for every box scrolls the page", async () => {
  const app = fakeApp();
  app.dir.reset(2);
  app.dir.set(0, "p.pkg", 10);
  app.dir.set(1, "cpu", 10);
  for (const [w, h] of [[40, 80], [50, 100], [200, 55], [120, 40], [100, 30]] as const) {
    app.scr.resize(w, h);
    app.draw();
    expect(app.vmax).toBe(0);
    expect(await keys(app, "\x1b[H")).toBe(false);
    expect(await keys(app, "\x1b[1;2B")).toBe(false);
  }
  app.scr.resize(60, 40);
  app.vscroll = 0;
  app.draw();
  expect(app.vmax).toBeGreaterThan(0);
  expect(app.vpage).toBe(39);
  expect(row(app.scr, 39).includes("▼") && !row(app.scr, 39).includes("▲")).toBe(true);
  expect(await keys(app, "\x1b[<65;5;3M")).toBe(true);
  expect(app.vscroll).toBe(3);
  expect(await keys(app, "\x1b[<64;5;3M")).toBe(true);
  expect(app.vscroll).toBe(0);
  expect(await keys(app, "\x1b[<64;5;3M")).toBe(false);
  await keys(app, "\x1b[F");
  expect(app.vscroll).toBe(app.vmax);
  app.draw();
  expect(row(app.scr, 39).includes("▲") && !row(app.scr, 39).includes("▼")).toBe(true);
  await keys(app, "\x1b[H");
  expect(app.vscroll).toBe(0);
  await keys(app, "\x1b[1;2B");
  expect(app.vscroll).toBe(1);
  await keys(app, "\x1b[6;2~");
  expect(app.vscroll).toBe(Math.min(1 + 38, app.vmax));
  await keys(app, "\x1b[H");
  app.draw();
  expect(app.procs_on_screen).toBe(false);
  await keys(app, "\x1b[B");
  expect(app.vscroll).toBe(1);
  expect(app.pv.scroll).toBe(0);
  await keys(app, "\x1b[F");
  app.draw();
  expect(app.procs_on_screen).toBe(true);
  const pr = hitOf(app, { procs: true })!;
  expect(await keys(app, `\x1b[<65;${pr.x + 3};${pr.y + 2}M`)).toBe(true);
  expect(app.pv.scroll).toBe(3);
  expect(app.vscroll).toBe(app.vmax);
  await keys(app, "\x1b[B");
  expect(app.pv.scroll).toBe(4);
  await keys(app, "\x1b[A\x1b[A\x1b[A\x1b[A");
  expect(app.pv.scroll).toBe(0);
  expect(app.vscroll).toBe(app.vmax);
  await keys(app, "\x1b[A");
  expect(app.vscroll).toBe(app.vmax - 1);
  await keys(app, "\x1b[H");
  app.draw();
  expect(hitOf(app, { key: 0x6d })).toBeNull();
});

test("fleet: wheel and keys scroll by rows, a click on a card opens that host", async () => {
  const app = fakeApp();
  for (let i = 1; i < 30; i++) app.hosts.push({ name: `h${i}`, addr: "/nonexistent-h" });
  const f = new fleet.Fleet(app.hosts);
  app.fleet = f;
  app.showFleet = true;
  app.scr.resize(80, 24);
  app.draw();
  expect(f.grid.scrolls()).toBe(true);
  await keys(app, "\x1b[<65;10;10M");
  expect(f.scroll).toBe(1);
  await keys(app, "\x1b[B");
  expect(f.scroll).toBe(2);
  await keys(app, "\x1b[6~");
  expect(f.scroll).toBe(2 + f.grid.vis - 1);
  await keys(app, "\x1b[F");
  expect(f.scroll).toBe(f.grid.maxFirst());
  expect(await keys(app, "\x1b[<65;10;10M")).toBe(false);
  await keys(app, "\x1b[H");
  expect(f.scroll).toBe(0);
  const rh = f.grid.rowH(0);
  await keys(app, `\x1b[<0;5;${rh + 2}M\x1b[<32;5;2M\x1b[<0;5;2m`);
  expect(f.scroll).toBe(1);
  expect(app.showFleet).toBe(true);
  app.draw();
  const more = hitOf(app, { nav: "page_down" })!;
  expect(await click(app, more.x, more.y)).toBe(true);
  expect(f.scroll).toBe(1 + f.grid.vis - 1);
  await keys(app, "\x1b[F");
  app.draw();
  const last = app.hosts.length - 1;
  const card = hitOf(app, { host: last })!;
  // opening the host connects (to a socket that accepts and says nothing;
  // bun test fails a test on any refused unix-socket connect, even handled)
  const dir = fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-fleet-`);
  const srv = net.createServer(() => {});
  await new Promise<void>((r) => srv.listen(`${dir}/s.sock`, () => r()));
  app.hosts[last]!.addr = `${dir}/s.sock`;
  try {
    const opened = click(app, card.x + 2, card.y + 1);
    for (let i = 0; i < 100 && app.conn === null; i++) await sys.sleepMs(20);
    expect(app.showFleet).toBe(false);
    expect(app.hostI).toBe(last);
    app.conn?.close();
    await opened;
  } finally {
    f.close();
    srv.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}, 20000);

test("after a reconnect the status says so until data arrives", async () => {
  const dir = fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-stall-`);
  const path = `${dir}/s.sock`;
  const srv = net.createServer(() => {});
  await new Promise<void>((r) => srv.listen(path, () => r()));
  const app = fakeApp();
  try {
    app.hosts[0]!.addr = path;
    app.loaded = 0;
    app.haveData = true;
    app.status = "daemon connection went silent; reconnecting in 1s (r now)";
    const p = app.connectHost();
    for (let i = 0; i < 100 && app.conn === null; i++) await sys.sleepMs(20);
    expect(app.conn).not.toBeNull();
    expect(app.status.includes("waiting for data")).toBe(true);
    const live = new Uint8Array(10);
    new DataView(live.buffer).setBigInt64(0, 1_800_000_000n, true);
    app.onLive(live);
    expect(app.status.length).toBe(0);
    await p;
    app.setStatus("x");
    app.loaded = 1;
    app.conn?.close();
    app.conn = null;
    const p2 = app.connectHost();
    for (let i = 0; i < 100 && app.conn === null; i++) await sys.sleepMs(20);
    expect(app.status.length).toBe(0);
    await p2;
  } finally {
    app.conn?.close();
    srv.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
}, 20000);

// ---------------------------------------------------------------- daemon limits

function tmpDaemon(): { d: Daemon; dir: string } {
  const dir = fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-dmn-`);
  const cfg = config.defaults();
  cfg.data_dir = dir;
  cfg.socket = `${dir}/sock`;
  return { d: new Daemon(cfg), dir };
}

test("the daemon evicts the longest-idle client at 64 and closes idle ones", () => {
  const { d, dir } = tmpDaemon();
  try {
    const socks: net.Socket[] = [];
    const mk = () => {
      const s = new net.Socket();
      socks.push(s);
      return s;
    };
    for (let i = 0; i < MAX_CLIENTS; i++) expect(d.addClient(mk(), false, 1000 + i)).toBe(true);
    // all slots taken: the oldest idle (the first) makes room
    expect(d.addClient(mk(), false, 5000)).toBe(true);
    expect(socks[0]!.destroyed).toBe(true);
    expect(socks[1]!.destroyed).toBe(false);
    // every client subscribed: refused
    for (const c of d.clients) c.subscribed = true;
    expect(d.addClient(mk(), false, 6000)).toBe(false);
    for (const c of d.clients) c.subscribed = false;
    d.sweepIdle(1000 + 30e9 + 10);
    expect(socks[5]!.destroyed).toBe(true);
    expect(socks[socks.length - 2]!.destroyed).toBe(false);
    for (const s of socks) s.destroy();
  } finally {
    d.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
  expect(MAX_OUT).toBe(8 << 20);
  expect(MAX_REQ).toBe(1 << 20);
});

test("privacy 2 shows the tailnet traffic as vpn, not the product name", async () => {
  const app = fakeApp();
  app.info.setStr("host=gpu-box\nos=linux\ncpu=Ryzen 5 5600X\ncores=12\ninterval=1\nif.eno1=ether\nif.tailscale0=tailscale\n");
  const names = ["cpu", "mem.used", "mem.total", "n.eno1.rx", "n.eno1.tx", "n.tailscale0.rx", "n.tailscale0.tx", "c.0", "c.1"];
  app.dir.reset(names.length);
  names.forEach((n, i) => {
    app.dir.set(i, n, 1);
    app.dir.vals[i] = 10 + ((i * 37) % 90);
  });
  app.scr.resize(200, 55);
  const priv0 = tui.privacy;
  for (const sty of ["btop", "classic"] as const) {
    app.style = sty;
    for (let lvl = 0; lvl < 3; lvl++) {
      while (tui.privacy !== lvl) await keys(app, "p");
      app.scr.clear();
      app.draw();
      expect([sty, lvl, screenHas(app.scr, "tailscale")]).toEqual([sty, lvl, lvl < 2]);
      expect([sty, lvl, screenHas(app.scr, "vpn ▼")]).toEqual([sty, lvl, lvl >= 2]);
    }
  }
  while (tui.privacy !== priv0) await keys(app, "p");
});

test("jobs view says why there are no jobs", () => {
  const s = new term.Screen();
  s.resize(100, 6);
  const v = new jobsview.View();
  v.draw(s, "mac", true, false);
  expect(screenHas(s, "does not track agent-coord jobs (an older version)")).toBe(true);
  v.off = true;
  s.clear();
  v.draw(s, "mac", true, false);
  expect(screenHas(s, "job tracking is off on this host")).toBe(true);
  v.off = false;
  v.onJobs(enc('{"live":[],"done":[]}'));
  s.clear();
  v.draw(s, "gpu-box", true, true);
  expect(screenHas(s, "no agent-coord jobs running")).toBe(true);
  // no state.json: agent-coord is not installed (an answer without the key: found)
  v.onJobs(enc('{"live":[],"done":[],"agent_coord":false}'));
  s.clear();
  v.draw(s, "gpu-box", true, true);
  expect(screenHas(s, "agent-coord not found on this host")).toBe(true);
  expect(screenHas(s, "no agent-coord jobs running")).toBe(false);
});
