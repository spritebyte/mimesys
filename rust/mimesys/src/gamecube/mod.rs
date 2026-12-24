//! Nintendo GameCube. The Gekko (common::cpu::gekko) on Flipper's buses (hw), booted
//! without the IPL (boot), from ISO / GCM, CISO, GCZ, WIA or RVZ images (disc).
//!
//! Stage 2: the memory map and devices (PI, VI, DI, EXI, SI, the DSP / ARAM / AI
//! interfaces, the CP FIFO's parser and PE interrupts) and the HLE boot, so a disc's
//! apploader runs and the game starts. The picture is the VI's external framebuffer (what
//! the game copies out of the GPU's EFB), so it stays black until stage 3's GPU.

pub mod ai;
pub mod boot;
pub mod di;
pub mod disc;
pub mod dsp;
pub mod exi;
pub mod gpu;
pub mod hw;
pub mod si;
pub mod vi;

#[cfg(test)]
mod tests;

use crate::common::cpu::gekko::Gekko;
use crate::common::input as pad;
use crate::common::system::{DisplayInfo, System};
use hw::Hw;
use si::*;

pub const OUT_W: usize = 640;
pub const OUT_H: usize = 576;
/// The IPL ROM's size (the optional BIOS: fonts, and later the real boot)
pub const IPL_SIZE: usize = 2 << 20;
/// the most the CPU runs before the devices catch up
const SLICE: u64 = 4_000;

/// What the frontend's file is
pub enum Media {
    /// "MCDP" + the path of a disc image
    Disc(String),
    /// a DOL or ELF
    Executable(Vec<u8>),
}

pub fn is_executable(data: &[u8]) -> bool {
    if data.starts_with(b"\x7FELF") { return data.len() > 0x13 && data[4] == 1 && data[5] == 2 && data[0x12..0x14] == [0, 0x14]; }
    // a DOL: 0x100 header, an entry point in 80000000-817FFFFF, a text section there too
    if data.len() < 0x100 { return false; }
    let be = |o: usize| u32::from_be_bytes(data[o..o + 4].try_into().unwrap());
    let entry = be(0xE0);
    let text0 = (be(0x00), be(0x48), be(0x90));
    (0x8000_0000..0x8180_0000).contains(&entry) && text0.0 >= 0x100 && (0x8000_0000..0x8180_0000).contains(&text0.1)
        && text0.2 > 0 && (text0.0 as usize + text0.2 as usize) <= data.len()
}

/// The IPL from the BIOS blob: the raw 2 MB dump, or nothing
fn ipl_from_blob(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() == IPL_SIZE { Some(descramble_ipl(blob)) } else { None }
}

/// The IPL's boot code (100..1AFF00) is scrambled with a bit stream; the fonts after it
/// aren't. As Dolphin's EXI_DeviceIPL Descrambler.
pub fn descramble_ipl(rom: &[u8]) -> Vec<u8> {
    let mut out = rom.to_vec();
    let (mut acc, mut nacc, mut t, mut u, mut v) = (0u8, 0u8, 0x2953u16, 0xD9C2u16, 0x3FF1u16);
    let mut x = 1u8;
    let data = &mut out[0x100..0x1A_FF00];
    let mut it = 0usize;
    while it < data.len() {
        let t0 = t & 1;
        let t1 = (t >> 1) & 1;
        let u0 = u & 1;
        let u1 = (u >> 1) & 1;
        let v0 = v & 1;
        x ^= (t1 ^ v0) as u8;
        x ^= (u0 | u1) as u8;
        x ^= ((t0 ^ u1 ^ v0) & (t0 ^ u0)) as u8;
        if t0 == u0 {
            v >>= 1;
            if v0 != 0 { v ^= 0xB3D0; }
        }
        if t0 == 0 {
            u >>= 1;
            if u0 != 0 { u ^= 0xFB10; }
        }
        t >>= 1;
        if t0 != 0 { t ^= 0xA740; }
        nacc += 1;
        acc = acc.wrapping_mul(2).wrapping_add(x);
        if nacc == 8 {
            data[it] ^= acc;
            it += 1;
            nacc = 0;
        }
    }
    out
}

pub struct GcSystem {
    pub cpu: Gekko,
    pub hw: Hw,
    media_name: String,
    frame: Vec<u8>,
    current_frame: i64,
    ext: u32,
    sticks: [Option<[u8; 4]>; 4],
    booted: Result<u32, String>,
    save_path: String,
}

impl GcSystem {
    /// `blob`: "MCDP" + a disc image's path, or a DOL / ELF; `bios`: the IPL (optional)
    pub fn from_rom(blob: &[u8], filename: &str, bios: &[u8]) -> Result<Self, String> {
        let media = match blob.strip_prefix(crate::segacd::PATH_MAGIC.as_slice()) {
            Some(p) => Media::Disc(String::from_utf8_lossy(p).to_string()),
            None if is_executable(blob) => Media::Executable(blob.to_vec()),
            None => return Err("not a GameCube disc image or executable".into()),
        };
        let ipl = ipl_from_blob(bios);
        if ipl.is_some() { crate::dlog!("GC: IPL ROM loaded (fonts)"); }
        let (disc, name) = match &media {
            Media::Disc(path) => {
                let d = disc::open(std::path::Path::new(path))?;
                let name = std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                (Some(d), name)
            }
            Media::Executable(_) => (None, filename.rsplit(['/', '\\']).next().unwrap_or(filename).to_string()),
        };
        let mut s = GcSystem {
            cpu: Gekko::new(),
            hw: Hw::new(disc, ipl),
            media_name: name,
            frame: vec![0; OUT_W * OUT_H * 4],
            current_frame: 0,
            ext: 0,
            sticks: [None; 4],
            booted: Err(String::new()),
            save_path: String::new(),
        };
        s.boot(&media);
        if let Err(e) = &s.booted { return Err(format!("GameCube boot failed: {e}")); }
        Ok(s)
    }

    fn boot(&mut self, media: &Media) {
        self.booted = match media {
            Media::Disc(_) => boot::boot_disc(&mut self.cpu, &mut self.hw),
            Media::Executable(d) => boot::boot_executable(&mut self.cpu, &mut self.hw, d),
        };
        if let Ok(entry) = self.booted {
            self.cpu.pc = entry;
            self.hw.update(self.cpu.cycles);
        }
    }

    /// Run until the VI finishes a field
    pub fn run_field(&mut self) {
        self.hw.vi.field_done = false;
        let limit = self.cpu.cycles + hw::CPU_CLOCK / 25;
        while !self.hw.vi.field_done && self.cpu.cycles < limit {
            let stop = self.hw.next_event.min(self.cpu.cycles + SLICE).min(self.cpu.cycles.saturating_add(self.cpu.cycles_to_decrementer().max(1)));
            while self.cpu.cycles < stop {
                self.hw.now = self.cpu.cycles;
                self.cpu.step(&mut self.hw);
            }
            self.hw.update(self.cpu.cycles);
        }
        let (w, h) = (OUT_W, OUT_H);
        self.hw.vi.render(&self.hw.ram, &mut self.frame, w, h);
    }

    fn report(&self) {
        crate::dlog!("GC: frame {} pc {:08X} lr {:08X} msr {:08X} | PI cause {:08X} mask {:08X} | DI cmds {} | GPU prims {} verts {} draws {} | DSP mails {}",
            self.current_frame, self.cpu.pc, self.cpu.spr[crate::common::cpu::gekko::SPR_LR], self.cpu.msr,
            self.hw.pi.cause, self.hw.pi.mask, self.hw.di.commands,
            self.hw.gpu.primitives, self.hw.gpu.vertices, self.hw.gpu.draw_done, self.hw.dsp.mails_to);
    }
}

/// A pad from the frontend's buttons: A B X Y Z L R Start and the d-pad; the sticks from
/// set_analog (the d-pad drives the main stick when there are none)
fn gc_pad(p: &pad::Pad, sticks: Option<[u8; 4]>) -> PadState {
    let mut b = 0u16;
    for (on, bit) in [(p.left, PAD_LEFT), (p.right, PAD_RIGHT), (p.up, PAD_UP), (p.down, PAD_DOWN), (p.z, PAD_Z),
                      (p.l, PAD_L), (p.r, PAD_R), (p.a, PAD_A), (p.b, PAD_B), (p.x, PAD_X), (p.y, PAD_Y), (p.start, PAD_START)] {
        if on { b |= bit; }
    }
    // (Y: the frontend's 0 is up, the GameCube's 255)
    let (stick, cstick) = match sticks {
        Some(s) => ((s[0], 255 - s[1]), (s[2], 255 - s[3])),
        None => {
            let x = if p.left { 0x20 } else if p.right { 0xE0 } else { 0x80 };
            let y = if p.down { 0x20 } else if p.up { 0xE0 } else { 0x80 };
            ((x, y), (0x80, 0x80))
        }
    };
    PadState { buttons: b, stick, cstick, triggers: (if p.l { 0xFF } else { 0 }, if p.r { 0xFF } else { 0 }) }
}

impl System for GcSystem {
    fn run_frame(&mut self, input: u32) {
        self.set_input(input);
        self.run_field();
        self.current_frame += 1;
        if matches!(self.current_frame, 1 | 60 | 300) || self.current_frame % 1800 == 0 { self.report(); }
    }

    fn framebuffer(&self) -> &[u8] { &self.frame }

    fn display_info(&self) -> DisplayInfo {
        let (w, lines, _) = self.hw.vi.picture();
        let w = if w == 0 { 640 } else { w.min(OUT_W) };
        let h = if lines == 0 { 480 } else { (lines * 2).min(OUT_H) };
        DisplayInfo {
            buffer_width: OUT_W as i32, buffer_height: OUT_H as i32,
            visible_x: 0, visible_y: 0, visible_width: w as i32, visible_height: h as i32,
            target_aspect_ratio: 4.0 / 3.0, ..Default::default()
        }
    }

    fn drain_audio(&mut self) -> Vec<f32> { std::mem::take(&mut self.hw.ai.out) }

    fn sample_rate(&self) -> u32 { ai::OUT_RATE }

    fn set_input(&mut self, input: u32) {
        let pads = pad::pads(input, self.ext);
        for k in 0..4 { self.hw.si.pads[k] = gc_pad(&pads[k], self.sticks[k]); }
    }

    fn set_extra_input(&mut self, ext: u32) { self.ext = ext; }

    fn set_analog(&mut self, port: usize, sticks: [u8; 4]) {
        if let Some(s) = self.sticks.get_mut(port) { *s = Some(sticks); }
    }

    fn frame_time_usec(&self) -> i64 {
        // a field: 1 / 59.94 or 1 / 50
        if self.hw.ram32(0xCC) == 1 { 20_000 } else { 16_683 }
    }

    fn save_state(&self) -> Vec<u8> { Vec::new() }
    fn load_state(&mut self, _data: &[u8]) -> Result<(), String> { Err("GameCube save states aren't supported yet".into()) }
    fn load_sram(&mut self, _data: &[u8]) {}
    fn get_sram(&self) -> Option<&[u8]> { None }

    fn reset(&mut self) {
        crate::dlog!("GC: reset isn't supported yet (reload the game)");
    }

    fn has_battery(&self) -> bool { false }
    fn save_battery_path(&self) -> &str { &self.save_path }
    fn save_filename(&self) -> &str { &self.media_name }
    fn save_state_path(&self) -> &str { &self.save_path }
    fn power_on(&mut self) {}
    fn power_off(&mut self) {}
    fn is_sram_dirty(&self) -> bool { false }
    fn clear_sram_dirty(&mut self) {}
    fn get_current_frame(&self) -> i64 { self.current_frame }
}
