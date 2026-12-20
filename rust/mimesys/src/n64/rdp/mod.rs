//! Reality Display Processor (RDP): DPC command interface (RDRAM & XBUS) and
//! software LLE rasterizer (Fill/Copy/1-Cycle/2-Cycle, TMEM, Z-buffer, Combiner, Blender).

pub mod combiner;
pub mod tmem;

use serde::{Deserialize, Serialize};
use crate::n64::mi::{Mi, MI_INTR_DP};
use combiner::{blend_pixel, combine_color, decode_z16, encode_z16, CombineInputs};
use tmem::{decode_rgba16, encode_rgba16, Rgba, Tmem};

#[derive(Clone, Serialize, Deserialize)]
pub struct Rdp {
    // DPC registers (0x0410_0000..=0x0410_001F)
    pub dpc_start: u32,
    pub dpc_end: u32,
    pub dpc_current: u32,
    pub dpc_status: u32,
    pub dpc_clock: u32,
    pub dpc_buf_busy: u32,
    pub dpc_pipe_busy: u32,
    pub dpc_tmem: u32,

    // In-progress RDP command accumulator
    cmd_buf: Vec<u64>,

    // Framebuffer / Depth / Texture image descriptors
    pub ci_format: u8,
    pub ci_size: u8,
    pub ci_width: u32,
    pub ci_addr: u32,
    pub zi_addr: u32,
    pub ti_format: u8,
    pub ti_size: u8,
    pub ti_width: u32,
    pub ti_addr: u32,

    // Scissor box (10.2 fixed-point)
    pub sc_xh: i32,
    pub sc_yh: i32,
    pub sc_xl: i32,
    pub sc_yl: i32,

    // Render state
    pub other_modes: u64,
    pub combine_mode: u64,
    pub fill_color: u32,
    pub fog_color: u32,
    pub blend_color: u32,
    pub prim_color: u32,
    pub prim_lod_frac: u8,
    pub env_color: u32,
    pub prim_z: u16,
    pub prim_dz: u16,

    pub tmem: Tmem,
    rng: u32,

    #[serde(skip)]
    pub sync_full_count: u32,
    #[serde(skip)]
    pub tri_count: u64,
    #[serde(skip)]
    pub rect_count: u64,
}

impl Default for Rdp {
    fn default() -> Self {
        Self::new()
    }
}

impl Rdp {
    pub fn new() -> Self {
        Self {
            dpc_start: 0,
            dpc_end: 0,
            dpc_current: 0,
            dpc_status: 0,
            dpc_clock: 0,
            dpc_buf_busy: 0,
            dpc_pipe_busy: 0,
            dpc_tmem: 0,
            cmd_buf: Vec::with_capacity(24),
            ci_format: 0,
            ci_size: 2,
            ci_width: 320,
            ci_addr: 0,
            zi_addr: 0,
            ti_format: 0,
            ti_size: 2,
            ti_width: 320,
            ti_addr: 0,
            sc_xh: 0,
            sc_yh: 0,
            sc_xl: 320 << 2,
            sc_yl: 240 << 2,
            other_modes: 0,
            combine_mode: 0,
            fill_color: 0,
            fog_color: 0,
            blend_color: 0,
            prim_color: 0,
            prim_lod_frac: 0,
            env_color: 0,
            prim_z: 0,
            prim_dz: 0,
            tmem: Tmem::new(),
            rng: 0x1234_5678,
            sync_full_count: 0,
            tri_count: 0,
            rect_count: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn read_dpc_reg(&self, reg: u32) -> u32 {
        match reg & 7 {
            0 => self.dpc_start,
            1 => self.dpc_end,
            2 => self.dpc_current,
            3 => self.dpc_status,
            4 => self.dpc_clock,
            5 => self.dpc_buf_busy,
            6 => self.dpc_pipe_busy,
            _ => self.dpc_tmem,
        }
    }

    pub fn write_dpc_reg(&mut self, reg: u32, val: u32, rdram: &mut [u8], dmem: &[u8], mi: &mut Mi) {
        match reg & 7 {
            0 => {
                // DPC_START
                self.dpc_start = val & 0x00FF_FFF8;
                if (self.dpc_status & 0x0002) == 0 {
                    self.dpc_current = self.dpc_start;
                    self.cmd_buf.clear();
                }
            }
            1 => {
                // DPC_END -> execute buffered RDP commands
                self.dpc_end = val & 0x00FF_FFF8;
                self.process_commands(rdram, dmem, mi);
            }
            3 => {
                // DPC_STATUS paired clear/set bits
                if (val & (1 << 0)) != 0 { self.dpc_status &= !0x01; } // CLR XBUS
                if (val & (1 << 1)) != 0 { self.dpc_status |= 0x01; }  // SET XBUS
                if (val & (1 << 2)) != 0 { self.dpc_status &= !0x02; } // CLR FREEZE
                if (val & (1 << 3)) != 0 { self.dpc_status |= 0x02; }  // SET FREEZE
                if (val & (1 << 4)) != 0 { self.dpc_status &= !0x04; } // CLR FLUSH
                if (val & (1 << 5)) != 0 { self.dpc_status |= 0x04; }  // SET FLUSH
                if (val & (1 << 6)) != 0 { self.dpc_tmem = 0; }
                if (val & (1 << 7)) != 0 { self.dpc_pipe_busy = 0; }
                if (val & (1 << 8)) != 0 { self.dpc_buf_busy = 0; }
                if (val & (1 << 9)) != 0 { self.dpc_clock = 0; }
                if (self.dpc_status & 0x02) == 0 && self.dpc_current < self.dpc_end {
                    self.process_commands(rdram, dmem, mi);
                }
            }
            _ => {}
        }
    }

    fn cmd_words(op: u8) -> usize {
        match op {
            0x08 => 4,
            0x09 => 6,
            0x0A | 0x0C => 12,
            0x0B | 0x0D => 14,
            0x0E => 20,
            0x0F => 22,
            0x24 | 0x25 => 2,
            _ => 1,
        }
    }

    fn process_commands(&mut self, rdram: &mut [u8], dmem: &[u8], mi: &mut Mi) {
        if (self.dpc_status & 0x02) != 0 {
            return; // Frozen
        }
        let xbus = (self.dpc_status & 0x01) != 0;
        let mut guard = 0u32;

        while self.dpc_current < self.dpc_end && guard < 131_072 {
            guard += 1;
            let addr = self.dpc_current;
            let word = if xbus {
                let o = (addr & 0xFF8) as usize;
                u64::from_be_bytes([
                    dmem[o], dmem[o + 1], dmem[o + 2], dmem[o + 3],
                    dmem[o + 4], dmem[o + 5], dmem[o + 6], dmem[o + 7],
                ])
            } else {
                let o = (addr as usize) & (rdram.len() - 1) & !7;
                u64::from_be_bytes([
                    rdram[o], rdram[o + 1], rdram[o + 2], rdram[o + 3],
                    rdram[o + 4], rdram[o + 5], rdram[o + 6], rdram[o + 7],
                ])
            };
            self.dpc_current = self.dpc_current.wrapping_add(8);

            self.cmd_buf.push(word);
            let op = ((self.cmd_buf[0] >> 56) & 0x3F) as u8;
            let needed = Self::cmd_words(op);
            if self.cmd_buf.len() >= needed {
                let cmd = std::mem::take(&mut self.cmd_buf);
                self.exec_cmd(op, &cmd, rdram, mi);
            }
        }
    }

    fn exec_cmd(&mut self, op: u8, cmd: &[u64], rdram: &mut [u8], mi: &mut Mi) {
        let w = cmd[0];
        match op {
            0x08..=0x0F => self.draw_triangle(op, cmd, rdram),
            0x24 => self.draw_tex_rect(cmd[0], cmd[1], false, rdram),
            0x25 => self.draw_tex_rect(cmd[0], cmd[1], true, rdram),
            0x29 => {
                // Sync_Full
                self.sync_full_count += 1;
                mi.raise_intr(MI_INTR_DP);
            }
            0x2D => {
                // Set_Scissor
                self.sc_xh = ((w >> 44) & 0xFFF) as i32;
                self.sc_yh = ((w >> 32) & 0xFFF) as i32;
                self.sc_xl = ((w >> 12) & 0xFFF) as i32;
                self.sc_yl = (w & 0xFFF) as i32;
            }
            0x2E => {
                // Set_Prim_Depth
                self.prim_z = ((w >> 16) & 0xFFFF) as u16;
                self.prim_dz = (w & 0xFFFF) as u16;
            }
            0x2F => self.other_modes = w,
            0x30 => self.tmem.load_tlut(w, self.ti_addr, self.ti_width, rdram),
            0x32 => self.tmem.set_tile_size(w),
            0x33 => self.tmem.load_block(w, self.ti_addr, self.ti_format, self.ti_size, self.ti_width, rdram),
            0x34 => self.tmem.load_tile(w, self.ti_addr, self.ti_format, self.ti_size, self.ti_width, rdram),
            0x35 => self.tmem.set_tile(w),
            0x36 => self.draw_fill_rect(w, rdram),
            0x37 => self.fill_color = w as u32,
            0x38 => self.fog_color = w as u32,
            0x39 => self.blend_color = w as u32,
            0x3A => {
                self.prim_lod_frac = ((w >> 32) & 0xFF) as u8;
                self.prim_color = w as u32;
            }
            0x3B => self.env_color = w as u32,
            0x3C => self.combine_mode = w,
            0x3D => {
                self.ti_format = ((w >> 53) & 7) as u8;
                self.ti_size = ((w >> 51) & 3) as u8;
                self.ti_width = (((w >> 32) & 0x3FF) as u32) + 1;
                self.ti_addr = (w as u32) & 0x00FF_FFFF;
            }
            0x3E => self.zi_addr = (w as u32) & 0x00FF_FFFF,
            0x3F => {
                self.ci_format = ((w >> 53) & 7) as u8;
                self.ci_size = ((w >> 51) & 3) as u8;
                self.ci_width = (((w >> 32) & 0x3FF) as u32) + 1;
                self.ci_addr = (w as u32) & 0x00FF_FFFF;
            }
            _ => {}
        }
    }

    #[inline]
    fn cycle_type(&self) -> u8 {
        ((self.other_modes >> 52) & 3) as u8
    }

    #[inline]
    fn u32_to_rgba(v: u32) -> Rgba {
        Rgba::new((v >> 24) as u8, (v >> 16) as u8, (v >> 8) as u8, v as u8)
    }

    #[inline]
    fn next_noise(&mut self) -> u8 {
        self.rng = self.rng.wrapping_mul(1664525).wrapping_add(1013904223);
        (self.rng >> 24) as u8
    }

    #[inline]
    fn read_fb_pixel(&self, x: i32, y: i32, rdram: &[u8]) -> Rgba {
        let idx = (y as usize) * (self.ci_width as usize) + (x as usize);
        let mask = rdram.len() - 1;
        match self.ci_size {
            2 => {
                let o = (self.ci_addr as usize + idx * 2) & mask;
                let raw = u16::from_be_bytes([rdram[o], rdram[(o + 1) & mask]]);
                decode_rgba16(raw)
            }
            3 => {
                let o = (self.ci_addr as usize + idx * 4) & mask;
                Rgba::new(
                    rdram[o],
                    rdram[(o + 1) & mask],
                    rdram[(o + 2) & mask],
                    rdram[(o + 3) & mask],
                )
            }
            1 => {
                let b = rdram[(self.ci_addr as usize + idx) & mask];
                Rgba::new(b, b, b, 255)
            }
            _ => Rgba::ZERO,
        }
    }

    #[inline]
    fn write_fb_pixel(&self, x: i32, y: i32, c: Rgba, rdram: &mut [u8]) {
        let idx = (y as usize) * (self.ci_width as usize) + (x as usize);
        let mask = rdram.len() - 1;
        match self.ci_size {
            2 => {
                let o = (self.ci_addr as usize + idx * 2) & mask;
                let bytes = encode_rgba16(c).to_be_bytes();
                rdram[o] = bytes[0];
                rdram[(o + 1) & mask] = bytes[1];
            }
            3 => {
                let o = (self.ci_addr as usize + idx * 4) & mask;
                rdram[o] = c.r;
                rdram[(o + 1) & mask] = c.g;
                rdram[(o + 2) & mask] = c.b;
                rdram[(o + 3) & mask] = c.a;
            }
            1 => {
                rdram[(self.ci_addr as usize + idx) & mask] = c.r;
            }
            _ => {}
        }
    }

    #[inline]
    fn write_fb_fill(&self, x: i32, y: i32, rdram: &mut [u8]) {
        let idx = (y as usize) * (self.ci_width as usize) + (x as usize);
        let mask = rdram.len() - 1;
        match self.ci_size {
            2 => {
                let o = (self.ci_addr as usize + idx * 2) & mask;
                let half = if (x & 1) == 0 {
                    (self.fill_color >> 16) as u16
                } else {
                    self.fill_color as u16
                };
                let b = half.to_be_bytes();
                rdram[o] = b[0];
                rdram[(o + 1) & mask] = b[1];
            }
            3 => {
                let o = (self.ci_addr as usize + idx * 4) & mask;
                let b = self.fill_color.to_be_bytes();
                for i in 0..4 {
                    rdram[(o + i) & mask] = b[i];
                }
            }
            1 => {
                let shift = (3 - (x & 3)) * 8;
                rdram[(self.ci_addr as usize + idx) & mask] = ((self.fill_color >> shift) & 0xFF) as u8;
            }
            _ => {}
        }
    }

     #[inline]
    fn z_test_and_write(&self, x: i32, y: i32, z18: u32, dz: u32, rdram: &mut [u8]) -> bool {
     let z_cmp = (self.other_modes & (1 << 4)) != 0;
     let z_upd = (self.other_modes & (1 << 5)) != 0;
     if !z_cmp && !z_upd {
         return true;
     }
     let z_use_prim = (self.other_modes & (1 << 2)) != 0;
     let (z_val, dz_val) = if z_use_prim {
         (((self.prim_z as i16).clamp(0, 0x7FFF) as u32) << 3, (self.prim_dz as u32).max(16))
     } else {
         (z18, dz)
     };
     let z_enc = encode_z16(z_val);
     let idx = (y as usize) * (self.ci_width as usize) + (x as usize);
     let mask = rdram.len() - 1;
     let o = (self.zi_addr as usize + idx * 2) & mask;
     if z_cmp {
         let old_raw = u16::from_be_bytes([rdram[o], rdram[(o + 1) & mask]]);
         let z_mode = ((self.other_modes >> 10) & 3) as u8;
         let pass = if z_mode == 3 {
             let (old_z18, step) = decode_z16(old_raw);
             let tol = dz_val.saturating_mul(2).saturating_add(step).max(32);
             z_val <= old_z18.saturating_add(tol)
         } else {
             z_enc < (old_raw & 0xFFFC)
         };
         if !pass {
             return false;
         }
     }
     if z_upd {
         let b = z_enc.to_be_bytes();
         rdram[o] = b[0];
         rdram[(o + 1) & mask] = b[1];
     }
     true
 }


    #[inline]
    fn shade_and_write_pixel(
        &mut self,
        x: i32,
        y: i32,
        tex0: Rgba,
        tex1: Rgba,
        shade: Rgba,
        z18: u32,
        dz: u32,
        rdram: &mut [u8],
    ) {
        let ctype = self.cycle_type();
        if ctype == 3 {
            self.write_fb_fill(x, y, rdram);
            return;
        }
        if ctype == 2 {
            // Copy mode writes tex0 directly (with optional alpha compare)
            let alpha_cmp = (self.other_modes & 1) != 0;
            let blend_a = (self.blend_color & 0xFF) as u8;
            if alpha_cmp && tex0.a < blend_a {
                return;
            }
            self.write_fb_pixel(x, y, tex0, rdram);
            return;
        }

             let two_cycle = ctype == 1;
     let alpha_cmp = (self.other_modes & 1) != 0;
     let dither_alpha = (self.other_modes & 2) != 0;
     let noise = if dither_alpha { self.next_noise() } else { 0 };
     let inp = CombineInputs {
         tex0,
         tex1,
         prim: Self::u32_to_rgba(self.prim_color),
         shade,
         env: Self::u32_to_rgba(self.env_color),
         prim_lod_frac: self.prim_lod_frac,
         lod_frac: 0,
         noise,
     };
     let comb = combine_color(self.combine_mode, two_cycle, &inp);

     let blend_c = Self::u32_to_rgba(self.blend_color);
     if alpha_cmp {
         let thresh = if dither_alpha { noise } else { blend_c.a };
         if comb.a < thresh {
             return;
         }
     }
     let cvg_x_alpha = (self.other_modes & (1 << 12)) != 0;
     let force_blend = (self.other_modes & (1 << 14)) != 0;
     if cvg_x_alpha {
         let cut = if force_blend { 1 } else { 64 };
         if comb.a < cut {
             return;
         }
     }

     if !self.z_test_and_write(x, y, z18, dz, rdram) {
         return;
     }

     if !force_blend && !two_cycle {
         self.write_fb_pixel(x, y, comb, rdram);
         return;
     }
     let mem = if force_blend {
         self.read_fb_pixel(x, y, rdram)
     } else {
         Rgba::ZERO
     };
     let fog_c = Self::u32_to_rgba(self.fog_color);
     let out = blend_pixel(self.other_modes, two_cycle, comb, mem, blend_c, fog_c, shade.a);
     self.write_fb_pixel(x, y, out, rdram);
    }


    fn draw_fill_rect(&mut self, w: u64, rdram: &mut [u8]) {
        self.rect_count += 1;
        static FILL_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
     if std::env::var_os("N64_DIAG").is_some()
         && self.tri_count > 0
         && FILL_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6
     {
         println!(
             "RDP_FILL ci={:06X} zi={:06X} fill={:08X} om={:016X}",
             self.ci_addr, self.zi_addr, self.fill_color, self.other_modes
         );
     }
        let xl = ((w >> 44) & 0xFFF) as i32;
        let yl = ((w >> 32) & 0xFFF) as i32;
        let xh = ((w >> 12) & 0xFFF) as i32;
        let yh = (w & 0xFFF) as i32;

        let ctype = self.cycle_type();
        let inclusive = ctype == 2 || ctype == 3;

        let sx0 = (xh >> 2).max(self.sc_xh >> 2).max(0);
        let sy0 = (yh >> 2).max(self.sc_yh >> 2).max(0);
        let sx1 = if inclusive { (xl >> 2) + 1 } else { (xl + 3) >> 2 }.min((self.sc_xl + 3) >> 2);
        let sy1 = if inclusive { (yl >> 2) + 1 } else { (yl + 3) >> 2 }.min((self.sc_yl + 3) >> 2);

        if sx0 >= sx1 || sy0 >= sy1 || self.ci_width == 0 {
            return;
        }

        if ctype == 3 {
            for y in sy0..sy1 {
                for x in sx0..sx1 {
                    self.write_fb_fill(x, y, rdram);
                }
            }
        } else {
            for y in sy0..sy1 {
                for x in sx0..sx1 {
                    self.shade_and_write_pixel(x, y, Rgba::ZERO, Rgba::ZERO, Rgba::ZERO, 0, 0, rdram);
                }
            }
        }
    }

    fn draw_tex_rect(&mut self, w0: u64, w1: u64, flip: bool, rdram: &mut [u8]) {
        self.rect_count += 1;
        let xl = ((w0 >> 44) & 0xFFF) as i32;
        let yl = ((w0 >> 32) & 0xFFF) as i32;
        let tile = ((w0 >> 24) & 7) as usize;
        let xh = ((w0 >> 12) & 0xFFF) as i32;
        let yh = (w0 & 0xFFF) as i32;

        let s0 = ((w1 >> 48) as i16) as i32; // s10.5
        let t0 = ((w1 >> 32) as i16) as i32; // s10.5
        let mut dsdx = ((w1 >> 16) as i16) as i32; // s5.10
        let dtdy = (w1 as i16) as i32; // s5.10

        let ctype = self.cycle_type();
        let inclusive = ctype == 2 || ctype == 3;
        if ctype == 2 {
            dsdx >>= 2; // Copy mode processes 4 pixels per clock
        }

        let x_start = xh >> 2;
        let y_start = yh >> 2;
        let sx0 = x_start.max(self.sc_xh >> 2).max(0);
        let sy0 = y_start.max(self.sc_yh >> 2).max(0);
        let sx1 = if inclusive { (xl >> 2) + 1 } else { (xl + 3) >> 2 }.min((self.sc_xl + 3) >> 2);
        let sy1 = if inclusive { (yl >> 2) + 1 } else { (yl + 3) >> 2 }.min((self.sc_yl + 3) >> 2);

        if sx0 >= sx1 || sy0 >= sy1 || self.ci_width == 0 {
            return;
        }

        let bilinear = ctype != 2 && (self.other_modes & (1 << 45)) != 0;
        let tlut_en = (self.other_modes & (1 << 47)) != 0;
        let tlut_ia16 = (self.other_modes & (1 << 46)) != 0;
        let tile1 = (tile + 1) & 7;
        let two_cycle = ctype == 1;

        for y in sy0..sy1 {
            let dy = y - y_start;
            for x in sx0..sx1 {
                let dx = x - x_start;
                let (s_coord, t_coord) = if !flip {
                    (s0 + ((dx * dsdx) >> 5), t0 + ((dy * dtdy) >> 5))
                } else {
                    (s0 + ((dy * dsdx) >> 5), t0 + ((dx * dtdy) >> 5))
                };
                let tex0 = self.tmem.sample(tile, s_coord, t_coord, bilinear, tlut_en, tlut_ia16);
                let tex1 = if two_cycle {
                    self.tmem.sample(tile1, s_coord, t_coord, bilinear, tlut_en, tlut_ia16)
                } else {
                    Rgba::ZERO
                };
                self.shade_and_write_pixel(x, y, tex0, tex1, Rgba::ZERO, 0, 0, rdram);
            }
        }
    }

    fn draw_triangle(&mut self, op: u8, cmd: &[u64], rdram: &mut [u8]) {
        self.tri_count += 1;
        if self.ci_width == 0 {
            return;
        }

        let has_shade = (op & 4) != 0;
        let has_tex = (op & 2) != 0;
        let has_z = (op & 1) != 0;

        let w0 = cmd[0];
        let lft = (w0 & (1 << 55)) != 0;
        let tile = ((w0 >> 48) & 7) as usize;
        let tile1 = (tile + 1) & 7;
        let yl = (((w0 >> 32) & 0x3FFF) as i32) << 18 >> 18;
        let ym = (((w0 >> 16) & 0x3FFF) as i32) << 18 >> 18;
        let yh = ((w0 & 0x3FFF) as i32) << 18 >> 18;

        let xl = (cmd[1] >> 32) as i32;
        let dxldy = cmd[1] as i32;
        let xh = (cmd[2] >> 32) as i32;
        let dxhdy = cmd[2] as i32;
        let xm = (cmd[3] >> 32) as i32;
        let dxmdy = cmd[3] as i32;

        let mut idx = 4usize;

        // Shade coefficients (s15.16)
        let (mut r_e, mut g_e, mut b_e, mut a_e) = (0i32, 0i32, 0i32, 0i32);
        let (mut drdx, mut dgdx, mut dbdx, mut dadx) = (0i32, 0i32, 0i32, 0i32);
        let (mut drde, mut dgde, mut dbde, mut dade) = (0i32, 0i32, 0i32, 0i32);
        if has_shade {
            let (ri, gi, bi, ai) = unpack4_u16(cmd[idx]);
            let (rx, gx, bx, ax) = unpack4_u16(cmd[idx + 1]);
            let (rf, gf, bf, af) = unpack4_u16(cmd[idx + 2]);
            let (rxf, gxf, bxf, axf) = unpack4_u16(cmd[idx + 3]);
            let (re, ge, be, ae) = unpack4_u16(cmd[idx + 4]);
            let (ref_, gef, bef, aef) = unpack4_u16(cmd[idx + 6]);
            r_e = pack_i32(ri, rf);
            g_e = pack_i32(gi, gf);
            b_e = pack_i32(bi, bf);
            a_e = pack_i32(ai, af);
            drdx = pack_i32(rx, rxf);
            dgdx = pack_i32(gx, gxf);
            dbdx = pack_i32(bx, bxf);
            dadx = pack_i32(ax, axf);
            drde = pack_i32(re, ref_);
            dgde = pack_i32(ge, gef);
            dbde = pack_i32(be, bef);
            dade = pack_i32(ae, aef);
            idx += 8;
        }

        // Texture coefficients (s15.16)
        let (mut s_e, mut t_e, mut w_e) = (0i32, 0i32, 0x7FFF_0000i32);
        let (mut dsdx, mut dtdx, mut dwdx) = (0i32, 0i32, 0i32);
        let (mut dsde, mut dtde, mut dwde) = (0i32, 0i32, 0i32);
        if has_tex {
            let (si, ti, wi, _) = unpack4_u16(cmd[idx]);
            let (sx, tx, wx, _) = unpack4_u16(cmd[idx + 1]);
            let (sf, tf, wf, _) = unpack4_u16(cmd[idx + 2]);
            let (sxf, txf, wxf, _) = unpack4_u16(cmd[idx + 3]);
            let (se, te, we, _) = unpack4_u16(cmd[idx + 4]);
            let (sef, tef, wef, _) = unpack4_u16(cmd[idx + 6]);
            s_e = pack_i32(si, sf);
            t_e = pack_i32(ti, tf);
            w_e = pack_i32(wi, wf);
            dsdx = pack_i32(sx, sxf);
            dtdx = pack_i32(tx, txf);
            dwdx = pack_i32(wx, wxf);
            dsde = pack_i32(se, sef);
            dtde = pack_i32(te, tef);
            dwde = pack_i32(we, wef);
            idx += 8;
        }

        // Z coefficients (s15.16)
        let (mut z_e, mut dzdx, mut dzde, mut dzdy) = (0i32, 0i32, 0i32, 0i32);
        if has_z {
            z_e = (cmd[idx] >> 32) as i32;
            dzdx = cmd[idx] as i32;
            dzde = (cmd[idx + 1] >> 32) as i32;
            dzdy = cmd[idx + 1] as i32;
        }
        let tri_dz = if has_z {
            (((dzdx as i64).abs() >> 13) + ((dzdy as i64).abs() >> 13)).clamp(1, 0x8000) as u32
        } else {
            0
        };

     static TRI_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
     if std::env::var_os("N64_DIAG").is_some()
         && TRI_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 10
     {
         let px = ((xh >> 16).clamp(0, 319)) as usize;
         let py = ((yh >> 2).clamp(0, 239)) as usize;
         let zo = (self.zi_addr as usize + (py * self.ci_width as usize + px) * 2) & (rdram.len() - 1);
         let old_z = u16::from_be_bytes([rdram[zo], rdram[(zo + 1) & (rdram.len() - 1)]]);
         println!(
             "RDP_TRI op={op:02X} lft={} y=({:.1},{:.1},{:.1}) x=({:.1},{:.1},{:.1}) z_e={:08X} dzdx={:08X} old_z={:04X}",
             lft as u8,
             yh as f32 / 4.0, ym as f32 / 4.0, yl as f32 / 4.0,
             xh as f32 / 65536.0, xm as f32 / 65536.0, xl as f32 / 65536.0,
             z_e as u32, dzdx as u32, old_z
         );
     }


        let sc_x0 = (self.sc_xh >> 2).max(0);
        let sc_y0 = (self.sc_yh >> 2).max(0);
        let sc_x1 = self.sc_xl >> 2;
        let sc_y1 = self.sc_yl >> 2;
        if sc_x0 >= sc_x1 || sc_y0 >= sc_y1 || yl <= yh {
            return;
        }

        let persp = (self.other_modes & (1 << 51)) != 0;
        let bilinear = (self.other_modes & (1 << 45)) != 0;
        let tlut_en = (self.other_modes & (1 << 47)) != 0;
        let tlut_ia16 = (self.other_modes & (1 << 46)) != 0;
        let two_cycle = self.cycle_type() == 1;
        let need_tex1 = has_tex && two_cycle && {
            let m = self.combine_mode;
            ((m >> 52) & 0xF) == 2 || ((m >> 28) & 0xF) == 2 || ((m >> 47) & 0x1F) == 2
                || ((m >> 47) & 0x1F) == 9 || ((m >> 15) & 7) == 2
                || ((m >> 44) & 7) == 2 || ((m >> 12) & 7) == 2 || ((m >> 41) & 7) == 2
                || ((m >> 9) & 7) == 2
                || ((m >> 37) & 0xF) == 1 || ((m >> 24) & 0xF) == 1 || ((m >> 32) & 0x1F) == 1
                || ((m >> 32) & 0x1F) == 8 || ((m >> 6) & 7) == 1
                || ((m >> 21) & 7) == 1 || ((m >> 3) & 7) == 1 || ((m >> 18) & 7) == 1
                || (m & 7) == 1
        };

        let y_start = yh >> 2;
        let y_end = (yl - 1) >> 2;
        let mut xh_sub = xh;
        let mut xm_sub = xm;
        let mut xl_sub = xl;
        let mut y_sub = y_start << 2;

        let dxh_q = dxhdy >> 2;
        let dxm_q = dxmdy >> 2;
        let dxl_q = dxldy >> 2;

        for y in y_start..=y_end {
       let mut span_lx = i32::MAX;
       let mut span_rx = i32::MIN;
       let mut sample_xh = xh_sub;

       for sub in 0..4 {
           if sub == 2 && y_sub >= yh && y_sub < yl {
               let minor = if y_sub < ym { xm_sub } else { xl_sub };
               let (lx, rx) = if lft { (xh_sub, minor) } else { (minor, xh_sub) };
               if lx < rx {
                   span_lx = (lx + 0x7FFF) >> 16;
                   span_rx = (rx - 0x8001) >> 16;
                   sample_xh = xh_sub;
               }
           }
           xh_sub = xh_sub.wrapping_add(dxh_q);
           xm_sub = xm_sub.wrapping_add(dxm_q);
           if y_sub >= ym {
               xl_sub = xl_sub.wrapping_add(dxl_q);
           }
           y_sub += 1;
       }

       if y >= sc_y0 && y < sc_y1 && span_lx <= span_rx {
           let x0 = span_lx.max(sc_x0);
           let x1 = span_rx.min(sc_x1 - 1);
           if x0 <= x1 {
               let dx0_fp = (((x0 as i64) << 16) + 0x8000) - (sample_xh as i64);
               let mut r = (r_e as i64) + ((drde as i64) >> 1) + ((drdx as i64 * dx0_fp) >> 16);
               let mut g = (g_e as i64) + ((dgde as i64) >> 1) + ((dgdx as i64 * dx0_fp) >> 16);
               let mut b = (b_e as i64) + ((dbde as i64) >> 1) + ((dbdx as i64 * dx0_fp) >> 16);
               let mut a = (a_e as i64) + ((dade as i64) >> 1) + ((dadx as i64 * dx0_fp) >> 16);
               let mut s = (s_e as i64) + ((dsde as i64) >> 1) + ((dsdx as i64 * dx0_fp) >> 16);
               let mut t = (t_e as i64) + ((dtde as i64) >> 1) + ((dtdx as i64 * dx0_fp) >> 16);
               let mut w = (w_e as i64) + ((dwde as i64) >> 1) + ((dwdx as i64 * dx0_fp) >> 16);
               let mut z = (z_e as i64) + ((dzde as i64) >> 1) + ((dzdx as i64 * dx0_fp) >> 16);



                    for x in x0..=x1 {
                        let shade = if has_shade {
                            Rgba::new(
                                ((r >> 16).clamp(0, 255)) as u8,
                                ((g >> 16).clamp(0, 255)) as u8,
                                ((b >> 16).clamp(0, 255)) as u8,
                                ((a >> 16).clamp(0, 255)) as u8,
                            )
                        } else {
                            Rgba::ZERO
                        };

                        let (tex0, tex1) = if has_tex {
                            let (sc, tc) = if persp {
                                if w > 0x100 {
                                    (((s << 15) / w) as i32, ((t << 15) / w) as i32)
                                } else {
                                    ((s >> 16) as i32, (t >> 16) as i32)
                                }
                            } else {
                                ((s >> 16) as i32, (t >> 16) as i32)
                            };
                            let t0 = self.tmem.sample(tile, sc, tc, bilinear, tlut_en, tlut_ia16);
                            let t1 = if need_tex1 {
                                self.tmem.sample(tile1, sc, tc, bilinear, tlut_en, tlut_ia16)
                            } else {
                                Rgba::ZERO
                            };
                            (t0, t1)
                        } else {
                            (Rgba::ZERO, Rgba::ZERO)
                        };

                        let z18 = if has_z {
                            ((z >> 13).clamp(0, 0x3_FFFF)) as u32
                        } else {
                            0
                        };

                        self.shade_and_write_pixel(x, y, tex0, tex1, shade, z18, tri_dz, rdram);

                        if has_shade {
                            r += drdx as i64;
                            g += dgdx as i64;
                            b += dbdx as i64;
                            a += dadx as i64;
                        }
                        if has_tex {
                            s += dsdx as i64;
                            t += dtdx as i64;
                            w += dwdx as i64;
                        }
                        if has_z {
                            z += dzdx as i64;
                        }
                    }
                }
            }

            if has_shade {
                r_e = r_e.wrapping_add(drde);
                g_e = g_e.wrapping_add(dgde);
                b_e = b_e.wrapping_add(dbde);
                a_e = a_e.wrapping_add(dade);
            }
            if has_tex {
                s_e = s_e.wrapping_add(dsde);
                t_e = t_e.wrapping_add(dtde);
                w_e = w_e.wrapping_add(dwde);
            }
            if has_z {
                z_e = z_e.wrapping_add(dzde);
            }
        }
    }
}

#[inline]
fn unpack4_u16(w: u64) -> (u16, u16, u16, u16) {
    (
        (w >> 48) as u16,
        (w >> 32) as u16,
        (w >> 16) as u16,
        w as u16,
    )
}

#[inline]
fn pack_i32(hi: u16, lo: u16) -> i32 {
    (((hi as u32) << 16) | (lo as u32)) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rdp_fill_rect_shaded_triangle_and_sync_full() {
        let mut rdp = Rdp::new();
        let mut rdram = vec![0u8; 0x10_0000];
        let dmem = vec![0u8; 0x1000];
        let mut mi = Mi::new();

        // Build RDP command list at RDRAM 0x0001_0000:
        // 1. Set_Color_Image (RGBA16, width=64, addr=0x20000)
        // 2. Set_Scissor (0, 0) -> (64, 64)
        // 3. Set_Other_Modes (Fill mode = cycle_type 3)
        // 4. Set_Fill_Color (pure blue RGBA5551 = 0x003F_003F)
        // 5. Fill_Rectangle (0, 0) -> (63, 63)
        // 6. Set_Other_Modes (1-cycle = cycle_type 0)
        // 7. Set_Combine (Shade color directly: d_rgb1 = 4 (SHADE))
        // 8. Shaded Triangle (0x0C): top=(16,8), mid=(16,24), bot=(32,24), red=(255,0,0)
        // 9. Sync_Full (0x29)
        let cmds: Vec<u64> = vec![
            (0x3Fu64 << 56) | (2 << 51) | (63 << 32) | 0x0002_0000,
            (0x2Du64 << 56) | ((64 << 2) << 12) | (64 << 2),
            (0x2Fu64 << 56) | (3 << 52),
            (0x37u64 << 56) | 0x003F_003F,
            (0x36u64 << 56) | ((63 << 2) << 44) | ((63 << 2) << 32),
            (0x2Fu64 << 56) | (0 << 52),
            (0x3Cu64 << 56) | (7 << 37) | (7 << 24) | (4 << 6) | 4, // RGB & A = SHADE
            // Shaded triangle: lft=1, yh=8<<2, ym=24<<2, yl=24<<2
            (0x0Cu64 << 56) | (1 << 55) | ((24 << 2) << 32) | ((24 << 2) << 16) | (8 << 2),
            ((16u64 << 16) << 32), // xl=16, dxldy=0
            ((16u64 << 16) << 32), // xh=16, dxhdy=0
            ((16u64 << 16) << 32) | (1u64 << 16), // xm=16, dxmdy=+1.0
            (255u64 << 48) | (255u64), // R=255, G=0, B=0, A=255
            0, 0, 0, 0, 0, 0, 0,
            0x29u64 << 56, // Sync_Full
        ];

        let base = 0x10000usize;
        for (i, &c) in cmds.iter().enumerate() {
            rdram[base + i * 8..base + i * 8 + 8].copy_from_slice(&c.to_be_bytes());
        }

        rdp.write_dpc_reg(0, base as u32, &mut rdram, &dmem, &mut mi);
        rdp.write_dpc_reg(1, (base + cmds.len() * 8) as u32, &mut rdram, &dmem, &mut mi);

        assert_eq!(rdp.sync_full_count, 1);
        assert_ne!(mi.intr & MI_INTR_DP, 0);

        // Background pixel (0, 0) should be blue (0x003F)
        let bg = u16::from_be_bytes([rdram[0x20000], rdram[0x20001]]);
        assert_eq!(bg, 0x003F);
        // Inside triangle at (20, 16) should be red (0xF801)
        let off = 0x20000 + (16 * 64 + 20) * 2;
        let tri_px = u16::from_be_bytes([rdram[off], rdram[off + 1]]);
        assert_eq!(tri_px, 0xF801);
    }
}
