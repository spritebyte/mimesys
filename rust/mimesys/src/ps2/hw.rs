//! The PS2's chips other than the two CPUs, and the two CPUs' views of them.
//!
//! EE physical map: 0000_0000 RAM (32 MB) · 1000_0000 I/O (timers, IPU, GIF, VIF, DMAC,
//! INTC, SIO, SIF, memory controller) · 1100_0000 VU memories · 1200_0000 GS privileged
//! registers · 1C00_0000 IOP RAM · 1FC0_0000 BIOS (4 MB).
//! IOP physical map: 0000_0000 RAM (2 MB, mirrored to 8 MB) · 1D00_0000 SIF · 1F40_2000
//! CDVD · 1F80_1000 I/O (INTC, DMA, timers, SIO2) · 1F90_0000 SPU2 · 1FC0_0000 BIOS.
//!
//! Registers nobody has modelled yet read back what was written (`io` / `iop_io`), and
//! with the debug log on, the first access to each such address is logged.

use super::mtvu::{Cmd, Mtvu, Ptrs};
use super::vif::{Vif, VifCtx};
use super::vu::Vu;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};

use super::cdvd::Cdvd;
use super::dmac::Dmac;
use super::sio2::Sio2;
use super::gs::Gs;
use super::iop_dma::IopDma;
use super::timers::{EeTimer, IopTimer};
use crate::common::cpu::r3000::R3000Bus;
use crate::common::cpu::r5900::EeBus;

pub const RAM_SIZE: usize = 32 << 20;
pub const IOP_RAM_SIZE: usize = 2 << 20;
pub const BIOS_SIZE: usize = 4 << 20;

// INTC (EE) sources
pub const INT_GS: u32 = 1 << 0;
pub const INT_SBUS: u32 = 1 << 1;
pub const INT_VBON: u32 = 1 << 2;
pub const INT_VBOF: u32 = 1 << 3;
pub const INT_VIF0: u32 = 1 << 4;
pub const INT_VIF1: u32 = 1 << 5;
pub const INT_IPU: u32 = 1 << 8;
pub const INT_TIMER0: u32 = 1 << 9;

// IOP I_STAT sources
pub const IOP_VBLANK: u32 = 1 << 0;
pub const IOP_CDVD: u32 = 1 << 2;
pub const IOP_DMA: u32 = 1 << 3;
pub const IOP_SPU2: u32 = 1 << 9;
pub const IOP_VBLANK_END: u32 = 1 << 11;
pub const IOP_SIO2: u32 = 1 << 17;

/// The SIF: EE <-> IOP mailboxes and the two DMA FIFOs (in 32-bit words)
#[derive(Serialize, Deserialize, Default)]
pub struct Sif {
    pub mscom: u32,
    pub smcom: u32,
    pub msflg: u32,
    pub smflg: u32,
    pub ee_ctrl: u32,
    pub iop_ctrl: u32,
    pub bd6: u32,
    /// SIF0: IOP -> EE; SIF1: EE -> IOP
    pub fifo0: VecDeque<u32>,
    pub fifo1: VecDeque<u32>,
    /// debugging (PS2_DMA_WATCH): the IOP address of each fifo0 word (MAX: a tag word)
    #[serde(skip)]
    pub fifo0_src: VecDeque<u32>,
    /// debugging: SIF commands / RPCs seen (bind sid, call sid + function, replies)
    #[serde(skip)]
    pub rpc: RpcLog,
}

/// What went over the SIF as commands, from the packets' headers (ps2sdk's sifcmd.h /
/// sifrpc.h layouts): word 2 is the command id; binds name a server id (sid), calls a
/// server address (named by the sid its bind reply gave) and a function number
#[derive(Default)]
pub struct RpcLog {
    pub counts: std::collections::BTreeMap<String, u64>,
    pub recent: VecDeque<String>,
    servers: std::collections::HashMap<u32, u32>,
    /// calls not answered yet, by client address: (name, call number)
    pub waiting: std::collections::BTreeMap<u32, (String, u64)>,
    pub calls: u64,
    /// the first words of the last EE -> IOP block that wasn't a command (a call's
    /// arguments arrive just before the call)
    last_data: Vec<u32>,
    /// the same block, up to 128 words, and the last 128 calls with them (printed when
    /// memory is saved at a crash: what the EE asked of a server just before)
    last_full: Vec<u32>,
    last_dest: u32,
    /// IOP address of the block being noted (set by the SIF1 DMA)
    pub dest: u32,
    pub call_args: VecDeque<String>,
    /// SIF1 block being received by the IOP: start, words
    pub blk: Option<(u32, u32)>,
}

impl RpcLog {
    /// One packet (`w` = its words); `to_iop` = EE -> IOP
    pub fn note(&mut self, w: &[u32], to_iop: bool) {
        if w.len() < 4 || w[2] & 0xFFFF_0000 != 0x8000_0000 {
            if to_iop {
                self.last_data = w.iter().take(4).copied().collect();
                self.last_full = w.iter().take(128).copied().collect();
                self.last_dest = self.dest;
            }
            return;
        }
        let g = |k: usize| w.get(k).copied().unwrap_or(0);
        let cid = w[2];
        let name = |s: &Self, srv: u32| s.servers.get(&srv).map_or(format!("@{srv:X}"), |sid| format!("{sid:X}"));
        let text = match (cid, to_iop) {
            (0x8000_0009, true) => format!("bind {:X}", g(8)),
            (0x8000_000A, true) => {
                let t = format!("call {} f{}", name(self, g(13)), g(8));
                self.calls += 1;
                let args = std::mem::take(&mut self.last_data);
                let full = std::mem::take(&mut self.last_full);
                let mut a = if full.is_empty() { format!("#{} {t}: no data", self.calls) } else { format!("#{} {t} ({} words at {:X}):", self.calls, full.len(), self.last_dest) };
                for q in full.chunks(4) { a += &format!(" [{}]", q.iter().map(|x| format!("{x:08X}")).collect::<Vec<_>>().join(" ")); }
                // runs of data-less calls to the same server function share one line
                let key = format!(" {t}: no data");
                match self.call_args.back_mut() {
                    Some(l) if full.is_empty() && l.contains(&key) => {
                        let n = l.rsplit_once(" x").and_then(|(_, n)| n.parse::<u64>().ok()).unwrap_or(1) + 1;
                        let head = l.split(": no data").next().unwrap_or("").to_string();
                        *l = format!("{head}: no data x{n}");
                    }
                    _ => {
                        if self.call_args.len() >= 128 { self.call_args.pop_front(); }
                        self.call_args.push_back(a);
                    }
                }
                self.waiting.insert(g(7), (format!("{t} args {args:X?}"), self.calls));
                t
            }
            (0x8000_0008, false) => {
                if g(8) == 0x8000_0009 && g(9) != 0 {
                    // bind reply: which sid lives at that server address (the EE asked
                    // for the sid; the IOP answers with the server)
                    let sid = self.recent.iter().rev().find_map(|r| r.strip_prefix("bind ").and_then(|x| u32::from_str_radix(x, 16).ok()));
                    if let Some(sid) = sid { self.servers.insert(g(9), sid); }
                    format!("bound {}", name(self, g(9)))
                } else if g(8) == 0x8000_0009 {
                    "bind failed (no server)".to_string()
                } else if let Some((t, _)) = self.waiting.remove(&g(7)) {
                    format!("answered {}", t.trim_start_matches("call ").split(" args").next().unwrap_or(""))
                } else {
                    format!("end {:X}", g(8))
                }
            }
            _ => format!("{} cmd {:X} [{:X} {:X}]", if to_iop { "EE" } else { "IOP" }, cid & 0xFFFF, g(3), g(4)),
        };
        // PS2_SIF_LOG=1: every RPC packet as it goes (with PS2_IOP_PCS, shows the order)
        static LOG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *LOG.get_or_init(|| std::env::var("PS2_SIF_LOG").is_ok()) {
            let n = self.counts.get(&text).copied().unwrap_or(0);
            if n < 4 || n.is_power_of_two() { crate::dlog!("PS2: SIF {} (#{})", text, n + 1); }
        }
        if crate::common::cpu::r5900::tl_on() { crate::common::cpu::r5900::tl(&format!("SIF {text}")); }
        *self.counts.entry(text.clone()).or_insert(0) += 1;
        if self.recent.len() >= 24 { self.recent.pop_front(); }
        self.recent.push_back(text);
    }
}

/// The IOP's USB host controller (OHCI, 1F80_1600): a controller with nothing plugged in.
/// Its reset completes at once and it never interrupts; registers otherwise hold what is
/// written. Without it Sony's USBD waits for the reset (HcCommandStatus HCR) to clear,
/// gives up, and leaves its thread spinning (Disgaea hangs loading the module).
#[derive(Serialize, Deserialize, Clone)]
pub struct Ohci {
    regs: [u32; 32],
}

impl Default for Ohci {
    fn default() -> Self { let mut o = Self { regs: [0; 32] }; o.reset(); o }
}

impl Ohci {
    const RH_PORTS: u32 = 2;

    fn reset(&mut self) {
        self.regs = [0; 32];
        self.regs[0x34 / 4] = 0x2EDF;                       // HcFmInterval
        self.regs[0x44 / 4] = 0x628;                        // HcLSThreshold
        self.regs[0x48 / 4] = 1 << 9 | Self::RH_PORTS;      // HcRhDescriptorA: NPS, 2 ports
    }

    pub fn read(&self, a: u32) -> u32 {
        let o = a & 0xFC;
        match o {
            0x00 => 0x10,                                           // HcRevision 1.0
            0x14 => self.regs[0x10 / 4],                            // HcInterruptDisable reads the enables
            0x54..=0x58 => 1 << 8,                                  // ports: powered, nothing connected
            0x5C..=0xFC => 0,
            _ => self.regs[o as usize / 4],
        }
    }

    pub fn write(&mut self, a: u32, v: u32) {
        let o = a & 0xFC;
        match o {
            0x00 => {}
            0x08 => {                                               // HcCommandStatus
                if v & 1 != 0 { self.reset(); }                     // HCR: done at once
                self.regs[2] = v & !1 & 0xF;
            }
            0x0C => self.regs[3] &= !v,                             // HcInterruptStatus: write 1 to clear
            0x10 => self.regs[4] |= v,                              // HcInterruptEnable
            0x14 => self.regs[4] &= !v,                             // HcInterruptDisable
            0x48 => self.regs[0x12] = (v & !0xFF) | Self::RH_PORTS,
            0x54..=0xFC => {}
            _ => self.regs[o as usize / 4] = v,
        }
    }
}

/// The IOP's i.LINK (IEEE 1394) controller (1F80_8400): nothing on the bus, as PCSX2's
/// FW.cpp. Writing CTRL2 (+0x10) reports SCLK OK (bit 3) at once; PHY register reads and
/// writes (+0x14) complete at once (a read raises the RRx interrupt when enabled). Gran
/// Turismo 3's i.LINK driver writes 2 to CTRL2 and spins until bit 3 is set.
#[derive(Serialize, Deserialize, Clone)]
pub struct Fw {
    regs: Vec<u32>,
    phy: [u8; 16],
}

impl Default for Fw {
    fn default() -> Self { Self { regs: vec![0; 0x80], phy: [0; 16] } }
}

impl Fw {
    pub const IRQ: u32 = 1 << 24;

    pub fn read(&self, a: u32) -> u32 {
        match a & 0x1FC {
            0x00 => 0xFFC0_0001,
            0x7C => 0x1000_0001,
            o => self.regs[o as usize / 4],
        }
    }

    /// Returns true when it raises the IOP's i.LINK interrupt
    pub fn write(&mut self, a: u32, v: u32) -> bool {
        let o = (a & 0x1FC) as usize / 4;
        match a & 0x1FC {
            0x08 => self.regs[o] = v & !0x80_0000,
            0x10 => self.regs[o] = 8,                               // SCLK OK
            0x14 => {
                self.regs[o] = v;
                if v & 0x4000_0000 != 0 {                           // PHY write
                    self.phy[(v >> 8 & 0xF) as usize] = v as u8;
                    self.regs[o] &= !0x4000_FFFF;
                } else if v & 0x8000_0000 != 0 {                    // PHY read
                    let r = v >> 24 & 0xF;
                    self.regs[o] = (self.regs[o] & !0x8000_0000) | self.phy[r as usize] as u32 | r << 8;
                    if self.regs[0x24 / 4] & 0x4000_0000 != 0 {     // RRx enabled
                        self.regs[0x20 / 4] |= 0x4000_0000;
                        return true;
                    }
                }
            }
            0x20 | 0x28 | 0x30 => self.regs[o] &= !v,               // interrupt status: 1 clears
            _ => self.regs[o] = v,
        }
        false
    }
}

#[derive(Serialize, Deserialize)]
pub struct Hw {
    /// VU1's thread (mtvu.rs), started with VIF1's first words. First here: dropped (and
    /// done with VU1's memory) before the rest
    #[serde(skip)]
    pub mt: Option<Box<Mtvu>>,
    /// the scan line being run (VU1 thread statistics)
    #[serde(skip)]
    pub line: u32,
    /// debugging: PS2_VU1_WATCH's last values and log count
    pub ram: Vec<u8>,
    #[serde(skip)]
    pub bios: Vec<u8>,
    pub iop_ram: Vec<u8>,
    pub vu0: Vu,
    pub vu1: Vu,
    pub vif0: Vif,
    pub vif1: Vif,
    /// COP2 CMSAR0 (VCALLMSR's start address, in 8-byte units)
    pub cmsar0: u32,
    pub vu0_code: Vec<u8>,
    pub vu0_data: Vec<u8>,
    pub vu1_code: Vec<u8>,
    pub vu1_data: Vec<u8>,
    /// EE 1000_0000-1000_FFFF, words not modelled elsewhere
    pub io: Vec<u32>,
    pub intc_stat: u32,
    pub intc_mask: u32,
    /// INTC_STAT / INTC_MASK / D_STAT written since the EE last looked (`irq_lines`)
    #[serde(skip)]
    pub irq_written: bool,
    pub dmac: Dmac,
    pub timers: [EeTimer; 4],
    pub sif: Sif,
    pub gs: Gs,
    /// the MPEG decoder
    #[serde(default)]
    pub ipu: super::ipu::Ipu,
    pub mch_ricm: u32,
    pub mch_drd: u32,
    pub rdram_sdevid: u32,
    // ---- the IOP side
    /// IOP 1F80_0000-1F80_FFFF and 1F90_0000-1F90_FFFF, words not modelled elsewhere
    pub iop_io: Vec<u32>,
    #[serde(default)]
    pub spu2: super::spu2::Spu2,
    pub i_stat: u32,
    pub i_mask: u32,
    pub i_ctrl: u32,
    pub iop_dma: IopDma,
    pub iop_timers: [IopTimer; 6],
    pub cdvd: Cdvd,
    #[serde(default)]
    pub sio2: Sio2,
    // ---- debugging
    #[serde(skip)]
    pub tty: String,
    #[serde(skip)]
    pub iop_tty: String,
    #[serde(skip)]
    pub logged: HashSet<u32>,
    #[serde(skip)]
    pub debug: bool,
    /// debugging: the last EE I/O accesses (address, value, write?)
    #[serde(skip)]
    pub io_ring: VecDeque<(u32, u32, bool)>,
    /// debugging: the last IOP I/O accesses (address, value, write?)
    #[serde(skip)]
    pub iop_ring: VecDeque<(u32, u32, bool)>,
    /// 1A00_0006: an undocumented status the BIOS waits on ("# Initialize Start."); it
    /// counts 0, 1, 2 on each read, as PCSX2 found works
    #[serde(default)]
    pub ba6: u16,
    /// GIF_MODE (bit 0 M3R mask PATH3, bit 2 IMT) and GIF_CTRL's PSE (pause)
    #[serde(default)]
    pub gif_mode: u32,
    #[serde(default)]
    pub gif_pause: bool,
    /// EE cycles PATH3's last data keeps the GIF busy (GIF_STAT OPH, APATH 3): the DMA
    /// moves it at once here, but software may wait to see the transfer under way
    /// (Buffy starts a GIF DMA, then waits for OPH and then for APATH)
    #[serde(default)]
    pub gif_busy: u32,
    #[serde(default)]
    pub ohci: Ohci,
    #[serde(default)]
    pub fw: Fw,
    /// debugging: recording VIF1 over a frame (vif1_frame.bin): the VIF1 / VU1 state at
    /// its start, then every feed (words, PATH3 running, PATH3 held) and VU1 start
    #[serde(skip)]
    pub vif_rec: Option<(Vec<u8>, Vec<VifEvent>)>,
}

/// One recorded VIF1 / VU1 event
#[derive(Clone, Serialize, Deserialize)]
pub enum VifEvent { Feed(Vec<u32>, bool, bool), Run(u32) }

/// "VIF1", then bincode of (state, events); state = (Vif, Vu, code, data)
pub fn vif_frame_file(state: &[u8], ev: &[VifEvent]) -> Vec<u8> {
    let cfg = bincode::config::standard().with_fixed_int_encoding();
    let mut out = b"VIF1".to_vec();
    out.extend_from_slice(&(state.len() as u64).to_le_bytes());
    out.extend_from_slice(state);
    if let Ok(e) = bincode::serde::encode_to_vec(ev, cfg) { out.extend_from_slice(&e); }
    out
}

impl Hw {
    pub fn new(bios: Vec<u8>) -> Self {
        let cdvd = Cdvd::with_bios(&bios);
        Self {
            mt: None,
            line: 0,
            ram: vec![0; RAM_SIZE],
            bios,
            iop_ram: vec![0; IOP_RAM_SIZE],
            vu0: Vu::new(false),
            vu1: Vu::new(true),
            vif0: Vif::new(false),
            vif1: Vif::new(true),
            cmsar0: 0,
            vu0_code: vec![0; 0x1000],
            vu0_data: vec![0; 0x1000],
            vu1_code: vec![0; 0x4000],
            vu1_data: vec![0; 0x4000],
            io: vec![0; 0x4000],
            intc_stat: 0,
            intc_mask: 0,
            irq_written: false,
            gif_mode: 0,
            gif_pause: false,
            gif_busy: 0,
            ohci: Ohci::default(),
            fw: Fw::default(),
            vif_rec: None,
            dmac: Dmac::default(),
            timers: Default::default(),
            sif: Sif::default(),
            gs: Gs::new(),
            ipu: Default::default(),
            mch_ricm: 0,
            mch_drd: 0,
            rdram_sdevid: 0,
            iop_io: vec![0; 0x8000],
            spu2: Default::default(),
            i_stat: 0,
            i_mask: 0,
            i_ctrl: 0,
            iop_dma: IopDma::default(),
            iop_timers: Default::default(),
            cdvd,
            sio2: Sio2::default(),
            tty: String::new(),
            iop_tty: String::new(),
            logged: HashSet::new(),
            debug: false,
            io_ring: VecDeque::new(),
            iop_ring: VecDeque::new(),
            ba6: 0,
        }
    }

    /// INT0 (INTC) for the EE
    pub fn int0(&self) -> bool { self.intc_stat & self.intc_mask != 0 }

    pub fn raise_intc(&mut self, bits: u32) { self.intc_stat |= bits; }

    /// The IOP's interrupt line
    pub fn iop_irq(&self) -> bool { self.i_ctrl & 1 != 0 && self.i_stat & self.i_mask != 0 }

    pub fn raise_iop(&mut self, bits: u32) { self.i_stat |= bits; }

    /// The GS raised (or still has) an unmasked flag
    pub fn update_gs_irq(&mut self) { if self.gs.irq() { self.intc_stat |= INT_GS; } }

    fn note(&mut self, what: &str, a: u32, v: Option<u32>) {
        if self.debug && self.logged.insert(a) {
            match v {
                Some(v) => crate::dlog!("PS2: {what} write {a:08X} = {v:08X} (first; not modelled)"),
                None => crate::dlog!("PS2: {what} read {a:08X} (first; not modelled)"),
            }
        }
    }

    /// The EE console (KPUTCHAR, 1000_F180): whole lines to the log
    fn putc(&mut self, c: u8) { console(&mut self.tty, "EE", c); }

    /// The IOP console (1F80_2080, the PS1's expansion debug port)
    fn iop_putc(&mut self, c: u8) { console(&mut self.iop_tty, "IOP", c); }

    // ================================================================== EE I/O (32-bit)

    pub fn ee_io_read(&mut self, a: u32) -> u32 {
        let v = self.ee_io_read_inner(a);
        if self.debug { self.ring(a, v, false); }
        v
    }

    fn ring(&mut self, a: u32, v: u32, w: bool) {
        // a loop polling one register would flood the ring: repeats only count once
        if self.io_ring.back() == Some(&(a, v, w)) { return; }
        if self.io_ring.len() >= 16 { self.io_ring.pop_front(); }
        self.io_ring.push_back((a, v, w));
    }

    fn ee_io_read_inner(&mut self, a: u32) -> u32 {
        let off = a & 0xFFFF;
        match off {
            0x0000..=0x1FFF => self.timers[(off >> 11) as usize].read(off & 0x7FF),
            0x8000..=0xEFFF => self.dmac.read(off),
            0xF000 => self.intc_stat,
            0xF010 => self.intc_mask,
            0xF200 => self.sif.mscom,
            0xF210 => self.sif.smcom,
            0xF220 => self.sif.msflg,
            0xF230 => self.sif.smflg,
            0xF240 => self.sif.ee_ctrl | 0xF000_0102,
            0xF260 => self.sif.bd6,
            0xF430 => 0,
            0xF440 => self.mch_drd_read(),
            0xF520 => self.dmac.enable,
            0x2000..=0x203F => self.ipu.read(off),
            0x3020 => { self.vu1_sync_for(super::mtvu::W_STAT); self.gif_stat() }
            0x3800 => self.vif0.stat(),
            0x3C00 => {
                self.vu1_sync_for(super::mtvu::W_STAT);
                // GS -> EE (BUSDIR): FDR, and FQC counts the GS's local -> host data waiting
                // for the CPU at 1000_5000. Soul Calibur II reads a picture back that way
                // (libgraph StoreImage: polls FQC, then LQ from the FIFO); FQC 0 timed out
                // and the game froze before a fight on some stages
                let mut st = self.vif1.stat();
                if self.gs.busdir & 1 != 0 && readback_fqc_on() {
                    st = (st & !(0x1F << 24)) | 1 << 23 | (self.gs.readback.len().min(16) as u32) << 24;
                }
                st
            }
            0x3820 => self.vif0.err,
            0x3C20 => self.vif1.err,
            0x3830 => self.vif0.mark,
            0x3C30 => self.vif1.mark,
            0x3880 => self.vif0.code_reg(),
            0x3C80 => { self.vu1_sync_for(super::mtvu::W_STAT); self.vif1.code_reg() }
            _ => {
                self.note("EE I/O", a, None);
                self.io[(off >> 2) as usize]
            }
        }
    }

    /// `mask`: the bytes being written (narrow stores)
    pub fn ee_io_write(&mut self, a: u32, v: u32, mask: u32) {
        if self.debug { self.ring(a, v & mask, true); }
        let off = a & 0xFFFF;
        if matches!(off, 0xE010 | 0xF000 | 0xF010) { self.irq_written = true; }
        match off {
            0x0000..=0x1FFF => self.timers[(off >> 11) as usize].write(off & 0x7FF, v),
            0x2000..=0x203F => {
                if crate::common::cpu::r5900::tl_on() {
                    let pc = crate::common::cpu::r5900::NOW_PC.load(std::sync::atomic::Ordering::Relaxed);
                    let reg = match off & 0x30 { 0x00 => "CMD", 0x10 => "CTRL", 0x20 => "BP", _ => "TOP" };
                    crate::common::cpu::r5900::tl(&format!("IPU {reg} = {:08X} (pc {pc:08X}) {}", v & mask, self.ipu.tl_state()));
                }
                if self.ipu.write(off, v & mask) {
                    self.intc_stat |= INT_IPU;
                    if crate::common::cpu::r5900::tl_on() { crate::common::cpu::r5900::tl(&format!("IPU done at once: {}", self.ipu.tl_state())); }
                }
            }
            0x8000..=0xEFFF => self.dmac.write(off, v, mask),
            0xF000 => self.intc_stat &= !(v & mask),
            0xF010 => self.intc_mask ^= v & mask & 0x7FFF,
            0x3000 => {
                // GIF_CTRL: RST clears the mask / pause state, PSE pauses PATH3
                if v & 1 != 0 { self.gif_mode = 0; self.gif_pause = false; }
                self.gif_pause = v & 8 != 0;
                self.update_gif_hold();
            }
            0x3010 => { self.gif_mode = v & 5; self.update_gif_hold(); }
            0x3810 => { self.vif0.fbrst(v); self.vif_feed(false, &[]); }
            0x3C10 => { self.vif1.fbrst(v); self.vif_feed(true, &[]); }
            0x3820 => self.vif0.err = v & 7,
            0x3C20 => self.vif1.err = v & 7,
            // (writing MARK clears STAT.MRK)
            0x3830 => { self.vif0.mark = v & 0xFFFF; self.vif0.mrk = false; }
            0x3C30 => { self.vif1.mark = v & 0xFFFF; self.vif1.mrk = false; }
            0xF180 => self.putc(v as u8),
            0xF200 => self.sif.mscom = v,
            0xF220 => self.sif.msflg |= v,
            0xF230 => self.sif.smflg &= !v,
            0xF240 => self.sif.ee_ctrl = v,
            0xF260 => self.sif.bd6 = v,
            0xF430 => {
                // MCH_RICM: the RDRAM init handshake (ps2tek)
                let sa = v >> 16 & 0xFFF;
                let sbc = v >> 6 & 0xF;
                if sa == 0x21 && sbc == 1 && self.mch_drd >> 7 & 1 == 0 { self.rdram_sdevid = 0; }
                self.mch_ricm = v & !0x8000_0000;
            }
            0xF440 => self.mch_drd = v,
            // memory-controller command: bit 31 = busy, which the BIOS polls (9FC41918):
            // done at once
            0xF410 => self.io[(off >> 2) as usize] = v & mask & 0x7FFF_FFFF,
            0xF590 => self.dmac.enable = v,
            _ => {
                self.note("EE I/O", a, Some(v));
                let w = &mut self.io[(off >> 2) as usize];
                *w = (*w & !mask) | (v & mask);
            }
        }
    }

    fn mch_drd_read(&mut self) -> u32 {
        let sop = self.mch_ricm >> 6 & 0xF;
        let sa = self.mch_ricm >> 16 & 0xFFF;
        if sop != 0 { return 0; }
        match sa {
            0x21 => if self.rdram_sdevid < 2 { self.rdram_sdevid += 1; 0x1F } else { 0 },
            0x23 => 0x0D0D,
            0x24 => 0x0090,
            0x40 => self.mch_ricm & 0x1F,
            _ => 0,
        }
    }

    fn gs_read(&mut self, a: u32) -> u64 {
        if a & 0x1000 != 0 { self.vu1_sync_for(super::mtvu::W_GS_READ); }
        match a & 0x1FFF {
            o @ 0x0000..=0x00EF => self.gs.pregs[(o >> 4) as usize],
            0x1000 => self.gs.csr_read(),
            0x1010 => self.gs.imr,
            0x1040 => self.gs.busdir,
            0x1080 => self.gs.siglblid,
            _ => 0,
        }
    }

    fn gs_write(&mut self, a: u32, v: u64) {
        // (clearing only CSR's HSINT / VSINT doesn't depend on VU1's GS data: vblank
        // handlers do it every frame)
        if a & 0x1000 != 0 && !(a & 0x1FFF == 0x1000 && v & !0xC == 0) { self.vu1_sync_for(super::mtvu::W_GS_WRITE); }
        match a & 0x1FFF {
            o @ 0x0000..=0x00EF => {
                let r = &mut self.gs.pregs[(o >> 4) as usize];
                if *r != v {
                    // (a flip: the frame's end waits for the drawing queued before it)
                    if let Some(mt) = self.mt.as_deref_mut() { mt.flip_mark = mt.sent(); }
                }
                *r = v;
            }
            0x1000 => {
                if crate::common::cpu::r5900::tl_on() {
                    crate::common::cpu::r5900::tl(&format!("EE writes GS CSR {v:X} (CSR was {:X}, SIGLBLID {:X})", self.gs.csr & 0x1F, self.gs.siglblid));
                }
                self.gs.csr_write(v)
            }
            0x1010 => { self.gs.imr = v & 0x7F00; self.update_gs_irq(); }
            0x1040 => self.gs.busdir = v,
            0x1080 => {
                if crate::common::cpu::r5900::tl_on() {
                    crate::common::cpu::r5900::tl(&format!("EE writes GS SIGLBLID {v:X} (was {:X})", self.gs.siglblid));
                }
                self.gs.siglblid = v
            }
            _ => {}
        }
    }

    // ================================================================== the IOP's I/O

    fn iop_io_read(&mut self, a: u32) -> u32 {
        let v = self.iop_io_read_inner(a);
        if self.debug { iop_ring(&mut self.iop_ring, a, v, false); }
        v
    }

    fn iop_io_read_inner(&mut self, a: u32) -> u32 {
        match a {
            0x1F80_1070 => self.i_stat,
            0x1F80_1074 => self.i_mask,
            0x1F80_1078 => { let v = self.i_ctrl; self.i_ctrl = 0; v }
            0x1F80_1080..=0x1F80_10FF | 0x1F80_1500..=0x1F80_157F => self.iop_dma.read(a),
            0x1F80_1100..=0x1F80_112F => self.iop_timers[((a >> 4) & 3) as usize].read(a & 0xF),
            0x1F80_1480..=0x1F80_14AF => self.iop_timers[3 + ((a >> 4) & 3) as usize].read(a & 0xF),
            0x1F80_8200..=0x1F80_82FF => self.sio2.read(a),
            0x1F80_1600..=0x1F80_16FF => self.ohci.read(a),
            0x1F80_8400..=0x1F80_85FF => self.fw.read(a),
            0x1F90_0000..=0x1F90_07FF => {
                let o = a & 0x7FC;
                self.spu2.read16(o) as u32 | (self.spu2.read16(o + 2) as u32) << 16
            }
            _ => {
                self.note("IOP I/O", a, None);
                self.iop_io[((a & 0x1_FFFF) >> 2) as usize & 0x7FFF]
            }
        }
    }

    fn iop_io_write(&mut self, a: u32, v: u32, mask: u32) {
        if self.debug { iop_ring(&mut self.iop_ring, a, v & mask, true); }
        match a {
            0x1F80_1070 => self.i_stat &= v | !mask,
            0x1F80_2080 => self.iop_putc(v as u8),
            0x1F80_8200..=0x1F80_82FF => self.sio2.write(a, v & mask),
            0x1F80_1600..=0x1F80_16FF => {
                // (the command / interrupt registers act on the 1 bits written)
                let v = if (0x08..=0x14).contains(&(a & 0xFC)) { v & mask } else { (self.ohci.read(a) & !mask) | (v & mask) };
                self.ohci.write(a, v);
            }
            0x1F80_8400..=0x1F80_85FF => {
                // (interrupt status and PHY access act on the bits written)
                let v = if matches!(a & 0x1FC, 0x14 | 0x20 | 0x28 | 0x30) { v & mask } else { (self.fw.read(a) & !mask) | (v & mask) };
                if self.fw.write(a, v) { self.i_stat |= Fw::IRQ; }
            }
            0x1F80_1074 => self.i_mask = (self.i_mask & !mask) | (v & mask),
            0x1F80_1078 => self.i_ctrl = v & 1,
            0x1F80_1080..=0x1F80_10FF | 0x1F80_1500..=0x1F80_157F => self.iop_dma.write(a, v, mask),
            0x1F80_1100..=0x1F80_112F => self.iop_timers[((a >> 4) & 3) as usize].write(a & 0xF, v),
            0x1F80_1480..=0x1F80_14AF => self.iop_timers[3 + ((a >> 4) & 3) as usize].write(a & 0xF, v),
            0x1F90_0000..=0x1F90_07FF => {
                let o = a & 0x7FC;
                if mask & 0xFFFF != 0 { self.spu2.write16(o, v as u16); }
                if mask >> 16 != 0 { self.spu2.write16(o + 2, (v >> 16) as u16); }
            }
            _ => {
                self.note("IOP I/O", a, Some(v));
                let w = &mut self.iop_io[((a & 0x1_FFFF) >> 2) as usize & 0x7FFF];
                *w = (*w & !mask) | (v & mask);
            }
        }
    }

    fn sif_iop_read(&mut self, a: u32) -> u32 {
        match a & 0xFF {
            0x00 => self.sif.mscom,
            0x10 => self.sif.smcom,
            0x20 => self.sif.msflg,
            0x30 => self.sif.smflg,
            0x40 => self.sif.iop_ctrl | 0xF000_0002,
            0x60 => self.sif.bd6,
            _ => 0,
        }
    }

    fn sif_iop_write(&mut self, a: u32, v: u32) {
        match a & 0xFF {
            0x10 => self.sif.smcom = v,
            0x20 => self.sif.msflg &= !v,
            0x30 => self.sif.smflg |= v,
            0x40 => self.sif.iop_ctrl = v,
            0x60 => self.sif.bd6 = v,
            _ => {}
        }
    }
}

/// A loop polling one register would flood the ring: repeats only count once
fn iop_ring(r: &mut VecDeque<(u32, u32, bool)>, a: u32, v: u32, w: bool) {
    if r.back() == Some(&(a, v, w)) { return; }
    if r.len() >= 16 { r.pop_front(); }
    r.push_back((a, v, w));
}

fn console(buf: &mut String, who: &str, c: u8) {
    if c == b'\n' {
        let line = std::mem::take(buf);
        crate::dlog!("{who} TTY: {line}");
    } else if c != b'\r' {
        buf.push(c as char);
        if buf.len() > 512 { let l = std::mem::take(buf); crate::dlog!("{who} TTY: {l}"); }
    }
}

// ====================================================================== the EE's view

pub struct EeView<'a>(pub &'a mut Hw);

impl EeView<'_> {
    fn rd32(&mut self, pa: u32) -> u32 {
        let h = &mut *self.0;
        match pa {
            0x0000_0000..=0x01FF_FFFF => rd32(&h.ram, pa as usize & (RAM_SIZE - 1)),
            0x1000_0000..=0x1000_FFFF => h.ee_io_read(pa),
            0x1100_8000..=0x1100_FFFF if h.mt.is_some() => { h.vu1_sync_for(super::mtvu::W_VU_READ); rd32(vu_mem(h, pa), (pa & 0x3FFF) as usize & (vu_mem(h, pa).len() - 1)) }
            0x1100_0000..=0x1100_FFFF => rd32(vu_mem(h, pa), (pa & 0x3FFF) as usize & (vu_mem(h, pa).len() - 1)),
            0x1200_0000..=0x1200_1FFF => (h.gs_read(pa & !7) >> (8 * (pa & 4))) as u32,
            0x1C00_0000..=0x1C1F_FFFF => rd32(&h.iop_ram, (pa & 0x1F_FFFF) as usize),
            0x1FC0_0000..=0x1FFF_FFFF => rd32(&h.bios, (pa as usize) & (BIOS_SIZE - 1)),
            0x1A00_0004 => {
                let v = h.ba6;
                h.ba6 = (h.ba6 + 1) % 3;
                (v as u32) << 16
            }
            0x1A00_0000..=0x1A00_FFFF => 0,
            _ => { h.note("EE bus", pa, None); 0 }
        }
    }

    fn wr32(&mut self, pa: u32, v: u32, mask: u32) {
        let h = &mut *self.0;
        match pa {
            0x0000_0000..=0x01FF_FFFF => wr32m(&mut h.ram, pa as usize & (RAM_SIZE - 1), v, mask),
            0x1000_0000..=0x1000_FFFF => h.ee_io_write(pa, v, mask),
            0x1100_0000..=0x1100_FFFF => {
                if pa & 0x8000 != 0 { h.vu1_sync_for(super::mtvu::W_VU_WRITE); }
                // micro memory changed: the JIT checks its blocks again
                match pa & 0xC000 { 0x0000 => h.vu0.code_gen += 1, 0x8000 => h.vu1.code_gen += 1, _ => {} }
                let m = vu_mem_mut(h, pa);
                let o = (pa & 0x3FFF) as usize & (m.len() - 1);
                wr32m(m, o, v, mask);
            }
            0x1200_0000..=0x1200_1FFF => {
                // 32-bit halves of the 64-bit registers
                let base = pa & !7;
                let sh = 8 * (pa & 4);
                let m64 = (mask as u64) << sh;
                // CSR's flag bits clear on 1: pass only what was written
                if base & 0x1FFF == 0x1000 {
                    h.gs_write(base, (v as u64) << sh & m64);
                } else {
                    let old = h.gs_read(base);
                    let new = (old & !m64) | ((v as u64) << sh & m64);
                    h.gs_write(base, new);
                }
            }
            0x1C00_0000..=0x1C1F_FFFF => { h.iop_dma.pages.touch(pa & 0x1F_FFFF); wr32m(&mut h.iop_ram, (pa & 0x1F_FFFF) as usize, v, mask) }
            0x1A00_0000..=0x1A00_FFFF => {}
            _ => h.note("EE bus", pa, Some(v)),
        }
    }
}

fn vu_mem(h: &Hw, pa: u32) -> &Vec<u8> {
    match pa & 0xC000 { 0x0000 => &h.vu0_code, 0x4000 => &h.vu0_data, 0x8000 => &h.vu1_code, _ => &h.vu1_data }
}

fn vu_mem_mut(h: &mut Hw, pa: u32) -> &mut Vec<u8> {
    match pa & 0xC000 { 0x0000 => &mut h.vu0_code, 0x4000 => &mut h.vu0_data, 0x8000 => &mut h.vu1_code, _ => &mut h.vu1_data }
}

#[inline]
pub fn rd32(m: &[u8], o: usize) -> u32 { u32::from_le_bytes(m[o..o + 4].try_into().unwrap()) }
#[inline]
pub fn wr32(m: &mut [u8], o: usize, v: u32) { m[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
#[inline]
fn wr32m(m: &mut [u8], o: usize, v: u32, mask: u32) {
    if mask == u32::MAX { wr32(m, o, v); } else { let old = rd32(m, o); wr32(m, o, (old & !mask) | (v & mask)); }
}

impl EeBus for EeView<'_> {
    /// Reading INTC_STAT with a pending INT0: the interrupt follows straight after (a
    /// poll may see the bit, but the kernel's handler still runs before the code moves on)
    fn int0_on_read(&mut self, pa: u32) -> bool { pa == 0x1000_F000 && super::int0_mode().1 && self.0.int0() }
    fn irq_lines(&mut self) -> Option<(bool, bool)> {
        let h = &mut *self.0;
        if !std::mem::take(&mut h.irq_written) { return None; }
        Some((h.int0(), h.dmac.int1()))
    }
    fn jit_mem(&mut self) -> Option<crate::common::cpu::r5900::jit::JitMem> {
        let h = &mut *self.0;
        Some(crate::common::cpu::r5900::jit::JitMem {
            ram: h.ram.as_mut_ptr(), ram_len: h.ram.len(),
            rom: h.bios.as_ptr(), rom_base: 0x1FC0_0000, rom_len: h.bios.len().min(BIOS_SIZE),
        })
    }
    fn read8(&mut self, pa: u32) -> u8 {
        if pa < RAM_SIZE as u32 { return self.0.ram[pa as usize]; }
        // the CDVD registers are on the EE's bus too: OSDSYS's disc thread reads the
        // disc type (1F40_200F) directly
        if (0x1F40_2000..0x1F40_2100).contains(&pa) { return self.0.cdvd.read(pa); }
        (self.rd32(pa & !3) >> (8 * (pa & 3))) as u8
    }
    fn read16(&mut self, pa: u32) -> u16 {
        if pa < RAM_SIZE as u32 { let o = pa as usize; return u16::from_le_bytes([self.0.ram[o], self.0.ram[o + 1]]); }
        (self.rd32(pa & !3) >> (8 * (pa & 2))) as u16
    }
    fn read32(&mut self, pa: u32) -> u32 { self.rd32(pa) }
    fn read64(&mut self, pa: u32) -> u64 {
        if pa < RAM_SIZE as u32 { let o = pa as usize; return u64::from_le_bytes(self.0.ram[o..o + 8].try_into().unwrap()); }
        if (0x1200_0000..0x1200_2000).contains(&pa) { return self.0.gs_read(pa); }
        self.rd32(pa) as u64 | (self.rd32(pa + 4) as u64) << 32
    }
    fn read128(&mut self, pa: u32) -> u128 {
        if pa < RAM_SIZE as u32 { let o = pa as usize; return u128::from_le_bytes(self.0.ram[o..o + 16].try_into().unwrap()); }
        // the IPU's output FIFO
        if (0x1000_7000..0x1000_7010).contains(&pa) { return self.0.ipu.fifo_read(); }
        // VIF1's FIFO read by the CPU: the GS's local -> host data
        if (0x1000_5000..0x1000_6000).contains(&pa) { self.0.vu1_sync_all(super::mtvu::W_READBACK); return self.0.gs.readback.pop_front().unwrap_or(0); }
        self.read64(pa) as u128 | (self.read64(pa + 8) as u128) << 64
    }
    fn write8(&mut self, pa: u32, v: u8) {
        if pa < RAM_SIZE as u32 { self.0.ram[pa as usize] = v; return; }
        let sh = 8 * (pa & 3);
        self.wr32(pa & !3, (v as u32) << sh, 0xFF << sh);
    }
    fn write16(&mut self, pa: u32, v: u16) {
        if pa < RAM_SIZE as u32 { let o = pa as usize; self.0.ram[o..o + 2].copy_from_slice(&v.to_le_bytes()); return; }
        let sh = 8 * (pa & 2);
        self.wr32(pa & !3, (v as u32) << sh, 0xFFFF << sh);
    }
    fn write32(&mut self, pa: u32, v: u32) { self.wr32(pa, v, u32::MAX); }
    fn write64(&mut self, pa: u32, v: u64) {
        if pa < RAM_SIZE as u32 { let o = pa as usize; self.0.ram[o..o + 8].copy_from_slice(&v.to_le_bytes()); return; }
        if (0x1200_0000..0x1200_2000).contains(&pa) { self.0.gs_write(pa, v); return; }
        self.wr32(pa, v as u32, u32::MAX);
        self.wr32(pa + 4, (v >> 32) as u32, u32::MAX);
    }
    fn write128(&mut self, pa: u32, v: u128) {
        if pa < RAM_SIZE as u32 { let o = pa as usize; self.0.ram[o..o + 16].copy_from_slice(&v.to_le_bytes()); return; }
        // the FIFOs (1000_4000-1000_7FFF) take whole quadwords: the GIF's (1000_6000) goes
        // to the GS (PATH3); VIF / IPU in later stages
        if (0x1000_6000..0x1000_7000).contains(&pa) { self.0.gs_feed_after_vu1(4, vec![v]); return; }
        if (0x1000_4000..0x1000_6000).contains(&pa) {
            let words: [u32; 4] = std::array::from_fn(|k| (v >> (32 * k)) as u32);
            self.0.vif_feed(pa >= 0x1000_5000, &words);
            return;
        }
        if (0x1000_7010..0x1000_7020).contains(&pa) { self.0.ipu.fifo_write(v); return; }
        if (0x1000_4000..0x1000_8000).contains(&pa) { return; }
        self.write64(pa, v as u64);
        self.write64(pa + 8, (v >> 64) as u64);
    }
    fn fetch32(&mut self, pa: u32) -> u32 {
        if pa < RAM_SIZE as u32 { return rd32(&self.0.ram, pa as usize); }
        if pa >= 0x1FC0_0000 { return rd32(&self.0.bios, pa as usize & (BIOS_SIZE - 1)); }
        self.rd32(pa)
    }
    fn cpcond0(&mut self) -> bool { self.0.dmac.cpcond0() }

    /// COP2: moves between EE and VU0 registers (QMFC2 / CFC2 / QMTC2 / CTC2), VU0
    /// macro instructions, VCALLMS / VCALLMSR, and CTC2 CMSAR1 starting VU1. Programs
    /// run to the end at once, so VPU_STAT always reads 0 (nothing busy).
    fn cop2_op(&mut self, op: u32, gpr: &mut [u128; 32]) -> u32 {
        let h = &mut *self.0;
        let rs = op >> 21 & 31;
        let rt = (op >> 16 & 31) as usize;
        let rd = (op >> 11 & 31) as usize;
        match rs {
            1 => if rt != 0 { gpr[rt] = h.vu0.get_vf(rd); },
            2 => if rt != 0 {
                if rd == 29 { h.vu1_sync_for(super::mtvu::W_STAT); }
                let v = match rd { 27 => h.cmsar0, 28 | 29 | 31 => 0, _ => h.vu0.ctrl_read(rd) };
                gpr[rt] = v as i32 as i64 as u64 as u128;
            },
            5 => h.vu0.set_vf(rd, gpr[rt]),
            6 => {
                let v = gpr[rt] as u32;
                match rd {
                    27 => h.cmsar0 = v & 0xFFFF,
                    28 | 29 => {}                              // FBRST, VPU_STAT
                    31 => h.run_vu1((v & 0xFFFF) * 8),         // CMSAR1: start VU1
                    _ => h.vu0.ctrl_write(rd, v),
                }
            }
            0x10..=0x1F => match op & 0x3F {
                0x38 => h.run_vu0((op >> 6 & 0x7FFF) * 8),   // VCALLMS
                0x39 => { let a = h.cmsar0 * 8; h.run_vu0(a); } // VCALLMSR
                _ => if !h.vu0.macro_fmac(op) { h.vu0_macro(op) },
            },
            _ => {}
        }
        0
    }
    fn cop2_vf_read(&mut self, reg: u32) -> u128 { self.0.vu0.get_vf(reg as usize) }
    fn vu0_layout() -> Option<crate::common::cpu::r5900::jit::Vu0Layout> {
        use super::vu::Vu;
        super::vu::macro_inline_ok().then(|| crate::common::cpu::r5900::jit::Vu0Layout {
            vf: std::mem::offset_of!(Vu, vf), acc: std::mem::offset_of!(Vu, acc), q: std::mem::offset_of!(Vu, q),
            i: std::mem::offset_of!(Vu, i), mac: std::mem::offset_of!(Vu, mac), status: std::mem::offset_of!(Vu, status),
        })
    }
    fn vu0_fmac_class(op: u32) -> Option<(u8, u8, bool)> { super::vu::fmac_class(op) }
    fn vu0_ready(&mut self) -> *mut u8 {
        let v = &mut self.0.vu0;
        if v.settled() { v as *mut super::vu::Vu as *mut u8 } else { std::ptr::null_mut() }
    }
    fn cop2_vf_write(&mut self, reg: u32, v: u128) { self.0.vu0.set_vf(reg as usize, v); }
}

impl Hw {
    /// Words for VIF0 (`vif1` false) or VIF1; what they send to the GS goes there
    /// GIF_STAT: M3R, M3P, IMT, PSE; while PATH3 is held with the GIF channel running, its
    /// data waits in the FIFO (FQC, P3Q); OPH and APATH 3 for a while after PATH3 data.
    pub fn gif_stat(&self) -> u32 {
        let mut s = (self.gif_mode & 5) | (self.vif1.mskpath3 as u32) << 1 | (self.gif_pause as u32) << 3;
        let g = &self.dmac.ch[super::dmac::GIF];
        if self.dmac.gif_hold && g.chcr & 0x100 != 0 {
            s |= 1 << 6 | g.qwc.clamp(1, 16) << 24;
        }
        if self.gif_busy > 0 { s |= 1 << 9 | 3 << 10; }
        s
    }

    /// VIF1 waiting at FLUSHA: carry on once PATH3 has finished (or been masked)
    pub fn vif1_flusha_check(&mut self) {
        let running = self.dmac.ch[super::dmac::GIF].chcr & 0x100 != 0;
        if self.vif1.p3_packet_wait && (!self.dmac.gif_one_packet || !running) {
            self.dmac.gif_one_packet = false;
            self.vif1.p3_packet_wait = false;
            self.vif_feed(true, &[]);
        }
        if self.vif1.flusha_wait && !(running && !self.dmac.gif_hold) {
            if crate::common::cpu::r5900::tl_on() { crate::common::cpu::r5900::tl("VIF1 FLUSHA wait over"); }
            self.vif1.flusha_wait = false;
            self.vif_feed(true, &[]);
        }
    }

    pub fn update_gif_hold(&mut self) {
        self.dmac.gif_hold = self.gif_mode & 1 != 0 || self.vif1.mskpath3 || self.gif_pause;
    }

    fn vu1_watch_check(&mut self, why: &str) {
        if vu1_watch().is_empty() { return; }
        let ctx = format!("VIF1 code {:08X} TOPS {:X} | VU1 program {} from {:X} TOP {:X} pc {:X}",
            self.vif1.code_reg(), self.vif1.tops, self.vu1.programs, self.vu1.start_pc, self.vu1.top, self.vu1.pc);
        vu1_watch_note(&self.vu1_data, why, &ctx);
    }

    pub fn vif_feed(&mut self, vif1: bool, words: &[u32]) {
        if vif1 {
            if self.mt_use() { self.vif1_feed_mt(words); return; }
            self.vu1_wait_mt(super::mtvu::W_OTHER);
            self.vu1_watch_check("between VIF1 feeds: EE / DMA");
        }
        let mut gs = Vec::new();
        let gif_running = self.dmac.ch[super::dmac::GIF].chcr & 0x100 != 0;
        let gif_held = self.gif_mode & 1 != 0 || self.gif_pause;
        if vif1 {
            if let Some((_, ev)) = &mut self.vif_rec { ev.push(VifEvent::Feed(words.to_vec(), gif_running, gif_held)); }
        }
        let irq = if vif1 {
            let mut cx = VifCtx { code: &mut self.vu1_code, data: &mut self.vu1_data, vu: &mut self.vu1, gs: &mut gs, gif_running, gif_held, q: None };
            self.vif1.feed(words, &mut cx)
        } else {
            let mut cx = VifCtx { code: &mut self.vu0_code, data: &mut self.vu0_data, vu: &mut self.vu0, gs: &mut gs, gif_running, gif_held, q: None };
            self.vif0.feed(words, &mut cx)
        };
        if irq { self.intc_stat |= if vif1 { INT_VIF1 } else { INT_VIF0 }; }
        if vif1 {
            self.update_gif_hold();
            if self.vif1.p3_packet_wait { self.dmac.gif_one_packet = true; }
            self.vu1_watch_check("VIF1 feed");
        }
        let srcs = std::mem::take(&mut self.vif1.dbg_gs_src);
        if vif1 && !srcs.is_empty() && !gs.is_empty() {
            let mut src = vec![u32::MAX; gs.len()];
            for (i, a) in srcs { if i < src.len() { src[i] = a; } }
            super::gs::set_feed_path(2);
            self.gs.set_path(2);
            for (q, a) in gs.into_iter().zip(src) {
                super::gs::set_feed_src(a);
                self.gs.feed(q);
            }
            super::gs::set_feed_src(u32::MAX);
            self.update_gs_irq();
            return;
        }
        self.to_gs(gs);
    }

    /// VIF1's deferred program (`Vif::run_later`) runs now: queued for the VU1 thread, or
    /// run here
    pub fn vif1_run_later(&mut self) {
        if self.vif1.run_later.is_none() { return; }
        if self.mt_use() {
            if let Some(mt) = self.mt.as_deref_mut() {
                let Mtvu { batch, dummy_code, dummy_data, dummy_vu, .. } = mt;
                let mut gs = Vec::new();
                let mut cx = VifCtx { code: dummy_code, data: dummy_data, vu: dummy_vu, gs: &mut gs, gif_running: false, gif_held: false, q: Some(batch) };
                self.vif1.run_later_now(&mut cx);
            }
            let p = self.mt_ptrs();
            if let Some(mt) = self.mt.as_deref_mut() { mt.send(p); }
            return;
        }
        let mut gs = Vec::new();
        let gif_running = self.dmac.ch[super::dmac::GIF].chcr & 0x100 != 0;
        let gif_held = self.gif_mode & 1 != 0 || self.gif_pause;
        let mut cx = VifCtx { code: &mut self.vu1_code, data: &mut self.vu1_data, vu: &mut self.vu1, gs: &mut gs, gif_running, gif_held, q: None };
        self.vif1.run_later_now(&mut cx);
        self.to_gs(gs);
    }

    /// Each tick: a deferred VU1 program runs once no more VIF1 data is coming soon (DMA
    /// stopped, VIF blocked) or after `ee` cycles add up to about a program's length
    pub fn vif1_later_tick(&mut self, ee: u32) {
        if self.vif1.run_later.is_none() { return; }
        self.vif1.later_age = self.vif1.later_age.saturating_add(ee);
        let dma = self.dmac.ch[super::dmac::VIF1].chcr & 0x100 != 0;
        if !dma || self.vif1.blocked() || self.vif1.later_age > 4000 { self.vif1_run_later(); }
    }

    /// Each tick: VU1's program runs on for `ee` cycles less; a VIF1 command waiting for
    /// it goes on once it has ended
    pub fn vif1_busy_tick(&mut self, ee: u32) {
        self.vif1.vu_timed = super::vif::vu_busy_on();
        self.vif1.vu_busy = self.vif1.vu_busy.saturating_sub(ee as u64);
        if self.vif1.vu_wait && self.vif1.vu_busy == 0 {
            self.vif1.vu_wait = false;
            self.vif_feed(true, &[]);
        }
    }

    pub fn run_vu1(&mut self, addr: u32) {
        self.vif1_run_later();
        if self.mt_use() {
            let p = self.mt_ptrs();
            if let Some(mt) = self.mt.as_deref_mut() {
                mt.batch.push(Cmd::Call { pc: Some(addr), top: None, itop: None });
                mt.send(p);
            }
            return;
        }
        self.vu1_sync();
        if let Some((_, ev)) = &mut self.vif_rec { ev.push(VifEvent::Run(addr)); }
        let mut gs = Vec::new();
        self.vu1.start(addr);
        self.vu1.run(&self.vu1_code, &mut self.vu1_data, &mut gs);
        self.to_gs(gs);
    }

    /// VU0 reaches VU1's registers at quadwords 400h+ (micro programs and macro VLQI /
    /// VSQI / VILWR / VISWR alike; Arc the Lad: Twilight of the Spirits sets VU1's vf30 with
    /// macro VSQI); VU1 is waited for only if one is touched
    fn vu0_peer(&mut self) -> super::vu::Peer {
        super::vu::Peer { vu: std::ptr::addr_of_mut!(self.vu1) as usize, mt: std::ptr::addr_of_mut!(self.mt) as usize }
    }

    pub fn run_vu0(&mut self, addr: u32) {
        let mut none = Vec::new();
        self.vu0.peer = self.vu0_peer();
        self.vu0.start(addr);
        self.vu0.run(&self.vu0_code, &mut self.vu0_data, &mut none);
        self.vu0.peer = super::vu::Peer::default();
    }

    /// One COP2 macro instruction (not VCALLMS / VCALLMSR)
    pub fn vu0_macro(&mut self, op: u32) {
        self.vu0.peer = self.vu0_peer();
        self.vu0.macro_op(op, &mut self.vu0_data);
        self.vu0.peer = super::vu::Peer::default();
    }

    /// VU1 on its own thread for this (not while recording or debugging VIF1 / VU1);
    /// starts the thread
    fn mt_use(&mut self) -> bool {
        if !super::mtvu::on() || self.vif_rec.is_some() || mt_debug() { return false; }
        if self.mt.is_none() {
            let m = Mtvu::new();
            crate::dlog!("PS2: VU1 runs on its own thread: {} (PS2_MTVU=0 turns it off)", if m.ok() { "yes" } else { "no, the thread didn't start" });
            self.mt = Some(Box::new(m));
        }
        self.mt.as_deref().is_some_and(|m| m.ok())
    }

    fn mt_ptrs(&mut self) -> Ptrs {
        Ptrs {
            vu: &mut self.vu1,
            code: self.vu1_code.as_mut_ptr(), code_len: self.vu1_code.len(),
            data: self.vu1_data.as_mut_ptr(), data_len: self.vu1_data.len(),
        }
    }

    /// VIF1's words with VU1 on its own thread: what touches VU1 or the GS is queued
    fn vif1_feed_mt(&mut self, words: &[u32]) {
        let gif_running = self.dmac.ch[super::dmac::GIF].chcr & 0x100 != 0;
        let gif_held = self.gif_mode & 1 != 0 || self.gif_pause;
        let Some(mt) = self.mt.as_deref_mut() else { return };
        // (idle: the ROW registers are VIF1's; while busy they're the VU1 thread's)
        if mt.idle { mt.vif.row = self.vif1.row; }
        let Mtvu { batch, dummy_code, dummy_data, dummy_vu, .. } = mt;
        let mut gs = Vec::new();
        let mut cx = VifCtx { code: dummy_code, data: dummy_data, vu: dummy_vu, gs: &mut gs, gif_running, gif_held, q: Some(batch) };
        let irq = self.vif1.feed(words, &mut cx);
        if irq { self.intc_stat |= INT_VIF1; }
        self.update_gif_hold();
        if self.vif1.p3_packet_wait { self.dmac.gif_one_packet = true; }
        let p = self.mt_ptrs();
        let line = self.line;
        if let Some(mt) = self.mt.as_deref_mut() {
            let calls = mt.batch.iter().filter(|c| matches!(c, Cmd::Call { .. })).count() as u64;
            mt.calls_at[(line as usize / 32).min(8)] += calls;
            mt.send(p);
        }
        self.vu1_drain();
    }

    /// The GS data the VU1 thread has ready (doesn't wait); all done: VU1 is idle
    pub fn vu1_drain(&mut self) { self.vu1_feed(false); }

    /// The VU1 thread's GS data that's ready. Unless `all`, it stops right after a FINISH /
    /// SIGNAL the EE is interrupted for, until the EE clears it: with VU1 running behind,
    /// two display lists' GS data could otherwise come in one go and their FINISHes merge
    /// into one interrupt (Baldur's Gate: Dark Alliance counts them, and hung)
    fn vu1_feed(&mut self, all: bool) {
        const EV: u64 = 3;                          // CSR SIGNAL | FINISH
        const PATIENCE: u32 = 20_000;               // drains (EE slices): about a frame
        let Some(mt) = self.mt.as_deref_mut() else { return };
        if mt.idle { return; }
        let fin = mt.finished();
        mt.collect();
        let gs = &mut self.gs;
        if mt.barrier != 0 && !all {
            if gs.events() & mt.barrier != 0 && mt.barrier_ticks < PATIENCE {
                mt.barrier_ticks += 1;
                return;
            }
            mt.barrier = 0;
        }
        let pre = gs.events() & EV;
        let mut any = false;
        let t = (!mt.ready.is_empty()).then(super::hclock::ticks);
        'feed: while let Some((path, q)) = mt.ready.pop_front() {
            super::gs::set_feed_path(path);
            gs.set_path(path);
            // (`feed_slice` stops right after a write the EE sees: CSR may have changed)
            let mut at = 0;
            super::cstat::note(super::cstat::VU1_OUT, 16 * q.len());
            while at < q.len() {
                at += gs.feed_slice(&q[at..]);
                any = true;
                let new = gs.events() & EV & !pre & !(gs.imr >> 8);
                if new != 0 && !all {
                    if at < q.len() { mt.ready.push_front((path, q[at..].to_vec())); }
                    mt.barrier = new;
                    mt.barrier_ticks = 0;
                    super::pool::give_qs(q);
                    break 'feed;
                }
            }
            super::pool::give_qs(q);
        }
        if let (true, Some(t)) = (any, t) { mt.feed_ns += super::hclock::ticks().wrapping_sub(t); }
        if fin && mt.ready.is_empty() {
            self.vif1.row = mt.vif.row;
            mt.idle = true;
        }
        if any { self.update_gs_irq(); }
    }

    /// Wait for the VU1 thread: VU1's state and memory, and the GS, are then up to date
    pub fn vu1_sync(&mut self) { self.vu1_sync_for(super::mtvu::W_OTHER); }

    pub fn vu1_sync_for(&mut self, why: usize) {
        self.vif1_run_later();
        self.vu1_wait_mt(why);
    }

    /// The VU1 thread's queued work done (no deferred VIF1 program started)
    fn vu1_wait_mt(&mut self, why: usize) {
        let Some(mt) = self.mt.as_deref_mut() else { return };
        if mt.idle { return; }
        mt.wait_for(why);
        self.vu1_drain();
    }

    /// The same, and all its GS data in, past FINISH / SIGNAL stops (save states, GS
    /// readback, recordings)
    pub fn vu1_sync_all(&mut self, why: usize) {
        self.vif1_run_later();
        let Some(mt) = self.mt.as_deref_mut() else { return };
        if mt.idle { return; }
        mt.wait_for(why);
        self.vu1_feed(true);
    }

    /// A frame's end with VU1 running on: wait for what was queued by the last frame's end
    /// (at most a frame behind), take what's ready
    pub fn vu1_frame_end(&mut self) {
        self.vif1_run_later();
        if let Some(mt) = self.mt.as_deref_mut() {
            if !mt.idle {
                let n = mt.frame_mark.max(mt.flip_mark);
                let why = if mt.flip_mark > mt.frame_mark { super::mtvu::W_FLIP } else { super::mtvu::W_FRAME };
                mt.wait_until(n, why);
            }
            mt.frame_mark = mt.sent();
        }
        self.vu1_drain();
    }

    /// PATH3 data (path 3 the GIF channel, 4 its FIFO): after what VU1 still has to send
    pub fn gs_feed_after_vu1(&mut self, path: u8, q: Vec<u128>) {
        self.vu1_drain();
        if let Some(mt) = self.mt.as_deref_mut().filter(|m| !m.idle) {
            mt.defer(path, q);
            return;
        }
        super::gs::set_feed_path(path);
        self.gs.set_path(path);
        self.gs.feed_all(&q);
        self.update_gs_irq();
    }

    fn to_gs(&mut self, qs: Vec<u128>) {
        if qs.is_empty() { return; }
        super::gs::set_feed_path(2);
        self.gs.set_path(2);
        self.gs.feed_all(&qs);
        self.update_gs_irq();
    }
}

// ====================================================================== the IOP's view

pub struct IopView<'a>(pub &'a mut Hw);

impl IopView<'_> {
    fn rd32(&mut self, pa: u32) -> u32 {
        let h = &mut *self.0;
        match pa {
            0x0000_0000..=0x007F_FFFF => rd32(&h.iop_ram, pa as usize & (IOP_RAM_SIZE - 1)),
            0x1D00_0000..=0x1D00_00FF => h.sif_iop_read(pa),
            0x1F40_2000..=0x1F40_20FF => {
                let b = pa & !3;
                (0..4).map(|k| (h.cdvd.read(b + k) as u32) << (8 * k)).fold(0, |a, x| a | x)
            }
            0x1F80_0000..=0x1F80_FFFF | 0x1F90_0000..=0x1F90_FFFF => h.iop_io_read(pa),
            0x1FC0_0000..=0x1FFF_FFFF => rd32(&h.bios, pa as usize & (BIOS_SIZE - 1)),
            // ROM1 (the DVD player's ROM on later models): none, the BIOS scans it anyway
            0x1E00_0000..=0x1E3F_FFFF => 0,
            _ => { h.note("IOP bus", pa, None); 0 }
        }
    }

    fn wr32(&mut self, pa: u32, v: u32, mask: u32) {
        let h = &mut *self.0;
        match pa {
            0x0000_0000..=0x007F_FFFF => {
                if iop_watch_hit(pa) { iop_watch_note(pa, v & mask); }
                if super::iop_dma::iop_wr_on() { super::iop_dma::iop_wr_note(pa & 0x1F_FFFF, 4, 2, crate::common::cpu::r3000::IOP_PC.load(std::sync::atomic::Ordering::Relaxed)); }
                h.iop_dma.pages.touch(pa);
                wr32m(&mut h.iop_ram, pa as usize & (IOP_RAM_SIZE - 1), v, mask)
            }
            0x1D00_0000..=0x1D00_00FF => h.sif_iop_write(pa, v),
            0x1F40_2000..=0x1F40_20FF => {
                for k in 0..4 {
                    if mask >> (8 * k) & 0xFF != 0 { h.cdvd.write(pa + k, (v >> (8 * k)) as u8, &mut h.i_stat); }
                }
            }
            0x1F80_0000..=0x1F80_FFFF | 0x1F90_0000..=0x1F90_FFFF => h.iop_io_write(pa, v, mask),
            _ => h.note("IOP bus", pa, Some(v)),
        }
    }
}

/// Debugging: PS2_IOP_WATCH=addr[,addr...] logs IOP word stores there (with the IOP pc;
/// into the PS2_DMA_TL timeline too). Used to follow the IOP kernel's current thread.
fn iop_watch() -> &'static [u32] {
    static W: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    W.get_or_init(|| std::env::var("PS2_IOP_WATCH").map(|v| v.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).map(|a| a & !3).collect()).unwrap_or_default())
}

#[inline]
/// IOP RAM watches are set (PS2_IOP_WATCH): stores must go through the bus
pub fn iop_watch_any() -> bool { !iop_watch().is_empty() }
fn iop_watch_hit(pa: u32) -> bool { let w = iop_watch(); !w.is_empty() && w.contains(&(pa & !3 & (IOP_RAM_SIZE as u32 - 1))) }

fn iop_watch_note(pa: u32, v: u32) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let pc = crate::common::cpu::r3000::IOP_PC.load(std::sync::atomic::Ordering::Relaxed);
    let s = format!("IOP store [{:06X}] = {v:08X} (IOP pc {pc:08X})", pa & !3);
    if crate::common::cpu::r5900::tl_on() { crate::common::cpu::r5900::tl(&s); }
    if N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 400 { crate::dlog!("PS2: {s}"); }
}

impl R3000Bus for IopView<'_> {
    fn read8(&mut self, pa: u32) -> u8 {
        if pa < 0x80_0000 { return self.0.iop_ram[pa as usize & (IOP_RAM_SIZE - 1)]; }
        if (0x1F40_2000..0x1F40_2100).contains(&pa) { return self.0.cdvd.read(pa); }
        (self.rd32(pa & !3) >> (8 * (pa & 3))) as u8
    }
    fn read16(&mut self, pa: u32) -> u16 {
        if pa < 0x80_0000 { let o = pa as usize & (IOP_RAM_SIZE - 1); return u16::from_le_bytes([self.0.iop_ram[o], self.0.iop_ram[o + 1]]); }
        // the SPU2's registers are 16 bits (reading one must not touch its neighbour)
        if (0x1F90_0000..0x1F90_0800).contains(&pa) {
            let v = self.0.spu2.read16(pa & 0x7FE);
            if self.0.debug { iop_ring(&mut self.0.iop_ring, pa, v as u32, false); }
            return v;
        }
        (self.rd32(pa & !3) >> (8 * (pa & 2))) as u16
    }
    fn read32(&mut self, pa: u32) -> u32 { self.rd32(pa) }
    fn write8(&mut self, pa: u32, v: u8) {
        if pa < 0x80_0000 {
            if iop_watch_hit(pa) { iop_watch_note(pa, v as u32); }
            if super::iop_dma::iop_wr_on() { super::iop_dma::iop_wr_note(pa & 0x1F_FFFF, 1, 2, crate::common::cpu::r3000::IOP_PC.load(std::sync::atomic::Ordering::Relaxed)); }
            self.0.iop_dma.pages.touch(pa);
            self.0.iop_ram[pa as usize & (IOP_RAM_SIZE - 1)] = v; return;
        }
        let sh = 8 * (pa & 3);
        self.wr32(pa & !3, (v as u32) << sh, 0xFF << sh);
    }
    fn write16(&mut self, pa: u32, v: u16) {
        if pa < 0x80_0000 {
            if iop_watch_hit(pa) { iop_watch_note(pa, v as u32); }
            if super::iop_dma::iop_wr_on() { super::iop_dma::iop_wr_note(pa & 0x1F_FFFF, 2, 2, crate::common::cpu::r3000::IOP_PC.load(std::sync::atomic::Ordering::Relaxed)); }
            self.0.iop_dma.pages.touch(pa);
            let o = pa as usize & (IOP_RAM_SIZE - 1); self.0.iop_ram[o..o + 2].copy_from_slice(&v.to_le_bytes()); return;
        }
        let sh = 8 * (pa & 2);
        self.wr32(pa & !3, (v as u32) << sh, 0xFFFF << sh);
    }
    fn write32(&mut self, pa: u32, v: u32) { self.wr32(pa, v, u32::MAX); }
    fn fetch32(&mut self, pa: u32, _cached: bool) -> u32 {
        if pa < 0x80_0000 { return rd32(&self.0.iop_ram, pa as usize & (IOP_RAM_SIZE - 1)); }
        if pa >= 0x1FC0_0000 { return rd32(&self.0.bios, pa as usize & (BIOS_SIZE - 1)); }
        self.rd32(pa)
    }
}

#[cfg(test)]
mod ohci_tests {
    use super::{Fw, Ohci};

    /// Gran Turismo 3: writes 2 to CTRL2 and waits for SCLK OK (bit 3)
    #[test]
    fn ilink_reports_sclk_ok() {
        let mut f = Fw::default();
        assert!(!f.write(0x1F80_8410, 2));
        assert_eq!(f.read(0x1F80_8410) & 8, 8);
        assert_eq!(f.read(0x1F80_8400), 0xFFC0_0001);
        // PHY write then read of register 3, RRx interrupt enabled
        f.write(0x1F80_8414, 0x4000_0300 | 0x5A);
        assert_eq!(f.read(0x1F80_8414) & 0x4000_FFFF, 0);
        f.write(0x1F80_8424, 0x4000_0000);
        assert!(f.write(0x1F80_8414, 0x8300_0000));
        assert_eq!(f.read(0x1F80_8414) & 0x8000_FFFF, 0x35A);
        assert_ne!(f.read(0x1F80_8420) & 0x4000_0000, 0);
        f.write(0x1F80_8420, 0x4000_0000);
        assert_eq!(f.read(0x1F80_8420), 0);
    }

    #[test]
    fn ohci_reset_completes_at_once() {
        let mut o = Ohci::default();
        o.write(0x1F80_1610, 0x8000_0073);
        o.write(0x1F80_1634, 0x2778_2EDF);
        o.write(0x1F80_1608, 1);
        assert_eq!(o.read(0x1F80_1608) & 1, 0, "HCR clears");
        assert_eq!(o.read(0x1F80_1610), 0, "the reset clears the enables");
        assert_eq!(o.read(0x1F80_1634), 0x2EDF);
        assert_eq!(o.read(0x1F80_1600), 0x10);
        assert_eq!(o.read(0x1F80_1648) & 0xFF, 2);
        o.write(0x1F80_1610, 0x73);
        o.write(0x1F80_1614, 0x3);
        assert_eq!(o.read(0x1F80_1614), 0x70);
    }
}

/// Debugging that wants VU1 on the emulation thread (source tracking, VIF logs, the tick
/// profile's VU times)
fn mt_debug() -> bool {
    static D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *D.get_or_init(|| crate::common::cpu::r5900::src_track() || crate::common::cpu::r5900::vu1_src_cfg().is_some()
        || std::env::var_os("VIF_LOG").is_some() || std::env::var("PS2_TICK_PROFILE").is_ok_and(|v| v == "sync")
        || !vu1_watch().is_empty() || vu1_watch_vf().is_some())
}

/// Debugging: `PS2_VU1_WATCH_VF=n`: log each VU1 program that changes VU1's vf register n
pub(crate) fn vu1_watch_vf() -> Option<usize> {
    static W: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *W.get_or_init(|| std::env::var("PS2_VU1_WATCH_VF").ok().and_then(|v| v.parse().ok()).filter(|&r: &usize| r < 32))
}

/// PS2_VU1_WATCH: log the watched words that changed since the last call
pub(crate) fn vu1_watch_note(d: &[u8], why: &str, ctx: &str) {
    static LAST: std::sync::Mutex<(Vec<u32>, u32)> = std::sync::Mutex::new((Vec::new(), 0));
    let w = vu1_watch();
    if w.is_empty() { return; }
    let now: Vec<u32> = w.iter().map(|&(q, k)| { let a = (q * 16 + k * 4) & (d.len() - 1); u32::from_le_bytes(d[a..a + 4].try_into().unwrap()) }).collect();
    let mut l = LAST.lock().unwrap();
    if l.0.len() == now.len() && l.0 != now && l.1 < 3000 {
        l.1 += 1;
        let ch: Vec<String> = w.iter().zip(now.iter().zip(&l.0)).filter(|(_, (a, b))| a != b)
            .map(|(&(q, k), (a, b))| format!("{q:X}.{} {b:X}->{a:X}", ['x', 'y', 'z', 'w'][k])).collect();
        crate::dlog!("PS2: VU1 watch ({why}): {} | {ctx}", ch.join(" "));
    }
    l.0 = now;
}

/// Debugging: `PS2_VU1_WATCH=qw[.c],...` (hex quadword, component x/y/z/w, default all):
/// log changes of those VU1 data words, with what was running (VIF code, VU1 program)
pub(crate) fn vu1_watch() -> &'static [(usize, usize)] {
    static W: std::sync::OnceLock<Vec<(usize, usize)>> = std::sync::OnceLock::new();
    W.get_or_init(|| {
        let Ok(v) = std::env::var("PS2_VU1_WATCH") else { return Vec::new() };
        let mut out = Vec::new();
        for p in v.split(',') {
            let (q, c) = p.split_once('.').unwrap_or((p, ""));
            let Ok(q) = usize::from_str_radix(q.trim(), 16) else { continue };
            match c { "x" => out.push((q, 0)), "y" => out.push((q, 1)), "z" => out.push((q, 2)), "w" => out.push((q, 3)),
                _ => for k in 0..4 { out.push((q, k)) } }
        }
        out
    })
}

/// `PS2_GS_READBACK_FQC=0`: VIF1_STAT doesn't show GS readback data (before 0450)
fn readback_fqc_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_READBACK_FQC").map_or(true, |v| v.trim() != "0"))
}
