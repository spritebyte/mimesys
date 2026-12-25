//! CRC-32 and SHA-1, streamed, to check a whole decoded disc against its dump's hashes
//! (the `gc_disc_hash` tool test).

pub struct Crc32 { table: [u32; 256], v: u32 }

impl Crc32 {
    pub fn new() -> Self {
        let mut table = [0u32; 256];
        for (i, t) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            *t = c;
        }
        Crc32 { table, v: !0 }
    }
    pub fn update(&mut self, data: &[u8]) {
        for &b in data { self.v = self.table[((self.v ^ b as u32) & 0xFF) as usize] ^ (self.v >> 8); }
    }
    pub fn finish(&self) -> u32 { !self.v }
}

pub struct Sha1 { h: [u32; 5], block: [u8; 64], used: usize, len: u64 }

impl Sha1 {
    pub fn new() -> Self {
        Sha1 { h: [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0], block: [0; 64], used: 0, len: 0 }
    }

    fn compress(h: &mut [u32; 5], b: &[u8; 64]) {
        let mut w = [0u32; 80];
        for i in 0..16 { w[i] = u32::from_be_bytes(b[4 * i..4 * i + 4].try_into().unwrap()); }
        for i in 16..80 { w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1); }
        let [mut a, mut bb, mut c, mut d, mut e] = *h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((bb & c) | (!bb & d), 0x5A82_7999),
                1 => (bb ^ c ^ d, 0x6ED9_EBA1),
                2 => ((bb & c) | (bb & d) | (c & d), 0x8F1B_BCDC),
                _ => (bb ^ c ^ d, 0xCA62_C1D6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d; d = c; c = bb.rotate_left(30); bb = a; a = t;
        }
        for (x, y) in h.iter_mut().zip([a, bb, c, d, e]) { *x = x.wrapping_add(y); }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        while !data.is_empty() {
            let n = (64 - self.used).min(data.len());
            self.block[self.used..self.used + n].copy_from_slice(&data[..n]);
            self.used += n;
            data = &data[n..];
            if self.used == 64 { Self::compress(&mut self.h, &self.block); self.used = 0; }
        }
    }

    /// the digest in hex
    pub fn finish(mut self) -> String {
        let bits = self.len * 8;
        self.update(&[0x80]);
        while self.used != 56 { self.update(&[0]); }
        self.update(&bits.to_be_bytes());
        self.h.iter().map(|x| format!("{x:08x}")).collect()
    }
}
