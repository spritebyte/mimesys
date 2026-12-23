//! Drawing: points, lines, triangles and sprites through the GS pixel pipeline —
//! scissor, texture (point sampled, CLAMP wrap modes, CLUTs, TEXA), the texture function
//! (TFX), fog, alpha test, destination alpha test, Z test, alpha blending (PABE, COLCLAMP),
//! FBA, FBMSK / ZMSK. Pixels are sampled at integer positions with a top-left fill rule.
//! Bilinear filtering, mipmaps and dithering come later (stage 5).

use super::mem::{self, *};
use super::{bits, GsDraw, Vertex, ALPHA_1, CLAMP_1, COLCLAMP, FBA_1, FOGCOL, FRAME_1, PABE, RGBAQ, SCISSOR_1, TEST_1, TEX0_1, TEX1_1, TEXA, ZBUF_1};

/// A primitive's settings, decoded once (everything the pixel pipeline needs per pixel)
#[derive(Clone, Copy)]
pub struct Ctx {
    fbp: u32, fbw: u32, fpsm: u32, f16: bool,
    /// FBMSK as stored for the frame format, and with the alpha bits kept too (AFAIL 3)
    fmask: u32, fmask_keep_a: u32,
    zbp: u32, zpsm: u32, zmsk: bool, zmax: u32,
    sc: [i32; 4],
    // TEST
    ate: bool, atst: u32, aref: i32, afail: u32,
    date: bool, datm: u32,
    zte: bool, ztst: u32,
    // ALPHA
    abe: bool, pabe: bool, clamp_col: bool, fba: bool,
    asel: [u32; 3], csel: u32, fix: i32,
    tme: bool, fge: bool, fst: bool, iip: bool,
    // the texture
    tbp: u32, tbw: u32, tpsm: u32, tcc: bool, tfx: u32,
    cpsm: u32, clut_base: u32,
    /// which of the batch's CLUT versions it reads (`Batch::cl`; 0 = as the batch starts)
    cv: u32,
    /// the wrap modes as (lo, hi, and, or): `wrap_k`
    wu: Wrap, wv: Wrap,
    ta0: i32, ta1: i32, aem: bool,
    tw: u32, th: u32,
    /// bilinear texture filtering (TEX1 MMAG / MMIN; no mipmaps: the MIPMAP_LINEAR
    /// minifying modes filter level 0)
    linear: bool,
    fogcol: [i32; 3],
    /// frame, Z and texture addressing split into row and column parts (`Swz`)
    fsw: Swz, zsw: Swz, tsw: Swz,
}

/// A pixel's colour (RGB) and alpha from a stored value (display and blending)
#[inline(always)]
pub fn to_rgba(p: u32, psm: u32) -> ([u8; 3], u8) {
    match psm {
        PSMCT32 | PSMZ32 => ([p as u8, (p >> 8) as u8, (p >> 16) as u8], (p >> 24) as u8),
        PSMCT24 | PSMZ24 => ([p as u8, (p >> 8) as u8, (p >> 16) as u8], 0x80),
        PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => {
            let e = |v: u32| ((v << 3) | (v >> 2)) as u8;
            ([e(p & 31), e(p >> 5 & 31), e(p >> 10 & 31)], if p & 0x8000 != 0 { 0x80 } else { 0 })
        }
        _ => ([p as u8, (p >> 8) as u8, (p >> 16) as u8], (p >> 24) as u8),
    }
}

fn is16(psm: u32) -> bool { matches!(psm, PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S) }

fn pack16(c: u32) -> u32 { (c >> 3 & 31) | (c >> 11 & 31) << 5 | (c >> 19 & 31) << 10 | (c >> 31) << 15 }

impl GsDraw {
    /// Bilinear filtering for context `k`, and whether that depends on RGBAQ's Q
    fn tex_linear(&self, k: usize) -> (bool, bool) {
        let r = &self.regs;
        let tex1 = r[TEX1_1 + k];
        let mag = tex1 >> 5 & 1 != 0;
        let min = matches!(bits(tex1, 6, 3), 1 | 4 | 5);
        if mag == min { return (mag, false); }
        // LOD = K (LCM 1) or log2(1/Q) << L + K, from the Q in RGBAQ (the
        // primitive's last vertex); LOD <= 0 magnifies
        let kk = ((tex1 >> 32) as u32 & 0xFFF) as i32;
        let kk = ((kk << 20) >> 20) as f32 / 16.0;
        let lod = if tex1 & 1 != 0 { kk } else {
            let q = f32::from_bits((r[RGBAQ] >> 32) as u32).abs();
            let q = if q > 0.0 && q.is_finite() { q } else { 1.0 };
            (1.0 / q).log2() * (1u32 << bits(tex1, 19, 2)) as f32 + kk
        };
        (if lod <= 0.0 { mag } else { min }, tex1 & 1 == 0)
    }

    /// The drawing settings, from the cache while no register they read has changed
    /// (shared, not copied: a Ctx is several hundred bytes and Jak and Daxter's title
    /// queues ~130 K primitives a frame)
    fn ctx_now(&mut self) -> std::sync::Arc<Ctx> {
        let (c, q_dep) = match &self.ctx_cache {
            Some((c, q)) if cache_on() => (c.clone(), *q),
            _ => {
                let c = std::sync::Arc::new(self.ctx());
                let k = bits(self.prim_attr(), 9, 1) as usize;
                let q = self.tex_linear(k).1;
                self.ctx_cache = Some((c.clone(), q));
                self.ctx_gen += 1;
                (c, q)
            }
        };
        if !q_dep { return c; }
        let k = bits(self.prim_attr(), 9, 1) as usize;
        self.ctx_gen += 1;
        std::sync::Arc::new(Ctx { linear: self.tex_linear(k).0, ..*c })
    }

    fn ctx(&self) -> Ctx {
        let attr = self.prim_attr();
        let k = bits(attr, 9, 1) as usize;
        let r = &self.regs;
        let frame = r[FRAME_1 + k];
        let zbuf = r[ZBUF_1 + k];
        let sc = r[SCISSOR_1 + k];
        let tex0 = r[TEX0_1 + k];
        let fog = r[FOGCOL];
        let t = r[TEST_1 + k];
        let al = r[ALPHA_1 + k];
        let cl = r[CLAMP_1 + k];
        let texa = r[TEXA];
        let fpsm = bits(frame, 24, 6);
        let fbmsk = (frame >> 32) as u32;
        let f16 = is16(fpsm);
        let zpsm = bits(zbuf, 24, 4) | 0x30;
        let cpsm = bits(tex0, 51, 4);
        let csa = bits(tex0, 56, 5);
        Ctx {
            fbp: bits(frame, 0, 9) * 32, fbw: bits(frame, 16, 6), fpsm, f16,
            fmask: if f16 { pack16(fbmsk) } else { fbmsk },
            fmask_keep_a: if f16 { pack16(fbmsk | 0xFF00_0000) } else { fbmsk | 0xFF00_0000 },
            zbp: bits(zbuf, 0, 9) * 32, zpsm, zmsk: zbuf >> 32 & 1 != 0,
            zmax: match zpsm { PSMZ32 => u32::MAX, PSMZ24 => 0xFF_FFFF, _ => 0xFFFF },
            sc: [bits(sc, 0, 11) as i32, bits(sc, 16, 11) as i32, bits(sc, 32, 11) as i32, bits(sc, 48, 11) as i32],
            ate: t & 1 != 0, atst: bits(t, 1, 3), aref: bits(t, 4, 8) as i32, afail: bits(t, 12, 2),
            date: t >> 14 & 1 != 0, datm: (t >> 15 & 1) as u32,
            zte: t >> 16 & 1 != 0, ztst: bits(t, 17, 2),
            abe: attr >> 6 & 1 != 0 || attr >> 7 & 1 != 0,
            pabe: r[PABE] & 1 != 0,
            clamp_col: r[COLCLAMP] & 1 != 0,
            fba: r[FBA_1 + k] & 1 != 0,
            asel: [bits(al, 0, 2), bits(al, 2, 2), bits(al, 6, 2)], csel: bits(al, 4, 2), fix: bits(al, 32, 8) as i32,
            tme: attr >> 4 & 1 != 0,
            fge: attr >> 5 & 1 != 0,
            fst: attr >> 8 & 1 != 0,
            iip: attr >> 3 & 1 != 0,
            tbp: bits(tex0, 0, 14), tbw: bits(tex0, 14, 6), tpsm: bits(tex0, 20, 6),
            tcc: tex0 >> 34 & 1 != 0, tfx: bits(tex0, 35, 2),
            // CPSM 1 (CT24) is a 32-bit CLUT too (PCSX2; KH1's logo screens use it)
            cpsm: if cpsm == 1 { 0 } else { cpsm }, clut_base: if cpsm <= 1 { (csa & 15) * 16 } else { csa * 16 },
            cv: 0,
            wu: Wrap::new(bits(cl, 0, 2), 1 << bits(tex0, 26, 4).min(10), bits(cl, 4, 10), bits(cl, 14, 10)),
            wv: Wrap::new(bits(cl, 2, 2), 1 << bits(tex0, 30, 4).min(10), bits(cl, 24, 10), bits(cl, 34, 10)),
            ta0: bits(texa, 0, 8) as i32, ta1: bits(texa, 32, 8) as i32, aem: texa >> 15 & 1 != 0,
            tw: 1 << bits(tex0, 26, 4).min(10),
            th: 1 << bits(tex0, 30, 4).min(10),
            linear: self.tex_linear(k).0,
            fogcol: [bits(fog, 0, 8) as i32, bits(fog, 8, 8) as i32, bits(fog, 16, 8) as i32],
            fsw: Swz::new(fpsm, bits(frame, 0, 9) * 32, bits(frame, 16, 6)),
            zsw: Swz::new(zpsm, bits(zbuf, 0, 9) * 32, bits(frame, 16, 6)),
            tsw: Swz::new(bits(tex0, 20, 6), bits(tex0, 0, 14), bits(tex0, 14, 6)),
        }
    }

    // ------------------------------------------------------------------ batching

    pub fn draw_point(&mut self, v: &Vertex) { self.push(Kind::Point(*v)); }
    pub fn draw_line(&mut self, a: &Vertex, b: &Vertex) { self.push(Kind::Line(*a, *b)); }
    pub fn draw_sprite(&mut self, a: &Vertex, b: &Vertex) { self.push(Kind::Sprite(*a, *b)); }
    pub fn draw_triangle(&mut self, a: &Vertex, b: &Vertex, c: &Vertex) { self.push(Kind::Tri(*a, *b, *c)); }

    /// Queue a primitive with its settings. A texture reading pages the batch has drawn
    /// to flushes the batch first; one reading its own frame / Z pages is drawn alone.
    fn push(&mut self, k: Kind) {
        let c = self.ctx_now();
        let (vs, nv) = match &k {
            Kind::Point(a) => ([*a, *a, *a], 1),
            Kind::Line(a, b) | Kind::Sprite(a, b) => ([*a, *b, *b], 2),
            Kind::Tri(a, b, d) => ([*a, *b, *d], 3),
        };
        let (mut x0, mut x1, mut y0, mut y1) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
        for v in &vs[..nv] { x0 = x0.min(v.x); x1 = x1.max(v.x); y0 = y0.min(v.y); y1 = y1.max(v.y); }
        // the pixels it can touch, by the rasterizer's own rules (`exact_bounds`): sprites
        // cover ceil(min) .. ceil(max) - 1, triangles ceil(min) .. floor(max); points and
        // lines floor(min) .. ceil(max). (Splinter Cell's 8-pixel bloom columns over rows
        // 0 .. 448: row 448 is its Z buffer's first page, so every column was drawn alone)
        let (x0, x1, y0, y1) = match (&k, exact_bounds()) {
            (Kind::Sprite(..), true) => ((x0 + 15) >> 4, ((x1 + 15) >> 4) - 1, (y0 + 15) >> 4, ((y1 + 15) >> 4) - 1),
            (Kind::Tri(..), true) => ((x0 + 15) >> 4, x1 >> 4, (y0 + 15) >> 4, y1 >> 4),
            _ => (x0 >> 4, (x1 + 15) >> 4, y0 >> 4, (y1 + 15) >> 4),
        };
        let y0 = y0.max(c.sc[2]).max(0);
        let y1 = y1.min(c.sc[3]);
        let x0 = x0.max(c.sc[0]).max(0);
        let x1 = x1.min(c.sc[1]);
        if y0 > y1 || x0 > x1 { return; }
        // the buffers it draws to; a different buffer sharing pages with one the batch
        // already draws to (or this frame sharing pages with this Z buffer) could put one
        // byte in two threads' rows, so that flushes / draws alone
        let fr = Target { bp: c.fbp, bw: c.fbw, psm: c.fpsm, pages: pages_of(c.fbp, c.fbw, c.fpsm, y0, y1) };
        // (a Z buffer it neither tests (ALWAYS) nor writes (ZMSK) isn't touched: The Simpsons
        // Hit & Run's loading screen copies to a CT16 frame at 0 with ZBUF 0 masked, so 660
        // full-height columns a frame were drawn alone)
        let zr = (c.zte && !(c.zmsk && c.ztst == 1 && z_unused_on())).then(|| Target { bp: c.zbp, bw: c.fbw, psm: c.zpsm, pages: pages_of(c.zbp, c.fbw, c.zpsm, y0, y1) });
        let zalone = zr.as_ref().is_some_and(|z| z.pages.overlaps(&fr.pages));
        let mut alone = zalone;
        // (frame and Z at one base on one page grid: a pixel's frame and Z words are in its
        // own page, so pages can go to different threads as long as each page is one
        // thread's, in order; GoW II writes CT24 colour + Z24 into one 64x416 buffer in
        // 32-pixel columns, 32 a frame drawn on one thread)
        let page_local = zalone && c.zbp == c.fbp && pw(c.zpsm) == pw(c.fpsm) && ph(c.zpsm) == ph(c.fpsm) && page_bands_on();
        // (pixels in order, one at a time: its frame, Z or texture share pages)
        let mut seq = zalone;
        let clash = |t: &Target, b: &Batch| b.targets.iter().any(|e| (e.bp, e.bw, e.psm) != (t.bp, t.bw, t.psm) && e.pages.overlaps(&t.pages));
        let single = self.batch.single;
        if !single && (clash(&fr, &self.batch) || zr.as_ref().is_some_and(|z| clash(z, &self.batch))) { self.flush_for(WHY_LAYOUT); }
        // writing pages a row-local sprite read through another layout (rows would differ)
        if let Some((bp, bw, psm, p)) = self.batch.rl {
            if !single && [Some(&fr), zr.as_ref()].into_iter().flatten().any(|t| (t.bp, t.bw, t.psm) != (bp, bw, psm) && t.pages.overlaps(&p)) { self.flush_for(WHY_ROWLOCAL); }
        }
        // a sprite reading its own frame buffer, each pixel row only that row (DQ8's in-place
        // blur columns): not alone, and with others like it in a batch (`Batch::rl`)
        let rowlocal = match &k {
            Kind::Sprite(a, b) if c.tme && !zalone && (c.tbp, c.tbw, c.tpsm) == (c.fbp, c.fbw, c.fpsm) && row_local_on() => sprite_rows_local(&c, a, b, y0, y1) && sprite_cols_inside(&c, a, b, x0, x1),
            _ => false,
        };
        if !single && rowlocal && self.batch.rl.is_some_and(|(bp, bw, psm, _)| (bp, bw, psm) != (c.fbp, c.fbw, c.fpsm)) { self.flush_for(WHY_ROWLOCAL); }
        let own = fr.pages | zr.as_ref().map_or(Pages::default(), |z| z.pages);
        // drawing over pages an earlier primitive of the batch reads as a texture: another
        // thread's band could overwrite texels before that primitive's band has read them
        // (Ico copies its draw buffer to the display buffer, then clears the draw buffer:
        // stray lines in the shown picture), so the batch goes first
        if !single && own.overlaps(&self.batch.read) { self.flush_for(WHY_OVER_READ); }
        let area = ((x1 - x0 + 1) as u64) * ((y1 - y0 + 1) as u64);
        // a one-thread run ends before a primitive worth more threads (or when it's grown
        // big); this one then starts a batch of its own as usual (the flushes skipped above
        // were against the run)
        if single && !zalone && (area >= 2 * split_area() || self.batch.area >= 64 * split_area()) { self.flush_why(WHY_ALONE); self.flush_with(1); }
        let mut snap = None;
        let mut talone_any = false;
        if c.tme {
            // the texture rows it can read: a sprite's own (DQ8 copies a 512x448 picture from a
            // 512x512 texture in 16-pixel columns; rows 448+ are the frame's first pages, so
            // with the texture's whole height every column was drawn alone); else all
            let (r0, r1) = match &k {
                Kind::Sprite(a, b) if exact_bounds() && tex_rows_on() => sprite_tex_rows(&c, a, b, y0, y1).unwrap_or_else(|| tex_rows_all(&c)),
                _ => tex_rows_all(&c),
            };
            let tex = pages_of(c.tbp, c.tbw, c.tpsm, r0, r1);
            if rowlocal {
                // (its own buffer's earlier writes are by the same rows' threads: only other
                // layouts' writes there flush)
                let other = self.batch.targets.iter().filter(|e| (e.bp, e.bw, e.psm) != (c.fbp, c.fbw, c.fpsm)).fold(Pages::default(), |p, e| p | e.pages);
                if !self.batch.single && tex.overlaps(&other) { self.flush_for(WHY_READ_WRITTEN); }
            } else if !self.batch.single && tex.overlaps(&self.batch.written) { self.flush_for(WHY_READ_WRITTEN); }
            let talone = tex.overlaps(&own);
            if rowlocal {
                seq |= talone;
                let p = self.batch.rl.map_or(Pages::default(), |r| r.3) | tex;
                self.batch.rl = Some((c.fbp, c.fbw, c.fpsm, p));
            } else if talone && !zalone && area >= snap_area() && snap_on() {
                // reading pages it draws to, but big: drawn by all threads in a batch of its
                // own, every texel read from a copy of the texture taken at its turn (a
                // sprite's copy only the pages its texel rows and columns are on: GoW's
                // 8-32 pixel columns took the buffer's whole width each)
                self.flush_for(WHY_SNAPSHOT);
                // (undefined formats (Iron Man's 3F) don't follow a page layout, so even whole
                // rows miss pages: all of VRAM)
                let laid_out = matches!(c.tpsm, PSMCT32 | PSMCT24 | PSMCT16 | PSMCT16S | PSMT8 | PSMT4 | PSMT8H | PSMT4HL | PSMT4HH | PSMZ32 | PSMZ24 | PSMZ16 | PSMZ16S);
                snap = Some(match &k {
                    Kind::Sprite(a, b) if laid_out && snap_narrow_on() && exact_bounds() && tex_rows_on() => {
                        match (sprite_tex_rows_m(&c, a, b, y0, y1, 1), sprite_tex_cols(&c, a, b, x0, x1, 1)) {
                            (Some((r0, r1)), Some((u0, u1))) => pages_rect(c.tbp, c.tbw, pw(c.tpsm), ph(c.tpsm), u0, u1, r0, r1),
                            _ => tex,
                        }
                    }
                    // (GoW's post passes also draw 32-pixel columns as triangle pairs)
                    Kind::Tri(a, b, d) if laid_out && snap_narrow_on() => match tri_tex_range(&c, [a, b, d]) {
                        Some(((u0, u1), (r0, r1))) => pages_rect(c.tbp, c.tbw, pw(c.tpsm), ph(c.tpsm), u0, u1, r0, r1),
                        None => tex,
                    },
                    _ if !laid_out && snap_narrow_on() => Pages([!0; 8]),
                    _ => tex,
                });
            } else {
                alone |= talone;
                seq |= talone;
                talone_any = talone;
            }
            // (debug, PS2_GS_ALONE_LOG=1: why a primitive is drawn alone)
            if (talone || zalone) && alone_log() {
                if let Kind::Sprite(a, b) = &k {
                    crate::dlog!("GS alone sprite: xy {},{} - {},{} uv {},{} - {},{} st {},{} - {},{} q {} fst {} linear {} wrap {:?} {:?} tex rows {:?}",
                        a.x as f32 / 16.0, a.y as f32 / 16.0, b.x as f32 / 16.0, b.y as f32 / 16.0, a.u as f32 / 16.0, a.v as f32 / 16.0, b.u as f32 / 16.0, b.v as f32 / 16.0,
                        a.s, a.t, b.s, b.t, b.q, c.fst as u8, c.linear as u8, (c.wu.lo, c.wu.hi, c.wu.and, c.wu.or), (c.wv.lo, c.wv.hi, c.wv.and, c.wv.or), sprite_tex_rows(&c, a, b, y0, y1));
                }
                crate::dlog!("GS alone: Z {} texture {} area {area} rows {y0}..{y1} x {x0}..{x1} fbp {:X} fbw {} fpsm {:X} zbp {:X} zpsm {:X} zte {} tbp {:X} tbw {} tpsm {:X} tw {} th {} kind {}",
                    zalone as u8, talone as u8, c.fbp, c.fbw, c.fpsm, c.zbp, c.zpsm, c.zte as u8, c.tbp, c.tbw, c.tpsm, c.tw, c.th,
                    match k { Kind::Point(..) => 'P', Kind::Line(..) => 'L', Kind::Sprite(..) => 'S', Kind::Tri(..) => 'T' });
            }
            if !rowlocal { self.batch.read = self.batch.read | tex; }
        }
        // a lone primitive starting a run: what the batch holds so far goes first, with its
        // own threads (else the whole batch was drawn on the run's one thread: KFP's
        // 2.2 M-pixel batches ended by an 8x8 sprite over its own texture)
        if alone && snap.is_none() && !(page_local && !talone_any) && alone_run_on() && lone_first_on() && !self.batch.single && !self.batch.cmds.is_empty() {
            self.flush_for(WHY_ALONE);
        }
        self.batch.written = self.batch.written | own;
        for t in [Some(fr), zr].into_iter().flatten() {
            match self.batch.targets.iter_mut().find(|e| (e.bp, e.bw, e.psm) == (t.bp, t.bw, t.psm)) {
                Some(e) => e.pages = e.pages | t.pages,
                None => self.batch.targets.push(t),
            }
        }
        self.batch.area += area;
        // (settings shared by consecutive primitives are stored once)
        let cg = self.ctx_gen;
        let cv = self.batch.cl.len() as u32;
        if self.batch.ctxs.is_empty() || self.batch.last_gen != cg || self.batch.ctxs.last().is_some_and(|x| x.cv != cv) {
            self.batch.ctxs.push(Ctx { cv, ..*c });
            self.batch.last_gen = cg;
        }
        let ci = (self.batch.ctxs.len() - 1) as u32;
        self.batch.cmds.push(Cmd { ci, k, y0, y1, seq });
        if let Some(t) = snap {
            self.batch.snap = Some(t);
            self.flush_for(WHY_SNAPSHOT);
            self.snaps += 1;
        } else if alone && page_local && !talone_any && !self.batch.single {
            // (all threads, whole page rows a band)
            self.flush_why(WHY_ALONE);
            self.batch.page_band = ph(c.fpsm);
            self.flush_with(0);
        } else if alone && alone_run_on() && self.batch.cmds.len() < 4096 {
            // (later primitives join it: KFP's 8x8 sprites over their own texture pages,
            // ~17600 a frame, each was a batch of its own)
            self.batch.single = true;
        } else if alone || self.batch.cmds.len() >= 4096 {
            if alone || self.batch.single { self.flush_why(WHY_ALONE); self.flush_with(1) } else { self.flush_for(WHY_FULL) }
        }
    }

    /// (tests) the last batch handed over: first band row, rows a band, drawn alone
    #[cfg(test)]
    pub(super) fn last_job_shape(&self) -> Option<(i32, i32, bool)> {
        self.pend.jobs.last().map(|(_, j)| (j.lo, j.band, j.alone))
    }

    /// Draw everything queued and wait until it's drawn
    pub fn flush(&mut self) { self.flush_for(WHY_WAIT); self.sync(); }

    /// Counts why a batch ends (`FLUSH_WHY`), if there is one
    pub(super) fn flush_why(&mut self, why: usize) {
        if !self.batch.cmds.is_empty() { FLUSH_WHY[why].fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
    }

    /// `flush_with(0)` for a reason (`WHY_*`)
    pub(super) fn flush_for(&mut self, why: usize) {
        self.flush_why(why);
        self.flush_with(0);
    }

    /// Wait until everything handed to the drawing side (batches, uploads, copies, CLUT
    /// loads) is done; the CLUT comes back from there
    pub fn sync(&mut self) {
        self.submit_upload();
        if self.pend.submitted == self.pend.waited { return; }
        self.syncs += 1;
        let t0 = std::time::Instant::now();
        {
            let mut n = self.pend.done.m.lock().unwrap();
            while *n < self.pend.submitted { n = self.pend.done.cv.wait(n).unwrap(); }
        }
        self.draw_ns += t0.elapsed().as_nanos() as u64;
        self.reap(self.pend.submitted);
    }

    pub(super) fn pend_submitted(&self) -> u64 { self.pend.submitted }

    /// Wait until the first `n` queued items are done (and let go of finished batches)
    pub(super) fn wait_until(&mut self, n: u64) {
        let t0 = std::time::Instant::now();
        let done = {
            let mut d = self.pend.done.m.lock().unwrap();
            if *d < n { self.syncs += 1; }
            while *d < n { d = self.pend.done.cv.wait(d).unwrap(); }
            *d
        };
        self.draw_ns += t0.elapsed().as_nanos() as u64;
        self.reap(done);
    }

    /// Batches done (`done` items finished): count their pixels / time, drop them
    fn reap(&mut self, done: u64) {
        let k = self.pend.jobs.iter().take_while(|(seq, _)| *seq < done).count();
        for (_, job) in self.pend.jobs.drain(..k) {
            self.pixels += job.total.load(std::sync::atomic::Ordering::Relaxed);
            self.draw_busy_ns += job.busy.load(std::sync::atomic::Ordering::Relaxed);
        }
        if done == self.pend.submitted && self.pend.waited != done {
            self.pend.waited = done;
            self.clut.copy_from_slice(&self.pend.clut.lock().unwrap());
        }
    }

    /// Queue work that touches VRAM (or the drawing side's CLUT), after what's queued
    /// (`kind` for the speed report: `TASK_*`)
    pub(super) fn queue_task(&mut self, kind: usize, f: impl FnOnce(&mut [u8], &mut [u32]) + Send + 'static) {
        self.pend_start();
        let (vram, clut) = (VramPtr(self.vram.as_mut_ptr()), self.pend.clut.clone());
        let task: Box<dyn FnOnce() + Send> = Box::new(move || {
            // SAFETY: the GS doesn't touch VRAM itself until it has waited (`sync`)
            let mem = unsafe { std::slice::from_raw_parts_mut(vram.ptr(), mem::VRAM_SIZE) };
            f(mem, &mut clut.lock().unwrap());
        });
        dispatcher().send(Op::Task(task, kind, self.pend.done.clone())).expect("GS dispatcher");
        self.pend.submitted += 1;
    }

    /// Before the first queued item since the last wait: the drawing side's CLUT starts
    /// as ours
    fn pend_start(&mut self) {
        if self.pend.submitted == self.pend.waited {
            self.pend.clut.lock().unwrap().copy_from_slice(&self.clut);
        }
    }

    /// Hand the queued batch to the drawing threads (they take everything in order); this
    /// thread carries on. `threads`: 0 picks (one thread for small batches)
    pub(super) fn flush_with(&mut self, threads: usize) {
        // upload data still collected here goes first, batch or not: a transfer the game
        // ends early (Silent Hill 2 / 3 send 256 of a 64x64 CLUT upload's 1024 quadwords,
        // then TEX0 loads that CLUT) would otherwise land after the CLUT load / readout
        self.submit_upload();
        if self.batch.cmds.is_empty() { return; }
        self.pend_start();
        let t0 = std::time::Instant::now();
        let batch = std::mem::take(&mut self.batch);
        // threads by the batch's size (a thread per `split_area` of bounding boxes)
        let n = if threads != 0 || batch.single { threads.max(1) } else { ((batch.area / split_area()) as usize).clamp(1, draw_threads()) };
        BATCH_THREADS[match n { 1 => 0, 2..=3 => 1, 4..=7 => 2, _ => 3 }].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // 16-row bands handed out as threads finish; each band runs every primitive that
        // reaches it, in order, so every pixel sees the same sequence as one thread would
        let (mut lo, hi) = batch.cmds.iter().fold((i32::MAX, i32::MIN), |(l, h), c| (l.min(c.y0), h.max(c.y1)));
        let band = if batch.page_band > 0 { lo -= lo.rem_euclid(batch.page_band); batch.page_band } else { band_rows() };
        let nb = ((hi - lo) / band + 1) as usize;
        let single = n <= 1;
        let job = std::sync::Arc::new(Job {
            cmds: batch.cmds, ctxs: batch.ctxs, cl: batch.cl, clut: Default::default(), pclut: self.pend.clut.clone(),
            vram: VramPtr(self.vram.as_mut_ptr()), snap: batch.snap, lo, nb, band, single,
            threads: if single { 1 } else { n.min(nb) },
            next: Default::default(), total: Default::default(), busy: Default::default(),
            t_sub: Default::default(), lag: Default::default(),
            area: batch.area, alone: n == 1 && (threads == 1 || batch.single),
        });
        dispatcher().send(Op::Draw(job.clone(), self.pend.done.clone())).expect("GS dispatcher");
        self.pend.jobs.push((self.pend.submitted, job));
        self.pend.submitted += 1;
        self.flushes += 1;
        self.draw_ns += t0.elapsed().as_nanos() as u64;
    }
}

/// Rows a band (PS2_GS_BAND=n overrides; 16 before 0406). Smaller bands even out the
/// threads' shares (the last bands decide a batch's end) for a little more setup per band:
/// Splinter Cell's level simulated with 8 threads, 16 rows: 5.3 threads busy, 8: 6.0
fn band_rows() -> i32 {
    static N: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_GS_BAND").ok().and_then(|v| v.parse::<i32>().ok()).unwrap_or(8).clamp(1, 2048))
}

/// `PS2_GS_PAGE_BANDS=0`: a primitive whose frame and Z are one buffer is drawn alone on
/// one thread (before 0505)
fn page_bands_on() -> bool {
    #[cfg(test)]
    if PAGE_BANDS_OFF.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_PAGE_BANDS").map_or(true, |v| v.trim() != "0"))
}

/// `PS2_GS_ALONE_RUN=0`: every lone primitive is a batch of its own (before 0506)
fn alone_run_on() -> bool {
    #[cfg(test)]
    if ALONE_RUN_OFF.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_ALONE_RUN").map_or(true, |v| v.trim() != "0"))
}

/// `PS2_GS_LONE_FIRST=0`: a run of lone primitives takes the batch it starts in along
/// onto its one thread (before 0507)
fn lone_first_on() -> bool {
    #[cfg(test)]
    if LONE_FIRST_OFF.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_LONE_FIRST").map_or(true, |v| v.trim() != "0"))
}

#[cfg(test)]
pub static LONE_FIRST_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub static ALONE_RUN_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
pub static PAGE_BANDS_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// PS2_GS_CTX_CACHE=0: the drawing settings worked out for every primitive
fn cache_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_GS_CTX_CACHE").map_or(true, |v| v != "0"))
}

/// VRAM page size (512 pages)
const PAGE: usize = mem::VRAM_SIZE / 512;

/// A primitive at least this big (bounding box) that reads pages it draws to is drawn by
/// all threads from a texture snapshot instead of alone on one (`PS2_GS_SNAP_AREA=n`;
/// 16 384 until 0494: GoW's 32x416 and 8x832 post-process columns, DQ8's blur passes were
/// drawn alone, and in order, so GoW's in-place blur smeared its own output)
const SNAP_AREA: u64 = 2_048;
fn snap_area() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_GS_SNAP_AREA").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(SNAP_AREA))
}

/// PS2_GS_SNAP=0: such primitives drawn alone on one thread (texels read in drawing
/// order, as before 0342)
fn snap_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_GS_SNAP").map_or(true, |v| v != "0"))
}

/// The texture snapshot (one: batches run one at a time)
fn snap_buf() -> &'static VramPtr {
    static B: std::sync::OnceLock<VramPtr> = std::sync::OnceLock::new();
    B.get_or_init(|| VramPtr(Box::leak(vec![0u8; mem::VRAM_SIZE].into_boxed_slice()).as_mut_ptr()))
}

/// Bounding-box area a drawing thread gets per batch (PS2_GS_SPLIT=n overrides; 8000 before
/// 0413, where Greg's DQ8 / Splinter Cell runs had 2000 and 500 a little better or the same;
/// before 0340: batches under 40 000 ran on one thread, bigger ones on all)
pub(super) fn split_area() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_GS_SPLIT").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1_000).max(1))
}

/// Work handed to the drawing side and not yet waited for
pub struct Pending {
    /// batches with their queue position
    jobs: Vec<(u64, std::sync::Arc<Job>)>,
    submitted: u64,
    waited: u64,
    done: std::sync::Arc<Done>,
    /// the CLUT as the drawing side has it (CLUT loads are queued too)
    clut: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
}

impl Default for Pending {
    fn default() -> Self {
        Pending { jobs: Vec::new(), submitted: 0, waited: 0, done: Default::default(),
            clut: std::sync::Arc::new(std::sync::Mutex::new(vec![0; 512])) }
    }
}

/// Items done so far (of one GS)
#[derive(Default)]
struct Done { m: std::sync::Mutex<u64>, cv: std::sync::Condvar }

enum Op {
    Draw(std::sync::Arc<Job>, std::sync::Arc<Done>),
    Task(Box<dyn FnOnce() + Send>, usize, std::sync::Arc<Done>),
}

/// One thread that takes the queued work in order: batches run on the pool, the rest here
fn dispatcher() -> &'static std::sync::mpsc::Sender<Op> {
    static D: std::sync::OnceLock<std::sync::mpsc::Sender<Op>> = std::sync::OnceLock::new();
    D.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Op>();
        std::thread::Builder::new().name("gs-dispatch".into()).spawn(move || {
            while let Ok(op) = rx.recv() {
                let done = match op {
                    Op::Draw(job, done) => {
                        let t0 = std::time::Instant::now();
                        {
                            // the batch's CLUT versions, each load reading VRAM as it is now
                            // (earlier work is done; the batch writes no page a load reads
                            // before it: `Gs::load_clut` flushes then)
                            let mut p = job.pclut.lock().unwrap();
                            let mut v: Vec<Box<[u32; 512]>> = Vec::with_capacity(job.cl.len() + 1);
                            v.push(Box::new(p.as_slice().try_into().expect("CLUT size")));
                            // SAFETY: as for tasks: the GS waits before touching VRAM itself
                            let mem = unsafe { std::slice::from_raw_parts(job.vram.ptr() as *const u8, mem::VRAM_SIZE) };
                            for l in &job.cl {
                                let mut n = v.last().unwrap().clone();
                                l.apply(mem, &mut n[..]);
                                v.push(n);
                            }
                            p.copy_from_slice(&v.last().unwrap()[..]);
                            let _ = job.clut.set(v);
                        }
                        if let Some(p) = &job.snap {
                            // (debug, PS2_GS_SNAP_ALL=1: copy all of VRAM, the reference)
                            let all = Pages([!0; 8]);
                            let p = if snap_all() { &all } else { p };
                            // SAFETY: earlier work is done and this batch hasn't started
                            let (from, to) = (job.vram.ptr() as *const u8, snap_buf().ptr());
                            let mut copied = 0;
                            for n in 0..512 {
                                if p.0[n >> 6] >> (n & 63) & 1 != 0 {
                                    unsafe { std::ptr::copy_nonoverlapping(from.add(n * PAGE), to.add(n * PAGE), PAGE) };
                                    copied += 1;
                                }
                            }
                            SNAP_PAGES.fetch_add(copied, std::sync::atomic::Ordering::Relaxed);
                        }
                        let t1 = std::time::Instant::now();
                        let _ = job.t_sub.set(t1);
                        pool().submit(job.threads, &job);
                        pool().wait();
                        use std::sync::atomic::Ordering::Relaxed;
                        DSTAT.snap_ns.fetch_add((t1 - t0).as_nanos() as u64, Relaxed);
                        DSTAT.batch_ns.fetch_add(t1.elapsed().as_nanos() as u64, Relaxed);
                        DSTAT.batch_slots.fetch_add(t1.elapsed().as_nanos() as u64 * job.threads as u64, Relaxed);
                        DSTAT.batch_busy.fetch_add(job.busy.load(Relaxed), Relaxed);
                        DSTAT.lag_ns.fetch_add(job.lag.load(Relaxed), Relaxed);
                        DSTAT.starts.fetch_add(job.threads as u64, Relaxed);
                        done
                    }
                    Op::Task(f, kind, done) => {
                        let t0 = std::time::Instant::now();
                        f();
                        let ns = t0.elapsed().as_nanos() as u64;
                        DSTAT.task_ns.fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
                        DSTAT.task_k[kind.min(3)].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
                        DSTAT.task_n[kind.min(3)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        done
                    }
                };
                *done.m.lock().unwrap() += 1;
                done.cv.notify_all();
            }
        }).expect("GS dispatcher");
        tx
    })
}

/// The dispatcher's time (speed report, `dispatch_stats`): batches (wall, wall × their
/// threads, threads' busy time), texture snapshot copies, other tasks (uploads, display
/// readout), and how long threads took to start after a batch was handed over
#[derive(Default)]
pub struct DispatchStats {
    pub batch_ns: std::sync::atomic::AtomicU64,
    pub batch_slots: std::sync::atomic::AtomicU64,
    pub batch_busy: std::sync::atomic::AtomicU64,
    pub snap_ns: std::sync::atomic::AtomicU64,
    pub task_ns: std::sync::atomic::AtomicU64,
    pub lag_ns: std::sync::atomic::AtomicU64,
    pub starts: std::sync::atomic::AtomicU64,
    /// tasks by kind (`TASK_*`): ns, count
    pub task_k: [std::sync::atomic::AtomicU64; 4],
    pub task_n: [std::sync::atomic::AtomicU64; 4],
}

/// Why batches end (debug report): a frame / Z buffer of another layout on the batch's
/// pages, a row-local sprite's layout, drawing over pages the batch reads as a texture,
/// a texture on pages the batch wrote, a snapshot primitive, a primitive drawn alone,
/// 4096 primitives, an upload, a local copy, a CLUT load, the display readout, a wait
pub const WHY_LAYOUT: usize = 0;
pub const WHY_ROWLOCAL: usize = 1;
pub const WHY_OVER_READ: usize = 2;
pub const WHY_READ_WRITTEN: usize = 3;
pub const WHY_SNAPSHOT: usize = 4;
pub const WHY_ALONE: usize = 5;
pub const WHY_FULL: usize = 6;
pub const WHY_UPLOAD: usize = 7;
pub const WHY_COPY: usize = 8;
pub const WHY_CLUT: usize = 9;
pub const WHY_DISPLAY: usize = 10;
pub const WHY_WAIT: usize = 11;
pub const WHY_N: usize = 12;
pub const WHY_NAMES: [&str; WHY_N] = ["other layout", "row-local layout", "drawing over its texture", "texture just drawn",
    "snapshot", "alone", "full", "upload", "copy", "CLUT load", "display", "wait"];
/// Batches by the threads they got: 1, 2-3, 4-7, 8+
pub static BATCH_THREADS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
pub static FLUSH_WHY: [std::sync::atomic::AtomicU64; WHY_N] = [const { std::sync::atomic::AtomicU64::new(0) }; WHY_N];

/// Dispatcher task kinds: local -> local copy, host -> local upload, CLUT load, display readout
pub const TASK_COPY: usize = 0;
pub const TASK_UPLOAD: usize = 1;
pub const TASK_CLUT: usize = 2;
pub const TASK_DISPLAY: usize = 3;
pub static DSTAT: DispatchStats = DispatchStats {
    batch_ns: std::sync::atomic::AtomicU64::new(0), batch_slots: std::sync::atomic::AtomicU64::new(0),
    batch_busy: std::sync::atomic::AtomicU64::new(0), snap_ns: std::sync::atomic::AtomicU64::new(0),
    task_ns: std::sync::atomic::AtomicU64::new(0), lag_ns: std::sync::atomic::AtomicU64::new(0),
    starts: std::sync::atomic::AtomicU64::new(0),
    task_k: [const { std::sync::atomic::AtomicU64::new(0) }; 4],
    task_n: [const { std::sync::atomic::AtomicU64::new(0) }; 4],
};

struct Job {
    /// when the dispatcher handed it to the pool, and the threads' summed start delays
    t_sub: std::sync::OnceLock<std::time::Instant>,
    lag: std::sync::atomic::AtomicU64,
    cmds: Vec<Cmd>,
    ctxs: Vec<Ctx>,
    /// CLUT loads inside the batch, in order (`Batch::cl`)
    cl: Vec<ClutLoad>,
    /// the CLUT as it is when the batch's turn comes, then after each of `cl`
    clut: std::sync::OnceLock<Vec<Box<[u32; 512]>>>,
    pclut: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
    vram: VramPtr,
    /// texture pages to read from a copy taken at the batch's turn (`snap_buf`)
    snap: Option<Pages>,
    lo: i32,
    nb: usize,
    /// rows a band
    band: i32,
    single: bool,
    threads: usize,
    next: std::sync::atomic::AtomicUsize,
    total: std::sync::atomic::AtomicU64,
    busy: std::sync::atomic::AtomicU64,
    /// for `batch_stats`: bounding-box area, drawn alone, 16-row bands
    area: u64,
    alone: bool,
}

/// PS2_GS_BANDS=n (debug, replay with one thread): each batch's band times and the thread
/// count it would get with n threads
pub fn band_stats() -> Option<&'static (std::sync::Mutex<Vec<(usize, Vec<u64>)>>, usize)> {
    static S: std::sync::OnceLock<Option<(std::sync::Mutex<Vec<(usize, Vec<u64>)>>, usize)>> = std::sync::OnceLock::new();
    S.get_or_init(|| std::env::var("PS2_GS_BANDS").ok().and_then(|v| v.parse().ok()).map(|n| (std::sync::Mutex::new(Vec::new()), n))).as_ref()
}

/// PS2_GS_BSTATS=1 (debug): per batch (area, alone, bands, prims, pixels, drawing ns)
pub fn batch_stats() -> Option<&'static std::sync::Mutex<Vec<(u64, bool, usize, usize, u64, u64)>>> {
    static S: std::sync::OnceLock<Option<std::sync::Mutex<Vec<(u64, bool, usize, usize, u64, u64)>>>> = std::sync::OnceLock::new();
    S.get_or_init(|| std::env::var("PS2_GS_BSTATS").is_ok().then(|| std::sync::Mutex::new(Vec::new()))).as_ref()
}

impl Job {
    fn work(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let t0 = std::time::Instant::now();
        if let Some(t) = self.t_sub.get() { self.lag.fetch_add(t0.saturating_duration_since(*t).as_nanos() as u64, Relaxed); }
        // SAFETY: the GS doesn't touch the pages a batch uses until it has been waited
        // for (`sync`); bands are disjoint rows, so no two threads touch one pixel of a
        // frame or Z buffer; textures a batch reads aren't written in it (before or after
        // the read: `push` flushes on either)
        let mem = unsafe { std::slice::from_raw_parts_mut(self.vram.ptr(), mem::VRAM_SIZE) };
        let mem: &mut [u8; mem::VRAM_SIZE] = mem.try_into().expect("VRAM");
        let cluts = self.clut.get().expect("CLUT");
        let clut: &[u32; 512] = &cluts[0];
        // textures: the copy for a snapshot batch, else VRAM itself
        let tex = if self.snap.is_some() { snap_buf().ptr() as *const u8 } else { self.vram.ptr() as *const u8 };
        let mut r = Raster { vram: mem, tex, clut, y0: 0, y1: 2048, pixels: 0, sp: None };
        if let Some(bs) = band_stats() {
            // (debug) every band in turn, timed, with the thread count `flush_with` would give
            let mut v = Vec::new();
            for k in 0..self.nb {
                let t = std::time::Instant::now();
                r.y0 = self.lo + k as i32 * self.band;
                r.y1 = r.y0 + self.band;
                for cmd in &self.cmds { if cmd.y1 >= r.y0 && cmd.y0 < r.y1 { let c = &self.ctxs[cmd.ci as usize]; r.clut = &cluts[c.cv as usize]; r.draw(c, cmd); } }
                v.push(t.elapsed().as_nanos() as u64);
            }
            let n = if self.alone { 1 } else { ((self.area / split_area()) as usize).clamp(1, bs.1) };
            bs.0.lock().unwrap().push((n, v));
        } else if self.single {
            for cmd in &self.cmds { let c = &self.ctxs[cmd.ci as usize]; r.clut = &cluts[c.cv as usize]; r.draw(c, cmd); }
        } else {
            loop {
                let k = self.next.fetch_add(1, Relaxed);
                if k >= self.nb { break; }
                r.y0 = self.lo + k as i32 * self.band;
                r.y1 = r.y0 + self.band;
                for cmd in &self.cmds { if cmd.y1 >= r.y0 && cmd.y0 < r.y1 { let c = &self.ctxs[cmd.ci as usize]; r.clut = &cluts[c.cv as usize]; r.draw(c, cmd); } }
            }
        }
        self.total.fetch_add(r.pixels, Relaxed);
        let ns = t0.elapsed().as_nanos() as u64;
        self.busy.fetch_add(ns, Relaxed);
        if let Some(st) = batch_stats() { st.lock().unwrap().push((self.area, self.alone, self.nb, self.cmds.len(), r.pixels, ns)); }
    }
}

/// The drawing threads: they take one batch at a time while the emulation goes on
struct Pool {
    m: std::sync::Mutex<PoolState>,
    /// one per thread: a batch wakes only the threads it uses
    go: Vec<std::sync::Condvar>,
    done: std::sync::Condvar,
    /// `round` and whether threads are still at work, readable without the lock (spinning)
    round_a: std::sync::atomic::AtomicU64,
    left_a: std::sync::atomic::AtomicU64,
}

/// PS2_GS_SPIN=µs: idle drawing threads (and the dispatcher waiting for a batch's end)
/// spin that long before sleeping (default 0: sleep at once)
fn spin_ns() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_GS_SPIN").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(100_000) * 1000)
}
struct PoolState { round: u64, want: usize, left: usize, job: Option<JobPtr> }
#[derive(Clone, Copy)]
struct JobPtr(*const Job);
unsafe impl Send for JobPtr {}
unsafe impl Sync for JobPtr {}

fn pool() -> &'static Pool {
    static P: std::sync::OnceLock<&'static Pool> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let p: &'static Pool = Box::leak(Box::new(Pool {
            m: std::sync::Mutex::new(PoolState { round: 0, want: 0, left: 0, job: None }),
            go: (0..draw_threads().max(1)).map(|_| std::sync::Condvar::new()).collect(), done: std::sync::Condvar::new(),
            round_a: Default::default(), left_a: Default::default(),
        }));
        for id in 0..draw_threads().max(1) {
            std::thread::Builder::new().name(format!("gs-draw-{id}")).spawn(move || {
                let mut seen = 0;
                loop {
                    let job = {
                        let mut g = p.m.lock().unwrap();
                        let mut spun = false;
                        loop {
                            if g.round != seen { seen = g.round; if id < g.want { break; } }
                            // (PS2_GS_SPIN: watch for the next batch a while before sleeping)
                            if !spun && spin_ns() > 0 {
                                drop(g);
                                let t = std::time::Instant::now();
                                while p.round_a.load(std::sync::atomic::Ordering::Acquire) == seen && (t.elapsed().as_nanos() as u64) < spin_ns() { std::hint::spin_loop(); }
                                spun = true;
                                g = p.m.lock().unwrap();
                                continue;
                            }
                            g = p.go[id].wait(g).unwrap();
                        }
                        g.job.unwrap()
                    };
                    // SAFETY: the job stays alive until wait() has seen every thread finish
                    unsafe { (*job.0).work() };
                    let mut g = p.m.lock().unwrap();
                    g.left -= 1;
                    if g.left == 0 { p.left_a.store(0, std::sync::atomic::Ordering::Release); p.done.notify_all(); }
                }
            }).expect("GS draw thread");
        }
        p
    })
}

impl Pool {
    /// Start `n` threads on `job` (the last job must have been waited for)
    fn submit(&self, n: usize, job: &Job) {
        let n = n.clamp(1, draw_threads().max(1));
        let mut g = self.m.lock().unwrap();
        // one GS at a time (tests run several): the slot frees when its owner waits
        while g.job.is_some() { g = self.done.wait(g).unwrap(); }
        g.round += 1; g.want = n; g.left = n; g.job = Some(JobPtr(job));
        self.left_a.store(n as u64, std::sync::atomic::Ordering::Release);
        self.round_a.store(g.round, std::sync::atomic::Ordering::Release);
        drop(g);
        for c in &self.go[..n] { c.notify_one(); }
    }

    fn wait(&self) {
        if spin_ns() > 0 {
            let t = std::time::Instant::now();
            while self.left_a.load(std::sync::atomic::Ordering::Acquire) != 0 && (t.elapsed().as_nanos() as u64) < spin_ns() { std::hint::spin_loop(); }
        }
        let mut g = self.m.lock().unwrap();
        while g.left > 0 { g = self.done.wait(g).unwrap(); }
        g.job = None;
        drop(g);
        self.done.notify_all();
    }
}

pub(super) struct VramPtr(*mut u8);
impl VramPtr { fn ptr(&self) -> *mut u8 { self.0 } }
unsafe impl Sync for VramPtr {}
// (Job holds a VramPtr; the GS waits for its jobs before it drops / moves VRAM)
unsafe impl Send for VramPtr {}

/// Drawing threads: all cores but one (the emulated CPUs wait while the GS draws)
pub fn draw_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        // PS2_GS_THREADS=n overrides (testing)
        if let Some(n) = std::env::var("PS2_GS_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) { return n.clamp(1, 32); }
        default_draw_threads(std::thread::available_parallelism().map_or(1, |n| n.get()))
    })
}

/// Drawing threads for a machine with `cpus` logical CPUs: three quarters of them, at
/// most 12. GoW II gameplay on a 16-thread Ryzen (GS-bound since 0502) ran 38.7-39.6 fps
/// with 8, 42.2-42.8 with 12, 42.3-44.2 with 16 (more thread time a pixel: SMT siblings
/// share a core); Splinter Cell's EE-bound level ran the same with 6-12 (0402).
/// `PS2_GS_THREADS_HALF=1`: half of them (before 0504)
fn default_draw_threads(cpus: usize) -> usize {
    static HALF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let half = *HALF.get_or_init(|| std::env::var("PS2_GS_THREADS_HALF").is_ok_and(|v| v.trim() == "1"));
    if half { return (cpus / 2).clamp(1, 12); }
    (cpus * 3 / 4).clamp(1, 12)
}

#[cfg(test)]
#[test]
fn drawing_threads_are_three_quarters_of_the_cpus() {
    let n: Vec<usize> = [1, 2, 4, 8, 12, 16, 24, 32].iter().map(|&c| default_draw_threads(c)).collect();
    assert_eq!(n, [1, 1, 3, 6, 9, 12, 12, 12]);
}

/// A primitive waiting to be drawn
#[derive(Clone, Copy)]
pub enum Kind { Point(Vertex), Line(Vertex, Vertex), Sprite(Vertex, Vertex), Tri(Vertex, Vertex, Vertex) }

#[derive(Clone, Copy)]
/// A queued primitive: its settings (`ci` into the batch's `ctxs`), shape and rows
///
/// `seq`: its frame, Z buffer or texture share pages, so a pixel's writes can change what
/// the next pixel reads: spans of one pixel (`Span`)
pub struct Cmd { ci: u32, k: Kind, y0: i32, y1: i32, seq: bool }

/// The queue (not saved: it's empty between frames)
#[derive(Default)]
///
/// `rl`: pages row-local sprites read from their own frame buffer (bp, bw, psm): each pixel
/// row reads only itself, so the thread drawing that row keeps every read in order
pub struct Batch { cmds: Vec<Cmd>, ctxs: Vec<Ctx>, last_gen: u64, area: u64, written: Pages, read: Pages, targets: Vec<Target>, snap: Option<Pages>,
    rl: Option<(u32, u32, u32, Pages)>,
    /// CLUT loads between its primitives (`Gs::load_clut`, `clut_in_batch_on`)
    pub(super) cl: Vec<ClutLoad>,
    /// bands of whole page rows this high, from a page row's top (0: `band_rows`): a
    /// primitive whose frame and Z buffer are one buffer (`page_local`) is drawn by many
    /// threads, each page by one of them in order
    page_band: i32,
    /// one thread, primitives in order (`alone_run_on`): lone primitives and the small ones
    /// between them share it, since in order on one thread nothing can clash
    single: bool }

/// A CLUT load (TEX0 CLD): `entries` from the buffer at `cbp` (CSM1) into the CLUT at CSA
#[derive(Clone, Copy)]
pub(super) struct ClutLoad { pub cbp: u32, pub cformat: u32, pub csa: u32, pub eight: bool }

impl ClutLoad {
    pub(super) fn apply(&self, vram: &[u8], clut: &mut [u32]) {
        let entries = if self.eight { 256 } else { 16 };
        if clut_fast_on() { self.apply_fast(vram, clut) } else { self.apply_slow(vram, clut) }
    }
    pub(super) fn apply_fast(&self, vram: &[u8], clut: &mut [u32]) {
        let entries = if self.eight { 256 } else { 16 };
        {
            // the buffer's row / column address parts once (`Swz`), then each entry
            let s = mem::Swz::new(self.cformat, self.cbp, 1);
            let rows: [(usize, u32); 16] = std::array::from_fn(|y| s.row(y as u32));
            let cols: [(usize, u32); 16] = std::array::from_fn(|x| s.col(x as u32));
            let base = if self.cformat == mem::PSMCT32 { (self.csa & 15) * 16 } else { self.csa * 16 } as usize;
            // CSM1 positions, y·16 + x: 8-bit indices swap bits 3 and 4 (16 x 16), 4-bit 8 x 2
            const P8: [u8; 256] = {
                let mut t = [0u8; 256];
                let mut i = 0;
                while i < 256 { t[i] = ((i & 0xE7) | (i & 8) << 1 | (i & 0x10) >> 1) as u8; i += 1; }
                t
            };
            const P4: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23];
            let perm: &[u8] = if self.eight { &P8 } else { &P4 };
            let at = |p: u8| s.at(rows[(p >> 4) as usize], cols[(p & 15) as usize]);
            if self.cformat == mem::PSMCT32 {
                for (i, &p) in perm.iter().enumerate() { clut[(base + i) & 511] = mem::read_at(vram, mem::PSMCT32, at(p)); }
            } else {
                for (i, &p) in perm.iter().enumerate() { clut[(base + i) & 511] = mem::read_at(vram, mem::PSMCT16, at(p)); }
            }
            let _ = entries;
        }
    }
    pub(super) fn apply_slow(&self, vram: &[u8], clut: &mut [u32]) {
        let entries = if self.eight { 256 } else { 16 };
        for i in 0..entries {
            // CSM1: 8-bit indices swap bits 3 and 4 and fill 16 x 16; 4-bit fill 8 x 2
            let (x, y) = if self.eight {
                let j = (i & 0xE7) | (i & 8) << 1 | (i & 0x10) >> 1;
                (j & 15, j >> 4)
            } else {
                (i & 7, i >> 3)
            };
            let v = mem::read(vram, self.cformat, x, y, self.cbp, 1);
            // CSA offsets in 16-entry units (32-bit CLUTs use the first 256 slots)
            let slot = (if self.cformat == mem::PSMCT32 { (self.csa & 15) * 16 } else { self.csa * 16 } + i) as usize % 512;
            clut[slot] = v;
        }
    }
    /// The pages it reads (its block's page and the next: an overestimate only flushes)
    pub(super) fn pages(&self) -> Pages {
        let mut p = Pages::default();
        for n in [self.cbp >> 5, (self.cbp >> 5) + 1] { let n = (n & 511) as usize; p.0[n >> 6] |= 1 << (n & 63); }
        p
    }
}

impl Batch {
    pub(super) fn has_cmds(&self) -> bool { !self.cmds.is_empty() }
    pub(super) fn wrote(&self, p: &Pages) -> bool { self.written.overlaps(p) }
}

/// CLUT loads join the batch (each primitive reads the CLUT as it was when queued) unless
/// the batch wrote the pages a load reads (Jak and Daxter's title loads ~7 400 CLUTs a
/// frame, one per few primitives: each was a batch end). PS2_GS_CLUT_IN_BATCH=0 old
/// CLUT loads through `Swz` address parts (PS2_GS_CLUT_FAST=0: `mem::read` per entry)
fn clut_fast_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_CLUT_FAST").map_or(true, |v| v.trim() != "0"))
}

pub(super) fn clut_in_batch_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_CLUT_IN_BATCH").map_or(true, |v| v.trim() != "0"))
}

/// A buffer the batch draws to
#[derive(Clone, Copy)]
struct Target { bp: u32, bw: u32, psm: u32, pages: Pages }

/// A set of the 512 8 KB pages
#[derive(Clone, Copy, Default)]
pub struct Pages(pub(super) [u64; 8]);

impl std::ops::BitOr for Pages {
    type Output = Pages;
    fn bitor(self, o: Pages) -> Pages { Pages(std::array::from_fn(|k| self.0[k] | o.0[k])) }
}

impl Pages {
    fn overlaps(&self, o: &Pages) -> bool { (0..8).any(|k| self.0[k] & o.0[k] != 0) }
    /// `count` pages from `first` (< 512) on, wrapping at 512
    pub(super) fn run(first: u32, count: u32) -> Pages {
        if count >= 512 { return Pages([!0; 8]); }
        let mut p = Pages::default();
        let (mut n, mut left) = (first as usize, count as usize);
        while left > 0 {
            let (w, b) = (n >> 6, n & 63);
            let take = (64 - b).min(left);
            let m = if take == 64 { !0u64 } else { ((1u64 << take) - 1) << b };
            p.0[w] |= m;
            n = (n + take) & 511;
            left -= take;
        }
        p
    }
}

/// Page height of a format (pages are 64 or 128 pixels wide; `bw` is in 64s)
/// Pages copied for texture snapshots so far (tests, debugging)
pub(super) static SNAP_PAGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Debug, `PS2_GS_SNAP_ALL=1`: every snapshot copies all of VRAM (what the page sets must
/// give the same pictures as)
fn snap_all() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_SNAP_ALL").is_ok_and(|v| v.trim() == "1"))
}

/// (tests: draw without the cache, to compare)
#[cfg(test)]
pub static TEX_CACHE_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `PS2_GS_TEX_CACHE=0`: a bilinear triangle fetches every pixel's texels (before 0496)
fn tex_cache_on() -> bool {
    #[cfg(test)]
    if TEX_CACHE_OFF.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_TEX_CACHE").map_or(true, |v| v.trim() != "0"))
}

/// A 2 x 2 square of texels (RGBA8) at texel (u, v) (before wrapping) and the next ones
#[derive(Clone, Copy)]
struct TexSquare { k: (i32, i32), t: [u32; 4] }

/// The squares a primitive fetched, by the low bits of their coordinates (for one
/// primitive only: its texture, CLUT and wrapping can't change while it draws)
struct TexCache { e: [TexSquare; 64] }

impl TexCache {
    fn new() -> Self { TexCache { e: [TexSquare { k: (i32::MIN, i32::MIN), t: [0; 4] }; 64] } }
}

/// `PS2_GS_SNAP_NARROW=0`: a sprite's snapshot copies its texel rows' whole width (before 0495)
fn snap_narrow_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_SNAP_NARROW").map_or(true, |v| v.trim() != "0"))
}

/// Page width in pixels of a format (64 x 32 CT32 / 24, 64 x 64 16-bit, 128 x 64 8-bit,
/// 128 x 128 4-bit)
fn pw(psm: u32) -> i32 {
    match mem::bpp(psm) { 32 | 24 | 16 => 64, _ => 128 }
}

/// The pages of columns x0..=x1, rows y0..=y1 of a buffer (a page at (y / ph) * bw + x / pw
/// from the base; columns past the width land in the next page row, as the GS addresses them;
/// a base inside a page (bg6's T8 texture at block 3993) spills each page into the next)
fn pages_rect(bp: u32, bw: u32, pw: i32, ph: i32, x0: i32, x1: i32, y0: i32, y1: i32) -> Pages {
    // (pages a page row: BW counts 64 pixels, 8 / 4-bit pages are 128 wide)
    let w = (bw.max(1) * 64).div_ceil(pw as u32).max(1);
    let (r0, r1) = ((y0.max(0) / ph) as u32, (y1.max(0) / ph) as u32);
    let (k0, k1) = ((x0.max(0) / pw) as u32, (x1.max(0) / pw) as u32);
    let mut p = Pages::default();
    for r in r0..=r1.min(r0 + 64) {
        for k in k0..=k1.min(k0 + 64) {
            let n = ((bp / 32 + r * w + k) & 511) as usize;
            p.0[n >> 6] |= 1 << (n & 63);
            if bp % 32 != 0 && misaligned_on() { let n = (n + 1) & 511; p.0[n >> 6] |= 1 << (n & 63); }
        }
    }
    p
}

/// `PS2_GS_PAGE_SPILL=0`: page sets ignore a base inside a page (before 0495)
fn misaligned_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_PAGE_SPILL").map_or(true, |v| v.trim() != "0"))
}

fn ph(psm: u32) -> i32 {
    match mem::bpp(psm) { 32 | 24 => 32, 16 => 64, 8 => 64, _ => 128 }
}

/// The pages rows y0..=y1 of a buffer at block `bp` with width `bw` cover (whole rows of
/// pages: an overestimate is only a needless flush)
fn pages_of(bp: u32, bw: u32, psm: u32, y0: i32, y1: i32) -> Pages {
    let ph = ph(psm);
    // (pages a page row: BW counts 64 pixels, 8 / 4-bit pages are 128 wide; counting BW
    // pages ran GoW II's T8 textures near the top of VRAM round onto the frame at page 0,
    // so ~800 tiny particle triangles a frame were drawn alone)
    let w = if page_width_on() { (bw.max(1) * 64).div_ceil(pw(psm) as u32).max(1) } else { bw.max(1) };
    let (r0, r1) = ((y0.max(0) / ph) as u32, (y1.max(0) / ph) as u32);
    let r1 = r1.min(r0 + 64);
    if !pages_run_on() {
        let mut p = Pages::default();
        for r in r0..=r1 {
            for k in 0..w {
                let n = ((bp / 32 + r * w + k) & 511) as usize;
                p.0[n >> 6] |= 1 << (n & 63);
            }
        }
        if bp % 32 != 0 && misaligned_on() { let n = ((bp / 32 + (r1 + 1) * w) & 511) as usize; p.0[n >> 6] |= 1 << (n & 63); }
        return p;
    }
    // rows r0..=r1, all w pages each: one run of page numbers (mod 512); a base inside a
    // page reaches one page further
    let first = bp / 32 + r0 * w;
    let count = (r1 - r0 + 1) * w + (bp % 32 != 0 && misaligned_on()) as u32;
    Pages::run(first & 511, count)
}

/// `PS2_GS_PAGE_WIDTH=0`: whole-row page sets count BW pages a row for 8 / 4-bit formats
/// too (twice too many, before 0502)
fn page_width_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_PAGE_WIDTH").map_or(true, |v| v.trim() != "0"))
}

/// `pages_of` as one run of pages (PS2_GS_PAGES_RUN=0: page by page, as before)
fn pages_run_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_PAGES_RUN").map_or(true, |v| v.trim() != "0"))
}

/// Where a batch draws: the memory, the CLUT, the rows this thread owns
struct Raster<'a> {
    // (fixed sizes: masked offsets then need no bounds checks)
    vram: &'a mut [u8; mem::VRAM_SIZE],
    /// where textures are read: VRAM, or a snapshot of it (`Job::snap`)
    tex: *const u8,
    clut: &'a [u32; 512],
    y0: i32,
    y1: i32,
    pixels: u64,
    /// the span buffer, kept between primitives
    sp: Option<Box<Span>>,
}

/// Frame formats with their own copy of the pixel pipeline (the rest share F_ANY's)
const F_32: u8 = 0;
const F_24: u8 = 1;
const F_16: u8 = 2;
const F_ANY: u8 = 3;
/// Texture formats likewise: none, PSMCT32, PSMT8, PSMT4, any other
const T_NONE: u8 = 0;
const T_32: u8 = 1;
const T_8: u8 = 2;
const T_4: u8 = 3;
const T_ANY: u8 = 4;
const T_16: u8 = 5;

/// Z formats likewise (for the Z buffer's reads and writes): Z32, Z24, Z16, Z16S, any
const Z_32: u8 = 0;
const Z_24: u8 = 1;
const Z_16: u8 = 2;
const Z_16S: u8 = 3;
const Z_ANY: u8 = 4;

#[inline(always)]
fn zpsm_of<const Z: u8>(c: &Ctx) -> u32 { match Z { Z_32 => PSMZ32, Z_24 => PSMZ24, Z_16 => PSMZ16, Z_16S => PSMZ16S, _ => c.zpsm } }

/// Pixels a span holds (`Span`)
const SPAN: usize = 64;

/// Up to SPAN pixels of a row between the pipeline's stages, so that each stage's settings
/// are looked at once a span. The pixels don't touch each other's bytes (one row; a
/// primitive whose buffers share pages takes spans of one: `Cmd::seq`), so their order
/// between stages doesn't matter
struct Span {
    n: usize,
    /// each kept pixel's place in the span as it came
    idx: [u16; SPAN],
    fa: [usize; SPAN], za: [usize; SPAN],
    zin: [u32; SPAN], z: [u32; SPAN], dst: [u32; SPAN],
    /// colour and texel as RGBA8 (R in the low byte: every channel is 0..=255 until blending)
    col: [u32; SPAN], tx: [u32; SPAN], fog: [i32; SPAN],
    flags: [u8; SPAN],
}

impl Span {
    fn new() -> Self {
        Span { n: 0, idx: [0; SPAN], fa: [0; SPAN], za: [0; SPAN], zin: [0; SPAN], z: [0; SPAN], dst: [0; SPAN],
            col: [0; SPAN], tx: [0; SPAN], fog: [0; SPAN], flags: [0; SPAN] }
    }
}

/// The texture function over a span (four pixels at a time: `tfx4`)
#[inline(always)]
fn tfx_span<const TFX: u8, const TCC: bool>(sp: &mut Span) {
    #[cfg(target_arch = "x86_64")]
    if span4_on() {
        // (SPAN is a multiple of 4: lanes past n work on leftovers nobody reads)
        // (a plain loop: `step_by` cost more than the work)
        let (n, mut k) = (sp.n.min(SPAN), 0);
        while k < n {
            // SAFETY: k + 4 <= SPAN; unaligned loads / stores of the span's arrays
            unsafe {
                use std::arch::x86_64::*;
                let t = _mm_loadu_si128(sp.tx.as_ptr().add(k) as *const __m128i);
                let f = _mm_loadu_si128(sp.col.as_ptr().add(k) as *const __m128i);
                _mm_storeu_si128(sp.col.as_mut_ptr().add(k) as *mut __m128i, tfx4::<TFX, TCC>(t, f));
            }
            k += 4;
        }
        return;
    }
    for k in 0..sp.n.min(SPAN) { sp.col[k] = tfx_px::<TFX, TCC>(sp.tx[k], sp.col[k]); }
}

/// `PS2_GS_SPAN4=0`: the span stages a pixel at a time (texture function, blending; before 0503)
fn span4_on() -> bool {
    #[cfg(test)]
    if SPAN4_OFF.load(std::sync::atomic::Ordering::Relaxed) { return false; }
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_SPAN4").map_or(true, |v| v.trim() != "0"))
}
#[cfg(test)]
pub static SPAN4_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `tfx_px` for four pixels (texels `t`, colours `f`: RGBA8 in 32-bit lanes)
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn tfx4<const TFX: u8, const TCC: bool>(t: std::arch::x86_64::__m128i, f: std::arch::x86_64::__m128i) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let z = _mm_setzero_si128();
    let c255 = _mm_set1_epi16(255);
    let rgb_mask = _mm_set1_epi32(0xFF_FFFF);
    // per channel, two pixels a register: m = min((t f) >> 7, 255) (t f <= 65025)
    let mul = |tv: __m128i, fv: __m128i| _mm_min_epi16(_mm_srli_epi16(_mm_mullo_epi16(tv, fv), 7), c255);
    let (tl, th) = (_mm_unpacklo_epi8(t, z), _mm_unpackhi_epi8(t, z));
    let (fl, fh) = (_mm_unpacklo_epi8(f, z), _mm_unpackhi_epi8(f, z));
    let (ml, mh) = (mul(tl, fl), mul(th, fh));
    let pick = |rgb: __m128i, a: __m128i| _mm_or_si128(_mm_and_si128(rgb, rgb_mask), _mm_andnot_si128(rgb_mask, a));
    match TFX {
        // MODULATE: alpha m(ta, fa) is the alpha lane of the product
        0 => { let m = _mm_packus_epi16(ml, mh); pick(m, if TCC { m } else { f }) }
        1 => pick(t, if TCC { t } else { f }),
        _ => {
            // HIGHLIGHT (2) / HIGHLIGHT2 (3): m + fa, fa = the colour's alpha in each lane of its pixel
            let fal = _mm_shufflehi_epi16(_mm_shufflelo_epi16(fl, 0xFF), 0xFF);
            let fah = _mm_shufflehi_epi16(_mm_shufflelo_epi16(fh, 0xFF), 0xFF);
            let add = _mm_packus_epi16(_mm_min_epi16(_mm_add_epi16(ml, fal), c255), _mm_min_epi16(_mm_add_epi16(mh, fah), c255));
            pick(add, if !TCC { f } else if TFX == 2 { _mm_adds_epu8(t, f) } else { t })
        }
    }
}

/// `blend_px` for four pixels (`cs`, `cd`: RGBA8 in 32-bit lanes; `cc`: each pixel's C in
/// its 32-bit lane)
#[cfg(target_arch = "x86_64")]
#[inline(always)]
unsafe fn blend4(cs: std::arch::x86_64::__m128i, cd: std::arch::x86_64::__m128i, cc: std::arch::x86_64::__m128i, sel: &BlendSel, clamp: bool) -> std::arch::x86_64::__m128i {
    use std::arch::x86_64::*;
    let z = _mm_setzero_si128();
    let m = |x: u64| _mm_set1_epi64x(x as i64);
    // C into the 16-bit lanes of its pixel: c0 c0 c0 c0 c1 c1 c1 c1 / c2 .. c3
    let c16 = _mm_packs_epi32(cc, cc);
    let c16 = _mm_unpacklo_epi16(c16, c16);
    let (cl, ch) = (_mm_unpacklo_epi32(c16, c16), _mm_unpackhi_epi32(c16, c16));
    let half = |sv: __m128i, dv: __m128i, c: __m128i| {
        let pick = |s: (u64, u64)| _mm_or_si128(_mm_and_si128(sv, m(s.0)), _mm_and_si128(dv, m(s.1)));
        let (a, b, d) = (pick(sel.a), pick(sel.b), pick(sel.d));
        let diff = _mm_sub_epi16(a, b);
        let (lo, hi) = (_mm_mullo_epi16(diff, c), _mm_mulhi_epi16(diff, c));
        let mut r0 = _mm_add_epi32(_mm_srai_epi32(_mm_unpacklo_epi16(lo, hi), 7), _mm_unpacklo_epi16(d, z));
        let mut r1 = _mm_add_epi32(_mm_srai_epi32(_mm_unpackhi_epi16(lo, hi), 7), _mm_unpackhi_epi16(d, z));
        if !clamp { r0 = _mm_and_si128(r0, _mm_set1_epi32(255)); r1 = _mm_and_si128(r1, _mm_set1_epi32(255)); }
        _mm_packs_epi32(r0, r1)
    };
    let lo = half(_mm_unpacklo_epi8(cs, z), _mm_unpacklo_epi8(cd, z), cl);
    let hi = half(_mm_unpackhi_epi8(cs, z), _mm_unpackhi_epi8(cd, z), ch);
    _mm_packus_epi16(lo, hi)
}

/// The texture function for one pixel (texel `t`, colour `f`; RGBA8 both):
/// m(t, f) = min((t f) >> 7, 255)
#[inline(always)]
fn tfx_px<const TFX: u8, const TCC: bool>(t: u32, f: u32) -> u32 {
    let (ta, fa) = (t >> 24, f >> 24);
    let m = |t: u32, f: u32| ((t * f) >> 7).min(255);
    #[cfg(target_arch = "x86_64")]
    let (mul, add) = unsafe {
        use std::arch::x86_64::*;
        let z = _mm_setzero_si128();
        let (tv, fv) = (_mm_unpacklo_epi8(_mm_cvtsi32_si128(t as i32), z), _mm_unpacklo_epi8(_mm_cvtsi32_si128(f as i32), z));
        let c255 = _mm_set1_epi16(255);
        // (t f <= 65025: exact in a 16-bit lane, shifted as unsigned)
        let mv = _mm_min_epi16(_mm_srli_epi16(_mm_mullo_epi16(tv, fv), 7), c255);
        let av = _mm_min_epi16(_mm_add_epi16(mv, _mm_set1_epi16(fa as i16)), c255);
        (_mm_cvtsi128_si32(_mm_packus_epi16(mv, z)) as u32, _mm_cvtsi128_si32(_mm_packus_epi16(av, z)) as u32)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (mul, add) = {
        let ch = |k: u32| m(t >> k & 255, f >> k & 255);
        let (r, g, b) = (ch(0), ch(8), ch(16));
        (r | g << 8 | b << 16, (r + fa).min(255) | (g + fa).min(255) << 8 | (b + fa).min(255) << 16)
    };
    let (rgb, a) = match TFX {
        0 => (mul, if TCC { m(ta, fa) } else { fa }),
        1 => (t, if TCC { ta } else { fa }),
        2 => (add, if TCC { (ta + fa).min(255) } else { fa }),
        _ => (add, if TCC { ta } else { fa }),
    };
    rgb & 0xFF_FFFF | a << 24
}

/// Fog for one pixel: (fog c + (255 - fog) fogcol) >> 8 (<= 65025 before the shift)
#[inline(always)]
fn fog_px(col: u32, fog: i32, fc: [i32; 3]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let z = _mm_setzero_si128();
        let cv = _mm_unpacklo_epi8(_mm_cvtsi32_si128(col as i32), z);
        let fcv = _mm_set_epi16(0, 0, 0, 0, 0, fc[2] as i16, fc[1] as i16, fc[0] as i16);
        let v = _mm_add_epi16(_mm_mullo_epi16(cv, _mm_set1_epi16(fog as i16)), _mm_mullo_epi16(fcv, _mm_set1_epi16((255 - fog) as i16)));
        let rgb = _mm_cvtsi128_si32(_mm_packus_epi16(_mm_srli_epi16(v, 8), z)) as u32;
        rgb & 0xFF_FFFF | col & 0xFF00_0000
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let ch = |k: u32, j: usize| (((fog * (col >> k & 255) as i32 + (255 - fog) * fc[j]) >> 8) as u32) << k;
        ch(0, 0) | ch(8, 1) | ch(16, 2) | col & 0xFF00_0000
    }
}

/// Blending's operand choices as lane masks: A, B, D each the source colour, the
/// destination's or 0 (`(s, d)`: all ones for the one chosen)
#[derive(Clone, Copy)]
struct BlendSel { a: (u64, u64), b: (u64, u64), d: (u64, u64) }

impl BlendSel {
    fn new(asel: [u32; 3]) -> Self {
        let m = |sel: u32| (if sel & 3 == 0 { !0u64 } else { 0 }, if sel & 3 == 1 { !0u64 } else { 0 });
        BlendSel { a: m(asel[0]), b: m(asel[1]), d: m(asel[2]) }
    }
}

/// ((A - B) C >> 7) + D for R, G, B (source `cs`, destination `cd`, RGBA8), clamped to
/// 0..=255 or wrapped (& 255): the RGB bytes of the result (top byte: garbage)
#[inline(always)]
fn blend_px(cs: u32, cd: u32, cc: i32, sel: &BlendSel, clamp: bool) -> u32 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let z = _mm_setzero_si128();
        let (sv, dv) = (_mm_unpacklo_epi8(_mm_cvtsi32_si128(cs as i32), z), _mm_unpacklo_epi8(_mm_cvtsi32_si128(cd as i32), z));
        let pick = |m: (u64, u64)| _mm_or_si128(_mm_and_si128(sv, _mm_cvtsi64_si128(m.0 as i64)), _mm_and_si128(dv, _mm_cvtsi64_si128(m.1 as i64)));
        let (a, b, d) = (pick(sel.a), pick(sel.b), pick(sel.d));
        // (A - B) C: -65025..=65025, so the 16-bit lanes' low and high halves make 32
        let (diff, c) = (_mm_sub_epi16(a, b), _mm_set1_epi16(cc as i16));
        let p = _mm_unpacklo_epi16(_mm_mullo_epi16(diff, c), _mm_mulhi_epi16(diff, c));
        let mut r = _mm_add_epi32(_mm_srai_epi32(p, 7), _mm_unpacklo_epi16(d, z));
        if !clamp { r = _mm_and_si128(r, _mm_set1_epi32(255)); }
        // (saturating packs: the clamp to 0..=255)
        let r = _mm_packs_epi32(r, r);
        _mm_cvtsi128_si32(_mm_packus_epi16(r, r)) as u32
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let pick = |m: (u64, u64), k: u32| ((cs >> k & 255) as i32 & m.0 as i32) | ((cd >> k & 255) as i32 & m.1 as i32);
        let mut o = 0;
        for (j, k) in [0u32, 8, 16].into_iter().enumerate() {
            let v = (((pick(sel.a, k) - pick(sel.b, k)) * cc) >> 7) + pick(sel.d, k);
            let v = if clamp { v.clamp(0, 255) } else { v & 255 };
            o |= (v as u32) << (8 * j);
        }
        o
    }
}

/// The alpha test over a span: a failing pixel's writes become `fail`
#[inline(always)]
fn atest_span(sp: &mut Span, fail: u8, pass: impl Fn(i32) -> bool) {
    for k in 0..sp.n.min(SPAN) { if !pass((sp.col[k] >> 24) as i32) { sp.flags[k] = fail; } }
}

/// RGBA8 from four channels in 0..=255
#[inline(always)]
fn pack4(c: [i32; 4]) -> u32 { c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16 | (c[3] as u32) << 24 }

#[inline(always)]
fn fpsm_of<const F: u8>(c: &Ctx) -> u32 { match F { F_32 => PSMCT32, F_24 => PSMCT24, F_16 => PSMCT16, _ => c.fpsm } }
#[inline(always)]
fn f16_of<const F: u8>(c: &Ctx) -> bool { match F { F_32 | F_24 => false, F_16 => true, _ => c.f16 } }
#[inline(always)]
fn tpsm_of<const T: u8>(c: &Ctx) -> u32 { match T { T_32 => PSMCT32, T_8 => PSMT8, T_4 => PSMT4, T_16 => PSMCT16, _ => c.tpsm } }

/// A texture coordinate (whole texels) after the wrap mode, as one formula:: `(p.max(lo).min(hi) as u32 & and) | or`
#[derive(Clone, Copy, Debug)]
struct Wrap { lo: i32, hi: i32, and: u32, or: u32 }

impl Wrap {
    fn new(mode: u32, size: u32, min: u32, max: u32) -> Self {
        match mode {
            0 => Wrap { lo: i32::MIN, hi: i32::MAX, and: size.wrapping_sub(1), or: 0 },
            1 => Wrap { lo: 0, hi: size as i32 - 1, and: !0, or: 0 },
            // MINU above MAXU: MAX wins (both are 10-bit, so never below 0)
            2 => Wrap { lo: min as i32, hi: max as i32, and: !0, or: 0 },
            _ => Wrap { lo: i32::MIN, hi: i32::MAX, and: min, or: max },
        }
    }
    #[inline(always)]
    fn at(&self, p: i32) -> u32 { (p.max(self.lo).min(self.hi) as u32 & self.and) | self.or }
    /// Where coordinates lo..=hi land, as one range, when it is one: clamping keeps order;
    /// repeat inside the texture (and below `and`) changes nothing; else None
    fn range(&self, lo: i32, hi: i32, size: u32) -> Option<(u32, u32)> {
        if self.and == !0 && self.or == 0 { return Some((self.at(lo), self.at(hi))); }
        (self.or == 0 && lo >= self.lo && hi <= self.hi && lo >= 0 && (hi as u32) <= self.and && (hi as u32) < size).then_some((lo as u32, hi as u32))
    }
}

/// The texel rows any texel of a texture can be on: up to TH - 1, or further with a region
/// clamp / repeat (Iron Man: TH 16, rows clamped to 56); a page row more when columns can
/// pass the buffer's width (they land in the next page row). `PS2_GS_TEX_REACH=0`: rows
/// 0..TH - 1 (before 0495)
fn tex_rows_all(c: &Ctx) -> (i32, i32) {
    if !tex_reach_on() { return (0, c.th as i32 - 1); }
    tex_rows_reach(c.tw, c.th, c.tbw, c.tpsm, &c.wu, &c.wv)
}

fn tex_rows_reach(tw: u32, th: u32, tbw: u32, tpsm: u32, wu: &Wrap, wv: &Wrap) -> (i32, i32) {
    // (the largest index a wrap mode gives: clamps their top, repeats AND | OR)
    let reach = |w: &Wrap| if w.and == !0 { w.hi.max(0) as u32 } else { w.and | w.or };
    let vmax = reach(wv).max(th.saturating_sub(1)).min(2047) as i32;
    let umax = reach(wu).max(tw.saturating_sub(1)).min(2047);
    // (page rows the columns run on past the width: TBW 0 with TW 1024 reaches 15 on)
    let w = (tbw.max(1) * 64).div_ceil(pw(tpsm) as u32).max(1);
    let extra = (umax / pw(tpsm) as u32 / w) as i32 * ph(tpsm);
    (0, vmax + extra)
}

fn tex_reach_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_TEX_REACH").map_or(true, |v| v.trim() != "0"))
}

/// The texel rows (wrapped) a sprite's pixel rows y0..=y1 read, as `draw_sprite` works
/// them out: V is linear in the row, so the ends bound it. None when the wrap mode can
/// scatter them (region repeat, or repeat beyond the texture)
fn sprite_tex_rows(c: &Ctx, a: &Vertex, b: &Vertex, y0: i32, y1: i32) -> Option<(i32, i32)> {
    sprite_tex_rows_m(c, a, b, y0, y1, 0)
}

/// `sprite_tex_rows` widened by `m` texel rows each way before the wrap (snapshot copies:
/// a rounding difference from `draw_sprite`'s own arithmetic can't read past the copy)
fn sprite_tex_rows_m(c: &Ctx, a: &Vertex, b: &Vertex, y0: i32, y1: i32, m: i32) -> Option<(i32, i32)> {
    let (mut p, mut q) = (*a, *b);
    if p.y > q.y { std::mem::swap(&mut p.y, &mut q.y); std::mem::swap(&mut p.v, &mut q.v); std::mem::swap(&mut p.t, &mut q.t); }
    let h = ((q.y - p.y) as f32).max(1.0);
    let v_at = |y: i32| {
        let ky = ((y * 16 - p.y) as f32 / h).clamp(0.0, 1.0);
        let tt = p.t + (q.t - p.t) * ky;
        let vv = p.v as f32 + (q.v as f32 - p.v as f32) * ky;
        tex_coord1(c, tt, b.q, vv as u32, c.th)
    };
    // rows read at one end: point: v >> 4; bilinear: (v - 8) >> 4, and the next if weighted
    let rows = |v: i32| if c.linear { let v = v - 8; (v >> 4, (v >> 4) + (v & 15 != 0) as i32) } else { (v >> 4, v >> 4) };
    let (e0, e1) = (rows(v_at(y0)), rows(v_at(y1)));
    let (lo, hi) = (e0.0.min(e1.0) - m, e0.1.max(e1.1) + m);
    c.wv.range(lo, hi, c.th).map(|(a, b)| (a as i32, b as i32))
}

/// `PS2_GS_Z_UNUSED=0`: a masked Z buffer with an ALWAYS test still counts as drawn to
/// (before 0446)
fn z_unused_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_Z_UNUSED").map_or(true, |v| v.trim() != "0"))
}

fn alone_log() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var_os("PS2_GS_ALONE_LOG").is_some())
}

/// A sprite whose pixel rows y0..=y1 each read only the same texel row (wrapped; bilinear
/// with no vertical weight): checked row by row, as `draw_sprite` works V out
fn sprite_rows_local(c: &Ctx, a: &Vertex, b: &Vertex, y0: i32, y1: i32) -> bool {
    let (mut p, mut q) = (*a, *b);
    if p.y > q.y { std::mem::swap(&mut p.y, &mut q.y); std::mem::swap(&mut p.v, &mut q.v); std::mem::swap(&mut p.t, &mut q.t); }
    let h = ((q.y - p.y) as f32).max(1.0);
    (y0..=y1).all(|y| {
        let ky = ((y * 16 - p.y) as f32 / h).clamp(0.0, 1.0);
        let tt = p.t + (q.t - p.t) * ky;
        let vv = p.v as f32 + (q.v as f32 - p.v as f32) * ky;
        let v = tex_coord1(c, tt, b.q, vv as u32, c.th);
        let (r0, r1) = if c.linear { let v = v - 8; (v >> 4, (v >> 4) + (v & 15 != 0) as i32) } else { (v >> 4, v >> 4) };
        c.wv.at(r0) == y as u32 && c.wv.at(r1) == y as u32
    })
}

/// The texel columns a sprite's pixel columns x0..=x1 read (U is linear in the column, so
/// the ends bound it) stay inside its frame's width: past it, an address lands in another
/// page row, 32 or more rows away (DQ8's last blur column reads column 192 of a 192-wide
/// buffer)
fn sprite_cols_inside(c: &Ctx, a: &Vertex, b: &Vertex, x0: i32, x1: i32) -> bool {
    let (mut p, mut q) = (*a, *b);
    if p.x > q.x { std::mem::swap(&mut p.x, &mut q.x); std::mem::swap(&mut p.u, &mut q.u); std::mem::swap(&mut p.s, &mut q.s); }
    let w = ((q.x - p.x) as f32).max(1.0);
    let u_at = |x: i32| {
        let kx = ((x * 16 - p.x) as f32 / w).clamp(0.0, 1.0);
        let (s, uu) = (p.s + (q.s - p.s) * kx, p.u as f32 + (q.u as f32 - p.u as f32) * kx);
        tex_coord1(c, s, b.q, uu as u32, c.tw)
    };
    let cols = |u: i32| if c.linear { let u = u - 8; (u >> 4, (u >> 4) + (u & 15 != 0) as i32) } else { (u >> 4, u >> 4) };
    let (e0, e1) = (cols(u_at(x0)), cols(u_at(x1)));
    c.wu.range(e0.0.min(e1.0), e0.1.max(e1.1), c.tw).is_some_and(|(lo, hi)| lo < (c.fbw.max(1) * 64) && hi < c.fbw.max(1) * 64)
}

/// The texel columns (wrapped) a sprite's pixel columns x0..=x1 read, as `draw_sprite` works
/// them out (`sprite_tex_rows` for columns), widened by `m` each way. None when the wrap
/// mode can scatter them
fn sprite_tex_cols(c: &Ctx, a: &Vertex, b: &Vertex, x0: i32, x1: i32, m: i32) -> Option<(i32, i32)> {
    let (mut p, mut q) = (*a, *b);
    if p.x > q.x { std::mem::swap(&mut p.x, &mut q.x); std::mem::swap(&mut p.u, &mut q.u); std::mem::swap(&mut p.s, &mut q.s); }
    let w = ((q.x - p.x) as f32).max(1.0);
    let u_at = |x: i32| {
        let kx = ((x * 16 - p.x) as f32 / w).clamp(0.0, 1.0);
        let (s, uu) = (p.s + (q.s - p.s) * kx, p.u as f32 + (q.u as f32 - p.u as f32) * kx);
        tex_coord1(c, s, b.q, uu as u32, c.tw)
    };
    let cols = |u: i32| if c.linear { let u = u - 8; (u >> 4, (u >> 4) + (u & 15 != 0) as i32) } else { (u >> 4, u >> 4) };
    let (e0, e1) = (cols(u_at(x0)), cols(u_at(x1)));
    c.wu.range(e0.0.min(e1.0) - m, e0.1.max(e1.1) + m, c.tw).map(|(a, b)| (a as i32, b as i32))
}

/// The texel columns and rows (wrapped) a triangle can read: inside it, a texture
/// coordinate is a weighted mean of the vertices' (U / V, or S/Q and T/Q with the Q all
/// one sign), so their extremes bound it; a texel more each way for rounding, and the
/// bilinear neighbour. None when the Q change sign or the wrap mode can scatter them
fn tri_tex_range(c: &Ctx, vs: [&Vertex; 3]) -> Option<((i32, i32), (i32, i32))> {
    let mut lo = [f64::MAX; 2];
    let mut hi = [f64::MIN; 2];
    if !c.fst && !(vs.iter().all(|v| v.q > 0.0) || vs.iter().all(|v| v.q < 0.0)) { return None; }
    for v in vs {
        let uv = if c.fst { [v.u as f64, v.v as f64] } else {
            [v.s as f64 / v.q as f64 * (c.tw * 16) as f64, v.t as f64 / v.q as f64 * (c.th * 16) as f64]
        };
        for k in 0..2 { lo[k] = lo[k].min(uv[k]); hi[k] = hi[k].max(uv[k]); }
    }
    if !(lo.iter().chain(hi.iter()).all(|x| x.is_finite() && x.abs() < 1e8)) { return None; }
    // (16ths of a texel; bilinear reads (u - 8) >> 4 and the next)
    let span = |lo: f64, hi: f64| ((lo.floor() as i64 - 16 - 8) >> 4, ((hi.ceil() as i64 + 16 - 8) >> 4) + 1);
    let (u, v) = (span(lo[0], hi[0]), span(lo[1], hi[1]));
    if [u.0, u.1, v.0, v.1].iter().any(|x| x.unsigned_abs() > 1 << 20) { return None; }
    let cols = c.wu.range(u.0 as i32, u.1 as i32, c.tw)?;
    let rows = c.wv.range(v.0 as i32, v.1 as i32, c.th)?;
    Some(((cols.0 as i32, cols.1 as i32), (rows.0 as i32, rows.1 as i32)))
}

/// PS2_GS_ROW_LOCAL=0: row-local self-reading sprites drawn alone (before 0414)
fn row_local_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_ROW_LOCAL").map_or(true, |v| v != "0"))
}

/// PS2_GS_TEX_ROWS=0: a sprite's texture pages from the texture's whole height (before 0413)
fn tex_rows_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_TEX_ROWS").map_or(true, |v| v != "0"))
}

/// (the same as a `match`; kept for reference)
#[allow(dead_code)]
#[inline(always)]
fn wrap(p: i32, size: u32, mode: u32, min: u32, max: u32) -> u32 {
    match mode {
        0 => (p as u32) & (size - 1),
        1 => p.clamp(0, size as i32 - 1) as u32,
        // (a game can set MINU above MAXU: no panic, MAX wins)
        2 => p.max(min as i32).min(max as i32).max(0) as u32,
        _ => ((p as u32) & min) | max,
    }
}

impl Raster<'_> {
    /// The primitive through a copy of the pipeline made for its frame and texture
    /// formats (the format checks then go away from the per-pixel code)
    fn draw(&mut self, c: &Ctx, cmd: &Cmd) {
        match c.fpsm {
            PSMCT32 => self.draw_t::<F_32>(c, cmd),
            PSMCT24 => self.draw_t::<F_24>(c, cmd),
            PSMCT16 => self.draw_t::<F_16>(c, cmd),
            _ => self.draw_t::<F_ANY>(c, cmd),
        }
    }

    fn draw_t<const F: u8>(&mut self, c: &Ctx, cmd: &Cmd) {
        if !c.tme { return self.draw_k::<F, T_NONE>(c, cmd); }
        match c.tpsm {
            PSMCT32 => self.draw_k::<F, T_32>(c, cmd),
            PSMT8 => self.draw_k::<F, T_8>(c, cmd),
            PSMT4 => self.draw_k::<F, T_4>(c, cmd),
            // (The Simpsons Hit & Run's loading screen copies a CT16 picture ~20 M pixels a frame)
            PSMCT16 => self.draw_k::<F, T_16>(c, cmd),
            _ => self.draw_k::<F, T_ANY>(c, cmd),
        }
    }

    fn draw_k<const F: u8, const T: u8>(&mut self, c: &Ctx, cmd: &Cmd) {
        match &cmd.k {
            Kind::Point(v) => self.draw_point::<F, T>(c, v),
            Kind::Line(a, b) => self.draw_line::<F, T>(c, a, b),
            Kind::Sprite(a, b) => self.draw_sprite::<F, T>(c, a, b, cmd.seq),
            Kind::Tri(a, b, d) => self.draw_triangle::<F, T>(c, a, b, d, cmd.seq),
        }
    }

    // ------------------------------------------------------------------ primitives

    /// A pixel of a point or line (sprites and triangles clip before they get to `plot`)
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn plot_clipped<const F: u8, const T: u8>(&mut self, c: &Ctx, x: i32, y: i32, z: u32, rgba: [i32; 4], u: i32, v: i32, fog: i32) {
        if x < c.sc[0] || x > c.sc[1] || y < c.sc[2] || y > c.sc[3] || x < 0 || y < self.y0 || y >= self.y1 { return; }
        self.plot::<F, T>(c, x, y, z, rgba, u, v, fog);
    }

    fn draw_point<const F: u8, const T: u8>(&mut self, c: &Ctx, v: &Vertex) {
        let c = *c;
        let (u, t) = tex_coord(&c, v.s, v.t, v.q, v.u, v.v);
        self.plot_clipped::<F, T>(&c, (v.x + 8) >> 4, (v.y + 8) >> 4, v.z, v.rgba.map(|x| x as i32), u, t, v.f as i32);
    }

    fn draw_line<const F: u8, const T: u8>(&mut self, c: &Ctx, a: &Vertex, b: &Vertex) {
        let c = *c;
        let (x0, y0, x1, y1) = (a.x as f32 / 16.0, a.y as f32 / 16.0, b.x as f32 / 16.0, b.y as f32 / 16.0);
        let n = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as i32;
        for i in 0..n {
            let k = i as f32 / n as f32;
            let lerp = |p: f32, q: f32| p + (q - p) * k;
            let rgba = if c.iip { core::array::from_fn(|j| lerp(a.rgba[j] as f32, b.rgba[j] as f32) as i32) } else { b.rgba.map(|x| x as i32) };
            let z = lerp(a.z as f32, b.z as f32) as u32;
            let (u, t) = tex_coord(&c, lerp(a.s, b.s), lerp(a.t, b.t), lerp(a.q, b.q), lerp(a.u as f32, b.u as f32) as u32, lerp(a.v as f32, b.v as f32) as u32);
            self.plot_clipped::<F, T>(&c, lerp(x0, x1).floor() as i32, lerp(y0, y1).floor() as i32, z, rgba, u, t, lerp(a.f as f32, b.f as f32) as i32);
        }
    }

    /// Sprites: an axis-aligned rectangle; colour and Z from the second vertex,
    /// texture coordinates interpolated corner to corner
    fn draw_sprite<const F: u8, const T: u8>(&mut self, c: &Ctx, a: &Vertex, b: &Vertex, seq: bool) {
        let c = *c;
        let (mut p, mut q) = (*a, *b);
        if p.x > q.x { std::mem::swap(&mut p.x, &mut q.x); std::mem::swap(&mut p.u, &mut q.u); std::mem::swap(&mut p.s, &mut q.s); }
        if p.y > q.y { std::mem::swap(&mut p.y, &mut q.y); std::mem::swap(&mut p.v, &mut q.v); std::mem::swap(&mut p.t, &mut q.t); }
        let x0 = ((p.x + 15) >> 4).max(c.sc[0]).max(0);
        let x1 = ((q.x + 15) >> 4).min(c.sc[1] + 1);
        let y0 = ((p.y + 15) >> 4).max(c.sc[2]).max(0).max(self.y0);
        let y1 = ((q.y + 15) >> 4).min(c.sc[3] + 1).min(self.y1);
        if x0 >= x1 || y0 >= y1 { return; }
        // no texture, blending or test that can vary: every pixel gets the same value
        if T == T_NONE && !c.abe && !c.date && (!c.ate || c.atst == 1) && (!c.zte || c.ztst == 1) {
            return self.fill_sprite::<F>(&c, x0, x1, y0, y1, b);
        }
        let (w, h) = (((q.x - p.x) as f32).max(1.0), ((q.y - p.y) as f32).max(1.0));
        let rgba = b.rgba.map(|x| x as i32);
        let fog = b.f as i32;
        // everything that depends on the column alone, once per sprite: the frame's and
        // Z's address parts, and the texture's columns (S or U only varies across, T or V
        // only down: `tex_coord` splits) with their bilinear weight
        let n = (x1 - x0) as usize;
        let span = if seq { 1 } else { SPAN };
        let mut sp = self.sp.take().unwrap_or_else(|| Box::new(Span::new()));
        let fcols: Vec<(usize, u32)> = (x0..x1).map(|x| c.fsw.col(x as u32)).collect();
        let zcols: Vec<(usize, u32)> = if c.zte { (x0..x1).map(|x| c.zsw.col(x as u32)).collect() } else { Vec::new() };
        let tcols: Vec<TexCol> = if T != T_NONE {
            (x0..x1).map(|x| {
                let kx = ((x * 16 - p.x) as f32 / w).clamp(0.0, 1.0);
                let (s, uu) = (p.s + (q.s - p.s) * kx, p.u as f32 + (q.u as f32 - p.u as f32) * kx);
                let u = tex_coord1(&c, s, b.q, uu as u32, c.tw);
                TexCol::new(&c, u)
            }).collect()
        } else { Vec::new() };
        for y in y0..y1 {
            let fr = c.fsw.row(y as u32);
            let zr = c.zsw.row(y as u32);
            let trow = if T != T_NONE {
                let ky = ((y * 16 - p.y) as f32 / h).clamp(0.0, 1.0);
                let tt = p.t + (q.t - p.t) * ky;
                let vv = p.v as f32 + (q.v as f32 - p.v as f32) * ky;
                TexRow::new(&c, tex_coord1(&c, tt, b.q, vv as u32, c.th))
            } else { TexRow::default() };
            let mut i0 = 0;
            while i0 < n {
                let m = (n - i0).min(span).min(SPAN);
                for j in 0..m {
                    sp.fa[j] = c.fsw.at(fr, fcols[i0 + j]);
                    sp.za[j] = if c.zte { c.zsw.at(zr, zcols[i0 + j]) } else { 0 };
                    sp.zin[j] = b.z;
                }
                self.span_depth::<F>(&c, &mut sp, m);
                let rgba = pack4(rgba);
                for k in 0..sp.n.min(SPAN) {
                    sp.col[k] = rgba;
                    sp.fog[k] = fog;
                    if T != T_NONE { sp.tx[k] = self.sample_split::<T>(&c, &trow, &tcols[i0 + sp.idx[k] as usize]); }
                }
                self.span_shade::<F, T>(&c, &mut sp);
                i0 += m;
            }
        }
        self.sp = Some(sp);
    }

    /// A sprite whose pixels all come out the same (`draw_sprite`): the pipeline worked
    /// out once, then stores (pixel by pixel, frame then Z, as `shade`)
    fn fill_sprite<const F: u8>(&mut self, c: &Ctx, x0: i32, x1: i32, y0: i32, y1: i32, b: &Vertex) {
        let (fpsm, f16) = (fpsm_of::<F>(c), f16_of::<F>(c));
        let mut col = pack4(b.rgba.map(|x| x as i32));
        if c.fge { col = fog_px(col, b.f as i32, c.fogcol); }
        let a = if c.fba { col >> 24 | 0x80 } else { col >> 24 };
        let mut new = col & 0xFF_FFFF | a << 24;
        if f16 { new = pack16(new); }
        let (mask, wz, z) = (c.fmask, c.zte && !c.zmsk, b.z.min(c.zmax));
        for y in y0..y1 {
            let (fr, zr) = (c.fsw.row(y as u32), c.zsw.row(y as u32));
            for x in x0..x1 {
                let fa = c.fsw.at(fr, c.fsw.col_as(fpsm, x as u32));
                let out = if mask == 0 { new } else { (new & !mask) | (mem::read_at(self.vram, fpsm, fa) & mask) };
                mem::write_at(self.vram, fpsm, fa, out);
                if wz { mem::write_at(self.vram, c.zpsm, c.zsw.at(zr, c.zsw.col(x as u32)), z); }
            }
            self.pixels += (x1 - x0) as u64;
        }
    }

    /// Triangles: edge functions in exact integers on the 12.4 grid (top-left rule), one
    /// span per row; attributes from barycentric weights (w / area, as before)
    fn draw_triangle<const F: u8, const T: u8>(&mut self, c: &Ctx, a: &Vertex, b: &Vertex, v2: &Vertex, seq: bool) {
        let c = *c;
        let vs = [a, b, v2];
        let px: [i64; 3] = vs.map(|v| v.x as i64);
        let py: [i64; 3] = vs.map(|v| v.y as i64);
        let area = (px[1] - px[0]) * (py[2] - py[0]) - (px[2] - px[0]) * (py[1] - py[0]);
        if area == 0 { return; }
        let ceil16 = |v: i64| (v + 15).div_euclid(16);
        let floor16 = |v: i64| v.div_euclid(16);
        let minx = (ceil16(*px.iter().min().unwrap()) as i32).max(c.sc[0]).max(0);
        let maxx = (floor16(*px.iter().max().unwrap()) as i32).min(c.sc[1]);
        let miny = (ceil16(*py.iter().min().unwrap()) as i32).max(c.sc[2]).max(0).max(self.y0);
        let maxy = (floor16(*py.iter().max().unwrap()) as i32).min(c.sc[3]).min(self.y1 - 1);
        if minx > maxx || miny > maxy { return; }
        let sign: i64 = if area > 0 { 1 } else { -1 };
        let inv_area = 1.0 / (area * sign) as f64;
        // edge k (opposite vertex k) from vertex i to j: E = (xj-xi)(Y-yi) - (yj-yi)(X-xi)
        let ed = [(1usize, 2usize), (2, 0), (0, 1)];
        let owns = |i: usize, j: usize| {
            let (dx, dy) = ((px[j] - px[i]) * sign, (py[j] - py[i]) * sign);
            dy < 0 || (dy == 0 && dx > 0)
        };
        let tl = [owns(1, 2), owns(2, 0), owns(0, 1)];
        // per edge: value at (minx, y) and step per pixel in x (16 sub-units)
        let stepx: [i64; 3] = ed.map(|(i, j)| -(py[j] - py[i]) * 16 * sign);
        let at = |k: usize, x: i32, y: i32| -> i64 {
            let (i, j) = ed[k];
            ((px[j] - px[i]) * (y as i64 * 16 - py[i]) - (py[j] - py[i]) * (x as i64 * 16 - px[i])) * sign
        };
        let flat = v2.rgba.map(|x| x as i32);
        let fr: [[f64; 3]; 4] = std::array::from_fn(|k| vs.map(|v| v.rgba[k] as f64));
        let col4 = Mix4::new(&fr);
        let fz = vs.map(|v| v.z as f64);
        let (fs, ft, fq) = (vs.map(|v| v.s as f64), vs.map(|v| v.t as f64), vs.map(|v| v.q as f64));
        let stq = Stq::new(&fs, &ft, &c);
        let (fu, fv) = (vs.map(|v| v.u as f64), vs.map(|v| v.v as f64));
        let ff = vs.map(|v| v.f as f64);
        let span = if seq { 1 } else { SPAN };
        let mut sp = self.sp.take().unwrap_or_else(|| Box::new(Span::new()));
        let mut ls = [[0f64; 2]; SPAN];
        // (a bilinear triangle keeps the texel squares it fetched: neighbours often share one)
        let cached = T != T_NONE && c.linear && tex_cache_on();
        let mut tc = TexCache::new();
        for y in miny..=maxy {
            let fr = c.fsw.row(y as u32);
            let zr = c.zsw.row(y as u32);
            let w0 = [at(0, minx, y), at(1, minx, y), at(2, minx, y)];
            // the row's span from the edge equations: pixel n (from minx) is inside edge k
            // when w0 + n * step > 0 (>= 0 on a top / left edge)
            let (mut lo, mut hi) = (0i64, (maxx - minx) as i64);
            for k in 0..3 {
                let (w, st) = (w0[k], stepx[k]);
                let need = if tl[k] { 0 } else { 1 };            // w + n st >= need
                if st > 0 {
                    lo = lo.max((need - w + st - 1).div_euclid(st));
                } else if st < 0 {
                    hi = hi.min((w - need).div_euclid(-st));
                } else if w < need {
                    hi = -1;
                }
            }
            if lo > hi { continue; }
            // in spans: Z (and the weights) for every pixel, the rest for those that pass
            let mut i0 = lo;
            while i0 <= hi {
                let m = ((hi - i0 + 1) as usize).min(span).min(SPAN);
                let x0 = minx + i0 as i32;
                for j in 0..m {
                    let n = i0 + j as i64;
                    let w = [w0[0] + n * stepx[0], w0[1] + n * stepx[1], w0[2] + n * stepx[2]];
                    let l = w.map(|e| e as f64 * inv_area);
                    // relative to vertex 0, so an attribute equal at all three vertices comes out
                    // exactly (Persona 3's text: the second pass needs Z >= the first pass's FFFF)
                    let mix = |f: &[f64; 3]| f[0] + l[1] * (f[1] - f[0]) + l[2] * (f[2] - f[0]);
                    let x = (x0 + j as i32) as u32;
                    sp.fa[j] = c.fsw.at(fr, c.fsw.col_as(fpsm_of::<F>(&c), x));
                    sp.za[j] = if c.zte { c.zsw.at(zr, c.zsw.col(x)) } else { 0 };
                    sp.zin[j] = mix(&fz).max(0.0) as u32;
                    ls[j] = [l[1], l[2]];
                }
                // the Z test first: a hidden pixel needs no colour or texture
                self.span_depth::<F>(&c, &mut sp, m);
                for k in 0..sp.n.min(SPAN) {
                    let [l1, l2] = ls[sp.idx[k] as usize];
                    let mix = |f: &[f64; 3]| f[0] + l1 * (f[1] - f[0]) + l2 * (f[2] - f[0]);
                    sp.col[k] = pack4(if c.iip { col4.at(l1, l2) } else { flat });
                    // (only the coordinates the texture uses: UV or STQ)
                    if T != T_NONE {
                        let (u, t) = if c.fst { (mix(&fu) as u32 as i32, mix(&fv) as u32 as i32) } else { stq.at(l1, l2, mix(&fq) as f32) };
                        sp.tx[k] = if cached { self.sample32_cached::<T>(&c, u, t, &mut tc) } else { self.sample32::<T>(&c, u, t) };
                    }
                    sp.fog[k] = if c.fge { mix(&ff) as i32 } else { 0 };
                }
                self.span_shade::<F, T>(&c, &mut sp);
                i0 += m as i64;
            }
        }
        self.sp = Some(sp);
    }

    // ------------------------------------------------------------------ textures

    /// A texel as RGBA8 packed in a word (R in the low byte), at its address (texel
    /// coordinates already wrapped)
    #[inline(always)]
    fn fetch_at<const T: u8>(&self, c: &Ctx, a: usize) -> u32 {
        let psm = tpsm_of::<T>(c);
        // SAFETY: `tex` is VRAM or the snapshot, both VRAM_SIZE bytes, alive for the job
        let tex: &[u8; mem::VRAM_SIZE] = unsafe { &*(self.tex as *const [u8; mem::VRAM_SIZE]) };
        let raw = mem::read_at(tex, psm, a);
        let conv16 = |p: u32| {
            let e = |x: u32| (x << 3) | (x >> 2);
            let a = if p & 0x8000 != 0 { c.ta1 } else if c.aem && p & 0x7FFF == 0 { 0 } else { c.ta0 };
            e(p & 31) | e(p >> 5 & 31) << 8 | e(p >> 10 & 31) << 16 | (a as u32) << 24
        };
        match psm {
            PSMCT32 | PSMZ32 => raw,
            PSMCT24 | PSMZ24 => {
                let a = if c.aem && raw & 0xFF_FFFF == 0 { 0 } else { c.ta0 };
                raw & 0xFF_FFFF | (a as u32) << 24
            }
            PSMT8 | PSMT4 | PSMT8H | PSMT4HL | PSMT4HH => {
                let e = self.clut[((c.clut_base + raw) & 511) as usize];
                if c.cpsm == 0 { e } else { conv16(e) }
            }
            PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => conv16(raw),
            // undefined formats (FFX's pause screen uses 9) read as PSMCT32, as PCSX2 has it
            _ => raw,
        }
    }

    /// The texture's colour at (u, v) in 1/16 texels: point sampled, or bilinear (a
    /// neighbour with weight 0 isn't fetched: 1:1 sprites land on texel centres)
    #[inline(always)]
    fn sample<const T: u8>(&self, c: &Ctx, u: i32, v: i32) -> [i32; 4] {
        let p = self.sample32::<T>(c, u, v);
        [(p & 255) as i32, (p >> 8 & 255) as i32, (p >> 16 & 255) as i32, (p >> 24) as i32]
    }

    /// `sample` as RGBA8 (texel addresses from row and column parts: `Swz`)
    #[inline(always)]
    fn sample32<const T: u8>(&self, c: &Ctx, u: i32, v: i32) -> u32 {
        let psm = tpsm_of::<T>(c);
        let (row, col) = (|v: u32| c.tsw.row_as(psm, v), |u: u32| c.tsw.col_as(psm, u));
        let at = |r: (usize, u32), k: (usize, u32)| self.fetch_at::<T>(c, c.tsw.at_as(psm, r, k));
        if !c.linear { return at(row(c.wv.at(v >> 4)), col(c.wu.at(u >> 4))); }
        let (u, v) = (u - 8, v - 8);
        let (iu, iv, fu, fv) = (u >> 4, v >> 4, u & 15, v & 15);
        let (k0, r0) = (col(c.wu.at(iu)), row(c.wv.at(iv)));
        let a = at(r0, k0);
        let (b, k1) = if fu != 0 { let k1 = col(c.wu.at(iu + 1)); (at(r0, k1), k1) } else { (a, k0) };
        let (d, e) = if fv != 0 {
            let r1 = row(c.wv.at(iv + 1));
            let d = at(r1, k0);
            (d, if fu != 0 { at(r1, k1) } else { d })
        } else { (a, b) };
        bilerp(a, b, d, e, fu, fv)
    }

    /// `sample32` (bilinear) through a primitive's cache of texel squares: a square is
    /// fetched whole, its four texels whatever the weights (one with weight 0 changes nothing)
    #[inline(always)]
    fn sample32_cached<const T: u8>(&self, c: &Ctx, u: i32, v: i32, tc: &mut TexCache) -> u32 {
        let psm = tpsm_of::<T>(c);
        let (u, v) = (u - 8, v - 8);
        let (iu, iv, fu, fv) = (u >> 4, v >> 4, u & 15, v & 15);
        let e = &mut tc.e[((iu & 7) | (iv & 7) << 3) as usize];
        if e.k != (iu, iv) {
            let (row, col) = (|v: u32| c.tsw.row_as(psm, v), |u: u32| c.tsw.col_as(psm, u));
            let at = |r: (usize, u32), k: (usize, u32)| self.fetch_at::<T>(c, c.tsw.at_as(psm, r, k));
            let (k0, k1) = (col(c.wu.at(iu)), col(c.wu.at(iu + 1)));
            let (r0, r1) = (row(c.wv.at(iv)), row(c.wv.at(iv + 1)));
            *e = TexSquare { k: (iu, iv), t: [at(r0, k0), at(r0, k1), at(r1, k0), at(r1, k1)] };
        }
        bilerp(e.t[0], e.t[1], e.t[2], e.t[3], fu, fv)
    }

    /// `sample` with the row and column parts worked out ahead (sprites)
    #[inline(always)]
    fn sample_split<const T: u8>(&self, c: &Ctx, r: &TexRow, k: &TexCol) -> u32 {
        let psm = tpsm_of::<T>(c);
        let at = |r: (usize, u32), k: (usize, u32)| self.fetch_at::<T>(c, c.tsw.at_as(psm, r, k));
        if !c.linear { return at(r.v0, k.u0); }
        let a = at(r.v0, k.u0);
        let b = if k.fu != 0 { at(r.v0, k.u1) } else { a };
        let (d, e) = if r.fv != 0 {
            let d = at(r.v1, k.u0);
            (d, if k.fu != 0 { at(r.v1, k.u1) } else { d })
        } else { (a, b) };
        bilerp(a, b, d, e, k.fu, r.fv)
    }

    // ------------------------------------------------------------------ the pixel pipeline

    /// `depth` for a span's pixels (`fa`, `za`, `zin` for 0..n): those that pass go to the
    /// front (`n`, `idx`, `fa`, `za`, `dst`, `z`)
    fn span_depth<const F: u8>(&self, c: &Ctx, sp: &mut Span, n: usize) {
        let zt = c.zte && c.ztst != 1;
        if zt && c.ztst == 0 { sp.n = 0; return; }
        // (the frame's pixel is only needed for blending, FBMSK or the destination alpha test)
        let need = c.abe || c.fmask != 0 || (c.ate && c.afail == 3) || c.date;
        match (c.date, zt, need) {
            (false, false, false) => self.span_depth_k::<F, false, false, false, Z_ANY>(c, sp, n),
            (false, false, true) => self.span_depth_k::<F, false, false, true, Z_ANY>(c, sp, n),
            (true, false, _) => self.span_depth_k::<F, true, false, true, Z_ANY>(c, sp, n),
            (date, true, need) => match (date, need, c.zpsm) {
                (false, false, PSMZ32) => self.span_depth_k::<F, false, true, false, Z_32>(c, sp, n),
                (false, true, PSMZ32) => self.span_depth_k::<F, false, true, true, Z_32>(c, sp, n),
                (false, false, PSMZ24) => self.span_depth_k::<F, false, true, false, Z_24>(c, sp, n),
                (false, true, PSMZ24) => self.span_depth_k::<F, false, true, true, Z_24>(c, sp, n),
                (false, false, PSMZ16) => self.span_depth_k::<F, false, true, false, Z_16>(c, sp, n),
                (false, true, PSMZ16) => self.span_depth_k::<F, false, true, true, Z_16>(c, sp, n),
                (false, false, PSMZ16S) => self.span_depth_k::<F, false, true, false, Z_16S>(c, sp, n),
                (false, true, PSMZ16S) => self.span_depth_k::<F, false, true, true, Z_16S>(c, sp, n),
                (false, _, _) => self.span_depth_k::<F, false, true, true, Z_ANY>(c, sp, n),
                (true, _, _) => self.span_depth_k::<F, true, true, true, Z_ANY>(c, sp, n),
            },
        }
    }

    #[inline(always)]
    fn span_depth_k<const F: u8, const DATE: bool, const ZT: bool, const NEED: bool, const Z: u8>(&self, c: &Ctx, sp: &mut Span, n: usize) {
        let (fpsm, zpsm) = (fpsm_of::<F>(c), zpsm_of::<Z>(c));
        if !DATE && !ZT {
            // (every pixel passes: nothing moves)
            for i in 0..n.min(SPAN) {
                sp.idx[i] = i as u16;
                sp.dst[i] = if NEED { mem::read_at(self.vram, fpsm, sp.fa[i]) } else { 0 };
                sp.z[i] = sp.zin[i].min(c.zmax);
            }
            sp.n = n;
            return;
        }
        let mut k = 0;
        for i in 0..n.min(SPAN) {
            let (fa, za) = (sp.fa[i], sp.za[i]);
            let mut dst = 0;
            if DATE {
                dst = mem::read_at(self.vram, fpsm, fa);
                let bit = if f16_of::<F>(c) { dst >> 15 & 1 } else { dst >> 31 & 1 };
                if bit != c.datm { continue; }
            }
            let z = sp.zin[i].min(c.zmax);
            if ZT {
                let old = mem::read_at(self.vram, zpsm, za);
                let pass = if c.ztst == 2 { z >= old } else { z > old };
                if !pass { continue; }
            }
            if NEED && !DATE { dst = mem::read_at(self.vram, fpsm, fa); }
            sp.idx[k] = i as u16;
            sp.fa[k] = fa;
            sp.za[k] = za;
            sp.dst[k] = dst;
            sp.z[k] = z;
            k += 1;
        }
        sp.n = k;
    }

    /// `shade` for the pixels `span_depth` kept (`col`: their colour, `tx`: texel, `fog`),
    /// a stage at a time
    fn span_shade<const F: u8, const T: u8>(&mut self, c: &Ctx, sp: &mut Span) {
        let n = sp.n.min(SPAN);
        if n == 0 { return; }
        if T != T_NONE {
            match (c.tfx, c.tcc) {
                (0, false) => tfx_span::<0, false>(sp),
                (0, true) => tfx_span::<0, true>(sp),
                (1, false) => tfx_span::<1, false>(sp),
                (1, true) => tfx_span::<1, true>(sp),
                (2, false) => tfx_span::<2, false>(sp),
                (2, true) => tfx_span::<2, true>(sp),
                (_, false) => tfx_span::<3, false>(sp),
                (_, true) => tfx_span::<3, true>(sp),
            }
        }
        if c.fge {
            for k in 0..n { sp.col[k] = fog_px(sp.col[k], sp.fog[k], c.fogcol); }
        }
        // alpha test: what each pixel writes (1 frame, 2 Z, 4 the frame's alpha kept)
        let all = 1 | if c.zmsk || !c.zte { 0 } else { 2 };
        sp.flags[..n].fill(all);
        if c.ate {
            let fail = match c.afail { 0 => 0, 1 => all & 1, 2 => all & 2, _ => 1 | 4 };
            let aref = c.aref;
            match c.atst {
                0 => sp.flags[..n].fill(fail),
                1 => {}
                2 => atest_span(sp, fail, |a| a < aref),
                3 => atest_span(sp, fail, |a| a <= aref),
                4 => atest_span(sp, fail, |a| a == aref),
                5 => atest_span(sp, fail, |a| a >= aref),
                6 => atest_span(sp, fail, |a| a > aref),
                _ => atest_span(sp, fail, |a| a != aref),
            }
        }
        match c.zpsm {
            _ if all & 2 == 0 => self.span_out::<F, Z_ANY>(c, sp),
            PSMZ32 => self.span_out::<F, Z_32>(c, sp),
            PSMZ24 => self.span_out::<F, Z_24>(c, sp),
            PSMZ16 => self.span_out::<F, Z_16>(c, sp),
            PSMZ16S => self.span_out::<F, Z_16S>(c, sp),
            _ => self.span_out::<F, Z_ANY>(c, sp),
        }
    }

    /// Blending, clamping and the writes
    #[inline(always)]
    fn span_out<const F: u8, const Z: u8>(&mut self, c: &Ctx, sp: &Span) {
        let (fpsm, f16, zpsm) = (fpsm_of::<F>(c), f16_of::<F>(c), zpsm_of::<Z>(c));
        let sel = BlendSel::new(c.asel);
        let mut px = 0;
        // (32 / 24-bit frames: blended four pixels at a time first)
        let mut rgbv = [0u32; SPAN];
        let vec = cfg!(target_arch = "x86_64") && c.abe && matches!(F, F_32 | F_24) && span4_on();
        #[cfg(target_arch = "x86_64")]
        if vec {
            let (n, mut k) = (sp.n.min(SPAN), 0);
            while k < n {
                // SAFETY: k + 4 <= SPAN; unaligned loads / stores of the span's arrays
                unsafe {
                    use std::arch::x86_64::*;
                    let col = _mm_loadu_si128(sp.col.as_ptr().add(k) as *const __m128i);
                    let dst = _mm_loadu_si128(sp.dst.as_ptr().add(k) as *const __m128i);
                    let sa = _mm_srli_epi32(col, 24);
                    let cc = match c.csel { 0 => sa, 1 => if F == F_32 { _mm_srli_epi32(dst, 24) } else { _mm_set1_epi32(0x80) }, _ => _mm_set1_epi32(c.fix) };
                    let b = blend4(col, dst, cc, &sel, c.clamp_col);
                    // (PABE: a source alpha under 80 isn't blended)
                    let keep = if c.pabe { _mm_cmplt_epi32(sa, _mm_set1_epi32(0x80)) } else { _mm_setzero_si128() };
                    let r = _mm_or_si128(_mm_and_si128(keep, col), _mm_andnot_si128(keep, b));
                    _mm_storeu_si128(rgbv.as_mut_ptr().add(k) as *mut __m128i, r);
                }
                k += 4;
            }
        }
        for k in 0..sp.n.min(SPAN) {
            let f = sp.flags[k];
            if f & 3 == 0 { continue; }
            let (dst, col) = (sp.dst[k], sp.col[k]);
            let sa = col >> 24;
            let rgb = if vec { rgbv[k] } else if c.abe && !(c.pabe && sa < 0x80) {
                let (cd, da) = match F {
                    F_32 => (dst, dst >> 24),
                    F_24 => (dst, 0x80),
                    _ => { let (drgb, da) = to_rgba(dst, fpsm); (drgb[0] as u32 | (drgb[1] as u32) << 8 | (drgb[2] as u32) << 16, da as u32) }
                };
                let cc = match c.csel { 0 => sa as i32, 1 => da as i32, _ => c.fix };
                blend_px(col, cd, cc, &sel, c.clamp_col)
            } else { col };
            let a = if c.fba { sa | 0x80 } else { sa };
            if f & 1 != 0 {
                let mut new = rgb & 0xFF_FFFF | a << 24;
                if f16 { new = pack16(new); }
                let mask = if f & 4 != 0 { c.fmask_keep_a } else { c.fmask };
                mem::write_at(self.vram, fpsm, sp.fa[k], (new & !mask) | (dst & mask));
                px += 1;
            }
            if f & 2 != 0 { mem::write_at(self.vram, zpsm, sp.za[k], sp.z[k]); }
        }
        self.pixels += px;
    }

    /// One pixel through the pipeline (inside the scissor and this thread's rows)
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn plot<const F: u8, const T: u8>(&mut self, c: &Ctx, x: i32, y: i32, z: u32, rgba: [i32; 4], u: i32, v: i32, fog: i32) {
        let (xu, yu) = (x as u32, y as u32);
        let fa = mem::addr(fpsm_of::<F>(c), xu, yu, c.fbp, c.fbw);
        let za = if c.zte { mem::addr(c.zpsm, xu, yu, c.zbp, c.fbw) } else { 0 };
        if let Some((dst, z)) = self.depth_at::<F>(c, fa, za, z) {
            let tx = if T != T_NONE { self.sample::<T>(c, u, v) } else { [0; 4] };
            self.shade_at::<F, T>(c, fa, za, z, dst, rgba, tx, fog);
        }
    }

    /// The tests that only throw a pixel away, before its colour is worked out: the
    /// destination alpha test and the Z test (a pixel failing either writes nothing,
    /// whatever the alpha test says, so they can go first). The frame's pixel and the
    /// clamped Z if it passes
    #[inline(always)]
    fn depth_at<const F: u8>(&self, c: &Ctx, fa: usize, za: usize, z: u32) -> Option<(u32, u32)> {
        let read_dst = || mem::read_at(self.vram, fpsm_of::<F>(c), fa);
        let dst = if c.date {
            let dst = read_dst();
            let bit = if f16_of::<F>(c) { dst >> 15 & 1 } else { dst >> 31 & 1 };
            if bit != c.datm { return None; }
            Some(dst)
        } else { None };
        let z = z.min(c.zmax);
        if c.zte && c.ztst != 1 {
            if c.ztst == 0 { return None; }
            let old = mem::read_at(self.vram, c.zpsm, za);
            let pass = if c.ztst == 2 { z >= old } else { z > old };
            if !pass { return None; }
        }
        Some((dst.unwrap_or_else(read_dst), z))
    }

    /// The rest of the pipeline for a pixel that passed `depth`
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn shade_at<const F: u8, const T: u8>(&mut self, c: &Ctx, fa: usize, za: usize, z: u32, dst: u32, rgba: [i32; 4], tx: [i32; 4], fog: i32) {
        let (fpsm, f16) = (fpsm_of::<F>(c), f16_of::<F>(c));
        // texture function (`tx`: the texel, sampled by the caller)
        let mut col = rgba;
        if T != T_NONE {
            let tcc = c.tcc;
            let m = |t: i32, f: i32| ((t * f) >> 7).min(255);
            col = match c.tfx {
                0 => [m(tx[0], rgba[0]), m(tx[1], rgba[1]), m(tx[2], rgba[2]), if tcc { m(tx[3], rgba[3]) } else { rgba[3] }],
                1 => [tx[0], tx[1], tx[2], if tcc { tx[3] } else { rgba[3] }],
                2 => {
                    let a = rgba[3];
                    [(m(tx[0], rgba[0]) + a).min(255), (m(tx[1], rgba[1]) + a).min(255), (m(tx[2], rgba[2]) + a).min(255),
                        if tcc { (tx[3] + a).min(255) } else { a }]
                }
                _ => {
                    let a = rgba[3];
                    [(m(tx[0], rgba[0]) + a).min(255), (m(tx[1], rgba[1]) + a).min(255), (m(tx[2], rgba[2]) + a).min(255),
                        if tcc { tx[3] } else { a }]
                }
            };
        }
        if c.fge {
            for k in 0..3 { col[k] = (fog * col[k] + (255 - fog) * c.fogcol[k]) >> 8; }
        }
        // alpha test
        let mut write_fb = true;
        let mut write_z = !c.zmsk;
        let mut keep_alpha = false;
        if c.ate {
            let (a, aref) = (col[3], c.aref);
            let pass = match c.atst { 0 => false, 1 => true, 2 => a < aref, 3 => a <= aref, 4 => a == aref, 5 => a >= aref, 6 => a > aref, _ => a != aref };
            if !pass {
                match c.afail {
                    0 => return,
                    1 => write_z = false,
                    2 => write_fb = false,
                    _ => { write_z = false; keep_alpha = true; }
                }
            }
        }
        // (destination alpha and Z tests: done in `depth`)
        // blending
        if c.abe && !(c.pabe && col[3] < 0x80) {
            let (drgb, da) = to_rgba(dst, fpsm);
            // A, B, D: source, destination or 0 (3 is reserved: 0 too)
            let ops = [[col[0], col[1], col[2]], [drgb[0] as i32, drgb[1] as i32, drgb[2] as i32], [0; 3], [0; 3]];
            let (oa, ob, od) = (ops[(c.asel[0] & 3) as usize], ops[(c.asel[1] & 3) as usize], ops[(c.asel[2] & 3) as usize]);
            let cc = match c.csel { 0 => col[3], 1 => da as i32, _ => c.fix };
            for k in 0..3 { col[k] = (((oa[k] - ob[k]) * cc) >> 7) + od[k]; }
        }
        for k in 0..3 { col[k] = if c.clamp_col { col[k].clamp(0, 255) } else { col[k] & 255 }; }
        let mut a = col[3].clamp(0, 255) as u32;
        if c.fba { a |= 0x80; }
        if write_fb {
            let mut new = col[0] as u32 | (col[1] as u32) << 8 | (col[2] as u32) << 16 | a << 24;
            if f16 { new = pack16(new); }
            let mask = if keep_alpha { c.fmask_keep_a } else { c.fmask };
            let out = (new & !mask) | (dst & mask);
            mem::write_at(self.vram, fpsm, fa, out);
            self.pixels += 1;
        }
        if write_z && c.zte {
            mem::write_at(self.vram, c.zpsm, za, z);
        }
    }
}

/// The four colour channels of a triangle, interpolated two at a time with SSE2: the same
/// f64 operations, in the same order, as `f0 + l1 (f1 - f0) + l2 (f2 - f0)` per channel
struct Mix4 { f0: [f64; 4], d1: [f64; 4], d2: [f64; 4] }

impl Mix4 {
    fn new(f: &[[f64; 3]; 4]) -> Self {
        Mix4 { f0: f.map(|c| c[0]), d1: f.map(|c| c[1] - c[0]), d2: f.map(|c| c[2] - c[0]) }
    }
    /// (value + 0.5) truncated (the values stay within 0..=255: no saturation needed)
    #[inline(always)]
    fn at(&self, l1: f64, l2: f64) -> [i32; 4] {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use std::arch::x86_64::*;
            let (a, b) = (_mm_set1_pd(l1), _mm_set1_pd(l2));
            let h = _mm_set1_pd(0.5);
            let one = |k: usize| {
                let f0 = _mm_loadu_pd(self.f0.as_ptr().add(k));
                let d1 = _mm_loadu_pd(self.d1.as_ptr().add(k));
                let d2 = _mm_loadu_pd(self.d2.as_ptr().add(k));
                let v = _mm_add_pd(_mm_add_pd(f0, _mm_mul_pd(a, d1)), _mm_mul_pd(b, d2));
                _mm_cvttpd_epi32(_mm_add_pd(v, h))
            };
            let (lo, hi) = (one(0), one(2));
            let mut r = [0i32; 4];
            _mm_storel_epi64(r.as_mut_ptr() as *mut __m128i, lo);
            _mm_storel_epi64(r.as_mut_ptr().add(2) as *mut __m128i, hi);
            r
        }
        #[cfg(not(target_arch = "x86_64"))]
        std::array::from_fn(|k| (self.f0[k] + l1 * self.d1[k] + l2 * self.d2[k] + 0.5) as i32)
    }
}

/// A triangle's S and T interpolated together with SSE2, then divided by Q: the same
/// operations as `tex_coord(mix(s) as f32, mix(t) as f32, q)` (lanes out of i32 range
/// take the scalar `ffloor`, which saturates)
struct Stq { f0: [f64; 2], d1: [f64; 2], d2: [f64; 2], scale: [f32; 4], tme: bool }

impl Stq {
    fn new(s: &[f64; 3], t: &[f64; 3], c: &Ctx) -> Self {
        Stq { f0: [s[0], t[0]], d1: [s[1] - s[0], t[1] - t[0]], d2: [s[2] - s[0], t[2] - t[0]],
            scale: [(c.tw * 16) as f32, (c.th * 16) as f32, 1.0, 1.0], tme: c.tme }
    }
    #[inline(always)]
    fn at(&self, l1: f64, l2: f64, q: f32) -> (i32, i32) {
        if !self.tme { return (0, 0); }
        let q = if q == 0.0 { 1.0 } else { q };
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use std::arch::x86_64::*;
            let f0 = _mm_loadu_pd(self.f0.as_ptr());
            let d1 = _mm_loadu_pd(self.d1.as_ptr());
            let d2 = _mm_loadu_pd(self.d2.as_ptr());
            let v = _mm_add_pd(_mm_add_pd(f0, _mm_mul_pd(_mm_set1_pd(l1), d1)), _mm_mul_pd(_mm_set1_pd(l2), d2));
            // lanes 2-3: 0 / q * 1 (harmless)
            let r = _mm_mul_ps(_mm_div_ps(_mm_cvtpd_ps(v), _mm_set1_ps(q)), _mm_loadu_ps(self.scale.as_ptr()));
            let abs = _mm_andnot_ps(_mm_set1_ps(-0.0), r);
            let ok = _mm_movemask_ps(_mm_cmplt_ps(abs, _mm_set1_ps(2147483648.0))) & 3 == 3;
            if ok {
                let t = _mm_cvttps_epi32(r);
                let fix = _mm_castps_si128(_mm_cmpgt_ps(_mm_cvtepi32_ps(t), r));
                let t = _mm_add_epi32(t, fix);
                let mut o = [0i32; 4];
                _mm_storeu_si128(o.as_mut_ptr() as *mut __m128i, t);
                return (o[0], o[1]);
            }
            let mut o = [0f32; 4];
            _mm_storeu_ps(o.as_mut_ptr(), r);
            (ffloor(o[0]), ffloor(o[1]))
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let (s, t) = ((self.f0[0] + l1 * self.d1[0] + l2 * self.d2[0]) as f32, (self.f0[1] + l1 * self.d1[1] + l2 * self.d2[1]) as f32);
            (ffloor(s / q * self.scale[0]), ffloor(t / q * self.scale[1]))
        }
    }
}

/// Four texels (RGBA8 words: top-left, top-right, bottom-left, bottom-right) mixed with
/// weights out of 16: ((a (16 - fu) + b fu) (16 - fv) + (d (16 - fu) + e fu) fv) >> 8
#[inline(always)]
fn bilerp(a: u32, b: u32, d: u32, e: u32, fu: i32, fv: i32) -> u32 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let z = _mm_setzero_si128();
        // two texels a register (8 lanes of 16 bits), the weights to match
        let two = |p: u32, q: u32| _mm_unpacklo_epi8(_mm_cvtsi64_si128((p as u64 | (q as u64) << 32) as i64), z);
        let wt = |f: i32| _mm_unpacklo_epi64(_mm_set1_epi16((16 - f) as i16), _mm_set1_epi16(f as i16));
        let hsum = |v: __m128i| _mm_add_epi16(v, _mm_unpackhi_epi64(v, v));
        let wu = wt(fu);
        let top = hsum(_mm_mullo_epi16(two(a, b), wu));
        let bot = hsum(_mm_mullo_epi16(two(d, e), wu));
        let m = hsum(_mm_mullo_epi16(_mm_unpacklo_epi64(top, bot), wt(fv)));
        let r = _mm_srli_epi16(m, 8);
        _mm_cvtsi128_si32(_mm_packus_epi16(r, z)) as u32
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let spread = |p: u32| { let p = p as u64; (p & 0xFF) | (p & 0xFF00) << 8 | (p & 0xFF_0000) << 16 | (p & 0xFF00_0000) << 24 };
        let (fu, fv) = (fu as u64, fv as u64);
        let top = spread(a) * (16 - fu) + spread(b) * fu;
        let bot = spread(d) * (16 - fu) + spread(e) * fu;
        let r = (top * (16 - fv) + bot * fv) >> 8;
        (r & 0xFF | (r >> 16 & 0xFF) << 8 | (r >> 32 & 0xFF) << 16 | (r >> 48 & 0xFF) << 24) as u32
    }
}

/// floor() without the library call (the default x86-64 target has no SSE4.1 round)
#[inline]
fn ffloor(v: f32) -> i32 { let t = v as i32; if (t as f32) > v { t - 1 } else { t } }

/// One texel coordinate of `tex_coord` (S or T with its size, or U or V): they don't mix
#[inline]
fn tex_coord1(c: &Ctx, s: f32, q: f32, u: u32, size: u32) -> i32 {
    if !c.tme { return 0; }
    if c.fst { u as i32 } else {
        let q = if q == 0.0 { 1.0 } else { q };
        ffloor(s / q * (size * 16) as f32)
    }
}

/// A sprite column's texture part for `sample_split`: the wrapped texel columns' address
/// parts and the bilinear weight (point sampling: `u0` only)
#[derive(Clone, Copy, Default)]
struct TexCol { u0: (usize, u32), u1: (usize, u32), fu: i32 }

impl TexCol {
    fn new(c: &Ctx, u: i32) -> Self {
        if !c.linear { let k = c.tsw.col(c.wu.at(u >> 4)); return TexCol { u0: k, u1: k, fu: 0 }; }
        let u = u - 8;
        let (iu, fu) = (u >> 4, u & 15);
        let u0 = c.wu.at(iu);
        let u1 = if fu != 0 { c.wu.at(iu + 1) } else { u0 };
        TexCol { u0: c.tsw.col(u0), u1: c.tsw.col(u1), fu }
    }
}

/// A sprite row's texture part likewise
#[derive(Clone, Copy, Default)]
struct TexRow { v0: (usize, u32), v1: (usize, u32), fv: i32 }

impl TexRow {
    fn new(c: &Ctx, v: i32) -> Self {
        if !c.linear { let r = c.tsw.row(c.wv.at(v >> 4)); return TexRow { v0: r, v1: r, fv: 0 }; }
        let v = v - 8;
        let (iv, fv) = (v >> 4, v & 15);
        let v0 = c.wv.at(iv);
        let v1 = if fv != 0 { c.wv.at(iv + 1) } else { v0 };
        TexRow { v0: c.tsw.row(v0), v1: c.tsw.row(v1), fv }
    }
}

/// Texel coordinates in 1/16 texels: STQ (perspective, normalised to the texture size)
/// or UV (FST, already 12.4)
#[inline]
fn tex_coord(c: &Ctx, s: f32, t: f32, q: f32, u: u32, v: u32) -> (i32, i32) {
    if !c.tme { return (0, 0); }
    if c.fst {
        (u as i32, v as i32)
    } else {
        let q = if q == 0.0 { 1.0 } else { q };
        (ffloor(s / q * (c.tw * 16) as f32), ffloor(t / q * (c.th * 16) as f32))
    }
}

/// PS2_GS_EXACT_BOUNDS=0: a primitive's batch bounds widened by a pixel each way (old)
fn exact_bounds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_GS_EXACT_BOUNDS").map_or(true, |v| v != "0"))
}


#[cfg(test)]
mod page_tests {
    use super::*;

    fn set(p: &Pages) -> Vec<usize> { (0..512).filter(|&n| p.0[n >> 6] >> (n & 63) & 1 != 0).collect() }

    /// 0495: a rectangle's pages: 8-bit pages are 128 wide (BW 8 = 4 pages a row), columns
    /// past the width go on in the next page row, a base inside a page reaches the next
    #[test]
    fn rectangle_pages_follow_the_gs_page_grid() {
        // CT32 (64 x 32 pages), BW 4: columns 48..80 of rows 0..63 = page columns 0-1, rows 0-1
        assert_eq!(set(&pages_rect(0, 4, 64, 32, 48, 80, 0, 63)), vec![0, 1, 4, 5]);
        // T8 (128 x 64), BW 8 = 4 pages a row: column 300 is page column 2, row 70 page row 1
        assert_eq!(set(&pages_rect(32 * 10, 8, 128, 64, 300, 300, 70, 70)), vec![10 + 4 + 2]);
        // past the width (BW 1, CT32): column 64 is the next page row's first page
        assert_eq!(set(&pages_rect(0, 1, 64, 32, 64, 64, 0, 0)), vec![1]);
        // a base 19 blocks into page 460 (bg6's T8 texture at 3993) also reaches page 461
        assert_eq!(set(&pages_rect(0x3993, 8, 128, 64, 0, 0, 0, 0)), vec![460, 461]);
    }

    /// 0495: the rows any texel can be on reach past TH with a region clamp, and on by
    /// whole page rows when columns pass the buffer's width
    #[test]
    fn texture_reach_covers_regions_and_wide_columns() {
        let plain = |size: u32| Wrap::new(0, size, 0, 0);
        // TH 16, rows clamped to the region 0..56 (Iron Man)
        assert_eq!(tex_rows_reach(64, 16, 1, PSMCT32, &plain(64), &Wrap::new(2, 16, 0, 56)), (0, 56));
        // TBW 0 (one 64-wide page), TW 1024, Z16 (64 x 64 pages): columns up to 1023 = 15 page rows on
        assert_eq!(tex_rows_reach(1024, 16, 0, PSMZ16, &plain(1024), &plain(16)), (0, 15 + 15 * 64));
        // inside the width: TH - 1
        assert_eq!(tex_rows_reach(256, 128, 4, PSMCT32, &plain(256), &plain(128)), (0, 127));
    }

    /// The four-pixel texture function and blend give `tfx_px` / `blend_px` for every lane
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn four_pixel_stages_match_one_pixel() {
        use std::arch::x86_64::*;
        let mut r = 0x1234_5678_9ABC_DEF1u64;
        let mut rnd = || { r ^= r << 13; r ^= r >> 7; r ^= r << 17; r as u32 };
        // edge-heavy values: 0, 1, 7F, 80, 81, FF bytes mixed with random ones
        let edges = [0u32, 1, 0x7F, 0x80, 0x81, 0xFE, 0xFF];
        let mut word = |rnd: &mut dyn FnMut() -> u32| (0..4).fold(0u32, |w, k| { let b = if rnd() & 1 == 0 { edges[(rnd() % 7) as usize] } else { rnd() & 255 }; w | b << (8 * k) });
        let ld = |a: &[u32; 4]| unsafe { _mm_loadu_si128(a.as_ptr() as *const __m128i) };
        let st = |v: __m128i| { let mut a = [0u32; 4]; unsafe { _mm_storeu_si128(a.as_mut_ptr() as *mut __m128i, v) }; a };
        for _ in 0..20_000 {
            let t: [u32; 4] = std::array::from_fn(|_| word(&mut rnd));
            let f: [u32; 4] = std::array::from_fn(|_| word(&mut rnd));
            macro_rules! tf { ($x:literal, $c:literal) => {{
                let v = st(unsafe { tfx4::<$x, $c>(ld(&t), ld(&f)) });
                for k in 0..4 { assert_eq!(v[k], tfx_px::<$x, $c>(t[k], f[k]), "tfx {} tcc {} t {:08X} f {:08X}", $x, $c, t[k], f[k]); }
            }} }
            tf!(0, false); tf!(0, true); tf!(1, false); tf!(1, true); tf!(2, false); tf!(2, true); tf!(3, false); tf!(3, true);
            let asel = [rnd() % 3, rnd() % 3, rnd() % 3];
            let sel = BlendSel::new(asel);
            let cc: [u32; 4] = std::array::from_fn(|_| if rnd() & 1 == 0 { edges[(rnd() % 7) as usize] } else { rnd() & 255 });
            for clamp in [false, true] {
                let v = st(unsafe { blend4(ld(&t), ld(&f), ld(&cc), &sel, clamp) });
                for k in 0..4 {
                    assert_eq!(v[k] & 0xFF_FFFF, blend_px(t[k], f[k], cc[k] as i32, &sel, clamp) & 0xFF_FFFF, "asel {asel:?} clamp {clamp} cs {:08X} cd {:08X} c {:X}", t[k], f[k], cc[k]);
                }
            }
        }
    }
}
