//! Primitive setup, clipping, the rasterizer and the TEV, as Dolphin's software renderer
//! (SetupUnit.cpp, Clipper.cpp, Rasterizer.cpp, Tev.cpp; GPL-2.0-or-later): edge
//! functions on a 1/16 pixel grid in 2x2 blocks, perspective-correct texture coordinates,
//! LOD from the block, up to 16 TEV stages with indirect texturing, alpha test, z
//! texturing, fog, early / late depth, then the EFB's blend.

use super::efb::{EfbView, EFB_H, EFB_W};
use super::texture::{Decoded, Unit, TMEM_SIZE};
use super::vertex::OutVertex;

/// Two uses: setting up primitives (with `queue`: the screen-space triangles go there,
/// for later), and drawing queued triangles into `efb` (all of it, or a band of rows).
pub struct Ctx<'a> {
    pub bp: &'a [u32; 0x100],
    /// (XF is read only in setup)
    pub xf: &'a [u32],
    pub efb: Option<EfbView<'a>>,
    pub queue: Option<&'a mut Vec<[OutVertex; 3]>>,
    /// the rows drawn (start, end)
    pub band: (i32, i32),
    /// the viewport width (for range-adjusted fog)
    pub vp_width: f32,
    pub ram: &'a [u8],
    pub tmem: &'a [u8],
    /// the TEV's colour registers (prev, c0, c1, c2) and konst colours, RGBA s11
    pub tev_regs: &'a [[i16; 4]; 4],
    pub konst: &'a [[i16; 4]; 4],
    pub pixels: &'a mut u64,
    /// the texture maps decoded ahead (those that are)
    pub tex: [Option<&'a Decoded>; 8],
    /// the TEV stages decoded (on first use)
    pub tev: Option<Box<Tev>>,
    /// the texture units' registers and memory (with the TEV)
    pub units: Option<[Unit<'a>; 8]>,
}

#[derive(Clone, Copy)]
struct Slope { dfdx: f32, dfdy: f32, f0: f32, x0: i32, y0: i32, xoff: f32, yoff: f32 }

impl Slope {
    #[allow(dead_code)]
    fn value(&self, x: i32, y: i32) -> f32 {
        let (px, py) = self.pos(x, y);
        self.at(px, py)
    }

    /// A pixel's offsets from the slopes' origin (the same for all of a triangle's slopes)
    #[inline(always)]
    fn pos(&self, x: i32, y: i32) -> (f32, f32) { (self.xoff + (x - self.x0) as f32, self.yoff + (y - self.y0) as f32) }

    /// The value at offsets from `pos` (the same arithmetic as value)
    #[inline(always)]
    fn at(&self, px: f32, py: f32) -> f32 { self.f0 + self.dfdx * px + self.dfdy * py }
}

struct SlopeCtx { x0: i32, y0: i32, xoff: f32, yoff: f32, dx10: f32, dx20: f32, dy10: f32, dy20: f32 }

impl SlopeCtx {
    fn new(v0: &OutVertex, v1: &OutVertex, v2: &OutVertex, x0: i32, y0: i32, xo: i32, yo: i32) -> Self {
        let adjust = 0.495;
        SlopeCtx {
            x0, y0,
            xoff: (x0 as f32 - (v0.screen[0] - xo as f32)) + adjust,
            yoff: (y0 as f32 - (v0.screen[1] - yo as f32)) + adjust,
            dx10: v1.screen[0] - v0.screen[0], dx20: v2.screen[0] - v0.screen[0],
            dy10: v1.screen[1] - v0.screen[1], dy20: v2.screen[1] - v0.screen[1],
        }
    }
    fn slope(&self, f0: f32, f1: f32, f2: f32) -> Slope {
        let (d20, d10) = (f2 - f0, f1 - f0);
        let a = d20 * self.dy10 - d10 * self.dy20;
        let b = self.dx20 * d10 - self.dx10 * d20;
        let c = self.dx20 * self.dy10 - self.dx10 * self.dy20;
        Slope { dfdx: a / c, dfdy: b / c, f0, x0: self.x0, y0: self.y0, xoff: self.xoff, yoff: self.yoff }
    }
}

/// A float to s32 as x86's cvttss2si (Dolphin's `(s32)x`): NaN and out of range give 0x80000000.
/// Games do send NaN depths and texture coordinates (Luigi's Mansion's light matrices divide by
/// far - near = 0).
pub(crate) fn x86_s32(x: f32) -> i32 {
    // (NaN fails both compares)
    if x >= -2_147_483_648.0 && x < 2_147_483_648.0 { x as i32 } else { i32::MIN }
}

/// (replay tool) the pixel whose TEV stages are printed: x << 16 | y, or u32::MAX for none
pub static TRACE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// std::max(a, b) as C++ has it, `a < b ? b : a`: a NaN in `a` stays (f32::max drops NaNs)
pub(crate) fn cpp_max(a: f32, b: f32) -> f32 { if a < b { b } else { a } }

fn iround(x: f32) -> i32 { let t = x as i32; if x - t as f32 >= 0.5 { t + 1 } else { t } }

fn fixed_log2(f: f32) -> i32 {
    let x = f.to_bits();
    (((x & 0x7F80_0000) >> 19) as i32 - 2032) + ((x & 0x007F_FFFF) >> 19) as i32
}

const CLIP_POS_X: u32 = 1;
const CLIP_NEG_X: u32 = 2;
const CLIP_POS_Y: u32 = 4;
const CLIP_NEG_Y: u32 = 8;
const CLIP_POS_Z: u32 = 0x10;
const CLIP_NEG_Z: u32 = 0x20;

fn clip_mask(v: &OutVertex) -> u32 {
    let p = v.proj;
    let mut m = 0;
    if p[3] - p[0] < 0.0 { m |= CLIP_POS_X; }
    if p[0] + p[3] < 0.0 { m |= CLIP_NEG_X; }
    if p[3] - p[1] < 0.0 { m |= CLIP_POS_Y; }
    if p[1] + p[3] < 0.0 { m |= CLIP_NEG_Y; }
    if p[3] * p[2] > 0.0 { m |= CLIP_POS_Z; }
    // (with a little room: Eternal Darkness draws its title screen on the far plane, and its
    // projection, z * -3.2939162e-5 - 1.000033, puts it one float step behind it)
    if p[2] + p[3] < -p[3].abs() * FAR_SLACK { m |= CLIP_NEG_Z; }
    m
}

/// How far past the far plane (relative to w) still counts as on it: a few float steps
pub(crate) const FAR_SLACK: f32 = 1.0 / (1 << 20) as f32;

impl<'a> Ctx<'a> {
    fn genmode(&self) -> u32 { self.bp[0] }
    fn numtexgens(&self) -> usize { (self.genmode() & 0xF) as usize }
    fn numcolchans(&self) -> usize { (self.genmode() >> 4 & 7) as usize }
    fn numtevstages(&self) -> usize { (self.genmode() >> 10 & 0xF) as usize }
    fn numindstages(&self) -> usize { (self.genmode() >> 16 & 7) as usize }

    fn perspective_divide(&self, v: &mut OutVertex) {
        let w = 1.0 / v.proj[3];
        let f = |a: usize| f32::from_bits(self.xf[a]);
        v.screen[0] = v.proj[0] * w * f(0x101A) + f(0x101D);
        v.screen[1] = v.proj[1] * w * f(0x101B) + f(0x101E);
        v.screen[2] = v.proj[2] * w * f(0x101C) + f(0x101F);
    }

    /// A primitive's vertices (0 quads, 1 quads2, 2 triangles, 3 strip, 4 fan, 5 lines,
    /// 6 line strip, 7 points)
    pub fn draw(&mut self, prim: u32, v: &[OutVertex]) {
        match prim {
            0 | 1 => for q in v.chunks_exact(4) { self.triangle(q[0], q[1], q[2]); self.triangle(q[0], q[2], q[3]); },
            2 => for t in v.chunks_exact(3) { self.triangle(t[0], t[1], t[2]); },
            3 => for k in 2..v.len() {
                if k & 1 == 0 { self.triangle(v[k - 2], v[k - 1], v[k]) } else { self.triangle(v[k - 1], v[k - 2], v[k]) }
            },
            4 => for k in 2..v.len() { self.triangle(v[0], v[k - 1], v[k]); },
            5 => for l in v.chunks_exact(2) { self.line(l[0], l[1]); },
            6 => for k in 1..v.len() { self.line(v[k - 1], v[k]); },
            _ => for p in v { self.point(*p); },
        }
    }

    fn is_backface(&self, v0: &OutVertex, v1: &OutVertex, v2: &OutVertex) -> bool {
        let (x0, x1, x2) = (v0.proj[0], v1.proj[0], v2.proj[0]);
        let (y0, y1, y2) = (v0.proj[1], v1.proj[1], v2.proj[1]);
        let (w0, w1, w2) = (v0.proj[3], v1.proj[3], v2.proj[3]);
        let n = (x0 * w2 - x2 * w0) * y1 + (x2 * y0 - x0 * y2) * w1 + (y2 * w0 - y0 * w2) * x1;
        let back = n <= 0.0;
        if f32::from_bits(self.xf[0x101B]) > 0.0 { !back } else { back }
    }

    fn triangle(&mut self, v0: OutVertex, mut v1: OutVertex, mut v2: OutVertex) {
        if clip_mask(&v0) & clip_mask(&v1) & clip_mask(&v2) != 0 { return; }
        let back = self.is_backface(&v0, &v1, &v2);
        let cull = self.genmode() >> 14 & 3;
        if (!back && (cull == 1 || cull == 3)) || (back && (cull == 2 || cull == 3)) { return; }
        if back { std::mem::swap(&mut v1, &mut v2); }
        let mut verts = vec![v0, v1, v2];
        let skip = self.xf[0x1005] & 1 != 0 && verts.iter().all(|v| v.proj[3] >= 0.0);
        let mask = clip_mask(&v0) | clip_mask(&v1) | clip_mask(&v2);
        let mut list: Vec<usize> = vec![0, 1, 2];
        if mask != 0 && !skip {
            let planes: [(u32, [f32; 4]); 6] = [
                (CLIP_POS_X, [-1.0, 0.0, 0.0, 1.0]), (CLIP_NEG_X, [1.0, 0.0, 0.0, 1.0]),
                (CLIP_POS_Y, [0.0, -1.0, 0.0, 1.0]), (CLIP_NEG_Y, [0.0, 1.0, 0.0, 1.0]),
                (CLIP_POS_Z, [0.0, 0.0, 0.0, 1.0]), (CLIP_NEG_Z, [0.0, 0.0, 1.0, 1.0]),
            ];
            for (bit, p) in planes {
                if mask & bit == 0 { continue; }
                let dp = |v: &OutVertex| v.proj[0] * p[0] + v.proj[1] * p[1] + v.proj[2] * p[2] + v.proj[3] * p[3];
                let mut out = Vec::new();
                let n = list.len();
                let mut prev = list[0];
                let mut dprev = dp(&verts[prev]);
                for j in 1..=n {
                    let idx = list[j % n];
                    let d = dp(&verts[idx]);
                    if dprev >= 0.0 { out.push(prev); }
                    if (d <= 0.0 && dprev > 0.0) || (d > 0.0 && dprev <= 0.0) {
                        let nv = if d < 0.0 {
                            OutVertex::lerp(d / (d - dprev), &verts[idx], &verts[prev])
                        } else {
                            OutVertex::lerp(dprev / (dprev - d), &verts[prev], &verts[idx])
                        };
                        verts.push(nv);
                        out.push(verts.len() - 1);
                    }
                    prev = idx;
                    dprev = d;
                }
                if out.len() < 3 { continue; }
                list = out;
            }
        }
        for v in verts.iter_mut() { let mut t = *v; self.perspective_divide(&mut t); *v = t; }
        for j in 2..list.len() {
            self.triangle_front(&verts[list[0]].clone(), &verts[list[j - 1]].clone(), &verts[list[j]].clone());
        }
    }

    fn line(&mut self, mut a: OutVertex, mut b: OutVertex) {
        let ma = clip_mask(&a);
        let mb = clip_mask(&b);
        if ma & mb != 0 { return; }
        if (ma | mb) != 0 {
            // (clip both ends to the planes)
            let (mut t0, mut t1) = (0.0f32, 0.0f32);
            let planes: [[f32; 4]; 6] = [[-1.0, 0.0, 0.0, 1.0], [1.0, 0.0, 0.0, 1.0], [0.0, -1.0, 0.0, 1.0], [0.0, 1.0, 0.0, 1.0], [0.0, 0.0, -1.0, 1.0], [0.0, 0.0, 1.0, 1.0]];
            for p in planes {
                let dp = |v: &OutVertex| v.proj[0] * p[0] + v.proj[1] * p[1] + v.proj[2] * p[2] + v.proj[3] * p[3];
                let (d0, d1) = (dp(&a), dp(&b));
                if d0 < 0.0 && d1 < 0.0 { return; }
                if d1 < 0.0 { t1 = t1.max(d1 / (d1 - d0)); } else if d0 < 0.0 { t0 = t0.max(d0 / (d0 - d1)); }
            }
            let (oa, ob) = (a, b);
            if ma != 0 { a = OutVertex::lerp(t0, &oa, &ob); }
            if mb != 0 { b = OutVertex::lerp(t1, &ob, &oa); }
        }
        self.perspective_divide(&mut a);
        self.perspective_divide(&mut b);
        let lp = self.bp[0x22];
        let half = (lp & 0xFF) as f32 / 12.0;
        let (dx, dy) = (b.screen[0] - a.screen[0], b.screen[1] - a.screen[1]);
        let (px, py) = if dx.abs() > dy.abs() { (0.0, if dx > 0.0 { -1.0 } else { 1.0 }) } else { (if dy > 0.0 { 1.0 } else { -1.0 }, 0.0) };
        let offs = |v: &OutVertex, s: f32| { let mut o = *v; o.screen[0] += s * px * half; o.screen[1] += s * py * half; o };
        let (a0, b0, b1, a1) = (offs(&a, 1.0), offs(&b, 1.0), offs(&b, -1.0), offs(&a, -1.0));
        self.triangle_front(&b1, &b0, &a0);
        self.triangle_front(&a0, &a1, &b1);
    }

    fn point(&mut self, mut c: OutVertex) {
        self.perspective_divide(&mut c);
        let r = (self.bp[0x22] >> 8 & 0xFF) as f32 / 12.0;
        let at = |sx: f32, sy: f32| { let mut o = c; o.screen[0] += sx * r; o.screen[1] += sy * r; o };
        let (ll, lr, ur, ul) = (at(-1.0, -1.0), at(1.0, -1.0), at(1.0, 1.0), at(-1.0, 1.0));
        self.triangle_front(&ll, &ul, &lr);
        self.triangle_front(&ur, &lr, &ul);
    }

    /// The scissor rectangles (more than one when the offset wraps): (l, t, r, b, x_off, y_off)
    fn scissors(&self) -> Vec<(i32, i32, i32, i32, i32, i32)> {
        let (tl, br, off) = (self.bp[0x20], self.bp[0x21], self.bp[0x59]);
        let (left, top) = ((tl >> 12 & 0x7FF) as i32, (tl & 0x7FF) as i32);
        let (right, bottom) = ((br >> 12 & 0x7FF) as i32, (br & 0x7FF) as i32);
        if left > right || top > bottom { return Vec::new(); }
        let (xo, yo) = (((off & 0x1FF) << 1) as i32, ((off >> 10 & 0x1FF) << 1) as i32);
        let ranges = |s: i32, e: i32, o: i32, dim: i32| -> Vec<(i32, i32, i32)> {
            let mut v = Vec::new();
            let mut extra = -4096;
            while extra <= 4096 {
                let no = o + extra;
                let (ns, ne) = ((s - no).clamp(0, dim), (e - no + 1).clamp(0, dim));
                if ns < ne { v.push((no, ns, ne)); }
                extra += 1024;
            }
            v
        };
        let mut out = Vec::new();
        for (xo2, l, r) in ranges(left, right, xo, EFB_W as i32) {
            for (yo2, t, b) in ranges(top, bottom, yo, EFB_H as i32) { out.push((l, t, r, b, xo2, yo2)); }
        }
        out
    }

    fn triangle_front(&mut self, v0: &OutVertex, v1: &OutVertex, v2: &OutVertex) {
        if let Some(q) = self.queue.as_mut() { q.push([*v0, *v1, *v2]); return; }
        self.raster(&[*v0, *v1, *v2]);
    }

    /// Draw a queued triangle into this context's rows
    pub fn raster(&mut self, t: &[OutVertex; 3]) {
        for (l, top, r, b, xo, yo) in self.scissors() {
            let (top, b) = (top.max(self.band.0), b.min(self.band.1));
            if top < b { self.triangle_rect(&t[0], &t[1], &t[2], (l, top, r, b, xo, yo)); }
        }
    }

    fn triangle_rect(&mut self, v0: &OutVertex, v1: &OutVertex, v2: &OutVertex, sc: (i32, i32, i32, i32, i32, i32)) {
        let (sl, st, sr, sb, xo, yo) = sc;
        let fx = |v: &OutVertex| iround(16.0 * (v.screen[0] - xo as f32)) - 9;
        let fy = |v: &OutVertex| iround(16.0 * (v.screen[1] - yo as f32)) - 9;
        let (x1, x2, x3) = (fx(v0), fx(v1), fx(v2));
        let (y1, y2, y3) = (fy(v0), fy(v1), fy(v2));
        let (dx12, dx23, dx31) = (x1 - x2, x2 - x3, x3 - x1);
        let (dy12, dy23, dy31) = (y1 - y2, y2 - y3, y3 - y1);
        let minx = ((x1.min(x2).min(x3) + 0xF) >> 4).max(sl);
        let maxx = ((x1.max(x2).max(x3) + 0xF) >> 4).min(sr);
        let miny = ((y1.min(y2).min(y3) + 0xF) >> 4).max(st);
        let maxy = ((y1.max(y2).max(y3) + 0xF) >> 4).min(sb);
        if minx >= maxx || miny >= maxy { return; }
        let ctx = SlopeCtx::new(v0, v1, v2, (x1 + 0xF) >> 4, (y1 + 0xF) >> 4, xo, yo);
        // (z freeze isn't emulated: the slope is always this triangle's)
        let z = ctx.slope(v0.screen[2], v1.screen[2], v2.screen[2]);
        let w = [1.0 / v0.proj[3], 1.0 / v1.proj[3], 1.0 / v2.proj[3]];
        let ws = ctx.slope(w[0], w[1], w[2]);
        let mut cs = [[ws; 4]; 2];
        for i in 0..self.numcolchans().min(2) {
            for c in 0..4 { cs[i][c] = ctx.slope(v0.color[i][c] as f32, v1.color[i][c] as f32, v2.color[i][c] as f32); }
        }
        let mut ts = [[ws; 3]; 8];
        for i in 0..self.numtexgens().min(8) {
            for c in 0..3 { ts[i][c] = ctx.slope(v0.tex[i][c] * w[0], v1.tex[i][c] * w[1], v2.tex[i][c] * w[2]); }
        }
        let s = Slopes { z, w: ws, color: cs, tex: ts };
        let (mut c1, mut c2, mut c3) = (dy12 * x1 - dx12 * y1, dy23 * x2 - dx23 * y2, dy31 * x3 - dx31 * y3);
        if dy12 < 0 || (dy12 == 0 && dx12 > 0) { c1 += 1; }
        if dy23 < 0 || (dy23 == 0 && dx23 > 0) { c2 += 1; }
        if dy31 < 0 || (dy31 == 0 && dx31 > 0) { c3 += 1; }
        let inside = |cx: i32, dx: i32, dy: i32, x: i32, y: i32| cx as i64 + dx as i64 * (y as i64) - dy as i64 * (x as i64) > 0;
        let mut y = miny & !1;
        while y < maxy {
            let mut x = minx & !1;
            while x < maxx {
                // the 2x2 block: the pixels inside, then UVs for all four (for the LOD)
                let mut cover = [[false; 2]; 2];
                let mut any = false;
                for (iy, row) in cover.iter_mut().enumerate() {
                    for (ix, c) in row.iter_mut().enumerate() {
                        let (px, py) = (x + ix as i32, y + iy as i32);
                        let (gx, gy) = (px << 4, py << 4);
                        *c = inside(c1, dx12, dy12, gx, gy) && inside(c2, dx23, dy23, gx, gy) && inside(c3, dx31, dy31, gx, gy)
                            && px >= minx && px < maxx && py >= miny && py < maxy;
                        any |= *c;
                    }
                }
                if any {
                    let block = self.build_block(x, y, &s);
                    for iy in 0..2 {
                        for ix in 0..2 {
                            if cover[iy][ix] { self.pixel(x + ix as i32, y + iy as i32, xo, yo, &s, &block, ix, iy); }
                        }
                    }
                }
                x += 2;
            }
            y += 2;
        }
    }

    fn build_block(&self, x: i32, y: i32, s: &Slopes) -> Block {
        let mut b = Block { uv: [[[[0.0; 2]; 8]; 2]; 2], tex_lod: [(0, false); 16], ind_lod: [(0, false); 4] };
        for yi in 0..2 {
            for xi in 0..2 {
                let (px, py) = s.w.pos(x + xi as i32, y + yi as i32);
                let inv_w = 1.0 / s.w.at(px, py);
                for i in 0..self.numtexgens().min(8) {
                    let q = s.tex[i][2].at(px, py) * inv_w;
                    let proj = if q != 0.0 { inv_w / q } else { inv_w };
                    b.uv[xi][yi][i] = [s.tex[i][0].at(px, py) * proj, s.tex[i][1].at(px, py) * proj];
                }
            }
        }
        for i in 0..self.numindstages() {
            let iref = self.bp[0x27];
            let (map, coord) = ((iref >> (6 * i) & 7) as usize, (iref >> (6 * i + 3) & 7) as usize);
            b.ind_lod[i] = self.lod(&b, map, coord);
        }
        for i in 0..=self.numtevstages() {
            let order = self.bp[0x28 + i / 2] >> if i & 1 != 0 { 12 } else { 0 };
            if order >> 6 & 1 != 0 { b.tex_lod[i] = self.lod(&b, (order & 7) as usize, (order >> 3 & 7) as usize); }
        }
        b
    }

    fn lod(&self, b: &Block, map: usize, coord: usize) -> (i32, bool) {
        let coord = coord.min(7);
        let base = unit_base(map);
        let (m0, m1) = (self.bp[base], self.bp[base + 4]);
        let (u00, u10, u01) = (b.uv[0][0][coord], b.uv[1][0][coord], b.uv[0][1][coord]);
        let (dudx, dvdx) = ((u00[0] - u10[0]).abs(), (u00[1] - u10[1]).abs());
        let (dudy, dvdy) = ((u00[0] - u01[0]).abs(), (u00[1] - u01[1]).abs());
        let (sd, td) = if m0 >> 8 & 1 != 0 { (dudx + dudy, dvdx + dvdy) } else { (cpp_max(dudx, dudy), cpp_max(dvdx, dvdy)) };
        let mut lod = fixed_log2(cpp_max(sd, td));
        let bias = ((m0 >> 9 & 0xFF) as u8 as i8 as i32) >> 1;
        lod += bias;
        let linear = (lod > 0 && m0 >> 7 & 1 != 0) || (lod <= 0 && m0 >> 4 & 1 != 0);
        let (minl, maxl) = ((m1 & 0xFF) as i32, (m1 >> 8 & 0xFF) as i32);
        if lod > maxl { lod = maxl } else if lod < minl { lod = minl }
        (lod, linear)
    }

    fn unit(&self, map: usize) -> Unit<'a> {
        let b = unit_base(map);
        Unit {
            mode0: self.bp[b], mode1: self.bp[b + 4], image0: self.bp[b + 8], image1: self.bp[b + 0xC],
            image2: self.bp[b + 0x10], image3: self.bp[b + 0x14], tlut: self.bp[b + 0x18],
            ram: self.ram, tmem: &self.tmem[..TMEM_SIZE], decoded: self.tex[map & 7],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pixel(&mut self, x: i32, y: i32, _xo: i32, _yo: i32, s: &Slopes, block: &Block, xi: usize, yi: usize) {
        *self.pixels += 1;
        let bp = self.bp;
        if self.tev.is_none() {
            self.tev = Some(Box::new(Tev::new(bp, self.konst, self.numtexgens())));
            self.units = Some(std::array::from_fn(|m| self.unit(m)));
        }
        // (as Dolphin's (s32): a NaN depth becomes 0x80000000, past every 24-bit depth, so LEQUAL
        // and LESS fail. Luigi's Mansion's shadow pass has near = far, so z = NaN, and with 0
        // its casters landed in front of everything: white patches on the crows)
        let (px, py) = s.z.pos(x, y);
        let mut z = x86_s32(s.z.at(px, py).clamp(0.0, 16_777_215.0)) as u32;
        let zmode = bp[0x40];
        let ztest = zmode & 1 != 0;
        let early = bp[0x43] >> 6 & 1 != 0;
        let (ux, uy) = (x as usize, y as usize);
        if ztest && early && !self.efb.as_mut().unwrap().z_compare(ux, uy, z, bp) { return; }
        // inputs
        let mut ras = [[0u8; 4]; 2];
        // (only the channels a stage reads)
        let used = self.tev.as_ref().unwrap().ras_used;
        for i in 0..self.numcolchans().min(2) {
            if !used[i] { continue; }
            for c in 0..4 { ras[i][c] = s.color[i][c].at(px, py).clamp(0.0, 255.0) as u8; }
        }
        let mut uv = [[0i32; 2]; 8];
        for i in 0..self.numtexgens().min(8) {
            let u = block.uv[xi][yi][i];
            uv[i] = [x86_s32(u[0] * 128.0), x86_s32(u[1] * 128.0)];
        }
        let trace = TRACE.load(std::sync::atomic::Ordering::Relaxed) == (x as u32) << 16 | y as u32;
        if trace { println!("  pixel ({x},{y}): ras {ras:?} uv {:?} lods {:?} z {z}", &uv[..self.numtexgens().min(8)], &block.tex_lod[..]); }
        let r = self.tev_regs;
        let mut t: [[i16; 4]; 10] = [r[0], r[1], r[2], r[3], [0; 4], [0; 4], [0; 4], [255; 4], [128; 4], [0; 4]];
        // indirect textures
        let mut ind = [[0u8; 4]; 4];
        for i in 0..self.numindstages() {
            let iref = bp[0x27];
            let map = (iref >> (6 * i) & 7) as usize;
            let mut coord = (iref >> (6 * i + 3) & 7) as usize;
            if coord >= self.numtexgens() { coord = 0; }
            let sc = bp[0x25 + i / 2] >> if i & 1 != 0 { 8 } else { 0 };
            let (ss, ts) = (sc & 0xF, sc >> 4 & 0xF);
            let (lod, lin) = block.ind_lod[i];
            ind[i] = self.units.as_ref().unwrap()[map].sample(uv[coord][0] >> ss, uv[coord][1] >> ts, lod, lin);
        }
        let mut texcoord = [0i32; 2];
        let mut alpha_bump = 0u8;
        let mut tex = [0u8; 4];
        let mut raw_tex = [0u8; 4];
        let tev = self.tev.as_deref().unwrap();
        let stages = tev.n;
        for (st, sg) in tev.stages[..stages].iter().enumerate() {
            // (an indirect stage of all zeros passes the coordinates straight through)
            if bp[0x10 + st] == 0 { texcoord = uv[sg.texcoord]; alpha_bump = 0; } else { self.indirect(st, uv[sg.texcoord], &ind, &mut texcoord, &mut alpha_bump); }
            if sg.tex_on {
                let texel = if self.numtexgens() > 0 {
                    let (lod, lin) = block.tex_lod[st];
                    self.units.as_ref().unwrap()[sg.texmap].sample(texcoord[0], texcoord[1], lod, lin)
                } else { [0; 4] };
                raw_tex = texel;
                let sw = sg.tex_swap;
                tex = [texel[sw[0]], texel[sw[1]], texel[sw[2]], texel[sw[3]]];
            }
            // rasterized colour
            let rasc: [i16; 4] = match sg.chan {
                0 | 1 => {
                    let c = ras[sg.chan as usize];
                    let sw = sg.ras_swap;
                    [c[sw[0]] as i16, c[sw[1]] as i16, c[sw[2]] as i16, c[sw[3]] as i16]
                }
                5 => [alpha_bump as i16; 4],
                6 => [(alpha_bump | alpha_bump >> 5) as i16; 4],
                _ => [0; 4],
            };
            // the inputs: prev / c0 / c1 / c2, tex, ras, konst, 255, 128, 0 (the registers
            // live in the table, so a stage's writes are the next stage's inputs)
            t[4] = [tex[0] as i16, tex[1] as i16, tex[2] as i16, tex[3] as i16];
            t[5] = rasc;
            t[6] = sg.konst;
            // both combiners read their inputs before either writes (a / b / c are 8 bits)
            let lo8 = |v: i16| (v & 0xFF) as i32;
            let pick = |(e, rep): (u8, bool), ch: usize| t[e as usize][if rep { 3 } else { ch }];
            let ins: [[i32; 4]; 3] = std::array::from_fn(|ch| [lo8(pick(sg.csel[0], ch)), lo8(pick(sg.csel[1], ch)), lo8(pick(sg.csel[2], ch)), pick(sg.csel[3], ch) as i32]);
            let a_ins = [lo8(t[sg.asel[0] as usize][3]), lo8(t[sg.asel[1] as usize][3]), lo8(t[sg.asel[2] as usize][3]), t[sg.asel[3] as usize][3] as i32];
            let (co, ao) = (&sg.cop, &sg.aop);
            // the colour combiner
            let mut res = [0i32; 3];
            if !co.compare {
                for ch in 0..3 { res[ch] = co.combine(ins[ch]); }
            } else {
                for ch in 0..3 {
                    let (a, b) = if co.mode == 3 { (ins[ch][0] as u32, ins[ch][1] as u32) } else { compare_ab(co.mode, &ins) };
                    let pass = if !co.eq { a > b } else { a == b };
                    res[ch] = ins[ch][3] + if pass { ins[ch][2] } else { 0 };
                }
            }
            for ch in 0..3 { t[co.dest][ch] = if co.clamp { res[ch].clamp(0, 255) } else { res[ch].clamp(-1024, 1023) } as i16; }
            // the alpha combiner
            let ares = if !ao.compare {
                ao.combine(a_ins)
            } else {
                let (a, b) = if ao.mode == 3 { (a_ins[0] as u32, a_ins[1] as u32) } else { compare_ab(ao.mode, &ins) };
                let pass = if !ao.eq { a > b } else { a == b };
                a_ins[3] + if pass { a_ins[2] } else { 0 }
            };
            t[ao.dest][3] = if ao.clamp { ares.clamp(0, 255) } else { ares.clamp(-1024, 1023) } as i16;
            if trace { println!("    stage {st}: map {} coord {:?} tex_on {} tex {tex:?} ras {rasc:?} konst {:?} csel {:?} asel {:?} -> regs {:?}", sg.texmap, texcoord, sg.tex_on, sg.konst, sg.csel, sg.asel, &t[..4]); }
        }
        let last_c = bp[0xC0 + 2 * (stages - 1)] >> 22 & 3;
        let last_a = bp[0xC1 + 2 * (stages - 1)] >> 22 & 3;
        let mut out = [t[last_c as usize][0] as u8, t[last_c as usize][1] as u8, t[last_c as usize][2] as u8, t[last_a as usize][3] as u8];
        if trace { println!("    out {out:?} alpha test {}", alpha_test(bp[0xF3], out[3] as i32)); }
        if !alpha_test(bp[0xF3], out[3] as i32) { return; }
        // z texture
        let zt2 = bp[0xF5];
        if zt2 >> 2 & 3 != 0 {
            let mut zt = bp[0xF4] & 0xFF_FFFF;
            zt = zt.wrapping_add(match zt2 & 3 {
                0 => raw_tex[3] as u32,
                1 => (raw_tex[3] as u32) << 8 | raw_tex[0] as u32,
                _ => (raw_tex[0] as u32) << 16 | (raw_tex[1] as u32) << 8 | raw_tex[2] as u32,
            });
            if zt2 >> 2 & 3 == 1 { zt = zt.wrapping_add(z); }
            z = zt & 0xFF_FFFF;
        }
        self.fog(&mut out, x, z);
        let efb = self.efb.as_mut().unwrap();
        if ztest && !early && !efb.z_compare(ux, uy, z, bp) { return; }
        efb.blend(ux, uy, out, bp);
    }

    fn indirect(&self, st: usize, uv: [i32; 2], ind: &[[u8; 4]; 4], tc: &mut [i32; 2], bump: &mut u8) {
        let r = self.bp[0x10 + st];
        let map = &ind[(r & 3) as usize];
        // (indmap channels: S = alpha, T = blue, U = green)
        *bump = match r >> 7 & 3 { 0 => 0, 1 => map[3], 2 => map[2], _ => map[1] };
        let fmt = r >> 2 & 3;
        let bias_v: i32 = if fmt == 0 { -128 } else { 1 };
        let bias = [if r >> 4 & 1 != 0 { bias_v } else { 0 }, if r >> 5 & 1 != 0 { bias_v } else { 0 }, if r >> 6 & 1 != 0 { bias_v } else { 0 }];
        let (shift, bump_shift) = match fmt { 0 => (0, None), 1 => (3, Some(5)), 2 => (4, Some(4)), _ => (5, Some(3)) };
        let ic = [(map[3] >> shift) as i32 + bias[0], (map[2] >> shift) as i32 + bias[1], (map[1] >> shift) as i32 + bias[2]];
        match bump_shift { None => *bump &= 0xF8, Some(s) => *bump = bump.wrapping_shl(s) }
        let mut tr = [0i32; 2];
        let mi = r >> 9 & 3;
        if mi != 0 {
            let b = 0x06 + 3 * (mi as usize - 1);
            let s11 = |v: u32| ((v << 21) as i32) >> 21;
            let (a, bb, c) = (self.bp[b], self.bp[b + 1], self.bp[b + 2]);
            let scale = (a >> 22 & 3) | (bb >> 22 & 3) << 2 | (c >> 22 & 1) << 4;
            let shift = 17 - scale as i32;
            match r >> 11 & 3 {
                0 => {
                    tr[0] = (s11(a) * ic[0] + s11(bb) * ic[1] + s11(c) * ic[2]) >> 3;
                    tr[1] = (s11(a >> 11) * ic[0] + s11(bb >> 11) * ic[1] + s11(c >> 11) * ic[2]) >> 3;
                }
                1 => { tr[0] = uv[0] * ic[0] / 256; tr[1] = uv[1] * ic[0] / 256; }
                2 => { tr[0] = uv[0] * ic[1] / 256; tr[1] = uv[1] * ic[1] / 256; }
                _ => {}
            }
            for t in tr.iter_mut() { *t = if shift >= 0 { *t >> shift } else { *t << -shift }; }
        }
        let wrapc = |c: i32, w: u32| match w { 0 => c, 1 => c & ((256 << 7) - 1), 2 => c & ((128 << 7) - 1), 3 => c & ((64 << 7) - 1), 4 => c & ((32 << 7) - 1), 5 => c & ((16 << 7) - 1), _ => 0 };
        let (s, t) = (wrapc(uv[0], r >> 13 & 7) + tr[0], wrapc(uv[1], r >> 16 & 7) + tr[1]);
        if r >> 20 & 1 != 0 { tc[0] += s; tc[1] += t; } else { *tc = [s, t]; }
    }

    fn fog(&self, out: &mut [u8; 4], x: i32, z: u32) {
        let p3 = self.bp[0xF1];
        let fsel = p3 >> 21 & 7;
        if fsel == 0 { return; }
        let p0 = self.bp[0xEE];
        let fl = |sign: u32, exp: u32, mant: u32| f32::from_bits(sign << 31 | exp << 23 | mant << 12);
        let nan = (p0 >> 11 & 0xFF) == 255 && (p3 >> 11 & 0xFF) == 255;
        let a = if nan { 0.0 } else { fl(p0 >> 19 & 1, p0 >> 11 & 0xFF, p0 & 0x7FF) };
        let c = if nan { if p0 >> 19 & 1 == 0 && p3 >> 19 & 1 == 0 { f32::NEG_INFINITY } else { f32::INFINITY } } else { fl(p3 >> 19 & 1, p3 >> 11 & 0xFF, p3 & 0x7FF) };
        let mut ze = if p3 >> 20 & 1 == 0 {
            let denom = (self.bp[0xEF] & 0xFF_FFFF) as i32 - ((z as i32) >> (self.bp[0xF0] & 0x1F));
            a * 16_777_215.0 / denom as f32
        } else {
            a * (z as i32 as f32 / 16_777_215.0)
        };
        let fr = self.bp[0xE8];
        if fr >> 10 & 1 != 0 {
            let wd = self.vp_width;
            let offset = (x - ((fr & 0x3FF) as i32 - 342)) as f32 / wd;
            let fi = (9.0 - offset.abs() * 9.0).clamp(0.0, 9.0);
            let lo = fi as usize;
            let hi = lo + 1;
            let kv = |i: usize| { let w = self.bp[0xE9 + (i / 2).min(4)]; (if i % 2 != 0 { w & 0xFFF } else { w >> 12 & 0xFFF }) as f32 / 256.0 * 4.0 };
            let f = hi as f32 - fi;
            let k = kv(lo) * f + kv(hi.min(9)) * (1.0 - f);
            ze *= (offset * offset + k * k).sqrt() / k;
        }
        ze -= c;
        let mut fog = ze.clamp(0.0, 1.0);
        fog = match fsel {
            4 => 1.0 - (2.0f32).powf(-8.0 * fog),
            5 => 1.0 - (2.0f32).powf(-8.0 * fog * fog),
            6 => (2.0f32).powf(-8.0 * (1.0 - fog)),
            7 => { let g = 1.0 - fog; (2.0f32).powf(-8.0 * g * g) }
            _ => fog,
        };
        let fi = (fog * 256.0) as u32;
        let inv = 256 - fi;
        let col = self.bp[0xF2];
        let fc = [(col >> 16 & 0xFF), (col >> 8 & 0xFF), (col & 0xFF)];
        for i in 0..3 { out[i] = ((out[i] as u32 * inv + fi * fc[i]) >> 8) as u8; }
    }
}

/// A TEV stage's registers, decoded once for a batch of triangles
struct Stage {
    tex_on: bool,
    texmap: usize,
    texcoord: usize,
    chan: u32,
    tex_swap: [usize; 4],
    ras_swap: [usize; 4],
    konst: [i16; 4],
    /// the colour inputs a / b / c / d: (input, alpha replicated), inputs as in `table`
    csel: [(u8, bool); 4],
    asel: [u8; 4],
    /// the colour and alpha combiners' settings
    cop: Comb,
    aop: Comb,
}

/// A combiner's settings, decoded from its register
struct Comb { compare: bool, mode: u32, eq: bool, clamp: bool, dest: usize, bias: i32, lsh: u32, rsh: u32, sub: bool, round: i32 }

impl Comb {
    fn new(cfg: u32) -> Self {
        let scale = cfg >> 20 & 3;
        let sub = cfg >> 18 & 1 != 0;
        Comb {
            compare: cfg >> 16 & 3 == 3, mode: cfg >> 20 & 3, eq: cfg >> 18 & 1 != 0, clamp: cfg >> 19 & 1 != 0, dest: (cfg >> 22 & 3) as usize,
            bias: [0, 128, -128, 0][(cfg >> 16 & 3) as usize], lsh: [0, 1, 2, 0][scale as usize], rsh: [0, 0, 0, 1][scale as usize],
            sub, round: if scale == 3 { 0 } else if sub { 127 } else { 128 },
        }
    }

    /// Regular combiner: d + lerp(a, b, c) with bias / scale / sub, as Dolphin's
    #[inline(always)]
    fn combine(&self, i: [i32; 4]) -> i32 {
        let (a, b, c, d) = (i[0], i[1], i[2], i[3]);
        let c = c + (c >> 7);
        let mut t = a * (256 - c) + b * c;
        t <<= self.lsh;
        t += self.round;
        t = if self.sub { -t >> 8 } else { t >> 8 };
        (((d + self.bias) << self.lsh) + t) >> self.rsh
    }
}

pub struct Tev {
    n: usize,
    stages: Vec<Stage>,
    /// colour channels 0 / 1 read by some stage
    ras_used: [bool; 2],
}

impl Tev {
    fn new(bp: &[u32; 0x100], k: &[[i16; 4]; 4], numtexgens: usize) -> Self {
        let n = (bp[0] >> 10 & 0xF) as usize + 1;
        let kv = |sel: u32| -> [i16; 4] {
            match sel {
                0 => [255; 4], 1 => [223; 4], 2 => [191; 4], 3 => [159; 4], 4 => [128; 4], 5 => [96; 4], 6 => [64; 4], 7 => [32; 4],
                8..=11 => [0; 4],
                12..=15 => { let c = k[(sel - 12) as usize]; [c[0], c[1], c[2], 0] }
                16..=19 => [k[(sel - 16) as usize][0]; 4],
                20..=23 => [k[(sel - 20) as usize][1]; 4],
                24..=27 => [k[(sel - 24) as usize][2]; 4],
                _ => [k[(sel - 28) as usize][3]; 4],
            }
        };
        let csel = |sel: u32| -> (u8, bool) {
            match sel {
                0..=7 => ((sel / 2) as u8, sel & 1 != 0),
                8 => (4, false), 9 => (4, true), 10 => (5, false), 11 => (5, true),
                12 => (7, false), 13 => (8, false), 14 => (6, false), _ => (9, false),
            }
        };
        let asel = |sel: u32| -> u8 { match sel { 0..=6 => sel as u8, _ => 9 } };
        let stages: Vec<Stage> = (0..n).map(|st| {
            let order = bp[0x28 + st / 2] >> if st & 1 != 0 { 12 } else { 0 };
            let (cc, ac) = (bp[0xC0 + 2 * st], bp[0xC1 + 2 * st]);
            let mut texcoord = (order >> 3 & 7) as usize;
            if texcoord >= numtexgens { texcoord = 0; }
            let ks = bp[0xF6 + st / 2];
            let (kc, ka) = if st & 1 != 0 { (ks >> 14 & 0x1F, ks >> 19 & 0x1F) } else { (ks >> 4 & 0x1F, ks >> 9 & 0x1F) };
            let konst = { let c = kv(kc); let a = kv(ka); [c[0], c[1], c[2], a[3]] };
            Stage {
                tex_on: order >> 6 & 1 != 0, texmap: (order & 7) as usize, texcoord, chan: order >> 7 & 7,
                tex_swap: swap_table(bp, (ac >> 2 & 3) as usize), ras_swap: swap_table(bp, (ac & 3) as usize), konst,
                csel: [csel(cc >> 12 & 0xF), csel(cc >> 8 & 0xF), csel(cc >> 4 & 0xF), csel(cc & 0xF)],
                asel: [asel(ac >> 13 & 7), asel(ac >> 10 & 7), asel(ac >> 7 & 7), asel(ac >> 4 & 7)],
                cop: Comb::new(cc), aop: Comb::new(ac),
            }
        }).collect();
        let ras_used = [stages.iter().any(|g| g.chan == 0), stages.iter().any(|g| g.chan == 1)];
        Tev { n, stages, ras_used }
    }
}

struct Slopes { z: Slope, w: Slope, color: [[Slope; 4]; 2], tex: [[Slope; 3]; 8] }

struct Block {
    /// [x][y][texgen] = (u, v) in texels
    uv: [[[[f32; 2]; 8]; 2]; 2],
    tex_lod: [(i32, bool); 16],
    ind_lod: [(i32, bool); 4],
}

pub fn unit_base(map: usize) -> usize { if map < 4 { 0x80 + map } else { 0xA0 + map - 4 } }

/// The swap table: for each output channel (RGBA), which input channel
fn swap_table(bp: &[u32; 0x100], n: usize) -> [usize; 4] {
    let (rg, ba) = (bp[0xF6 + 2 * n], bp[0xF7 + 2 * n]);
    [(rg & 3) as usize, (rg >> 2 & 3) as usize, (ba & 3) as usize, (ba >> 2 & 3) as usize]
}

#[cfg(test)]
pub fn combine_for_test(i: [i32; 4], cfg: u32) -> i32 { combine(i, cfg) }

/// Regular combiner: d + lerp(a, b, c) with bias / scale / sub, as Dolphin's
fn combine(i: [i32; 4], cfg: u32) -> i32 { Comb::new(cfg).combine(i) }

/// The compare modes' a / b: R8, GR16, BGR24 (from the colour inputs' a / b)
fn compare_ab(mode: u32, ins: &[[i32; 4]]) -> (u32, u32) {
    let (r, g, b) = (&ins[0], &ins[1], &ins[2]);
    match mode {
        0 => (r[0] as u32, r[1] as u32),
        1 => ((g[0] << 8 | r[0]) as u32, (g[1] << 8 | r[1]) as u32),
        _ => ((b[0] << 16 | g[0] << 8 | r[0]) as u32, (b[1] << 16 | g[1] << 8 | r[1]) as u32),
    }
}

fn alpha_test(at: u32, a: i32) -> bool {
    let cmp = |func: u32, r: i32| match func { 0 => false, 1 => a < r, 2 => a == r, 3 => a <= r, 4 => a > r, 5 => a != r, 6 => a >= r, _ => true };
    let c0 = cmp(at >> 16 & 7, (at & 0xFF) as i32);
    let c1 = cmp(at >> 19 & 7, (at >> 8 & 0xFF) as i32);
    match at >> 22 & 3 { 0 => c0 && c1, 1 => c0 || c1, 2 => c0 ^ c1, _ => !(c0 ^ c1) }
}
