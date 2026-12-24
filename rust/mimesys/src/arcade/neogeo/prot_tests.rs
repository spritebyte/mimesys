//! The cartridge decryptors against MAME's. The expected hashes come from MAME's own
//! functions (src/devices/bus/neogeo/prot_*.cpp, machine/alpha_8921.cpp) compiled into a
//! throwaway harness and run on the same pseudo-random input: xorshift32 bytes, FNV-1a 64
//! of the result. (MAME's P ROM code ran on its little-endian words, swapped back here.)

use super::ng_prot::*;

fn rnd(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect()
}

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325u64, |h, &v| (h ^ v as u64).wrapping_mul(0x100000001b3))
}

fn fnv_more(h: u64, b: &[u8]) -> u64 {
    b.iter().fold(h, |h, &v| (h ^ v as u64).wrapping_mul(0x100000001b3))
}

fn p68(size: usize, f: impl FnOnce(&mut Vec<u8>)) -> u64 {
    let mut v = rnd(size, 7);
    f(&mut v);
    fnv(&v)
}

#[test]
fn cmc42_sprites_and_fix_match_mame() {
    let mut v = rnd(0x100000, 1);
    cmc_gfx_decrypt(&mut v, &CMC42, 0xbd);
    assert_eq!(fnv(&v), 0x6af5fe56dc21e3c6);
    let mut f = vec![0; 0x20000];
    sfix_decrypt(&v, &mut f);
    assert_eq!(fnv(&f), 0xd4a43ddb61cfa802);
}

#[test]
fn cmc50_sprites_and_m1_match_mame() {
    let mut v = rnd(0x100000, 2);
    cmc_gfx_decrypt(&mut v, &CMC50, 0x1e);
    assert_eq!(fnv(&v), 0x4997f57544909221);
    let a = cmc50_m1_decrypt(&rnd(0x80000, 3));
    assert_eq!(a.len(), 0x90000);
    assert_eq!(fnv(&a), 0xe3305b034448dfe2);
}

#[test]
fn sma_p_roms_match_mame() {
    for (s, h) in [(Sma::Kof99, 0x2d4520011dc61eb4u64), (Sma::Garou, 0x1fb2d42e3499d056), (Sma::Garouh, 0x4adbb813881a7b92),
        (Sma::Mslug3, 0x8ca686ab7e339735), (Sma::Mslug3a, 0xbcc9e4949c1994b2), (Sma::Kof2000, 0x1e357c98f989e351)] {
        assert_eq!(p68(0x900000, |v| sma_decrypt_68k(v, s)), h, "{s:?}");
    }
}

#[test]
fn sma_banks_and_random_numbers_match_mame() {
    for (s, h) in [(Sma::Kof99, 0x99f3660c17c92325u64), (Sma::Garou, 0x8a365639bd1f2325), (Sma::Garouh, 0x6ebd1978b945a325),
        (Sma::Mslug3, 0xc611aa0cc4942325), (Sma::Mslug3a, 0x8ce9ef4f7a136325), (Sma::Kof2000, 0x404c2f818587c325)] {
        let mut hh = fnv(&[]);
        for sel in 0..=0xFFFFu16 { hh = fnv_more(hh, &(sma_bank_base(s, sel) as u32).to_le_bytes()); }
        assert_eq!(hh, h, "{s:?}");
    }
    let mut p = Prot::new(Live::Sma(Sma::Kof99));
    let mut h = fnv(&[]);
    for _ in 0..1000 { h = fnv_more(h, &p.sma_random().to_le_bytes()); }
    assert_eq!(h, 0xba8177249e1d1fdd);
}

#[test]
fn pvc_p_roms_match_mame() {
    assert_eq!(p68(0x800000, |v| pvc_decrypt_68k(v, Pvc::Mslug5)), 0xbe42d86095c2eb9b);
    assert_eq!(p68(0x800000, |v| pvc_decrypt_68k(v, Pvc::Svc)), 0xbd418c61eef8a817);
    assert_eq!(p68(0x900000, |v| pvc_decrypt_68k(v, Pvc::Kof2003)), 0x0ce84791939fa655);
    assert_eq!(p68(0x900000, |v| pvc_decrypt_68k(v, Pvc::Kof2003h)), 0xf465b6087944b524);
}

#[test]
fn block_swapped_p_roms_match_mame() {
    assert_eq!(p68(0x500000, |v| k2k2_decrypt_68k(v, K2k2::Kof2002)), 0xf8db24cc1fe4436d);
    assert_eq!(p68(0x800000, |v| k2k2_decrypt_68k(v, K2k2::Samsho5)), 0x21a3d98e654b4abe);
    assert_eq!(p68(0x800000, |v| k2k2_decrypt_68k(v, K2k2::Samsh5sp)), 0x2727b9416953e506);
    assert_eq!(p68(0x600000, |v| kof98_decrypt_68k(v)), 0x2627364bfbf27e1e);
}

#[test]
fn pcm2_v_roms_match_mame() {
    let mut v = rnd(0x100000, 4);
    pcm2_decrypt(&mut v, 8);
    assert_eq!(fnv(&v), 0xe64160860226b716);
    let mut v = rnd(0x1000000, 5);
    pcm2_swap(&mut v, 5);
    assert_eq!(fnv(&v), 0x03c3206c42915a74);
}

#[test]
fn fatfury2_pro_ct0_matches_mame() {
    let mut p = Prot::new(Live::Fatfury2);
    let mut x: u32 = 99;
    let mut next = || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
    let mut h = fnv(&[]);
    for i in 0..5000 {
        let o = next() & 0x7ffff;
        let d = next() as u16;
        if i % 3 == 2 { h = fnv_more(h, &[p.fatfury2_read(o) as u8]); } else { p.fatfury2_write(o, d); }
    }
    assert_eq!(h, 0x678fae187fb5096e);
}

#[test]
fn pvc_packs_colours_and_banks() {
    let mut p = Prot::new(Live::Pvc);
    // a 16-bit Neo Geo colour (D R G B with the dark bit) unpacked to 5-bit fields
    p.pvc_write(0xff0, 0xF123, 0xFFFF);
    assert_eq!(p.ram[0xff1], (0x05 << 8) | 0x07);
    assert_eq!(p.ram[0xff2], (1 << 8) | 0x03);
    // and packed back
    p.pvc_write(0xff4, p.ram[0xff1], 0xFFFF);
    p.pvc_write(0xff5, p.ram[0xff2], 0xFFFF);
    assert_eq!(p.ram[0xff6], 0xF123);
    // the bank: the high byte of FF8 and FF9's low 15 bits; FF8's low byte reads A0 after
    p.pvc_write(0xff8, 0x1200, 0xFFFF);
    p.pvc_write(0xff9, 0x8034, 0xFFFF);
    assert_eq!(p.pvc_bank_base(), 0x100000 + 0x803412);
    assert_eq!(p.ram[0xff8], 0x12A0);
    assert_eq!(p.ram[0xff9], 0x0034);
}

#[test]
fn cart_types_cover_the_catalog() {
    for n in ["rom", "rom_fatfur2", "rom_kof98", "rom_mslugx", "boot_sbp", "cmc42_zupapa", "cmc42_mslug3h", "cmc42_ganryu",
        "cmc42_s1945p", "cmc42_preisle2", "cmc42_bangbead", "cmc42_nitd", "cmc42_sengoku3", "cmc42_kof99k", "cmc50_kof2001",
        "cmc50_kof2000n", "cmc50_jockeygp", "sma_kof99", "sma_garou", "sma_garouh", "sma_mslug3", "sma_mslug3a", "sma_kof2k",
        "pcm2_mslug4", "pcm2_ms4p", "pcm2_rotd", "pcm2_pnyaa", "k2k2_kof2k2", "k2k2_kf2k2p", "k2k2_matrim", "k2k2_samsh5",
        "k2k2_sams5s", "pvc_mslug5", "pvc_svc", "pvc_kf2k3", "pvc_kf2k3h"] {
        assert!(Cart::by_name(n).is_some(), "{n}");
    }
    assert!(Cart::by_name("boot_kf2k3bl").is_none());
    // the ones MAME gives a big fix ROM bank scheme
    assert_eq!(Cart::by_name("sma_kof2k").unwrap().fix_bank, FixBank::Kof2000);
    assert_eq!(Cart::by_name("pvc_mslug5").unwrap().fix_bank, FixBank::Garou);
    assert_eq!(Cart::by_name("pcm2_ms4p").unwrap().sfix, false);
}
