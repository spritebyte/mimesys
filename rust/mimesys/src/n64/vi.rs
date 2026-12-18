//! Video Interface (VI): scanline timing, V-blank IRQ, and RDRAM framebuffer readout (`0x0440_0000`).

use serde::{Deserialize, Serialize};
use crate::n64::mi::{Mi, MI_INTR_VI};

pub const DEFAULT_W: usize = 320;
pub const DEFAULT_H: usize = 240;

fn blank_fb() -> Vec<u8> {
    vec![0; DEFAULT_W * DEFAULT_H * 4]
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Vi {
    pub status: u32,
    pub origin: u32,
    pub width: u32,
    pub intr: u32,
    pub current: u32,
    pub burst: u32,
    pub v_sync: u32,
    pub h_sync: u32,
    pub leap: u32,
    pub h_start: u32,
    pub v_start: u32,
    pub v_burst: u32,
    pub x_scale: u32,
    pub y_scale: u32,
    pub field: u32,

    pub fb_width: usize,
    pub fb_height: usize,
    #[serde(skip, default = "blank_fb")]
    pub framebuffer: Vec<u8>,
}

impl Default for Vi {
    fn default() -> Self {
        Self::new()
    }
}

impl Vi {
    pub fn new() -> Self {
        Self {
            status: 0,
            origin: 0,
            width: 0,
            intr: 0x3FF,
            current: 0,
            burst: 0,
            v_sync: 525,
            h_sync: 0,
            leap: 0,
            h_start: 0,
            v_start: 0,
            v_burst: 0,
            x_scale: 0,
            y_scale: 0,
            field: 0,
            fb_width: DEFAULT_W,
            fb_height: DEFAULT_H,
            framebuffer: blank_fb(),
        }
    }

    pub fn reset(&mut self) {
        let fb = std::mem::take(&mut self.framebuffer);
        *self = Self::new();
        self.framebuffer = fb;
        self.framebuffer.resize(DEFAULT_W * DEFAULT_H * 4, 0);
        self.framebuffer.fill(0);
    }

    #[inline]
    pub fn total_lines(&self) -> u32 {
        let half_lines = self.v_sync & 0x3FF;
        if half_lines >= 200 { half_lines >> 1 } else { 262 }
    }

    /// Update current scanline (`0..total_lines`) and trigger `MI_INTR_VI` on match.
    #[inline]
    pub fn start_line(&mut self, line: u32, mi: &mut Mi) {
        let interlaced = (self.status & 0x40) != 0;
        let half = (line << 1) | if interlaced { self.field & 1 } else { 0 };
        self.current = half & 0x3FF;
        if (self.current & !1) == (self.intr & !1) {
            mi.raise_intr(MI_INTR_VI);
        }
    }

    pub fn read32(&self, off: u32) -> u32 {
        match off & 0x3F {
            0x00 => self.status,
            0x04 => self.origin,
            0x08 => self.width,
            0x0C => self.intr,
            0x10 => self.current,
            0x14 => self.burst,
            0x18 => self.v_sync,
            0x1C => self.h_sync,
            0x20 => self.leap,
            0x24 => self.h_start,
            0x28 => self.v_start,
            0x2C => self.v_burst,
            0x30 => self.x_scale,
            0x34 => self.y_scale,
            _ => 0,
        }
    }

    pub fn write32(&mut self, off: u32, val: u32, mi: &mut Mi) {
        match off & 0x3F {
            0x00 => self.status = val,
            0x04 => self.origin = val & 0x00FF_FFFF,
            0x08 => self.width = val & 0xFFF,
            0x0C => self.intr = val & 0x3FF,
            0x10 => mi.clear_intr(MI_INTR_VI), // Writing VI_CURRENT clears VI IRQ
            0x14 => self.burst = val,
            0x18 => self.v_sync = val & 0x3FF,
            0x1C => self.h_sync = val,
            0x20 => self.leap = val,
            0x24 => self.h_start = val,
            0x28 => self.v_start = val,
            0x2C => self.v_burst = val,
            0x30 => self.x_scale = val,
            0x34 => self.y_scale = val,
            _ => {}
        }
    }

    /// Read the active RGBA5551 or RGBA8888 framebuffer out of RDRAM into `self.framebuffer`.
    pub fn render_frame(&mut self, rdram: &[u8]) {
        self.field ^= 1;
        let fmt = self.status & 0x3;
        let stride_px = self.width as usize;

        if (fmt != 2 && fmt != 3) || stride_px == 0 || self.origin as usize >= rdram.len() {
            self.fb_width = DEFAULT_W;
            self.fb_height = DEFAULT_H;
            self.framebuffer.resize(DEFAULT_W * DEFAULT_H * 4, 0);
            for px in self.framebuffer.chunks_exact_mut(4) {
                px.copy_from_slice(&[0, 0, 0, 255]);
            }
            return;
        }

        let h_start = (self.h_start >> 16) & 0x3FF;
        let h_end = self.h_start & 0x3FF;
        let v_start = (self.v_start >> 16) & 0x3FF;
        let v_end = self.v_start & 0x3FF;
        let x_scale = self.x_scale & 0xFFF;
        let y_scale = self.y_scale & 0xFFF;

        let out_w = if h_end > h_start && x_scale > 0 {
            ((((h_end - h_start) * x_scale) + 512) >> 10).clamp(1, 640) as usize
        } else {
            stride_px.clamp(1, 640)
        };
        let out_h = if v_end > v_start && y_scale > 0 {
            (((((v_end - v_start) >> 1) * y_scale) + 512) >> 10).clamp(1, 480) as usize
        } else {
            DEFAULT_H
        };

        self.fb_width = out_w;
        self.fb_height = out_h;
        self.framebuffer.resize(out_w * out_h * 4, 0);

        let origin = self.origin as usize;
        let mask = rdram.len() - 1;

        if fmt == 2 {
            // 16-bit RGBA5551 (big-endian)
            for y in 0..out_h {
                let row_off = origin + y * stride_px * 2;
                let dst_row = y * out_w * 4;
                for x in 0..out_w {
                    let o = (row_off + x * 2) & mask;
                    let px = u16::from_be_bytes([rdram[o], rdram[(o + 1) & mask]]);
                    let r5 = ((px >> 11) & 0x1F) as u8;
                    let g5 = ((px >> 6) & 0x1F) as u8;
                    let b5 = ((px >> 1) & 0x1F) as u8;
                    let d = dst_row + x * 4;
                    self.framebuffer[d] = (r5 << 3) | (r5 >> 2);
                    self.framebuffer[d + 1] = (g5 << 3) | (g5 >> 2);
                    self.framebuffer[d + 2] = (b5 << 3) | (b5 >> 2);
                    self.framebuffer[d + 3] = 255;
                }
            }
        } else {
            // 32-bit RGBA8888
            for y in 0..out_h {
                let row_off = origin + y * stride_px * 4;
                let dst_row = y * out_w * 4;
                for x in 0..out_w {
                    let o = (row_off + x * 4) & mask;
                    let d = dst_row + x * 4;
                    self.framebuffer[d] = rdram[o];
                    self.framebuffer[d + 1] = rdram[(o + 1) & mask];
                    self.framebuffer[d + 2] = rdram[(o + 2) & mask];
                    self.framebuffer[d + 3] = 255;
                }
            }
        }
    }
}
