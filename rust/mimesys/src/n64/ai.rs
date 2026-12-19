//! Audio Interface (AI): 2-deep stereo PCM DMA FIFO (`0x0450_0000`) and resampler.

use std::collections::VecDeque;
use serde::{Deserialize, Serialize};
use crate::n64::mi::{Mi, MI_INTR_AI};

const CPU_CLOCK: u64 = 93_750_000;
const VI_NTSC_CLOCK: u64 = 48_681_812;

#[derive(Clone, Serialize, Deserialize)]
pub struct Ai {
    pub dram_addr: u32,
    pub control: u32,
    pub dacrate: u32,
    pub bitrate: u32,
    /// 2-deep DMA queue: front = active transfer `(rdram_addr, remaining_bytes)`.
    pub fifo: VecDeque<(u32, u32)>,
    cycle_accum: u64,
    last_l: f32,
    last_r: f32,

    #[serde(skip)]
    raw_out: Vec<f32>,
    #[serde(skip)]
    audio_out: Vec<f32>,
    #[serde(skip)]
    pub dma_count: u32,
}

impl Default for Ai {
    fn default() -> Self {
        Self::new()
    }
}

impl Ai {
    pub fn new() -> Self {
        Self {
            dram_addr: 0,
            control: 0,
            dacrate: 0,
            bitrate: 0,
            fifo: VecDeque::with_capacity(2),
            cycle_accum: 0,
            last_l: 0.0,
            last_r: 0.0,
            raw_out: Vec::with_capacity(2048),
            audio_out: Vec::with_capacity(2048),
            dma_count: 0,
        }
    }

    pub fn reset(&mut self) {
        self.dram_addr = 0;
        self.control = 0;
        self.dacrate = 0;
        self.bitrate = 0;
        self.fifo.clear();
        self.cycle_accum = 0;
        self.last_l = 0.0;
        self.last_r = 0.0;
        self.raw_out.clear();
        self.audio_out.clear();
        self.dma_count = 0;
    }

    #[inline]
    pub fn source_rate(&self) -> u32 {
        if self.dacrate == 0 {
            32_000
        } else {
            ((VI_NTSC_CLOCK / (self.dacrate as u64 + 1)) as u32).clamp(4_000, 96_000)
        }
    }

    pub fn read32(&self, off: u32) -> u32 {
        match off & 0x1F {
            0x04 => self.fifo.front().map_or(0, |&(_, rem)| rem), // AI_LEN
            0x0C => {
                // AI_STATUS: bit 31/0 = full, bit 30 = busy, bit 25 = DMA enable
                let mut st = 0u32;
                if self.fifo.len() >= 2 {
                    st |= (1 << 31) | 1;
                }
                if !self.fifo.is_empty() {
                    st |= 1 << 30;
                }
                if (self.control & 1) != 0 {
                    st |= 1 << 25;
                }
                st
            }
            _ => 0,
        }
    }

    pub fn write32(&mut self, off: u32, val: u32, mi: &mut Mi) {
        match off & 0x1F {
            0x00 => self.dram_addr = val & 0x00FF_FFF8,
            0x04 => {
                let len = val & 0x0003_FFF8;
                if len == 0 || self.fifo.len() >= 2 {
                    return;
                }
                let was_empty = self.fifo.is_empty();
                self.fifo.push_back((self.dram_addr, len));
                self.dma_count += 1;
                // Hardware raises MI_INTR_AI when a buffer moves into the active DMA latch
                if was_empty {
                    mi.raise_intr(MI_INTR_AI);
                }
            }
            0x08 => self.control = val & 1,
            0x0C => mi.clear_intr(MI_INTR_AI),
            0x10 => self.dacrate = val & 0x3FFF,
            0x14 => self.bitrate = val & 0x0F,
            _ => {}
        }
    }

    /// Advance AI DMA by `cpu_cycles` (93.75 MHz) and pull big-endian 16-bit stereo samples.
    pub fn step(&mut self, cpu_cycles: u64, rdram: &[u8], mi: &mut Mi) {
        if self.fifo.is_empty() || (self.control & 1) == 0 {
            return;
        }
        let sr = self.source_rate() as u64;
        self.cycle_accum += cpu_cycles * sr;
        let mask = rdram.len() - 1;

        while self.cycle_accum >= CPU_CLOCK {
            self.cycle_accum -= CPU_CLOCK;
            let Some((addr, rem)) = self.fifo.front_mut() else {
                break;
            };
            if *rem >= 4 {
                let o = (*addr as usize) & mask & !3;
                let l = i16::from_be_bytes([rdram[o], rdram[(o + 1) & mask]]) as f32 / 32768.0;
                let r = i16::from_be_bytes([rdram[(o + 2) & mask], rdram[(o + 3) & mask]]) as f32 / 32768.0;
                self.last_l = l;
                self.last_r = r;
                self.raw_out.push(l);
                self.raw_out.push(r);
                *addr = addr.wrapping_add(4) & 0x00FF_FFFF;
                *rem -= 4;
            }
            if *rem < 4 {
                self.fifo.pop_front();
                if !self.fifo.is_empty() {
                    mi.raise_intr(MI_INTR_AI);
                }
            }
        }
    }

    /// Resample this frame's collected AI samples to `target_rate` (44.1 kHz).
    pub fn finish_frame(&mut self, target_rate: u32, rate_adjust: f32) {
        let target = ((target_rate as f32 / 60.0) * rate_adjust).round().max(1.0) as usize;
        let have = self.raw_out.len() / 2;
        self.audio_out.clear();
        self.audio_out.reserve(target * 2);

        if have == 0 {
            self.audio_out.resize(target * 2, 0.0);
        } else if have == target {
            self.audio_out.extend_from_slice(&self.raw_out);
        } else {
            let step = have as f32 / target as f32;
            for i in 0..target {
                let pos = (i as f32 * step).min((have - 1) as f32);
                let idx = pos as usize;
                let frac = pos - idx as f32;
                let next = (idx + 1).min(have - 1);
                let l = self.raw_out[idx * 2] * (1.0 - frac) + self.raw_out[next * 2] * frac;
                let r = self.raw_out[idx * 2 + 1] * (1.0 - frac) + self.raw_out[next * 2 + 1] * frac;
                self.audio_out.push(l);
                self.audio_out.push(r);
            }
        }
        self.raw_out.clear();
    }

    pub fn drain_audio(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.audio_out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_double_buffered_dma_and_resampling() {
        let mut ai = Ai::new();
        let mut mi = Mi::new();
        let mut rdram = vec![0u8; 0x10000];

        // Fill buffer 1 @ 0x1000 and buffer 2 @ 0x2000 with constant stereo samples
        for i in 0..64 {
            rdram[0x1000 + i * 4..0x1000 + i * 4 + 2].copy_from_slice(&16384i16.to_be_bytes());
            rdram[0x1000 + i * 4 + 2..0x1000 + i * 4 + 4].copy_from_slice(&(-16384i16).to_be_bytes());
            rdram[0x2000 + i * 4..0x2000 + i * 4 + 2].copy_from_slice(&8192i16.to_be_bytes());
            rdram[0x2000 + i * 4 + 2..0x2000 + i * 4 + 4].copy_from_slice(&(-8192i16).to_be_bytes());
        }

        ai.write32(0x10, 1520, &mut mi); // ~32 kHz
        ai.write32(0x08, 1, &mut mi);    // DMA enable

        // Queue buffer 1 -> raises MI_INTR_AI immediately
        ai.write32(0x00, 0x1000, &mut mi);
        ai.write32(0x04, 256, &mut mi);
        assert_ne!(mi.intr & MI_INTR_AI, 0);
        ai.write32(0x0C, 0, &mut mi); // ack IRQ

        // Queue buffer 2 -> FIFO full
        ai.write32(0x00, 0x2000, &mut mi);
        ai.write32(0x04, 256, &mut mi);
        assert_ne!(ai.read32(0x0C) & (1 << 31), 0);

        // Step ~1 frame -> drains buffer 1, swaps buffer 2 in, raises MI_INTR_AI again
        ai.step(CPU_CLOCK / 60, &rdram, &mut mi);
        assert_ne!(mi.intr & MI_INTR_AI, 0);

        ai.finish_frame(44_100, 1.0);
        let out = ai.drain_audio();
        assert_eq!(out.len(), 735 * 2);
        assert!(out[0] > 0.4 && out[1] < -0.4);
    }
}
