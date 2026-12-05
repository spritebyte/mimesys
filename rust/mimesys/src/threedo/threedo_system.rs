//! 3DO Interactive Multiplayer: ARM60 (ARMv3, big-endian) at 12.5 MHz, MADAM, CLIO,
//! VDL video, DSPP 44.1 kHz stereo audio, and XBUS CD-ROM.

use std::path::Path;
use serde::{Deserialize, Serialize};

use crate::common::cpu::arm::arm7tdmi::Arm7tdmi;
use crate::common::disc::Disc;
use crate::common::input as pad;
use crate::common::system::{DisplayInfo, Rotation, System};
use crate::threedo::clio::{FRAME_H, FRAME_W};
use crate::threedo::threedo_bus::{CYCLES_PER_FRAME, CPU_CLOCK, ThreeDoBus};

const STATE_MAGIC: &[u8; 4] = b"3DO1";
const SAMPLE_RATE: u32 = 44_100;

#[derive(Serialize, Deserialize)]
struct ThreeDoState<C, B> {
    cpu: C,
    bus: B,
    frame: u64,
}

#[derive(Serialize, Deserialize)]
pub struct ThreeDoSystem {
    pub cpu: Arm7tdmi,
    pub bus: ThreeDoBus,
    current_frame: u64,
    filename: String,
    save_battery_path: String,
    save_state_path: String,
    rate_adjust: f32,
    #[serde(skip)]
    vec_hits: [u32; 8],
    #[serde(skip)]
    pub swi_log: Vec<String>,
}

impl ThreeDoSystem {
    pub fn from_rom(rom: &[u8], filename: &str, bios: &[u8]) -> Result<Self, String> {
        // 1. Resolve BIOS: either in `bios`, or loaded directly as `rom` (BIOS-only boot)
        let bios_bytes = if !bios.is_empty() {
            bios
        } else if rom.len() == crate::threedo::threedo_bus::BIOS_SIZE && !rom.starts_with(b"MCDP") {
            rom
        } else {
            return Err("3DO requires a 1 MB BIOS image (e.g. panafz10.bin)".into());
        };

        // 2. Resolve disc: "MCDP" + UTF-8 path from Godot RomLoader, or direct path in tests
        let disc_path = if let Some(path_bytes) = rom.strip_prefix(b"MCDP") {
            std::str::from_utf8(path_bytes)
                .map_err(|_| "3DO disc path is not valid UTF-8".to_string())?
                .to_string()
        } else if !filename.is_empty() && Path::new(filename).exists() {
            filename.to_string()
        } else {
            String::new()
        };

        let disc = if !disc_path.is_empty() {
            Some(Disc::open(Path::new(&disc_path))?)
        } else {
            None
        };

        let stem = if !filename.is_empty() {
            Path::new(filename)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(filename)
                .to_string()
        } else {
            "3do_bios".to_string()
        };

        let mut sys = Self {
            cpu: Arm7tdmi::new_v3(),
            bus: ThreeDoBus::new(bios_bytes.to_vec(), disc),
            current_frame: 0,
            filename: stem,
            save_battery_path: "user://GD_EMU/3DO/Save".to_string(),
            save_state_path: "user://GD_EMU/3DO/State".to_string(),
            rate_adjust: 1.0,
            vec_hits: [0; 8],
            swi_log: Vec::new(),
        };
        sys.reset();
        Ok(sys)
    }
    /// Map `common::input` bits to a 16-bit 3DO standard joypad packet (MSB-first on PBUS).
    fn map_pad(m: u32) -> u16 {
        let mut out: u16 = 0b100 << 13; // Standard 3DO joypad ID
        if m & pad::DOWN != 0   { out |= 1 << 12; }
        if m & pad::UP != 0     { out |= 1 << 11; }
        if m & pad::RIGHT != 0  { out |= 1 << 10; }
        if m & pad::LEFT != 0   { out |= 1 << 9;  }
        if m & pad::A != 0      { out |= 1 << 8;  }
        if m & pad::B != 0      { out |= 1 << 7;  }
        if m & (pad::X | pad::Y) != 0 { out |= 1 << 6; } // 3DO C button
        if m & pad::START != 0  { out |= 1 << 5;  }      // P (Play/Pause)
        if m & pad::SELECT != 0 { out |= 1 << 4;  }      // X (Stop)
        if m & pad::R != 0      { out |= 1 << 3;  }
        if m & pad::L != 0      { out |= 1 << 2;  }
        out
    }
}

impl System for ThreeDoSystem {
    fn run_frame(&mut self, input: u32) {
        use crate::threedo::clio::TOTAL_LINES;
        self.set_input(input);

        let line_cycles = CYCLES_PER_FRAME / TOTAL_LINES as u64;
        for line in 0..TOTAL_LINES {
            self.bus.clio.start_line(line);
            let target = self.bus.cycles + line_cycles;
            while self.bus.cycles < target {
                self.cpu.fiq_line = self.bus.clio.fiq_pending();
                let before = self.bus.cycles;
                self.cpu.step(&mut self.bus);
let pc = self.cpu.pc();
if pc <= 0x1C && (pc & 3) == 0 {
    self.vec_hits[(pc / 4) as usize] += 1;
    if matches!(pc, 0x04 | 0x0C | 0x10) {
        let lr = self.cpu.r[14];
        let fault_pc = lr.saturating_sub(if pc == 0x10 { 8 } else { 4 });
        let insn = self.bus.read32_peek(fault_pc);
        println!(
            "EXCEP vec=0x{pc:02X} lr={lr:08X} fault_pc={fault_pc:08X} insn={insn:08X} cpsr={:08X} r0={:08X} r1={:08X}",
            self.cpu.cpsr, self.cpu.r[0], self.cpu.r[1]
        );
    } else if pc == 0x08 {
        let lr = self.cpu.r[14];
        let swi_pc = lr.saturating_sub(4);
        let insn = self.bus.read32_peek(swi_pc);
        if self.swi_log.len() == 20 {
            self.swi_log.remove(0);
        }
        self.swi_log.push(format!(
            "SWI #{:06X} @ {swi_pc:08X} r0={:08X} r1={:08X}",
            insn & 0x00FF_FFFF, self.cpu.r[0], self.cpu.r[1]
        ));
    }
}
                if self.bus.cycles == before {
                    self.bus.cycles += 1;
                }
                self.bus.tick();
            }
        }

        let vdl = self.bus.madam.vdl_cur;
        self.bus.clio.render_vdl(&self.bus.dram, &self.bus.vram, vdl);
        self.bus.clio.generate_audio_frame(SAMPLE_RATE, self.rate_adjust);
        self.current_frame += 1;
    }

    fn set_input(&mut self, m: u32) {
        let p1 = Self::map_pad(m);
        let p2 = Self::map_pad(pad::player2(m));
        self.bus.madam.set_joypads(p1, p2);
    }

    fn framebuffer(&self) -> &[u8] {
        &self.bus.clio.framebuffer
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            buffer_width: FRAME_W as i32,
            buffer_height: FRAME_H as i32,
            visible_x: 0,
            visible_y: 0,
            visible_width: FRAME_W as i32,
            visible_height: FRAME_H as i32,
            target_aspect_ratio: 4.0 / 3.0,
            rotation: Rotation::None,
        }
    }

    fn drain_audio(&mut self) -> Vec<f32> {
        self.bus.clio.drain_audio()
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    fn frame_time_usec(&self) -> i64 {
        (CYCLES_PER_FRAME * 1_000_000 / CPU_CLOCK) as i64
    }

    fn set_audio_rate_adjust(&mut self, factor: f32) {
        self.rate_adjust = factor;
    }

    fn reset(&mut self) {
        self.bus.reset();
        self.cpu = Arm7tdmi::new_v3();
        self.cpu.reset(&mut self.bus);
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = STATE_MAGIC.to_vec();
        let config = bincode::config::standard().with_fixed_int_encoding();
        let body = bincode::serde::encode_to_vec(
            &ThreeDoState { cpu: &self.cpu, bus: &self.bus, frame: self.current_frame },
            config,
        );
        match body {
            Ok(b) => { out.extend(b); out }
            Err(_) => Vec::new(),
        }
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < 4 || &data[..4] != STATE_MAGIC {
            return Err("not a 3DO save state".into());
        }
        let config = bincode::config::standard().with_fixed_int_encoding();
        let (s, _): (ThreeDoState<Arm7tdmi, ThreeDoBus>, _) =
            bincode::serde::decode_from_slice(&data[4..], config)
                .map_err(|e| format!("couldn't decode 3DO save state: {e:?}"))?;
        let mut bus = s.bus;
        bus.keep_static(&mut self.bus);
        self.bus = bus;
        self.cpu = s.cpu;
        self.current_frame = s.frame;
        Ok(())
    }

    fn has_battery(&self) -> bool { true }
    fn save_filename(&self) -> &str { &self.filename }
    fn save_battery_path(&self) -> &str { &self.save_battery_path }
    fn save_state_path(&self) -> &str { &self.save_state_path }
    fn is_sram_dirty(&self) -> bool { self.bus.nvram_dirty }
    fn clear_sram_dirty(&mut self) { self.bus.nvram_dirty = false; }
    fn get_sram(&self) -> Option<&[u8]> { Some(&self.bus.nvram) }
    fn load_sram(&mut self, data: &[u8]) {
        let n = data.len().min(self.bus.nvram.len());
        self.bus.nvram[..n].copy_from_slice(&data[..n]);
        self.bus.nvram_dirty = false;
    }
    fn get_current_frame(&self) -> i64 { self.current_frame as i64 }
    fn power_on(&mut self) {}
    fn power_off(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm60_executes_big_endian_boot_loop() {
        // 0x0000_0000: MOV R0, #0x42 (0xE3A00042); B . (0xEAFFFFFE)
        let mut bios = vec![0u8; crate::threedo::threedo_bus::BIOS_SIZE];
        bios[0..4].copy_from_slice(&0xE3A0_0042u32.to_be_bytes());
        bios[4..8].copy_from_slice(&0xEAFF_FFFEu32.to_be_bytes());

        let mut sys = ThreeDoSystem::from_rom(&[], "", &bios).unwrap();
        sys.run_frame(0);
        assert_eq!(sys.cpu.r[0], 0x42);
        assert_eq!(sys.cpu.pc(), 4);
        assert_eq!(sys.get_current_frame(), 1);
    }

    /// Run a real 3DO BIOS headless, print unhandled MMIO accesses + CPU state, and save a PPM.
    /// Usage:
    ///   THREEDO_BIOS=/path/to/panafz10.bin THREEDO_FRAMES=120 \
    ///     cargo test --release --lib threedo_bios_boot -- --ignored --nocapture
    #[test]
    #[ignore]
    fn threedo_bios_boot() {
        let Ok(bios_path) = std::env::var("THREEDO_BIOS") else {
            eprintln!("Set THREEDO_BIOS=/path/to/panafz10.bin");
            return;
        };
        let frames: u32 = std::env::var("THREEDO_FRAMES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);
        let disc_path = std::env::var("THREEDO_DISC").unwrap_or_default();

        let bios = std::fs::read(&bios_path).expect("failed to read THREEDO_BIOS");
        let mut sys = ThreeDoSystem::from_rom(&[], &disc_path, &bios).expect("init failed");
        sys.bus.trace_mmio = true;

        for f in 0..frames {
            sys.run_frame(0);
            if f == 0 || (f + 1) % 30 == 0 {
                println!(
                    "frame {:>3}: PC={:08X} CPSR={:08X} VDL={:08X} IRQ0={:08X}/{:08X} overlay={}",
                    f + 1,
                    sys.cpu.pc(),
                    sys.cpu.cpsr,
                    sys.bus.madam.vdl_cur,
                    sys.bus.clio.irq0_bits,
                    sys.bus.clio.irq0_mask,
                    sys.bus.rom_overlay,
                );
            }
        }

        println!("R0-R7 : {:08X?}", &sys.cpu.r[0..8]);
        println!("R8-R15: {:08X?}", &sys.cpu.r[8..16]);

    println!("--- XBUS reg writes ({}) ---", sys.bus.xbus.reg_log.len());
for l in &sys.bus.xbus.reg_log {
    println!("  {l}");
}
        println!(
    "Vectors: RST={} UND={} SWI={} PABT={} DABT={} IRQ={} FIQ={}",
    sys.vec_hits[0], sys.vec_hits[1], sys.vec_hits[2],
    sys.vec_hits[3], sys.vec_hits[4], sys.vec_hits[6], sys.vec_hits[7],
);
println!(
    "MADAM: mctl={:08X} vdl_cur={:08X} vdl_next={:08X} | CLIO: vint0={} vint1={}",
    sys.bus.madam.mctl, sys.bus.madam.vdl_cur, sys.bus.madam.vdl_next,
    sys.bus.clio.vint0, sys.bus.clio.vint1,
);
println!(
    "CLIO: dma_en={:08X} IRQ0={:08X}/{:08X} IRQ1={:08X}/{:08X}",
    sys.bus.clio.dma_enable,
    sys.bus.clio.irq0_bits, sys.bus.clio.irq0_mask,
    sys.bus.clio.irq1_bits, sys.bus.clio.irq1_mask,
);
println!("--- MADAM DMA writes ({}) ---", sys.bus.madam.dma_log.len());
for l in &sys.bus.madam.dma_log {
    println!("  {l}");
}

println!("--- XBUS commands ({}) ---", sys.bus.xbus.cmd_log.len());
for l in &sys.bus.xbus.cmd_log {
    println!("  {l}");
}

println!("CLIO prescale={}", sys.bus.clio.timer_prescale);
for (i, t) in sys.bus.clio.timers.iter().enumerate() {
    if t.count != 0 || t.backup != 0 || t.flags != 0 {
        println!("  T{i:02}: count={:04X} backup={:04X} flags={:X}", t.count, t.backup, t.flags);
    }
}

println!("CLIO irq_clears={}", sys.bus.clio.irq_clears);
println!("--- Last {} SWIs ---", sys.swi_log.len());
for s in &sys.swi_log {
    println!("  {s}");
}

println!("status_fifo len: {:04X}", sys.bus.xbus.status_fifo.len());
let read_cstr = |bus: &crate::threedo::threedo_bus::ThreeDoBus, mut addr: u32| -> String {
    let mut s = String::new();
    if addr == 0 || addr >= 0x0310_0000 { return s; }
    for _ in 0..32 {
        let w = bus.read32_peek(addr & !3);
        let b = w.to_be_bytes()[(addr & 3) as usize];
        if b == 0 { break; }
        s.push(if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' });
        addr += 1;
    }
    s
};

let kb_ptr = sys.bus.read32_peek(0x0002_C7E0);
let kb = sys.bus.read32_peek(kb_ptr);
let dev_list = sys.bus.read32_peek(kb + 0x84);
let tail = dev_list + 0x18;
let mut node = sys.bus.read32_peek(dev_list + 0x14);
println!("--- Devices in [KB+0x84] (KB={kb:08X}, list={dev_list:08X}) ---");
for _ in 0..32 {
    if node == 0 || node == tail { break; }
    let item = sys.bus.read32_peek(node + 0x14);
    let name_ptr = sys.bus.read32_peek(node + 0x10);
    println!("  node={node:08X} item={item:08X} name=\"{}\"", read_cstr(&sys.bus, name_ptr));
    node = sys.bus.read32_peek(node);
}

println!("--- XBUS unit 0 struct @ 0x001FE920 ---");
for a in (0x001F_E920u32..0x001F_E954).step_by(4) {
    println!("  +{:02X}: {:08X}", a - 0x001F_E920, sys.bus.read32_peek(a));
}

        println!("Unhandled MMIO ({} unique):", sys.bus.unhandled_mmio.len());
        for (kind, addr) in &sys.bus.unhandled_mmio {
            println!("  {kind} 0x{addr:08X}");
        }

        if let Ok(out) = std::env::var("THREEDO_SHOT") {
            let mut ppm = format!("P6\n{FRAME_W} {FRAME_H}\n255\n").into_bytes();
            for px in sys.framebuffer().chunks_exact(4) {
                ppm.extend_from_slice(&px[..3]);
            }
            std::fs::write(&out, ppm).expect("failed to write PPM");
            println!("Wrote screenshot to {out}");
        }
    }
}