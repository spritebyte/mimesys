//! Loads and stores (integer and floating point, D- and X-forms, multiple / string,
//! byte-reversed, lwarx / stwcx.), dcbz / dcbz_l, eciwx / ecowx. After Dolphin's
//! Interpreter_LoadStore.cpp.

use super::fpu::{convert_to_double, convert_to_single};
use super::{Gekko, GekkoBus, Inst, EXC_DSI, HID0_DCE, HID2_LCE, MSR_LE, PROG_ILLEGAL, SPR_EAR, SPR_HID0};

#[derive(Clone, Copy)]
enum Size { B, H, Ha, W, Fs, Fd }

impl Gekko {
    #[inline]
    fn ea_d(&self, i: Inst) -> u32 {
        if i.ra() != 0 { self.gpr[i.ra()].wrapping_add(i.simm()) } else { i.simm() }
    }

    #[inline]
    fn ea_x(&self, i: Inst) -> u32 {
        if i.ra() != 0 { self.gpr[i.ra()].wrapping_add(self.gpr[i.rb()]) } else { self.gpr[i.rb()] }
    }

    #[inline]
    fn dsi_pending(&self) -> bool { self.exceptions & EXC_DSI != 0 }

    /// a load into rD / frD; `update` writes the address back to rA
    fn load<B: GekkoBus>(&mut self, bus: &mut B, i: Inst, ea: u32, size: Size, update: bool) {
        if matches!(size, Size::Fs | Size::Fd) && ea & 3 != 0 {
            self.alignment_exception(ea);
            return;
        }
        match size {
            Size::B => { let v = self.read_u8(bus, ea) as u32; if !self.dsi_pending() { self.gpr[i.rd()] = v; } }
            Size::H => { let v = self.read_u16(bus, ea) as u32; if !self.dsi_pending() { self.gpr[i.rd()] = v; } }
            Size::Ha => { let v = self.read_u16(bus, ea) as i16 as i32 as u32; if !self.dsi_pending() { self.gpr[i.rd()] = v; } }
            Size::W => { let v = self.read_u32(bus, ea); if !self.dsi_pending() { self.gpr[i.rd()] = v; } }
            Size::Fs => {
                let v = self.read_u32(bus, ea);
                if !self.dsi_pending() {
                    let d = convert_to_double(v);
                    self.fpr[i.rd()].ps0 = d;
                    self.fpr[i.rd()].ps1 = d;
                }
            }
            Size::Fd => { let v = self.read_u64(bus, ea); if !self.dsi_pending() { self.fpr[i.rd()].ps0 = v; } }
        }
        if update && !self.dsi_pending() { self.gpr[i.ra()] = ea; }
    }

    fn store<B: GekkoBus>(&mut self, bus: &mut B, i: Inst, ea: u32, size: Size, update: bool) {
        if matches!(size, Size::Fs | Size::Fd) && ea & 3 != 0 {
            self.alignment_exception(ea);
            return;
        }
        let s = self.gpr[i.rs()];
        match size {
            Size::B => self.write_u8(bus, ea, s as u8),
            Size::H | Size::Ha => self.write_u16(bus, ea, s as u16),
            Size::W => self.write_u32(bus, ea, s),
            Size::Fs => { let v = convert_to_single(self.fpr[i.rs()].ps0); self.write_u32(bus, ea, v); }
            Size::Fd => { let v = self.fpr[i.rs()].ps0; self.write_u64(bus, ea, v); }
        }
        if update && !self.dsi_pending() { self.gpr[i.ra()] = ea; }
    }

    /// opcodes 32-55
    pub(super) fn load_store_d<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let op = i.opcd();
        let update = op & 1 != 0;
        let ea = if update { self.gpr[i.ra()].wrapping_add(i.simm()) } else { self.ea_d(i) };
        match op {
            32 | 33 => self.load(bus, i, ea, Size::W, update),
            34 | 35 => self.load(bus, i, ea, Size::B, update),
            36 | 37 => self.store(bus, i, ea, Size::W, update),
            38 | 39 => self.store(bus, i, ea, Size::B, update),
            40 | 41 => self.load(bus, i, ea, Size::H, update),
            42 | 43 => self.load(bus, i, ea, Size::Ha, update),
            44 | 45 => self.store(bus, i, ea, Size::H, update),
            46 => self.lmw(bus, i),
            47 => self.stmw(bus, i),
            48 | 49 => self.load(bus, i, ea, Size::Fs, update),
            50 | 51 => self.load(bus, i, ea, Size::Fd, update),
            52 | 53 => self.store(bus, i, ea, Size::Fs, update),
            _ => self.store(bus, i, ea, Size::Fd, update), // 54 / 55
        }
    }

    /// the X-form loads / stores of opcode 31
    pub(super) fn load_store_x<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let x = i.subop10();
        let ea = self.ea_x(i);
        let eau = self.gpr[i.ra()].wrapping_add(self.gpr[i.rb()]);
        match x {
            23 => self.load(bus, i, ea, Size::W, false),
            55 => self.load(bus, i, eau, Size::W, true),
            87 => self.load(bus, i, ea, Size::B, false),
            119 => self.load(bus, i, eau, Size::B, true),
            279 => self.load(bus, i, ea, Size::H, false),
            311 => self.load(bus, i, eau, Size::H, true),
            343 => self.load(bus, i, ea, Size::Ha, false),
            375 => self.load(bus, i, eau, Size::Ha, true),
            151 => self.store(bus, i, ea, Size::W, false),
            183 => self.store(bus, i, eau, Size::W, true),
            215 => self.store(bus, i, ea, Size::B, false),
            247 => self.store(bus, i, eau, Size::B, true),
            407 => self.store(bus, i, ea, Size::H, false),
            439 => self.store(bus, i, eau, Size::H, true),
            535 => self.load(bus, i, ea, Size::Fs, false),
            567 => self.load(bus, i, eau, Size::Fs, true),
            599 => self.load(bus, i, ea, Size::Fd, false),
            631 => self.load(bus, i, eau, Size::Fd, true),
            663 => self.store(bus, i, ea, Size::Fs, false),
            695 => self.store(bus, i, eau, Size::Fs, true),
            727 => self.store(bus, i, ea, Size::Fd, false),
            759 => self.store(bus, i, eau, Size::Fd, true),
            983 => {
                // stfiwx: the low word of frS
                if ea & 3 != 0 { return self.alignment_exception(ea); }
                let v = self.fpr[i.rs()].ps0 as u32;
                self.write_u32(bus, ea, v);
            }
            534 => { let v = self.read_u32(bus, ea).swap_bytes(); if !self.dsi_pending() { self.gpr[i.rd()] = v; } }
            790 => { let v = self.read_u16(bus, ea).swap_bytes() as u32; if !self.dsi_pending() { self.gpr[i.rd()] = v; } }
            662 => { let v = self.gpr[i.rs()].swap_bytes(); self.write_u32(bus, ea, v); }
            918 => { let v = (self.gpr[i.rs()] as u16).swap_bytes(); self.write_u16(bus, ea, v); }
            20 => {
                // lwarx
                if ea & 3 != 0 { return self.alignment_exception(ea); }
                let v = self.read_u32(bus, ea);
                if !self.dsi_pending() {
                    self.gpr[i.rd()] = v;
                    self.reserve = true;
                    self.reserve_address = ea;
                }
            }
            150 => {
                // stwcx.
                if ea & 3 != 0 { return self.alignment_exception(ea); }
                if self.reserve && ea == self.reserve_address {
                    self.write_u32(bus, ea, self.gpr[i.rs()]);
                    if !self.dsi_pending() {
                        self.reserve = false;
                        self.set_cr_field(0, 2 | self.xer_so());
                        return;
                    }
                }
                self.set_cr_field(0, self.xer_so());
            }
            533 => self.lswx(bus, i, ea),
            597 => self.lswi(bus, i),
            661 => {
                if self.msr & MSR_LE != 0 { return self.alignment_exception(ea); }
                self.store_string(bus, ea, self.xer_stringctrl & 0x7F, i.rs());
            }
            725 => {
                let ea = if i.ra() != 0 { self.gpr[i.ra()] } else { 0 };
                if self.msr & MSR_LE != 0 { return self.alignment_exception(ea); }
                let n = if i.rb() == 0 { 32 } else { i.rb() as u32 };
                self.store_string(bus, ea, n, i.rs());
            }
            1014 => {
                // dcbz
                if self.spr[SPR_HID0] & HID0_DCE == 0 { return self.alignment_exception(ea); }
                self.clear_line(bus, ea);
            }
            310 | 438 => {
                // eciwx / ecowx: only with EAR.E
                if self.spr[SPR_EAR] & 0x8000_0000 == 0 {
                    self.exceptions |= EXC_DSI;
                    self.spr[super::SPR_DAR] = ea;
                    return;
                }
                if ea & 3 != 0 { return self.alignment_exception(ea); }
                if x == 310 {
                    let v = self.read_u32(bus, ea);
                    self.gpr[i.rd()] = v;
                } else {
                    self.write_u32(bus, ea, self.gpr[i.rs()]);
                }
            }
            _ => self.program_exception(PROG_ILLEGAL),
        }
    }

    pub(super) fn dcbz_l<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        if self.hid2() & HID2_LCE == 0 { return self.program_exception(PROG_ILLEGAL); }
        let ea = self.ea_x(i);
        if self.spr[SPR_HID0] & HID0_DCE == 0 { return self.alignment_exception(ea); }
        self.clear_line(bus, ea);
    }

    fn lmw<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let mut ea = self.ea_d(i);
        if ea & 3 != 0 || self.msr & MSR_LE != 0 { return self.alignment_exception(ea); }
        for r in i.rd()..32 {
            let v = self.read_u32(bus, ea);
            if self.dsi_pending() { return; }
            self.gpr[r] = v;
            ea = ea.wrapping_add(4);
        }
    }

    fn stmw<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let mut ea = self.ea_d(i);
        if ea & 3 != 0 || self.msr & MSR_LE != 0 { return self.alignment_exception(ea); }
        for r in i.rs()..32 {
            self.write_u32(bus, ea, self.gpr[r]);
            if self.dsi_pending() { return; }
            ea = ea.wrapping_add(4);
        }
    }

    fn lswx<B: GekkoBus>(&mut self, bus: &mut B, i: Inst, mut ea: u32) {
        if self.msr & MSR_LE != 0 { return self.alignment_exception(ea); }
        for n in 0..(self.xer_stringctrl & 0x7F) {
            let reg = (i.rd() + (n as usize >> 2)) & 31;
            let shift = 24 - ((n & 3) << 3);
            if n & 3 == 0 { self.gpr[reg] = 0; }
            let v = (self.read_u8(bus, ea) as u32) << shift;
            if self.dsi_pending() { return; }
            self.gpr[reg] |= v;
            ea = ea.wrapping_add(1);
        }
    }

    fn lswi<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let mut ea = if i.ra() != 0 { self.gpr[i.ra()] } else { 0 };
        if self.msr & MSR_LE != 0 { return self.alignment_exception(ea); }
        let mut n = if i.rb() == 0 { 32 } else { i.rb() as u32 };
        let mut r = (i.rd() as u32).wrapping_sub(1);
        let mut bit = 0;
        while n > 0 {
            if bit == 0 {
                r = r.wrapping_add(1) & 31;
                self.gpr[r as usize] = 0;
            }
            let v = (self.read_u8(bus, ea) as u32) << (24 - bit);
            if self.dsi_pending() { return; }
            self.gpr[r as usize] |= v;
            bit += 8;
            if bit == 32 { bit = 0; }
            ea = ea.wrapping_add(1);
            n -= 1;
        }
    }

    /// stswi / stswx, as Dolphin's Helper_StoreString (whole words where it can, read-modify-
    /// write at the ends)
    fn store_string<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, mut n: u32, mut r: usize) {
        let mis = ea & 3;
        let mis_bits = mis * 8;
        let mut addr = ea & !3;
        let mut cur: u64 = 0;
        if mis != 0 {
            cur = self.read_u32(bus, addr) as u64;
            if self.dsi_pending() { return; }
            cur <<= mis_bits;
            cur &= 0xFFFF_FFFF_0000_0000;
            n += mis;
        }
        while n >= 4 {
            cur |= self.gpr[r] as u64;
            self.write_u32(bus, addr, (cur >> mis_bits) as u32);
            if self.dsi_pending() { return; }
            cur <<= 32;
            addr = addr.wrapping_add(4);
            n -= 4;
            r = (r + 1) & 31;
        }
        if n != 0 {
            if n > mis {
                cur |= self.gpr[r] as u64;
                cur <<= (n - mis) * 8;
            } else {
                cur >>= (mis - n) * 8;
            }
            cur &= 0xFFFF_FFFF_0000_0000;
            cur |= ((self.read_u32(bus, addr) as u64) << (n * 8)) & 0xFFFF_FFFF;
            if self.dsi_pending() { return; }
            self.write_u32(bus, addr, (cur >> (n * 8)) as u32);
        }
    }
}
