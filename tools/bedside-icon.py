# The bedside icon (site/img/bedside.svg, docs/bedside.svg):
#   python3 tools/bedside-icon.py > site/img/bedside.svg && cp site/img/bedside.svg docs/
# a three-quarter (2.5D) bed: boxes projected obliquely, painted back to front
import sys
UX = (0.92, 0.30)   # +x (head -> foot): right and a little down
UY = (0.62, -0.40)  # +y (front -> back): right and up
UZ = (0.0, -1.0)    # +z: up
def P(x, y, z):
    return (x*UX[0] + y*UY[0] + z*UZ[0], x*UX[1] + y*UY[1] + z*UZ[1])
pts_all = []
out = []
def poly(ps, fill):
    s = [P(*p) for p in ps]
    pts_all.extend(s)
    out.append(f'<path d="M{" L".join(f"{a:.2f} {b:.2f}" for a,b in s)}Z" fill="{fill}" stroke="{fill}" stroke-width="0.25" stroke-linejoin="round"/>')
def box(x0, x1, y0, y1, z0, z1, top, front, side, back_side=False):
    # visible faces: top (z1), front (y0), foot end (x1); the head end (x0) when asked
    if back_side:
        poly([(x0,y0,z0),(x0,y1,z0),(x0,y1,z1),(x0,y0,z1)], side)
    poly([(x0,y0,z0),(x1,y0,z0),(x1,y0,z1),(x0,y0,z1)], front)
    poly([(x1,y0,z0),(x1,y1,z0),(x1,y1,z1),(x1,y0,z1)], side)
    poly([(x0,y0,z1),(x1,y0,z1),(x1,y1,z1),(x0,y1,z1)], top)
WOOD = ("#f4a64a", "#e08117", "#b9640f")
L, W = 20, 11
# back legs, then the headboard and base
box(L-1.6, L-0.4, W-1.6, W-0.4, 0, 2, *WOOD)
box(-1.4, 0, 0, W, 0, 15, *WOOD)               # headboard
box(0, L, 0, W, 2, 5, *WOOD)                    # bed frame
box(0.5, L-0.5, 0.4, W-0.4, 5, 8, "#fdf8ef", "#f0e6d2", "#dccfb6")      # mattress
box(1.2, 6.2, 1.6, W-1.6, 8, 10.2, "#ffffff", "#eceff5", "#d5dae6")     # pillow
box(6.6, L-0.3, 0.1, W-0.1, 8, 9.2, "#76a5f7", "#4f82e6", "#3d6cc9")    # blanket
box(6.6, L-0.3, -0.25, 0.1, 5.6, 9.2, "#76a5f7", "#4f82e6", "#3d6cc9")  # its drape over the front
box(L-1.6, L-0.4, 0.4, 1.6, 0, 2, *WOOD)        # front foot leg
box(L, L+1.2, 0, W, 0, 8.5, *WOOD)              # footboard
# heartbeat on the blanket's front drape, spikes upright
yf = -0.25
hb = [(7.4,7.3),(10.4,7.3),(11.2,8.7),(12.3,5.95),(13.4,8.2),(14.1,7.3),(18.9,7.3)]
hp = [P(x, yf, z) for x, z in hb]
pts_all.extend(hp)
out.append(f'<path d="M{" L".join(f"{a:.2f} {b:.2f}" for a,b in hp)}" fill="none" stroke="#ffffff" stroke-width="1.1" stroke-linecap="round" stroke-linejoin="round"/>')
# z z above the pillow
def zz(cx, cy, s, w):
    ps = [(cx, cy), (cx+s, cy), (cx, cy+s), (cx+s, cy+s)]
    pts_all.extend(ps)
    out.append(f'<path d="M{" L".join(f"{a:.2f} {b:.2f}" for a,b in ps)}" fill="none" stroke="#8a9bb8" stroke-width="{w}" stroke-linecap="round" stroke-linejoin="round"/>')
hx, hy = P(3.2, W/2, 15.5)
zz(hx, hy - 1, 2.6, 1.0)
zz(hx + 4.2, hy - 6, 1.9, 0.85)
xs = [p[0] for p in pts_all]; ys = [p[1] for p in pts_all]
pad = 1.0
x0, y0, x1, y1 = min(xs)-pad, min(ys)-pad, max(xs)+pad, max(ys)+pad
side = max(x1-x0, y1-y0)
cx, cy = (x0+x1)/2, (y0+y1)/2
vb = f"{cx-side/2:.2f} {cy-side/2:.2f} {side:.2f} {side:.2f}"
print(f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{vb}" role="img" aria-label="bedside">\n  <title>bedside</title>\n  ' + "\n  ".join(out) + "\n</svg>")
