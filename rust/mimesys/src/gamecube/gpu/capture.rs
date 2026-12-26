//! A frame's GPU work saved for a bug report (option "Save the next frame": gc_frame_N.bin
//! next to the log), and replayed here: the GPU's registers, TMEM and EFB and RAM just
//! after an XFB copy, then every command the GPU read up to the next XFB copy. RAM is as the frame started,
//! so data the CPU writes later in the frame shows as it was before.
//!
//! GC_FRAME=gc_frame_1.bin [GC_OUT=dir] [GC_PIXEL=x,y] [GC_RAM=start]
//! cargo test --release --lib gc_replay_frame -- --ignored --nocapture

use super::Gpu;

const MAGIC: &[u8; 8] = b"GCFRAME1";
/// RAM kept (24 MB)
pub const RAM_SIZE: usize = 0x0180_0000;

pub struct FrameDump {
    pub cp: Vec<u32>,
    pub bp: Vec<u32>,
    pub xf: Vec<u32>,
    pub tmem: Vec<u8>,
    pub tev: Vec<i16>,
    pub konst: Vec<i16>,
    pub color: Vec<u32>,
    pub depth: Vec<u32>,
    pub ram: Vec<u8>,
    pub cmds: Vec<u8>,
    /// RAM at the end (data the CPU wrote during the frame for later draws is in this one;
    /// data it overwrote after drawing with it is in `ram`)
    pub ram_end: Vec<u8>,
}

struct W(Vec<u8>);
impl W {
    fn u32s(&mut self, v: &[u32]) { self.0.extend((v.len() as u32).to_le_bytes()); for x in v { self.0.extend(x.to_le_bytes()); } }
    fn i16s(&mut self, v: &[i16]) { self.0.extend((v.len() as u32).to_le_bytes()); for x in v { self.0.extend(x.to_le_bytes()); } }
    fn bytes(&mut self, v: &[u8]) { self.0.extend((v.len() as u32).to_le_bytes()); self.0.extend(v); }
}

struct R<'a>(&'a [u8]);
impl R<'_> {
    fn len(&mut self) -> Option<usize> {
        let (a, b) = self.0.split_at_checked(4)?;
        self.0 = b;
        Some(u32::from_le_bytes(a.try_into().ok()?) as usize)
    }
    fn take(&mut self, n: usize) -> Option<&[u8]> { let (a, b) = self.0.split_at_checked(n)?; self.0 = b; Some(a) }
    fn u32s(&mut self) -> Option<Vec<u32>> { let n = self.len()?; Some(self.take(n * 4)?.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect()) }
    fn i16s(&mut self) -> Option<Vec<i16>> { let n = self.len()?; Some(self.take(n * 2)?.chunks_exact(2).map(|c| i16::from_le_bytes(c.try_into().unwrap())).collect()) }
    fn bytes(&mut self) -> Option<Vec<u8>> { let n = self.len()?; Some(self.take(n)?.to_vec()) }
}

impl FrameDump {
    /// The GPU's state and RAM now (the frame's commands are added as they're read)
    pub fn start(g: &Gpu, ram: &[u8]) -> Self {
        FrameDump {
            cp: g.cp_regs.to_vec(), bp: g.bp_regs.to_vec(), xf: g.xf.clone(), tmem: g.tmem.clone(),
            tev: g.tev_regs.iter().flatten().copied().collect(), konst: g.konst.iter().flatten().copied().collect(),
            color: g.efb.color.clone(), depth: g.efb.depth.clone(), ram: ram[..RAM_SIZE.min(ram.len())].to_vec(),
            cmds: Vec::new(), ram_end: Vec::new(),
        }
    }

    /// The frame is done: RAM as it ends
    pub fn finish(&mut self, ram: &[u8]) { self.ram_end = ram[..RAM_SIZE.min(ram.len())].to_vec(); }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = W(Vec::new());
        w.u32s(&self.cp); w.u32s(&self.bp); w.u32s(&self.xf); w.bytes(&self.tmem); w.i16s(&self.tev); w.i16s(&self.konst);
        w.u32s(&self.color); w.u32s(&self.depth); w.bytes(&self.ram); w.bytes(&self.cmds); w.bytes(&self.ram_end);
        let mut out = MAGIC.to_vec();
        out.extend(miniz_oxide::deflate::compress_to_vec(&w.0, 3));
        out
    }

    pub fn decode(b: &[u8]) -> Option<Self> {
        let body = miniz_oxide::inflate::decompress_to_vec(b.strip_prefix(MAGIC)?).ok()?;
        let mut r = R(&body);
        Some(FrameDump {
            cp: r.u32s()?, bp: r.u32s()?, xf: r.u32s()?, tmem: r.bytes()?, tev: r.i16s()?, konst: r.i16s()?,
            color: r.u32s()?, depth: r.u32s()?, ram: r.bytes()?, cmds: r.bytes()?, ram_end: r.bytes()?,
        })
    }

    /// Write gc_frame_1.bin, _2... (the first free name) next to the log
    pub fn save(&self) {
        let Some(dir) = crate::common::debug_log::dir() else { crate::dlog!("GC: no folder to save the frame in"); return };
        let Some(path) = (1..10_000).map(|n| dir.join(format!("gc_frame_{n}.bin"))).find(|p| !p.exists()) else { return };
        match std::fs::write(&path, self.encode()) {
            Ok(()) => crate::dlog!("GC: frame saved to {} ({} KB of GPU commands)", path.display(), self.cmds.len() / 1024),
            Err(e) => crate::dlog!("GC: can't write {}: {e}", path.display()),
        }
    }

    /// A GPU (and RAM) set up as the frame started; RAM as it ended if `end` (and saved)
    pub fn gpu(&self, end: bool) -> (Gpu, Vec<u8>) {
        let mut g = Gpu::new();
        g.cp_regs.copy_from_slice(&self.cp[..0x100]);
        g.bp_regs.copy_from_slice(&self.bp[..0x100]);
        let n = g.xf.len(); g.xf.copy_from_slice(&self.xf[..n]);
        let n = g.tmem.len(); g.tmem.copy_from_slice(&self.tmem[..n]);
        for k in 0..16 { g.tev_regs[k / 4][k % 4] = self.tev[k]; g.konst[k / 4][k % 4] = self.konst[k]; }
        g.efb.color.copy_from_slice(&self.color);
        g.efb.depth.copy_from_slice(&self.depth);
        let mut ram = vec![0u8; 0x0200_0000];
        let src = if end && !self.ram_end.is_empty() { &self.ram_end } else { &self.ram };
        ram[..src.len()].copy_from_slice(src);
        (g, ram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ppm(path: &std::path::Path, px: &[[u8; 4]], w: usize, h: usize) {
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        for p in px { out.extend(&p[..3]); }
        std::fs::write(path, out).unwrap();
    }

    /// A saved frame: the EFB before each copy as PPMs, colour and depth (GC_OUT, default the
    /// dump's folder), and with GC_PIXEL=x,y every draw that changed that pixel, with its state,
    /// and every fragment's TEV stages there
    #[test]
    #[ignore]
    fn gc_replay_frame() {
        let path = std::env::var("GC_FRAME").expect("GC_FRAME=path to gc_frame_N.bin");
        let d = FrameDump::decode(&std::fs::read(&path).unwrap()).expect("a GameCube frame dump");
        let out = std::env::var("GC_OUT").map(std::path::PathBuf::from).unwrap_or_else(|_| std::path::Path::new(&path).parent().unwrap().to_path_buf());
        // GC_RAM=start: RAM as the frame started (default: as it ended)
        let (mut g, mut ram) = d.gpu(std::env::var("GC_RAM").map_or(true, |v| v != "start"));
        g.immediate = true;
        g.copy_shots = Some(Vec::new());
        if let Ok(p) = std::env::var("GC_PIXEL") {
            let (x, y) = p.split_once(',').unwrap();
            let (x, y): (usize, usize) = (x.trim().parse().unwrap(), y.trim().parse().unwrap());
            // (and each TEV stage of every fragment drawn there)
            super::super::raster::TRACE.store((x as u32) << 16 | y as u32, std::sync::atomic::Ordering::Relaxed);
            g.watch = Some(super::super::Watch { x, y, ..Default::default() });
        }
        // GC_PRIMS=1: each draw's vertices and placing state
        if std::env::var("GC_PRIMS").is_ok() { g.prim_log = Some(Vec::new()); }
        println!("{} KB of commands", d.cmds.len() / 1024);
        g.execute(&d.cmds, &mut ram);
        println!("{} primitives, {} pixels, {} XFB copies, {} texture copies", g.primitives, g.pixels, g.xfb_copies, g.texture_copies);
        std::fs::create_dir_all(&out).unwrap();
        for (k, (copy, px, z)) in g.copy_shots.take().unwrap_or_default().iter().enumerate() {
            let (p, pz) = (out.join(format!("gc_copy_{k}.ppm")), out.join(format!("gc_depth_{k}.ppm")));
            ppm(&p, px, super::super::efb::EFB_W, super::super::efb::EFB_H);
            ppm(&pz, z, super::super::efb::EFB_W, super::super::efb::EFB_H);
            println!("copy {k}: BP52 {copy:06X} -> {} (depth {})", p.display(), pz.display());
        }
        if let Some(w) = g.watch.take() { for l in w.log { println!("{l}"); } }
        for l in g.prim_log.take().unwrap_or_default() { println!("{l}"); }
    }

    /// Replays frame dumps for timing (GC_FRAMES=path,path; GC_THREADS, GC_REPS): the time
    /// a pass, and a hash of the EFB and every copy, which faster drawing must keep
    #[test]
    #[ignore]
    fn bench_frames() {
        let paths = std::env::var("GC_FRAMES").expect("GC_FRAMES=a.bin,b.bin");
        let threads: usize = std::env::var("GC_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let reps: usize = std::env::var("GC_REPS").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
        for path in paths.split(',') {
            let d = FrameDump::decode(&std::fs::read(path).unwrap()).expect("a frame dump");
            let mut best = f64::MAX;
            let mut hash = 0u64;
            for _ in 0..reps {
                let (mut g, mut ram) = d.gpu(true);
                g.threads = threads;
                // (GC_BG=1: in the background; its hash leaves out the picture at each copy)
                let background = std::env::var("GC_BG").is_ok_and(|v| v == "1");
                g.background = background;
                if std::env::var("GC_BG").is_err() { g.copy_shots = Some(Vec::new()); }
                let t = std::time::Instant::now();
                g.execute(&d.cmds, &mut ram);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
                let mut h = 0xcbf29ce484222325u64;
                let mut eat = |v: u32| for b in v.to_le_bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); };
                for &v in g.efb.color.iter().chain(g.efb.depth.iter()) { eat(v); }
                for (_, px, z) in g.copy_shots.take().unwrap_or_default() { for p in px.iter().chain(z.iter()) { eat(u32::from_le_bytes(*p)); } }
                for &b in &ram[..24 << 20] { eat(b as u32); }
                hash = h;
                println!("{path}: {} prims, {} pixels", g.primitives, g.pixels);
                let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
                println!("COLD vertices {:.1} ms, copies {:.1} ms, textures {:.1} ms ({} decodes, {} texels), raster {:.1} ms", ms(g.stats.vertices), ms(g.stats.copies), ms(g.stats.textures), g.stats.decodes, g.stats.decoded_texels, ms(g.stats.raster));
            }
            if std::env::var("GC_COLD_ONLY").is_ok() { println!("BENCH {path}: {best:.1} ms cold, hash {hash:016x}"); continue; }
            // warm: the texture cache from a pass before, as in a running game
            let (mut g, mut ram) = d.gpu(true);
            g.threads = threads;
            g.execute(&d.cmds, &mut ram);
            let cache = std::mem::take(&mut g.tex_cache);
            let mut warm = f64::MAX;
            for _ in 0..reps {
                let (mut g, mut ram) = d.gpu(true);
                g.threads = threads;
                g.background = std::env::var("GC_BG").is_ok_and(|v| v == "1");
                g.tex_cache = cache.clone();
                let t = std::time::Instant::now();
                g.execute(&d.cmds, &mut ram);
                warm = warm.min(t.elapsed().as_secs_f64() * 1000.0);
                let st = g.stats;
                let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
                println!("STATS {} flushes ({} single) | {} decodes {} texels | setup {:.1} textures {:.1} raster {:.1} ms | busiest {:.1} of all threads {:.1} ms",
                    st.flushes, st.single, st.decodes, st.decoded_texels, ms(st.setup), ms(st.textures), ms(st.raster), ms(st.busiest), ms(st.all_threads));
            }
            println!("BENCH {path}: {best:.1} ms cold, {warm:.1} ms warm, hash {hash:016x}");
        }
    }

    /// (GC_FRAMES) How many of a frame's textures read RAM that changed during the frame,
    /// with the old generous hash length and the exact one
    #[test]
    #[ignore]
    fn texture_sources_changed_in_frames() {
        for path in std::env::var("GC_FRAMES").unwrap().split(',') {
            let d = FrameDump::decode(&std::fs::read(path).unwrap()).unwrap();
            let (mut g, mut ram) = d.gpu(true);
            g.execute(&d.cmds, &mut ram);
            for generous in [true, false] {
                super::super::texture::GENEROUS_HASH.store(generous, std::sync::atomic::Ordering::Relaxed);
                let (mut changed, mut texels) = (0, 0usize);
                for (k, (_, dec)) in &g.tex_cache {
                    let unit = |ram: &[u8]| super::super::texture::Unit { mode0: 0, mode1: 0, image0: k.regs[0], image1: k.regs[1], image2: k.regs[2], image3: k.regs[3], tlut: k.regs[4], ram: unsafe { std::mem::transmute::<&[u8], &'static [u8]>(ram) }, tmem: unsafe { std::mem::transmute::<&[u8], &'static [u8]>(&g.tmem[..]) }, decoded: None };
                    if unit(&d.ram).source_hash(k.levels) != unit(&d.ram_end).source_hash(k.levels) {
                        changed += 1;
                        if !generous { println!("  fmt {:X} {}x{} levels {} at {:08X}", k.regs[0] >> 20 & 0xF, (k.regs[0] & 0x3FF) + 1, (k.regs[0] >> 10 & 0x3FF) + 1, k.levels, k.regs[3] << 5); }
                        texels += dec.get(&ram, &mut Default::default()).levels.iter().map(|l| l.2.len()).sum::<usize>();
                    }
                }
                println!("CHANGED {path}: generous {generous}: {changed} of {} textures, {texels} texels", g.tex_cache.len());
            }
            super::super::texture::GENEROUS_HASH.store(false, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn a_frame_dump_reads_back_and_replays() {
        let mut g = Gpu::new();
        g.bp_regs[0x43] = 0;
        g.xf[0x1000] = 0x1234;
        let mut ram = vec![0u8; 0x0200_0000];
        ram[0x10] = 0xAB;
        let mut d = FrameDump::start(&g, &ram);
        // a BP write and a NOP as the frame's commands
        d.cmds = vec![0x61, 0x45, 0x00, 0x00, 0x02, 0x00];
        let back = FrameDump::decode(&d.encode()).unwrap();
        assert_eq!(back.ram[0x10], 0xAB);
        assert_eq!(back.xf[0x1000], 0x1234);
        assert_eq!(back.cmds, d.cmds);
        let (mut g2, mut ram2) = back.gpu(false);
        g2.execute(&back.cmds, &mut ram2);
        assert_eq!(g2.xf[0x1000], 0x1234);
        assert_eq!(g2.bp_regs[0x45], 2, "the BP write ran");
        assert!(FrameDump::decode(b"GCFRAME1junk").is_none());
    }
}
