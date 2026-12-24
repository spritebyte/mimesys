//! Serial interface (0C00_6400): four controller ports, polled a number of times a field
//! (SIPOLL), and the communication buffer for direct commands (status / reset, origin,
//! recalibrate). Port 1 / 2 have standard pads; 3 / 4 are empty. After Dolphin's SI.cpp
//! and SI_DeviceGCController.cpp (GPL-2.0-or-later).

/// What a pad reports: buttons (PAD_BUTTON_* bits), sticks and analog triggers
#[derive(Clone, Copy)]
pub struct PadState {
    pub buttons: u16,
    pub stick: (u8, u8),
    pub cstick: (u8, u8),
    pub triggers: (u8, u8),
}

impl Default for PadState {
    fn default() -> Self { PadState { buttons: 0, stick: (0x80, 0x80), cstick: (0x80, 0x80), triggers: (0, 0) } }
}

pub const PAD_LEFT: u16 = 0x0001;
pub const PAD_RIGHT: u16 = 0x0002;
pub const PAD_DOWN: u16 = 0x0004;
pub const PAD_UP: u16 = 0x0008;
pub const PAD_Z: u16 = 0x0010;
pub const PAD_R: u16 = 0x0020;
pub const PAD_L: u16 = 0x0040;
const PAD_USE_ORIGIN: u16 = 0x0080;
pub const PAD_A: u16 = 0x0100;
pub const PAD_B: u16 = 0x0200;
pub const PAD_X: u16 = 0x0400;
pub const PAD_Y: u16 = 0x0800;
pub const PAD_START: u16 = 0x1000;

const SI_POLL: u32 = 0x30;
const SI_COMCSR: u32 = 0x34;
const SI_STATUS: u32 = 0x38;
const SI_EXI_CLOCK: u32 = 0x3C;
const SI_BUFFER: u32 = 0x80;

#[derive(Clone, Copy, Default)]
struct Port {
    out: u32,
    in_hi: u32,
    in_lo: u32,
    /// analog mode (from the poll command)
    mode: u32,
    present: bool,
}

pub struct Si {
    ports: [Port; 4],
    pub pads: [PadState; 4],
    poll: u32,
    comcsr: u32,
    status: u32,
    exi_clock: u32,
    buffer: [u8; 128],
}

impl Si {
    pub fn new() -> Self {
        let mut ports = [Port::default(); 4];
        ports[0].present = true;
        ports[1].present = true;
        Si { ports, pads: [PadState::default(); 4], poll: 0, comcsr: 0, status: 0, exi_clock: 0, buffer: [0; 128] }
    }

    /// half lines between polls (SIPOLL.X)
    pub fn poll_lines(&self) -> u32 { self.poll >> 16 & 0x3FF }

    fn rdst_bit(n: usize) -> u32 { 1 << (29 - 8 * n) }

    pub fn irq(&self) -> bool {
        let rdst = (0..4).any(|n| self.status & Self::rdst_bit(n) != 0);
        let rdstint = rdst && self.comcsr & (1 << 27) != 0;
        let tcint = self.comcsr & (1 << 31) != 0 && self.comcsr & (1 << 30) != 0;
        rdstint || tcint
    }

    /// The pad's answer to a poll: buttons and main stick, then C stick / triggers by mode
    fn data(&self, n: usize) -> (u32, u32) {
        let p = &self.pads[n];
        let hi = p.stick.1 as u32 | (p.stick.0 as u32) << 8 | ((p.buttons | PAD_USE_ORIGIN) as u32) << 16;
        let (l, r) = p.triggers;
        let (cx, cy) = p.cstick;
        let lo = match self.ports[n].mode {
            1 => 0 | 0 << 4 | (r as u32) << 8 | (l as u32) << 16 | ((cy >> 4) as u32) << 24 | ((cx >> 4) as u32) << 28,
            2 => 0 | 0 << 8 | ((r >> 4) as u32) << 16 | ((l >> 4) as u32) << 20 | ((cy >> 4) as u32) << 24 | ((cx >> 4) as u32) << 28,
            3 => r as u32 | (l as u32) << 8 | (cy as u32) << 16 | (cx as u32) << 24,
            4 => (cy as u32) << 16 | (cx as u32) << 24,
            // modes 0 / 5 / 6 / 7: analog A / B (none), triggers' top 4 bits, C stick
            _ => ((r >> 4) as u32) << 8 | ((l >> 4) as u32) << 12 | (cy as u32) << 16 | (cx as u32) << 24,
        };
        (hi, lo)
    }

    /// A poll (from the VI): the enabled ports' data into their input registers
    pub fn poll(&mut self) {
        for n in 0..4 {
            if self.poll & (0x80 >> n) == 0 { continue; }
            // (the poll command in the output register sets the mode)
            let out = self.ports[n].out;
            if out >> 16 & 0xFF == 0x40 { self.ports[n].mode = out >> 8 & 7; }
            if self.ports[n].present {
                let (hi, lo) = self.data(n);
                self.ports[n].in_hi = hi & 0x3FFF_FFFF;
                self.ports[n].in_lo = lo;
                self.status |= Self::rdst_bit(n);
            } else {
                // no response: ERRSTAT / ERRLATCH and NOREP
                self.ports[n].in_hi = 0xC000_0000;
                self.status |= 1 << (27 - 8 * n);
            }
        }
    }

    pub fn peek32(&self, o: u32) -> u32 {
        match o {
            0x00..=0x2F => {
                let n = (o / 0x0C) as usize;
                match o % 0x0C { 0 => self.ports[n].out, 4 => self.ports[n].in_hi, _ => self.ports[n].in_lo }
            }
            SI_POLL => self.poll,
            SI_COMCSR => {
                let rdst = (0..4).any(|n| self.status & Self::rdst_bit(n) != 0);
                (self.comcsr & !(1 << 28)) | (rdst as u32) << 28
            }
            SI_STATUS => self.status,
            SI_EXI_CLOCK => self.exi_clock,
            SI_BUFFER..=0xFF => u32::from_be_bytes(self.buffer[(o - SI_BUFFER) as usize & 0x7C..][..4].try_into().unwrap()),
            _ => 0,
        }
    }

    pub fn read32(&mut self, o: u32) -> u32 {
        let v = self.peek32(o);
        // reading a port's input clears its "new data"
        if o < 0x30 && o % 0x0C != 0 { self.status &= !Self::rdst_bit((o / 0x0C) as usize); }
        v
    }

    pub fn write32(&mut self, o: u32, v: u32) {
        match o {
            0x00..=0x2F => {
                let n = (o / 0x0C) as usize;
                match o % 0x0C { 0 => self.ports[n].out = v, 4 => self.ports[n].in_hi = v, _ => self.ports[n].in_lo = v }
            }
            SI_POLL => self.poll = v,
            SI_COMCSR => {
                // channel, lengths, masks; RDSTINT / TCINT are write-one-to-clear
                let keep = 3 << 1 | 0x7F << 8 | 0x7F << 16 | 1 << 27 | 1 << 30;
                self.comcsr = (self.comcsr & !keep) | (v & keep);
                if v & (1 << 31) != 0 { self.comcsr &= !(1 << 31); }
                if v & 1 != 0 { self.transfer(); }
            }
            SI_STATUS => {
                // the error bits clear on writing 1; bit 31 copies the outputs
                for n in 0..4 { self.status &= !(v & (0xF << (24 - 8 * n))); }
            }
            SI_EXI_CLOCK => self.exi_clock = v,
            SI_BUFFER..=0xFF => {
                let i = (o - SI_BUFFER) as usize & 0x7C;
                self.buffer[i..i + 4].copy_from_slice(&v.to_be_bytes());
            }
            _ => {}
        }
    }

    /// A direct command in the buffer to the selected port
    fn transfer(&mut self) {
        let n = (self.comcsr >> 1 & 3) as usize;
        let reply: Option<Vec<u8>> = if !self.ports[n].present {
            None
        } else {
            match self.buffer[0] {
                // status / reset: a standard GameCube controller
                0x00 | 0xFF => Some(vec![0x09, 0x00, 0x00]),
                0x40 => { let (h, l) = self.data(n); let mut v = h.to_be_bytes().to_vec(); v.extend(l.to_be_bytes()); Some(v) }
                // origin / recalibrate: the sticks' centres
                0x41 | 0x42 => Some(vec![0x00, 0x00, 0x80, 0x80, 0x80, 0x80, 0x00, 0x00, 0x00, 0x00]),
                _ => Some(Vec::new()),
            }
        };
        match reply {
            Some(r) => {
                self.buffer[..r.len()].copy_from_slice(&r);
                self.comcsr &= !(1 << 29);
            }
            None => {
                self.comcsr |= 1 << 29; // COMERR
                self.status |= 1 << (27 - 8 * n);
            }
        }
        self.comcsr &= !1;
        self.comcsr |= 1 << 31; // TCINT
    }
}
