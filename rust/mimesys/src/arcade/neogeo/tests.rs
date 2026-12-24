//! Neo Geo: the board on synthetic ROMs (a tiny BIOS stand-in), the LSPC's drawing, the
//! sound board's banking and commands.

use std::collections::HashMap;

use super::ng_prot::FixBank;
use super::ng_system::NgSystem;
use crate::common::cpu::m68000::M68kBus;
use super::ng_video::{decode_sprites, NgGfx, NgVideo, SCREEN_W};
use crate::common::system::System;

fn zoomy() -> Vec<u8> {
    // MAME's 000-lo.lo at full size (zoom 0xFF): line n -> tile n / 16, row n % 16
    let mut z = vec![0u8; 0x20000];
    for zoom in 0..256usize {
        for line in 0..256usize {
            // (only the unzoomed table matters here)
            z[zoom << 8 | line] = (((line >> 4) & 0x0F) << 4 | (line & 0x0F)) as u8;
        }
    }
    z
}

/// One 16x16 tile in the C ROM layout (MAME loads c1 / c2 interleaved): every pixel `c`.
fn solid_tile(c: u8) -> Vec<u8> {
    let mut t = vec![0u8; 0x80];
    for y in 0..16 {
        for half in [0x00usize, 0x40] {
            for plane in 0..4 {
                // planes in bytes +0 (bit 0), +2 (bit 1), +1 (bit 2), +3 (bit 3)
                let o = [0usize, 2, 1, 3][plane];
                t[half | y << 2 | o] = if c >> plane & 1 != 0 { 0xFF } else { 0 };
            }
        }
    }
    t
}

#[test]
fn sprite_tiles_decode_to_their_pixels() {
    let mut src = solid_tile(0);
    src.extend(solid_tile(0x0A));
    let (px, mask) = decode_sprites(&src);
    assert_eq!(mask, 0x1FF, "512 pixels");
    assert!(px[..0x80].iter().all(|&b| b == 0));
    assert!(px[0x80..].iter().all(|&b| b == 0xAA), "tile 1: colour 10 everywhere");
    // one pixel: tile 0 row 3 column 9 has plane 0 only
    let mut src = vec![0u8; 0x80];
    src[3 << 2] = 1 << 1; // right half (bytes 0x00..), column 8 + 1, plane 0
    let (px, _) = decode_sprites(&src);
    let p = 3 << 4 | 9;
    assert_eq!((px[p >> 1] >> 4) & 0x0F, 1, "row 3 column 9");
    assert_eq!(px.iter().map(|b| b.count_ones()).sum::<u32>(), 1);
}

fn gfx_with(tiles: &[u8]) -> NgGfx {
    let (sprites, sprite_mask) = decode_sprites(tiles);
    NgGfx { sprites, sprite_mask, fixed: Vec::new(), fixed_bios: vec![0; 0x20000], zoomy: zoomy(), fix_bank: Default::default() }
}

fn pixel(v: &NgVideo, x: usize, line: usize) -> [u8; 4] {
    let i = ((line - 16) * SCREEN_W + x) * 4;
    v.framebuffer[i..i + 4].try_into().unwrap()
}

/// A 16-pixel-wide sprite at x 32 with Y 496 - 64 sits on lines 64-79; outside it, the
/// background (colour 0xFFF); its palette's colour shows; a chained sprite follows at
/// x + 16.
#[test]
fn a_sprite_and_its_chained_neighbour_draw_where_they_belong() {
    let mut src = solid_tile(0);
    src.extend(solid_tile(5));
    let gfx = gfx_with(&src);
    let mut v = NgVideo::new();
    // palette 2 colour 5: pure red (dark bit clear); background 0xFFF: blue
    v.palette_write(2 * 16 + 5, 0x0F00 | 0x4000, 0xFFFF);
    v.palette_write(0xFFF, 0x000F | 0x1000, 0xFFFF);
    for (s, x) in [(1usize, 32u16), (2, 0)] {
        // tile 1, palette 2 in every row of the strip
        for t in 0..32 { v.set_vram(s << 6 | t << 1, 1); v.set_vram((s << 6 | t << 1) + 1, 2 << 8); }
        v.set_vram(0x8000 | s, 0x0FFF); // full size
        let y = 0x200 - 64;
        // sprite 2 is chained to sprite 1
        let yc = if s == 1 { (y as u16) << 7 | 1 } else { 0x40 };
        v.set_vram(0x8200 | s, yc);
        v.set_vram(0x8400 | s, x << 7);
    }
    for line in 16..240 { v.render_line(line, &gfx); }
    let red = pixel(&v, 33, 70);
    assert!(red[0] > 200 && red[1] == 0 && red[2] == 0, "{red:?}");
    assert_eq!(pixel(&v, 50, 70), red, "the chained sprite at x 48-63");
    assert_eq!(pixel(&v, 63, 70), red, "its last pixel");
    let bg = pixel(&v, 33, 60);
    assert!(bg[2] > 200 && bg[0] == 0, "background above it: {bg:?}");
    assert_eq!(pixel(&v, 31, 70), bg, "left of it");
    assert_eq!(pixel(&v, 64, 70), bg, "right of the chain");
    assert_eq!(pixel(&v, 33, 80), bg, "below its one row of tiles");
}

/// Horizontal zoom: at zoom 7 a strip is 8 pixels wide.
#[test]
fn horizontal_zoom_narrows_a_strip() {
    let mut src = solid_tile(0);
    src.extend(solid_tile(3));
    let gfx = gfx_with(&src);
    let mut v = NgVideo::new();
    v.palette_write(3, 0x7FFF, 0xFFFF);
    for t in 0..32 { v.set_vram(1 << 6 | t << 1, 1); }
    v.set_vram(0x8001, 0x07FF);
    v.set_vram(0x8201, ((0x200 - 64) as u16) << 7 | 1);
    v.set_vram(0x8401, 100 << 7);
    v.render_line(70, &gfx);
    let lit: Vec<usize> = (0..SCREEN_W).filter(|&x| pixel(&v, x, 70)[0] > 200).collect();
    assert_eq!(lit, (100..108).collect::<Vec<_>>());
}

/// The fix layer: tile codes and palettes from VRAM 7000 (column-major), pixels in pairs.
#[test]
fn the_fix_layer_draws_over_the_sprites() {
    let mut gfx = gfx_with(&solid_tile(0));
    // fix tile 1: every pixel colour 4 (both nibbles)
    for b in gfx.fixed_bios[32..64].iter_mut() { *b = 0x44; }
    let mut v = NgVideo::new();
    v.palette_write(3 * 16 + 4, 0x00F0 | 0x2000, 0xFFFF);
    // column 5, row 9 (lines 72-79): tile 1, palette 3
    v.set_vram(0x7000 | 5 << 5 | 9, 3 << 12 | 1);
    v.render_line(75, &gfx);
    let g = pixel(&v, 5 * 8 + 3, 75);
    assert!(g[1] > 200 && g[0] == 0, "{g:?}");
    assert_ne!(pixel(&v, 5 * 8 + 8, 75), g, "only 8 pixels");
}

/// VRAM access: the address steps by the modulo, bit 15 kept; reads come from the latch.
#[test]
fn vram_writes_step_by_the_modulo() {
    let mut v = NgVideo::new();
    v.set_modulo(0x20);
    v.set_offset(0x7000);
    for k in 0..3 { v.set_data(0x1000 + k); }
    assert_eq!((v.vram_word(0x7000), v.vram_word(0x7020), v.vram_word(0x7040)), (0x1000, 0x1001, 0x1002));
    v.set_modulo(1);
    v.set_offset(0x87FF);
    v.set_data(0xAAAA);
    v.set_data(0xBBBB);
    assert_eq!((v.vram_word(0x87FF), v.vram_word(0x8000)), (0xAAAA, 0xBBBB), "low 15 bits wrap, bit 15 stays");
    v.set_offset(0x7020);
    assert_eq!(v.data(), 0x1001);
}

/// A board with a hand-written BIOS stand-in: its reset vector runs a program at C00100.
fn board(program: &[u16], m1: Vec<u8>) -> NgSystem {
    board_cart(program, m1, "", HashMap::new())
}

/// The same with a cartridge type; `extra` replaces or adds regions.
fn board_cart(program: &[u16], m1: Vec<u8>, cart: &str, extra: HashMap<String, Vec<u8>>) -> NgSystem {
    let mut bios = vec![0xFFu8; 0x20000];
    let mut put32 = |o: usize, v: u32| bios[o..o + 4].copy_from_slice(&v.to_be_bytes());
    put32(0, 0x0010_F300);
    put32(4, 0x00C0_0100);
    // every autovector to an RTE at C00200 (vectors 25-31)
    for v in 25..32 { put32(v * 4, 0x00C0_0200); }
    for (k, w) in program.iter().enumerate() { bios[0x100 + 2 * k..0x102 + 2 * k].copy_from_slice(&w.to_be_bytes()); }
    bios[0x200..0x202].copy_from_slice(&0x4E73u16.to_be_bytes());
    let mut r = HashMap::new();
    r.insert("mainbios_euro".to_string(), bios);
    r.insert("maincpu".to_string(), vec![0xFF; 0x300000]);
    r.insert("fixed".to_string(), vec![0; 0x20000]);
    r.insert("fixedbios".to_string(), vec![0; 0x20000]);
    r.insert("zoomy".to_string(), zoomy());
    r.insert("sprites".to_string(), vec![0; 0x100]);
    r.insert("audiocpu".to_string(), m1);
    r.insert("audiobios".to_string(), vec![0; 0x20000]);
    r.insert("adpcma".to_string(), vec![0; 0x1000]);
    r.extend(extra);
    NgSystem::new("test", cart, r).unwrap()
}

/// The program sends a sound command; the Z80 (HALT, woken by the NMI) reads it on port
/// 00 and answers through port 0C, which the 68000 sees at 320000.
#[test]
fn a_sound_command_reaches_the_z80_and_its_reply_comes_back() {
    // 68000: move.b #$5A,$320000 ; then loop: bra.s *
    let prog = [0x13FC, 0x005A, 0x0032, 0x0000, 0x60FE];
    // Z80 at 0: im 1; out ($08),a (NMI on); halt; ... NMI at 0x66: in a,($00); inc a; out ($0C),a; retn
    let mut m1 = vec![0u8; 0x30000];
    m1[..6].copy_from_slice(&[0xED, 0x56, 0xD3, 0x08, 0x76, 0x18]);
    m1[6] = 0xFC;
    m1[0x66..0x6D].copy_from_slice(&[0xDB, 0x00, 0x3C, 0xD3, 0x0C, 0xED, 0x45]);
    let mut b = board(&prog, m1);
    // the Z80 runs the cartridge's M1 (latch bit 5, as the BIOS sets it)
    b.bus.sound.as_mut().unwrap().bus.use_cart = true;
    b.run_frame(0);
    let s = b.bus.sound.as_ref().unwrap();
    assert_eq!(s.bus.cmd_reads, 1, "the command was read once");
    assert_eq!(s.bus.reply, 0x5B);
}

/// Z80 banking: IN from port 0B with B = n puts M1 bank n (16 KB) at 8000.
#[test]
fn the_z80_banks_m1_through_its_port_reads() {
    let mut m1 = vec![0u8; 0x50000];
    // bank 3 of the 8000 window: M1 0x10000 + 3 x 0x4000
    m1[0x10000 + 3 * 0x4000] = 0xA5;
    // ld bc,$030B ; in a,(c) ; ld a,($8000) ; out ($0C),a ; halt
    m1[..11].copy_from_slice(&[0x01, 0x0B, 0x03, 0xED, 0x78, 0x3A, 0x00, 0x80, 0xD3, 0x0C, 0x76]);
    let mut b = board(&[0x60FE], m1);
    b.bus.sound.as_mut().unwrap().bus.use_cart = true;
    b.run_frame(0);
    assert_eq!(b.bus.sound.as_ref().unwrap().bus.reply, 0xA5);
}

/// The vertical blank interrupt (level 1) comes once a frame and stays up until the
/// acknowledge register clears it; the power-on IRQ 3 first.
#[test]
fn vblank_interrupts_come_once_a_frame() {
    // move.w #$2000,sr (all levels on) ; loop: addq.l #1,d0 ; bra.s loop ... handler at
    // C00200: addq.l #1,d7 ; move.w #7,$3C000C (acknowledge all) ; rte
    let prog = [0x46FC, 0x2000, 0x5280, 0x60FC];
    let mut b = board(&prog, vec![0; 0x30000]);
    let h = [0x5287u16, 0x33FC, 0x0007, 0x003C, 0x000C, 0x4E73];
    for (k, w) in h.iter().enumerate() { let o = 0x200 + 2 * k; b.bus_bios_patch(o, *w); }
    for _ in 0..10 { b.run_frame(0); }
    // 10 vertical blanks and the power-on IRQ 3
    assert_eq!(b.cpu_d(7), 11);
}

/// The calendar's TP shows at 320001 bit 6 and toggles at 64 Hz after power on.
#[test]
fn the_calendar_tp_toggles_at_320001() {
    let mut b = board(&[0x60FE], vec![0; 0x30000]);
    let mut seen = [false; 2];
    b.run_frame(0);
    // (a frame is close to a whole number of 64 Hz periods: look in between too)
    for _ in 0..20 {
        b.bus.rtc.advance(1000);
        seen[(b.read_byte(0x320001) >> 6 & 1) as usize] = true;
    }
    assert!(seen[0] && seen[1], "{seen:?}");
}

/// Backup RAM only takes writes while unlocked (3A001D), and its writes mark it dirty.
#[test]
fn backup_ram_writes_need_the_unlock() {
    // move.w #$1234,$D00000 ; move.b d0,$3A001D ; move.w #$5678,$D00002 ; bra.s *
    let prog = [0x33FC, 0x1234, 0x00D0, 0x0000, 0x13C0, 0x003A, 0x001D, 0x33FC, 0x5678, 0x00D0, 0x0002, 0x60FE];
    let mut b = board(&prog, vec![0; 0x30000]);
    b.run_frame(0);
    assert_eq!(&b.bus.save_ram[..4], &[0, 0, 0x56, 0x78]);
    assert!(b.is_sram_dirty());
}

fn regions(list: &[(&str, Vec<u8>)]) -> HashMap<String, Vec<u8>> {
    list.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
}

/// KOF 99's SMA: the bank register at 2FFFF0 takes a scrambled bank number; 2FE446 reads
/// 9A37; 2FFFF8 / 2FFFFA give the random numbers (0x2345 first); 2FFFF0 is no longer the
/// standard bank register's.
#[test]
fn the_sma_banks_and_answers_on_its_own_ports() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "sma_kof99", regions(&[("maincpu", vec![0; 0x900000])]));
    // bank index 4 (bank number bit 2 = written bit 8): 0x3CC000 into the bank area
    b.bus_prom_patch(0x100000 + 0x3CC000, 0xBEEF);
    b.bus_prom_patch(0x100000, 0x1111);
    b.bus.write_word(0x2FFFF0, 0x0100);
    assert_eq!(b.bus.read_word(0x200000), 0xBEEF);
    b.bus.write_word(0x2FFFF0, 0x0000);
    assert_eq!(b.bus.read_word(0x200000), 0x1111, "index 0: the start of the bank area");
    assert_eq!(b.bus.read_word(0x2FE446), 0x9A37);
    assert_eq!(b.bus.read_word(0x2FFFF8), 0x2345);
    assert_ne!(b.bus.read_word(0x2FFFFA), 0x2345, "the generator moved on");
}

/// Garou's SMA bank register is at 2FFFC0, and its random numbers read at 2FFFF0.
#[test]
fn garou_moves_the_sma_registers() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "sma_garou", regions(&[("maincpu", vec![0; 0x900000])]));
    // index 1 (written bit 5): 0x100000 in
    b.bus_prom_patch(0x200000, 0x4321);
    b.bus.write_word(0x2FFFC0, 1 << 5);
    assert_eq!(b.bus.read_word(0x200000), 0x4321);
    assert_eq!(b.bus.read_word(0x2FFFF0), 0x2345);
}

/// KOF 98: after 0090 is written at 20AAAA, 000100 reads 00C2 00FD; after 00F0, 4E45 4F2D
/// ("NEO-"); otherwise the ROM.
#[test]
fn kof98_overlays_the_header() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "rom_kof98", regions(&[("maincpu", vec![0; 0x600000])]));
    b.bus_prom_patch(0x100, 0x1234);
    assert_eq!(b.bus.read_word(0x100), 0x1234);
    b.bus.write_word(0x20AAAA, 0x0090);
    assert_eq!((b.bus.read_word(0x100), b.bus.read_word(0x102)), (0x00C2, 0x00FD));
    b.bus.write_word(0x20AAAA, 0x00F0);
    assert_eq!((b.bus.read_word(0x100), b.bus.read_word(0x102)), (0x4E45, 0x4F2D));
    b.bus.write_word(0x20AAAA, 0x00AA);
    assert_eq!(b.bus.read_word(0x100), 0x4E45, "other values don't change it");
}

/// Metal Slug X: command 1 reads a table in the P ROM (0DEDD2) a bit at a time, most
/// significant first.
#[test]
fn mslugx_reads_its_table_a_bit_at_a_time() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "rom_mslugx", HashMap::new());
    b.bus_prom_patch(0xDEDD2, 0xA0C3);
    b.bus.write_word(0x2FFFEA, 0); // init
    b.bus.write_word(0x2FFFE0, 0);
    b.bus.write_word(0x2FFFE2, 1);
    let bits: Vec<u16> = (0..16).map(|_| b.bus.read_word(0x2FFFE0)).collect();
    assert_eq!(bits, [1, 0, 1, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 1, 1]);
}

/// The PVC: 2FE000-2FFFFF is cartridge RAM; writing 2FFFF0 / 2FFFF2 switches the bank.
#[test]
fn the_pvc_banks_from_its_ram() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "pvc_mslug5", regions(&[
        ("maincpu", vec![0; 0x800000]), ("audiocrypt", vec![0; 0x80000]), ("audiocpu", vec![0xFF; 0x90000]),
        ("adpcma", vec![0; 0x1000000])]));
    b.bus.write_word(0x2FE010, 0x5555);
    assert_eq!(b.bus.read_word(0x2FE010), 0x5555);
    b.bus_prom_patch(0x100000 + 0x20000, 0x7777);
    b.bus.write_word(0x2FFFF0, 0x0000);
    // the bank is FF8's high byte | FF9 << 8: 0x20000 into the bank area
    b.bus.write_word(0x2FFFF2, 0x0200);
    assert_eq!(b.bus.read_word(0x200000), 0x7777);
    assert_eq!(b.bus.read_word(0x2FFFF0), 0x00A0);
}

/// Jockey GP: 8 KB of RAM at 200000; and its CMC50 M1 decrypts into the Z80's region.
#[test]
fn jockeygp_has_cartridge_ram() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "cmc50_jockeygp", regions(&[
        ("audiocrypt", vec![0; 0x80000]), ("audiocpu", vec![0xFF; 0x90000])]));
    b.bus.write_word(0x201FFE, 0xCAFE);
    assert_eq!(b.bus.read_word(0x201FFE), 0xCAFE);
    assert_eq!(b.bus.read_word(0x202000), 0xFFFF, "the bank above it");
}

/// Super Bubble Pop: its chip swaps the nibbles of each byte read at 000200-001FFF.
#[test]
fn sbp_swaps_nibbles_of_low_rom() {
    let mut b = board_cart(&[0x60FE], vec![0; 0x30000], "boot_sbp", regions(&[("maincpu", vec![0; 0x80000])]));
    b.bus_prom_patch(0x400, 0x12AB);
    b.bus_prom_patch(0x2000, 0x12AB);
    b.bus_prom_patch(0xD5E, 0x12AB);
    assert_eq!(b.bus.read_word(0x400), 0x21BA);
    assert_eq!(b.bus.read_word(0x2000), 0x12AB, "outside its range");
    assert_eq!(b.bus.read_word(0xD5E), 0x12AB, "MAME's exception");
}

/// Fix ROMs over 128 KB: Garou banks by row (a marker in VRAM 7500 / 7580), KOF 2000 by
/// 2 bits a tile (VRAM 7500). Banks are 4096 tiles, the bank number inverted.
#[test]
fn big_fix_roms_bank_their_tiles() {
    let mut gfx = gfx_with(&solid_tile(0));
    gfx.fixed = vec![0; 0x80000];
    // tile 1 of bank 2 lit (colour 4); tile 1 of bank 3 (= bank number 0) colour 6
    for b in gfx.fixed[(0x2001 << 5)..(0x2002 << 5)].iter_mut() { *b = 0x44; }
    for b in gfx.fixed[(0x3001 << 5)..(0x3002 << 5)].iter_mut() { *b = 0x66; }
    let mut v = NgVideo::new();
    v.fix_cart = true;
    v.palette_write(4, 0x00F0 | 0x2000, 0xFFFF);
    v.palette_write(6, 0x0F00 | 0x4000, 0xFFFF);
    let green = |p: [u8; 4]| p[1] > 200 && p[0] == 0;
    let red = |p: [u8; 4]| p[0] > 200 && p[1] == 0;
    // row 4 (lines 32-39), column 0: tile 1
    v.set_vram(0x7000 | 4, 1);
    v.render_line(35, &gfx);
    assert!(!green(pixel(&v, 3, 35)) && !red(pixel(&v, 3, 35)), "unbanked: tile 1 is blank");
    gfx.fix_bank = FixBank::Garou;
    // a marker for the first row pair: bank 1 (drawn as 1 ^ 3 = 2) from there on
    v.set_vram(0x7500, 0x0200);
    v.set_vram(0x7580, 0xFF01);
    v.render_line(35, &gfx);
    assert!(green(pixel(&v, 3, 35)), "Garou: bank 2");
    v.set_vram(0x7580, 0xFF00);
    v.render_line(35, &gfx);
    assert!(red(pixel(&v, 3, 35)), "Garou: bank 0 draws bank 3");
    gfx.fix_bank = FixBank::Kof2000;
    v.set_vram(0x7500, 0);
    v.set_vram(0x7580, 0);
    // row 4 reads 7500 + 3; column 0 is its top 2 bits: 01 -> bank 2
    v.set_vram(0x7503, 0x1 << 10);
    v.render_line(35, &gfx);
    assert!(green(pixel(&v, 3, 35)), "KOF 2000: bank 2");
    v.set_vram(0x7503, 0x3 << 10);
    v.render_line(35, &gfx);
    assert!(!green(pixel(&v, 3, 35)) && !red(pixel(&v, 3, 35)), "KOF 2000: 3 -> bank 0, blank");
    // column 1 takes the next 2 bits down
    v.set_vram(0x7000 | 1 << 5 | 4, 1);
    v.set_vram(0x7503, 0x0 << 8 | 0x3 << 10);
    v.render_line(35, &gfx);
    assert!(red(pixel(&v, 8 + 3, 35)), "column 1: 0 -> bank 3");
}

/// A cartridge type the core doesn't know is refused rather than run wrong.
#[test]
fn unknown_cartridge_types_are_refused() {
    let mut r = HashMap::new();
    r.insert("mainbios_euro".to_string(), vec![0; 0x20000]);
    assert!(NgSystem::new("x", "boot_kf2k3bl", r).is_err());
}
