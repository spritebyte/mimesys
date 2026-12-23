use super::mem::{self, *};
use super::*;

fn gif_tag(nloop: u64, eop: bool, prim: Option<u64>, flg: u64, regs: &[u64]) -> u128 {
    let mut lo = nloop | (eop as u64) << 15 | flg << 58 | ((regs.len() as u64) & 15) << 60;
    if let Some(p) = prim { lo |= 1 << 46 | p << 47; }
    let hi = regs.iter().enumerate().fold(0u64, |a, (k, &r)| a | r << (4 * k));
    lo as u128 | (hi as u128) << 64
}

fn ad(reg: usize, v: u64) -> u128 { v as u128 | (reg as u128) << 64 }

/// A 64x64 PSMCT32 frame at block 0, scissor over it, no Z
/// (tests that flip the drawing side's test switches take turns)
static DRAW_FLAGS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn setup(gs: &mut Gs) {
    gs.write_reg(FRAME_1, 1 << 16);
    gs.write_reg(SCISSOR_1, 63 << 16 | 63 << 48);
    gs.write_reg(TEST_1, 0);
}

fn px(gs: &mut Gs, x: u32, y: u32) -> u32 { gs.flush(); mem::read(&gs.vram, PSMCT32, x, y, 0, 1) }

#[test]
fn every_layout_round_trips_and_pixels_dont_collide() {
    let mut vram = vec![0u8; VRAM_SIZE];
    for &psm in &[PSMCT32, PSMCT16, PSMCT16S, PSMT8, PSMT4, PSMZ32, PSMZ16] {
        vram.iter_mut().for_each(|b| *b = 0);
        let mask = if mem::bpp(psm) == 32 { u32::MAX } else { (1u32 << mem::bpp(psm)) - 1 };
        for y in 0..128 { for x in 0..128 { mem::write(&mut vram, psm, x, y, 0, 2, (x * 131 + y * 7 + 1) & mask); } }
        for y in 0..128 { for x in 0..128 {
            assert_eq!(mem::read(&vram, psm, x, y, 0, 2), (x * 131 + y * 7 + 1) & mask, "psm {psm:X} at {x},{y}");
        } }
    }
}

#[test]
fn psmct32_page_layout_matches_the_manual() {
    // block 1 of a page is at (8, 0); pixel (1, 0) is word 1, (0, 1) is word 2
    assert_eq!(mem::addr32(8, 0, 0, 1, false), 256);
    assert_eq!(mem::addr32(1, 0, 0, 1, false), 4);
    assert_eq!(mem::addr32(0, 1, 0, 1, false), 8);
    assert_eq!(mem::addr32(0, 32, 0, 1, false), 8192, "the next page down");
    assert_eq!(mem::addr32(0, 0, 0, 1, true), 0x18 * 256, "Z32: block XOR 18h");
}

#[test]
fn a_32_bit_upload_through_gif_image_lands_where_it_should() {
    let mut gs = Gs::new();
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, (0u64 << 32) | 1 << 48 | 0 << 56));   // DBP 0, DBW 1, PSMCT32
    gs.feed(ad(TRXPOS, 4 << 32 | 2 << 48));                     // to (4, 2)
    gs.feed(ad(TRXREG, 2 | 2 << 32));                           // 2 x 2
    gs.feed(ad(TRXDIR, 0));
    gs.feed(gif_tag(1, true, None, 2, &[]));
    gs.feed(0x0000_0004_0000_0003_0000_0002_0000_0001);
    assert_eq!([px(&mut gs, 4, 2), px(&mut gs, 5, 2), px(&mut gs, 4, 3), px(&mut gs, 5, 3)], [1, 2, 3, 4]);
}

/// A DIRECT packet (VIF side) arriving while a PATH3 IMAGE packet is half way (Baldur's
/// Gate: Dark Alliance, GIF_MODE IMT) is a packet of its own: its FINISH goes in, the image
/// goes on where it left off, and no image data is taken for register writes
#[test]
fn a_direct_packet_inside_a_path3_image_keeps_both_apart() {
    let mut gs = Gs::new();
    gs.set_path(3);
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, (0u64 << 32) | 1 << 48));                // DBP 0, DBW 1, PSMCT32
    gs.feed(ad(TRXPOS, 0));
    gs.feed(ad(TRXREG, 4 | 2 << 32));                              // 4 x 2
    gs.feed(ad(TRXDIR, 0));
    gs.feed(gif_tag(4, true, None, 2, &[]));                       // IMAGE, 4 quadwords
    gs.feed(0x0000_0004_0000_0003_0000_0002_0000_0001);
    // PATH2 cuts in: FINISH
    gs.set_path(2);
    gs.feed(gif_tag(1, true, None, 0, &[0xE]));
    gs.feed(ad(FINISH, 0));
    gs.set_path(3);
    gs.feed(0x0000_0008_0000_0007_0000_0006_0000_0005);
    // the image's last two quadwords: words that would read as A+D writes to FRAME_1
    gs.feed(ad(FRAME_1, 0x1234));
    gs.feed(ad(FRAME_1, 0x5678));
    assert!(gs.events() & 2 != 0, "the FINISH went in");
    assert_eq!(gs.regs[FRAME_1], 0, "image data taken for register writes");
    let row = |gs: &mut Gs, y| [0, 1, 2, 3].map(|x| px(gs, x, y));
    assert_eq!(row(&mut gs, 0), [1, 2, 3, 4]);
    assert_eq!(row(&mut gs, 1), [5, 6, 7, 8]);
    // and the next PATH3 packet starts with a tag
    gs.feed(gif_tag(1, true, None, 0, &[0xE]));
    gs.feed(ad(TEST_1, 0x30000));
    assert_eq!(gs.regs[TEST_1], 0x30000);
}

/// An upload the game ends early (Silent Hill 2 / 3: 256 of a 64x64 CLUT's 1024
/// quadwords) lands where it was meant to, even when the next upload is set up at once,
/// and before a CLUT load that follows it
#[test]
fn a_short_upload_lands_with_its_own_settings() {
    let mut gs = Gs::new();
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, 64u64 << 32 | 1 << 48));              // DBP 64, DBW 1, PSMCT32
    gs.feed(ad(TRXPOS, 0));
    gs.feed(ad(TRXREG, 64 | 64 << 32));                         // 64 x 64, only 4 pixels sent
    gs.feed(ad(TRXDIR, 0));
    gs.feed(gif_tag(1, true, None, 2, &[]));
    gs.feed(0x0000_0004_0000_0003_0000_0002_0000_0001);
    // the next upload's settings, somewhere else
    gs.feed(gif_tag(1, true, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, 128u64 << 32 | 1 << 48));
    gs.flush();
    let at = |x| mem::read(&gs.vram, PSMCT32, x, 0, 64, 1);
    assert_eq!([at(0), at(1), at(2), at(3)], [1, 2, 3, 4]);
    assert_eq!(mem::read(&gs.vram, PSMCT32, 0, 0, 128, 1), 0, "not at the new place");
}

#[test]
fn a_gouraud_triangle_fills_with_mixed_colour() {
    let mut gs = Gs::new();
    setup(&mut gs);
    gs.write_reg(PRIM, 3 | 1 << 3);                             // triangle, Gouraud
    for (x, y, c) in [(0u64, 0u64, 0x0000_00FFu64), (32, 0, 0x0000_FF00), (0, 32, 0x00FF_0000)] {
        gs.write_reg(RGBAQ, c | 0x8000_0000);
        gs.write_reg(XYZ2, (x * 16) | (y * 16) << 16);
    }
    assert_eq!(px(&mut gs, 0, 0) & 0xFF_FFFF, 0xFF, "a corner keeps its colour");
    let mid = px(&mut gs, 8, 8);
    assert!((mid & 0xFF) > 0x40 && (mid >> 8 & 0xFF) > 0x20 && (mid >> 16 & 0xFF) > 0x20, "mixed: {mid:08X}");
    assert_eq!(px(&mut gs, 31, 31), 0, "outside the hypotenuse");
    assert_eq!(px(&mut gs, 32, 0), 0, "the right edge isn't drawn (top-left rule)");
}

#[test]
fn a_sprite_textured_through_an_8_bit_clut() {
    let mut gs = Gs::new();
    setup(&mut gs);
    // the CLUT at block 64 (CSM1, 32-bit): index 5 -> pure blue, alpha 80
    mem::write(&mut gs.vram, PSMCT32, 5, 0, 64, 1, 0x80FF_0000);
    // an 8-bit 16x16 texture at block 128: all index 5
    for y in 0..16 { for x in 0..16 { mem::write(&mut gs.vram, PSMT8, x, y, 128, 2, 5); } }
    // TEX0: TBP 128, TBW 2, PSMT8, 16x16, TCC, DECAL, CBP 64, CPSM 32, CLD 1
    let tex0 = 128 | 2 << 14 | (PSMT8 as u64) << 20 | 4 << 26 | 4 << 30 | 1 << 34 | 1 << 35 | 64 << 37 | 1 << 61;
    gs.write_reg(TEX0_1, tex0);
    gs.write_reg(PRIM, 6 | 1 << 4 | 1 << 8);                    // sprite, textured, UV
    gs.write_reg(UV, 0);
    gs.write_reg(XYZ2, 10 * 16 | (10 * 16) << 16);
    gs.write_reg(UV, 16 * 16 | (16 * 16) << 16);
    gs.write_reg(XYZ2, 26 * 16 | (26 * 16) << 16);
    assert_eq!(px(&mut gs, 10, 10), 0x80FF_0000, "the CLUT colour");
    assert_eq!(px(&mut gs, 25, 25), 0x80FF_0000);
    assert_eq!(px(&mut gs, 26, 26), 0, "the far edge is exclusive");
}

/// A primitive drawing over pages an earlier primitive in the batch reads as a texture
/// sends the batch first: otherwise a drawing thread could overwrite those texels before
/// the reader's band ran (Ico: copy draw buffer -> display buffer, then clear the draw
/// buffer; stray lines with several threads)
#[test]
fn drawing_over_a_texture_the_batch_reads_flushes_first() {
    let mut gs = Gs::new();
    setup(&mut gs);
    // a 16x16 32-bit texture at block 128 (page 4): all 0x80112233
    for y in 0..16 { for x in 0..16 { mem::write(&mut gs.vram, PSMCT32, x, y, 128, 1, 0x8011_2233); } }
    gs.write_reg(TEX0_1, 128 | 1 << 14 | 4 << 26 | 4 << 30 | 1 << 34 | 1 << 35);
    gs.write_reg(PRIM, 6 | 1 << 4 | 1 << 8);
    gs.write_reg(UV, 0);
    gs.write_reg(XYZ2, 0);
    gs.write_reg(UV, 16 * 16 | (16 * 16) << 16);
    gs.write_reg(XYZ2, 16 * 16 | (16 * 16) << 16);
    let before = gs.flushes;
    // now clear the texture's pages with a flat sprite
    gs.write_reg(FRAME_1, 4 | 1 << 16);
    gs.write_reg(PRIM, 6);
    gs.write_reg(RGBAQ, 0x8000_00FF);
    gs.write_reg(XYZ2, 0);
    gs.write_reg(XYZ2, 16 * 16 | (16 * 16) << 16);
    assert_eq!(gs.flushes, before + 1, "the copy went first");
    gs.write_reg(FRAME_1, 1 << 16);
    assert_eq!(px(&mut gs, 5, 5), 0x8011_2233, "the copy read the old texels");
}

#[test]
fn alpha_blending_mixes_source_over_destination() {
    let mut gs = Gs::new();
    setup(&mut gs);
    mem::write(&mut gs.vram, PSMCT32, 3, 3, 0, 1, 0x0000_00FF);  // red underneath
    // (Cs - Cd) * As >> 7 + Cd, As = 40h (a half)
    gs.write_reg(ALPHA_1, 0 | 1 << 2 | 0 << 4 | 1 << 6);
    gs.write_reg(PRIM, 0 | 1 << 6);                             // point, blended
    gs.write_reg(RGBAQ, 0x4000_FF00);                           // green, alpha 40h
    gs.write_reg(XYZ2, 3 * 16 | (3 * 16) << 16);
    let p = px(&mut gs, 3, 3);
    // red: (0 - 255) * 64 >> 7 = -128 (an arithmetic shift rounds down), + 255 = 127
    assert_eq!((p & 0xFF, p >> 8 & 0xFF), (0x7F, 0x7F), "half red, half green: {p:08X}");
}

#[test]
fn the_z_test_keeps_nearer_pixels() {
    let mut gs = Gs::new();
    setup(&mut gs);
    gs.write_reg(ZBUF_1, 16 | 0 << 24);                         // Z32 at block 512
    gs.write_reg(TEST_1, 1 << 16 | 2 << 17);                    // ZTE, GEQUAL
    gs.write_reg(PRIM, 0);
    for (z, c) in [(100u64, 0xFFu64), (50, 0xFF00), (200, 0xFF0000)] {
        gs.write_reg(RGBAQ, c);
        gs.write_reg(XYZ2, 7 * 16 | (7 * 16) << 16 | z << 32);
    }
    assert_eq!(px(&mut gs, 7, 7) & 0xFF_FFFF, 0xFF0000, "the largest Z wins under GEQUAL");
    assert_eq!(mem::read(&gs.vram, PSMZ32, 7, 7, 512, 1), 200);
}

#[test]
fn signal_and_finish_raise_csr_flags() {
    let mut gs = Gs::new();
    gs.write_reg(SIGNAL, 0x1234 | 0xFFFF << 32);
    gs.write_reg(FINISH, 0);
    assert_eq!(gs.csr & 3, 1, "FINISH shows once the GS would be done drawing");
    assert!(!gs.finish_tick(FINISH_DELAY - 1));
    assert!(gs.finish_tick(1));
    assert_eq!(gs.csr & 3, 3);
    assert_eq!(gs.siglblid & 0xFFFF, 0x1234);
    assert!(!gs.irq(), "masked by default (IMR 7F00)");
    gs.imr = 0x7E00;
    assert!(gs.irq());
}

#[test]
fn the_display_reads_circuit_1() {
    let mut gs = Gs::new();
    gs.pregs[PMODE] = 1;
    // DISPFB1: FBP 0, FBW 1, PSMCT32; DISPLAY1: 64 x 32 (MAGH 1)
    gs.pregs[DISPFB1] = 1 << 9;
    gs.pregs[DISPLAY1] = (63u64 << 32) | (31u64 << 44);
    mem::write(&mut gs.vram, PSMCT32, 2, 1, 0, 1, 0x00_33_22_11);
    let mut out = Vec::new();
    assert_eq!(gs.display(&mut out), (64, 32));
    let o = (64 + 2) * 4;
    assert_eq!(&out[o..o + 4], &[0x11, 0x22, 0x33, 0xFF]);
}

/// A menu-like workload (OSDSYS: PSMCT32 640x448 frame, Z32 GREATER, textured alpha
/// sprites over the screen, gouraud / textured triangles). Returns VRAM's hash.
fn menu_scene(gs: &mut Gs, frames: u32) -> u64 {
    let xy = |x: i32, y: i32, z: u32| ((x as u64 * 16) & 0xFFFF) | ((y as u64 * 16) & 0xFFFF) << 16 | (z as u64) << 32;
    gs.write_reg(FRAME_1, 0x50 | 10 << 16);                     // FBP 50h, 640 wide, PSMCT32
    gs.write_reg(ZBUF_1, 0xDC);                                  // ZBP DCh (after the frame), Z32
    gs.write_reg(SCISSOR_1, 639 << 16 | 447u64 << 48);
    gs.write_reg(TEST_1, 0x30000);                               // ZTE, GREATER
    gs.write_reg(ALPHA_1, 0x44);                                 // (Cs - Cd) * As + Cd
    // a 256x256 PSMCT32 texture at block 0x3200 (page 400)
    for y in 0..256u32 { for x in 0..256u32 {
        mem::write(&mut gs.vram, PSMCT32, x, y, 0x3200, 4, x | y << 8 | ((x ^ y) & 0xFF) << 16 | 0x6000_0000);
    } }
    gs.write_reg(TEX0_1, 0x3200 | 4 << 14 | 8 << 26 | 8 << 30 | 1 << 34);   // 256x256, TCC, MODULATE
    let mut seed = 1u32;
    let mut rnd = |n: u32| { seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345); (seed >> 8) % n };
    for _ in 0..frames {
        // 6 full-screen textured, blended sprites (UV)
        gs.write_reg(PRIM, 6 | 1 << 4 | 1 << 6 | 1 << 8);
        for k in 0..6 {
            gs.write_reg(RGBAQ, 0x4080_8080 | (k as u64) << 8);
            gs.write_reg(UV, 0);
            gs.write_reg(XYZ2, xy(0, 0, 100 + k));
            gs.write_reg(UV, (255 * 16) | (255 * 16) << 16);
            gs.write_reg(XYZ2, xy(640, 448, 100 + k));
        }
        // 600 gouraud triangles, half textured (STQ), half blended
        for t in 0..600 {
            let tex = t & 1 == 0;
            gs.write_reg(PRIM, 3 | 1 << 3 | (tex as u64) << 4 | ((t & 2 != 0) as u64) << 6);
            for _ in 0..3 {
                gs.write_reg(RGBAQ, (rnd(256) | rnd(256) << 8 | rnd(256) << 16 | 0x80 << 24) as u64 | (1.0f32.to_bits() as u64) << 32);
                gs.write_reg(ST, (rnd(1000) as f32 / 1000.0).to_bits() as u64 | ((rnd(1000) as f32 / 1000.0).to_bits() as u64) << 32);
                gs.write_reg(XYZ2, xy(rnd(640) as i32, rnd(448) as i32, 1000 + rnd(1000)));
            }
        }
    }
    gs.flush();
    gs.vram.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// `cargo test --release --lib gs_menu_bench -- --ignored --nocapture`: pixels per second
#[test]
#[ignore]
fn gs_menu_bench() {
    let mut gs = Gs::new();
    let t = std::time::Instant::now();
    let n = std::env::var("GS_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let h = menu_scene(&mut gs, n);
    let s = t.elapsed().as_secs_f64();
    println!("GS bench: {} pixels in {:.2} s = {:.1} M pixels/s ({:.1} ms a frame); VRAM hash {h:016X}",
        gs.pixels, s, gs.pixels as f64 / s / 1e6, s * 1000.0 / n as f64);
}

/// TRXDIR 1 (local -> host) packs the source rectangle for VIF1 to read back
#[test]
fn a_local_to_host_transfer_reads_back_what_was_uploaded() {
    let mut gs = Gs::new();
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, (0u64 << 32) | 1 << 48 | 0 << 56));
    gs.feed(ad(TRXPOS, 4 << 32 | 2 << 48));
    gs.feed(ad(TRXREG, 2 | 2 << 32));
    gs.feed(ad(TRXDIR, 0));
    gs.feed(gif_tag(1, true, None, 2, &[]));
    gs.feed(0x0000_0004_0000_0003_0000_0002_0000_0001);
    // read it back: source (4, 2), 2 x 2, PSMCT32 at SBP 0, SBW 1
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, 0 | 1 << 16 | 0 << 24));
    gs.feed(ad(TRXPOS, 4 | 2 << 16));
    gs.feed(ad(TRXREG, 2 | 2 << 32));
    gs.feed(ad(TRXDIR, 1));
    assert_eq!(gs.readback.len(), 1);
    assert_eq!(gs.readback[0], 0x0000_0004_0000_0003_0000_0002_0000_0001);
}

/// Dragon Quest 8's font: uploads to PSMT4HH / 4HL / 8H take 4 / 4 / 8 bits a pixel from
/// the stream and land in the top of 32-bit pixels, leaving the rest alone
#[test]
fn uploads_to_the_high_bits_formats_are_4_and_8_bits_a_pixel() {
    let mut gs = Gs::new();
    let up = |gs: &mut Gs, psm: u64, q: u128| {
        gs.feed(gif_tag(4, false, None, 0, &[0xE]));
        gs.feed(ad(BITBLTBUF, 1 << 48 | psm << 56));
        gs.feed(ad(TRXPOS, 0));
        gs.feed(ad(TRXREG, 8 | 1 << 32));
        gs.feed(ad(TRXDIR, 0));
        gs.feed(gif_tag(1, true, None, 2, &[]));
        gs.feed(q);
    };
    // 8 pixels of 4 bits = 4 bytes (the quadword's rest is padding)
    up(&mut gs, 0x2C, 0x8765_4321);
    up(&mut gs, 0x24, 0xFEDC_BA98);
    gs.flush();
    for x in 0..8u32 {
        let p = mem::read(&gs.vram, mem::PSMCT32, x, 0, 0, 1);
        assert_eq!((p >> 28, p >> 24 & 15, p & 0xFF_FFFF), (x + 1, x + 8, 0), "pixel {x}");
    }
    // 8 pixels of 8 bits
    up(&mut gs, 0x1B, 0x0807_0605_0403_0201);
    gs.flush();
    for x in 0..8u32 { assert_eq!(mem::read(&gs.vram, mem::PSMT8H, x, 0, 0, 1), x + 1); }
    // and back out the same size
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, 1 << 16 | 0x2C << 24));
    gs.feed(ad(TRXPOS, 0));
    gs.feed(ad(TRXREG, 8 | 1 << 32));
    gs.feed(ad(TRXDIR, 1));
    assert_eq!(gs.readback.len(), 1);
    assert_eq!(gs.readback[0] as u32, 0x0000_0000);
}

/// A recorded frame plays back to the same VRAM
#[test]
fn a_recorded_frame_replays() {
    let mut gs = Gs::new();
    setup(&mut gs);
    let cfg = bincode::config::standard().with_fixed_int_encoding();
    gs.flush();
    gs.rec = Some((bincode::serde::encode_to_vec(&gs, cfg).unwrap(), Vec::new()));
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(PRIM, 6));
    gs.feed(ad(RGBAQ, 0x8012_3456));
    gs.feed(ad(XYZ2, 0));
    gs.feed(ad(XYZ2, (16 * 16) | (16 * 16) << 16));
    gs.flush();
    let (state, qs) = gs.rec.take().unwrap();
    let file = super::frame_file(&state, &qs, &gs.rec_sides, &gs.pregs);
    let mut back = super::replay(&file).expect("replays");
    back.flush();
    assert!(back.vram == gs.vram, "same VRAM");
    assert_eq!(px(&mut back, 3, 3) & 0xFF_FFFF, 0x12_3456);
}

/// PS2_GS_FRAME=gs_frame.bin [PS2_PPM=out.ppm]: replay a recorded frame, show it
/// (PS2_GS_BANDS=n: band times per batch to PS2_GS_BANDS_OUT, default bands.txt)
#[test]
#[ignore]
fn gs_frame_replay() {
    let path = std::env::var("PS2_GS_FRAME").expect("PS2_GS_FRAME");
    let file = std::fs::read(path).unwrap();
    let t = std::time::Instant::now();
    let (mut gs, c0) = super::replay_with(&file, |g| (g.flushes, g.syncs, g.prims, g.pixels, g.snaps)).expect("a GSF1 file");
    gs.flush();
    // (the counters come with the recorded state: the frame's own are the difference)
    println!("replayed in {:?} ({} batches, {} waits, {} prims, {} pixels, {} snapshot prims)", t.elapsed(),
        gs.flushes - c0.0, gs.syncs - c0.1, gs.prims - c0.2, gs.pixels - c0.3, gs.snaps - c0.4);
    println!("snapshot pages copied so far: {}", super::draw::SNAP_PAGES.load(std::sync::atomic::Ordering::Relaxed));
    {
        use std::sync::atomic::Ordering::Relaxed;
        let why: Vec<String> = (0..super::draw::WHY_N).filter_map(|i| { let n = super::draw::FLUSH_WHY[i].load(Relaxed); (n > 0).then(|| format!("{} {n}", super::draw::WHY_NAMES[i])) }).collect();
        let th: Vec<u64> = super::draw::BATCH_THREADS.iter().map(|a| a.load(Relaxed)).collect();
        println!("batches end: {} | by threads 1 / 2-3 / 4-7 / 8+: {:?}", why.join(", "), th);
    }
    {
        use std::sync::atomic::Ordering::Relaxed;
        let d = &super::draw::DSTAT;
        eprintln!("dispatcher: batches {:.1} ms (busy {:.0}%), tasks {:.1} ms: copy {:.2} ms / {}, upload {:.2} ms / {}, clut {:.2} ms / {}, display {:.2} ms / {}",
            d.batch_ns.load(Relaxed) as f64 / 1e6, 100.0 * d.batch_busy.load(Relaxed) as f64 / d.batch_slots.load(Relaxed).max(1) as f64, d.task_ns.load(Relaxed) as f64 / 1e6,
            d.task_k[0].load(Relaxed) as f64 / 1e6, d.task_n[0].load(Relaxed), d.task_k[1].load(Relaxed) as f64 / 1e6, d.task_n[1].load(Relaxed),
            d.task_k[2].load(Relaxed) as f64 / 1e6, d.task_n[2].load(Relaxed), d.task_k[3].load(Relaxed) as f64 / 1e6, d.task_n[3].load(Relaxed));
    }
    if let Some(bs) = super::draw::band_stats() {
        let mut out = String::new();
        for (n, v) in bs.0.lock().unwrap().iter() { out += &format!("{n} {}\n", v.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(" ")); }
        std::fs::write(std::env::var("PS2_GS_BANDS_OUT").unwrap_or_else(|_| "bands.txt".into()), out).unwrap();
    }
    if let Some(st) = super::draw::batch_stats() {
        // (with PS2_GS_THREADS=1: each batch's own drawing time)
        let v = st.lock().unwrap();
        let n = 12u64;
        let (mut tot, mut alone, mut ideal) = (0u64, 0u64, 0f64);
        let mut by: std::collections::BTreeMap<u64, (u64, u64, u64)> = Default::default();
        for &(area, al, nb, _, px, ns) in v.iter() {
            tot += ns;
            // (the drawing side's rule: a thread per `split_area` of bounding boxes)
            let th = if al { 1 } else { (area / super::draw::split_area()).clamp(1, n).min(nb as u64) };
            if al { alone += ns; }
            ideal += ns as f64 / th as f64;
            let e = by.entry(th).or_default();
            e.0 += 1; e.1 += px; e.2 += ns;
        }
        println!("batches {}: drawing {:.1} ms on one thread, {:.1} ms of it drawn alone; with {n} threads at best {:.1} ms", v.len(), tot as f64 / 1e6, alone as f64 / 1e6, ideal / 1e6);
        for (th, (k, px, ns)) in by { println!("  {th:2} threads: {k:5} batches, {px:8} pixels, {:.1} ms", ns as f64 / 1e6); }
    }
    // PS2_VRAM_OUT=file: all of VRAM after the replay (to compare drawing changes)
    if let Ok(p) = std::env::var("PS2_VRAM_OUT") { std::fs::write(p, &gs.vram).unwrap(); }
    let mut out = Vec::new();
    let t = std::time::Instant::now();
    let (w, h) = gs.display(&mut out);
    let dt = t.elapsed();
    // GS_DISPLAY_CHECK=1: the row readout against the pixel one (0408)
    if std::env::var_os("GS_DISPLAY_CHECK").is_some() {
        let mut slow = Vec::new();
        let ts = std::time::Instant::now();
        let ws = super::display_from_slow(&gs.vram, &gs.pregs, &mut slow);
        println!("display check: {} ({:?} vs slow {:?})", if (w, h) == ws && out == slow { "same" } else { "DIFFERENT" }, dt, ts.elapsed());
    }
    println!("display {w}x{h} PMODE {:X} SMODE2 {:X} DISPFB1 {:X} DISPLAY1 {:X} DISPFB2 {:X} DISPLAY2 {:X} FIELD {}", gs.pregs[0], gs.pregs[2], gs.pregs[7], gs.pregs[8], gs.pregs[9], gs.pregs[10], gs.field as u8);
    if let Ok(p) = std::env::var("PS2_PPM") {
        let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
        for px in out.chunks(4) { ppm.extend_from_slice(&px[..3]); }
        std::fs::write(p, ppm).unwrap();
    }
}

/// PS2_GS_FRAME + GS_DUMP=bp,bw,psm,w,h,out.ppm: a VRAM region after the replay
#[test]
#[ignore]
fn gs_frame_vram_dump() {
    let file = std::fs::read(std::env::var("PS2_GS_FRAME").unwrap()).unwrap();
    let mut gs = super::replay(&file).unwrap();
    // GS_VRAM_START=file[,offset]: these 4 MB as VRAM before GS_FEED_FILE
    if let Ok(f) = std::env::var("GS_VRAM_START") {
        let mut it = f.split(',');
        let d = std::fs::read(it.next().unwrap()).unwrap();
        let off = it.next().map_or(0, |o| o.parse::<usize>().unwrap());
        gs.flush();
        gs.vram.copy_from_slice(&d[off..off + super::mem::VRAM_SIZE]);
    }
    // GS_FEED_FILE=f (with GS_NOFEED=1): feed these GIF quadwords instead (e.g. a VIF1
    // replay's VIF_OUT) on top of the recorded start state
    if let Ok(f) = std::env::var("GS_FEED_FILE") {
        let d = std::fs::read(f).unwrap();
        for c in d.chunks_exact(16) { gs.feed(u128::from_le_bytes(c.try_into().unwrap())); }
    }
    gs.flush();
    // GS_VRAM_RAW=file[,offset]: dump from these 4 MB instead (e.g. a PCSX2 GS dump's state)
    if let Ok(f) = std::env::var("GS_VRAM_RAW") {
        let mut it = f.split(',');
        let d = std::fs::read(it.next().unwrap()).unwrap();
        let off = it.next().map_or(0, |o| o.parse::<usize>().unwrap());
        gs.vram.copy_from_slice(&d[off..off + super::mem::VRAM_SIZE]);
    }
    let a: Vec<String> = std::env::var("GS_DUMP").unwrap().split(',').map(|s| s.to_string()).collect();
    let n = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
    let (bp, bw, psm, w, h) = (n(&a[0]), n(&a[1]), n(&a[2]), n(&a[3]), n(&a[4]));
    let mut ppm = format!("P6 {w} {h} 255\n").into_bytes();
    for y in 0..h {
        for x in 0..w {
            let p = super::mem::read(&gs.vram, psm, x, y, bp, bw);
            // GS_DUMP_ALPHA=1: the alpha byte as grey instead
            if std::env::var_os("GS_DUMP_ALPHA").is_some() {
                let a = (p >> 24) as u8;
                ppm.extend_from_slice(&[a, a, a]);
            } else if psm & 0xF == 2 || psm & 0xF == 0xA {
                // CT16 / CT16S: 5-bit channels
                let c = |s: u32| ((p >> s & 31) << 3) as u8;
                ppm.extend_from_slice(&[c(0), c(5), c(10)]);
            } else {
                ppm.extend_from_slice(&[p as u8, (p >> 8) as u8, (p >> 16) as u8]);
            }
        }
    }
    std::fs::write(&a[5], ppm).unwrap();
}

/// A sprite reaching y = 448.0 covers rows 0 .. 447 only: it must not count as touching
/// a Z buffer that starts at row 448's page. Splinter Cell's bloom columns (8 x 448
/// sprites, Z test ALWAYS) were each drawn alone on one thread (0401)
#[test]
fn a_sprite_ending_on_a_page_edge_shares_its_batch() {
    let mut gs = Gs::new();
    gs.write_reg(FRAME_1, 10 << 16);                            // FBP 0, 640 wide, CT32
    gs.write_reg(ZBUF_1, 140);                                 // Z32 right after 448 rows
    gs.write_reg(SCISSOR_1, 639 << 16 | 511 << 48);         // (the game's scissor reaches past 448)
    gs.write_reg(TEST_1, 1 << 16 | 1 << 17);                   // ZTE, ALWAYS
    gs.flush();
    let f0 = gs.flushes;
    for k in 0..8u64 {
        gs.write_reg(PRIM, 6);
        gs.write_reg(RGBAQ, 0x80);
        gs.write_reg(XYZ2, (k * 8 * 16) | 0 << 16 | 1 << 32);
        gs.write_reg(XYZ2, ((k + 1) * 8 * 16) | (448 * 16) << 16 | 1 << 32);
    }
    gs.flush();
    assert_eq!(gs.flushes - f0, 1, "the 8 columns share one batch");
    assert_eq!(mem::read(&gs.vram, PSMCT32, 5, 447, 0, 10) & 0xFF, 0x80, "row 447 drawn");
}

/// A SIGNAL while CSR.SIGNAL is still set waits, and the GIF stops behind it, until the EE
/// clears CSR.SIGNAL: then it lands (a second interrupt) and the data after it goes in.
/// Soul Calibur II sends SIGNAL 1 twice in a row and counts both
#[test]
fn a_second_signal_waits_for_the_first_to_be_cleared() {
    let mut gs = Gs::new();
    let ad = |gs: &mut Gs, r: u64, v: u64| {
        gs.feed(1u128 << 60 | 1u128 << 15 | 1 | 0xEu128 << 64);    // A+D, 1 register, EOP
        gs.feed(v as u128 | (r as u128) << 64);
    };
    ad(&mut gs, SIGNAL as u64, 1 << 32 | 1);
    assert_eq!(gs.csr & 1, 1);
    ad(&mut gs, SIGNAL as u64, 1 << 32 | 1);
    ad(&mut gs, LABEL as u64, 0xFFFF_FFFF << 32 | 0x55);          // behind the waiting SIGNAL
    assert!(gs.sig_held());
    assert_eq!(gs.siglblid >> 32, 0, "the LABEL waits too");
    gs.csr_write(1);                                                // the EE clears SIGNAL
    assert_eq!(gs.csr & 1, 1, "the second SIGNAL landed: set again");
    assert!(!gs.sig_held());
    assert_eq!(gs.siglblid >> 32, 0x55, "the data after it went in");
}

/// A masked Z buffer tested ALWAYS isn't touched, even where it shares the frame's pages:
/// The Simpsons Hit & Run's loading screen draws columns into a CT16 frame at 0 with
/// ZBUF 0 (masked); each column was drawn alone, ~660 a frame
#[test]
fn an_untouched_z_buffer_on_the_frame_shares_the_batch() {
    let mut gs = Gs::new();
    gs.write_reg(FRAME_1, 10 << 16 | 2 << 24);                  // FBP 0, 640 wide, CT16
    gs.write_reg(ZBUF_1, 1 << 32);                              // ZBP 0 (the frame), ZMSK
    gs.write_reg(SCISSOR_1, 639 << 16 | 447 << 48);
    gs.write_reg(TEST_1, 1 << 16 | 1 << 17);                    // ZTE, ALWAYS
    gs.flush();
    let f0 = gs.flushes;
    for k in 0..20u64 {
        gs.write_reg(PRIM, 6);
        gs.write_reg(RGBAQ, 0xFF);
        gs.write_reg(XYZ2, (k * 32 * 16) | 1 << 32);
        gs.write_reg(XYZ2, ((k + 1) * 32 * 16) | (448 * 16) << 16 | 1 << 32);
    }
    gs.flush();
    assert_eq!(gs.flushes - f0, 1, "the 20 columns share one batch");
    assert_eq!(mem::read(&gs.vram, PSMCT16, 0, 447, 0, 10) & 0x1F, 0x1F, "drawn");
}

/// GoW II's particles: an 8-bit texture high in VRAM (TBP 3AC0, TBW 8) is 4 pages a row,
/// not 8; counted as 8 its page set ran past VRAM's end onto the frame at page 0, so every
/// small triangle reading it was drawn alone
#[test]
fn an_eight_bit_texture_near_the_top_of_vram_shares_the_batch() {
    let mut gs = Gs::new();
    gs.write_reg(FRAME_1, 8 << 16);                             // FBP 0, 512 wide, CT32
    gs.write_reg(SCISSOR_1, 511 << 16 | 447 << 48);
    gs.write_reg(TEST_1, 0);
    // TBP 3AC0, TBW 8, PSMT8, 512x512, CBP 3000 CT32, no CLUT load
    gs.write_reg(TEX0_1, 0x3AC0 | 8 << 14 | 0x13 << 20 | 9 << 26 | 9 << 30 | 0x3000 << 37);
    gs.flush();
    let f0 = gs.flushes;
    for k in 0..20u64 {
        gs.write_reg(PRIM, 3 | 1 << 4 | 1 << 8);               // textured triangles, UV
        gs.write_reg(RGBAQ, 0x80808080);
        for (dx, dy) in [(0, 0), (8, 0), (0, 8)] {
            gs.write_reg(UV, (dx * 16) | (dy * 16) << 16);
            gs.write_reg(XYZ2, ((k * 16 + dx) * 16) | ((k * 8 + dy) * 16) << 16);
        }
    }
    gs.flush();
    assert_eq!(gs.flushes - f0, 1, "the 20 triangles share one batch");
}

/// Persona 3 FES draws its text twice at Z FFFF with ZTST GEQUAL: a Z equal at all three
/// vertices must interpolate to exactly that value, or the second pass loses pixels
#[test]
fn a_constant_z_interpolates_exactly() {
    let mut gs = Gs::new();
    gs.write_reg(FRAME_1, 4 << 16);                             // 256 wide
    gs.write_reg(SCISSOR_1, 255 << 16 | 255 << 48);
    gs.write_reg(ZBUF_1, 0x100 | 0xA << 24);                   // PSMZ16S
    // Persona's glyph quads: 28 px squares at quarter-pixel positions, two triangles each
    let quads: Vec<(u64, u64)> = (0..14).flat_map(|k| (0..6).map(move |r| (0x84 + k * 0xC4 + r * 0x14, 0x40 + r * 0x1C4))).collect();
    let tri = |gs: &mut Gs, t: [(u64, u64); 3], colour: u64| {
        gs.write_reg(PRIM, 3);
        gs.write_reg(RGBAQ, colour);
        for (vx, vy) in t { gs.write_reg(XYZ2, vx | vy << 16 | 0xFFFF << 32); }
    };
    // the panel behind (ALWAYS), then the glyphs (GEQUAL)
    gs.write_reg(TEST_1, 1 << 16 | 1 << 17);
    tri(&mut gs, [(0x13, 0x27), (0x3F35, 0x41), (0x2B, 0x3F59)], 0x11);
    tri(&mut gs, [(0x3F35, 0x41), (0x3F43, 0x3F61), (0x2B, 0x3F59)], 0x11);
    gs.write_reg(TEST_1, 1 << 16 | 2 << 17);
    for &(x, y) in &quads {
        let d = 0x1C0;
        tri(&mut gs, [(x, y), (x + d, y), (x, y + d)], 0x22);
        tri(&mut gs, [(x + d, y), (x + d, y + d), (x, y + d)], 0x22);
    }
    gs.flush();
    for &(x, y) in &quads {
        // a pixel well inside each quad
        let (px, py) = ((x as u32 + 0xE0) >> 4, (y as u32 + 0xE0) >> 4);
        let p = mem::read(&gs.vram, PSMCT32, px, py, 0, 4) & 0xFF;
        assert_eq!(p, 0x22, "glyph pixel {px},{py} lost the Z test");
    }
    let mut lost = 0;
    for y in 0..256 { for x in 0..256 {
        let z = mem::read(&gs.vram, PSMZ16S, x, y, 0x2000, 4);
        if z != 0 && z != 0xFFFF { lost += 1; }
    } }
    assert_eq!(lost, 0, "Z values other than FFFF written");
}

/// TEX2 sets TEX0's PSM / CLUT fields and loads the CLUT like TEX0 (KH2's font CLUT)
#[test]
fn tex2_loads_the_clut() {
    let mut gs = Gs::new();
    // a 16-entry CT32 CLUT at block 100h (8 x 2, bw 1): entry i = i * 0x01010101
    gs.write_reg(BITBLTBUF, (0x100u64 << 32) | 1 << 48);
    gs.write_reg(TRXPOS, 0);
    gs.write_reg(TRXREG, 8 | 2 << 32);
    gs.write_reg(TRXDIR, 0);
    for i in (0..16u64).step_by(2) { gs.write_reg(HWREG, i * 0x0101_0101 | (i + 1) * 0x0101_0101 << 32); }
    gs.write_reg(TEX0_1, 0);
    // TEX2: PSMT4, CBP 100h, CSA 2, CLD 1
    gs.write_reg(TEX2_1, 0x14 << 20 | 0x100u64 << 37 | 2u64 << 56 | 1u64 << 61);
    gs.flush();
    assert_eq!(gs.regs[TEX0_1] >> 20 & 0x3F, 0x14);
    assert_eq!(gs.clut[32 + 5], 5 * 0x0101_0101);
}

#[test]
fn a_sprite_reads_only_its_own_texture_rows() {
    // DQ8's copy: 16-pixel sprite columns over 512x448, texture TBP 0 (512x512 declared,
    // rows 0..447 read) into a frame at FBP E00 (page 112 = texture row 448): not alone
    let mut gs = Gs::new();
    let w = |gs: &mut Gs, r: usize, v: u64| gs.write_reg(r, v);
    w(&mut gs, 0x4C, 0xE00 / 32 | 8 << 16 | 1 << 24);             // FRAME_1: FBP E00, 512 wide, CT24
    w(&mut gs, 0x40, 0 | 511 << 16 | 0 << 32 | 447 << 48);        // SCISSOR_1
    w(&mut gs, 0x06, 0 | 8 << 14 | 9 << 26 | 9 << 30);            // TEX0_1: TBP 0, 512 wide, CT32, 512x512
    w(&mut gs, 0x08, 0);                                          // CLAMP_1: repeat
    w(&mut gs, 0x00, 6 | 1 << 4 | 1 << 8);                        // PRIM: sprite, textured, UV
    let before = gs.flushes;
    for k in 0..32u64 {
        let (x0, x1) = (k * 16, k * 16 + 16);
        w(&mut gs, 0x03, (x0 * 16 + 8) | (8 << 16));              // UV
        w(&mut gs, 0x05, (x0 * 16) | 0 << 16);                     // XYZ2
        w(&mut gs, 0x03, (x1 * 16 + 8) | ((448 * 16 + 8) << 16));
        w(&mut gs, 0x05, (x1 * 16) | (448 * 16) << 16);
    }
    gs.sync();
    assert!(gs.flushes - before <= 2, "{} flushes", gs.flushes - before);
}

#[test]
fn an_in_place_horizontal_blur_shares_a_batch() {
    // DQ8's blur: 32-pixel sprite columns over a 192x192 CT32 buffer at 3800, reading the
    // same buffer shifted a fraction of a pixel sideways (bilinear, rows unshifted). Each
    // row reads only itself: one batch, banded. The last column also reads texel column
    // 192, past the buffer's width (another page row): that one is drawn alone.
    let mut gs = Gs::new();
    let w = |gs: &mut Gs, r: usize, v: u64| gs.write_reg(r, v);
    w(&mut gs, 0x4C, 0x3800 / 32 | 3 << 16);                       // FRAME_1: FBP 3800, 192 wide, CT32
    w(&mut gs, 0x40, 0 | 191 << 16 | 0 << 32 | 191 << 48);         // SCISSOR_1
    w(&mut gs, 0x06, 0x3800 | 3 << 14 | 8 << 26 | 8 << 30);        // TEX0_1: TBP 3800, 192 wide, CT32, 256x256
    w(&mut gs, 0x14, 1 << 5 | 1 << 6);                             // TEX1_1: bilinear
    w(&mut gs, 0x08, 1 | 1 << 2);                                  // CLAMP_1: clamp
    w(&mut gs, 0x00, 6 | 1 << 4 | 1 << 8);                         // PRIM: sprite, textured, UV
    let before = gs.flushes;
    for k in 0..6u64 {
        let x0 = k * 32;
        // (V half a texel down: pixel row y samples texel row y with no vertical weight)
        w(&mut gs, 0x03, (x0 * 16) | 8 << 16);                     // UV
        w(&mut gs, 0x05, (x0 * 16 + 10) | 0 << 16);                // XYZ2: x0 + 0.625, 0
        w(&mut gs, 0x03, ((x0 + 32) * 16) | (192 * 16 + 8) << 16);
        w(&mut gs, 0x05, ((x0 + 32) * 16 + 10) | ((192 * 16) << 16));
    }
    gs.flush();
    let n = gs.flushes - before;
    assert!(n <= 3 && gs.pixels > 30_000, "{n} flushes, {} pixels", gs.pixels);
}

/// Jak and Daxter's title loads a CLUT every few primitives: the loads join the batch and
/// each sprite reads the CLUT as it was when it was queued; a load from pages the batch
/// drew to still ends the batch first
#[test]
fn clut_loads_between_sprites_share_the_batch() {
    let mut gs = Gs::new();
    // T4 texture at block 0x100 (all index 1), CT32 CLUTs at blocks 0x200 / 0x240
    for y in 0..16 { for x in 0..16 { mem::write(&mut gs.vram, PSMT4, x, y, 0x100, 1, 1); } }
    mem::write(&mut gs.vram, PSMCT32, 1, 0, 0x200, 1, 0x8011_2233);
    mem::write(&mut gs.vram, PSMCT32, 1, 0, 0x240, 1, 0x8044_5566);
    gs.write_reg(FRAME_1, 4 << 16);                             // FBP 0, 256 wide, CT32
    gs.write_reg(SCISSOR_1, 255 << 16 | 255 << 48);
    gs.write_reg(TEST_1, 0);
    gs.flush();
    let f0 = gs.flushes;
    // TEX0: TBP 100h, TBW 1, PSMT4, 16x16, TCC, DECAL, CBP cbp, CLD 1
    let tex0 = |cbp: u64| 0x100 | 1 << 14 | (PSMT4 as u64) << 20 | 4 << 26 | 4 << 30 | 1 << 34 | 1 << 35 | cbp << 37 | 1 << 61;
    let sprite = |gs: &mut Gs, x: u64| {
        gs.write_reg(PRIM, 6 | 1 << 4 | 1 << 8);                // sprite, TME, FST
        gs.write_reg(UV, 0);
        gs.write_reg(XYZ2, x * 16);
        gs.write_reg(UV, 16 * 16 | (16 * 16) << 16);
        gs.write_reg(XYZ2, (x + 16) * 16 | (16 * 16) << 16);
    };
    for (k, cbp) in [0x200u64, 0x240, 0x200].into_iter().enumerate() {
        gs.write_reg(TEX0_1, tex0(cbp));
        sprite(&mut gs, 32 * k as u64);
    }
    gs.flush();
    let on = draw::clut_in_batch_on();
    if on { assert_eq!(gs.flushes - f0, 1, "the three sprites and two in-between loads share one batch"); }
    for (k, want) in [0x8011_2233u32, 0x8044_5566, 0x8011_2233].into_iter().enumerate() {
        assert_eq!(mem::read(&gs.vram, PSMCT32, 32 * k as u32 + 3, 5, 0, 4), want, "sprite {k} reads its own CLUT");
    }
    // a sprite drawing the CLUT entry into block 0x240's page (as a 64-wide frame there),
    // then a load from it: the load must see the new value, so the batch ends first
    let f1 = gs.flushes;
    gs.write_reg(TEX0_1, tex0(0x200));
    sprite(&mut gs, 0);
    gs.write_reg(FRAME_1, 0x240 / 32 | 1 << 16);                // the CLUT's page as a 64-wide frame
    gs.write_reg(PRIM, 6);
    gs.write_reg(RGBAQ, 0x8077_8899);
    gs.write_reg(XYZ2, 0);
    gs.write_reg(XYZ2, 8 * 16 | (2 * 16) << 16);
    gs.write_reg(FRAME_1, 4 << 16);
    gs.write_reg(TEX0_1, tex0(0x240));
    sprite(&mut gs, 64);
    gs.flush();
    if on { assert!(gs.flushes - f1 >= 2, "the load from drawn pages ended the batch"); }
    assert_eq!(mem::read(&gs.vram, PSMCT32, 64 + 3, 5, 0, 4), 0x8077_8899, "the load saw the drawn CLUT");
}

/// 0453: CLUT loads through address parts read what `mem::read` per entry does, for
/// every format, CSA and a spread of CBPs
#[test]
fn fast_clut_loads_match_the_entry_by_entry_reads() {
    let mut vram = vec![0u8; mem::VRAM_SIZE];
    let mut x = 0x1234_5678u32;
    for b in vram.iter_mut() { x ^= x << 13; x ^= x >> 17; x ^= x << 5; *b = x as u8; }
    for cformat in [PSMCT32, PSMCT16, PSMCT16S] {
        for eight in [false, true] {
            for csa in 0..32 {
                for cbp in [0u32, 1, 4, 31, 32, 0x2F0, 0x3FFF, 0x1234] {
                    let l = draw::ClutLoad { cbp, cformat, csa, eight };
                    let (mut a, mut b) = (vec![7u32; 512], vec![7u32; 512]);
                    l.apply_fast(&vram, &mut a);
                    l.apply_slow(&vram, &mut b);
                    assert!(a == b, "format {cformat:X} eight {eight} csa {csa} cbp {cbp:X}");
                }
            }
        }
    }
}

/// 0453: a run of pages is the pages one by one, wrapping at 512
#[test]
fn a_page_run_sets_each_page_once() {
    for (first, count) in [(0u32, 1u32), (5, 64), (63, 2), (60, 200), (500, 20), (511, 1), (100, 511), (3, 512), (0, 700)] {
        let p = draw::Pages::run(first, count);
        let mut q = draw::Pages::default();
        for k in 0..count.min(512) { let n = ((first + k) & 511) as usize; q.0[n >> 6] |= 1 << (n & 63); }
        assert_eq!(p.0, q.0, "first {first} count {count}");
    }
}

/// 0455: with the drawing half on its own thread, a SIGNAL still waits for the EE, the
/// data behind it waits too, and a local -> host readback sees what was drawn before it
#[test]
fn the_gs_thread_keeps_signals_and_readbacks_in_order() {
    let mut gs = Gs::new();
    gs.use_thread(true);
    assert!(gs.threaded());
    let adq = |gs: &mut Gs, r: usize, v: u64| {
        gs.feed(1u128 << 60 | 1u128 << 15 | 1 | 0xEu128 << 64);
        gs.feed(v as u128 | (r as u128) << 64);
    };
    adq(&mut gs, SIGNAL, 1 << 32 | 1);
    assert_eq!(gs.csr & 1, 1);
    adq(&mut gs, SIGNAL, 1 << 32 | 1);
    adq(&mut gs, LABEL, 0xFFFF_FFFF << 32 | 0x55);
    assert!(gs.sig_held());
    assert_eq!(gs.siglblid >> 32, 0, "the LABEL waits too");
    gs.csr_write(1);
    assert!(!gs.sig_held());
    assert_eq!(gs.siglblid >> 32, 0x55, "the data after it went in");
    // draw a sprite, then read its pixels back (all through the GIF)
    gs.feed(gif_tag(7, false, None, 0, &[0xE]));
    gs.feed(ad(FRAME_1, 1 << 16));                              // FBP 0, 64 wide, CT32
    gs.feed(ad(SCISSOR_1, 63 << 16 | 63 << 48));
    gs.feed(ad(TEST_1, 0));
    gs.feed(ad(PRIM, 6));
    gs.feed(ad(RGBAQ, 0x8012_3456));
    gs.feed(ad(XYZ2, 0));
    gs.feed(ad(XYZ2, 8 * 16 | (8 * 16) << 16));
    gs.feed(gif_tag(4, false, None, 0, &[0xE]));
    gs.feed(ad(BITBLTBUF, 0 | 1 << 16 | 0 << 24));
    gs.feed(ad(TRXPOS, 2 | 3 << 16));
    gs.feed(ad(TRXREG, 4 | 1 << 32));
    gs.feed(ad(TRXDIR, 1));
    assert_eq!(gs.readback.len(), 1, "the readback is there at once");
    assert_eq!(gs.readback[0], 0x8012_3456_8012_3456_8012_3456_8012_3456u128);
}

/// 0455: a GIF stream drawn with the drawing half on its own thread leaves the same VRAM
/// and batch count as drawn here
#[test]
fn the_gs_thread_draws_what_the_emulation_thread_draws() {
    let run = |threaded: bool| {
        let mut gs = Gs::new();
        gs.use_thread(threaded);
        let mut x = 0x2468_ACE1u32;
        let mut rnd = |n: u32| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x % n };
        gs.feed(gif_tag(3, false, None, 0, &[0xE]));
        gs.feed(ad(FRAME_1, 10 << 16));
        gs.feed(ad(SCISSOR_1, 639 << 16 | 447 << 48));
        gs.feed(ad(TEST_1, 0));
        for k in 0..3000u64 {
            gs.set_path(if k % 7 == 0 { 3 } else { 2 });
            gs.feed(gif_tag(4, true, None, 0, &[0xE]));
            gs.feed(ad(PRIM, 6 | if k % 3 == 0 { 1 << 6 } else { 0 }));
            gs.feed(ad(RGBAQ, (rnd(1 << 24) | 0x40 << 24) as u64));
            let (x0, y0) = (rnd(600) as u64, rnd(420) as u64);
            gs.feed(ad(XYZ2, x0 * 16 | (y0 * 16) << 16));
            gs.feed(ad(XYZ2, (x0 + 1 + rnd(40) as u64) * 16 | ((y0 + 1 + rnd(28) as u64) * 16) << 16));
        }
        gs.flush();
        (gs.vram.clone(), gs.flushes)
    };
    let (a, fa) = run(false);
    let (b, fb) = run(true);
    assert_eq!(fa, fb);
    assert!(a == b, "same VRAM");
}

/// 0494: a mid-size sprite blurring its own frame buffer in place (UV = XY at texel
/// corners, bilinear: each pixel blends its left / upper neighbours) reads a snapshot of
/// the buffer taken before it, as the same sprite reading an untouched copy and drawing
/// elsewhere does (GoW's / DQ8's post passes; drawn in order, alone on one thread, it
/// smeared its own output)
#[test]
fn a_mid_size_sprite_blurring_its_own_buffer_reads_a_snapshot() {
    let pattern = |x: u32, y: u32| (x * 37 + y * 91) & 0xFF | ((x ^ y) * 13 & 0xFF) << 8 | ((x + 3 * y) * 7 & 0xFF) << 16 | 0x80 << 24;
    // the pattern on pages 0-1 (64x64 CT32); the sprite reads them and draws from page `fbp`
    let draw = |fbp: u64| {
        let mut gs = Gs::new();
        for y in 0..64 { for x in 0..64 { mem::write(&mut gs.vram, PSMCT32, x, y, 0, 1, pattern(x, y)); } }
        let snaps = gs.snaps;
        gs.feed(gif_tag(12, true, None, 0, &[0xE]));
        gs.feed(ad(FRAME_1, fbp | 1 << 16));
        gs.feed(ad(ZBUF_1, 10 | 1 << 32));                                     // page 10, masked
        gs.feed(ad(SCISSOR_1, 63 << 16 | 63 << 48));
        gs.feed(ad(TEST_1, 0));
        gs.feed(ad(TEX0_1, 1 << 14 | 6 << 26 | 6 << 30 | 1 << 34 | 1 << 35)); // TBP 0, TBW 1, CT32, 64x64, RGBA, DECAL
        gs.feed(ad(TEX1_1, 1 << 5 | 1 << 6));                                  // bilinear
        gs.feed(ad(PRIM, 6 | 1 << 4 | 1 << 8));                                // sprite, textured, UV
        gs.feed(ad(UV, 0));
        gs.feed(ad(XYZ2, 0));
        gs.feed(ad(UV, 64 * 16 | (64 * 16) << 16));
        gs.feed(ad(XYZ2, 64 * 16 | (64 * 16) << 16));
        gs.feed(ad(TEST_1, 0));
        gs.flush();
        let out: Vec<u32> = (0..64 * 64).map(|i| mem::read(&gs.vram, PSMCT32, i % 64, i / 64, fbp as u32 * 32, 1)).collect();
        (out, gs.snaps - snaps)
    };
    let (copy, s0) = draw(2);
    let (in_place, s1) = draw(0);
    assert_eq!(s0, 0, "reading another page: no snapshot needed");
    assert_eq!(s1, 1, "reading its own page: one snapshot");
    assert!(copy.iter().enumerate().any(|(i, &v)| v != pattern(i as u32 % 64, i as u32 / 64)), "the blur changes the picture");
    assert!(copy == in_place, "in place = from an untouched copy");
}

/// 0495: a snapshot copies only the pages a sprite's texels are on, and still gives what
/// reading an untouched copy gives: a 48 x 48 square of a 256-wide buffer across a page
/// boundary (its texels well inside the texture, so the copy is the narrow one), blurring in
/// place (bilinear, left / upper neighbours). The snapshot buffer is first filled with
/// another picture, so a page the copy missed would show
#[test]
fn a_narrow_snapshot_reads_every_texel_it_needs() {
    let pattern = |x: u32, y: u32, k: u32| (x * 37 + y * 91 + k) & 0xFF | ((x ^ y) * 13 & 0xFF) << 8 | ((x + 3 * y + k) * 7 & 0xFF) << 16 | 0x80 << 24;
    // the pattern on a 256 x 64 CT32 buffer (BW 4: pages 0-7); the square x 40..88, y 8..56
    // reads it (away from row 0: bilinear's row above would wrap to row 63)
    // and draws from page `fbp` (same width)
    let draw = |fbp: u64, k: u32| {
        let mut gs = Gs::new();
        for y in 0..64 { for x in 0..256 { mem::write(&mut gs.vram, PSMCT32, x, y, 0, 4, pattern(x, y, k)); } }
        gs.feed(gif_tag(11, true, None, 0, &[0xE]));
        gs.feed(ad(FRAME_1, fbp | 4 << 16));
        gs.feed(ad(ZBUF_1, 20 | 1 << 32));
        gs.feed(ad(SCISSOR_1, 255 << 16 | 63 << 48));
        gs.feed(ad(TEST_1, 0));
        gs.feed(ad(TEX0_1, 4 << 14 | 8 << 26 | 6 << 30 | 1 << 34 | 1 << 35)); // TBP 0, TBW 4, CT32, 256x64
        gs.feed(ad(TEX1_1, 1 << 5 | 1 << 6));
        gs.feed(ad(PRIM, 6 | 1 << 4 | 1 << 8));
        gs.feed(ad(UV, 40 * 16 | (8 * 16) << 16));
        gs.feed(ad(XYZ2, 40 * 16 | (8 * 16) << 16));
        gs.feed(ad(UV, 88 * 16 | (56 * 16) << 16));
        gs.feed(ad(XYZ2, 88 * 16 | (56 * 16) << 16));
        gs.flush();
        (0..48 * 48).map(|i| mem::read(&gs.vram, PSMCT32, 40 + i % 48, 8 + i / 48, fbp as u32 * 32, 4)).collect::<Vec<u32>>()
    };
    draw(0, 99);
    let in_place = draw(0, 0);
    let copy = draw(8, 0);
    assert!(copy == in_place, "in place (narrow snapshot) = from an untouched copy");
}

/// 0496: bilinear triangles through the cache of texel squares draw exactly what fetching
/// every pixel's texels draws: 8-bit CLUT textures magnified and minified, UV and STQ, all
/// four wrap modes, with GoW's glow state (additive, alpha test, Z test)
#[test]
fn cached_texel_squares_draw_what_fetching_draws() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    let mut vram = vec![0u8; mem::VRAM_SIZE];
    for b in vram.iter_mut() { *b = rnd() as u8; }
    let mut prims = Vec::new();
    for n in 0..400u64 {
        let wrap = n % 4;
        let clamp = wrap | wrap << 2 | (rnd() % 20) << 4 | (20 + rnd() % 40) << 14 | (rnd() % 20) << 24 | (20 + rnd() % 40) << 34;
        let fst = n % 3 != 0;
        let mut v = Vec::new();
        for _ in 0..3 {
            let (x, y) = (rnd() % (256 * 16), rnd() % (128 * 16));
            let (u, t) = (rnd() % (80 * 16), rnd() % (80 * 16));
            let (q, z) = (0.5 + (rnd() % 100) as f32 / 50.0, rnd() & 0xFFFF_FFFF);
            v.push((x, y, z, u, t, q, rnd() as u32));
        }
        // (every few: a big one, so texels cover several pixels)
        if n % 5 == 0 { v[1].0 = (v[0].0 + 2000).min(4095); v[2].1 = (v[0].1 + 1500).min(2047); }
        prims.push((clamp, fst, v));
    }
    let draw = |off: bool| {
        super::draw::TEX_CACHE_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
        let mut gs = Gs::new();
        gs.vram.copy_from_slice(&vram);
        gs.write_reg(FRAME_1, 4 << 16);                                       // FBP 0, 256 wide, CT32
        gs.write_reg(ZBUF_1, 64);                                             // page 64, Z32
        gs.write_reg(SCISSOR_1, 255 << 16 | 127 << 48);
        gs.write_reg(ALPHA_1, 0x48);                                          // Cs * As + Cd
        gs.write_reg(TEST_1, 1 | 5 << 1 | 0x60 << 4 | 3 << 12 | 1 << 16 | 2 << 17);
        // TBP 4096, TBW 2, PSMT8, 64 x 64, TCC, MODULATE, CBP 8000, CLD 1
        gs.write_reg(TEX0_1, 4096 | 2 << 14 | (PSMT8 as u64) << 20 | 6 << 26 | 6 << 30 | 1 << 34 | 8000 << 37 | 1 << 61);
        gs.write_reg(TEX1_1, 1 << 5 | 1 << 6);                                // bilinear
        for (clamp, fst, v) in &prims {
            gs.write_reg(CLAMP_1, *clamp);
            gs.write_reg(PRIM, 3 | 1 << 3 | 1 << 4 | 1 << 6 | (*fst as u64) << 8);
            for &(x, y, z, u, t, q, rgba) in v {
                gs.write_reg(RGBAQ, rgba as u64 | (q.to_bits() as u64) << 32);
                if *fst { gs.write_reg(UV, u | t << 16); } else {
                    let (s, tt) = (u as f32 / 16.0 / 64.0 * q, t as f32 / 16.0 / 64.0 * q);
                    gs.write_reg(ST, s.to_bits() as u64 | (tt.to_bits() as u64) << 32);
                }
                gs.write_reg(XYZ2, x | y << 16 | z << 32);
            }
        }
        gs.flush();
        super::draw::TEX_CACHE_OFF.store(false, std::sync::atomic::Ordering::Relaxed);
        gs.vram.to_vec()
    };
    let (on, off) = (draw(false), draw(true));
    let changed = on.iter().zip(&vram).filter(|(a, b)| a != b).count();
    assert!(changed > 50_000, "the triangles drew ({changed} bytes)");
    let diff = on.iter().zip(&off).position(|(a, b)| a != b);
    assert!(diff.is_none(), "cached = fetched (first difference at byte {diff:?})");
}

/// 0503: the span stages four pixels at a time (texture function, blending) draw exactly
/// what one pixel at a time draws: every blend selection, C from source / frame alpha or
/// FIX, PABE, COLCLAMP, all four texture functions, 32- and 24-bit frames
#[test]
fn four_pixel_span_stages_draw_what_one_pixel_draws() {
    let mut seed = 0xD1B5_4A32_D192_ED03u64;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    let mut vram = vec![0u8; mem::VRAM_SIZE];
    for b in vram.iter_mut() { *b = rnd() as u8; }
    let mut prims = Vec::new();
    for _ in 0..600u64 {
        let alpha = rnd() % 3 | (rnd() % 3) << 2 | (rnd() % 3) << 4 | (rnd() % 3) << 6 | (rnd() % 256) << 32;
        let other = (rnd() & 1, rnd() & 1, rnd() % 4, rnd() & 1, rnd() & 1);   // PABE, COLCLAMP, TFX, TCC, 24-bit
        let v: Vec<(u64, u64, u64, u64, u32)> = (0..3).map(|_| (rnd() % (256 * 16), rnd() % (128 * 16), rnd() % (64 * 16), rnd() % (64 * 16), rnd() as u32)).collect();
        prims.push((alpha, other, v));
    }
    let draw = |off: bool| {
        super::draw::SPAN4_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
        let mut gs = Gs::new();
        gs.vram.copy_from_slice(&vram);
        gs.write_reg(SCISSOR_1, 255 << 16 | 127 << 48);
        gs.write_reg(TEST_1, 0);
        for &(alpha, (pabe, clamp, tfx, tcc, f24), ref v) in &prims {
            gs.write_reg(FRAME_1, 4 << 16 | f24 << 24);                       // FBP 0, 256 wide, CT32 / CT24
            gs.write_reg(ALPHA_1, alpha);
            gs.write_reg(PABE, pabe);
            gs.write_reg(COLCLAMP, clamp);
            // TBP 4096, TBW 2, CT32, 64 x 64
            gs.write_reg(TEX0_1, 4096 | 2 << 14 | 6 << 26 | 6 << 30 | tcc << 34 | tfx << 35);
            gs.write_reg(PRIM, 3 | 1 << 3 | 1 << 4 | 1 << 6 | 1 << 8);       // Gouraud, textured, ABE, UV
            for &(x, y, u, t, rgba) in v {
                gs.write_reg(RGBAQ, rgba as u64);
                gs.write_reg(UV, u | t << 16);
                gs.write_reg(XYZ2, x | y << 16);
            }
        }
        gs.flush();
        super::draw::SPAN4_OFF.store(false, std::sync::atomic::Ordering::Relaxed);
        gs.vram.to_vec()
    };
    let (on, off) = (draw(false), draw(true));
    let changed = on.iter().zip(&vram).filter(|(a, b)| a != b).count();
    assert!(changed > 50_000, "the triangles drew ({changed} bytes)");
    let diff = on.iter().zip(&off).position(|(a, b)| a != b);
    assert!(diff.is_none(), "four at a time = one at a time (first difference at byte {diff:?})");
}

/// 0505: GoW II draws 32-pixel columns into a buffer that is its own Z buffer (FBP = ZBP,
/// CT24 colour + Z24): every pixel's frame and Z words are in its own page, so the batch
/// goes to all threads in bands of whole page rows (32 for CT24) instead of one thread,
/// and the picture is the one drawn in order
#[test]
fn a_buffer_that_is_its_own_z_buffer_draws_in_page_row_bands() {
    let draw = |off: bool| {
        let _g = DRAW_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        super::draw::PAGE_BANDS_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
        super::draw::ALONE_RUN_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
        let mut gs = Gs::new();
        for (i, b) in gs.vram.iter_mut().enumerate() { *b = (i * 7 + i / 4093) as u8; }
        gs.write_reg(FRAME_1, 0x2800 / 32 | 1 << 16 | (PSMCT24 as u64) << 24);  // FBP 2800, 64 wide, CT24
        gs.write_reg(ZBUF_1, 0x2800 / 32 | 1 << 24);                            // ZBP 2800, Z24
        gs.write_reg(SCISSOR_1, 63 << 16 | 415 << 48);
        gs.write_reg(TEST_1, 1 << 16 | 3 << 17);                                // Z test GREATER
        let mut shapes = Vec::new();
        for x in 0..2u64 {
            gs.write_reg(PRIM, 6);                                              // sprite, flat
            gs.write_reg(RGBAQ, 0x80000000 | x * 0x01_0305);
            gs.write_reg(XYZ2, (x * 32 * 16) | 3 << 16 | (0x0080_0000 + x * 0x1111) << 32);
            gs.write_reg(XYZ2, ((x + 1) * 32 * 16) | (416 * 16 + 5) << 16 | (0x0080_0000 + x * 0x1111) << 32);
            shapes.push(gs.last_job_shape());
        }
        gs.flush();
        super::draw::PAGE_BANDS_OFF.store(false, std::sync::atomic::Ordering::Relaxed);
        super::draw::ALONE_RUN_OFF.store(false, std::sync::atomic::Ordering::Relaxed);
        (shapes, gs.vram.to_vec())
    };
    let ((shapes, on), (old, off)) = (draw(false), draw(true));
    for s in &shapes {
        let (lo, band, alone) = s.expect("each column is its own batch");
        assert_eq!((lo % 32, band, alone), (0, 32, false), "whole page rows on every thread");
    }
    assert!(old.iter().all(|s| s.is_some_and(|j| j.2)), "with the old rule each column is drawn alone");
    let diff = on.iter().zip(&off).position(|(a, b)| a != b);
    assert!(diff.is_none(), "the same picture (first difference at byte {diff:?})");
}

/// 0506: lone primitives one after another (each reads pages it draws to) share one batch
/// drawn on one thread in order, with the small ones between them; a big one ends the run
/// (KFP: ~17600 8x8 sprites over their own texture pages a frame, each a batch of its own)
#[test]
fn lone_primitives_in_a_row_share_a_one_thread_batch() {
    let draw = |off: bool| {
        let _g = DRAW_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        super::draw::ALONE_RUN_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
        let mut gs = Gs::new();
        setup(&mut gs);
        for y in 0..64 { for x in 0..64 { mem::write(&mut gs.vram, PSMCT32, x, y, 0, 1, 0x8000_0000 | (x * 3 + y * 640) << 1); } }
        let before = gs.flushes;
        // the frame is its own texture; each 8x8 block is copied one block up, from the
        // bottom up, so the bottom block climbs to the top only in drawing order
        gs.write_reg(TEX0_1, 1 << 14 | 6 << 26 | 6 << 30 | 1 << 34 | 1 << 35);
        for i in 0..7u64 {
            let (sy, dy) = (56 - 8 * i, 48 - 8 * i);
            gs.write_reg(PRIM, 6 | 1 << 4 | 1 << 8);
            gs.write_reg(UV, (sy * 16) << 16);
            gs.write_reg(XYZ2, (dy * 16) << 16);
            gs.write_reg(UV, 8 * 16 | ((sy + 8) * 16) << 16);
            gs.write_reg(XYZ2, 8 * 16 | ((dy + 8) * 16) << 16);
            // a small flat sprite between them, off to the side
            gs.write_reg(PRIM, 6);
            gs.write_reg(RGBAQ, 0x8000_0000 | i * 0x10);
            gs.write_reg(XYZ2, (40 * 16) | (dy * 16) << 16);
            gs.write_reg(XYZ2, (44 * 16) | ((dy + 4) * 16) << 16);
        }
        let run = gs.flushes - before;
        // a big flat one ends the run and goes on its own batch
        gs.write_reg(PRIM, 6);
        gs.write_reg(RGBAQ, 0x8000_7777);
        gs.write_reg(XYZ2, (16 * 16) | (8 * 16) << 16);
        gs.write_reg(XYZ2, (64 * 16) | (56 * 16) << 16);
        gs.flush();
        super::draw::ALONE_RUN_OFF.store(false, std::sync::atomic::Ordering::Relaxed);
        (run, gs.flushes - before, gs.vram.to_vec())
    };
    let ((run, all, on), (run_off, _, off)) = (draw(false), draw(true));
    assert!(run_off >= 7, "before: every lone sprite a batch of its own ({run_off})");
    assert_eq!((run, all), (0, 2), "now the run is one batch, ended by the big sprite");
    for y in 0..8 { for x in 0..8 {
        assert_eq!(mem::read(&on, PSMCT32, x, y, 0, 1), 0x8000_0000 | (x * 3 + (y + 56) * 640) << 1, "the bottom block reached the top at {x},{y}");
    } }
    let diff = on.iter().zip(&off).position(|(a, b)| a != b);
    assert!(diff.is_none(), "the same picture as one batch each (first difference at byte {diff:?})");
}

/// 0507: a lone primitive starting a run sends the batch so far off first with its own
/// threads (KFP: 2.2 M-pixel batches ended by one 8x8 sprite over its own texture were all
/// drawn on that sprite's one thread)
#[test]
fn a_lone_primitive_sends_the_batch_before_it_off_first() {
    let draw = |off: bool| {
        let _g = DRAW_FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        super::draw::LONE_FIRST_OFF.store(off, std::sync::atomic::Ordering::Relaxed);
        let mut gs = Gs::new();
        setup(&mut gs);
        for y in 0..64 { for x in 0..64 { mem::write(&mut gs.vram, PSMCT32, x, y, 0, 1, 0x8000_0000 | (x * 5 + y * 300) << 2); } }
        let before = gs.flushes;
        // a big flat sprite over the frame's lower page (rows 32..63)
        gs.write_reg(PRIM, 6);
        gs.write_reg(RGBAQ, 0x8000_4321);
        gs.write_reg(XYZ2, (32 * 16) << 16);
        gs.write_reg(XYZ2, (64 * 16) | (64 * 16) << 16);
        // then an 8x8 copy within the upper page: its texture is its own frame
        gs.write_reg(TEX0_1, 1 << 14 | 6 << 26 | 6 << 30 | 1 << 34 | 1 << 35);
        gs.write_reg(PRIM, 6 | 1 << 4 | 1 << 8);
        gs.write_reg(UV, (8 * 16) << 16);
        gs.write_reg(XYZ2, 0);
        gs.write_reg(UV, 8 * 16 | (16 * 16) << 16);
        gs.write_reg(XYZ2, 8 * 16 | (8 * 16) << 16);
        let sent = (gs.flushes - before, gs.last_job_shape().map(|j| j.2));
        gs.flush();
        super::draw::LONE_FIRST_OFF.store(false, std::sync::atomic::Ordering::Relaxed);
        (sent, gs.vram.to_vec())
    };
    let ((sent, on), (sent_off, off)) = (draw(false), draw(true));
    assert_eq!(sent, (1, Some(false)), "the big sprite went first, not drawn alone");
    assert_eq!(sent_off, (0, None), "before: it waited for the lone sprite's batch");
    let diff = on.iter().zip(&off).position(|(a, b)| a != b);
    assert!(diff.is_none(), "the same picture (first difference at byte {diff:?})");
}

/// 0489: circuit 1 shown alone with PMODE MMOD = 1 blends over BGCOLOR by ALP (Jak hides
/// its loading screens with ALP 0: black, as on PCSX2); MMOD = 0 shows the pixels as is
#[test]
fn a_lone_circuit_blends_over_the_background_by_alp() {
    let mut vram = vec![0u8; mem::VRAM_SIZE];
    for y in 0..32 { for x in 0..64 { mem::write(&mut vram, PSMCT32, x, y, 0, 1, 0x0020_C040); } }
    let mut pregs = [0u64; 15];
    pregs[7] = 1 << 9;                                          // DISPFB1: FBP 0, 64 wide, CT32
    pregs[8] = (4 * 64 - 1) << 32 | 31u64 << 44 | 3 << 23;      // DISPLAY1: 64 x 32 (MAGH 4)
    pregs[BGCOLOR] = 0x00_80_10_F0;                             // B 80, G 10, R F0
    let mut px = |pmode: u64, slow: bool| {
        pregs[0] = pmode;
        let mut out = Vec::new();
        if slow { super::display_from_slow(&vram, &pregs, &mut out); } else { super::display_from(&vram, &pregs, &mut out); }
        [out[0], out[1], out[2]]
    };
    let fixed = |alp: u64| 1 | 1 << 5 | 1 << 7 | alp << 8;     // EN1, MMOD, SLBG, ALP
    for slow in [false, true] {
        assert_eq!(px(fixed(0), slow), [0xF0, 0x10, 0x80], "ALP 0: the background colour (slow {slow})");
        assert_eq!(px(fixed(0xFF), slow), [0x40, 0xC0, 0x20], "ALP FF: the pixel (slow {slow})");
        let mix = |p: u32, b: u32| ((p * 0x80 + b * (255 - 0x80)) / 255) as u8;
        assert_eq!(px(fixed(0x80), slow), [mix(0x40, 0xF0), mix(0xC0, 0x10), mix(0x20, 0x80)], "ALP 80 (slow {slow})");
        assert_eq!(px(1 | 1 << 7, slow), [0x40, 0xC0, 0x20], "MMOD 0 alone: as is (slow {slow})");
    }
}

/// 0455: frame-end readouts with the GS thread show the last frame's picture, exactly
/// (the first call: its own frame), every run alike
#[test]
fn the_gs_thread_shows_the_last_frame() {
    let hash = |out: &[u8]| out.iter().fold(0xcbf29ce484222325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100000001b3));
    let run = |threaded: bool| {
        let mut gs = Gs::new();
        gs.use_thread(threaded);
        gs.pregs[0] = 1;                                         // PMODE: circuit 1
        gs.pregs[7] = 1 << 9;                                    // DISPFB1: FBP 0, 64 wide, CT32
        gs.pregs[8] = (4 * 64 - 1) << 32 | 31u64 << 44 | 3 << 23; // DISPLAY1: 64 x 32 (MAGH 4)
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for f in 0..6u64 {
            gs.feed(gif_tag(7, true, None, 0, &[0xE]));
            gs.feed(ad(FRAME_1, 1 << 16));
            gs.feed(ad(SCISSOR_1, 63 << 16 | 63 << 48));
            gs.feed(ad(TEST_1, 0));
            gs.feed(ad(PRIM, 6));
            gs.feed(ad(RGBAQ, 0x8000_0010 | f << 8));
            gs.feed(ad(XYZ2, 0));
            gs.feed(ad(XYZ2, 64 * 16 | (32 * 16) << 16));
            if threaded { gs.display_queued(&mut out); } else { gs.display(&mut out); }
            seen.push(hash(&out));
        }
        seen
    };
    let exact = run(false);
    assert_ne!(exact[1], exact[4], "the frames differ");
    for _ in 0..20 {
        let t = run(true);
        assert_eq!(t, vec![exact[0], exact[0], exact[1], exact[2], exact[3], exact[4]]);
    }
}

/// 0456: a slice of GIF data stops right after a write the EE sees (the caller looks at
/// CSR there), and behind a waiting SIGNAL the rest waits, with or without the GS thread
#[test]
fn a_gif_slice_stops_after_a_signal() {
    for threaded in [false, true] {
        let mut gs = Gs::new();
        gs.use_thread(threaded);
        let tag = 1u128 << 60 | 1u128 << 15 | 1 | 0xEu128 << 64;
        let adq = |r: usize, v: u64| v as u128 | (r as u128) << 64;
        let qs = [tag, adq(SIGNAL, 1 << 32 | 1), tag, adq(SIGNAL, 1 << 32 | 1), tag, adq(LABEL, 0xFFFF_FFFF << 32 | 0x55), tag, adq(FINISH, 0)];
        assert_eq!(gs.feed_slice(&qs), 2, "up to the first SIGNAL");
        assert_eq!(gs.csr & 1, 1);
        assert_eq!(gs.feed_slice(&qs[2..]), 2, "up to the second, which waits");
        assert!(gs.sig_held());
        assert_eq!(gs.feed_slice(&qs[4..]), 4, "the rest waits behind it");
        assert_eq!(gs.siglblid >> 32, 0);
        assert_eq!(gs.events() & 2, 0, "the FINISH waits too");
        gs.csr_write(1);
        assert_eq!(gs.siglblid >> 32, 0x55, "the LABEL went in");
        assert_eq!(gs.events() & 2, 2, "and the FINISH");
    }
}

/// 0458: a GIF tag starts PACKED Q at 1.0, so an RGBAQ sent before the packet's first ST
/// doesn't take the last packet's Q (Maximo's PRESS START: the P came out as garbage)
#[test]
fn a_gif_tag_resets_q() {
    let mut gs = Gs::new();
    // PACKED ST with Q = 0.25, then a new tag: RGBAQ (no ST before it)
    gs.feed(1u128 << 60 | 1u128 << 15 | 1 | 0x2u128 << 64);
    gs.feed(0x3E80_0000u128 << 64);
    gs.feed(1u128 << 60 | 1u128 << 15 | 1 | 0x1u128 << 64);
    gs.feed(0x80u128);
    let q = f32::from_bits((gs.regs[RGBAQ] >> 32) as u32);
    assert_eq!(q, if std::env::var("PS2_GS_TAG_Q").is_ok_and(|v| v == "0") { 0.25 } else { 1.0 });
}

/// `feed_slice` skipping packets without A+D in one step stops at the same quadwords (the
/// EE-visible writes) as scanning a quadword at a time, for any split of the stream
#[test]
fn scan_runs_stop_where_quadword_scans_do() {
    let mut x = 0x2545_F491u32;
    let mut rnd = move || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
    let adq = |r: usize, v: u64| v as u128 | (r as u128) << 64;
    for case in 0..300 {
        // a stream of packets: PACKED (some with A+D LABEL / FINISH writes), REGLIST, IMAGE
        let mut qs: Vec<u128> = Vec::new();
        for _ in 0..(1 + rnd() % 12) {
            let flg = (rnd() % 3) as u128;
            let nloop = (rnd() % 9) as u128;
            let nreg = (rnd() % 5) as u128;
            let n = if nreg == 0 { 16 } else { nreg };
            let pick = [0x1u128, 0x2, 0x3, 0xF, 0xE];
            let mut regs = 0u128;
            for k in 0..n { regs |= pick[(rnd() % if flg == 0 { 5 } else { 4 }) as usize] << (4 * k); }
            qs.push(nloop | flg << 58 | nreg << 60 | regs << 64);
            let len = match flg { 0 => nloop * n, 1 => (nloop * n).div_ceil(2), _ => nloop } as usize;
            for k in 0..len {
                let r = if flg == 0 { (regs >> (4 * (k as u128 % n))) & 0xF } else { 0 };
                qs.push(if r == 0xE {
                    if rnd() % 4 == 0 { adq(FINISH, 0) } else { adq(LABEL, 0xFF << 32 | (rnd() & 0xFF) as u64) }
                } else { rnd() as u128 & 0xFFFF });
            }
        }
        let cuts: Vec<usize> = (0..20).map(|_| 1 + rnd() as usize % 9).collect();
        let run = |runs: bool| {
            super::front::SCAN_RUNS_TEST.with(|c| c.set(Some(runs)));
            let mut gs = Gs::new();
            let mut got = Vec::new();
            let (mut at, mut c) = (0, 0);
            while at < qs.len() {
                let end = (at + cuts[c % cuts.len()]).min(qs.len());
                c += 1;
                let mut p = at;
                while p < end { let n = gs.feed_slice(&qs[p..end]); got.push(n); p += n; }
                at = end;
            }
            super::front::SCAN_RUNS_TEST.with(|c| c.set(None));
            (got, gs.siglblid, gs.events())
        };
        assert_eq!(run(false), run(true), "case {case}");
    }
}
