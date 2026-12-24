//! GameCube stage 2: disc formats, the devices on the bus, the gather pipe / FIFO / PE
//! path and the HLE boot of a small hand-assembled apploader.

use super::disc::{self, DiscImage, Lfg, Plain};
use super::hw::*;
use super::*;
use crate::common::cpu::gekko::{Gekko, GekkoBus};

// ---- helpers ----

fn xorshift(s: &mut u64) -> u64 {
    *s ^= *s << 13;
    *s ^= *s >> 7;
    *s ^= *s << 17;
    *s
}

fn temp_file(name: &str, data: &[u8]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mimesys_gc_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap();
    p
}

/// A small "disc": a GameCube header, then a byte pattern
fn test_disc(size: usize) -> Vec<u8> {
    let mut d: Vec<u8> = (0..size).map(|i| (i as u32).wrapping_mul(2654435761).rotate_right(13) as u8).collect();
    d[0..6].copy_from_slice(b"GTSE01");
    d[0x1C..0x20].copy_from_slice(&disc::GC_MAGIC.to_be_bytes());
    d[0x20..0x60].fill(0);
    d[0x20..0x29].copy_from_slice(b"Test Disc");
    d
}

fn read_all(img: &mut dyn DiscImage, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    assert!(img.read(0, &mut out));
    out
}

fn mmio_w32(hw: &mut Hw, o: u32, v: u32) { hw.write32(0xCC00_0000 | o, v); }
fn mmio_r32(hw: &mut Hw, o: u32) -> u32 { hw.read32(0xCC00_0000 | o) }
fn mmio_w16(hw: &mut Hw, o: u32, v: u16) { hw.write16(0xCC00_0000 | o, v); }
fn mmio_r16(hw: &mut Hw, o: u32) -> u16 { hw.read16(0xCC00_0000 | o) }

// ---- disc formats ----

/// The same seeds / forwards / lengths as /tmp/gc/lfg/main.cpp, built on Dolphin's own
/// LaggedFibonacciGenerator.cpp: its FNV-1a over every output byte
#[test]
fn lfg_matches_dolphin() {
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for _ in 0..200 {
        let mut seed = [0u8; 68];
        for b in seed.iter_mut() { *b = xorshift(&mut s) as u8; }
        let fwd = (xorshift(&mut s) % 0x8000) as usize;
        let n = 1 + (xorshift(&mut s) % 5000) as usize;
        let mut l = Lfg::from_seed(&seed);
        l.forward(fwd);
        let mut out = vec![0u8; n];
        l.get_bytes(&mut out);
        for b in out { h ^= b as u64; h = h.wrapping_mul(0x100_0000_01b3); }
    }
    assert_eq!(h, 0x2395_ea2b_ffad_b20f);
}

#[test]
fn identify_reads_the_header() {
    let mut p = Plain::from_vec(test_disc(0x1000));
    assert_eq!(disc::identify(&mut p), Some(("GTSE01".into(), "Test Disc".into())));
    let mut not = Plain::from_vec(vec![0u8; 0x1000]);
    assert_eq!(disc::identify(&mut not), None);
}

#[test]
fn ciso_reads_stored_blocks_and_zeros_for_missing_ones() {
    let bs = 0x4000usize;
    let mut d = test_disc(bs * 4);
    d[bs * 2..bs * 3].fill(0); // block 2 is left out
    let mut f = vec![0u8; 0x8000];
    f[0..4].copy_from_slice(b"CISO");
    f[4..8].copy_from_slice(&(bs as u32).to_le_bytes());
    for b in [0, 1, 3] { f[8 + b] = 1; f.extend_from_slice(&d[b * bs..(b + 1) * bs]); }
    let p = temp_file("t.ciso", &f);
    let mut img = disc::open(&p).unwrap();
    assert_eq!(read_all(img.as_mut(), d.len()), d);
    // a read across a stored and a missing block (into a dirty buffer)
    let mut x = vec![0x55u8; 0x100];
    assert!(img.read((bs * 2 - 0x80) as u64, &mut x));
    assert_eq!(x, d[bs * 2 - 0x80..bs * 2 + 0x80]);
}

#[test]
fn gcz_reads_compressed_and_stored_blocks() {
    let bs = 0x4000usize;
    let d = test_disc(bs * 3);
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    let mut pointers = Vec::new();
    let mut at = 0u64;
    for b in 0..3 {
        let raw = &d[b * bs..(b + 1) * bs];
        // block 1 stored as is (bit 63)
        let (data, stored) = if b == 1 { (raw.to_vec(), 1u64 << 63) } else { (miniz_oxide::deflate::compress_to_vec_zlib(raw, 6), 0) };
        pointers.push(at | stored);
        at += data.len() as u64;
        blocks.push(data);
    }
    let mut f = Vec::new();
    f.extend(0xB10B_C001u32.to_le_bytes());
    f.extend(0u32.to_le_bytes());
    f.extend(at.to_le_bytes());
    f.extend((d.len() as u64).to_le_bytes());
    f.extend((bs as u32).to_le_bytes());
    f.extend(3u32.to_le_bytes());
    for p in &pointers { f.extend(p.to_le_bytes()); }
    for _ in 0..3 { f.extend(0u32.to_le_bytes()); } // (hashes aren't checked)
    for b in &blocks { f.extend(b); }
    let p = temp_file("t.gcz", &f);
    let mut img = disc::open(&p).unwrap();
    assert_eq!(img.size(), d.len() as u64);
    assert_eq!(read_all(img.as_mut(), d.len()), d);
    let mut x = vec![0u8; 0x40];
    assert!(img.read((bs - 0x20) as u64, &mut x));
    assert_eq!(x, d[bs - 0x20..bs + 0x20]);
    assert!(!img.read(d.len() as u64 - 4, &mut x), "past the end");
}

/// An RVZ: Zstandard tables, one plain group, one compressed, one packed all junk and one
/// packed with a plain record then junk (so the generator is forwarded mid-sector)
fn build_rvz(compressed_tables: bool) -> (Vec<u8>, Vec<u8>) {
    let chunk = 0x8000usize;
    let mut d = test_disc(chunk * 4);
    let mut seed = [0u8; 68];
    let mut s = 12345u64;
    for b in seed.iter_mut() { *b = xorshift(&mut s) as u8; }
    // group 2: all junk; group 3: 0x100 plain bytes then junk
    Lfg::from_seed(&seed).get_bytes(&mut d[chunk * 2..chunk * 3]);
    let mut l = Lfg::from_seed(&seed);
    l.forward(0x100);
    l.get_bytes(&mut d[chunk * 3 + 0x100..chunk * 4]);
    let zstd = |b: &[u8]| ruzstd::encoding::compress_to_vec(b, ruzstd::encoding::CompressionLevel::Fastest);
    let mut group_data: Vec<(Vec<u8>, bool, u32)> = Vec::new();
    group_data.push((d[0..chunk].to_vec(), false, 0));
    group_data.push((zstd(&d[chunk..chunk * 2]), true, 0));
    let mut p2 = Vec::new();
    p2.extend((0x8000_0000u32 | chunk as u32).to_be_bytes());
    p2.extend(seed);
    group_data.push((p2.clone(), false, p2.len() as u32));
    let mut p3 = Vec::new();
    p3.extend(0x100u32.to_be_bytes());
    p3.extend(&d[chunk * 3..chunk * 3 + 0x100]);
    p3.extend((0x8000_0000u32 | (chunk - 0x100) as u32).to_be_bytes());
    p3.extend(seed);
    group_data.push((zstd(&p3), true, p3.len() as u32));

    let h2_size = 0xDC;
    let table = |raw: Vec<u8>| if compressed_tables { zstd(&raw) } else { raw };
    let mut raw = Vec::new();
    raw.extend(0x80u64.to_be_bytes());
    raw.extend((d.len() as u64 - 0x80).to_be_bytes());
    raw.extend(0u32.to_be_bytes());
    raw.extend(4u32.to_be_bytes());
    let raw = table(raw);
    let raw_off = 0x48 + h2_size;
    let mut groups = Vec::new();
    let groups_len_guess = if compressed_tables { 0 } else { 4 * 12 };
    let _ = groups_len_guess;
    // data offsets are known once the group table's size is: build it twice
    let mut build_groups = |data_start: usize| {
        let mut g = Vec::new();
        let mut at = data_start;
        for (bytes, comp, packed) in &group_data {
            g.extend(((at >> 2) as u32).to_be_bytes());
            g.extend((bytes.len() as u32 | if *comp { 0x8000_0000 } else { 0 }).to_be_bytes());
            g.extend(packed.to_be_bytes());
            at += (bytes.len() + 3) & !3;
        }
        table(g)
    };
    let groups_off = raw_off + raw.len();
    let mut data_start = (groups_off + 64 + 3) & !3;
    loop {
        groups = build_groups(data_start);
        let need = (groups_off + groups.len() + 3) & !3;
        if need <= data_start { break; }
        data_start = need;
    }
    let mut f = vec![0u8; data_start];
    for (bytes, _, _) in &group_data {
        f.extend(bytes);
        while f.len() % 4 != 0 { f.push(0); }
    }
    // header 1
    f[0..4].copy_from_slice(b"RVZ\x01");
    f[0x0C..0x10].copy_from_slice(&(h2_size as u32).to_be_bytes());
    f[0x24..0x2C].copy_from_slice(&(d.len() as u64).to_be_bytes());
    let flen = f.len() as u64;
    f[0x2C..0x34].copy_from_slice(&flen.to_be_bytes());
    // header 2
    let h = 0x48;
    f[h..h + 4].copy_from_slice(&1u32.to_be_bytes());
    f[h + 4..h + 8].copy_from_slice(&(if compressed_tables { 5u32 } else { 0 }).to_be_bytes());
    f[h + 0x0C..h + 0x10].copy_from_slice(&(chunk as u32).to_be_bytes());
    f[h + 0x10..h + 0x90].copy_from_slice(&d[0..0x80]);
    f[h + 0xB4..h + 0xB8].copy_from_slice(&1u32.to_be_bytes());
    f[h + 0xB8..h + 0xC0].copy_from_slice(&(raw_off as u64).to_be_bytes());
    f[h + 0xC0..h + 0xC4].copy_from_slice(&(raw.len() as u32).to_be_bytes());
    f[h + 0xC4..h + 0xC8].copy_from_slice(&4u32.to_be_bytes());
    f[h + 0xC8..h + 0xD0].copy_from_slice(&(groups_off as u64).to_be_bytes());
    f[h + 0xD0..h + 0xD4].copy_from_slice(&(groups.len() as u32).to_be_bytes());
    f[raw_off..raw_off + raw.len()].copy_from_slice(&raw);
    f[groups_off..groups_off + groups.len()].copy_from_slice(&groups);
    (f, d)
}

#[test]
fn rvz_reads_plain_compressed_and_packed_groups() {
    for compressed in [true, false] {
        let (f, d) = build_rvz(compressed);
        // (compression None can't have compressed groups: only check with Zstandard)
        if !compressed { continue; }
        let p = temp_file("t.rvz", &f);
        let mut img = disc::open(&p).unwrap();
        assert_eq!(img.size(), d.len() as u64);
        let got = read_all(img.as_mut(), d.len());
        for g in 0..4 {
            assert!(got[g * 0x8000..(g + 1) * 0x8000] == d[g * 0x8000..(g + 1) * 0x8000], "group {g}");
        }
        // reads that cross groups, and the header from header 2
        let mut x = vec![0u8; 0x300];
        assert!(img.read(0x17F00, &mut x));
        assert_eq!(x, d[0x17F00..0x18200]);
        let mut id = [0u8; 6];
        assert!(img.read(0, &mut id));
        assert_eq!(&id, b"GTSE01");
    }
}

#[test]
fn a_truncated_rvz_is_refused() {
    let (mut f, _) = build_rvz(true);
    f.truncate(f.len() - 4);
    let p = temp_file("short.rvz", &f);
    assert!(disc::open(&p).is_err());
}

// ---- PI ----

#[test]
fn pi_interrupts_need_their_mask_and_ignore_the_reset_button() {
    let mut hw = Hw::new(None, None);
    hw.sync_irqs();
    hw.pi.cause = INT_RST_BUTTON;
    hw.pi.mask = 0xFFFF_FFFF;
    assert!(!hw.external_interrupt(), "the reset button is a state, not an interrupt");
    // (RSW: a cause no device drives)
    hw.pi.cause |= INT_RSW;
    hw.pi.mask = INT_SI;
    assert!(!hw.external_interrupt());
    mmio_w32(&mut hw, 0x3004, INT_RSW);
    assert!(hw.external_interrupt());
    assert_eq!(mmio_r32(&mut hw, 0x3004), INT_RSW);
    // writing a cause bit clears it
    mmio_w32(&mut hw, 0x3000, INT_RSW);
    assert!(!hw.external_interrupt());
    assert_eq!(mmio_r32(&mut hw, 0x302C), 0x2465_00B1);
}

// ---- DI ----

#[test]
fn di_read_dmas_after_its_delay_then_interrupts() {
    let d = test_disc(0x10000);
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d.clone()))), None);
    hw.pi.mask = INT_DI;
    mmio_w32(&mut hw, 0x6000, 1 << 3); // TCINTMASK
    mmio_w32(&mut hw, 0x6008, 0xA800_0000);
    mmio_w32(&mut hw, 0x600C, 0x8000 >> 2);
    mmio_w32(&mut hw, 0x6010, 0x40);
    mmio_w32(&mut hw, 0x6014, 0x8000_1000); // (masked to a physical address)
    mmio_w32(&mut hw, 0x6018, 0x40);
    mmio_w32(&mut hw, 0x601C, 3); // DMA + start
    assert_eq!(mmio_r32(&mut hw, 0x601C) & 1, 1, "busy");
    let due = hw.di.due.unwrap();
    assert!(due > 486_000, "a read takes a seek");
    hw.update(due - 1);
    assert_eq!(hw.ram[0x1000..0x1040], [0u8; 0x40]);
    assert!(!hw.external_interrupt());
    hw.update(due);
    assert_eq!(hw.ram[0x1000..0x1040], d[0x8000..0x8040]);
    assert_eq!(mmio_r32(&mut hw, 0x601C) & 1, 0);
    assert_eq!(mmio_r32(&mut hw, 0x6014), 0x1040);
    assert_eq!(mmio_r32(&mut hw, 0x6018), 0);
    assert!(hw.external_interrupt());
    // acknowledging clears it
    mmio_w32(&mut hw, 0x6000, 1 << 3 | 1 << 4);
    assert!(!hw.external_interrupt());
}

#[test]
fn di_disc_id_and_errors() {
    let d = test_disc(0x10000);
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d.clone()))), None);
    mmio_w32(&mut hw, 0x6008, 0xA800_0040);
    mmio_w32(&mut hw, 0x6014, 0x2000);
    mmio_w32(&mut hw, 0x6018, 0x20);
    mmio_w32(&mut hw, 0x601C, 3);
    let due = hw.di.due.unwrap();
    hw.update(due);
    assert_eq!(hw.ram[0x2000..0x2020], d[0..0x20]);
    // a read past the end: the error interrupt, then RequestError says why
    mmio_w32(&mut hw, 0x6000, 1 << 1); // DEINTMASK
    mmio_w32(&mut hw, 0x6008, 0xA800_0000);
    mmio_w32(&mut hw, 0x600C, 0x1000_0000);
    mmio_w32(&mut hw, 0x6010, 0x20);
    mmio_w32(&mut hw, 0x6018, 0x20);
    mmio_w32(&mut hw, 0x601C, 3);
    let due = hw.di.due.unwrap();
    hw.update(due);
    assert_eq!(mmio_r32(&mut hw, 0x6000) & 1 << 2, 1 << 2);
    mmio_w32(&mut hw, 0x6008, 0xE000_0000);
    mmio_w32(&mut hw, 0x601C, 1);
    let due = hw.di.due.unwrap();
    hw.update(due);
    assert_eq!(mmio_r32(&mut hw, 0x6020) & 0xFF_FFFF, 0x05_2100);
}

// ---- VI ----

#[test]
fn vi_makes_59_94_fields_a_second_and_its_display_interrupts() {
    let mut hw = Hw::new(None, None);
    hw.update(0);
    let per_field = hw.vi.cycles_per_half_line() * 525;
    assert_eq!(hw.vi.cycles_per_half_line(), 36 * 429);
    let rate = CPU_CLOCK as f64 / per_field as f64;
    assert!((rate - 59.94).abs() < 0.01, "{rate}");
    // display interrupt 0 at line 263 (the preset); clear the preset's pending ones first
    hw.pi.mask = INT_VI;
    let mut first = None;
    let mut t = 0;
    while t < per_field * 2 {
        t += 1000;
        hw.update(t);
        let w = mmio_r32(&mut hw, 0x2030);
        if w & 0x8000_0000 != 0 {
            assert!(hw.external_interrupt());
            first.get_or_insert(t);
            // ack: write the status bit clear
            mmio_w32(&mut hw, 0x2030, w & !0x8000_0000);
            assert!(!hw.vi.irq() || mmio_r32(&mut hw, 0x2034) & 0x8000_0000 != 0);
        }
        let w1 = mmio_r32(&mut hw, 0x2034);
        if w1 & 0x8000_0000 != 0 { mmio_w32(&mut hw, 0x2034, w1 & !0x8000_0000); }
    }
    let at = first.expect("display interrupt 0 fired");
    // HCT 430 is past the half line (429): the second half of line 263
    let expect = 524 * hw.vi.cycles_per_half_line();
    assert!(at >= expect && at < expect + 1000, "at {at}, expected {expect}");
    assert!(hw.vi.fields >= 2);
}

#[test]
fn vi_vpos_counts_lines() {
    let mut hw = Hw::new(None, None);
    let hl = hw.vi.cycles_per_half_line();
    hw.update(hl * 20 + 1);
    assert_eq!(mmio_r16(&mut hw, 0x202C), 11);
}

// ---- EXI ----

fn exi_imm(hw: &mut Hw, data: u32, write: bool) -> u32 {
    mmio_w32(hw, 0x6800 + 0x10, data);
    mmio_w32(hw, 0x6800 + 0x0C, 1 | (write as u32) << 2 | 3 << 4);
    mmio_r32(hw, 0x6800 + 0x10)
}

fn ipl_select(hw: &mut Hw, on: bool) { mmio_w32(hw, 0x6800, if on { 2 << 7 | 3 << 4 } else { 0 }); }

#[test]
fn exi_ipl_sram_starts_with_the_clock_and_has_good_checksums() {
    let mut hw = Hw::new(None, None);
    // (the clock is latched into the SRAM when a command comes in)
    hw.exi.ipl.rtc_base += 1000;
    ipl_select(&mut hw, true);
    exi_imm(&mut hw, 0x2000_0000, true); // read SRAM
    let rtc = exi_imm(&mut hw, 0, false);
    let sums = exi_imm(&mut hw, 0, false);
    ipl_select(&mut hw, false);
    assert_eq!(rtc, hw.exi.ipl.rtc());
    assert!(rtc > 26 * 365 * 86400, "seconds since 2000");
    let s = &hw.exi.ipl.sram;
    let (mut c, mut ci) = (0u16, 0u16);
    for k in (0x10..0x18).step_by(2) { let v = u16::from_be_bytes([s[k], s[k + 1]]); c = c.wrapping_add(v); ci = ci.wrapping_add(!v); }
    assert_eq!(sums, (c as u32) << 16 | ci as u32);
    assert_eq!(s[0x17], 0x2C);
    // the transfer-complete interrupt, masked by TCINTMASK
    assert_ne!(mmio_r32(&mut hw, 0x6800) & 1 << 3, 0);
}

#[test]
fn exi_ipl_sram_writes_and_the_uart() {
    let mut hw = Hw::new(None, None);
    ipl_select(&mut hw, true);
    exi_imm(&mut hw, 0x8000_0000 | 0x80_0004 << 6, true); // write SRAM from byte 4
    exi_imm(&mut hw, 0x1234_5678, true);
    ipl_select(&mut hw, false);
    assert_eq!(hw.exi.ipl.sram[4..8], [0x12, 0x34, 0x56, 0x78]);
    ipl_select(&mut hw, true);
    exi_imm(&mut hw, 0x8000_0000 | 0x80_0400 << 6, true);
    // (one byte per transfer, as OSReport sends them: length 1)
    for b in *b"Hi!" {
        mmio_w32(&mut hw, 0x6810, (b as u32) << 24);
        mmio_w32(&mut hw, 0x680C, 1 | 1 << 2);
    }
    assert_eq!(hw.exi.ipl.uart, "Hi!");
    mmio_w32(&mut hw, 0x6810, (b'\n' as u32) << 24);
    mmio_w32(&mut hw, 0x680C, 1 | 1 << 2);
    assert_eq!(hw.exi.ipl.uart, "");
    ipl_select(&mut hw, false);
}

#[test]
fn exi_reads_the_ipl_rom_by_dma_and_empty_slots_float_high() {
    let rom: Vec<u8> = (0..IPL_SIZE).map(|i| (i * 7) as u8).collect();
    let mut hw = Hw::new(None, Some(rom.clone()));
    ipl_select(&mut hw, true);
    exi_imm(&mut hw, 0x1B_0000 << 6, true);
    mmio_w32(&mut hw, 0x6804, 0x3000);
    mmio_w32(&mut hw, 0x6808, 0x40);
    mmio_w32(&mut hw, 0x680C, 1 | 2);
    ipl_select(&mut hw, false);
    assert_eq!(hw.ram[0x3000..0x3040], rom[0x1B_0000..0x1B_0040]);
    // channel 1 (memory card slot B): nothing there
    mmio_w32(&mut hw, 0x6814, 1 << 7);
    mmio_w32(&mut hw, 0x6814 + 0x0C, 1 | 3 << 4);
    assert_eq!(mmio_r32(&mut hw, 0x6814 + 0x10), 0xFFFF_FFFF);
    assert_eq!(mmio_r32(&mut hw, 0x6814) & 1 << 12, 0, "no card");
}

#[test]
fn the_ipl_descrambles_like_dolphin() {
    // descrambling twice gets the original back; the fonts (after 1AFF00) are untouched
    let rom: Vec<u8> = (0..IPL_SIZE).map(|i| (i * 13 + 5) as u8).collect();
    let once = descramble_ipl(&rom);
    assert_ne!(once[0x100..0x200], rom[0x100..0x200]);
    assert_eq!(once[..0x100], rom[..0x100]);
    assert_eq!(once[0x1A_FF00..], rom[0x1A_FF00..]);
    assert_eq!(descramble_ipl(&once), rom);
    // FNV-1a of the same ROM through Dolphin's own Descrambler (/tmp/gc/desc)
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in once { h ^= b as u64; h = h.wrapping_mul(0x100_0000_01b3); }
    assert_eq!(h, 0x863a_18c1_40fd_b447);
    // the stream's first bytes (zeros in, so the key itself)
    let key = descramble_ipl(&vec![0u8; IPL_SIZE]);
    assert_ne!(key[0x100..0x104], [0, 0, 0, 0]);
}

// ---- SI ----

#[test]
fn si_polls_pads_on_the_vi_lines() {
    let mut hw = Hw::new(None, None);
    hw.si.pads[0] = PadState { buttons: PAD_A | PAD_START, stick: (0x90, 0x70), cstick: (0x80, 0x80), triggers: (0, 0xFF) };
    mmio_w32(&mut hw, 0x6400, 0x0040_0300); // poll command, mode 3
    mmio_w32(&mut hw, 0x6430, 7 << 16 | 0x80); // X = 7 lines, port 1 enabled
    hw.update(hw.vi.cycles_per_half_line() * 30);
    assert_ne!(mmio_r32(&mut hw, 0x6438) & 1 << 29, 0, "new data");
    let hi = mmio_r32(&mut hw, 0x6404);
    assert_eq!(hi, ((PAD_A | PAD_START | 0x80) as u32) << 16 | 0x90 << 8 | 0x70);
    let lo = mmio_r32(&mut hw, 0x6408);
    assert_eq!(lo, 0xFF | 0x80 << 16 | 0x80 << 24, "mode 3: R, L, C stick");
    assert_eq!(mmio_r32(&mut hw, 0x6438) & 1 << 29, 0, "reading clears it");
    // port 2 isn't enabled
    assert_eq!(mmio_r32(&mut hw, 0x6410), 0);
}

#[test]
fn si_direct_commands_answer_with_the_pad_id() {
    let mut hw = Hw::new(None, None);
    mmio_w32(&mut hw, 0x6480, 0x0000_0000);
    mmio_w32(&mut hw, 0x6434, 1 | 0 << 1 | 1 << 16 | 3 << 8);
    assert_eq!(mmio_r32(&mut hw, 0x6480) >> 8, 0x09_0000);
    assert_ne!(mmio_r32(&mut hw, 0x6434) & 1 << 31, 0);
    // port 3: nothing there
    mmio_w32(&mut hw, 0x6434, 1 << 31 | 1 | 2 << 1);
    assert_ne!(mmio_r32(&mut hw, 0x6434) & 1 << 29, 0, "COMERR");
}

// ---- the FIFO, CP and PE ----

/// CP FIFO 0x10000-0x11FE0 (end = its last block), linked to the gather pipe
fn fifo_setup(hw: &mut Hw) {
    for (o, v) in [(0x20u32, 0x0000u16), (0x22, 0x0001), (0x24, 0x1FE0), (0x26, 0x0001), (0x34, 0), (0x36, 1), (0x38, 0), (0x3A, 1)] {
        mmio_w16(hw, o, v);
    }
    mmio_w32(hw, 0x300C, 0x10000);
    mmio_w32(hw, 0x3010, 0x11FE0);
    mmio_w32(hw, 0x3014, 0x10000);
    mmio_w16(hw, 0x1000 + 0x0A, 3); // PE token / finish interrupts on
    mmio_w16(hw, 0x02, 0x11); // read + link
    hw.pi.mask = INT_PE_FINISH | INT_PE_TOKEN;
}

fn gp_bytes(hw: &mut Hw, bytes: &[u8]) { for &b in bytes { hw.write8(0xCC00_8000, b); } }

#[test]
fn the_gather_pipe_feeds_the_fifo_and_pe_finish_interrupts() {
    let mut hw = Hw::new(None, None);
    fifo_setup(&mut hw);
    // BP 45 (draw done), 31 bytes: nothing goes until 32
    gp_bytes(&mut hw, &[0x61, 0x45, 0, 0, 2]);
    gp_bytes(&mut hw, &[0; 26]);
    assert_eq!(hw.gpu.draw_done, 0);
    gp_bytes(&mut hw, &[0]);
    assert_eq!(hw.gpu.draw_done, 1);
    assert_eq!(hw.ram[0x10000..0x10005], [0x61, 0x45, 0, 0, 2]);
    assert_eq!(mmio_r32(&mut hw, 0x3014), 0x10020);
    assert!(hw.external_interrupt());
    assert_ne!(hw.pi.cause & INT_PE_FINISH, 0);
    // ack in PE_CTRL
    mmio_w16(&mut hw, 0x100A, 3 | 8);
    assert_eq!(hw.pi.cause & INT_PE_FINISH, 0);
    // a token with its interrupt (48), written as words
    for w in [0x6148_00BEu32, 0xEF00_0000, 0, 0, 0, 0, 0, 0] { hw.write32(0xCC00_8000, w); }
    assert_eq!(mmio_r16(&mut hw, 0x100E), 0xBEEF);
    assert_ne!(hw.pi.cause & INT_PE_TOKEN, 0);
    // the CP's pointers caught up
    assert_eq!(hw.gpu.fifo_rptr, hw.gpu.fifo_wptr);
    assert_eq!(mmio_r16(&mut hw, 0x30), 0, "nothing between them");
}

#[test]
fn commands_split_across_bursts_and_primitives_are_sized_by_the_vertex_format() {
    let mut hw = Hw::new(None, None);
    fifo_setup(&mut hw);
    let mut c = Vec::new();
    // VCD: position and colour 0 direct; VAT 0: xyz f32, colour RGBA8888
    c.extend([0x08, 0x50]); c.extend((1u32 << 9 | 1 << 13).to_be_bytes());
    c.extend([0x08, 0x70]); c.extend((1u32 | 4 << 1 | 1 << 13 | 5 << 14).to_be_bytes());
    // an XF write of 2 words
    c.push(0x10); c.extend(0x0001_1000u32.to_be_bytes()); c.extend(7u32.to_be_bytes()); c.extend(9u32.to_be_bytes());
    // triangles, VAT 0, 3 vertices of 16 bytes; bytes that look like BP 45 inside
    c.extend([0x90, 0, 3]);
    for _ in 0..3 { c.extend([0x61, 0x45, 0, 0, 0, 0, 0, 0, 0x61, 0x45, 0, 0, 0, 0, 0, 0]); }
    c.extend([0x61, 0x45, 0, 0, 1]);
    while c.len() % 32 != 0 { c.push(0); }
    gp_bytes(&mut hw, &c);
    assert_eq!(hw.gpu.vertex_size(0), 16);
    assert_eq!(hw.gpu.primitives, 1);
    assert_eq!(hw.gpu.vertices, 3);
    assert_eq!(hw.gpu.draw_done, 1, "only the real BP 45");
    assert_eq!(hw.gpu.xf_regs[0..2], [7, 9]);
    assert_eq!(hw.gpu.unknown_opcodes, 0);
}

#[test]
fn display_lists_run_from_ram() {
    let mut hw = Hw::new(None, None);
    fifo_setup(&mut hw);
    let list = [0x61u8, 0x48, 0, 0x12, 0x34, 0x61, 0x45, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    hw.ram[0x20000..0x20010].copy_from_slice(&list);
    let mut c = vec![0x40];
    c.extend(0x8002_0000u32.to_be_bytes());
    c.extend(0x10u32.to_be_bytes());
    c.resize(32, 0);
    gp_bytes(&mut hw, &c);
    assert_eq!(hw.gpu.pe_read16(0x0E), 0x1234);
    assert_eq!(hw.gpu.draw_done, 1);
}

#[test]
fn vertex_sizes() {
    let mut g = gpu::Gpu::new();
    // position index8 (1), normal direct s16 x3 (6), tex0 index16 (2), tex1 direct st f32 (8),
    // a position matrix index (1) and 2 texture matrix indices (2)
    g.cp_regs[0x50] = 1 | 0b11 << 1 | 2 << 9 | 1 << 11;
    g.cp_regs[0x60] = 3 | 1 << 2;
    g.cp_regs[0x70] = 3 << 10;
    g.cp_regs[0x80] = 1 | 4 << 1;
    assert_eq!(g.vertex_size(0), 1 + 2 + 1 + 6 + 2 + 8);
    // NBT, indexed, "index 3": three indices
    let mut g = gpu::Gpu::new();
    g.cp_regs[0x51] = 2 << 9 | 3 << 11;
    g.cp_regs[0x71] = 1 << 9 | 1 << 31;
    let mut g2 = gpu::Gpu::new();
    g2.cp_regs = g.cp_regs;
    g2.cp_regs[0x50] = g.cp_regs[0x51];
    g2.cp_regs[0x70] = g.cp_regs[0x71];
    assert_eq!(g2.vertex_size(0), 1 + 6);
    g2.cp_regs[0x70] &= !(1 << 31);
    assert_eq!(g2.vertex_size(0), 1 + 2);
    // colours: 565, 888, 6666
    for (fmt, n) in [(0, 2), (1, 3), (2, 4), (3, 2), (4, 3), (5, 4)] {
        let mut g = gpu::Gpu::new();
        g.cp_regs[0x50] = 1 << 15;
        g.cp_regs[0x70] = fmt << 18;
        assert_eq!(g.vertex_size(0), n, "colour 1 format {fmt}");
    }
    // xy and xyz positions
    for (cnt, n) in [(0, 8), (1, 12)] {
        let mut g = gpu::Gpu::new();
        g.cp_regs[0x50] = 1 << 9;
        g.cp_regs[0x70] = cnt | 4 << 1;
        assert_eq!(g.vertex_size(0), n);
    }
    // texture 7 from VAT C
    let mut g = gpu::Gpu::new();
    g.cp_regs[0x60] = 1 << 14;
    g.cp_regs[0x90] = 1 << 23 | 2 << 24;
    assert_eq!(g.vertex_size(0), 4);
}

// ---- DSP / ARAM / AI ----

#[test]
fn the_dsp_says_hello_after_a_reset() {
    let mut hw = Hw::new(None, None);
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0);
    mmio_w16(&mut hw, 0x500A, 1);
    assert_eq!(mmio_r16(&mut hw, 0x500A) & 1, 0, "reset done");
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0x8071);
    assert_eq!(mmio_r16(&mut hw, 0x5006), 0xFEED);
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0, "taken");
    mmio_w32(&mut hw, 0x5000, 0x8000_1234);
    assert_eq!(mmio_r16(&mut hw, 0x5000) & 0x8000, 0, "the mailbox is free again");
}

#[test]
fn aram_dma_both_ways_with_a_delayed_interrupt() {
    let mut hw = Hw::new(None, None);
    hw.pi.mask = INT_DSP;
    mmio_w16(&mut hw, 0x500A, 1 << 6); // ARAM interrupt mask
    for i in 0..0x400 { hw.ram[0x4000 + i] = i as u8; }
    mmio_w32(&mut hw, 0x5020, 0x4000);
    mmio_w32(&mut hw, 0x5024, 0x10_0000);
    mmio_w32(&mut hw, 0x5028, 0x400);
    assert_eq!(hw.dsp.aram[0x10_0000..0x10_0400], hw.ram[0x4000..0x4400]);
    assert_eq!(hw.dsp.aram[0x10_0005], 5);
    assert!(!hw.external_interrupt());
    assert_ne!(mmio_r16(&mut hw, 0x500A) & 1 << 9, 0, "DMA busy");
    let due = hw.dsp.aram_due();
    assert_eq!(due, 0x400 / 32 * 246);
    hw.update(due);
    assert!(hw.external_interrupt());
    assert_eq!(mmio_r16(&mut hw, 0x500A) & 1 << 9, 0);
    mmio_w16(&mut hw, 0x500A, 1 << 6 | 1 << 5);
    assert!(!hw.external_interrupt());
    // back to RAM
    mmio_w32(&mut hw, 0x5020, 0x8000);
    mmio_w32(&mut hw, 0x5024, 0x10_0100);
    mmio_w32(&mut hw, 0x5028, 0x8000_0020);
    assert_eq!(hw.ram[0x8000..0x8020], hw.ram[0x4100..0x4120]);
    assert_eq!(hw.ram[0x8001], 1);
}

#[test]
fn audio_dma_plays_its_blocks_then_interrupts() {
    let mut hw = Hw::new(None, None);
    hw.pi.mask = INT_DSP;
    mmio_w16(&mut hw, 0x500A, 1 << 4); // AID mask
    // a 32-byte block: 8 stereo samples, left 0x4000 right -0x4000
    for k in 0..16 { let v: i16 = if k % 2 == 0 { 0x4000 } else { -0x4000 }; hw.ram[0x6000 + 2 * k..0x6002 + 2 * k].copy_from_slice(&v.to_be_bytes()); }
    hw.ram.copy_within(0x6000..0x6020, 0x6020);
    mmio_w32(&mut hw, 0x6C00, 1 << 6); // 32 kHz DMA
    mmio_w32(&mut hw, 0x5030, 0x6000);
    mmio_w16(&mut hw, 0x5036, 0x8000 | 2);
    let block = CPU_CLOCK * 8 / 32_000;
    hw.update(block);
    assert!(!hw.external_interrupt());
    hw.update(block * 2);
    assert!(hw.external_interrupt(), "both blocks played");
    // 16 samples at 32 kHz are 24 at 48 kHz
    assert_eq!(hw.ai.out.len(), 48);
    assert_eq!(hw.ai.out[0], 0.5);
    assert_eq!(hw.ai.out[1], -0.5);
    // it starts over
    assert_eq!(mmio_r16(&mut hw, 0x503A), 2);
    mmio_w16(&mut hw, 0x5036, 0);
    assert!(hw.dsp.audio_due.is_none());
}

#[test]
fn ai_sample_counter_interrupts_at_aiit() {
    let mut hw = Hw::new(None, None);
    hw.pi.mask = INT_AI;
    mmio_w32(&mut hw, 0x6C0C, 100);
    mmio_w32(&mut hw, 0x6C00, 1 | 1 << 2 | 1 << 5); // play, mask, reset the count (32 kHz)
    let per = CPU_CLOCK / 32_000;
    hw.update(per * 50);
    assert_eq!(mmio_r32(&mut hw, 0x6C08), 50);
    assert!(!hw.external_interrupt());
    assert!(hw.next_event <= per * 100);
    hw.update(per * 100);
    assert!(hw.external_interrupt());
    mmio_w32(&mut hw, 0x6C00, 1 | 1 << 2 | 1 << 3);
    assert!(!hw.external_interrupt());
    // SCRESET zeroes the count
    mmio_w32(&mut hw, 0x6C00, 1 | 1 << 2 | 1 << 5);
    assert_eq!(mmio_r32(&mut hw, 0x6C08), 0);
    mmio_w32(&mut hw, 0x6C08, 100);
    // stopped: no counting
    mmio_w32(&mut hw, 0x6C00, 0);
    hw.update(per * 300);
    assert_eq!(mmio_r32(&mut hw, 0x6C08), 100);
}

// ---- boot ----

fn lis(d: u32, imm: u32) -> u32 { 0x3C00_0000 | d << 21 | imm }
fn ori(a: u32, s: u32, imm: u32) -> u32 { 0x6000_0000 | s << 21 | a << 16 | imm }
fn stw(s: u32, d: u32, a: u32) -> u32 { 0x9000_0000 | s << 21 | a << 16 | d }
fn lwz(d: u32, off: u32, a: u32) -> u32 { 0x8000_0000 | d << 21 | a << 16 | off }
fn li(d: u32, imm: u32) -> u32 { 0x3800_0000 | d << 21 | imm }
const BLR: u32 = 0x4E80_0020;

/// An apploader: init calls the report function; main asks for one read (disc 8000, 0x40
/// bytes, to 80004000) then says it's done; close returns 80004000
fn apploader() -> Vec<u8> {
    let mut code = vec![0u32; 0x520 / 4];
    let mut put = |at: usize, words: &[u32]| for (k, w) in words.iter().enumerate() { code[at / 4 + k] = *w; };
    put(0x000, &[lis(6, 0x8120), ori(6, 6, 0x100), stw(6, 0, 3), lis(6, 0x8120), ori(6, 6, 0x200), stw(6, 0, 4), lis(6, 0x8120), ori(6, 6, 0x300), stw(6, 0, 5), BLR]);
    put(0x100, &[0x7FE8_02A6, 0x7C69_03A6, lis(3, 0x8120), ori(3, 3, 0x400), li(4, 42), 0x4E80_0421, 0x7FE8_03A6, BLR]);
    put(0x200, &[
        lis(7, 0x8120), lwz(8, 0x500, 7), 0x2C08_0000, 0x4082_0034, // cmpwi r8,0; bne +0x34
        li(8, 1), stw(8, 0x500, 7),
        lis(6, 0x8000), ori(6, 6, 0x4000), stw(6, 0, 3),
        li(6, 0x40), stw(6, 0, 4),
        li(6, 0), ori(6, 6, 0x8000), stw(6, 0, 5),
        li(3, 1), BLR,
        li(3, 0), BLR,
    ]);
    put(0x300, &[lis(3, 0x8000), ori(3, 3, 0x4000), BLR]);
    let mut b: Vec<u8> = code.iter().flat_map(|w| w.to_be_bytes()).collect();
    b[0x400..0x406].copy_from_slice(b"n=%d\n\0");
    b
}

fn boot_disc_image(id: &[u8; 6]) -> Vec<u8> {
    let mut d = test_disc(0x10000);
    d[0..6].copy_from_slice(id);
    let a = apploader();
    d[0x2440..0x244A].copy_from_slice(b"2026/12/23");
    d[0x2450..0x2454].copy_from_slice(&0x8120_0000u32.to_be_bytes());
    d[0x2454..0x2458].copy_from_slice(&(a.len() as u32).to_be_bytes());
    d[0x2458..0x245C].copy_from_slice(&0u32.to_be_bytes());
    d[0x2460..0x2460 + a.len()].copy_from_slice(&a);
    d
}

#[test]
fn the_apploader_runs_and_hands_over_the_entry_point() {
    let d = boot_disc_image(b"GTSE01");
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d.clone()))), None);
    let mut cpu = Gekko::new();
    let entry = boot::boot_disc(&mut cpu, &mut hw).unwrap();
    assert_eq!(entry, 0x8000_4000);
    assert_eq!(hw.ram[0x4000..0x4040], d[0x8000..0x8040], "the apploader's read");
    assert_eq!(hw.ram[0..0x20], d[0..0x20], "the disc ID");
    assert_eq!(hw.ram32(0x20), 0x0D15_EA5E);
    assert_eq!(hw.ram32(0x28), 24 << 20);
    assert_eq!(hw.ram32(0xCC), 0, "NTSC");
    assert_eq!(hw.ram32(0xFC), 486_000_000);
    assert_eq!(hw.ram32(0x300), 0x4C00_0064);
    assert_eq!(cpu.gpr[1], 0x8156_6550);
    assert_eq!(cpu.gpr[13], 0x8146_5320);
    assert_eq!(cpu.spr[crate::common::cpu::gekko::SPR_HID0], 0x0011_C464);
    // the report function was called (and returned through the blr put there)
    assert_eq!(hw.ram32(0x0130_0000), BLR);
    assert_eq!(hw.apploader_log, ["n=42"]);
}

#[test]
fn pal_discs_get_pal_globals() {
    let d = boot_disc_image(b"GTSP01");
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d))), None);
    let mut cpu = Gekko::new();
    boot::boot_disc(&mut cpu, &mut hw).unwrap();
    assert_eq!(hw.ram32(0xCC), 1);
    assert_eq!(cpu.gpr[1], 0x815E_DCA8);
    assert!(boot::is_pal("GTSP01") && !boot::is_pal("GTSE01") && !boot::is_pal("GTSJ01"));
}

#[test]
fn a_broken_apploader_is_reported_not_hung() {
    let mut d = boot_disc_image(b"GTSE01");
    // entry: a branch to itself
    d[0x2460..0x2464].copy_from_slice(&0x4800_0000u32.to_be_bytes());
    d[0x2454..0x2458].copy_from_slice(&0x10_0001u32.to_be_bytes());
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d))), None);
    assert!(boot::boot_disc(&mut Gekko::new(), &mut hw).is_err(), "too big");
}

#[test]
fn printf_formats() {
    let hw = Hw::new(None, None);
    let mut cpu = Gekko::new();
    cpu.gpr[4] = 42;
    cpu.gpr[5] = 0xBEEF;
    cpu.gpr[6] = -3i32 as u32;
    cpu.gpr[7] = b'Z' as u32;
    assert_eq!(boot::printf(&cpu, &hw, "a %d b %08X c %d %c %%", 4), "a 42 b 0000BEEF c -3 Z %");
}

fn test_dol(code: &[u32]) -> Vec<u8> {
    let mut d = vec![0u8; 0x100];
    d[0..4].copy_from_slice(&0x100u32.to_be_bytes());
    d[0x48..0x4C].copy_from_slice(&0x8000_3100u32.to_be_bytes());
    d[0x90..0x94].copy_from_slice(&((code.len() * 4) as u32).to_be_bytes());
    // data section 0 and BSS
    d[0x1C..0x20].copy_from_slice(&((0x100 + code.len() * 4) as u32).to_be_bytes());
    d[0x64..0x68].copy_from_slice(&0x8000_5000u32.to_be_bytes());
    d[0xAC..0xB0].copy_from_slice(&4u32.to_be_bytes());
    d[0xD8..0xDC].copy_from_slice(&0x8000_6000u32.to_be_bytes());
    d[0xDC..0xE0].copy_from_slice(&0x100u32.to_be_bytes());
    d[0xE0..0xE4].copy_from_slice(&0x8000_3100u32.to_be_bytes());
    for w in code { d.extend(w.to_be_bytes()); }
    d.extend(0xCAFE_F00Du32.to_be_bytes());
    d
}

#[test]
fn a_dol_loads_and_runs_frames() {
    // r3 = 0; loop: r3 += 1; b loop
    let dol = test_dol(&[li(3, 0), 0x3863_0001, 0x4BFF_FFFC]);
    assert!(is_executable(&dol));
    assert!(!is_executable(&dol[..0x80]));
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    let mut h = Hw::new(None, None);
    h.ram[0x6000..0x6100].fill(0xAA);
    assert_eq!(boot::load_dol(&mut h, &dol).unwrap(), 0x8000_3100);
    assert_eq!(h.ram[0x6000..0x6100], [0u8; 0x100], "BSS cleared");
    assert_eq!(h.ram32(0x5000), 0xCAFE_F00D);
    let before = sys.cpu.cycles;
    sys.run_frame(0);
    sys.run_frame(0);
    let per_field = sys.hw.vi.cycles_per_half_line() * 525;
    let ran = sys.cpu.cycles - before;
    assert!(ran >= per_field && ran <= per_field * 5 / 2, "about two fields: {ran}");
    assert!(sys.cpu.gpr[3] > 1000);
    assert!((0x8000_3104..=0x8000_3108).contains(&sys.cpu.pc));
    assert_eq!(sys.framebuffer().len(), OUT_W * OUT_H * 4);
}

#[test]
fn an_elf_loads_its_segments() {
    let mut e = vec![0u8; 0x100];
    e[0..4].copy_from_slice(b"\x7FELF");
    e[4] = 1; e[5] = 2; e[6] = 1;
    e[0x12..0x14].copy_from_slice(&0x14u16.to_be_bytes());
    e[24..28].copy_from_slice(&0x8000_4000u32.to_be_bytes());
    e[28..32].copy_from_slice(&0x34u32.to_be_bytes());
    e[42..44].copy_from_slice(&32u16.to_be_bytes());
    e[44..46].copy_from_slice(&1u16.to_be_bytes());
    let p = 0x34;
    e[p..p + 4].copy_from_slice(&1u32.to_be_bytes());
    e[p + 4..p + 8].copy_from_slice(&0x80u32.to_be_bytes());
    e[p + 8..p + 12].copy_from_slice(&0x8000_4000u32.to_be_bytes());
    e[p + 16..p + 20].copy_from_slice(&8u32.to_be_bytes());
    e[p + 20..p + 24].copy_from_slice(&0x20u32.to_be_bytes());
    e[0x80..0x88].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    assert!(is_executable(&e));
    let mut hw = Hw::new(None, None);
    hw.ram[0x4000..0x4020].fill(0xFF);
    assert_eq!(boot::load_elf(&mut hw, &e).unwrap(), 0x8000_4000);
    assert_eq!(hw.ram[0x4000..0x4008], [1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(hw.ram[0x4008..0x4020], [0u8; 0x18]);
    // a little-endian (PS2) ELF isn't one
    e[5] = 1;
    assert!(!is_executable(&e));
}

#[test]
fn discs_boot_through_from_rom_and_are_detected() {
    let d = boot_disc_image(b"GTSE01");
    let p = temp_file("boot.iso", &d);
    let mut blob = crate::segacd::PATH_MAGIC.to_vec();
    blob.extend(p.to_string_lossy().as_bytes());
    let g = crate::common::rom_detect::detect(&blob, &p.to_string_lossy());
    assert_eq!(g.first().map(|g| g.system), Some("gc"), "{g:?}");
    let mut sys = GcSystem::from_rom(&blob, "boot.iso", &[]).unwrap();
    assert_eq!(sys.cpu.pc, 0x8000_4000);
    assert_eq!(sys.save_filename(), "boot");
    sys.set_analog(0, [0xFF, 0x00, 0x80, 0x80]);
    sys.set_input(0);
    assert_eq!(sys.hw.si.pads[0].stick, (0xFF, 0xFF), "up is 255 on a GameCube");
}

#[test]
fn pads_map_the_frontends_buttons() {
    let p = pad::Pad { a: true, z: true, l: true, start: true, up: true, ..Default::default() };
    let s = gc_pad(&p, None);
    assert_eq!(s.buttons, PAD_A | PAD_Z | PAD_L | PAD_START | PAD_UP);
    assert_eq!(s.triggers, (0xFF, 0));
    assert_eq!(s.stick, (0x80, 0xE0), "the d-pad drives the stick without one");
}
