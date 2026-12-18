//! VR4300 32-entry variable-page-size TLB and virtual address translation.

use serde::{Deserialize, Serialize};

pub const TLB_ENTRIES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlbError {
    Miss,
    Invalid,
    Modified,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct TlbEntry {
    /// PageMask bits 24..13 (0x0000_0000 = 4 KB .. 0x01FF_E000 = 16 MB).
    pub page_mask: u32,
    /// EntryHi VPN2 + region bits (63..62 and 39..13).
    pub vpn2: u64,
    pub asid: u8,
    pub global: bool,
    pub lo0: u32,
    pub lo1: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Tlb {
    pub entries: [TlbEntry; TLB_ENTRIES],
}

impl Default for Tlb {
    fn default() -> Self {
        Self::new()
    }
}

impl Tlb {
    pub fn new() -> Self {
        Self { entries: [TlbEntry::default(); TLB_ENTRIES] }
    }

    pub fn reset(&mut self) {
        self.entries = [TlbEntry::default(); TLB_ENTRIES];
    }

    pub fn write_entry(&mut self, idx: usize, page_mask: u32, entry_hi: u64, lo0: u32, lo1: u32) {
        if idx >= TLB_ENTRIES {
            return;
        }
        let pm = page_mask & 0x01FF_E000;
        let mask = (pm as u64) | 0x1FFF;
        self.entries[idx] = TlbEntry {
            page_mask: pm,
            vpn2: (entry_hi & 0xC000_00FF_FFFF_E000) & !mask,
            asid: (entry_hi & 0xFF) as u8,
            global: (lo0 & 1 != 0) && (lo1 & 1 != 0),
            lo0: lo0 & 0x3FFF_FFFE,
            lo1: lo1 & 0x3FFF_FFFE,
        };
    }

    /// Return `(page_mask, entry_hi, entry_lo0, entry_lo1)` for `TLBR`.
    pub fn read_entry(&self, idx: usize) -> (u32, u64, u32, u32) {
        let e = &self.entries[idx & 0x1F];
        let g = e.global as u32;
        (
            e.page_mask,
            e.vpn2 | (e.asid as u64),
            e.lo0 | g,
            e.lo1 | g,
        )
    }

    /// Probe TLB for `entry_hi` (`TLBP`). Returns index `0..31` on hit, or `0x8000_0000` on miss.
    pub fn probe(&self, entry_hi: u64) -> u32 {
        let asid = (entry_hi & 0xFF) as u8;
        for (i, e) in self.entries.iter().enumerate() {
            let mask = (e.page_mask as u64) | 0x1FFF;
            let hi_vpn = (entry_hi & 0xC000_00FF_FFFF_E000) & !mask;
            if e.vpn2 == hi_vpn && (e.global || e.asid == asid) {
                return i as u32;
            }
        }
        0x8000_0000
    }

    /// Translate virtual address `vaddr` to 32-bit physical address.
    #[inline]
    pub fn translate(&self, vaddr: u64, asid: u8, is_write: bool) -> Result<u32, TlbError> {
        let v32 = vaddr as u32;
        let is_ckseg = (vaddr >> 32) == 0xFFFF_FFFF || (vaddr >> 32) == 0;

        // Direct-mapped KSEG0 (0x8000_0000..=0x9FFF_FFFF) & KSEG1 (0xA000_0000..=0xBFFF_FFFF)
        if is_ckseg && (0x8000_0000..=0xBFFF_FFFF).contains(&v32) {
            return Ok(v32 & 0x1FFF_FFFF);
        }

        // 64-bit direct physical space XKPHYS (0x8000_0000_0000_0000..=0xBFFF_FFFF_FFFF_FFFF)
        if (vaddr >> 62) == 2 {
            return Ok(vaddr as u32);
        }

        // Mapped segments (KUSEG / KSSEG / KSEG3 / XUSEG / XKSEG)
        let region_bits = if is_ckseg {
            0
        } else {
            vaddr & 0xC000_0000_0000_0000
        };
        let va_hi = if is_ckseg {
            (v32 as i32 as i64 as u64) & 0xC000_00FF_FFFF_E000
        } else {
            region_bits | (vaddr & 0x0000_00FF_FFFF_E000)
        };

        for e in &self.entries {
            let mask = (e.page_mask as u64) | 0x1FFF;
            if (va_hi & !mask) == e.vpn2 && (e.global || e.asid == asid) {
                let odd_bit = (mask + 1) >> 1;
                let lo = if (vaddr & odd_bit) != 0 { e.lo1 } else { e.lo0 };
                if (lo & 2) == 0 {
                    return Err(TlbError::Invalid);
                }
                if is_write && (lo & 4) == 0 {
                    return Err(TlbError::Modified);
                }
                let page_off_mask = odd_bit - 1;
                let pfn = ((lo >> 6) & 0x000F_FFFF) as u64;
                let pa = ((pfn << 12) & !page_off_mask) | (vaddr & page_off_mask);
                return Ok(pa as u32);
            }
        }

        Err(TlbError::Miss)
    }
}