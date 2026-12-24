//! Neo Geo LSPC video: 381 sprites of 16-pixel-wide strips (up to 32 tiles tall, zoomed by
//! the LO ROM table, chained into wide objects), the 40x32 fix layer on top, 2 palette
//! banks of 4096 colours (16-bit, with a "dark" bit and the screen shadow). After MAME
//! snk/neogeo_spr.cpp and neogeo_v.cpp (BSD-3-Clause, Bryan McPhail, Ernesto Corvi,
//! Andrew Prime, Zsolt Vasvari).
//!
//! VRAM (16-bit words): 0000-6FFF sprite tile maps (64 words a sprite: tile, attributes x
//! 32), 7000-74FF fix map (column-major, 32 words a column), 8000 zoom (SCB2), 8200 Y /
//! height / chain (SCB3), 8400 X (SCB4). Lines are drawn one at a time (`render_line`),
//! each with the VRAM as it stands then, so raster effects come out.

use super::ng_prot::FixBank;
use serde::{Deserialize, Serialize};

/// Visible area: 320 x 224 (screen lines 16-239)
pub const SCREEN_W: usize = 320;
pub const SCREEN_H: usize = 224;
pub const FIRST_LINE: u32 = 16;
const VRAM_WORDS: usize = 0x8800;
const MAX_SPRITES: u16 = 381;
const MAX_PER_LINE: usize = 96;
/// horizontal zoom: which of the 16 pixels are drawn (bit 15 first)
const ZOOM_X: [u16; 16] = [
    0x0080, 0x0880, 0x0888, 0x2888, 0x288a, 0x2a8a, 0x2aaa, 0xaaaa,
    0xaaea, 0xbaea, 0xbaeb, 0xbbeb, 0xbbef, 0xfbef, 0xfbff, 0xffff,
];

/// The graphics ROMs (not part of the save state)
#[derive(Default)]
pub struct NgGfx {
    /// C ROMs as 4-bit pixels, two a byte (low nibble first), 256 a tile (`decode_sprites`)
    pub sprites: Vec<u8>,
    /// pixel address mask (the C ROM size, rounded up to a power of 2)
    pub sprite_mask: u32,
    pub fixed: Vec<u8>,
    pub fixed_bios: Vec<u8>,
    pub zoomy: Vec<u8>,
    /// how a fix ROM over 128 KB is banked
    pub fix_bank: super::ng_prot::FixBank,
}

/// The C ROMs (planar, interleaved as MAME loads them) as 4-bit pixels, two a byte, so a
/// pixel's address is tile << 8 | row << 4 | column (MAME neosprite_optimized_device).
pub fn decode_sprites(src: &[u8]) -> (Vec<u8>, u32) {
    let mut mask: u32 = 0xFFFF_FFFF;
    let len2 = (src.len() as u64 * 2).max(1);
    let mut bit: u64 = 0x8000_0000;
    while bit != 0 {
        if (len2 - 1) & bit != 0 { break; }
        mask >>= 1;
        bit >>= 1;
    }
    let mut out = vec![0u8; src.len()];
    for (t, tile) in src.chunks(0x80).enumerate() {
        if tile.len() < 0x80 { break; }
        let base = t * 0x80;
        for y in 0..16usize {
            let mut px = [0u8; 16];
            for x in 0..8 {
                let pick = |o: usize| (tile[o | y << 2] >> x) & 1;
                px[x] = pick(0x43) << 3 | pick(0x41) << 2 | pick(0x42) << 1 | pick(0x40);
                px[8 + x] = pick(0x03) << 3 | pick(0x01) << 2 | pick(0x02) << 1 | pick(0x00);
            }
            for k in 0..8 { out[base + y * 8 + k] = px[2 * k] | px[2 * k + 1] << 4; }
        }
    }
    (out, mask)
}

fn rgb_tables() -> [[u8; 4]; 32] {
    // 5 resistors per gun (bit 0 the largest); dark adds an 8.2k pulldown, the shadow 150R
    const R: [f64; 5] = [3900.0, 2200.0, 1000.0, 470.0, 220.0];
    let g: f64 = R.iter().map(|r| 1.0 / r).sum();
    let pull = [0.0, 1.0 / 8200.0, 1.0 / 150.0, 1.0 / 8200.0 + 1.0 / 150.0];
    let mut t = [[0u8; 4]; 32];
    for (i, row) in t.iter_mut().enumerate() {
        for (k, p) in pull.iter().enumerate() {
            let on: f64 = (0..5).filter(|b| i >> b & 1 != 0).map(|b| 1.0 / R[b]).sum();
            row[k] = (255.0 * on / (g + p) + 0.5).min(255.0) as u8;
        }
    }
    t
}

#[derive(Serialize, Deserialize)]
pub struct NgVideo {
    vram: Vec<u16>,
    vram_offset: u16,
    read_buffer: u16,
    modulo: u16,
    pub anim_speed: u8,
    pub anim_disabled: bool,
    pub anim_counter: u8,
    anim_frames: u8,
    palette: Vec<u16>,
    pub pal_bank: bool,
    pub shadow: bool,
    /// the cartridge's fix ROM (else the BIOS's SFIX)
    pub fix_cart: bool,
    #[serde(skip)]
    rgba: Vec<[u8; 4]>,
    #[serde(skip)]
    tables: Vec<[u8; 4]>,
    #[serde(skip)]
    pub framebuffer: Vec<u8>,
}

impl NgVideo {
    pub fn new() -> Self {
        let mut v = Self {
            vram: vec![0; VRAM_WORDS], vram_offset: 0, read_buffer: 0, modulo: 0,
            anim_speed: 0, anim_disabled: false, anim_counter: 0, anim_frames: 0,
            palette: vec![0; 0x2000], pal_bank: false, shadow: false, fix_cart: false,
            rgba: Vec::new(), tables: Vec::new(), framebuffer: vec![0; SCREEN_W * SCREEN_H * 4],
        };
        v.rebuild();
        v
    }

    /// The colour lookups (after a state load).
    pub fn rebuild(&mut self) {
        self.tables = rgb_tables().to_vec();
        self.rgba = vec![[0, 0, 0, 255]; 0x4000];
        for i in 0..0x2000 { self.set_rgba(i); }
        if self.framebuffer.len() != SCREEN_W * SCREEN_H * 4 { self.framebuffer = vec![0; SCREEN_W * SCREEN_H * 4]; }
    }

    /// Keep what isn't saved (lookups, picture) from the running video.
    pub fn keep_static(&mut self, old: &mut NgVideo) {
        self.framebuffer = std::mem::take(&mut old.framebuffer);
        self.rebuild();
    }

    fn set_rgba(&mut self, i: usize) {
        let d = self.palette[i];
        let dark = (d >> 15) as usize;
        let r = ((d >> 14) & 1 | (d >> 7) & 0x1E) as usize;
        let g = ((d >> 13) & 1 | (d >> 3) & 0x1E) as usize;
        let b = ((d >> 12) & 1 | (d << 1) & 0x1E) as usize;
        let t = &self.tables;
        self.rgba[i] = [t[r][dark], t[g][dark], t[b][dark], 255];
        self.rgba[i + 0x2000] = [t[r][dark + 2], t[g][dark + 2], t[b][dark + 2], 255];
    }

    pub fn palette_read(&self, i: usize) -> u16 { self.palette[self.bank_base() + (i & 0xFFF)] }

    pub fn palette_write(&mut self, i: usize, v: u16, mask: u16) {
        let i = self.bank_base() + (i & 0xFFF);
        self.palette[i] = (self.palette[i] & !mask) | (v & mask);
        self.set_rgba(i);
    }

    fn bank_base(&self) -> usize { if self.pal_bank { 0x1000 } else { 0 } }

    // ---- LSPC registers (3C0000-3C000F)

    pub fn set_offset(&mut self, v: u16) {
        self.vram_offset = if v & 0x8000 != 0 { v & 0x87FF } else { v };
        self.read_buffer = self.vram[self.vram_offset as usize];
    }
    pub fn data(&self) -> u16 { self.read_buffer }
    pub fn set_data(&mut self, v: u16) {
        self.vram[self.vram_offset as usize] = v;
        // the address steps by the modulo; bit 15 stays
        let o = (self.vram_offset & 0x8000) | (self.vram_offset.wrapping_add(self.modulo) & 0x7FFF);
        self.set_offset(o);
    }
    pub fn modulo(&self) -> u16 { self.modulo }
    pub fn set_modulo(&mut self, v: u16) { self.modulo = v; }

    /// Once a frame at the start of vertical sync: the auto-animation counter
    pub fn anim_tick(&mut self) {
        if self.anim_frames == 0 {
            self.anim_frames = self.anim_speed;
            self.anim_counter = self.anim_counter.wrapping_add(1);
        } else {
            self.anim_frames -= 1;
        }
    }

    #[cfg(test)]
    pub fn vram_word(&self, a: usize) -> u16 { self.vram[a] }
    #[cfg(test)]
    pub fn set_vram(&mut self, a: usize, v: u16) { self.vram[a] = v; }

    fn on_line(line: i32, y: i32, rows: i32) -> bool {
        rows == 0 || rows >= 0x20 || ((line - y) & 0x1FF) < rows * 0x10
    }

    /// Draw screen line `line` (16-239) into the framebuffer.
    pub fn render_line(&mut self, line: u32, gfx: &NgGfx) {
        if !(FIRST_LINE..FIRST_LINE + SCREEN_H as u32).contains(&line) { return; }
        let pen_base = self.bank_base() + if self.shadow { 0x2000 } else { 0 };
        // 384 + one strip of slack; indices are colour numbers (0 = background)
        let mut buf = [0u16; 400];
        let bg = 0xFFF;
        buf.iter_mut().for_each(|p| *p = bg);
        let l = line as i32;
        self.draw_sprites(l, gfx, &mut buf);
        self.draw_fix(l, gfx, &mut buf);
        let row = (line - FIRST_LINE) as usize * SCREEN_W * 4;
        for x in 0..SCREEN_W {
            let c = self.rgba[pen_base + buf[x] as usize];
            self.framebuffer[row + x * 4..row + x * 4 + 4].copy_from_slice(&c);
        }
    }

    fn draw_sprites(&self, line: i32, gfx: &NgGfx, buf: &mut [u16; 400]) {
        let v = &self.vram;
        // the sprites on this line, in order (MAME parse_sprites)
        let mut list = [0u16; MAX_PER_LINE + 1];
        let mut n = 0;
        let (mut y, mut rows) = (0i32, 0i32);
        for s in 0..MAX_SPRITES {
            let yc = v[0x8200 | s as usize];
            if yc & 0x40 == 0 {
                y = 0x200 - (yc >> 7) as i32;
                rows = (yc & 0x3F) as i32;
            }
            if rows == 0 || !Self::on_line(line, y, rows) { continue; }
            list[n] = s;
            n += 1;
            if n == MAX_PER_LINE { break; }
        }
        // the hardware goes on drawing sprite 0 after the last one; one extra, as MAME
        let last = if n < MAX_PER_LINE { n } else { MAX_PER_LINE - 1 };
        let (mut x, mut zoom_x, mut zoom_y) = (0i32, 0i32, 0i32);
        y = 0;
        rows = 0;
        for &num in &list[..=last] {
            let num = num as usize & 0x1FF;
            let yc = v[0x8200 | num];
            let zc = v[0x8000 | num];
            if yc & 0x40 != 0 {
                x = (x + zoom_x + 1) & 0x1FF;
                zoom_x = ((zc >> 8) & 0x0F) as i32;
            } else {
                y = 0x200 - (yc >> 7) as i32;
                x = (v[0x8400 | num] >> 7) as i32;
                zoom_y = (zc & 0xFF) as i32;
                zoom_x = ((zc >> 8) & 0x0F) as i32;
                rows = (yc & 0x3F) as i32;
            }
            if (0x140..=0x1F0).contains(&x) { continue; }
            if !Self::on_line(line, y, rows) { continue; }
            let sprite_line = (line - y) & 0x1FF;
            let mut zoom_line = sprite_line & 0xFF;
            let mut invert = sprite_line & 0x100 != 0;
            if invert { zoom_line ^= 0xFF; }
            if rows > 0x20 {
                zoom_line %= (zoom_y + 1) << 1;
                if zoom_line > zoom_y {
                    zoom_line = ((zoom_y + 1) << 1) - 1 - zoom_line;
                    invert = !invert;
                }
            }
            let yt = gfx.zoomy.get(((zoom_y << 8) | zoom_line) as usize).copied().unwrap_or(0);
            let (mut sy, mut tile) = ((yt & 0x0F) as u32, (yt >> 4) as usize);
            if invert { sy ^= 0x0F; tile ^= 0x1F; }
            let a = (num << 6) | (tile << 1);
            let attr = v[a + 1];
            let mut code = ((attr as u32) << 12 & 0xF0000) | v[a] as u32;
            if !self.anim_disabled {
                if attr & 0x08 != 0 { code = (code & !7) | (self.anim_counter & 7) as u32; }
                else if attr & 0x04 != 0 { code = (code & !3) | (self.anim_counter & 3) as u32; }
            }
            if attr & 0x02 != 0 { sy ^= 0x0F; }
            let mut zt = ZOOM_X[zoom_x as usize];
            let mut addr = ((code << 8) | (sy << 4)) & gfx.sprite_mask;
            let pal = ((attr >> 8) as u16) << 4;
            let inc: i32 = if attr & 0x01 != 0 { addr += 0x0F; -1 } else { 1 };
            let mut px = x;
            for _ in 0..16 {
                if zt & 0x8000 != 0 {
                    // (x 0x1F1-0x1FF wraps to the left edge)
                    let dx = if x > 0x1F0 { px - 0x200 } else { px };
                    if (0..400).contains(&dx) {
                        let p = (addr >> 1) as usize;
                        let b = gfx.sprites.get(p).copied().unwrap_or(0);
                        let c = if addr & 1 == 0 { b & 0x0F } else { b >> 4 };
                        if c != 0 { buf[dx as usize] = pal | c as u16; }
                    }
                    px += 1;
                }
                zt <<= 1;
                if zt == 0 { break; }
                addr = (addr as i32 + inc) as u32;
            }
        }
    }

    fn draw_fix(&self, line: i32, gfx: &NgGfx, buf: &mut [u16; 400]) {
        let rom = if self.fix_cart && !gfx.fixed.is_empty() { &gfx.fixed } else { &gfx.fixed_bios };
        if rom.is_empty() { return; }
        let mask = rom.len().next_power_of_two() - 1;
        // (thanks to Mr K for the bank info, says MAME)
        let banked = self.fix_cart && !gfx.fixed.is_empty() && mask > 0x1FFFF;
        let row = line as usize >> 3;
        let mut garou_bank = 0usize;
        if banked && gfx.fix_bank == FixBank::Garou {
            // a bank per tile row, from 7500 / 7580 (two VRAM words a row; a marker word
            // takes the place of two rows)
            let mut banks = [0usize; 34];
            let (mut k, mut y, mut b) = (0usize, 0usize, 0usize);
            while y < 32 {
                if self.vram[0x7500 + k] == 0x0200 && self.vram[0x7580 + k] & 0xFF00 == 0xFF00 {
                    b = (self.vram[0x7580 + k] & 3) as usize;
                    banks[y] = b;
                    y += 1;
                }
                banks[y] = b;
                y += 1;
                k += 2;
            }
            garou_bank = banks[row.wrapping_sub(2) & 31] ^ 3;
        }
        for col in 0..40usize {
            let e = self.vram[0x7000 | (col << 5) | row];
            let mut code = (e & 0x0FFF) as usize;
            if banked {
                match gfx.fix_bank {
                    FixBank::Std => {}
                    FixBank::Garou => code += 0x1000 * garou_bank,
                    FixBank::Kof2000 => {
                        let w = self.vram[0x7500 + (row.wrapping_sub(1) & 31) + 32 * (col / 6)];
                        code += 0x1000 * (((w >> ((5 - (col % 6)) * 2)) & 3) as usize ^ 3);
                    }
                }
            }
            let pal = (e >> 12) << 4;
            let off = (code << 5) | (line as usize & 7);
            for (k, &o) in [0x10usize, 0x18, 0x00, 0x08].iter().enumerate() {
                let d = rom.get((off + o) & mask).copied().unwrap_or(0);
                let x = col * 8 + k * 2;
                if d & 0x0F != 0 { buf[x] = pal | (d & 0x0F) as u16; }
                if d & 0xF0 != 0 { buf[x + 1] = pal | (d >> 4) as u16; }
            }
        }
    }
}
