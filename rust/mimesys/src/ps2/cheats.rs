//! PlayStation 2 cheats: raw (decrypted) CodeBreaker / Action Replay MAX codes,
//! AAAAAAAA VVVVVVVV, the format PCSX2's .pnach "extended" patches use. The top nibble of
//! the first word is the type, the low 25 bits an EE RAM address. Applied once a frame.
//!
//! - 0 / 1 / 2: write 8 / 16 / 32 bits.
//! - 3: add / subtract (the second word is the address): 300000nn / 301000nn 8 bits,
//!   3020nnnn / 3030nnnn 16 bits, 30400000 / 30500000 + a line nnnnnnnn 00000000: 32 bits.
//! - 4aaaaaaa xxxxyyyy + dddddddd iiiiiiii: write d x times, every y words, adding i.
//! - 5aaaaaaa nnnnnnnn + 0bbbbbbb 00000000: copy n bytes from a to b.
//! - 6aaaaaaa dddddddd + 000tnnnn iiiiiiii (+ more offsets two a line): follow the pointer
//!   at a through n offsets and write d there (t: 0 / 1 / 2 = 8 / 16 / 32 bits).
//! - 7aaaaaaa 00t0vvvv: t 0 / 1 OR, 2 / 3 AND, 4 / 5 XOR (8 / 16 bits).
//! - Caaaaaaa vvvvvvvv: the rest of the cheat only if the 32 bits at a are v.
//! - Daaaaaaa nnt0vvvv: 16-bit test, else skip the next nn lines (0 = 1): t 0 equal,
//!   1 not equal, 2 less, 3 greater, 4 not all bits of v, 5 all bits, 6 none, 7 any.
//! - E0nnvvvv taaaaaaa / E1nn00vv taaaaaaa: 16 / 8-bit test (t 0-3 as above), skip nn.
//! - 9, B, F (master codes, hooks, timers): accepted and ignored.
//!
//! Lines from a .pnach file work too: `patch=1,EE,2034A8B0,extended,0000000F` (and the
//! byte / short / word kinds). Separators don't matter: other text is read as 16-hex-digit
//! codes. Encrypted codes (CodeBreaker v7+, AR MAX) aren't decrypted.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Line { a: u32, v: u32 }

#[derive(Clone, Default)]
pub struct Cheats { list: Vec<Vec<Line>> }

const RAM_MASK: u32 = 0x01FF_FFFF;

/// Extra lines a code at `l` uses after its own
fn extra(l: Line) -> usize {
    match l.a >> 28 {
        3 if (l.a >> 20 & 0xF) >= 4 => 1,
        4 | 5 => 1,
        6 => {
            // (the offsets after the first come two a line)
            1
        }
        _ => 0,
    }
}

fn hex32(s: &str) -> Option<u32> { u32::from_str_radix(s.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok() }

/// One pnach patch line: (address word, value word)
fn pnach(line: &str) -> Option<Result<Line, String>> {
    let l = line.trim();
    let rest = l.strip_prefix("patch")?.trim_start().strip_prefix('=')?;
    let f: Vec<&str> = rest.split(',').map(|s| s.trim()).collect();
    if f.len() < 5 { return Some(Err(format!("{l}: expected patch=1,EE,address,kind,value"))); }
    let (Some(a), Some(v)) = (hex32(f[2]), hex32(f[4])) else { return Some(Err(format!("{l}: address / value aren't hex"))) };
    if !f[1].eq_ignore_ascii_case("EE") { return Some(Err(format!("{l}: only EE patches"))); }
    let kind = f[3].to_ascii_lowercase();
    let t = match kind.as_str() {
        "extended" => return Some(Ok(Line { a, v })),
        "byte" => 0,
        "short" => 1,
        "word" => 2,
        _ => return Some(Err(format!("{l}: patch kind {kind} isn't supported"))),
    };
    Some(Ok(Line { a: t << 28 | a & RAM_MASK, v }))
}

fn parse(text: &str) -> Result<Vec<Line>, String> {
    let mut lines = Vec::new();
    let mut hex = String::new();
    for raw in text.lines() {
        // (comments in pnach files)
        let raw = raw.split("//").next().unwrap_or("");
        match pnach(raw) {
            Some(r) => lines.push(r?),
            None => {
                let t = raw.trim();
                if t.starts_with("author=") || t.starts_with("comment=") || t.starts_with("description=") || t.starts_with('[') || t.starts_with("gametitle=") { continue; }
                hex.extend(raw.chars().filter(|c| !c.is_whitespace() && !matches!(c, '+' | ',' | '-' | ':')));
            }
        }
    }
    if !hex.is_empty() {
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("expected codes like 2034A8B0 0000000F (hex digits) or .pnach patch= lines".into());
        }
        if hex.len() % 16 != 0 {
            return Err(format!("{} hex digits: each code is 16 (AAAAAAAA VVVVVVVV)", hex.len()));
        }
        for c in hex.as_bytes().chunks(16) {
            let s = std::str::from_utf8(c).unwrap();
            lines.push(Line { a: hex32(&s[..8]).unwrap(), v: hex32(&s[8..]).unwrap() });
        }
    }
    if lines.is_empty() { return Err("empty code".into()); }
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        let t = l.a >> 28;
        if matches!(t, 8 | 0xA) {
            return Err(format!("{:08X}: code type {t:X} doesn't exist in raw codes (encrypted? use decrypted / .pnach codes)", l.a));
        }
        if t == 3 && (l.a >> 20 & 0xF) > 5 { return Err(format!("{:08X}: unknown add / subtract kind", l.a)); }
        if t == 7 && (l.v >> 20 & 0xF) > 5 { return Err(format!("{:08X} {:08X}: unknown bit operation", l.a, l.v)); }
        let mut n = extra(l);
        if t == 6 {
            // more offsets: (count - 1) after the first, two a line
            if let Some(p) = lines.get(i + 1) { n += ((p.a & 0xFFFF) as usize).saturating_sub(1).div_ceil(2); }
        }
        if i + n >= lines.len() { return Err(format!("{:08X} {:08X}: needs {n} more line(s) after it", l.a, l.v)); }
        i += 1 + n;
    }
    Ok(lines)
}

struct Mem<'a> { ram: &'a mut [u8], wrote: &'a mut dyn FnMut(u32) }

impl Mem<'_> {
    fn ok(a: u32) -> Option<usize> {
        // RAM through KUSEG / KSEG0 / KSEG1 / uncached mirrors (not the scratchpad)
        if a >> 28 == 7 { return None; }
        Some((a & RAM_MASK) as usize)
    }
    fn r8(&self, a: u32) -> u32 { Self::ok(a).map_or(0, |o| self.ram[o] as u32) }
    fn r16(&self, a: u32) -> u32 { Self::ok(a & !1).map_or(0, |o| u16::from_le_bytes([self.ram[o], self.ram[o + 1]]) as u32) }
    fn r32(&self, a: u32) -> u32 { Self::ok(a & !3).map_or(0, |o| u32::from_le_bytes(self.ram[o..o + 4].try_into().unwrap())) }
    fn w(&mut self, a: u32, v: u32, size: u32) {
        let a = a & !(size - 1);
        let Some(o) = Self::ok(a) else { return };
        self.ram[o..o + size as usize].copy_from_slice(&v.to_le_bytes()[..size as usize]);
        (self.wrote)(o as u32);
    }
}

fn test(t: u32, x: u32, v: u32) -> bool {
    match t {
        0 => x == v,
        1 => x != v,
        2 => x < v,
        3 => x > v,
        4 => x & v != v,
        5 => x & v == v,
        6 => x & v == 0,
        _ => x & v != 0,
    }
}

impl Cheats {
    /// The cheats that are on; one error per entry ("" if it's fine)
    pub fn set(&mut self, codes: &[String]) -> Vec<String> {
        self.list.clear();
        codes.iter().map(|text| match parse(text) {
            Ok(l) => { self.list.push(l); String::new() }
            Err(e) => e,
        }).collect()
    }

    pub fn is_empty(&self) -> bool { self.list.is_empty() }

    /// Once a frame, on EE RAM; `wrote` gets each physical address written (the JIT's
    /// code-page check)
    pub fn apply(&self, ram: &mut [u8], wrote: &mut dyn FnMut(u32)) {
        let mut m = Mem { ram, wrote };
        for c in &self.list {
            let mut i = 0;
            while i < c.len() {
                let Line { a, v } = c[i];
                let at = |j: usize| c.get(j).copied().unwrap_or(Line { a: 0, v: 0 });
                i += 1;
                let addr = a & RAM_MASK;
                match a >> 28 {
                    0 => m.w(addr, v & 0xFF, 1),
                    1 => m.w(addr, v & 0xFFFF, 2),
                    2 => m.w(addr, v, 4),
                    3 => {
                        let n = a & 0xFFFF;
                        let t = v & RAM_MASK;
                        match a >> 20 & 0xF {
                            0 => { let x = m.r8(t).wrapping_add(n) & 0xFF; m.w(t, x, 1) }
                            1 => { let x = m.r8(t).wrapping_sub(n) & 0xFF; m.w(t, x, 1) }
                            2 => { let x = m.r16(t).wrapping_add(n) & 0xFFFF; m.w(t, x, 2) }
                            3 => { let x = m.r16(t).wrapping_sub(n) & 0xFFFF; m.w(t, x, 2) }
                            4 => { let x = m.r32(t).wrapping_add(at(i).a); m.w(t, x, 4); i += 1 }
                            _ => { let x = m.r32(t).wrapping_sub(at(i).a); m.w(t, x, 4); i += 1 }
                        }
                    }
                    4 => {
                        let Line { a: d, v: inc } = at(i);
                        i += 1;
                        let (count, step) = (v >> 16, (v & 0xFFFF) * 4);
                        let (mut p, mut x) = (addr, d);
                        for _ in 0..count { m.w(p, x, 4); p = p.wrapping_add(step); x = x.wrapping_add(inc); }
                    }
                    5 => {
                        let dst = at(i).a & RAM_MASK;
                        i += 1;
                        for k in 0..v.min(0x10_0000) { let b = m.r8(addr + k); m.w(dst + k, b, 1); }
                    }
                    6 => {
                        let Line { a: tn, v: off0 } = at(i);
                        i += 1;
                        let n = (tn & 0xFFFF).max(1) as usize;
                        let mut offs = vec![off0];
                        while offs.len() < n {
                            let l = at(i);
                            i += 1;
                            offs.push(l.a);
                            if offs.len() < n { offs.push(l.v); }
                        }
                        // the pointer chain; a null pointer anywhere skips the write
                        let mut p = m.r32(addr);
                        let mut good = p != 0;
                        for &o in &offs[..n - 1] {
                            if !good { break; }
                            p = m.r32(p.wrapping_add(o));
                            good = p != 0;
                        }
                        if good {
                            let at = p.wrapping_add(offs[n - 1]);
                            match tn >> 16 & 0xF { 0 => m.w(at, v & 0xFF, 1), 1 => m.w(at, v & 0xFFFF, 2), _ => m.w(at, v, 4) }
                        }
                    }
                    7 => {
                        let x16 = v & 0xFFFF;
                        match v >> 20 & 0xF {
                            0 => { let x = m.r8(addr) | x16 & 0xFF; m.w(addr, x, 1) }
                            1 => { let x = m.r16(addr) | x16; m.w(addr, x, 2) }
                            2 => { let x = m.r8(addr) & x16 & 0xFF; m.w(addr, x, 1) }
                            3 => { let x = m.r16(addr) & x16; m.w(addr, x, 2) }
                            4 => { let x = (m.r8(addr) ^ x16) & 0xFF; m.w(addr, x, 1) }
                            _ => { let x = m.r16(addr) ^ x16; m.w(addr, x, 2) }
                        }
                    }
                    0xC => if m.r32(addr) != v { break; },
                    0xD => {
                        let n = ((v >> 24) as usize).max(1);
                        if !test(v >> 20 & 0xF, m.r16(addr), v & 0xFFFF) { i += n; }
                    }
                    0xE => {
                        let n = ((a >> 16 & 0xFF) as usize).max(1);
                        let eight = a >> 24 & 0xF == 1;
                        let t = v & RAM_MASK;
                        let (x, want) = if eight { (m.r8(t), a & 0xFF) } else { (m.r16(t), a & 0xFFFF) };
                        if !test(v >> 28 & 7, x, want) { i += n; }
                    }
                    _ => {}   // 9 / B / F: master codes, hooks, timers
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(codes: &[&str], ram: &mut [u8]) -> Vec<String> {
        let mut c = Cheats::default();
        let e = c.set(&codes.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        c.apply(ram, &mut |_| {});
        e
    }

    #[test]
    fn writes_adds_and_tests() {
        let mut ram = vec![0u8; 0x200_0000];
        let e = run(&["0034A8B0 000000AB", "1034A8B2 0000BEEF", "2034A8B4 12345678", "20100000 00000005\n30200003 00100000"], &mut ram);
        assert!(e.iter().all(|s| s.is_empty()), "{e:?}");
        assert_eq!(&ram[0x34A8B0..0x34A8B8], &[0xAB, 0, 0xEF, 0xBE, 0x78, 0x56, 0x34, 0x12]);
        assert_eq!(&ram[0x100000..0x100002], &[8, 0], "set 5, +3");
        // D: 16-bit test skipping the next line; C: the rest only if equal
        run(&["D034A8B2 0000BEEF 00200000 00000001", "D034A8B2 0000BEE0 00200001 00000001"], &mut ram);
        assert_eq!((ram[0x200000], ram[0x200001]), (1, 0));
        run(&["C034A8B4 12345678 00200002 00000001", "C034A8B4 00000000 00200003 00000001"], &mut ram);
        assert_eq!((ram[0x200002], ram[0x200003]), (1, 0));
        // E: 8-bit test, skip 2 lines when false
        run(&["E10200AB 0034A8B0 00200004 00000001 00200005 00000001"], &mut ram);
        assert_eq!((ram[0x200004], ram[0x200005]), (1, 1));
        run(&["E10200AC 0034A8B0 00200006 00000001 00200007 00000001 00200008 00000001"], &mut ram);
        assert_eq!((ram[0x200006], ram[0x200007], ram[0x200008]), (0, 0, 1));
    }

    #[test]
    fn slides_copies_pointers_bits_and_pnach() {
        let mut ram = vec![0u8; 0x200_0000];
        run(&["40300000 00030002 00000010 00000001"], &mut ram);
        for k in 0..3 { assert_eq!(ram[0x300000 + 8 * k], 0x10 + k as u8, "slide {k}"); }
        ram[0x310000..0x310004].copy_from_slice(&[1, 2, 3, 4]);
        run(&["50310000 00000004 00320000 00000000"], &mut ram);
        assert_eq!(&ram[0x320000..0x320004], &[1, 2, 3, 4]);
        // pointer at 330000 -> 00340000 (KSEG0 form 80340000), write 32 bits at +10
        ram[0x330000..0x330004].copy_from_slice(&0x8034_0000u32.to_le_bytes());
        run(&["60330000 DEADBEEF 00020001 00000010"], &mut ram);
        assert_eq!(&ram[0x340010..0x340014], &0xDEAD_BEEFu32.to_le_bytes());
        // two offsets: [[330000] + 20] + 8
        ram[0x340020..0x340024].copy_from_slice(&0x0035_0000u32.to_le_bytes());
        run(&["60330000 000000CC 00000002 00000020 00000008 00000000"], &mut ram);
        assert_eq!(ram[0x350008], 0xCC);
        ram[0x360000] = 0xF0;
        run(&["70360000 0000000F", "70360002 00500F0F"], &mut ram);
        assert_eq!((ram[0x360000], ram[0x360002], ram[0x360003]), (0xFF, 0x0F, 0x0F));
        let e = run(&["// infinite health\npatch=1,EE,2034A8C0,extended,00000063\npatch=1,EE,0034A8C8,byte,00000007"], &mut ram);
        assert!(e[0].is_empty(), "{e:?}");
        assert_eq!((ram[0x34A8C0], ram[0x34A8C8]), (0x63, 7));
        assert!(!run(&["8034A8B0 00000001"], &mut ram)[0].is_empty(), "type 8");
        assert!(!run(&["2034A8B0 0001"], &mut ram)[0].is_empty(), "12 digits");
        assert!(!run(&["40300000 00030002"], &mut ram)[0].is_empty(), "slide without its second line");
        assert!(run(&["9029E3E0 0C0A7A1E 2034A8B0 00000001"], &mut ram)[0].is_empty(), "master code accepted");
    }
}
