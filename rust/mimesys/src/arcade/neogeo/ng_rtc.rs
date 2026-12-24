//! NEC uPD4990A calendar (the MVS's clock), serial mode, as the BIOS drives it: commands
//! are shifted into a 4-bit register and take effect on STB; TIME READ copies the clock
//! into the 48-bit shift register, SHIFT clocks it out on DATA OUT, TIME SET loads it.
//! TP is a square wave (64 Hz after a register hold, or as the TP commands set it), DATA OUT
//! a 1 Hz square wave outside shift mode. After MAME machine/upd1990a.cpp (BSD-3-Clause,
//! Curt Coder). Time runs on emulated time, started from the host's clock (UTC).

use serde::{Deserialize, Serialize};

const MODE_HOLD: u8 = 0;
const MODE_SHIFT: u8 = 1;
const MODE_TIME_SET: u8 = 2;
const MODE_TIME_READ: u8 = 3;

#[derive(Clone, Serialize, Deserialize)]
pub struct NgRtc {
    /// BCD: seconds, minutes, hours, day, month << 4 | weekday, year
    time: [u8; 6],
    /// 48 bits of data and the 4-bit command register
    shift: [u8; 7],
    mode: u8,
    clk: bool,
    stb: bool,
    data_in: bool,
    shifted_out: bool,
    /// TP half period in microseconds (0 = held low)
    tp_half_us: u64,
    /// microseconds of emulated time, and into the current second
    now_us: u64,
    sub_us: u64,
}

fn bcd(v: u32) -> u8 { ((v / 10) << 4 | v % 10) as u8 }
fn unbcd(v: u8) -> u32 { (v >> 4) as u32 * 10 + (v & 15) as u32 }

/// (year, month, day, weekday 0 = Sunday) of a day count since 1970-01-01
fn civil(days: i64) -> (i64, u32, u32, u32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d, (days + 4).rem_euclid(7) as u32)
}

fn days_in(month: u32, year: u32) -> u32 {
    match month {
        2 => if year % 4 == 0 { 29 } else { 28 },
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

impl NgRtc {
    pub fn new() -> Self {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
        Self::at(secs)
    }

    /// The clock set to `secs` since 1970 (UTC).
    pub fn at(secs: i64) -> Self {
        let (y, m, d, wd) = civil(secs.div_euclid(86400));
        let s = secs.rem_euclid(86400);
        Self {
            time: [bcd((s % 60) as u32), bcd((s / 60 % 60) as u32), bcd((s / 3600) as u32), bcd(d), (m << 4 | wd) as u8, bcd((y % 100) as u32)],
            shift: [0; 7], mode: MODE_HOLD, clk: false, stb: false, data_in: false, shifted_out: false,
            tp_half_us: 1_000_000 / 128, now_us: 0, sub_us: 0,
        }
    }

    /// Advance by `us` microseconds.
    pub fn advance(&mut self, us: u64) {
        self.now_us += us;
        self.sub_us += us;
        while self.sub_us >= 1_000_000 {
            self.sub_us -= 1_000_000;
            if self.mode != MODE_TIME_SET { self.tick_second(); }
        }
    }

    fn tick_second(&mut self) {
        let t = &mut self.time;
        let mut sec = unbcd(t[0]) + 1;
        if sec < 60 { t[0] = bcd(sec); return; }
        sec = 0;
        t[0] = bcd(sec);
        let min = unbcd(t[1]) + 1;
        if min < 60 { t[1] = bcd(min); return; }
        t[1] = 0;
        let hour = unbcd(t[2]) + 1;
        if hour < 24 { t[2] = bcd(hour); return; }
        t[2] = 0;
        let wd = ((t[4] & 0x0F) + 1) % 7;
        let (mut month, year) = ((t[4] >> 4) as u32, unbcd(t[5]));
        let mut day = unbcd(t[3]) + 1;
        let mut year = year;
        if day > days_in(month, year) {
            day = 1;
            month += 1;
            if month > 12 { month = 1; year = (year + 1) % 100; }
        }
        t[3] = bcd(day);
        t[4] = (month << 4) as u8 | wd;
        t[5] = bcd(year);
    }

    /// The control lines (MVS 380051: bit 0 DATA IN, 1 CLK, 2 STB).
    pub fn write(&mut self, data_in: bool, clk: bool, stb: bool) {
        self.data_in = data_in;
        if clk && !self.clk {
            // serial mode: the command register shifts first, its low bit into the data
            let inb = self.shift[6] & 1;
            self.shift[6] = (self.shift[6] >> 1) | (data_in as u8) << 3;
            if self.mode == MODE_SHIFT {
                for i in 0..6 {
                    let next = if i == 5 { inb } else { self.shift[i + 1] & 1 };
                    self.shift[i] = (self.shift[i] >> 1) | next << 7;
                }
                self.shifted_out = true;
            }
        }
        self.clk = clk;
        if stb && !self.stb { self.command(self.shift[6] & 0x0F); }
        self.stb = stb;
    }

    fn command(&mut self, c: u8) {
        match c {
            MODE_HOLD => { self.mode = c; self.tp_half_us = 1_000_000 / 128; }
            MODE_SHIFT => { self.mode = c; self.shifted_out = true; }
            MODE_TIME_SET => {
                self.mode = c;
                self.time.copy_from_slice(&self.shift[..6]);
                self.sub_us = 0;
            }
            MODE_TIME_READ => {
                self.mode = c;
                self.shift[..6].copy_from_slice(&self.time);
                self.shifted_out = false;
            }
            4..=7 => self.tp_half_us = [1_000_000 / 128, 1_000_000 / 512, 1_000_000 / 4096, 1_000_000 / 8192][(c - 4) as usize],
            8..=0x0B => self.tp_half_us = [500_000, 5_000_000, 15_000_000, 30_000_000][(c - 8) as usize],
            _ => {}
        }
    }

    /// DATA OUT: the shift register's low bit in shift mode, else a 1 Hz square wave.
    pub fn data_out(&self) -> bool {
        if self.mode == MODE_SHIFT || (self.mode == MODE_TIME_SET) { self.shift[0] & 1 != 0 }
        else { self.sub_us >= 500_000 }
    }

    /// TP: a square wave.
    pub fn tp(&self) -> bool {
        self.tp_half_us != 0 && (self.now_us / self.tp_half_us) & 1 != 0
    }

    #[cfg(test)]
    pub fn time(&self) -> [u8; 6] { self.time }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(r: &mut NgRtc, cmd: u8) {
        for b in 0..4 {
            let d = (cmd >> b) & 1 != 0;
            r.write(d, false, false);
            r.write(d, true, false);
        }
        r.write(false, false, true);
        r.write(false, false, false);
    }

    /// TIME READ then SHIFT gives the clock out on DATA OUT, least significant bit first.
    #[test]
    fn the_time_shifts_out_least_significant_bit_first() {
        // 2024-02-29 23:59:58 UTC (a Thursday)
        let mut r = NgRtc::at(1709251198);
        assert_eq!(r.time(), [0x58, 0x59, 0x23, 0x29, 0x24, 0x24]);
        send(&mut r, MODE_TIME_READ);
        send(&mut r, MODE_SHIFT);
        let mut bits = Vec::new();
        for _ in 0..48 {
            bits.push(r.data_out() as u8);
            r.write(false, false, false);
            r.write(false, true, false);
        }
        let byte0: u8 = (0..8).map(|i| bits[i] << i).sum();
        let byte5: u8 = (0..8).map(|i| bits[40 + i] << i).sum();
        assert_eq!((byte0, byte5), (0x58, 0x24));
    }

    /// Seconds roll over into minutes, hours, the day (leap year) and the weekday.
    #[test]
    fn the_clock_runs_and_rolls_over() {
        let mut r = NgRtc::at(1709251198);
        r.advance(2_000_000);
        assert_eq!(r.time(), [0x00, 0x00, 0x00, 0x01, 0x35, 0x24], "1 March, Friday");
    }

    /// TP toggles at 64 Hz after a register hold.
    #[test]
    fn tp_is_64_hz() {
        let mut r = NgRtc::at(0);
        send(&mut r, MODE_HOLD);
        let mut edges = 0;
        let mut last = r.tp();
        for _ in 0..1000 {
            r.advance(1000);
            if r.tp() != last { edges += 1; last = r.tp(); }
        }
        assert!((126..=130).contains(&edges), "{edges} edges in a second");
    }
}
