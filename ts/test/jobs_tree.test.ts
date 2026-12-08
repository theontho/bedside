// Process tree accounting for macOS jobs (jobs_tree.ts), as the Zig test.
import { test, expect } from "bun:test";
import { ProcTree, sortProcEntries, usage, type ProcEntry, type ProcUsage } from "../src/jobs_tree.ts";

const e = (pid: number, ppid: number, start_us: number): ProcEntry => ({ pid, ppid, start_us });
const sorted = (p: ProcEntry[]) => {
  sortProcEntries(p);
  return p;
};

test("process tree: reaped children are counted once, escaped ones stop", () => {
  const u = new Map<number, ProcUsage>();
  const read = (pid: number) => u.get(pid) ?? null;
  const tr = new ProcTree();
  // root 10 -> child 11 -> grandchild 12; 99 is unrelated
  const p1 = sorted([e(99, 1, 1), e(10, 1, 5), e(11, 10, 6), e(12, 11, 7)]);
  u.set(99, usage({ u: 1000 }));
  u.set(10, usage({ u: 100, mem: 1 }));
  u.set(11, usage({ u: 200, s: 20, rd: 5, mem: 2 }));
  u.set(12, usage({ u: 300, e: 7, mem: 4, has_e: true }));
  expect(tr.sample(p1, 10, 5, read)).toBe(true);
  expect([tr.u, tr.mem, tr.has_e]).toEqual([600, 7, true]);
  // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
  const p2 = sorted([e(99, 1, 1), e(10, 1, 5), e(11, 10, 6)]);
  u.set(11, usage({ u: 210, s: 20, cu: 350, rd: 9, mem: 2 }));
  expect(tr.sample(p2, 10, 5, read)).toBe(true);
  expect([tr.u, tr.rd, tr.e]).toEqual([660, 9, 7]);
  // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
  // lived and was reaped in between (child time +40)
  const p3 = sorted([e(10, 1, 5), e(14, 1, 9)]);
  u.set(10, usage({ u: 100, cu: 210 + 350 + 40, mem: 1 }));
  expect(tr.sample(p3, 10, 5, read)).toBe(true);
  expect([tr.u, tr.s]).toEqual([700, 20]);
  // a pid reused by another process: the root is gone
  expect(tr.sample([e(10, 1, 50)], 10, 5, read)).toBe(false);
  expect(tr.sample([], 10, 5, read)).toBe(false);
});
