//! Atari Jaguar top-level system, scanline scheduler, and `System` trait implementation.

use serde::{Deserialize, Serialize};
use crate::common::input::{self, KEYPAD_SHIFT};
use crate::common::cpu::m68000::M68000;
use crate::common::system::{DisplayInfo, Rotation, System};
use crate::jaguar::bus::{JaguarBus, INT_VIDEO};
use crate::jaguar::jerry::{
    JAG_A, JAG_B, JAG_C, JAG_DOWN, JAG_HASH, JAG_LEFT, JAG_NUM0, JAG_NUM1, JAG_NUM2, JAG_NUM3,
    JAG_NUM4, JAG_NUM5, JAG_NUM6, JAG_NUM7, JAG_NUM8, JAG_NUM9, JAG_OPTION, JAG_PAUSE, JAG_RIGHT,
    JAG_STAR, JAG_UP,
};
use crate::jaguar::jrisc;
use crate::jaguar::op::ObjectProcessor;

// NTSC timing: 13.29545 MHz 68000, 262.5 lines = 525 half-lines @ 59.94 Hz (~423 cycles/half-line)
const NTSC_HALF_LINES: u16 = 525;
const CYCLES_PER_HALF_LINE: i32 = 423;
const OUTPUT_SAMPLE_RATE: u32 = 44_100;
const NTSC_FPS: f64 = 59.940_059_94;

const STATE_MAGIC: &[u8; 4] = b"JAG1";

#[derive(Serialize, Deserialize)]
struct JaguarSaveState {
    cpu: M68000,
    bus: JaguarBus,
    frame: u64,
    total_68k_cycles: u64,
}

pub struct JaguarSystem {
    pub cpu: M68000,
    pub bus: JaguarBus,
    pub op: ObjectProcessor,
    pub frame: u64,
    pub total_68k_cycles: u64,

    // Frontend glue
    save_name: String,
    ext_input: u32,
    rgba_buf: Vec<u8>,
    audio_out: Vec<f32>,
    audio_frac: f64,
    audio_rate_adjust: f64,
    last_audio_l: f32,
    last_audio_r: f32,
    eeprom_bytes: [u8; 128],
}

impl JaguarSystem {
    pub fn new(boot_rom: Vec<u8>, cart_rom: Vec<u8>) -> Self {
        let mut bus = JaguarBus::new(boot_rom, cart_rom);
        let mut cpu = M68000::new();
        cpu.reset(&mut bus);
        let op = ObjectProcessor::new();
        let rgba_buf = vec![0; op.width * op.height * 4];
        Self {
            cpu,
            bus,
            op,
            frame: 0,
            total_68k_cycles: 0,
            save_name: String::new(),
            ext_input: 0,
            rgba_buf,
            audio_out: Vec::new(),
            audio_frac: 0.0,
            audio_rate_adjust: 1.0,
            last_audio_l: 0.0,
            last_audio_r: 0.0,
            eeprom_bytes: [0xFF; 128],
        }
    }

    pub fn from_rom(rom: &[u8], filename: &str, bios: &[u8]) -> Result<Self, String> {
        let lower = filename.to_ascii_lowercase();
        let (boot_rom, cart_rom) = if bios.is_empty() && crate::jaguar::is_bios(rom, &lower) {
            // Booting the 128 KB BIOS directly with no cartridge
            (rom.to_vec(), Vec::new())
        } else if bios.is_empty() {
            return Err("Atari Jaguar requires a 128 KB Boot ROM (jagboot.rom)".into());
        } else {
            (bios.to_vec(), rom.to_vec())
        };

        let mut sys = Self::new(boot_rom, cart_rom);
        sys.save_name = filename.to_string();
        Ok(sys)
    }

    pub fn step_frame(&mut self) {
        self.bus.jerry.audio_samples.clear();
        self.op.begin_frame();

        for half_line in 0..NTSC_HALF_LINES {
            self.bus.vc = half_line;
//            if (half_line & 1) == 0 {
            if (half_line & 1) == 0 {
                self.op.process_scanline(&mut self.bus, half_line);
            }
            if half_line == self.bus.vi {
                self.bus.raise_tom_irq(INT_VIDEO);
            }

            let mut budget = CYCLES_PER_HALF_LINE;
            while budget > 0 {
                self.cpu.ipl = self.bus.cpu_ipl();
                self.bus.watch_tag = 0;
if self.bus.watch_on { self.bus.watch_68k_pc = self.cpu.instruction_pc(); }

                let used = self.cpu.step(&mut self.bus) as i32;
                budget -= used;
                self.total_68k_cycles += used as u64;

                let risc_budget = (used * 2) as u32;
                self.bus.tick_timers(risc_budget);

                if self.bus.gpu.running() {
                    let mut g = 0u32;
                    while g < risc_budget && self.bus.gpu.running() {
                        self.bus.watch_tag = 1;
                        g += jrisc::step::<false>(&mut self.bus);
                    }
                }
                if self.bus.dsp.running() {
                    let mut d = 0u32;
                    while d < risc_budget && self.bus.dsp.running() {
                        self.bus.watch_tag = 2;
                        d += jrisc::step::<true>(&mut self.bus);
                    }
                }

                self.bus.hc = (((CYCLES_PER_HALF_LINE - budget).max(0)) as u16) & 0x3FF;
            }
        }

        self.frame += 1;
        self.convert_rgba();
        self.resample_audio();
        if self.bus.jerry.eeprom.dirty {
            self.sync_eeprom_bytes();
        }
    }

        #[cfg(test)]
    fn step_frame_diag_tear(&mut self, log: bool) {
        self.bus.jerry.audio_samples.clear();
        self.op.begin_frame();

        let fnum = self.frame + 1;
        let mut loop2_iters = 0u32;
        let mut prev_dirty = self.bus.read16(0x0000_46C8);

        for half_line in 0..NTSC_HALF_LINES {
            self.bus.vc = half_line;
            if (half_line & 1) == 0 {
                self.op.process_scanline(&mut self.bus, half_line);
            }
            if half_line == self.bus.vi {
                self.bus.raise_tom_irq(INT_VIDEO);
            }

            let mut budget = CYCLES_PER_HALF_LINE;
            while budget > 0 {
                self.cpu.ipl = self.bus.cpu_ipl();
                let pc = self.cpu.instruction_pc();
                if log {
                    match pc {
                        0x015D04 => println!("  f{fnum} hl={half_line:3} 015D04 (start loop1)"),
                        0x015D4A => println!("  f{fnum} hl={half_line:3} 015D4A (start loop2)"),
                        0x015D70 => loop2_iters += 1,
                        0x015D88 => println!("  f{fnum} hl={half_line:3} 015D88 (end loop2, iters={loop2_iters})"),
                        0x015DCE => println!("  f{fnum} hl={half_line:3} 015DCE (end loop3)"),
                        _ => {}
                    }
                }
                let used = self.cpu.step(&mut self.bus) as i32;
                budget -= used;
                self.total_68k_cycles += used as u64;

                if log {
                    let cur_dirty = self.bus.read16(0x0000_46C8);
                    if prev_dirty == 0 && cur_dirty != 0 {
                        println!("  f{fnum} hl={half_line:3} DIRTY_SET -> {cur_dirty:04X} by pc68={pc:06X}");
                        let start = pc.saturating_sub(0x28) & !1;
                        for a in (start..start + 0x60).step_by(16) {
                            print!("    {a:06X}:");
                            for o in (0..16u32).step_by(2) {
                                print!(" {:04X}", self.bus.read16(a + o));
                            }
                            println!();
                        }
                    }
                    prev_dirty = cur_dirty;
                }

                let risc_budget = (used * 2) as u32;
                self.bus.tick_timers(risc_budget);

                if self.bus.gpu.running() {
                    let mut g = 0u32;
                    while g < risc_budget && self.bus.gpu.running() {
                        g += jrisc::step::<false>(&mut self.bus);
                    }
                }
                if self.bus.dsp.running() {
                    let mut d = 0u32;
                    while d < risc_budget && self.bus.dsp.running() {
                        d += jrisc::step::<true>(&mut self.bus);
                    }
                }
                self.bus.hc = (((CYCLES_PER_HALF_LINE - budget).max(0)) as u16) & 0x3FF;
            }
        }

        self.frame += 1;
        self.convert_rgba();
        self.resample_audio();
    }





    fn convert_rgba(&mut self) {
        let len = self.op.framebuffer.len();
        if self.rgba_buf.len() != len * 4 {
            self.rgba_buf.resize(len * 4, 0xFF);
        }
        for (i, &px) in self.op.framebuffer.iter().enumerate() {
            let o = i * 4;
            self.rgba_buf[o]     = ((px >> 16) & 0xFF) as u8;
            self.rgba_buf[o + 1] = ((px >> 8) & 0xFF) as u8;
            self.rgba_buf[o + 2] = (px & 0xFF) as u8;
            self.rgba_buf[o + 3] = 0xFF;
        }
    }

    /// Linearly resample Jerry's dynamic-rate I2S samples for this frame into 44.1 kHz stereo f32.
    fn resample_audio(&mut self) {
        let exact = (OUTPUT_SAMPLE_RATE as f64 / NTSC_FPS) * self.audio_rate_adjust;
        self.audio_frac += exact;
        let out_frames = self.audio_frac.floor() as usize;
        self.audio_frac -= out_frames as f64;

        let src = &self.bus.jerry.audio_samples;
        let src_frames = src.len() / 2;
        self.audio_out.reserve(out_frames * 2);

        if src_frames == 0 {
            // I2S inactive (e.g. during loading): decay smoothly toward silence
            for _ in 0..out_frames {
                self.last_audio_l *= 0.95;
                self.last_audio_r *= 0.95;
                self.audio_out.push(self.last_audio_l);
                self.audio_out.push(self.last_audio_r);
            }
            return;
        }

        const SCALE: f32 = 1.0 / 32768.0;
        let prev_l = self.last_audio_l;
        let prev_r = self.last_audio_r;

        for i in 0..out_frames {
            let pos = (i as f64) * (src_frames as f64) / (out_frames.max(1) as f64);
            let idx = (pos as usize).min(src_frames - 1);
            let frac = (pos - idx as f64) as f32;

            let (l0, r0) = if idx == 0 {
                (prev_l, prev_r)
            } else {
                (src[(idx - 1) * 2] as f32 * SCALE, src[(idx - 1) * 2 + 1] as f32 * SCALE)
            };
            let l1 = src[idx * 2] as f32 * SCALE;
            let r1 = src[idx * 2 + 1] as f32 * SCALE;

            self.audio_out.push(l0 + (l1 - l0) * frac);
            self.audio_out.push(r0 + (r1 - r0) * frac);
        }

        self.last_audio_l = src[(src_frames - 1) * 2] as f32 * SCALE;
        self.last_audio_r = src[(src_frames - 1) * 2 + 1] as f32 * SCALE;
    }

    fn sync_eeprom_bytes(&mut self) {
        for (i, &w) in self.bus.jerry.eeprom.data.iter().enumerate().take(64) {
            let b = w.to_be_bytes();
            self.eeprom_bytes[i * 2] = b[0];
            self.eeprom_bytes[i * 2 + 1] = b[1];
        }
    }

    fn apply_input(&mut self, mask: u32) {
        let pads = input::pads(mask, self.ext_input);
        for (port, pad) in pads.iter().take(2).enumerate() {
            let mut b = 0u32;
            if pad.up    { b |= JAG_UP; }
            if pad.down  { b |= JAG_DOWN; }
            if pad.left  { b |= JAG_LEFT; }
            if pad.right { b |= JAG_RIGHT; }
            if pad.a     { b |= JAG_A; }
            if pad.b     { b |= JAG_B; }
            if pad.x     { b |= JAG_C; }
            if pad.coin  { b |= JAG_OPTION; }
            if pad.start { b |= JAG_PAUSE; }

            if port == 0 {
                let key = (mask >> KEYPAD_SHIFT) & 0x0F;
                b |= match key {
                    0  => JAG_NUM0,
                    1  => JAG_NUM1,
                    2  => JAG_NUM2,
                    3  => JAG_NUM3,
                    4  => JAG_NUM4,
                    5  => JAG_NUM5,
                    6  => JAG_NUM6,
                    7  => JAG_NUM7,
                    8  => JAG_NUM8,
                    9  => JAG_NUM9,
                    10 => JAG_STAR,
                    11 => JAG_HASH,
                    _  => 0,
                };
            }
            self.bus.jerry.buttons[port] = b;
        }
    }
}

impl System for JaguarSystem {
    fn run_frame(&mut self, input: u32) {
        self.apply_input(input);
        self.step_frame();
    }

    fn framebuffer(&self) -> &[u8] {
        &self.rgba_buf
    }

    fn display_info(&self) -> DisplayInfo {
        let w = self.op.width as i32;
        let h = self.op.height as i32;
        DisplayInfo {
            buffer_width: w,
            buffer_height: h,
            visible_x: 0,
            visible_y: 0,
            visible_width: w,
            visible_height: h,
            target_aspect_ratio: 4.0 / 3.0,
            rotation: Rotation::None,
        }
    }

    fn drain_audio(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.audio_out)
    }

    fn sample_rate(&self) -> u32 {
        OUTPUT_SAMPLE_RATE
    }

    fn frame_time_usec(&self) -> i64 {
        16_683 // 59.94 Hz NTSC
    }

    fn set_input(&mut self, input: u32) {
        self.apply_input(input);
    }

    fn set_extra_input(&mut self, ext: u32) {
        self.ext_input = ext;
    }

    fn set_audio_rate_adjust(&mut self, factor: f32) {
        self.audio_rate_adjust = (factor as f64).clamp(0.95, 1.05);
    }

    fn save_state(&self) -> Vec<u8> {
        let snap = JaguarSaveState {
            cpu: self.cpu.clone(),
            bus: self.bus.clone(),
            frame: self.frame,
            total_68k_cycles: self.total_68k_cycles,
        };
        let config = bincode::config::standard().with_fixed_int_encoding();
        let mut out = STATE_MAGIC.to_vec();
        if let Ok(bytes) = bincode::serde::encode_to_vec(&snap, config) {
            out.extend_from_slice(&bytes);
            out
        } else {
            Vec::new()
        }
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < 4 || &data[..4] != STATE_MAGIC {
            return Err("Invalid Atari Jaguar save state".into());
        }
        let config = bincode::config::standard().with_fixed_int_encoding();
        let (mut snap, _): (JaguarSaveState, usize) = bincode::serde::decode_from_slice(&data[4..], config)
            .map_err(|e| format!("Failed to decode Jaguar save state: {e:?}"))?;
        // Preserve skipped ROM buffers across state load
        snap.bus.boot_rom = std::mem::take(&mut self.bus.boot_rom);
        snap.bus.cart_rom = std::mem::take(&mut self.bus.cart_rom);
        self.cpu = snap.cpu;
        self.bus = snap.bus;
        self.frame = snap.frame;
        self.total_68k_cycles = snap.total_68k_cycles;
        self.audio_out.clear();
        self.audio_frac = 0.0;
        self.sync_eeprom_bytes();
        Ok(())
    }

    fn load_sram(&mut self, data: &[u8]) {
        for i in 0..64 {
            let o = i * 2;
            if o + 1 < data.len() {
                self.bus.jerry.eeprom.data[i] = u16::from_be_bytes([data[o], data[o + 1]]);
            }
        }
        self.bus.jerry.eeprom.dirty = false;
        self.sync_eeprom_bytes();
    }

    fn get_sram(&self) -> Option<&[u8]> {
        Some(&self.eeprom_bytes)
    }

    fn reset(&mut self) {
        self.bus.reset();
        self.cpu.reset(&mut self.bus);
        self.frame = 0;
        self.total_68k_cycles = 0;
        self.audio_out.clear();
        self.audio_frac = 0.0;
        self.last_audio_l = 0.0;
        self.last_audio_r = 0.0;
    }

    fn has_battery(&self) -> bool {
        !self.bus.cart_rom.is_empty()
    }

    fn save_battery_path(&self) -> &str {
        "user://GD_EMU/JAGUAR/Saves"
    }

    fn save_filename(&self) -> &str {
        &self.save_name
    }

    fn save_state_path(&self) -> &str {
        "user://GD_EMU/JAGUAR/States"
    }

    fn power_on(&mut self) {}

    fn power_off(&mut self) {
        self.sync_eeprom_bytes();
    }

    fn is_sram_dirty(&self) -> bool {
        self.bus.jerry.eeprom.dirty
    }

    fn clear_sram_dirty(&mut self) {
        self.bus.jerry.eeprom.dirty = false;
    }

    fn get_current_frame(&self) -> i64 {
        self.frame as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn jaguar_rom_boot() {
        let bios_path = std::env::var("JAG_BIOS")
            .expect("Set JAG_BIOS=/path/to/jagboot.rom");
        let bios = std::fs::read(&bios_path).expect("failed to read JAG_BIOS");
        let cart = match std::env::var("JAG_ROM") {
            Ok(p) => std::fs::read(&p).expect("failed to read JAG_ROM"),
            Err(_) => Vec::new(),
        };
        let frames: u64 = std::env::var("JAG_FRAMES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(60);

        let mut sys = JaguarSystem::new(bios, cart);
        println!(
            "Loaded Jaguar BIOS ({} B) + Cart ({} B) | init PC={:06X} SP={:08X}",
            sys.bus.boot_rom.len(),
            sys.bus.cart_rom.len(),
            sys.cpu.instruction_pc(),
            sys.cpu.r[15],
        );

        let diag = std::env::var_os("JAG_DIAG").is_some();
        let mut dumped_cart_gpu = false;
        let mut dumped_bios_365 = false;
        let trace_dsp = std::env::var_os("JAG_DSP_TRACE").is_some();
//        let mut dsp_trace = Vec::new();
        let mut dsp_done = false;

        for f in 1..=frames {
            let prev_gpu_starts = sys.bus.gpu.starts;
            if f == 2040 && std::env::var_os("JAG_BLIT_LOG").is_some() {
    sys.bus.watch_on = true;
    sys.bus.watch_hits = 0;
    sys.bus.blitter.trace = true;
    sys.bus.blitter.trace_count = 0;
}
if f >= 2098 && std::env::var_os("JAG_TEAR").is_some() {
    sys.op.trace_gpu_obj = true;
    sys.step_frame_diag_tear(true);
    
} else {
    sys.step_frame();
}
          
            // 1. BIOS Object List at frame 365 (while ATARI text is active)
            if diag && !dumped_bios_365 && f == 365 {
                dumped_bios_365 = true;
                println!("=== BIOS FRAME 365 (OLP={:08X} VMODE={:04X}) ===", sys.bus.olp, sys.bus.vmode);
                let mut a = sys.bus.olp & 0x00FF_FFF8;
                for _ in 0..12 {
                    let p0 = sys.bus.read_phrase(a);
                    let t = p0 & 7;
                    let p1 = if t <= 1 { sys.bus.read_phrase(a + 8) } else { 0 };
                    let p2 = if t == 1 { sys.bus.read_phrase(a + 16) } else { 0 };
                    println!("  OL {a:06X}: t={t} p0={p0:016X} p1={p1:016X} p2={p2:016X}");
                    if t == 4 { break; }
                    let link = (((p0 >> 24) & 0x7_FFFF) as u32) << 3;
                    a = if t <= 1 { link } else { a + 8 };
                    if a == 0 { break; }
                }
            }

            // 2. Cart GPU entry (captures Bubsy's RNC decompressor code + params)
           /* if diag && !dumped_cart_gpu && f >= 490 && sys.bus.gpu.starts > prev_gpu_starts
                && sys.cpu.instruction_pc() >= 0x800000
            {
                dumped_cart_gpu = true;
                println!(
                    "=== CART GPU START @ frame {f} (starts={}, PC={:06X} flags={:08X}) ===",
                    sys.bus.gpu.starts, sys.bus.gpu.pc, sys.bus.gpu.flags
                );
                println!("  68K A={:08X?} D={:08X?}", &sys.cpu.r[8..16], &sys.cpu.r[0..8]);
                println!("  GPU_RAM F03000..F03140:");
                for a in (0x00F03000..0x00F03140u32).step_by(16) {
                    print!("    {a:06X}:");
                    for o in (0..16u32).step_by(2) {
                        print!(" {:04X}", sys.bus.read16(a + o));
                    }
                    println!();
                }
                println!("  GPU_RAM F03420..F03460:");
                for a in (0x00F03420..0x00F03460u32).step_by(16) {
                    print!("    {a:06X}:");
                    for o in (0..16u32).step_by(4) {
                        print!(" {:08X}", sys.bus.read32(a + o));
                    }
                    println!();
                }
            }
            */
            if f == 1 || f == 5 || f % 15 == 0 || f == frames {
                println!(
                    "frame {:3}: PC={:06X} SR={:04X} stopped={} halted={} ROMHI={} OLP={:08X}({}w) VMODE={:04X} VI={:04X} INT1={:02X}/{:02X} PIT=({:04X},{:04X}) GPU_PC={:06X}(starts={},steps={},ctrl={:X}) DSP_PC={:06X}(starts={},steps={},ctrl={:X}) BLIT={} OP(vdb={:X}..{:X} bmp={} scl={} br={} gpu={} stp={}) I2S={}",
                    f,
                    sys.cpu.instruction_pc(),
                    sys.cpu.sr,
                    sys.cpu.stopped as u8,
                    sys.cpu.halted as u8,
                    sys.bus.romhi() as u8,
                    sys.bus.olp,
                    sys.bus.olp_writes,
                    sys.bus.vmode,
                    sys.bus.vi,
                    sys.bus.int1_pending,
                    sys.bus.int1_enable,
                    sys.bus.pit0,
                    sys.bus.pit1,
                    sys.bus.gpu.pc,
                    sys.bus.gpu.starts,
                    sys.bus.gpu.steps,
                    sys.bus.gpu.ctrl,
                    sys.bus.dsp.pc,
                    sys.bus.dsp.starts,
                    sys.bus.dsp.steps,
                    sys.bus.dsp.ctrl,
                    sys.bus.blitter.cmds_executed,
                    sys.bus.vdb,
                    sys.bus.vde,
                    sys.op.bitmaps_drawn,
                    sys.op.scaled_drawn,
                    sys.op.branches_taken,
                    sys.op.gpu_objs,
                    sys.op.stops,
                    sys.bus.jerry.i2s_ticks,
                );
            }
        }

                if std::env::var_os("JAG_TEAR").is_some() {
            let a3 = sys.bus.read32(0x001F_FFF8);
            println!("=== OL MGR a3={a3:06X} FFF4={:08X} vbl_4290={:08X} ===",
                sys.bus.read32(0x001F_FFF4), sys.bus.read32(0x0000_4290));
            print!("  a3[0..20]:");
            for o in (0..0x20u32).step_by(4) {
                print!(" {:08X}", sys.bus.read32(a3 + o));
            }
            println!();

            // Count nodes in (a3)'s linked list to see why 015D50..015D86 took 59 half-lines
            let mut p = sys.bus.read32(a3);
            let mut nodes = 0u32;
            let mut active = 0u32;
            while p != 0 && nodes < 512 {
                nodes += 1;
                if (sys.bus.read32(p + 0x14) as i32) >= 0 {
                    active += 1;
                }
                let next = sys.bus.read32(p);
                if next == 0 || next == p { break; }
                p = next;
            }
            println!("  sprite list: total_nodes={nodes} active_z>=0={active}");

            // Find every 68k code reference to VBlank counter $00004290 in 0x004000..0x030000
            println!("=== 68K REFS TO $00004290 ===");
            for a in (0x004000..0x030000u32).step_by(2) {
                if sys.bus.read32(a) == 0x0000_4290 {
                    let start = a.saturating_sub(0x14) & !1;
                    print!("  @{a:06X} (code {start:06X}):");
                    for o in (0..0x38u32).step_by(2) {
                        print!(" {:04X}", sys.bus.read16(start + o));
                    }
                    println!();
                }
            }
        }

        if diag {
            let pc68 = sys.cpu.instruction_pc();
            println!("=== 68K @ {pc68:06X} ===");
            let base68 = pc68.saturating_sub(0x30);
            for a in (base68..base68 + 0x60).step_by(16) {
                print!("  {a:06X}:");
                for o in (0..16u32).step_by(2) {
                    print!(" {:04X}", sys.bus.read16(a + o));
                }
                println!();
            }
            println!("  D={:08X?} A={:08X?}", &sys.cpu.r[0..8], &sys.cpu.r[8..16]);

            let dpc = sys.bus.dsp.pc;
            println!("=== DSP @ {dpc:06X} flags={:08X} ctrl={:08X} ===", sys.bus.dsp.flags, sys.bus.dsp.ctrl);
            let dbase = dpc.saturating_sub(0x60);
            for a in (dbase..dbase + 0x70).step_by(16) {
                print!("  {a:06X}:");
                for o in (0..16u32).step_by(2) {
                    print!(" {:04X}", sys.bus.read16(a + o));
                }
                println!();
            }
        }

        if std::env::var_os("JAG_OL").is_some() {
            println!(
                "=== OBJECT LIST @ frame {} (OLP={:08X} VMODE={:04X} VDB={:X} VDE={:X} VBB={:X} HDB1={:X} HDE={:X}) ===",
                frames, sys.bus.olp, sys.bus.vmode, sys.bus.vdb, sys.bus.vde, sys.bus.vbb, sys.bus.hdb1, sys.bus.hde
            );
            let mut a = sys.bus.olp & 0x00FF_FFF8;
            for _ in 0..32 {
                let p0 = sys.bus.read_phrase(a);
                let t = p0 & 7;
                let ypos = (p0 >> 3) & 0x7FF;
                let h = (p0 >> 14) & 0x3FF;
                let link = (((p0 >> 24) & 0x7_FFFF) as u32) << 3;
                let data = (((p0 >> 43) & 0x1F_FFFF) as u32) << 3;
                match t {
                    0 | 1 => {
                        let p1 = sys.bus.read_phrase(a + 8);
                        let p2 = if t == 1 { sys.bus.read_phrase(a + 16) } else { 0 };
                        let xpos = (p1 & 0xFFF) as u16;
                        let depth = (p1 >> 12) & 7;
                        let pitch = (p1 >> 15) & 7;
                        let dw = (p1 >> 18) & 0x3FF;

                        if t == 1 && h >= 80 && std::env::var_os("JAG_SPRITE").is_some() {
    let sw = (dw * 4) as usize;
    let sh = h as usize;
    let mut out = format!("P6\n{sw} {sh}\n255\n").into_bytes();
    for row in 0..sh {
        for col in 0..sw {
            let px = sys.bus.read16(data + ((row * sw + col) * 2) as u32);
            let rgb = if px == 0 { 0 } else {
                let y = (px & 0xFF) as u8;
                ((y as u32) << 16) | ((y as u32) << 8) | (y as u32) // grayscale Y check
            };
            out.push(((rgb >> 16) & 0xFF) as u8);
            out.push(((rgb >> 8) & 0xFF) as u8);
            out.push((rgb & 0xFF) as u8);
        }
    }
    let _ = std::fs::write(format!("sprite_{data:06X}.ppm"), out);
}

                        let iw = (p1 >> 28) & 0x3FF;
                        let flags = (p1 >> 45) & 0xF;
                        let fp = (p1 >> 49) & 0x3F;
                        println!(
                            "  {a:06X}: t={t} data={data:06X} y={ypos:3X} h={h:3} x={xpos:3X} dep={depth} pit={pitch} dw={dw} iw={iw} flg={flags:X} fp={fp} p2={p2:06X} -> {link:06X}"
                        );
                        a = link;
                    }
                    3 => {
                        let cc = (p0 >> 14) & 7;
                        println!("  {a:06X}: BRANCH cc={cc} y={ypos:3X} -> {link:06X}");
                        a += 8;
                    }
                    2 => { println!("  {a:06X}: GPU_INT p0={p0:016X}"); a += 8; }
                    4 => { println!("  {a:06X}: STOP p0={p0:016X}"); break; }
                    _ => { println!("  {a:06X}: OTHER t={t}"); break; }
                }
                if a == 0 { break; }
            }
        }


        sys.op.write_ppm("jaguar.ppm").expect("failed to write jaguar.ppm");
        println!("Wrote {}x{} screenshot to jaguar.ppm", sys.op.width, sys.op.height);
    }
}
