//! SNK Neo Geo MVS (one slot). After MAME snk/neogeo.cpp (BSD-3-Clause, Bryan McPhail,
//! Ernesto Corvi, Andrew Prime, Zsolt Vasvari).
//!
//! 68000 at 12 MHz, Z80 at 4 MHz (ng_sound), the LSPC (ng_video) at a 6 MHz pixel clock:
//! 384 x 264 dots, 59.19 Hz, 320 x 224 shown. Interrupts: 1 vertical blank (line 240), 2
//! the display-position timer (LSPC, in dots), 3 at power on; levels stay up until the
//! acknowledge register (3C000C) clears them.
//!
//! Main map: 000000-00007F vectors (the BIOS's, or the cartridge's once 3A0013 is written),
//! 000080-0FFFFF P ROM, 100000 RAM (64 KB), 200000-2FFFFF the P ROM's 1 MB bank (2FFFF0
//! selects it), 300000 player 1 / DIP switches, 300080 test switch, 320000 sound command /
//! reply + coins and the calendar, 340000 player 2, 380000 start buttons and outputs (the
//! calendar at 380051), 3A0000 system latch, 3C0000 LSPC, 400000 palette, C00000 BIOS,
//! D00000 backup RAM (battery saved; writes need the unlock at 3A001D).

use std::collections::HashMap;
use serde::{Deserialize, Serialize};

use super::ng_prot::{self, Cart, Live, Prot};
use super::ng_rtc::NgRtc;
use super::ng_sound::{NgSound, SoundRoms, SoundState};
use super::ng_video::{decode_sprites, NgGfx, NgVideo, SCREEN_H, SCREEN_W};
use crate::arcade::{state, take_region};
use crate::common::cpu::m68000::{M68000, M68kBus};
use crate::common::input as pad;
use crate::common::system::{DisplayInfo, Rotation, System};

const STATE_VERSION: u32 = 2;
pub const LINES: u32 = 264;
pub const DOTS: u64 = 384;
const VBLANK_LINE: u32 = 240;
const VSYNC_LINE: u32 = 256;
/// 68000 cycles a dot (12 MHz / 6 MHz)
const MAIN_PER_DOT: u64 = 2;
/// the vertical blank interrupt and the timer's reload come this many dots into line 240
const VBLANK_IRQ_DOT: u64 = 15;
const TIMER_RELOAD_DOT: u64 = 287;
/// one frame in microseconds (24 MHz / 4 / 384 / 264)
const FRAME_US: i64 = 16_896;
const LINE_US: u64 = 64;

/// BIOS ROMs in the order taken (catalog regions mainbios_*)
const BIOS_ORDER: &[&str] = &["euro", "euro_s1", "us", "us_e", "asia", "japan", "japan_s2",
    "unibios40", "unibios33", "unibios32", "unibios31", "unibios30"];

const IRQ2_ENABLE: u16 = 1 << 4;
const IRQ2_LOAD_RELATIVE: u16 = 1 << 5;
const IRQ2_AUTOLOAD_VBLANK: u16 = 1 << 6;
const IRQ2_AUTOLOAD_REPEAT: u16 = 1 << 7;

#[derive(Serialize, Deserialize)]
pub struct NgBus {
    #[serde(skip)]
    prom: Vec<u8>,
    #[serde(skip)]
    bios: Vec<u8>,
    #[serde(skip)]
    pub gfx: NgGfx,
    #[serde(with = "serde_bytes")]
    ram: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub save_ram: Vec<u8>,
    pub video: NgVideo,
    #[serde(skip)]
    pub sound: Option<NgSound>,
    pub rtc: NgRtc,
    /// system latch (3A0000): 0 shadow, 1 cartridge vectors, 5 cartridge audio / fix, 6 backup
    /// RAM unlocked, 7 palette bank
    pub latch: u8,
    bank_base: usize,
    pub irq: [bool; 4],
    irq2_control: u16,
    irq2_counter: u32,
    /// dot time the display-position timer fires at
    irq2_at: Option<u64>,
    /// 68000 cycles since power on (dots x 2)
    pub cycle: u64,
    /// the current screen line
    pub line: u32,
    /// the last program word fetched: what unmapped reads see (the prefetch)
    last_fetch: u16,
    /// active low: P1 / P2 (UDLR ABCD), start buttons, coins + service, test
    pub p1: u8,
    pub p2: u8,
    pub starts: u8,
    pub coins: u8,
    pub test: u8,
    pub dsw: u8,
    pub sram_dirty: bool,
    #[serde(skip)]
    pub watchdog_kicks: u64,
    /// the cartridge's protection chip
    pub prot: Prot,
}

impl NgBus {
    fn rom_word(rom: &[u8], a: usize) -> u16 {
        if a + 1 < rom.len() { (rom[a] as u16) << 8 | rom[a + 1] as u16 } else { 0xFFFF }
    }

    fn dot(&self) -> u64 { self.cycle / MAIN_PER_DOT }

    fn sound(&mut self) -> &mut NgSound { self.sound.as_mut().expect("sound board") }

    fn update_ipl(&self) -> u8 {
        if self.irq[3] { 3 } else if self.irq[2] { 2 } else if self.irq[1] { 1 } else { 0 }
    }

    fn arm_timer(&mut self) {
        self.irq2_at = Some(self.dot() + self.irq2_counter as u64 + 1);
    }

    /// The display-position timer ran out.
    pub fn timer_fired(&mut self) {
        self.irq2_at = None;
        if self.irq2_control & IRQ2_ENABLE != 0 { self.irq[2] = true; }
        if self.irq2_control & IRQ2_AUTOLOAD_REPEAT != 0 {
            // (from when it was due, so the period doesn't drift)
            let due = self.dot();
            self.irq2_at = Some(due + self.irq2_counter as u64 + 1);
        }
    }

    fn video_control(&self) -> u16 {
        let mut v = self.line as u16 + 0x100;
        if v >= 0x200 { v -= LINES as u16; }
        v << 7 | (self.video.anim_counter & 7) as u16
    }

    fn set_latch(&mut self, bit: u8, on: bool) {
        if on { self.latch |= 1 << bit; } else { self.latch &= !(1 << bit); }
        match bit {
            0 => self.video.shadow = on,
            5 => {
                self.video.fix_cart = on;
                self.sound().bus.use_cart = on;
            }
            7 => self.video.pal_bank = on,
            _ => {}
        }
    }

    fn io_write(&mut self, offset: u32, v: u8) {
        match offset & 0x78 {
            // 0x28: the calendar's DATA IN / CLK / STB
            0x28 => self.rtc.write(v & 1 != 0, v & 2 != 0, v & 4 != 0),
            _ => {}
        }
    }

    fn read16(&mut self, a: u32) -> u16 {
        let a = a & 0xFF_FFFE;
        match a {
            0x000000..=0x00007F => {
                if self.latch & 2 != 0 { Self::rom_word(&self.prom, a as usize) } else { Self::rom_word(&self.bios, a as usize) }
            }
            0x000080..=0x0FFFFF => self.cart_read_low(a),
            0x100000..=0x1FFFFF => { let i = (a & 0xFFFF) as usize; (self.ram[i] as u16) << 8 | self.ram[i + 1] as u16 }
            0x200000..=0x2FFFFF => self.cart_read_high(a),
            0x300000..=0x31FFFF => {
                if a & 0x80 != 0 { 0xFF00 | self.test as u16 } else { (self.p1 as u16) << 8 | self.dsw as u16 }
            }
            0x320000..=0x33FFFF => {
                let rtc = (self.rtc.tp() as u16) << 6 | (self.rtc.data_out() as u16) << 7;
                let reply = self.sound.as_ref().map_or(0, |s| s.bus.reply) as u16;
                // (bit 5 clear: a one-slot board)
                reply << 8 | rtc | self.coins as u16 & 0x1F
            }
            0x340000..=0x35FFFF => (self.p2 as u16) << 8 | 0xFF,
            0x380000..=0x39FFFF => {
                // start buttons (bits 8 / 10), no memory card (12-14 set), MVS (15 set)
                (self.starts as u16) << 8 | 0x00FF
            }
            0x3C0000..=0x3DFFFF => match (a >> 1) & 3 {
                0 | 1 => self.video.data(),
                2 => self.video.modulo(),
                _ => self.video_control(),
            },
            0x400000..=0x7FFFFF => self.video.palette_read(((a >> 1) & 0xFFF) as usize),
            0xC00000..=0xCFFFFF => {
                let n = self.bios.len().max(2);
                Self::rom_word(&self.bios, (a as usize - 0xC00000) % n)
            }
            0xD00000..=0xDFFFFF => { let i = (a & 0xFFFF) as usize; (self.save_ram[i] as u16) << 8 | self.save_ram[i + 1] as u16 }
            _ => self.last_fetch,
        }
    }

    fn write16(&mut self, a: u32, v: u16, mask: u16) {
        let a = a & 0xFF_FFFE;
        match a {
            0x100000..=0x1FFFFF => {
                let i = (a & 0xFFFF) as usize;
                if mask & 0xFF00 != 0 { self.ram[i] = (v >> 8) as u8; }
                if mask & 0x00FF != 0 { self.ram[i + 1] = v as u8; }
            }
            0x200000..=0x2FFFFF => self.cart_write_high(a, v, mask),
            0x300000..=0x31FFFF => if mask & 0x00FF != 0 { self.watchdog_kicks += 1 },
            0x320000..=0x33FFFF => if mask & 0xFF00 != 0 { self.sound().send_command((v >> 8) as u8) },
            0x380000..=0x39FFFF => if mask & 0x00FF != 0 { self.io_write((a & 0xFF) >> 1, v as u8) },
            0x3A0000..=0x3BFFFF => if mask & 0x00FF != 0 {
                let o = (a >> 1) & 0x0F;
                self.set_latch((o & 7) as u8, o & 8 != 0);
            },
            0x3C0000..=0x3DFFFF => {
                // the low byte alone isn't connected; the high byte alone is written to both
                if mask == 0x00FF { return; }
                let v = if mask == 0xFF00 { (v & 0xFF00) | (v >> 8) } else { v };
                match (a >> 1) & 7 {
                    0 => self.video.set_offset(v),
                    1 => self.video.set_data(v),
                    2 => self.video.set_modulo(v),
                    3 => {
                        self.video.anim_speed = (v >> 8) as u8;
                        self.video.anim_disabled = v & 8 != 0;
                        self.irq2_control = v & 0xF0;
                    }
                    4 => self.irq2_counter = (self.irq2_counter & 0xFFFF) | (v as u32) << 16,
                    5 => {
                        self.irq2_counter = (self.irq2_counter & 0xFFFF_0000) | v as u32;
                        if self.irq2_control & IRQ2_LOAD_RELATIVE != 0 { self.arm_timer(); }
                    }
                    6 => {
                        if v & 1 != 0 { self.irq[3] = false; }
                        if v & 2 != 0 { self.irq[2] = false; }
                        if v & 4 != 0 { self.irq[1] = false; }
                    }
                    _ => {}
                }
            }
            0x400000..=0x7FFFFF => self.video.palette_write(((a >> 1) & 0xFFF) as usize, v, mask),
            0xD00000..=0xDFFFFF => if self.latch & 0x40 != 0 {
                let i = (a & 0xFFFF) as usize;
                if mask & 0xFF00 != 0 { self.save_ram[i] = (v >> 8) as u8; }
                if mask & 0x00FF != 0 { self.save_ram[i + 1] = v as u8; }
                self.sram_dirty = true;
            },
            _ => {}
        }
    }
}

impl NgBus {
    /// 000080-0FFFFF: the P ROM, but for KOF 98's overlay and Super Bubble Pop's chip
    fn cart_read_low(&mut self, a: u32) -> u16 {
        match self.prot.live {
            Live::Kof98 if (0x100..=0x103).contains(&a) => {
                if let Some(v) = self.prot.kof98_read(a) { return v; }
            }
            Live::Sbp if (0x200..=0x1FFF).contains(&a) => {
                let w = Self::rom_word(&self.prom, a as usize);
                // (MAME: 0xD5E is already right in the ROM)
                if a == 0xD5E { return w; }
                return ng_prot::bitswap(w as u32, &[11, 10, 9, 8, 15, 14, 13, 12, 3, 2, 1, 0, 7, 6, 5, 4]) as u16;
            }
            _ => {}
        }
        Self::rom_word(&self.prom, a as usize)
    }

    /// 200000-2FFFFF: the P ROM bank, or the cartridge's chip
    fn cart_read_high(&mut self, a: u32) -> u16 {
        let o = (a - 0x200000) >> 1;
        match self.prot.live {
            Live::Fatfury2 => return self.prot.fatfury2_read(o),
            Live::Mslugx if (0x2FFFE0..=0x2FFFEF).contains(&a) => return self.mslugx_read(),
            Live::Sma(s) => {
                if a == 0x2FE446 { return 0x9A37; }
                if ng_prot::sma_ports(s).1.contains(&a) { return self.prot.sma_random(); }
            }
            Live::Pvc if a >= 0x2FE000 => return self.prot.ram[((a - 0x2FE000) >> 1) as usize],
            Live::Ram if a < 0x202000 => return self.prot.ram[o as usize],
            _ => {}
        }
        Self::rom_word(&self.prom, self.bank_base + (a & 0xFFFFF) as usize)
    }

    fn mslugx_read(&mut self) -> u16 {
        // a bit from a table in the P ROM at 0DEDD2
        let bit = |bus: &NgBus, n: u32| {
            let b = bus.prom.get(0xDEDD2 + ((n >> 3) & 0xFFF) as usize).copied().unwrap_or(0xFF);
            ((b >> (!n & 7)) & 1) as u16
        };
        match self.prot.mslugx_command {
            0x0001 => {
                let n = self.prot.mslugx_counter;
                self.prot.mslugx_counter = n.wrapping_add(1);
                bit(self, n)
            }
            0x0FFF => {
                let sel = ((self.ram[0xF00A] as u16) << 8 | self.ram[0xF00B] as u16) as i32 - 1;
                bit(self, sel as u32)
            }
            _ => 0,
        }
    }

    fn cart_write_high(&mut self, a: u32, v: u16, mask: u16) {
        let o = (a - 0x200000) >> 1;
        match self.prot.live {
            Live::Fatfury2 => return self.prot.fatfury2_write(o, v),
            Live::Kof98 if a == 0x20AAAA => return self.prot.kof98_write(v),
            Live::Mslugx if (0x2FFFE0..=0x2FFFEF).contains(&a) => return self.prot.mslugx_write((a - 0x2FFFE0) >> 1, v),
            Live::Sma(s) if a == ng_prot::sma_ports(s).0 => {
                self.bank_base = ng_prot::sma_bank_base(s, v);
                return;
            }
            Live::Pvc if a >= 0x2FE000 => {
                let w = ((a - 0x2FE000) >> 1) as usize;
                self.prot.pvc_write(w, v, mask);
                if w >= 0xFF8 { self.bank_base = self.prot.pvc_bank_base(); }
                return;
            }
            Live::Ram if a < 0x202000 => {
                let r = &mut self.prot.ram[o as usize];
                *r = (*r & !mask) | (v & mask);
                return;
            }
            _ => {}
        }
        if a >= 0x2FFFF0 {
            // P ROM bank: 1 MB windows from 0x100000
            let len = self.prom.len();
            if len > 0x100000 {
                let mut bank = (v & 7) as usize;
                if (bank + 1) * 0x100000 >= len { bank = 0; }
                self.bank_base = (bank + 1) * 0x100000;
            }
        }
    }
}

impl M68kBus for NgBus {
    fn read_byte(&mut self, a: u32) -> u8 {
        let w = self.read16(a);
        if a & 1 == 0 { (w >> 8) as u8 } else { w as u8 }
    }
    fn read_word(&mut self, a: u32) -> u16 { self.read16(a) }
    fn write_byte(&mut self, a: u32, v: u8) {
        if a & 1 == 0 { self.write16(a, (v as u16) << 8, 0xFF00) } else { self.write16(a, v as u16, 0x00FF) }
    }
    fn write_word(&mut self, a: u32, v: u16) { self.write16(a, v, 0xFFFF) }
    fn read_program_word(&mut self, a: u32) -> u16 {
        let w = self.read16(a);
        self.last_fetch = w;
        w
    }
}

#[derive(Serialize)]
struct StateRef<'a> {
    cpu: &'a M68000,
    bus: &'a NgBus,
    sound: super::ng_sound::SoundStateRef<'a>,
    owed: i64,
    z80_done: u64,
    frame: u64,
}

#[derive(Deserialize)]
struct StateOwned {
    cpu: M68000,
    bus: NgBus,
    sound: SoundState,
    owed: i64,
    z80_done: u64,
    frame: u64,
}

pub struct NgSystem {
    cpu: M68000,
    pub bus: NgBus,
    owed: i64,
    /// Z80 cycles run so far (dots x 2 / 3)
    z80_done: u64,
    ext: u32,
    current_frame: u64,
    save_filename: String,
    save_path: String,
    state_path: String,
}

impl NgSystem {
    /// `cart`: MAME's cartridge type ("sma_kof99"; "" for a plain one)
    pub fn new(set_name: &str, cart: &str, mut regions: HashMap<String, Vec<u8>>) -> Result<Self, String> {
        let cart = Cart::by_name(cart).ok_or_else(|| format!("Neo Geo cartridge type {cart} isn't supported"))?;
        let bios = BIOS_ORDER.iter().find_map(|k| regions.remove(&format!("mainbios_{k}")))
            .ok_or("Neo Geo games need the MVS BIOS: put MAME's neogeo.zip next to the game or in the BIOS folder")?;
        let mut prom = take_region(&mut regions, "maincpu")?;
        let mut fixed = take_region(&mut regions, "fixed")?;
        let fixed_bios = take_region(&mut regions, "fixedbios")?;
        let zoomy = take_region(&mut regions, "zoomy")?;
        let mut sprites = take_region(&mut regions, "sprites")?;
        let mut m1 = take_region(&mut regions, "audiocpu")?;
        let sm1 = take_region(&mut regions, "audiobios")?;
        let mut adpcm_a = take_region(&mut regions, "adpcma")?;
        let adpcm_b = regions.remove("adpcmb");
        ng_prot::decrypt(&cart, ng_prot::Regions {
            prom: &mut prom, sprites: &mut sprites, fixed: &mut fixed, audiocpu: &mut m1,
            audiocrypt: regions.remove("audiocrypt"), adpcma: &mut adpcm_a,
        })?;
        let (sprites, sprite_mask) = decode_sprites(&sprites);
        let gfx = NgGfx { sprites, sprite_mask, fixed, fixed_bios, zoomy, fix_bank: cart.fix_bank };
        let sound = NgSound::new(SoundRoms { m1, sm1, adpcm_a, adpcm_b });
        let bank_base = if prom.len() > 0x100000 { 0x100000 } else { 0 };
        let mut bus = NgBus {
            prom, bios, gfx, ram: vec![0; 0x10000], save_ram: vec![0; 0x10000],
            video: NgVideo::new(), sound: Some(sound), rtc: NgRtc::new(),
            latch: 0, bank_base, irq: [false, false, false, true], irq2_control: 0, irq2_counter: 0, irq2_at: None,
            cycle: 0, line: 0, last_fetch: 0xFFFF,
            p1: 0xFF, p2: 0xFF, starts: 0xFF, coins: 0xFF, test: 0xFF, dsw: 0xFF, sram_dirty: false, watchdog_kicks: 0,
            prot: Prot::new(cart.live),
        };
        let mut cpu = M68000::new();
        cpu.reset(&mut bus);
        Ok(Self {
            cpu, bus, owed: 0, z80_done: 0, ext: 0, current_frame: 0,
            save_filename: set_name.to_string(),
            save_path: "user://GD_EMU/Arcade/NeoGeo/Save".to_string(),
            state_path: "user://GD_EMU/Arcade/NeoGeo/State".to_string(),
        })
    }

    /// Run both CPUs up to dot time `to`.
    fn run_to(&mut self, to: u64) {
        let target = to * MAIN_PER_DOT;
        self.owed = target as i64 - self.bus.cycle as i64;
        while self.bus.cycle < target {
            if let Some(t) = self.bus.irq2_at {
                if t <= self.bus.dot() { self.bus.timer_fired(); }
            }
            self.cpu.ipl = self.bus.update_ipl();
            if self.cpu.halted { self.bus.cycle = target; break; }
            let c = self.cpu.step(&mut self.bus) as u64;
            self.bus.cycle += c;
        }
        // the Z80 at 2/3 of the dot rate
        let z = to * 2 / 3;
        if z > self.z80_done {
            let n = z - self.z80_done;
            self.bus.sound().run(n as i64);
            self.z80_done = z;
        }
    }

    fn run_line(&mut self, line: u32) {
        self.bus.line = line;
        let start = line as u64 * DOTS + self.current_frame * LINES as u64 * DOTS;
        if line == VBLANK_LINE {
            self.run_to(start + VBLANK_IRQ_DOT);
            self.bus.irq[1] = true;
            self.run_to(start + TIMER_RELOAD_DOT);
            if self.bus.irq2_control & IRQ2_AUTOLOAD_VBLANK != 0 { self.bus.arm_timer(); }
        }
        if line == VSYNC_LINE { self.bus.video.anim_tick(); }
        // in quarters, so the sound CPU keeps up with the commands
        for q in 1..=4 { self.run_to(start + DOTS * q / 4); }
        self.bus.video.render_line(line, &self.bus.gfx);
    }

    fn input_ports(&mut self, mask: u32) {
        let p = pad::pads(mask, self.ext);
        let joy = |q: &pad::Pad| -> u8 {
            // UDLR A B C D (active low); A B C D = the pad's B A X Y
            let bits = [q.up, q.down, q.left, q.right, q.b, q.a, q.x, q.y];
            !bits.iter().enumerate().fold(0u8, |m, (i, &on)| m | (on as u8) << i)
        };
        let b = &mut self.bus;
        b.p1 = joy(&p[0]);
        b.p2 = joy(&p[1]);
        // start P1 bit 0, P2 bit 2; no memory card (4-6), MVS (7)
        b.starts = !((p[0].start as u8) | (p[1].start as u8) << 2);
        // coins 1 / 2, service (pad 1 Z); 3 / 4 unused
        b.coins = !((p[0].coin as u8) | (p[1].coin as u8) << 1 | (p[0].l as u8) << 2);
        // the test switch: pad 1 R
        b.test = if p[0].r { 0x40 } else { 0xC0 };
    }
}

#[cfg(test)]
impl NgSystem {
    pub fn bus_bios_patch(&mut self, o: usize, w: u16) { self.bus.bios[o..o + 2].copy_from_slice(&w.to_be_bytes()); }
    pub fn cpu_d(&self, n: usize) -> u32 { self.cpu.r[n] }
    pub fn read_byte(&mut self, a: u32) -> u8 { self.bus.read_byte(a) }
    pub fn bus_prom_patch(&mut self, o: usize, w: u16) { self.bus.prom[o..o + 2].copy_from_slice(&w.to_be_bytes()); }
}

impl System for NgSystem {
    fn run_frame(&mut self, input: u32) {
        self.set_input(input);
        // (a line is 64 us: the calendar steps with it, so the BIOS sees TP move)
        for line in 0..LINES { self.run_line(line); self.bus.rtc.advance(LINE_US); }
        self.current_frame += 1;
    }

    /// Pads 1 / 2: B A X Y = buttons A B C D, Start, Select = coin; pad 1 L = service
    /// credit, R = the test switch.
    fn set_input(&mut self, mask: u32) { self.input_ports(mask); }
    fn set_extra_input(&mut self, ext: u32) { self.ext = ext; }

    fn drain_audio(&mut self) -> Vec<f32> { std::mem::take(&mut self.bus.sound().bus.ym.out) }
    fn sample_rate(&self) -> u32 { super::ng_sound::OUT_RATE }
    fn frame_time_usec(&self) -> i64 { FRAME_US }
    fn power_on(&mut self) {}
    fn power_off(&mut self) {}
    fn has_battery(&self) -> bool { true }
    fn save_filename(&self) -> &str { &self.save_filename }
    fn save_battery_path(&self) -> &str { &self.save_path }
    fn save_state_path(&self) -> &str { &self.state_path }
    fn is_sram_dirty(&self) -> bool { self.bus.sram_dirty }
    fn clear_sram_dirty(&mut self) { self.bus.sram_dirty = false; }
    fn get_current_frame(&self) -> i64 { self.current_frame as i64 }
    fn get_sram(&self) -> Option<&[u8]> { Some(&self.bus.save_ram) }
    fn load_sram(&mut self, data: &[u8]) {
        if data.len() == self.bus.save_ram.len() { self.bus.save_ram.copy_from_slice(data); }
    }
    fn framebuffer(&self) -> &[u8] { &self.bus.video.framebuffer }

    fn reset(&mut self) {
        let b = &mut self.bus;
        b.ram.fill(0);
        b.irq = [false; 4];
        b.irq2_at = None;
        b.irq2_control = 0;
        for bit in 0..8 { b.set_latch(bit, false); }
        b.bank_base = if b.prom.len() > 0x100000 { 0x100000 } else { 0 };
        b.prot.reset();
        b.sound().reset();
        self.cpu = M68000::new();
        self.cpu.reset(&mut self.bus);
    }

    fn display_info(&self) -> DisplayInfo {
        DisplayInfo {
            buffer_width: SCREEN_W as i32,
            buffer_height: SCREEN_H as i32,
            visible_x: 0,
            visible_y: 0,
            visible_width: SCREEN_W as i32,
            visible_height: SCREEN_H as i32,
            target_aspect_ratio: 4.0 / 3.0,
            rotation: Rotation::None,
        }
    }

    fn save_state(&self) -> Vec<u8> {
        let s = StateRef {
            cpu: &self.cpu, bus: &self.bus, sound: self.bus.sound.as_ref().expect("sound").save(),
            owed: self.owed, z80_done: self.z80_done, frame: self.current_frame,
        };
        state::encode(&self.save_filename, STATE_VERSION, &s)
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        let s: StateOwned = state::decode(&self.save_filename, STATE_VERSION, data)?;
        let mut bus = s.bus;
        if bus.ram.len() != 0x10000 || bus.save_ram.len() != 0x10000 { return Err("save state doesn't fit this board".into()); }
        if bus.prot.ram.len() != self.bus.prot.ram.len() { return Err("save state doesn't fit this cartridge".into()); }
        let old = &mut self.bus;
        bus.prom = std::mem::take(&mut old.prom);
        bus.bios = std::mem::take(&mut old.bios);
        bus.gfx = std::mem::take(&mut old.gfx);
        bus.prot.live = old.prot.live;
        bus.video.keep_static(&mut old.video);
        let mut sound = old.sound.take().expect("sound");
        sound.load(s.sound);
        bus.sound = Some(sound);
        self.bus = bus;
        self.cpu = s.cpu;
        self.owed = s.owed;
        self.z80_done = s.z80_done;
        self.current_frame = s.frame;
        Ok(())
    }
}
