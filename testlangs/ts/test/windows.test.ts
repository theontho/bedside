// Native Windows tests: Win32 collector, file locking, named-pipe IPC.
import { describe, expect, test } from "bun:test";
import * as fs from "node:fs";
import * as os from "node:os";
import * as collect from "../src/collect.ts";
import * as config from "../src/config.ts";
import { Daemon } from "../src/daemon.ts";
import { acquireLock } from "../src/libc_any.ts";
import * as proto from "../src/proto.ts";
import { MISSING, Registry, Sample } from "../src/series.ts";
import * as sys from "../src/sys.ts";

describe.if(sys.isWindows)("native Windows support", () => {
  test("netName and damp match Windows collector rules", async () => {
    // Imported here: collect_windows.ts loads kernel32.dll as it loads.
    const { damp, netName } = await import("../src/collect_windows.ts");
    expect(netName("Ethernet 2")).toBe("ethernet-2");
    expect(netName("Wi-Fi")).toBe("wi-fi");
    expect(netName("vEthernet (WSL (Hyper-V firewall))")).toBe("vethernet-wsl-hyper-v-firewall");
    const l: [number, number, number] = [0, 0, 0];
    for (let i = 0; i < 60; i++) damp(l, 4, 1);
    expect(Math.abs(l[0] - 4 * (1 - Math.exp(-1)))).toBeLessThan(1e-9);
    expect(l[0] > l[1] && l[1] > l[2]).toBe(true);
  });

  test("parseAddr recognizes Windows named pipes and drive paths", () => {
    expect(proto.parseAddr("\\\\.\\pipe\\vitals-ts-test")).toEqual({ path: "\\\\.\\pipe\\vitals-ts-test" });
    expect(proto.parseAddr("//./pipe/vitals-ts-test")).toEqual({ path: "\\\\.\\pipe\\vitals-ts-test" });
    expect(proto.parseAddr("C:\\Temp\\sock")).toEqual({ path: "C:\\Temp\\sock" });
    expect(proto.parseAddr("127.0.0.1:7777")).toEqual({ host: "127.0.0.1", port: 7777 });
  });

  test("file locking via LockFileEx prevents concurrent lock and releases on close", () => {
    const dir = fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-winlock-`);
    try {
      const lockPath = `${dir}/lock`;
      const l1 = acquireLock(lockPath);
      expect(l1).not.toBeNull();
      const l2 = acquireLock(lockPath);
      expect(l2).toBeNull();
      l1!.close();
      const l3 = acquireLock(lockPath);
      expect(l3).not.toBeNull();
      l3!.close();
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });

  test("Win32 collector samples CPU, memory, procs, load, drives and info", async () => {
    const reg = new Registry();
    const col = await collect.create(reg);
    try {
      const s = new Sample();
      s.reset(reg.count(), sys.now());
      col.sample(s);
      await sys.sleepMs(250);
      s.reset(reg.count(), sys.now());
      col.sample(s);

      const get = (name: string) => {
        const id = reg.find(name);
        if (id === null) return null;
        const v = s.get(id);
        return v === MISSING ? null : v;
      };
      expect(get("cpu")).not.toBeNull();
      expect(get("mem.total")!).toBeGreaterThan(0);
      expect(get("load1")).not.toBeNull();

      const info = col.info();
      expect(info.includes("os=windows\n")).toBe(true);
      expect(info.includes("cores=")).toBe(true);
      expect(info.includes("cpu=")).toBe(true);
    } finally {
      col.close();
    }
  });

  test("daemon serves info over Windows named pipe", async () => {
    const dir = fs.mkdtempSync(`${os.tmpdir()}/vitals-ts-winpipe-`);
    const pipe = `\\\\.\\pipe\\vitals-ts-test-${process.pid}-${Date.now()}`;
    const cfg = config.defaults();
    cfg.data_dir = dir;
    cfg.socket = pipe;
    const d = new Daemon(cfg);
    await d.init();
    try {
      const now = sys.now();
      d.db.recover(now);
      await (d as unknown as { listenUnix(p: string): Promise<void> }).listenUnix(pipe);
      d.tick(now);
      d.buildInfo();

      const cn = await proto.Conn.connect(pipe, 3000);
      try {
        cn.send(proto.frame(proto.Req.info));
        const info = Buffer.from(await cn.await(proto.Resp.info, 3000)).toString("utf8");
        expect(info.includes("os=windows\n")).toBe(true);
        expect(info.includes("impl=vitals-ts\n")).toBe(true);
      } finally {
        cn.close();
      }
    } finally {
      d.close();
      fs.rmSync(dir, { recursive: true, force: true });
    }
  });
});
