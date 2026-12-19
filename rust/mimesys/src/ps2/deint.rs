//! Deinterlacing for games that draw each field on its own (SMODE2 INT=1, FFMD=1):
//! the GS shows a 224-line picture each vsync, alternately on the even and the odd
//! lines of the TV. Off shows each field line-doubled (it shakes a little and thin
//! text loses half its lines); weave puts this field and the last one together
//! (sharp, but moving things comb); blend weaves and then averages each pair of
//! lines (no combing, a little softer). PCSX2 does the same kinds of thing.

/// 0 off, 1 weave, 2 blend
pub const OFF: u8 = 0;
pub const WEAVE: u8 = 1;
pub const BLEND: u8 = 2;

/// PS2_DEINTERLACE=0/1/2 sets the mode whatever the frontend asks for
pub fn env_mode() -> Option<u8> {
    static M: std::sync::OnceLock<Option<u8>> = std::sync::OnceLock::new();
    *M.get_or_init(|| std::env::var("PS2_DEINTERLACE").ok().and_then(|v| v.trim().parse().ok()).filter(|&m: &u8| m <= BLEND))
}

/// Whether these display registers show one field per vsync (SMODE2 is pregs[2])
pub fn field_mode(smode2: u64, h: usize) -> bool { smode2 & 3 == 3 && h > 0 && h <= 256 }

#[derive(Default)]
pub struct Deint {
    /// the last field shown (RGBA8), its size and parity (true = odd lines)
    prev: Vec<u8>,
    prev_wh: (usize, usize),
    prev_field: Option<bool>,
    out: Vec<u8>,
}

impl Deint {
    /// Turn `frame` (w x h, read in field `field`) into the picture to show, and its size.
    /// Pictures that aren't fields, and mode off, are left alone.
    pub fn apply(&mut self, frame: &mut Vec<u8>, w: usize, h: usize, field: bool, fields: bool, mode: u8) -> (usize, usize) {
        if mode == OFF || !fields || frame.len() < w * h * 4 {
            self.prev_field = None;
            return (w, h);
        }
        let row = w * 4;
        // the other field: the last one if it is the other parity and the same size,
        // else this one again (line doubling, the same as off for this picture)
        let other_ok = self.prev_field == Some(!field) && self.prev_wh == (w, h) && self.prev.len() >= w * h * 4;
        self.out.clear();
        self.out.resize(row * h * 2, 0);
        for y in 0..h {
            let cur = &frame[y * row..(y + 1) * row];
            let oth = if other_ok { &self.prev[y * row..(y + 1) * row] } else { cur };
            let (even, odd) = if field { (oth, cur) } else { (cur, oth) };
            self.out[2 * y * row..(2 * y + 1) * row].copy_from_slice(even);
            self.out[(2 * y + 1) * row..(2 * y + 2) * row].copy_from_slice(odd);
        }
        if mode == BLEND && other_ok {
            // each line averaged with the one below (the last line stays)
            for y in 0..2 * h - 1 {
                let (a, b) = self.out[y * row..(y + 2) * row].split_at_mut(row);
                for (pa, pb) in a.chunks_exact_mut(4).zip(b.chunks_exact(4)) {
                    let x = u32::from_le_bytes([pa[0], pa[1], pa[2], pa[3]]);
                    let z = u32::from_le_bytes([pb[0], pb[1], pb[2], pb[3]]);
                    // rounded up, so two equal lines stay the same
                    let m = (x | z) - (((x ^ z) & 0xFEFE_FEFE) >> 1);
                    pa.copy_from_slice(&m.to_le_bytes());
                }
            }
        }
        // keep this field for the next picture, show the woven one
        std::mem::swap(&mut self.prev, frame);
        self.prev.truncate(w * h * 4);
        self.prev_wh = (w, h);
        self.prev_field = Some(field);
        frame.clear();
        frame.extend_from_slice(&self.out);
        super::cstat::note(super::cstat::DEINT, 2 * self.out.len());
        (w, h * 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A w x h field whose every pixel is `v`
    fn field(w: usize, h: usize, v: u8) -> Vec<u8> { vec![v; w * h * 4] }

    fn line(f: &[u8], w: usize, y: usize) -> u8 { f[y * w * 4] }

    #[test]
    fn weave_puts_even_and_odd_fields_on_their_lines() {
        let mut d = Deint::default();
        let mut f = field(4, 3, 10);
        // the first field has no partner: line-doubled
        assert_eq!(d.apply(&mut f, 4, 3, false, true, WEAVE), (4, 6));
        assert!((0..6).all(|y| line(&f, 4, y) == 10));
        // the odd field after it: odd lines from it, even lines from the even one
        let mut g = field(4, 3, 200);
        assert_eq!(d.apply(&mut g, 4, 3, true, true, WEAVE), (4, 6));
        assert_eq!((0..6).map(|y| line(&g, 4, y)).collect::<Vec<_>>(), [10, 200, 10, 200, 10, 200]);
        // and the next even field keeps the odd one's lines
        let mut e = field(4, 3, 50);
        d.apply(&mut e, 4, 3, false, true, WEAVE);
        assert_eq!((0..6).map(|y| line(&e, 4, y)).collect::<Vec<_>>(), [50, 200, 50, 200, 50, 200]);
    }

    #[test]
    fn blend_averages_the_lines_and_keeps_still_pictures() {
        let mut d = Deint::default();
        let mut f = field(2, 2, 10);
        d.apply(&mut f, 2, 2, false, true, BLEND);
        let mut g = field(2, 2, 20);
        d.apply(&mut g, 2, 2, true, true, BLEND);
        assert_eq!((0..4).map(|y| line(&g, 2, y)).collect::<Vec<_>>(), [15, 15, 15, 20]);
        // two identical fields come out unchanged
        let mut d = Deint::default();
        let (mut a, mut b) = (field(2, 2, 77), field(2, 2, 77));
        d.apply(&mut a, 2, 2, false, true, BLEND);
        d.apply(&mut b, 2, 2, true, true, BLEND);
        assert!(b.iter().all(|&v| v == 77));
    }

    #[test]
    fn frames_and_off_are_left_alone() {
        let mut d = Deint::default();
        let mut f = field(4, 4, 9);
        assert_eq!(d.apply(&mut f, 4, 4, false, false, WEAVE), (4, 4));
        assert_eq!(d.apply(&mut f, 4, 4, true, true, OFF), (4, 4));
        assert_eq!(f.len(), 4 * 4 * 4);
        assert!(field_mode(3, 224) && !field_mode(1, 224) && !field_mode(3, 448));
    }

    #[test]
    fn the_same_parity_twice_is_line_doubled() {
        // a game that misses a vsync shows the same field again: no weave with itself
        let mut d = Deint::default();
        let mut f = field(2, 2, 10);
        d.apply(&mut f, 2, 2, false, true, WEAVE);
        let mut g = field(2, 2, 90);
        d.apply(&mut g, 2, 2, false, true, WEAVE);
        assert!((0..4).all(|y| line(&g, 2, y) == 90));
    }
}
