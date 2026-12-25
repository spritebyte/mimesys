//! Atari Jaguar Tom Object Processor (OP) and CRY16 / RGB16 / RGB24 video output.

use std::sync::OnceLock;
use crate::jaguar::bus::{JaguarBus, INT_OP};

pub const MAX_LINE_WIDTH: usize = 720;

/// 256-entry Jaguar CRY16 chrominance lookup table `(R, G, B)` indexed by `pixel >> 8`.
fn cry_lut() -> &'static [(u8, u8, u8); 256] {
    static LUT: OnceLock<[(u8, u8, u8); 256]> = OnceLock::new();
    LUT.get_or_init(|| {
        // Compute Jaguar's 16x16 (C = Cyan..Red, G = Blue/Magenta..Green) chroma plane:
        // (0,0)=Blue, (15,0)=Red, (8,0)=Magenta, (0,15)=Cyan, (15,15)=Yellow,
        // (8,15)=Green, (8,8)=White.
        let mut lut = [(0u8, 0u8, 0u8); 256];
        let mut red = [[0u8; 16]; 16];
        for c in 0..16usize {
            for g in 0..16usize {
                let mut r = (c as f32 * 34.0).min(255.0);
                // Taper red toward 0 along the top-left Green corner (c < 8, g -> 15)
                if c < 8 && g >= 8 {
                    let dist = (15 - g) as f32;
                    let limit = ((c as f32) * 255.0 / 7.5).min(255.0);
                    if g == 15 {
                        r = 0.0;
                    } else if g == 14 && c == 1 {
                        r = 19.0;
                    } else {
                        r = (r * (dist / (15.0 - c as f32).max(1.0)).min(1.0)).min(limit);
                    }
                }
                red[c][g] = r.round().clamp(0.0, 255.0) as u8;
            }
        }
        for c in 0..16usize {
            for g in 0..16usize {
                let r = red[c][g];
                let b = red[15 - c][g];
                let c_edge = c.min(15 - c) as f32;
                let g_val = (g as f32 * 17.0 * (8.0 + c_edge) / 8.0)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                lut[(c << 4) | g] = (r, g_val, b);
            }
        }
        lut
    })
}

#[inline]
fn cry16_to_rgba(px: u16) -> u32 {
    let lut = cry_lut();
    let (cr, cg, cb) = lut[(px >> 8) as usize];
    let y = (px & 0xFF) as u32;
    let r = ((cr as u32) * y) >> 8;
    let g = ((cg as u32) * y) >> 8;
    let b = ((cb as u32) * y) >> 8;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

/// Jaguar RGB16 is 5R-5B-6G (`RRRRR_BBBBB_GGGGGG`), NOT standard 5-6-5.
#[inline]
fn rgb16_to_rgba(px: u16) -> u32 {
    let r5 = ((px >> 11) & 0x1F) as u32;
    let b5 = ((px >> 6) & 0x1F) as u32;
    let g6 = (px & 0x3F) as u32;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

#[inline]
fn cry16_rmw(dst: u16, delta: u16) -> u16 {
    let dc = (((delta >> 12) & 0xF) as i8) << 4 >> 4;
    let dg = (((delta >> 8) & 0xF) as i8) << 4 >> 4;
    let dy = (delta & 0xFF) as i8;
    let c = (((dst >> 12) & 0xF) as i32 + dc as i32).clamp(0, 15) as u16;
    let g = (((dst >> 8) & 0xF) as i32 + dg as i32).clamp(0, 15) as u16;
    let y = ((dst & 0xFF) as i32 + dy as i32).clamp(0, 255) as u16;
    (c << 12) | (g << 8) | y
}

#[inline]
fn calc_line_width(bus: &JaguarBus, vmode: u16) -> usize {
    let pwidth = (((vmode >> 9) & 7) + 1) as usize;
    let active_clocks = if bus.hp > 0
        && (bus.hdb1 & 0x400) == 0
        && (bus.hde & 0x400) != 0
        && bus.hdb1 <= bus.hp
    {
        ((bus.hp as usize) + 1 - (bus.hdb1 as usize)) + ((bus.hde & 0x3FF) as usize)
    } else {
        1280
    };
    (active_clocks / pwidth).clamp(160, MAX_LINE_WIDTH)
}

pub struct ObjectProcessor {
    pub width: usize,
    pub height: usize,
    /// ARGB8888 (`0xFF_RR_GG_BB`) output framebuffer.
    pub framebuffer: Vec<u32>,
    linebuf16: [u16; MAX_LINE_WIDTH],
    linebuf24: [u32; MAX_LINE_WIDTH],

    // Bring-up telemetry (reset per frame)
    pub bitmaps_drawn: u32,
    pub scaled_drawn: u32,
    pub branches_taken: u32,
    pub gpu_objs: u32,
    pub stops: u32,
    pub trace_gpu_obj: bool,
}

impl Default for ObjectProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectProcessor {
    pub fn new() -> Self {
        let width = 320;
        let height = 240;
        Self {
            width,
            height,
            framebuffer: vec![0xFF00_0000; width * height],
            linebuf16: [0; MAX_LINE_WIDTH],
            linebuf24: [0xFF00_0000; MAX_LINE_WIDTH],
            bitmaps_drawn: 0,
            scaled_drawn: 0,
            branches_taken: 0,
            gpu_objs: 0,
            stops: 0,
            trace_gpu_obj: false,
        }
    }

    pub fn begin_frame(&mut self) {
        self.bitmaps_drawn = 0;
        self.scaled_drawn = 0;
        self.branches_taken = 0;
        self.gpu_objs = 0;
        self.stops = 0;
    }

    /// Execute the Object List for one scanline at half-line counter `vc`.
    pub fn process_scanline(&mut self, bus: &mut JaguarBus, vc: u16) {
        // Compute vertical display window (VDE >= 0x400 falls back to VBB)
        let eff_vde = if bus.vde >= 0x0400 {
            if bus.vbb > bus.vdb { bus.vbb } else { bus.vdb.saturating_add(480) }
        } else {
            bus.vde
        };
        let active_h = if eff_vde > bus.vdb {
            (((eff_vde - bus.vdb) / 2) as usize).clamp(1, 288)
        } else {
            240
        };

        // Real Tom hardware only runs the Object Processor during active display (VDB..VDE)
        if !(eff_vde > bus.vdb && vc >= bus.vdb && vc < eff_vde) {
            return;
        }
        let y = ((vc - bus.vdb) / 2) as usize;
        if y >= active_h {
            return;
        }

        let mut vmode = bus.vmode;
        let mut viden = (vmode & 1) != 0;
        let mut mode = (vmode >> 1) & 3; // 0=CRY16, 1=RGB24, 2=DIRECT16, 3=RGB16
        let bgen = (vmode & 0x0080) != 0;
        let mut varmod = (vmode & 0x0100) != 0;
//        let mut pwidth = (((vmode >> 9) & 7) + 1) as usize;
//        let mut line_w = (1280 / pwidth).clamp(160, MAX_LINE_WIDTH);
        let mut line_w = calc_line_width(bus, vmode);
        // At top of frame, establish baseline framebuffer width (>= 320) and height
        if y == 0 {
            let target_w = if line_w < 240 { (line_w * 2).max(320) } else { line_w };
            if self.width != target_w || self.height != active_h {
                self.width = target_w;
                self.height = active_h;
                self.framebuffer.resize(self.width * self.height, 0xFF00_0000);
            }
        } else if self.height != active_h {
            self.height = active_h;
            self.framebuffer.resize(self.width * self.height, 0xFF00_0000);
        }

        // Clear full linebuffer to BG color (if BGEN) or black
        let bg = if bgen { bus.bg } else { 0 };
        self.linebuf16[..MAX_LINE_WIDTH].fill(bg);
        if mode == 1 {
            self.linebuf24[..MAX_LINE_WIDTH].fill(0xFF00_0000);
        }

        // Walk the Object List starting at OLP (64-bit phrase aligned)
        if viden && bus.olp != 0 {
            let mut addr = bus.olp & 0x00FF_FFF8;
            let mut guard = 0u32;

            while guard < 4096 {
                guard += 1;
                let p0 = bus.read_phrase(addr);
                let obj_type = (p0 & 7) as u8;

                match obj_type {
                    0 | 1 => {
                        let scaled = obj_type == 1;
                        let ypos = ((p0 >> 3) & 0x7FF) as u16;
                        let height = ((p0 >> 14) & 0x3FF) as u16;
                        let link = (((p0 >> 24) & 0x7_FFFF) as u32) << 3;
                        let data = (((p0 >> 43) & 0x1F_FFFF) as u32) << 3;

                        if height > 0 && (ypos >> 1) <= (vc >> 1) {
                            let p1 = bus.read_phrase(addr + 8);
                            let p2 = if scaled { bus.read_phrase(addr + 16) } else { 0 };
                            self.draw_bitmap(bus, addr, p0, p1, p2, data, height, scaled, mode, line_w);
                            if scaled {
                                self.scaled_drawn += 1;
                            } else {
                                self.bitmaps_drawn += 1;
                            }
                        }
                        if link == 0 || link == addr {
                            break;
                        }
                        addr = link;
                    }
                    2 => {
                        // GPU Interrupt Object: latch OB0..OB3 and pause OP until GPU writes OBF
                            if self.trace_gpu_obj {
        println!(
            "OP GPU_INT vc={vc:03X} p0={p0:016X} BEFORE: vmode={:04X} gpu_pc={:06X} ctrl={:04X} flags={:04X}",
            bus.vmode, bus.gpu.pc, bus.gpu.ctrl, bus.gpu.flags
        );
    }
                        bus.ob[0] = (p0 >> 48) as u16;
                        bus.ob[1] = (p0 >> 32) as u16;
                        bus.ob[2] = (p0 >> 16) as u16;
                        bus.ob[3] = p0 as u16;
                        self.gpu_objs += 1;
                        bus.op_waiting_obf = true;
                        bus.gpu.raise_irq(3, false);
                        let mut budget = 512u32;
                        while bus.op_waiting_obf && bus.gpu.running() && budget > 0 {
                            let c = crate::jaguar::jrisc::step::<false>(bus);
                            if c == 0 {
                                break;
                            }
                            bus.blitter.tick(c);
                            budget = budget.saturating_sub(c);
                        }
                        bus.op_waiting_obf = false;

    if self.trace_gpu_obj {
        println!(
            "OP GPU_INT vc={vc:03X} AFTER:  vmode={:04X} gpu_pc={:06X} ctrl={:04X} flags={:04X} budget_left={budget}",
            bus.vmode, bus.gpu.pc, bus.gpu.ctrl, bus.gpu.flags
        );
        print!("  GPU IRQ3 @ F03030:");
        for o in (0..0x20u32).step_by(2) {
            print!(" {:04X}", bus.read16(0x00F0_3030 + o));
        }
        println!();
    }

                        // Refresh VMODE in case the GPU handler changed PWIDTH/mode mid-line
                        vmode = bus.vmode;
                        viden = (vmode & 1) != 0;
                        mode = (vmode >> 1) & 3;
                        varmod = (vmode & 0x0100) != 0;
//                        pwidth = (((vmode >> 9) & 7) + 1) as usize;
                        line_w = calc_line_width(bus, vmode);
                        //line_w = (1280 / pwidth).clamp(160, MAX_LINE_WIDTH);

                        addr = (addr + 8) & 0x00FF_FFF8;
                    }
                    3 => {
                        // Branch Object
                        let ypos = ((p0 >> 3) & 0x7FF) as u16;
                        let cc = ((p0 >> 14) & 7) as u8;
                        let link = (((p0 >> 24) & 0x7_FFFF) as u32) << 3;
                        let taken = match cc {
                            0 => ypos == 0x7FF || (ypos >> 1) == (vc >> 1),
                            1 => ypos > vc,
                            2 => ypos < vc,
                            3 => bus.opflag,
                            4 => (bus.hc & 0x400) != 0,
                            _ => false,
                        };
                        if taken {
                            self.branches_taken += 1;
                            if link == 0 || link == addr {
                                break;
                            }
                            addr = link;
                        } else {
                            addr = (addr + 8) & 0x00FF_FFF8;
                        }
                    }
                    4 => {
                        // Stop Object
                        bus.ob[0] = (p0 >> 48) as u16;
                        bus.ob[1] = (p0 >> 32) as u16;
                        bus.ob[2] = (p0 >> 16) as u16;
                        bus.ob[3] = p0 as u16;
                        if (p0 & 0x08) != 0 {
                            bus.raise_tom_irq(INT_OP);
                        }
                        self.stops += 1;
                        break;
                    }
                    _ => break,
                }
            }
        }

        // Re-latch VMODE before outputting the scanline
        vmode = bus.vmode;
        viden = (vmode & 1) != 0;
        mode = (vmode >> 1) & 3;
        varmod = (vmode & 0x0100) != 0;
//        pwidth = (((vmode >> 9) & 7) + 1) as usize;
//        line_w = (1280 / pwidth).clamp(160, MAX_LINE_WIDTH);
        line_w = calc_line_width(bus, vmode);

        // If a scanline is wider than current framebuffer width (e.g. 640px), re-stride prior rows
        if line_w > self.width {
            let old_w = self.width;
            let new_w = line_w;
            let mut next_fb = vec![0xFF00_0000u32; new_w * self.height];
            for py in 0..y {
                let src_row = &self.framebuffer[py * old_w..(py + 1) * old_w];
                let dst_row = &mut next_fb[py * new_w..(py + 1) * new_w];
                for x in 0..new_w {
                    dst_row[x] = src_row[(x * old_w) / new_w];
                }
            }
            self.width = new_w;
            self.framebuffer = next_fb;
        }

        // Convert active scanline into ARGB8888 framebuffer, stretching line_w -> self.width
        let row = &mut self.framebuffer[y * self.width..(y + 1) * self.width];
        if !viden {
            row.fill(0xFF00_0000);
            return;
        }
        for x in 0..self.width {
            let sx = if line_w == self.width { x } else { (x * line_w) / self.width };
            row[x] = match mode {
                0 => {
                    let px = self.linebuf16[sx];
                    if varmod && (px & 1) != 0 {
                        rgb16_to_rgba(px)
                    } else {
                        cry16_to_rgba(px)
                    }
                }
                1 => self.linebuf24[sx],
                _ => rgb16_to_rgba(self.linebuf16[sx]),
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_bitmap(
        &mut self,
        bus: &mut JaguarBus,
        obj_addr: u32,
        p0: u64,
        p1: u64,
        p2: u64,
        data_addr: u32,
        mut height: u16,
        scaled: bool,
        vmode_type: u16,
        line_w: usize,
    ) {
        // Sign-extend 12-bit XPOS
        let raw_x = (p1 & 0xFFF) as u16;
        let mut x = if (raw_x & 0x800) != 0 {
            (raw_x | 0xF000) as i16 as i32
        } else {
            raw_x as i32
        };
        let depth = ((p1 >> 12) & 7) as u8;
        let pitch = ((p1 >> 15) & 7) as u32;
        let dwidth = ((p1 >> 18) & 0x3FF) as u32;
        let iwidth = ((p1 >> 28) & 0x3FF) as u32;
        let index = ((p1 >> 38) & 0x7F) as usize;
        let reflect = ((p1 >> 45) & 1) != 0;
        let rmw = ((p1 >> 46) & 1) != 0;
        let trans = ((p1 >> 47) & 1) != 0;
        let firstpix = ((p1 >> 49) & 0x3F) as u32;

        let hscale = if scaled { (p2 & 0xFF) as i32 } else { 0x20 };
        let vscale = if scaled { ((p2 >> 8) & 0xFF) as i32 } else { 0x20 };
        let mut rem = if scaled { ((p2 >> 16) & 0xFF) as i32 } else { 0x20 };

        let x_step = if reflect { -1 } else { 1 };
        let w = line_w as i32;

        if iwidth > 0 && hscale > 0 {
            let bpp: u32 = match depth {
                0 => 1,
                1 => 2,
                2 => 4,
                3 => 8,
                4 => 16,
                5 => 32, // 24bpp stored in 32-bit slots (2 pixels/phrase)
                _ => 16,
            };
            let px_per_phrase = 64 / bpp;
            let px_mask = if bpp == 32 { 0xFFFF_FFFFu64 } else { (1u64 << bpp) - 1 };
            let start_px = (firstpix >> depth.min(5)).min(px_per_phrase - 1);

            let mut h_rem = 0i32;
            let mut phrase_addr = data_addr;

            for ph in 0..iwidth {
                let word = bus.read_phrase(phrase_addr);
                let first_k = if ph == 0 { start_px } else { 0 };

                for k in first_k..px_per_phrase {
                    let shift = 64 - bpp * (k + 1);
                    let raw = ((word >> shift) & px_mask) as u32;

                    h_rem += hscale;
                    while h_rem >= 0x20 {
                        h_rem -= 0x20;
                        if x >= 0 && x < w {
                            if !(trans && raw == 0) {
                                let xi = x as usize;
                                if depth == 5 || vmode_type == 1 {
                                    let r = (raw >> 16) & 0xFF;
                                    let b = (raw >> 8) & 0xFF;
                                    let g = raw & 0xFF;
                                    self.linebuf24[xi] = 0xFF00_0000 | (r << 16) | (g << 8) | b;
                                } else {
                                    let px16 = match depth {
                                        0 => bus.clut[((index << 1) & 0xFE) | (raw as usize & 1)],
                                        1 => bus.clut[((index << 1) & 0xFC) | (raw as usize & 3)],
                                        2 => bus.clut[((index << 1) & 0xF0) | (raw as usize & 0xF)],
                                        3 => bus.clut[raw as usize & 0xFF],
                                        _ => raw as u16,
                                    };
                                    self.linebuf16[xi] = if rmw {
                                        cry16_rmw(self.linebuf16[xi], px16)
                                    } else {
                                        px16
                                    };
                                }
                            }
                        }
                        x += x_step;
                    }
                }
                phrase_addr = phrase_addr.wrapping_add(pitch << 3) & 0x00FF_FFF8;
            }
        }

        // Mutate object's HEIGHT / DATA (and REMAINDER for scaled objects) in DRAM
        let mut data_phrases = (p0 >> 43) & 0x1F_FFFF;
        if scaled {
            rem -= 0x20;
            if vscale <= 0 {
                height = 0;
            } else {
                while rem <= 0 && height > 0 {
                    rem += vscale;
                    data_phrases = data_phrases.wrapping_add(dwidth as u64) & 0x1F_FFFF;
                    height -= 1;
                }
            }
            let new_p2 = (p2 & !0x00FF_0000) | ((rem.clamp(0, 0xFF) as u64) << 16);
            bus.write_phrase_dram(obj_addr + 16, new_p2);
        } else {
            data_phrases = data_phrases.wrapping_add(dwidth as u64) & 0x1F_FFFF;
            height = height.saturating_sub(1);
        }

        let new_p0 = (p0 & !(0x3FFu64 << 14) & !(0x1F_FFFFu64 << 43))
            | ((height as u64) << 14)
            | (data_phrases << 43);
        bus.write_phrase_dram(obj_addr, new_p0);
    }

    pub fn write_ppm(&self, path: &str) -> std::io::Result<()> {
        let mut out = format!("P6\n{} {}\n255\n", self.width, self.height).into_bytes();
        out.reserve(self.width * self.height * 3);
        for &px in &self.framebuffer {
            out.push(((px >> 16) & 0xFF) as u8);
            out.push(((px >> 8) & 0xFF) as u8);
            out.push((px & 0xFF) as u8);
        }
        std::fs::write(path, out)
    }
}
