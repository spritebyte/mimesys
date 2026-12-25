//! Address translation: the BATs (as 128 KB lookup tables, like Dolphin's) and the hashed
//! page table, plus the CPU's memory accesses. After Dolphin's MMU.cpp.

use super::{Gekko, GekkoBus, EXC_DSI, MSR_DR, MSR_IR, SPR_DAR, SPR_DBAT0U, SPR_DSISR, SPR_IBAT0U, SPR_SDR1};

/// 128 KB BAT granules
pub const BAT_SHIFT: u32 = 17;
pub(super) const BAT_MAPPED: u32 = 1;
const BAT_WI: u32 = 2;
pub(super) const BAT_RESULT_MASK: u32 = !((1 << BAT_SHIFT) - 1);

/// For every 128 KB of effective space: the physical base | flags (0 = not mapped)
#[derive(Clone)]
pub struct BatTables {
    pub ibat: Box<[u32]>,
    pub dbat: Box<[u32]>,
}

impl Default for BatTables {
    fn default() -> Self {
        BatTables { ibat: vec![0; 1 << (32 - BAT_SHIFT)].into_boxed_slice(), dbat: vec![0; 1 << (32 - BAT_SHIFT)].into_boxed_slice() }
    }
}

fn fill_bats(table: &mut [u32], spr: &[u32; 1024], base: usize) {
    table.fill(0);
    for n in 0..4 {
        let upper = spr[base + n * 2];
        let lower = spr[base + n * 2 + 1];
        // VS / VP: valid in supervisor / user mode (both are treated as valid)
        if upper & 3 == 0 { continue; }
        let bl = upper >> 2 & 0x7FF;
        let bepi = upper >> 17;
        let brpn = lower >> 17;
        let wi = (lower >> 3 & 0xF) & 0b1100 != 0;
        for j in 0..=bl {
            if j & bl != j { continue; }
            let pa = (brpn | j) << BAT_SHIFT;
            let ea = (bepi | j) << BAT_SHIFT;
            table[(ea >> BAT_SHIFT) as usize] = pa | BAT_MAPPED | if wi { BAT_WI } else { 0 };
        }
    }
}

impl BatTables {
    pub fn update_ibats(&mut self, spr: &[u32; 1024]) { fill_bats(&mut self.ibat, spr, SPR_IBAT0U); }
    pub fn update_dbats(&mut self, spr: &[u32; 1024]) { fill_bats(&mut self.dbat, spr, SPR_DBAT0U); }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Fetch,
}

impl Gekko {
    /// Effective -> physical; None = no BAT and no page table entry (a fault)
    pub fn translate<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, access: Access) -> Option<u32> {
        let table = if access == Access::Fetch { &self.bats.ibat } else { &self.bats.dbat };
        let b = table[(ea >> BAT_SHIFT) as usize];
        if b & BAT_MAPPED != 0 {
            return Some((b & BAT_RESULT_MASK) | (ea & ((1 << BAT_SHIFT) - 1)));
        }
        self.translate_page(bus, ea, access)
    }

    /// The hashed page table (SDR1), as the 750's hardware table walk; sets R / C
    fn translate_page<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, access: Access) -> Option<u32> {
        let sr = self.sr[(ea >> 28) as usize];
        // T: a direct-store segment (not on GameCube)
        if sr & 0x8000_0000 != 0 { return None; }
        // N: no-execute
        if access == Access::Fetch && sr & 0x1000_0000 != 0 { return None; }
        let vsid = sr & 0x00FF_FFFF;
        let page_index = ea >> 12 & 0xFFFF;
        let api = page_index >> 10;
        let sdr = self.spr[SPR_SDR1];
        let base = sdr & 0xFFFF_0000;
        let mask = (sdr & 0x1FF) << 16 | 0xFFC0;
        let mut hash = vsid ^ page_index;
        for h in 0..2u32 {
            if h == 1 { hash = !hash; }
            // PTE word 0: V | VSID | H | API
            let pte0 = 0x8000_0000 | vsid << 7 | h << 6 | api;
            let mut pteg = ((hash << 6) & mask) | base;
            for _ in 0..8 {
                if bus.read32(pteg) == pte0 {
                    let pte1 = bus.read32(pteg + 4);
                    let mut new = pte1 | 0x100; // R
                    if access == Access::Write { new |= 0x80; } // C
                    if new != pte1 { bus.write32(pteg + 4, new); }
                    return Some((pte1 & 0xFFFF_F000) | (ea & 0xFFF));
                }
                pteg += 8;
            }
        }
        None
    }

    fn dsi(&mut self, ea: u32, write: bool) {
        // a page fault; DSISR.store for writes
        self.spr[SPR_DSISR] = 1 << 30 | if write { 1 << 25 } else { 0 };
        self.spr[SPR_DAR] = ea;
        self.exceptions |= EXC_DSI;
    }

    /// The physical address of a data access, or a DSI
    #[inline]
    fn data_pa<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, write: bool) -> Option<u32> {
        if self.msr & MSR_DR == 0 { return Some(ea); }
        let r = self.translate(bus, ea, if write { Access::Write } else { Access::Read });
        if r.is_none() { self.dsi(ea, write); }
        r
    }

    /// An access crossing a 4 KB page with translation on goes a byte at a time.
    #[inline]
    fn crosses_page(&self, ea: u32, size: u32) -> bool {
        self.msr & MSR_DR != 0 && (ea & 0xFFF) + size > 0x1000
    }

    pub fn read_u8<B: GekkoBus>(&mut self, bus: &mut B, ea: u32) -> u8 {
        match self.data_pa(bus, ea, false) { Some(pa) => bus.read8(pa), None => 0 }
    }

    pub fn read_u16<B: GekkoBus>(&mut self, bus: &mut B, ea: u32) -> u16 {
        if self.crosses_page(ea, 2) { return self.read_bytes(bus, ea, 2) as u16; }
        match self.data_pa(bus, ea, false) { Some(pa) => bus.read16(pa), None => 0 }
    }

    pub fn read_u32<B: GekkoBus>(&mut self, bus: &mut B, ea: u32) -> u32 {
        if self.crosses_page(ea, 4) { return self.read_bytes(bus, ea, 4) as u32; }
        match self.data_pa(bus, ea, false) { Some(pa) => bus.read32(pa), None => 0 }
    }

    pub fn read_u64<B: GekkoBus>(&mut self, bus: &mut B, ea: u32) -> u64 {
        if self.crosses_page(ea, 8) { return self.read_bytes(bus, ea, 8); }
        match self.data_pa(bus, ea, false) { Some(pa) => bus.read64(pa), None => 0 }
    }

    fn read_bytes<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, n: u32) -> u64 {
        let mut v = 0u64;
        for k in 0..n {
            v = v << 8 | self.read_u8(bus, ea.wrapping_add(k)) as u64;
            if self.exceptions & EXC_DSI != 0 { return 0; }
        }
        v
    }

    pub fn write_u8<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, v: u8) {
        if let Some(pa) = self.data_pa(bus, ea, true) { bus.write8(pa, v); }
    }

    pub fn write_u16<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, v: u16) {
        if self.crosses_page(ea, 2) { return self.write_bytes(bus, ea, v as u64, 2); }
        if let Some(pa) = self.data_pa(bus, ea, true) { bus.write16(pa, v); }
    }

    pub fn write_u32<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, v: u32) {
        if self.crosses_page(ea, 4) { return self.write_bytes(bus, ea, v as u64, 4); }
        if let Some(pa) = self.data_pa(bus, ea, true) { bus.write32(pa, v); }
    }

    pub fn write_u64<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, v: u64) {
        if self.crosses_page(ea, 8) { return self.write_bytes(bus, ea, v, 8); }
        if let Some(pa) = self.data_pa(bus, ea, true) { bus.write64(pa, v); }
    }

    fn write_bytes<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, v: u64, n: u32) {
        for k in 0..n {
            self.write_u8(bus, ea.wrapping_add(k), (v >> (8 * (n - 1 - k))) as u8);
            if self.exceptions & EXC_DSI != 0 { return; }
        }
    }

    /// An instruction fetch; None = ISI
    pub fn fetch<B: GekkoBus>(&mut self, bus: &mut B, ea: u32) -> Option<u32> {
        let pa = if self.msr & MSR_IR != 0 { self.translate(bus, ea, Access::Fetch)? } else { ea };
        Some(bus.fetch(pa))
    }

    /// dcbz / dcbz_l: 32 zero bytes at the (translated) line
    pub fn clear_line<B: GekkoBus>(&mut self, bus: &mut B, ea: u32) {
        let ea = ea & !31;
        if let Some(pa) = self.data_pa(bus, ea, true) {
            for k in (0..32).step_by(8) { bus.write64(pa + k, 0); }
        }
    }
}
