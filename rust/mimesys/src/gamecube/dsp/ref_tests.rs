//! The DSP interpreter against Dolphin's: every opcode template run on 1000 random states
//! (registers, stacks, pending exceptions, loop ends, mailboxes, the accelerator, DRAM,
//! ARAM), its results hashed. The hashes come from Dolphin's own DSP code (Core/DSP,
//! GPL-2.0-or-later) built with stubs for its host glue; the states come from the same
//! xorshift on both sides, in the same order.

use super::core::*;
use super::tables::TEMPLATES;

const CASES: usize = 1000;

/// (opcode, mask, hash) per template, from Dolphin
const DOLPHIN: &[(u16, u16, u64)] = &[
    (0x0000, 0xfffc, 0x53cd76ac7213e2a6), // NOP
    (0x0004, 0xfffc, 0x5d405f25aea44610), // DAR
    (0x0008, 0xfffc, 0xe8ffa7f0790b1c55), // IAR
    (0x000c, 0xfffc, 0x3d5b5a8b668e4ff5), // SUBARN
    (0x0010, 0xfff0, 0xf26b7c1a54ceb214), // ADDARN
    (0x0021, 0xffff, 0x321a44a146ac636f), // HALT
    (0x02d0, 0xffff, 0x97e326896827ca48), // RETGE
    (0x02d1, 0xffff, 0x3ade2c92d6f43ea7), // RETL
    (0x02d2, 0xffff, 0x280e21e85e8fa2d7), // RETG
    (0x02d3, 0xffff, 0xd017238dcc1829b8), // RETLE
    (0x02d4, 0xffff, 0xd1c1020a872ca156), // RETNZ
    (0x02d5, 0xffff, 0xc1c025cb9f2d9bd4), // RETZ
    (0x02d6, 0xffff, 0x38c496e0f8fd3423), // RETNC
    (0x02d7, 0xffff, 0xd24f86b46ccb4abb), // RETC
    (0x02d8, 0xffff, 0x4deace7a22d46dc0), // RETX8
    (0x02d9, 0xffff, 0x44a247410600e68c), // RETX9
    (0x02da, 0xffff, 0x37de29341205cba4), // RETXA
    (0x02db, 0xffff, 0xf9d67f16673e83d4), // RETXB
    (0x02dc, 0xffff, 0x08dbb59d7937d7c3), // RETLNZ
    (0x02dd, 0xffff, 0x286df7670d2ff02f), // RETLZ
    (0x02de, 0xffff, 0x33962fb6c10ad6c6), // RETO
    (0x02df, 0xffff, 0xaee3ff0413ba45e6), // RET
    (0x02f0, 0xffff, 0xa8ccb69eae8f2a7b), // RTIGE
    (0x02f1, 0xffff, 0xacf783efcf69afee), // RTIL
    (0x02f2, 0xffff, 0x9e8ce93a696e376c), // RTIG
    (0x02f3, 0xffff, 0x74acafcbe9c669d8), // RTILE
    (0x02f4, 0xffff, 0x79ee7d8348ba9bd2), // RTINZ
    (0x02f5, 0xffff, 0x47c58d7998171f25), // RTIZ
    (0x02f6, 0xffff, 0xce7118f59c204ed1), // RTINC
    (0x02f7, 0xffff, 0xcfc7961e22acf4e4), // RTIC
    (0x02f8, 0xffff, 0x7d66a79293c46be7), // RTIX8
    (0x02f9, 0xffff, 0xf4d93ef57f5aaf3c), // RTIX9
    (0x02fa, 0xffff, 0x8b570e81bad627c8), // RTIXA
    (0x02fb, 0xffff, 0x35aca987e3b7d923), // RTIXB
    (0x02fc, 0xffff, 0x21ec01eb505f62aa), // RTILNZ
    (0x02fd, 0xffff, 0x6f85995044366e4a), // RTILZ
    (0x02fe, 0xffff, 0x69968d085beec21e), // RTIO
    (0x02ff, 0xffff, 0x7c4cef66076c0eda), // RTI
    (0x02b0, 0xffff, 0x60022e4439ff5dea), // CALLGE
    (0x02b1, 0xffff, 0xb203ea70384e5531), // CALLL
    (0x02b2, 0xffff, 0xdfb31739b785e9a6), // CALLG
    (0x02b3, 0xffff, 0xbf41fcf0529ca46c), // CALLLE
    (0x02b4, 0xffff, 0xeb5d8a63d26bd5af), // CALLNZ
    (0x02b5, 0xffff, 0x7ec1060c0a2a4608), // CALLZ
    (0x02b6, 0xffff, 0x229dc27dfa6867cc), // CALLNC
    (0x02b7, 0xffff, 0xa212a1e0df6cebfd), // CALLC
    (0x02b8, 0xffff, 0x2cb5b4b27959ca29), // CALLX8
    (0x02b9, 0xffff, 0x3cffd64d060b8128), // CALLX9
    (0x02ba, 0xffff, 0x5aa13e8632cb2acf), // CALLXA
    (0x02bb, 0xffff, 0x25fcac92320398b5), // CALLXB
    (0x02bc, 0xffff, 0x6da47c4bdab5cb16), // CALLLNZ
    (0x02bd, 0xffff, 0xabacc14deff9447e), // CALLLZ
    (0x02be, 0xffff, 0x892de0412c929e54), // CALLO
    (0x02bf, 0xffff, 0x9a973f210ca56be7), // CALL
    (0x0270, 0xffff, 0x3e85de9f8293d3dd), // IFGE
    (0x0271, 0xffff, 0x9b56a773dbfca83e), // IFL
    (0x0272, 0xffff, 0xce2bac8153291a52), // IFG
    (0x0273, 0xffff, 0xdb8072a7f8f5aa2e), // IFLE
    (0x0274, 0xffff, 0x3353058c2c664844), // IFNZ
    (0x0275, 0xffff, 0x4f7bcc3bc21573cc), // IFZ
    (0x0276, 0xffff, 0x0a98802b8c30c6a7), // IFNC
    (0x0277, 0xffff, 0x95896afd2b45c591), // IFC
    (0x0278, 0xffff, 0x098be64021e04499), // IFX8
    (0x0279, 0xffff, 0xf188a9dc1686e344), // IFX9
    (0x027a, 0xffff, 0x95b811081a8c6ddf), // IFXA
    (0x027b, 0xffff, 0xd6c8b1a344e78418), // IFXB
    (0x027c, 0xffff, 0xc0acd8162dee882d), // IFLNZ
    (0x027d, 0xffff, 0x1fb5a48b8d06953d), // IFLZ
    (0x027e, 0xffff, 0x41ffa7123cf6e366), // IFO
    (0x027f, 0xffff, 0x46b0cff8f129ab3b), // IF
    (0x0290, 0xffff, 0x934728209c6b78fa), // JGE
    (0x0291, 0xffff, 0x8937d49176a839d4), // JL
    (0x0292, 0xffff, 0xcdedda35f8ed34a3), // JG
    (0x0293, 0xffff, 0xc7458b4f254e100b), // JLE
    (0x0294, 0xffff, 0xb80c050ec9eaeb4b), // JNZ
    (0x0295, 0xffff, 0xbbb5989d7aebc63d), // JZ
    (0x0296, 0xffff, 0xab0d950f18e03beb), // JNC
    (0x0297, 0xffff, 0xe84207c32e11b547), // JC
    (0x0298, 0xffff, 0x6b26d0530b7927dc), // JMPX8
    (0x0299, 0xffff, 0xa52375f01d48cad5), // JMPX9
    (0x029a, 0xffff, 0xcb0c65596c2d0ee7), // JMPXA
    (0x029b, 0xffff, 0x64279ec6032060ec), // JMPXB
    (0x029c, 0xffff, 0xdeabcbb2b1d9a62c), // JLNZ
    (0x029d, 0xffff, 0x3e8c8a474dc3b087), // JLZ
    (0x029e, 0xffff, 0xc8b0f9951a77e752), // JO
    (0x029f, 0xffff, 0x0d8bef3cbb684187), // JMP
    (0x1700, 0xff1f, 0xef796caf69786a97), // JRGE
    (0x1701, 0xff1f, 0x00ffd201f8c85ca2), // JRL
    (0x1702, 0xff1f, 0x0acc366e498f8b33), // JRG
    (0x1703, 0xff1f, 0x901e25302b34ac77), // JRLE
    (0x1704, 0xff1f, 0x09f010d497c10d0e), // JRNZ
    (0x1705, 0xff1f, 0x9ed8a0b5c334a936), // JRZ
    (0x1706, 0xff1f, 0x2bdc25f1c2b6ad33), // JRNC
    (0x1707, 0xff1f, 0xfa7a8b49a3663665), // JRC
    (0x1708, 0xff1f, 0xb17bb3b3280d9914), // JMPRX8
    (0x1709, 0xff1f, 0x1f51b82737a5e6e8), // JMPRX9
    (0x170a, 0xff1f, 0xff2c9fb8f67d74f7), // JMPRXA
    (0x170b, 0xff1f, 0xa61316afe7171912), // JMPRXB
    (0x170c, 0xff1f, 0xe660a879d9405c0e), // JRLNZ
    (0x170d, 0xff1f, 0x75c6ee2d2ef4d0a0), // JRLZ
    (0x170e, 0xff1f, 0xde879c6c6feafa59), // JRO
    (0x170f, 0xff1f, 0x2d5e7a89a3642af2), // JMPR
    (0x1710, 0xff1f, 0xa4bc37b420a45835), // CALLRGE
    (0x1711, 0xff1f, 0x42c8a477de676289), // CALLRL
    (0x1712, 0xff1f, 0xc7433f0ded558afe), // CALLRG
    (0x1713, 0xff1f, 0x1e0e211abebc2319), // CALLRLE
    (0x1714, 0xff1f, 0x357debbd925bc4aa), // CALLRNZ
    (0x1715, 0xff1f, 0xdb162c2abfa71ee8), // CALLRZ
    (0x1716, 0xff1f, 0x9495ea426cd157f6), // CALLRNC
    (0x1717, 0xff1f, 0x72a0213c3c2e7746), // CALLRC
    (0x1718, 0xff1f, 0xc69f26f058941bcb), // CALLRX8
    (0x1719, 0xff1f, 0xc6170b475d9a928f), // CALLRX9
    (0x171a, 0xff1f, 0x676ab663fe0bbcc1), // CALLRXA
    (0x171b, 0xff1f, 0x892892ae212a9253), // CALLRXB
    (0x171c, 0xff1f, 0x2b8657bef91a5168), // CALLRLNZ
    (0x171d, 0xff1f, 0x1a26190c3ca791a2), // CALLRLZ
    (0x171e, 0xff1f, 0x96b4f9bc6918977b), // CALLRO
    (0x171f, 0xff1f, 0xebf2bc7456df78c1), // CALLR
    (0x1200, 0xff00, 0x3ea0ade23543adf1), // SBCLR
    (0x1300, 0xff00, 0xd1b276a9ea36a33d), // SBSET
    (0x1400, 0xfec0, 0x94f4fdef15be2bdf), // LSL
    (0x1440, 0xfec0, 0xa1046e5d5e7eff24), // LSR
    (0x1480, 0xfec0, 0xbd51ee7961f34f0f), // ASL
    (0x14c0, 0xfec0, 0x34c0619bbae029a3), // ASR
    (0x02ca, 0xffff, 0xcacaebc67a5d8980), // LSRN
    (0x02cb, 0xffff, 0x98f6f1d3efd1c20b), // ASRN
    (0x0080, 0xffe0, 0x2af21e297ffa04f2), // LRI
    (0x00c0, 0xffe0, 0x709b052ffa8a4d22), // LR
    (0x00e0, 0xffe0, 0x1fc88ec61b46081e), // SR
    (0x1c00, 0xfc00, 0xa104fcb0ba207181), // MRR
    (0x1600, 0xff00, 0x6ad2e8eb5719e0eb), // SI
    (0x0400, 0xfe00, 0xc0d4e78321a2df25), // ADDIS
    (0x0600, 0xfe00, 0x01621dbade82efdc), // CMPIS
    (0x0800, 0xf800, 0xc70c5b79859bf049), // LRIS
    (0x0200, 0xfeff, 0x82922c714ebe3702), // ADDI
    (0x0220, 0xfeff, 0x91bb7ac4e64dd0e0), // XORI
    (0x0240, 0xfeff, 0xd352500418036618), // ANDI
    (0x0260, 0xfeff, 0xc0ed6cc85e1b6007), // ORI
    (0x0280, 0xfeff, 0x4b39fb6827f2404f), // CMPI
    (0x02a0, 0xfeff, 0xdb43c223c15e08e9), // ANDF
    (0x02c0, 0xfeff, 0x4e546e24e6bb8327), // ANDCF
    (0x0210, 0xfefc, 0x49082dd9487387d2), // ILRR
    (0x0214, 0xfefc, 0xe0147cda729ae153), // ILRRD
    (0x0218, 0xfefc, 0xf1f74918c90eaa3a), // ILRRI
    (0x021c, 0xfefc, 0xfba2385a5c24089b), // ILRRN
    (0x0040, 0xffe0, 0x8e5cadc19f4a234e), // LOOP
    (0x0060, 0xffe0, 0xd748536c95ffb06c), // BLOOP
    (0x1000, 0xff00, 0xccb1f34381793e84), // LOOPI
    (0x1100, 0xff00, 0x434ea71341804728), // BLOOPI
    (0x1800, 0xff80, 0xd97876efb8e824d5), // LRR
    (0x1880, 0xff80, 0xd3300cdddcf22ab6), // LRRD
    (0x1900, 0xff80, 0xf0214dc6b165d11c), // LRRI
    (0x1980, 0xff80, 0xe935ba002350065e), // LRRN
    (0x1a00, 0xff80, 0x32699a2ea66991fe), // SRR
    (0x1a80, 0xff80, 0xfaa17738af28f9fa), // SRRD
    (0x1b00, 0xff80, 0x38a7281547ec4a4c), // SRRI
    (0x1b80, 0xff80, 0xa4f88f6d3703a15e), // SRRN
    (0x2000, 0xf800, 0xe2c870411bc817a0), // LRS
    (0x2800, 0xfe00, 0x7a44b1f311c3d3d1), // SRSH
    (0x2c00, 0xfc00, 0x53b9892237f3de9b), // SRS
    (0x3000, 0xfc80, 0x15ef4acb919103ec), // XORR
    (0x3400, 0xfc80, 0x894cf7f27174b5cf), // ANDR
    (0x3800, 0xfc80, 0x2207d37a8cc1eeb4), // ORR
    (0x3c00, 0xfe80, 0x2660145497c8f621), // ANDC
    (0x3e00, 0xfe80, 0xb60e7fbbdcdce675), // ORC
    (0x3080, 0xfe80, 0x3d947a647cfea465), // XORC
    (0x3280, 0xfe80, 0xa7ace44b2e70df8d), // NOT
    (0x3480, 0xfc80, 0xcacf2c89b37a58a1), // LSRNRX
    (0x3880, 0xfc80, 0x18630d32d5fd2dac), // ASRNRX
    (0x3c80, 0xfe80, 0x096a720c1b02b815), // LSRNR
    (0x3e80, 0xfe80, 0xc49d25d20bfc5453), // ASRNR
    (0x4000, 0xf800, 0xd30a15754ab97638), // ADDR
    (0x4800, 0xfc00, 0x63943e19be2a88a8), // ADDAX
    (0x4c00, 0xfe00, 0x889c0685fda5f16a), // ADD
    (0x4e00, 0xfe00, 0x79a268b32beec305), // ADDP
    (0x5000, 0xf800, 0x36affcea587d6113), // SUBR
    (0x5800, 0xfc00, 0x75d0f5a11211edf7), // SUBAX
    (0x5c00, 0xfe00, 0x2617efa890a2d832), // SUB
    (0x5e00, 0xfe00, 0x0aecb5f85d91f2ba), // SUBP
    (0x6000, 0xf800, 0xf2708e586af785a4), // MOVR
    (0x6800, 0xfc00, 0xbcebe305d29519cd), // MOVAX
    (0x6c00, 0xfe00, 0x9ccb316e993b6bcd), // MOV
    (0x6e00, 0xfe00, 0x80a7344c246a5607), // MOVP
    (0x7000, 0xfc00, 0x0ae1b16c5bd1a407), // ADDAXL
    (0x7400, 0xfe00, 0xcd1638b2a94c8ad6), // INCM
    (0x7600, 0xfe00, 0xa7be86443a6e65f8), // INC
    (0x7800, 0xfe00, 0x1b9a0f7b70df8a3f), // DECM
    (0x7a00, 0xfe00, 0xf60bc86c392252a9), // DEC
    (0x7c00, 0xfe00, 0x69e18824bb5913d3), // NEG
    (0x7e00, 0xfe00, 0xc8c474d5928aec93), // MOVNP
    (0x8000, 0xf700, 0xfc496ef1f4013308), // NX
    (0x8100, 0xf700, 0x265a5d4a18c1d780), // CLR
    (0x8200, 0xff00, 0x67c58aa0346cbda5), // CMP
    (0x8300, 0xff00, 0x339604da97fcc257), // MULAXH
    (0x8400, 0xff00, 0x953e496a1d2cf2b2), // CLRP
    (0x8500, 0xff00, 0x5c495bd11f447670), // TSTPROD
    (0x8600, 0xfe00, 0x64d07e8f48be705d), // TSTAXH
    (0x8a00, 0xff00, 0x6925e04fb306d6ff), // M2
    (0x8b00, 0xff00, 0x02c754f119fd0de0), // M0
    (0x8c00, 0xff00, 0x179dec881f510183), // CLR15
    (0x8d00, 0xff00, 0x70a46ad1089fd495), // SET15
    (0x8e00, 0xff00, 0x705b19214d41c487), // SET16
    (0x8f00, 0xff00, 0xf9ca1868271df02c), // SET40
    (0x9000, 0xf700, 0x3ab506dfa12dbc91), // MUL
    (0x9100, 0xf700, 0x18fc102a9ee38069), // ASR16
    (0x9200, 0xf600, 0x8c45588741099029), // MULMVZ
    (0x9400, 0xf600, 0x30208fa2ada08c67), // MULAC
    (0x9600, 0xf600, 0xf089f00dbc445d85), // MULMV
    (0xa000, 0xe700, 0xafc24edead5cb646), // MULX
    (0xa100, 0xf700, 0xbe3066ffb9cdc93b), // ABS
    (0xa200, 0xe600, 0xeb9431cf5ce3c994), // MULXMVZ
    (0xa400, 0xe600, 0x3b2ec508c81d12c1), // MULXAC
    (0xa600, 0xe600, 0xc637a81cda051fe1), // MULXMV
    (0xb100, 0xf700, 0x41be08cc04970cd9), // TST
    (0xc000, 0xe700, 0x1d9e6b1dc4693b6d), // MULC
    (0xc100, 0xe700, 0x6f3d48cbce4b823f), // CMPAXH
    (0xc200, 0xe600, 0x58a6c6ea9358a39a), // MULCMVZ
    (0xc400, 0xe600, 0x4d9f3bb8d6a83283), // MULCAC
    (0xc600, 0xe600, 0xa2f88fae87c4374c), // MULCMV
    (0xe000, 0xfc00, 0x0c181e0b661b5879), // MADDX
    (0xe400, 0xfc00, 0x2e825a0c80d326f0), // MSUBX
    (0xe800, 0xfc00, 0xff04ebdd5322ff2a), // MADDC
    (0xec00, 0xfc00, 0x5da187c0a5d0ff18), // MSUBC
    (0xf000, 0xfe00, 0xe6fa954cc848cf85), // LSL16
    (0xf200, 0xfe00, 0x999e8aad85cc9397), // MADD
    (0xf400, 0xfe00, 0xf78581bd3363901c), // LSR16
    (0xf600, 0xfe00, 0x6ea79db2407ef335), // MSUB
    (0xf800, 0xfc00, 0x5b3d404381dbf039), // ADDPAXZ
    (0xfc00, 0xfe00, 0x5531c42ac3d52154), // CLRL
    (0xfe00, 0xfe00, 0xe7ecc54d5956ed98), // MOVPZ
];
const DOLPHIN_ANALYZER: u64 = 0x76f1e79d91b59803;

struct X(u32);
impl X {
    fn nx(&mut self) -> u32 { let mut x = self.0; x ^= x << 13; x ^= x >> 17; x ^= x << 5; self.0 = x; x }
    fn n16(&mut self) -> u16 { self.nx() as u16 }
}

struct H(u64);
impl H {
    fn b(&mut self, v: u8) { self.0 ^= v as u64; self.0 = self.0.wrapping_mul(0x100000001b3); }
    fn w(&mut self, v: u16) { self.b(v as u8); self.b((v >> 8) as u8); }
    fn d(&mut self, v: u32) { self.w(v as u16); self.w((v >> 16) as u16); }
}

fn run_template(c: &mut DspCore, idx: usize, op: u16, mask: u16, size: u8) -> u64 {
    let mut x = X(1u32.wrapping_add((idx as u32).wrapping_mul(1000003)));
    for k in 0..0x1000 { c.dram[k] = x.n16(); }
    c.iram.iter_mut().for_each(|w| *w = 0);
    for k in 0..0x10000 { c.aram[k] = x.nx() as u8; }
    c.ifx = [0; 256];
    c.ifx[0xEF] = 1; // AMDM: no DMA
    c.code_flags.iter_mut().for_each(|f| *f = 0);
    let mut h = H(0xcbf29ce484222325);
    let mut ram = vec![0u8; 0x10000];
    for _ in 0..CASES {
        let r = &mut c.r;
        for i in 0..4 { r.ar[i] = x.n16(); }
        for i in 0..4 { r.ix[i] = x.n16(); }
        for i in 0..4 { r.wr[i] = x.n16(); }
        for i in 0..4 { r.st[i] = x.n16(); }
        r.cr = (x.nx() & 0xFF) as u16;
        r.sr = x.n16();
        r.prod = [x.n16(), x.n16(), (x.nx() & 0xFF) as u16, x.n16()];
        for i in 0..2 { r.ax[i] = [x.n16(), x.n16()]; }
        for i in 0..2 { r.ac[i] = (x.n16(), x.n16(), x.nx() as u8 as i8 as i32 as u32); }
        for i in 0..4 { c.stack_ptrs[i] = (x.nx() & 31) as u8; for j in 0..32 { c.stacks[i][j] = x.n16(); } }
        c.exceptions = if x.nx() % 8 == 0 { (x.nx() & 0xFE) as u8 } else { 0 };
        let pc = (x.nx() & 0x0FFE) as u16;
        c.pc = pc;
        let inst = op | (x.nx() as u16 & !mask);
        c.iram[pc as usize] = inst;
        c.iram[pc as usize + 1] = x.n16();
        let le = pc.wrapping_add(size as u16 - 1) as usize;
        let flag = x.nx() % 4 == 0;
        if flag { c.code_flags[le] |= CODE_LOOP_END; c.r.st[2] = le as u16; c.r.st[3] = (x.nx() & 3) as u16; }
        c.mailbox = [x.nx(), x.nx()];
        let a = &mut c.accel;
        a.start = x.nx() & 0x3FFF_FFFF;
        a.end = x.nx() & 0x3FFF_FFFF;
        a.current = x.nx() & 0xBFFF_FFFF;
        a.format = x.n16();
        a.gain = x.n16() as i16;
        a.yn1 = x.n16() as i16;
        a.yn2 = x.n16() as i16;
        a.pred_scale = x.n16() & 0x7F;
        a.input = x.n16();
        a.reads_stopped = x.nx() & 1 != 0;
        c.irq_to_cpu = false;
        c.with_ram(&mut ram, |c| c.step());
        let r = &c.r;
        for i in 0..4 { h.w(r.ar[i]); h.w(r.ix[i]); h.w(r.wr[i]); h.w(r.st[i]); }
        h.w(r.cr); h.w(r.sr);
        for p in r.prod { h.w(p); }
        for i in 0..2 { h.w(r.ax[i][0]); h.w(r.ax[i][1]); h.w(r.ac[i].0); h.w(r.ac[i].1); h.d(r.ac[i].2); }
        h.w(c.pc);
        for i in 0..4 { h.b(c.stack_ptrs[i]); for j in 0..32 { h.w(c.stacks[i][j]); } }
        h.b(c.exceptions); h.d(c.mailbox[0]); h.d(c.mailbox[1]); h.b(c.irq_to_cpu as u8);
        let a = &c.accel;
        h.d(a.current); h.w(a.yn1 as u16); h.w(a.yn2 as u16); h.w(a.pred_scale); h.w(a.input); h.b(a.reads_stopped as u8);
        c.iram[pc as usize] = 0;
        c.iram[pc as usize + 1] = 0;
        if flag { c.code_flags[le] = 0; }
    }
    for k in 0..0x1000 { h.w(c.dram[k]); }
    for k in 0..256 { h.w(c.ifx[k]); }
    for k in 0..0x10000 { h.b(c.aram[k]); }
    h.0
}

#[test]
fn every_opcode_matches_dolphins_interpreter() {
    let mut c = DspCore::new(0x10000);
    assert_eq!(DOLPHIN.len(), TEMPLATES.len());
    let mut bad = Vec::new();
    for (i, (&(op, mask, size, _), &(dop, dmask, want))) in TEMPLATES.iter().zip(DOLPHIN).enumerate() {
        assert_eq!((op, mask), (dop, dmask));
        if run_template(&mut c, i, op, mask, size) != want { bad.push(format!("{op:04X}/{mask:04X}")); }
    }
    assert!(bad.is_empty(), "{} of {} differ: {bad:?}", bad.len(), TEMPLATES.len());
}

#[test]
fn the_analyzer_matches_dolphins() {
    let mut c = DspCore::new(0x10000);
    let mut x = X(77);
    for k in 0..0x1000 { c.iram[k] = x.n16(); }
    c.analyze();
    let mut h = H(0xcbf29ce484222325);
    // (the flags the interpreter goes by; Dolphin's JIT-only ones, 16 and 32, left out)
    for &f in c.code_flags.iter() { h.b(f & 15); }
    assert_eq!(h.0, DOLPHIN_ANALYZER);
}

/// DMA (left out of the random runs: Dolphin exits on a bad length), as its DoDMA: RAM is
/// big-endian words, the DSP address counts words, the length bytes
#[test]
fn dma_between_ram_and_dsp_memory() {
    let mut c = DspCore::new(0x10000);
    let mut ram = vec![0u8; 0x10000];
    for k in 0..16 { ram[0x2000 + k] = 0x10 + k as u8; }
    let dma = |c: &mut DspCore, ram: &mut [u8], ctl: u16, mem: u32, dsp: u16, len: u16| c.with_ram(ram, |c| {
        c.write_ifx(0xFFCE, (mem >> 16) as u16);
        c.write_ifx(0xFFCF, mem as u16);
        c.write_ifx(0xFFCD, dsp);
        c.write_ifx(0xFFC9, ctl);
        c.write_ifx(0xFFCB, len);
    });
    // DMEM <- RAM
    dma(&mut c, &mut ram, 0, 0x2000, 0x100, 8);
    assert_eq!(c.dram[0x100..0x105], [0x1011, 0x1213, 0x1415, 0x1617, 0]);
    assert_eq!(c.ifx[0xCB], 0, "the length reads back 0");
    // DMEM -> RAM
    dma(&mut c, &mut ram, 1, 0x3000, 0x101, 4);
    assert_eq!(ram[0x3000..0x3005], [0x12, 0x13, 0x14, 0x15, 0]);
    // IMEM <- RAM, then analyzed: a BLOOPI (11nn, end) marks its loop end
    ram[0x4000..0x4004].copy_from_slice(&[0x11, 0x05, 0x00, 0x40]);
    dma(&mut c, &mut ram, 2, 0x4000, 0x20, 4);
    assert_eq!(c.iram[0x20..0x22], [0x1105, 0x0040]);
    assert!(c.is_loop_end(0x40));
    // masked by AMDM
    c.ifx[0xEF] = 1;
    dma(&mut c, &mut ram, 0, 0x2000, 0x200, 8);
    assert_eq!(c.dram[0x200], 0);
}

/// (cargo test --release bench_dsp -- --ignored --nocapture)
#[test]
#[ignore]
fn bench_dsp() {
    let mut c = DspCore::new(0x10000);
    // a mixing-like loop: loads, multiply-adds, stores
    let code = [0x8100u16, 0x1C1E, 0x00DE, 0x0010, 0xF000 | 0x0B0, 0x1B5E, 0x029F, 0x0000];
    c.iram[..code.len()].copy_from_slice(&code);
    c.pc = 0;
    c.control_reg = 0;
    let t = std::time::Instant::now();
    let mut ram = vec![0u8; 0x1000];
    for _ in 0..100 { c.with_ram(&mut ram, |c| c.run_cycles(100_000)); }
    let s = t.elapsed().as_secs_f64();
    eprintln!("DSP: {:.1} M instructions/s ({} steps)", c.steps as f64 / s / 1e6, c.steps);
}
