//! Booting without the IPL ("HLE boot"), as Dolphin's emulated BS2 (Boot_BS2Emu.cpp,
//! Boot.cpp, DolReader.cpp; GPL-2.0-or-later): the MSR / HID / BAT setup the IPL leaves,
//! the low-memory globals, then the disc's apploader run on the CPU (its DVD reads done
//! here) until it hands over the game's entry point. A DOL or ELF (homebrew) is loaded
//! directly.

use super::hw::{Hw, RAM_SIZE};
use crate::common::cpu::gekko::*;

/// the apploader's report function: a blr, its calls logged
const REPORT: u32 = 0x8130_0000;
const RFI: u32 = 0x4C00_0064;
/// (Dolphin's console type: the latest devkit, so OSReport goes to the UART)
const CONSOLE_TYPE: u32 = 0x1000_0006;

/// MSR / HID / BATs as the IPL leaves them
pub fn setup_cpu(cpu: &mut Gekko) {
    cpu.msr = MSR_RI | MSR_DR | MSR_IR | MSR_FP;
    cpu.spr[SPR_HID0] = 1 << 2 | 1 << 5 | 1 << 6 | 1 << 10 | HID0_DCE | 1 << 15 | 1 << 16 | 1 << 20;
    cpu.spr[SPR_HID2] = HID2_PSE | HID2_WPE | HID2_LSQE;
    // IBAT0 / DBAT0: 80000000 -> 0 (256 MB, cached); DBAT1: C0000000 -> 0 (uncached)
    cpu.spr[SPR_IBAT0U] = 0x8000_1FFF;
    cpu.spr[SPR_IBAT0U + 1] = 0x0000_0002;
    cpu.spr[SPR_DBAT0U] = 0x8000_1FFF;
    cpu.spr[SPR_DBAT0U + 1] = 0x0000_0002;
    cpu.spr[SPR_DBAT0U + 2] = 0xC000_1FFF;
    cpu.spr[SPR_DBAT0U + 3] = 0x0000_002A;
    cpu.rebuild_bats();
}

/// The globals at 80000000 the IPL sets up, and rfi at the exception vectors
pub fn setup_memory(hw: &mut Hw, cpu: &mut Gekko, pal: bool) {
    hw.set_ram32(0x20, 0x0D15_EA5E);
    hw.set_ram32(0x28, RAM_SIZE as u32);
    hw.set_ram32(0x2C, CONSOLE_TYPE);
    hw.set_ram32(0xCC, pal as u32);
    hw.set_ram32(0xD0, 0x0100_0000); // ARAM size
    hw.set_ram32(0xF8, 0x09A7_EC80); // bus clock
    hw.set_ram32(0xFC, 0x1CF7_C580); // CPU clock
    for v in [0x300u32, 0x800, 0xC00] { hw.set_ram32(v, RFI); }
    // the time base from the real time (seconds since 2000 x 40.5 MHz)
    let tb = hw.exi.ipl.rtc() as u64 * 40_500_000;
    hw.set_ram32(0x30D8, (tb >> 32) as u32);
    hw.set_ram32(0x30DC, tb as u32);
    cpu.set_time_base(tb);
}

/// Run the CPU from `addr` until it returns (LR = 0), with the report function logged.
fn run_function(cpu: &mut Gekko, hw: &mut Hw, addr: u32) -> Result<(), String> {
    cpu.pc = addr;
    cpu.spr[SPR_LR] = 0;
    let mut n = 0u64;
    while cpu.pc != 0 {
        if cpu.pc == REPORT { apploader_report(cpu, hw); }
        hw.now = cpu.cycles;
        cpu.step(hw);
        n += 1;
        if n > 500_000_000 { return Err(format!("the apploader didn't return (stuck at {:08X})", cpu.pc)); }
        // An exception: the IPL leaves rfi at the DSI, FPU and syscall vectors (apploaders
        // use sc), so those return; any other vector has nothing there.
        if cpu.pc >= 0xFFF0_0000 || (cpu.pc != 0 && cpu.pc < 0x3000 && hw.ram32(cpu.pc) != RFI) {
            return Err(format!("the apploader crashed (exception at {:08X}, SRR0 {:08X}, SRR1 {:08X})",
                cpu.pc, cpu.spr[SPR_SRR0], cpu.spr[SPR_SRR1]));
        }
    }
    Ok(())
}

/// A C string from RAM (a virtual address)
pub fn c_string(hw: &Hw, a: u32, max: usize) -> String {
    let mut s = Vec::new();
    for k in 0..max as u32 {
        let b = hw.ram[Hw::ram_index(a.wrapping_add(k))];
        if b == 0 { break; }
        s.push(b);
    }
    String::from_utf8_lossy(&s).to_string()
}

/// A printf with the arguments in r4.. (just %d %u %x %X %s %c %p and widths)
pub fn printf(cpu: &Gekko, hw: &Hw, fmt: &str, first_arg: usize) -> String {
    let mut out = String::new();
    let mut arg = first_arg;
    let mut next = || { let v = if arg <= 10 { cpu.gpr[arg] } else { 0 }; arg += 1; v };
    let mut it = fmt.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' { out.push(c); continue; }
        let mut spec = String::new();
        while let Some(&d) = it.peek() {
            if d.is_ascii_digit() || d == '-' || d == '.' || d == 'l' || d == 'h' || d == '#' { spec.push(d); it.next(); } else { break; }
        }
        let width: usize = spec.trim_start_matches(['-', '0', '#']).split('.').next().unwrap_or("").trim_end_matches(['l', 'h']).parse().unwrap_or(0);
        let zero = spec.starts_with('0');
        let pad = |s: String| if s.len() >= width { s } else if zero { format!("{}{s}", "0".repeat(width - s.len())) } else { format!("{}{s}", " ".repeat(width - s.len())) };
        match it.next() {
            Some('d') | Some('i') => out += &pad((next() as i32).to_string()),
            Some('u') => out += &pad(next().to_string()),
            Some('x') => out += &pad(format!("{:x}", next())),
            Some('X') => out += &pad(format!("{:X}", next())),
            Some('p') => out += &format!("{:08x}", next()),
            Some('c') => out.push(next() as u8 as char),
            Some('s') => { let a = next(); out += &c_string(hw, a, 256); }
            Some('%') => out.push('%'),
            Some(o) => { out.push('%'); out.push(o); }
            None => out.push('%'),
        }
    }
    out
}

fn apploader_report(cpu: &Gekko, hw: &mut Hw) {
    let fmt = c_string(hw, cpu.gpr[3], 512);
    let s = printf(cpu, hw, &fmt, 4);
    crate::dlog!("GC apploader: {}", s.trim_end());
    hw.apploader_log.push(s.trim_end().to_string());
}

/// Region from the game id's 4th letter
pub fn is_pal(game_id: &str) -> bool { matches!(game_id.as_bytes().get(3), Some(b'P' | b'D' | b'F' | b'S' | b'I' | b'X' | b'Y' | b'U' | b'H')) }

/// The disc boot: returns the game's entry point
pub fn boot_disc(cpu: &mut Gekko, hw: &mut Hw) -> Result<u32, String> {
    let mut header = [0u8; 0x60];
    if !hw.di.read_disc(0, &mut header) { return Err("can't read the disc header".into()); }
    let id: [u8; 0x20] = header[..0x20].try_into().unwrap();
    let title = String::from_utf8_lossy(&header[0x20..]).trim_end_matches('\0').trim().to_string();
    let game_id = String::from_utf8_lossy(&id[0..6]).to_string();
    let pal = is_pal(&game_id);
    setup_cpu(cpu);
    setup_memory(hw, cpu, pal);
    hw.vi.preset(!pal);
    // the disc ID at 80000000
    hw.ram_write(0, &id);
    cpu.gpr[1] = if pal { 0x815E_DCA8 } else { 0x8156_6550 };
    cpu.gpr[2] = if pal { 0x814B_5B20 } else { 0x8146_5CC0 };
    cpu.gpr[13] = if pal { 0x814B_4FC0 } else { 0x8146_5320 };
    // the apploader: header at 2440, code after it, loaded at 81200000
    let mut h = [0u8; 0x20];
    if !hw.di.read_disc(0x2440, &mut h) { return Err("can't read the apploader".into()); }
    let be = |o: usize| u32::from_be_bytes(h[o..o + 4].try_into().unwrap());
    let (entry, size, trailer) = (be(0x10), be(0x14), be(0x18));
    if entry == u32::MAX || size.wrapping_add(trailer) == u32::MAX || size + trailer > 0x10_0000 { return Err("the apploader header is bad".into()); }
    let mut code = vec![0u8; (size + trailer) as usize];
    if !hw.di.read_disc(0x2460, &mut code) { return Err("can't read the apploader".into()); }
    hw.ram_write(0x0120_0000, &code);
    crate::dlog!("GC boot: {game_id} \"{title}\", apploader {} ({} bytes), entry {entry:08X}",
        String::from_utf8_lossy(&h[0..10]), size + trailer);
    let funcs = 0x8000_3100u32;
    cpu.gpr[3] = funcs;
    cpu.gpr[4] = funcs + 4;
    cpu.gpr[5] = funcs + 8;
    run_function(cpu, hw, entry)?;
    let init = hw.ram32(funcs);
    let main = hw.ram32(funcs + 4);
    let close = hw.ram32(funcs + 8);
    hw.set_ram32(REPORT & 0x01FF_FFFF, 0x4E80_0020);
    cpu.gpr[3] = REPORT;
    run_function(cpu, hw, init)?;
    let mut reads = 0;
    loop {
        cpu.gpr[3] = 0x8130_0004;
        cpu.gpr[4] = 0x8130_0008;
        cpu.gpr[5] = 0x8130_000C;
        run_function(cpu, hw, main)?;
        if cpu.gpr[3] == 0 { break; }
        let dst = hw.ram32(0x0130_0004);
        let len = hw.ram32(0x0130_0008);
        let off = hw.ram32(0x0130_000C) as u64;
        let mut buf = vec![0u8; len as usize];
        if !hw.di.read_disc(off, &mut buf) { return Err(format!("the apploader's read of {off:X} + {len:X} failed")); }
        hw.ram_write(dst & 0x01FF_FFFF, &buf);
        reads += 1;
        if reads > 10_000 { return Err("the apploader never finished".into()); }
    }
    run_function(cpu, hw, close)?;
    let game_entry = cpu.gpr[3];
    crate::dlog!("GC boot: apploader done after {reads} reads, the game starts at {game_entry:08X}");
    Ok(game_entry)
}

/// A DOL: 7 text and 11 data sections, BSS, the entry point
pub fn load_dol(hw: &mut Hw, dol: &[u8]) -> Result<u32, String> {
    if dol.len() < 0x100 { return Err("DOL too short".into()); }
    let be = |o: usize| u32::from_be_bytes(dol[o..o + 4].try_into().unwrap());
    for s in 0..18 {
        let (off, addr, size) = (be(s * 4) as usize, be(0x48 + s * 4), be(0x90 + s * 4) as usize);
        if size == 0 { continue; }
        let data = dol.get(off..off + size).ok_or("DOL section past the end of the file")?;
        hw.ram_write(addr & 0x01FF_FFFF, data);
    }
    let (bss, bss_size) = (be(0xD8), be(0xDC) as usize);
    if bss_size > 0 && bss_size < 32 << 20 { hw.ram_write(bss & 0x01FF_FFFF, &vec![0u8; bss_size]); }
    Ok(be(0xE0))
}

/// A 32-bit big-endian PowerPC ELF: the PT_LOAD segments
pub fn load_elf(hw: &mut Hw, elf: &[u8]) -> Result<u32, String> {
    if elf.len() < 52 || &elf[0..4] != b"\x7FELF" || elf[4] != 1 || elf[5] != 2 { return Err("not a 32-bit big-endian ELF".into()); }
    let be32 = |o: usize| u32::from_be_bytes(elf[o..o + 4].try_into().unwrap());
    let be16 = |o: usize| u16::from_be_bytes(elf[o..o + 2].try_into().unwrap()) as usize;
    let (phoff, phentsize, phnum) = (be32(28) as usize, be16(42), be16(44));
    for k in 0..phnum {
        let p = phoff + k * phentsize;
        if p + 32 > elf.len() { break; }
        if be32(p) != 1 { continue; }
        let (off, vaddr, filesz, memsz) = (be32(p + 4) as usize, be32(p + 8), be32(p + 16) as usize, be32(p + 20) as usize);
        let data = elf.get(off..off + filesz).ok_or("ELF segment past the end")?;
        hw.ram_write(vaddr & 0x01FF_FFFF, data);
        if memsz > filesz { hw.ram_write((vaddr + filesz as u32) & 0x01FF_FFFF, &vec![0u8; memsz - filesz]); }
    }
    Ok(be32(24))
}

/// Homebrew: the same CPU / memory setup, then straight to the entry point
pub fn boot_executable(cpu: &mut Gekko, hw: &mut Hw, data: &[u8]) -> Result<u32, String> {
    setup_cpu(cpu);
    setup_memory(hw, cpu, false);
    hw.vi.preset(true);
    let entry = if data.starts_with(b"\x7FELF") { load_elf(hw, data)? } else { load_dol(hw, data)? };
    // a stack (homebrew's crt0 sets its own; as Dolphin's executable boot)
    cpu.gpr[1] = 0x816F_FFF0;
    crate::dlog!("GC boot: executable, entry {entry:08X}");
    Ok(entry)
}
