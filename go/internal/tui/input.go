package tui

import (
	"strconv"

	"vitals/internal/sys"
)

// ---------------------------------------------------------------- clicks

// Nav is scrolling that keys, the wheel, swipes and the "more" counts share.
const (
	navUp = iota
	navDown
	navPageUp
	navPageDown
	navHome
	navEnd
)

type actKind uint8

const (
	actNone  actKind = iota
	actKey           // n: the key
	actHost          // n: host index
	actNav           // n: a nav constant
	actProcs         // the process list: the wheel scrolls it; a click does nothing
)

// Act is what a click does. Every target is something on screen with a key
// equivalent: a key, a host (its number key or card), or scrolling.
type Act struct {
	kind actKind
	n    int
}

type Hit struct {
	x, y, w, h int
	act        Act
}

const maxHits = 320

// Hits are the clickable areas of the last frame, in screen cells. A page
// taller than the window is drawn with dy rows scrolled away and clipH rows
// shown: areas are moved and cut to what is on screen.
type Hits struct {
	items []Hit
	dy    int
	clipH int // < 0: no limit
}

func (h *Hits) clear() {
	h.items = h.items[:0]
	h.dy = 0
	h.clipH = -1
}

// add returns whether any of the area is on screen.
func (h *Hits) add(x, y, w, hh int, act Act) bool {
	if w <= 0 || hh <= 0 || len(h.items) == maxHits {
		return false
	}
	top := max(y, h.dy)
	bot := y + hh
	if h.clipH >= 0 {
		bot = min(bot, h.dy+h.clipH)
	}
	if bot <= top {
		return false
	}
	h.items = append(h.items, Hit{x, top - h.dy, w, bot - top, act})
	return true
}

// at is the topmost area at (x, y): later areas (tags in a border) are on
// top of earlier ones (the box).
func (h *Hits) at(x, y int) (Act, bool) {
	for i := len(h.items) - 1; i >= 0; i-- {
		t := h.items[i]
		if x >= t.x && x < t.x+t.w && y >= t.y && y < t.y+t.h {
			return t.act, true
		}
	}
	return Act{}, false
}

func (h *Hits) has(a Act) bool {
	for _, t := range h.items {
		if t.act == a {
			return true
		}
	}
	return false
}

// Hint is a footer hint ("b classic"); with an action it is clickable. join:
// no " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
type Hint struct {
	t    string
	act  *Act
	join bool
	st   *Style // nil: dim
}

// hintLine draws hints joined by " · " on row y. Hints from pin on (scroll
// counts) are kept in view: when the line is too long they are
// right-aligned and the others are cut before them.
func hintLine(s *Screen, y, w int, segs []Hint, pin int, hits *Hits) {
	if y >= s.H || w <= 0 {
		return
	}
	const sep = " · "
	total, pinned := 0, 0
	any := false
	for i, sg := range segs {
		if sg.t == "" {
			continue
		}
		n := ulen(sg.t)
		if any && !sg.join {
			n += 3
		}
		total += n
		if i >= pin {
			pinned += ulen(sg.t) + 3
		}
		any = true
	}
	split := total > w && pinned > 0 && pinned < w
	x := 0
	first := true
	full := false
	for i, sg := range segs {
		if sg.t == "" {
			continue
		}
		if split && i >= pin && x < w-pinned+3 {
			x = w - pinned + 3
			first = true
			full = false
		}
		if full {
			continue
		}
		lim := w
		if split && i < pin {
			lim = w - pinned
		}
		if !first && !sg.join {
			if x+3 >= lim {
				full = true
				continue
			}
			x += s.Text(x, y, sep, dimSt, lim-x)
		}
		first = false
		if x >= lim {
			full = true
			continue
		}
		sty := dimSt
		if sg.st != nil {
			sty = *sg.st
		}
		n := s.Text(x, y, sg.t, sty, lim-x)
		if sg.act != nil && hits != nil && n == ulen(sg.t) {
			hits.add(x, y, n, 1, *sg.act)
		}
		x += n
		if n < ulen(sg.t) {
			full = true
		}
	}
}

// ---------------------------------------------------------------- keys

const (
	keyPendMax = 32
	readMax    = 1024 // bytes per read of the terminal
	wheelLines = 3    // lines a wheel step scrolls the host view
	escJoinNs  = 50_000_000
)

type keyKind uint8

const (
	kByte keyKind = iota
	kCsi
	kSs3
	kMouse
	kIgnored
	kIncomplete
)

// Key is one parsed key: a byte, ESC [ params final, ESC O final, a mouse
// report, something skipped (alt+key, a lone ESC, a malformed sequence) or
// a sequence whose end is not in this read.
type Key struct {
	kind   keyKind
	b      byte // kByte; kSs3: the final (0 with modifiers)
	params string
	final  byte
	mouse  Mouse
}

const (
	evPress = iota
	evRelease
	evDrag
	evMove
	evWheelUp
	evWheelDown
	evOther
)

// Mouse is a mouse report. Coordinates are 0-based cells; wheel events (and
// phone swipes, which arrive as wheel events) have no release.
type Mouse struct {
	ev     int
	button uint8 // 0 left, 1 middle, 2 right
	x, y   int
}

// decodeMouse reads the button byte (legacy: already minus 32), 1-based
// coordinates and, for SGR, whether the final was 'm'.
func decodeMouse(cb uint32, x1, y1 int, released bool) Mouse {
	x, y := max(x1-1, 0), max(y1-1, 0)
	btn := uint8(cb & 3)
	if cb&64 != 0 && cb&128 == 0 {
		ev := evOther // horizontal wheel
		switch btn {
		case 0:
			ev = evWheelUp
		case 1:
			ev = evWheelDown
		}
		return Mouse{ev: ev, x: x, y: y}
	}
	if cb&128 != 0 {
		return Mouse{ev: evOther, x: x, y: y}
	}
	if cb&32 != 0 {
		ev := evDrag
		if btn == 3 {
			ev = evMove
		}
		return Mouse{ev: ev, button: btn, x: x, y: y}
	}
	if released {
		return Mouse{ev: evRelease, button: btn, x: x, y: y}
	}
	if btn == 3 { // legacy reports say "released" with button 3
		return Mouse{ev: evRelease, x: x, y: y}
	}
	return Mouse{ev: evPress, button: btn, x: x, y: y}
}

// parseU32 is Zig's parseInt(u32, s, 10): digits (and a leading '+') only.
func parseU32(s string) (uint32, bool) {
	if s != "" && s[0] == '+' {
		s = s[1:]
	}
	if s == "" {
		return 0, false
	}
	v, err := strconv.ParseUint(s, 10, 32)
	if err != nil {
		return 0, false
	}
	for i := 0; i < len(s); i++ {
		if s[i] < '0' || s[i] > '9' {
			return 0, false
		}
	}
	return uint32(v), true
}

// parseSgrMouse reads "<b;x;y" with final M (press, drag, wheel) or m.
func parseSgrMouse(params string, final byte) (Mouse, bool) {
	if len(params) < 2 || params[0] != '<' {
		return Mouse{}, false
	}
	var v [3]uint32
	rest := params[1:]
	for i := 0; i < 3; i++ {
		j := len(rest)
		for k := 0; k < len(rest); k++ {
			if rest[k] == ';' {
				j = k
				break
			}
		}
		if i < 2 && j == len(rest) {
			return Mouse{}, false
		}
		if i == 2 && j != len(rest) {
			return Mouse{}, false
		}
		n, ok := parseU32(rest[:j])
		if !ok {
			return Mouse{}, false
		}
		v[i] = n
		if j < len(rest) {
			rest = rest[j+1:]
		}
	}
	return decodeMouse(v[0], int(v[1]), int(v[2]), final == 'm'), true
}

// parseKey reads the next key of b (non-empty) and its length. Complete CSI
// and SS3 sequences are one key, so F2 (ESC O Q) is not ESC, O, Q; mouse
// reports are one key, so their coordinates are never read as keys.
func parseKey(b []byte) (Key, int) {
	if b[0] != 0x1b {
		return Key{kind: kByte, b: b[0]}, 1
	}
	if len(b) == 1 {
		return Key{kind: kIgnored}, 1
	}
	switch b[1] {
	case '[':
		if len(b) >= 3 && b[2] == 'M' {
			if len(b) < 6 {
				return Key{kind: kIncomplete}, len(b)
			}
			if b[3] < 32 || b[4] <= 32 || b[5] <= 32 {
				return Key{kind: kIgnored}, 6
			}
			return Key{kind: kMouse, mouse: decodeMouse(uint32(b[3]-32), int(b[4]-32), int(b[5]-32), false)}, 6
		}
		i := 2
		for i < len(b) && b[i] >= 0x30 && b[i] <= 0x3f {
			i++
		}
		pend := i
		for i < len(b) && b[i] >= 0x20 && b[i] <= 0x2f {
			i++
		}
		if i == len(b) {
			return Key{kind: kIncomplete}, len(b)
		}
		if b[i] >= 0x40 && b[i] <= 0x7e {
			params := string(b[2:pend])
			if len(params) > 0 && params[0] == '<' && (b[i] == 'M' || b[i] == 'm') {
				if m, ok := parseSgrMouse(params, b[i]); ok {
					return Key{kind: kMouse, mouse: m}, i + 1
				}
				return Key{kind: kIgnored}, i + 1
			}
			return Key{kind: kCsi, params: params, final: b[i]}, i + 1
		}
		return Key{kind: kIgnored}, i
	case 'O':
		i := 2
		for i < len(b) && ((b[i] >= '0' && b[i] <= '9') || b[i] == ';') {
			i++
		}
		if i == len(b) {
			return Key{kind: kIncomplete}, len(b)
		}
		if b[i] >= 0x40 && b[i] <= 0x7e {
			f := b[i]
			if i != 2 {
				f = 0
			}
			return Key{kind: kSs3, b: f}, i + 1
		}
		return Key{kind: kIgnored}, i
	case 0x1b:
		return Key{kind: kIgnored}, 1 // ESC ESC [ C: the second ESC starts it
	}
	return Key{kind: kIgnored}, 2 // alt+key
}

// onKeys handles a read of the terminal; true when the screen needs a redraw.
func (a *App) onKeys(in []byte) bool {
	keys := in
	// a lone ESC held from a read long ago was typed: drop it, so the next
	// key is not read as alt+key
	clock := a.keyClock
	if clock == nil {
		clock = sys.MonoNs
	}
	now := clock()
	if len(a.keyPend) == 1 && now-min(now, a.keyPendNs) > escJoinNs {
		a.keyPend = a.keyPend[:0]
	}
	if len(a.keyPend) > 0 {
		n := min(len(in), keyPendMax+readMax-len(a.keyPend))
		keys = append(append([]byte(nil), a.keyPend...), in[:n]...)
		a.keyPend = a.keyPend[:0]
	}
	changed := false
	for i := 0; i < len(keys); {
		// a read that ends in ESC may have cut a sequence (a burst of wheel
		// reports): keep the ESC for the next read
		if keys[i] == 0x1b && i+1 == len(keys) {
			a.keyPend = append(a.keyPend[:0], 0x1b)
			a.keyPendNs = now
			break
		}
		pk, n := parseKey(keys[i:])
		switch pk.kind {
		case kMouse:
			i += n
			if a.onMouse(pk.mouse) {
				changed = true
			}
			continue
		case kIncomplete:
			// wait for the rest (a read boundary, not a typed ESC)
			if n <= keyPendMax {
				a.keyPend = append(a.keyPend[:0], keys[i:i+n]...)
			}
			i = len(keys)
			continue
		case kIgnored:
			i += n
			continue
		case kCsi, kSs3:
			i += n
			if a.onSequence(pk) {
				changed = true
			}
			continue
		}
		k := pk.b
		i += n
		// process box sort keys (only those the host offers, only while shown)
		if a.pv.wantProcs && !a.showJobs && !a.showFleet && a.pv.onKey(k, &a.info) {
			changed = true
			continue
		}
		switch {
		case k == 'q' || k == 'Q' || k == 3:
			a.quit = true
		case k == '\t':
			a.nextHost()
		case k == '+' || k == '=' || k == 'z':
			a.zoom(-1)
		case k == '-' || k == '_' || k == 'Z':
			a.zoom(1)
		case k == 'h':
			a.scroll(1)
		case k == 'l':
			a.scroll(-1)
		case k == 'L' || k == 'g':
			a.mode = modeLive
			a.offset = 0
		case k == 'j' || k == 'J':
			a.showJobs = !a.showJobs
			a.jobs.lastReqNs = 0
		case k == 'r':
			a.backoffMs = 0
			a.reconnectAtNs = 0
			a.connectHost()
		case k == 'b' || k == 'B':
			if a.style == styleClassic {
				a.style = styleBtop
			} else {
				a.style = styleClassic
			}
			a.layout.valid = false
			if a.mode != modeLive {
				a.zDirty = true
			}
		case k == 's' || k == 'S':
			a.netSync = !a.netSync
		case k == 'o' || k == 'O':
			if a.style != styleBtop || !a.panelsAvail() {
				continue
			}
			a.panelsFlip = !a.panelsFlip
			a.pv.scroll = 0
		case k == 'f' || k == 'F':
			a.toggleFleet()
		case k == 'p' || k == 'P':
			privacy = (privacy + 1) % 3
			a.layout.valid = false
		case k >= '1' && k <= '9':
			idx := int(k - '1')
			if a.showFleet && idx < len(a.hosts) {
				a.toggleFleet()
			}
			if idx < len(a.hosts) && idx != a.hostI {
				a.hostI = idx
				a.connectHost()
			}
		default:
			continue
		}
		changed = true
	}
	return changed
}

// onSequence handles arrows, shift-tab, page keys and Home/End; every other
// complete sequence (F1, F2, modified arrows, ...) is ignored.
func (a *App) onSequence(k Key) bool {
	f, params := k.final, k.params
	if k.kind == kSs3 {
		f, params = k.b, "" // application cursor keys: ESC O C
	}
	if params == "" {
		switch f {
		case 'D':
			a.scroll(1)
		case 'C':
			a.scroll(-1)
		case 'Z':
			if k.kind != kCsi {
				return false
			}
			a.prevHost()
		case 'A':
			return a.nav(navUp, false)
		case 'B':
			return a.nav(navDown, false)
		case 'H':
			return a.nav(navHome, true)
		case 'F':
			return a.nav(navEnd, true)
		default:
			return false
		}
		return true
	}
	if k.kind != kCsi {
		return false
	}
	// shift+arrows and shift+PgUp/PgDn: the page, never the process list
	if params == "1;2" && (f == 'A' || f == 'B') {
		if f == 'A' {
			return a.nav(navUp, true)
		}
		return a.nav(navDown, true)
	}
	if f != '~' {
		return false
	}
	switch params {
	case "5":
		return a.nav(navPageUp, false)
	case "6":
		return a.nav(navPageDown, false)
	case "5;2":
		return a.nav(navPageUp, true)
	case "6;2":
		return a.nav(navPageDown, true)
	case "1", "7":
		return a.nav(navHome, true)
	case "4", "8":
		return a.nav(navEnd, true)
	}
	return false
}

// nav scrolls by keys, wheel, swipe or a "more" count. The fleet view
// scrolls by card rows. The host view: the process list when its box is on
// screen (unless page), else the page when it is taller than the window; at
// either end of the list, the page goes on. True when something moved.
func (a *App) nav(n int, page bool) bool {
	if a.showJobs {
		return false
	}
	back := n == navUp || n == navPageUp || n == navHome
	if a.showFleet {
		f := a.fleet
		if f == nil {
			return false
		}
		g := f.grid
		if !g.scrolls() {
			return false
		}
		step := 1
		switch n {
		case navPageUp, navPageDown:
			step = max(g.vis, 2) - 1
		case navHome, navEnd:
			step = g.rows
		}
		old := f.scroll
		if back {
			f.scroll = max(f.scroll-step, 0)
		} else {
			f.scroll = min(f.scroll+step, g.maxFirst())
		}
		return f.scroll != old
	}
	if !page && a.pv.wantProcs && a.procsOnScreen && n != navHome && n != navEnd {
		before := a.pv.scroll
		pstep := 1
		if n != navUp && n != navDown {
			pstep = max(a.pv.visible, 2) - 1
		}
		if n == navUp || n == navPageUp {
			pstep = -pstep
		}
		a.pv.scrollBy(pstep)
		if a.pv.scroll != before || a.vmax == 0 {
			return true
		}
	}
	if a.vmax == 0 {
		return false
	}
	step := 1
	switch n {
	case navPageUp, navPageDown:
		step = max(a.vpage, 2) - 1
	case navHome, navEnd:
		step = a.vmax
	}
	old := a.vscroll
	if back {
		a.vscroll = max(a.vscroll-step, 0)
	} else {
		a.vscroll = min(a.vscroll+step, a.vmax)
	}
	return a.vscroll != old
}

type press struct {
	x, y, lastY int
	moved       bool
	acc         int
	target      Act
	hasTarget   bool
}

// onMouse: the wheel (and phone swipes) over the process list scrolls the
// list, elsewhere the page or the fleet. A left click acts on release where
// it was pressed; a press that moves is a drag, which scrolls like a swipe.
func (a *App) onMouse(m Mouse) bool {
	switch m.ev {
	case evWheelUp, evWheelDown:
		up := m.ev == evWheelUp
		dir := navDown
		if up {
			dir = navUp
		}
		if a.showFleet {
			return a.nav(dir, false)
		}
		over, ok := a.hits.at(m.x, m.y)
		onProcs := ok && over.kind == actProcs
		moved := false
		for i := 0; i < wheelLines; i++ {
			if a.nav(dir, !onProcs) {
				moved = true
			}
		}
		return moved
	case evPress:
		if m.button != 0 {
			return false
		}
		t, ok := a.hits.at(m.x, m.y)
		a.press = &press{x: m.x, y: m.y, lastY: m.y, target: t, hasTarget: ok}
		return false
	case evDrag:
		p := a.press
		if p == nil || m.button != 0 || m.y == p.lastY {
			return false
		}
		d := p.lastY - m.y
		p.lastY = m.y
		p.moved = true
		return a.dragBy(d, p)
	case evRelease:
		p := a.press
		if p == nil {
			return false
		}
		a.press = nil
		if p.moved || !p.hasTarget {
			return false
		}
		r, ok := a.hits.at(m.x, m.y)
		if !ok || r != p.target {
			return false
		}
		return a.act(p.target)
	}
	return false
}

// dragBy scrolls the fleet by whole card rows, the page or the process
// list (when the drag started on it) by lines.
func (a *App) dragBy(d int, p *press) bool {
	if a.showFleet {
		f := a.fleet
		if f == nil {
			return false
		}
		p.acc += d
		rh := max(f.grid.rowH(0), 1)
		moved := false
		for ; p.acc >= rh; p.acc -= rh {
			moved = a.nav(navDown, false) || moved
		}
		for ; p.acc <= -rh; p.acc += rh {
			moved = a.nav(navUp, false) || moved
		}
		return moved
	}
	onProcs := p.hasTarget && p.target.kind == actProcs
	dir := navUp
	if d > 0 {
		dir = navDown
	}
	moved := false
	for i := 0; i < max(d, -d); i++ {
		moved = a.nav(dir, !onProcs) || moved
	}
	return moved
}

// act is a click on a target: the key it stands for, the host, or scrolling.
func (a *App) act(t Act) bool {
	switch t.kind {
	case actKey:
		return a.onKeys([]byte{byte(t.n)})
	case actHost:
		if t.n >= len(a.hosts) {
			return false
		}
		if a.showFleet {
			a.toggleFleet()
		}
		if t.n != a.hostI {
			a.hostI = t.n
			a.connectHost()
		}
		return true
	case actNav:
		return a.nav(t.n, true)
	}
	return false
}

// panelsAvail: the host offers process or sensor lists and the btop layout
// at this size can show them.
func (a *App) panelsAvail() bool {
	if !supportsProcs(&a.info) && !supportsSensors(&a.info) {
		return false
	}
	return kindOf(a.scr.W, a.scr.H) != kTicker
}
