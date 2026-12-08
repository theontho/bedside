// Draw a captured terminal screen (tmux capture-pane -e -p output) in a
// plain phone-shaped frame and save it as a PNG. Used by tools/shoot-phone.sh.
//
//   node tools/shoot-phone.js SCREEN.ans COLS ROWS OUT.png
//
// Needs xterm.js, its WebGL addon and playwright-core, installed with
// `npm install --prefix ~/.cache/vitals-shot @xterm/xterm @xterm/addon-webgl
// playwright-core` (XTERM_DIR names another directory; it may also hold
// xterm.js, xterm.css and addon-webgl.js directly; PLAYWRIGHT names another
// playwright-core module), and a Chromium (CHROME, else Playwright's download
// cache); see tools/shoot-phone.sh.
const fs = require('fs'), path = require('path'), os = require('os');
const [ans, cols, rows, out] = process.argv.slice(2);
if (!out) { console.error('usage: shoot-phone.js SCREEN.ans COLS ROWS OUT.png'); process.exit(2); }
const xdir = process.env.XTERM_DIR || path.join(os.homedir(), '.cache', 'vitals-shot');
const { chromium } = require(process.env.PLAYWRIGHT ||
  (fs.existsSync(path.join(xdir, 'node_modules', 'playwright-core')) ? path.join(xdir, 'node_modules', 'playwright-core') : 'playwright-core'));
// xterm.js files: flat in XTERM_DIR, or as `npm install --prefix XTERM_DIR` puts them.
const xfile = {
  'xterm.js': ['xterm.js', 'node_modules/@xterm/xterm/lib/xterm.js'],
  'xterm.css': ['xterm.css', 'node_modules/@xterm/xterm/css/xterm.css'],
  'addon-webgl.js': ['addon-webgl.js', 'node_modules/@xterm/addon-webgl/lib/addon-webgl.js'],
};

// Address every row explicitly, so a line as wide as the terminal never wraps.
const lines = fs.readFileSync(ans, 'utf8').replace(/\n$/, '').split('\n');
const screen = '\x1b[?25l' + lines.map((l, i) => `\x1b[${i + 1};1H\x1b[0m` + l).join('') + '\x1b[0m';

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vitals-shot-'));
for (const [f, where] of Object.entries(xfile)) {
  const src = where.map(w => path.join(xdir, w)).find(fs.existsSync);
  if (!src) { console.error(`shoot-phone: ${f} not found in ${xdir} (see tools/shoot-phone.sh)`); process.exit(1); }
  fs.copyFileSync(src, path.join(dir, f));
}
fs.writeFileSync(path.join(dir, 'index.html'), `<!DOCTYPE html><html><head><meta charset="utf-8">
<link rel="stylesheet" href="xterm.css"><script src="xterm.js"></script><script src="addon-webgl.js"></script>
<style>
/* drawn at twice the size with a device scale factor of 1: the WebGL renderer
   mis-scales its canvas with deviceScaleFactor 2 in headless Chromium */
html,body{margin:0;background:transparent}
/* a generic phone: rounded body, a bezel and a rounded screen; no brand marks */
#phone{position:absolute;left:80px;top:80px;padding:116px 36px 92px 36px;border-radius:128px;
  background:linear-gradient(145deg,#3a3a3e,#1b1b1d);box-shadow:0 0 0 4px #0d0d0e,0 36px 100px rgba(0,0,0,.35)}
#slot{position:absolute;top:48px;left:50%;width:156px;height:16px;margin-left:-78px;border-radius:8px;background:#0b0b0c}
#screen{background:#000;border-radius:80px;padding:60px 24px 68px 24px;overflow:hidden}
.xterm .xterm-viewport{overflow:hidden!important;background:#000!important}
</style></head><body>
<div id="phone"><div id="slot"></div><div id="screen"><div id="t"></div></div></div>
<script>
window.done = (async () => {
  await document.fonts.load('28px Menlo');
  const t = new Terminal({cols:${+cols}, rows:${+rows}, fontFamily:'Menlo', fontSize:28, lineHeight:1.0,
    theme:{background:'#000000', foreground:'#d0d0d0'}, customGlyphs:true, scrollback:0});
  t.open(document.getElementById('t'));
  try { t.loadAddon(new WebglAddon.WebglAddon()); } catch (e) { console.log('no webgl', e); }
  await new Promise(r => t.write(${JSON.stringify(screen)}, r));
  await new Promise(r => setTimeout(r, 400));
  const b = document.getElementById('phone').getBoundingClientRect();
  return [b.right, b.bottom];
})();
</script></body></html>`);

// A Chromium: CHROME, else the newest one Playwright downloaded, else
// playwright-core's own choice.
function chrome() {
  if (process.env.CHROME) return process.env.CHROME;
  const cache = process.platform === 'darwin'
    ? path.join(os.homedir(), 'Library', 'Caches', 'ms-playwright')
    : path.join(os.homedir(), '.cache', 'ms-playwright');
  const tails = [
    'chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing',
    'chrome-mac/Chromium.app/Contents/MacOS/Chromium', 'chrome-linux/chrome', 'chrome-linux64/chrome'];
  let dirs = [];
  try { dirs = fs.readdirSync(cache).filter(d => /^chromium-\d+$/.test(d)).sort((a, b) => b.split('-')[1] - a.split('-')[1]); } catch (e) {}
  for (const d of dirs) for (const t of tails) { const f = path.join(cache, d, t); if (fs.existsSync(f)) return f; }
  return undefined;
}

(async () => {
  const b = await chromium.launch({ executablePath: chrome(), args: ['--use-angle=metal', '--enable-gpu'] });
  try {
    const p = await b.newPage({ viewport: { width: 2000, height: 2800 }, deviceScaleFactor: 1 });
    p.on('console', m => console.log('console:', m.text()));
    await p.goto('file://' + path.join(dir, 'index.html'));
    const [r, bt] = await p.evaluate(() => window.done);
    await p.screenshot({ path: out, omitBackground: true, clip: { x: 0, y: 0, width: Math.ceil(r + 80), height: Math.ceil(bt + 80) } });
  } finally {
    await b.close();
    fs.rmSync(dir, { recursive: true, force: true });
  }
})();
