// bedside shootout site: reads the shootout CSVs (copied from docs/shootout/)
// and draws the charts and tables. No dependencies.
"use strict";

// ---------------------------------------------------------------- languages
const LANGS = [
  { id: "zig", name: "Zig", alias: ["zig", "Zig"] },
  { id: "rs", name: "Rust", alias: ["rs", "rust", "Rust"] },
  { id: "c", name: "C", alias: ["c", "C"] },
  { id: "cpp", name: "C++", alias: ["cpp", "C++"] },
  { id: "odin", name: "Odin", alias: ["odin", "Odin"] },
  { id: "go", name: "Go", alias: ["go", "Go"] },
  { id: "nim", name: "Nim", alias: ["nim", "Nim"] },
  { id: "swift", name: "Swift", alias: ["swift", "Swift"] },
  { id: "objc", name: "Objective-C", alias: ["objc", "Objective-C"] },
  { id: "py", name: "Python", alias: ["py", "python", "Python"] },
  { id: "ts", name: "TypeScript", alias: ["ts", "TypeScript"] },
  { id: "java", name: "Java", alias: ["java", "Java"] },
  { id: "cs", name: "C#", alias: ["cs", "csharp", "C#"] },
  { id: "kt", name: "Kotlin/Native", alias: ["kt", "Kotlin/Native", "Kotlin", "kotlin-native"] },
  { id: "ktjvm", name: "Kotlin/JVM", alias: ["ktjvm", "Kotlin/JVM", "kotlin-jvm"] },
  { id: "lisp", name: "Common Lisp", alias: ["lisp", "Common Lisp", "SBCL"] },
];
const LANG = Object.fromEntries(LANGS.map((l) => [l.id, l]));
const ALIAS = {};
for (const l of LANGS) for (const a of l.alias) ALIAS[a] = l.id;
const lid = (s) => ALIAS[s] || s;
const color = (id) => `var(--${LANG[id] ? id : "other"})`;
const HOSTS = [
  { id: "mac", name: "Mac (M1 Pro)" },
  { id: "gpu-box", name: "gpu-box" },
  { id: "nas", name: "nas" },
  { id: "pi", name: "Raspberry Pi 4 (arm64)" },
  // Native Windows 11, measured separately by bedside-testlangs tools/shootout/win_shootout.py
  // (docs/shootout/*-win.csv): a 60 s idle window sampled every 2 s.
  { id: "win", name: "Windows 11 (i7-13700K)", ctx: "60 s window, sampled every 2 s; CPU time counts in 15.6 ms ticks (0.026 points)", na: "no Windows toolchain" },
];
// The Raspberry Pi was measured separately (docs/shootout/*-pi-ROUND.csv,
// copied to data/NAME-pi.csv by the deploy). Its rows (host "pi") are
// appended to the main files' rows when those files are loaded.
const PI_APPEND = ["idle", "idle-background", "procs", "procs-background", "tui", "tui-background", "latency"];
// idle-win.csv in the shared idle format; its working set stands in for RSS.
// The root bedside row (no counterpart on the other hosts) is left to the
// Windows latency table.
const winIdleRows = (rows) => rows.filter((r) => r.status === "ok" && r.target !== "bedside").map((r) => ({
  host: "win", window: "idle", impl: r.target, role: "daemon", cpu_pct: r.cpu_pct, cpu_pct_min: r.cpu_pct_min, cpu_pct_max: r.cpu_pct_max,
  rss_mb_mean: r.ws_mb_mean, rss_mb_max: r.ws_mb_max, private_mb_mean: r.private_mb_mean, pids: r.pids, seconds: r.seconds,
}));

// ---------------------------------------------------------------- CSV
function parseCSV(text) {
  const rows = [];
  let row = [], f = "", q = false;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (q) {
      if (ch === '"') {
        if (text[i + 1] === '"') { f += '"'; i++; } else q = false;
      } else f += ch;
    } else if (ch === '"') q = true;
    else if (ch === ",") { row.push(f); f = ""; }
    else if (ch === "\n" || ch === "\r") {
      if (ch === "\r" && text[i + 1] === "\n") i++;
      row.push(f); f = "";
      if (row.length > 1 || row[0] !== "") rows.push(row);
      row = [];
    } else f += ch;
  }
  if (f !== "" || row.length) { row.push(f); rows.push(row); }
  const head = rows.shift();
  return rows.map((r) => Object.fromEntries(head.map((h, i) => [h, r[i] ?? ""])));
}

const FILES = ["idle", "idle-background", "procs", "procs-background", "tui", "tui-background",
  "fleet", "fleet-background", "fleet-remote", "fleet-remote-background", "latency", "builds",
  "build-disk", "binaries", "loc", "effort", "parity-mac", "parity-gpu", "zig-bugs-found", "toolchains"];

// ---------------------------------------------------------------- formatting
// Python's format() rounds the exact binary value with ties to even; the
// report's tables were printed by Python, so do the same here.
function fx(x, d) {
  const s = x.toFixed(d);
  // toFixed already rounds the exact binary value; only exact ties differ.
  const ex = Math.abs(x).toFixed(d + 25);
  const tail = ex.slice(ex.indexOf(".") + 1 + d);
  if (/^50*$/.test(tail)) {
    const k = x * 10 ** d;
    let n = Math.floor(k);
    if (n % 2 !== 0) n += 1; // to even
    return (n / 10 ** d).toFixed(d);
  }
  return s;
}
// effort.csv holds hours already rounded to 2 decimals; the report rounded
// the unrounded hours, which is half-up on these decimal values.
const fxh = (x, d) => (Math.round(x * 10 ** d + 1e-7) / 10 ** d).toFixed(d);
const int = (n) => Math.round(n).toLocaleString("en-US");
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c]));

// CPU cell as bedside-testlangs tools/shootout/table.py prints it.
const cpuCell = (r) => {
  const c = +r.cpu_pct, lo = +r.cpu_pct_min, hi = +r.cpu_pct_max;
  return hi - lo >= 0.0005 ? `${fx(c, 3)} (${fx(lo, 3)}-${fx(hi, 3)})` : fx(c, 3);
};
const rssCell = (r) => `${fx(+r.rss_mb_mean, 1)} / ${fx(+r.rss_mb_max, 1)}`;

// ---------------------------------------------------------------- tooltip
const tip = document.createElement("div");
tip.id = "tip";
tip.setAttribute("role", "tooltip");
document.body.appendChild(tip);
function showTip(el, ev) {
  tip.innerHTML = el.getAttribute("data-tip");
  tip.classList.add("on");
  let x, y;
  if (ev && ev.clientX != null && ev.type.startsWith("mouse")) { x = ev.clientX + 14; y = ev.clientY + 14; }
  else { const b = el.getBoundingClientRect(); x = b.left + 20; y = b.bottom + 6; }
  const w = tip.offsetWidth, h = tip.offsetHeight;
  if (x + w > innerWidth - 8) x = Math.max(8, innerWidth - w - 8);
  if (y + h > innerHeight - 8) y = Math.max(8, y - h - 28);
  tip.style.left = x + "px"; tip.style.top = y + "px";
}
function hideTip() { tip.classList.remove("on"); }
document.addEventListener("mousemove", (e) => {
  const g = e.target.closest && e.target.closest("[data-tip]");
  if (g) showTip(g, e); else hideTip();
});
document.addEventListener("focusin", (e) => { const g = e.target.closest("[data-tip]"); if (g) showTip(g, e); });
document.addEventListener("focusout", hideTip);
document.addEventListener("keydown", (e) => { if (e.key === "Escape") hideTip(); });

// ---------------------------------------------------------------- bar charts
// rows: [{id, label, v, lo, hi, max, text, tip, na, segs:[{v, fill, name}], light}]
function niceMax(m) {
  if (m <= 0) return 1;
  const p = 10 ** Math.floor(Math.log10(m));
  for (const s of [1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6, 8, 10]) if (s * p >= m) return s * p;
  return 10 * p;
}
// Axis ticks: a 1, 2 or 5 step giving at most maxN ticks, so labels never
// crowd a narrow plot.
function ticks(max, maxN = 7) {
  maxN = Math.max(2, maxN);
  const p = 10 ** Math.floor(Math.log10(max));
  const steps = [p / 5, p / 2, p, 2 * p, 5 * p, 10 * p, 20 * p];
  const step = steps.find((st) => max / st <= maxN - 1 + 1e-9) || steps[steps.length - 1];
  const out = [];
  for (let t = 0; t <= max + 1e-9; t += step) out.push(+t.toPrecision(6));
  return out;
}
// 1,500 -> 1.5k, 2,000,000 -> 2M: short labels for narrow charts.
function compact(v) {
  const a = Math.abs(v);
  const f = (x, u) => +x.toPrecision(x >= 100 ? 3 : 2) + u;
  if (a >= 1e6) return f(v / 1e6, "M");
  if (a >= 1000) return f(v / 1000, "k");
  return String(+v.toPrecision(4));
}
// Three significant figures, so short times keep their differences: 0.144, 2.31, 23.4, 118.
function sig3(v) { const a = Math.abs(v); return a >= 100 ? fx(v, 0) : a >= 10 ? fx(v, 1) : a >= 1 ? fx(v, 2) : fx(v, 3); }
function tickText(t, fmt) { return fmt ? fmt(t) : compact(t); }
// A bare number of five or more digits becomes 12.3k; text with units stays.
function shortVal(text) {
  const t = String(text ?? "");
  if (!/^-?\d[\d,]*(\.\d+)?$/.test(t)) return t;
  const v = +t.replace(/,/g, "");
  return Math.abs(v) >= 10000 ? (+(v / 1000).toPrecision(4)) + "k" : t;
}

// px: the column's real width. The chart is then drawn at 1:1 so text keeps
// its size in a narrow column, and label and value gutters fit their text.
function barSVG(rows, { max, title, labelW = 96, width = 380, rowH = 22, tickFmt, valW = 60, px } = {}) {
  if (px) {
    const longest = (f) => rows.reduce((a, r) => Math.max(a, String(f(r) || "").length), 0);
    labelW = Math.min(labelW, Math.ceil(longest((r) => r.label) * 6.7) + 10);
    valW = Math.min(valW, Math.ceil(longest((r) => r.na ? "" : shortVal(r.text)) * 6.3) + 10);
    width = Math.max(px, labelW + valW + 60);
  }
  const top = 4, plotX = labelW, plotW = width - labelW - valW;
  const h = top + rows.length * rowH + 20;
  const sx = (v) => plotX + (Math.max(0, v) / max) * plotW;
  const size = px ? `width:${width}px;max-width:100%` : `max-width:${Math.round(width * 1.2)}px`;
  let s = `<svg class="bars" viewBox="0 0 ${width} ${h}" style="${size}" role="img" aria-label="${esc(title || "")}">`;
  for (const t of ticks(max, Math.floor(plotW / 44) + 1)) {
    if (t > max * 1.0001) continue;
    const x = sx(t);
    s += `<line class="gridline" x1="${x}" x2="${x}" y1="${top}" y2="${top + rows.length * rowH}"/>`;
    s += `<text class="axis" x="${x}" y="${h - 6}" text-anchor="middle">${esc(tickText(t, tickFmt))}</text>`;
  }
  rows.forEach((r, i) => {
    const y = top + i * rowH, cy = y + rowH / 2, bh = 12;
    s += `<g class="row" tabindex="0" data-tip="${esc(r.tip || "")}" aria-label="${esc((r.tipText || r.label + ": " + (r.text || "")))}">`;
    s += `<rect class="hit" x="0" y="${y}" width="${width}" height="${rowH}" rx="3"/>`;
    s += `<text class="lbl" x="${plotX - 8}" y="${cy + 4}" text-anchor="end">${esc(r.label)}</text>`;
    if (r.na) {
      s += `<text class="na" x="${plotX + 4}" y="${cy + 4}">${esc(r.na)}</text>`;
    } else if (r.segs) {
      let x0 = 0;
      r.segs.forEach((g, k) => {
        const xa = sx(x0), xb = sx(x0 + g.v);
        const wdt = Math.max(0, xb - xa - (k < r.segs.length - 1 ? 1.5 : 0));
        if (wdt > 0) s += `<rect class="bar" x="${xa}" y="${cy - bh / 2}" width="${wdt}" height="${bh}" rx="2" fill="${g.fill}"${g.opacity ? ` fill-opacity="${g.opacity}"` : ""}/>`;
        x0 += g.v;
      });
      s += `<text class="val" x="${sx(x0) + 5}" y="${cy + 4}">${esc(shortVal(r.text))}</text>`;
    } else {
      const x1 = sx(r.v);
      s += `<rect class="bar" x="${plotX}" y="${cy - bh / 2}" width="${Math.max(1.5, x1 - plotX)}" height="${bh}" rx="2" fill="${color(r.id)}"${r.light ? ' fill-opacity="0.45"' : ""}/>`;
      let end = x1;
      if (r.lo != null && r.hi != null && r.hi > r.lo) {
        const a = sx(r.lo), b = sx(r.hi);
        s += `<line class="whisker" x1="${a}" x2="${b}" y1="${cy}" y2="${cy}"/><line class="whisker" x1="${a}" x2="${a}" y1="${cy - 4}" y2="${cy + 4}"/><line class="whisker" x1="${b}" x2="${b}" y1="${cy - 4}" y2="${cy + 4}"/>`;
        end = Math.max(end, b);
      }
      if (r.max != null && r.max > r.v) {
        const m = sx(r.max);
        s += `<line class="maxtick" x1="${m}" x2="${m}" y1="${cy - 7}" y2="${cy + 7}"/>`;
        end = Math.max(end, m);
      }
      s += `<text class="val" x="${end + 5}" y="${cy + 4}">${esc(shortVal(r.text))}</text>`;
    }
    s += `</g>`;
  });
  s += `<line class="base" x1="${plotX}" x2="${plotX}" y1="${top}" y2="${top + rows.length * rowH}"/>`;
  return s + `</svg>`;
}

// panels: [{title, ctx, rows}]; shared scale across panels.
function renderPanels(el, panels, opts = {}) {
  let m = opts.max;
  if (m == null) {
    m = 0;
    for (const p of panels) for (const r of p.rows) {
      const top = r.segs ? r.segs.reduce((a, g) => a + g.v, 0) : Math.max(r.v || 0, r.hi || 0, r.max || 0);
      m = Math.max(m, top);
    }
    m = m * 1.02;
  }
  // "original": the order the chart was built in, shared by every column so a
  // language keeps its row. "best": this column alone, best to worst by its
  // own values. One icon button per column switches between them.
  const higher = opts.better === "higher";
  const val = (r) => (r.segs ? r.segs.reduce((a, g) => a + g.v, 0) : r.v);
  const bestOrder = (rows) => rows.map((r, k) => [r, k]).sort((a, b) => {
    if (a[0].na || b[0].na) return (a[0].na ? 1 : 0) - (b[0].na ? 1 : 0) || a[1] - b[1];
    return (higher ? val(b[0]) - val(a[0]) : val(a[0]) - val(b[0])) || a[1] - b[1];
  }).map(([r]) => r);
  const svgFor = (p, mode, px) => barSVG(mode === "original" ? p.rows : bestOrder(p.rows),
    { ...opts, max: m, px, title: (opts.title || "") + (p.title ? ": " + p.title : "") });
  // One sort button per chart sorts every column at once, each by its own
  // values; the chart keeps its sort when it is drawn again (a variant toggle).
  el._sortMode = el._sortMode || "original";
  el._panels = panels;
  el._svgFor = svgFor;
  el.innerHTML = `<div class="panels${panels.length === 1 && !panels[0].title ? " single" : ""}" style="--cols:${panels.length > 4 ? Math.min(Math.ceil(panels.length / 2), 4) : panels.length};--cols2:${Math.min(panels.length, 2)}">${panels.map((p, k) =>
    `<div class="panel" data-k="${k}">` +
    `<h4>${p.title ? esc(p.title) : ""}</h4>` +
    `<p class="ctx">${p.ctx || ""}</p><div class="panel-svg"></div></div>`).join("")}</div>`;
  el._redraw = () => el.querySelectorAll(".panel").forEach((pe) => {
    const box = pe.querySelector(".panel-svg");
    box.innerHTML = el._svgFor(el._panels[+pe.dataset.k], el._sortMode, Math.floor(box.clientWidth) || undefined);
  });
  el._redraw();
  drawnCharts.add(el);
  const chart = el.closest(".chart");
  const title = chart && chart.querySelector(":scope > .chart-title");
  let host = title;
  if (!host) {
    el.insertAdjacentHTML("afterbegin", '<div class="chart-tools"></div>');
    host = el.querySelector(".chart-tools");
  }
  const old = host.querySelector(".sortseg");
  if (old) old.remove();
  // No switch where sorting would change nothing (a chart already in best order).
  const sorted = panels.every((p) => bestOrder(p.rows).every((r, k) => r === p.rows[k]));
  if (!sorted) host.insertAdjacentHTML("beforeend", sortButton(el._sortMode));
  if (!host._sortBound) {
    host._sortBound = true;
    host.addEventListener("click", (e) => {
      const btn = e.target.closest(".sortseg button");
      if (!btn || btn.dataset.mode === el._sortMode) return;
      el._sortMode = btn.dataset.mode;
      host.querySelectorAll(".sortseg button").forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.mode === el._sortMode)));
      el._redraw();
    });
  }
}

// Charts are drawn at their columns' pixel widths: draw them again when the
// window's width changes.
const drawnCharts = new Set();
let lastW = window.innerWidth, resizeT = 0;
window.addEventListener("resize", () => {
  clearTimeout(resizeT);
  resizeT = setTimeout(() => {
    if (window.innerWidth === lastW) return;
    lastW = window.innerWidth;
    drawnCharts.forEach((el) => el.isConnected ? el._redraw() : drawnCharts.delete(el));
  }, 120);
});

// Order switch for a chart: the shared order (a language keeps its row in
// every column) or each column best to worst by its own values.
function sortButton(mode) {
  const b = (m, text, tip) => `<button type="button" data-mode="${m}" aria-pressed="${mode === m}" title="${tip}">${text}</button>`;
  return `<span class="sortseg" role="group" aria-label="Bar order">` +
    b("original", "Same order", "Every column in the same order, so a language keeps its row") +
    b("best", "Best first", "Each column sorted best to worst by its own values") + `</span>`;
}


function legendHTML(items) {
  return `<ul class="legend">${items.map((it) => `<li>${it}</li>`).join("")}</ul>`;
}
const LEG_WHISK = `<span class="whisk" aria-hidden="true"></span> lowest to highest sub-window`;
const LEG_MAX = `<span class="tick" aria-hidden="true"></span> maximum`;

function sortRows(rows, dir = 1) {
  return rows.slice().sort((a, b) => {
    if (a.na && !b.na) return 1;
    if (b.na && !a.na) return -1;
    return dir * ((a.sortKey ?? a.v) - (b.sortKey ?? b.v));
  });
}

// ---------------------------------------------------------------- tables
function table(head, rows, { caption, numCols = [], rowHead = true, cls = "" } = {}) {
  const th = head.map((h, i) => `<th scope="col"${numCols.includes(i) ? ' class="num"' : ""}>${h}</th>`).join("");
  const body = rows.map((r) => "<tr>" + r.map((c, i) => {
    if (i === 0 && rowHead) return `<th scope="row">${c}</th>`;
    return `<td${numCols.includes(i) ? ' class="num"' : ""}>${c}</td>`;
  }).join("") + "</tr>").join("");
  return `<div class="tablewrap"><table class="${cls}">${caption ? `<caption>${caption}</caption>` : ""}<thead><tr>${th}</tr></thead><tbody>${body}</tbody></table></div>`;
}
function langCell(id, label) {
  return `<span class="sw" style="background:${color(id)}" aria-hidden="true"></span> ${esc(label || LANG[id].name)}`;
}
function details(summary, inner, open = false) {
  return `<details class="data"${open ? " open" : ""}><summary>${summary}</summary>${inner}</details>`;
}
const $ = (id) => document.getElementById(id);
function put(id, html) { const el = $(id); if (el) el.innerHTML = html; return el; }

// ---------------------------------------------------------------- sections
function bgLine(b) {
  return `load average (1 min) ${fxh(+b.load1_mean, 1)} (${fxh(+b.load1_min, 1)}-${fxh(+b.load1_max, 1)}), ${int(+b.procs_min)}-${int(+b.procs_max)} processes`;
}

function runtimeWindow(D, { file, role, chartId, tableId, title, unit = "% of one core", what = "cpu", hosts, bgFile }) {
  const rows = D[file].filter((r) => r.role === role);
  const bg = Object.fromEntries((D[bgFile] || []).map((b) => [b.host, b]));
  const hs = HOSTS.filter((h) => (hosts || HOSTS.map((x) => x.id)).includes(h.id) && rows.some((r) => r.host === h.id));
  const by = (h, i) => rows.find((r) => r.host === h && lid(r.impl) === i);
  // Sort by the mean over hosts so the order is the same in every panel.
  const key = {};
  for (const l of LANGS) {
    const vals = hs.map((h) => by(h.id, l.id)).filter(Boolean).map((r) => what === "cpu" ? +r.cpu_pct : +r.rss_mb_mean);
    key[l.id] = vals.reduce((a, b) => a + b, 0) / (vals.length || 1);
  }
  const order = LANGS.map((l) => l.id).sort((a, b) => key[a] - key[b]);
  const panels = hs.map((h) => ({
    title: h.name,
    ctx: bg[h.id] ? bgLine(bg[h.id]) : h.ctx || "",
    rows: order.map((id) => {
      const r = by(h.id, id);
      if (!r) return { id, label: LANG[id].name, na: h.na || "not measured" };
      if (what === "cpu") {
        return {
          id, label: LANG[id].name, v: +r.cpu_pct, lo: +r.cpu_pct_min, hi: +r.cpu_pct_max, text: fx(+r.cpu_pct, 3),
          tip: `<b>${LANG[id].name}</b> · ${h.name}<br>CPU ${cpuCell(r)} % of one core<br>RSS ${rssCell(r)} MB (mean / max)`,
          tipText: `${LANG[id].name}, ${h.name}: CPU ${cpuCell(r)} percent of one core`,
        };
      }
      return {
        id, label: LANG[id].name, v: +r.rss_mb_mean, max: +r.rss_mb_max, text: fx(+r.rss_mb_mean, 1),
        tip: `<b>${LANG[id].name}</b> · ${h.name}<br>RSS ${rssCell(r)} MB (mean / max)<br>CPU ${cpuCell(r)} %`,
        tipText: `${LANG[id].name}, ${h.name}: RSS ${rssCell(r)} megabytes mean and max`,
      };
    }),
  }));
  const el = $(chartId);
  if (el) {
    renderPanels(el, panels.map((p) => what === "rss" && p.title === HOSTS.find((h) => h.id === "win").name ? { ...p, title: p.title + ", working set" } : p), { title });
    el.insertAdjacentHTML("afterbegin", legendHTML(what === "cpu"
      ? [`bar: ${unit} over the window`, LEG_WHISK]
      : ["bar: mean resident memory (MB)", LEG_MAX]));
  }
  if (tableId) {
    const head = ["port"];
    for (const h of hs) head.push(`${h.name}: CPU %`, `${h.name}: ${h.id === "win" ? "working set" : "RSS"} MB mean / max`);
    const trs = LANGS.map((l) => [langCell(l.id), ...hs.flatMap((h) => { const r = by(h.id, l.id); return r ? [cpuCell(r), rssCell(r)] : ["-", "-"]; })]);
    put(tableId, details("Show the table", table(head, trs, { numCols: head.map((_, i) => i).slice(1) })));
  }
}

function idleSections(D) {
  runtimeWindow(D, { file: "idle", role: "daemon", bgFile: "idle-background", chartId: "c-idle-cpu", title: "Idle daemon CPU" });
  runtimeWindow(D, { file: "idle", role: "daemon", bgFile: "idle-background", chartId: "c-idle-rss", tableId: "t-idle", title: "Idle daemon memory", what: "rss" });

  // Many processes: idle window vs the many-process window, gpu-box.
  // gpu-box, and the Raspberry Pi when its file is present.
  const pHosts = HOSTS.filter((h) => D.procs.some((r) => r.host === h.id && r.role === "daemon"));
  const idleOf = (h) => D.idle.filter((r) => r.host === h && r.role === "daemon");
  const procsOf = (h) => D.procs.filter((r) => r.host === h && r.role === "daemon");
  const gp = procsOf("gpu-box");
  const order = LANGS.map((l) => l.id).sort((a, b) => +gp.find((r) => lid(r.impl) === a).cpu_pct - +gp.find((r) => lid(r.impl) === b).cpu_pct);
  const mk = (src, light, hn, name) => order.map((id) => {
    const r = src.find((x) => lid(x.impl) === id);
    if (!r) return { id, label: LANG[id].name, na: "not measured" };
    return { id, label: LANG[id].name, v: +r.cpu_pct, lo: +r.cpu_pct_min, hi: +r.cpu_pct_max, text: fx(+r.cpu_pct, 3), light,
      tip: `<b>${LANG[id].name}</b> · ${hn}, ${name}<br>CPU ${cpuCell(r)} %<br>RSS ${rssCell(r)} MB`,
      tipText: `${LANG[id].name}, ${hn}, ${name}: CPU ${cpuCell(r)} percent` };
  });
  const el = $("c-procs");
  if (el) {
    renderPanels(el, pHosts.flatMap((h) => {
      const ib = D["idle-background"].find((b) => b.host === h.id), pb = D["procs-background"].find((b) => b.host === h.id);
      return [
        { title: `${h.name}: idle window (mean ${int(+ib.procs_mean)} processes)`, ctx: bgLine(ib), rows: mk(idleOf(h.id), true, h.name, "idle window") },
        { title: `${h.name}: many-process window (mean ${int(+pb.procs_mean)} processes)`, ctx: bgLine(pb), rows: mk(procsOf(h.id), false, h.name, "many-process window") },
      ];
    }), { title: "Idle daemon CPU with many processes" });
    el.insertAdjacentHTML("afterbegin", legendHTML(["bar: % of one core", LEG_WHISK]));
  }
  const trs = LANGS.map((l) => [langCell(l.id), ...pHosts.flatMap((h) => {
    const r = procsOf(h.id).find((x) => lid(x.impl) === l.id);
    return r ? [cpuCell(r), rssCell(r)] : ["-", "-"];
  })]);
  const head = ["port", ...pHosts.flatMap((h) => [`${h.name}: CPU %`, `${h.name}: RSS MB mean / max`])];
  put("t-procs", details("Show the table", table(head, trs, { numCols: head.map((_, i) => i).slice(1) })));
}

function tuiSections(D) {
  runtimeWindow(D, { file: "tui", role: "tui", bgFile: "tui-background", chartId: "c-tui-cpu", title: "TUI CPU" });
  runtimeWindow(D, { file: "tui", role: "tui", bgFile: "tui-background", chartId: "c-tui-rss", tableId: "t-tui", title: "TUI memory", what: "rss" });
  runtimeWindow(D, { file: "tui", role: "daemon", bgFile: "tui-background", chartId: "c-tuid-cpu", tableId: "t-tuid", title: "Daemon CPU while serving its TUI" });

  // Fleet view (post-fix binaries on Mac + gpu-box): TUI CPU side by side.
  const fp = D.fleet.filter((r) => r.window === "fleet" || r.window === "fleet-postfix");
  const fb = (h) => D["fleet-background"].find((b) => b.host === h && (b.window === "fleet" || b.window === "fleet-postfix"));
  const getF = (h, id, role) => fp.find((r) => r.host === h && lid(r.impl) === id && r.role === role);
  const fOrder = LANGS.map((l) => l.id).sort((a, b) =>
    (+getF("mac", a, "tui").cpu_pct + +getF("gpu-box", a, "tui").cpu_pct) -
    (+getF("mac", b, "tui").cpu_pct + +getF("gpu-box", b, "tui").cpu_pct));
  const mkF = (h, hn) => fOrder.map((id) => {
    const r = getF(h, id, "tui");
    return { id, label: LANG[id].name, v: +r.cpu_pct, lo: +r.cpu_pct_min, hi: +r.cpu_pct_max, text: fx(+r.cpu_pct, 3),
      tip: `<b>${LANG[id].name}</b> · ${hn}, --fleet TUI<br>CPU ${cpuCell(r)} %<br>RSS ${rssCell(r)} MB`,
      tipText: `${LANG[id].name} fleet TUI on ${hn}: CPU ${cpuCell(r)} percent` };
  });
  const el = $("c-fleet");
  if (el) {
    renderPanels(el, [
      { title: "Mac (M1 Pro)", ctx: fb("mac") ? bgLine(fb("mac")) : "", rows: mkF("mac", "Mac (M1 Pro)") },
      { title: "gpu-box", ctx: fb("gpu-box") ? bgLine(fb("gpu-box")) : "", rows: mkF("gpu-box", "gpu-box") },
    ], { title: "Fleet view TUI CPU (Mac and gpu-box)" });
    el.insertAdjacentHTML("afterbegin", legendHTML(["bar: TUI % of one core (3-host fleet)", LEG_WHISK]));
  }
  const fTrs = LANGS.map((l) => {
    const mt = getF("mac", l.id, "tui"), md = getF("mac", l.id, "daemon");
    const gt = getF("gpu-box", l.id, "tui"), gd = getF("gpu-box", l.id, "daemon");
    return [langCell(l.id), cpuCell(mt), rssCell(mt), cpuCell(md), cpuCell(gt), rssCell(gt), cpuCell(gd)];
  });
  put("t-fleet", details("Show the table", table(["port", "Mac TUI %", "Mac TUI RSS", "Mac daemon %", "gpu-box TUI %", "gpu-box TUI RSS", "gpu-box daemon %"], fTrs, {
    caption: "Each daemon column is the local daemon serving its own fleet TUI and nothing else.",
    numCols: [1, 2, 3, 4, 5, 6],
  })));

  // Remote daemon cost of a fleet TUI (nas and Mac: no-client baseline + added fleet client cost).
  const fr = D["fleet-remote"] || [];
  const frb = (h, w) => (D["fleet-remote-background"] || []).find((b) => b.host === h && b.window === w);
  const getR = (h, w, id) => fr.find((r) => r.host === h && r.window === w && lid(r.impl) === id);
  const rEl = $("c-fleet-remote");
  if (rEl && fr.length) {
    const rOrder = LANGS.map((l) => l.id).sort((a, b) =>
      (+getR("nas", "fleet-from-gpu-box", a).cpu_pct + +getR("mac", "fleet-from-gpu-box", a).cpu_pct) -
      (+getR("nas", "fleet-from-gpu-box", b).cpu_pct + +getR("mac", "fleet-from-gpu-box", b).cpu_pct));
    const mkR = (h, hn) => rOrder.map((id) => {
      const base = getR(h, "no-client", id), withC = getR(h, "fleet-from-gpu-box", id);
      const b = +base.cpu_pct, w = +withC.cpu_pct, delta = Math.max(0, w - b);
      const segs = [{ v: Math.min(b, w), fill: color(id), opacity: 0.35 }, { v: delta, fill: color(id) }];
      const sign = w - b >= 0 ? "+" : "";
      const txt = `${fx(w, 3)} (${sign}${fx(w - b, 3)})`;
      return { id, label: LANG[id].name, segs, text: txt,
        tip: `<b>${LANG[id].name}</b> · ${hn} daemon<br>no client: ${fx(b, 3)} % (${fx(+base.rss_mb_mean, 1)} MB)<br>1 fleet TUI (from gpu-box): ${fx(w, 3)} % (${fx(+withC.rss_mb_mean, 1)} MB)<br>added: ${sign}${fx(w - b, 3)} pts`,
        tipText: `${LANG[id].name} remote daemon on ${hn}: ${fx(w, 3)} percent, added ${sign}${fx(w - b, 3)}` };
    });
    renderPanels(rEl, [
      { title: "nas daemon (watched from gpu-box)", ctx: frb("nas", "fleet-from-gpu-box") ? bgLine(frb("nas", "fleet-from-gpu-box")) : "", rows: mkR("nas", "nas") },
      { title: "Mac daemon (watched from gpu-box)", ctx: frb("mac", "fleet-from-gpu-box") ? bgLine(frb("mac", "fleet-from-gpu-box")) : "", rows: mkR("mac", "Mac (M1 Pro)") },
    ], { title: "Remote daemon CPU with one fleet TUI", valW: 112 });
    rEl.insertAdjacentHTML("afterbegin", legendHTML([
      `<span class="sw" style="background:var(--text-2);opacity:.35"></span> no-client baseline`,
      `<span class="sw" style="background:var(--text-2)"></span> extra CPU from 1 remote fleet TUI`,
      "label: total (+added) % of one core",
    ]));
    const rTrs = LANGS.map((l) => {
      const n0 = getR("nas", "no-client", l.id), ng = getR("nas", "fleet-from-gpu-box", l.id), nm = getR("nas", "fleet-from-mac", l.id);
      const m0 = getR("mac", "no-client", l.id), mg = getR("mac", "fleet-from-gpu-box", l.id);
      const cellD = (a, b) => `${fx(+b.cpu_pct, 3)} (+${fx(+b.cpu_pct - +a.cpu_pct, 3)})`;
      return [langCell(l.id), fx(+n0.cpu_pct, 3), cellD(n0, ng), cellD(n0, nm), `${fx(+n0.rss_mb_mean, 1)} / ${fx(+ng.rss_mb_mean, 1)}`,
        fx(+m0.cpu_pct, 3), cellD(m0, mg), `${fx(+m0.rss_mb_mean, 1)} / ${fx(+mg.rss_mb_mean, 1)}`];
    });
    put("t-fleet-remote", details("Show the remote daemon table", table(
      ["port", "nas idle", "nas + gpu-box TUI", "nas + Mac TUI", "nas RSS (idle/with)", "Mac idle", "Mac + gpu-box TUI", "Mac RSS (idle/with)"],
      rTrs, { numCols: [1, 2, 3, 4, 5, 6, 7] }
    )));
  }
}

// ------------------------------------------------ latency (bedside-testlangs tools/shootout/lat-table.py)
const ROWS = 77159;
function latencySections(D) {
  const L = D.latency;
  const get = (h, i, t) => L.find((r) => r.host === h && lid(r.impl) === i && r.test === t);
  const msCell = (r) => {
    if (!r) return "-";
    if (r.ms_median === "") return "fail";
    const m = +r.ms_median;
    let s = m >= 10 ? fx(m, 0) : fx(m, 1);
    if (+r.failed) s += ` (${r.failed} failed)`;
    return s;
  };
  const mbs = (r) => +r.out_mb / (+r.ms_median / 1000);
  const rps = (r) => ROWS / (+r.ms_median / 1000);
  const mbsCell = (r) => fx(mbs(r), 1);
  const rpsCell = (r) => fx(rps(r) / 1000, 0) + "k";
  // Runs per test, from the data (round 1 and 2: 10, import 5).
  const nOf = (test) => { const ns = [...new Set(L.filter((r) => r.test === test).map((r) => r.n))]; return ns.length === 1 ? ns[0] : ns.join(" to "); };

  const latHosts = HOSTS.filter((h) => L.some((r) => r.host === h.id));
  const chart = (id, test, { value, text, unit, better, title, tipExtra }) => {
    const hs = latHosts;
    const key = {};
    for (const l of LANGS) key[l.id] = hs.reduce((a, h) => a + value(get(h.id, l.id, test)), 0);
    const order = LANGS.map((l) => l.id).sort((a, b) => better === "higher" ? key[b] - key[a] : key[a] - key[b]);
    const panels = hs.map((h) => ({
      title: h.name,
      rows: order.map((i) => {
        const r = get(h.id, i, test);
        const lo = better === "lower" ? +r.ms_min : null, hi = better === "lower" ? +r.ms_max : null;
        return { id: i, label: LANG[i].name, v: value(r), lo, hi, text: text(r),
          tip: `<b>${LANG[i].name}</b> · ${h.name}<br>${title}: ${text(r)} ${unit}<br>runs: median ${msCell(r)} ms (${fx(+r.ms_min, 0)}-${fx(+r.ms_max, 0)})${tipExtra ? tipExtra(r) : ""}`,
          tipText: `${LANG[i].name}, ${h.name}: ${text(r)} ${unit}` };
      }),
    }));
    const el = $(id);
    renderPanels(el, panels, { title, better, tickFmt: null });
    const nRuns = nOf(test);
    el.insertAdjacentHTML("afterbegin", legendHTML([`bar: ${better === "higher" ? `median throughput of ${nRuns} runs` : `median of ${nRuns} runs`} (${unit}); ${better} is better`, ...(better === "lower" ? [`<span class="whisk" aria-hidden="true"></span> fastest to slowest run`] : [])]));
  };
  chart("c-lat-first", "first-paint", { value: (r) => +r.ms_median, text: msCell, unit: "ms", better: "lower", title: "First paint" });
  chart("c-lat-export", "export-1d", { value: mbs, text: mbsCell, unit: "MB/s", better: "higher", title: "Export 1d throughput", tipExtra: (r) => `<br>output ${r.out_mb} MB` });
  chart("c-lat-summary", "summary-1d", { value: (r) => +r.ms_median, text: msCell, unit: "ms", better: "lower", title: "summary --since 1d" });
  chart("c-lat-import", "import", { value: rps, text: rpsCell, unit: "rows/s", better: "higher", title: "Import throughput" });

  const tests = [["first-paint", "first paint"], ["full-frame", "full frame"], ["dump", "--dump"], ["export-1d", "export 1d"],
    ["export-1d", "export 1d MB/s"], ["export-7d", "export 7d"], ["summary-1d", "summary 1d"], ["summary-7d", "summary 7d"],
    ["import", "import (ms)"], ["import", "import rows/s"]];
  let html = "";
  for (const h of latHosts) {
    const trs = LANGS.map((l) => [langCell(l.id), ...tests.map(([t, lab]) => {
      const r = get(h.id, l.id, t);
      if (lab === "import rows/s") return rpsCell(r);
      if (lab.endsWith("MB/s")) return mbsCell(r);
      return msCell(r);
    })]);
    html += table(["port", ...tests.map((t) => t[1])], trs, { caption: `<strong>${h.name}</strong> (median of ${nOf("first-paint")}; import median of ${nOf("import")}; ms)`, numCols: tests.map((_, i) => i + 1) });
  }
  put("t-lat", details(`Show the full latency tables (all ${latHosts.length} hosts)`, html));
}

// ------------------------------------------------ builds (bedside-testlangs tools/shootout/build-table.py)
function buildSections(D) {
  const d = {};
  for (const r of D.builds) (d[`${r.port}|${r.host}|${r.kind}`] ||= []).push(+r.seconds);
  const mean = (v) => v.reduce((a, b) => a + b, 0) / v.length;
  const cell = (v) => {
    if (!v || !v.length) return "n/a";
    if (v.length === 1) return sig3(v[0]);
    const lo = Math.min(...v), hi = Math.max(...v);
    return hi - lo >= 0.1 ? `${sig3(mean(v))} (${sig3(lo)}-${sig3(hi)})` : sig3(mean(v));
  };
  const ORDER = [["zig", "zig", "Zig, empty global cache"], ["zig-warm", "zig", "Zig, std already compiled"], ["rs", "rs"], ["c", "c"], ["cpp", "cpp"],
    ["odin", "odin"], ["go", "go"], ["nim", "nim"], ["swift", "swift"], ["objc", "objc"], ["ts", "ts"], ["py", "py", "Python (compileall only)"],
    ["java", "java"], ["cs", "cs"], ["kt", "kt"], ["ktjvm", "ktjvm"], ["lisp", "lisp"]];
  const lab = (o) => o[2] || LANG[o[1]].name;
  const short = { "zig": "Zig (empty caches)", "zig-warm": "Zig (std cached)", "py": "Python" };
  const hostsB = [["mac", "Mac (M1 Pro)"], ["gpu-box", "gpu-box"]].filter(([h]) => D.builds.some((r) => r.host === h));
  for (const [kind, id, title] of [["clean", "c-build-clean", "Clean release build"], ["noop", "c-build-noop", "No-op rebuild"]]) {
    const key = (o) => { const v = d[`${o[0]}|mac|${kind}`]; return v ? mean(v) : 1e9; };
    const order = ORDER.slice().sort((a, b) => key(a) - key(b));
    const panels = hostsB.map(([h, hn]) => ({
      title: hn,
      rows: order.map((o) => {
        const v = d[`${o[0]}|${h}|${kind}`];
        const label = short[o[0]] || LANG[o[1]].name;
        if (!v) return { id: o[1], label, na: o[0] === "go" || o[0] === "ts" ? "n/a: cross-compiled on the Mac" : "n/a" };
        const lo = Math.min(...v), hi = Math.max(...v);
        return { id: o[1], label, v: mean(v), lo: v.length > 1 && hi - lo >= 0.1 ? lo : null, hi: v.length > 1 && hi - lo >= 0.1 ? hi : null,
          text: sig3(mean(v)) + " s", tip: `<b>${esc(lab(o))}</b> · ${hn}<br>${title}: ${cell(v)} s<br>${v.length} runs`, tipText: `${lab(o)}, ${hn}: ${cell(v)} seconds` };
      }),
    }));
    const el = $(id);
    renderPanels(el, panels, { title, valW: 70, labelW: 122 });
    el.insertAdjacentHTML("afterbegin", legendHTML([`bar: mean seconds over ${kind === "clean" ? "2 to 3 runs, every compiler cache empty" : "2 to 3 runs"}; lower is better`, LEG_WHISK.replace("sub-window", "run")]));
  }
  const trs = ORDER.map((o) => [langCell(o[1], lab(o)), ...hostsB.flatMap(([h]) => ["clean", "noop"].map((k) => cell(d[`${o[0]}|${h}|${k}`])))]);
  put("t-build", details("Show the table", table(["port", ...hostsB.flatMap(([, hn]) => [`clean, ${hn}`, `no-op, ${hn}`])], trs, { numCols: hostsB.flatMap((_, i) => [2 * i + 1, 2 * i + 2]) })));

  const tc = D.toolchains.map((r) => [langCell(lid(r.port)), esc(r.mac_toolchain), esc(r.gpu_box_toolchain), ...(r.nas_toolchain != null ? [esc(r.nas_toolchain)] : []), `<code>${esc(r.release_build_command)}</code>`]);
  const hasNas = D.toolchains.length && D.toolchains[0].nas_toolchain != null;
  put("t-toolchains", details("Show the toolchains", table(["port", "Mac", "gpu-box", ...(hasNas ? ["nas"] : []), "release build"], tc)));
}

function buildDiskSections(D) {
  const rows = D["build-disk"].map((r) => ({
    id: lid(r.port),
    mRelP: +r.mac_release_project_kb / 1024,
    mDevP: +r.mac_dev_project_kb / 1024,
    mSh: +r.mac_shared_std_cache_kb / 1024,
    mDevT: +r.mac_dev_build_kb / 1024,
    mTc: +r.mac_toolchain_mb,
    mTcNote: r.mac_toolchain,
    lRelP: +r.linux_release_project_kb / 1024,
    lDevP: +r.linux_dev_project_kb / 1024,
    lSh: +r.linux_shared_std_cache_kb / 1024,
    lDevT: +r.linux_dev_build_kb / 1024,
    lTc: +r.linux_toolchain_mb,
    lTcNote: r.linux_toolchain,
  })).sort((a, b) => a.mDevP - b.mDevP);
  const fmtMB = (x) => (x < 10 ? fx(x, 1) : fx(x, 0)) + " MB";
  const fmtTC = (x) => (x === 0 ? "CLT only" : x >= 1000 ? fx(x / 1000, 2) + " GB" : fx(x, 0) + " MB");
  const mkDev = (projKey, shKey, totKey, relKey, hn, withShared) => rows.map((r) => {
    const p = r[projKey], sh = withShared ? r[shKey] : 0;
    const segs = sh > 0
      ? [{ v: p, fill: color(r.id) }, { v: sh, fill: color(r.id), opacity: 0.35 }]
      : [{ v: p, fill: color(r.id) }];
    const text = sh > 0 ? `${fmtMB(p)} (+${fmtMB(sh)})` : fmtMB(p);
    const tip = sh > 0
      ? `<b>${LANG[r.id].name}</b> · ${hn}<br>dev build (project): ${fmtMB(p)}<br>shared std cache (once/machine): ${fmtMB(sh)}<br>cold first dev build: ${fmtMB(r[totKey])}<br>release build (project): ${fmtMB(r[relKey])}`
      : `<b>${LANG[r.id].name}</b> · ${hn}<br>dev build (debug + tests): ${fmtMB(p)}<br>release build: ${fmtMB(r[relKey])}`;
    return { id: r.id, label: LANG[r.id].name, segs, text, tip, tipText: `${LANG[r.id].name} on ${hn}: dev build ${text}` };
  });
  const linux = D["build-disk"].every((r) => r.linux_dev_project_kb !== "" && r.linux_toolchain_mb !== "");
  const el = $("c-build-disk");
  if (el) {
    // The shared std cache is written once per machine, not per project:
    // a switch leaves it out of the bars, the scale and the best-to-worst sort.
    const draw = (withShared) => {
      renderPanels(el, [
        { title: "Mac (M1 Pro): dev build (MB)", rows: mkDev("mDevP", "mSh", "mDevT", "mRelP", "Mac (M1 Pro)", withShared) },
        ...(linux ? [{ title: "gpu-box (Linux): dev build (MB)", rows: mkDev("lDevP", "lSh", "lDevT", "lRelP", "gpu-box", withShared) }] : []),
      ], { title: "Development build disk usage", valW: 112 });
      el.insertAdjacentHTML("afterbegin", legendHTML([
        `<span class="sw" style="background:var(--text-2)"></span> project dev build (debug + tests, MiB)`,
        ...(withShared ? [`<span class="sw" style="background:var(--text-2);opacity:.35"></span> shared std cache (written once per machine)`] : []),
        "smaller is better",
      ]) + `<label class="segswitch"><input type="checkbox" ${withShared ? "checked" : ""}> include the shared std cache</label>`);
      el.querySelector(".segswitch input").addEventListener("change", (e) => draw(e.target.checked));
    };
    draw(true);
  }
  const tel = $("c-toolchain-disk");
  if (tel) {
    const tcOrder = rows.slice().sort((a, b) => (a.mTc + a.lTc) - (b.mTc + b.lTc));
    const mkTC = (tcKey, noteKey, hn) => tcOrder.map((r) => r[tcKey] === 0
      ? { id: r.id, label: LANG[r.id].name, na: "Command Line Tools only", tip: `<b>${LANG[r.id].name}</b> · ${hn}<br>${esc(r[noteKey])}` }
      : {
        id: r.id, label: LANG[r.id].name, v: r[tcKey], text: fmtTC(r[tcKey]),
        tip: `<b>${LANG[r.id].name}</b> · ${hn}<br>toolchain: ${fmtTC(r[tcKey])}<br>${esc(r[noteKey])}`,
        tipText: `${LANG[r.id].name} toolchain on ${hn}: ${fmtTC(r[tcKey])}`,
      });
    renderPanels(tel, [
      { title: "Mac (M1 Pro) toolchain (excl. 1.35 GB CLT)", rows: mkTC("mTc", "mTcNote", "Mac (M1 Pro)") },
      ...(linux ? [{ title: "gpu-box (Linux) toolchain", rows: mkTC("lTc", "lTcNote", "gpu-box") }] : []),
    ], { title: "Installed toolchain size", valW: 72 });
    tel.insertAdjacentHTML("afterbegin", legendHTML(["bar: installed toolchain size in MB (Mac excludes Apple's 1.35 GB Command Line Tools)"]));
  }
  const trs = rows.map((r) => linux ? [
    langCell(r.id),
    `${fmtMB(r.mRelP)} / ${fmtMB(r.lRelP)}`,
    `${fmtMB(r.mDevP)} / ${fmtMB(r.lDevP)}`,
    r.mSh > 0 || r.lSh > 0 ? `${fmtMB(r.mSh)} / ${fmtMB(r.lSh)}` : "none",
    fmtTC(r.mTc),
    fmtTC(r.lTc),
  ] : [langCell(r.id), fmtMB(r.mRelP), fmtMB(r.mDevP), r.mSh > 0 ? fmtMB(r.mSh) : "none", fmtTC(r.mTc)]);
  put("t-build-disk", details("Show the table", table(
    linux ? ["port", "release (Mac / Linux)", "dev (Mac / Linux)", "shared std (Mac / Linux)", "Mac toolchain", "Linux toolchain"]
      : ["port", "release (Mac)", "dev (Mac)", "shared std (Mac)", "Mac toolchain"],
    trs, { numCols: linux ? [1, 2, 3, 4, 5] : [1, 2, 3, 4] }
  )));
}

function sizeSections(D) {
  // Compiled, self-contained binaries only; Python and TypeScript need a
  // 60 to 100 MB runtime and are described in the table below.
  const mb = (b) => { const x = b / 1e6; return x < 5 ? fx(x, 2) : fx(x, 1); };
  const NEEDS_RUNTIME = ["py", "ts", "java", "ktjvm"];
  const rows = D.binaries.filter((r) => !NEEDS_RUNTIME.includes(r.port) && /^\d+$/.test(r.mac_installed_bytes));
  const mk = (field, extra) => rows.map((r) => {
    const id = lid(r.port), v = field ? +r[field] : +(r.linux_stripped_bytes || r.linux_installed_bytes);
    return { id, label: LANG[id].name, v: v / 1e6, text: mb(v) + " MB" + (extra && extra[id] ? extra[id] : ""), sortKey: +r.mac_installed_bytes,
      tip: `<b>${LANG[id].name}</b><br>Mac: ${mb(+r.mac_installed_bytes)} MB<br>gpu-box: ${mb(+r.linux_installed_bytes)} MB installed, ${mb(+r.linux_stripped_bytes)} MB stripped<br>third-party deps: ${esc(r.third_party_deps)}`,
      tipText: `${LANG[id].name}: ${mb(v)} megabytes` };
  });
  // Raspberry Pi (arm64), when data/binaries-pi.csv is present.
  const P = D["binaries-pi"] || [];
  const macBytes = Object.fromEntries(D.binaries.map((r) => [lid(r.port), +r.mac_installed_bytes]));
  const piRows = P.filter((r) => !NEEDS_RUNTIME.includes(r.port) && /^\d+$/.test(r.pi_installed_bytes)).map((r) => {
    const id = lid(r.port), v = +(r.pi_stripped_bytes || r.pi_installed_bytes);
    return { id, label: LANG[id].name, v: v / 1e6, text: mb(v) + " MB" + (id === "objc" ? " + 5.6 MB GNUstep" : ""), sortKey: macBytes[id],
      tip: `<b>${LANG[id].name}</b> · Raspberry Pi 4 (arm64)<br>${mb(+r.pi_installed_bytes)} MB installed${r.pi_stripped_bytes ? `, ${mb(+r.pi_stripped_bytes)} MB stripped` : ""}<br>third-party deps: ${esc(r.third_party_deps)}`,
      tipText: `${LANG[id].name} on the Raspberry Pi: ${mb(v)} megabytes` };
  });
  // Windows 11, when data/binaries-win.csv is present. C# there is a
  // framework-dependent apphost (no MSVC linker for NativeAOT), so it joins
  // the ports that need a runtime; TypeScript's Bun executable is 110 MB.
  const W = D["binaries-win"] || [];
  const winRows = W.filter((r) => ![...NEEDS_RUNTIME, "cs"].includes(lid(r.target)) && r.target !== "bedside" && /^\d+$/.test(r.bytes)).map((r) => {
    const id = lid(r.target), v = +r.bytes;
    return { id, label: LANG[id].name, v: v / 1e6, text: mb(v) + " MB", sortKey: macBytes[id],
      tip: `<b>${LANG[id].name}</b> · Windows 11<br>${mb(v)} MB (${esc(r.binary_path.split("/").pop())})`,
      tipText: `${LANG[id].name} on Windows: ${mb(v)} megabytes` };
  });
  const el = $("c-size");
  renderPanels(el, [
    { title: "Mac (installed, stripped)", rows: sortRows(mk("mac_installed_bytes")) },
    { title: "gpu-box (stripped)", rows: sortRows(mk(null, { objc: " + 5.5 MB GNUstep" })) },
    ...(piRows.length ? [{ title: "Raspberry Pi 4 (arm64, stripped)", rows: sortRows(piRows) }] : []),
    ...(winRows.length ? [{ title: "Windows 11 (x86-64 .exe)", rows: sortRows(winRows) }] : []),
  ], { title: "Binary size", valW: 130 });
  el.insertAdjacentHTML("afterbegin", legendHTML(["bar: binary size in MB (1 MB = 1,000,000 bytes); smaller is better"]));
  const sz = (s) => /^\d+$/.test(s) ? mb(+s) + " MB" : esc(s.replace(/(\d{4,})/g, (n) => mb(+n) + " MB"));
  const both = (inst, strip) => strip && strip !== inst ? `${sz(inst)} / ${sz(strip)}` : sz(inst);
  const piOf = (id) => P.find((x) => lid(x.port) === id);
  const winOf = (id) => {
    const w = W.find((x) => lid(x.target) === id);
    if (!w) return "-";
    if (!/^\d+$/.test(w.bytes)) return "interpreted";
    return sz(w.bytes) + ({ cs: " + .NET 10 runtime", java: " + JDK 27", ktjvm: " + JDK 27" }[id] || "");
  };
  const trs = D.binaries.map((r) => {
    const pr = piOf(lid(r.port));
    return [langCell(lid(r.port)), sz(r.mac_installed_bytes), both(r.linux_installed_bytes, r.linux_stripped_bytes),
      ...(P.length ? [pr ? both(pr.pi_installed_bytes, pr.pi_stripped_bytes) : "-"] : []),
      ...(W.length ? [winOf(lid(r.port))] : []),
      esc(r.linux_runtime_needed), esc(r.third_party_deps)];
  });
  put("t-size", details("Show the table", table(["port", "Mac", "gpu-box (installed / stripped)", ...(P.length ? ["Raspberry Pi 4, arm64 (installed / stripped)"] : []), ...(W.length ? ["Windows 11"] : []), "needs on Linux beyond libc", "third-party packages"], trs,
    { caption: "Installed artifacts. macOS binaries are stripped as installed; on macOS every port uses only system libraries except where the runtime is named." + (P.length ? " The Raspberry Pi needs the same runtimes as gpu-box, built for arm64 (its Python is Debian's 3.13)." : ""), numCols: [1, 2, ...(P.length ? [3] : []), ...(W.length ? [P.length ? 4 : 3] : [])] })));
}

// Windows 11 CLI latency (latency-win.csv): one-shot commands against each
// port's own scratch daemon, median of 5 runs. Root bedside is included.
function winLatencySections(D) {
  const L = D["latency-win"] || [];
  const el = $("c-lat-win");
  if (!el || !L.length) { const sec = $("win-lat"); if (sec) sec.hidden = true; return; }
  const name = (t) => t === "bedside" ? "bedside" : LANG[lid(t)].name;
  const idOf = (t) => t === "bedside" ? "rs" : lid(t);
  const targets = [...new Set(L.map((r) => r.target))];
  const get = (t, test) => L.find((r) => r.target === t && r.test === test);
  const ms = (v) => v >= 100 ? fx(v, 0) : fx(v, 1);
  const TESTS = [["status", "status"], ["export", "export --since 1h --csv"], ["summary", "summary --since 1h"], ["fsck", "fsck"]];
  const order = targets.slice().sort((a, b) => +get(a, "status").ms_median - +get(b, "status").ms_median);
  renderPanels(el, TESTS.map(([test, cmd]) => ({
    title: cmd,
    rows: order.map((t) => {
      const r = get(t, test);
      if (!r || +r.ok === 0) return { id: idOf(t), label: name(t), na: "failed" };
      return { id: idOf(t), label: name(t), v: +r.ms_median, lo: +r.ms_min, hi: +r.ms_max, text: ms(+r.ms_median) + " ms", light: t === "bedside",
        tip: `<b>${esc(name(t))}</b> · Windows 11, <code>${esc(cmd)}</code><br>median ${ms(+r.ms_median)} ms (${ms(+r.ms_min)}-${ms(+r.ms_max)} over ${r.ok} runs)<br>peak working set ${fx(+r.peak_ws_mb, 1)} MB`,
        tipText: `${name(t)}, ${cmd}: median ${ms(+r.ms_median)} milliseconds` };
    }),
  })), { title: "Windows 11 CLI latency", valW: 70 });
  el.insertAdjacentHTML("afterbegin", legendHTML(["bar: median of 5 runs, ms", `<span class="whisk" aria-hidden="true"></span> fastest to slowest run`, "pale bar: root <code>bedside</code>, today's Rust program"]));
  const cols = [...TESTS, ["dump_160x48", "--dump 160x48"]];
  const trs = targets.map((t) => [t === "bedside" ? `<span class="sw" style="background:${color("rs")};opacity:.45" aria-hidden="true"></span> bedside (root, today)` : langCell(lid(t)),
    ...cols.map(([test]) => { const r = get(t, test); return r ? ms(+r.ms_median) : "-"; })]);
  put("t-lat-win", details("Show the table", table(["port", ...cols.map(([, c]) => `<code>${esc(c)}</code> ms`)], trs,
    { caption: "Median wall time of 5 runs on Windows 11; 375 of 375 runs exited 0.", numCols: [1, 2, 3, 4, 5] })));
}

function locSections(D) {
  const rows = D.loc.map((r) => ({ id: lid(r.port), s: +r.source_lines, t: +r.test_lines, tot: +r.total_lines }))
    .sort((a, b) => a.tot - b.tot);
  const el = $("c-loc");
  const svgRows = rows.map((r) => ({
    id: r.id, label: r.id === "kt" ? "Kotlin (both)" : LANG[r.id].name, segs: [{ v: r.s, fill: color(r.id) }, { v: r.t, fill: color(r.id), opacity: 0.4 }],
    text: int(r.tot), tip: `<b>${LANG[r.id].name}</b><br>source ${int(r.s)}<br>tests ${int(r.t)}<br>total ${int(r.tot)}`,
    tipText: `${LANG[r.id].name}: ${int(r.s)} source, ${int(r.t)} tests, ${int(r.tot)} total lines`,
  }));
  renderPanels(el, [{ rows: svgRows }], { title: "Lines of code", width: 640, valW: 60, labelW: 100 });
  el.insertAdjacentHTML("afterbegin", legendHTML([`<span class="sw" style="background:var(--text-2)"></span> source`, `<span class="sw" style="background:var(--text-2);opacity:.4"></span> tests (lighter shade of the same colour)`, "label: total"]));
  put("t-loc", details("Show the table", table(["port", "source", "tests", "total"], rows.map((r) => [langCell(r.id), int(r.s), int(r.t), int(r.tot)]), { numCols: [1, 2, 3] })));
}

// ------------------------------------------------ correctness
function paritySections(D) {
  // Summary: check groups identical to Zig, per host (live-daemon rows and the auth group excluded).
  const skip = (c) => c.startsWith("dump-real-daemon") || c.startsWith("hostile-auth");
  const sumRow = (f, id) => {
    const rs = (D[f] || []).filter((r) => lid(r.impl) === id && !skip(r.check));
    if (!rs.length) return { txt: "–", bad: [] };
    const bad = rs.filter((r) => !["ok", "identical"].includes(r.status));
    return { txt: `${rs.length - bad.length}/${rs.length}`, bad: bad.map((r) => `${esc(r.check)} (${r.status}${r.bad ? ` ${r.bad}/${r.n}` : ""})`) };
  };
  const hasPi = (D["parity-pi"] || []).length > 0;
  const PW = D["parity-win"] || [];
  const winTxt = (id) => { const w = PW.find((x) => lid(x.target) === id); return w ? `${w.passed}/${w.total}` : "–"; };
  const sTrs = LANGS.filter((l) => l.id !== "zig" && ["parity-mac", "parity-gpu", "parity-pi"].some((f) => (D[f] || []).some((r) => lid(r.impl) === l.id))).map((l) => {
    const m = sumRow("parity-mac", l.id), g = sumRow("parity-gpu", l.id), pi = sumRow("parity-pi", l.id);
    const notes = [...m.bad.map((b) => "Mac: " + b), ...g.bad.map((b) => "gpu-box: " + b), ...pi.bad.map((b) => "Raspberry Pi: " + b)];
    return [langCell(l.id), m.txt, g.txt, ...(hasPi ? [pi.txt] : []), ...(PW.length ? [winTxt(l.id)] : []), notes.length ? notes.join("; ") : "none"];
  });
  // gpu-box may still be an earlier run that covered fewer implementations
  // (the site falls back to it until the current round's file exists).
  const nImpl = (f) => new Set((D[f] || []).map((r) => lid(r.impl))).size;
  const gpuOlder = nImpl("parity-gpu") < nImpl("parity-mac");
  const gpuNote = gpuOlder ? ` The gpu-box column is the 7 December run, which covered ${nImpl("parity-gpu")} implementations (– = not in that run); this round's gpu-box run is not in yet.` : "";
  const piNote = hasPi ? " The Raspberry Pi column is the harness's quick mode (fewer cases per group), run after the arm64 fixes; its <code>cli</code> differences are the clock-anchored summary start and end times." : "";
  const winNote = PW.length ? ` The Windows 11 column is a different, native check set (no pty on Windows, so not the harness): ${PW[0].total} end-to-end checks per port, including root <code>bedside fsck</code> reading the port's data directory; Swift and Objective-C have no Windows toolchain.` : "";
  const nNum = 2 + (hasPi ? 1 : 0) + (PW.length ? 1 : 0);
  put("t-parity-sum", table(["implementation", "Mac", "gpu-box", ...(hasPi ? ["Raspberry Pi 4 (quick)"] : []), ...(PW.length ? ["Windows 11 (native checks)"] : []), "differences"], sTrs,
    { caption: "Check groups matching the Zig reference (live-daemon rows and the auth group left out)." + gpuNote + piNote + winNote, numCols: Array.from({ length: nNum }, (_, i) => i + 1) }));

  const label = { ok: "✓", identical: "✓", differs: "≠", crash: "✕", hang: "⧗" };
  const cls = { ok: "st-ok", identical: "st-ok", differs: "st-diff", crash: "st-crash", hang: "st-crash" };
  const word = { ok: "ok", identical: "identical", differs: "differs", crash: "crash", hang: "hang" };
  for (const [f, hn0, id] of [["parity-mac", "Mac (M1 Pro)", "t-parity-mac"], ["parity-gpu", "gpu-box", "t-parity-gpu"], ["parity-pi", "Raspberry Pi 4 (arm64), quick mode", "t-parity-pi"]]) {
    if (!(D[f] || []).length || !$(id)) continue;
    const hn = f === "parity-gpu" && gpuOlder ? "gpu-box, 7 December run" : hn0;
    const checks = [...new Set(D[f].map((r) => r.check))];
    const trs = checks.map((c) => [esc(c), ...LANGS.filter((l) => D[f].some((x) => lid(x.impl) === l.id)).map((l) => {
      const r = D[f].find((x) => x.check === c && lid(x.impl) === l.id);
      if (!r) return `<span class="st st-na" title="not run">–</span>`;
      const t = `${word[r.status] || r.status}: ${r.bad} of ${r.n} cases differ`;
      const shown = r.status === "differs" || r.status === "crash" || r.status === "hang" ? `${label[r.status]} ${r.bad}/${r.n}` : label[r.status] || r.status;
      return `<span class="st ${cls[r.status] || ""}" title="${esc(t)}">${shown}</span>`;
    })]);
    put(id, details(`Show every check on ${hn} (${checks.length} checks × ${new Set(D[f].map((r) => lid(r.impl))).size} implementations)`,
      `<p class="small muted">✓ identical to Zig or ok · ≠ differs (cases that differ / cases run) · ✕ crash · ⧗ hang. The <code>dump-real-daemon-*</code> rows render live daemons one after another and are left out of the score.</p>` +
      table(["check", ...LANGS.filter((l) => D[f].some((x) => lid(x.impl) === l.id)).map((l) => esc(l.name))], trs, { cls: "matrix" })));
  }
}

// Kotlin/Native and Kotlin/JVM are one codebase; the bug and effort rows
// ("kt") cover both builds.
const codebaseName = (id) => id === "kt" ? "Kotlin (both)" : LANG[id].name;

function bugSections(D) {
  const rows = D["zig-bugs-found"].map((r) => {
    const id = r.port === "harness" ? "harness" : lid(r.port);
    const n = parseInt(r.bugs_in_zig_reported, 10);
    const name = id === "harness" ? "parity harness" : codebaseName(id);
    return { id, label: name, v: n, text: r.bugs_in_zig_reported, hl: r.highlights, src: r.source,
      tip: `<b>${id === "harness" ? "the parity harness" : name}</b>: ${esc(r.bugs_in_zig_reported)}<br>${esc(r.highlights)}`,
      tipText: `${name}: ${r.bugs_in_zig_reported} Zig bugs` };
  });
  const el = $("c-bugs");
  renderPanels(el, [{ rows: rows.sort((a, b) => b.v - a.v) }], { better: "higher", title: "Zig bugs found by each port", width: 640, labelW: 110, valW: 190 });
  el.insertAdjacentHTML("afterbegin", legendHTML(["bar: new Zig bugs each port's notes list (already-listed bugs not counted again); grey: found by the parity harness, not a port"]));
}

function effortSections(D) {
  const E = D.effort.filter((r) => r.port !== "shared");
  const g = (r, k) => +r[k];
  const rows = E.map((r) => {
    const id = lid(r.port);
    return { id, r,
      fv: [g(r, "first version calls"), g(r, "first version active_h")],
      fc: [g(r, "features calls") + g(r, "catch-up calls"), g(r, "features active_h") + g(r, "catch-up active_h")],
      fx: [g(r, "fixes calls"), g(r, "fixes active_h")],
      qa: [g(r, "audit/QA calls"), g(r, "audit/QA active_h")] };
  });
  // First version only, in each language's colour.
  const fvRows = rows.slice().sort((a, b) => a.fv[1] - b.fv[1]).map((x) => ({
    id: x.id, label: codebaseName(x.id), v: x.fv[1], text: `${fxh(x.fv[1], 1)} h`,
    tip: `<b>${codebaseName(x.id)}</b><br>first version: ${int(x.fv[0])} tool calls, ${fxh(x.fv[1], 1)} active hours`,
    tipText: `${codebaseName(x.id)}: first version ${fxh(x.fv[1], 1)} active hours, ${int(x.fv[0])} tool calls`,
  }));
  renderPanels($("c-effort-first"), [{ rows: fvRows }], { title: "First version, active hours", width: 640, valW: 60 });
  $("c-effort-first").insertAdjacentHTML("afterbegin", legendHTML(["bar: active hours to write the first version; fewer is quicker"]));

  const PH = [["fv", "first version", "var(--phase-1)"], ["fc", "features + catch-up", "var(--phase-2)"], ["fx", "fixes", "var(--phase-3)"], ["qa", "audit/QA", "var(--phase-4)"]];
  const stRows = rows.slice().sort((a, b) => +a.r["total active_h"] - +b.r["total active_h"]).map((x) => ({
    id: x.id, label: codebaseName(x.id), segs: PH.map(([k, , fill]) => ({ v: x[k][1], fill })), text: `${fxh(+x.r["total active_h"], 1)} h`,
    tip: `<b>${codebaseName(x.id)}</b> · total ${fxh(+x.r["total active_h"], 1)} active h, ${int(+x.r["total calls"])} calls<br>` +
      PH.map(([k, n]) => `${n}: ${int(x[k][0])} calls, ${fxh(x[k][1], 1)} h`).join("<br>"),
    tipText: `${codebaseName(x.id)}: total ${fxh(+x.r["total active_h"], 1)} active hours; ` + PH.map(([k, n]) => `${n} ${fxh(x[k][1], 1)} h`).join(", "),
  }));
  renderPanels($("c-effort-total"), [{ rows: stRows }], { title: "Active hours by phase", width: 640, valW: 60 });
  $("c-effort-total").insertAdjacentHTML("afterbegin", legendHTML(PH.map(([, n, fill]) => `<span class="sw" style="background:${fill}"></span> ${n}`)));

  const trs = rows.map((x) => [langCell(x.id, codebaseName(x.id)), `${int(x.fv[0])}, ${fxh(x.fv[1], 1)}`, `${int(x.fc[0])}, ${fxh(x.fc[1], 1)}`, `${int(x.fx[0])}, ${fxh(x.fx[1], 1)}`,
    `${int(x.qa[0])}, ${fxh(x.qa[1], 1)}`, int(+x.r["total calls"]), fxh(+x.r["total active_h"], 1), fxh(+x.r["output Mtok"], 2), fxh(+x.r["processed Mtok"], 0), x.r.agents]);
  put("t-effort", details("Show the table", table(["port", "first version: calls, active h", "features + catch-up: calls, active h", "fixes: calls, active h", "audit/QA: calls, active h", "total calls", "total active h", "output Mtok", "processed Mtok", "agents"], trs, { numCols: [1, 2, 3, 4, 5, 6, 7, 8, 9] })));
}

function langKey() {
  const el = $("langkey");
  if (el) el.innerHTML = LANGS.map((l) => `<li><span class="sw" style="background:${color(l.id)}" aria-hidden="true"></span>${esc(l.name)}${l.id === "zig" ? " (reference)" : ""}</li>`).join("");
}

// ---------------------------------------------------------------- main
const PAGE_SECTIONS = [
  { id: "c-idle-cpu", fn: idleSections, files: ["idle", "idle-background", "procs", "procs-background"] },
  { id: "c-tui-cpu", fn: tuiSections, files: ["tui", "tui-background", "fleet", "fleet-background", "fleet-remote", "fleet-remote-background"] },
  { id: "c-lat-first", fn: latencySections, files: ["latency"] },
  { id: "c-lat-win", fn: winLatencySections, files: [] },
  { id: "c-build-clean", fn: buildSections, files: ["builds", "toolchains"] },
  { id: "c-build-disk", fn: buildDiskSections, files: ["build-disk"] },
  { id: "c-size", fn: sizeSections, files: ["binaries"] },
  { id: "c-loc", fn: locSections, files: ["loc"] },
  { id: "t-parity-sum", fn: paritySections, files: ["parity-mac", "parity-gpu"] },
  { id: "c-bugs", fn: bugSections, files: ["zig-bugs-found"] },
  { id: "c-effort-first", fn: effortSections, files: ["effort"] },
];

async function main() {
  langKey();
  const active = PAGE_SECTIONS.filter((s) => $(s.id));
  const onPage = (id) => active.some((s) => s.id === id);
  if (!active.length) {
    document.documentElement.dataset.ready = "1";
    return;
  }
  const needed = [...new Set(active.flatMap((s) => s.files))];
  let D;
  try {
    const texts = await Promise.all(needed.map((f) => fetch(`data/${f}.csv`).then((r) => { if (!r.ok) throw new Error(`data/${f}.csv: HTTP ${r.status}`); return r.text(); })));
    D = Object.fromEntries(needed.map((f, i) => [f, parseCSV(texts[i])]));
    // Optional Raspberry Pi files: appended rows, or (binaries, parity) a
    // dataset of their own. A missing file leaves the page as it was.
    const extra = [...needed.filter((f) => PI_APPEND.includes(f)), ...needed.filter((f) => f === "binaries" || f === "parity-mac")];
    const piTexts = await Promise.all(extra.map((f) => {
      const name = f === "parity-mac" ? "parity-pi" : `${f}-pi`;
      return fetch(`data/${name}.csv`).then((r) => (r.ok ? r.text() : null), () => null);
    }));
    extra.forEach((f, i) => {
      if (piTexts[i] == null) return;
      const rows = parseCSV(piTexts[i]);
      if (PI_APPEND.includes(f)) D[f] = D[f].concat(rows);
      else D[f === "parity-mac" ? "parity-pi" : `${f}-pi`] = rows;
    });
    // Optional native Windows 11 files (docs/shootout/*-win.csv).
    const win = [["idle-win", onPage("c-idle-cpu")], ["binaries-win", onPage("c-size")], ["latency-win", onPage("c-lat-win")],
      ["parity-win", onPage("t-parity-sum")]].filter(([, on]) => on).map(([f]) => f);
    const winTexts = await Promise.all(win.map((f) => fetch(`data/${f}.csv`).then((r) => (r.ok ? r.text() : null), () => null)));
    win.forEach((f, i) => {
      if (winTexts[i] == null) return;
      const rows = parseCSV(winTexts[i]);
      if (f === "idle-win") D.idle = D.idle.concat(winIdleRows(rows));
      else D[f] = rows;
    });
  } catch (e) {
    for (const el of document.querySelectorAll(".chart")) el.innerHTML = `<p class="loaderr">Could not load the data (${esc(e.message)}). Serve the site over HTTP, e.g. <code>python3 -m http.server --directory site</code>.</p>`;
    return;
  }
  for (const s of active) {
    try { s.fn(D); } catch (e) { console.error(s.fn.name, e); }
  }
  document.documentElement.dataset.ready = "1";
}
main();
