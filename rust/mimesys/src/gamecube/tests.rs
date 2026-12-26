//! GameCube stage 2: disc formats, the devices on the bus, the gather pipe / FIFO / PE
//! path and the HLE boot of a small hand-assembled apploader.

use super::disc::{self, hash, DiscImage, Lfg, Plain};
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

/// PE's token once the GPU latency has passed
fn pe_token_later(hw: &mut Hw) -> u16 {
    hw.now += gpu::PE_LATENCY;
    mmio_r16(hw, 0x100E)
}

#[test]
fn the_gather_pipe_feeds_the_fifo_and_pe_finish_interrupts() {
    let mut hw = Hw::new(None, None);
    fifo_setup(&mut hw);
    // BP 45 (draw done), 31 bytes: nothing goes until 32
    gp_bytes(&mut hw, &[0x61, 0x45, 0, 0, 2]);
    gp_bytes(&mut hw, &[0; 26]);
    assert_eq!(hw.gpu.draw_done, 0);
    hw.now = 5000;
    gp_bytes(&mut hw, &[0]);
    assert_eq!(hw.gpu.draw_done, 1);
    assert_eq!(hw.ram[0x10000..0x10005], [0x61, 0x45, 0, 0, 2]);
    assert_eq!(mmio_r32(&mut hw, 0x3014), 0x10020);
    // (what's past 32 bytes stays in the pipe for the next burst)
    hw.gather_pipe(&[1, 2, 3, 4]);
    for k in 0..4u8 { hw.gather_pipe(&[0, 0, 0, 0, 0, 0, 0, 0x40 | k]); }
    assert_eq!(mmio_r32(&mut hw, 0x3014), 0x10040);
    hw.gather_pipe(&[0; 28]);
    assert_eq!(hw.ram[0x1003C..0x10044], [0, 0, 0, 0, 0, 0, 0, 0x43]);
    // PE raises it a short GPU latency later (the CPU runs on meanwhile), and the bus is
    // woken then. Short: Eternal Darkness's setup does GXSetDrawDone on an idle GPU and
    // installs its draw-done callback a few thousand cycles later; the finish must come
    // first (frame ends wait for their drawing instead: busy_until)
    assert!((50..=1_000).contains(&gpu::PE_LATENCY));
    assert!(!hw.external_interrupt(), "not yet");
    assert_eq!(mmio_r16(&mut hw, 0x100A) & 8, 0);
    assert!(hw.next_event <= hw.now + gpu::PE_LATENCY);
    hw.update(hw.now);
    assert!(hw.next_event <= hw.now + gpu::PE_LATENCY, "kept after an update");
    hw.now += gpu::PE_LATENCY - 1;
    assert_eq!(hw.gpu.pe_due(), Some(hw.now + 1), "due from the time of the read");
    hw.sync_irqs();
    assert!(!hw.external_interrupt(), "one cycle short");
    hw.now += 1;
    hw.sync_irqs();
    assert!(hw.external_interrupt());
    assert_ne!(hw.pi.cause & INT_PE_FINISH, 0);
    // ack in PE_CTRL
    mmio_w16(&mut hw, 0x100A, 3 | 8);
    assert_eq!(hw.pi.cause & INT_PE_FINISH, 0);
    // a token with its interrupt (48), written as words
    for w in [0x6148_00BEu32, 0xEF00_0000, 0, 0, 0, 0, 0, 0] { hw.write32(0xCC00_8000, w); }
    assert_ne!(mmio_r16(&mut hw, 0x100E), 0xBEEF, "the token comes with the latency too");
    assert_eq!(pe_token_later(&mut hw), 0xBEEF);
    hw.sync_irqs();
    assert_ne!(hw.pi.cause & INT_PE_TOKEN, 0);
    // the CP's pointers caught up
    assert_eq!(hw.gpu.fifo_rptr, hw.gpu.fifo_wptr);
    // draw done and a token together (GXSetDrawDone then GXSetDrawSync): the SDK's token
    // handler acks with PE_CTRL = (PE_CTRL & ~4) | 4, and the finish must stay pending
    mmio_w16(&mut hw, 0x100A, 3 | 4);
    for w in [0x6145_0000u32, 0x0200_0000, 0, 0, 0, 0, 0, 0, 0x6148_00CA, 0xFE00_0000, 0, 0, 0, 0, 0, 0] { hw.write32(0xCC00_8000, w); }
    hw.now += gpu::PE_LATENCY;
    hw.sync_irqs();
    assert_eq!(hw.pi.cause & (INT_PE_FINISH | INT_PE_TOKEN), INT_PE_FINISH | INT_PE_TOKEN);
    let ctrl = mmio_r16(&mut hw, 0x100A);
    assert_eq!(ctrl, 3, "the pending bits read 0");
    mmio_w16(&mut hw, 0x100A, (ctrl & !4) | 4);
    assert_eq!(hw.pi.cause & (INT_PE_FINISH | INT_PE_TOKEN), INT_PE_FINISH, "only the token acked");
    let ctrl = mmio_r16(&mut hw, 0x100A);
    mmio_w16(&mut hw, 0x100A, (ctrl & !8) | 8);
    assert_eq!(hw.pi.cause & INT_PE_FINISH, 0);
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
    assert_eq!(hw.gpu.xf[0x1000..0x1002], [7, 9]);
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
    assert_eq!(pe_token_later(&mut hw), 0x1234);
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

/// Let the DSP run for a while (time passing, its slices handed out)
fn dsp_time(hw: &mut Hw, cycles: u64) {
    let end = hw.now + cycles;
    let t = hw.now;
    hw.update(t);
    while hw.now < end {
        hw.now = (hw.now + 100).min(end);
        if hw.now >= hw.next_event { let t = hw.now; hw.update(t); }
    }
}

/// A stand-in for the SDK's DSP init code (put at 81000000 for it): "si @DMBH, #8054;
/// si @DMBL, #4348; halt"
const INIT_CODE: [u16; 5] = [0x16FC, 0x8054, 0x16FD, 0x4348, 0x0021];

fn put_init_code(hw: &mut Hw) {
    for (k, w) in INIT_CODE.iter().enumerate() { hw.ram[0x0100_0000 + 2 * k..][..2].copy_from_slice(&w.to_be_bytes()); }
}

#[test]
fn the_dsp_says_hello_after_a_reset() {
    let mut hw = Hw::new(None, None);
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0);
    // (keeping Init set: clearing it would start the init code instead)
    mmio_w16(&mut hw, 0x500A, 0x801);
    assert_eq!(mmio_r16(&mut hw, 0x500A) & 1, 0, "reset done");
    // the boot ROM (Dolphin's free one) says it's ready
    dsp_time(&mut hw, 100_000);
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0x8071);
    assert_eq!(mmio_r16(&mut hw, 0x5006), 0xFEED);
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0x0071, "taken: the high half reads back without bit 15");
    // a halted DSP doesn't run
    mmio_w16(&mut hw, 0x500A, 0x805);
    dsp_time(&mut hw, 100_000);
    assert_eq!(mmio_r16(&mut hw, 0x5004) & 0x8000, 0);
    // the init code runs from 81000000 when Init is cleared, and its mail comes once the
    // DSP isn't halted
    put_init_code(&mut hw);
    mmio_w16(&mut hw, 0x500A, 0x004);
    assert_eq!(hw.dsp.core.pc, 0);
    assert_ne!(mmio_r16(&mut hw, 0x500A) & 0x400, 0, "InitCode reads set for a moment");
    dsp_time(&mut hw, 100_000);
    assert_eq!(mmio_r16(&mut hw, 0x500A) & 0x400, 0);
    assert_eq!(mmio_r16(&mut hw, 0x5004) & 0x8000, 0, "still halted");
    mmio_w16(&mut hw, 0x500A, 0);
    dsp_time(&mut hw, 100_000);
    assert_eq!(mmio_r16(&mut hw, 0x5004), 0x8054);
    assert_eq!(mmio_r16(&mut hw, 0x5006), 0x4348);
    assert_ne!(mmio_r16(&mut hw, 0x500A) & 4, 0, "the init code halts itself");
}

/// Polling a mailbox gives the DSP 72 cycles of its slice ahead of time (as Dolphin), so
/// a CPU spinning on the mail with no other time passing still sees it
#[test]
fn mailbox_polls_run_the_dsp_out_of_its_slice() {
    let mut hw = Hw::new(None, None);
    mmio_w16(&mut hw, 0x500A, 0x801);
    for _ in 0..10 { assert_eq!(mmio_r16(&mut hw, 0x5004) & 0x8000, 0, "no slice yet"); }
    let t = hw.dsp.next_slice;
    hw.update(t);
    let mut polls = 0;
    while mmio_r16(&mut hw, 0x5004) & 0x8000 == 0 {
        polls += 1;
        assert!(polls < 175, "12600 cycles of slice, 72 a poll");
    }
    assert_eq!(mmio_r16(&mut hw, 0x5006), 0xFEED);
    // (the slice is only spent ahead, never over)
    for _ in 0..1000 { mmio_r16(&mut hw, 0x5004); }
    assert!(hw.dsp.core.steps <= 12600 / 6, "{}", hw.dsp.core.steps);
}

/// The DSP runs a sixth of the CPU's clock: 2100 instructions a 12600-cycle slice
#[test]
fn the_dsp_runs_an_instruction_every_6_cpu_cycles() {
    let mut hw = Hw::new(None, None);
    // "jmp 0" as the init code: busy, never idle
    hw.ram[0x0100_0000..0x0100_0004].copy_from_slice(&[0x02, 0x9F, 0x00, 0x00]);
    mmio_w16(&mut hw, 0x500A, 0x800);
    mmio_w16(&mut hw, 0x500A, 0);
    let t0 = hw.dsp.next_slice;
    hw.update(t0);
    assert_eq!(hw.dsp.core.steps, 0, "a slice is handed out, then spent");
    hw.update(t0 + dsp::SLICE_CYCLES);
    assert_eq!(hw.dsp.core.steps, 2100);
    hw.update(t0 + 3 * dsp::SLICE_CYCLES);
    assert_eq!(hw.dsp.core.steps, 3 * 2100);
}

#[test]
fn mail_to_the_dsp_waits_until_it_reads_it() {
    let mut hw = Hw::new(None, None);
    mmio_w32(&mut hw, 0x5000, 0x8000_1234);
    assert_eq!(mmio_r16(&mut hw, 0x5000), 0x8000, "full until the DSP takes it");
    assert_eq!(hw.dsp.core.read_mailbox_low(dsp::core::MBOX_CPU), 0x1234);
    assert_eq!(mmio_r16(&mut hw, 0x5000), 0x0000);
}

#[test]
fn the_dsp_interrupts_the_cpu_through_dirq() {
    let mut hw = Hw::new(None, None);
    hw.pi.mask = INT_DSP;
    // "si @DIRQ, #1; halt" as the init code
    for (k, w) in [0x16FBu16, 0x0001, 0x0021].iter().enumerate() { hw.ram[0x0100_0000 + 2 * k..][..2].copy_from_slice(&w.to_be_bytes()); }
    mmio_w16(&mut hw, 0x500A, 1 << 8 | 0x800);
    mmio_w16(&mut hw, 0x500A, 1 << 8);
    dsp_time(&mut hw, 30_000);
    assert_ne!(mmio_r16(&mut hw, 0x500A) & 0x80, 0, "the DSP interrupt bit");
    assert!(hw.dsp.irq());
    mmio_w16(&mut hw, 0x500A, 1 << 8 | 0x80 | 4);
    assert!(!hw.dsp.irq(), "acknowledged");
}

#[test]
fn the_debug_report_lists_the_last_register_accesses() {
    let mut hw = Hw::new(None, None);
    for k in 0..20u32 { mmio_w32(&mut hw, 0x3004, k); }
    let v = mmio_r32(&mut hw, 0x3004);
    let lines = hw.mmio_trace_lines();
    assert_eq!(lines.len(), 16);
    assert_eq!(lines[0], "W CC003004 5");
    assert_eq!(lines[15], format!("R CC003004 {v:X}"));
}

/// The SDK's __OSInitAudioSystem (every game runs it in OSInit, interrupts off), step by
/// step: each of its wait loops has to end
#[test]
fn os_init_audio_system_gets_through() {
    let mut hw = Hw::new(None, None);
    let mut t = 0u64;
    // a polling read, with time passing (as the CPU's loop would)
    let mut wait = |hw: &mut Hw, o: u32, done: &dyn Fn(u16) -> bool| -> u16 {
        for _ in 0..100_000 {
            t += 20;
            hw.now = t;
            if t >= hw.next_event { hw.update(t); }
            let v = mmio_r16(hw, o);
            if done(v) { return v; }
        }
        panic!("stuck polling {o:04X}");
    };
    put_init_code(&mut hw);
    mmio_w16(&mut hw, 0x5012, 0x43);
    mmio_w16(&mut hw, 0x500A, 0x8AC);
    let c = mmio_r16(&mut hw, 0x500A);
    mmio_w16(&mut hw, 0x500A, c | 1);
    wait(&mut hw, 0x500A, &|v| v & 1 == 0);
    mmio_w16(&mut hw, 0x5000, 0);
    // the DSP's mailbox reads empty while it's halted
    for _ in 0..3 {
        let m = (mmio_r16(&mut hw, 0x5004) as u32) << 16 | mmio_r16(&mut hw, 0x5006) as u32;
        if m & 0x8000_0000 == 0 { break; }
    }
    for _ in 0..2 {
        mmio_w32(&mut hw, 0x5020, 0x0100_0000);
        mmio_w32(&mut hw, 0x5024, 0);
        mmio_w32(&mut hw, 0x5028, 0x20);
        let c = wait(&mut hw, 0x500A, &|v| v & 0x20 != 0);
        mmio_w16(&mut hw, 0x500A, c);
    }
    let c = mmio_r16(&mut hw, 0x500A);
    mmio_w16(&mut hw, 0x500A, c & !0x800);
    assert_ne!(mmio_r16(&mut hw, 0x500A) & 0x400, 0, "the init code runs for a moment");
    wait(&mut hw, 0x500A, &|v| v & 0x400 == 0);
    let c = mmio_r16(&mut hw, 0x500A);
    mmio_w16(&mut hw, 0x500A, c & !4);
    let hi = wait(&mut hw, 0x5004, &|v| v & 0x8000 != 0);
    assert_eq!((hi as u32) << 16 | mmio_r16(&mut hw, 0x5006) as u32, 0x8054_4348);
    let c = mmio_r16(&mut hw, 0x500A);
    mmio_w16(&mut hw, 0x500A, c | 4);
    mmio_w16(&mut hw, 0x500A, 0x8AC);
    let c = mmio_r16(&mut hw, 0x500A);
    mmio_w16(&mut hw, 0x500A, c | 1);
    wait(&mut hw, 0x500A, &|v| v & 1 == 0);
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
    assert_eq!(hw.dsp.core.aram[0x10_0000..0x10_0400], hw.ram[0x4000..0x4400]);
    assert_eq!(hw.dsp.core.aram[0x10_0005], 5);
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
    // 16 samples queued for the mix: each pair is right then left (Dolphin's "RL" order)
    assert_eq!(hw.ai.dma.queue.len(), 16);
    assert_eq!(hw.ai.dma.queue[0], [-0.5, 0.5]);
    // it starts over
    assert_eq!(mmio_r16(&mut hw, 0x503A), 2);
    // an update late by three blocks plays all three
    hw.update(block * 5);
    assert_eq!(hw.ai.dma.queue.len(), 16 + 24);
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
const SC: u32 = 0x4400_0002;

/// An apploader: init calls the report function; main asks for one read (disc 8000, 0x40
/// bytes, to 80004000) then says it's done; close returns 80004000
fn apploader() -> Vec<u8> {
    let mut code = vec![0u32; 0x520 / 4];
    let mut put = |at: usize, words: &[u32]| for (k, w) in words.iter().enumerate() { code[at / 4 + k] = *w; };
    put(0x000, &[lis(6, 0x8120), ori(6, 6, 0x100), stw(6, 0, 3), lis(6, 0x8120), ori(6, 6, 0x200), stw(6, 0, 4), lis(6, 0x8120), ori(6, 6, 0x300), stw(6, 0, 5), BLR]);
    // (with a syscall at the end, as real apploaders have: the IPL's rfi returns from it)
    put(0x100, &[0x7FE8_02A6, 0x7C69_03A6, lis(3, 0x8120), ori(3, 3, 0x400), li(4, 42), 0x4E80_0421, 0x7FE8_03A6, SC, BLR]);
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
    // an illegal instruction: the program exception's vector has no handler
    let mut d = boot_disc_image(b"GTSE01");
    d[0x2460..0x2464].copy_from_slice(&0u32.to_be_bytes());
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d))), None);
    let e = boot::boot_disc(&mut Gekko::new(), &mut hw).unwrap_err();
    assert!(e.contains("exception at 00000700"), "{e}");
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

/// testdata/os_init_audio.elf: __OSInitAudioSystem (testdata/os_init_audio.c, built with
/// clang for the 750) run on the CPU through the real register paths
#[test]
fn os_init_audio_system_runs_on_the_cpu() {
    let elf = include_bytes!("testdata/os_init_audio.elf");
    let mut sys = GcSystem::from_rom(elf, "os_init_audio.elf", &[]).unwrap();
    for _ in 0..5 { sys.run_frame(0); if sys.hw.ram32(0x1000) == 1 { break; } }
    assert_eq!(sys.hw.ram32(0x1000), 1, "stuck at {:08X}: {:?}", sys.cpu.pc, sys.hw.mmio_trace_lines());
}

/// testdata/os_sram.elf: the SDK's EXI calls reading the SRAM, then OSReport's UART writes
#[test]
fn sram_reads_and_osreport_run_on_the_cpu() {
    let elf = include_bytes!("testdata/os_sram.elf");
    let mut sys = GcSystem::from_rom(elf, "os_sram.elf", &[]).unwrap();
    sys.hw.exi.ipl.sram[0x3E] = 0x99;
    sys.run_frame(0);
    assert_eq!(sys.hw.ram32(0x1000), 1, "stuck at {:08X}: {:?}", sys.cpu.pc, sys.hw.mmio_trace_lines());
    // read from SRAM byte 4 on (after the clock)
    assert_eq!(sys.hw.ram[0x2000..0x2040], sys.hw.exi.ipl.sram[4..0x44]);
    assert_eq!(sys.hw.ram[0x2000 + 0x3A], 0x99);
    assert_eq!(sys.hw.exi.ipl.uart, "", "the line went out");
}

/// testdata/jit_mix.elf (testdata/jit_mix.c): sorting, recursion, calls through pointers,
/// a jump table, divides, doubles, bytes / halfwords and code that rewrites itself, the
/// same with the JIT as with the interpreter alone
#[test]
fn the_jit_runs_a_program_as_the_interpreter() {
    let elf = include_bytes!("testdata/jit_mix.elf");
    let run = |jit: bool| {
        let mut sys = GcSystem::from_rom(elf, "jit_mix.elf", &[]).unwrap();
        sys.jit_on = jit;
        for _ in 0..30 { sys.run_frame(0); if sys.hw.ram32(0x1000) == 1 { break; } }
        assert_eq!(sys.hw.ram32(0x1000), 1, "JIT {jit}: stuck at {:08X}", sys.cpu.pc);
        let out: Vec<u32> = (0..11).map(|k| sys.hw.ram32(0x1000 + 4 * k)).collect();
        (out, sys.jit.compiled, sys.jit.evicted, sys.jit.runs)
    };
    let (interp, c0, _, _) = run(false);
    let (jit, compiled, evicted, runs) = run(true);
    assert_eq!(c0, 0);
    assert_eq!(jit, interp);
    assert_eq!(jit[4], 6765, "fib(20)");
    assert_eq!(jit[10], 10 * 1275, "each rewrite of patched() ran");
    assert!(compiled > 20 && runs > 1000, "{compiled} blocks, {runs} runs");
    assert!(evicted >= 40, "the rewritten block dropped each time: {evicted}");
}

/// Runs a test program to its done marker (0x80001000 = 1), `times` times; prints the time
/// with and without the JIT and returns each way's results (0x80001004 on, `outs` words)
fn bench_program(name: &str, elf: &[u8], times: u32, outs: u32) -> Vec<Vec<u32>> {
    let mut results = Vec::new();
    for jit in [false, true] {
        let mut t = std::time::Duration::ZERO;
        let (mut cycles, mut compile, mut blocks, mut runs) = (0, 0, 0, 0);
        let mut out = Vec::new();
        let mut best = std::time::Duration::MAX;
        for _ in 0..times {
            let mut sys = GcSystem::from_rom(elf, name, &[]).unwrap();
            sys.jit_on = jit;
            sys.idle_skip = false;
            let t0 = std::time::Instant::now();
            // (stopping right at the end: the program's last loop isn't the work)
            while sys.hw.ram32(0x1000) != 1 {
                if jit { let stop = sys.hw.next_event; sys.jit.run(&mut sys.cpu, &mut sys.hw, stop); } else { sys.hw.now = sys.cpu.cycles; sys.cpu.step(&mut sys.hw); }
                if sys.cpu.cycles >= sys.hw.next_event { sys.hw.update(sys.cpu.cycles); }
            }
            t += t0.elapsed();
            best = best.min(t0.elapsed());
            cycles += sys.cpu.cycles;
            compile += sys.jit.compile_us;
            blocks += sys.jit.compiled;
            runs += sys.jit.runs;
            out = (1..=outs).map(|k| sys.hw.ram32(0x1000 + 4 * k)).collect();
        }
        let s = t.as_secs_f64();
        let n = times as f64;
        println!("{name}, JIT {jit}: best run {:.0} ms, average {:.0} ms ({:.0} ms translating {} blocks, {} block runs), {:.0}% of a Gekko at best",
            best.as_secs_f64() * 1000.0, s * 1000.0 / n, compile as f64 / 1000.0 / n, blocks / times as u64, runs / times as u64,
            cycles as f64 / n / best.as_secs_f64() / 486e6 * 100.0);
        results.push(out);
    }
    results
}

/// (ignored) CPU speed, the JIT against the interpreter: jit_mix.elf (integer work, many
/// short runs) and jit_game.elf (paired-single and float maths, one longer run)
/// (`cargo test --release --lib bench_cpu_jit -- --ignored --nocapture`)
#[test]
#[ignore]
fn bench_cpu_jit() {
    let r = bench_program("jit_mix.elf", include_bytes!("testdata/jit_mix.elf"), 20, 10);
    assert_eq!(r[0], r[1]);
    let r = bench_program("jit_game.elf", include_bytes!("testdata/jit_game.elf"), 6, 3);
    assert_eq!(r[0], r[1]);
}

/// The JIT hears of every write over code it translated: CPU stores, and DMA from the
/// disc, the memory card / IPL interface and ARAM
#[test]
fn writes_over_jit_code_are_reported() {
    use crate::common::cpu::gekko::jit::GekkoJitBus;
    let lines = |hw: &mut Hw| { let mut v = Vec::new(); hw.jit_dirty(&mut v); v.sort(); v.dedup(); v };
    let d = test_disc(0x10000);
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d))), Some(vec![0x5A; IPL_SIZE]));
    for l in [0x1000 >> 5, 0x3000 >> 5, 0x4020 >> 5, 0x8000 >> 5, 0x9000 >> 5, 0x903F >> 5] { hw.jit_code(l); }
    assert!(!hw.jit_any_dirty());
    // CPU writes: a marked line, an unmarked one, a halfword across two lines
    hw.write32(0x8000_9000, 1);
    hw.write32(0x8000_9100, 1);
    hw.write8(0x0000_9002, 1);
    hw.write16(0x8000_903F, 1);
    assert!(hw.jit_any_dirty());
    assert_eq!(lines(&mut hw), vec![0x9000 >> 5, 0x903F >> 5]);
    // a word whose last bytes are in a marked line
    hw.jit_code(0x9080 >> 5);
    hw.write32(0x8000_907E, 1);
    assert_eq!(lines(&mut hw), vec![0x9080 >> 5]);
    hw.jit_uncode(0x9000 >> 5);
    hw.write32(0x9000, 2);
    assert_eq!(lines(&mut hw), Vec::<u32>::new(), "unmarked");
    // the disc: 0x40 bytes at 0x1000
    mmio_w32(&mut hw, 0x6008, 0xA800_0000);
    mmio_w32(&mut hw, 0x600C, 0x8000 >> 2);
    mmio_w32(&mut hw, 0x6010, 0x40);
    mmio_w32(&mut hw, 0x6014, 0x1000);
    mmio_w32(&mut hw, 0x6018, 0x40);
    mmio_w32(&mut hw, 0x601C, 3);
    let due = hw.di.due.unwrap();
    hw.update(due);
    assert_eq!(lines(&mut hw), vec![0x1000 >> 5]);
    // the IPL by EXI DMA to 0x3000
    ipl_select(&mut hw, true);
    exi_imm(&mut hw, 0x1B_0000 << 6, true);
    mmio_w32(&mut hw, 0x6804, 0x3000);
    mmio_w32(&mut hw, 0x6808, 0x40);
    mmio_w32(&mut hw, 0x680C, 1 | 2);
    ipl_select(&mut hw, false);
    assert!(hw.jit_any_dirty());
    assert_eq!(lines(&mut hw), vec![0x3000 >> 5]);
    // ARAM to RAM at 0x4000, 0x40 bytes (the second line is marked)
    mmio_w32(&mut hw, 0x5020, 0x4000);
    mmio_w32(&mut hw, 0x5024, 0x10_0000);
    mmio_w32(&mut hw, 0x5028, 0x8000_0040);
    assert!(hw.jit_any_dirty());
    assert_eq!(lines(&mut hw), vec![0x4020 >> 5]);
    // RAM to ARAM writes no RAM
    mmio_w32(&mut hw, 0x5020, 0x8000);
    mmio_w32(&mut hw, 0x5024, 0x10_0000);
    mmio_w32(&mut hw, 0x5028, 0x40);
    assert!(!hw.jit_any_dirty());
    // the DSP's own DMA to RAM (logged by the core)
    hw.dsp.core.dma_log.push((0x8000, 4));
    assert!(hw.jit_any_dirty());
    assert_eq!(lines(&mut hw), vec![0x8000 >> 5]);
}

// ---- the GPU's renderer ----

/// Builds GX command lists
#[derive(Default)]
struct Gx(Vec<u8>);

impl Gx {
    fn bp(&mut self, reg: u32, v: u32) -> &mut Self { self.0.push(0x61); self.0.extend((reg << 24 | (v & 0xFF_FFFF)).to_be_bytes()); self }
    fn cp(&mut self, reg: u8, v: u32) -> &mut Self { self.0.extend([0x08, reg]); self.0.extend(v.to_be_bytes()); self }
    fn xf(&mut self, addr: u32, vals: &[u32]) -> &mut Self {
        self.0.push(0x10);
        self.0.extend(((vals.len() as u32 - 1) << 16 | addr).to_be_bytes());
        for v in vals { self.0.extend(v.to_be_bytes()); }
        self
    }
    fn xff(&mut self, addr: u32, vals: &[f32]) -> &mut Self { let v: Vec<u32> = vals.iter().map(|f| f.to_bits()).collect(); self.xf(addr, &v) }
    fn run(&self, hw: &mut Hw) { let Hw { gpu, ram, .. } = hw; gpu.execute(&self.0, ram); }
}

/// A 640x480 screen in pixels: identity position matrix, an orthographic projection,
/// the viewport and scissor, one colour channel straight from the vertex, one TEV stage
/// passing the rasterized colour, everything written
fn gx_screen() -> Gx {
    let mut g = Gx::default();
    g.xff(0, &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    g.xff(0x400, &[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
    g.xff(0x1020, &[2.0 / 640.0, -1.0, -2.0 / 480.0, 1.0, 0.0, -0.5]);
    g.xf(0x1026, &[1]);
    g.xff(0x101A, &[320.0, -240.0, 16_777_215.0, 342.0 + 320.0, 342.0 + 240.0, 16_777_215.0]);
    g.xf(0x1009, &[1]);
    g.xf(0x100E, &[1, 1]); // colour: material from the vertex, no lighting
    g.xf(0x1010, &[1, 1]);
    g.xf(0x103F, &[0]);
    g.xf(0x1018, &[0, 0]);
    g.bp(0x00, 1 << 4); // 0 texgens, 1 colour channel, 1 TEV stage, no culling
    g.bp(0x20, 342 | 342 << 12).bp(0x21, (342 + 479) | (342 + 639) << 12).bp(0x59, 171 | 171 << 10);
    g.bp(0x28, 0 << 7); // stage 0: colour 0, no texture
    g.bp(0xC0, 15 << 12 | 15 << 8 | 15 << 4 | 10 | 1 << 19); // colour = ras
    g.bp(0xC1, 7 << 13 | 7 << 10 | 7 << 7 | 5 << 4 | 1 << 19); // alpha = ras
    for k in 0..4 { g.bp(0xF6 + 2 * k, 1 << 2).bp(0xF7 + 2 * k, 2 | 3 << 2); } // swap tables: identity
    g.bp(0xF3, 7 << 16 | 7 << 19); // alpha test: always
    g.bp(0x40, 0).bp(0x41, 1 << 3 | 1 << 4).bp(0x43, 0);
    g.cp(0x50, 1 << 9 | 1 << 13).cp(0x60, 0);
    g.cp(0x70, 1 | 4 << 1 | 1 << 13 | 5 << 14);
    g
}

/// A triangle (x, y) in pixels, z, RGBA colour per vertex
fn gx_triangle(g: &mut Gx, v: [(f32, f32, f32, [u8; 4]); 3]) {
    g.0.extend([0x90, 0, 3]);
    for (x, y, z, c) in v {
        for f in [x, y, z] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend(c);
    }
}

/// Unaligned halfwords and words in the locked cache land where they're written (Metroid
/// Prime 2 builds a stream there: FFF5 at E0000000, then a pointer at E0000002)
#[test]
fn unaligned_locked_cache_accesses_stay_unaligned() {
    let mut hw = Hw::new(None, None);
    hw.write16(0xE000_0000, 0xFFF5);
    hw.write32(0xE000_0002, 0x80E7_2200);
    hw.write16(0xE000_0006, 0x0004);
    assert_eq!((hw.read32(0xE000_0000), hw.read32(0xE000_0004)), (0xFFF5_80E7, 0x2200_0004));
    assert_eq!(hw.read32(0xE000_0002), 0x80E7_2200);
    hw.write16(0xE000_0009, 0xABCD);
    assert_eq!(hw.read32(0xE000_0008), 0x00AB_CD00);
    // and at the end of the space it wraps to the start, as the address does
    hw.write32(0xE003_FFFE, 0x1122_3344);
    assert_eq!((hw.read16(0xE003_FFFE), hw.read16(0xE000_0000)), (0x1122, 0x3344));
}

/// Draw done comes after the GPU time of what was drawn before it (Eternal Darkness's
/// draw-done callback must find the main thread's message posted)
#[test]
fn draw_done_waits_for_the_drawing_before_it() {
    let mut hw = Hw::new(None, None);
    hw.gpu.now = 1000; // (execute() runs the GPU without the bus)
    let mut g = gx_screen();
    // a right triangle of 200 x 200 pixels: 20000 pixels
    gx_triangle(&mut g, [(100.0, 100.0, 0.0, [255, 0, 0, 255]), (300.0, 100.0, 0.0, [255, 0, 0, 255]), (100.0, 300.0, 0.0, [255, 0, 0, 255])]);
    g.bp(0x45, 2);
    g.run(&mut hw);
    let due = hw.gpu.pe_due().unwrap();
    let busy = 1000 + (20_000.0 * 0.75) as u64 + 3 * 3;
    assert_eq!(due, busy + gpu::PE_LATENCY);
    // (and it's in the event list the "no new picture" log prints)
    assert!(hw.gpu.pe_events.back().is_some_and(|(t, e)| *t == 1000 && e.starts_with("draw done read") && e.ends_with(&format!("due {due}"))), "{:?}", hw.gpu.pe_events);
    hw.gpu.pe_tick(due);
    assert!(hw.gpu.pe_events.back().is_some_and(|(_, e)| e == "finish raised"));
    hw.gpu.pe_write16(0x0A, 3 | 8);
    assert!(hw.gpu.pe_events.back().is_some_and(|(_, e)| e == "PE_CTRL B (ack)"));
    // and nothing queued before it: only the latency
    let mut hw = Hw::new(None, None);
    hw.gpu.now = 1000; // (execute() runs the GPU without the bus)
    let mut g = Gx::default();
    g.bp(0x45, 2);
    g.run(&mut hw);
    assert_eq!(hw.gpu.pe_due(), Some(1000 + gpu::PE_LATENCY));
}

/// Eternal Darkness: its video setup's GXSetDrawDone on an idle GPU finishes long before the
/// draw-done callback it installs a few thousand cycles later; a frame end's draw done, behind
/// the frame's 640 x 480 XFB copy, comes only after the copy's GPU time
#[test]
fn an_idle_draw_done_is_quick_and_a_frame_end_waits_for_its_copy() {
    let mut hw = Hw::new(None, None);
    hw.gpu.now = 5000;
    let mut g = Gx::default();
    g.bp(0x45, 2);
    g.run(&mut hw);
    assert!(hw.gpu.pe_due().unwrap() <= 5000 + 1000, "before the callback is installed");
    // a frame end: an XFB copy with clear, then draw done
    let mut hw = Hw::new(None, None);
    hw.gpu.now = 5000;
    let mut g = Gx::default();
    g.bp(0x49, 0).bp(0x4A, 639 | 479 << 10).bp(0x4B, 0x10_0000 >> 5).bp(0x4D, 640 * 2 / 32).bp(0x4E, 256);
    g.bp(0x52, 1 << 14 | 1 << 11);
    g.bp(0x45, 2);
    g.run(&mut hw);
    assert_eq!(hw.gpu.xfb_copies, 1);
    let due = hw.gpu.pe_due().unwrap();
    assert!(due >= 5000 + (640.0 * 480.0 * 0.75) as u64, "due {due}: after the copy");
}

/// Luigi's Mansion: a fan with a vertex behind the eye makes screen triangles of billions of
/// pixels. The GPU time counts only what the scissor lets through, so the draw done after it
/// isn't held back for seconds; ordinary triangles count their own area
#[test]
fn gpu_time_counts_only_the_part_of_a_triangle_inside_the_scissor() {
    let sc = [340.0, 340.0, 979.0, 819.0]; // 640 x 480 at the usual 340 offset
    let small = [[400.0, 400.0, 0.0], [500.0, 400.0, 0.0], [400.0, 500.0, 0.0]];
    assert_eq!(gpu::triangle_areas(small, sc), (5000.0, 5000.0));
    // Luigi's: clip-space (-1142 -1366 w 332) (2478 -1285 w 290) (1969 1757 w -1275)
    let huge = [[-3.0e6, -2.0e6, 0.0], [5.0e6, -1.5e6, 0.0], [1.0e6, 9.0e6, 0.0]];
    let (all, counted) = gpu::triangle_areas(huge, sc);
    assert!(all > 1.0e12);
    assert!(counted <= 640.0 * 480.0, "{counted}");
    // off the scissor entirely, and NaN
    assert_eq!(gpu::triangle_areas([[0.0, 0.0, 0.0], [100.0, 0.0, 0.0], [0.0, 100.0, 0.0]], sc).1, 0.0);
    assert_eq!(gpu::triangle_areas([[f32::NAN, 0.0, 0.0], [100.0, 0.0, 0.0], [0.0, 100.0, 0.0]], sc), (0.0, 0.0));
    // through a draw: one huge triangle then draw done comes due within a frame's GPU time
    let mut hw = Hw::new(None, None);
    hw.gpu.now = 1000;
    let mut g = gx_screen();
    // a perspective projection that passes clip space through (x, y as given, z = -1,
    // w = -eye z), then Luigi's three vertices
    g.xff(0x1020, &[1.0, 0.0, 1.0, 0.0, 0.0, -1.0]);
    g.xf(0x1026, &[0]);
    gx_triangle(&mut g, [(-1142.3, -1366.3, -332.3, [255, 0, 0, 255]), (2477.9, -1285.0, -290.4, [255, 0, 0, 255]), (1969.5, 1756.9, 1274.9, [255, 0, 0, 255])]);
    g.bp(0x45, 2);
    g.run(&mut hw);
    let due = hw.gpu.pe_due().unwrap();
    assert!(due <= 1000 + (640.0 * 528.0 * 0.75) as u64 + 1000, "due {due}");
}

/// Eternal Darkness's title: an orthographic quad on the far plane whose depth rounds one
/// float step past it is still drawn; one well behind it is not
#[test]
fn a_draw_rounding_just_past_the_far_plane_is_kept() {
    let p = [-3.293_916_2e-5f32, -1.000_033];
    assert_eq!((-1.0f32 * p[0] + p[1]).to_bits(), 0xBF80_0001, "one step past the far plane");
    for (z, drawn) in [(-1.0f32, true), (1000.0, false)] {
        let mut hw = Hw::new(None, None);
        let mut g = gx_screen();
        g.xff(0x1024, &p);
        gx_triangle(&mut g, [(100.0, 100.0, z, [255, 0, 0, 255]), (300.0, 100.0, z, [255, 0, 0, 255]), (100.0, 300.0, z, [255, 0, 0, 255])]);
        g.run(&mut hw);
        assert_eq!(hw.gpu.pixels > 0, drawn, "eye z {z}");
    }
}

#[test]
fn a_flat_triangle_fills_its_pixels_and_no_others() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_triangle(&mut g, [(100.0, 100.0, 0.0, [255, 0, 0, 255]), (300.0, 100.0, 0.0, [255, 0, 0, 255]), (100.0, 300.0, 0.0, [255, 0, 0, 255])]);
    g.run(&mut hw);
    let e = &hw.gpu.efb;
    assert_eq!(e.get_color(150, 150, 0), [255, 0, 0, 255]);
    assert_eq!(e.get_color(101, 101, 0), [255, 0, 0, 255]);
    assert_eq!(e.get_color(250, 250, 0), [0, 0, 0, 255], "past the hypotenuse");
    assert_eq!(e.get_color(99, 150, 0), [0, 0, 0, 255]);
    assert_eq!(e.get_color(150, 99, 0), [0, 0, 0, 255]);
    // about half of a 200x200 square
    let n = (0..640 * 480).filter(|&i| e.get_color(i % 640, i / 640, 0)[0] == 255).count();
    assert!((19_500..20_500).contains(&n), "{n} pixels");
}

#[test]
fn colours_interpolate_across_a_triangle() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255, 0, 0, 255]), (400.0, 0.0, 0.0, [0, 0, 255, 255]), (0.0, 400.0, 0.0, [0, 255, 0, 255])]);
    g.run(&mut hw);
    let c = hw.gpu.efb.get_color(200, 1, 0);
    assert!((120..=135).contains(&c[0]) && (120..=135).contains(&c[2]) && c[1] < 4, "{c:?}");
    let c = hw.gpu.efb.get_color(1, 300, 0);
    assert!(c[0] < 70 && c[1] > 185, "{c:?}");
}

#[test]
fn culling_and_the_scissor() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    g.bp(0x00, 1 << 4 | 1 << 14); // cull back faces
    // this winding is a front face on screen (y down)
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255; 4]), (100.0, 0.0, 0.0, [255; 4]), (0.0, 100.0, 0.0, [255; 4])]);
    gx_triangle(&mut g, [(200.0, 0.0, 0.0, [255; 4]), (200.0, 100.0, 0.0, [255; 4]), (300.0, 0.0, 0.0, [255; 4])]);
    g.run(&mut hw);
    let (a, b) = (hw.gpu.efb.get_color(10, 10, 0)[0], hw.gpu.efb.get_color(210, 10, 0)[0]);
    // clockwise on screen is the front (GX's convention)
    assert_eq!((a, b), (255, 0));
    // the scissor: only x < 50 is drawn
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    g.bp(0x21, (342 + 479) | (342 + 49) << 12);
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255; 4]), (100.0, 0.0, 0.0, [255; 4]), (0.0, 100.0, 0.0, [255; 4])]);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(40, 10, 0)[0], 255);
    assert_eq!(hw.gpu.efb.get_color(60, 10, 0)[0], 0);
}

#[test]
fn the_depth_test_keeps_the_nearer_triangle() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    // z test on, less-equal, update: z = -0.5 + 0 -> 0.5 of the range for z 0; nearer is smaller
    g.bp(0x40, 1 | 3 << 1 | 1 << 4);
    g.xff(0x1020, &[2.0 / 640.0, -1.0, -2.0 / 480.0, 1.0, 0.5, -0.5]);
    gx_triangle(&mut g, [(0.0, 0.0, -0.5, [255, 0, 0, 255]), (200.0, 0.0, -0.5, [255, 0, 0, 255]), (0.0, 200.0, -0.5, [255, 0, 0, 255])]);
    gx_triangle(&mut g, [(0.0, 0.0, 0.5, [0, 0, 255, 255]), (200.0, 0.0, 0.5, [0, 0, 255, 255]), (0.0, 200.0, 0.5, [0, 0, 255, 255])]);
    g.run(&mut hw);
    let c = hw.gpu.efb.get_color(20, 20, 0);
    assert_eq!(c, [255, 0, 0, 255], "the farther blue one lost");
    assert!(hw.gpu.efb.get_depth(20, 20) < 0xFF_FFFF);
}

/// Projection z = NaN (as a light matrix with near = far gives): the depth is Dolphin's (s32)NaN,
/// 0x80000000, past every 24-bit depth
fn gx_nan_depth(g: &mut Gx) { g.xff(0x1020, &[2.0 / 640.0, -1.0, -2.0 / 480.0, 1.0, f32::NAN, -0.5]); }

#[test]
fn a_nan_depth_fails_less_equal_and_passes_greater() {
    let red = [255, 0, 0, 255];
    for (func, drawn) in [(3, false), (1, false), (4, true), (7, true)] {
        let mut hw = Hw::new(None, None);
        let mut g = gx_screen();
        g.bp(0x40, 1 | func << 1 | 1 << 4);
        gx_nan_depth(&mut g);
        gx_triangle(&mut g, [(0.0, 0.0, 0.0, red), (200.0, 0.0, 0.0, red), (0.0, 200.0, 0.0, red)]);
        g.run(&mut hw);
        let e = &hw.gpu.efb;
        assert_eq!(e.get_color(20, 20, 0), if drawn { red } else { [0, 0, 0, 255] }, "z function {func}");
        // (written as its low 24 bits: 0)
        assert_eq!(e.get_depth(20, 20), if drawn { 0 } else { 0xFF_FFFF }, "z function {func}");
    }
}

#[test]
fn fog_reads_a_nan_depth_as_negative() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    // linear fog, orthographic: fog = A * z - C with A = 1, C = 0; green
    g.bp(0xEE, 127 << 11).bp(0xF1, 2 << 21 | 1 << 20).bp(0xF2, 0x00FF00);
    let red = [255, 0, 0, 255];
    // z 0.5 of the range: half fogged
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, red), (200.0, 0.0, 0.0, red), (0.0, 200.0, 0.0, red)]);
    gx_nan_depth(&mut g);
    gx_triangle(&mut g, [(300.0, 0.0, 0.0, red), (500.0, 0.0, 0.0, red), (300.0, 200.0, 0.0, red)]);
    g.run(&mut hw);
    let half = hw.gpu.efb.get_color(20, 20, 0);
    assert!((120..136).contains(&half[0]) && (120..136).contains(&half[1]), "{half:?}");
    // 0x80000000 as an s32 is negative: no fog (as an unsigned it would be all fog)
    assert_eq!(hw.gpu.efb.get_color(320, 20, 0), red);
    // perspective: fog = A * 2^24 / (B - (z >> shift)). A = 0.5, B = 2^23 + 1, shift 8: the s32
    // z >> 8 is -2^23, so about A (unsigned, B - 2^23 = 1 would be all fog)
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    g.bp(0xEE, 126 << 11).bp(0xF1, 2 << 21).bp(0xF2, 0x00FF00).bp(0xEF, (1 << 23) + 1).bp(0xF0, 8);
    gx_nan_depth(&mut g);
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, red), (200.0, 0.0, 0.0, red), (0.0, 200.0, 0.0, red)]);
    g.run(&mut hw);
    let c = hw.gpu.efb.get_color(20, 20, 0);
    assert!((120..136).contains(&c[0]) && (120..136).contains(&c[1]), "{c:?}");
}

#[test]
fn nan_texture_coordinates_sample_as_dolphins() {
    // a texture matrix of NaNs: s = t = NaN, which Dolphin's (s32) makes 0x80000000
    for (linear, expect) in [(false, [255, 0, 0, 255]), (true, [0, 0, 255, 255])] {
        let mut hw = Hw::new(None, None);
        let mut g = gx_screen();
        gx_textured(&mut g, &mut hw);
        g.xff(60 * 4, &[f32::NAN; 12]);
        // (NaN slopes make the LOD the largest: the min filter applies)
        g.bp(0x80, (linear as u32) << 7);
        gx_quad(&mut g, 160.0, 1.0);
        g.run(&mut hw);
        // nearest: far to the left, clamped to the red edge. Linear: the half-texel step
        // wraps it to far to the right, the blue edge
        assert_eq!(hw.gpu.efb.get_color(60, 30, 0), expect, "linear {linear}");
    }
}

#[test]
fn float_conversions_follow_x86_and_cpp() {
    use super::gpu::raster::{cpp_max, x86_s32};
    assert_eq!(x86_s32(f32::NAN), i32::MIN);
    assert_eq!(x86_s32(3.0e9), i32::MIN);
    assert_eq!(x86_s32(2_147_483_648.0), i32::MIN);
    assert_eq!(x86_s32(-3.0e9), i32::MIN);
    assert_eq!(x86_s32(f32::INFINITY), i32::MIN);
    assert_eq!(x86_s32(-2_147_483_648.0), i32::MIN);
    assert_eq!(x86_s32(-7.9), -7);
    assert_eq!(x86_s32(7.9), 7);
    assert_eq!(x86_s32(2_147_483_520.0), 2_147_483_520);
    // std::max: a < b ? b : a
    assert!(cpp_max(f32::NAN, 1.0).is_nan());
    assert_eq!(cpp_max(1.0, f32::NAN), 1.0);
    assert_eq!(cpp_max(1.0, 2.0), 2.0);
    assert_eq!(cpp_max(3.0, 2.0), 3.0);
}

#[test]
fn alpha_blending_mixes_with_the_efb() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [0, 0, 255, 255]), (200.0, 0.0, 0.0, [0, 0, 255, 255]), (0.0, 200.0, 0.0, [0, 0, 255, 255])]);
    // src alpha / inverse src alpha
    g.bp(0x41, 1 | 1 << 3 | 1 << 4 | 5 << 5 | 4 << 8);
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255, 0, 0, 128]), (200.0, 0.0, 0.0, [255, 0, 0, 128]), (0.0, 200.0, 0.0, [255, 0, 0, 128])]);
    g.run(&mut hw);
    let c = hw.gpu.efb.get_color(20, 20, 0);
    // (factors as 0-256: 128 -> 129, 127 -> 127)
    assert_eq!(c, [(255 * 129 >> 8) as u8, 0, (255 * 127 >> 8) as u8, 255]);
}

#[test]
fn texture_formats_decode() {
    use super::gpu::texture::decode_texel;
    let t = |bytes: &[u8], s: i32, tt: i32, fmt: u32| decode_texel(bytes, s, tt, 7, fmt, &[], 0);
    // I4: first byte holds texels 0 (high nibble) and 1
    assert_eq!(t(&[0xA5], 0, 0, 0), [0xAA; 4]);
    assert_eq!(t(&[0xA5], 1, 0, 0), [0x55; 4]);
    // IA8: alpha then intensity
    assert_eq!(t(&[0x40, 0x80], 0, 0, 3), [0x80, 0x80, 0x80, 0x40]);
    // RGB565: pure red
    assert_eq!(t(&[0xF8, 0x00], 0, 0, 4), [255, 0, 0, 255]);
    // RGB5A3: opaque blue, then 3-bit alpha 4 with 4-bit green F
    assert_eq!(t(&[0x80, 0x1F], 0, 0, 5), [0, 0, 255, 255]);
    assert_eq!(t(&[0x40, 0xF0], 0, 0, 5), [0, 255, 0, 0x92]);
    // RGBA8: AR in the first 32 bytes, GB in the next
    let mut rgba = vec![0u8; 64];
    rgba[2] = 0x11; rgba[3] = 0x22; rgba[34] = 0x33; rgba[35] = 0x44;
    assert_eq!(t(&rgba, 1, 0, 6), [0x22, 0x33, 0x44, 0x11]);
    // CMPR: colour 0 white, colour 1 black, 4-colour mode, texel 1 is index 1
    let mut cmpr = vec![0u8; 32];
    cmpr[0] = 0xFF; cmpr[1] = 0xFF;
    cmpr[4] = 0b0001_1011;
    assert_eq!(t(&cmpr, 0, 0, 0xE), [255, 255, 255, 255]);
    assert_eq!(t(&cmpr, 1, 0, 0xE), [0, 0, 0, 255]);
    // index 2 is 5/8 of colour 0 and 3/8 of colour 1 (Dolphin's DXTBlend)
    assert_eq!(t(&cmpr, 2, 0, 0xE), [((255 * 5) >> 3) as u8, ((255 * 5) >> 3) as u8, ((255 * 5) >> 3) as u8, 255]);
    assert_eq!(t(&cmpr, 3, 0, 0xE)[0], ((255 * 3) >> 3) as u8);
    // the second 4x4 sub-block starts 8 bytes in
    cmpr[8] = 0xF8; cmpr[9] = 0x00; cmpr[10] = 0xF8; cmpr[11] = 0x00;
    assert_eq!(t(&cmpr, 4, 0, 0xE)[0], 255);
    // C8 through an RGB565 palette
    let pal = [0xF8u8, 0x00, 0x07, 0xE0];
    let b = vec![1u8];
    assert_eq!(decode_texel(&b, 0, 0, 7, 9, &pal, 1), [0, 255, 0, 255]);
}

/// Texture unit 0 with an 8x8 RGB565 texture at 0x200000: left half red, right half blue
fn gx_textured(g: &mut Gx, hw: &mut Hw) {
    let mut tex = vec![0u8; 8 * 8 * 2];
    for y in 0..8 { for x in 0..8 {
        let v: u16 = if x < 4 { 0xF800 } else { 0x001F };
        let o = (((y / 4) * 2 + x / 4) * 16 + (y % 4) * 4 + x % 4) * 2;
        tex[o..o + 2].copy_from_slice(&v.to_be_bytes());
    } }
    hw.ram[0x20_0000..0x20_0000 + tex.len()].copy_from_slice(&tex);
    g.bp(0x00, 1 | 1 << 4); // 1 texgen
    g.xf(0x103F, &[1]);
    g.xf(0x1040, &[5 << 7]); // texgen 0: regular, from tex0, ST
    g.xf(0x1018, &[60 << 6, 0]); // tex matrix at row 60
    g.xff(60 * 4, &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    g.bp(0x30, 7).bp(0x31, 7); // s / t scale: 8 texels
    g.bp(0x80, 0); // clamp, nearest
    g.bp(0x84, 0);
    g.bp(0x88, 7 | 7 << 10 | 4 << 20);
    g.bp(0x94, 0x20_0000 >> 5);
    g.bp(0x28, 1 << 6); // stage 0: texmap 0, texcoord 0, colour 0
    g.bp(0xC0, 15 << 12 | 15 << 8 | 15 << 4 | 8 | 1 << 19); // colour = tex
    g.cp(0x50, 1 << 9 | 1 << 13).cp(0x60, 1);
    g.cp(0x70, 1 | 4 << 1 | 1 << 13 | 5 << 14 | 1 << 21 | 4 << 22);
}

#[test]
fn a_textured_quad_samples_its_texture() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    g.0.extend([0x80, 0, 4]);
    for (x, y, s, t) in [(0.0f32, 0.0f32, 0.0f32, 0.0f32), (160.0, 0.0, 1.0, 0.0), (160.0, 160.0, 1.0, 1.0), (0.0, 160.0, 0.0, 1.0)] {
        for f in [x, y, 0.0] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend([255u8; 4]);
        for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
    }
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [255, 0, 0, 255]);
    assert_eq!(hw.gpu.efb.get_color(130, 130, 0), [0, 0, 255, 255]);
    assert_eq!(hw.gpu.efb.get_color(170, 30, 0), [0, 0, 0, 255], "outside the quad");
}

#[test]
fn the_efb_copies_to_the_xfb_as_yuyv_and_clears() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255, 0, 0, 255]), (640.0, 0.0, 0.0, [255, 0, 0, 255]), (0.0, 480.0, 0.0, [255, 0, 0, 255])]);
    g.bp(0x49, 0).bp(0x4A, 639 | 479 << 10).bp(0x4B, 0x10_0000 >> 5).bp(0x4D, 640 * 2 / 32).bp(0x4E, 256);
    g.bp(0x53, 21 << 12 | 22 << 18).bp(0x54, 21);
    g.bp(0x4F, 0x00FF).bp(0x50, 0x0000).bp(0x51, 0xFF_FFFF);
    g.bp(0x52, 1 << 14 | 1 << 11); // to the XFB, then clear
    g.run(&mut hw);
    assert_eq!(hw.gpu.xfb_copies, 1);
    // red: Y 16 + 66 (rounded), V well above 128, U below
    let px = 0x10_0000 + (10 * 640 + 10) * 2;
    let (y, u) = (hw.ram[px], hw.ram[px + 1]);
    let v = hw.ram[px + 3];
    assert!((80..=83).contains(&y), "Y {y}");
    assert!(u < 110 && v > 230, "U {u} V {v}");
    // the black corner
    let px = 0x10_0000 + (470 * 640 + 630) * 2;
    assert_eq!(hw.ram[px], 16);
    // cleared to the clear colour (red, alpha 0)
    assert_eq!(hw.gpu.efb.get_color(10, 10, 0), [255, 0, 0, 255]);
    assert_eq!(hw.gpu.efb.get_color(630, 470, 0), [255, 0, 0, 255]);
}

#[test]
fn efb_texture_copies_round_trip_through_the_decoder() {
    use super::gpu::texture::decode_texel;
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255, 128, 0, 255]), (16.0, 0.0, 0.0, [255, 128, 0, 255]), (0.0, 16.0, 0.0, [255, 128, 0, 255])]);
    g.bp(0x49, 0).bp(0x4A, 15 | 15 << 10).bp(0x4B, 0x30_0000 >> 5).bp(0x4D, 16 * 4 * 4 / 32);
    // RGBA8 (6: field 6 * 2 + 0 = 12), then RGB565 (4) into another place
    g.bp(0x52, 12 << 3);
    g.run(&mut hw);
    let ram = hw.ram.clone();
    let px = decode_texel(&ram[0x30_0000..], 2, 2, 15, 6, &[], 0);
    assert_eq!(px, [255, 128, 0, 255]);
    let px = decode_texel(&ram[0x30_0000..], 15, 15, 15, 6, &[], 0);
    assert_eq!(px, [0, 0, 0, 255], "past the triangle");
    let mut g = Gx::default();
    g.bp(0x4B, 0x31_0000 >> 5).bp(0x4D, 16 * 2 * 4 / 32).bp(0x52, 8 << 3);
    g.run(&mut hw);
    let ram = hw.ram.clone();
    let px = decode_texel(&ram[0x31_0000..], 2, 2, 15, 4, &[], 0);
    assert_eq!(px, [255, 130, 0, 255], "565: green 128 -> 32 / 63 -> 130");
    // intensity (I8: format field 2, with the intensity bit and auto conversion)
    let mut g = Gx::default();
    g.bp(0x4B, 0x32_0000 >> 5).bp(0x4D, 16 * 4 / 32).bp(0x52, 2 << 3 | 1 << 15 | 1 << 16);
    g.run(&mut hw);
    let i = hw.ram[0x32_0000 + 2 * 8 + 2];
    assert_eq!(i as u32, (4096 + 66 * 255 + 129 * 128) >> 8);
}

#[test]
fn cpu_efb_peeks_and_pokes() {
    let mut hw = Hw::new(None, None);
    hw.write32(0xC800_0000 | 5 << 2 | 7 << 12, 0xFF12_3456);
    assert_eq!(hw.gpu.efb.get_color(5, 7, 0), [0x12, 0x34, 0x56, 255]);
    assert_eq!(hw.read32(0xC800_0000 | 5 << 2 | 7 << 12), 0xFF12_3456);
    hw.write32(0xC840_0000 | 5 << 2 | 7 << 12, 0x123);
    assert_eq!(hw.read32(0xC840_0000 | 5 << 2 | 7 << 12), 0x123);
}

#[test]
fn tev_combiner_math() {
    use super::gpu::raster::combine_for_test as c;
    // d + lerp(a, b, c): a 0, b 200, c 128 (half) -> 100 (with c + c>>7 = 129)
    assert_eq!(c([0, 200, 128, 0], 0), (200 * 129 + 128) >> 8);
    // scale 2, bias +128 (wraps the d term)
    assert_eq!(c([0, 0, 0, 10], 1 << 16 | 1 << 20), (10 + 128) << 1);
    // subtract
    // (the rounding term goes in before the negation: -(25600 + 127) >> 8 = -101)
    assert_eq!(c([0, 100, 255, 200], 1 << 18), 99);
    // divide by 2
    assert_eq!(c([0, 0, 0, 100], 3 << 20), 50);
}

#[test]
fn lighting_with_a_directional_light() {
    use super::gpu::vertex::{transform, InVertex};
    let mut xf = vec![0u32; super::gpu::vertex::XF_SIZE];
    let id = [1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    for (i, f) in id.iter().enumerate() { xf[i] = f.to_bits(); }
    for (i, f) in [1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0].iter().enumerate() { xf[0x400 + i] = f.to_bits(); }
    xf[0x1026] = 1;
    // light 0: white, far along +z
    xf[0x603] = 0xFFFF_FFFF;
    for (i, f) in [0.0f32, 0.0, 1.0e6].iter().enumerate() { xf[0x60A + i] = f.to_bits(); }
    // channel 0: material register (grey), ambient register (black), light 0, clamp diffuse
    xf[0x100C] = 0x8080_80FF;
    xf[0x100A] = 0x0000_0000;
    xf[0x100E] = 1 << 1 | 1 << 2 | 2 << 7;
    let bp = [0u32; 0x100];
    let mut v = InVertex { normal: [[0.0, 0.0, 1.0], [0.0; 3], [0.0; 3]], ..Default::default() };
    let o = transform(&xf, &bp, &v);
    // (255 + 255 >> 7 = 256: full light keeps the material colour exactly)
    assert_eq!(o.color[0][0], 0x80);
    // facing away: black
    v.normal[0] = [0.0, 0.0, -1.0];
    assert_eq!(transform(&xf, &bp, &v).color[0][0], 0);
    // half-way (60 degrees): about half
    v.normal[0] = [0.866, 0.0, 0.5];
    let h = transform(&xf, &bp, &v).color[0][0];
    assert!((0x3E..=0x42).contains(&h), "{h:X}");
}

#[test]
fn indexed_positions_and_xf_loads_come_from_ram() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    // positions as s16 with 1 fraction bit in an array at 0x40000, stride 6; index8
    let pts: [(i16, i16); 3] = [(20, 20), (220, 20), (20, 220)];
    for (k, (x, y)) in pts.iter().enumerate() {
        let o = 0x4_0000 + k * 6;
        hw.ram[o..o + 2].copy_from_slice(&x.to_be_bytes());
        hw.ram[o + 2..o + 4].copy_from_slice(&y.to_be_bytes());
    }
    g.cp(0xA0, 0x4_0000).cp(0xB0, 6);
    g.cp(0x50, 2 << 9 | 1 << 13).cp(0x70, 1 | 3 << 1 | 1 << 4 | 1 << 13 | 5 << 14);
    // the position matrix via an indexed XF load (array 12): a translation by +100 in x
    let m = [1.0f32, 0.0, 0.0, 100.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, -0.25];
    for (i, f) in m.iter().enumerate() { hw.ram[0x5_0000 + 4 * i..0x5_0004 + 4 * i].copy_from_slice(&f.to_bits().to_be_bytes()); }
    g.cp(0xAC, 0x5_0000).cp(0xBC, 48);
    g.0.push(0x20);
    g.0.extend((0u32 << 16 | 11 << 12 | 0).to_be_bytes());
    g.0.extend([0x90, 0, 3]);
    for k in 0..3u8 { g.0.push(k); g.0.extend([0, 255, 0, 255]); }
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(130, 30, 0), [0, 255, 0, 255]);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [0, 0, 0, 255], "moved by the matrix");
    assert_eq!(hw.gpu.efb.get_color(250, 30, 0), [0, 0, 0, 255], "halved by the fraction bit");
    assert_eq!(hw.gpu.xf[11], (-0.25f32).to_bits(), "all 12 words loaded");
    // 0x28 loads from array 13
    for (i, f) in [2.0f32, 3.0, 4.0].iter().enumerate() { hw.ram[0x6_0000 + 4 * i..0x6_0004 + 4 * i].copy_from_slice(&f.to_bits().to_be_bytes()); }
    let mut g = Gx::default();
    g.cp(0xAD, 0x6_0000).cp(0xBD, 12);
    g.0.push(0x28);
    g.0.extend((2u32 << 12 | 0x400).to_be_bytes());
    g.run(&mut hw);
    assert_eq!(hw.gpu.xf[0x400..0x403], [2.0f32.to_bits(), 3.0f32.to_bits(), 4.0f32.to_bits()]);
}

#[test]
fn the_alpha_test_drops_pixels() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    g.bp(0xF3, 128 | 4 << 16 | 7 << 19); // alpha > 128 and always
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255, 0, 0, 100]), (100.0, 0.0, 0.0, [255, 0, 0, 100]), (0.0, 100.0, 0.0, [255, 0, 0, 100])]);
    gx_triangle(&mut g, [(200.0, 0.0, 0.0, [0, 255, 0, 200]), (300.0, 0.0, 0.0, [0, 255, 0, 200]), (200.0, 100.0, 0.0, [0, 255, 0, 200])]);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(10, 10, 0), [0, 0, 0, 255]);
    assert_eq!(hw.gpu.efb.get_color(210, 10, 0), [0, 255, 0, 255]);
}

#[test]
fn depth_less_draws_only_nearer() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    g.bp(0x40, 1 | 1 << 1 | 1 << 4); // less, update
    g.xff(0x1020, &[2.0 / 640.0, -1.0, -2.0 / 480.0, 1.0, 0.5, -0.5]);
    let tri = |g: &mut Gx, z: f32, c: [u8; 4]| gx_triangle(g, [(0.0, 0.0, z, c), (100.0, 0.0, z, c), (0.0, 100.0, z, c)]);
    tri(&mut g, 0.5, [255, 0, 0, 255]);
    tri(&mut g, -0.5, [0, 255, 0, 255]); // nearer: drawn
    tri(&mut g, -0.5, [0, 0, 255, 255]); // equal: not drawn with less
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(10, 10, 0), [0, 255, 0, 255]);
}

#[test]
fn tev_registers_and_swap_tables() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    // c0 = (255, 0, 32, 64): RA at E2, BG at E3
    g.bp(0xE2, 255 | 64 << 12).bp(0xE3, 32 | 0 << 12);
    // konst 1 (type bit 23) = something else, mustn't land in c0
    g.bp(0xE4, 7 | 7 << 12 | 1 << 23);
    g.bp(0xC0, 15 << 12 | 15 << 8 | 15 << 4 | 2 | 1 << 19); // colour = c0
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [0; 4]), (100.0, 0.0, 0.0, [0; 4]), (0.0, 100.0, 0.0, [0; 4])]);
    g.run(&mut hw);
    assert_eq!(hw.gpu.tev_regs[1], [255, 0, 32, 64]);
    assert_eq!(hw.gpu.konst[2], [7, 0, 0, 7]);
    assert_eq!(hw.gpu.efb.get_color(10, 10, 0), [255, 0, 32, 255]);
    // a textured quad through swap table 1 (red and blue swapped) for the texture
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    g.bp(0xF8, 2 | 1 << 2).bp(0xF9, 0 | 3 << 2);
    g.bp(0xC1, 7 << 13 | 7 << 10 | 7 << 7 | 5 << 4 | 1 << 19 | 1 << 2);
    gx_quad(&mut g, 160.0, 1.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [0, 0, 255, 255]);
}

/// A textured quad from (0, 0) to (size, 160), s from 0 to `s_max`
fn gx_quad(g: &mut Gx, size: f32, s_max: f32) {
    g.0.extend([0x80, 0, 4]);
    for (x, y, s, t) in [(0.0f32, 0.0f32, 0.0f32, 0.0f32), (size, 0.0, s_max, 0.0), (size, 160.0, s_max, 1.0), (0.0, 160.0, 0.0, 1.0)] {
        for f in [x, y, 0.0] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend([255u8; 4]);
        for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
    }
}

#[test]
fn texture_wrap_modes() {
    for (mode, expect) in [(0u32, [0, 0, 255, 255]), (1, [255, 0, 0, 255])] {
        let mut hw = Hw::new(None, None);
        let mut g = gx_screen();
        gx_textured(&mut g, &mut hw);
        g.bp(0x80, mode | mode << 2);
        gx_quad(&mut g, 320.0, 2.0);
        g.run(&mut hw);
        // s = 1.25 there: clamped to the right edge (blue), or repeated into the left (red)
        assert_eq!(hw.gpu.efb.get_color(200, 30, 0), expect, "wrap mode {mode}");
    }
}

#[test]
fn projected_texture_coordinates_divide_by_q() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    // STQ from a matrix whose third row gives q = 2
    g.xf(0x1040, &[5 << 7 | 1 << 1]);
    g.xff(60 * 4, &[1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0]);
    gx_quad(&mut g, 160.0, 2.0);
    g.run(&mut hw);
    // s / q runs 0 to 1: x 60 is still in the red half
    assert_eq!(hw.gpu.efb.get_color(60, 30, 0), [255, 0, 0, 255]);
    assert_eq!(hw.gpu.efb.get_color(100, 30, 0), [0, 0, 255, 255]);
}

#[test]
fn texture_coordinates_are_perspective_correct() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    // perspective: x' = x, y' = y, w = -z
    g.xff(0x1020, &[1.0, 0.0, 1.0, 0.0, 0.0, -0.5]);
    g.xf(0x1026, &[0]);
    g.0.extend([0x80, 0, 4]);
    for (x, y, z, s, t) in [(-1.0f32, -0.5f32, -1.0f32, 0.0f32, 0.0f32), (1.0, -1.5, -3.0, 1.0, 0.0), (1.0, 1.5, -3.0, 1.0, 1.0), (-1.0, 0.5, -1.0, 0.0, 1.0)] {
        for f in [x, y, z] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend([255u8; 4]);
        for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
    }
    g.run(&mut hw);
    // s = 0.5 is at the world midpoint (screen x 320); linear in screen space would put
    // it near x 213: x 272 is still the red half
    assert_eq!(hw.gpu.efb.get_color(272, 240, 0), [255, 0, 0, 255]);
    assert_eq!(hw.gpu.efb.get_color(360, 240, 0), [0, 0, 255, 255]);
}

#[test]
#[ignore]
fn bench_fill_rate() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    g.bp(0x80, 1 | 1 << 2 | 1 << 4 | 1 << 7); // repeat, bilinear
    for _ in 0..20 {
        g.0.extend([0x80, 0, 4]);
        for (x, y, s, t) in [(0.0f32, 0.0f32, 0.0f32, 0.0f32), (640.0, 0.0, 4.0, 0.0), (640.0, 480.0, 4.0, 3.0), (0.0, 480.0, 0.0, 3.0)] {
            for f in [x, y, 0.0] { g.0.extend(f.to_bits().to_be_bytes()); }
            g.0.extend([255u8; 4]);
            for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
        }
    }
    let t = std::time::Instant::now();
    g.run(&mut hw);
    let e = t.elapsed();
    println!("{} pixels in {:?}: {:.1} Mpixel/s", hw.gpu.pixels, e, hw.gpu.pixels as f64 / e.as_secs_f64() / 1e6);
}

/// A busier scene for speed work: a 64x64 bilinear repeating texture, two TEV stages
/// (texture x colour, then passed on), z test + write, alpha blending, three layered
/// screen-size quads and a grid of small triangles (`cells` x `cells` of them per side)
fn gx_scene(hw: &mut Hw, cells: usize) -> Gx {
    let mut g = gx_screen();
    gx_textured(&mut g, hw);
    let mut tex = vec![0u8; 64 * 64 * 2];
    for y in 0..64u32 { for x in 0..64u32 {
        let v: u16 = ((x >> 1) << 11 | (y) << 5 | ((x ^ y) & 31)) as u16;
        let o = ((((y / 4) * 16 + x / 4) * 16 + (y % 4) * 4 + x % 4) * 2) as usize;
        tex[o..o + 2].copy_from_slice(&v.to_be_bytes());
    } }
    hw.ram[0x20_0000..0x20_0000 + tex.len()].copy_from_slice(&tex);
    g.bp(0x88, 63 | 63 << 10 | 4 << 20);
    g.bp(0x30, 63).bp(0x31, 63);
    g.bp(0x80, 1 | 1 << 2 | 1 << 4 | 1 << 7); // repeat, bilinear
    g.bp(0x00, 1 | 1 << 4 | 1 << 10); // 1 texgen, 1 colour, 2 stages
    g.bp(0x28, 1 << 6 | (0 << 7) << 12); // stage 0: tex 0, colour 0; stage 1: colour 0, no texture
    g.bp(0xC0, 15 << 12 | 8 << 8 | 10 << 4 | 15 | 1 << 19); // tex x ras
    g.bp(0xC1, 7 << 13 | 7 << 10 | 7 << 7 | 5 << 4 | 1 << 19);
    g.bp(0xC2, 15 << 12 | 15 << 8 | 15 << 4 | 0 | 1 << 19); // prev
    g.bp(0xC3, 7 << 13 | 7 << 10 | 7 << 7 | 0 | 1 << 19);
    g.xff(0x1020, &[2.0 / 640.0, -1.0, -2.0 / 480.0, 1.0, 0.5, -0.5]); // (z varies)
    g.bp(0x40, 1 | 3 << 1 | 1 << 4); // z: lequal, write
    g.bp(0x41, 1 | 1 << 3 | 1 << 4 | 5 << 5 | 4 << 8); // blend src alpha / inv src alpha
    let vert = |g: &mut Gx, x: f32, y: f32, z: f32, c: [u8; 4], s: f32, t: f32| {
        for f in [x, y, z] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend(c);
        for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
    };
    for layer in 0..3 {
        let z = -0.2 - 0.2 * layer as f32;
        g.0.extend([0x80, 0, 4]);
        let c = [255, 200 - 60 * layer as u8, 100, 160];
        for (x, y, s, t) in [(0.0f32, 0.0f32, 0.0f32, 0.0f32), (640.0, 0.0, 5.0, 0.0), (640.0, 480.0, 5.0, 3.7), (0.0, 480.0, 0.0, 3.7)] {
            vert(&mut g, x, y, z, c, s + layer as f32 * 0.3, t);
        }
    }
    let (cw, ch) = (640.0 / cells as f32, 480.0 / cells as f32);
    let n = cells * cells * 6;
    g.0.extend([0x90, (n >> 8) as u8, n as u8]);
    for j in 0..cells { for i in 0..cells {
        let (x0, y0) = (i as f32 * cw, j as f32 * ch);
        let z = -0.1 - 0.8 * ((i * 7 + j * 13) % 17) as f32 / 17.0;
        let c = [(i * 9) as u8, (j * 11) as u8, 255, (100 + (i + j) * 3) as u8];
        let q = [(x0, y0), (x0 + cw, y0), (x0 + cw, y0 + ch), (x0, y0 + ch)];
        for k in [0, 1, 2, 0, 2, 3] {
            let (x, y) = q[k];
            vert(&mut g, x, y, z, c, x / 97.0, y / 89.0);
        }
    } }
    g
}

fn efb_hash(hw: &Hw) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for &v in hw.gpu.efb.color.iter().chain(hw.gpu.efb.depth.iter()) {
        for b in v.to_le_bytes() { h ^= b as u64; h = h.wrapping_mul(0x100000001b3); }
    }
    h
}

/// The scene's pixels, fixed before the speed work: faster drawing must not change them
#[test]
fn the_busy_scene_draws_the_same_pixels() {
    let mut hw = Hw::new(None, None);
    let g = gx_scene(&mut hw, 12);
    g.run(&mut hw);
    assert!(hw.gpu.pixels > 800_000, "{}", hw.gpu.pixels);
    assert_eq!(hw.gpu.efb.get_color(333, 222, 0), [98, 71, 20, 255]);
    assert_eq!(hw.gpu.efb.get_depth(600, 450), 0x12D2D2);
    assert_eq!(efb_hash(&hw), 11979416675490145309);
}

/// (cargo test --release bench_scene -- --ignored --nocapture)
#[test]
#[ignore]
fn bench_scene() {
    for threads in [1, 0] {
        let mut hw = Hw::new(None, None);
        if threads != 0 { hw.gpu.threads = threads; }
        let g = gx_scene(&mut hw, 40);
        let t = std::time::Instant::now();
        for _ in 0..5 { g.run(&mut hw); }
        let e = t.elapsed();
        println!("scene, {} threads: {} pixels in {:?}: {:.1} Mpixel/s, {:.1} ms a pass", hw.gpu.threads, hw.gpu.pixels, e, hw.gpu.pixels as f64 / e.as_secs_f64() / 1e6, e.as_secs_f64() * 200.0);
    }
}

/// Drawing in bands on threads gives exactly what one thread draws
#[test]
fn any_number_of_threads_draws_the_same_pixels() {
    for n in [1, 3, 7, 16] {
        let mut hw = Hw::new(None, None);
        hw.gpu.threads = n;
        let g = gx_scene(&mut hw, 12);
        g.run(&mut hw);
        assert_eq!(efb_hash(&hw), 11979416675490145309, "{n} threads");
    }
}

/// Queued triangles are drawn before the CPU reads the EFB
#[test]
fn an_efb_peek_sees_what_was_drawn_before_it() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [0, 255, 0, 255]), (640.0, 0.0, 0.0, [0, 255, 0, 255]), (0.0, 480.0, 0.0, [0, 255, 0, 255])]);
    { let Hw { gpu, ram, .. } = &mut hw; gpu.parse_for_test(&g.0, ram); }
    assert_eq!(hw.gpu.pixels, 0, "still queued");
    assert_eq!(hw.read32(0x0800_0000 + (10 << 2) + (10 << 12)) & 0xFF_FFFF, 0x00FF00);
    assert!(hw.gpu.pixels > 0);
}

/// A second scene for the rest of the pipeline: mipmaps (linear between levels, a
/// minified texture), konst colours, a compare-mode stage, a colour register, an
/// indirect stage
fn gx_scene2(hw: &mut Hw) -> Gx {
    let mut g = gx_scene(hw, 10);
    let mut x = 0x1234_5678u32;
    for k in 0..12 * 1024 { x ^= x << 13; x ^= x >> 17; x ^= x << 5; hw.ram[0x20_0000 + k] = x as u8; }
    g.bp(0x80, 1 | 1 << 2 | 1 << 4 | 6 << 5); // repeat, linear, mipmaps linear
    g.bp(0x84, 96 << 8);
    g.bp(0x00, 1 | 1 << 4 | 2 << 10 | 1 << 16); // 1 texgen, 1 colour, 3 stages, 1 indirect
    g.bp(0x28, 1 << 6 | (1 << 6) << 12);
    g.bp(0x29, 0);
    g.bp(0xC2, 14 << 12 | 0 << 8 | 8 << 4 | 15 | 3 << 16 | 1 << 20 | 1 << 19); // compare GR16: (k0 > prev) ? tex : 0
    g.bp(0xC3, 6 << 13 | 0 << 10 | 5 << 7 | 7 << 4 | 1 << 19); // lerp(konst, prev, ras alpha)
    g.bp(0xC4, 13 << 12 | 4 << 8 | 11 << 4 | 0 | 1 << 19); // prev + lerp(128, c0, ras alpha)
    g.bp(0xC5, 7 << 13 | 7 << 10 | 7 << 7 | 0 | 1 << 19);
    g.bp(0xE0, 200 | 90 << 12 | 1 << 23).bp(0xE1, 40 | 120 << 12 | 1 << 23); // k0
    g.bp(0xE2, 30 | 255 << 12).bp(0xE3, 220 | 10 << 12); // c0
    g.bp(0xF6, 1 << 2 | 12 << 14 | 16 << 19);
    g.bp(0x27, 0).bp(0x25, 1 | 1 << 4);
    g.bp(0x10, 1 << 4 | 1 << 5 | 1 << 9).bp(0x11, 0).bp(0x12, 0);
    g.bp(0x06, 100 | 50 << 11 | 1 << 22).bp(0x07, 30 | (0x800 - 20) << 11 | 1 << 22).bp(0x08, 1 << 22);
    // minified: about 6 texels a pixel
    g.0.extend([0x80, 0, 4]);
    for (x, y, s, t) in [(0.0f32, 0.0f32, 0.0f32, 0.0f32), (640.0, 0.0, 60.0, 0.0), (640.0, 480.0, 60.0, 45.0), (0.0, 480.0, 0.0, 45.0)] {
        for f in [x, y, -0.95] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend([180u8, 220, 90, 120]);
        for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
    }
    g
}

/// The second scene's pixels, fixed by the drawing code as it was before the speed work
#[test]
fn the_second_scene_draws_the_same_pixels() {
    for n in [1, 7] {
        let mut hw = Hw::new(None, None);
        hw.gpu.threads = n;
        let g = gx_scene2(&mut hw);
        g.run(&mut hw);
        assert_eq!(hw.gpu.efb.get_color(321, 123, 0), [196, 95, 134, 255]);
        assert_eq!(efb_hash(&hw), 631740508701670029, "{n} threads");
    }
}

/// A texture whose bytes change is decoded again (the cache goes by its bytes)
#[test]
fn a_texture_changed_in_ram_is_drawn_new() {
    let mut hw = Hw::new(None, None);
    let quad = |g: &mut Gx| {
        g.0.extend([0x80, 0, 4]);
        for (x, y, s, t) in [(0.0f32, 0.0f32, 0.0f32, 0.0f32), (160.0, 0.0, 1.0, 0.0), (160.0, 160.0, 1.0, 1.0), (0.0, 160.0, 0.0, 1.0)] {
            for f in [x, y, 0.0] { g.0.extend(f.to_bits().to_be_bytes()); }
            g.0.extend([255u8; 4]);
            for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
        }
    };
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    quad(&mut g);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [255, 0, 0, 255]);
    // texels 0-3 of every row green now (RGB565 07E0)
    for b in 0..2 { for k in 0..16 { hw.ram[0x20_0000 + b * 64 + 2 * k..][..2].copy_from_slice(&0x07E0u16.to_be_bytes()); } }
    let mut g = Gx::default();
    g.bp(0x66, 0); // (GXInvalidateTexAll)
    quad(&mut g);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [0, 255, 0, 255]);
}

fn gx_quad160(g: &mut Gx, x0: f32) {
    g.0.extend([0x80, 0, 4]);
    for (x, y, s, t) in [(x0, 0.0f32, 0.0f32, 0.0f32), (x0 + 160.0, 0.0, 1.0, 0.0), (x0 + 160.0, 160.0, 1.0, 1.0), (x0, 160.0, 0.0, 1.0)] {
        for f in [x, y, 0.0] { g.0.extend(f.to_bits().to_be_bytes()); }
        g.0.extend([255u8; 4]);
        for f in [s, t] { g.0.extend(f.to_bits().to_be_bytes()); }
    }
}

/// A texture-cache invalidate (GXInvalidateTexAll) draws what's queued first: drawing
/// queued before it reads the texture as it was
#[test]
fn queued_draws_read_textures_from_before_an_invalidate() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    gx_quad160(&mut g, 0.0);
    g.bp(0x66, 0);
    { let Hw { gpu, ram, .. } = &mut hw; gpu.parse_for_test(&g.0, ram); }
    for b in 0..2 { for k in 0..16 { hw.ram[0x20_0000 + b * 64 + 2 * k..][..2].copy_from_slice(&0x07E0u16.to_be_bytes()); } }
    let mut g = Gx::default();
    gx_quad160(&mut g, 200.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [255, 0, 0, 255], "drawn before the change");
    assert_eq!(hw.gpu.efb.get_color(230, 30, 0), [0, 255, 0, 255]);
}

/// A palette change is a texture change for the cache
#[test]
fn a_new_palette_redraws_a_ci_texture() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    hw.ram[0x20_0000..0x20_0040].fill(1); // 8x8 CI8, all index 1
    g.bp(0x88, 7 | 7 << 10 | 9 << 20).bp(0x98, 0x200 | 1 << 10); // CI8, palette at TMEM 40000, RGB565
    let pal = |hw: &mut Hw, c: u16, g: &mut Gx| {
        hw.ram[0x21_0002..0x21_0004].copy_from_slice(&c.to_be_bytes());
        g.bp(0x64, 0x21_0000 >> 5).bp(0x65, 0x200 | 1 << 10);
    };
    pal(&mut hw, 0xF800, &mut g);
    gx_quad160(&mut g, 0.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [255, 0, 0, 255]);
    let mut g = Gx::default();
    pal(&mut hw, 0x001F, &mut g);
    gx_quad160(&mut g, 0.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [0, 0, 255, 255]);
}

/// A palette load between draws doesn't have to draw the queue: each batch got its
/// textures as it was queued. With the texture cache off (read from TMEM as drawn) it does.
#[test]
fn palette_loads_between_draws_keep_the_queue_and_each_draw_its_palette() {
    for cache in [true, false] {
        let mut hw = Hw::new(None, None);
        hw.gpu.tex_cache_on = cache;
        let mut g = gx_screen();
        gx_textured(&mut g, &mut hw);
        hw.ram[0x20_0000..0x20_0040].fill(1); // 8x8 CI8, all index 1
        g.bp(0x88, 7 | 7 << 10 | 9 << 20).bp(0x98, 0x200 | 1 << 10);
        hw.ram[0x21_0002..0x21_0004].copy_from_slice(&0xF800u16.to_be_bytes());
        hw.ram[0x21_1002..0x21_1004].copy_from_slice(&0x001Fu16.to_be_bytes());
        g.bp(0x64, 0x21_0000 >> 5).bp(0x65, 0x200 | 1 << 10);
        gx_quad160(&mut g, 0.0);
        g.bp(0x64, 0x21_1000 >> 5).bp(0x65, 0x200 | 1 << 10);
        gx_quad160(&mut g, 200.0);
        // (a palette load before anything is queued draws nothing either way)
        let before = hw.gpu.stats.flushes;
        g.run(&mut hw);
        assert_eq!(hw.gpu.efb.get_color(30, 30, 0), [255, 0, 0, 255], "cache {cache}");
        assert_eq!(hw.gpu.efb.get_color(230, 30, 0), [0, 0, 255, 255], "cache {cache}");
        let flushes = hw.gpu.stats.flushes - before;
        assert_eq!(flushes, if cache { 1 } else { 2 }, "cache {cache}: only the end draws, unless TMEM is read as drawn");
    }
}

/// The texture cache keys on what decoding reads: a RAM texture drawn with other TMEM
/// regions or palette registers (not a CI format), or with the bytes after it changed, isn't
/// decoded again; a change in its own bytes is
#[test]
fn the_texture_cache_decodes_a_texture_again_only_when_its_own_bytes_change() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    gx_textured(&mut g, &mut hw);
    gx_quad160(&mut g, 0.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.stats.decodes, 1);
    let mut g = Gx::default();
    // other TMEM regions and palette, and the bytes just after the texture
    hw.ram[0x20_0080..0x20_0100].fill(0x55);
    g.bp(0x8C, 0x1234 | 3 << 15).bp(0x90, 0x777).bp(0x98, 0x155).bp(0x66, 0);
    gx_quad160(&mut g, 200.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.stats.decodes, 1, "the same texels");
    assert_eq!(hw.gpu.efb.get_color(230, 30, 0), [255, 0, 0, 255]);
    // its own last byte
    hw.ram[0x20_007F] ^= 0xFF;
    let mut g = Gx::default();
    g.bp(0x66, 0);
    gx_quad160(&mut g, 400.0);
    g.run(&mut hw);
    assert_eq!(hw.gpu.stats.decodes, 2);
}

/// Flushes are cut into more bands than threads; any count of threads draws the same
#[test]
fn a_flush_draws_the_same_on_any_number_of_threads_with_its_bands_shared_out() {
    let mut hashes = Vec::new();
    for threads in [1, 2, 5, 16] {
        let mut hw = Hw::new(None, None);
        hw.gpu.threads = threads;
        let g = gx_scene2(&mut hw);
        g.run(&mut hw);
        let st = hw.gpu.stats;
        assert!(st.flushes >= 1 && st.raster > std::time::Duration::ZERO);
        assert!(st.all_threads >= st.busiest);
        hashes.push(efb_hash(&hw));
    }
    assert!(hashes.windows(2).all(|w| w[0] == w[1]), "{hashes:x?}");
}

/// Bands start on even rows (a 2x2 block stays in one band)
#[test]
fn drawing_bands_start_on_even_rows() {
    for n in 1..=16 {
        let s = gpu::band_starts(n);
        assert_eq!(s.len(), n);
        assert_eq!(s[0], 0);
        assert!(s.iter().all(|y| y % 2 == 0), "{s:?}");
        assert!(s.windows(2).all(|w| w[0] < w[1]));
    }
}

/// The queue is drawn before it grows past a few screens' worth
#[test]
fn a_long_queue_is_drawn_without_waiting() {
    let mut hw = Hw::new(None, None);
    let mut g = gx_screen();
    for _ in 0..20 { gx_triangle(&mut g, [(0.0, 0.0, 0.0, [9; 4]), (1280.0, 0.0, 0.0, [9; 4]), (0.0, 960.0, 0.0, [9; 4])]); }
    { let Hw { gpu, ram, .. } = &mut hw; gpu.parse_for_test(&g.0, ram); }
    assert!(hw.gpu.pixels > 0);
}

/// A frame's drawing is finished by its end
#[test]
fn whats_queued_is_drawn_by_the_end_of_the_frame() {
    let dol = test_dol(&[li(3, 0), 0x3863_0001, 0x4BFF_FFFC]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [9; 4]), (64.0, 0.0, 0.0, [9; 4]), (0.0, 64.0, 0.0, [9; 4])]);
    { let Hw { gpu, ram, .. } = &mut sys.hw; gpu.parse_for_test(&g.0, ram); }
    assert_eq!(sys.hw.gpu.pixels, 0);
    sys.run_frame(0);
    assert!(sys.hw.gpu.pixels > 0);
}

#[test]
fn idle_loops_are_found_and_others_arent() {
    use super::idle::decode;
    // Wind Waker / Luigi's Mansion's flag waits, PPCHalt's endless loop
    assert!(decode(&[0x800D_9950, 0x2800_0000, 0x4182_FFF8]).is_some());
    assert!(decode(&[0x800D_1698, 0x2800_0000, 0x4182_FFF8]).is_some());
    assert!(decode(&[0x6000_0000, 0x3860_0000, 0x6000_0000, 0x4BFF_FFF4]).is_some());
    // a mask of the loaded value first
    assert!(decode(&[0x8003_0000, 0x5404_07FF, 0x4182_FFF8]).is_some(), "lwz r0; rlwinm. r4, r0, 0, 31, 31; beq");
    // not idle: a counter, a load into its own base, CTR, a call, the wrong target,
    // a register carried round
    assert!(decode(&[0x3884_0001, 0x2804_0010, 0x4180_FFF8]).is_none(), "addi r4, r4, 1");
    assert!(decode(&[0x8063_0000, 0x2803_0000, 0x4082_FFF8]).is_none(), "lwz r3, 0(r3)");
    assert!(decode(&[0x8003_0000, 0x2800_0000, 0x4200_FFF8]).is_none(), "bdnz");
    assert!(decode(&[0x8003_0000, 0x2800_0000, 0x4182_FFF9]).is_none(), "beql");
    assert!(decode(&[0x8003_0000, 0x2800_0000, 0x4182_FFF4]).is_none(), "beq to before the loop");
    assert!(decode(&[0x2800_0000, 0x8003_0000, 0x4182_FFF8]).is_none(), "r0 compared, then loaded for next time");
    assert!(decode(&[0x9003_0000, 0x2800_0000, 0x4182_FFF8]).is_none(), "a store");
}

#[test]
fn an_idle_loop_on_hardware_registers_isnt_skipped() {
    let mut hw = Hw::new(None, None);
    for (k, w) in [0x8009_0000u32, 0x2800_0000, 0x4182_FFF8].iter().enumerate() { hw.set_ram32(0x8000_4000 + 4 * k as u32, *w); }
    let mut c = super::idle::IdleCache::default();
    let mut gpr = [0u32; 32];
    gpr[9] = 0xCC00_5000;
    assert!(!c.check(&hw, 0x8000_4000, 0x8000_4008, &gpr), "a load from 0C00_5000");
    gpr[9] = 0x8000_5000;
    assert!(c.check(&hw, 0x8000_4000, 0x8000_4008, &gpr));
    assert!(!c.check(&hw, 0x8000_4000, 0x8000_4004, &gpr), "not from the branch");
    // the code changing is seen
    hw.set_ram32(0x8000_4004, 0x3884_0001);
    assert!(!c.check(&hw, 0x8000_4000, 0x8000_4008, &gpr));
}

/// A game waiting on a flag: the wait is skipped, and the frames take as long in game time
#[test]
fn waiting_on_a_flag_skips_to_the_next_event() {
    // r3 = 80005000 (CAFEF00D there); loop: lwz r0, 0(r3); cmplwi r0, 0; bne loop
    let wait = test_dol(&[0x3C60_8000, 0x6063_5000, 0x8003_0000, 0x2800_0000, 0x4082_FFF8]);
    // the same with a counter in it (not idle)
    let busy = test_dol(&[0x3C60_8000, 0x6063_5000, 0x8003_0000, 0x3884_0001, 0x2800_0000, 0x4082_FFF4]);
    let mut a = GcSystem::from_rom(&wait, "t.dol", &[]).unwrap();
    let mut b = GcSystem::from_rom(&busy, "t.dol", &[]).unwrap();
    for _ in 0..3 { a.run_frame(0); b.run_frame(0); }
    assert!(a.idle_cycles > a.cpu.cycles / 2, "{} of {}", a.idle_cycles, a.cpu.cycles);
    assert_eq!(b.idle_cycles, 0);
    let (ca, cb) = (a.cpu.cycles as i64, b.cpu.cycles as i64);
    assert!((ca - cb).abs() < 4 * SLICE as i64, "{ca} {cb}");
    assert!(b.cpu.gpr[4] > 1000);
}

/// Skipping a wait still lets the interrupt that ends it arrive (a decrementer handler
/// clearing the flag)
#[test]
fn an_interrupt_still_ends_a_skipped_wait() {
    let dol = test_dol(&[
        0x3C60_8000, 0x6063_5000, // r3 = 80005000 (CAFEF00D there)
        0x3C80_0001, 0x7C96_03A6, // dec = 10000
        0x7CA0_00A6, 0x60A5_8000, 0x7CA0_0124, // MSR.EE on
        0x8003_0000, 0x2800_0000, 0x4082_FFF8, // wait while the flag isn't 0
        0x38E0_0001, 0x4800_0000, // r7 = 1, then stop here
    ]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    // the decrementer handler: clear the flag
    for (k, w) in [0x3CA0_8000u32, 0x38C0_0000, 0x90C5_5000, 0x4C00_0064].iter().enumerate() { sys.hw.set_ram32(0x8000_0900 + 4 * k as u32, *w); }
    sys.run_frame(0);
    assert_eq!(sys.cpu.gpr[7], 1, "the wait ended (pc {:08X})", sys.cpu.pc);
    assert!(sys.idle_cycles > 0);
}

/// A halted game (PPCHalt) is noticed once, and its loop counts as idle
#[test]
fn a_game_that_halts_is_logged() {
    let dol = test_dol(&[0x7C00_04AC, 0x6000_0000, 0x3860_0000, 0x6000_0000, 0x4BFF_FFF4]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.run_frame(0);
    assert!(sys.halt_logged);
    assert!(sys.idle_cycles > sys.cpu.cycles / 2);
    assert!(super::idle::is_halt(&sys.hw, 0x8000_3104));
    assert!(!super::idle::is_halt(&sys.hw, 0x8000_3108));
}

/// mtspr WPAR empties the gather pipe (GXResetWriteGatherPipe at GXBeginDisplayList), so a
/// display list starts with its own bytes and its size doesn't depend on what the main FIFO
/// left in the pipe (Paper Mario builds each list twice and sized its buffer from the first
/// pass: different leftovers made the second pass overrun the heap)
#[test]
fn writing_wpar_empties_the_gather_pipe() {
    let wpar = 921u32;
    let mtspr = |rs: u32, spr: u32| 31 << 26 | rs << 21 | ((spr & 31) << 5 | spr >> 5) << 11 | 467 << 1;
    let mut code = vec![
        0x3C60_CC00, 0x6063_8000, // r3 = the gather pipe
        0x3880_1234,              // r4 = 0x1234
    ];
    code.extend([0x9083_0000u32; 5]); // 20 bytes left in the pipe
    code.extend([
        0x3CA0_CC00, 0x60A5_3000, // r5 = PI
        0x3CC0_0010,              // r6 = 0x00100000, the list
        0x90C5_000C,              // FIFO base
        0x38E6_1000, 0x90E5_0010, // FIFO end
        0x90C5_0014,              // write pointer
        0x3D00_0C00, 0x6108_8000, mtspr(8, wpar),
        0x3C80_AAAA,              // r4 = AAAA0000: 16 bytes of list
    ]);
    code.extend([0x9083_0000u32; 4]);
    code.push(0x3880_0000); // the flush: 32 zero bytes
    code.extend([0x9083_0000u32; 8]);
    code.extend([0x8125_0014, 0x4800_0000]); // r9 = the write pointer; stop
    let dol = test_dol(&code);
    for jit in [false, true] {
        let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
        sys.jit_on = jit;
        sys.run_frame(0);
        assert_eq!(sys.cpu.gpr[9] & 0x03FF_FFFF, 0x0010_0020, "JIT {jit}: one block (20 stale bytes would make two)");
        assert_eq!(sys.hw.ram32(0x8010_0000), 0xAAAA_0000, "JIT {jit}: the list's own first word");
        assert_eq!(sys.hw.ram32(0x8010_0010), 0, "JIT {jit}: then the flush");
    }
}

/// At a halt: the call chain up the stack, and the CPU state and RAM for a closer look
#[test]
fn a_halt_saves_the_call_chain_and_ram() {
    let dol = test_dol(&[0x7C00_04AC, 0x6000_0000, 0x3860_0000, 0x6000_0000, 0x4BFF_FFF4]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.run_frame(0);
    // two frames: r1 -> 81000100 (LR 80004444 saved at +4) -> 81000200 (LR 80005555) -> 0
    sys.cpu.gpr[1] = 0x8100_0000;
    sys.cpu.spr[crate::common::cpu::gekko::SPR_LR] = 0x8000_3333;
    sys.hw.set_ram32(0x8100_0000, 0x8100_0100);
    sys.hw.set_ram32(0x8100_0100, 0x8100_0200);
    sys.hw.set_ram32(0x8100_0104, 0x8000_4444);
    sys.hw.set_ram32(0x8100_0200, 0);
    sys.hw.set_ram32(0x8100_0204, 0x8000_5555);
    assert_eq!(sys.call_chain(), vec![0x8000_3333, 0x8000_4444, 0x8000_5555]);
    // a chain that doesn't go up stops
    sys.hw.set_ram32(0x8100_0200, 0x8100_0100);
    assert_eq!(sys.call_chain(), vec![0x8000_3333, 0x8000_4444, 0x8000_5555]);
    let d = sys.halt_dump();
    assert_eq!(&d[..8], b"GCHALT01");
    let b = miniz_oxide::inflate::decompress_to_vec(&d[8..]).unwrap();
    let u = |k: usize| u32::from_le_bytes(b[4 * k..4 * k + 4].try_into().unwrap());
    assert_eq!(u(0), sys.cpu.pc);
    assert_eq!(u(4 + 1), 0x8100_0000, "r1");
    assert_eq!(u(4 + 32 + 8), 0x8000_3333, "LR");
    let ram = &b[4 * (4 + 32 + 1024) + 32 * 16..];
    assert_eq!(ram.len(), 0x0180_0000);
    assert_eq!(&ram[0x0100_0104..0x0100_0108], &0x8000_4444u32.to_be_bytes());
}

#[test]
fn the_sdk_threads_are_listed_with_where_they_wait() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    // two OSThreads on the active list: 81100000 (current, running) -> 81100400 (waiting)
    let (a, b) = (0x8110_0000u32, 0x8110_0400u32);
    sys.hw.set_ram32(0x8000_00DC, a);
    sys.hw.set_ram32(0x8000_00E4, a);
    sys.hw.set_ram32(a + 0x2C8, 2 << 16);
    sys.hw.set_ram32(a + 0x2D0, 16);
    sys.hw.set_ram32(a + 0x2FC, b);
    sys.hw.set_ram32(b + 0x2C8, 4 << 16);
    sys.hw.set_ram32(b + 0x2D0, 10);
    sys.hw.set_ram32(b + 0x2DC, 0x8063_BEC0);
    sys.hw.set_ram32(b + 0x198, 0x8021_0020);
    sys.hw.set_ram32(b + 0x84, 0x8020_D370);
    sys.hw.set_ram32(b + 4, 0x8120_0000); // r1 -> 81200100 (LR 801EB108) -> 0
    sys.hw.set_ram32(0x8120_0000, 0x8120_0100);
    sys.hw.set_ram32(0x8120_0104, 0x801E_B108);
    sys.hw.set_ram32(b + 0x2FC, 0);
    let t = sys.os_threads();
    assert_eq!(t.len(), 2);
    assert!(t[0].starts_with("thread 81100000 (current) running, priority 16"), "{}", t[0]);
    assert_eq!(t[1], "thread 81100400 waiting, priority 10, queue 8063BEC0 | at 80210020, called through: 8020D370 <- 801EB108");
}

#[test]
fn watched_ram_writes_are_caught_from_the_cpu_and_devices() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.apply_settings("watch=80CEF200+80/C0CCBCE0");
    assert_eq!(sys.hw.watch, vec![(0x00CE_F200, 0x00CE_F280), (0x00CC_BCE0, 0x00CC_BCE4)]);
    assert!(!sys.jit_on, "the watch needs the interpreter");
    let hw = &mut sys.hw;
    hw.write32(0x80CE_F27C, 0x1234_5678);
    hw.write32(0x80CE_F280, 1); // just past
    hw.write16(0x80CC_BCDF, 0xAAAA); // its last byte is in
    hw.write8(0x80CC_BCDE, 1);
    hw.write32(0x80CC_BCDC, 2); // ends just before
    assert_eq!(std::mem::take(&mut hw.watch_hits), vec![("CPU", 0x00CE_F27C, 4, Some(0x1234_5678)), ("CPU", 0x00CC_BCDF, 2, Some(0xAAAA))]);
    // DMA from the devices, reported at the next update
    hw.dsp.dma_log.push((0x00CE_F000, 0x201));
    hw.dsp.core.dma_log.push((0x00CE_F000, 0x200));
    hw.exi.dma_log.push((0x00CC_BCE3, 1));
    hw.update(hw.now);
    assert_eq!(std::mem::take(&mut hw.watch_hits), vec![("EXI DMA", 0x00CC_BCE3, 1, None), ("ARAM DMA", 0x00CE_F000, 0x201, None)]);
    // and the system logs them with the instruction
    hw.write32(0x80CE_F200, 5);
    sys.log_watch(Some(0x8000_1234));
    assert!(sys.hw.watch_hits.is_empty());
    assert_eq!(sys.watch_logged, 1);
    // the locked cache, by its own address
    sys.apply_settings("watch=E0000000+8");
    sys.hw.write16(0xE000_0006, 0x2200);
    sys.hw.write32(0xE000_0008, 1); // just past
    assert_eq!(std::mem::take(&mut sys.hw.watch_hits), vec![("CPU", 0xE000_0006, 2, Some(0x2200))]);
    sys.hw.write32(0x0000_0004, 1); // RAM at the same offset: not the locked cache
    assert!(sys.hw.watch_hits.is_empty());
    sys.hw.watch.pop();
    // not before watchfrom
    sys.apply_settings("watchfrom=100");
    sys.hw.write32(0x80CE_F200, 6);
    sys.log_watch(Some(0x8000_1234));
    assert!(sys.hw.watch_hits.is_empty());
    assert_eq!(sys.watch_logged, 1);
    sys.current_frame = 100;
    sys.hw.write32(0x80CE_F200, 7);
    sys.log_watch(Some(0x8000_1234));
    assert_eq!(sys.watch_logged, 2);
    sys.apply_settings("watchsave=1");
    assert!(sys.watch_save);
    sys.hw.write32(0x80CE_F200, 8);
    sys.log_watch(Some(0x8000_1234));
    assert!(!sys.watch_save, "saved once, at the first hit");
}

/// gpulog=1 writes the GPU events as they happen, from the watchfrom frame, up to a cap;
/// watchchain=1 is taken
#[test]
fn gpu_events_go_to_the_log_live_from_the_watch_frame() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.apply_settings("watchfrom=2,gpulog=1,watchchain=1");
    assert!(sys.watch_chain && sys.gpu_log);
    assert!(!sys.hw.gpu.live_log, "not before frame 2");
    sys.run_frame(0);
    assert!(!sys.hw.gpu.live_log);
    sys.run_frame(0);
    assert!(sys.hw.gpu.live_log, "from frame 2");
    let before = sys.hw.gpu.live_logged;
    sys.hw.gpu.pe_write16(0x0A, 3 | 8);
    assert_eq!(sys.hw.gpu.live_logged, before + 1);
    sys.hw.gpu.live_logged = gpu::LIVE_LOGS;
    sys.hw.gpu.pe_write16(0x0A, 3 | 8);
    assert_eq!(sys.hw.gpu.live_logged, gpu::LIVE_LOGS, "capped");
    // off by default
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.run_frame(0);
    assert!(!sys.hw.gpu.live_log);
}

#[test]
fn a_game_with_no_new_picture_is_logged_once() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.run_frame(0);
    assert!(!sys.stuck_logged, "no picture yet: nothing to compare with");
    sys.current_frame += STUCK_FRAMES as i64 + 5;
    sys.run_frame(0);
    assert!(!sys.stuck_logged, "never a picture");
    sys.hw.gpu.xfb_copies = 1;
    sys.hw.gpu.pixels = 10;
    sys.run_frame(0);
    // (frames passing without a copy)
    sys.current_frame += STUCK_FRAMES as i64 - 2;
    sys.run_frame(0);
    assert!(!sys.stuck_logged, "one frame short");
    sys.run_frame(0);
    assert!(sys.stuck_logged);
}

/// Copies that go on with nothing drawn (Eternal Darkness's title behind the far plane)
/// count as no new picture
#[test]
fn copies_of_undrawn_frames_count_as_no_new_picture() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.hw.gpu.xfb_copies = 1;
    sys.hw.gpu.pixels = 10;
    sys.run_frame(0);
    sys.current_frame += STUCK_FRAMES as i64 - 2;
    sys.hw.gpu.xfb_copies = 2; // a copy, but no pixels
    sys.run_frame(0);
    assert!(!sys.stuck_logged, "one frame short");
    sys.hw.gpu.xfb_copies = 3;
    sys.run_frame(0);
    assert!(sys.stuck_logged);
}

/// A whole disc image's CRC-32 and SHA-1, read through our decoders, to compare with the
/// dump's (GameTDB / Redump). GC_DISC=path cargo test --release gc_disc_hash -- --ignored --nocapture
#[test]
#[ignore]
fn gc_disc_hash() {
    let path = std::env::var("GC_DISC").expect("GC_DISC=path to a disc image");
    let mut d = disc::open(std::path::Path::new(&path)).unwrap();
    let id = disc::identify(d.as_mut());
    let size = d.size();
    let (mut crc, mut sha) = (hash::Crc32::new(), hash::Sha1::new());
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0u64;
    while at < size {
        let n = (size - at).min(buf.len() as u64) as usize;
        assert!(d.read(at, &mut buf[..n]), "read error at {at:X}");
        crc.update(&buf[..n]);
        sha.update(&buf[..n]);
        at += n as u64;
    }
    println!("{id:?}: {size} bytes, CRC32 {:08x}, SHA-1 {}", crc.finish(), sha.finish());
}

#[test]
fn the_disc_hashes_match_their_check_values() {
    let mut c = hash::Crc32::new();
    c.update(b"1234");
    c.update(b"56789");
    assert_eq!(c.finish(), 0xCBF4_3926);
    let mut s = hash::Sha1::new();
    s.update(b"abc");
    assert_eq!(s.finish(), "a9993e364706816aba3e25717850c26c9cd0d89d");
    let mut s = hash::Sha1::new();
    let m = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
    s.update(&m[..10]);
    s.update(&m[10..]);
    assert_eq!(s.finish(), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
    let mut s = hash::Sha1::new();
    for _ in 0..1000 { s.update(&[b'a'; 1000]); }
    assert_eq!(s.finish(), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
}

/// The speed features can each be turned off, and drawing comes out the same
#[test]
fn speed_features_can_be_turned_off() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.apply_settings("threads=1, texcache=0,defer=0 ,idle=0, jit=0");
    assert_eq!((sys.hw.gpu.threads, sys.hw.gpu.tex_cache_on, sys.hw.gpu.immediate, sys.idle_skip, sys.jit_on), (1, false, true, false, false));
    assert_eq!(sys.settings_line(), "drawing on 1 threads, texture cache off, deferred drawing off, idle skipping off, CPU JIT off, drawing in the background off");
    sys.run_frame(0);
    assert_eq!(sys.idle_cycles, 0, "no skipping");
    assert_eq!(sys.jit.compiled, 0, "nothing translated");
    for set in ["texcache=0", "defer=0", "threads=1,texcache=0,defer=0"] {
        let mut hw = Hw::new(None, None);
        let mut s2 = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
        s2.apply_settings(set);
        hw.gpu.tex_cache_on = s2.hw.gpu.tex_cache_on;
        hw.gpu.immediate = s2.hw.gpu.immediate;
        hw.gpu.threads = s2.hw.gpu.threads;
        let g = gx_scene2(&mut hw);
        g.run(&mut hw);
        assert_eq!(efb_hash(&hw), 631740508701670029, "{set}");
    }
}

/// "Save the next frame": from one XFB copy to the next, replayed it draws the same
#[test]
fn a_saved_frame_replays_the_same() {
    let xfb_copy = |g: &mut Gx| {
        g.bp(0x49, 0).bp(0x4A, 639 | 479 << 10).bp(0x4B, 0x10_0000 >> 5).bp(0x4D, 640 * 2 / 32).bp(0x4E, 256);
        g.bp(0x52, 1 << 14);
    };
    let mut hw = Hw::new(None, None);
    hw.gpu.keep_capture = true;
    hw.gpu.capture_wanted = true;
    // a frame before (not saved), the frame saved (a textured scene), and one after
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [9, 9, 9, 255]), (640.0, 0.0, 0.0, [9, 9, 9, 255]), (0.0, 480.0, 0.0, [9, 9, 9, 255])]);
    xfb_copy(&mut g);
    g.run(&mut hw);
    assert!(hw.gpu.capture.is_some(), "started at the copy");
    let g2 = gx_scene2(&mut hw);
    let mut g2b = Gx(g2.0.clone());
    xfb_copy(&mut g2b);
    hw.gpu.copy_shots = Some(Vec::new());
    g2b.run(&mut hw);
    let want = hw.gpu.copy_shots.take().unwrap().pop().unwrap();
    let d = hw.gpu.captured.take().expect("finished at the next copy");
    assert!(hw.gpu.capture.is_none() && !hw.gpu.capture_wanted);
    let bytes = d.encode();
    // (GC_TEST_FRAME_OUT=path: keep it, to try the replay tool on)
    if let Ok(p) = std::env::var("GC_TEST_FRAME_OUT") { std::fs::write(p, &bytes).unwrap(); }
    let d = super::gpu::capture::FrameDump::decode(&bytes).unwrap();
    let (mut r, mut ram) = d.gpu(true);
    r.copy_shots = Some(Vec::new());
    r.execute(&d.cmds, &mut ram);
    let got = r.copy_shots.take().unwrap();
    assert_eq!(got.len(), 1);
    assert!(got[0].1 == want.1, "the replayed frame's pixels");
    assert_ne!(got[0].1[321 + 123 * 640], [9, 9, 9, 255]);
}

/// Ticking "save a frame" on asks for one frame; it must go off and on for another
#[test]
fn the_save_a_frame_option_asks_once_a_tick() {
    let dol = test_dol(&[0x4800_0000]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    sys.set_option("gc_dump_frame", 1);
    assert!(sys.dump_next);
    sys.run_frame(0);
    assert!(!sys.dump_next && sys.hw.gpu.capture_wanted);
    sys.hw.gpu.capture_wanted = false;
    sys.set_option("gc_dump_frame", 1);
    assert!(!sys.dump_next, "still on: no new frame");
    sys.set_option("gc_dump_frame", 0);
    sys.set_option("gc_dump_frame", 1);
    assert!(sys.dump_next);
}


/// (ignored) jit_game.elf once with the JIT, for profiling (`valgrind --tool=callgrind`)
#[test]
#[ignore]
fn jit_game_once() {
    let mut sys = GcSystem::from_rom(include_bytes!("testdata/jit_game.elf"), "jit_game.elf", &[]).unwrap();
    sys.idle_skip = false;
    while sys.hw.ram32(0x1000) != 1 {
        let stop = sys.hw.next_event;
        sys.jit.run(&mut sys.cpu, &mut sys.hw, stop);
        if sys.cpu.cycles >= sys.hw.next_event { sys.hw.update(sys.cpu.cycles); }
    }
    println!("{} blocks, {} us translating, {} cycles", sys.jit.compiled, sys.jit.compile_us, sys.cpu.cycles);
}

/// One 32-byte gather-pipe burst: a BP write of PE token `t` (BP 48), then NOPs
fn token_burst(hw: &mut Hw, t: u8) {
    let mut b = [0u8; 32];
    b[..5].copy_from_slice(&[0x61, 0x48, 0x00, 0x00, t]);
    for w in b.chunks(4) { hw.write32(0xCC00_8000, u32::from_be_bytes(w.try_into().unwrap())); }
}

fn cp_w32(hw: &mut Hw, o: u32, v: u32) {
    mmio_w16(hw, o, v as u16);
    mmio_w16(hw, o + 2, (v >> 16) as u16);
}

#[test]
fn the_gpu_stops_at_a_fifo_breakpoint_and_raises_the_cp_interrupt() {
    // as GXEnableBreakPt (Eternal Darkness waits on it): a FIFO linked to the gather pipe
    let mut hw = Hw::new(None, None);
    let (base, end) = (0x0010_0000u32, 0x0010_FFE0u32);
    for o in [0x20, 0x34, 0x38] { cp_w32(&mut hw, o, base); }
    cp_w32(&mut hw, 0x24, end);
    cp_w32(&mut hw, 0x28, 0x8000); // high watermark
    cp_w32(&mut hw, 0x2C, 0x4000); // low watermark
    mmio_w32(&mut hw, 0x300C, base);
    mmio_w32(&mut hw, 0x3010, end);
    mmio_w32(&mut hw, 0x3014, base);
    hw.pi.mask = INT_CP;
    mmio_w16(&mut hw, 0x02, 0x15); // read, overflow interrupt, link
    token_burst(&mut hw, 1);
    assert_eq!(pe_token_later(&mut hw), 1);
    // (caught up: read and command idle, below the low watermark)
    assert_eq!(mmio_r16(&mut hw, 0x00), 0b01110);
    assert!(!hw.external_interrupt());
    // the breakpoint at the next block but one
    cp_w32(&mut hw, 0x3C, base + 64);
    mmio_w16(&mut hw, 0x02, 0x37); // + breakpoint interrupt, breakpoint
    token_burst(&mut hw, 2);
    token_burst(&mut hw, 3);
    token_burst(&mut hw, 4);
    assert_eq!(pe_token_later(&mut hw), 2, "the GPU reads up to the breakpoint");
    assert_eq!(mmio_r16(&mut hw, 0x00) & 0x1C, 0x1C, "breakpoint, read and command idle");
    assert_eq!(mmio_r16(&mut hw, 0x30), 64, "tokens 3 and 4 waiting");
    assert!(hw.external_interrupt(), "the CP interrupt");
    assert_eq!(hw.gpu.cp_line(), "CP ctrl 37 FIFO 00100000-0010FFE0 read 00100040 write 00100080 breakpoint 00100040 (stopped there)");
    // the breakpoint interrupt off, as the SDK's CP interrupt handler (37 -> 17): no CP
    // interrupt, still stopped
    mmio_w16(&mut hw, 0x02, 0x17);
    assert!(!hw.external_interrupt());
    assert_eq!(pe_token_later(&mut hw), 2);
    // the breakpoint off: the GPU catches up
    mmio_w16(&mut hw, 0x02, 0x15);
    assert_eq!(pe_token_later(&mut hw), 4);
    assert_eq!(mmio_r16(&mut hw, 0x00) & 0x1C, 0x0C);
    assert!(!hw.external_interrupt());
    // GP reading off and above the high watermark (with its interrupt on): the CP interrupt
    // only with reading on (as Dolphin)
    cp_w32(&mut hw, 0x28, 32);
    mmio_w16(&mut hw, 0x02, 0x14);
    token_burst(&mut hw, 5);
    token_burst(&mut hw, 6);
    assert_eq!(mmio_r16(&mut hw, 0x00) & 1, 1, "overflow");
    cp_w32(&mut hw, 0x2C, 96);
    assert_eq!(mmio_r16(&mut hw, 0x00) & 3, 3, "64 bytes: above the high watermark (32), below the low one (96)");
    assert!(!hw.external_interrupt());
    // the low watermark's interrupt, after reading has caught up
    mmio_w16(&mut hw, 0x02, 0x19);
    assert_eq!(pe_token_later(&mut hw), 6);
    assert!(hw.external_interrupt(), "underflow");
    // 64 bytes held at a breakpoint, under a low watermark of 96: the underflow interrupt
    cp_w32(&mut hw, 0x28, 0x8000);
    cp_w32(&mut hw, 0x3C, base + 7 * 32);
    mmio_w16(&mut hw, 0x02, 0x13);
    for t in 7..10 { token_burst(&mut hw, t); }
    assert_eq!((pe_token_later(&mut hw), mmio_r16(&mut hw, 0x30)), (7, 64));
    assert!(!hw.external_interrupt());
    mmio_w16(&mut hw, 0x02, 0x1B);
    assert!(hw.external_interrupt(), "underflow, held");
    // the breakpoint interrupt alone (bit 5) doesn't stop the GPU
    cp_w32(&mut hw, 0x3C, base + 10 * 32);
    mmio_w16(&mut hw, 0x02, 0x31);
    for t in 10..13 { token_burst(&mut hw, t); }
    assert_eq!(pe_token_later(&mut hw), 12);
}

// ---- audio out and DVD streaming ----

/// The DTK ADPCM decoder against Dolphin's StreamADPCM.cpp: 20000 random blocks (mostly real
/// filter / shift headers) with the history carried along, reset every 1000; the hash comes
/// from Dolphin's ADPDecodeSample / DecodeBlock built as they are (/tmp/gc/adpcm/ref.cpp)
#[test]
fn dtk_adpcm_matches_dolphin() {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut dec = dtk::Adpcm::default();
    for b in 0..20000 {
        let mut blk = [0u8; 32];
        for v in blk.iter_mut() { *v = rnd() as u8; }
        if rnd() % 4 != 0 {
            let (a, b2) = (rnd() % 4, rnd() % 16);
            blk[0] = (a << 4 | b2) as u8;
            let (c, d) = (rnd() % 4, rnd() % 16);
            blk[1] = (c << 4 | d) as u8;
        }
        if b % 1000 == 0 { dec.reset(); }
        for s in dec.decode(&blk) {
            for v in s { hash ^= v as u16 as u64; hash = hash.wrapping_mul(0x100_0000_01b3); }
        }
    }
    assert_eq!(hash, 0x186f_2b9f_6dde_bd93);
}

/// A block of filter 0 / shift 0 with every data byte 0x21: the first channel decodes to
/// 4096, the second to 8192
fn dtk_block() -> [u8; 32] { let mut b = [0x21u8; 32]; b[..4].fill(0); b }

#[test]
fn the_dvd_audio_stream_plays_loops_queues_and_stops_as_the_drive_does() {
    let mut d = test_disc(0x4000);
    for k in 0..(0x1000 / 32) { d[0x1000 + 32 * k..0x1020 + 32 * k].copy_from_slice(&dtk_block()); }
    let mut disc: Option<Box<dyn DiscImage>> = Some(Box::new(Plain::from_vec(d)));
    let mut t = dtk::Dtk::default();
    assert_eq!(t.status(0), Some(0));
    assert_eq!(t.take(3, disc.as_mut()), vec![[0, 0]; 3], "silence while stopped");
    // play two blocks from 1000
    assert!(t.command(0, 0x1000, 0x40));
    assert_eq!((t.status(0), t.status(2), t.status(3)), (Some(1), Some(0x400), Some(0x40)));
    let s = t.take(56, disc.as_mut());
    assert_eq!(s[0], [8192, 4096], "(left, right): Dolphin's mixer swaps the decoded pair");
    assert_eq!(t.position, 0x1040);
    // at the end it goes on with the next track: the same one, so it loops
    t.take(1, disc.as_mut());
    assert_eq!((t.position, t.blocks), (0x1020, 3));
    // a second play while streaming queues the next track
    assert!(t.command(0, 0x2000, 0x20));
    assert_eq!(t.current_start, 0x1000);
    t.take(27 + 28, disc.as_mut());
    assert_eq!(t.current_start, 0x1000, "the current track's last block");
    t.take(1, disc.as_mut());
    assert_eq!((t.current_start, t.position), (0x2000, 0x2020));
    assert_eq!(t.status(1), Some(0x2000 >> 2 & !(0x7FFF >> 2)));
    // offset 0 length 0: stop at the end of this track
    assert!(t.command(0, 0, 0));
    t.take(28 + 1, disc.as_mut());
    assert_eq!(t.status(0), Some(0));
    // stop at once, and a bad sub-command
    assert!(t.command(0, 0x1000, 0x40));
    assert!(t.command(1, 0, 0));
    assert_eq!(t.status(0), Some(0));
    assert!(!t.command(5, 0, 0));
    assert_eq!(t.status(4), None);
}

/// The mix comes out at OUT_RATE by the emulated clock, however the frames split the time,
/// with the DMA and the stream each resampled from their own rate
#[test]
fn audio_out_is_44100_hz_of_emulated_time_mixing_dma_and_stream() {
    assert_eq!(ai::OUT_RATE, 44_100);
    let mut a = ai::Ai::new();
    a.write32(0x00, 1 << 6, 0); // DMA at 32 kHz
    for _ in 0..100 { a.dma.push([0.5, -0.5]); }
    a.render(CPU_CLOCK / 100);
    assert_eq!(a.out.len(), 441 * 2);
    assert_eq!(a.out[..2], [0.5, -0.5]);
    // 100 samples at 32 kHz last about 138 at 44.1: then silence
    assert_eq!(a.out[2 * 130..2 * 131], [0.5, -0.5]);
    assert_eq!(a.out[2 * 440..], [0.0, 0.0]);
    // uneven pieces add up to exactly a second
    let mut a = ai::Ai::new();
    let mut t = 0u64;
    for k in 0..1000u64 { t += CPU_CLOCK / 1000 + (k % 7) * 13 - 39; a.render(t); }
    a.render(CPU_CLOCK);
    assert_eq!(a.out.len(), 44_100 * 2);
    // the stream with its volume, added to the DMA
    let mut a = ai::Ai::new();
    a.write32(0x04, 0x80FF, 0); // left 255, right 128
    a.push_stream(&vec![[16384, 16384]; 200]);
    for _ in 0..200 { a.dma.push([0.25, 0.25]); }
    a.render(CPU_CLOCK / 1000);
    assert_eq!(a.out[..2], [0.75, 0.25 + 0.5 * 129.0 / 256.0], "(128 + 128 >> 7) / 256");
    // the sum is clipped: 0.9 + 1.0 on the left, 0.9 - 1.0 on the right
    let mut a = ai::Ai::new();
    for _ in 0..200 { a.dma.push([0.9, 0.9]); }
    a.write32(0x04, 0xFFFF, 0);
    a.push_stream(&vec![[32767, -32768]; 200]);
    a.render(CPU_CLOCK / 1000);
    assert!(a.out[..80].chunks(2).all(|s| s[0] == 1.0 && (s[1] + 0.1).abs() < 1e-5), "{:?}", &a.out[..4]);
}

/// Through the hardware: E1 starts a stream, the AI's sample counter at 48 kHz pulls it off
/// the disc, and it comes out with the AIVR volume; E2 reports it
#[test]
fn dvd_streamed_audio_plays_through_the_ai() {
    let mut d = test_disc(0x40000);
    for k in 0..(0x10000 / 32) { d[0x20000 + 32 * k..0x20020 + 32 * k].copy_from_slice(&dtk_block()); }
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(d))), None);
    mmio_w32(&mut hw, 0x6C04, 0xFFFF); // full volume
    mmio_w32(&mut hw, 0x6C00, 1 | 1 << 1); // playing, streaming at 48 kHz
    let di_cmd = |hw: &mut Hw, c: [u32; 3]| -> u32 {
        mmio_w32(hw, 0x6008, c[0]);
        mmio_w32(hw, 0x600C, c[1]);
        mmio_w32(hw, 0x6010, c[2]);
        mmio_w32(hw, 0x601C, 1);
        let due = hw.di.due.unwrap();
        hw.update(due);
        mmio_r32(hw, 0x6020)
    };
    assert_eq!(di_cmd(&mut hw, [0xE200_0000, 0, 0]), 0, "not playing");
    di_cmd(&mut hw, [0xE100_0000, 0x20000 >> 2, 0x10000]);
    assert_eq!(di_cmd(&mut hw, [0xE200_0000, 0, 0]), 1);
    assert_eq!(di_cmd(&mut hw, [0xE202_0000, 0, 0]), 0x20000 >> 2);
    assert_eq!(di_cmd(&mut hw, [0xE203_0000, 0, 0]), 0x10000);
    let start = hw.now;
    hw.ai.render(start);
    hw.ai.out.clear();
    for k in 1..=50 { hw.update(start + k * CPU_CLOCK / 1000); }
    hw.ai.render(hw.now);
    let n = hw.ai.out.len();
    assert!((4400..=4420).contains(&n), "{n}: 50 ms at 44.1 kHz, stereo");
    assert_eq!(hw.ai.out[n - 2..], [0.25, 0.125], "8192 left, 4096 right");
    // 50 ms at 48 kHz is 2400 samples: 86 blocks read on from the start
    assert!(hw.di.dtk.position >= 0x20000 + 85 * 32 && hw.di.dtk.position <= 0x20000 + 90 * 32, "{:X}", hw.di.dtk.position);
    // volume 0: silent once the queued samples have played
    mmio_w32(&mut hw, 0x6C04, 0);
    let t = hw.now;
    for k in 1..=10 { hw.update(t + k * CPU_CLOCK / 1000); }
    hw.ai.render(hw.now);
    let n = hw.ai.out.len();
    assert_eq!(hw.ai.out[n - 2..], [0.0, 0.0]);
    // stopping the AI stops the stream reading
    mmio_w32(&mut hw, 0x6C00, 1 << 1);
    let p = hw.di.dtk.position;
    hw.update(hw.now + CPU_CLOCK / 100);
    assert!(hw.di.dtk.position <= p + 32);
}

// ---- memory cards ----

use super::memcard::{self, MemoryCard};

fn card_cs(hw: &mut Hw, ch: u32, on: bool) {
    // (with the EXI interrupt unmasked)
    mmio_w32(hw, 0x6800 + ch * 0x14, if on { 1 << 7 | 1 } else { 1 });
}

/// An immediate transfer of `len` bytes: write `data`, or read
fn card_imm(hw: &mut Hw, ch: u32, data: u32, len: u32, write: bool) -> u32 {
    mmio_w32(hw, 0x6800 + ch * 0x14 + 0x10, data);
    mmio_w32(hw, 0x6800 + ch * 0x14 + 0x0C, 1 | (write as u32) << 2 | (len - 1) << 4);
    mmio_r32(hw, 0x6800 + ch * 0x14 + 0x10)
}

/// A card address as the commands send it: AD1 AD2 AD3 BA
fn card_addr(a: u32) -> [u8; 4] { [(a >> 17) as u8, (a >> 9) as u8, (a >> 7 & 3) as u8, (a & 0x7F) as u8] }

fn card_dma(hw: &mut Hw, ch: u32, ram: u32, len: u32, write: bool) {
    mmio_w32(hw, 0x6800 + ch * 0x14 + 0x04, ram);
    mmio_w32(hw, 0x6800 + ch * 0x14 + 0x08, len);
    mmio_w32(hw, 0x6800 + ch * 0x14 + 0x0C, 1 | 2 | (write as u32) << 2);
}

fn card_status(hw: &mut Hw, ch: u32) -> u8 {
    card_cs(hw, ch, true);
    card_imm(hw, ch, 0x8300_0000, 1, true);
    let s = card_imm(hw, ch, 0, 1, false) >> 24;
    card_cs(hw, ch, false);
    s as u8
}

fn patterned_card() -> Vec<u8> {
    let mut d = memcard::format(16, b"DOLPHINSLOTA", [0; 4], 0, 1234);
    for (i, b) in d[0x6000..0x8000].iter_mut().enumerate() { *b = (i as u32).wrapping_mul(2654435761).rotate_right(7) as u8; }
    d
}

#[test]
fn a_memory_card_gives_its_size_and_reads_by_immediate_and_dma() {
    let mut hw = Hw::new(None, None);
    let data = patterned_card();
    hw.exi.insert_card(0, MemoryCard::new(data.clone()), false);
    assert_ne!(mmio_r32(&mut hw, 0x6800) & 1 << 12, 0, "slot A: a card");
    assert_eq!(mmio_r32(&mut hw, 0x6800 + 0x14) & 1 << 12, 0, "slot B: empty");
    // the Nintendo ID: a dummy byte, then the size in megabits
    card_cs(&mut hw, 0, true);
    card_imm(&mut hw, 0, 0, 1, true);
    assert_eq!(card_imm(&mut hw, 0, 0, 1, false) >> 24, 0x80, "the dummy byte");
    assert_eq!(card_imm(&mut hw, 0, 0, 4, false), 16);
    card_cs(&mut hw, 0, false);
    assert_eq!(card_status(&mut hw, 0), 0xC1, "busy, unlocked, ready (Dolphin's power-on status)");
    // read array from 0x6000 + 0x105: the command, four address bytes, four dummies, then the data
    let a = 0x6105;
    let ad = card_addr(a);
    card_cs(&mut hw, 0, true);
    card_imm(&mut hw, 0, u32::from_be_bytes([0x52, ad[0], ad[1], ad[2]]), 4, true);
    card_imm(&mut hw, 0, u32::from_be_bytes([ad[3], 0, 0, 0]), 4, true);
    card_imm(&mut hw, 0, 0, 1, true);
    let w = card_imm(&mut hw, 0, 0, 4, false);
    assert_eq!(w.to_be_bytes(), data[a as usize..a as usize + 4]);
    card_cs(&mut hw, 0, false);
    // and by DMA: 512 bytes of the page at 0x6200, done when the card's 512 KB/s says
    let a = 0x6200;
    let ad = card_addr(a);
    card_cs(&mut hw, 0, true);
    card_imm(&mut hw, 0, u32::from_be_bytes([0x52, ad[0], ad[1], ad[2]]), 4, true);
    card_imm(&mut hw, 0, u32::from_be_bytes([ad[3], 0, 0, 0]), 4, true);
    let t = hw.now;
    card_dma(&mut hw, 0, 0x1000, 0x200, false);
    assert_eq!(hw.ram[0x1000..0x1200], data[0x6200..0x6400]);
    assert_eq!(mmio_r32(&mut hw, 0x6800) & 1 << 3, 0, "not done yet");
    let done = t + 0x200 * memcard::READ_CYCLES_PER_BYTE;
    assert!(hw.next_event <= done);
    hw.update(done - 1);
    assert_eq!(mmio_r32(&mut hw, 0x6800) & 1 << 3, 0);
    hw.update(done);
    assert_ne!(mmio_r32(&mut hw, 0x6800) & 1 << 3, 0, "transfer complete");
    card_cs(&mut hw, 0, false);
    assert!(!hw.exi.cards[0].as_ref().unwrap().dirty, "reading doesn't change the card");
}

#[test]
fn a_memory_card_erases_and_programs_with_its_interrupt_when_done() {
    let mut hw = Hw::new(None, None);
    hw.exi.insert_card(1, MemoryCard::new(patterned_card()), false);
    // with the card's interrupt off, an erase finishing raises nothing
    let ad = card_addr(0xA000);
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, u32::from_be_bytes([0xF1, ad[0], ad[1], 0]), 3, true);
    let t = hw.now;
    card_cs(&mut hw, 1, false);
    hw.update(t + 1);
    assert!(hw.next_event <= t + memcard::CMD_TIME, "the card's finish is the next event");
    hw.update(t + memcard::CMD_TIME);
    assert_eq!(card_status(&mut hw, 1) & 0x81, 0x01, "ready");
    assert_eq!(mmio_r32(&mut hw, 0x6814) & 2, 0, "no EXIINT with the interrupt off");
    // (the card still holds it: clear status, as the SDK does)
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, 0x8900_0000, 1, true);
    card_cs(&mut hw, 1, false);
    // slot B: its interrupt on
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, 0x8101_0000, 2, true);
    card_cs(&mut hw, 1, false);
    // erase the block at 0x6000
    let ad = card_addr(0x6000);
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, u32::from_be_bytes([0xF1, ad[0], ad[1], 0]), 3, true);
    let t = hw.now;
    card_cs(&mut hw, 1, false);
    let card = |hw: &Hw| hw.exi.cards[1].as_ref().unwrap().data.clone();
    assert!(card(&hw)[0x6000..0x8000].iter().all(|&b| b == 0xFF), "erased");
    assert!(card(&hw)[0x5FFF] != 0xFF || card(&hw)[0x8000] == 0xFF);
    assert!(std::mem::take(&mut hw.exi.cards[1].as_mut().unwrap().dirty));
    assert_eq!(card_status(&mut hw, 1) & 0x81, 0x80, "busy");
    assert_eq!(mmio_r32(&mut hw, 0x6814) & 2, 0, "no interrupt yet");
    hw.update(t + memcard::CMD_TIME);
    assert_eq!(card_status(&mut hw, 1) & 0x81, 0x01, "ready");
    assert_ne!(mmio_r32(&mut hw, 0x6814) & 2, 0, "EXIINT");
    hw.sync_irqs();
    assert_ne!(hw.pi.cause & INT_EXI, 0);
    // acknowledging isn't enough while the card holds it; clear status lets it go
    mmio_w32(&mut hw, 0x6814, 1 | 2);
    assert_ne!(mmio_r32(&mut hw, 0x6814) & 2, 0);
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, 0x8900_0000, 1, true);
    card_cs(&mut hw, 1, false);
    mmio_w32(&mut hw, 0x6814, 1 | 2);
    assert_eq!(mmio_r32(&mut hw, 0x6814) & 2, 0);
    // program 128 bytes at 0x6080 by DMA
    for k in 0..128 { hw.ram[0x2000 + k] = k as u8 ^ 0x5A; }
    let ad = card_addr(0x6080);
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, u32::from_be_bytes([0xF2, ad[0], ad[1], ad[2]]), 4, true);
    card_imm(&mut hw, 1, (ad[3] as u32) << 24, 1, true);
    let t = hw.now;
    card_dma(&mut hw, 1, 0x2000, 128, true);
    assert_eq!(card(&hw)[0x6080..0x6100], hw.ram[0x2000..0x2080]);
    hw.update(t + 128 * memcard::WRITE_CYCLES_PER_BYTE - 1);
    assert_eq!(mmio_r32(&mut hw, 0x6814) & 1 << 3, 0, "writing is slower than reading");
    hw.update(t + 128 * memcard::WRITE_CYCLES_PER_BYTE);
    assert_ne!(mmio_r32(&mut hw, 0x6814) & 1 << 3, 0);
    card_cs(&mut hw, 1, false);
    // and immediate: the bytes after the address go in as the chip select drops
    let ad = card_addr(0x61FE);
    card_cs(&mut hw, 1, true);
    card_imm(&mut hw, 1, u32::from_be_bytes([0xF2, ad[0], ad[1], ad[2]]), 4, true);
    card_imm(&mut hw, 1, u32::from_be_bytes([ad[3], 1, 2, 3]), 4, true);
    card_imm(&mut hw, 1, 0x0400_0000, 1, true);
    assert_eq!(card(&hw)[0x61FE], 0xFF, "not yet");
    card_cs(&mut hw, 1, false);
    let c = card(&hw);
    assert_eq!([c[0x61FE], c[0x61FF], c[0x6000], c[0x6001]], [1, 2, 3, 4], "wrapping in its 512-byte page");
    assert!(hw.exi.cards[1].as_ref().unwrap().dirty);
    // slot A has no card: its bus floats high
    card_cs(&mut hw, 0, true);
    assert_eq!(card_imm(&mut hw, 0, 0, 4, false), 0xFFFF_FFFF);
    card_cs(&mut hw, 0, false);
}

#[test]
fn a_new_memory_card_is_formatted_as_dolphin_does() {
    let id = *b"DOLPHINSLOTA";
    let d = memcard::format(16, &id, [0, 0, 0, 0], 1, 0x1234_5678);
    assert_eq!(d.len(), 2 << 20);
    // header: size, language, format time, checksums over 0..1FC
    assert_eq!(d[0x22..0x24], [0, 16]);
    assert_eq!(d[0x18..0x1C], [0, 0, 0, 1]);
    assert_eq!(d[0x0C..0x14], 0x1234_5678u64.to_be_bytes());
    let (c, ci) = memcard::checksums(&d[0..0x1FC]);
    assert_eq!(d[0x1FC..0x200], [(c >> 8) as u8, c as u8, (ci >> 8) as u8, ci as u8]);
    assert!(d[0x26..0x1FC].iter().all(|&b| b == 0xFF));
    // the serial hides the flash ID; unscrambled it comes back
    assert_ne!(d[0..12], id);
    let (back, sum) = memcard::flash_id_of(&d);
    assert_eq!(back, id);
    assert_eq!(sum, id.iter().fold(0u8, |a, &b| a.wrapping_add(b)) ^ 0xFF);
    // the empty directory's checksum is Dolphin's constant F003 / 0000
    for b in 1..=2 {
        let dir = &d[b * 0x2000..(b + 1) * 0x2000];
        assert_eq!(dir[0x1FFC..], [0xF0, 0x03, 0, 0]);
        assert_eq!(memcard::checksums(&dir[..0x1FFC]), (0xF003, 0));
    }
    assert_eq!(memcard::summary(&d), Some((251, vec![])));
    assert!(d[5 * 0x2000..].iter().all(|&b| b == 0xFF));
    // every card size
    assert_eq!(memcard::summary(&memcard::format(4, &id, [0; 4], 0, 0)).unwrap().0, 59);
    assert_eq!(memcard::summary(&memcard::format(128, &id, [0; 4], 0, 0)).unwrap().0, 2043);
    assert!(memcard::MemoryCard::new(vec![0; 1 << 20 | 1]).is_none());
}

#[test]
fn a_memory_card_lists_its_saves_by_title() {
    let mut d = memcard::format(16, b"DOLPHINSLOTA", [0; 4], 0, 99);
    // a two-block save in the newer directory copy (block 2); its title in its second block
    let dir = 2 * 0x2000;
    let e = &mut d[dir..dir + 0x40];
    e[0..6].copy_from_slice(b"GLME01");
    e[8..8 + 10].copy_from_slice(b"luigi_save");
    e[8 + 10] = 0;
    e[0x36..0x38].copy_from_slice(&5u16.to_be_bytes());
    e[0x38..0x3A].copy_from_slice(&2u16.to_be_bytes());
    e[0x3C..0x40].copy_from_slice(&0x2010u32.to_be_bytes());
    d[dir + 0x1FFA..dir + 0x1FFC].copy_from_slice(&1u16.to_be_bytes());
    let (c, ci) = memcard::checksums(&d[dir..dir + 0x1FFC]);
    d[dir + 0x1FFC..dir + 0x2000].copy_from_slice(&[(c >> 8) as u8, c as u8, (ci >> 8) as u8, ci as u8]);
    // block map: 5 -> 7 (not contiguous) -> end
    let bat = 4 * 0x2000;
    d[bat + 4..bat + 6].copy_from_slice(&1u16.to_be_bytes());
    d[bat + 6..bat + 8].copy_from_slice(&249u16.to_be_bytes());
    d[bat + 0x0A..bat + 0x0C].copy_from_slice(&7u16.to_be_bytes());
    d[bat + 0x0E..bat + 0x10].copy_from_slice(&0xFFFFu16.to_be_bytes());
    let (c, ci) = memcard::checksums(&d[bat + 4..bat + 0x2000]);
    d[bat..bat + 4].copy_from_slice(&[(c >> 8) as u8, c as u8, (ci >> 8) as u8, ci as u8]);
    d[7 * 0x2000 + 0x10..7 * 0x2000 + 0x10 + 16].copy_from_slice(b"Luigi's Mansion\0");
    assert_eq!(memcard::summary(&d), Some((249, vec!["Luigi's Mansion (GLME)".to_string()])));
    // a broken copy isn't used: the older (empty) one is
    d[dir + 0x100] ^= 1;
    assert_eq!(memcard::summary(&d).unwrap().1, Vec::<String>::new());
}

#[test]
fn memory_cards_go_in_both_slots_and_swap_as_dolphin_does() {
    let dol = test_dol(&[li(3, 0), 0x3863_0001, 0x4BFF_FFFC]);
    let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
    assert_eq!(sys.memory_card_slots(), 2);
    assert_eq!(sys.memory_card_in(0), None);
    // a new card for slot B: formatted, 2 MB, to be saved
    assert!(sys.insert_memory_card_in(1, &[], false));
    let b = sys.memory_card_in(1).unwrap();
    assert_eq!(memcard::summary(&b), Some((251, vec![])));
    assert!(sys.memory_card_dirty_in(1));
    assert!(!sys.memory_card_dirty_in(1));
    assert_eq!(sys.hw.exi.ipl.sram[0x24..0x30], *b"DOLPHINSLOTA", "slot B's flash ID from the card");
    // a card file of zeros is formatted too, at its size
    assert!(sys.insert_memory_card(&vec![0; 512 << 10], false));
    assert_eq!(memcard::summary(&sys.memory_card().unwrap()).unwrap().0, 59);
    assert!(!sys.insert_memory_card(&[1, 2, 3], false), "not a card");
    // a card from another console: the SRAM takes its flash ID
    let other = memcard::format(16, b"ANOTHERCUBE!", [0; 4], 0, 777);
    assert!(sys.insert_memory_card_in(0, &other, false));
    assert_eq!(sys.hw.exi.ipl.sram[0x18..0x24], *b"ANOTHERCUBE!");
    assert_eq!(sys.hw.exi.ipl.sram[0x3E], memcard::flash_id_of(&other).1);
    assert!(!sys.memory_card_dirty_in(0), "an existing card isn't changed by going in");
    // swap B: out for a second (EXT off, EXTINT), then in
    let ch1 = 0x6814;
    mmio_w32(&mut sys.hw, ch1, 1 << 11);
    assert_eq!(mmio_r32(&mut sys.hw, ch1) & 1 << 11, 0, "EXTINT acknowledged");
    let next = memcard::format(8, b"DOLPHINSLOTA", [0; 4], 0, 5);
    assert!(sys.insert_memory_card_in(1, &next, true));
    let csr = mmio_r32(&mut sys.hw, ch1);
    assert_eq!(csr & 1 << 12, 0, "out");
    assert_ne!(csr & 1 << 11, 0, "the game is told");
    assert_eq!(sys.memory_card_in(1).unwrap().len(), 1 << 20, "the slot's card is the one going in");
    mmio_w32(&mut sys.hw, ch1, 1 << 11);
    let t = sys.hw.now;
    assert!(sys.hw.next_event <= t + exi::SWAP_TIME);
    sys.hw.update(t + exi::SWAP_TIME);
    let csr = mmio_r32(&mut sys.hw, ch1);
    assert_ne!(csr & 1 << 12, 0, "in");
    assert_ne!(csr & 1 << 11, 0);
    // take B out: empty
    assert!(sys.remove_memory_card_in(1));
    assert_eq!(sys.memory_card_in(1), None);
    assert_eq!(mmio_r32(&mut sys.hw, ch1) & 1 << 12, 0);
    assert_ne!(mmio_r32(&mut sys.hw, 0x6800) & 1 << 12, 0, "A still in");
}

/// The picture is the same however many threads make it (and black outside it)
#[test]
fn the_output_picture_is_the_same_on_the_drawing_threads() {
    let mut hw = Hw::new(None, None);
    for (i, b) in hw.ram.iter_mut().enumerate() { *b = (i as u32).wrapping_mul(2654435761).rotate_right(9) as u8; }
    // 640 x 240 a field, interlaced, the fields a line apart at 100000
    for (o, v) in [(0x2000u32, 0xF06u16), (0x2002, 1), (0x2048, 40 << 8 | 80), (0x201C, 0x10), (0x201E, 0), (0x2024, 0x10), (0x2026, 0x500)] {
        mmio_w16(&mut hw, o, v);
    }
    let mut one = vec![0x55u8; 640 * 480 * 4];
    hw.vi.render(&hw.ram, &mut one, 640, 480, None);
    assert!(one.chunks_exact(4).all(|p| p[3] == 0xFF));
    assert!(one.chunks_exact(4).filter(|p| p[..3] != [0; 3]).count() > 100_000);
    for n in [1, 5, 15] {
        let mut many = vec![0x55u8; 640 * 480 * 4];
        hw.vi.render(&hw.ram, &mut many, 640, 480, Some(&gpu::pool::Pool::new(n)));
        assert!(one == many, "{n} workers");
    }
}

/// New code in the DSP's IRAM runs at once, also where an instruction had run before
#[test]
fn the_dsp_never_runs_an_old_decode_of_changed_code() {
    let mut c = dsp::core::DspCore::new(0x1000);
    c.control_reg = 0;
    // lri $ac0.m, #imm at 0010; then the same word as a different op (nop, an extended op)
    let mut run = |code: &[u16]| {
        c.iram[0x10..0x10 + code.len()].copy_from_slice(code);
        c.pc = 0x10;
        c.r.ac[0].1 = 0;
        c.step();
        (c.pc, c.r.ac[0].1)
    };
    assert_eq!(run(&[0x009E, 0x1234]), (0x12, 0x1234));
    assert_eq!(run(&[0x009E, 0x4321]), (0x12, 0x4321));
    assert_eq!(run(&[0x0000, 0x4321]), (0x11, 0));
    assert_eq!(run(&[0x009E, 0x0042]), (0x12, 0x0042));
}

// ---- drawing in the background ----

/// A machine that draws in the background (or in step), each job starting `slow` ms late
fn background_hw(on: bool, slow: u64) -> Hw {
    let mut hw = Hw::new(Some(Box::new(Plain::from_vec(test_disc(0x10000)))), Some(vec![0x5A; IPL_SIZE]));
    hw.gpu.threads = 3;
    hw.gpu.background = on;
    hw.gpu.fence.slow.store(slow, std::sync::atomic::Ordering::Relaxed);
    hw
}

fn gx_parse(hw: &mut Hw, g: &Gx) {
    { let Hw { gpu, ram, .. } = &mut *hw; gpu.parse_for_test(&g.0, ram); }
    hw.sync_irqs();
}

fn ram_hash(hw: &Hw) -> u64 {
    hw.ram.chunks_exact(8).fold(0xcbf29ce484222325u64, |h, c| (h ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(0x100000001b3).rotate_left(17))
}

/// The left 160x160 of the EFB (red over green) as a 160x160 RGB565 texture at `to`
fn gx_copy_tex(g: &mut Gx, to: u32) { g.bp(0x49, 0).bp(0x4A, 159 | 159 << 10).bp(0x4B, to >> 5).bp(0x4D, 160 * 2 * 4 / 32).bp(0x52, 8 << 3); }

fn gx_red_corner() -> Gx {
    let mut g = gx_screen();
    gx_triangle(&mut g, [(0.0, 0.0, 0.0, [255, 0, 0, 255]), (640.0, 0.0, 0.0, [255, 0, 0, 255]), (0.0, 480.0, 0.0, [255, 9, 77, 255])]);
    g
}

/// Texture `at` (160x160 RGB565) on a quad at x0
fn gx_use_tex(g: &mut Gx, at: u32, x0: f32) {
    g.bp(0x30, 159).bp(0x31, 159).bp(0x88, 159 | 159 << 10 | 4 << 20).bp(0x94, at >> 5).bp(0x66, 0);
    gx_quad160(g, x0);
}

/// Frames that draw, copy to a texture, draw with it (before and after it's copied over
/// again), copy to the XFB and clear: the same EFB and RAM as in step, on any threads,
/// whether the drawing keeps up or not
#[test]
fn drawing_in_the_background_gives_the_same_pixels_and_ram() {
    let run = |on: bool, slow: u64, threads: usize| {
        let mut hw = background_hw(on, slow);
        hw.gpu.threads = threads;
        let g = gx_scene2(&mut hw);
        gx_parse(&mut hw, &g);
        let mut g = gx_red_corner();
        gx_textured(&mut g, &mut hw);
        gx_parse(&mut hw, &g);
        let mut late = 0;
        for f in 0..3u32 {
            let mut g = Gx::default();
            gx_copy_tex(&mut g, 0x30_0000);
            gx_use_tex(&mut g, 0x30_0000, 200.0 + 8.0 * f as f32);
            gx_use_tex(&mut g, 0x20_0000, 20.0);
            gx_copy_tex(&mut g, 0x30_0000 + 0x1400 * f);
            gx_use_tex(&mut g, 0x30_0000, 400.0);
            g.bp(0x4A, 639 | 479 << 10).bp(0x4B, 0x10_0000 >> 5).bp(0x4D, 640 * 2 / 32).bp(0x4E, 256);
            g.bp(0x53, 21 << 12 | 22 << 18).bp(0x54, 21).bp(0x4F, 0x20 + f).bp(0x50, 0x3040).bp(0x51, 0xFF_FFFF);
            g.bp(0x52, 1 << 14 | 1 << 11);
            gx_use_tex(&mut g, 0x30_0000, 0.0);
            gx_parse(&mut hw, &g);
            let Hw { gpu, ram, .. } = &mut hw;
            gpu.flush(ram);
            late += gpu.bg.as_ref().map_or(0, |bg| (bg.submitted - bg.shared.done()) as usize);
            gpu.end_field();
        }
        hw.finish_drawing();
        assert!(hw.gpu.bg.as_ref().is_none_or(|bg| bg.ranges.is_empty()));
        assert!(hw.code.iter().all(|&c| c == 0), "no marks left");
        let s = hw.gpu.stats;
        ((efb_hash(&hw), ram_hash(&hw), hw.gpu.pixels, s.flushes), late)
    };
    let (step, _) = run(false, 0, 3);
    for (slow, threads) in [(0, 1), (0, 4), (3, 2), (10, 3)] {
        let (r, late) = run(true, slow, threads);
        assert_eq!(r, step, "{slow} ms, {threads} threads");
        if slow == 10 { assert!(late > 5, "it ran behind: {late}"); }
    }
}

/// Whatever reads or writes RAM a copy (or a texture still to be read from one) is using
/// waits for it: each access gives the same results as drawing in step
#[test]
fn accesses_to_ram_wait_for_the_background_copies_that_use_it() {
    const T: u32 = 0x30_0000; // the texture copy
    type Access = (&'static str, fn(&mut Hw) -> u64);
    let accesses: &[Access] = &[
        ("read8", |hw| hw.read8(0x8000_0000 | T + 0x8001) as u64),
        ("read16", |hw| hw.read16(0x8000_0000 | T + 0x1000) as u64),
        ("read32", |hw| hw.read32(0xC000_0000 | T) as u64),
        ("read32 across its start", |hw| hw.read32(0x8000_0000 | T - 2) as u64),
        ("write8", |hw| { hw.write8(0x8000_0000 | T + 3, 0x12); 0 }),
        ("write16", |hw| { hw.write16(0x8000_0000 | T + 160 * 160 * 2 - 2, 0x1234); 0 }),
        ("write32", |hw| { hw.write32(0x8000_0000 | T + 0x40, 0x1234_5678); 0 }),
        ("write32 across its start", |hw| { hw.write32(0x8000_0000 | T - 2, 0x1234_5678); 0 }),
        ("disc", |hw| {
            for (o, v) in [(0x6008, 0xA800_0000), (0x600C, 0x8000 >> 2), (0x6010, 0x40), (0x6014, T + 0x20), (0x6018, 0x40), (0x601C, 3)] { mmio_w32(hw, o, v); }
            let due = hw.di.due.unwrap();
            hw.update(due);
            0
        }),
        ("EXI DMA", |hw| {
            ipl_select(hw, true);
            exi_imm(hw, 0x1B_0000 << 6, true);
            for (o, v) in [(0x6804, T), (0x6808, 0x40), (0x680C, 1 | 2)] { mmio_w32(hw, o, v); }
            0
        }),
        ("ARAM from RAM", |hw| {
            for (o, v) in [(0x5020, T), (0x5024, 0x10_0000), (0x5028, 0x100)] { mmio_w32(hw, o, v); }
            hw.dsp.core.aram[0x10_0000..0x10_0100].iter().fold(0, |h, &b| h * 31 % 0xFFFF_FFFB + b as u64)
        }),
        ("RAM from ARAM", |hw| { for (o, v) in [(0x5020, T), (0x5024, 0x20_0000), (0x5028, 0x8000_0100)] { mmio_w32(hw, o, v); } 0 }),
        ("the DSP's fence", |hw| { hw.dsp.core.fence.clone().unwrap().touch(T as usize + 0x40, 0x20, false); hw.ram32(T + 0x40) as u64 }),
        ("a display list", |hw| {
            // (the copy's bytes as commands: they only have to be the same ones)
            let mut g = Gx::default();
            g.0.push(0x40);
            g.0.extend(T.to_be_bytes());
            g.0.extend(0x20u32.to_be_bytes());
            gx_parse(hw, &g);
            0
        }),
        ("a palette load", |hw| {
            let mut g = Gx::default();
            g.bp(0x64, T >> 5).bp(0x65, 0x200 | 1 << 10);
            gx_parse(hw, &g);
            hw.gpu.tmem[0x4_0000..0x4_0200].iter().fold(0, |h, &b| h * 31 % 0xFFFF_FFFB + b as u64)
        }),
        ("indexed XF", |hw| {
            let mut g = Gx::default();
            g.cp(0xAC, T).cp(0xBC, 64);
            g.0.push(0x20);
            g.0.extend((11u32 << 12 | 24).to_be_bytes());
            gx_parse(hw, &g);
            hw.gpu.xf[24..36].iter().fold(0, |h, &b| h * 31 % 0xFFFF_FFFB + b as u64)
        }),
        ("indexed vertices", |hw| {
            let mut g = Gx::default();
            // colours by index from the copy
            g.cp(0x50, 1 << 9 | 2 << 13).cp(0x60, 0).cp(0xA2, T).cp(0xB2, 2).cp(0x70, 1 | 4 << 1 | 1 << 13);
            g.bp(0x28, 0).bp(0xC0, 15 << 12 | 15 << 8 | 15 << 4 | 10 | 1 << 19);
            g.0.extend([0x90, 0, 3]);
            for (x, y) in [(300.0f32, 300.0f32), (400.0, 300.0), (300.0, 400.0)] {
                for f in [x, y, 0.0] { g.0.extend(f.to_bits().to_be_bytes()); }
                g.0.push(1);
            }
            gx_parse(hw, &g);
            0
        }),
        ("an EFB peek", |hw| hw.read32(0xC800_0000 | 20 << 2 | 20 << 12) as u64),
        ("an EFB poke", |hw| { hw.write32(0xC800_0000 | 20 << 2 | 20 << 12, 0xFF12_3456); 0 }),
        ("a texture's bytes changed after its draw", |hw| {
            let mut g = Gx::default();
            gx_use_tex(&mut g, T, 200.0);
            gx_parse(hw, &g);
            hw.write32(0x8000_0000 | T, 0x07E0_07E0);
            let mut g = Gx::default();
            gx_use_tex(&mut g, T, 400.0);
            gx_parse(hw, &g);
            0
        }),
        ("a CI texture", |hw| {
            let mut g = Gx::default();
            for k in 0..256 { hw.ram[0x21_0000 + 2 * k] = k as u8; }
            g.bp(0x64, 0x21_0000 >> 5).bp(0x65, 0x200 | 1 << 10).bp(0x98, 0x200 | 1 << 10);
            g.bp(0x30, 159).bp(0x31, 159).bp(0x88, 159 | 159 << 10 | 9 << 20).bp(0x94, T >> 5);
            gx_quad160(&mut g, 200.0);
            gx_parse(hw, &g);
            0
        }),
        ("a TMEM preload", |hw| {
            let mut g = Gx::default();
            g.bp(0x60, T >> 5).bp(0x61, 0).bp(0x62, 0).bp(0x63, 0x40);
            gx_parse(hw, &g);
            hw.gpu.tmem[..0x800].iter().fold(0, |h, &b| h * 31 % 0xFFFF_FFFB + b as u64)
        }),
        ("the state saved", |hw| { hw.finish_drawing(); ram_hash(hw) }),
    ];
    for (name, access) in accesses {
        let run = |on: bool| {
            let mut hw = background_hw(on, 0);
            let mut g = gx_red_corner();
            gx_textured(&mut g, &mut hw);
            gx_parse(&mut hw, &g);
            hw.finish_drawing();
            hw.gpu.fence.slow.store(if on { 15 } else { 0 }, std::sync::atomic::Ordering::Relaxed);
            let mut g = Gx::default();
            gx_copy_tex(&mut g, T);
            gx_parse(&mut hw, &g);
            if on { assert_eq!(hw.ram32(T + 0x40), 0, "still to come"); }
            let r = access(&mut hw);
            hw.finish_drawing();
            (r, ram_hash(&hw), efb_hash(&hw))
        };
        let step = run(false);
        assert_eq!(run(true), step, "{name}");
    }
}

/// The DSP's DMA, a game's audio block and the picture wait too
#[test]
fn sound_and_the_picture_wait_for_the_background_copies() {
    let run = |on: bool| {
        let mut hw = background_hw(on, 0);
        let g = gx_red_corner();
        gx_parse(&mut hw, &g);
        hw.finish_drawing();
        hw.gpu.fence.slow.store(if on { 15 } else { 0 }, std::sync::atomic::Ordering::Relaxed);
        let copy = |hw: &mut Hw, to: u32| { let mut g = Gx::default(); gx_copy_tex(&mut g, to); gx_parse(hw, &g); };
        // the DSP: 0x20 bytes of the copy to DMEM
        copy(&mut hw, 0x30_0000);
        let Hw { dsp, ram, .. } = &mut hw;
        dsp.core.with_ram(ram, |c| {
            // DSMAH, DSMAL, DSPA, DSCR, then DSBL starts it
            for (r, v) in [(0xCEu16, 0x30), (0xCF, 0), (0xCD, 0), (0xC9, 0), (0xCB, 0x20)] { c.write_ifx(r, v); }
        });
        let dmem = dsp.core.dram[..16].to_vec();
        // audio DMA
        copy(&mut hw, 0x40_0000);
        mmio_w16(&mut hw, 0x5030, 0x40);
        mmio_w16(&mut hw, 0x5032, 0);
        mmio_w16(&mut hw, 0x5036, 0x8001);
        let due = hw.dsp.audio_due.unwrap();
        hw.update(due);
        let sound = hw.ai.dma.queue.iter().flatten().map(|f| f.to_bits()).collect::<Vec<u32>>();
        (dmem, sound)
    };
    let step = run(false);
    assert!(step.0.iter().any(|&v| v != 0) && step.1.iter().any(|&v| v != 0));
    assert_eq!(run(true), step);
}

/// Translated loads and stores wait as well: integer and floating point, once the block is
/// translated (the RAM they use first is free, then being written)
#[test]
fn the_jits_loads_and_stores_wait_for_the_background_copies() {
    use crate::common::cpu::gekko::jit::Jit;
    let ls = |op: u32, d: u32, off: u32| op << 26 | d << 21 | 4 << 16 | off;
    // lwz, lbz, lhz, lfd, lfs and a word across the copy's start; and stores
    for code in [ls(32, 5, 0x40), ls(34, 5, 0x81), ls(40, 5, 0x42), ls(50, 5, 0x48), ls(48, 5, 0x44), ls(32, 5, 0xFFFE), ls(36, 6, 0x40), ls(38, 6, 0x41), ls(54, 6, 0x48), ls(52, 6, 0x4C)] {
        let run = |on: bool| {
            let mut hw = background_hw(on, 0);
            let g = gx_red_corner();
            gx_parse(&mut hw, &g);
            hw.finish_drawing();
            for (k, w) in [code, 0x4E80_0020].iter().enumerate() { hw.set_ram32(0x8000_4000 + 4 * k as u32, *w); }
            // (address translation as a booted game has it)
            let mut cpu = GcSystem::from_rom(&test_dol(&[0x4800_0000]), "t.dol", &[]).unwrap().cpu.clone();
            let mut jit = Jit::new();
            let mut go = |hw: &mut Hw, at: u32| {
                cpu.msr |= 0x2030;
                cpu.gpr[4] = at;
                cpu.gpr[6] = 0x1122_3344;
                (cpu.fpr[6].ps0, cpu.fpr[6].ps1) = (1.75f64.to_bits(), 1.75f64.to_bits());
                cpu.pc = 0x8000_4000;
                cpu.spr[crate::common::cpu::gekko::SPR_LR] = 0x8000_5000;
                for _ in 0..10 { if cpu.pc == 0x8000_5000 { break; } let c = cpu.cycles; jit.run(&mut cpu, hw, c + 1); }
                assert_eq!(cpu.pc, 0x8000_5000);
                (cpu.gpr[5], cpu.fpr[5])
            };
            for _ in 0..50 { go(&mut hw, 0x8050_0000); }
            hw.gpu.fence.slow.store(if on { 15 } else { 0 }, std::sync::atomic::Ordering::Relaxed);
            let mut g = Gx::default();
            gx_copy_tex(&mut g, 0x30_0000);
            gx_parse(&mut hw, &g);
            let r = go(&mut hw, 0x8030_0000);
            hw.finish_drawing();
            (r, ram_hash(&hw), jit.compiled > 0)
        };
        let step = run(false);
        assert!(step.2);
        assert_eq!(run(true), step, "{code:08X}");
    }
}

/// Drawing never falls more than two fields behind, and a machine dropped with drawing
/// still to do waits for it (it uses the machine's RAM)
#[test]
fn the_background_stays_close_and_ends_with_the_machine() {
    let mut hw = background_hw(true, 4);
    let mut at = Vec::new();
    for f in 0..8 {
        let mut g = if f == 0 { gx_red_corner() } else { Gx::default() };
        gx_copy_tex(&mut g, 0x30_0000);
        gx_copy_tex(&mut g, 0x40_0000);
        gx_parse(&mut hw, &g);
        at.push(hw.gpu.bg.as_ref().unwrap().submitted);
        hw.gpu.end_field();
        if f >= 2 { assert!(hw.gpu.bg.as_ref().unwrap().shared.done() >= at[f - 2], "field {f}"); }
    }
    let bg = hw.gpu.bg.as_ref().unwrap();
    assert!(bg.waited > std::time::Duration::ZERO && bg.shared.done() < bg.submitted, "still behind");
    let (fence, all) = (hw.gpu.fence.clone(), bg.submitted);
    drop(hw);
    assert_eq!(fence.done(), all);
}

/// In a whole machine: "background=1" draws there, and the frames are the same
#[test]
fn a_game_drawn_in_the_background_shows_the_same_frames() {
    let run = |set: &str| {
        let dol = test_dol(&[li(3, 0), 0x3863_0001, 0x4BFF_FFFC]);
        let mut sys = GcSystem::from_rom(&dol, "t.dol", &[]).unwrap();
        sys.apply_settings(set);
        sys.hw.gpu.fence.slow.store(60, std::sync::atomic::Ordering::Relaxed);
        // the picture: 640 x 480 at 100000
        for (o, v) in [(0x02u32, 1u16), (0x00, 480 << 4 | 6), (0x48, 40 << 8 | 40), (0x1C, 0x10), (0x1E, 0), (0x24, 0x10), (0x26, 0)] { sys.hw.write16(0xCC00_2000 + o, v); }
        let mut out = Vec::new();
        for f in 0..4u8 {
            let mut g = gx_screen();
            let c = [40 * f + 60, 200, 10, 255];
            gx_triangle(&mut g, [(0.0, 0.0, 0.0, c), (640.0, 0.0, 0.0, c), (0.0, 480.0, 0.0, c)]);
            g.bp(0x49, 0).bp(0x4A, 639 | 479 << 10).bp(0x4B, 0x10_0000 >> 5).bp(0x4D, 640 * 2 / 32).bp(0x4E, 256);
            g.bp(0x53, 21 << 12 | 22 << 18).bp(0x54, 21).bp(0x52, 1 << 14);
            { let Hw { gpu, ram, .. } = &mut sys.hw; gpu.parse_for_test(&g.0, ram); }
            sys.run_frame(0);
            out.push(sys.frame.clone());
        }
        // (one more field, with nothing left to draw)
        sys.hw.finish_drawing();
        sys.run_frame(0);
        out.push(sys.frame.clone());
        (out, sys.hw.gpu.bg.is_some())
    };
    let (step, a) = run("background=0,threads=4");
    let (bg, b) = run("background=1,threads=4");
    assert!(!a && b);
    assert!(step[0] != step[1] && step[1] != step[2], "the picture changes");
    // (the pictures come in the same order, up to two fields late, and all are the right ones)
    // (-1: nothing shown yet)
    let at: Vec<i32> = bg.iter().map(|p| if p.iter().all(|&b| b == 0) { -1 } else { step.iter().position(|s| s == p).expect("a picture from the step run") as i32 }).collect();
    assert!(at.windows(2).all(|w| w[0] <= w[1]) && at[..4].iter().enumerate().all(|(k, &p)| p <= k as i32 && k as i32 - p <= 2), "{at:?}");
    assert!(at[..4].iter().enumerate().any(|(k, &p)| p < k as i32), "none was late: {at:?}");
    assert!(bg.last() == step.last(), "once drawing has caught up it's the newest");
}

/// A finished copy's marks go, but not where a copy still to be made overlaps it
#[test]
fn a_finished_copys_marks_go_and_an_overlapping_ones_stay() {
    use crate::common::cpu::gekko::jit::BUSY_WRITE;
    let mut hw = background_hw(true, 0);
    let mut g = gx_red_corner();
    gx_copy_tex(&mut g, 0x30_0000);
    gx_parse(&mut hw, &g);
    // (its draw and copy are done, but nobody has looked yet)
    while hw.gpu.bg.as_ref().unwrap().shared.done() < 2 { std::thread::yield_now(); }
    hw.gpu.fence.slow.store(100, std::sync::atomic::Ordering::Relaxed);
    let mut g = Gx::default();
    gx_copy_tex(&mut g, 0x30_2800);
    { let Hw { gpu, ram, .. } = &mut hw; gpu.parse_for_test(&g.0, ram); gpu.collect(); }
    hw.sync_irqs();
    let marked = |hw: &Hw, a: usize| hw.code[a >> 5] & BUSY_WRITE != 0;
    assert!(!marked(&hw, 0x30_0000) && !marked(&hw, 0x30_2700));
    assert!(marked(&hw, 0x30_27E0) && marked(&hw, 0x30_2800) && marked(&hw, 0x30_B000) && marked(&hw, 0x30_E000));
    // the first copy's block at 302800 is red with some blue; the second's is its top left
    hw.gpu.fence.slow.store(0, std::sync::atomic::Ordering::Relaxed);
    let v = hw.read32(0x8030_2800);
    assert_eq!(v, hw.ram32(0x30_0000));
    hw.finish_drawing();
    assert!(hw.code.iter().all(|&c| c == 0));
}

/// (GC_FRAMES) A frame's commands through the gather pipe a word at a time, as the CPU's
/// stores bring them: what that costs next to the drawing work itself
#[test]
#[ignore]
fn bench_fifo_stores() {
    for path in std::env::var("GC_FRAMES").unwrap().split(',') {
        let d = gpu::capture::FrameDump::decode(&std::fs::read(path).unwrap()).unwrap();
        for _ in 0..3 {
            let mut hw = Hw::new(None, None);
            let (mut g, ram) = d.gpu(true);
            std::mem::swap(&mut hw.gpu, &mut g);
            hw.ram = ram;
            hw.gpu.background = true;
            for (o, v) in [(0x20u32, 0xA840u32), (0x22, 0x4F), (0x24, 0xA820), (0x26, 0x57), (0x30, 0), (0x32, 0), (0x34, 0xA840), (0x36, 0x4F), (0x38, 0xA840), (0x3A, 0x4F), (0x02, 0x11)] { hw.write16(0xCC00_0000 + o, v as u16); }
            for (o, v) in [(0x300C, 0x4F_A840), (0x3010, 0x57_A820), (0x3014, 0x4F_A840)] { mmio_w32(&mut hw, o, v); }
            let t = std::time::Instant::now();
            let s0 = hw.gpu.stats;
            for c in d.cmds.chunks_exact(4) { hw.write32(0xCC00_8000, u32::from_be_bytes(c.try_into().unwrap())); }
            let all = t.elapsed();
            let waited = hw.gpu.waited();
            hw.finish_drawing();
            let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
            let s = hw.gpu.stats;
            let known = ms(s.vertices - s0.vertices) + ms(s.setup) + ms(s.textures) + ms(waited);
            println!("FIFO {} KB, {} prims {} vertices ({} hits): {:.1} ms, of it vertices {:.1} setup {:.1} textures {:.1} waits {:.1}: the rest {:.1} ms ({:.0} ns a store)", d.cmds.len() / 1024, hw.gpu.primitives, hw.gpu.vertices, hw.gpu.vertex_cache.hits,
                ms(all), ms(s.vertices), ms(s.setup), ms(s.textures), ms(waited), ms(all) - known, (ms(all) - known) * 1e6 / (d.cmds.len() / 4) as f64);
        }
    }
}

/// (ignored) The CPU benchmarks as a game runs them: through the frame loop (idle check and
/// all), with little else going on. Host time less translation, per million cycles.
#[test]
#[ignore]
fn bench_cpu_frames() {
    for (name, elf) in [("jit_mix.elf", &include_bytes!("testdata/jit_mix.elf")[..]), ("jit_game.elf", &include_bytes!("testdata/jit_game.elf")[..])] {
        let mut best = f64::MAX;
        let mut line = String::new();
        for _ in 0..8 {
            let mut sys = GcSystem::from_rom(elf, name, &[]).unwrap();
            let t = std::time::Instant::now();
            // (run_field's loop, ending with the program)
            while sys.hw.ram32(0x1000) != 1 {
                let stop = sys.hw.next_event.min(sys.cpu.cycles + 1000);
                while sys.cpu.cycles < stop && sys.hw.ram32(0x1000) != 1 {
                    let from = sys.jit.run(&mut sys.cpu, &mut sys.hw, stop);
                    if sys.cpu.pc < from { sys.idle.check(&sys.hw, sys.cpu.pc, from, &sys.cpu.gpr); }
                }
                sys.hw.update(sys.cpu.cycles);
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 - sys.jit.compile_us as f64 / 1000.0;
            let per = ms / (sys.cpu.cycles as f64 / 1e6);
            if per < best { best = per; line = format!("FRAMES {name}: {ms:.1} ms, {per:.2} ms per million cycles, {} block runs, {} optimised", sys.jit.runs, sys.jit.optimized); }
        }
        println!("{line}");
    }
}

/// Linked blocks stop where unlinked ones do: after every field of a program full of
/// interrupts, rewritten code and mode changes (jit_link.c), and of the other test programs,
/// the CPU's whole state, its cycle count and RAM are the same with links as with a return
/// to the run loop after each block
#[test]
fn linked_blocks_run_as_single_ones() {
    use crate::common::cpu::gekko::jit::Jit;
    for (name, elf) in [("jit_link.elf", &include_bytes!("testdata/jit_link.elf")[..]), ("jit_mix.elf", &include_bytes!("testdata/jit_mix.elf")[..]), ("jit_game.elf", &include_bytes!("testdata/jit_game.elf")[..])] {
        let start = |chain: bool| {
            let mut sys = GcSystem::from_rom(elf, name, &[]).unwrap();
            sys.jit = Box::new(if chain { Jit::new() } else { Jit::single() });
            // (optimised, so linked, almost at once)
            (sys.jit.hot, sys.jit.opt_runs) = (1, 2);
            sys
        };
        let (mut a, mut b) = (start(false), start(true));
        // (the boot writes the time of day: both the same second)
        while a.hw.ram32(0x30D8) != b.hw.ram32(0x30D8) || a.hw.ram32(0x30DC) != b.hw.ram32(0x30DC) { (a, b) = (start(false), start(true)); }
        let mut fields = 0;
        let mut done = 0;
        while done < 2 {
            a.run_field();
            b.run_field();
            fields += 1;
            assert_eq!(a.cpu.cycles, b.cpu.cycles, "{name}: cycles, field {fields}");
            assert_eq!((a.cpu.pc, a.cpu.msr, a.cpu.cr, a.cpu.gpr), (b.cpu.pc, b.cpu.msr, b.cpu.cr, b.cpu.gpr), "{name}: field {fields}");
            assert!(a.cpu.fpr == b.cpu.fpr && a.cpu.spr == b.cpu.spr, "{name}: field {fields}");
            assert!(a.hw.ram == b.hw.ram, "{name}: RAM, field {fields}");
            assert!(fields < 200, "{name} never ends: pc {:08X}", a.cpu.pc);
            done += (a.hw.ram32(0x1000) == 1) as u32;
        }
        if name == "jit_link.elf" {
            let out: Vec<u32> = (0..8).map(|k| a.hw.ram32(0x1000 + 4 * k)).collect();
            assert!(out[3] > 3000 && out[5] >= 3358 && out[7] == 3358, "decrementer, external and finish interrupts came: {out:?}");
            assert!(a.idle_cycles > 0 && a.idle_cycles == b.idle_cycles, "the wait was skipped, in both");
            assert!(b.jit.evicted > 300, "the rewritten code was dropped: {}", b.jit.evicted);
        }
        assert!(b.jit.runs * 2 < a.jit.runs, "{name}: {} runs from the run loop, {} without links", b.jit.runs, a.jit.runs);
    }
}

/// A picture still to be made in the background is of the XFB as it was: a write there waits
#[test]
fn a_background_picture_is_of_the_xfb_as_it_was() {
    let run = |on: bool| {
        let mut hw = background_hw(on, if on { 30 } else { 0 });
        for (o, v) in [(0x02u32, 1u16), (0x00, 480 << 4 | 6), (0x48, 40 << 8 | 40), (0x1C, 0x10), (0x1E, 0), (0x24, 0x10), (0x26, 0)] { hw.write16(0xCC00_2000 + o, v); }
        let mut g = gx_red_corner();
        g.bp(0x49, 0).bp(0x4A, 639 | 479 << 10).bp(0x4B, 0x10_0000 >> 5).bp(0x4D, 640 * 2 / 32).bp(0x4E, 256);
        g.bp(0x53, 21 << 12 | 22 << 18).bp(0x54, 21).bp(0x52, 1 << 14);
        gx_parse(&mut hw, &g);
        let mut frame = vec![0u8; 640 * 480 * 4];
        let later = { let Hw { gpu, vi, ram, .. } = &mut hw; gpu.picture(vi, ram, 640, 480) };
        assert_eq!(later, on);
        if !later { hw.vi.render(&hw.ram, &mut frame, 640, 480, None); }
        hw.take_marks();
        for k in 0..64 { hw.write32(0x8010_0000 + 4 * k, 0xFFFF_FFFF); }
        hw.finish_drawing();
        hw.gpu.show(&mut frame);
        (frame, ram_hash(&hw))
    };
    let step = run(false);
    assert!(step.0.iter().any(|&b| b != 0 && b != 0xFF));
    assert!(run(true) == step);
}

/// A wait that saves and reloads a whole thread each turn (spin.c, as Paper Mario's) is
/// skipped, with the JIT and without, and the game's work comes out the same
#[test]
fn a_wait_that_calls_functions_is_skipped() {
    let run = |set: &str| {
        let mut sys = GcSystem::from_rom(include_bytes!("testdata/spin.elf"), "spin.elf", &[]).unwrap();
        sys.apply_settings(set);
        sys.jit.opt_runs = 50;
        // each frame's hash, by frame
        let mut out = std::collections::BTreeMap::new();
        for _ in 0..12 { sys.run_field(); out.insert(sys.hw.ram32(0x1000), sys.hw.ram32(0x1004)); }
        (out, sys.idle_cycles as f64 / sys.cpu.cycles as f64, sys.spin.probes, sys.hw.ram32(0x1000))
    };
    let (all, idle, ..) = run("idle=0");
    assert_eq!(idle, 0.0);
    assert!(all.len() >= 6, "{all:?}");
    for set in ["idle=1", "idle=1,jit=0"] {
        let (out, idle, probes, frames) = run(set);
        assert_eq!(out, all, "{set}");
        assert!(idle > 0.9, "{set}: {idle} skipped");
        assert!(probes < 60, "{set}: {probes} looks in {frames} frames");
    }
}

/// What isn't a wait isn't skipped: a loop that counts (in a register, in RAM), reads the
/// time or a hardware register, or runs with an interrupt line up; and a proven one is
/// looked at again once something it reads has changed
#[test]
fn only_a_turn_that_changes_nothing_repeats() {
    let start = |code: &[u32]| {
        let mut sys = GcSystem::from_rom(&test_dol(code), "t.dol", &[]).unwrap();
        for _ in 0..40 { sys.hw.now = sys.cpu.cycles; sys.cpu.step(&mut sys.hw); }
        // (to a place in the loop: the branch back at its end)
        while sys.cpu.last_inst >> 26 != 18 { sys.hw.now = sys.cpu.cycles; sys.cpu.step(&mut sys.hw); }
        sys
    };
    // looks as often as it takes to be tried once
    let look = |sys: &mut GcSystem| {
        let pc = sys.cpu.pc;
        (0..3).any(|_| { assert_eq!(sys.cpu.pc, pc); let stop = sys.cpu.cycles + 100_000; sys.spin.look(&mut sys.cpu, &mut sys.hw, stop) })
    };
    let lis_r4 = 0x3C80_8000u32; // r4 = 80000000
    let store_same = [0x3860_0005u32, 0x9064_1000, 0x80A4_1000, 0x80C4_1004]; // r3 = 5; [1000] = r3; r5 = [1000]; r6 = [1004]
    let wait = [&[lis_r4][..], &store_same, &[0x4BFF_FFF0]].concat();
    let mut sys = start(&wait);
    assert!(look(&mut sys), "writes the same, reads the same");
    assert!(sys.spin.still(&sys.cpu, &mut sys.hw));
    sys.cpu.cycles += 500;
    sys.spin.skipped_to(sys.cpu.cycles);
    assert!(sys.spin.still(&sys.cpu, &mut sys.hw), "still there after an event");
    sys.hw.set_ram32(0x1000, 9);
    assert!(sys.spin.still(&sys.cpu, &mut sys.hw), "(what it writes before reading doesn't matter)");
    sys.hw.set_ram32(0x1004, 1);
    assert!(!sys.spin.still(&sys.cpu, &mut sys.hw), "what it reads changed");
    sys.hw.set_ram32(0x1000, 5);
    assert!(!sys.spin.still(&sys.cpu, &mut sys.hw), "and the proof is gone");
    assert!(look(&mut sys));
    sys.hw.pi.mask = 0x100;
    sys.hw.pi.cause |= 0x100;
    assert!(!sys.spin.still(&sys.cpu, &mut sys.hw), "an interrupt is up");
    assert!(!look(&mut sys));
    let mut sys = start(&wait);
    assert!(look(&mut sys));
    sys.cpu.cycles += 1;
    assert!(!sys.spin.still(&sys.cpu, &mut sys.hw), "the CPU ran on");
    for (what, body) in [
        ("counts in a register", vec![0x38A5_0001u32]),
        ("counts in RAM", vec![0x80A4_1000, 0x38A5_0001, 0x90A4_1000, 0x38A0_0000]),
        ("reads the time base", vec![0x7CAC_42E6, 0x38A0_0000]),
        ("reads the decrementer", vec![0x7CB6_02A6, 0x38A0_0000]),
        ("reads a hardware register", vec![0x3CE0_CC00, 0xA0A7_2030, 0x38A0_0000]),
        ("writes a hardware register", vec![0x3CE0_CC00, 0x38A0_0000, 0xB0A7_4000]),
        ("counts in an SPR", vec![0x7CB0_42A6, 0x38A5_0001, 0x7CB0_43A6, 0x38A0_0000]),
        ("empties the gather pipe", vec![0x38A0_0000, 0x7CB9_E3A6]),
    ] {
        let code = [&[lis_r4][..], &body, &[0x4800_0000 | (4 * body.len() as u32).wrapping_neg() & 0x03FF_FFFC]].concat();
        let mut sys = start(&code);
        assert!(!look(&mut sys), "{what}");
        assert_eq!(sys.spin.probes, 1, "{what}: it was tried");
    }
}

/// Vertices a display list repeats are made once, but never kept past a change to what
/// they're made from: the list draws as the same commands do outside one
#[test]
fn repeated_vertices_in_a_display_list_follow_every_change() {
    const LIST: usize = 0x50_0000;
    // positions at 400000 (and moved ones at 401000; the last three for a wider stride), texture coordinates at 402000
    let setup = || {
        let mut hw = Hw::new(None, None);
        let mut g = gx_screen();
        gx_textured(&mut g, &mut hw);
        for (at, dx) in [(0x40_0000usize, 0.0f32), (0x40_1000, 170.0)] {
            for (k, (x, y)) in [(0.0f32, 0.0f32), (160.0, 0.0), (160.0, 160.0), (0.0, 160.0), (160.0, 300.0), (0.0, 0.0), (0.0, 300.0)].into_iter().enumerate() {
                for (i, f) in [x + dx, y, 0.0].into_iter().enumerate() { hw.ram[at + 12 * k + 4 * i..][..4].copy_from_slice(&f.to_be_bytes()); }
            }
        }
        for (k, (s, t)) in [(0.0f32, 0.0f32), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].into_iter().enumerate() {
            for (i, f) in [s, t].into_iter().enumerate() { hw.ram[0x40_2000 + 8 * k + 4 * i..][..4].copy_from_slice(&f.to_be_bytes()); }
        }
        // a translation for an indexed XF load
        hw.ram[0x40_3000..0x40_3004].copy_from_slice(&300.0f32.to_be_bytes());
        g.cp(0x50, 2 << 9).cp(0x60, 2);
        g.cp(0xA0, 0x40_0000).cp(0xB0, 12).cp(0xA4, 0x40_2000).cp(0xB4, 8).cp(0xAC, 0x40_3000).cp(0xBC, 4);
        // format 1: the texture coordinates' first halves: 1.0 is 1.98
        g.cp(0x71, 1 | 4 << 1 | 1 << 21 | 3 << 22 | 13 << 25);
        g.run(&mut hw);
        hw
    };
    let quad = |g: &mut Gx, vat: u8| { g.0.extend([0x80 | vat, 0, 4]); for k in 0..4u8 { g.0.extend([k, k]); } };
    type Change = (&'static str, u8, fn(&mut Gx));
    let changes: [Change; 8] = [
        ("nothing", 0, |_| ()),
        ("the matrix", 0, |g| { g.xff(3, &[200.0]); }),
        ("an indexed matrix load", 0, |g| { g.0.push(0x20); g.0.extend(3u32.to_be_bytes()); }),
        ("the array", 0, |g| { g.cp(0xA0, 0x40_1000); }),
        ("the stride", 0, |g| { g.cp(0xB0, 24); }),
        ("the texture scale", 0, |g| { g.bp(0x30, 3); }),
        ("the format", 0, |g| { g.cp(0x70, 1 | 4 << 1 | 1 << 13 | 5 << 14 | 1 << 21 | 2 << 22); }),
        ("another format", 1, |_| ()),
    ];
    let mut seen = std::collections::HashSet::new();
    for (what, vat, change) in changes {
        let draw = |list: bool| {
            let mut hw = setup();
            let mut g = Gx::default();
            quad(&mut g, 0);
            quad(&mut g, 0);
            change(&mut g);
            quad(&mut g, vat);
            if list {
                g.0.resize(g.0.len().next_multiple_of(32), 0);
                hw.ram[LIST..LIST + g.0.len()].copy_from_slice(&g.0);
                let mut c = Gx::default();
                c.0.push(0x40);
                c.0.extend((LIST as u32).to_be_bytes());
                c.0.extend((g.0.len() as u32).to_be_bytes());
                c.run(&mut hw);
                assert!(hw.gpu.vertex_cache.hits >= 4, "{what}: {} hits", hw.gpu.vertex_cache.hits);
            } else {
                g.run(&mut hw);
                assert_eq!(hw.gpu.vertex_cache.hits, 0);
            }
            efb_hash(&hw)
        };
        let direct = draw(false);
        assert_eq!(draw(true), direct, "{what}");
        assert!(seen.insert(direct), "{what} shows");
    }
    // RAM changed between two runs of a list
    let mut hw = setup();
    let mut g = Gx::default();
    quad(&mut g, 0);
    g.0.resize(32, 0);
    hw.ram[LIST..LIST + 32].copy_from_slice(&g.0);
    let mut c = Gx::default();
    c.0.push(0x40);
    c.0.extend((LIST as u32).to_be_bytes());
    c.0.extend(32u32.to_be_bytes());
    c.run(&mut hw);
    hw.ram.copy_within(0x40_1000..0x40_1030, 0x40_0000);
    c.run(&mut hw);
    assert_eq!(hw.gpu.efb.get_color(200, 30, 0), [255, 0, 0, 255], "the moved quad");
}
