//! Drawing: points, lines, triangles and sprites through the GS pixel pipeline —
//! scissor, texture (point sampled, CLAMP wrap modes, CLUTs, TEXA), the texture function
//! (TFX), fog, alpha test, destination alpha test, Z test, alpha blending (PABE, COLCLAMP),
//! FBA, FBMSK / ZMSK. Pixels are sampled at integer positions with a top-left fill rule.
//! Bilinear filtering, mipmaps and dithering come later (stage 5).

use super::mem::{self, *};
use super::{bits, Gs, Vertex, ALPHA_1, CLAMP_1, COLCLAMP, FBA_1, FOGCOL, FRAME_1, PABE, RGBAQ, SCISSOR_1, TEST_1, TEX0_1, TEX1_1, TEXA, ZBUF_1};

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
    wms: u32, wmt: u32, minu: u32, maxu: u32, minv: u32, maxv: u32,
    ta0: i32, ta1: i32, aem: bool,
    tw: u32, th: u32,
    /// bilinear texture filtering (TEX1 MMAG / MMIN; no mipmaps: the MIPMAP_LINEAR
    /// minifying modes filter level 0)
    linear: bool,
    fogcol: [i32; 3],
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

impl Gs {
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
    fn ctx_now(&mut self) -> Ctx {
        let (c, q_dep) = match self.ctx_cache {
            Some(x) if cache_on() => x,
            _ => {
                let c = self.ctx();
                let k = bits(self.prim_attr(), 9, 1) as usize;
                let x = (c, self.tex_linear(k).1);
                self.ctx_cache = Some(x);
                self.ctx_gen += 1;
                x
            }
        };
        if !q_dep { return c; }
        let k = bits(self.prim_attr(), 9, 1) as usize;
        self.ctx_gen += 1;
        Ctx { linear: self.tex_linear(k).0, ..c }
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
            wms: bits(cl, 0, 2), wmt: bits(cl, 2, 2),
            minu: bits(cl, 4, 10), maxu: bits(cl, 14, 10), minv: bits(cl, 24, 10), maxv: bits(cl, 34, 10),
            ta0: bits(texa, 0, 8) as i32, ta1: bits(texa, 32, 8) as i32, aem: texa >> 15 & 1 != 0,
            tw: 1 << bits(tex0, 26, 4).min(10),
            th: 1 << bits(tex0, 30, 4).min(10),
            linear: self.tex_linear(k).0,
            fogcol: [bits(fog, 0, 8) as i32, bits(fog, 8, 8) as i32, bits(fog, 16, 8) as i32],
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
        let fr = Target { bp: c.fbp, bw: c.fbw, psm: c.fpsm, pages: pages_of(c.fbp, c.fbw, ph(c.fpsm), y0, y1) };
        let zr = c.zte.then(|| Target { bp: c.zbp, bw: c.fbw, psm: c.zpsm, pages: pages_of(c.zbp, c.fbw, ph(c.zpsm), y0, y1) });
        let zalone = zr.as_ref().is_some_and(|z| z.pages.overlaps(&fr.pages));
        let mut alone = zalone;
        let clash = |t: &Target, b: &Batch| b.targets.iter().any(|e| (e.bp, e.bw, e.psm) != (t.bp, t.bw, t.psm) && e.pages.overlaps(&t.pages));
        if clash(&fr, &self.batch) || zr.as_ref().is_some_and(|z| clash(z, &self.batch)) { self.flush_with(0); }
        let own = fr.pages | zr.as_ref().map_or(Pages::default(), |z| z.pages);
        // drawing over pages an earlier primitive of the batch reads as a texture: another
        // thread's band could overwrite texels before that primitive's band has read them
        // (Ico copies its draw buffer to the display buffer, then clears the draw buffer:
        // stray lines in the shown picture), so the batch goes first
        if own.overlaps(&self.batch.read) { self.flush_with(0); }
        let area = ((x1 - x0 + 1) as u64) * ((y1 - y0 + 1) as u64);
        let mut snap = None;
        if c.tme {
            let tex = pages_of(c.tbp, c.tbw, ph(c.tpsm), 0, c.th as i32 - 1);
            if tex.overlaps(&self.batch.written) { self.flush_with(0); }
            let talone = tex.overlaps(&own);
            if talone && !zalone && area >= SNAP_AREA && snap_on() {
                // reading pages it draws to, but big: drawn by all threads in a batch of its
                // own, every texel read from a copy of the texture taken at its turn
                self.flush_with(0);
                snap = Some(tex);
            } else {
                alone |= talone;
            }
            self.batch.read = self.batch.read | tex;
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
        if self.batch.ctxs.is_empty() || self.batch.last_gen != cg {
            self.batch.ctxs.push(c);
            self.batch.last_gen = cg;
        }
        let ci = (self.batch.ctxs.len() - 1) as u32;
        self.batch.cmds.push(Cmd { ci, k, y0, y1 });
        if let Some(t) = snap {
            self.batch.snap = Some(t);
            self.flush_with(0);
            self.snaps += 1;
        } else if alone || self.batch.cmds.len() >= 4096 { self.flush_with(if alone { 1 } else { 0 }); }
    }

    /// Draw everything queued and wait until it's drawn
    pub fn flush(&mut self) { self.flush_with(0); self.sync(); }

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
    pub(super) fn queue_task(&mut self, f: impl FnOnce(&mut [u8], &mut [u32]) + Send + 'static) {
        self.pend_start();
        let (vram, clut) = (VramPtr(self.vram.as_mut_ptr()), self.pend.clut.clone());
        let task: Box<dyn FnOnce() + Send> = Box::new(move || {
            // SAFETY: the GS doesn't touch VRAM itself until it has waited (`sync`)
            let mem = unsafe { std::slice::from_raw_parts_mut(vram.ptr(), mem::VRAM_SIZE) };
            f(mem, &mut clut.lock().unwrap());
        });
        dispatcher().send(Op::Task(task, self.pend.done.clone())).expect("GS dispatcher");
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
        let n = if threads != 0 { threads } else { ((batch.area / split_area()) as usize).clamp(1, draw_threads()) };
        // 16-row bands handed out as threads finish; each band runs every primitive that
        // reaches it, in order, so every pixel sees the same sequence as one thread would
        let (lo, hi) = batch.cmds.iter().fold((i32::MAX, i32::MIN), |(l, h), c| (l.min(c.y0), h.max(c.y1)));
        let nb = ((hi - lo) / BAND + 1) as usize;
        let single = n <= 1;
        let job = std::sync::Arc::new(Job {
            cmds: batch.cmds, ctxs: batch.ctxs, clut: Default::default(), pclut: self.pend.clut.clone(),
            vram: VramPtr(self.vram.as_mut_ptr()), snap: batch.snap, lo, nb, single,
            threads: if single { 1 } else { n.min(nb) },
            next: Default::default(), total: Default::default(), busy: Default::default(),
            area: batch.area, alone: threads == 1,
        });
        dispatcher().send(Op::Draw(job.clone(), self.pend.done.clone())).expect("GS dispatcher");
        self.pend.jobs.push((self.pend.submitted, job));
        self.pend.submitted += 1;
        self.flushes += 1;
        self.draw_ns += t0.elapsed().as_nanos() as u64;
    }
}

const BAND: i32 = 16;

/// PS2_GS_CTX_CACHE=0: the drawing settings worked out for every primitive
fn cache_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_GS_CTX_CACHE").map_or(true, |v| v != "0"))
}

/// VRAM page size (512 pages)
const PAGE: usize = mem::VRAM_SIZE / 512;

/// A primitive at least this big (bounding box) that reads pages it draws to is drawn by
/// all threads from a texture snapshot instead of alone on one
const SNAP_AREA: u64 = 16_384;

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

/// Bounding-box area a drawing thread gets per batch (PS2_GS_SPLIT=n overrides; before
/// 0340: batches under 40 000 ran on one thread, bigger ones on all)
fn split_area() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_GS_SPLIT").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(8_000).max(1))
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
    Task(Box<dyn FnOnce() + Send>, std::sync::Arc<Done>),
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
                        let _ = job.clut.set(job.pclut.lock().unwrap().clone());
                        if let Some(p) = &job.snap {
                            // SAFETY: earlier work is done and this batch hasn't started
                            let (from, to) = (job.vram.ptr() as *const u8, snap_buf().ptr());
                            for n in 0..512 {
                                if p.0[n >> 6] >> (n & 63) & 1 != 0 {
                                    unsafe { std::ptr::copy_nonoverlapping(from.add(n * PAGE), to.add(n * PAGE), PAGE) };
                                }
                            }
                        }
                        pool().submit(job.threads, &job);
                        pool().wait();
                        done
                    }
                    Op::Task(f, done) => { f(); done }
                };
                *done.m.lock().unwrap() += 1;
                done.cv.notify_all();
            }
        }).expect("GS dispatcher");
        tx
    })
}

struct Job {
    cmds: Vec<Cmd>,
    ctxs: Vec<Ctx>,
    /// the CLUT as it is when the batch's turn comes
    clut: std::sync::OnceLock<Vec<u32>>,
    pclut: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
    vram: VramPtr,
    /// texture pages to read from a copy taken at the batch's turn (`snap_buf`)
    snap: Option<Pages>,
    lo: i32,
    nb: usize,
    single: bool,
    threads: usize,
    next: std::sync::atomic::AtomicUsize,
    total: std::sync::atomic::AtomicU64,
    busy: std::sync::atomic::AtomicU64,
    /// for `batch_stats`: bounding-box area, drawn alone, 16-row bands
    area: u64,
    alone: bool,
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
        // SAFETY: the GS doesn't touch the pages a batch uses until it has been waited
        // for (`sync`); bands are disjoint rows, so no two threads touch one pixel of a
        // frame or Z buffer; textures a batch reads aren't written in it (before or after
        // the read: `push` flushes on either)
        let mem = unsafe { std::slice::from_raw_parts_mut(self.vram.ptr(), mem::VRAM_SIZE) };
        let mem: &mut [u8; mem::VRAM_SIZE] = mem.try_into().expect("VRAM");
        let clut: &[u32; 512] = self.clut.get().expect("CLUT").as_slice().try_into().expect("CLUT size");
        // textures: the copy for a snapshot batch, else VRAM itself
        let tex = if self.snap.is_some() { snap_buf().ptr() as *const u8 } else { self.vram.ptr() as *const u8 };
        let mut r = Raster { vram: mem, tex, clut, y0: 0, y1: 2048, pixels: 0 };
        if self.single {
            for cmd in &self.cmds { r.draw(&self.ctxs[cmd.ci as usize], cmd); }
        } else {
            loop {
                let k = self.next.fetch_add(1, Relaxed);
                if k >= self.nb { break; }
                r.y0 = self.lo + k as i32 * BAND;
                r.y1 = r.y0 + BAND;
                for cmd in &self.cmds { if cmd.y1 >= r.y0 && cmd.y0 < r.y1 { r.draw(&self.ctxs[cmd.ci as usize], cmd); } }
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
        }));
        for id in 0..draw_threads().max(1) {
            std::thread::Builder::new().name(format!("gs-draw-{id}")).spawn(move || {
                let mut seen = 0;
                loop {
                    let job = {
                        let mut g = p.m.lock().unwrap();
                        loop {
                            if g.round != seen { seen = g.round; if id < g.want { break; } }
                            g = p.go[id].wait(g).unwrap();
                        }
                        g.job.unwrap()
                    };
                    // SAFETY: the job stays alive until wait() has seen every thread finish
                    unsafe { (*job.0).work() };
                    let mut g = p.m.lock().unwrap();
                    g.left -= 1;
                    if g.left == 0 { p.done.notify_all(); }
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
        drop(g);
        for c in &self.go[..n] { c.notify_one(); }
    }

    fn wait(&self) {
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
        std::thread::available_parallelism().map_or(1, |n| n.get()).saturating_sub(1).clamp(1, 12)
    })
}

/// A primitive waiting to be drawn
#[derive(Clone, Copy)]
pub enum Kind { Point(Vertex), Line(Vertex, Vertex), Sprite(Vertex, Vertex), Tri(Vertex, Vertex, Vertex) }

#[derive(Clone, Copy)]
/// A queued primitive: its settings (`ci` into the batch's `ctxs`), shape and rows
pub struct Cmd { ci: u32, k: Kind, y0: i32, y1: i32 }

/// The queue (not saved: it's empty between frames)
#[derive(Default)]
pub struct Batch { cmds: Vec<Cmd>, ctxs: Vec<Ctx>, last_gen: u64, area: u64, written: Pages, read: Pages, targets: Vec<Target>, snap: Option<Pages> }

/// A buffer the batch draws to
#[derive(Clone, Copy)]
struct Target { bp: u32, bw: u32, psm: u32, pages: Pages }

/// A set of the 512 8 KB pages
#[derive(Clone, Copy, Default)]
pub struct Pages([u64; 8]);

impl std::ops::BitOr for Pages {
    type Output = Pages;
    fn bitor(self, o: Pages) -> Pages { Pages(std::array::from_fn(|k| self.0[k] | o.0[k])) }
}

impl Pages {
    fn overlaps(&self, o: &Pages) -> bool { (0..8).any(|k| self.0[k] & o.0[k] != 0) }
}

/// Page height of a format (pages are 64 or 128 pixels wide; `bw` is in 64s)
fn ph(psm: u32) -> i32 {
    match mem::bpp(psm) { 32 | 24 => 32, 16 => 64, 8 => 64, _ => 128 }
}

/// The pages rows y0..=y1 of a buffer at block `bp` with width `bw` cover (whole rows of
/// pages: an overestimate is only a needless flush)
fn pages_of(bp: u32, bw: u32, ph: i32, y0: i32, y1: i32) -> Pages {
    let mut p = Pages::default();
    let w = bw.max(1);
    let (r0, r1) = ((y0.max(0) / ph) as u32, (y1.max(0) / ph) as u32);
    for r in r0..=r1.min(r0 + 64) {
        for k in 0..w {
            let n = ((bp / 32 + r * w + k) & 511) as usize;
            p.0[n >> 6] |= 1 << (n & 63);
        }
    }
    p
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

#[inline(always)]
fn fpsm_of<const F: u8>(c: &Ctx) -> u32 { match F { F_32 => PSMCT32, F_24 => PSMCT24, F_16 => PSMCT16, _ => c.fpsm } }
#[inline(always)]
fn f16_of<const F: u8>(c: &Ctx) -> bool { match F { F_32 | F_24 => false, F_16 => true, _ => c.f16 } }
#[inline(always)]
fn tpsm_of<const T: u8>(c: &Ctx) -> u32 { match T { T_32 => PSMCT32, T_8 => PSMT8, T_4 => PSMT4, _ => c.tpsm } }

/// A texture coordinate (whole texels) after the wrap mode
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
            _ => self.draw_k::<F, T_ANY>(c, cmd),
        }
    }

    fn draw_k<const F: u8, const T: u8>(&mut self, c: &Ctx, cmd: &Cmd) {
        match &cmd.k {
            Kind::Point(v) => self.draw_point::<F, T>(c, v),
            Kind::Line(a, b) => self.draw_line::<F, T>(c, a, b),
            Kind::Sprite(a, b) => self.draw_sprite::<F, T>(c, a, b),
            Kind::Tri(a, b, d) => self.draw_triangle::<F, T>(c, a, b, d),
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
    fn draw_sprite<const F: u8, const T: u8>(&mut self, c: &Ctx, a: &Vertex, b: &Vertex) {
        let c = *c;
        let (mut p, mut q) = (*a, *b);
        if p.x > q.x { std::mem::swap(&mut p.x, &mut q.x); std::mem::swap(&mut p.u, &mut q.u); std::mem::swap(&mut p.s, &mut q.s); }
        if p.y > q.y { std::mem::swap(&mut p.y, &mut q.y); std::mem::swap(&mut p.v, &mut q.v); std::mem::swap(&mut p.t, &mut q.t); }
        let x0 = ((p.x + 15) >> 4).max(c.sc[0]).max(0);
        let x1 = ((q.x + 15) >> 4).min(c.sc[1] + 1);
        let y0 = ((p.y + 15) >> 4).max(c.sc[2]).max(0).max(self.y0);
        let y1 = ((q.y + 15) >> 4).min(c.sc[3] + 1).min(self.y1);
        if x0 >= x1 || y0 >= y1 { return; }
        let (w, h) = (((q.x - p.x) as f32).max(1.0), ((q.y - p.y) as f32).max(1.0));
        let rgba = b.rgba.map(|x| x as i32);
        // the column parts of the texture coordinates, once per sprite
        let cols: Vec<(f32, f32)> = if T != T_NONE {
            (x0..x1).map(|x| {
                let kx = ((x * 16 - p.x) as f32 / w).clamp(0.0, 1.0);
                (p.s + (q.s - p.s) * kx, p.u as f32 + (q.u as f32 - p.u as f32) * kx)
            }).collect()
        } else { Vec::new() };
        for y in y0..y1 {
            let ky = ((y * 16 - p.y) as f32 / h).clamp(0.0, 1.0);
            let tt = p.t + (q.t - p.t) * ky;
            let vv = p.v as f32 + (q.v as f32 - p.v as f32) * ky;
            for x in x0..x1 {
                let Some((dst, z)) = self.depth::<F>(&c, x, y, b.z) else { continue };
                let (u, t) = if T != T_NONE {
                    let (s, uu) = cols[(x - x0) as usize];
                    tex_coord(&c, s, tt, b.q, uu as u32, vv as u32)
                } else { (0, 0) };
                self.shade::<F, T>(&c, x, y, z, dst, rgba, u, t, b.f as i32);
            }
        }
    }

    /// Triangles: edge functions in exact integers on the 12.4 grid (top-left rule), one
    /// span per row; attributes from barycentric weights (w / area, as before)
    fn draw_triangle<const F: u8, const T: u8>(&mut self, c: &Ctx, a: &Vertex, b: &Vertex, v2: &Vertex) {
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
        for y in miny..=maxy {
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
            let mut x = minx + lo as i32;
            let mut w = [w0[0] + lo * stepx[0], w0[1] + lo * stepx[1], w0[2] + lo * stepx[2]];
            let xend = minx + hi as i32;
            while x <= xend {
                let l = w.map(|e| e as f64 * inv_area);
                // relative to vertex 0, so an attribute equal at all three vertices comes out
                // exactly (Persona 3's text: the second pass needs Z >= the first pass's FFFF)
                let mix = |f: &[f64; 3]| f[0] + l[1] * (f[1] - f[0]) + l[2] * (f[2] - f[0]);
                let z = mix(&fz).max(0.0) as u32;
                // the Z test first: a hidden pixel needs no colour or texture
                if let Some((dst, z)) = self.depth::<F>(&c, x, y, z) {
                    let rgba = if c.iip { col4.at(l[1], l[2]) } else { flat };
                    // (only the coordinates the texture uses: UV or STQ)
                    let (u, t) = if T == T_NONE {
                        (0, 0)
                    } else if c.fst {
                        (mix(&fu) as u32 as i32, mix(&fv) as u32 as i32)
                    } else {
                        stq.at(l[1], l[2], mix(&fq) as f32)
                    };
                    let f = if c.fge { mix(&ff) as i32 } else { 0 };
                    self.shade::<F, T>(&c, x, y, z, dst, rgba, u, t, f);
                }
                x += 1;
                for k in 0..3 { w[k] += stepx[k]; }
            }
        }
    }

    // ------------------------------------------------------------------ textures

    /// A texel as RGBA8 packed in a word (R in the low byte), at whole-texel
    /// coordinates already wrapped
    #[inline(always)]
    fn fetch<const T: u8>(&self, c: &Ctx, u: u32, v: u32) -> u32 {
        let psm = tpsm_of::<T>(c);
        // SAFETY: `tex` is VRAM or the snapshot, both VRAM_SIZE bytes, alive for the job
        let tex: &[u8; mem::VRAM_SIZE] = unsafe { &*(self.tex as *const [u8; mem::VRAM_SIZE]) };
        let raw = mem::read(tex, psm, u, v, c.tbp, c.tbw);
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
        let unpack = |p: u32| [(p & 255) as i32, (p >> 8 & 255) as i32, (p >> 16 & 255) as i32, (p >> 24) as i32];
        if !c.linear {
            let (u, v) = (wrap(u >> 4, c.tw, c.wms, c.minu, c.maxu), wrap(v >> 4, c.th, c.wmt, c.minv, c.maxv));
            return unpack(self.fetch::<T>(c, u, v));
        }
        let (u, v) = (u - 8, v - 8);
        let (iu, iv, fu, fv) = (u >> 4, v >> 4, (u & 15) as u64, (v & 15) as u64);
        let u0 = wrap(iu, c.tw, c.wms, c.minu, c.maxu);
        let v0 = wrap(iv, c.th, c.wmt, c.minv, c.maxv);
        // the four channels in 16-bit lanes: weights are out of 16 each way, so every
        // lane stays under 65536 (255 * 256 at most) and the lanes never carry
        let a = self.fetch::<T>(c, u0, v0);
        let (b, u1) = if fu != 0 { let u1 = wrap(iu + 1, c.tw, c.wms, c.minu, c.maxu); (self.fetch::<T>(c, u1, v0), u1) } else { (a, u0) };
        let (d, e) = if fv != 0 {
            let v1 = wrap(iv + 1, c.th, c.wmt, c.minv, c.maxv);
            let d = self.fetch::<T>(c, u0, v1);
            (d, if fu != 0 { self.fetch::<T>(c, u1, v1) } else { d })
        } else { (a, b) };
        bilerp(a, b, d, e, fu as i32, fv as i32)
    }

    // ------------------------------------------------------------------ the pixel pipeline

    /// One pixel through the pipeline (inside the scissor and this thread's rows)
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn plot<const F: u8, const T: u8>(&mut self, c: &Ctx, x: i32, y: i32, z: u32, rgba: [i32; 4], u: i32, v: i32, fog: i32) {
        if let Some((dst, z)) = self.depth::<F>(c, x, y, z) { self.shade::<F, T>(c, x, y, z, dst, rgba, u, v, fog); }
    }

    /// The tests that only throw a pixel away, before its colour is worked out: the
    /// destination alpha test and the Z test (a pixel failing either writes nothing,
    /// whatever the alpha test says, so they can go first). The frame's pixel and the
    /// clamped Z if it passes
    #[inline(always)]
    fn depth<const F: u8>(&self, c: &Ctx, x: i32, y: i32, z: u32) -> Option<(u32, u32)> {
        let (xu, yu) = (x as u32, y as u32);
        let read_dst = || mem::read(self.vram, fpsm_of::<F>(c), xu, yu, c.fbp, c.fbw);
        let dst = if c.date {
            let dst = read_dst();
            let bit = if f16_of::<F>(c) { dst >> 15 & 1 } else { dst >> 31 & 1 };
            if bit != c.datm { return None; }
            Some(dst)
        } else { None };
        let z = z.min(c.zmax);
        if c.zte && c.ztst != 1 {
            if c.ztst == 0 { return None; }
            let old = mem::read(self.vram, c.zpsm, xu, yu, c.zbp, c.fbw);
            let pass = if c.ztst == 2 { z >= old } else { z > old };
            if !pass { return None; }
        }
        Some((dst.unwrap_or_else(read_dst), z))
    }

    /// The rest of the pipeline for a pixel that passed `depth`
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn shade<const F: u8, const T: u8>(&mut self, c: &Ctx, x: i32, y: i32, z: u32, dst: u32, rgba: [i32; 4], u: i32, v: i32, fog: i32) {
        let (xu, yu) = (x as u32, y as u32);
        let (fpsm, f16) = (fpsm_of::<F>(c), f16_of::<F>(c));
        // texture function
        let mut col = rgba;
        if T != T_NONE {
            let tx = self.sample::<T>(c, u, v);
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
            mem::write(self.vram, fpsm, xu, yu, c.fbp, c.fbw, out);
            self.pixels += 1;
        }
        if write_z && c.zte {
            mem::write(self.vram, c.zpsm, xu, yu, c.zbp, c.fbw, z);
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
fn bilerp(a: u32, b: u32, d: u32, e: u32, fu: i32, fv: i32) -> [i32; 4] {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let z = _mm_setzero_si128();
        let w = |p: u32| _mm_unpacklo_epi8(_mm_cvtsi32_si128(p as i32), z);
        let (gu, hu) = (_mm_set1_epi16((16 - fu) as i16), _mm_set1_epi16(fu as i16));
        let top = _mm_add_epi16(_mm_mullo_epi16(w(a), gu), _mm_mullo_epi16(w(b), hu));
        let bot = _mm_add_epi16(_mm_mullo_epi16(w(d), gu), _mm_mullo_epi16(w(e), hu));
        let m = _mm_add_epi16(_mm_mullo_epi16(top, _mm_set1_epi16((16 - fv) as i16)), _mm_mullo_epi16(bot, _mm_set1_epi16(fv as i16)));
        let r = _mm_srli_epi16(m, 8);
        let r = _mm_unpacklo_epi16(r, z);
        let mut o = [0i32; 4];
        _mm_storeu_si128(o.as_mut_ptr() as *mut __m128i, r);
        o
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let spread = |p: u32| { let p = p as u64; (p & 0xFF) | (p & 0xFF00) << 8 | (p & 0xFF_0000) << 16 | (p & 0xFF00_0000) << 24 };
        let (fu, fv) = (fu as u64, fv as u64);
        let top = spread(a) * (16 - fu) + spread(b) * fu;
        let bot = spread(d) * (16 - fu) + spread(e) * fu;
        let r = (top * (16 - fv) + bot * fv) >> 8;
        [(r & 0xFF) as i32, (r >> 16 & 0xFF) as i32, (r >> 32 & 0xFF) as i32, (r >> 48 & 0xFF) as i32]
    }
}

/// floor() without the library call (the default x86-64 target has no SSE4.1 round)
#[inline]
fn ffloor(v: f32) -> i32 { let t = v as i32; if (t as f32) > v { t - 1 } else { t } }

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
