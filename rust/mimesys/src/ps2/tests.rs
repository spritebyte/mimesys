use super::dmac::{self, Dmac};
use super::hw::{Hw, Sif};
use super::iop_dma::{self, IopDma};
use super::*;

/// Boot a BIOS (PS2_BIOS=path, PS2_FRAMES=n, default 120) with the debug log on, and
/// print where both CPUs ended up. `cargo test --release --lib ps2::tests::boot_bios -- --ignored --nocapture`
#[test]
#[ignore]
fn boot_bios() {
    let path = std::env::var("PS2_BIOS").expect("PS2_BIOS=path to a 4 MB BIOS");
    let frames: u64 = std::env::var("PS2_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
    let bios = std::fs::read(&path).unwrap();
    // PS2_ISO=path: boot with that disc in the drive
    let mut s = match std::env::var("PS2_ISO") {
        Ok(iso) => {
            let mut blob = crate::segacd::PATH_MAGIC.to_vec();
            blob.extend_from_slice(iso.as_bytes());
            Ps2System::from_rom(&blob, &iso, &bios).unwrap()
        }
        Err(_) => Ps2System::from_rom(&bios, &path, &[]).unwrap(),
    };
    s.set_option("debug_report", 1);
    let t = std::time::Instant::now();
    for f in 0..frames {
        s.run_frame(0);
        if f % 60 == 59 { s.report(); }
    }
    let secs = t.elapsed().as_secs_f64();
    s.report();
    let (w, h) = s.size;
    println!("GS: {} primitives, {} pixels; display {w}x{h}, PMODE {:X} DISPFB1 {:X} DISPLAY1 {:X} DISPFB2 {:X} DISPLAY2 {:X}",
        s.hw.gs.prims, s.hw.gs.pixels, s.hw.gs.pregs[0], s.hw.gs.pregs[7], s.hw.gs.pregs[8], s.hw.gs.pregs[9], s.hw.gs.pregs[10]);
    // PS2_PPM=path: the last frame as a picture
    if let Ok(out) = std::env::var("PS2_PPM") {
        let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
        for p in s.frame.chunks(4).take(w * h) { ppm.extend_from_slice(&p[..3]); }
        std::fs::write(out, ppm).unwrap();
    }
    println!("{frames} frames in {secs:.1} s ({:.1} fps, {:.0}% of full speed)", frames as f64 / secs, 100.0 * frames as f64 / secs / 59.94);
}

/// NTSC interlaced: fields of 262 and 263 lines, so a Timer 0 counting HBLANKs and
/// wrapping at 525 (Guitar Hero's movie player) is back where it was every frame; non-
/// interlaced fields stay 262
#[test]
fn interlaced_ntsc_frames_have_525_lines() {
    assert_eq!(field_lines(1, false) + field_lines(1, true), 525);
    assert_eq!(field_lines(0, false) + field_lines(0, true), 524);
    let mut t = super::timers::EeTimer::default();
    t.write(0x10, 0xC3); // HBLANK, ZRET, CUE
    t.write(0x20, 0x20D);
    t.write(0x00, 100);
    let mut field = false;
    for _ in 0..1000 {
        for _ in 0..field_lines(1, field) { t.tick(0, 1); }
        field = !field;
        if !field { assert_eq!(t.count, 100, "the same phase every frame"); }
    }
}

fn qw(words: [u32; 4]) -> u128 { words.iter().rev().fold(0u128, |a, &w| a << 32 | w as u128) }

fn put(ram: &mut [u8], a: usize, q: u128) { ram[a..a + 16].copy_from_slice(&q.to_le_bytes()); }

/// A source chain with cnt / ref / end tags into SIF1, and the IOP's SIF1 channel
/// unpacking it by the IOP tag that rides in each DMAtag's upper half (TTE)
#[test]
fn sif1_carries_a_source_chain_to_iop_memory() {
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    // tag 1 at 0x1000: cnt, 1 qword; IOP tag: dest 0x400, 4 words
    put(&mut ram, 0x1000, qw([0x1000_0001, 0, 0x400, 4]));
    put(&mut ram, 0x1010, qw([0x11, 0x22, 0x33, 0x44]));
    // tag 2 at 0x1020: ref (data at 0x2000), 1 qword; IOP tag: dest 0x800, end
    put(&mut ram, 0x1020, qw([0x3000_0001, 0x2000, 0x8000_0800, 4]));
    put(&mut ram, 0x2000, qw([0x55, 0x66, 0x77, 0x88]));
    // tag 3 at 0x1030: end, nothing
    put(&mut ram, 0x1030, qw([0x7000_0000, 0, 0, 0]));
    let mut d = Dmac::default();
    let mut sif = Sif::default();
    d.write(0xE000, 1, u32::MAX);
    d.write(0xC430, 0x1000, u32::MAX);
    d.write(0xC400, 0x1C5, u32::MAX);           // chain, TTE, STR
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.ch[dmac::SIF1].chcr & 0x100, 0, "finished at the end tag");
    assert_ne!(d.stat & (1 << dmac::SIF1), 0);
    assert_eq!(sif.fifo1.len(), 3 * 4 + 2 * 4, "three quadword tags and two quadwords of data");
    // the IOP side
    let mut iop_ram = vec![0u8; 0x1000];
    let mut io = IopDma::default();
    io.write(0x1F80_1578, 1, u32::MAX);
    io.write(0x1F80_1570, 0x8 << 12, u32::MAX);  // channel 10 on
    io.write(0x1F80_1574, 1 << 19, u32::MAX);    // its interrupt on
    io.write(0x1F80_10F4, 1 << 23, u32::MAX);    // master
    io.write(0x1F80_1538, 0x0100_0000 | 0x200, u32::MAX);
    let irq = io.step(&mut iop_ram, &mut sif, &mut Default::default(), &mut Default::default());
    let w = |a: usize| u32::from_le_bytes(iop_ram[a..a + 4].try_into().unwrap());
    assert_eq!([w(0x400), w(0x40C), w(0x800), w(0x80C)], [0x11, 0x44, 0x55, 0x88]);
    // the data is in at once; the channel ends after the SIF delay (and not again before)
    assert!(!irq);
    assert_eq!(io.ch[iop_dma::SIF1].chcr >> 24 & 1, 1);
    io.tick_spu(iop_dma::sif_delay() - 1);
    assert_eq!(io.ch[iop_dma::SIF1].chcr >> 24 & 1, 1);
    io.tick_spu(1);
    assert!(io.irq_rise(), "DICR master flag -> I_STAT 3");
    assert_eq!(io.ch[iop_dma::SIF1].chcr >> 24 & 1, 0);
}

/// SIF0 the other way: the IOP's tags carry the EE DMAtag; the EE side is a dest chain
#[test]
fn sif0_carries_iop_memory_to_the_ee() {
    let mut iop_ram = vec![0u8; 0x1000];
    let w32 = |m: &mut [u8], a: usize, v: u32| m[a..a + 4].copy_from_slice(&v.to_le_bytes());
    // IOP tag at 0x100: data at 0x200, 4 words, end; EE tag: end, 1 qword to 0x3000
    for (k, v) in [0x8000_0200u32, 4, 0x7000_0001, 0x3000].into_iter().enumerate() { w32(&mut iop_ram, 0x100 + 4 * k, v); }
    for k in 0..4 { w32(&mut iop_ram, 0x200 + 4 * k, 0xA0 + k as u32); }
    let mut sif = Sif::default();
    let mut io = IopDma::default();
    io.write(0x1F80_1578, 1, u32::MAX);
    io.write(0x1F80_1570, 0x8 << 8, u32::MAX);
    io.write(0x1F80_152C, 0x100, u32::MAX);
    io.write(0x1F80_1528, 0x0100_0000 | 0x100 | 0x200, u32::MAX);   // start, tags with the EE tag
    io.step(&mut iop_ram, &mut sif, &mut Default::default(), &mut Default::default());
    assert_eq!(sif.fifo0.len(), 8, "a quadword tag and a quadword of data");
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    let mut d = Dmac::default();
    d.write(0xE000, 1, u32::MAX);
    d.write(0xC000, 0x104, u32::MAX);           // chain, STR
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(u128::from_le_bytes(ram[0x3000..0x3010].try_into().unwrap()), qw([0xA0, 0xA1, 0xA2, 0xA3]));
    assert_eq!(d.ch[dmac::SIF0].chcr & 0x100, 0, "the EE tag said end");
}

#[test]
fn dmac_status_bits_clear_and_mask_bits_toggle() {
    let mut d = Dmac::default();
    d.stat = 0x3;
    d.write(0xE010, 0x0001_0001, u32::MAX);
    assert_eq!(d.stat, 0x0001_0002, "bit 0 cleared, mask 0 set");
    assert!(!d.int1());
    d.write(0xE010, 0x0002_0000, u32::MAX);
    assert!(d.int1(), "channel 1 status and mask");
    d.pcr = 0x2;
    assert!(d.cpcond0(), "the one channel picked has finished");
    d.pcr = 0x6;
    assert!(!d.cpcond0());
}

#[test]
fn intc_stat_clears_on_one_and_the_mask_toggles() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.raise_intc(hw::INT_VBON | hw::INT_VBOF);
    h.ee_io_write(0x1000_F010, hw::INT_VBON, u32::MAX);
    assert!(h.int0());
    h.ee_io_write(0x1000_F000, hw::INT_VBON, u32::MAX);
    assert!(!h.int0(), "VBON acknowledged");
    assert_eq!(h.intc_stat, hw::INT_VBOF);
    h.ee_io_write(0x1000_F010, hw::INT_VBON, u32::MAX);
    assert_eq!(h.intc_mask, 0, "toggled back off");
}

#[test]
fn the_rdram_handshake_counts_two_devices() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.ee_io_write(0x1000_F440, 0, u32::MAX);
    h.ee_io_write(0x1000_F430, 0x21 << 16 | 1 << 6, u32::MAX);     // INIT
    h.ee_io_write(0x1000_F430, 0x21 << 16, u32::MAX);               // read, SOP 0
    let r: Vec<u32> = (0..3).map(|_| h.ee_io_read(0x1000_F440)).collect();
    assert_eq!(r, [0x1F, 0x1F, 0], "two RDRAM devices answer");
}

#[test]
fn ee_timer_compare_interrupt_is_edge_triggered() {
    let mut t = timers::EeTimer::default();
    t.write(0x20, 100, );
    t.write(0x10, 0x80 | 0x100);                 // bus clock, enabled, compare IRQ
    assert!(!t.tick(50, 0));
    assert!(t.tick(60, 0), "COUNT passed 100");
    assert!(!t.tick(0x10000, 0), "flag still set: no new edge");
    t.write(0x10, 0x80 | 0x100 | 0x400);         // clear the flag
    assert_eq!(t.mode & 0x400, 0);
}

#[test]
fn iop_timer_target_interrupt_and_one_shot() {
    let mut t = timers::IopTimer::default();
    t.write(0x8, 1000);
    t.write(0x4, 0x10 | 0x08);                   // compare IRQ, zero return, one-shot
    assert!(!t.tick(3, 900, 0));
    assert!(t.tick(3, 200, 0), "reached 1000");
    assert_eq!(t.count, 100, "zero return");
    assert!(!t.tick(3, 1000, 0), "one-shot: bit 10 dropped");
    assert_ne!(t.read(0x4) & (1 << 11), 0);
    assert_eq!(t.read(0x4) & (1 << 11), 0, "reading mode clears the flags");
}

#[test]
fn cdvd_s_commands_answer_version_and_clock() {
    let mut c = cdvd::Cdvd::default();
    let mut i = 0u32;
    c.write(0x1F40_2017, 0x00, &mut i);
    c.write(0x1F40_2016, 0x03, &mut i);
    let v: Vec<u8> = (0..4).map(|_| c.read(0x1F40_2018)).collect();
    assert_eq!(v, [3, 6, 2, 0]);
    assert_eq!(c.read(0x1F40_2017) & 0x40, 0x40, "no more data");
    c.write(0x1F40_2016, 0x08, &mut i);
    let rtc: Vec<u8> = (0..8).map(|_| c.read(0x1F40_2018)).collect();
    assert!(rtc[1] < 0x60 && rtc[6] >= 1 && rtc[6] <= 0x12, "BCD seconds and month: {rtc:02X?}");
    c.write(0x1F40_2004, 0x00, &mut i);
    assert_ne!(i & hw::IOP_CDVD, 0, "an N command interrupts the IOP");
}

#[test]
fn the_bios_test_needs_4_mb_and_a_name_or_romdir() {
    let mut d = vec![0u8; hw::BIOS_SIZE];
    assert!(is_bios(&d, "SCPH-39001.bin"));
    assert!(is_bios(&d, "OpenPS2BIOS.bin"));
    assert!(!is_bios(&d, "game.bin"));
    d[0x2700..0x270A].copy_from_slice(b"RESET\0\0\0\0\0");
    assert!(is_bios(&d, "game.bin"));
    assert!(!is_bios(&d[..0x80000], "scph1001.bin"), "a PS1 BIOS isn't one");
}

/// The Sony BIOS starts a memory-controller command at 1000_F410 and waits for bit 31
#[test]
fn the_memory_controller_command_finishes_at_once() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.ee_io_write(0x1000_F410, 0x8000_0000, u32::MAX);
    assert_eq!(h.ee_io_read(0x1000_F410) >> 31, 0);
}

/// "# Initialize Start." waits for a non-zero halfword at 1A00_0006
#[test]
fn the_1a000006_status_comes_round_to_non_zero() {
    use crate::common::cpu::r5900::EeBus;
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut v = hw::EeView(&mut h);
    let r: Vec<u16> = (0..4).map(|_| v.read16(0x1A00_0006)).collect();
    assert_eq!(r, [0, 1, 2, 0]);
}

/// A tiny ROMDIR: RESET, ROMDIR, ROMVER (European), OSDVER
fn bios_with_romdir() -> Vec<u8> {
    let mut b = vec![0u8; hw::BIOS_SIZE];
    let reset_code = 0x2700usize;
    let ent = |b: &mut Vec<u8>, at: usize, name: &[u8], size: u32| {
        b[at..at + name.len()].copy_from_slice(name);
        b[at + 12..at + 16].copy_from_slice(&size.to_le_bytes());
    };
    ent(&mut b, reset_code, b"RESET", reset_code as u32);
    ent(&mut b, reset_code + 16, b"ROMDIR", 0x50);
    ent(&mut b, reset_code + 32, b"ROMVER", 0x10);
    ent(&mut b, reset_code + 48, b"OSDVER", 0x10);
    // files: RESET at 0 (0x2700 bytes), ROMDIR at 0x2700 (0x50), ROMVER at 0x2750, OSDVER at 0x2760
    b[0x2750..0x275E].copy_from_slice(b"0170EC20040614");
    b[0x2760..0x2768].copy_from_slice(b"0170Eeng");
    b
}

#[test]
fn region_params_come_from_romver_and_osdver() {
    let b = bios_with_romdir();
    assert_eq!(cdvd::romdir_file(&b, "ROMVER").map(|r| &r[..4]), Some(&b"0170"[..]));
    let mut c = cdvd::Cdvd::with_bios(&b);
    let mut i = 0u32;
    c.write(0x1F40_2016, 0x36, &mut i);
    let r: Vec<u8> = (0..15).map(|_| c.read(0x1F40_2018)).collect();
    assert_eq!(&r[..8], &[0, 1 << 2, 0, b'E', b'E', b'e', b'n', b'g'], "Europe = zone 2");
    assert_eq!(c.read(0x1F40_2017) & 0x40, 0x40, "15 bytes, then empty");
}

#[test]
fn s_commands_answer_their_full_length() {
    let mut c = cdvd::Cdvd::default();
    let mut i = 0u32;
    c.write(0x1F40_2016, 0x17, &mut i);              // ReadModelNumber: 9 bytes
    let mut n = 0;
    while c.read(0x1F40_2017) & 0x40 == 0 { c.read(0x1F40_2018); n += 1; }
    assert_eq!(n, 9);
}

/// One SIO2 command on `port`: its reply bytes and RECV1
fn sio2_cmd(h: &mut Hw, port: u32, bytes: &[u8]) -> (Vec<u8>, u32) {
    use crate::common::cpu::r3000::R3000Bus;
    let mut v = hw::IopView(h);
    v.write32(0x1F80_8268, 0x3BC | 0xC);                  // reset
    v.write32(0x1F80_8200, port | (bytes.len() as u32) << 8 | (bytes.len() as u32) << 18);
    v.write32(0x1F80_8204, 0);
    for &b in bytes { v.write32(0x1F80_8260, b as u32); }
    v.write32(0x1F80_8268, 0x3BC | 1);                    // go
    assert!(h.sio2.run(), "an interrupt");
    let mut v = hw::IopView(h);
    let recv1 = v.read32(0x1F80_826C);
    ((0..bytes.len()).map(|_| v.read32(0x1F80_8264) as u8).collect(), recv1)
}

/// No memory card: FFh bytes, "disconnected"
#[test]
fn sio2_memory_card_port_reports_no_device() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let (r, recv1) = sio2_cmd(&mut h, 2, &[0x81, 0x11, 0, 0, 0]);
    assert_eq!(recv1, 0x1D100);
    assert_eq!(r, [0xFF; 5]);
}

/// The DualShock 2: digital at power-up; the BIOS's config sequence turns on analog and
/// pressure (ID 79h)
#[test]
fn sio2_dualshock2_digital_then_pressure() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.sio2.pads[0].buttons = !(1 << 14);                  // Cross
    h.sio2.pads[0].pressures[6] = 0xFF;
    let (r, recv1) = sio2_cmd(&mut h, 0, &[0x01, 0x42, 0, 0, 0]);
    assert_eq!(recv1 & 0x2000, 0, "connected");
    assert_eq!(r, [0xFF, 0x41, 0x5A, 0xFF, 0xBF]);
    sio2_cmd(&mut h, 0, &[0x01, 0x43, 0, 1, 0]);                        // enter config
    let (r, _) = sio2_cmd(&mut h, 0, &[0x01, 0x45, 0, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A]);
    assert_eq!(r[1], 0xF3);
    assert_eq!(r[3], 0x03, "DualShock 2");
    sio2_cmd(&mut h, 0, &[0x01, 0x44, 0, 1, 3, 0, 0, 0, 0]);            // analog, locked
    let (r, _) = sio2_cmd(&mut h, 0, &[0x01, 0x4F, 0, 0xFF, 0xFF, 0x03, 0, 0, 0]);  // all 18 bytes
    assert_eq!(r[8], 0x5A);
    // Breath of Fire V's pdman (libpad2): 40h for each of the 12 pressure buttons, each
    // reply ending 5Ah (else it decides there's no controller)
    for k in 0..12 {
        let (r, _) = sio2_cmd(&mut h, 0, &[0x01, 0x40, 0, k, 2, 0, 0, 0, 0]);
        assert_eq!((r[1], r[8]), (0xF3, 0x5A), "40h for button {k}");
    }
    let (r, _) = sio2_cmd(&mut h, 0, &[0x01, 0x41, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!((r[3], r[4], r[5], r[8]), (0xFF, 0xFF, 0x03, 0x5A), "41h: the poll mask");
    sio2_cmd(&mut h, 0, &[0x01, 0x43, 0, 0, 0x5A, 0x5A, 0x5A, 0x5A, 0x5A]); // exit config
    let mut cmd = vec![0x01, 0x42, 0];
    cmd.extend([0; 18]);
    let (r, _) = sio2_cmd(&mut h, 0, &cmd);
    assert_eq!(&r[1..5], &[0x79, 0x5A, 0xFF, 0xBF]);
    assert_eq!(&r[5..9], &[0x80; 4]);
    assert_eq!(r[9 + 6], 0xFF, "Cross pressure");
    assert_eq!(r[9], 0);
}

/// Writers of IOP RAM count their writes on its page (`IopDma::pages`) so the IOP JIT
/// sees code changes: IOP stores of each size through the bus, EE stores through
/// 1C00_0000, CDVD DMA (SIF1 / SIO2 / SPU2 DMA count in `IopDma` the same way)
#[test]
fn iop_ram_writers_count_their_pages() {
    use crate::common::cpu::r3000::R3000Bus;
    use crate::common::cpu::r5900::EeBus;
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let n = |h: &Hw, pa: u32| h.iop_dma.pages.count(pa);
    let mut v = hw::IopView(&mut h);
    v.write8(0x1_0005, 1);
    v.write16(0x1_0106, 2);
    v.write32(0x1_0208, 3);
    // (a mirror of IOP RAM counts on the same page)
    v.write32(0x41_0308, 4);
    assert_eq!([n(&h, 0x1_0000), n(&h, 0x1_0100), n(&h, 0x1_0200), n(&h, 0x1_0300)], [1, 1, 1, 1]);
    assert_eq!(h.iop_ram[0x1_0308], 4);
    let mut e = hw::EeView(&mut h);
    e.write32(0x1C01_0410, 5);
    assert_eq!(n(&h, 0x1_0400), 1, "EE store through 1C00_0000");
    assert_eq!(h.iop_ram[0x1_0410], 5);
    let ram = &mut h.iop_ram;
    h.iop_dma.ch[3].madr = 0x1_0500;
    h.iop_dma.cdvd_put(ram, &[7; 0x200], false);
    assert_eq!([n(&h, 0x1_0500), n(&h, 0x1_0600)], [0x100, 0x100], "CDVD DMA");
    assert_eq!(n(&h, 0x1_0700), 0);
}

/// libsd polls each core's STATX for bit 7 after an SPU2 DMA; ours finishes at once
#[test]
fn spu2_statx_reports_dma_ready() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut v = hw::IopView(&mut h);
    use crate::common::cpu::r3000::R3000Bus;
    assert_eq!(v.read16(0x1F90_0344) & 0x80, 0x80, "core 0");
    assert_eq!(v.read16(0x1F90_0744) & 0x80, 0x80, "core 1");
    v.write16(0x1F90_0744, 0);
    assert_eq!(v.read16(0x1F90_0744) & 0x80, 0x80, "read-only");
    v.write16(0x1F90_019A, 0x1234);
    assert_eq!(v.read16(0x1F90_019A), 0x1234, "other regs keep what was written");
    v.read32(0x1F90_07FE);                                 // last halfword: no overflow
}

// ====================================================================== VIF / VU (stage 4)

fn fl(x: f32) -> u32 { x.to_bits() }
fn up(f: u32, dest: u32, ft: u32, fs: u32, fd: u32) -> u32 { dest << 21 | ft << 16 | fs << 11 | fd << 6 | f }
const UNOP: u32 = 0x2FF;
const LNOP: u32 = 0x8000_033C;
const EBIT: u32 = 1 << 30;
fn lo(op: u32, rest: u32) -> u32 { op << 25 | rest }
fn special(n: u32, dest: u32, ft: u32, fs: u32) -> u32 { 0x40 << 25 | dest << 21 | ft << 16 | fs << 11 | (n >> 2) << 6 | 0x3C | (n & 3) }
fn load_prog(code: &mut [u8], pairs: &[(u32, u32)]) {
    for (k, &(u, l)) in pairs.iter().enumerate() {
        code[k * 8..k * 8 + 4].copy_from_slice(&l.to_le_bytes());
        code[k * 8 + 4..k * 8 + 8].copy_from_slice(&u.to_le_bytes());
    }
}

/// A loop: LQ, ADD in a loop with IBNE (delay slot), SQ, E bit. The ISUBIU right before
/// IBNE isn't seen yet by the branch (VI branch delay, 0283): 3 → 4 passes, vi1 ends at -1
#[test]
fn vu_runs_a_loop_with_branch_delay_slots() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data) = (vec![0u8; 0x4000], vec![0u8; 0x4000]);
    load_prog(&mut code, &[
        (UNOP, lo(0x08, 1 << 16 | 3)),                           // IADDIU vi1, vi0, 3
        (UNOP, lo(0x00, 0xF << 21 | 1 << 16)),                   // LQ.xyzw vf1, 0(vi0)
        (up(0x28, 0xF, 1, 2, 2), lo(0x09, 1 << 16 | 1 << 11 | 1)), // ADD vf2, vf2, vf1 | ISUBIU vi1, vi1, 1
        (UNOP, lo(0x29, 1 << 11 | 0x7FE)),                       // IBNE vi1, vi0, -2  (wait: it=0, is=1)
        (UNOP, LNOP),                                            // delay slot
        (UNOP, lo(0x01, 0xF << 21 | 2 << 11 | 1)),               // SQ.xyzw vf2, 1(vi0)
        (UNOP | EBIT, LNOP),
        (UNOP, LNOP),
        (UNOP, lo(0x08, 9 << 16 | 1)),                           // must not run
    ]);
    data[0..16].copy_from_slice(&qw([fl(1.0), fl(2.0), fl(3.0), fl(4.0)]).to_le_bytes());
    let mut p1 = Vec::new();
    vu.start(0);
    vu.run(&code, &mut data, &mut p1);
    let out = u128::from_le_bytes(data[16..32].try_into().unwrap());
    assert_eq!(out, qw([fl(4.0), fl(8.0), fl(12.0), fl(16.0)]));
    assert_eq!(vu.vi[1], 0xFFFF);
    assert_eq!(vu.vi[9], 0, "stopped after the E bit's delay slot");
    assert_eq!(vu.tpc, 8 * 8);
    assert_eq!(vu.illegal, 0);
}

/// A branch right after ILW sees the loaded VI (the load stalls it), not the value from
/// before: Splinter Cell's VU1 dispatcher `ILW.z vi2, 23(vi0)` / `IBNE vi2, vi0, ...`
/// with vi2 = 2 (the command) and a 0 in memory must not branch (0400)
#[test]
fn vu_branch_after_ilw_sees_the_loaded_value() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data) = (vec![0u8; 0x4000], vec![0u8; 0x4000]);
    vu.vi[2] = 2;
    load_prog(&mut code, &[
        (UNOP, lo(0x04, 0x2 << 21 | 2 << 16 | 23)),              // ILW.z vi2, 23(vi0)
        (UNOP, lo(0x29, 2 << 11 | 4)),                           // IBNE vi2, vi0, +4
        (UNOP, LNOP),                                            // delay slot
        (UNOP, lo(0x08, 9 << 16 | 1)),                           // IADDIU vi9, vi0, 1 (not taken)
        (UNOP | EBIT, LNOP),
        (UNOP, LNOP),
        (UNOP | EBIT, lo(0x08, 9 << 16 | 7)),                    // taken: IADDIU vi9, vi0, 7
        (UNOP, LNOP),
    ]);
    let mut p1 = Vec::new();
    vu.start(0);
    vu.run(&code, &mut data, &mut p1);
    assert_eq!(vu.vi[2], 0);
    assert_eq!(vu.vi[9], 1, "IBNE read the loaded 0: no branch");
}

/// FCSET writes the clip flag with CLIP's latency, in order with the CLIPs: CLIP, CLIP,
/// 2 pairs, FCSET 0, FCGET gets the vertex's judgement twice (Guitar Hero's clipper reads
/// 5 planes from bits 5-9 this way; 0 meant nothing clipped, vertices behind the camera
/// drawn as screen-filling triangles). (Translated code: `jit_matches_the_interpreter` has
/// FC* ops)
#[test]
fn vu_fcset_lands_in_order_with_clip() {
    {
        let mut vu = super::vu::Vu::new(true);
        let (mut code, mut data) = (vec![0u8; 0x4000], vec![0u8; 0x4000]);
        vu.vf[1] = [fl(2.0), fl(0.0), fl(-3.0), fl(1.0)];     // x > w, z < -w: planes x+, z-
        let clip = 0xE << 21 | 1 << 16 | 1 << 11 | 0x1FF;     // CLIPw.xyz vf1, vf1w
        load_prog(&mut code, &[
            (clip, LNOP),
            (clip, LNOP),
            (UNOP, LNOP), (UNOP, LNOP),
            (UNOP, lo(0x11, 0)),                                // FCSET 0
            (UNOP, lo(0x1C, 2 << 16)),                          // FCGET vi2
            (UNOP | EBIT, LNOP),
            (UNOP, LNOP),
        ]);
        let mut p1 = Vec::new();
        vu.start(0);
        vu.run(&code, &mut data, &mut p1);
        assert_eq!(vu.vi[2], 0x21 << 6 | 0x21, "both CLIPs land after FCSET's 0");
    }
}

/// MAC flags arrive 4 cycles after the FMAC; Q waits for WAITQ; I-bit immediates; XGKICK
#[test]
fn vu_flags_q_and_xgkick() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data) = (vec![0u8; 0x4000], vec![0u8; 0x4000]);
    vu.vf[1] = [fl(1.0), fl(2.0), fl(3.0), fl(4.0)];
    vu.vi[3] = 0x7FFF;
    vu.vi[5] = 10;
    load_prog(&mut code, &[
        (up(0x2C, 0xF, 1, 1, 3), special(0x38, 0, 1, 1) | 1 << 23),   // SUB vf3, vf1, vf1 | DIV Q, vf1x, vf1y
        (UNOP, lo(0x1A, 2 << 16 | 3 << 11)),                     // FMAND vi2, vi3 (too soon)
        (UNOP, LNOP), (UNOP, LNOP), (UNOP, LNOP),
        (UNOP, lo(0x1A, 4 << 16 | 3 << 11)),                     // FMAND vi4, vi3
        (UNOP, special(0x3B, 0, 0, 0)),                          // WAITQ
        (up(0x1C, 0xF, 0, 1, 4), special(0x6C, 0, 0, 5)),        // MULq vf4, vf1, Q | XGKICK vi5
        (up(0x1E, 0x8, 0, 1, 6) | 1 << 31, fl(10.0)),            // MULi.x vf6, vf1, I (old I) / I = 10
        (up(0x1E, 0x8, 0, 1, 7) | EBIT, LNOP),                   // MULi.x vf7, vf1, I = 10
        (UNOP, LNOP),
    ]);
    // a GIF packet at qword 10: PACKED, 1 loop, 1 register, EOP
    let tag: u128 = 1 | 1 << 15 | 1u128 << 60;
    data[160..176].copy_from_slice(&tag.to_le_bytes());
    data[176..192].copy_from_slice(&0xABCDu128.to_le_bytes());
    let mut p1 = Vec::new();
    vu.start(0);
    vu.run(&code, &mut data, &mut p1);
    assert_eq!(vu.vi[2], 0, "flags not there yet");
    assert_eq!(vu.vi[4], 0xF, "Z on x, y, z, w");
    assert_eq!(vu.vf[4], [fl(0.5), fl(1.0), fl(1.5), fl(2.0)]);
    assert_eq!(vu.vf[6][0], 0);
    assert_eq!(vu.vf[7][0], fl(10.0));
    assert_eq!(p1, [tag, 0xABCD]);
}

/// COP2 macro mode: QMTC2 / VADD / QMFC2, CFC2 VPU_STAT, VF00, VCALLMS
#[test]
fn cop2_macro_mode_and_vcallms() {
    use crate::common::cpu::r5900::EeBus;
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    load_prog(&mut h.vu0_code[0x40..], &[
        (up(0x28, 0xF, 1, 1, 5), LNOP),                          // ADD vf5, vf1, vf1
        (UNOP | EBIT, LNOP), (UNOP, LNOP),
    ]);
    let mut v = hw::EeView(&mut h);
    let mut g = [0u128; 32];
    let mv = |rs: u32, rt: u32, rd: u32| 0x4800_0000 | rs << 21 | rt << 16 | rd << 11;
    g[4] = qw([fl(1.0), fl(2.0), fl(3.0), fl(4.0)]);
    g[6] = qw([fl(0.5); 4]);
    v.cop2_op(mv(5, 4, 1), &mut g);                              // QMTC2 $4, vf1
    v.cop2_op(mv(5, 6, 2), &mut g);                              // QMTC2 $6, vf2
    v.cop2_op(0x4A00_0000 | up(0x28, 0xF, 2, 1, 3), &mut g);     // VADD vf3, vf1, vf2
    v.cop2_op(mv(1, 7, 3), &mut g);                              // QMFC2 $7, vf3
    assert_eq!(g[7], qw([fl(1.5), fl(2.5), fl(3.5), fl(4.5)]));
    g[8] = 0x780;
    v.cop2_op(mv(2, 8, 29), &mut g);                             // CFC2 $8, VPU_STAT
    assert_eq!(g[8], 0);
    v.cop2_op(mv(1, 9, 0), &mut g);
    assert_eq!(g[9], qw([0, 0, 0, fl(1.0)]), "VF00");
    v.cop2_op(0x4A00_0000 | (0x40 / 8) << 6 | 0x38, &mut g);     // VCALLMS 0x40
    v.cop2_op(mv(1, 10, 5), &mut g);
    assert_eq!(g[10], qw([fl(2.0), fl(4.0), fl(6.0), fl(8.0)]));
}

/// COP2 macro VSQI / VILWR at VU0 qw 400h+ reach VU1's registers (Arc the Lad sets VU1
/// vf30 with macro VSQI)
#[test]
fn cop2_macro_reaches_vu1_registers() {
    use crate::common::cpu::r5900::EeBus;
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.vu1.vi[3] = 0x123;
    let mut v = hw::EeView(&mut h);
    let mut g = [0u128; 32];
    let mv = |rs: u32, rt: u32, rd: u32| 0x4800_0000 | rs << 21 | rt << 16 | rd << 11;
    let sp = |n: u32, dest: u32, ft: u32, fs: u32| 0x4A00_0000 | dest << 21 | ft << 16 | fs << 11 | (n >> 2) << 6 | 0x3C | (n & 3);
    g[4] = qw([fl(1.0), fl(2.0), fl(3.0), fl(4.0)]);
    g[5] = 0x41E;
    g[6] = 0x423;
    v.cop2_op(mv(5, 4, 3), &mut g);                              // QMTC2 $4, vf3
    v.cop2_op(mv(6, 5, 1), &mut g);                              // CTC2 $5, vi1
    v.cop2_op(mv(6, 6, 2), &mut g);                              // CTC2 $6, vi2
    v.cop2_op(sp(0x35, 0xF, 1, 3), &mut g);                      // VSQI vf3, (vi1++)
    v.cop2_op(sp(0x3E, 0x8, 4, 2), &mut g);                      // VILWR.x vi4, (vi2)
    v.cop2_op(mv(2, 7, 4), &mut g);                              // CFC2 $7, vi4
    assert_eq!(g[7], 0x123, "VU1 vi3 through VILWR");
    assert_eq!(h.vu1.vf[30], [fl(1.0), fl(2.0), fl(3.0), fl(4.0)], "VU1 vf30 through VSQI");
    assert!(h.vu0_data.iter().all(|&b| b == 0), "VU0 memory untouched");
}

/// UNPACK formats, the mask with ROW, write-skipping, MPG and DIRECT
#[test]
fn vif_unpack_formats_mask_and_skip() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data, mut gs) = (vec![0u8; 0x4000], vec![0u8; 0x4000], Vec::new());
    let mut vif = super::vif::Vif::new(true);
    let ws: &[u32] = &[
        0x0100_0101,                                    // STCYCL cl 1 wl 1
        0x6E01_0002, 0x7F80_01FF,                       // UNPACK V4-8 x1 at 2
        0x6002_0004, 5, 6,                              // UNPACK S-32 x2 at 4
        0x3000_0000, 10, 20, 30, 40,                    // STROW
        0x2000_0000, 0xC4,                              // STMASK: y = row, w = keep
        0x7C01_0006, 1, 2, 3, 4,                        // UNPACK V4-32 masked at 6
        0x0100_0102,                                    // STCYCL cl 2 wl 1
        0x6002_0008, 7, 8,                              // S-32 x2 at 8, skipping a row
        0x4A01_0002, 0x1111_1111, 0x2222_2222,          // MPG 1 dword at 16
        0x5000_0001, 0xA, 0xB, 0xC, 0xD,                // DIRECT 1 qw
    ];
    {
        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
        for &w in ws { vif.word(w, &mut cx); }
    }
    let row = |r: usize| u128::from_le_bytes(data[r * 16..r * 16 + 16].try_into().unwrap());
    assert_eq!(row(2), qw([0xFFFF_FFFF, 1, 0xFFFF_FF80, 0x7F]));
    assert_eq!(row(4), qw([5; 4]));
    assert_eq!(row(5), qw([6; 4]));
    assert_eq!(row(6), qw([1, 20, 3, 0]));
    assert_eq!(row(8), qw([7; 4]));
    assert_eq!(row(9), 0);
    assert_eq!(row(10), qw([8; 4]));
    assert_eq!(&code[16..24], &[0x11, 0x11, 0x11, 0x11, 0x22, 0x22, 0x22, 0x22]);
    assert_eq!(gs, [qw([0xA, 0xB, 0xC, 0xD])]);
}

/// MSCAL runs VU1, flips the double buffer, and the program's XGKICK reaches the GS list
#[test]
fn vif1_mscal_runs_vu1_with_tops() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data, mut gs) = (vec![0u8; 0x4000], vec![0u8; 0x4000], Vec::new());
    load_prog(&mut code, &[
        (UNOP, special(0x68, 0, 1, 0)),                  // XTOP vi1
        (UNOP | EBIT, LNOP), (UNOP, LNOP),
    ]);
    let mut vif = super::vif::Vif::new(true);
    {
        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
        for &w in &[0x0300_0010u32, 0x0200_0020, 0x1400_0000] { vif.word(w, &mut cx); }  // BASE 16, OFFSET 32, MSCAL 0
        vif.run_later_now(&mut cx);
        assert_eq!(cx.vu.vi[1], 16);
        vif.word(0x1400_0000, &mut cx);
        vif.run_later_now(&mut cx);
        assert_eq!(cx.vu.vi[1], 48, "second buffer");
    }
    assert_eq!(vif.mscal, 2);
}

/// VU1 runs alongside the VIF: a FLG UNPACK into the other buffer right after MSCAL lands
/// before the program reads it (Baldur's Gate: Dark Alliance's strip programs kick a GIF
/// packet in the TOPS buffer whose UVs the VIF unpacks after the MSCAL); anything else
/// (here a DIRECT) runs the program first
#[test]
fn vif1_unpack_after_mscal_lands_before_the_program() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data, mut gs) = (vec![0u8; 0x4000], vec![0u8; 0x4000], Vec::new());
    load_prog(&mut code, &[
        (UNOP, lo(0x04, 0x8 << 21 | 2 << 16 | 48)),     // ILW.x vi2, 48(vi0): TOPS buffer
        (UNOP, LNOP), (UNOP, LNOP), (UNOP, LNOP), (UNOP, LNOP),
        (UNOP | EBIT, LNOP), (UNOP, LNOP),
    ]);
    let mut vif = super::vif::Vif::new(true);
    {
        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
        // STCYCL 1/1, BASE 16, OFFSET 32, MSCAL 0 (TOP 16, TOPS 48), UNPACK V4-32 FLG at 0: 1 qw
        for &w in &[0x0100_0101u32, 0x0300_0010, 0x0200_0020, 0x1400_0000, 0x6C01_8000, 0x1234, 0, 0, 0] { vif.word(w, &mut cx); }
        assert_eq!(cx.vu.programs, 0, "not run yet");
        vif.word(0x5000_0001, &mut cx);                 // DIRECT 1 qw: runs it first
        assert_eq!(cx.vu.programs, 1);
        assert_eq!(cx.vu.vi[2], 0x1234, "the program saw the UNPACK");
    }
}

/// VIF1 waits at the next MSCAL while VU1's program runs, and goes on once its cycles
/// have passed (0460; Predator: Concrete Jungle patches material headers behind the DMA)
#[test]
fn vif1_mscal_waits_while_vu1_runs() {
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data, mut gs) = (vec![0u8; 0x4000], vec![0u8; 0x4000], Vec::new());
    let mut prog = vec![(UNOP, LNOP); 40];
    prog.push((UNOP | EBIT, LNOP));
    prog.push((UNOP, LNOP));
    load_prog(&mut code, &prog);
    let mut vif = super::vif::Vif::new(true);
    vif.vu_timed = true;
    let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
    // MSCAL 0, then MSCAL 0 again: the first program runs, the second call waits
    vif.feed(&[0x1400_0000, 0x1400_0000, 0x0000_0000], &mut cx);
    assert_eq!(cx.vu.programs, 1);
    assert!(vif.vu_wait && vif.blocked(), "the second MSCAL waits for VU1 (busy {}, cycle {})", vif.vu_busy, cx.vu.cycle);
    assert!(vif.vu_busy >= 40, "busy for the program's cycles: {}", vif.vu_busy);
    assert_eq!(vif.stat() & 4, 4, "STAT.VEW");
    // (Hw's tick: the time passes, the waiting words go on)
    vif.vu_busy = 0;
    vif.vu_wait = false;
    vif.feed(&[], &mut cx);
    vif.run_later_now(&mut cx);
    assert_eq!(cx.vu.programs, 2);
    assert!(!vif.blocked());
    // unpacks don't wait (the VU1 double buffer)
    vif.vu_busy = 100;
    vif.feed(&[0x6C01_0000, 1, 2, 3, 4], &mut cx);
    assert!(!vif.vu_wait);
}

/// The idle loops from the Sony BIOS logs are recognised; a polling loop isn't
#[test]
fn idle_loops_are_recognised() {
    use std::collections::HashMap;
    let mem = |words: &[(u32, u32)]| -> HashMap<u32, u32> { words.iter().copied().collect() };
    // EE kernel idle thread: 81FC0-81FD4 NOPs, 81FD8 BEQ $0,$0,-7, 81FDC NOP
    let mut ee: Vec<(u32, u32)> = (0..8).map(|k| (0x81FC0 + 4 * k, 0)).collect();
    ee[6].1 = 0x1000_FFF9;
    ee.push((0x81FE0, 0x1234_5678));
    let m = mem(&ee);
    let rd = |a: u32| m.get(&a).copied();
    for pc in [0x81FC0, 0x81FCC, 0x81FD8] { assert!(super::idle_loop(rd, pc), "{pc:X}"); }
    // IOP: AE94 J AE94, AE98 NOP
    let m = mem(&[(0xAE94, 0x0800_2BA5), (0xAE98, 0)]);
    assert!(super::idle_loop(|a| m.get(&a).copied(), 0xAE94));
    // OpenPS2BIOS's vsync wait: a load in the loop
    let m = mem(&[(0x1008AC, 0x2463_FFFF), (0x1008B0, 0x1060_0005), (0x1008B4, 0), (0x1008B8, 0x8C41_0000),
                  (0x1008BC, 0x3021_0008), (0x1008C0, 0x1020_FFFA), (0x1008C4, 0)]);
    assert!(!super::idle_loop(|a| m.get(&a).copied(), 0x1008AC));
}

// ====================================================================== memory cards

/// Through SIO2: probe, specs, a sector written and read back, erase
#[test]
fn memory_card_probe_specs_write_read_erase() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.sio2.cards[0] = Some(super::memcard::MemCard::new(&[]));
    let (r, recv1) = sio2_cmd(&mut h, 0, &[0x81, 0x11, 0, 0]);
    assert_eq!(recv1, 0x1100, "card connected");
    assert_eq!(r, [0, 0, 0x2B, 0x55]);
    let (r, _) = sio2_cmd(&mut h, 0, &[0x81, 0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(&r[2..12], &[0x2B, 0x00, 0x02, 0x10, 0x00, 0x00, 0x40, 0x00, 0x00, 0x52]);
    // write 8 bytes at sector 3
    sio2_cmd(&mut h, 0, &[0x81, 0x22, 3, 0, 0, 0, 3, 0, 0]);
    let mut w = vec![0x81, 0x42, 8];
    w.extend(1..=8u8);
    w.extend(std::iter::repeat(0).take(128 - 8 + 3));
    let (r, _) = sio2_cmd(&mut h, 0, &w);
    assert_eq!(&r[2..4], &[0x00, 0x2B]);
    assert_eq!(r[12], (1..=8u8).fold(0, |a, b| a ^ b), "XOR of what was written");
    assert!(h.sio2.cards[0].as_ref().unwrap().dirty);
    // read it back
    sio2_cmd(&mut h, 0, &[0x81, 0x23, 3, 0, 0, 0, 3, 0, 0]);
    let mut rd = vec![0x81, 0x43, 8];
    rd.extend(std::iter::repeat(0).take(131));
    let (r, _) = sio2_cmd(&mut h, 0, &rd);
    assert_eq!(&r[4..12], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(r[13], 0x55);
    let at = 3 * super::memcard::RAW_SECTOR;
    assert_eq!(h.sio2.cards[0].as_ref().unwrap().data[at], 1);
    // erase the block holding sector 0..15
    sio2_cmd(&mut h, 0, &[0x81, 0x21, 0, 0, 0, 0, 0, 0, 0]);
    sio2_cmd(&mut h, 0, &[0x81, 0x82, 0, 0]);
    assert_eq!(h.sio2.cards[0].as_ref().unwrap().data[at], 0xFF);
    // slot 2 is empty
    let (_, recv1) = sio2_cmd(&mut h, 1, &[0x81, 0x11, 0, 0]);
    assert_eq!(recv1, 0x1D100);
}

/// MagicGate: the 8 bytes the IOP sends come back XORed; the terminator can change
#[test]
fn memory_card_auth_and_terminator() {
    let mut c = super::memcard::MemCard::new(&[]);
    let mut cmd = vec![0x81, 0xF0, 0x01];
    cmd.extend([1, 2, 4, 8, 16, 32, 64, 128]);
    cmd.extend([0, 0, 0]);
    let r = c.command(&cmd);
    assert_eq!(r.len(), cmd.len());
    assert_eq!(&r[2..4], &[0x00, 0x2B]);
    assert_eq!((r[12], r[13]), (0xFF, 0x55), "XOR, terminator");
    let r = c.command(&[0x81, 0x27, 0x5A, 0, 0]);
    assert_eq!(&r[2..5], &[0x00, 0x2B, 0x5A]);
    assert_eq!(c.command(&[0x81, 0x11, 0, 0]), [0, 0, 0x2B, 0x5A]);
    assert_eq!(super::memcard::summary(&c.data).unwrap(), ["unformatted"]);
}

/// MCMAN's page read as it sends it: one SIO2 transfer by DMA, every command in a 90h-byte
/// block, replies padded to 90h (offsets as ps2sdk's mcman_readpage checks them)
#[test]
fn memory_card_page_read_in_dma_blocks() {
    let mut s = super::sio2::Sio2::default();
    let mut card = super::memcard::MemCard::new(&[]);
    card.term = 0x5A;
    for (k, b) in card.data[..512].iter_mut().enumerate() { *b = k as u8; }
    s.cards[0] = Some(card);
    let cmds: Vec<Vec<u8>> = vec![
        vec![0x81, 0x23, 0, 0, 0, 0, 0, 0, 0],                       // start read, sector 0
        [vec![0x81, 0x43, 0x80], vec![0; 131]].concat(),             // 4 x read 128
        [vec![0x81, 0x43, 0x80], vec![0; 131]].concat(),
        [vec![0x81, 0x43, 0x80], vec![0; 131]].concat(),
        [vec![0x81, 0x43, 0x80], vec![0; 131]].concat(),
        [vec![0x81, 0x43, 0x10], vec![0; 19]].concat(),              // read the 16 ECC bytes
        vec![0x81, 0x81, 0, 0],                                      // end
    ];
    for (k, c) in cmds.iter().enumerate() {
        s.send3[k] = 2 | (c.len() as u32) << 8 | (c.len() as u32) << 18;   // port 2 = slot 1
        let mut block = c.clone();
        block.resize(0x90, 0);
        s.fifo_in.extend(block);
    }
    s.dma_block = 0x90;
    s.write(0x1F80_8268, 1);
    assert!(s.run());
    let p: Vec<u8> = s.fifo_out.iter().copied().collect();
    assert_eq!(p.len(), 7 * 0x90);
    assert_eq!(s.recv1 & 0xF000, 0x1000);
    assert_eq!(p[8], 0x5A, "start read's terminator");
    for k in 0..4 {
        let d = &p[0x94 + k * 0x90..0x94 + k * 0x90 + 128];
        assert_eq!(d[1], (k * 128 + 1) as u8);
        assert_eq!(d.iter().fold(0, |a, b| a ^ b), p[0x94 + 128 + k * 0x90], "EDC of chunk {k}");
    }
    assert_eq!(p[0x94 + 0x2CF], 0x5A, "end's terminator");
}

// ====================================================================== discs

/// A small ISO: PVD at 16, root directory at 20 with SYSTEM.CNF (sector 21); sector k
/// beyond holds the byte k & FF. `dvd`: make the PVD's two block-size copies differ.
fn make_iso(cnf: &str, sectors: u32, dvd: bool) -> std::path::PathBuf {
    let mut img = vec![0u8; sectors as usize * 2048];
    for k in 22..sectors as usize { img[k * 2048..(k + 1) * 2048].fill(k as u8); }
    let pvd = &mut img[16 * 2048..17 * 2048];
    pvd[0] = 1;
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[8..19].copy_from_slice(b"PLAYSTATION");
    // root directory record at 156: extent 20, size 2048 (LE and BE)
    pvd[156] = 34;
    pvd[158..162].copy_from_slice(&20u32.to_le_bytes());
    pvd[166..170].copy_from_slice(&2048u32.to_le_bytes());
    pvd[170..174].copy_from_slice(&2048u32.to_be_bytes());
    if dvd { pvd[171] = 0x55; }
    let dir = &mut img[20 * 2048..21 * 2048];
    let name = b"SYSTEM.CNF;1";
    let len = 33 + name.len() + 1;
    dir[0] = len as u8;
    dir[2..6].copy_from_slice(&21u32.to_le_bytes());
    dir[10..14].copy_from_slice(&(cnf.len() as u32).to_le_bytes());
    dir[32] = name.len() as u8;
    dir[33..33 + name.len()].copy_from_slice(name);
    img[21 * 2048..21 * 2048 + cnf.len()].copy_from_slice(cnf.as_bytes());
    // a file each: tests run in parallel and rewrote each other's image
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mimesys_ps2_{}_{n}_{}.iso", std::process::id(), if dvd { "dvd" } else { "cd" }));
    std::fs::write(&dir, &img).unwrap();
    dir
}

#[test]
fn ps2_disc_detection_and_serial() {
    use crate::common::disc::Disc;
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\nVER = 1.00\r\n", 64, true);
    let mut d = Disc::open(&p).unwrap();
    let i = super::iso::disc_info(&mut d).unwrap();
    assert!(i.ps2 && i.dvd);
    assert_eq!(i.serial, "SLUS-20062");
    assert_eq!(i.disc_type, super::iso::TYPE_PS2_DVD);
    let mut blob = crate::segacd::PATH_MAGIC.to_vec();
    blob.extend_from_slice(p.to_str().unwrap().as_bytes());
    assert!(super::iso::is_ps2_disc(&blob));
    let g = crate::common::rom_detect::detect(&blob, p.to_str().unwrap());
    assert_eq!(g[0].system, "ps2", "before PS1 (both say PLAYSTATION)");
    let p1 = make_iso("BOOT = cdrom:\\SLUS_005.94;1\r\n", 64, false);
    let mut d1 = Disc::open(&p1).unwrap();
    let i1 = super::iso::disc_info(&mut d1).unwrap();
    assert!(!i1.ps2 && !i1.dvd);
    let _ = (std::fs::remove_file(p), std::fs::remove_file(p1));
}

/// N 06 (CD read, 2048): two sectors into IOP DMA channel 3, then the interrupt; N 08
/// (DVD read) adds the 12-byte ID
#[test]
fn cdvd_reads_sectors_into_dma_channel_3() {
    use crate::common::disc::Disc;
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 64, false);
    let mut c = super::cdvd::Cdvd::default();
    c.insert(Disc::open(&p).unwrap());
    let mut dma = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut i_stat = 0u32;
    let setup = |dma: &mut super::iop_dma::IopDma, words: u32, blocks: u32| {
        dma.write(0x1F80_10F0, 1 << 15, u32::MAX);
        dma.write(0x1F80_1578, 1, u32::MAX);
        dma.write(0x1F80_10B0, 0x1000, u32::MAX);
        dma.write(0x1F80_10B4, blocks << 16 | words, u32::MAX);
        dma.write(0x1F80_10B8, 0x0100_0000, u32::MAX);
    };
    let n = |c: &mut super::cdvd::Cdvd, i: &mut u32, cmd: u8, params: &[u8]| {
        for &b in params { c.write(0x1F40_2005, b, i); }
        c.write(0x1F40_2004, cmd, i);
    };
    setup(&mut dma, 512, 2);
    n(&mut c, &mut i_stat, 0x06, &[30, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0]);
    assert_eq!(c.read(0x1F40_2005) & 0xC0, 0x80, "busy");
    let mut t = 0;
    while c.istat & 2 == 0 && t < 4000 { c.tick(10_000, &mut dma, &mut ram, &mut i_stat); t += 1; }
    assert!(c.istat & 2 != 0 && i_stat & super::hw::IOP_CDVD != 0, "finished with the interrupt");
    assert_eq!(c.read(0x1F40_2005) & 0xC1, 0x40);
    assert_eq!(&ram[0x1000..0x1003], &[30, 30, 30]);
    assert_eq!(&ram[0x1800..0x1803], &[31, 31, 31]);
    assert_eq!(dma.ch[3].chcr >> 24 & 1, 0, "channel 3 ended");
    assert_eq!(c.sectors, 2);
    // a DVD read on a CD: error 14h
    c.istat = 0;
    n(&mut c, &mut i_stat, 0x08, &[30, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(c.read(0x1F40_2006), 0x14);
    let _ = std::fs::remove_file(p);
    // the same on a DVD
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 64, true);
    let mut c = super::cdvd::Cdvd::default();
    c.insert(Disc::open(&p).unwrap());
    setup(&mut dma, 516, 1);
    n(&mut c, &mut i_stat, 0x08, &[40, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    let mut t = 0;
    while c.istat & 2 == 0 && t < 4000 { c.tick(10_000, &mut dma, &mut ram, &mut i_stat); t += 1; }
    assert_eq!(&ram[0x1000..0x1004], &[0x20, 0x03, 0x00, 40], "layer 0, sector 40 + 30000h");
    assert_eq!(ram[0x1000 + 12], 40);
    let _ = std::fs::remove_file(p);
}

#[test]
fn disc_key_from_the_serial() {
    let k = super::cdvd::disc_key("SLUS-20062", 75);
    assert_eq!(k[15], 0x05);
    assert_eq!(k[14], (((20062 & 0x3E0) >> 2) | 4) as u8);
    assert_eq!(k[4], (((20062 & 0x1F) << 3) | ((b'S' as u32 & 0x7F) << 21 & 0x0E00_0000) >> 25) as u8);
    assert_eq!(super::cdvd::disc_key("SLUS-20062", 0)[15], 0x01);
}

/// PS2_ISO=path: what the detector and disc_info say about a real image
#[test]
#[ignore]
fn ps2_iso_probe() {
    let p = std::env::var("PS2_ISO").expect("PS2_ISO=path");
    let mut d = crate::common::disc::Disc::open(std::path::Path::new(&p)).unwrap();
    println!("tracks {:?} leadout {}", d.tracks.len(), d.leadout);
    println!("SYSTEM.CNF: {:?}", super::iso::read_root_file(&mut d, "SYSTEM.CNF").map(|v| String::from_utf8_lossy(&v).to_string()));
    println!("info: {:?}", super::iso::disc_info(&mut d));
    let mut blob = crate::segacd::PATH_MAGIC.to_vec();
    blob.extend_from_slice(p.as_bytes());
    let g = crate::common::rom_detect::detect(&blob, &p);
    println!("detect: {:?}", g.iter().map(|g| (g.system, g.why.clone())).collect::<Vec<_>>());
}

/// The BIOS's settings survive: config written through S 40 / 42 / 43 reads back through
/// S 40 / 41, from the NVRAM file; S 0B / 0A words too
#[test]
fn nvram_config_is_kept() {
    let dir = std::env::temp_dir().join(format!("mimesys_nvm_{}", std::process::id()));
    crate::common::debug_log::set_data_dir(dir.to_str().unwrap());
    let mut i = 0u32;
    let s = |c: &mut super::cdvd::Cdvd, i: &mut u32, cmd: u8, params: &[u8]| -> Vec<u8> {
        for &b in params { c.write(0x1F40_2017, b, i); }
        c.write(0x1F40_2016, cmd, i);
        let mut out = Vec::new();
        while c.read(0x1F40_2017) & 0x40 == 0 { out.push(c.read(0x1F40_2018)); }
        out
    };
    let mut c = super::cdvd::Cdvd::default();
    s(&mut c, &mut i, 0x40, &[1, 1, 2]);
    let block: Vec<u8> = (1..=16).collect();
    s(&mut c, &mut i, 0x42, &block);
    s(&mut c, &mut i, 0x42, &[0x80; 16]);
    s(&mut c, &mut i, 0x43, &[]);
    s(&mut c, &mut i, 0x0B, &[0x00, 0x10, 0xAB, 0xCD]);
    // a fresh drive (next boot) reads it back from the file
    let mut c = super::cdvd::Cdvd::default();
    s(&mut c, &mut i, 0x40, &[0, 1, 2]);
    assert_eq!(s(&mut c, &mut i, 0x41, &[]), block);
    assert_eq!(s(&mut c, &mut i, 0x41, &[]), vec![0x80; 16]);
    s(&mut c, &mut i, 0x43, &[]);
    assert_eq!(s(&mut c, &mut i, 0x0A, &[0x00, 0x10]), [0, 0xAB, 0xCD]);
    let _ = std::fs::remove_dir_all(dir);
}

/// CDVDMAN waits for the ready register's 08h (mechacon initialised)
#[test]
fn cdvd_ready_has_mecha_init() {
    let mut c = super::cdvd::Cdvd::default();
    assert_eq!(c.read(0x1F40_2005) & 0x4C, 0x4C);
}

/// The SIF RPC log names binds, their replies and calls by server id
#[test]
fn rpc_log_names_calls_by_sid() {
    let mut r = super::hw::RpcLog::default();
    r.note(&[0x2400_0000, 0, 0x8000_0009, 0, 1, 2, 3, 4, 0x8000_0592], true);
    r.note(&[0x3000_0000, 0, 0x8000_0008, 0, 1, 2, 3, 4, 0x8000_0009, 0x1234, 0, 0], false);
    r.note(&[0x40, 3, 0, 0, 0x42, 3, 0, 0], true);           // the call's data block
    r.note(&[0x3800_0000, 0, 0x8000_000A, 0, 1, 2, 3, 4, 5, 16, 0, 16, 0, 0x1234], true);
    assert_eq!(r.call_args.back().unwrap(), "#1 call 80000592 f5 (8 words at 0): [00000040 00000003 00000000 00000000] [00000042 00000003 00000000 00000000]");
    r.note(&[0x3800_0000, 0, 0x8000_000A, 0, 1, 2, 3, 9, 5, 16, 0, 16, 0, 0x1234], true);
    r.note(&[0x3800_0000, 0, 0x8000_000A, 0, 1, 2, 3, 10, 5, 16, 0, 16, 0, 0x1234], true);
    assert_eq!(r.call_args.back().unwrap(), "#2 call 80000592 f5: no data x2");
    for k in [9, 10] { r.note(&[0x3000_0000, 0, 0x8000_0008, 0, 1, 2, 3, k, 0x8000_000A, 0, 0, 0], false); }
    assert!(r.counts.contains_key("bind 80000592"));
    assert!(r.counts.contains_key("bound 80000592"));
    assert!(r.counts.contains_key("call 80000592 f5"), "{:?}", r.counts);
    assert_eq!(r.waiting.len(), 1);
    r.note(&[0x3000_0000, 0, 0x8000_0008, 0, 1, 2, 3, 4, 0x8000_000A, 0, 0, 0], false);
    assert!(r.waiting.is_empty());
    assert!(r.counts.contains_key("answered 80000592 f5"), "{:?}", r.counts);
}

/// A compare value past the wrap still fires (the EE kernel's alarms set COMP = COUNT +
/// delay, mod 10000h); same for the IOP's 16-bit targets
#[test]
fn timer_compare_fires_across_the_wrap() {
    let mut t = super::timers::EeTimer::default();
    t.write(0x10, 0x80 | 0x100);         // bus clock, count, compare interrupt
    t.write(0x00, 0xFF00);
    t.write(0x20, 0x0050);
    assert!(t.tick(0x200, 0), "compare in the wrapped part");
    assert_eq!(t.count, 0x100);
    let mut i = super::timers::IopTimer::default();
    i.write(0x4, 0x10 | 0x40);           // target interrupt, repeat
    i.count = 0xFFF0;
    i.write(0x8, 0x0008);
    assert!(i.tick(0, 0x20, 0), "IOP target in the wrapped part");
}

/// The EE reads the CDVD registers too (OSDSYS polls the disc type at 1F40_200F)
#[test]
fn ee_reads_the_cdvd_registers() {
    use crate::common::cpu::r5900::EeBus;
    let mut h = super::hw::Hw::new(vec![0; super::hw::BIOS_SIZE]);
    {
        let mut v = super::hw::EeView(&mut h);
        assert_eq!(v.read8(0x1F40_200F), 0, "no disc");
        assert_eq!(v.read8(0x1F40_2005) & 0x4C, 0x4C, "drive ready");
    }
    assert_eq!(h.cdvd.reads[0x0F], 1, "went to the drive");
}

/// A read that runs past the image's last sector finishes (zeros there); one that
/// starts past it fails with 32h
#[test]
fn cdvd_read_past_the_end() {
    use crate::common::disc::Disc;
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 64, false);
    let mut c = super::cdvd::Cdvd::default();
    let d = Disc::open(&p).unwrap();
    let end = d.leadout;
    c.insert(d);
    let mut dma = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut i = 0u32;
    let run = |c: &mut super::cdvd::Cdvd, dma: &mut super::iop_dma::IopDma, ram: &mut Vec<u8>, i: &mut u32, lba: u32| {
        dma.write(0x1F80_10F0, 1 << 15, u32::MAX);
        dma.write(0x1F80_1578, 1, u32::MAX);
        dma.write(0x1F80_10B0, 0x1000, u32::MAX);
        dma.write(0x1F80_10B4, 2 << 16 | 512, u32::MAX);
        dma.write(0x1F80_10B8, 0x0100_0000, u32::MAX);
        c.istat = 0;
        let l = lba.to_le_bytes();
        for b in [l[0], l[1], l[2], l[3], 2, 0, 0, 0, 0, 0, 0] { c.write(0x1F40_2005, b, i); }
        c.write(0x1F40_2004, 0x06, i);
        let mut t = 0;
        while c.istat & 2 == 0 && t < 4000 { c.tick(10_000, dma, ram, i); t += 1; }
        c.read(0x1F40_2005) & 0x41
    };
    assert_eq!(run(&mut c, &mut dma, &mut ram, &mut i, end - 1), 0x40, "runs past the end: fine");
    assert_eq!(run(&mut c, &mut dma, &mut ram, &mut i, end), 0x41, "starts past the end: error");
    assert_eq!(c.read(0x1F40_2006), 0x32);
}

/// Metal Gear Solid 2 Substance reads DEMO2.DAT, a padding file past its (trimmed)
/// image's end: reads up to the ISO volume size get zeros, past it they fail
#[test]
fn cdvd_reads_up_to_the_volume_size_of_a_trimmed_image() {
    use crate::common::disc::Disc;
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 64, false);
    let mut img = std::fs::read(&p).unwrap();
    img[16 * 2048 + 80..16 * 2048 + 84].copy_from_slice(&100u32.to_le_bytes());
    std::fs::write(&p, &img).unwrap();
    let mut c = super::cdvd::Cdvd::default();
    c.insert(Disc::open(&p).unwrap());
    assert_eq!(c.volume_end, 100);
    let mut dma = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut i = 0u32;
    let mut run = |lba: u32| {
        dma.write(0x1F80_10F0, 1 << 15, u32::MAX);
        dma.write(0x1F80_1578, 1, u32::MAX);
        dma.write(0x1F80_10B0, 0x1000, u32::MAX);
        dma.write(0x1F80_10B4, 2 << 16 | 512, u32::MAX);
        dma.write(0x1F80_10B8, 0x0100_0000, u32::MAX);
        c.istat = 0;
        let l = lba.to_le_bytes();
        for b in [l[0], l[1], l[2], l[3], 2, 0, 0, 0, 0, 0, 0] { c.write(0x1F40_2005, b, &mut i); }
        c.write(0x1F40_2004, 0x06, &mut i);
        let mut t = 0;
        while c.istat & 2 == 0 && t < 4000 { c.tick(10_000, &mut dma, &mut ram, &mut i); t += 1; }
        c.read(0x1F40_2005) & 0x41
    };
    assert_eq!(run(70), 0x40, "past the image, inside the volume: zeros");
    assert_eq!(run(100), 0x41, "past the volume: error");
}

/// A dual-layer (PTP) DVD image: layer 0's volume size is smaller than the image and
/// layer 1's volume descriptor sits there (Metal Gear Solid 2 Substance reads its layer-1
/// files through it)
#[test]
fn cdvd_finds_layer_1_of_a_dual_layer_image() {
    use crate::common::disc::Disc;
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 96, true);
    let mut img = std::fs::read(&p).unwrap();
    img[16 * 2048 + 80..16 * 2048 + 84].copy_from_slice(&40u32.to_le_bytes());
    let l1 = (40 + 16) * 2048;
    img[l1..l1 + 6].copy_from_slice(b"\x01CD001");
    std::fs::write(&p, &img).unwrap();
    let mut c = super::cdvd::Cdvd::default();
    c.insert(Disc::open(&p).unwrap());
    assert_eq!(c.layer1, 40);
    // a single-layer image stays single
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 96, true);
    let mut c = super::cdvd::Cdvd::default();
    c.insert(Disc::open(&p).unwrap());
    assert_eq!(c.layer1, 0);
}

/// CDVDMAN's 2340-byte read: BCR 15 words × 39 blocks per sector, 8 sectors
#[test]
fn cdvd_reads_2340_byte_sectors() {
    use crate::common::disc::Disc;
    let p = make_iso("BOOT2 = cdrom0:\\SLUS_200.62;1\r\n", 64, false);
    let mut c = super::cdvd::Cdvd::default();
    c.insert(Disc::open(&p).unwrap());
    let mut dma = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut i = 0u32;
    dma.write(0x1F80_10F0, 1 << 15, u32::MAX);
    dma.write(0x1F80_1578, 1, u32::MAX);
    dma.write(0x1F80_10B0, 0x1000, u32::MAX);
    dma.write(0x1F80_10B4, (39 * 8) << 16 | 15, u32::MAX);
    dma.write(0x1F80_10B8, 0x4100_0200, u32::MAX);
    for b in [40u8, 0, 0, 0, 8, 0, 0, 0, 0, 4, 2] { c.write(0x1F40_2005, b, &mut i); }
    c.write(0x1F40_2004, 0x06, &mut i);
    let mut t = 0;
    while c.istat & 2 == 0 && t < 40_000 { c.tick(1_000, &mut dma, &mut ram, &mut i); t += 1; }
    println!("2340 read: {} k cycles, ready {:02X}, sectors {}", t, c.read(0x1F40_2005), c.sectors);
    assert_eq!(c.read(0x1F40_2005) & 0x41, 0x40);
    assert_eq!(c.sectors, 8);
}

/// MFIFO (D_CTRL MFD 2): SPR_FROM fills a ring buffer, VIF1 follows the tags in it up to
/// SPR_FROM's MADR and waits there (STR stays on); the write wraps at the ring's end
#[test]
fn mfifo_vif1_drains_the_ring() {
    use super::dmac::{Dmac, VIF1};
    let mut d = Dmac::default();
    let mut ram = vec![0u8; 0x200_0000];
    let mut spr = vec![0u8; 0x4000];
    let mut sif = super::hw::Sif::default();
    let w = |d: &mut Dmac, a: u32, v: u32| d.write(a & 0xFFFF, v, u32::MAX);
    w(&mut d, 0x1000_E000, 1 | 2 << 2);                  // DMAE, MFD = VIF1
    w(&mut d, 0x1000_E050, 0x80_0000);                   // RBOR
    w(&mut d, 0x1000_E040, 0x30);                        // RBSR: 4 quadwords
    // VIF1: source chain + TTE, from the ring's start
    w(&mut d, 0x1000_9030, 0x80_0000);
    w(&mut d, 0x1000_9000, 0x1C5);
    let put = |spr: &mut Vec<u8>, i: usize, q: u128| spr[i * 16..i * 16 + 16].copy_from_slice(&q.to_le_bytes());
    // packet 1: CNT tag (1 qw) + data, written by SPR_FROM at the ring's start
    put(&mut spr, 0, 0x1000_0001 | 0x1111u128 << 64);
    put(&mut spr, 1, 0xAAAA);
    w(&mut d, 0x1000_D010, 0x80_0000);
    w(&mut d, 0x1000_D080, 0);
    w(&mut d, 0x1000_D020, 2);
    w(&mut d, 0x1000_D000, 0x100);
    d.step(&mut ram, &mut spr, &mut sif);                // SPR_FROM fills
    d.step(&mut ram, &mut spr, &mut sif);                // VIF1 drains
    assert_eq!(d.vif1_out, vec![0x1111, 0, 0xAAAA, 0, 0, 0]);
    assert_eq!(d.ch[VIF1].tadr, 0x80_0020);
    assert!(d.ch[VIF1].chcr & 0x100 != 0, "waits for more");
    // packet 2 wraps: tag at ring +20h, data at +30h, the next tag back at +0
    d.vif1_out.clear();
    put(&mut spr, 2, 0x1000_0001 | 0x2222u128 << 64);
    put(&mut spr, 3, 0xBBBB);
    w(&mut d, 0x1000_D080, 0x20);
    w(&mut d, 0x1000_D020, 2);
    w(&mut d, 0x1000_D000, 0x100);
    d.step(&mut ram, &mut spr, &mut sif);
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.vif1_out, vec![0x2222, 0, 0xBBBB, 0, 0, 0]);
    assert_eq!(d.ch[VIF1].tadr, 0x80_0000, "wrapped");
    assert_eq!(d.ch[super::dmac::SPR_FROM].madr, 0x80_0000);
}

/// The MFIFO drain waits inside a tag's data until SPR_FROM has written it (Guitar Hero
/// sends tag and data with separate 1-qw transfers)
#[test]
fn mfifo_drain_waits_for_a_tags_data() {
    use super::dmac::{Dmac, SPR_FROM, VIF1};
    let mut d = Dmac::default();
    let mut ram = vec![0u8; 0x200_0000];
    let mut spr = vec![0u8; 0x4000];
    let mut sif = super::hw::Sif::default();
    let w = |d: &mut Dmac, a: u32, v: u32| d.write(a & 0xFFFF, v, u32::MAX);
    w(&mut d, 0x1000_E000, 1 | 2 << 2);
    w(&mut d, 0x1000_E050, 0x80_0000);
    w(&mut d, 0x1000_E040, 0xFF0);                       // 256 qw
    w(&mut d, 0x1000_9030, 0x80_0000);
    w(&mut d, 0x1000_9000, 0x1C5);
    let put = |spr: &mut Vec<u8>, i: usize, q: u128| spr[i * 16..i * 16 + 16].copy_from_slice(&q.to_le_bytes());
    // stale END tag in the ring where the data will go
    ram[0x80_0010..0x80_0020].copy_from_slice(&(0x7000_0000u128).to_le_bytes());
    // CNT 1 qw: only the tag is written first
    put(&mut spr, 0, 0x1000_0001 | 0x1111u128 << 64);
    put(&mut spr, 1, 0xAAAA);
    w(&mut d, 0x1000_D010, 0x80_0000);
    w(&mut d, 0x1000_D080, 0);
    w(&mut d, 0x1000_D020, 1);
    w(&mut d, 0x1000_D000, 0x100);
    d.step(&mut ram, &mut spr, &mut sif);
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.vif1_out, vec![0x1111, 0], "the tag's VIF codes, no data yet");
    assert_eq!(d.ch[VIF1].qwc, 1);
    assert_eq!(d.ch[VIF1].tadr, 0x80_0010, "TADR at the CNT's unread data, not past it");
    // its data now
    w(&mut d, 0x1000_D080, 0x10);
    w(&mut d, 0x1000_D020, 1);
    w(&mut d, 0x1000_D000, 0x100);
    d.step(&mut ram, &mut spr, &mut sif);
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.vif1_out, vec![0x1111, 0, 0xAAAA, 0, 0, 0]);
    assert_eq!(d.ch[VIF1].tadr, 0x80_0020);
    assert_eq!(d.ch[SPR_FROM].madr, 0x80_0020);
    assert!(d.ch[VIF1].chcr & 0x100 != 0, "still running, waiting for more");
}

/// SPR_FROM destination chain (CHCR MOD 1): CNT / END tags in the scratchpad, each
/// followed by its data, ADDR = where it goes. GoW II sends Kratos's bone matrices this
/// way (CHCR 104, QWC 0); copying nothing left them zero and Kratos invisible
#[test]
fn spr_from_destination_chain() {
    use super::dmac::{Dmac, SPR_FROM};
    let mut d = Dmac::default();
    let mut ram = vec![0u8; 0x200_0000];
    let mut spr = vec![0u8; 0x4000];
    let mut sif = super::hw::Sif::default();
    let w = |d: &mut Dmac, a: u32, v: u32| d.write(a & 0xFFFF, v, u32::MAX);
    let put = |spr: &mut Vec<u8>, i: usize, q: u128| spr[i * 16..i * 16 + 16].copy_from_slice(&q.to_le_bytes());
    put(&mut spr, 0, 0x1000_0002 | 0x56_7D20u128 << 32);     // CNT 2 qw -> 567D20
    put(&mut spr, 1, 0x1111);
    put(&mut spr, 2, 0x2222);
    put(&mut spr, 3, 0x7000_0001 | 0x56_6260u128 << 32);     // END 1 qw -> 566260
    put(&mut spr, 4, 0x3333);
    w(&mut d, 0x1000_E000, 1);
    w(&mut d, 0x1000_D080, 0);
    w(&mut d, 0x1000_D020, 0);
    w(&mut d, 0x1000_D000, 0x104);
    d.step(&mut ram, &mut spr, &mut sif);
    let q = |ram: &Vec<u8>, a: usize| u128::from_le_bytes(ram[a..a + 16].try_into().unwrap());
    assert_eq!([q(&ram, 0x56_7D20), q(&ram, 0x56_7D30), q(&ram, 0x56_6260)], [0x1111, 0x2222, 0x3333]);
    assert_eq!(d.ch[SPR_FROM].chcr & 0x100, 0, "ended at the END tag");
    assert_eq!(d.ch[SPR_FROM].sadr, 0x50);
}

/// SPU2 auto-DMA goes a block (512 samples' worth of a half) at a time as the input
/// buffer plays: 12 KB on core 1 is 12 blocks; one at the start, then one a half, so the
/// last is sent 11 halves (58 ms) in. Right after the start MADR is one block in (Vice
/// City's sound driver measures that and retries forever on two blocks)
#[test]
fn spu2_auto_dma_runs_at_the_audio_rate() {
    let mut d = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut sif = super::hw::Sif::default();
    let mut sio2 = super::sio2::Sio2::default();
    let mut spu2 = super::spu2::Spu2::default();
    d.write(0x1F80_1578, 1, u32::MAX);              // DMACEN
    d.write(0x1F80_1570, 0x8888_8888, u32::MAX);    // DPCR2: channels on
    d.write(0x1F80_1500, 0xE_7DF0, u32::MAX);
    d.write(0x1F80_1504, 0x00C0_0000, u32::MAX);
    d.write(0x1F80_1508, 0x0100_0201, u32::MAX);
    spu2.write16(0x5B0, 2);                         // core 1 ADMAS
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[7].madr, 0xE_7DF0, "the first block 32 samples in");
    spu2.tick(32 * 768);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[7].madr, 0xE_7DF0 + 0x400);
    let ms = |c: i64| c * 1000 / 36_864_000;
    let mut t = 0i64;
    while d.ch[7].chcr >> 24 & 1 != 0 && t < 36_864_000 {
        d.tick_spu(10_000);
        spu2.tick(10_000);
        d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
        t += 10_000;
    }
    assert!((57..=60).contains(&ms(t)), "{} ms", ms(t));
    // without auto-DMA: the data at once, the end after the transfer's time
    spu2.write16(0x5B0, 0);
    d.write(0x1F80_1508, 0x0100_0201, u32::MAX);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[7].chcr >> 24 & 1, 1);
    d.tick_spu(super::iop_dma::spu_dma_cycles() * 2 * 0x10 * 0xC0);
    assert_eq!(d.ch[7].chcr >> 24 & 1, 0);
}

/// The ADMA input plays at the output-area position: after a restart one block goes in
/// 32 samples later (0404; 0403: at once) and the next ones when output position 0FFh /
/// 1FFh has played, wherever the restart was. Vice City's sound driver restarts core 0's ADMA, then reads the DMA
/// position when output word 0 changes, and retries forever unless it is 200h-700h
/// into its buffer (0403)
#[test]
fn spu2_key_on_keeps_the_repeat_address() {
    let mut spu2 = super::spu2::Spu2::default();
    spu2.ram[0x3000] = 0x0300;                  // a block with loop end + repeat
    spu2.ram[0x5000] = 0x0300;
    spu2.write16(0x1C4, 0);                      // core 0 voice 0 LSA 4000h, written before the key on
    spu2.write16(0x1C6, 0x4000);
    spu2.write16(0x1C0, 0);                      // SSA 3000h
    spu2.write16(0x1C2, 0x3000);
    spu2.write16(0x004, 0x1000);                 // pitch 1.0
    spu2.write16(0x1A0, 1);                      // key on voice 0
    spu2.tick(40 * 768);                         // past the first block's 28 samples
    let d = spu2.detail();
    assert!(d.contains("c0v0") && d.contains("rep 04000"), "{d}");
    // the key on started at SSA, and the block's end went to the written repeat address
    assert!(d.contains("cur 04000"), "{d}");
}

#[test]
fn spu2_adma_blocks_follow_the_output_position() {
    let mut d = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut sif = super::hw::Sif::default();
    let mut sio2 = super::sio2::Sio2::default();
    let mut spu2 = super::spu2::Spu2::default();
    d.write(0x1F80_1578, 1, u32::MAX);
    d.write(0x1F80_10F0, 0x8888_8888, u32::MAX);    // DPCR: channel 4 on
    spu2.tick(0x40 * 768);                          // output position 40h
    spu2.write16(0x1B0, 1);                         // core 0 ADMAS
    d.write(0x1F80_10C0, 0x8_0000, u32::MAX);       // DMA4: 16 blocks
    d.write(0x1F80_10C4, 0x0010_0100, u32::MAX);
    d.write(0x1F80_10C8, 0x0100_0201, u32::MAX);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[4].madr, 0x8_0000, "nothing right at the start");
    spu2.tick(31 * 768);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[4].madr, 0x8_0000, "nor 31 samples in");
    spu2.tick(768);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[4].madr, 0x8_0400, "one block 32 samples after the start");
    spu2.tick(0x9F * 768);                          // to 0FFh: half 0 not done yet
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[4].madr, 0x8_0400);
    spu2.tick(768);                                 // 0FFh played
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[4].madr, 0x8_0800, "the next block when 0FFh has played");
    spu2.tick(0x100 * 768);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(d.ch[4].madr, 0x8_0C00, "and when 1FFh has played");
}

/// Vice City's sound-driver calibration (IOP 8AAC8), modelled: core 1 voice 23 plays
/// noise into core 1's dry-L output area; every few samples the driver reads output
/// word 0 (SPU 1800h) and on a change notes core 0's ADMA position in its 1000h-byte
/// buffer, then restarts the ADMA from the second half (800h). Readings of exactly
/// 800h are ignored; the run passes when the 4 kept after the first are 200h-700h
/// (8B418). libsd restarts the DMA at the buffer start when it ends (loop mode)
fn vc_calibration(poll: u32) -> Vec<u32> {
    let mut d = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut sif = super::hw::Sif::default();
    let mut sio2 = super::sio2::Sio2::default();
    let mut spu2 = super::spu2::Spu2::default();
    d.write(0x1F80_1578, 1, u32::MAX);
    d.write(0x1F80_10F0, 0x8888_8888, u32::MAX);
    // core 1 voice 23: noise (clock 1Eh), dry L
    spu2.write16(0x59A, 0x1E << 8);                 // core 1 ATTR: noise clock
    spu2.write16(0x586, 0x80);                      // NON hi: voice 23
    spu2.write16(0x58A, 0x80);                      // VMIXL hi
    spu2.write16(0x570, 0x3FFF);                    // VOLL
    spu2.write16(0x576, 0x000F);                    // ADSR1
    spu2.write16(0x578, 0x0005);                    // ADSR2
    spu2.write16(0x5A2, 0x80);                      // KON hi
    let base = 0x8_EBB0u32;
    let start = |d: &mut super::iop_dma::IopDma, spu2: &mut super::spu2::Spu2, from: u32, bytes: u32| {
        d.write(0x1F80_10C8, 0, u32::MAX);
        spu2.write16(0x1B0, 0);
        spu2.write16(0x1B0, 1);
        d.write(0x1F80_10C0, from, u32::MAX);
        d.write(0x1F80_10C4, (bytes / 64) << 16 | 0x10, u32::MAX);
        d.write(0x1F80_10C8, 0x0100_0201, u32::MAX);
    };
    start(&mut d, &mut spu2, base, 0x1000);
    let (mut prev, mut slots, mut t) = (0u32, Vec::new(), 0u32);
    while slots.len() < 5 && t < 48_000 * 10 {
        spu2.tick(768);
        d.tick_spu(768);
        d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
        if d.ch[4].chcr >> 24 & 1 == 0 {
            // libsd's loop: the DMA again from the buffer start (ADMA left running)
            d.write(0x1F80_10C0, base, u32::MAX);
            d.write(0x1F80_10C4, (0x1000 / 64) << 16 | 0x10, u32::MAX);
            d.write(0x1F80_10C8, 0x0100_0201, u32::MAX);
        }
        t += 1;
        if t % poll != 0 { continue; }
        let w = spu2.ram[0x1800] as u32 | (spu2.ram[0x1801] as u32) << 16;
        let pos = d.ch[4].madr.wrapping_sub(base) & 0xFF_FFFF;
        if w != prev {
            prev = w;
            if pos != 0x800 { slots.push(pos); }
            start(&mut d, &mut spu2, base + 0x800, 0x800);
        }
    }
    slots
}

#[test]
fn vice_city_sound_calibration_passes() {
    for poll in [1, 2, 3, 5, 8, 12] {
        let s = vc_calibration(poll);
        assert_eq!(s.len(), 5, "poll {poll}: {s:X?}");
        assert!(s[1..].iter().all(|&p| (0x200..=0x700).contains(&p)), "poll every {poll} samples: {s:X?}");
    }
}

/// Suikoden 3: the kernel acknowledges INTC_STAT and ERETs; INT0 must be gone by then,
/// or the handler runs again with STAT & MASK = 0 and jumps through table entry -1
#[test]
fn acknowledging_intc_drops_int0_at_once() {
    use crate::common::cpu::r5900::R5900;
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.intc_mask = hw::INT_VBON;
    h.raise_intc(hw::INT_VBON);
    // LUI r2, B000; ORI r2, F000; ADDIU r1, r0, 4; SW r1, 0(r2)
    let code = [0x3C02_B000u32, 0x3442_F000, 0x2401_0004, 0xAC41_0000];
    for (k, w) in code.iter().enumerate() { h.ram[0x1000 + 4 * k..0x1004 + 4 * k].copy_from_slice(&w.to_le_bytes()); }
    let mut ee = R5900::new();
    ee.jump(0x8000_1000);
    ee.set_int0(true);
    let mut bus = hw::EeView(&mut h);
    for _ in 0..4 { ee.step(&mut bus); }
    assert_eq!(h.intc_stat & hw::INT_VBON, 0);
    assert_eq!(ee.cause() & 0x400, 0, "INT0 still up after the acknowledge");
}

/// Dragon Quest 8: a VIF command with the I bit interrupts (INTC VIF1) and stalls the VIF
/// until FBRST.STC; ERR.MII turns that off
#[test]
fn vif_i_bit_interrupts_and_stalls() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    // NOP + I, then MARK 1234
    h.vif_feed(true, &[0x8000_0000, 0x0700_1234]);
    assert_ne!(h.intc_stat & hw::INT_VIF1, 0);
    assert_eq!(h.vif1.mark, 0, "the MARK must wait for the stall to end");
    let stat = h.ee_io_read(0x1000_3C00);
    assert_eq!(stat >> 10 & 3, 3, "VIS + INT");
    assert_eq!(stat >> 24 & 0x1F, 1, "FQC");
    // more data while stalled waits too
    h.vif_feed(true, &[0x0700_5678]);
    assert_eq!(h.vif1.mark, 0);
    h.ee_io_write(0x1000_3C10, 8, !0);
    assert_eq!(h.vif1.mark, 0x5678);
    assert_eq!(h.ee_io_read(0x1000_3C00), 1 << 6, "only MRK left");
    // MII: no interrupt, no stall
    h.intc_stat = 0;
    h.ee_io_write(0x1000_3C20, 1, !0);
    h.vif_feed(true, &[0x8700_0042, 0x0700_0043]);
    assert_eq!((h.intc_stat, h.vif1.mark), (0, 0x43));
    // an I-bit UNPACK interrupts after its data, not before
    h.ee_io_write(0x1000_3C20, 0, !0);
    h.vif_feed(true, &[0x0100_0404, 0xEC01_0000, 1, 2, 3]);
    assert_eq!(h.intc_stat & hw::INT_VIF1, 0);
    h.vif_feed(true, &[4]);
    assert_ne!(h.intc_stat & hw::INT_VIF1, 0);
    h.vu1_sync();
    assert_eq!(&h.vu1_data[0..16], &[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0]);
}

/// Persona 3 FES: VIF1 MSKPATH3 shows in GIF_STAT (M3P, which it polls) and holds the GIF
/// channel until unmasked; GIF_MODE M3R / IMT read back too
#[test]
fn mskpath3_masks_path3_and_shows_in_gif_stat() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.vif_feed(true, &[0x0600_8000, 0]);
    assert_eq!(h.ee_io_read(0x1000_3020) & 2, 2);
    // a GIF transfer of one quadword waits
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_A010, 0x1000, !0);
    h.ee_io_write(0x1000_A020, 1, !0);
    h.ee_io_write(0x1000_A000, 0x100, !0);
    let mut spr = vec![0u8; 0x4000];
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert!(h.dmac.gif_out.is_empty());
    // Persona then waits for the GIF FIFO to fill (FQC) before starting VIF1
    assert_eq!(h.ee_io_read(0x1000_3020) >> 24 & 0x1F, 1);
    h.vif_feed(true, &[0x0600_0000]);
    assert_eq!(h.ee_io_read(0x1000_3020) & 2, 0);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(h.dmac.gif_out.len(), 1);
    h.ee_io_write(0x1000_3010, 5, !0);
    assert_eq!(h.ee_io_read(0x1000_3020) & 0xF, 5);
    assert!(h.dmac.gif_hold);
}

/// Persona 3 FES's SECRMAN resets card auth with 81 F3 sent as 2 bytes and 5 received
/// (SEND3 bits 8-16 / 18-26): the 5-byte reply must come back
#[test]
fn sio2_send_and_receive_lengths_differ() {
    let mut s = super::sio2::Sio2::default();
    s.cards[0] = Some(super::memcard::MemCard::new(&[]));
    s.send3[0] = 2 | 2 << 8 | 5 << 18;
    s.fifo_in.extend([0x81, 0xF3]);
    s.write(0x1F80_8268, 1);
    assert!(s.run());
    let p: Vec<u8> = s.fifo_out.iter().copied().collect();
    assert_eq!(p, [0, 0, 0, 0x2B, 0x55]);
}

/// A VIF1 chain ends a little after its data has gone (64 EE cycles + 1 a quadword), not
/// in the same step: Digimon World Data Squad's flip thread marks the shown buffer just
/// after starting VIF1, and the VIF1 end handler frees it
#[test]
fn vif1_ends_after_its_data() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    // END tag with 2 quadwords of VIF NOPs after it
    let tag = 2u128 | 7 << 28;
    h.ram[0x2000..0x2010].copy_from_slice(&tag.to_le_bytes());
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_9030, 0x2000, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x105, !0);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(h.dmac.ch[super::dmac::VIF1].qwc, 0, "the data has gone");
    assert_ne!(h.dmac.ch[super::dmac::VIF1].chcr & 0x100, 0, "still running");
    assert_eq!(h.dmac.stat & 2, 0);
    h.dmac.end_tick(60);
    assert_ne!(h.dmac.ch[super::dmac::VIF1].chcr & 0x100, 0);
    h.dmac.end_tick(10);
    assert_eq!(h.dmac.ch[super::dmac::VIF1].chcr & 0x100, 0, "ended");
    assert_ne!(h.dmac.stat & 2, 0);
}

/// VIF1 DMA moves at the bus's pace (2 EE cycles a quadword, tags too): data the EE
/// writes after the start but before the channel gets there is what it reads (0462;
/// Predator: Concrete Jungle patches its last material headers right after the kick)
#[test]
fn vif1_dma_moves_at_the_bus_rate() {
    if super::dmac::vif1_rate() != 2 { return; }
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    let tag = 100u128 | 7 << 28;                // END, 100 qw of VIF NOPs
    h.ram[0x2000..0x2010].copy_from_slice(&tag.to_le_bytes());
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_9030, 0x2000, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x105, !0);
    h.dmac.vif1_credit_tick(20);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(h.dmac.ch[super::dmac::VIF1].qwc, 91, "the tag and 9 quadwords in 20 cycles");
    // the EE writes the last quadword now: the DMA hasn't read it yet
    let last = 0x2010 + 99 * 16;
    h.ram[last..last + 16].copy_from_slice(&0x0000_0000_0000_0000_0000_0000_0700_ABCDu128.to_le_bytes());
    for _ in 0..20 {
        h.dmac.vif1_credit_tick(256);
        h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    }
    assert_eq!(h.dmac.ch[super::dmac::VIF1].qwc, 0);
    let out = &h.dmac.vif1_out;
    assert_eq!(out[out.len() - 4], 0x0700_ABCD, "the late write was read");
}

/// A VIF1 transfer waiting to end (data moved) that the EE starts again ends at once and
/// runs the new chain (Soul Calibur II restarts VIF1 past each END tag from its GS
/// interrupt handler; the start was dropped and the menu never drawn)
#[test]
fn restarting_a_vif1_transfer_that_waits_to_end_starts_the_new_chain() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    let end = 2u128 | 7 << 28;                  // END, 2 qw of NOPs
    h.ram[0x2000..0x2010].copy_from_slice(&end.to_le_bytes());
    h.ram[0x2030..0x2040].copy_from_slice(&(1u128 | 7 << 28).to_le_bytes());
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_9030, 0x2000, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x105, !0);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert!(h.dmac.ending(super::dmac::VIF1));
    // the game: TADR past the END tag's data, QWC 0, CHCR | STR
    h.ee_io_write(0x1000_9030, 0x2030, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x145, !0);
    assert_ne!(h.dmac.stat & 2, 0, "the old transfer ended");
    assert_ne!(h.dmac.ch[super::dmac::VIF1].chcr & 0x100, 0, "the new one runs");
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(h.dmac.ch[super::dmac::VIF1].tadr, 0x2030, "it read the new chain's END tag");
    assert_eq!(h.dmac.ch[super::dmac::VIF1].madr, 0x2050);
}

/// With BUSDIR set (GS -> EE), VIF1_STAT shows FDR and FQC = the GS readback quadwords
/// waiting (up to 16) for the CPU at 1000_5000 (Soul Calibur II polls FQC before its LQs)
#[test]
fn vif1_stat_counts_gs_readback_data() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    for k in 0..3u128 { h.gs.readback.push_back(k); }
    assert_eq!(h.ee_io_read(0x1000_3C00) >> 24 & 0x1F, 0, "BUSDIR not set");
    h.gs.busdir = 1;
    let st = h.ee_io_read(0x1000_3C00);
    assert_eq!(st >> 24 & 0x1F, 3);
    assert_ne!(st & 1 << 23, 0, "FDR");
}

/// EE SIF1 stops while the SIF FIFO is full (128 words) and goes on as the IOP drains it
#[test]
fn sif1_waits_for_room_in_the_fifo() {
    use super::dmac::{self, Dmac};
    use super::hw::Sif;
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    let mut d = Dmac::default();
    let mut sif = Sif::default();
    d.write(0xE000, 1, u32::MAX);
    d.write(0xC410, 0x1000, u32::MAX);
    d.write(0xC420, 64, u32::MAX);
    d.write(0xC400, 0x101, u32::MAX);           // normal, from memory, STR
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(sif.fifo1.len(), 128);
    assert_ne!(d.ch[dmac::SIF1].chcr & 0x100, 0, "still running");
    sif.fifo1.clear();
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(sif.fifo1.len(), 128);
    sif.fifo1.clear();
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.ch[dmac::SIF1].chcr & 0x100, 0, "done");
}

/// DMA reaches VU memory at 1100_0000: Silent Hill 2 copies VU0's transformed
/// vertices (1100_4920) into the scratchpad with SPR_TO
#[test]
fn spr_to_reads_vu0_data_memory() {
    use super::dmac::{self, Dmac};
    use super::hw::Sif;
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    let (mut c0, mut d0) = (vec![0u8; 0x1000], vec![0u8; 0x1000]);
    d0[0x920..0x930].copy_from_slice(&0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00u128.to_le_bytes());
    let mut d = Dmac::default();
    let mut sif = Sif::default();
    d.write(0xE000, 1, u32::MAX);
    d.write(0xD480, 0x100, u32::MAX);           // SADR
    d.write(0xD410, 0x1100_4920, u32::MAX);     // MADR: VU0 data + 920
    d.write(0xD420, 1, u32::MAX);
    d.write(0xD400, 0x101, u32::MAX);
    dmac::set_vu_mem(&mut c0, &mut d0, None);
    d.step(&mut ram, &mut spr, &mut sif);
    dmac::clear_vu_mem();
    assert_eq!(u128::from_le_bytes(spr[0x100..0x110].try_into().unwrap()), 0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00);
}

/// While the VIF can't take data (a FLUSHA wait, a stall, words waiting) its DMA channel
/// moves nothing and doesn't end: Bully starts the next frame's texture uploads at VIF1's
/// end interrupt
#[test]
fn vif1_dma_waits_while_the_vif_is_blocked() {
    use super::dmac::{self, Dmac};
    use super::hw::Sif;
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    let mut d = Dmac::default();
    let mut sif = Sif::default();
    let tag = 2u128 | 7 << 28;                       // END, 2 qw of VIF NOPs
    ram[0x2000..0x2010].copy_from_slice(&tag.to_le_bytes());
    d.write(0xE000, 1, u32::MAX);
    d.write(0x9030, 0x2000, u32::MAX);
    d.write(0x9020, 0, u32::MAX);
    d.write(0x9000, 0x105, u32::MAX);
    d.vif1_blocked = true;
    d.step(&mut ram, &mut spr, &mut sif);
    assert!(d.vif1_out.is_empty(), "nothing moved while blocked");
    d.vif1_blocked = false;
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.vif1_out.len(), 8);
    // the VIF blocks on those words: no end yet, however long
    d.vif1_blocked = true;
    d.end_tick(10_000);
    assert_ne!(d.ch[dmac::VIF1].chcr & 0x100, 0);
    d.vif1_blocked = false;
    d.end_tick(10_000);
    assert_eq!(d.ch[dmac::VIF1].chcr & 0x100, 0);
}

/// Driver 3's movie chain: a tag whose VIF code (TTE) has the I bit stops the channel's
/// step there, so the VIF stalls before the channel reads the next REF's data
#[test]
fn vif1_dma_stops_at_a_tag_with_the_i_bit() {
    use super::dmac::Dmac;
    use super::hw::Sif;
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    let mut d = Dmac::default();
    let mut sif = Sif::default();
    // NEXT 0 qw with NOP+I as its VIF code, then REF 1 qw, then END
    let t0 = 2u128 << 28 | (0x2010u128 << 32) | (0x8000_0000u128 << 64);
    let t1 = 1u128 | 3 << 28 | (0x3000u128 << 32);
    let t2 = 7u128 << 28;
    ram[0x2000..0x2010].copy_from_slice(&t0.to_le_bytes());
    ram[0x2010..0x2020].copy_from_slice(&t1.to_le_bytes());
    ram[0x2020..0x2030].copy_from_slice(&t2.to_le_bytes());
    d.write(0xE000, 1, u32::MAX);
    d.write(0x9030, 0x2000, u32::MAX);
    d.write(0x9020, 0, u32::MAX);
    d.write(0x9000, 0x145, u32::MAX);             // chain, TTE, STR
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.vif1_out, vec![0x8000_0000, 0], "only the tag's codes");
    d.vif1_out.clear();
    d.step(&mut ram, &mut spr, &mut sif);
    assert_eq!(d.vif1_out.len(), 2 + 4 + 2, "then the REF and the END");
}

/// A chain ending in END (no data) whose VIF code has the I bit ends while the VIF stalls
/// on it (0464; Spy Hunter's VIF1 handler waits for the end before clearing the stall)
#[test]
fn an_end_tag_with_the_i_bit_ends_the_transfer() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    // CNT 1 qw of NOPs, then END 0 qw with I:FLUSHA as its VIF code
    let t0 = 1u128 | 1 << 28;
    let t1 = 7u128 << 28 | (0x9300_0000u128 << 64);
    h.ram[0x2000..0x2010].copy_from_slice(&t0.to_le_bytes());
    h.ram[0x2020..0x2030].copy_from_slice(&t1.to_le_bytes());
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_9030, 0x2000, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x145, !0);           // chain, TTE, STR
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    let words = std::mem::take(&mut h.dmac.vif1_out);
    h.vif_feed(true, &words);
    assert!(h.vif1.blocked(), "the VIF stalls on I:FLUSHA");
    for _ in 0..4 {
        let room = h.vif1.fifo_room();
        h.dmac.vif1_room = room.unwrap_or(u32::MAX);
        h.dmac.vif1_blocked = room == Some(0) || room.is_some() && h.dmac.vif1_hold;
        h.dmac.end_tick(100);
        h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    }
    assert_eq!(h.dmac.ch[super::dmac::VIF1].chcr & 0x100, 0, "ended while the VIF waits");
}

/// Persona 3 FES's title: MSKPATH3 0 then FLUSHA, then the draws that use the textures
/// PATH3 was unmasked to send. The VIF must wait at FLUSHA until the GIF channel is done.
#[test]
fn flusha_waits_for_path3() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    // no GIF transfer: FLUSHA goes straight through
    h.vif_feed(true, &[0x1300_0000, 0x0700_0001]);
    assert_eq!(h.vif1.mark, 1);
    // a masked GIF transfer waiting
    h.vif_feed(true, &[0x0600_8000]);
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_A010, 0x1000, !0);
    h.ee_io_write(0x1000_A020, 1, !0);
    h.ee_io_write(0x1000_A000, 0x100, !0);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert!(h.dmac.gif_out.is_empty(), "masked");
    // unmask, FLUSHA, MARK: the MARK waits for PATH3 (first at the unmask itself)
    h.vif_feed(true, &[0x0600_0000, 0x1300_0000, 0x0700_1234]);
    assert_eq!(h.vif1.mark, 1);
    assert!(h.vif1.p3_packet_wait || h.vif1.flusha_wait);
    h.vif1_flusha_check();
    assert_eq!(h.vif1.mark, 1, "the GIF hasn't run yet");
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(h.dmac.gif_out.len(), 1);
    h.vif1_flusha_check();
    assert_eq!(h.vif1.mark, 0x1234);
    // MSKPATH3 1 before FLUSHA: a masked PATH3 doesn't hold FLUSHA up
    h.ee_io_write(0x1000_A020, 1, !0);
    h.ee_io_write(0x1000_A000, 0x100, !0);
    h.vif_feed(true, &[0x0600_8000, 0x1300_0000, 0x0700_0042]);
    assert_eq!(h.vif1.mark, 0x42);
}

/// Persona 3 FES streams textures: PATH3 holds one upload packet per texture, and the VIF
/// unmasks it (MSKPATH3 0, then 1 again) before each draw. Each unmask lets exactly one GS
/// packet through before the VIF goes on.
#[test]
fn each_path3_unmask_lets_one_packet_through() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    // two image packets of 2 quadwords each at 0x1000: tag (NLOOP 2, EOP, IMAGE), data x2
    let tag = 2u128 | 1 << 15 | 2u128 << 58;
    for (k, q) in [tag, 0xA1, 0xA2, tag, 0xB1, 0xB2].iter().enumerate() {
        h.ram[0x1000 + 16 * k..0x1010 + 16 * k].copy_from_slice(&q.to_le_bytes());
    }
    h.vif_feed(true, &[0x0600_8000]);
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_A010, 0x1000, !0);
    h.ee_io_write(0x1000_A020, 6, !0);
    h.ee_io_write(0x1000_A000, 0x100, !0);
    h.vif_feed(true, &[0x0600_0000, 0x0600_8000, 0x0700_0001, 0x0600_0000, 0x0600_8000, 0x0700_0002]);
    assert!(h.vif1.p3_packet_wait);
    assert_eq!(h.vif1.mark, 0);
    let mut step = |h: &mut Hw| {
        h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
        let q = std::mem::take(&mut h.dmac.gif_out);
        h.vif1_flusha_check();
        q
    };
    assert_eq!(step(&mut h), [tag, 0xA1, 0xA2], "the first packet only");
    assert_eq!(h.vif1.mark, 1);
    assert_eq!(step(&mut h), [tag, 0xB1, 0xB2]);
    assert_eq!(h.vif1.mark, 2);
    assert_eq!(h.dmac.ch[super::dmac::GIF].chcr & 0x100, 0, "the channel finished");
}

/// Bully: MSKPATH3 0, ~96 NOPs, MSKPATH3 1, FLUSHA before each object's draws; PATH3
/// sends one texture per unmask. The tick's later SIF0-only pass must not move the GIF
/// channel on before the VIF has masked PATH3 again (it used to send every texture at once).
#[test]
fn the_late_sif0_pass_leaves_path3_alone() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    let tag = 2u128 | 1 << 15 | 2u128 << 58;
    for (k, q) in [tag, 0xA1, 0xA2, tag, 0xB1, 0xB2].iter().enumerate() {
        h.ram[0x1000 + 16 * k..0x1010 + 16 * k].copy_from_slice(&q.to_le_bytes());
    }
    h.vif_feed(true, &[0x0600_8000]);
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_A010, 0x1000, !0);
    h.ee_io_write(0x1000_A020, 6, !0);
    h.ee_io_write(0x1000_A000, 0x100, !0);
    let mut words = vec![0x0600_0000];
    words.extend([0u32; 96]);
    words.extend([0x0600_8000, 0x1300_0000, 0x0700_0001]);
    h.vif_feed(true, &words);
    assert!(h.vif1.p3_packet_wait);
    // the tick: DMA, then (SIF0 running) the late pass, then the next tick's DMA
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    h.dmac.ch[dmac::SIF0].chcr |= 0x100;
    h.dmac.step_sif0(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(std::mem::take(&mut h.dmac.gif_out), [tag, 0xA1, 0xA2], "one texture");
    h.vif1_flusha_check();
    assert_eq!(h.vif1.mark, 1);
    assert!(h.vif1.mskpath3);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert!(h.dmac.gif_out.is_empty(), "masked again: the second texture waits");
}

/// Gran Turismo 3's VIF1 interrupt handler reads VIF1_CODE for flags in the NUM field of
/// the VIFcode with the I bit (it counts them against GIF tag interrupts to pace PATH3)
#[test]
fn vif1_code_shows_the_interrupting_vifcode() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.vif_feed(true, &[0x8002_0000, 0x0700_0001]);   // NOP with I bit, NUM 2; then MARK
    assert_eq!(h.ee_io_read(0x1000_3C00) >> 11 & 1, 1, "VIF1_STAT INT");
    assert_eq!(h.ee_io_read(0x1000_3C80), 0x8002_0000);
    assert_eq!(h.vif1.mark, 0, "stalled before the MARK");
    h.ee_io_write(0x1000_3C10, 8, !0);
    assert_eq!(h.vif1.mark, 1);
    assert_eq!(h.ee_io_read(0x1000_3C80), 0x0700_0001);
}

/// A blocked VIF still takes what fits in its 16-qw FIFO, and the channel can end with its
/// last data there (Spy Hunter's chains end while VIF1 sits at an I-bit stall)
#[test]
fn vif1_dma_fills_the_fifo_of_a_stalled_vif() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    // NOP with the I bit (stalls), then 7 qw of NOPs: 8 qw in all, END tag
    let tag = 8u128 | 7 << 28;
    h.ram[0x2000..0x2010].copy_from_slice(&tag.to_le_bytes());
    h.ram[0x2010..0x2014].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_9030, 0x2000, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x105, !0);
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    let w = std::mem::take(&mut h.dmac.vif1_out);
    h.vif_feed(true, &w);
    assert!(h.vif1.fifo_room().is_some(), "stalled at the I bit");
    let room = h.vif1.fifo_room().unwrap();
    assert!(room > 0 && room <= 16, "room {room}");
    assert_eq!(h.dmac.ch[super::dmac::VIF1].qwc, 0, "all 8 qw fit");
    // a 20-qw transfer into the stalled VIF: only the FIFO's room moves
    let tag = 20u128 | 7 << 28;
    h.ram[0x3000..0x3010].copy_from_slice(&tag.to_le_bytes());
    h.dmac.ch[super::dmac::VIF1].chcr = 0;
    h.ee_io_write(0x1000_9030, 0x3000, !0);
    h.ee_io_write(0x1000_9000, 0x105, !0);
    h.dmac.vif1_room = room;
    h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
    assert_eq!(h.dmac.vif1_out.len() as u32, 4 * room);
    assert_eq!(h.dmac.ch[super::dmac::VIF1].qwc, 20 - room);
}

/// A VIF0 chain doesn't end (D_STAT CIS0) while more than the VIF's 8-qw FIFO waits
/// behind an I-bit stall: Hitman: Blood Money's handler (DMAC 0 + INTC VIF0) marks the chain done only
/// when it finds the VIF not stalled; ending at once made that call come first
#[test]
fn vif0_dma_ends_after_the_vif_takes_its_data() {
    use super::dmac;
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    // CNT 12 qw: NOP with the I bit + 47 NOPs (more than the 8-qw FIFO); then END
    let cnt = 12u128 | 1 << 28;
    h.ram[0x2000..0x2010].copy_from_slice(&cnt.to_le_bytes());
    h.ram[0x2010..0x2014].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    h.ram[0x20D0..0x20E0].copy_from_slice(&(7u128 << 28).to_le_bytes());
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_8030, 0x2000, !0);
    h.ee_io_write(0x1000_8020, 0, !0);
    h.ee_io_write(0x1000_8000, 0x105, !0);
    // one tick's DMA part (as `Ps2System::tick`)
    let tick = |h: &mut Hw, spr: &mut Vec<u8>| {
        let room = h.vif0.fifo_room();
        h.dmac.vif0_room = room.unwrap_or(u32::MAX);
        if room.is_none() { h.dmac.vif0_hold = false; }
        h.dmac.vif0_blocked = room == Some(0) || room.is_some() && h.dmac.vif0_hold;
        h.dmac.end_tick(100);
        h.dmac.step(&mut h.ram, spr, &mut h.sif);
        let w = std::mem::take(&mut h.dmac.vif0_out);
        h.vif_feed(false, &w);
    };
    tick(&mut h, &mut spr);
    tick(&mut h, &mut spr);
    assert!(h.vif0.stat() >> 10 & 1 == 1, "VIF0 stalled at the I bit");
    assert_eq!(h.dmac.stat & 1, 0, "no CIS0 while the VIF holds the chain's data");
    assert!(h.dmac.ch[dmac::VIF0].chcr & 0x100 != 0);
    h.ee_io_write(0x1000_3810, 8, !0);   // FBRST STC
    tick(&mut h, &mut spr);
    assert_eq!(h.dmac.stat & 1, 1, "ends once the VIF has taken it");
    assert_eq!(h.dmac.ch[dmac::VIF0].chcr & 0x100, 0);
}

// ---- SPU2

/// A voice playing a looping sample passes IRQA every loop: IRQINFO bit 2 (core 0),
/// IOP interrupt; once until IRQINFO is written; voices keep reading when off
#[test]
fn spu2_voice_reaching_irqa_raises_an_interrupt() {
    use super::spu2::Spu2;
    let mut s = Spu2::default();
    // 4 blocks at 5000h: loop start on the first, end + repeat on the last
    for b in 0..4u32 {
        let flags: u16 = match b { 0 => 4, 3 => 3, _ => 0 };
        s.ram[(0x5000 + 8 * b) as usize] = flags << 8;
    }
    s.write16(0x19C, 0);         // IRQA 05010 (block 2's first word... header of block 2)
    s.write16(0x19E, 0x5010);
    s.write16(0x19A, 0x8040);    // core on, IRQ on
    s.write16(0x1C0, 0);         // voice 0 SSA 05000
    s.write16(0x1C2, 0x5000);
    s.write16(0x004, 0x1000);    // pitch 48 kHz
    s.write16(0x1A0, 1);         // key on
    assert_eq!(s.read16(0x1C8), 0, "NAX hi");
    assert_eq!(s.read16(0x1CA) & !7, 0x5000);
    // block 2 starts after 56 samples
    s.tick(768 * 50);
    assert!(!s.irq);
    s.tick(768 * 10);
    assert!(s.irq);
    assert_eq!(s.read16(0x7C2), 4);
    s.irq = false;
    // a whole loop later: no new interrupt until IRQINFO is cleared
    s.tick(768 * 112);
    assert!(!s.irq);
    s.write16(0x7C2, 0);
    s.tick(768 * 112);
    assert!(s.irq);
    // the end flag set ENDX bit 0
    assert_eq!(s.read16(0x340) & 1, 1);
    // key off: the voice still reads memory, so IRQA still fires
    s.irq = false;
    s.write16(0x7C2, 0);
    s.write16(0x1A4, 1);
    s.tick(768 * 112 * 8);
    assert!(s.irq);
}

/// SPU2 DMA (IOP channel 4) writes sound RAM at TSA; a write across IRQA interrupts;
/// the data port 1AC writes too
#[test]
fn spu2_dma_writes_sound_ram_at_tsa() {
    let mut d = super::iop_dma::IopDma::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut sif = super::hw::Sif::default();
    let mut sio2 = super::sio2::Sio2::default();
    let mut spu2 = super::spu2::Spu2::default();
    for i in 0..64u32 { ram[0x1000 + 2 * i as usize..][..2].copy_from_slice(&(i as u16 + 0x100).to_le_bytes()); }
    spu2.write16(0x1A8, 0);
    spu2.write16(0x1AA, 0x3000);        // TSA 03000
    spu2.write16(0x19E, 0x3020);        // IRQA 03020
    spu2.write16(0x19A, 0x8040);
    d.write(0x1F80_10F0, 0x0008_0000, u32::MAX);    // DPCR: channel 4 on
    d.write(0x1F80_1578, 1, u32::MAX);
    d.write(0x1F80_10C0, 0x1000, u32::MAX);         // MADR
    d.write(0x1F80_10C4, 0x0002_0010, u32::MAX);    // 2 blocks of 16 words
    d.write(0x1F80_10C8, 0x0100_0201, u32::MAX);    // from RAM, start
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(spu2.ram[0x3000], 0x100);
    // 32 words: the channel ends after 64 halfwords' time, and not again
    assert_eq!(d.ch[4].chcr >> 24 & 1, 1);
    d.step(&mut ram, &mut sif, &mut sio2, &mut spu2);
    assert_eq!(spu2.read16(0x1AA), 0x3040, "sent once");
    d.tick_spu(super::iop_dma::spu_dma_cycles() * 64 - 1);
    assert_eq!(d.ch[4].chcr >> 24 & 1, 1);
    d.tick_spu(1);
    assert_eq!(d.ch[4].chcr >> 24 & 1, 0);
    assert_eq!(spu2.ram[0x303F], 0x13F);
    assert!(spu2.irq);
    assert_eq!(spu2.read16(0x1AA), 0x3040);
    spu2.write16(0x1AC, 0xBEEF);
    assert_eq!(spu2.ram[0x3040], 0xBEEF);
}

/// SPR interleave (CHCR MOD 2, D_SQWC): TQWC quadwords, then SQWC skipped on the memory
/// side; MGS2 lays its movie's 16x16 macroblocks out as lines this way
#[test]
fn spr_interleave_skips_in_memory() {
    use super::dmac::Dmac;
    let mut d = Dmac::default();
    let mut ram = vec![0u8; 0x20_0000];
    let mut spr = vec![0u8; 0x4000];
    let mut sif = super::hw::Sif::default();
    let w = |d: &mut Dmac, a: u32, v: u32| d.write(a & 0xFFFF, v, u32::MAX);
    for i in 0..8u32 { spr[16 * i as usize..][..4].copy_from_slice(&(i + 1).to_le_bytes()); }
    w(&mut d, 0x1000_E000, 1);
    w(&mut d, 0x1000_E030, 2 << 16 | 6);                 // TQWC 2, SQWC 6
    w(&mut d, 0x1000_D010, 0x1000);
    w(&mut d, 0x1000_D080, 0);
    w(&mut d, 0x1000_D020, 8);
    w(&mut d, 0x1000_D000, 0x108);
    d.step(&mut ram, &mut spr, &mut sif);
    let at = |q: usize| u32::from_le_bytes(ram[0x1000 + 16 * q..][..4].try_into().unwrap());
    assert_eq!([at(0), at(1), at(8), at(9), at(16), at(17), at(24), at(25)], [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(at(2), 0);
    // and back: SPR_TO gathers the same quadwords
    spr.fill(0);
    w(&mut d, 0x1000_D410, 0x1000);
    w(&mut d, 0x1000_D480, 0x100);
    w(&mut d, 0x1000_D420, 8);
    w(&mut d, 0x1000_D400, 0x109);
    d.step(&mut ram, &mut spr, &mut sif);
    let s = |q: usize| u32::from_le_bytes(spr[0x100 + 16 * q..][..4].try_into().unwrap());
    assert_eq!((0..8).map(s).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5, 6, 7, 8]);
}

/// XGKICK runs alongside the program: a store right after the kick, to the end of the
/// packet, still goes out (God of War writes each batch's last vertex that way)
#[test]
fn xgkick_sees_stores_made_just_after_it() {
    use super::vu::Vu;
    let mut vu = Vu::new(true);
    let mut code = vec![0u8; 0x4000];
    let mut data = vec![0u8; 0x4000];
    // GIFtag at qw 0: NLOOP 2, EOP, PACKED, 1 reg (A+D)
    let tag: u128 = 2 | 1 << 15 | 1u128 << 60 | 0xEu128 << 64;
    data[..16].copy_from_slice(&tag.to_le_bytes());
    let put = |code: &mut Vec<u8>, i: usize, lo: u32, hi: u32| {
        code[i * 8..i * 8 + 4].copy_from_slice(&lo.to_le_bytes());
        code[i * 8 + 4..i * 8 + 8].copy_from_slice(&hi.to_le_bytes());
    };
    let nop_hi = 0x2FF; // NOP upper
    // XGKICK vi0 (packet at 0); then SQ.xyzw vf1, 2(vi0) (the packet's last quadword)
    put(&mut code, 0, 0x8000_06FC, nop_hi);
    put(&mut code, 1, 0x03E0_0802, nop_hi);
    put(&mut code, 2, 0x8000_033C, nop_hi | 1 << 30);   // E bit
    put(&mut code, 3, 0x8000_033C, nop_hi);
    vu.vf[1] = [0x11, 0x22, 0x33, 0x44];
    let mut out = Vec::new();
    vu.start(0);
    vu.run(&code, &mut data, &mut out);
    assert_eq!(out.len(), 3);
    assert_eq!(out[2], 0x11 | 0x22 << 32 | 0x33u128 << 64 | 0x44u128 << 96);
}

/// V2 unpacks write x y x y; V3 unpacks take w from the next element
#[test]
fn unpack_v2_and_v3_fill_the_rest_like_hardware() {
    let mut vif = super::vif::Vif::new(true);
    let mut vu = super::vu::Vu::new(true);
    let mut code = vec![0u8; 0x4000];
    let mut data = vec![0u8; 0x4000];
    let mut gs = Vec::new();
    {
        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
        // STCYCL 1,1; V2-32 ×2 at 0; V3-32 ×2 at 10h; NOP (the last row's W)
        for &w in &[0x0100_0101u32, 0x6402_0000, 1, 2, 3, 4, 0x6802_0010, 5, 6, 7, 8, 9, 10, 0] { vif.word(w, &mut cx); }
    }
    let w = |q: usize, k: usize| u32::from_le_bytes(data[q * 16 + 4 * k..][..4].try_into().unwrap());
    assert_eq!([w(0, 0), w(0, 1), w(0, 2), w(0, 3)], [1, 2, 1, 2]);
    assert_eq!([w(1, 0), w(1, 1), w(1, 2), w(1, 3)], [3, 4, 3, 4]);
    assert_eq!([w(0x10, 0), w(0x10, 1), w(0x10, 2), w(0x10, 3)], [5, 6, 7, 8]);
    assert_eq!([w(0x11, 0), w(0x11, 1), w(0x11, 2), w(0x11, 3)], [8, 9, 10, 0]);
}

/// Debugging: play back a vif1_frame.bin (PS2_VIF_FRAME): VIF1 + VU1 from the frame's
/// start. Reports packets with vertices at the screen's limits (XYZ2 x and y FFFF);
/// VIF_DUMP=n writes VU1 data memory (vif_dump_data.bin) and registers just before
/// program n starts... (programs counted from 1)
#[test]
#[ignore]
fn vif1_frame_replay() {
    use super::hw::VifEvent;
    let path = std::env::var("PS2_VIF_FRAME").expect("PS2_VIF_FRAME");
    let file = std::fs::read(path).unwrap();
    assert_eq!(&file[..4], b"VIF1");
    let n = u64::from_le_bytes(file[4..12].try_into().unwrap()) as usize;
    let cfg = bincode::config::standard().with_fixed_int_encoding();
    // VIF_REPEAT=n: replay n times keeping the VU JIT's translations (steady-state speed)
    let passes: usize = std::env::var("VIF_REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let mut keep = super::vu::JitCell(None);
    for _pass in 0..passes {
        let ((mut vif, mut vu, mut code, mut data), _): ((super::vif::Vif, super::vu::Vu, Vec<u8>, Vec<u8>), usize) =
            bincode::serde::decode_from_slice(&file[12..12 + n], cfg).unwrap();
        let (ev, _): (Vec<VifEvent>, usize) = bincode::serde::decode_from_slice(&file[12 + n..], cfg).unwrap();
        vu.jit = std::mem::take(&mut keep);
        println!("VIF1 at the start: {}", vif.feeding());
        let dump_at: u64 = std::env::var("VIF_DUMP").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let p0 = vu.programs;
        if dump_at > 0 { vu.snap_at = p0 + dump_at; }
        let mut all = 0usize;
        let mut bad = 0;
        let mut gs = Vec::new();
        let t0 = std::time::Instant::now();
        let c0 = vu.total_cycles;
        let h0 = vu.host_ticks;
        let mut out: Vec<u8> = Vec::new();
        let findq0: Option<usize> = std::env::var("VIF_FINDQ").ok().and_then(|v| v.parse().ok());
        let progs = std::env::var_os("VIF_PROGS").is_some();
        let mut scan = |gs: &mut Vec<u128>, vu: &super::vu::Vu, vif: &super::vif::Vif, all: &mut usize, data: &[u8]| {
            for (k, q) in gs.iter().enumerate() {
                let (x, y) = ((*q as u32) & 0xFFFF, ((*q >> 32) as u32) & 0xFFFF);
                let z = (*q >> 64) as u32;
                let findq = findq0;
                if findq == Some(*all + k) { println!("qw {} is from program {} (started at {:X}), TOP {:X}, +{k} in its packet of {}; VIF code {:08X}", *all + k, vu.programs - p0, vu.start_pc, vu.top, gs.len(), vif.code_reg()); }
                if x == 0xFFFF && y == 0xFFFF && (z == 0x8000_0000 || z == 0x7FFF_FFFF) {
                    bad += 1;
                    if bad > 40 { continue; }
                    println!("bad vertex: qw {} of the frame (+{k} in its packet), program {} (started at {:X}), TOP {:X}",
                        *all + k, vu.programs - p0, vu.start_pc, vif.top);
                }
            }
            // VIF_PROGS=1: which program (count, start pc) made each stretch of GS output
            if progs && !gs.is_empty() {
                let w = |q: u32, k: usize| { let a = ((q as usize) * 16 + 4 * k) & (data.len() - 1); u32::from_le_bytes(data[a..a + 4].try_into().unwrap()) };
                let vi12 = vu.vi[12] as u32;
                println!("out {} +{} from program {} (start {:X}, TOP {:X}) vi12 {:X} handler {:X}", *all, gs.len(), vu.programs - p0, vu.start_pc, vu.top, vi12, w(vi12 + 69, 1));
            }
            *all += gs.len();
            out.extend(gs.iter().flat_map(|q| q.to_le_bytes()));
            gs.clear();
        };
        // (the recording has no FBRST writes: an I-bit stall would end the replay;
        // VIF_MII=1 masks I-bit interrupts so it goes on)
        if std::env::var_os("VIF_MII").is_some() { vif.err |= 1; }
        for e in ev {
            match e {
                VifEvent::Feed(words, r, h) => {
                    // (VIF_WORDS=1: a word at a time)
                    if std::env::var_os("VIF_WORDS").is_some() {
                        for w in words {
                            let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: r, gif_held: h, q: None };
                            let pp = cx.vu.programs;
                            // VIF_WATCHW=qw,qw (hex; default Arc's table .w words): changes of those
                            // quadwords after each word, and the VIF code being run
                            let wq: Vec<usize> = std::env::var("VIF_WATCHW").ok().filter(|v| !v.is_empty() && v != "1")
                                .map(|v| v.split(',').filter_map(|x| usize::from_str_radix(x.trim(), 16).ok()).collect())
                                .unwrap_or_else(|| vec![15, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63]);
                            let watch = |d: &[u8]| -> Vec<u128> { wq.iter().map(|&q| u128::from_le_bytes(d[q * 16..q * 16 + 16].try_into().unwrap())).collect() };
                            let before = if std::env::var_os("VIF_WATCHW").is_some() { Some(watch(cx.data)) } else { None };
                            vif.feed(&[w], &mut cx);
                            if let Some(b) = before { let a = watch(cx.data); if a != b { println!("watch after word {w:08X} (VIF code {:08X}, prog {} start {:X} running {}): {:032X?}", vif.code_reg(), cx.vu.programs, cx.vu.start_pc, cx.vu.running, a); } }
                            if std::env::var_os("VIF_PSTART").is_some() && cx.vu.programs != pp { println!("pstart {} {:X} top {:X} gs {}", cx.vu.programs, cx.vu.start_pc, cx.vu.top, cx.gs.len()); }
                            if !gs.is_empty() { scan(&mut gs, &vu, &vif, &mut all, &data); }
                        }
                    } else {
                        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: r, gif_held: h, q: None };
                        vif.feed(&words, &mut cx);
                        if !gs.is_empty() { scan(&mut gs, &vu, &vif, &mut all, &data); }
                    }
                }
                VifEvent::Run(a) => {
                    {
                        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
                        vif.run_later_now(&mut cx);
                    }
                    vu.start(a);
                    vu.run(&code, &mut data, &mut gs);
                    if std::env::var("VIF_CYC").is_ok() { println!("prog {} at {:04X}: total cycles {} gs {}", vu.programs, a, vu.total_cycles, gs.len()); }
                    scan(&mut gs, &vu, &vif, &mut all, &data);
                }
            }
        }
        {
            let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
            vif.run_later_now(&mut cx);
        }
        if !gs.is_empty() { scan(&mut gs, &vu, &vif, &mut all, &data); }
        if let Ok(p) = std::env::var("VIF_OUT") { std::fs::write(p, &out).unwrap(); }
        // VIF_DATA_OUT=file: VU1 data memory at the end
        if let Ok(p) = std::env::var("VIF_DATA_OUT") { std::fs::write(p, &data).unwrap(); }
        // VIF_CODE_OUT=file: VU1 micro memory at the end
        if let Ok(p) = std::env::var("VIF_CODE_OUT") { std::fs::write(p, &code).unwrap(); }
        println!("{} GS quadwords, {} programs, {} bad vertices", all, vu.programs - p0, bad);
        let ns = t0.elapsed().as_nanos() as f64;
        let cns = vu.jit.0.as_ref().map_or(0, |j| j.compile_ns) as f64;
        println!("time {:.1} ms, VU1 {} cycles ({:.2} ns a cycle, VIF included); JIT translating {:.1} ms, without it {:.1} ms",
            ns / 1e6, vu.total_cycles - c0, ns / (vu.total_cycles - c0).max(1) as f64, cns / 1e6, (ns - cns) / 1e6);
        println!("VU host time {:.1} ms (translating included)", (vu.host_ticks - h0) as f64 * super::hclock::ns_per_tick() / 1e6);
        println!("VU cycles translated {} / interpreted {}", vu.jit_cycles, vu.interp_cycles);
    if let Some(j) = vu.jit.0.as_ref() { println!("hot blocks (pc, pairs, runs): {:X?}", j.hot(8)); }
    if let Some(j) = vu.jit.0.as_ref() { println!("JIT: {} translated ({} stale), {} runs, status flag unread: {}", j.translated, j.stale, j.runs, j.status_skipped()); }
        if _pass + 1 < passes {
            keep = std::mem::take(&mut vu.jit);
            if std::env::var("VIF_WAIT").is_ok() { if let Some(j) = keep.0.as_mut() { j.wait_idle(); } }
            continue;
        }
    // VIF_DUMP=n: program n again, step by step (pc, vi registers, stores' targets)
    if let (Some((v0, d0, code)), true) = (vu.snap.as_ref(), std::env::var("VIF_JITCMP").is_ok()) {
        // the interpreter step by step, then the JIT block by block: the first JIT block
        // boundary whose state the interpreter never had
        let (mut vi, mut di, mut oi) = ((**v0).clone(), d0.clone(), Vec::new());
        let mut ti = Vec::new();
        while vi.running && ti.len() < 200_000 { ti.push((vi.pc, vi.cycle, vi.vi)); vi.step(code, &mut di, &mut oi); }
        let (mut vj, mut dj, mut oj) = ((**v0).clone(), d0.clone(), Vec::new());
        let mut jit = super::vu_jit::VuJit::new();
        let mut k = 0;
        let mut n = 0;
        vj.jit_prepare();
        while vj.running && n < 200_000 {
            let st = (vj.pc, vj.cycle, vj.vi);
            while k < ti.len() && ti[k] != st { k += 1; }
            if k == ti.len() { println!("JIT state never seen by the interpreter: pc {:04X} cycle {} vi {:X?} (after {n} JIT steps)", st.0, st.1, st.2); break; }
            match jit.get(code, vj.pc, true, vj.code_gen) {
                Some(f) => {
                    let mut ctx = super::vu_jit::Ctx::new(&mut vj, &mut dj, &mut oj);
                    unsafe { super::vu_jit::call_block(f, &mut ctx) };
                    println!("block from {:04X} (interp step {k})", st.0);
                }
                None => { vj.step(code, &mut dj, &mut oj); vj.jit_prepare(); }
            }
            n += 1;
        }
        println!("interp {} steps end pc {:04X} cycle {} | jit end pc {:04X} cycle {}", ti.len(), vi.pc, vi.cycle, vj.pc, vj.cycle);
    }
    if let Some((mut v, mut d, code)) = vu.snap.take() {
        std::fs::write("vif_dump_data.bin", &d).unwrap();
        std::fs::write("vif_dump_code.bin", &code).unwrap();
        let mut out = Vec::new();
        let mut steps = 0;
        while v.running && steps < 200_000 {
            let pc = v.pc;
            let before = out.len();
            if let Ok(pcs) = std::env::var("VIF_VF") {
                if pcs.split(',').any(|p| u32::from_str_radix(p, 16).ok() == Some(pc)) {
                    let f = |r: usize| v.vf[r].map(f32::from_bits);
                    println!("@{pc:04X} step {steps} vi {:X?}", &v.vi[..16]);
                    for r in 1..32 { println!("   vf{r:02} {:?}", f(r)); }
                }
            }
            let old = if std::env::var("VIF_STORES").is_ok() { Some(d.clone()) } else { None };
            v.step(&code, &mut d, &mut out);
            if let Some(old) = old {
                for q in 0..d.len() / 16 {
                    if old[q * 16..q * 16 + 16] != d[q * 16..q * 16 + 16] {
                        let w: Vec<String> = (0..4).map(|k| format!("{:08X}", u32::from_le_bytes(d[q * 16 + 4 * k..][..4].try_into().unwrap()))).collect();
                        println!("store {pc:04X} step {steps} -> qw {q:03X} = {}", w.join(" "));
                    }
                }
            }
            if std::env::var("VIF_TRACE").is_ok() {
                println!("{pc:04X} vi {:X?} cyc {} q {:08X}", &v.vi[..16], v.cycle, v.q);
            }
            if out.len() > before { println!("kick output +{} qw at step {steps} (pc {pc:04X})", out.len() - before); }
            steps += 1;
        }
        v.running = false;
        println!("program {dump_at}: {steps} steps, {} qw out", out.len());
        let mut f = Vec::new();
        for q in &out { f.extend_from_slice(&q.to_le_bytes()); }
        std::fs::write("vif_dump_out.bin", f).unwrap();
    }
    }
}

/// V3 UNPACKs run as V4: each row's W is the next word in the stream, the last row's the
/// word after the UNPACK (Driver 3's light matrix rows: a stale W made the player's
/// vertex alpha junk, the chair behind showed through his shirt)
#[test]
fn vif_v3_unpack_w_is_the_next_word() {
    let mut vif = super::vif::Vif::new(true);
    let mut vu = super::vu::Vu::new(true);
    let mut code = vec![0u8; 0x4000];
    let mut data = vec![0u8; 0x4000];
    data[28..32].copy_from_slice(&0xDEADu32.to_le_bytes());
    let mut gs = Vec::new();
    let w = |d: &[u8], q: usize, k: usize| u32::from_le_bytes(d[q * 16 + 4 * k..][..4].try_into().unwrap());
    {
        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
        // STCYCL CL 1 WL 1; UNPACK V3-32 x2 at 0; then STCYCL CL 4 WL 4
        for &x in &[0x0100_0101u32, 0x6802_0000, 1, 2, 3, 4, 5, 6, 0x0100_0404] { vif.word(x, &mut cx); }
    }
    assert_eq!((0..4).map(|k| w(&data, 0, k)).collect::<Vec<_>>(), [1, 2, 3, 4], "row 0: W is row 1's X");
    assert_eq!((0..4).map(|k| w(&data, 1, k)).collect::<Vec<_>>(), [4, 5, 6, 0x0100_0404], "row 1: W is the next word");
    assert_eq!((vif.cl, vif.wl), (4, 4), "and that word still runs");
}

/// STCYCL WL 0 means 256: UNPACK S-8 with CL 1 / WL 0 reads one element and fills the rest
/// (KH2 waited forever for VPS to drop after starting a game)
#[test]
fn unpack_wl_0_means_256() {
    let mut vif = super::vif::Vif::new(true);
    let mut vu = super::vu::Vu::new(true);
    let mut code = vec![0u8; 0x4000];
    let mut data = vec![0u8; 0x4000];
    let mut gs = Vec::new();
    {
        let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
        // STCYCL CL 1 WL 0; UNPACK S-32 x4 at 0: one word of data
        for &w in &[0x0100_0001u32, 0x6004_0000, 7] { vif.word(w, &mut cx); }
    }
    assert_eq!(vif.stat() & 3, 0, "UNPACK done");
    assert_eq!(u32::from_le_bytes(data[0..4].try_into().unwrap()), 7);
}

/// SPR_TO in chain mode with TTE: each tag quadword lands in the scratchpad before its data
#[test]
fn spr_to_tte_writes_tags_into_the_scratchpad() {
    let mut ram = vec![0u8; 0x10000];
    let mut spr = vec![0u8; 0x4000];
    put(&mut ram, 0x1000, qw([0x3000_0001, 0x2000, 0xAAAA, 0xBBBB]));   // ref, 1 qw at 0x2000
    put(&mut ram, 0x1010, qw([0x7000_0000, 0, 0xCCCC, 0xDDDD]));        // end
    put(&mut ram, 0x2000, qw([1, 2, 3, 4]));
    let mut d = Dmac::default();
    let mut sif = Sif::default();
    d.write(0xE000, 1, u32::MAX);
    d.write(0xD480, 0x100, u32::MAX);            // SADR
    d.write(0xD430, 0x1000, u32::MAX);           // TADR
    d.write(0xD400, 0x144, u32::MAX);            // chain, TTE, STR
    d.step(&mut ram, &mut spr, &mut sif);
    let rd = |a: usize| u128::from_le_bytes(spr[a..a + 16].try_into().unwrap());
    assert_eq!(rd(0x100), qw([0x3000_0001, 0x2000, 0xAAAA, 0xBBBB]));
    assert_eq!(rd(0x110), qw([1, 2, 3, 4]));
    assert_eq!(rd(0x120), qw([0x7000_0000, 0, 0xCCCC, 0xDDDD]));
    assert_eq!(d.ch[dmac::SPR_TO].chcr & 0x100, 0);
}

/// PS2_VU1_SRC: an UNPACK writing the watched VU1 quadword names its EE source address and
/// that address's last writer (run alone: the setting is read once per process)
#[test]
#[ignore]
fn vu1_src_names_the_source_address() {
    unsafe { std::env::set_var("PS2_VU1_SRC", "10D,8"); }
    let mut vif = super::vif::Vif::new(true);
    let mut vu = super::vu::Vu::new(true);
    let mut code = vec![0u8; 0x4000];
    let mut data = vec![0u8; 0x4000];
    let mut gs = Vec::new();
    crate::common::cpu::r5900::wr_note(0x44B7D0, 0x0012_3450, 0x0012_0008, crate::common::cpu::r5900::WR_EE);
    // STCYCL 1,1; UNPACK V4-32, 2 rows to 10C, data read from EE 0044B7C0 (twice: w 4, then 8)
    let words = [0x0100_0101u32, 0x6C02_010C, 1, 2, 3, 4, 5, 6, 7, 8];
    vif.dbg_srcq.extend([u32::MAX, u32::MAX, 0x44B7C0, 0x44B7C4, 0x44B7C8, 0x44B7CC, 0x44B7D0, 0x44B7D4, 0x44B7D8, 0x44B7DC]);
    let mut cx = super::vif::VifCtx { code: &mut code, data: &mut data, vu: &mut vu, gs: &mut gs, gif_running: false, gif_held: false, q: None };
    vif.feed(&words, &mut cx);
    let log = crate::common::cpu::r5900::src_take();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].starts_with("00000005 00000006 00000007 00000008 from EE 0044B7D0"), "{}", log[0]);
    assert!(log[0].ends_with("last EE store pc 00123450 ra 00120008"), "{}", log[0]);
}

/// Debugging: play back a vif1_frame.bin (PS2_VIF_FRAME) with VU1 on its own thread
/// (mtvu.rs), as the emulator feeds it. VIF_OUT / VIF_DATA_OUT as `vif1_frame_replay`:
/// the two must match byte for byte
#[test]
#[ignore]
fn vif1_frame_replay_mtvu() {
    use super::hw::VifEvent;
    use super::mtvu::{Cmd, Mtvu, Ptrs};
    let path = std::env::var("PS2_VIF_FRAME").expect("PS2_VIF_FRAME");
    let file = std::fs::read(path).unwrap();
    assert_eq!(&file[..4], b"VIF1");
    let n = u64::from_le_bytes(file[4..12].try_into().unwrap()) as usize;
    let cfg = bincode::config::standard().with_fixed_int_encoding();
    let passes: usize = std::env::var("VIF_REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    let mut keep = super::vu::JitCell(None);
    let mut mt = Mtvu::new();
    assert!(mt.ok());
    for _pass in 0..passes {
        let ((mut vif, mut vu, mut code, mut data), _): ((super::vif::Vif, super::vu::Vu, Vec<u8>, Vec<u8>), usize) =
            bincode::serde::decode_from_slice(&file[12..12 + n], cfg).unwrap();
        let (ev, _): (Vec<VifEvent>, usize) = bincode::serde::decode_from_slice(&file[12 + n..], cfg).unwrap();
        vu.jit = std::mem::take(&mut keep);
        let p0 = vu.programs;
        let c0 = vu.total_cycles;
        let mut out: Vec<u8> = Vec::new();
        let mut paths = [0usize; 5];
        let t0 = std::time::Instant::now();
        let p = Ptrs { vu: &mut vu, code: code.as_mut_ptr(), code_len: code.len(), data: data.as_mut_ptr(), data_len: data.len() };
        mt.vif.row = vif.row;
        let mut take = |mt: &mut Mtvu, out: &mut Vec<u8>| mt.take(|path, q| {
            paths[path as usize] += q.len();
            out.extend(q.iter().flat_map(|v| v.to_le_bytes()));
        });
        for e in ev {
            match e {
                VifEvent::Feed(words, r, h) => {
                    let Mtvu { batch, dummy_code, dummy_data, dummy_vu, .. } = &mut mt;
                    let mut gs = Vec::new();
                    let mut cx = super::vif::VifCtx { code: dummy_code, data: dummy_data, vu: dummy_vu, gs: &mut gs, gif_running: r, gif_held: h, q: Some(batch) };
                    vif.feed(&words, &mut cx);
                    assert!(gs.is_empty());
                }
                VifEvent::Run(a) => {
                    let Mtvu { batch, dummy_code, dummy_data, dummy_vu, .. } = &mut mt;
                    let mut gs = Vec::new();
                    let mut cx = super::vif::VifCtx { code: dummy_code, data: dummy_data, vu: dummy_vu, gs: &mut gs, gif_running: false, gif_held: false, q: Some(batch) };
                    vif.run_later_now(&mut cx);
                    mt.batch.push(Cmd::Call { pc: Some(a), top: None, itop: None });
                }
            }
            mt.send(p);
            take(&mut mt, &mut out);
        }
        {
            let Mtvu { batch, dummy_code, dummy_data, dummy_vu, .. } = &mut mt;
            let mut gs = Vec::new();
            let mut cx = super::vif::VifCtx { code: dummy_code, data: dummy_data, vu: dummy_vu, gs: &mut gs, gif_running: false, gif_held: false, q: Some(batch) };
            vif.run_later_now(&mut cx);
            mt.send(p);
        }
        let t1 = t0.elapsed();
        mt.wait();
        take(&mut mt, &mut out);
        let t2 = t0.elapsed();
        mt.idle = true;
        vif.row = mt.vif.row;
        if let Ok(p) = std::env::var("VIF_OUT") { std::fs::write(p, &out).unwrap(); }
        if let Ok(p) = std::env::var("VIF_DATA_OUT") { std::fs::write(p, &data).unwrap(); }
        println!("{} GS quadwords (PATH1/2 {}), {} programs, VU1 {} cycles", out.len() / 16, paths[2], vu.programs - p0, vu.total_cycles - c0);
        println!("time: feeding {:.1} ms, all done {:.1} ms (VU1 thread {:.1} ms)", t1.as_secs_f64() * 1e3, t2.as_secs_f64() * 1e3, 0.0);
        keep = std::mem::take(&mut vu.jit);
    }
}

/// VU1 thread: PATH3 data deferred while VU1 has work reaches the GS after the GS data of
/// the batches sent before it, and before the ones sent after
#[test]
fn mtvu_deferred_path3_keeps_order() {
    use super::mtvu::{Cmd, Mtvu, Ptrs};
    let mut mt = Mtvu::new();
    assert!(mt.ok());
    let mut vu = super::vu::Vu::new(true);
    let (mut code, mut data) = (vec![0u8; 0x4000], vec![0u8; 0x4000]);
    let p = Ptrs { vu: &mut vu, code: code.as_mut_ptr(), code_len: code.len(), data: data.as_mut_ptr(), data_len: data.len() };
    let mut got = Vec::new();
    for k in 0..50u128 {
        mt.batch.push(Cmd::Gs(2, vec![2 * k]));
        mt.send(p);
        mt.defer(3, vec![2 * k + 1]);
        if k % 7 == 0 { mt.take(|_, q| got.extend(q)); }
    }
    mt.wait();
    mt.take(|_, q| got.extend(q));
    assert_eq!(got, (0..100).collect::<Vec<u128>>());
}

/// A running channel's CHCR only takes STR = 0: mode, direction and tag stay (libmpeg's
/// StopDMA / RestartDMA on IPU_TO read the chain mode back); writes keeping STR set are
/// ignored. A stopped channel takes the whole value.
#[test]
fn running_chcr_write_only_stops() {
    let mut d = Dmac::default();
    let to = 0xB000 + 0x400;    // IPU_TO, offsets from 1000_8000
    d.write(to + 0x20, 0x564, !0);
    d.write(to, 0x0000_0105, !0);   // chain, from memory, start
    assert_eq!(d.read(to) & 0x10D, 0x105);
    d.write(to, 0x0000_0181, !0);   // running: ignored
    assert_eq!(d.read(to) & 0x1FD, 0x105);
    d.write(to, 0x0000_0001, !0);   // StopDMA: only STR clears
    assert_eq!(d.read(to) & 0x10D, 0x005);
    d.write(to, 0x0000_0001, !0);   // stopped: the whole value
    assert_eq!(d.read(to) & 0x10D, 0x001);
}

/// VU1 thread: GS data from two display lists with a FINISH each comes one FINISH at a
/// time: the second waits until the EE clears the first (else they merge into one
/// interrupt; Baldur's Gate: Dark Alliance counts them)
#[test]
fn mtvu_finish_waits_for_the_ee() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.gs.imr = 0;   // FINISH interrupts the EE
    // VIF1 DIRECT 2: GIFtag (NLOOP 1, EOP, PACKED, A+D), FINISH = 0
    let pkt = [0x5000_0002, 0x0000_8001, 0x1000_0000, 0xE, 0, 0, 0, 0x61, 0];
    h.vif_feed(true, &pkt);
    h.vif_feed(true, &pkt);
    h.vu1_sync();
    // (FINISH shows a little later: once the GS would be done drawing)
    assert_eq!(h.gs.csr & 2, 0);
    assert_ne!(h.gs.events() & 2, 0, "the first FINISH on its way");
    assert!(!h.mt.as_ref().unwrap().ready.is_empty(), "the second list waits");
    assert!(h.gs.finish_tick(super::gs::FINISH_DELAY));
    h.update_gs_irq();
    assert_ne!(h.gs.csr & 2, 0, "the first FINISH");
    assert_ne!(h.intc_stat & hw::INT_GS, 0);
    h.vu1_drain();
    assert!(!h.mt.as_ref().unwrap().ready.is_empty(), "still, until the EE clears FINISH");
    // the EE's handler: acknowledge, clear FINISH
    h.intc_stat = 0;
    h.gs.csr_write(2);
    assert_eq!(h.gs.csr & 2, 0);
    h.vu1_drain();
    assert_ne!(h.gs.events() & 2, 0, "the second FINISH on its way");
    assert!(h.gs.finish_tick(super::gs::FINISH_DELAY));
    h.update_gs_irq();
    assert_ne!(h.gs.csr & 2, 0, "the second FINISH");
    assert_ne!(h.intc_stat & hw::INT_GS, 0);
    assert!(h.mt.as_ref().unwrap().ready.is_empty());
    assert!(h.mt.as_ref().unwrap().idle);
}

/// Bench (callgrind): an EE loop of VU0 macro ops (QMTC2, VMUL, VMADDx, VADD, QMFC2) as
/// translated blocks run them. `MACRO_N` rounds (default 100 000)
#[test]
#[ignore]
fn vu0_macro_bench() {
    use crate::common::cpu::r5900::jit::Jit;
    let n: u32 = std::env::var("MACRO_N").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let co = |dest: u32, ft: u32, fs: u32, fd: u32, f: u32| 0x4A00_0000 | dest << 21 | ft << 16 | fs << 11 | fd << 6 | f;
    let code = [
        0x48A0_0000 | 4 << 16 | 1 << 11,   // QMTC2 r4, vf1
        co(15, 2, 1, 3, 0x2A),             // VMUL vf3, vf1, vf2
        co(15, 2, 3, 4, 0x08),             // VMADDx vf4, vf3, vf2x
        co(15, 1, 4, 5, 0x28),             // VADD vf5, vf4, vf1
        0x4820_0000 | 5 << 16 | 5 << 11,   // QMFC2 r5, vf5
        0x2442_FFFF,                       // ADDIU r2, r2, -1
        0x1440_FFF9,                       // BNE r2, r0, -7
        0,
        0x0804_0008,                       // J 0x100020
        0,
    ];
    for (k, w) in code.iter().enumerate() { h.ram[0x10_0000 + 4 * k..0x10_0004 + 4 * k].copy_from_slice(&w.to_le_bytes()); }
    for f in 0..4 { h.vu0.vf[2][f] = 0x3F80_0000; }
    let mut c = R5900::new();
    c.cop0[12] |= 1 << 30 | 1 << 29;
    c.jump(0x8010_0000);
    c.gpr[2] = n as u128;
    c.gpr[4] = 0x3F80_0000_3F80_0000_3F80_0000_3F80_0000;
    let mut jit = Jit::new();
    let t = std::time::Instant::now();
    while c.pc != 0x8010_0020 { c.run_jit(&mut hw::EeView(&mut h), &mut jit, 256); }
    println!("{n} rounds in {:?}; vf5.x {:08X}", t.elapsed(), h.vu0.vf[5][0]);
}

/// VU0 macro ops: the settled short path (`Vu::macro_op_with` fast) ends as the full one,
/// over random upper / lower ops and float classes
#[test]
fn vu0_macro_short_path_matches() {
    use super::vu::Vu;
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u32 };
    let mut fl = |r: &mut dyn FnMut() -> u32| -> u32 {
        let v = r();
        match v % 8 {
            0 => 0, 1 => v & 0x8000_0000, 2 => v | 0x7F80_0000, 3 => v & 0x807F_FFFF,
            _ => (v & 0x807F_FFFF) | (100 + v % 56) << 23,
        }
    };
    for round in 0..20_000 {
        let mut a = Vu::new(false);
        for r in 1..32 { for f in 0..4 { a.vf[r][f] = fl(&mut rnd); } }
        for f in 0..4 { a.acc[f] = fl(&mut rnd); }
        a.i = fl(&mut rnd);
        let mut b = a.clone();
        let (mut da, mut db) = (vec![0u8; 0x1000], vec![0u8; 0x1000]);
        for _ in 0..6 {
            let (dest, ft, fs, fd) = (rnd() % 16, rnd() % 32, rnd() % 32, rnd() % 32);
            let f = match rnd() % 4 { 0 => 0x3C | rnd() % 4 | (rnd() % 0x10) << 6, _ => rnd() % 0x30 };
            let op = 0x4A00_0000 | dest << 21 | ft << 16 | fs << 11 | fd << 6 | f;
            // (the direct FMAC path where it applies, 0467)
            if !a.macro_fmac(op) { a.macro_op_with(op, &mut da, true); }
            b.macro_op_with(op, &mut db, false);
        }
        assert!(a.vf == b.vf && a.acc == b.acc && a.mac == b.mac && a.status == b.status && a.clip == b.clip && a.q == b.q,
            "round {round}");
    }
}

/// VIF1_STAT.MRK is set by a MARK code and cleared by writing VIF1_MARK (Phantasy Star
/// Universe's VIF1 interrupt handler ends the stall only when it sees MRK)
#[test]
fn mark_sets_vif1_stat_mrk() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    assert_eq!(h.ee_io_read(0x1000_3C00) >> 6 & 1, 0);
    h.vif_feed(true, &[0x0700_0005, 0x9000_0000]);   // MARK 5, FLUSHE with I bit
    let st = h.ee_io_read(0x1000_3C00);
    assert_eq!((st >> 6 & 1, st >> 11 & 1), (1, 1), "MRK and INT");
    assert_eq!(h.ee_io_read(0x1000_3C30), 5);
    h.ee_io_write(0x1000_3C30, 0, !0);
    assert_eq!(h.ee_io_read(0x1000_3C00) >> 6 & 1, 0, "writing MARK clears MRK");
}

/// VU0 FMAC macro ops inline in the EE JIT (0468) end with the same VU0 registers and
/// flags as the interpreter's path, over random ops, sources, dest masks and float classes
#[test]
fn ee_jit_vu0_fmac_matches_the_interpreter() {
    use crate::common::cpu::r5900::jit::Jit;
    let mut x: u64 = 0x2545_F491_4F6C_DD1D;
    let mut rnd = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u32 };
    let fl = |v: u32| -> u32 {
        match v % 8 {
            0 => 0, 1 => v & 0x8000_0000, 2 => v | 0x7F80_0000, 3 => v & 0x807F_FFFF,
            _ => (v & 0x807F_FFFF) | (100 + v % 56) << 23,
        }
    };
    for round in 0..300 {
        let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
        for r in 1..32 { for f in 0..4 { h.vu0.vf[r][f] = fl(rnd()); } }
        for f in 0..4 { h.vu0.acc[f] = fl(rnd()); }
        h.vu0.i = fl(rnd());
        h.vu0.q = fl(rnd());
        // 24 COP2 FMAC ops (any kind / source / dest / ACC form), then J to the end
        let mut code = Vec::new();
        for _ in 0..24 {
            let (dest, ft, fs, fd) = (rnd() % 16, rnd() % 32, rnd() % 32, rnd() % 32);
            let f = match rnd() % 4 { 0 => 0x3C | rnd() % 4 | (rnd() % 0x0C) << 6, _ => rnd() % 0x30 };
            code.push(0x4A00_0000 | dest << 21 | ft << 16 | fs << 11 | fd << 6 | f);
        }
        let end = 0x10_0000 + 4 * code.len() as u32;
        code.push(0x0800_0000 | end >> 2);   // J end (spins there)
        code.push(0);
        for (k, w) in code.iter().enumerate() { h.ram[0x10_0000 + 4 * k..0x10_0004 + 4 * k].copy_from_slice(&w.to_le_bytes()); }
        let mut h2 = Hw::new(vec![0; hw::BIOS_SIZE]);
        h2.ram.copy_from_slice(&h.ram);
        h2.vu0 = h.vu0.clone();
        let mut a = R5900::new();
        a.cop0[12] |= 1 << 30 | 1 << 29;
        a.jump(0x8010_0000);
        let mut b = a.clone();
        let mut k = 0;
        while a.pc & 0x1FFF_FFFF != end && k < 1000 { a.step(&mut hw::EeView(&mut h)); k += 1; }
        let mut jit = Jit::new();
        jit.hot = 1;
        let mut k = 0;
        while b.pc & 0x1FFF_FFFF != end && k < 1000 { b.run_jit(&mut hw::EeView(&mut h2), &mut jit, 64); k += 1; }
        assert_eq!(b.pc & 0x1FFF_FFFF, end, "round {round}: the JIT didn't finish");
        let (u, v) = (&h.vu0, &h2.vu0);
        assert!(u.vf == v.vf && u.acc == v.acc && u.mac == v.mac && u.status == v.status, "round {round}: VU0 differs");
    }
}

/// VIF1 DMA in bulk runs (0470) hands the VIF exactly the tags' VIF codes and the data, in
/// order, also when the bus credit splits runs mid-tag
#[test]
fn vif1_bulk_dma_keeps_the_order() {
    if super::dmac::vif1_rate() != 2 { return; }
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    let w = |h: &mut Hw, a: usize, v: u128| h.ram[a..a + 16].copy_from_slice(&v.to_le_bytes());
    // CNT 5 qw at 0x2010.. (tag codes 0xA1, 0xA2), then REF 7 qw from 0x8000 (codes B1 B2), then END 3 qw (C1 C2)
    w(&mut h, 0x2000, 5 | 1 << 28 | (0xA1u128 << 64) | (0xA2u128 << 96));
    for k in 0..5 { w(&mut h, 0x2010 + 16 * k, (0x1000 + k as u128) * 0x0001_0001_0001_0001); }
    w(&mut h, 0x2060, 7 | 3 << 28 | (0x8000u128 << 32) | (0xB1u128 << 64) | (0xB2u128 << 96));
    for k in 0..7 { w(&mut h, 0x8000 + 16 * k, (0x2000 + k as u128) * 0x0001_0001_0001_0001); }
    w(&mut h, 0x2070, 3 | 7 << 28 | (0xC1u128 << 64) | (0xC2u128 << 96));
    for k in 0..3 { w(&mut h, 0x2080 + 16 * k, (0x3000 + k as u128) * 0x0001_0001_0001_0001); }
    h.ee_io_write(0x1000_E000, 1, !0);
    h.ee_io_write(0x1000_9030, 0x2000, !0);
    h.ee_io_write(0x1000_9020, 0, !0);
    h.ee_io_write(0x1000_9000, 0x145, !0);
    let mut got = Vec::new();
    for _ in 0..40 {
        h.dmac.vif1_credit_tick(7);        // 3 quadwords a tick
        h.dmac.step(&mut h.ram, &mut spr, &mut h.sif);
        got.extend(std::mem::take(&mut h.dmac.vif1_out));
    }
    let q4 = |v: u128| [v as u32, (v >> 32) as u32, (v >> 64) as u32, (v >> 96) as u32];
    let mut want = vec![0xA1, 0xA2];
    for k in 0..5 { want.extend(q4((0x1000 + k as u128) * 0x0001_0001_0001_0001)); }
    want.extend([0xB1, 0xB2]);
    for k in 0..7 { want.extend(q4((0x2000 + k as u128) * 0x0001_0001_0001_0001)); }
    want.extend([0xC1, 0xC2]);
    for k in 0..3 { want.extend(q4((0x3000 + k as u128) * 0x0001_0001_0001_0001)); }
    assert_eq!(got, want);
}

/// Bench: the emulation thread's per-slice work (`Ps2System::tick`) on a recorded VIF1
/// stream sent by VIF1 DMA (REF tags of 8-40 qw from RAM), VU1 on its own thread, the GS
/// on its own: `PS2_VIF_FRAME=.../vif1_frame.bin` (TICK_EE = EE cycles a tick, default
/// 256). Prints host time in `tick` and, with PS2_TICK_PROFILE=1, its parts
#[test]
#[ignore]
fn tick_bench() {
    use super::hw::VifEvent;
    super::cstat::init();
    let path = std::env::var("PS2_VIF_FRAME").expect("PS2_VIF_FRAME");
    let file = std::fs::read(path).unwrap();
    assert_eq!(&file[..4], b"VIF1");
    let n = u64::from_le_bytes(file[4..12].try_into().unwrap()) as usize;
    let cfg = bincode::config::standard().with_fixed_int_encoding();
    let ((vif, vu, code, data), _): ((super::vif::Vif, super::vu::Vu, Vec<u8>, Vec<u8>), usize) =
        bincode::serde::decode_from_slice(&file[12..12 + n], cfg).unwrap();
    let (ev, _): (Vec<VifEvent>, usize) = bincode::serde::decode_from_slice(&file[12 + n..], cfg).unwrap();
    let mut words: Vec<u32> = Vec::new();
    for e in ev { if let VifEvent::Feed(w, ..) = e { words.extend(w); } }
    while words.len() % 4 != 0 { words.push(0); }
    let qws = words.len() / 4;
    let bios = vec![0u8; super::BIOS_SIZE];
    let mut s = Ps2System::from_rom(&bios, "scph_bench.bin", &[]).unwrap();
    s.hw.vif1 = vif;
    s.hw.vu1 = vu;
    s.hw.vu1_code = code;
    s.hw.vu1_data = data;
    s.hw.gs.use_thread(true);
    // the stream at 16 MB, a REF chain to it at 8 MB
    let base = 0x0100_0000usize;
    for (k, w) in words.iter().enumerate() { s.hw.ram[base + 4 * k..base + 4 * k + 4].copy_from_slice(&w.to_le_bytes()); }
    let mut tag = 0x0080_0000usize;
    let (mut q, mut k) = (0usize, 0usize);
    while q < qws {
        let len = (8 + (k * 7) % 33).min(qws - q);
        let t = len as u128 | 3 << 28 | ((base + 16 * q) as u128) << 32;
        s.hw.ram[tag..tag + 16].copy_from_slice(&t.to_le_bytes());
        tag += 16;
        q += len;
        k += 1;
    }
    s.hw.ram[tag..tag + 16].copy_from_slice(&(7u128 << 28).to_le_bytes());
    s.hw.ee_io_write(0x1000_3C20, 1, !0);            // VIF1_ERR: MII (no I-bit stalls)
    s.hw.ee_io_write(0x1000_E000, 1, !0);
    s.hw.ee_io_write(0x1000_9030, 0x0080_0000, !0);
    s.hw.ee_io_write(0x1000_9020, 0, !0);
    s.hw.ee_io_write(0x1000_9000, 0x105, !0);
    let ee: u32 = std::env::var("TICK_EE").ok().and_then(|v| v.parse().ok()).unwrap_or(256);
    // TICK_REPEAT=n: send the stream n times (default 1)
    let reps: u32 = std::env::var("TICK_REPEAT").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    // this thread's CPU time (not time it was descheduled: the other threads share few cores here)
    unsafe extern "C" { fn clock_gettime(clk: i32, tp: *mut [i64; 2]) -> i32; }
    let cpu = || { let mut t = [0i64; 2]; unsafe { clock_gettime(3, &mut t) }; t[0] as f64 * 1e3 + t[1] as f64 / 1e6 };
    let t0 = hclock::ticks();
    let c0 = cpu();
    let mut ticks = 0u64;
    let mut in_tick = 0u64;
    for rep in 0..reps {
        if rep > 0 {
            s.hw.ee_io_write(0x1000_9030, 0x0080_0000, !0);
            s.hw.ee_io_write(0x1000_9020, 0, !0);
            s.hw.ee_io_write(0x1000_9000, 0x105, !0);
        }
        let mut k = 0;
        while k < 2_000_000 {
            let a = hclock::ticks();
            s.tick(ee, ee / 8, 0);
            in_tick += hclock::ticks() - a;
            ticks += 1;
            k += 1;
            if s.hw.gs.csr & 3 != 0 { let c = s.hw.gs.csr & 3; s.hw.gs.csr_write(c); }
            if s.hw.dmac.ch[dmac::VIF1].chcr & 0x100 == 0 && s.hw.dmac.vif1_out.is_empty() && s.hw.vif1.fifo_room().is_none() { break; }
        }
    }
    let cpu_ms = cpu() - c0;
    s.hw.vu1_sync_all(super::mtvu::W_OTHER);
    // PS2_COPY_STATS=1: bytes copied in the whole run (the recording is 2 frames)
    let c = super::cstat::report(1.0);
    if !c.is_empty() { println!("tick_bench (whole run) {c}"); }
    // TICK_VRAM_OUT=file: VRAM at the end (drawn on the GS thread: to compare hand-off changes)
    if let Ok(p) = std::env::var("TICK_VRAM_OUT") { s.hw.gs.flush(); std::fs::write(p, &s.hw.gs.vram).unwrap(); }
    let tk = hclock::ns_per_tick();
    let qws = qws * reps as usize;
    println!("{qws} qw in {ticks} ticks: {:.1} ms in tick ({:.0} ns a tick, {:.1} ns a qw), this thread's CPU {:.1} ms ({:.1} ns a qw), {:.1} ms in all; VU1 {} cycles, {} programs",
        in_tick as f64 * tk / 1e6, in_tick as f64 * tk / ticks as f64, in_tick as f64 * tk / qws as f64,
        cpu_ms, cpu_ms * 1e6 / qws as f64, (hclock::ticks() - t0) as f64 * tk / 1e6, s.hw.vu1.total_cycles, s.hw.vu1.programs);
    if tick_profile() {
        let parts: Vec<String> = (0..TICK_N).map(|k| format!("{} {:.2}", TICK_PARTS[k], s.tick_ns[k] as f64 * tk / 1e6)).collect();
        println!("tick parts (ms): {}", parts.join(", "));
    }
}

/// Bench (callgrind): scratchpad DMA as Jak uses it (~1300 SPR_TO / SPR_FROM transfers a
/// frame): `SPR_N` rounds (default 2000) of SPR_TO 64 qw RAM -> scratchpad, then
/// SPR_FROM 64 qw scratchpad -> RAM
#[test]
#[ignore]
fn spr_dma_bench() {
    let n: u32 = std::env::var("SPR_N").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let mut spr = vec![0u8; 0x4000];
    for k in 0..0x10000 { h.ram[0x10_0000 + k] = k as u8; }
    h.ee_io_write(0x1000_E000, 1, !0);
    for r in 0..n {
        let a = 0x10_0000 + (r % 64) * 0x400;
        h.ee_io_write(0x1000_D410, a, !0);                 // SPR_TO MADR
        h.ee_io_write(0x1000_D420, 64, !0);                // QWC
        h.ee_io_write(0x1000_D480, (r * 0x400) & 0x3FF0, !0); // SADR
        h.ee_io_write(0x1000_D400, 0x100, !0);             // STR, normal
        while h.dmac.ch[dmac::SPR_TO].chcr & 0x100 != 0 { h.dmac.end_tick(1000); h.dmac.step(&mut h.ram, &mut spr, &mut h.sif); }
        h.ee_io_write(0x1000_D010, 0x20_0000 + (r % 64) * 0x400, !0);
        h.ee_io_write(0x1000_D020, 64, !0);
        h.ee_io_write(0x1000_D080, (r * 0x400) & 0x3FF0, !0);
        h.ee_io_write(0x1000_D000, 0x100, !0);
        while h.dmac.ch[dmac::SPR_FROM].chcr & 0x100 != 0 { h.dmac.end_tick(1000); h.dmac.step(&mut h.ram, &mut spr, &mut h.sif); }
    }
    assert_eq!(&h.ram[0x20_0000..0x20_0400], &h.ram[0x10_0000..0x10_0400]);
}

/// SPR_TO / SPR_FROM a run at a time (`dmac::spr_bulk_on`) leave memory, the scratchpad
/// and the channel's registers as a quadword at a time: normal, interleave, chain,
/// scratchpad wrap, transfers to VU memory
#[test]
fn bulk_scratchpad_dma_matches_quadword_dma() {
    let mut x = 0x9E37_79B9u32;
    let mut rnd = move || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
    for case in 0..400 {
        let seed = rnd();
        let run = |bulk: bool| {
            dmac::SPR_BULK_TEST.with(|c| c.set(Some(bulk)));
            let mut r = seed;
            let mut rnd = move || { r ^= r << 13; r ^= r >> 17; r ^= r << 5; r };
            let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
            let mut spr: Vec<u8> = (0..0x4000).map(|_| rnd() as u8).collect();
            for k in 0..0x4_0000 { h.ram[0x10_0000 + k] = rnd() as u8; }
            h.ee_io_write(0x1000_E000, 1, !0);
            h.ee_io_write(0x1000_E030, (1 + rnd() % 8) << 16 | rnd() % 8, !0);      // D_SQWC: TQWC, SQWC
            let to = rnd() % 2 == 0;
            let (base, ch) = if to { (0x1000_D400, dmac::SPR_TO) } else { (0x1000_D000, dmac::SPR_FROM) };
            let mode = rnd() % 3;      // normal, chain, interleave
            let qwc = 1 + rnd() % 200;
            let madr = 0x10_0000 + (rnd() % 0x3000) * 16;
            let sadr = if rnd() % 3 == 0 { 0x4000 - 16 * (1 + rnd() % 8) } else { (rnd() % 0x400) * 16 };
            if mode == 1 {
                // a chain: CNT / REF (to) or CNT / CNTS / END destination tags (from), each 1-40 qw
                let mut t = if to { 0x12_0000u32 } else { sadr };
                for k in 0..4 {
                    let n = 1 + rnd() % 40;
                    let last = k == 3;
                    let a = 0x10_0000 + (rnd() % 0x3000) * 16;
                    let id = if to { if last { 7 } else if rnd() % 2 == 0 { 1 } else { 3 } } else if last { 7 } else { rnd() % 2 };
                    let tag = n as u128 | (id as u128) << 28 | (a as u128) << 32;
                    if to {
                        h.ram[t as usize..t as usize + 16].copy_from_slice(&tag.to_le_bytes());
                        t = if id == 1 { t + 16 + 16 * n } else { t + 16 };
                    } else {
                        spr[t as usize..t as usize + 16].copy_from_slice(&tag.to_le_bytes());
                        t = (t + 16 + 16 * n) & 0x3FF0;
                    }
                }
                if to { h.ee_io_write(base + 0x30, 0x12_0000, !0); }
            }
            h.ee_io_write(base + 0x10, madr, !0);
            h.ee_io_write(base + 0x20, if mode == 1 { 0 } else { qwc }, !0);
            h.ee_io_write(base + 0x80, sadr, !0);
            h.ee_io_write(base, 0x100 | if mode == 1 { 4 } else if mode == 2 { 8 } else { 0 }, !0);
            let mut steps = 0;
            while h.dmac.ch[ch].chcr & 0x100 != 0 && steps < 100 { h.dmac.end_tick(100_000); h.dmac.step(&mut h.ram, &mut spr, &mut h.sif); steps += 1; }
            dmac::SPR_BULK_TEST.with(|c| c.set(None));
            let c = &h.dmac.ch[ch];
            (h.ram[0x10_0000..0x14_0000].to_vec(), spr, c.madr, c.qwc, c.sadr, c.tadr, c.chcr)
        };
        let (a, b) = (run(false), run(true));
        assert!(a.0 == b.0, "case {case}: memory differs");
        assert!(a.1 == b.1, "case {case}: scratchpad differs");
        assert_eq!((a.2, a.3, a.4, a.5, a.6), (b.2, b.3, b.4, b.5, b.6), "case {case}: registers");
    }
}

/// An EE loop calling a short VU0 micro program `n` times (VCALLMS: LQ, 4 ADD / MUL, SQ,
/// 10 pairs), ready to run from 0x8010_0000 to 0x8010_0010
fn vcallms_rig(n: u32) -> (Hw, R5900) {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let up = |dest: u32, ft: u32, fs: u32, fd: u32, f: u32| dest << 21 | ft << 16 | fs << 11 | fd << 6 | f;
    let (nop_u, nop_l) = (0x0000_02FFu32, 0x8000_033Cu32);
    let lq = 0x0F << 21 | 1 << 16 | 0u32;                            // LQ.xyzw vf1, 0(vi0)
    let sq = 1 << 25 | 0x0F << 21 | 6 << 11 | 1u32;                  // SQ.xyzw vf6, 1(vi0)
    let prog: [(u32, u32); 10] = [
        (lq, nop_u), (nop_l, nop_u), (nop_l, nop_u), (nop_l, nop_u),
        (nop_l, up(15, 10, 1, 2, 0x28)), (nop_l, up(15, 11, 2, 3, 0x2A)), (nop_l, up(15, 12, 3, 4, 0x28)),
        (nop_l, up(15, 13, 4, 6, 0x2A)), (sq, nop_u | 1 << 30), (nop_l, nop_u),
    ];
    for (k, (lo, hi)) in prog.iter().enumerate() {
        h.vu0_code[8 * k..8 * k + 4].copy_from_slice(&lo.to_le_bytes());
        h.vu0_code[8 * k + 4..8 * k + 8].copy_from_slice(&hi.to_le_bytes());
    }
    for r in 10..14 { for f in 0..4 { h.vu0.vf[r][f] = 0x3F80_0000 + (r as u32) * 0x1_0000; } }
    for k in 0..16 { h.vu0_data[k] = (k as u8).wrapping_mul(37) | 0x40; }
    let code: [u32; 8] = [
        0x4A00_0038,                       // VCALLMS 0
        0x4802_3000,                       // QMFC2 r2? (placeholder, replaced below)
        0x2442_FFFF,                       // ADDIU r2, r2, -1
        0x1440_FFFC,                       // BNE r2, r0, -4
        0,
        0x0804_0005,                       // J 0x100014 (itself: the end)
        0,
        0,
    ];
    let mut code = code;
    code[1] = 0x48A0_0000 | 6 << 16 | 1 << 11;  // QMTC2 r6, vf1 (feeds the next round)
    for (k, w) in code.iter().enumerate() { h.ram[0x10_0000 + 4 * k..0x10_0004 + 4 * k].copy_from_slice(&w.to_le_bytes()); }
    let mut c = R5900::new();
    c.cop0[12] |= 1 << 30 | 1 << 29;
    c.jump(0x8010_0000);
    c.gpr[2] = n as u128;
    c.gpr[6] = 0x3F80_0000_4000_0000_3F00_0000_4040_0000;
    (h, c)
}

/// VCALLMS from translated EE code (straight to `cop2_op`, `jit::vcallms_on`) ends as the
/// interpreter does: VU0's registers and memory, the EE's cycles
#[test]
fn ee_jit_vcallms_matches_the_interpreter() {
    use crate::common::cpu::r5900::jit::Jit;
    let (mut ha, mut a) = vcallms_rig(40);
    let mut guard = 0;
    while a.pc != 0x8010_0014 && guard < 100_000 { a.step(&mut hw::EeView(&mut ha)); guard += 1; }
    let (mut hb, mut b) = vcallms_rig(40);
    let mut jit = Jit::new();
    jit.hot = 1;
    // (run to the interpreter's cycle count, ending exactly there: then it must be at the end)
    jit.exact = true;
    let mut guard = 0;
    while b.cycles < a.cycles && guard < 100_000 {
        let left = (a.cycles - b.cycles).min(64) as u32;
        b.run_jit(&mut hw::EeView(&mut hb), &mut jit, left);
        guard += 1;
    }
    assert_eq!(a.pc, 0x8010_0014);
    assert_eq!(b.pc, 0x8010_0014);
    assert_eq!(ha.vu0.programs, 40);
    assert_eq!(hb.vu0.programs, 40);
    assert_eq!(ha.vu0.vf, hb.vu0.vf);
    assert_eq!(ha.vu0_data[..64], hb.vu0_data[..64]);
    assert_eq!((ha.vu0.status, ha.vu0.mac), (hb.vu0.status, hb.vu0.mac));
    assert_eq!(a.cycles, b.cycles);
    assert!(jit.runs > 0);
}

/// CFC2 of VU0's status from translated EE code goes through the interpreter, which
/// notes where it was (report line) and VU0 then keeps every sticky bit
#[test]
fn ee_status_reads_are_noted() {
    use crate::common::cpu::r5900::{jit::Jit, STATUS_READS};
    let (mut h, mut c) = vcallms_rig(5);
    let w = 0x4840_0000u32 | 7 << 16 | 16 << 11;          // CFC2 r7, vi16 (status)
    h.ram[0x10_0004..0x10_0008].copy_from_slice(&w.to_le_bytes());
    let before = STATUS_READS.lock().unwrap().0;
    let mut jit = Jit::new();
    jit.hot = 1;
    let mut guard = 0;
    while c.pc != 0x8010_0014 && guard < 100_000 { c.run_jit(&mut hw::EeView(&mut h), &mut jit, 64); guard += 1; }
    assert!(jit.runs > 0);
    assert!(h.vu0.status_read);
    let s = STATUS_READS.lock().unwrap();
    assert!(s.0 >= before + 5, "{} reads noted, {} before", s.0, before);
    assert!(s.1.iter().any(|x| x.0 == 0x8010_0004), "{:X?}", s.1);
}

/// Bench (callgrind): `vcallms_rig` with `MACRO_N` rounds (default 20 000), as Jak starts
/// ~20 K VU0 programs a frame (`/tmp/w/cgvc.sh`)
#[test]
#[ignore]
fn vcallms_bench() {
    use crate::common::cpu::r5900::jit::Jit;
    let n: u32 = std::env::var("MACRO_N").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let (mut h, mut c) = vcallms_rig(n);
    let mut jit = Jit::new();
    let t = std::time::Instant::now();
    while c.pc != 0x8010_0014 { c.run_jit(&mut hw::EeView(&mut h), &mut jit, 256); }
    println!("{n} rounds in {:?}; VU0 programs {}", t.elapsed(), h.vu0.programs);
}

/// Bench (callgrind): Jak's VU0 micro programs (`VU0_MEM=vu0_mem.bin`: 4 KB code + 4 KB
/// data) started at `VU0_PCS` (hex byte addresses, default 0,180,9B8,9D0), `MACRO_N`
/// rounds each (default 2000), as VCALLMS runs them
#[test]
#[ignore]
fn vu0_programs_bench() {
    let mem = std::fs::read(std::env::var("VU0_MEM").expect("VU0_MEM")).unwrap();
    let n: u32 = std::env::var("MACRO_N").ok().and_then(|v| v.parse().ok()).unwrap_or(2000);
    let pcs: Vec<u32> = std::env::var("VU0_PCS").unwrap_or("0,180,9B8,9D0".into()).split(',')
        .filter_map(|x| u32::from_str_radix(x.trim(), 16).ok()).collect();
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.vu0_code.copy_from_slice(&mem[..4096]);
    let data0 = mem[4096..8192].to_vec();
    for r in 1..32 { for f in 0..4 { h.vu0.vf[r][f] = 0x3F80_0000 + (r as u32) * 0x1_0000 + f as u32 * 0x100; } }
    for &pc in &pcs {
        let (c0, p0, t0) = (h.vu0.total_cycles, h.vu0.programs, std::time::Instant::now());
        for _ in 0..n {
            h.vu0_data.copy_from_slice(&data0);
            for r in 1..16 { h.vu0.vi[r] = 0; }
            h.run_vu0(pc);
        }
        println!("program {pc:04X}: {:.1} cycles a run, {:.0} ns a run", (h.vu0.total_cycles - c0) as f64 / (h.vu0.programs - p0) as f64,
            t0.elapsed().as_nanos() as f64 / n as f64);
    }
}

/// A VU0 program's dead pushes leave out their sticky status bits until the EE reads
/// status (CFC2 16) once; from then on they keep them, as the interpreter does
#[test]
fn vu0_sticky_bits_wait_for_a_status_read() {
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    let up = |e: bool, funct: u32, fd: u32, fs: u32, ft: u32| (e as u32) << 30 | 0xF << 21 | ft << 16 | fs << 11 | fd << 6 | funct;
    // SUB vf1 = vf5 − vf5 (zero: Z, sticky ZS), then four ADDs vf4 = vf5 + vf5 (positive)
    // replacing its flags before anything reads them, then MUL vf6 = vf2 × vf3
    // (negative: S, kept) with E
    let mut pairs = vec![up(false, 0x2C, 1, 5, 5)];
    for _ in 0..4 { pairs.push(up(false, 0x28, 4, 5, 5)); }
    pairs.push(up(true, 0x2A, 6, 2, 3));
    pairs.push(0x2FF);
    for (k, &hi) in pairs.iter().enumerate() {
        h.vu0_code[8 * k..8 * k + 4].copy_from_slice(&0x8000_033Cu32.to_le_bytes());
        h.vu0_code[8 * k + 4..8 * k + 8].copy_from_slice(&hi.to_le_bytes());
    }
    h.vu0.vf[2] = [0xBF80_0000; 4];
    h.vu0.vf[3] = [0x4000_0000; 4];
    h.vu0.vf[5] = [0x3F80_0000; 4];
    h.vu0.jit.0 = Some(Box::new(crate::ps2::vu_jit::VuJit::new_sync()));
    const ZS: u32 = 1 << 6;
    // (the last FMAC's S, and its sticky copy, are always there: VU0 never drops status)
    let mut run = |h: &mut Hw| { h.vu0.status = 0; h.run_vu0(0); assert_eq!(h.vu0.status & 0x82, 0x82, "status {:X}", h.vu0.status); h.vu0.status & ZS != 0 };
    // (the first runs are interpreted until the block is hot, then translated)
    let first = run(&mut h);
    assert!(first, "the interpreter keeps the SUB's sticky zero bit");
    let jit_runs: Vec<bool> = (0..4).map(|_| run(&mut h)).collect();
    assert!(h.vu0.jit.0.as_ref().unwrap().translated > 0);
    let lazy = crate::ps2::vu::vu0_lazy_sticky();
    assert_eq!(*jit_runs.last().unwrap(), !lazy, "translated: sticky zero bit {:?}", jit_runs);
    // the EE reads status: translated programs keep sticky bits from then on
    h.vu0.frame = 1000;
    let _ = h.vu0.ctrl_read(16);
    assert!(run(&mut h) && run(&mut h), "after a status read the sticky zero bit is kept");
    // ... for a while: with no read in PS2_VU0_LAZY_AFTER frames, left out again
    h.vu0.frame = 1000 + crate::ps2::vu::vu0_lazy_after() - 1;
    assert!(run(&mut h), "still kept a frame before the window ends");
    h.vu0.frame += 1;
    assert_eq!(run(&mut h), !lazy, "after the window");
}

/// A program reading a register right away doesn't stall on the ready time of an FMAC
/// or lower write at the end of the program before (`settle` clears them), interpreted
/// or translated
#[test]
fn ready_times_clear_between_programs() {
    let up = |e: bool, funct: u32, fd: u32, fs: u32, ft: u32| (e as u32) << 30 | 0xF << 21 | ft << 16 | fs << 11 | fd << 6 | funct;
    let lq = |r: u32| 0x0F << 21 | r << 16;           // LQ.xyzw vf r, 0(vi0)
    let nop_l = 0x8000_033Cu32;
    // A at 0: NOP, ADD vf5 = vf2 + vf3 with E, NOP; A2 at 0x80: LQ vf7 + E (a lower write);
    // B at 0x100: ADD vf6 = vf5 + vf7 (reads both at once) with E, NOP
    let progs: [(usize, &[(u32, u32)]); 3] = [
        (0, &[(nop_l, 0x2FF), (nop_l, up(true, 0x28, 5, 2, 3)), (nop_l, 0x2FF)]),
        (0x80, &[(lq(7), 0x2FF | 1 << 30), (nop_l, 0x2FF)]),
        (0x100, &[(nop_l, up(true, 0x28, 6, 5, 7)), (nop_l, 0x2FF)]),
    ];
    let setup = |jit: bool| {
        let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
        for (at, pairs) in progs {
            for (k, &(lo, hi)) in pairs.iter().enumerate() {
                h.vu0_code[at + 8 * k..at + 8 * k + 4].copy_from_slice(&lo.to_le_bytes());
                h.vu0_code[at + 8 * k + 4..at + 8 * k + 8].copy_from_slice(&hi.to_le_bytes());
            }
        }
        h.vu0.vf[2] = [0x3F80_0000; 4];
        h.vu0.vf[3] = [0x4000_0000; 4];
        if jit { h.vu0.jit.0 = Some(Box::new(crate::ps2::vu_jit::VuJit::new_sync())); } else { h.vu0.snap_at = u64::MAX; }
        h
    };
    let cycles = |h: &mut Hw, pc: u32| { let c = h.vu0.total_cycles; h.run_vu0(pc); h.vu0.total_cycles - c };
    for jit in [false, true] {
        let mut h = setup(jit);
        let alone = cycles(&mut h, 0x100);
        // (enough rounds for every block to be translated)
        for round in 0..8 {
            cycles(&mut h, 0);
            cycles(&mut h, 0x80);
            assert_eq!(cycles(&mut h, 0x100), alone, "jit {jit} round {round}: B stalled on an old ready time");
        }
        if jit { assert!(h.vu0.jit.0.as_ref().unwrap().translated >= 3); }
    }
}

/// Bench (wall time): VCALLMS of Jak's VU0 programs (`VU0_MEM`, `VU0_PCS` as
/// vu0_programs_bench), with `VU0_POLLUTE` bytes (default 512 KB) of other memory written
/// between calls as the EE's own work would; prints host ns per call (run_vu0 only)
#[test]
#[ignore]
fn vu0_call_bench() {
    let mem = std::fs::read(std::env::var("VU0_MEM").expect("VU0_MEM")).unwrap();
    let n: u32 = std::env::var("MACRO_N").ok().and_then(|v| v.parse().ok()).unwrap_or(20000);
    let pol: usize = std::env::var("VU0_POLLUTE").ok().and_then(|v| v.parse().ok()).unwrap_or(512 << 10);
    let pcs: Vec<u32> = std::env::var("VU0_PCS").unwrap_or("0,180,9B8,9D0".into()).split(',')
        .filter_map(|x| u32::from_str_radix(x.trim(), 16).ok()).collect();
    let mut h = Hw::new(vec![0; hw::BIOS_SIZE]);
    h.vu0_code.copy_from_slice(&mem[..4096]);
    h.vu0_data.copy_from_slice(&mem[4096..8192]);
    for r in 1..32 { for f in 0..4 { h.vu0.vf[r][f] = 0x3F80_0000 + (r as u32) * 0x1_0000 + f as u32 * 0x100; } }
    let mut junk = vec![0u64; pol / 8 + 1];
    // (registers and data restored before each call: results fed back in grow until the
    // FMACs overflow and take the cold path, which games rarely do)
    let (vf0, acc0, data0) = (h.vu0.vf, h.vu0.acc, h.vu0_data.clone());
    // (warm up: translate)
    for &pc in &pcs { for _ in 0..200 { for r in 1..16 { h.vu0.vi[r] = 0; } h.vu0.vf = vf0; h.run_vu0(pc); } }
    let mut best = vec![f64::MAX; pcs.len()];
    for _round in 0..5 {
        for (k, &pc) in pcs.iter().enumerate() {
            let mut t = 0u64;
            for i in 0..n {
                for r in 1..16 { h.vu0.vi[r] = 0; }
                h.vu0.vf = vf0;
                h.vu0.acc = acc0;
                if i % 64 == 0 { h.vu0_data.copy_from_slice(&data0); }
                for w in junk.iter_mut().step_by(8) { *w = w.wrapping_add(i as u64); }
                let t0 = super::hclock::ticks();
                h.run_vu0(pc);
                t += super::hclock::ticks().wrapping_sub(t0);
            }
            best[k] = best[k].min(t as f64 * super::hclock::ns_per_tick() / n as f64);
        }
    }
    for (k, &pc) in pcs.iter().enumerate() { println!("program {pc:04X}: {:.1} ns a call (best of 5)", best[k]); }
    std::hint::black_box(&junk);
}

/// Bench (callgrind): `Ps2System::tick` with nothing to do (no DMA, timers counting),
/// `IDLE_TICKS` times (default 100 000)
#[test]
#[ignore]
fn idle_tick_bench() {
    let n: u32 = std::env::var("IDLE_TICKS").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
    let bios = vec![0u8; super::BIOS_SIZE];
    let mut s = Ps2System::from_rom(&bios, "scph_bench.bin", &[]).unwrap();
    s.hw.gs.use_thread(true);
    let t = std::time::Instant::now();
    for _ in 0..n { s.tick(256, 32, 0); }
    println!("idle_tick_bench: {:.1} ns a tick", t.elapsed().as_nanos() as f64 / n as f64);
}
