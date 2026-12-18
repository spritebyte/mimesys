use serde::{Deserialize, Serialize};
use crate::threedo::xbus::Xbus;
use crate::threedo::dspp::Dspp;

pub const FRAME_W: usize = 320;
pub const FRAME_H: usize = 240;
pub const TOTAL_LINES: u16 = 263; // NTSC

// INT0 bit masks
pub const IRQ0_V0: u32 = 1 << 0;
pub const IRQ0_V1: u32 = 1 << 1;
pub const IRQ0_EXP: u32 = 1 << 2;        // XBUS / Expansion
pub const IRQ0_TIMER_BASE: u32 = 1 << 3; // Odd timers 1,3,5,7,9,11,13,15 -> bits 3..10
pub const IRQ1_BADBITS: u32 = 1 << 8;
pub const IRQ0_EXPDMA: u32 = 1 << 29;    // XBUS DMA complete
pub const IRQ0_SECOND_PRI: u32 = 1 << 31;

fn blank_fb() -> Vec<u8> { vec![0; FRAME_W * FRAME_H * 4] }

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Timer {
    pub count: u16,
    pub backup: u16,
    pub flags: u8, // bit 0: enable, bit 1: reload, bit 2: cascade, bit 3: flg
}

#[derive(Serialize, Deserialize)]
pub struct Clio {
    pub csysbits: u32,
    pub vint0: u16,
    pub vint1: u16,
    pub cstatbits: u32,
    pub adbio: u32,
    pub adbctl: u32,

    // Beam counters
    pub hcnt: u16,
    pub vcnt: u16,
    pub field: bool,

    // Interrupts (all routed to ARM60 FIQ)
    pub irq0_bits: u32,
    pub irq0_mask: u32,
    pub irq1_bits: u32,
    pub irq1_mask: u32,

    // 16 hardware timers
    pub timers: [Timer; 16],
    pub timer_prescale: u32,
    timer_accum: u32,

    // DMA enable bitmask (bit 21 = VDL, bit 20 = XBUS)
    pub dma_enable: u32,

    // LFSR RNG
    rng: u32,

    // VDL CLUTs (32 entries each for R, G, B) + background color
    clut_r: [u8; 32],
    clut_g: [u8; 32],
    clut_b: [u8; 32],
    bg_color: [u8; 4],

    #[serde(skip, default = "blank_fb")]
    pub framebuffer: Vec<u8>,
    #[serde(skip)]
    audio_out: Vec<f32>,
    #[serde(skip)]
    pub irq_clears: u32,
    #[serde(skip)]
    pub irq0_counts: [u32; 32],
    #[serde(skip)]
    pub irq1_clears: u32,
    #[serde(skip)]
    pub dipir_reset: bool,
    pub dspp: Dspp,
}

impl Clio {
    pub fn new() -> Self {
        let mut c = Self {
            csysbits: 0,
            vint0: 0,
            vint1: 240,
            cstatbits: 0x01, // Power-on reset bit
            adbio: 0,
            adbctl: 0,
            hcnt: 0,
            vcnt: 0,
            field: false,
            irq0_bits: 0,
            irq0_mask: 0,
            irq1_bits: 0,
            irq1_mask: 0,
            timers: [Timer::default(); 16],
            timer_prescale: 63,
            timer_accum: 0,
            dma_enable: 0,
            rng: 0x1234_5678,
            clut_r: [0; 32],
            clut_g: [0; 32],
            clut_b: [0; 32],
            bg_color: [0, 0, 0, 255],
            framebuffer: blank_fb(),
            audio_out: Vec::with_capacity(2048),
            irq_clears: 0, irq1_clears: 0,
            irq0_counts: [0; 32],
            dipir_reset: false,
            dspp: Dspp::new(),
        };
        c.reset_clut();
        c
    }

    pub fn reset(&mut self) {
        self.irq0_bits = 0;
        self.irq0_mask = 0;
        self.irq1_bits = 0;
        self.irq1_mask = 0;
        self.timers = [Timer::default(); 16];
        self.timer_accum = 0;
        self.dma_enable = 0;
        self.hcnt = 0;
        self.vcnt = 0;
        self.field = false;
        self.cstatbits = 0x01;
        self.reset_clut();
        self.framebuffer.fill(0);
        self.audio_out.clear();
        self.dipir_reset = false;
        self.dspp.reset();
    }

    fn reset_clut(&mut self) {
        for i in 0..32 {
            let v = (i * 255 / 31) as u8;
            self.clut_r[i] = v;
            self.clut_g[i] = v;
            self.clut_b[i] = v;
        }
        self.bg_color = [0, 0, 0, 255];
    }

    #[inline]
    pub fn irq0_effective(&self) -> u32 {
        let mut v = self.irq0_bits;
        if (self.irq1_bits & self.irq1_mask) != 0 {
            v |= IRQ0_SECOND_PRI;
        }
        v
    }

    #[inline]
    pub fn irq0_mask_effective(&self) -> u32 {
        self.irq0_mask | IRQ0_SECOND_PRI
    }

    #[inline]
    pub fn fiq_pending(&self) -> bool {
        (self.irq0_effective() & self.irq0_mask_effective()) != 0
    }

    pub fn raise_irq1(&mut self, bit: u32) {
        self.irq1_bits |= 1u32 << bit;
        if (self.irq1_bits & self.irq1_mask) != 0 {
            self.irq0_bits |= 1u32 << 30;
        }
    }

    /// Advance scanline counter and fire VINT0 / VINT1 when matched.
    pub fn start_line(&mut self, line: u16) {
        self.vcnt = line;
        self.hcnt = 0;
        if line == 0 {
            self.field = !self.field;
        }
        if line == self.vint0 {
            self.irq0_bits |= IRQ0_V0;
        }
        if line == self.vint1 {
            self.irq0_bits |= IRQ0_V1;
        }
    }

    /// Step CLIO's 16 timers (62.5 kHz at prescale=80 -> 200 CPU cycles/tick at 12.5 MHz).
    pub fn step_timers(&mut self, cpu_cycles: u32) {
        let period = (((self.timer_prescale & 0xFF).max(1)) * 5 / 2).max(1);
        self.timer_accum += cpu_cycles;
        while self.timer_accum >= period {
            self.timer_accum -= period;
            let mut prev_underflow = false;
            for i in 0..16 {
                let flags = self.timers[i].flags;
                let enabled = flags & 1 != 0;
                let cascade = flags & 4 != 0;
                let tick = enabled && (!cascade || prev_underflow);
                prev_underflow = false;

                if !tick {
                    continue;
                }
                if self.timers[i].count == 0 {
                    prev_underflow = true;
                    // Odd timers (1, 3, ..., 15) raise INT0 bits 3..10
                    if i & 1 == 1 {
                        self.irq0_bits |= 1u32 << (10 - (i / 2));
                    }
                    if flags & 2 != 0 {
                        self.timers[i].count = self.timers[i].backup;
                    } else {
                        self.timers[i].flags &= !1; // One-shot stops
                    }
                } else {
                    self.timers[i].count -= 1;
                }
            }
        }
    }

    fn next_rng(&mut self) -> u32 {
        let bit = ((self.rng >> 31) ^ (self.rng >> 21) ^ (self.rng >> 1) ^ self.rng) & 1;
        self.rng = (self.rng << 1) | bit;
        self.rng
    }

    pub fn read32(&mut self, addr: u32, xbus: &mut Xbus) -> (u32, bool) {
        let off = addr & 0xFFFF;

        let val = match off {
            0x0000 => 0x0202_0000, // CLIO revision ID (Green/Anvil)
            0x0004 => self.csysbits,
            0x0008 => self.vint0 as u32,
            0x000C => self.vint1 as u32,
            0x0024 => 0, // AUDOUT
            0x0028 => self.cstatbits,
            0x002C => 0,    // WATCHDOG
            0x0030 => self.hcnt as u32,
            0x0034 => (self.vcnt as u32) | ((self.field as u32) << 11),
            0x003C => self.next_rng(),
            0x0040 | 0x0044 => self.irq0_effective(),
            0x0048 | 0x004C => self.irq0_mask_effective(),
            0x0058 => 0,
            0x0060 | 0x0064 => self.irq1_bits,
            0x0068 | 0x006C => self.irq1_mask,
            0x0080 => self.adbio,
            0x0084 => self.adbctl,
            0x0088 => 0, // EXPCTL (XBUS control)
            0x0100..=0x017F => {
                let idx = ((off - 0x0100) >> 3) as usize;
                if off & 4 == 0 {
                    self.timers[idx].count as u32
                } else {
                    self.timers[idx].backup as u32
                }
            }
            0x0200 | 0x0204 => self.pack_timer_flags(0),
            0x0208 | 0x020C => self.pack_timer_flags(8),
            0x0220 => self.timer_prescale,
            0x0304 | 0x0308 => self.dma_enable,
            0x0400..=0x05FF => {
                let v = xbus.read32(addr);
                if xbus.take_irq() {
                    self.irq0_bits |= IRQ0_EXP;
                }
                v
            }
            0x17D0 => self.dspp.host_read_sema(),
            0x17D4 => self.dspp.sema_ack_data as u32,
            0x17FC => self.dspp.running as u32,
            0x1800..=0x1FFF => {
                let idx = ((off - 0x1800) >> 1) as usize;
                let hi = self.dspp.nram.get(idx).copied().unwrap_or(0) as u32;
                let lo = self.dspp.nram.get(idx + 1).copied().unwrap_or(0) as u32;
                (hi << 16) | lo
            }
            0x2000..=0x2FFF => {
                let idx = ((off - 0x2000) >> 2) as usize;
                self.dspp.nram.get(idx).copied().unwrap_or(0) as u32
            }
            0x3000..=0x30FF => {
                let idx = ((off - 0x3000) >> 1) as usize;
                let hi = self.dspp.ei.get(idx).copied().unwrap_or(0) as u32;
                let lo = self.dspp.ei.get(idx + 1).copied().unwrap_or(0) as u32;
                (hi << 16) | lo
            }
            0x3800..=0x39FF => {
                let idx = ((off - 0x3800) >> 1) as usize;
                let hi = self.dspp.eo.get(idx).copied().unwrap_or(0) as u32;
                let lo = self.dspp.eo.get(idx + 1).copied().unwrap_or(0) as u32;
                (hi << 16) | lo
            }
            0x3400..=0x35FF => {
                let idx = ((off - 0x3400) >> 2) as usize;
                self.dspp.ei.get(idx).copied().unwrap_or(0) as u32
            }
            0x3C00..=0x3FFF => {
                let idx = ((off - 0x3C00) >> 2) as usize;
                self.dspp.eo.get(idx).copied().unwrap_or(0) as u32
            }
            0x1700..=0x3FFF => 0,
            0xC000..=0xC0FF => 0,   // Uncle / FMV probe (not installed)
            _ => return (0, false),
        };
        (val, true)
    }

    pub fn write32(&mut self, addr: u32, val: u32, xbus: &mut Xbus) -> bool {
        let off = addr & 0xFFFF;

        match off {
            0x0004 => self.csysbits = val,
            0x0008 => self.vint0 = (val & 0x3FF) as u16,
            0x000C => self.vint1 = (val & 0x3FF) as u16,
            0x0024 => {} // AUDOUT
            0x0028 => {
                if (val & 0x30) != 0 {
                    self.cstatbits = 0x40; // DIPIR reset flag for ROM @ 0x03000098
                    self.dipir_reset = true;
                } else {
                    self.cstatbits = val;
                }
            }
            0x002C => {} // WATCHDOG reset
            0x0038 => self.rng = val,
            0x0040 => self.irq0_bits |= val,
            0x0044 => {
                let cleared = self.irq0_bits & val;
                self.irq0_bits &= !val;
                self.irq_clears += 1;
                for bit in 0..32 {
                    if (cleared & (1 << bit)) != 0 {
                        self.irq0_counts[bit] += 1;
                    }
                }
            }
            0x0048 => self.irq0_mask |= val,
            0x004C => self.irq0_mask &= !val,
            0x0058 => { },
            0x0060 => {
                self.irq1_bits |= val;
                if (self.irq1_bits & self.irq1_mask) != 0 {
                    self.irq0_bits |= 1u32 << 30;
                }
            },
            0x0064 => { 
                self.irq1_bits &= !val;
                self.irq1_clears += 1;
                if (self.irq1_bits & self.irq1_mask) != 0 {
                    self.irq0_bits |= 1u32 << 30;
                } else {
                    self.irq0_bits &= !(1u32 << 30);
                }
            }
            0x0068 => {
                self.irq1_mask |= val;
                if (self.irq1_bits & self.irq1_mask) != 0 {
                    self.irq0_bits |= 1u32 << 30;
                }
            },
            0x006C => {
                self.irq1_mask &= !val;
                if (self.irq1_bits & self.irq1_mask) == 0 {
                    self.irq0_bits &= !(1u32 << 30);
                }
            }
            0x0080 => self.adbio = val,
            0x0084 => self.adbctl = val,
            0x0088 => {} // EXPCTL
            0x0100..=0x017F => {
                let idx = ((off - 0x0100) >> 3) as usize;
                if off & 4 == 0 {
                    self.timers[idx].count = (val & 0xFFFF) as u16;
                } else {
                    self.timers[idx].backup = (val & 0xFFFF) as u16;
                }
            }
            0x0200 => self.set_timer_flags(0, val, true),
            0x0204 => self.set_timer_flags(0, val, false),
            0x0208 => self.set_timer_flags(8, val, true),
            0x020C => self.set_timer_flags(8, val, false),
            0x0220 => self.timer_prescale = val & 0xFF,
            0x0300 => self.dspp.flush_fifos(val),
            0x0304 => self.dma_enable |= val,
            0x0308 => self.dma_enable &= !val,
            0x0400..=0x05FF => {
                xbus.write32(addr, val);
                if xbus.take_irq() {
                    self.irq0_bits |= IRQ0_EXP;
                }
            }
            0x17D0 => self.dspp.host_write_sema(val),
            0x17E8 => self.dspp.reset_core(),
            0x17FC => {
                self.dspp.running = (val & 1) != 0;
                if !self.dspp.running {
                    self.dspp.reset_core();
                }
            }
            0x1800..=0x1FFF => {
                let idx = ((off - 0x1800) >> 1) as usize;
                if idx + 1 < self.dspp.nram.len() {
                    self.dspp.nram[idx] = (val >> 16) as u16;
                    self.dspp.nram[idx + 1] = (val & 0xFFFF) as u16;
                }
            }
            0x2000..=0x2FFF => {
                let idx = ((off - 0x2000) >> 2) as usize;
                if idx < self.dspp.nram.len() {
                    self.dspp.nram[idx] = (val & 0xFFFF) as u16;
                }
            }
            0x3000..=0x30FF => {
                let idx = ((off - 0x3000) >> 1) as usize;
                if idx + 1 < self.dspp.ei.len() {
                    self.dspp.ei[idx] = (val >> 16) as u16;
                    self.dspp.ei[idx + 1] = (val & 0xFFFF) as u16;
                }
            }
            0x3400..=0x35FF => {
                let idx = ((off - 0x3400) >> 2) as usize;
                if let Some(slot) = self.dspp.ei.get_mut(idx) {
                    *slot = (val & 0xFFFF) as u16;
                }
            }
            0x1700..=0x3FFF => {}
            0xC000..=0xC0FF => {}   // Uncle / FMV probe
            _ => return false,
        }
        true
    }

    fn pack_timer_flags(&self, base: usize) -> u32 {
        let mut out = 0u32;
        for i in 0..8 {
            out |= (self.timers[base + i].flags as u32 & 0xF) << (i * 4);
        }
        out
    }

    fn set_timer_flags(&mut self, base: usize, val: u32, set: bool) {
        for i in 0..8 {
            let bits = ((val >> (i * 4)) & 0xF) as u8;
            if set {
                self.timers[base + i].flags |= bits;
            } else {
                self.timers[base + i].flags &= !bits;
            }
        }
    }

    /// Walk the 3DO Video Display List starting at `vdl_addr` (from MADAM 0x0580)
    /// and render up to 240 active lines into `self.framebuffer`.
    pub fn render_vdl(&mut self, dram: &[u8], vram: &[u8], vdl_addr: u32) {
        if vdl_addr == 0 {
            self.framebuffer.fill(0);
            return;
        }
        let read_mem32 = |addr: u32| -> u32 {
            let a = (addr & !3) as usize;
            if a < dram.len() {
                u32::from_be_bytes([dram[a], dram[a + 1], dram[a + 2], dram[a + 3]])
            } else if a >= 0x0020_0000 && a - 0x0020_0000 + 4 <= vram.len() {
                let o = a - 0x0020_0000;
                u32::from_be_bytes([vram[o], vram[o + 1], vram[o + 2], vram[o + 3]])
            } else {
                0
            }
        };

        let mut cur = vdl_addr;
        let mut vdl_line = 0usize;
        let mut guard = 0;
        let mut fb_addr = 0u32;
        let mut clut_bypass = false;
        let stride_bytes = (FRAME_W * 4) as u32;
        let vram_mask = vram.len() - 1;

        while vdl_line < 16 + FRAME_H && cur != 0 && guard < 512 {
            guard += 1;
            let dma_ctrl = read_mem32(cur);
            let cur_fb = read_mem32(cur.wrapping_add(4));
            let _prev_fb = read_mem32(cur.wrapping_add(8));
            let next_raw = read_mem32(cur.wrapping_add(12));

            let raw_lines = (dma_ctrl & 0x1FF) as usize;
            let cmd_words = ((dma_ctrl >> 9) & 0x3F) as usize;
            let ld_cur = (dma_ctrl & (1 << 16)) != 0;
            let rel_next = (dma_ctrl & (1 << 18)) != 0;
            let dma_en = (dma_ctrl & (1 << 21)) != 0;

            if ld_cur {
                fb_addr = cur_fb;
            }

            let next_addr = if rel_next {
                cur.wrapping_add(16 + (cmd_words as u32) * 4).wrapping_add(next_raw)
            } else {
                next_raw
            };
            let lines = if raw_lines == 0 {
                if vdl_line == 0 && next_addr != 0 && next_addr != cur {
                    0
                } else {
                    (16 + FRAME_H).saturating_sub(vdl_line)
                }
            } else {
                raw_lines
            };

            for i in 0..cmd_words {
                let w = read_mem32(cur.wrapping_add(16 + (i as u32) * 4));
                match w >> 24 {
                    0x00..=0x1F => {
                        let idx = (w >> 24) as usize;
                        self.clut_r[idx] = ((w >> 16) & 0xFF) as u8;
                        self.clut_g[idx] = ((w >> 8) & 0xFF) as u8;
                        self.clut_b[idx] = (w & 0xFF) as u8;
                    }
                    0xC0..=0xCF => {
                        clut_bypass = (w & 0x0200_0000) != 0;
                    }
                    0xE0 => {
                        self.bg_color = [
                            ((w >> 16) & 0xFF) as u8,
                            ((w >> 8) & 0xFF) as u8,
                            (w & 0xFF) as u8,
                            255,
                        ];
                    }
                    _ => {}
                }
            }

            for _ in 0..lines {
                if vdl_line >= 16 + FRAME_H {
                    break;
                }
                if vdl_line >= 16 {
                    let y = vdl_line - 16;
                    let dst_row = y * FRAME_W * 4;
                    if !dma_en || fb_addr < 0x0020_0000 {
                        for x in 0..FRAME_W {
                            let d = dst_row + x * 4;
                            self.framebuffer[d..d + 4].copy_from_slice(&self.bg_color);
                        }
                    } else {
                        let base = (fb_addr - 0x0020_0000) as usize;
                        for x in 0..FRAME_W {
                            let off = (base + x * 4) & vram_mask;
                            let px = u16::from_be_bytes([vram[off], vram[(off + 1) & vram_mask]]);
                            let (r, g, b) = if clut_bypass && (px & 0x8000) != 0 {
                                let r5 = ((px >> 10) & 0x1F) as u8;
                                let g5 = ((px >> 5) & 0x1F) as u8;
                                let b5 = (px & 0x1F) as u8;
                                ((r5 << 3) | (r5 >> 2), (g5 << 3) | (g5 >> 2), (b5 << 3) | (b5 >> 2))
                            } else {
                                (
                                    self.clut_r[((px >> 10) & 0x1F) as usize],
                                    self.clut_g[((px >> 5) & 0x1F) as usize],
                                    self.clut_b[(px & 0x1F) as usize],
                                )
                            };
                            let d = dst_row + x * 4;
                            self.framebuffer[d..d + 4].copy_from_slice(&[r, g, b, 255]);
                        }
                    }
                }
                if dma_en && fb_addr >= 0x0020_0000 {
                    if (fb_addr & 2) == 0 {
                        fb_addr = fb_addr.wrapping_add(2);
                    } else {
                        fb_addr = (fb_addr - 2).wrapping_add(stride_bytes);
                    }
                }
                vdl_line += 1;
            }

            cur = next_addr;
        }
    }

    pub fn push_audio_sample(&mut self, l: i16, r: i16) {
        self.audio_out.push(l as f32 / 32768.0);
        self.audio_out.push(r as f32 / 32768.0);
    }

    pub fn generate_audio_frame(&mut self, sample_rate: u32, rate_adjust: f32) {
        let target = ((sample_rate as f32 / 60.0) * rate_adjust).round().max(1.0) as usize;
        let have = self.audio_out.len() / 2;
        if have == 0 {
            self.audio_out.resize(target * 2, 0.0);
        } else if have != target {
            let mut resampled = Vec::with_capacity(target * 2);
            let step = have as f32 / target as f32;
            for i in 0..target {
                let pos = (i as f32 * step).min((have - 1) as f32);
                let idx = pos as usize;
                let frac = pos - idx as f32;
                let next = (idx + 1).min(have - 1);
                let l = self.audio_out[idx * 2] * (1.0 - frac) + self.audio_out[next * 2] * frac;
                let r = self.audio_out[idx * 2 + 1] * (1.0 - frac) + self.audio_out[next * 2 + 1] * frac;
                resampled.push(l);
                resampled.push(r);
            }
            self.audio_out = resampled;
        }
    }

    pub fn drain_audio(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.audio_out)
    }

    pub fn take_dipir_reset(&mut self) -> bool {
        std::mem::take(&mut self.dipir_reset)
    }
}