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
    #[serde(skip)]
    last_exp_irq: bool,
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
            last_exp_irq: false,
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
if self.bus.b0_read_hit {
    self.bus.b0_read_hit = false;
    let pc = self.cpu.pc() & !3;
    self.bus.b0_reader_pc = pc;
    println!(
        "B0 READ @ frame={} PC={pc:08X} R0={:08X} R1={:08X} R2={:08X} R3={:08X} LR={:08X}",
        self.current_frame,
        self.cpu.r[0],
        self.cpu.r[1],
        self.cpu.r[2],
        self.cpu.r[3],
        self.cpu.r[14],
    );
for a in (0x0002_A040u32..0x0002_A160).step_by(4) {
        println!("  {a:08X}: {:08X}", self.bus.read32_peek(a));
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

//        let mut sys = ThreeDoSystem::from_rom(&[], "", &bios).unwrap();
        let mut sys = ThreeDoSystem::from_rom(&bios, &std::env::var("THREEDO_DISC").unwrap_or_default(), &bios).unwrap();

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

if let Some(sec0) = sys.bus.xbus.disc.as_mut().and_then(|d| d.read_data(0)) {
    println!("--- Disc LBA 0 (DiscLabel) ---");
    for (i, chunk) in sec0[..128].chunks(16).enumerate() {
        println!("  {:02X}: {:02X?}", i * 16, chunk);
    }
}

if let Some(sec0) = sys.bus.xbus.disc.as_mut().and_then(|d| d.read_data(0)) {
    println!("--- Disc LBA 0 (0x80..0x100 RomTags) ---");
    for (i, chunk) in sec0[0x80..0x100].chunks(16).enumerate() {
        println!("  {:02X}: {:02X?}", 0x80 + i * 16, chunk);
    }
}
if let Some(root) = sys.bus.xbus.disc.as_mut().and_then(|d| d.read_data(0x0002_C192)) {
    println!("--- Disc LBA 0x0002C192 (Root Dir) ---");
    for (i, chunk) in root[..128].chunks(16).enumerate() {
        let ascii: String = chunk
            .iter()
            .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
            .collect();
        println!("  {:02X}: {:02X?}  |{ascii}|", i * 16, chunk);
    }
}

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

println!("--- 0x001FCD10..0x001FCD30 ---");
for a in (0x001F_CD10u32..0x001F_CD30).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}
println!("--- 0x001FCDE0..0x001FCE00 ---");
for a in (0x001F_CDE0u32..0x001F_CE00).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}
println!("--- 0x001FCE00..0x001FCE20 ---");
for a in (0x001F_CE00u32..0x001F_CE20).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}

        println!("R0-R7 : {:08X?}", &sys.cpu.r[0..8]);
        println!("R8-R15: {:08X?}", &sys.cpu.r[8..16]);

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

println!(
    "pbus_dma_count={} irq1_clears={}. xbus_dma_count={}",
    sys.bus.pbus_dma_count, sys.bus.clio.irq1_clears, sys.bus.xbus_dma_count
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

let kb = 0x0001_CB50u32;
for (label, off) in [("Folios", 0x7Cu32), ("Tasks", 0x88u32)] {
    let list = sys.bus.read32_peek(kb + off);
    let tail = list + 0x18;
    let mut node = sys.bus.read32_peek(list + 0x14);
    let mut items = Vec::new();
    for _ in 0..32 {
        if node < 0x0001_0000 || node >= 0x0020_0000 || node == tail { break; }
        let name = read_cstr(&sys.bus, sys.bus.read32_peek(node + 0x10));
        if !name.is_empty() { items.push(format!("{name}@{node:08X}")); }
        node = sys.bus.read32_peek(node);
    }
    println!("{label}: {}", items.join(", "));
}

println!("--- code @ 0x001FCD30..0x001FCD45 ---");
for a in (0x001F_CD30u32..0x001F_CD45).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}

println!("--- code @ 0x001FCE00..0x001FCE15 ---");
for a in (0x001F_CE00u32..0x001F_CE15).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}

println!("--- Unique CCBs ({}) ---", sys.bus.cel_log.len());
        for (flags, pixc, pre0, pre1) in &sys.bus.cel_log {
            println!("  flags={flags:08X} pixc={pixc:08X} pre0={pre0:08X} pre1={pre1:08X}");
        }

let shell_g = sys.bus.read32_peek(0x0005_04F0);
let ioreq_item = sys.bus.read32_peek(shell_g + 0xDC);
println!("shell_g={shell_g:08X} ioreq_item={ioreq_item:08X}");

let nonzero_vram = sys.bus.vram.chunks_exact(4).filter(|c| *c != [0, 0, 0, 0]).count();
println!("VRAM non-zero words: {nonzero_vram} / {}", sys.bus.vram.len() / 4);

        println!("Unhandled MMIO ({} unique):", sys.bus.unhandled_mmio.len());
        for (kind, addr) in &sys.bus.unhandled_mmio {
            println!("  {kind} 0x{addr:08X}");
        }

        let rpc = sys.bus.pbus_reader_pc & !3;
println!("pbus_reader_pc={rpc:08X} pbus_reads_late={}", sys.bus.pbus_reads_late);
if rpc >= 0x20 {
    for a in (rpc - 0x20..rpc + 0x40).step_by(4) {
        println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
    }
}

println!("--- Control Port handler @ 0x00025CC0..0x00025DF0 ---");
for a in (0x0002_5CC0u32..0x0002_5DF0).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}
println!("--- 0x0006DCF8..0x0006DD08 ---");
for a in (0x0006_DCF8u32..0x0006_DD08).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}

let bpc = sys.bus.b0_reader_pc & !3;
println!("b0_reader_pc={bpc:08X}");
if bpc >= 0x20 {
    for a in (bpc - 0x20..bpc + 0x40).step_by(4) {
        println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
    }
}
println!("--- spin loop @ 0x0009B800..0x0009B840 ---");
for a in (0x0009_B800u32..0x0009_B840).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
}

println!("--- eventbroker parser @ 0x00069990..0x00069AE0 ---");
for a in (0x0006_9990u32..0x0006_9AE0).step_by(4) {
    println!("  {a:08X}: {:08X}", sys.bus.read32_peek(a));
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