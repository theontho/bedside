# The bedside icon (site/img/bedside.svg, docs/bedside.svg):
#   python3 tools/bedside-icon.py > site/img/bedside.svg && cp site/img/bedside.svg docs/
#
# A game-asset style bed: a few boxes seen by an orthographic camera (the bed
# turned 55 degrees, the camera 40 degrees above the floor), cel-shaded in
# three bands, with a bold outline round the whole shape and a heartbeat drawn
# across the top of the blanket.
import math

YAW, PITCH = math.radians(55), math.radians(40)
LIGHT = (-0.55, 0.45, 0.85)  # camera space: x right, y toward the viewer, z up
_n = math.sqrt(sum(v*v for v in LIGHT)); LIGHT = tuple(v/_n for v in LIGHT)

def hx(c): return [int(c[i:i+2], 16) for i in (1, 3, 5)]
def mix(c, o, t): return "#" + "".join(f"{round(a + (b - a) * t):02x}" for a, b in zip(hx(c), hx(o)))
def lit(c, t): return mix(c, "#ffffff", t)
def dark(c, t): return mix(c, "#000000", t)

def rot(x, y):
    c, s = math.cos(YAW), math.sin(YAW)
    return x*c - y*s, x*s + y*c
def cam(x, y, z):
    xr, yr = rot(x, y)
    return xr, yr*math.sin(PITCH) - z*math.cos(PITCH)
def facing(n):  # how much a face with world normal n points at the camera
    xr, yr = rot(n[0], n[1])
    return yr*math.cos(PITCH) + n[2]*math.sin(PITCH)
def shade(n):
    xr, yr = rot(n[0], n[1])
    return xr*LIGHT[0] + yr*LIGHT[1] + n[2]*LIGHT[2]

pts, under, faces, lines = [], [], [], []

def box(x0, x1, y0, y1, z0, z1, base):
    F = [((0, 0, 1), [(x0,y0,z1),(x1,y0,z1),(x1,y1,z1),(x0,y1,z1)]),
         ((0, 1, 0), [(x0,y1,z0),(x1,y1,z0),(x1,y1,z1),(x0,y1,z1)]),
         ((0,-1, 0), [(x0,y0,z0),(x1,y0,z0),(x1,y0,z1),(x0,y0,z1)]),
         ((1, 0, 0), [(x1,y0,z0),(x1,y1,z0),(x1,y1,z1),(x1,y0,z1)]),
         ((-1,0, 0), [(x0,y0,z0),(x0,y1,z0),(x0,y1,z1),(x0,y0,z1)])]
    for n, q in F:
        if facing(n) <= 1e-6: continue
        d = shade(n)
        col = lit(base, 0.30) if d > 0.6 else (base if d > 0.15 else dark(base, 0.22))
        s = [cam(*p) for p in q]; pts.extend(s)
        faces.append((s, col, dark(base, 0.55)))

def path(s, close=True):
    return "M" + " L".join(f"{a:.2f} {b:.2f}" for a, b in s) + ("Z" if close else "")

WOOD, CREAM, PILLOW, BLUE = "#ef8f2a", "#f6ead6", "#ffffff", "#4d86f0"
L, W = 18.0, 12.0

under.append([cam(x, y, 0) for x, y in ((-2.4, -1.0), (L+1.4, -1.0), (L+1.4, W+1.6), (-2.4, W+1.6))])
box(-1.8, 0, 0, W, 0, 13.0, WOOD)                                   # headboard
for lx, ly in ((0.3, 0.3), (L-1.9, 0.3), (0.3, W-1.9), (L-1.9, W-1.9)):
    box(lx, lx+1.6, ly, ly+1.6, 0, 2.6, dark(WOOD, 0.12))          # legs
box(0, L, 0, W, 2.2, 5.0, WOOD)                                     # frame
box(0.3, L-0.3, 0.3, W-0.3, 5.0, 8.4, CREAM)                        # mattress
box(1.0, 5.4, 1.4, W-1.4, 8.4, 10.8, PILLOW)                        # pillow
box(6.0, L+0.3, -0.3, W+0.3, 5.6, 9.4, BLUE)                        # blanket
# the heartbeat: flat, a P bump, the QRS spike, a T bump; across the blanket
u = [(0, 0), (.16, 0), (.22, -.22), (.28, 0), (.38, 0), (.43, .35), (.50, -1.0),
     (.57, .55), (.62, 0), (.72, 0), (.80, -.3), (.88, 0), (1, 0)]
xm, AMP = (6.0 + L) / 2, 3.4
beat = [cam(xm - AMP*b, 0.6 + (W - 1.2)*a, 9.42) for a, b in u]
pts.extend(beat)

pad = 1.6
xs = [p[0] for p in pts]; ys = [p[1] for p in pts]
x0, y0, x1, y1 = min(xs)-pad, min(ys)-pad, max(xs)+pad, max(ys)+pad
side = max(x1-x0, y1-y0); cx, cy = (x0+x1)/2, (y0+y1)/2
out = []
for q in under:
    out.append(f'<path d="{path(q)}" fill="#1b2438" fill-opacity="0.16" stroke="#1b2438" stroke-opacity="0.16" stroke-width="2.4" stroke-linejoin="round"/>')
out.append(f'<path d="{" ".join(path(s) for s, _, _ in faces)}" fill="#26211f" stroke="#26211f" stroke-width="3" stroke-linejoin="round"/>')
for s, col, ln in faces:
    out.append(f'<path d="{path(s)}" fill="{col}" stroke="{ln}" stroke-width="0.45" stroke-linejoin="round"/>')
out.append(f'<path d="{path(beat, False)}" fill="none" stroke="#ffffff" stroke-width="0.75" stroke-linecap="round" stroke-linejoin="round"/>')
print(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{cx-side/2:.2f} {cy-side/2:.2f} {side:.2f} {side:.2f}" role="img" aria-label="bedside">')
print('  <title>bedside</title>')
for o in out: print("  " + o)
print("</svg>")
