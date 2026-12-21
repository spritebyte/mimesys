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
    extra_input: u32,
    #[serde(skip)]
    c_stick_btns: [u16; 4],
    #[serde(skip)]
    phys_stick: [(i8, i8); 4],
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
            extra_input: 0,
            c_stick_btns: [0; 4],
            phys_stick: [(0, 0); 4],
        };
        sys.reset();
        Ok(sys)
    }

    fn pack_pad(p: pad::Pad, z_extra: bool, c_extra: u16) -> u16 {
        let mut btn: u16 = c_extra;
        if p.a                  { btn |= 1 << 15; }
        if p.b                  { btn |= 1 << 14; }
        if p.z || p.coin || z_extra { btn |= 1 << 13; } // Z trigger
        if p.start              { btn |= 1 << 12; }
        if p.up                 { btn |= 1 << 11; }
        if p.down               { btn |= 1 << 10; }
        if p.left               { btn |= 1 << 9;  }
        if p.right              { btn |= 1 << 8;  }
        if p.l                  { btn |= 1 << 5;  }
        if p.r                  { btn |= 1 << 4;  }
        if p.y                  { btn |= 1 << 3;  } // C-Up
        if p.x                  { btn |= 1 << 2;  } // C-Down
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
            let line_start = self.cpu.cycles;
            let target = line_start + cycles_per_line;
            while self.cpu.cycles < target {
                let chunk_end = (self.cpu.cycles + 256).min(target);
//                while self.cpu.cycles < chunk_end {
//                    self.cpu.step(&mut self.bus);
//                }
                while self.cpu.cycles < chunk_end {
    let prev_pc = self.cpu.pc as u32;
    let old_w = if self.current_frame < 65 {
        u32::from_be_bytes([
            self.bus.rdram[0x2820C0], self.bus.rdram[0x2820C1],
            self.bus.rdram[0x2820C2], self.bus.rdram[0x2820C3],
        ])
    } else { 0 };
    self.cpu.step(&mut self.bus);
    if self.current_frame < 65 && std::env::var_os("N64_DIAG").is_some() {
        let new_w = u32::from_be_bytes([
            self.bus.rdram[0x2820C0], self.bus.rdram[0x2820C1],
            self.bus.rdram[0x2820C2], self.bus.rdram[0x2820C3],
        ]);
        if new_w != old_w {
            println!(
                "BK_WATCH frame={} PC={prev_pc:08X} [2820C0]: {old_w:08X} -> {new_w:08X}",
                self.current_frame
            );
        }
    }
}

                if !self.bus.rsp.is_halted() {
                    self.bus.step_rsp(170);
                }
            }
            self.bus.step_ai(self.cpu.cycles - line_start);
        }

        self.bus.vi.render_frame(&self.bus.rdram);
        self.bus.ai.finish_frame(SAMPLE_RATE, self.rate_adjust);
        self.current_frame += 1;
    }

    fn set_input(&mut self, m: u32) {
        let pads = pad::pads(m, self.extra_input);
        let p1_z = (self.extra_input & pad::EXT_P1_R2) != 0;
        let p2_z = (self.extra_input & pad::EXT_P2_R2) != 0;
        let mut p1_c = self.c_stick_btns[0];
        if (m & pad::RS_UP) != 0    { p1_c |= 1 << 3; }
        if (m & pad::RS_DOWN) != 0  { p1_c |= 1 << 2; }
        if (m & pad::RS_LEFT) != 0  { p1_c |= 1 << 1; }
        if (m & pad::RS_RIGHT) != 0 { p1_c |= 1 << 0; }

         for i in 0..4 {
            let z_ex = match i { 0 => p1_z, 1 => p2_z, _ => false };
            let c_ex = if i == 0 { p1_c } else { self.c_stick_btns[i] };
            let mut btn = Self::pack_pad(pads[i], z_ex, c_ex);

            let (px, py) = self.phys_stick[i];
            if px != 0 || py != 0 {
                self.bus.pif.ports[i].stick_x = px;
                self.bus.pif.ports[i].stick_y = py;
            } else {
                let dx = (pads[i].right as i8) - (pads[i].left as i8);
                let dy = (pads[i].up as i8) - (pads[i].down as i8);
                let mag = if dx != 0 && dy != 0 { 57 } else { 80 };
                self.bus.pif.ports[i].stick_x = dx * mag;
                self.bus.pif.ports[i].stick_y = dy * mag;
                btn &= !0x0F00;
            }

            if i > 0 && (btn != 0 || self.bus.pif.ports[i].stick_x != 0 || self.bus.pif.ports[i].stick_y != 0) {
                self.bus.pif.ports[i].connected = true;
            }
            self.bus.pif.ports[i].buttons = btn;
        }
    }

    fn set_extra_input(&mut self, ext: u32) {
        self.extra_input = ext;
    }

    fn set_analog(&mut self, port: usize, sticks: [u8; 4]) {
        if port >= 4 {
            return;
        }
        let mut sx = ((sticks[0] as i32 - 128) * 80 / 128).clamp(-80, 80) as i8;
        let mut sy = ((128 - sticks[1] as i32) * 80 / 128).clamp(-80, 80) as i8; // N64 +Y is up
        if sx.abs() < 6 { sx = 0; }
        if sy.abs() < 6 { sy = 0; }
        self.phys_stick[port] = (sx, sy);
        if port > 0 && (sx != 0 || sy != 0) {
            self.bus.pif.ports[port].connected = true;
        }
        self.bus.pif.ports[port].stick_x = sx;
        self.bus.pif.ports[port].stick_y = sy;

        // Right analog stick -> N64 C-buttons
        let mut c = 0u16;
        if sticks[3] < 64  { c |= 1 << 3; } // C-Up
        if sticks[3] > 192 { c |= 1 << 2; } // C-Down
        if sticks[2] < 64  { c |= 1 << 1; } // C-Left
        if sticks[2] > 192 { c |= 1 << 0; } // C-Right
        self.c_stick_btns[port] = c;
    }

    fn rumble(&self, port: usize) -> (u8, u8) {
        if port < 4 && self.bus.pif.ports[port].rumble {
             (255, 255)
        } else {
             (0, 0)
         }
    }

    fn set_option(&mut self, key: &str, value: i64) {
        if key == "pak" {
            self.bus.pif.ports[0].pak = match value {
                0 => crate::n64::pif::PakType::None,
                2 => crate::n64::pif::PakType::RumblePak,
                 _ => crate::n64::pif::PakType::MemPak,
             };
         }
    }

    fn memory_card(&self) -> Option<Vec<u8>> {
         Some(self.bus.pif.ports[0].mempak.clone())
    }

    fn insert_memory_card(&mut self, data: &[u8], _swap: bool) -> bool {
        let p = &mut self.bus.pif.ports[0];
        p.mempak.resize(crate::n64::pif::MEMPAK_SIZE, 0);
        if data.is_empty() {
             p.mempak.fill(0);
        } else {
            let n = data.len().min(p.mempak.len());
             p.mempak[..n].copy_from_slice(&data[..n]);
        }
        crate::n64::pif::format_mempak_if_empty(&mut p.mempak);
        p.pak = crate::n64::pif::PakType::MemPak;
        p.mempak_dirty = false;
         true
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
        self.bus.ai.drain_audio()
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
        let mut last_dp = 0u64;
        let mut dp_stall = 0u32;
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
            let cur_dp = sys.bus.rdp.sync_full_count as u64; // or whichever field prints `dp=`
            if cur_dp > 0 && cur_dp == last_dp {
                dp_stall += 1;
                if dp_stall == 60 {
                    println!(
                        "=== DP STALLED @ frame={f} dp={cur_dp} ai={} rsp={} MI={:02X}/{:02X} ===",
                        sys.bus.ai.dma_count, sys.bus.rsp.steps_executed, sys.bus.mi.intr, sys.bus.mi.mask
                    );
                    break;
                }
            } else {
                last_dp = cur_dp;
                dp_stall = 0;
            }

            if f == 0 || (f + 1) % 30 == 0 {
                println!(
                    "frame {:>4}: PC={:08X} SR={:08X} MI={:02X}/{:02X} VI=(st={:X} org={:06X} w={}) rsp={} ai={} dp={} tris={} rects={} pi_dma={} si_dma={}",
                    f + 1,
                    sys.cpu.pc as u32,
                    sys.cpu.cop0.status(),
                    sys.bus.mi.intr,
                    sys.bus.mi.mask,
                    sys.bus.vi.status,
                    sys.bus.vi.origin,
                    sys.bus.vi.width,
                    sys.bus.rsp.steps_executed,
                    sys.bus.ai.dma_count,
                    sys.bus.rdp.sync_full_count,
                    sys.bus.rdp.tri_count,
                    sys.bus.rdp.rect_count,
                    sys.bus.pi.dma_count,
                    sys.bus.pif.si_dma_count,
                );
            }
        if f == 449 {
         sys.bus.rsp.vu.op_hits.fill(0);
     }
        }

            print!("  IMEM[0..20]:");
    for a in (0..0x20usize).step_by(4) {
        let m = &sys.bus.rsp.imem;
        print!(" {:08X}", u32::from_be_bytes([m[a], m[a + 1], m[a + 2], m[a + 3]]));
    }
    println!();

if std::env::var_os("N64_DIAG").is_some() {
    let cpu_pc = sys.cpu.pc as u32;
    println!("=== CPU STUCK @ PC={cpu_pc:08X} SR={:08X} ===", sys.cpu.cop0.status());
    let base = (cpu_pc & 0x007F_FFFC).saturating_sub(0x40) as usize;
    for off in (0..0x60).step_by(4) {
        let a = base + off;
        if a + 4 <= sys.bus.rdram.len() {
            let r = &sys.bus.rdram;
            let ins = u32::from_be_bytes([r[a], r[a + 1], r[a + 2], r[a + 3]]);
            println!("  {:08X}: {ins:08X}", 0x8000_0000u32 + a as u32);
        }
    }
    print!("  CPU GPR:");
    for g in 1..32 {
        if sys.cpu.gpr[g] != 0 {
            print!(" r{g}={:08X}", sys.cpu.gpr[g] as u32);
        }
    }
        let r = &sys.bus.rdram;
    let rd32 = |a: usize| u32::from_be_bytes([r[a], r[a + 1], r[a + 2], r[a + 3]]);

    // 1. For DK64: dump 806116C0..80611788 (the check that sets $t6/$t7 -> $s3=1)
    if (sys.cpu.pc as u32) >= 0x8060_0000 {
        println!("=== DK64 806116C0..80611788 ===");
        for a in (0x6116C0..0x611788usize).step_by(4) {
            println!("  {:08X}: {:08X}", 0x8000_0000u32 + a as u32, rd32(a));
        }
    }

    // 2. For Banjo-Kazooie: locate rspboot (0x20010FC0 = `addi $1, $0, 0xFC0`) in RDRAM & ROM
    if (sys.cpu.pc as u32) == 0x8024_0828 || (sys.cpu.pc as u32) == 0x8024_082C {
        print!("BK_RSPBOOT_RDRAM:");
        for a in (0..r.len()).step_by(4) {
            if rd32(a) == 0x2001_0FC0 {
                print!(" {:06X}", a);
            }
        }
        println!();
        let rom = &sys.bus.rom;
        print!("BK_RSPBOOT_ROM:");
        for a in (0..rom.len().saturating_sub(4)).step_by(4) {
            if u32::from_be_bytes([rom[a], rom[a + 1], rom[a + 2], rom[a + 3]]) == 0x2001_0FC0 {
                print!(" {:06X}", a);
            }
        }
        println!();
        println!(
            "BK_AROUND_2820C0: 282000={:08X} 282080={:08X} 2820C0={:08X} 2821C0={:08X} 283000={:08X}",
            rd32(0x282000), rd32(0x282080), rd32(0x2820C0), rd32(0x2821C0), rd32(0x283000)
        );
    }


    let rsp_pc = sys.bus.rsp.pc & 0xFFC;
    println!(
        "=== RSP PC={rsp_pc:03X} status={:08X} DPC=(st={:08X} end={:08X} cur={:08X} stat={:08X}) ===",
        sys.bus.rsp.status,
        sys.bus.rdp.read_dpc_reg(0),
        sys.bus.rdp.read_dpc_reg(1),
        sys.bus.rdp.read_dpc_reg(2),
        sys.bus.rdp.read_dpc_reg(3),
    );
    let rbase = rsp_pc.saturating_sub(0x20) as usize;
    for off in (0..0x40).step_by(4) {
        let a = (rbase + off) & 0xFFC;
        let m = &sys.bus.rsp.imem;
        let ins = u32::from_be_bytes([m[a], m[a + 1], m[a + 2], m[a + 3]]);
        println!("  IMEM {a:03X}: {ins:08X}");
    }
    print!("  RSP GPR:");
    for g in 1..32 {
        if sys.bus.rsp.gpr[g] != 0 {
            print!(" r{g}={:08X}", sys.bus.rsp.gpr[g]);
        }
    }
    println!();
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
