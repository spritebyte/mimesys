//! DVD audio streaming (DTK): ADPCM music read straight off the disc by the drive and played
//! through the audio interface next to the DSP's output. After Dolphin's StreamADPCM.cpp and
//! DVDInterface.cpp (AdvanceDTK, the AudioStream / RequestAudioStatus commands), GPL-2.0-or-later.
//!
//! A 32-byte block holds 28 stereo samples: byte 0 / 1 are the two channels' filter and
//! shift, bytes 4-31 a nibble of each channel per sample.

use super::disc::DiscImage;

pub const BLOCK: u64 = 32;
pub const SAMPLES_PER_BLOCK: usize = 28;

/// The disc is read through a cache of this many bytes
const CACHE: u64 = 0x8000;

fn decode_sample(bits: i32, q: i32, hist1: &mut i32, hist2: &mut i32) -> i16 {
    let hist = match q >> 4 {
        1 => *hist1 * 0x3C,
        2 => *hist1 * 0x73 - *hist2 * 0x34,
        3 => *hist1 * 0x62 - *hist2 * 0x37,
        _ => 0,
    };
    let hist = ((hist + 0x20) >> 6).clamp(-0x20_0000, 0x1F_FFFF);
    let cur = ((((bits << 12) as i16) >> (q & 0xF)) as i32) * 64 + hist;
    *hist2 = *hist1;
    *hist1 = cur;
    (cur >> 6).clamp(-0x8000, 0x7FFF) as i16
}

#[derive(Default)]
pub struct Adpcm {
    hist: [i32; 4],
}

impl Adpcm {
    pub fn reset(&mut self) { self.hist = [0; 4]; }

    /// One block: 28 samples as Dolphin's DecodeBlock gives them, [first, second] channel
    /// (first: the low nibbles with header byte 0)
    pub fn decode(&mut self, block: &[u8]) -> [[i16; 2]; SAMPLES_PER_BLOCK] {
        let [h1, h2, h3, h4] = &mut self.hist;
        let mut out = [[0i16; 2]; SAMPLES_PER_BLOCK];
        for (i, o) in out.iter_mut().enumerate() {
            let b = block[i + (BLOCK as usize - SAMPLES_PER_BLOCK)] as i32;
            o[0] = decode_sample(b & 0xF, block[0] as i32, h1, h2);
            o[1] = decode_sample(b >> 4, block[1] as i32, h3, h4);
        }
        out
    }
}

/// The drive's audio stream
#[derive(Default)]
pub struct Dtk {
    pub stream: bool,
    stop_at_track_end: bool,
    pub position: u64,
    pub current_start: u64,
    pub current_length: u32,
    next_start: u64,
    next_length: u32,
    adpcm: Adpcm,
    /// decoded samples not yet played, (left, right)
    pending: std::collections::VecDeque<[i16; 2]>,
    cache_at: u64,
    cache: Vec<u8>,
    /// blocks decoded (for the log)
    pub blocks: u64,
}

impl Dtk {
    /// AudioStream (E1): sub 0 = play `length` bytes from `offset` (or queue it as the next
    /// track if one is playing; offset 0, length 0 = stop at the end of this one), sub 1 = stop
    pub fn command(&mut self, sub: u32, offset: u64, length: u32) -> bool {
        match sub {
            0 => {
                if offset == 0 && length == 0 {
                    self.stop_at_track_end = true;
                } else if !self.stop_at_track_end {
                    self.next_start = offset;
                    self.next_length = length;
                    if !self.stream {
                        self.current_start = offset;
                        self.current_length = length;
                        self.position = offset;
                        self.adpcm.reset();
                        self.pending.clear();
                        self.stream = true;
                    }
                }
                true
            }
            1 => {
                self.stop_at_track_end = false;
                self.stream = false;
                true
            }
            _ => false,
        }
    }

    /// RequestAudioStatus (E2): the immediate reply for sub 0-3, None for others
    pub fn status(&self, sub: u32) -> Option<u32> {
        Some(match sub {
            0 => self.stream as u32,
            1 => ((self.position & !0x7FFF) >> 2) as u32,
            2 => (self.current_start >> 2) as u32,
            3 => self.current_length,
            _ => return None,
        })
    }

    /// The next block's place on the disc, moving on to the next track at the end of this one
    /// (Dolphin's AdvanceDTK); None when the stream stops
    fn advance(&mut self) -> Option<u64> {
        if self.position >= self.current_start + self.current_length as u64 {
            self.position = self.next_start;
            self.current_start = self.next_start;
            self.current_length = self.next_length;
            if self.stop_at_track_end {
                self.stop_at_track_end = false;
                self.stream = false;
                return None;
            }
            self.adpcm.reset();
        }
        let at = self.position;
        self.position += BLOCK;
        Some(at)
    }

    fn read_block(&mut self, disc: &mut dyn DiscImage, at: u64) -> [u8; BLOCK as usize] {
        let base = at & !(CACHE - 1);
        if self.cache.is_empty() || self.cache_at != base {
            self.cache = vec![0; CACHE as usize];
            self.cache_at = base;
            if !disc.read(base, &mut self.cache) {
                // (a read past the end: what fits)
                for (k, chunk) in self.cache.chunks_mut(BLOCK as usize).enumerate() {
                    if !disc.read(base + k as u64 * BLOCK, chunk) { chunk.fill(0); }
                }
            }
        }
        let o = (at - base) as usize;
        self.cache[o..o + BLOCK as usize].try_into().unwrap()
    }

    /// `n` stereo samples (left, right) for the AI to play: silence while nothing streams.
    /// Dolphin's mixer takes a decoded pair as (right, left) (its "RL-ordered" samples).
    pub fn take(&mut self, n: usize, disc: Option<&mut Box<dyn DiscImage>>) -> Vec<[i16; 2]> {
        let mut disc = disc;
        while self.pending.len() < n && self.stream {
            let Some(d) = disc.as_mut() else { break };
            let Some(at) = self.advance() else { break };
            let block = self.read_block(d.as_mut(), at);
            for s in self.adpcm.decode(&block) { self.pending.push_back([s[1], s[0]]); }
            self.blocks += 1;
        }
        let mut out: Vec<[i16; 2]> = Vec::with_capacity(n);
        while out.len() < n {
            match self.pending.pop_front() {
                Some(s) => out.push(s),
                None => out.push([0, 0]),
            }
        }
        out
    }
}
