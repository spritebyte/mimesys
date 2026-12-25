//! Vertex loading and the transform unit (XF): positions, normals, the two colour
//! channels with lighting, texture coordinate generation. After Dolphin's VertexLoader_*,
//! SWVertexLoader.cpp and TransformUnit.cpp (GPL-2.0-or-later).

/// XF memory: matrices, lights, registers (0x1000-0x1057)
pub const XF_SIZE: usize = 0x1058;

#[derive(Clone, Copy, Default, Debug)]
pub struct InVertex {
    pub pos: [f32; 3],
    pub normal: [[f32; 3]; 3],
    /// RGBA
    pub color: [[u8; 4]; 2],
    pub tex: [[f32; 2]; 8],
    pub posmtx: u32,
    pub texmtx: [u32; 8],
}

#[derive(Clone, Copy, Default, Debug)]
pub struct OutVertex {
    pub mv: [f32; 3],
    pub proj: [f32; 4],
    pub screen: [f32; 3],
    pub normal: [[f32; 3]; 3],
    /// RGBA
    pub color: [[u8; 4]; 2],
    pub tex: [[f32; 3]; 8],
}

impl OutVertex {
    /// (the clipper's interpolation)
    pub fn lerp(t: f32, a: &OutVertex, b: &OutVertex) -> OutVertex {
        let l = |x: f32, y: f32| x + (y - x) * t;
        let mut o = OutVertex::default();
        for i in 0..3 { o.mv[i] = l(a.mv[i], b.mv[i]); }
        for i in 0..4 { o.proj[i] = l(a.proj[i], b.proj[i]); }
        for n in 0..3 { for i in 0..3 { o.normal[n][i] = l(a.normal[n][i], b.normal[n][i]); } }
        for c in 0..2 { for i in 0..4 { o.color[c][i] = l(a.color[c][i] as f32, b.color[c][i] as f32) as u8; } }
        for k in 0..8 { for i in 0..3 { o.tex[k][i] = l(a.tex[k][i], b.tex[k][i]); } }
        o
    }
}

fn f(xf: &[u32], a: usize) -> f32 { f32::from_bits(xf[a]) }

// ---- decoding ----

/// One component of `fmt` (0 u8, 1 s8, 2 u16, 3 s16, 4+ f32) at `d`, raw
fn component(d: &[u8], fmt: u32) -> (f32, usize) {
    let b = |i: usize| d.get(i).copied().unwrap_or(0);
    match fmt {
        0 => (b(0) as f32, 1),
        1 => (b(0) as i8 as f32, 1),
        2 => (u16::from_be_bytes([b(0), b(1)]) as f32, 2),
        3 => (i16::from_be_bytes([b(0), b(1)]) as f32, 2),
        _ => (f32::from_bits(u32::from_be_bytes([b(0), b(1), b(2), b(3)])), 4),
    }
}

fn comp_size(fmt: u32) -> usize { match fmt { 0 | 1 => 1, 2 | 3 => 2, _ => 4 } }

/// Normals have fixed scales: u8 /128, s8 /64, u16 /32768, s16 /16384
fn normal_scale(fmt: u32) -> f32 {
    match fmt { 0 => 1.0 / 128.0, 1 => 1.0 / 64.0, 2 => 1.0 / 32768.0, 3 => 1.0 / 16384.0, _ => 1.0 }
}

fn decode_color(d: &[u8], fmt: u32) -> ([u8; 4], usize) {
    let b = |i: usize| d.get(i).copied().unwrap_or(0);
    let c5 = |v: u32| ((v << 3) | (v >> 2)) as u8;
    let c6 = |v: u32| ((v << 2) | (v >> 4)) as u8;
    let c4 = |v: u32| ((v << 4) | v) as u8;
    match fmt {
        0 => { let v = u16::from_be_bytes([b(0), b(1)]) as u32; ([c5(v >> 11), c6(v >> 5 & 0x3F), c5(v & 0x1F), 255], 2) }
        1 => ([b(0), b(1), b(2), 255], 3),
        2 => ([b(0), b(1), b(2), 255], 4),
        3 => { let v = u16::from_be_bytes([b(0), b(1)]) as u32; ([c4(v >> 12), c4(v >> 8 & 0xF), c4(v >> 4 & 0xF), c4(v & 0xF)], 2) }
        4 => { let v = (b(0) as u32) << 16 | (b(1) as u32) << 8 | b(2) as u32; ([c6(v >> 18), c6(v >> 12 & 0x3F), c6(v >> 6 & 0x3F), c6(v & 0x3F)], 3) }
        _ => ([b(0), b(1), b(2), b(3)], 4),
    }
}

/// Vertex decoding state for one primitive's format
pub struct Loader<'a> {
    pub cp: &'a [u32; 0x100],
    pub xf: &'a [u32],
    pub ram: &'a [u8],
    pub vat: usize,
}

impl Loader<'_> {
    /// An attribute's bytes: in the vertex (direct) or from its array in RAM (indexed);
    /// `mode` from the VCD (1 direct, 2 index8, 3 index16). Moves `at` past it.
    fn attr<'d>(&self, data: &'d [u8], at: &mut usize, mode: u32, array: usize, size: usize, tmp: &'d mut Vec<u8>) -> &'d [u8] {
        match mode {
            1 => { let s = &data[(*at).min(data.len())..(*at + size).min(data.len())]; *at += size; s }
            2 | 3 => {
                let idx = if mode == 2 { let v = data.get(*at).copied().unwrap_or(0) as usize; *at += 1; v }
                    else { let v = u16::from_be_bytes([data.get(*at).copied().unwrap_or(0), data.get(*at + 1).copied().unwrap_or(0)]) as usize; *at += 2; v };
                self.array_bytes(array, idx, 0, size, tmp)
            }
            _ => &[],
        }
    }

    fn array_bytes<'d>(&self, array: usize, idx: usize, offset: usize, size: usize, tmp: &'d mut Vec<u8>) -> &'d [u8] {
        let base = (self.cp[0xA0 + array] & 0x01FF_FFFF) as usize;
        let stride = (self.cp[0xB0 + array] & 0xFF) as usize;
        let a = base + idx * stride + offset;
        tmp.clear();
        for k in 0..size { tmp.push(self.ram.get((a + k) & 0x01FF_FFFF).copied().unwrap_or(0)); }
        tmp.as_slice()
    }

    pub fn decode(&self, data: &[u8]) -> InVertex {
        let lo = self.cp[0x50];
        let hi = self.cp[0x60];
        let a = self.cp[0x70 + self.vat];
        let b = self.cp[0x80 + self.vat];
        let c = self.cp[0x90 + self.vat];
        let mut v = InVertex::default();
        // matrix indices: from XF unless the vertex has its own
        let ma = self.xf[0x1018];
        let mb = self.xf[0x1019];
        v.posmtx = ma & 0x3F;
        for k in 0..4 { v.texmtx[k] = ma >> (6 + 6 * k) & 0x3F; }
        for k in 0..4 { v.texmtx[4 + k] = mb >> (6 * k) & 0x3F; }
        let mut at = 0;
        let byte = |at: &mut usize| { let v = data.get(*at).copied().unwrap_or(0) as u32; *at += 1; v };
        if lo & 1 != 0 { v.posmtx = byte(&mut at) & 0x3F; }
        for k in 0..8 { if lo >> (1 + k) & 1 != 0 { v.texmtx[k] = byte(&mut at) & 0x3F; } }
        let mut tmp = Vec::new();
        // position
        let pos_n = if a & 1 != 0 { 3 } else { 2 };
        let pf = a >> 1 & 7;
        let pscale = if pf < 4 { 1.0 / (1u32 << (a >> 4 & 0x1F)) as f32 } else { 1.0 };
        let s = self.attr(data, &mut at, lo >> 9 & 3, 0, pos_n * comp_size(pf), &mut tmp);
        let mut o = 0;
        for i in 0..pos_n { let (x, n) = component(&s[o.min(s.len())..], pf); v.pos[i] = x * pscale; o += n; }
        // normal (and binormal / tangent)
        let nmode = lo >> 11 & 3;
        if nmode != 0 {
            let nf = a >> 10 & 7;
            let nbt = a >> 9 & 1 != 0;
            let count = if nbt { 3 } else { 1 };
            let csize = comp_size(nf);
            let ns = normal_scale(nf);
            if nbt && a >> 31 != 0 && nmode >= 2 {
                // three indices, each to one of the three vectors
                for n in 0..3 {
                    let idx = if nmode == 2 { byte(&mut at) as usize } else { let x = u16::from_be_bytes([data.get(at).copied().unwrap_or(0), data.get(at + 1).copied().unwrap_or(0)]) as usize; at += 2; x };
                    let s = self.array_bytes(1, idx, n * 3 * csize, 3 * csize, &mut tmp);
                    for i in 0..3 { v.normal[n][i] = component(&s[(i * csize).min(s.len())..], nf).0 * ns; }
                }
            } else {
                let s = self.attr(data, &mut at, nmode, 1, count * 3 * csize, &mut tmp);
                for n in 0..count { for i in 0..3 { v.normal[n][i] = component(&s[((n * 3 + i) * csize).min(s.len())..], nf).0 * ns; } }
            }
        }
        // colours (when only colour 1 is there, it's channel 0's)
        let col_size = |fmt: u32| match fmt { 0 | 3 => 2, 1 | 4 => 3, _ => 4 };
        let mut cols: Vec<[u8; 4]> = Vec::new();
        for (k, mode) in [(0usize, lo >> 13 & 3), (1, lo >> 15 & 3)] {
            if mode == 0 { continue; }
            let fmt = if k == 0 { a >> 14 & 7 } else { a >> 18 & 7 };
            let s = self.attr(data, &mut at, mode, 2 + k, col_size(fmt), &mut tmp);
            cols.push(decode_color(s, fmt).0);
        }
        v.color = [[255; 4]; 2];
        for (k, col) in cols.into_iter().enumerate() { v.color[k] = col; }
        // texture coordinates
        let tc: [(u32, u32, u32); 8] = [
            (a >> 21 & 1, a >> 22 & 7, a >> 25 & 0x1F),
            (b & 1, b >> 1 & 7, b >> 4 & 0x1F),
            (b >> 9 & 1, b >> 10 & 7, b >> 13 & 0x1F),
            (b >> 18 & 1, b >> 19 & 7, b >> 22 & 0x1F),
            (b >> 27 & 1, b >> 28 & 7, c & 0x1F),
            (c >> 5 & 1, c >> 6 & 7, c >> 9 & 0x1F),
            (c >> 14 & 1, c >> 15 & 7, c >> 18 & 0x1F),
            (c >> 23 & 1, c >> 24 & 7, c >> 27 & 0x1F),
        ];
        for (k, &(cnt, fmt, frac)) in tc.iter().enumerate() {
            let mode = hi >> (2 * k) & 3;
            if mode == 0 { continue; }
            let n = if cnt != 0 { 2 } else { 1 };
            let scale = if fmt < 4 { 1.0 / (1u32 << frac) as f32 } else { 1.0 };
            let s = self.attr(data, &mut at, mode, 4 + k, n * comp_size(fmt), &mut tmp);
            let mut o = 0;
            for i in 0..n { let (x, sz) = component(&s[o.min(s.len())..], fmt); v.tex[k][i] = x * scale; o += sz; }
        }
        v
    }
}

// ---- the transform unit ----

fn mul34(m: &[f32; 12], v: [f32; 3]) -> [f32; 3] {
    [m[0] * v[0] + m[1] * v[1] + m[2] * v[2] + m[3],
     m[4] * v[0] + m[5] * v[1] + m[6] * v[2] + m[7],
     m[8] * v[0] + m[9] * v[1] + m[10] * v[2] + m[11]]
}

fn matrix(xf: &[u32], base: usize) -> [f32; 12] {
    let mut m = [0.0; 12];
    for (i, x) in m.iter_mut().enumerate() { *x = f(xf, (base + i) & 0xFFF); }
    m
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 { a[0] * b[0] + a[1] * b[1] + a[2] * b[2] }
fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] { [a[0] - b[0], a[1] - b[1], a[2] - b[2]] }
fn normalized(a: [f32; 3]) -> [f32; 3] {
    let l = dot(a, a).sqrt();
    if l == 0.0 { a } else { [a[0] / l, a[1] / l, a[2] / l] }
}

pub fn transform(xf: &[u32], bp: &[u32; 0x100], v: &InVertex) -> OutVertex {
    let mut o = OutVertex::default();
    // position
    let m = matrix(xf, v.posmtx as usize * 4);
    o.mv = mul34(&m, v.pos);
    let p: Vec<f32> = (0..6).map(|i| f(xf, 0x1020 + i)).collect();
    o.proj = if xf[0x1026] == 0 {
        [p[0] * o.mv[0] + p[1] * o.mv[2], p[2] * o.mv[1] + p[3] * o.mv[2], (p[4] * o.mv[2] + p[5]) * (1.0 - 1e-7), -o.mv[2]]
    } else {
        [p[0] * o.mv[0] + p[1], p[2] * o.mv[1] + p[3], p[4] * o.mv[2] + p[5], 1.0]
    };
    // normals
    let nb = 0x400 + (v.posmtx as usize & 31) * 3;
    for n in 0..3 {
        let nm = |r: usize, c: usize| f(xf, nb + r * 3 + c);
        let s = v.normal[n];
        o.normal[n] = [nm(0, 0) * s[0] + nm(0, 1) * s[1] + nm(0, 2) * s[2],
                       nm(1, 0) * s[0] + nm(1, 1) * s[1] + nm(1, 2) * s[2],
                       nm(2, 0) * s[0] + nm(2, 1) * s[1] + nm(2, 2) * s[2]];
    }
    o.normal[0] = normalized(o.normal[0]);
    // colours
    for ch in 0..2 {
        let cc = xf[0x100E + ch];
        let ac = xf[0x1010 + ch];
        let matw = xf[0x100C + ch];
        let ambw = xf[0x100A + ch];
        let rgba = |w: u32| [(w >> 24) as u8, (w >> 16) as u8, (w >> 8) as u8, w as u8];
        let mat = if cc & 1 != 0 { v.color[ch] } else { rgba(matw) };
        let mut out = mat;
        if cc & 2 != 0 {
            let amb = if cc >> 6 & 1 != 0 { v.color[ch] } else { rgba(ambw) };
            let mut l = [amb[0] as f32, amb[1] as f32, amb[2] as f32];
            let mask = (cc >> 2 & 0xF) | (cc >> 11 & 0xF) << 4;
            for n in 0..8 {
                if mask >> n & 1 != 0 {
                    let (k, _) = light(xf, n, o.mv, o.normal[0], cc);
                    for i in 0..3 { l[i] += k[i]; }
                }
            }
            for i in 0..3 {
                let x = (l[i] as i32).clamp(0, 255);
                out[i] = ((mat[i] as i32 * (x + (x >> 7))) >> 8) as u8;
            }
        }
        let mat_a = if ac & 1 != 0 { v.color[ch][3] } else { matw as u8 };
        out[3] = mat_a;
        if ac & 2 != 0 {
            let mut l = if ac >> 6 & 1 != 0 { v.color[ch][3] as f32 } else { (ambw & 0xFF) as f32 };
            let mask = (ac >> 2 & 0xF) | (ac >> 11 & 0xF) << 4;
            for n in 0..8 {
                if mask >> n & 1 != 0 { l += light(xf, n, o.mv, o.normal[0], ac).1; }
            }
            let x = (l as i32).clamp(0, 255);
            out[3] = ((mat_a as i32 * (x + (x >> 7))) >> 8) as u8;
        }
        o.color[ch] = out;
    }
    // texture coordinates
    let num = (xf[0x103F] & 0xF).min(8) as usize;
    for k in 0..num {
        let info = xf[0x1040 + k];
        match info >> 4 & 7 {
            0 => {
                let row = info >> 7 & 0x1F;
                let mut src = match row {
                    0 => v.pos,
                    1 => v.normal[0],
                    3 => v.normal[1],
                    4 => v.normal[2],
                    5..=12 => { let t = v.tex[(row - 5) as usize]; [t[0], t[1], 1.0] }
                    _ => [0.0, 0.0, 1.0],
                };
                for x in src.iter_mut() { if x.is_nan() { *x = 1.0; } }
                let ab11 = info >> 2 & 1 == 0;
                if ab11 { src[2] = 1.0; }
                let m = matrix(xf, v.texmtx[k] as usize * 4);
                let mut d = if info >> 1 & 1 == 0 {
                    [m[0] * src[0] + m[1] * src[1] + m[2] * src[2] + m[3], m[4] * src[0] + m[5] * src[1] + m[6] * src[2] + m[7], 1.0]
                } else {
                    mul34(&m, src)
                };
                if xf[0x1012] & 1 != 0 {
                    let pi = xf[0x1050 + k];
                    let pm = matrix(xf, 0x500 + (pi & 0x3F) as usize * 4);
                    let t = if pi >> 8 & 1 != 0 { normalized(d) } else { d };
                    d = mul34(&pm, t);
                }
                if d[2] == 0.0 {
                    d[0] = (d[0] / 2.0).clamp(-1.0, 1.0);
                    d[1] = (d[1] / 2.0).clamp(-1.0, 1.0);
                }
                o.tex[k] = d;
            }
            1 => {
                // emboss: shift by the light direction along the binormals
                let ln = (info >> 15 & 7) as usize;
                let src = (info >> 12 & 7) as usize;
                let lp = [f(xf, 0x600 + ln * 16 + 10), f(xf, 0x600 + ln * 16 + 11), f(xf, 0x600 + ln * 16 + 12)];
                let ldir = normalized(sub(lp, o.mv));
                let base = o.tex[src];
                o.tex[k] = [base[0] + dot(ldir, o.normal[1]), base[1] + dot(ldir, o.normal[2]), base[2]];
            }
            2 | 3 => {
                let c = o.color[((info >> 4 & 7) - 2) as usize];
                o.tex[k] = [c[0] as f32 / 255.0, c[1] as f32 / 255.0, 1.0];
            }
            _ => {}
        }
    }
    for k in 0..num {
        o.tex[k][0] *= ((bp[0x30 + 2 * k] & 0xFFFF) + 1) as f32;
        o.tex[k][1] *= ((bp[0x31 + 2 * k] & 0xFFFF) + 1) as f32;
    }
    o
}

/// A light's contribution: (rgb, alpha) as Dolphin's LightColor / LightAlpha
fn light(xf: &[u32], n: usize, pos: [f32; 3], normal: [f32; 3], chan: u32) -> ([f32; 3], f32) {
    let b = 0x600 + n * 16;
    let col = xf[b + 3];
    let v3 = |o: usize| [f(xf, b + o), f(xf, b + o + 1), f(xf, b + o + 2)];
    let (cosatt, distatt, lpos, ldirection) = (v3(4), v3(7), v3(10), v3(13));
    let mut ldir = sub(lpos, pos);
    let diffuse = chan >> 7 & 3;
    let attn = match chan >> 9 & 3 {
        0 | 2 => {
            ldir = normalized(ldir);
            if ldir == [0.0, 0.0, 0.0] { ldir = normal; }
            1.0
        }
        1 => {
            ldir = normalized(ldir);
            let a = if dot(ldir, normal) >= 0.0 { dot(ldirection, normal).max(0.0) } else { 0.0 };
            let att = [1.0, a, a * a];
            let dist = if diffuse != 0 { normalized(distatt) } else { distatt };
            safe_div(dot(att, cosatt).max(0.0), dot(att, dist))
        }
        _ => {
            let d2 = dot(ldir, ldir);
            let d = d2.sqrt();
            ldir = [ldir[0] / d, ldir[1] / d, ldir[2] / d];
            let a = dot(ldir, ldirection).max(0.0);
            let ca = cosatt[0] + cosatt[1] * a + cosatt[2] * a * a;
            let da = distatt[0] + distatt[1] * d + distatt[2] * d2;
            safe_div(ca.max(0.0), da)
        }
    };
    let dif = dot(ldir, normal);
    let k = match diffuse { 0 => attn, 1 => attn * dif, _ => attn * dif.max(0.0) };
    let c = [(col >> 24 & 0xFF) as f32, (col >> 16 & 0xFF) as f32, (col >> 8 & 0xFF) as f32, (col & 0xFF) as f32];
    ([c[0] * k, c[1] * k, c[2] * k], c[3] * k)
}

fn safe_div(n: f32, d: f32) -> f32 { if d == 0.0 { if n > 0.0 { 1.0 } else { 0.0 } } else { n / d } }
