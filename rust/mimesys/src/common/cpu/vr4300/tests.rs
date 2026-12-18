use super::*;
use super::cop0::*;

struct FlatBus {
    ram: Vec<u8>,
    irq: u8,
}

impl FlatBus {
    fn new(size: usize) -> Self {
        Self { ram: vec![0; size], irq: 0 }
    }

    fn load_program(&mut self, base: u32, words: &[u32]) {
        for (i, &w) in words.iter().enumerate() {
            self.write32(base + (i as u32) * 4, w);
        }
    }
}

impl Vr4300Bus for FlatBus {
    fn read8(&mut self, paddr: u32) -> u8 {
        self.ram.get(paddr as usize).copied().unwrap_or(0)
    }
    fn read16(&mut self, paddr: u32) -> u16 {
        let a = paddr as usize;
        u16::from_be_bytes([self.read8(a as u32), self.read8(a as u32 + 1)])
    }
    fn read32(&mut self, paddr: u32) -> u32 {
        let a = paddr as usize;
        u32::from_be_bytes([
            self.read8(a as u32),
            self.read8(a as u32 + 1),
            self.read8(a as u32 + 2),
            self.read8(a as u32 + 3),
        ])
    }
    fn read64(&mut self, paddr: u32) -> u64 {
        ((self.read32(paddr) as u64) << 32) | (self.read32(paddr + 4) as u64)
    }
    fn write8(&mut self, paddr: u32, val: u8) {
        if let Some(b) = self.ram.get_mut(paddr as usize) {
            *b = val;
        }
    }
    fn write16(&mut self, paddr: u32, val: u16) {
        let b = val.to_be_bytes();
        self.write8(paddr, b[0]);
        self.write8(paddr + 1, b[1]);
    }
    fn write32(&mut self, paddr: u32, val: u32) {
        let b = val.to_be_bytes();
        for i in 0..4 {
            self.write8(paddr + i as u32, b[i]);
        }
    }
    fn write64(&mut self, paddr: u32, val: u64) {
        self.write32(paddr, (val >> 32) as u32);
        self.write32(paddr + 4, val as u32);
    }
    fn irq_lines(&self) -> u8 {
        self.irq
    }
}

// Mini MIPS III encoders
const fn r_type(op: u32, rs: u32, rt: u32, rd: u32, sa: u32, f: u32) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | (rd << 11) | (sa << 6) | f
}
const fn i_type(op: u32, rs: u32, rt: u32, imm: i16) -> u32 {
    (op << 26) | (rs << 21) | (rt << 16) | ((imm as u16) as u32)
}

#[test]
fn alu_32_sign_extension_and_64_ops() {
    let mut bus = FlatBus::new(0x10000);
    let mut cpu = Vr4300::new();
    cpu.set_pc(0xFFFF_FFFF_8000_1000);
    cpu.gpr[1] = 0x7FFF_FFFF;
    cpu.gpr[2] = 1;

    bus.load_program(0x1000, &[
        r_type(0, 1, 2, 3, 0, 0x21),  // ADDU r3, r1, r2 -> 0xFFFF_FFFF_8000_0000
        r_type(0, 1, 2, 4, 0, 0x2D),  // DADDU r4, r1, r2 -> 0x0000_0000_8000_0000
        r_type(0, 0, 4, 5, 1, 0x3C),  // DSLL32 r5, r4, 1 -> 0x0000_0001_0000_0000? (0x8000_0000 << 33 = 0)
        r_type(0, 0, 2, 6, 8, 0x3C),  // DSLL32 r6, r2, 8 -> 1 << 40
        r_type(0, 0, 3, 7, 0, 0x02),  // SRL r7, r3, 0 -> sign-extended 0xFFFF_FFFF_8000_0000
        i_type(0x0F, 0, 8, -32768),   // LUI r8, 0x8000 -> 0xFFFF_FFFF_8000_0000
    ]);

    for _ in 0..6 {
        cpu.step(&mut bus);
    }
    assert_eq!(cpu.gpr[3], 0xFFFF_FFFF_8000_0000);
    assert_eq!(cpu.gpr[4], 0x0000_0000_8000_0000);
    assert_eq!(cpu.gpr[5], 0);
    assert_eq!(cpu.gpr[6], 1u64 << 40);
    assert_eq!(cpu.gpr[7], 0xFFFF_FFFF_8000_0000);
    assert_eq!(cpu.gpr[8], 0xFFFF_FFFF_8000_0000);
}

#[test]
fn overflow_trap_and_div_edge_cases() {
    let mut bus = FlatBus::new(0x10000);
    let mut cpu = Vr4300::new();
    cpu.cop0.write(STATUS, 0); // BEV=0 -> general vector 0x8000_0180
    cpu.set_pc(0xFFFF_FFFF_8000_1000);
    cpu.gpr[1] = 0x7FFF_FFFF;
    cpu.gpr[2] = 1;
    cpu.gpr[3] = 0x1234;

    bus.load_program(0x1000, &[
        r_type(0, 1, 2, 3, 0, 0x20), // ADD r3, r1, r2 -> Overflow trap, r3 unchanged
    ]);
    cpu.step(&mut bus);
    assert_eq!(cpu.gpr[3], 0x1234);
    assert_eq!(cpu.pc, 0xFFFF_FFFF_8000_0180);
    assert_eq!((cpu.cop0.cause() >> 2) & 0x1F, EXC_OV);

    // DIV by zero and MIN/-1
    cpu.cop0.write(STATUS, 0);
    cpu.set_pc(0xFFFF_FFFF_8000_1020);
    cpu.gpr[1] = 42;
    cpu.gpr[2] = 0;
    cpu.gpr[4] = 0xFFFF_FFFF_8000_0000; // i32::MIN
    cpu.gpr[5] = u64::MAX;              // -1
    bus.load_program(0x1020, &[
        r_type(0, 1, 2, 0, 0, 0x1A), // DIV 42 / 0
        r_type(0, 4, 5, 0, 0, 0x1A), // DIV i32::MIN / -1
    ]);
    cpu.step(&mut bus);
    assert_eq!(cpu.lo, u64::MAX);
    assert_eq!(cpu.hi, 42);
    cpu.step(&mut bus);
    assert_eq!(cpu.lo, 0xFFFF_FFFF_8000_0000);
    assert_eq!(cpu.hi, 0);
}

#[test]
fn branch_delay_slot_and_branch_likely_nullification() {
    let mut bus = FlatBus::new(0x10000);
    let mut cpu = Vr4300::new();
    cpu.set_pc(0xFFFF_FFFF_8000_1000);
    cpu.gpr[1] = 5;
    cpu.gpr[2] = 6;

    bus.load_program(0x1000, &[
        i_type(0x14, 1, 2, 2),       // BEQL r1, r2, +2 (not taken -> nullify next!)
        i_type(0x09, 0, 10, 99),     // ADDIU r10, r0, 99 (MUST be skipped)
        i_type(0x09, 0, 11, 7),      // ADDIU r11, r0, 7 (executed)
        i_type(0x05, 1, 2, 2),       // BNE r1, r2, +2 (taken, skips instruction after delay slot)
        i_type(0x09, 0, 12, 42),     // ADDIU r12, r0, 42 (delay slot: executed)
        i_type(0x09, 0, 13, 88),     // skipped by BNE
        i_type(0x09, 0, 14, 55),     // branch target
    ]);

    for _ in 0..5 {
        cpu.step(&mut bus);
    }
    assert_eq!(cpu.gpr[10], 0);
    assert_eq!(cpu.gpr[11], 7);
    assert_eq!(cpu.gpr[12], 42);
    assert_eq!(cpu.gpr[13], 0);
    assert_eq!(cpu.gpr[14], 55);
}

#[test]
fn big_endian_unaligned_word_and_dword_loads_stores() {
    let mut bus = FlatBus::new(0x10000);
    let mut cpu = Vr4300::new();

    // Test all 4 alignments for SWL/SWR + LWL/LWR
    let val32: u32 = 0x89AB_CDEF;
    for off in 0..4i16 {
        bus.ram[0x2000..0x2010].fill(0);
        cpu.set_pc(0xFFFF_FFFF_8000_1000);
        cpu.gpr[1] = 0xFFFF_FFFF_8000_2000;
        cpu.gpr[2] = val32 as u64;
        cpu.gpr[3] = 0;
        bus.load_program(0x1000, &[
            i_type(0x2A, 1, 2, off),     // SWL r2, off(r1)
            i_type(0x2E, 1, 2, off + 3), // SWR r2, off+3(r1)
            i_type(0x22, 1, 3, off),     // LWL r3, off(r1)
            i_type(0x26, 1, 3, off + 3), // LWR r3, off+3(r1)
        ]);
        for _ in 0..4 {
            cpu.step(&mut bus);
        }
        assert_eq!(cpu.gpr[3], val32 as i32 as i64 as u64, "32-bit unaligned off={off}");
    }

    // Test all 8 alignments for SDL/SDR + LDL/LDR
    let val64: u64 = 0x0123_4567_89AB_CDEF;
    for off in 0..8i16 {
        bus.ram[0x2000..0x2020].fill(0);
        cpu.set_pc(0xFFFF_FFFF_8000_1000);
        cpu.gpr[1] = 0xFFFF_FFFF_8000_2000;
        cpu.gpr[2] = val64;
        cpu.gpr[3] = 0;
        bus.load_program(0x1000, &[
            i_type(0x2C, 1, 2, off),     // SDL r2, off(r1)
            i_type(0x2D, 1, 2, off + 7), // SDR r2, off+7(r1)
            i_type(0x1A, 1, 3, off),     // LDL r3, off(r1)
            i_type(0x1B, 1, 3, off + 7), // LDR r3, off+7(r1)
        ]);
        for _ in 0..4 {
            cpu.step(&mut bus);
        }
        assert_eq!(cpu.gpr[3], val64, "64-bit unaligned off={off}");
    }
}

#[test]
fn cop0_timer_interrupt_and_delay_slot_eret() {
    let mut bus = FlatBus::new(0x10000);
    let mut cpu = Vr4300::new();
    cpu.cop0.write(STATUS, (SR_IE | CAUSE_IP7) as u64); // BEV=0, IE=1, IM7=1
    cpu.cop0.write(COUNT, 0);
    cpu.cop0.write(COMPARE, 2); // Fires after 4 CPU cycles (Count increments every 2 cycles)
    cpu.set_pc(0xFFFF_FFFF_8000_1000);

    bus.load_program(0x1000, &[
        0, 0, 0,
        i_type(0x04, 0, 0, 2),   // 0x100C: BEQ r0, r0, +2 (taken)
        i_type(0x09, 0, 5, 11),  // 0x1010: delay slot (IRQ fires right here!)
        0,
        i_type(0x09, 0, 6, 22),  // 0x1018: target after ERET re-runs branch
    ]);
    // Exception handler at 0x8000_0180: clear Compare (clears IP7), ERET
    bus.load_program(0x0180, &[
        r_type(0x10, 0x04, 0, COMPARE as u32, 0, 0), // MTC0 r0, Compare
        r_type(0x10, 0x10, 0, 0, 0, 0x18),           // ERET
    ]);

    for _ in 0..4 {
        cpu.step(&mut bus);
    }
    // Step 5 should take IP7 while sitting on delay slot 0x1010
    cpu.step(&mut bus);
    assert_eq!(cpu.pc, 0xFFFF_FFFF_8000_0180);
    assert_ne!(cpu.cop0.cause() & CAUSE_BD, 0);
    assert_eq!(cpu.cop0.read(EPC), 0xFFFF_FFFF_8000_100C);

    // Run handler + re-executed branch + delay slot + target
    for _ in 0..5 {
        cpu.step(&mut bus);
    }
    assert_eq!(cpu.gpr[5], 11);
    assert_eq!(cpu.gpr[6], 22);
}

#[test]
fn tlb_translation_probe_and_fault_vectors() {
    let mut bus = FlatBus::new(0x20000);
    let mut cpu = Vr4300::new();
    cpu.cop0.write(STATUS, 0); // BEV=0

    // Map KUSEG 0x0001_0000 (even 4KB) -> PA 0x0000_4000 (V=1, D=1)
    // and 0x0001_1000 (odd 4KB) -> PA 0x0000_5000 (V=1, D=0 read-only)
    bus.write32(0x4004, 0xCAFE_BABE);
    bus.write32(0x5004, 0xDEAD_BEEF);

    cpu.cop0.write(INDEX, 3);
    cpu.cop0.write(PAGEMASK, 0); // 4 KB
    cpu.cop0.write(ENTRYHI, 0x0001_0005); // VPN2=0x0001_0000, ASID=5
    cpu.cop0.write(ENTRYLO0, ((0x4000 >> 12) << 6) | 0b110); // D=1, V=1, G=0
    cpu.cop0.write(ENTRYLO1, ((0x5000 >> 12) << 6) | 0b010); // D=0, V=1, G=0
    cpu.cop0.tlbwi();

    // TLBP hit
    cpu.cop0.tlbp();
    assert_eq!(cpu.cop0.read(INDEX) as u32, 3);

    // Read through even & odd pages
    cpu.set_pc(0xFFFF_FFFF_8000_1000);
    cpu.gpr[1] = 0x0001_0000;
    cpu.gpr[2] = 0x0001_1000;
    bus.load_program(0x1000, &[
        i_type(0x23, 1, 10, 4), // LW r10, 4(r1) -> 0xCAFE_BABE
        i_type(0x23, 2, 11, 4), // LW r11, 4(r2) -> 0xDEAD_BEEF
        i_type(0x2B, 2, 10, 4), // SW r10, 4(r2) -> Mod fault (D=0) -> General 0x8000_0180
    ]);
    cpu.step(&mut bus);
    cpu.step(&mut bus);
    assert_eq!(cpu.gpr[10], 0xFFFF_FFFF_CAFE_BABE);
    assert_eq!(cpu.gpr[11], 0xFFFF_FFFF_DEAD_BEEF);

    cpu.step(&mut bus);
    assert_eq!(cpu.pc, 0xFFFF_FFFF_8000_0180);
    assert_eq!((cpu.cop0.cause() >> 2) & 0x1F, EXC_MOD);

    // Unmapped KUSEG read -> TLB Refill vector 0x8000_0000
    cpu.cop0.write(STATUS, 0);
    cpu.set_pc(0xFFFF_FFFF_8000_1020);
    cpu.gpr[3] = 0x0002_0000;
    bus.load_program(0x1020, &[i_type(0x23, 3, 12, 0)]);
    cpu.step(&mut bus);
    assert_eq!(cpu.pc, 0xFFFF_FFFF_8000_0000);
    assert_eq!((cpu.cop0.cause() >> 2) & 0x1F, EXC_TLBL);
}

#[test]
fn fpu_fr0_aliasing_arithmetic_and_branches() {
    let mut bus = FlatBus::new(0x10000);
    let mut cpu = Vr4300::new();
    // Enable CU1, FR=0 (paired 32-bit registers)
    cpu.cop0.write(STATUS, SR_CU1 as u64);
    cpu.set_pc(0xFFFF_FFFF_8000_1000);

    // Put 2.5f in f0 (low half of fpr[0]) and 1.25f in f1 (high half of fpr[0])
    cpu.gpr[1] = 2.5f32.to_bits() as u64;
    cpu.gpr[2] = 1.25f32.to_bits() as u64;

    bus.load_program(0x1000, &[
        r_type(0x11, 0x04, 1, 0, 0, 0),    // MTC1 r1, f0
        r_type(0x11, 0x04, 2, 1, 0, 0),    // MTC1 r2, f1
        r_type(0x11, 0x10, 1, 0, 2, 0x00), // ADD.S f2, f0, f1 -> 3.75f
        r_type(0x11, 0x10, 0, 2, 4, 0x0C), // ROUND.W.S f4, f2 -> 4
        r_type(0x11, 0x10, 1, 0, 0, 0x3C), // C.LT.S f0, f1 (2.5 < 1.25 -> false)
        i_type(0x11, 0x08, 0, 2),          // BC1F +2 (taken, skips instruction after delay slot)
        r_type(0x11, 0x00, 3, 4, 0, 0),    // MFC1 r3, f4 (delay slot)
        i_type(0x09, 0, 4, 99),            // skipped
        i_type(0x09, 0, 5, 77),            // target
    ]);

    for _ in 0..8 {
        cpu.step(&mut bus);
    }
    assert_eq!(cpu.fpu.read_f32(2, false), 3.75f32);
    assert_eq!(cpu.gpr[3], 4);
    assert_eq!(cpu.gpr[4], 0);
    assert_eq!(cpu.gpr[5], 77);
}
