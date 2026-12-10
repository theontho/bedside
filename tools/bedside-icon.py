# The bedside icon (site/img/bedside.svg, docs/bedside.svg):
#   python3 tools/bedside-icon.py > site/img/bedside.svg && cp site/img/bedside.svg docs/
# The bedside icon: a flat drawing in a 45-degree cabinet projection (the
# front drawn true, depth receding up-right at 45 degrees at half length),
# flat colours with a darker outline, painted back to front.
import math
D = 0.5 * math.cos(math.radians(45))
def P(x, y, z):
    return (x + y*D, -z - y*D)
pts_all, out = [], []
def poly(ps, fill, line):
    s = [P(*p) for p in ps]
    pts_all.extend(s)
    out.append(f'<path d="M{" L".join(f"{a:.2f} {b:.2f}" for a,b in s)}Z" fill="{fill}" stroke="{line}" stroke-width="0.7" stroke-linejoin="round"/>')
def box(x0, x1, y0, y1, z0, z1, front, top, side, line):
    poly([(x0,y0,z0),(x1,y0,z0),(x1,y0,z1),(x0,y0,z1)], front, line)
    poly([(x1,y0,z0),(x1,y1,z0),(x1,y1,z1),(x1,y0,z1)], side, line)
    poly([(x0,y0,z1),(x1,y0,z1),(x1,y1,z1),(x0,y1,z1)], top, line)
WOOD = ("#e8891c", "#f5a54a", "#c56f10", "#8a4a08")
L, W = 20, 10
box(-1.6, 0, 0, W, 0, 14, *WOOD)                       # headboard
box(0, L, 0, W, 2.2, 4.6, *WOOD)                       # frame
box(0.3, L-0.3, 0.3, W-0.3, 4.6, 7.6, "#f3ebdc", "#fffaf1", "#e2d6c0", "#9c8f78")   # mattress
box(1.0, 6.0, 1.4, W-1.4, 7.6, 9.8, "#f4f6fa", "#ffffff", "#dfe3ec", "#8d95a8")    # pillow
box(6.4, L-0.2, -0.3, W-0.1, 5.4, 8.6, "#5b8def", "#7aa6f7", "#4572d2", "#2f4f96")  # blanket
box(0.2, 1.6, 0, 1.4, 0, 2.2, *WOOD)                   # legs
box(L-1.6, L-0.2, 0, 1.4, 0, 2.2, *WOOD)
box(L, L+1.4, 0, W, 0, 8.8, *WOOD)                     # footboard
# heartbeat on the blanket's front
y = -0.3
hb = [(7.4,6.9),(10.3,6.9),(11.1,8.1),(12.2,5.9),(13.3,7.7),(14.0,6.9),(18.6,6.9)]
hp = [P(x, y, z) for x, z in hb]
pts_all.extend(hp)
out.append(f'<path d="M{" L".join(f"{a:.2f} {b:.2f}" for a,b in hp)}" fill="none" stroke="#ffffff" stroke-width="1.1" stroke-linecap="round" stroke-linejoin="round"/>')
def zz(cx, cy, s, w):
    ps = [(cx, cy), (cx+s, cy), (cx, cy+s), (cx+s, cy+s)]
    pts_all.extend(ps)
    out.append(f'<path d="M{" L".join(f"{a:.2f} {b:.2f}" for a,b in ps)}" fill="none" stroke="#8a9bb8" stroke-width="{w}" stroke-linecap="round" stroke-linejoin="round"/>')
hx, hy = P(2.2, W/2, 17.5)
zz(hx, hy, 2.6, 1.0)
zz(hx + 4.0, hy - 4.6, 1.9, 0.85)
xs = [p[0] for p in pts_all]; ys = [p[1] for p in pts_all]
pad = 1.0
x0, y0, x1, y1 = min(xs)-pad, min(ys)-pad, max(xs)+pad, max(ys)+pad
side = max(x1-x0, y1-y0)
cx, cy = (x0+x1)/2, (y0+y1)/2
vb = f"{cx-side/2:.2f} {cy-side/2:.2f} {side:.2f} {side:.2f}"
print(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{vb}" role="img" aria-label="bedside">\n  <title>bedside</title>\n  ' + "\n  ".join(out) + "\n</svg>")
