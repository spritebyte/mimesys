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
#[cfg(test)]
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
    /// RAM still being written in the background, and whether an array read ran into it
    pub busy: &'a [super::background::Range],
    pub hit: std::cell::Cell<bool>,
}

impl<'a> Loader<'a> {
    /// An attribute's bytes: in the vertex (direct) or from its array in RAM (indexed);
    /// `mode` from the VCD (1 direct, 2 index8, 3 index16). Moves `at` past it.
    fn attr<'d>(&self, data: &'d [u8], at: &mut usize, mode: u32, array: usize, size: usize, tmp: &'d mut [u8; 36]) -> &'d [u8] where 'a: 'd {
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

    fn array_bytes<'d>(&self, array: usize, idx: usize, offset: usize, size: usize, tmp: &'d mut [u8; 36]) -> &'d [u8] where 'a: 'd {
        let base = (self.cp[0xA0 + array] & 0x01FF_FFFF) as usize;
        let stride = (self.cp[0xB0 + array] & 0xFF) as usize;
        let a = base + idx * stride + offset;
        // (straight from RAM; past its end, byte by byte with zeros)
        let ram: &'a [u8] = self.ram;
        if !self.busy.is_empty() && self.busy.iter().any(|r| r.blocks(a, a + size, false)) { self.hit.set(true); return &tmp[..size]; }
        if a + size <= ram.len().min(0x0200_0000) { return &ram[a..a + size]; }
        for (k, t) in tmp[..size].iter_mut().enumerate() { *t = self.ram.get((a + k) & 0x01FF_FFFF).copied().unwrap_or(0); }
        &tmp[..size]
    }

    /// (the reference for `Plan::decode`)
    #[cfg(test)]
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
        // (the largest attribute: three float vectors)
        let mut tmp = [0u8; 36];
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
        v.color = [[255; 4]; 2];
        let mut cols = 0;
        for (k, mode) in [(0usize, lo >> 13 & 3), (1, lo >> 15 & 3)] {
            if mode == 0 { continue; }
            let fmt = if k == 0 { a >> 14 & 7 } else { a >> 18 & 7 };
            let s = self.attr(data, &mut at, mode, 2 + k, col_size(fmt), &mut tmp);
            v.color[cols] = decode_color(s, fmt).0;
            cols += 1;
        }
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

// ---- the same, prepared ----

/// Components of `fmt` from `s` to `out`, scaled (all of `out`'s bytes are there)
#[inline(always)]
fn components(s: &[u8], fmt: u32, scale: f32, out: &mut [f32]) {
    match fmt {
        0 => for (o, &b) in out.iter_mut().zip(s) { *o = b as f32 * scale; },
        1 => for (o, &b) in out.iter_mut().zip(s) { *o = b as i8 as f32 * scale; },
        2 => for (o, b) in out.iter_mut().zip(s.chunks_exact(2)) { *o = u16::from_be_bytes([b[0], b[1]]) as f32 * scale; },
        3 => for (o, b) in out.iter_mut().zip(s.chunks_exact(2)) { *o = i16::from_be_bytes([b[0], b[1]]) as f32 * scale; },
        _ => for (o, b) in out.iter_mut().zip(s.chunks_exact(4)) { *o = f32::from_bits(u32::from_be_bytes([b[0], b[1], b[2], b[3]])) * scale; },
    }
}

#[derive(Clone, Copy, Default)]
struct Light { color: [f32; 4], cosatt: [f32; 3], distatt: [f32; 3], pos: [f32; 3], dir: [f32; 3] }

/// One channel's colour or alpha control
#[derive(Clone, Copy, Default)]
struct Control { lit: bool, amb_vertex: bool, mat_vertex: bool, mask: u32, diffuse: u32, attn: u32 }

impl Control {
    fn of(c: u32) -> Control {
        Control { lit: c & 2 != 0, amb_vertex: c >> 6 & 1 != 0, mat_vertex: c & 1 != 0, mask: (c >> 2 & 0xF) | (c >> 11 & 0xF) << 4, diffuse: c >> 7 & 3, attn: c >> 9 & 3 }
    }
}

#[derive(Clone, Copy, Default)]
struct TexGen { kind: u32, row: u32, ab11: bool, stq: bool, matrix: [f32; 12], post: Option<([f32; 12], bool)>, emboss: (usize, usize), scale: [f32; 2] }

#[derive(Clone, Copy, Default)]
struct TexCoord { to: usize, mode: u32, n: usize, fmt: u32, size: usize, scale: f32 }

/// What making a vertex takes from the registers, worked out once for as long as they stay
/// the same (`Cache::forget`)
#[derive(Clone)]
pub struct Plan {
    lo: u32,
    /// some vertices choose their matrices
    own_matrices: bool,
    posmtx: u32,
    texmtx: [u32; 8],
    pos: (usize, u32, f32),
    normal: (u32, bool, u32, f32),
    colors: [(u32, u32); 2],
    texcoords: [TexCoord; 8],
    n_tex: usize,
    pos_matrix: [f32; 12],
    normal_matrix: [f32; 9],
    projection: [f32; 6],
    perspective: bool,
    /// lights or texture coordinates use the normals
    use_normals: bool,
    material: [[u8; 4]; 2],
    ambient: [[u8; 4]; 2],
    control: [(Control, Control); 2],
    lights: [Light; 8],
    gens: [TexGen; 8],
    n_gens: usize,
}

fn normal_matrix(xf: &[u32], posmtx: u32) -> [f32; 9] { let b = 0x400 + (posmtx as usize & 31) * 3; std::array::from_fn(|i| f(xf, b + i)) }

impl Plan {
    pub fn new(cp: &[u32; 0x100], xf: &[u32], bp: &[u32; 0x100], vat: usize) -> Plan {
        let (lo, hi) = (cp[0x50], cp[0x60]);
        let (a, b, c) = (cp[0x70 + vat], cp[0x80 + vat], cp[0x90 + vat]);
        let (ma, mb) = (xf[0x1018], xf[0x1019]);
        let posmtx = ma & 0x3F;
        let texmtx: [u32; 8] = std::array::from_fn(|k| if k < 4 { ma >> (6 + 6 * k) & 0x3F } else { mb >> (6 * (k - 4)) & 0x3F });
        let scale = |fmt: u32, frac: u32| if fmt < 4 { 1.0 / (1u32 << frac) as f32 } else { 1.0 };
        let tc = [
            (a >> 21 & 1, a >> 22 & 7, a >> 25 & 0x1F),
            (b & 1, b >> 1 & 7, b >> 4 & 0x1F),
            (b >> 9 & 1, b >> 10 & 7, b >> 13 & 0x1F),
            (b >> 18 & 1, b >> 19 & 7, b >> 22 & 0x1F),
            (b >> 27 & 1, b >> 28 & 7, c & 0x1F),
            (c >> 5 & 1, c >> 6 & 7, c >> 9 & 0x1F),
            (c >> 14 & 1, c >> 15 & 7, c >> 18 & 0x1F),
            (c >> 23 & 1, c >> 24 & 7, c >> 27 & 0x1F),
        ];
        let mut texcoords = [TexCoord::default(); 8];
        let mut n_tex = 0;
        for (k, &(cnt, fmt, frac)) in tc.iter().enumerate() {
            let mode = hi >> (2 * k) & 3;
            if mode == 0 { continue; }
            let n = cnt as usize + 1;
            texcoords[n_tex] = TexCoord { to: k, mode, n, fmt, size: n * comp_size(fmt), scale: scale(fmt, frac) };
            n_tex += 1;
        }
        let rgba = |w: u32| [(w >> 24) as u8, (w >> 16) as u8, (w >> 8) as u8, w as u8];
        let control: [(Control, Control); 2] = std::array::from_fn(|ch| (Control::of(xf[0x100E + ch]), Control::of(xf[0x1010 + ch])));
        let lights = std::array::from_fn(|n| {
            let b = 0x600 + n * 16;
            let v3 = |o: usize| [f(xf, b + o), f(xf, b + o + 1), f(xf, b + o + 2)];
            Light { color: rgba(xf[b + 3]).map(|x| x as f32), cosatt: v3(4), distatt: v3(7), pos: v3(10), dir: v3(13) }
        });
        let n_gens = (xf[0x103F] & 0xF).min(8) as usize;
        let mut gens = [TexGen::default(); 8];
        for (k, g) in gens.iter_mut().enumerate().take(n_gens) {
            let info = xf[0x1040 + k];
            let pi = xf[0x1050 + k];
            *g = TexGen {
                kind: info >> 4 & 7, row: info >> 7 & 0x1F, ab11: info >> 2 & 1 == 0, stq: info >> 1 & 1 != 0,
                matrix: matrix(xf, texmtx[k] as usize * 4),
                post: (xf[0x1012] & 1 != 0).then(|| (matrix(xf, 0x500 + (pi & 0x3F) as usize * 4), pi >> 8 & 1 != 0)),
                emboss: ((info >> 15 & 7) as usize, (info >> 12 & 7) as usize),
                scale: [((bp[0x30 + 2 * k] & 0xFFFF) + 1) as f32, ((bp[0x31 + 2 * k] & 0xFFFF) + 1) as f32],
            };
        }
        let use_normals = control.iter().any(|(c, a)| c.lit || a.lit) || gens[..n_gens].iter().any(|g| g.kind == 1 || g.kind == 0 && matches!(g.row, 1 | 3 | 4));
        let nf = a >> 10 & 7;
        Plan {
            lo, own_matrices: lo & 0x1FF != 0, posmtx, texmtx,
            pos: (if a & 1 != 0 { 3 } else { 2 }, a >> 1 & 7, scale(a >> 1 & 7, a >> 4 & 0x1F)),
            normal: (nf, a >> 9 & 1 != 0, a >> 31, normal_scale(nf)),
            colors: [(lo >> 13 & 3, a >> 14 & 7), (lo >> 15 & 3, a >> 18 & 7)],
            texcoords, n_tex,
            pos_matrix: matrix(xf, posmtx as usize * 4), normal_matrix: normal_matrix(xf, posmtx),
            projection: std::array::from_fn(|i| f(xf, 0x1020 + i)), perspective: xf[0x1026] == 0,
            use_normals, material: [rgba(xf[0x100C]), rgba(xf[0x100D])], ambient: [rgba(xf[0x100A]), rgba(xf[0x100B])],
            control, lights, gens, n_gens,
        }
    }

    pub fn decode(&self, l: &Loader, data: &[u8]) -> InVertex {
        let lo = self.lo;
        let mut v = InVertex { posmtx: self.posmtx, texmtx: self.texmtx, color: [[255; 4]; 2], ..Default::default() };
        let mut at = 0;
        let byte = |at: &mut usize| { let v = data.get(*at).copied().unwrap_or(0) as u32; *at += 1; v };
        if self.own_matrices {
            if lo & 1 != 0 { v.posmtx = byte(&mut at) & 0x3F; }
            for k in 0..8 { if lo >> (1 + k) & 1 != 0 { v.texmtx[k] = byte(&mut at) & 0x3F; } }
        }
        let mut tmp = [0u8; 36];
        let (n, fmt, scale) = self.pos;
        components(l.attr(data, &mut at, lo >> 9 & 3, 0, n * comp_size(fmt), &mut tmp), fmt, scale, &mut v.pos[..n]);
        let nmode = lo >> 11 & 3;
        if nmode != 0 {
            let (nf, nbt, each, ns) = self.normal;
            let csize = comp_size(nf);
            if nbt && each != 0 && nmode >= 2 {
                // three indices, each to one of the three vectors
                for n in 0..3 {
                    let idx = if nmode == 2 { byte(&mut at) as usize } else { let x = byte(&mut at) << 8; (x | byte(&mut at)) as usize };
                    components(l.array_bytes(1, idx, n * 3 * csize, 3 * csize, &mut tmp), nf, ns, &mut v.normal[n]);
                }
            } else {
                let count = if nbt { 3 } else { 1 };
                components(l.attr(data, &mut at, nmode, 1, count * 3 * csize, &mut tmp), nf, ns, &mut v.normal.as_flattened_mut()[..3 * count]);
            }
        }
        // (when only colour 1 is there, it's channel 0's)
        let mut cols = 0;
        for (k, &(mode, fmt)) in self.colors.iter().enumerate() {
            if mode == 0 { continue; }
            v.color[cols] = decode_color(l.attr(data, &mut at, mode, 2 + k, match fmt { 0 | 3 => 2, 1 | 4 => 3, _ => 4 }, &mut tmp), fmt).0;
            cols += 1;
        }
        for t in &self.texcoords[..self.n_tex] {
            components(l.attr(data, &mut at, t.mode, 4 + t.to, t.size, &mut tmp), t.fmt, t.scale, &mut v.tex[t.to][..t.n]);
        }
        v
    }

    /// A light's strength at a vertex (its colour times this is added)
    #[inline]
    fn light(&self, l: &Light, pos: [f32; 3], normal: [f32; 3], c: &Control) -> f32 {
        let mut ldir = sub(l.pos, pos);
        let attn = match c.attn {
            0 | 2 => {
                ldir = normalized(ldir);
                if ldir == [0.0, 0.0, 0.0] { ldir = normal; }
                1.0
            }
            1 => {
                ldir = normalized(ldir);
                let a = if dot(ldir, normal) >= 0.0 { dot(l.dir, normal).max(0.0) } else { 0.0 };
                let att = [1.0, a, a * a];
                let dist = if c.diffuse != 0 { normalized(l.distatt) } else { l.distatt };
                safe_div(dot(att, l.cosatt).max(0.0), dot(att, dist))
            }
            _ => {
                let d2 = dot(ldir, ldir);
                let d = d2.sqrt();
                ldir = [ldir[0] / d, ldir[1] / d, ldir[2] / d];
                let a = dot(ldir, l.dir).max(0.0);
                let ca = l.cosatt[0] + l.cosatt[1] * a + l.cosatt[2] * a * a;
                let da = l.distatt[0] + l.distatt[1] * d + l.distatt[2] * d2;
                safe_div(ca.max(0.0), da)
            }
        };
        let dif = dot(ldir, normal);
        match c.diffuse { 0 => attn, 1 => attn * dif, _ => attn * dif.max(0.0) }
    }

    pub fn transform(&self, xf: &[u32], v: &InVertex) -> OutVertex {
        let mut o = OutVertex::default();
        let own;
        let (pm, nm) = if self.own_matrices && v.posmtx != self.posmtx {
            own = (matrix(xf, v.posmtx as usize * 4), normal_matrix(xf, v.posmtx));
            (&own.0, &own.1)
        } else { (&self.pos_matrix, &self.normal_matrix) };
        o.mv = mul34(pm, v.pos);
        let p = &self.projection;
        o.proj = if self.perspective {
            [p[0] * o.mv[0] + p[1] * o.mv[2], p[2] * o.mv[1] + p[3] * o.mv[2], (p[4] * o.mv[2] + p[5]) * (1.0 - 1e-7), -o.mv[2]]
        } else {
            [p[0] * o.mv[0] + p[1], p[2] * o.mv[1] + p[3], p[4] * o.mv[2] + p[5], 1.0]
        };
        if self.use_normals {
            for (to, s) in o.normal.iter_mut().zip(&v.normal) {
                *to = std::array::from_fn(|r| nm[r * 3] * s[0] + nm[r * 3 + 1] * s[1] + nm[r * 3 + 2] * s[2]);
            }
            o.normal[0] = normalized(o.normal[0]);
        }
        for ch in 0..2 {
            let (cc, ac) = &self.control[ch];
            let vc = v.color[ch];
            let mat = if cc.mat_vertex { vc } else { self.material[ch] };
            let mut out = mat;
            // (usually the alpha asks for just the same lights in the same way)
            let same = cc.lit && ac.lit && (cc.mask, cc.diffuse, cc.attn) == (ac.mask, ac.diffuse, ac.attn);
            let mut la = if ac.amb_vertex { vc[3] as f32 } else { self.ambient[ch][3] as f32 };
            if cc.lit {
                let amb = if cc.amb_vertex { vc } else { self.ambient[ch] };
                let mut l = [amb[0] as f32, amb[1] as f32, amb[2] as f32];
                let mut m = cc.mask;
                while m != 0 {
                    let lt = &self.lights[m.trailing_zeros() as usize];
                    m &= m - 1;
                    let k = self.light(lt, o.mv, o.normal[0], cc);
                    for i in 0..3 { l[i] += lt.color[i] * k; }
                    if same { la += lt.color[3] * k; }
                }
                for i in 0..3 {
                    let x = (l[i] as i32).clamp(0, 255);
                    out[i] = ((mat[i] as i32 * (x + (x >> 7))) >> 8) as u8;
                }
            }
            let mat_a = if ac.mat_vertex { vc[3] } else { self.material[ch][3] };
            out[3] = mat_a;
            if ac.lit {
                let mut m = if same { 0 } else { ac.mask };
                while m != 0 {
                    let lt = &self.lights[m.trailing_zeros() as usize];
                    m &= m - 1;
                    la += lt.color[3] * self.light(lt, o.mv, o.normal[0], ac);
                }
                let x = (la as i32).clamp(0, 255);
                out[3] = ((mat_a as i32 * (x + (x >> 7))) >> 8) as u8;
            }
            o.color[ch] = out;
        }
        for (k, g) in self.gens[..self.n_gens].iter().enumerate() {
            match g.kind {
                0 => {
                    let mut src = match g.row {
                        0 => v.pos,
                        1 => v.normal[0],
                        3 => v.normal[1],
                        4 => v.normal[2],
                        5..=12 => { let t = v.tex[(g.row - 5) as usize]; [t[0], t[1], 1.0] }
                        _ => [0.0, 0.0, 1.0],
                    };
                    for x in src.iter_mut() { if x.is_nan() { *x = 1.0; } }
                    if g.ab11 { src[2] = 1.0; }
                    let own;
                    let m = if self.own_matrices && v.texmtx[k] != self.texmtx[k] { own = matrix(xf, v.texmtx[k] as usize * 4); &own } else { &g.matrix };
                    let mut d = if !g.stq {
                        [m[0] * src[0] + m[1] * src[1] + m[2] * src[2] + m[3], m[4] * src[0] + m[5] * src[1] + m[6] * src[2] + m[7], 1.0]
                    } else {
                        mul34(m, src)
                    };
                    if let Some((pm, normalize)) = &g.post { d = mul34(pm, if *normalize { normalized(d) } else { d }); }
                    if d[2] == 0.0 {
                        d[0] = (d[0] / 2.0).clamp(-1.0, 1.0);
                        d[1] = (d[1] / 2.0).clamp(-1.0, 1.0);
                    }
                    o.tex[k] = d;
                }
                1 => {
                    // emboss: shift by the light direction along the binormals
                    let ldir = normalized(sub(self.lights[g.emboss.0].pos, o.mv));
                    let base = o.tex[g.emboss.1];
                    o.tex[k] = [base[0] + dot(ldir, o.normal[1]), base[1] + dot(ldir, o.normal[2]), base[2]];
                }
                2 | 3 => {
                    let c = o.color[(g.kind - 2) as usize];
                    o.tex[k] = [c[0] as f32 / 255.0, c[1] as f32 / 255.0, 1.0];
                }
                _ => {}
            }
        }
        for (t, g) in o.tex.iter_mut().zip(&self.gens[..self.n_gens]) {
            t[0] *= g.scale[0];
            t[1] *= g.scale[1];
        }
        o
    }
}

// ---- vertices seen before ----

/// Bytes of the largest vertex the cache takes
const CACHED: usize = 32;
const CACHE_SETS: usize = 1024;

/// The vertices of the display list being drawn, by their bytes: models are strips of
/// indexed vertices, and neighbouring strips share theirs. An entry holds while nothing a
/// vertex depends on changes (`forget`: CP and XF registers, the texture scales, and RAM,
/// which can't while one list runs).
pub struct Cache {
    keys: Vec<(u32, u32, [u8; CACHED])>,
    verts: Vec<OutVertex>,
    /// entries of another generation are empty
    gen_: u32,
    pub hits: u64,
    /// the plan of this generation, for each vertex format
    plans: [Option<Box<Plan>>; 8],
}

impl Default for Cache {
    fn default() -> Self { Cache { keys: vec![(0, 0, [0; CACHED]); CACHE_SETS], verts: vec![OutVertex::default(); CACHE_SETS], gen_: 1, hits: 0, plans: Default::default() } }
}

impl Cache {
    #[inline]
    pub fn forget(&mut self) {
        self.plans = Default::default();
        self.gen_ = self.gen_.wrapping_add(1);
        if self.gen_ == 0 { self.keys.fill((0, 0, [0; CACHED])); self.gen_ = 1; }
    }

    /// The plan for format `vat` (taken out: `put_plan` gives it back)
    pub fn plan(&mut self, vat: usize, make: impl FnOnce() -> Plan) -> Box<Plan> { self.plans[vat].take().unwrap_or_else(|| Box::new(make())) }
    pub fn put_plan(&mut self, vat: usize, p: Box<Plan>) { self.plans[vat] = Some(p); }

    pub fn takes(size: usize) -> bool { size <= CACHED }

    /// The vertex `d` of format `vat`, made by `f` if it isn't here
    #[inline]
    pub fn get(&mut self, d: &[u8], vat: usize, f: impl FnOnce() -> OutVertex) -> OutVertex {
        let mut key = [0u8; CACHED];
        key[..d.len()].copy_from_slice(d);
        let kind = (vat as u32) << 8 | d.len() as u32;
        let h = key.chunks_exact(8).fold(kind as u64, |h, c| (h ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29));
        let at = (h >> 20) as usize % CACHE_SETS;
        if self.keys[at] == (self.gen_, kind, key) { self.hits += 1; return self.verts[at]; }
        let v = f();
        self.keys[at] = (self.gen_, kind, key);
        self.verts[at] = v;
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
    // (the common case in one bounds check)
    if let Some(s) = xf.get(base..base + 12).filter(|_| base + 12 <= 0x1000) { return std::array::from_fn(|i| f32::from_bits(s[i])); }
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

/// (the reference for `Plan::transform`)
#[cfg(test)]
pub fn transform(xf: &[u32], bp: &[u32; 0x100], v: &InVertex) -> OutVertex {
    let mut o = OutVertex::default();
    // position
    let m = matrix(xf, v.posmtx as usize * 4);
    o.mv = mul34(&m, v.pos);
    let p: [f32; 6] = std::array::from_fn(|i| f(xf, 0x1020 + i));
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
#[cfg(test)]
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

#[cfg(test)]
#[test]
fn an_indexed_attribute_at_the_end_of_memory_reads_zeros_past_it() {
    let mut cp = [0u32; 0x100];
    cp[0x50] = 2 << 9; // position: index8
    cp[0x70] = 1 | 4 << 1; // three floats
    cp[0xB0] = 12;
    let xf = vec![0u32; 0x1058];
    let mut ram = vec![0u8; 32];
    for k in 0..8 { ram[k * 4..k * 4 + 4].copy_from_slice(&(k as f32 + 1.0).to_be_bytes()); }
    let l = Loader { cp: &cp, xf: &xf, ram: &ram, vat: 0, busy: &[], hit: Default::default() };
    assert_eq!(l.decode(&[1]).pos, [4.0, 5.0, 6.0]);
    assert_eq!(l.decode(&[2]).pos, [7.0, 8.0, 0.0]);
    assert_eq!(l.decode(&[9]).pos, [0.0; 3]);
}

/// The prepared way makes the same vertices as the plain one, whatever the registers say
#[cfg(test)]
#[test]
fn planned_vertices_are_the_same() {
    let mut x = 0x1234_5678_9ABC_DEF1u64;
    let mut n = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; (x >> 16) as u32 };
    let mut ram = vec![0u8; 0x1_0000];
    let mut lit = 0;
    for round in 0..4000 {
        // floats of a sane size, and now and then odd ones
        let mut fl = |n: &mut dyn FnMut() -> u32| match n() % 24 { 0 => 0.0f32.to_bits(), 1 => n(), 2 => f32::NAN.to_bits(), _ => ((n() as i32 >> 12) as f32 / 4096.0).to_bits() };
        for k in 0..ram.len() / 4 { if round % 50 == 0 { let v = if k & 1 == 0 { n() } else { fl(&mut n) }; ram[4 * k..4 * k + 4].copy_from_slice(&v.to_be_bytes()); } }
        let mut cp = [0u32; 0x100];
        let mut xf = vec![0u32; XF_SIZE];
        let mut bp = [0u32; 0x100];
        for w in xf[..0x1000].iter_mut() { *w = fl(&mut n); }
        for w in xf[0x1000..].iter_mut() { *w = n(); }
        for k in 0x1020..0x1026 { xf[k] = fl(&mut n); }
        for l in 0..8 { xf[0x603 + 16 * l] = n(); }
        xf[0x1026] = n() & 1;
        xf[0x103F] = n() % 9;
        if n() & 1 == 0 { xf[0x1010] = xf[0x100E]; xf[0x1011] = xf[0x100F]; }
        for k in 0..8 { xf[0x1040 + k] = (n() & 0xFFFF_FF8F) | if n() % 4 == 0 { n() % 5 } else { 0 } << 4; }
        for w in bp.iter_mut() { *w = n() & 0xFF_FFFF; }
        cp[0x50] = n() & 0x1_FFFF & if n() & 1 == 0 { !0x1FF } else { !0 };
        cp[0x60] = n() & 0xFFFF;
        let vat = (n() & 7) as usize;
        (cp[0x70 + vat], cp[0x80 + vat], cp[0x90 + vat]) = (n(), n(), n());
        for a in 0..16 { cp[0xA0 + a] = if n() % 20 == 0 { ram.len() as u32 - 8 } else { n() % 0x4000 }; cp[0xB0 + a] = n() & 0x3F; }
        let data: Vec<u8> = (0..160).map(|_| n() as u8).collect();
        let l = Loader { cp: &cp, xf: &xf, ram: &ram, vat, busy: &[], hit: Default::default() };
        let plan = Plan::new(&cp, &xf, &bp, vat);
        let (a, b) = (l.decode(&data), plan.decode(&l, &data));
        // (bit for bit, any NaN for a NaN)
        let bits = |s: String| s;
        assert_eq!(bits(format!("{a:?}")), bits(format!("{b:?}")), "round {round}");
        let (mut p, q) = (transform(&xf, &bp, &a), plan.transform(&xf, &b));
        if !plan.use_normals { p.normal = Default::default(); } else { lit += 1; }
        assert_eq!(format!("{p:?}"), format!("{q:?}"), "round {round}");
    }
    assert!(lit > 1000);
}
