//! Nintendo 64 system: VR4300 @ 93.75 MHz, 8 MB RDRAM, MI/PI/RI/SI/VI, PIF Joybus.

use std::path::Path;
use serde::{Deserialize, Serialize};

use crate::common::cpu::vr4300::Vr4300;
use crate::common::input as pad;
use crate::common::system::{DisplayInfo, Rotation, System};
use crate::n64::bus::N64Bus;
use crate::n64::normalize_rom;

pub const CPU_CLOCK: u64 = 93_750_000;
pub const CYCLES_PER_FRAME: u64 = CPU_CLOCK / 60;
const STATE_MAGIC: &[u8; 4] = b"N641";
const SAMPLE_RATE: u32 = 44_100;

#[derive(Serialize, Deserialize)]
struct N64State<C, B> {
    cpu: C,
    bus: B,
    frame: u64,
}

#[derive(Serialize, Deserialize)]
pub struct N64System {
    pub cpu: Vr4300,
    pub bus: N64Bus,
    current_frame: u64,
    filename: String,
    save_battery_path: String,
    save_state_path: String,
    rate_adjust: f32,
    #[serde(skip)]
    audio_out: Vec<f32>,
}

impl N64System {
    pub fn from_rom(rom: &[u8], filename: &str) -> Result<Self, String> {
        let normalized = normalize_rom(rom)?;
        let stem = if !filename.is_empty() {
            Path::new(filename)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(filename)
                .to_string()
        } else {
            "n64_rom".to_string()
        };

        let mut sys = Self {
            cpu: Vr4300::new(),
            bus: N64Bus::new(normalized),
            current_frame: 0,
            filename: stem,
            save_battery_path: "user://GD_EMU/N64/Save".to_string(),
            save_state_path: "user://GD_EMU/N64/State".to_string(),
            rate_adjust: 1.0,
            audio_out: Vec::with_capacity(2048),
        };
        sys.reset();
        Ok(sys)
    }

    fn map_buttons(m: u32) -> u16 {
        let mut btn: u16 = 0;
        if m & pad::A != 0      { btn |= 1 << 15; }
        if m & pad::B != 0      { btn |= 1 << 14; }
        if m & pad::SELECT != 0 { btn |= 1 << 13; } // Z
        if m & pad::START != 0  { btn |= 1 << 12; }
        if m & pad::UP != 0     { btn |= 1 << 11; }
        if m & pad::DOWN != 0   { btn |= 1 << 10; }
        if m & pad::LEFT != 0   { btn |= 1 << 9;  }
        if m & pad::RIGHT != 0  { btn |= 1 << 8;  }
        if m & pad::L != 0      { btn |= 1 << 5;  }
        if m & pad::R != 0      { btn |= 1 << 4;  }
        if m & pad::Y != 0      { btn |= 1 << 3;  } // C-Up
        if m & pad::X != 0      { btn |= 1 << 2;  } // C-Down
        btn
    }

    pub fn set_stick(&mut self, port: usize, x: i8, y: i8) {
        if let Some(p) = self.bus.pif.ports.get_mut(port) {
            p.stick_x = x;
            p.stick_y = y;
        }
    }
}

impl System for N64System {
    fn run_frame(&mut self, input: u32) {
        self.set_input(input);

        let total_lines = self.bus.vi.total_lines();
        let cycles_per_line = CYCLES_PER_FRAME / (total_lines as u64);

        for line in 0..total_lines {
            self.bus.vi.start_line(line, &mut self.bus.mi);
            let target = self.cpu.cycles + cycles_per_line;
            while self.cpu.cycles < target {
                self.cpu.step(&mut self.bus);
            }
        }

        self.bus.vi.render_frame(&self.bus.rdram);

        // Silence stub until Stage 6 AI audio
        let samples = ((SAMPLE_RATE as f32 / 60.0) * self.rate_adjust).round().max(1.0) as usize;
        self.audio_out.clear();
        self.audio_out.resize(samples * 2, 0.0);
        self.current_frame += 1;
    }

    fn set_input(&mut self, m: u32) {
        self.bus.pif.ports[0].buttons = Self::map_buttons(m);
        let p2 = pad::player2(m);
        if p2 != 0 {
            self.bus.pif.ports[1].connected = true;
        }
        self.bus.pif.ports[1].buttons = Self::map_buttons(p2);
    }

    fn framebuffer(&self) -> &[u8] {
        &self.bus.vi.framebuffer
    }

    fn display_info(&self) -> DisplayInfo {
        let w = self.bus.vi.fb_width as i32;
        let h = self.bus.vi.fb_height as i32;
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
        SAMPLE_RATE
    }

    fn frame_time_usec(&self) -> i64 {
        (CYCLES_PER_FRAME * 1_000_000 / CPU_CLOCK) as i64
    }

    fn set_audio_rate_adjust(&mut self, factor: f32) {
        self.rate_adjust = factor;
    }

    fn reset(&mut self) {
        self.bus.boot_hle(&mut self.cpu);
        self.current_frame = 0;
        self.audio_out.clear();
    }

    fn save_state(&self) -> Vec<u8> {
        let mut out = STATE_MAGIC.to_vec();
        let config = bincode::config::standard().with_fixed_int_encoding();
        match bincode::serde::encode_to_vec(
            &N64State { cpu: &self.cpu, bus: &self.bus, frame: self.current_frame },
            config,
        ) {
            Ok(b) => { out.extend(b); out }
            Err(_) => Vec::new(),
        }
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        if data.len() < 4 || &data[..4] != STATE_MAGIC {
            return Err("not an N64 save state".into());
        }
        let config = bincode::config::standard().with_fixed_int_encoding();
        let (s, _): (N64State<Vr4300, N64Bus>, _) =
            bincode::serde::decode_from_slice(&data[4..], config)
                .map_err(|e| format!("couldn't decode N64 save state: {e:?}"))?;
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
    fn is_sram_dirty(&self) -> bool { self.bus.save.dirty }
    fn clear_sram_dirty(&mut self) { self.bus.save.dirty = false; }
    fn get_sram(&self) -> Option<&[u8]> { Some(self.bus.save.persist_slice()) }
    fn load_sram(&mut self, data: &[u8]) {
        self.bus.save.load_persist(data);
    }
    fn get_current_frame(&self) -> i64 { self.current_frame as i64 }
    fn power_on(&mut self) {}
    fn power_off(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::n64::bus::put_be32;

    fn make_synthetic_rom(entry: u32, code: &[u32]) -> Vec<u8> {
        let mut rom = vec![0u8; 0x2000];
        put_be32(&mut rom, 0x00, 0x8037_1240); // .z64 magic
        put_be32(&mut rom, 0x08, entry);       // entry point
        for (i, &w) in code.iter().enumerate() {
            put_be32(&mut rom, 0x1000 + i * 4, w);
        }
        rom
    }

    #[test]
    fn rom_normalization_handles_z64_v64_n64() {
        let z64 = make_synthetic_rom(0x8000_0400, &[0x1234_5678]);

        let mut v64 = z64.clone();
        for c in v64.chunks_exact_mut(2) { c.swap(0, 1); }
        assert_eq!(normalize_rom(&v64).unwrap(), z64);

        let mut n64 = z64.clone();
        for c in n64.chunks_exact_mut(4) { c.reverse(); }
        assert_eq!(normalize_rom(&n64).unwrap(), z64);
    }

    #[test]
    fn synthetic_rom_boots_configures_vi_and_renders_pixel() {
        // Program at 0x8000_0400:
        //   Write RGBA5551 pure red (0xF801) to framebuffer @ 0xA010_0000
        //   Configure VI: ORIGIN=0x0010_0000, WIDTH=320, H_START=0x006C_02EC,
        //   V_START=0x0025_01FF, X_SCALE=0x200, Y_SCALE=0x400, STATUS=2 (16-bit)
        //   Loop forever
        let code = [
            0x3C01_A010, // LUI  at, 0xA010
            0x3402_F801, // ORI  v0, zero, 0xF801 (red RGBA5551)
            0xA422_0000, // SH   v0, 0(at)
            0x3C03_A440, // LUI  v1, 0xA440 (VI base)
            0x3C04_0010, // LUI  a0, 0x0010
            0xAC64_0004, // SW   a0, 0x04(v1) -> VI_ORIGIN
            0x3404_0140, // ORI  a0, zero, 320
            0xAC64_0008, // SW   a0, 0x08(v1) -> VI_WIDTH
            0x3C04_006C, // LUI  a0, 0x006C
            0x3484_02EC, // ORI  a0, a0, 0x02EC
            0xAC64_0024, // SW   a0, 0x24(v1) -> VI_H_START
            0x3C04_0025, // LUI  a0, 0x0025
            0x3484_01FF, // ORI  a0, a0, 0x01FF
            0xAC64_0028, // SW   a0, 0x28(v1) -> VI_V_START
            0x3404_0200, // ORI  a0, zero, 0x0200
            0xAC64_0030, // SW   a0, 0x30(v1) -> VI_X_SCALE
            0x3404_0400, // ORI  a0, zero, 0x0400
            0xAC64_0034, // SW   a0, 0x34(v1) -> VI_Y_SCALE
            0x3404_0002, // ORI  a0, zero, 2 (16-bit RGBA5551)
            0xAC64_0000, // SW   a0, 0x00(v1) -> VI_STATUS
            0x1000_FFFF, // BEQ  zero, zero, -1 (spin)
            0x0000_0000, // NOP
        ];
        let rom = make_synthetic_rom(0x8000_0400, &code);
        let mut sys = N64System::from_rom(&rom, "test.z64").unwrap();
        sys.run_frame(0);

        let info = sys.display_info();
        assert_eq!(info.visible_width, 320);
        assert!(info.visible_height >= 237 && info.visible_height <= 240);
        assert_eq!(&sys.framebuffer()[0..4], &[255, 0, 0, 255]);
    }

    /// Headless N64 ROM boot harness (for Peter Lemon CPU/FPU tests, n64-systemtest, or retail ROMs).
    /// Usage:
    ///   N64_ROM=/path/to/rom.z64 N64_FRAMES=120 N64_SHOT=n64.ppm \
    ///     cargo test --release --lib n64_rom_boot -- --ignored --nocapture
    #[test]
    #[ignore]
    fn n64_rom_boot() {
        let Ok(rom_path) = std::env::var("N64_ROM") else {
            eprintln!("Set N64_ROM=/path/to/rom.z64");
            return;
        };
        let frames: u32 = std::env::var("N64_FRAMES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(120);

        let rom = std::fs::read(&rom_path).expect("failed to read N64_ROM");
        let mut sys = N64System::from_rom(&rom, &rom_path).expect("N64 init failed");
        println!(
            "Loaded N64 ROM '{}' ({} bytes) CIC={:?} entry={:016X}",
            rom_path,
            sys.bus.rom.len(),
            sys.bus.cic,
            sys.cpu.pc,
        );

        for f in 0..frames {
            sys.run_frame(0);
            if f == 0 || (f + 1) % 30 == 0 {
                println!(
                    "frame {:>4}: PC={:08X} SR={:08X} MI={:02X}/{:02X} VI=(st={:X} org={:06X} w={}) pi_dma={} si_dma={}",
                    f + 1,
                    sys.cpu.pc as u32,
                    sys.cpu.cop0.status(),
                    sys.bus.mi.intr,
                    sys.bus.mi.mask,
                    sys.bus.vi.status,
                    sys.bus.vi.origin,
                    sys.bus.vi.width,
                    sys.bus.pi.dma_count,
                    sys.bus.pif.si_dma_count,
                );
            }
        }

        if let Ok(out) = std::env::var("N64_SHOT") {
            let w = sys.bus.vi.fb_width;
            let h = sys.bus.vi.fb_height;
            let mut ppm = format!("P6\n{w} {h}\n255\n").into_bytes();
            for px in sys.framebuffer().chunks_exact(4) {
                ppm.extend_from_slice(&px[..3]);
            }
            std::fs::write(&out, ppm).expect("failed to write PPM");
            println!("Wrote {w}x{h} screenshot to {out}");
        }
    }

        #[test]
    fn pif_controller_pak_rumble_and_eeprom_roundtrip() {
        use crate::n64::pif::{joybus_data_crc, PakType, Pif};
        use crate::n64::save::N64Save;

        let rom = make_synthetic_rom(0x8000_0400, &[0]);
        let mut save = N64Save::for_rom(&rom); // defaults to Eeprom4k
        let mut pif = Pif::new();

        // 1. Write 32 bytes to P1 MemPak @ 0x0020 and read back
        let payload = [0x5Au8; 32];
        pif.ram.fill(0);
        pif.ram[0] = 35; // tx: cmd + 2-byte addr + 32 bytes
        pif.ram[1] = 1;  // rx: CRC
        pif.ram[2] = 0x03;
        pif.ram[3] = 0x00;
        pif.ram[4] = 0x20;
        pif.ram[5..37].copy_from_slice(&payload);
        pif.ram[38] = 0xFE;
        pif.ram[63] = 0x01;
        pif.process_commands(&mut save);
        assert_eq!(pif.ram[37], joybus_data_crc(&payload));

        pif.ram.fill(0);
        pif.ram[0] = 3;
        pif.ram[1] = 33;
        pif.ram[2] = 0x02;
        pif.ram[3] = 0x00;
        pif.ram[4] = 0x20;
        pif.ram[38] = 0xFE;
        pif.ram[63] = 0x01;
        pif.process_commands(&mut save);
        assert_eq!(&pif.ram[5..37], &payload);
        assert_eq!(pif.ram[37], joybus_data_crc(&payload));

        // 2. Switch P1 to Rumble Pak, verify probe (0x8000) & motor toggle (0xC000)
        pif.ports[0].pak = PakType::RumblePak;
        pif.ram.fill(0);
        pif.ram[0] = 35;
        pif.ram[1] = 1;
        pif.ram[2] = 0x03;
        pif.ram[3] = 0xC0;
        pif.ram[4] = 0x00;
        pif.ram[5] = 0x01;
        pif.ram[38] = 0xFE;
        pif.ram[63] = 0x01;
        pif.process_commands(&mut save);
        assert!(pif.ports[0].rumble);

        // 3. EEPROM channel 4 write + read block 3
        let eep_data = [1, 2, 3, 4, 5, 6, 7, 8];
        pif.ram.fill(0);
        pif.ram[0..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x00]); // skip ch 0..3
        pif.ram[4] = 10;
        pif.ram[5] = 1;
        pif.ram[6] = 0x05; // write EEPROM
        pif.ram[7] = 3;    // block 3
        pif.ram[8..16].copy_from_slice(&eep_data);
        pif.ram[17] = 0xFE;
        pif.ram[63] = 0x01;
        pif.process_commands(&mut save);
        assert!(save.dirty);

        pif.ram.fill(0);
        pif.ram[0..4].copy_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        pif.ram[4] = 2;
        pif.ram[5] = 8;
        pif.ram[6] = 0x04; // read EEPROM
        pif.ram[7] = 3;
        pif.ram[16] = 0xFE;
        pif.ram[63] = 0x01;
        pif.process_commands(&mut save);
        assert_eq!(&pif.ram[8..16], &eep_data);
    }

    #[test]
    fn flashram_status_erase_program_and_halfword_read_array() {
        use crate::n64::save::{N64Save, SaveType};

        let mut rom = make_synthetic_rom(0x8000_0400, &[0]);
        rom[0x3C] = b'M';
        rom[0x3D] = b'6'; // Mega Man 64 -> FlashRAM
        let mut save = N64Save::for_rom(&rom);
        assert_eq!(save.kind, SaveType::FlashRam);

        // Status mode
        save.write_cart32(0x0001_0000, 0xE100_0000);
        assert_eq!(save.read_cart32(0), 0x1111_8001);
        assert_eq!(save.read_cart32(4), 0x00C2_001E);

        // Program page 2 (byte offset 256, halfword Read Array offset 128)
        let page = [0xA5u8; 128];
        save.write_cart32(0x0001_0000, 0xB400_0000);
        save.dma_write(0, &page);
        save.write_cart32(0x0001_0000, 0xA500_0002);
        save.write_cart32(0x0001_0000, 0xD200_0000);

        // Read Array via halfword cart_off = page * 64 = 128
        save.write_cart32(0x0001_0000, 0xF000_0000);
        let mut out = [0u8; 128];
        save.dma_read(128, &mut out);
        assert_eq!(out, page);

        // Erase sector 0 -> page 2 reverts to 0xFF
        save.write_cart32(0x0001_0000, 0x4B00_0000);
        save.write_cart32(0x0001_0000, 0x7800_0000);
        save.write_cart32(0x0001_0000, 0xD200_0000);
        save.write_cart32(0x0001_0000, 0xF000_0000);
        save.dma_read(128, &mut out);
        assert_eq!(out, [0xFF; 128]);
    }
}
