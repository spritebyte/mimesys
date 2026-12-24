//! Neo Geo encrypted and protected cartridges. After MAME src/devices/bus/neogeo (BSD-3-Clause):
//! prot_cmc.cpp (CMC42 / CMC50: sprite and M1 encryption, the fix layer kept in the sprite
//! ROMs), prot_sma.cpp (SMA: P ROM encryption, random numbers, bank switching; information
//! from Razoola), prot_pcm2.cpp (NEO-PCM2: V ROM encryption), prot_pvc.cpp (PVC: P ROM
//! encryption, colour packing, bank switching), prot_kof98.cpp, prot_fatfury2.cpp (with
//! machine/alpha_8921.cpp, the PRO-CT0), prot_mslugx.cpp, prot_kof2k2.cpp and sbp.cpp.
//!
//! A cartridge type (MAME's slot option, e.g. "sma_kof99") comes from the catalog's driver
//! name ("neogeo:sma_kof99"). `decrypt` runs once on the ROM regions at power on; `Prot` is
//! what the 68000 sees while running (and goes in save states).

use serde::{Deserialize, Serialize};

use super::ng_prot_tables::*;

/// MAME's bitswap: `bits[0]` is the source of the result's top bit.
pub fn bitswap(v: u32, bits: &[u8]) -> u32 {
    let n = bits.len();
    bits.iter().enumerate().fold(0, |r, (k, &b)| r | ((v >> b) & 1) << (n - 1 - k))
}

/// How the fix layer picks its 4 KB tile banks when the fix ROM is bigger than 128 KB
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FixBank {
    #[default]
    Std,
    /// Garou, Metal Slug 3: a bank per line, set by words in VRAM 7500 / 7580
    Garou,
    /// KOF 2000 and later: 2 bits per tile from VRAM 7500
    Kof2000,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sma { Kof99, Garou, Garouh, Mslug3, Mslug3a, Kof2000 }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pvc { Mslug5, Svc, Kof2003, Kof2003h }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum K2k2 { Kof2002, Matrim, Samsho5, Samsh5sp }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Chip { Cmc42, Cmc50 }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PRom { Plain, Kof98, Sma(Sma), Pvc(Pvc), K2k2(K2k2), Sbp }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VRom { Plain, Pcm2(usize), Swap(usize) }

/// What runs on the 68000 bus
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Live {
    #[default]
    None,
    Fatfury2,
    Kof98,
    Mslugx,
    Sma(Sma),
    Pvc,
    Sbp,
    /// 8 KB of cartridge RAM at 200000
    Ram,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cart {
    pub p: PRom,
    /// CMC50 M1 (audiocrypt -> audiocpu)
    pub m1: bool,
    pub gfx: Option<(Chip, u32)>,
    /// the fix layer comes from the end of the sprite ROMs
    pub sfix: bool,
    pub v: VRom,
    pub fix_bank: FixBank,
    pub live: Live,
}

impl Default for Cart {
    fn default() -> Self { Self::plain() }
}

impl Cart {
    pub const fn plain() -> Self {
        Cart { p: PRom::Plain, m1: false, gfx: None, sfix: false, v: VRom::Plain, fix_bank: FixBank::Std, live: Live::None }
    }

    /// MAME's cartridge type names (src/devices/bus/neogeo/slot.cpp).
    pub fn by_name(name: &str) -> Option<Cart> {
        use FixBank::*;
        let p = Cart::plain();
        let cmc42 = |key: u32| Cart { gfx: Some((Chip::Cmc42, key)), sfix: true, fix_bank: Garou, ..Cart::plain() };
        let cmc50 = |key: u32, fb: FixBank| Cart { m1: true, gfx: Some((Chip::Cmc50, key)), sfix: true, fix_bank: fb, ..Cart::plain() };
        let sma = |s: Sma, chip: Chip, key: u32, fb: FixBank| Cart {
            p: PRom::Sma(s), m1: chip == Chip::Cmc50, gfx: Some((chip, key)), sfix: true, fix_bank: fb, live: Live::Sma(s), ..Cart::plain()
        };
        let k2k2 = |k: K2k2, key: u32, swap: usize, sfix: bool, fb: FixBank| Cart {
            p: PRom::K2k2(k), m1: true, gfx: Some((Chip::Cmc50, key)), sfix, v: VRom::Swap(swap), fix_bank: fb, live: Live::None,
        };
        let pvc = |v: Pvc, key: u32, swap: usize, fb: FixBank| Cart {
            p: PRom::Pvc(v), m1: true, gfx: Some((Chip::Cmc50, key)), sfix: true, v: VRom::Swap(swap), fix_bank: fb, live: Live::Pvc,
        };
        let pcm2 = |key: u32, n: usize, sfix: bool, fb: FixBank| Cart { v: VRom::Pcm2(n), ..cmc50(key, fb) }.with_sfix(sfix);
        Some(match name {
            "" | "rom" => p,
            "rom_fatfur2" => Cart { live: Live::Fatfury2, ..p },
            "rom_kof98" => Cart { p: PRom::Kof98, live: Live::Kof98, ..p },
            "rom_mslugx" => Cart { live: Live::Mslugx, ..p },
            "boot_sbp" => Cart { p: PRom::Sbp, live: Live::Sbp, ..p },
            "cmc42_zupapa" => cmc42(0xbd),
            "cmc42_mslug3h" => cmc42(0xad),
            "cmc42_ganryu" => cmc42(0x07),
            "cmc42_s1945p" => cmc42(0x05),
            "cmc42_preisle2" => cmc42(0x9f),
            "cmc42_bangbead" => cmc42(0xf8),
            "cmc42_nitd" => cmc42(0xff),
            "cmc42_sengoku3" => cmc42(0xfe),
            "cmc42_kof99k" => cmc42(0x00),
            "cmc50_kof2001" => cmc50(0x1e, Garou),
            "cmc50_kof2000n" => cmc50(0x00, Kof2000),
            "cmc50_jockeygp" => Cart { live: Live::Ram, ..cmc50(0xac, Garou) },
            "sma_kof99" => sma(Sma::Kof99, Chip::Cmc42, 0x00, Garou),
            "sma_garou" => sma(Sma::Garou, Chip::Cmc42, 0x06, Garou),
            "sma_garouh" => sma(Sma::Garouh, Chip::Cmc42, 0x06, Garou),
            "sma_mslug3" => sma(Sma::Mslug3, Chip::Cmc42, 0xad, Garou),
            "sma_mslug3a" => sma(Sma::Mslug3a, Chip::Cmc42, 0xad, Garou),
            "sma_kof2k" => sma(Sma::Kof2000, Chip::Cmc50, 0x00, Kof2000),
            "pcm2_mslug4" => pcm2(0x31, 8, true, Garou),
            "pcm2_ms4p" => pcm2(0x31, 8, false, Std),
            "pcm2_rotd" => pcm2(0x3f, 16, true, Garou),
            "pcm2_pnyaa" => pcm2(0x2e, 4, true, Garou),
            "k2k2_kof2k2" => k2k2(K2k2::Kof2002, 0xec, 0, true, Std),
            "k2k2_kf2k2p" => k2k2(K2k2::Kof2002, 0xec, 0, false, Std),
            "k2k2_matrim" => k2k2(K2k2::Matrim, 0x6a, 1, true, Kof2000),
            "k2k2_samsh5" => k2k2(K2k2::Samsho5, 0x0f, 4, true, Garou),
            "k2k2_sams5s" => k2k2(K2k2::Samsh5sp, 0x0d, 6, true, Garou),
            "pvc_mslug5" => pvc(Pvc::Mslug5, 0x19, 2, Garou),
            "pvc_svc" => pvc(Pvc::Svc, 0x57, 3, Kof2000),
            "pvc_kf2k3" => pvc(Pvc::Kof2003, 0x9d, 5, Kof2000),
            "pvc_kf2k3h" => pvc(Pvc::Kof2003h, 0x9d, 5, Kof2000),
            _ => return None,
        })
    }

    const fn with_sfix(mut self, sfix: bool) -> Self { self.sfix = sfix; self }
}

/// The ROM regions a cartridge's chips work on.
pub struct Regions<'a> {
    pub prom: &'a mut Vec<u8>,
    pub sprites: &'a mut Vec<u8>,
    pub fixed: &'a mut Vec<u8>,
    pub audiocpu: &'a mut Vec<u8>,
    pub audiocrypt: Option<Vec<u8>>,
    pub adpcma: &'a mut Vec<u8>,
}

/// Decrypt the ROMs once, as the cartridge's chips do on the fly.
pub fn decrypt(cart: &Cart, r: Regions) -> Result<(), String> {
    let need = |v: &Vec<u8>, n: usize, what: &str| -> Result<(), String> {
        if v.len() < n { Err(format!("{what} region too small for this cartridge ({:#x} < {n:#x})", v.len())) } else { Ok(()) }
    };
    match cart.p {
        PRom::Plain => {}
        PRom::Kof98 => { need(r.prom, 0x600000, "maincpu")?; kof98_decrypt_68k(r.prom) }
        PRom::Sma(s) => { need(r.prom, 0x900000, "maincpu")?; sma_decrypt_68k(r.prom, s) }
        PRom::Pvc(v) => {
            need(r.prom, if matches!(v, Pvc::Mslug5 | Pvc::Svc) { 0x800000 } else { 0x900000 }, "maincpu")?;
            pvc_decrypt_68k(r.prom, v)
        }
        PRom::K2k2(k) => {
            need(r.prom, if matches!(k, K2k2::Samsho5 | K2k2::Samsh5sp) { 0x800000 } else { 0x500000 }, "maincpu")?;
            k2k2_decrypt_68k(r.prom, k)
        }
        PRom::Sbp => { need(r.prom, 0x40000, "maincpu")?; sbp_patch(r.prom) }
    }
    match cart.v {
        VRom::Plain => {}
        VRom::Pcm2(n) => pcm2_decrypt(r.adpcma, n),
        VRom::Swap(n) => { need(r.adpcma, 0x1000000, "adpcma")?; pcm2_swap(r.adpcma, n) }
    }
    if cart.m1 {
        let crypt = r.audiocrypt.ok_or("this cartridge's M1 ROM (audiocrypt) is missing")?;
        need(&crypt, 0x80000, "audiocrypt")?;
        *r.audiocpu = cmc50_m1_decrypt(&crypt);
    }
    if let Some((chip, key)) = cart.gfx {
        cmc_gfx_decrypt(r.sprites, if chip == Chip::Cmc42 { &CMC42 } else { &CMC50 }, key);
    }
    if cart.sfix { sfix_decrypt(r.sprites, r.fixed); }
    Ok(())
}

// ---- CMC42 / CMC50 ----

pub struct CmcTables {
    type0_t03: &'static [u8; 256],
    type0_t12: &'static [u8; 256],
    type1_t03: &'static [u8; 256],
    type1_t12: &'static [u8; 256],
    a8_15_xor1: &'static [u8; 256],
    a8_15_xor2: &'static [u8; 256],
    a16_23_xor1: &'static [u8; 256],
    a16_23_xor2: &'static [u8; 256],
    a0_7_xor: &'static [u8; 256],
}

pub static CMC42: CmcTables = CmcTables {
    type0_t03: &KOF99_TYPE0_T03, type0_t12: &KOF99_TYPE0_T12, type1_t03: &KOF99_TYPE1_T03, type1_t12: &KOF99_TYPE1_T12,
    a8_15_xor1: &KOF99_ADDRESS_8_15_XOR1, a8_15_xor2: &KOF99_ADDRESS_8_15_XOR2,
    a16_23_xor1: &KOF99_ADDRESS_16_23_XOR1, a16_23_xor2: &KOF99_ADDRESS_16_23_XOR2, a0_7_xor: &KOF99_ADDRESS_0_7_XOR,
};

pub static CMC50: CmcTables = CmcTables {
    type0_t03: &KOF2000_TYPE0_T03, type0_t12: &KOF2000_TYPE0_T12, type1_t03: &KOF2000_TYPE1_T03, type1_t12: &KOF2000_TYPE1_T12,
    a8_15_xor1: &KOF2000_ADDRESS_8_15_XOR1, a8_15_xor2: &KOF2000_ADDRESS_8_15_XOR2,
    a16_23_xor1: &KOF2000_ADDRESS_16_23_XOR1, a16_23_xor2: &KOF2000_ADDRESS_16_23_XOR2, a0_7_xor: &KOF2000_ADDRESS_0_7_XOR,
};

fn cmc_pair(t: &CmcTables, c0: u8, c1: u8, hi: &[u8; 256], lo: &[u8; 256], t1: &[u8; 256], base: usize, invert: bool) -> (u8, u8) {
    let tmp = t1[(base & 0xff) ^ t.a0_7_xor[(base >> 8) & 0xff] as usize];
    let xor0 = (hi[(base >> 8) & 0xff] & 0xfe) | (tmp & 0x01);
    let xor1 = (tmp & 0xfe) | (lo[(base >> 8) & 0xff] & 0x01);
    if invert { (c1 ^ xor0, c0 ^ xor1) } else { (c0 ^ xor0, c1 ^ xor1) }
}

/// The sprite ROMs (C ROM byte order, before decode_sprites).
pub fn cmc_gfx_decrypt(rom: &mut [u8], t: &CmcTables, extra_xor: u32) {
    let size = rom.len();
    let n = size / 4;
    let mut buf = vec![0u8; size];
    for rpos in 0..n {
        let r = &rom[4 * rpos..4 * rpos + 4];
        let (b0, b3) = cmc_pair(t, r[0], r[3], t.type0_t03, t.type0_t12, t.type1_t03, rpos, (rpos >> 8) & 1 != 0);
        let inv = ((rpos >> 16) ^ t.a16_23_xor2[(rpos >> 8) & 0xff] as usize) & 1 != 0;
        let (b1, b2) = cmc_pair(t, r[1], r[2], t.type0_t12, t.type0_t03, t.type1_t12, rpos, inv);
        buf[4 * rpos..4 * rpos + 4].copy_from_slice(&[b0, b1, b2, b3]);
    }
    let words = n.next_power_of_two();
    for rpos in 0..n {
        let mut b = rpos ^ extra_xor as usize;
        b ^= (t.a8_15_xor1[(b >> 16) & 0xff] as usize) << 8;
        b ^= (t.a8_15_xor2[b & 0xff] as usize) << 8;
        b ^= (t.a16_23_xor1[b & 0xff] as usize) << 16;
        b ^= (t.a16_23_xor2[(b >> 8) & 0xff] as usize) << 16;
        b ^= t.a0_7_xor[(b >> 8) & 0xff] as usize;
        b = if size == 0x3000000 {
            // preisle2: 32 MB + 16 MB
            if rpos < 0x2000000 / 4 { b & (0x2000000 / 4 - 1) } else { 0x2000000 / 4 + (b & (0x1000000 / 4 - 1)) }
        } else if size == 0x6000000 {
            if rpos < 0x4000000 / 4 { b & (0x4000000 / 4 - 1) } else { 0x4000000 / 4 + (b & (0x1000000 / 4 - 1)) }
        } else {
            b & (words - 1)
        };
        let b = b.min(n - 1);
        rom[4 * rpos..4 * rpos + 4].copy_from_slice(&buf[4 * b..4 * b + 4]);
    }
}

/// The fix layer, from the end of the (decrypted) sprite ROMs.
pub fn sfix_decrypt(sprites: &[u8], fixed: &mut [u8]) {
    let n = fixed.len().min(sprites.len());
    let src = &sprites[sprites.len() - n..];
    for i in 0..n {
        fixed[i] = src[(i & !0x1f) + ((i & 7) << 2) + ((!i & 8) >> 2) + ((i & 0x10) >> 4)];
    }
}

fn m1_address_scramble(address: usize, key: u16) -> usize {
    const P1: [[u8; 16]; 8] = [
        [15, 14, 10, 7, 1, 2, 3, 8, 0, 12, 11, 13, 6, 9, 5, 4],
        [7, 1, 8, 11, 15, 9, 2, 3, 5, 13, 4, 14, 10, 0, 6, 12],
        [8, 6, 14, 3, 10, 7, 15, 1, 4, 0, 2, 5, 13, 11, 12, 9],
        [2, 8, 15, 9, 3, 4, 11, 7, 13, 6, 0, 10, 1, 12, 14, 5],
        [1, 13, 6, 15, 14, 3, 8, 10, 9, 4, 7, 12, 5, 2, 0, 11],
        [11, 15, 3, 4, 7, 0, 9, 2, 6, 14, 12, 1, 8, 5, 10, 13],
        [10, 5, 13, 8, 6, 15, 1, 14, 11, 9, 3, 0, 12, 7, 4, 2],
        [9, 3, 7, 0, 2, 12, 4, 11, 14, 10, 5, 8, 15, 13, 1, 6],
    ];
    let block = (address >> 16) & 7;
    let mut aux = (address & 0xffff) as u32;
    aux ^= bitswap(key as u32, &[12, 0, 2, 4, 8, 15, 7, 13, 10, 1, 3, 6, 11, 9, 14, 5]);
    let mut p: [u8; 16] = P1[block];
    p.reverse();
    aux = bitswap(aux, &p);
    aux ^= M1_ADDRESS_0_7_XOR[((aux >> 8) & 0xff) as usize] as u32;
    aux ^= (M1_ADDRESS_8_15_XOR[(aux & 0xff) as usize] as u32) << 8;
    aux = bitswap(aux, &[7, 15, 14, 6, 5, 13, 12, 4, 11, 3, 10, 2, 9, 1, 8, 0]);
    (block << 16) | aux as usize
}

/// The CMC50's M1: the key is the 16-bit sum of the first 64 KB. Returns the Z80's region
/// (first 64 KB, then the whole 512 KB for banking).
pub fn cmc50_m1_decrypt(crypt: &[u8]) -> Vec<u8> {
    let key = crypt[..0x10000].iter().fold(0u16, |s, &b| s.wrapping_add(b as u16));
    let plain: Vec<u8> = (0..0x80000).map(|i| crypt[m1_address_scramble(i, key)]).collect();
    let mut out = vec![0xFFu8; 0x90000];
    out[..0x10000].copy_from_slice(&plain[..0x10000]);
    out[0x10000..].copy_from_slice(&plain);
    out
}

// ---- P ROM helpers: the 68000's big-endian words ----

fn to_words(b: &[u8]) -> Vec<u16> { b.chunks_exact(2).map(|c| (c[0] as u16) << 8 | c[1] as u16).collect() }
fn from_words(b: &mut [u8], w: &[u16]) {
    for (c, &v) in b.chunks_exact_mut(2).zip(w) { c[0] = (v >> 8) as u8; c[1] = v as u8; }
}

// ---- SMA ----

struct SmaKey {
    data: [u8; 16],
    /// shuffle blocks of `block` bytes over the first `block_range` bytes of the bank area
    block: usize,
    block_bits: &'static [u8],
    block_range: usize,
    /// shuffle before moving the fixed part (KOF 99 / 2000) or after (the others)
    shuffle_first: bool,
    reloc_from: usize,
    reloc_bits: [u8; 19],
    bank_bits: [u8; 6],
    banks: &'static [u32; 64],
}

fn sma_key(s: Sma) -> SmaKey {
    match s {
        Sma::Kof99 => SmaKey {
            data: [13, 7, 3, 0, 9, 4, 5, 6, 1, 12, 8, 14, 10, 11, 2, 15], block: 0x800, block_bits: &[6, 2, 4, 9, 8, 3, 1, 7, 0, 5],
            block_range: 0x600000, shuffle_first: true, reloc_from: 0x700000,
            reloc_bits: [18, 11, 6, 14, 17, 16, 5, 8, 10, 12, 0, 4, 3, 2, 7, 9, 15, 13, 1],
            bank_bits: [5, 12, 10, 8, 6, 14], banks: &KOF99_BANKS,
        },
        Sma::Garou => SmaKey {
            data: [13, 12, 14, 10, 8, 2, 3, 1, 5, 9, 11, 4, 15, 0, 6, 7], block: 0x8000, block_bits: &[9, 4, 8, 3, 13, 6, 2, 7, 0, 12, 1, 11, 10, 5],
            block_range: 0x800000, shuffle_first: false, reloc_from: 0x710000,
            reloc_bits: [18, 4, 5, 16, 14, 7, 9, 6, 13, 17, 15, 3, 1, 2, 12, 11, 8, 10, 0],
            bank_bits: [12, 14, 6, 7, 9, 5], banks: &GAROU_BANKS,
        },
        Sma::Garouh => SmaKey {
            data: [14, 5, 1, 11, 7, 4, 10, 15, 3, 12, 8, 13, 0, 2, 9, 6], block: 0x8000, block_bits: &[12, 8, 1, 7, 11, 3, 13, 10, 6, 9, 5, 4, 0, 2],
            block_range: 0x800000, shuffle_first: false, reloc_from: 0x7f8000,
            reloc_bits: [18, 5, 16, 11, 2, 6, 7, 17, 3, 12, 8, 14, 4, 0, 9, 1, 10, 15, 13],
            bank_bits: [13, 11, 2, 14, 8, 4], banks: &GAROUH_BANKS,
        },
        Sma::Mslug3 => SmaKey {
            data: [4, 11, 14, 3, 1, 13, 0, 7, 2, 8, 12, 15, 10, 9, 5, 6], block: 0x10000, block_bits: &[2, 11, 0, 14, 6, 4, 13, 8, 9, 3, 10, 7, 5, 12, 1],
            block_range: 0x800000, shuffle_first: false, reloc_from: 0x5d0000,
            reloc_bits: [18, 15, 2, 1, 13, 3, 0, 9, 6, 16, 4, 11, 5, 7, 12, 17, 14, 10, 8],
            bank_bits: [9, 3, 6, 15, 12, 14], banks: &MSLUG3_BANKS,
        },
        Sma::Mslug3a => SmaKey {
            data: [2, 11, 12, 14, 9, 3, 1, 4, 13, 7, 6, 8, 10, 15, 0, 5], block: 0x10000, block_bits: &[12, 0, 11, 3, 4, 13, 6, 8, 14, 7, 5, 2, 10, 9, 1],
            block_range: 0x800000, shuffle_first: false, reloc_from: 0x5d0000,
            reloc_bits: [18, 1, 16, 14, 7, 17, 5, 8, 4, 15, 6, 3, 2, 0, 13, 10, 12, 9, 11],
            bank_bits: [11, 12, 6, 1, 3, 15], banks: &MSLUG3A_BANKS,
        },
        Sma::Kof2000 => SmaKey {
            data: [12, 8, 11, 3, 15, 14, 7, 0, 10, 13, 6, 5, 9, 2, 1, 4], block: 0x800, block_bits: &[4, 1, 3, 8, 6, 2, 7, 0, 9, 5],
            block_range: 0x63a000, shuffle_first: true, reloc_from: 0x73a000,
            reloc_bits: [18, 8, 4, 15, 13, 3, 14, 16, 2, 6, 17, 7, 12, 10, 0, 5, 11, 1, 9],
            bank_bits: [5, 10, 3, 7, 14, 15], banks: &KOF2000_BANKS,
        },
    }
}

/// The 68000 address of the 1 MB bank for an SMA bank write.
pub fn sma_bank_base(s: Sma, sel: u16) -> usize {
    let k = sma_key(s);
    0x100000 + k.banks[bitswap(sel as u32, &k.bank_bits) as usize] as usize
}

pub fn sma_decrypt_68k(prom: &mut [u8], s: Sma) {
    let k = sma_key(s);
    let mut w = to_words(prom);
    let bank = 0x100000 / 2;
    for v in &mut w[bank..bank + 0x400000] { *v = bitswap(*v as u32, &k.data) as u16; }
    let shuffle = |w: &mut Vec<u16>| {
        let bw = k.block / 2;
        let mut i = 0;
        while i < k.block_range / 2 {
            let buffer: Vec<u16> = w[bank + i..bank + i + bw].to_vec();
            for j in 0..bw { w[bank + i + j] = buffer[bitswap(j as u32, k.block_bits) as usize]; }
            i += bw;
        }
    };
    if k.shuffle_first { shuffle(&mut w); }
    for i in 0..0x0c0000 / 2 { w[i] = w[k.reloc_from / 2 + bitswap(i as u32, &k.reloc_bits) as usize]; }
    if !k.shuffle_first { shuffle(&mut w); }
    from_words(prom, &w);
}

// ---- KOF 98 ----

pub fn kof98_decrypt_68k(src: &mut [u8]) {
    const SEC: [usize; 8] = [0x000000, 0x100000, 0x000004, 0x100004, 0x10000a, 0x00000a, 0x10000e, 0x00000e];
    const POS: [usize; 4] = [0x000, 0x004, 0x00a, 0x00e];
    let dst = src[..0x200000].to_vec();
    let cp = |src: &mut [u8], to: usize, from: usize| { src[to] = dst[from]; src[to + 1] = dst[from + 1]; };
    let mut i = 0x800;
    while i < 0x100000 {
        let mut j = 0;
        while j < 0x100 {
            for k in (0..16).step_by(2) {
                cp(src, i + j + k, i + j + SEC[k / 2] + 0x100);
                cp(src, i + j + k + 0x100, i + j + SEC[k / 2]);
            }
            if (0x080000..0x0c0000).contains(&i) {
                for p in POS {
                    cp(src, i + j + p, i + j + p);
                    cp(src, i + j + p + 0x100, i + j + p + 0x100);
                }
            } else if i >= 0x0c0000 {
                for p in POS {
                    cp(src, i + j + p, i + j + p + 0x100);
                    cp(src, i + j + p + 0x100, i + j + p);
                }
            }
            j += 0x10;
        }
        cp(src, i, i);
        cp(src, i + 2, i + 0x100000);
        cp(src, i + 0x100, i + 0x100);
        cp(src, i + 0x102, i + 0x100100);
        i += 0x200;
    }
    src.copy_within(0x200000..0x600000, 0x100000);
}

// ---- KOF 2002 / Matrimelee / Samurai Shodown V: block swaps ----

pub fn k2k2_decrypt_68k(rom: &mut [u8], k: K2k2) {
    const K2002: [usize; 8] = [0x100000, 0x280000, 0x300000, 0x180000, 0x000000, 0x380000, 0x200000, 0x080000];
    const SS5: [usize; 16] = [0x000000, 0x080000, 0x700000, 0x680000, 0x500000, 0x180000, 0x200000, 0x480000,
        0x300000, 0x780000, 0x600000, 0x280000, 0x100000, 0x580000, 0x400000, 0x380000];
    const SS5SP: [usize; 16] = [0x000000, 0x080000, 0x500000, 0x480000, 0x600000, 0x580000, 0x700000, 0x280000,
        0x100000, 0x680000, 0x400000, 0x780000, 0x200000, 0x380000, 0x300000, 0x180000];
    let (base, sec): (usize, &[usize]) = match k {
        K2k2::Kof2002 | K2k2::Matrim => (0x100000, &K2002),
        K2k2::Samsho5 => (0, &SS5),
        K2k2::Samsh5sp => (0, &SS5SP),
    };
    let src = &mut rom[base..base + sec.len() * 0x80000];
    let dst = src.to_vec();
    for (i, &s) in sec.iter().enumerate() {
        src[i * 0x80000..(i + 1) * 0x80000].copy_from_slice(&dst[s..s + 0x80000]);
    }
}

// ---- PVC (MAME's code runs on little-endian words; done on a byte-swapped copy) ----

fn swap_pairs(b: &mut [u8]) { for c in b.chunks_exact_mut(2) { c.swap(0, 1); } }

struct PvcKey {
    xor1: [u8; 0x20],
    xor2: [u8; 0x20],
    /// KOF 2003: the extra 1 MB (P3) mixed with the bank area first
    p3: bool,
    word_bits: [u8; 16],
    first_bits: [u8; 8],
    second_xor: usize,
    second_bits: [u8; 8],
}

fn pvc_key(v: Pvc) -> PvcKey {
    const MS5_X1: [u8; 0x20] = [0xc2, 0x4b, 0x74, 0xfd, 0x0b, 0x34, 0xeb, 0xd7, 0x10, 0x6d, 0xf9, 0xce, 0x5d, 0xd5, 0x61, 0x29,
        0xf5, 0xbe, 0x0d, 0x82, 0x72, 0x45, 0x0f, 0x24, 0xb3, 0x34, 0x1b, 0x99, 0xea, 0x09, 0xf3, 0x03];
    const SVC_X1: [u8; 0x20] = [0x3b, 0x6a, 0xf7, 0xb7, 0xe8, 0xa9, 0x20, 0x99, 0x9f, 0x39, 0x34, 0x0c, 0xc3, 0x9a, 0xa5, 0xc8,
        0xb8, 0x18, 0xce, 0x56, 0x94, 0x44, 0xe3, 0x7a, 0xf7, 0xdd, 0x42, 0xf0, 0x18, 0x60, 0x92, 0x9f];
    const BITS_A: [u8; 16] = [15, 14, 13, 12, 10, 11, 8, 9, 6, 7, 4, 5, 3, 2, 1, 0];
    match v {
        Pvc::Mslug5 => PvcKey {
            xor1: MS5_X1,
            xor2: [0x36, 0x09, 0xb0, 0x64, 0x95, 0x0f, 0x90, 0x42, 0x6e, 0x0f, 0x30, 0xf6, 0xe5, 0x08, 0x30, 0x64,
                0x08, 0x04, 0x00, 0x2f, 0x72, 0x09, 0xa0, 0x13, 0xc9, 0x0b, 0xa0, 0x3e, 0xc2, 0x00, 0x40, 0x2b],
            p3: false, word_bits: BITS_A, first_bits: [7, 6, 5, 4, 1, 0, 3, 2], second_xor: 0x700, second_bits: [5, 4, 7, 6, 1, 0, 3, 2],
        },
        Pvc::Svc => PvcKey {
            xor1: SVC_X1,
            xor2: [0x69, 0x0b, 0x60, 0xd6, 0x4f, 0x01, 0x40, 0x1a, 0x9f, 0x0b, 0xf0, 0x75, 0x58, 0x0e, 0x60, 0xb4,
                0x14, 0x04, 0x20, 0xe4, 0xb9, 0x0d, 0x10, 0x89, 0xeb, 0x07, 0x30, 0x90, 0x50, 0x0e, 0x20, 0x26],
            p3: false, word_bits: BITS_A, first_bits: [7, 6, 5, 4, 2, 3, 0, 1], second_xor: 0xa00, second_bits: [4, 5, 6, 7, 1, 0, 3, 2],
        },
        Pvc::Kof2003 => PvcKey {
            xor1: SVC_X1,
            xor2: [0x2f, 0x02, 0x60, 0xbb, 0x77, 0x01, 0x30, 0x08, 0xd8, 0x01, 0xa0, 0xdf, 0x37, 0x0a, 0xf0, 0x65,
                0x28, 0x03, 0xd0, 0x23, 0xd3, 0x03, 0x70, 0x42, 0xbb, 0x06, 0xf0, 0x28, 0xba, 0x0f, 0xf0, 0x7a],
            p3: true, word_bits: [15, 14, 13, 12, 5, 4, 7, 6, 9, 8, 11, 10, 3, 2, 1, 0], first_bits: [7, 6, 5, 4, 0, 1, 2, 3],
            second_xor: 0x800, second_bits: [4, 5, 6, 7, 1, 0, 3, 2],
        },
        Pvc::Kof2003h => PvcKey {
            xor1: MS5_X1,
            xor2: [0x2b, 0x09, 0xd0, 0x7f, 0x51, 0x0b, 0x10, 0x4c, 0x5b, 0x07, 0x70, 0x9d, 0x3e, 0x0b, 0xb0, 0xb6,
                0x54, 0x09, 0xe0, 0xcc, 0x3d, 0x0d, 0x80, 0x99, 0x87, 0x03, 0x90, 0x82, 0xfe, 0x04, 0x20, 0x18],
            p3: true, word_bits: BITS_A, first_bits: [7, 6, 5, 4, 1, 0, 3, 2], second_xor: 0x400, second_bits: [6, 7, 4, 5, 0, 1, 2, 3],
        },
    }
}

pub fn pvc_decrypt_68k(prom: &mut [u8], v: Pvc) {
    let k = pvc_key(v);
    let size = if k.p3 { 0x900000 } else { 0x800000 };
    let rom = &mut prom[..size];
    swap_pairs(rom);
    if k.p3 {
        for i in 0..0x100000 { rom[0x800000 + i] ^= rom[0x100002 | i]; }
    }
    for i in 0..0x100000 { rom[i] ^= k.xor1[i % 0x20]; }
    for i in 0x100000..0x800000 { rom[i] ^= k.xor2[i % 0x20]; }
    for i in (0x100000..0x800000).step_by(4) {
        let w = rom[i + 1] as u32 | (rom[i + 2] as u32) << 8;
        let w = bitswap(w, &k.word_bits);
        rom[i + 1] = w as u8;
        rom[i + 2] = (w >> 8) as u8;
    }
    let first = |i: usize| (i & 0xf0) + bitswap((i & 0x0f) as u32, &k.first_bits) as usize;
    let second = |i: usize| (i & 0xf000ff) + ((i & 0x000f00) ^ k.second_xor) + ((bitswap(((i & 0x0ff000) >> 12) as u32, &k.second_bits) as usize) << 12);
    if !k.p3 {
        let buf = rom.to_vec();
        for i in 0..0x10 { let o = first(i); rom[i * 0x10000..(i + 1) * 0x10000].copy_from_slice(&buf[o * 0x10000..(o + 1) * 0x10000]); }
        for i in (0x100000..0x800000).step_by(0x100) { let o = second(i); rom[i..i + 0x100].copy_from_slice(&buf[o..o + 0x100]); }
        let buf = rom.to_vec();
        rom[0x100000..0x200000].copy_from_slice(&buf[0x700000..0x800000]);
        rom[0x200000..0x800000].copy_from_slice(&buf[0x100000..0x700000]);
    } else {
        let mut buf = vec![0u8; size];
        for i in 0..0x10 { let o = first(i); buf[i * 0x10000..(i + 1) * 0x10000].copy_from_slice(&rom[o * 0x10000..(o + 1) * 0x10000]); }
        for i in (0x100000..0x900000).step_by(0x100) { let o = second(i); buf[i..i + 0x100].copy_from_slice(&rom[o..o + 0x100]); }
        rom[..0x100000].copy_from_slice(&buf[..0x100000]);
        rom[0x100000..0x200000].copy_from_slice(&buf[0x800000..0x900000]);
        rom[0x200000..0x900000].copy_from_slice(&buf[0x100000..0x800000]);
    }
    swap_pairs(rom);
}

// ---- NEO-PCM2 (V ROMs) ----

pub fn pcm2_decrypt(rom: &mut [u8], value: usize) {
    let half = value / 2;
    let quarter = value / 4;
    let mut i = 0;
    let words = rom.len() / 2;
    while i + half <= words {
        let buf: Vec<[u8; 2]> = (0..half).map(|j| [rom[2 * (i + j)], rom[2 * (i + j) + 1]]).collect();
        for j in 0..half {
            let s = buf[j ^ quarter];
            rom[2 * (i + j)] = s[0];
            rom[2 * (i + j) + 1] = s[1];
        }
        i += half;
    }
}

pub fn pcm2_swap(rom: &mut [u8], value: usize) {
    const ADDRS: [[usize; 2]; 7] = [[0x000000, 0xa5000], [0xffce20, 0x01000], [0xfe2cf6, 0x4e001], [0xffac28, 0xc2000],
        [0xfeb2c0, 0x0a000], [0xff14ea, 0xa7001], [0xffb440, 0x02000]];
    const XOR: [[u8; 8]; 7] = [
        [0xf9, 0xe0, 0x5d, 0xf3, 0xea, 0x92, 0xbe, 0xef], [0xc4, 0x83, 0xa8, 0x5f, 0x21, 0x27, 0x64, 0xaf],
        [0xc3, 0xfd, 0x81, 0xac, 0x6d, 0xe7, 0xbf, 0x9e], [0xc3, 0xfd, 0x81, 0xac, 0x6d, 0xe7, 0xbf, 0x9e],
        [0xcb, 0x29, 0x7d, 0x43, 0xd2, 0x3a, 0xc2, 0xb4], [0x4b, 0xa4, 0x63, 0x46, 0xf0, 0x91, 0xea, 0x62],
        [0x4b, 0xa4, 0x63, 0x46, 0xf0, 0x91, 0xea, 0x62]];
    let buf = rom[..0x1000000].to_vec();
    for i in 0..0x1000000usize {
        // address bits 0 and 16 swapped
        let mut j = (i & !0x10001) | (i & 1) << 16 | (i >> 16) & 1;
        j ^= ADDRS[value][1];
        let d = (i + ADDRS[value][0]) & 0xffffff;
        rom[j] = buf[d] ^ XOR[value][j & 7];
    }
}

// ---- Super Bubble Pop ----

fn sbp_patch(rom: &mut [u8]) {
    // (MAME: the game clears its overlay text right after writing it; and the inputs)
    for a in [0x2a6f8, 0x2a6fa, 0x2a6fc] { rom[a] = 0x4e; rom[a + 1] = 0x71; }
    // rom[0x3ff2d/2] as a word: the word at 0x3ff2c
    rom[0x3ff2c] = 0x70;
    rom[0x3ff2d] = 0x01;
}

// ---- what the 68000 sees ----

/// PRO-CT0 / SNK-9201 (ALPHA-8921) in Fatal Fury 2. After MAME machine/alpha_8921.cpp.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Alpha8921 {
    sr: u32,
}

impl Alpha8921 {
    /// a write: the address lines set LOAD / H, C is the data and more address lines
    fn clock(&mut self, load: bool, h: bool, c: u32) {
        let f = |v: u32, at: u32| (v >> at) & 0x3f;
        let sr = self.sr;
        self.sr = if load {
            c
        } else if h {
            f(sr, 24) << 26 | f(sr, 16) << 18 | f(sr, 8) << 10 | f(sr, 0) << 2
        } else {
            f(sr, 26) << 24 | f(sr, 18) << 16 | f(sr, 10) << 8 | f(sr, 2)
        };
    }

    fn outputs(&self, even: bool, h: bool) -> (u8, u8) {
        let sr = self.sr;
        let (mut gad, mut gbd) = if h {
            (bitswap(sr, &[31, 23, 15, 7]) as u8, bitswap(sr, &[30, 22, 14, 6]) as u8)
        } else {
            (bitswap(sr, &[24, 16, 8, 0]) as u8, bitswap(sr, &[25, 17, 9, 1]) as u8)
        };
        if even { std::mem::swap(&mut gad, &mut gbd); }
        (gad, gbd)
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Prot {
    #[serde(skip)]
    pub live: Live,
    /// SMA random numbers
    pub rng: u16,
    pub kof98_state: u8,
    pub mslugx_command: u16,
    pub mslugx_counter: u32,
    pub ct0: Alpha8921,
    /// PVC cartridge RAM (2FE000-2FFFFF) or Jockey GP's RAM, as words
    pub ram: Vec<u16>,
}

impl Prot {
    pub fn new(live: Live) -> Self {
        let mut p = Prot { live, ..Default::default() };
        p.reset();
        p
    }

    pub fn reset(&mut self) {
        self.rng = 0x2345;
        self.kof98_state = 0;
        self.mslugx_command = 0;
        self.mslugx_counter = 0;
        self.ct0 = Alpha8921::default();
        let words = match self.live { Live::Pvc => 0x1000, Live::Ram => 0x1000, _ => 0 };
        if self.ram.len() != words { self.ram = vec![0; words]; }
        if self.live == Live::Pvc { self.ram.fill(0); }
    }

    pub fn sma_random(&mut self) -> u16 {
        let old = self.rng;
        let r = self.rng;
        let bit = ((r >> 2) ^ (r >> 3) ^ (r >> 5) ^ (r >> 6) ^ (r >> 7) ^ (r >> 11) ^ (r >> 12) ^ (r >> 15)) & 1;
        self.rng = r << 1 | bit;
        old
    }

    /// Fatal Fury 2 read at word offset `o` from 200000
    pub fn fatfury2_read(&self, o: u32) -> u16 {
        let (gad, gbd) = self.ct0.outputs(o & 2 != 0, o & 4 != 0);
        let gad = gad as u16;
        let gbd = gbd as u16;
        (gbd & 3) << 6 | (gbd >> 2 & 3) << 4 | (gad & 3) << 2 | (gad >> 2 & 3)
    }

    pub fn fatfury2_write(&mut self, o: u32, data: u16) {
        const SW: [u8; 16] = [15, 11, 14, 10, 13, 9, 12, 8, 7, 3, 6, 2, 5, 1, 4, 0];
        let hi = bitswap((o >> 3) & 0xffff, &SW);
        let lo = bitswap(data as u32, &SW);
        self.ct0.clock(o & 1 != 0, o & 4 != 0, hi << 16 | lo);
    }

    pub fn kof98_write(&mut self, data: u16) {
        match data {
            0x0090 => self.kof98_state = 1,
            0x00f0 => self.kof98_state = 2,
            _ => {}
        }
    }

    /// KOF 98's overlay on 000100 / 000102; None = the ROM
    pub fn kof98_read(&self, a: u32) -> Option<u16> {
        match (self.kof98_state, a & 2 != 0) {
            (1, false) => Some(0x00c2),
            (1, true) => Some(0x00fd),
            (2, false) => Some(0x4e45),
            (2, true) => Some(0x4f2d),
            _ => None,
        }
    }

    pub fn mslugx_write(&mut self, o: u32, data: u16) {
        match o {
            0 => self.mslugx_command = 0,
            1 | 2 => self.mslugx_command |= data,
            5 => { self.mslugx_counter = 0; self.mslugx_command = 0; }
            _ => {}
        }
    }

    pub fn pvc_write(&mut self, o: usize, data: u16, mask: u16) {
        let r = &mut self.ram;
        r[o] = (r[o] & !mask) | (data & mask);
        if o == 0xff0 {
            let pen = r[0xff0];
            let b = ((pen & 0x000f) << 1) | ((pen & 0x1000) >> 12);
            let g = ((pen & 0x00f0) >> 3) | ((pen & 0x2000) >> 13);
            let rr = ((pen & 0x0f00) >> 7) | ((pen & 0x4000) >> 14);
            let s = (pen & 0x8000) >> 15;
            r[0xff1] = (g << 8) | b;
            r[0xff2] = (s << 8) | rr;
        } else if o == 0xff4 || o == 0xff5 {
            let gb = r[0xff4];
            let sr = r[0xff5];
            r[0xff6] = ((gb & 0x001e) >> 1) | ((gb & 0x1e00) >> 5) | ((sr & 0x001e) << 7) | ((gb & 0x0001) << 12)
                | ((gb & 0x0100) << 5) | ((sr & 0x0001) << 14) | ((sr & 0x0100) << 7);
        }
    }

    /// The PVC's bank (after a write at or above 2FFFF0)
    pub fn pvc_bank_base(&mut self) -> usize {
        let r = &mut self.ram;
        let bank = ((r[0xff8] >> 8) as u32 | (r[0xff9] as u32) << 8) as usize;
        r[0xff8] = (r[0xff8] & 0xfe00) | 0x00a0;
        r[0xff9] &= 0x7fff;
        bank + 0x100000
    }
}

/// The SMA's registers: (bank write, random number reads)
pub fn sma_ports(s: Sma) -> (u32, &'static [u32]) {
    match s {
        Sma::Kof99 => (0x2ffff0, &[0x2ffff8, 0x2ffffa]),
        Sma::Garou | Sma::Garouh => (0x2fffc0, &[0x2fffcc, 0x2ffff0]),
        Sma::Mslug3 | Sma::Mslug3a => (0x2fffe4, &[]),
        Sma::Kof2000 => (0x2fffec, &[0x2fffd8, 0x2fffda]),
    }
}
