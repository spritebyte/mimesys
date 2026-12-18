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
                if self.bus.clio.take_dipir_reset() {
                    println!("=== DIPIR RESET @ frame={} PC={:08X} ===", self.current_frame, self.cpu.pc());
                    let saved_sp = self.cpu.r[13];
                    let saved_lr = self.cpu.r[14];
                    self.bus.rom_overlay = true;
                    self.cpu.reset(&mut self.bus);
                    self.cpu.r[13] = saved_sp;
                    self.cpu.r[14] = saved_lr;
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
        self.bus.madam.set_joypads(p1, Some(p2));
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
        crate::threedo::threedo_bus::format_nvram_if_empty(&mut self.bus.nvram);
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
        if !disc_path.is_empty() {
            assert!(
                sys.bus.xbus.disc.is_some(),
                "THREEDO_DISC was set to '{disc_path}', but disc failed to open or path does not exist"
            );
            let d = sys.bus.xbus.disc.as_ref().unwrap();
            println!("Loaded disc '{disc_path}': tracks={} leadout={}", d.tracks.len(), d.leadout);
        }
        sys.bus.trace_mmio = true;

        let read_cstr = |bus: &ThreeDoBus, mut addr: u32| -> String {
            let mut s = String::new();
            if addr == 0 || addr >= 0x0310_0000 {
                return s;
            }
            for _ in 0..32 {
                let w = bus.read32_peek(addr & !3);
                let b = w.to_be_bytes()[(addr & 3) as usize];
                if b == 0 {
                    break;
                }
                s.push(if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' });
                addr += 1;
            }
            s
        };

        for f in 0..frames {
//            sys.run_frame(0);
            let input = if (760..=800).contains(&f) { pad::START | pad::A } else { 0 };
sys.run_frame(input);
        if f == 0 || (f + 1) % 60 == 0 {
    println!(
        "frame {:>4}: PC={:08X} CPSR={:08X} VDL={:08X} IRQ0={:08X}/{:08X} xcmd={} xdma={} ccb={}",
        f + 1,
        sys.cpu.pc(),
        sys.cpu.cpsr,
        sys.bus.madam.vdl_cur,
        sys.bus.clio.irq0_bits,
        sys.bus.clio.irq0_mask,
        sys.bus.xbus.cmd_count,
        sys.bus.xbus_dma_count,
        sys.bus.cel_log.len(),
    );
}
        }

        println!("R0-R7 : {:08X?}", &sys.cpu.r[0..8]);
        println!("R8-R15: {:08X?}", &sys.cpu.r[8..16]);
        println!(
            "MADAM: mctl={:08X} vdl_cur={:08X} vdl_next={:08X} | CLIO: vint0={} vint1={}",
            sys.bus.madam.mctl,
            sys.bus.madam.vdl_cur,
            sys.bus.madam.vdl_next,
            sys.bus.clio.vint0,
            sys.bus.clio.vint1,
        );
        println!(
            "CLIO: dma_en={:08X} IRQ0={:08X}/{:08X} IRQ1={:08X}/{:08X}",
            sys.bus.clio.dma_enable,
            sys.bus.clio.irq0_bits,
            sys.bus.clio.irq0_mask,
            sys.bus.clio.irq1_bits,
            sys.bus.clio.irq1_mask,
        );
        println!(
            "pbus_dma_count={} xbus_dma_count={} irq_clears={} irq1_clears={} status_fifo={}",
            sys.bus.pbus_dma_count,
            sys.bus.xbus_dma_count,
            sys.bus.clio.irq_clears,
            sys.bus.clio.irq1_clears,
            sys.bus.xbus.status_fifo.len(),
        );

        print!("IRQ0 clears by bit:");
        for (b, &c) in sys.bus.clio.irq0_counts.iter().enumerate() {
            if c > 0 {
                print!(" b{b}={c}");
            }
        }
        println!();

        println!("--- XBUS commands ({}) ---", sys.bus.xbus.cmd_log.len());
        for l in &sys.bus.xbus.cmd_log {
            println!("  {l}");
        }

        println!("CLIO prescale={}", sys.bus.clio.timer_prescale);
        for (i, t) in sys.bus.clio.timers.iter().enumerate() {
            if t.count != 0 || t.backup != 0 || t.flags != 0 {
                println!(
                    "  T{i:02}: count={:04X} backup={:04X} flags={:X}",
                    t.count, t.backup, t.flags
                );
            }
        }

        let kb = if read_cstr(&sys.bus, sys.bus.read32_peek(0x0001_F140 + 0x10)) == "kernel" {
    0x0001_F140u32
} else {
    0x0001_CB50u32
};
        for (label, off) in [("Folios", 0x7Cu32), ("Tasks", 0x88u32)] {
            let list = sys.bus.read32_peek(kb + off);
            if !(0x0001_0000..0x0020_0000).contains(&list) {
                continue;
            }
            let tail = list + 0x18;
            let mut node = sys.bus.read32_peek(list + 0x14);
            let mut items = Vec::new();
            for _ in 0..32 {
                if !(0x0001_0000..0x0020_0000).contains(&node) || node == tail {
                    break;
                }
                let name = read_cstr(&sys.bus, sys.bus.read32_peek(node + 0x10));
                if !name.is_empty() {
                    items.push(format!("{name}@{node:08X}"));
                }
                node = sys.bus.read32_peek(node);
            }
            println!("{label}: {}", items.join(", "));
        }

        let fs_list = 0x001F_BF00u32 + 0x94; // File folio @ 0x001FBF00
        let mut node = sys.bus.read32_peek(fs_list + 0x14);
        print!("Mounted filesystems:");
        for _ in 0..16 {
            if !(0x0001_0000..0x0020_0000).contains(&node) {
                break;
            }
            let next = sys.bus.read32_peek(node);
            if next == 0 {
                break;
            }
            let name = read_cstr(&sys.bus, sys.bus.read32_peek(node + 0x10));
            if !name.is_empty() {
                print!(" {name}@{node:08X}");
            }
            node = next;
        }
        println!();

        println!("--- Unique CCBs ({}) ---", sys.bus.cel_log.len());
        for (flags, pixc, pre0, pre1) in &sys.bus.cel_log {
            println!("  flags={flags:08X} pixc={pixc:08X} pre0={pre0:08X} pre1={pre1:08X}");
        }

        let nonzero_vram = sys.bus.vram.chunks_exact(4).filter(|c| *c != [0, 0, 0, 0]).count();
        println!("VRAM non-zero words: {nonzero_vram} / {}", sys.bus.vram.len() / 4);

        println!("Unhandled MMIO ({} unique):", sys.bus.unhandled_mmio.len());
        for (kind, addr) in &sys.bus.unhandled_mmio {
            println!("  {kind} 0x{addr:08X}");
        }

println!("--- Active DSPP DMA channels ---");
        for (ch, d) in sys.bus.madam.dspp_dma.iter().enumerate() {
            if d.cur_addr != 0 || d.next_addr != 0 {
                println!(
                    "  ch{ch:02}: cur={:08X} len={:08X} next={:08X} nlen={:08X}",
                    d.cur_addr, d.cur_len, d.next_addr, d.next_len
                );
            }
        }

        println!(
            "DSPP running={} eo[0..4]={:04X?} eo[EE]={:04X} dac=({}, {}) | XBUS fifo_len={}",
            sys.bus.clio.dspp.running,
            &sys.bus.clio.dspp.eo[..4],
            sys.bus.clio.dspp.eo[0xEE],
            sys.bus.clio.dspp.dac_l,
            sys.bus.clio.dspp.dac_r,
            sys.bus.xbus.data_fifo.len(),
        );

println!("--- Night Trap printf buffer @ 001AE5D0..001AE780 ---");
        for a in (0x001A_E5D0u32..0x001A_E780).step_by(16) {
            print!("  {a:08X}:");
            for i in 0..4u32 {
                print!(" {:08X}", sys.bus.read32_peek(a + i * 4));
            }
            print!("  |");
            for i in 0..16u32 {
                let b = sys.bus.read8_peek(a + i);
                print!("{}", if (0x20..0x7F).contains(&b) { b as char } else { '.' });
            }
            println!("|");
        }
        println!("--- Night Trap stack @ 001B8560..001B8620 ---");
        for a in (0x001B_8560u32..0x001B_8620).step_by(16) {
            print!("  {a:08X}:");
            for i in 0..4u32 {
                print!(" {:08X}", sys.bus.read32_peek(a + i * 4));
            }
            println!();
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