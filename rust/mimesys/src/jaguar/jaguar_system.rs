//! Atari Jaguar top-level system and scanline scheduler.

use crate::common::cpu::m68000::M68000;
use crate::jaguar::bus::{JaguarBus, INT_VIDEO};

// NTSC timing: 13.29545 MHz 68000, 262.5 lines = 525 half-lines @ 59.94 Hz (~423 cycles/half-line)
const NTSC_HALF_LINES: u16 = 525;
const CYCLES_PER_HALF_LINE: i32 = 423;

pub struct JaguarSystem {
    pub cpu: M68000,
    pub bus: JaguarBus,
    pub frame: u64,
    pub total_68k_cycles: u64,
}

impl JaguarSystem {
    pub fn new(boot_rom: Vec<u8>, cart_rom: Vec<u8>) -> Self {
        let mut bus = JaguarBus::new(boot_rom, cart_rom);
        let mut cpu = M68000::new();
        cpu.reset(&mut bus);
        Self {
            cpu,
            bus,
            frame: 0,
            total_68k_cycles: 0,
        }
    }

    pub fn reset(&mut self) {
        self.bus.reset();
        self.cpu.reset(&mut self.bus);
        self.frame = 0;
        self.total_68k_cycles = 0;
    }

    pub fn run_frame(&mut self) {
        for half_line in 0..NTSC_HALF_LINES {
            self.bus.vc = half_line;
            if half_line == self.bus.vi {
                self.bus.raise_tom_irq(INT_VIDEO);
            }

            let mut budget = CYCLES_PER_HALF_LINE;
            while budget > 0 {
                self.cpu.ipl = self.bus.cpu_ipl();
                let used = self.cpu.step(&mut self.bus) as i32;
                budget -= used;
                self.total_68k_cycles += used as u64;
                // Keep HC roughly advancing across the scanline
                self.bus.hc = (((CYCLES_PER_HALF_LINE - budget).max(0)) as u16) & 0x3FF;
            }
        }
        self.frame += 1;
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

        for f in 1..=frames {
            sys.run_frame();
            if f == 1 || f == 5 || f % 15 == 0 || f == frames {
                println!(
                    "frame {:3}: PC={:06X} SR={:04X} stopped={} halted={} ROMHI={} OLP={:08X}({}w) VMODE={:04X} VI={:04X} INT1={:02X}/{:02X} GPU_PC={:06X}(starts={},ctrl={:X}) DSP(starts={}) BLIT={}",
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
                    sys.bus.gpu_pc,
                    sys.bus.gpu_starts,
                    sys.bus.gpu_ctrl,
                    sys.bus.dsp_starts,
                    sys.bus.blitter_cmds,
                );
            }
        }
    }
}
