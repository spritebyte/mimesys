use super::*;

const fn cop2_op(e: u32, vt: u32, vs: u32, vd: u32, f: u32) -> u32 {
    (0x12 << 26) | (1 << 25) | ((e & 0xF) << 21) | (vt << 16) | (vs << 11) | (vd << 6) | f
}

const fn vec_mem(op: u32, base: u32, vt: u32, subop: u32, e: u32, off7: i32) -> u32 {
    (op << 26) | (base << 21) | (vt << 16) | (subop << 11) | ((e & 0xF) << 7) | ((off7 as u32) & 0x7F)
}

fn load_imem(rsp: &mut Rsp, words: &[u32]) {
    for (i, &w) in words.iter().enumerate() {
        rsp.imem[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
}

#[test]
fn rsp_scalar_unaligned_dmem_and_break_irq() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![0u8; 0x1000];
    let mut rdp = Rdp::new();
    let mut mi = Mi::new();

    rsp.dmem[0x001] = 0x12;
    rsp.dmem[0x002] = 0x34;
    rsp.dmem[0x003] = 0x56;
    rsp.dmem[0x004] = 0x78;

    // LW r1, 1(r0) (unaligned!); SW r1, 0xFFE(r0) (wraps around 4 KB!); BREAK
    load_imem(&mut rsp, &[
        0x8C01_0001,
        0xAC01_0FFE,
        0x0000_000D,
    ]);
    rsp.status = SP_STATUS_INTR_BREAK; // unhalted, interrupt on break
    rsp.step_cycles(16, &mut rdram, &mut rdp, &mut mi);

    assert!(rsp.is_halted());
    assert_ne!(rsp.status & SP_STATUS_BROKE, 0);
    assert_ne!(mi.intr & MI_INTR_SP, 0);
    assert_eq!(rsp.gpr[1], 0x1234_5678);
    assert_eq!(rsp.dmem[0xFFE], 0x12);
    assert_eq!(rsp.dmem[0xFFF], 0x34);
    assert_eq!(rsp.dmem[0x000], 0x56);
    assert_eq!(rsp.dmem[0x001], 0x78);
}

#[test]
fn rsp_vu_multiply_mac_clamping_and_vch_vcl() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![0u8; 0x1000];
    let mut rdp = Rdp::new();
    let mut mi = Mi::new();

    // Test VMULF / VMULU edge cases: (-32768 * -32768) -> VMULF=0x7FFF, VMULU=0xFFFF
    rsp.vu.vpr[1] = [0x8000, 0x4000, 0xC000, 0x7FFF, 0, 0, 0, 0];
    rsp.vu.vpr[2] = [0x8000, 0x4000, 0x4000, 0x7FFF, 0, 0, 0, 0];
    // Test VCH + VCL frustum clip (32-bit x vs w: hi/lo)
    rsp.vu.vpr[5] = [0x0001, 0xFFFF, 0x0000, 0x0002, 0, 0, 0, 0]; // hi(x)
    rsp.vu.vpr[6] = [0x0001, 0x0001, 0x0001, 0x0001, 0, 0, 0, 0]; // hi(w)
    rsp.vu.vpr[7] = [0x0010, 0xFFF0, 0x0000, 0x0000, 0, 0, 0, 0]; // lo(x)
    rsp.vu.vpr[8] = [0x0005, 0x0010, 0x0005, 0x0005, 0, 0, 0, 0]; // lo(w)

    load_imem(&mut rsp, &[
        cop2_op(0, 2, 1, 3, 0x00), // VMULF v3, v1, v2
        cop2_op(0, 2, 1, 4, 0x01), // VMULU v4, v1, v2
        cop2_op(0, 6, 5, 9, 0x25), // VCH v9, v5, v6
        cop2_op(0, 8, 7, 10, 0x24), // VCL v10, v7, v8
        0x0000_000D,               // BREAK
    ]);
    rsp.status = 0;
    rsp.step_cycles(16, &mut rdram, &mut rdp, &mut mi);

    assert_eq!(rsp.vu.vpr[3][0], 0x7FFF); // -1.0 * -1.0 clamped signed
    assert_eq!(rsp.vu.vpr[3][1], 0x2000); // 0.5 * 0.5 = 0.25
    assert_eq!(rsp.vu.vpr[3][2], 0xE000); // -0.5 * 0.5 = -0.25
    assert_eq!(rsp.vu.vpr[4][0], 0xFFFF); // VMULU positive overflow -> 0xFFFF
    assert_eq!(rsp.vu.vpr[4][2], 0x0000); // VMULU negative -> 0x0000

    // Lane 0: x=0x0001_0010 >= w=0x0001_0005 -> GE=1, clamped to w_lo=0x0005
    assert_eq!(rsp.vu.vpr[10][0], 0x0005);
    assert_ne!(rsp.vu.vcc & (1 << 8), 0);
    // Lane 1: x=-0x0001_0010 (0xFFFF_FFF0) <= -w (-0x0001_0010): hi sum = 0, lo sum = 0x10000 -> LE=1
    assert_eq!(rsp.vu.vpr[10][1], 0xFFF0);
    // Lane 2: x=0x0000_0000 inside [-w, w] -> LE=0, GE=0
    assert_eq!(rsp.vu.vcc & ((1 << 2) | (1 << 10)), 0);
}

#[test]
fn rsp_ltv_stv_8x8_matrix_transpose() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![0u8; 0x1000];
    let mut rdp = Rdp::new();
    let mut mi = Mi::new();

    // Write 8x8 matrix of u16 values M[r][c] = (r << 4) | c at DMEM 0x000..0x080
    for r in 0..8usize {
        for c in 0..8usize {
            let val = ((r << 4) | c) as u16;
            rsp.write_dmem16((r * 16 + c * 2) as u32, val);
        }
    }

    let mut prog = Vec::new();
    for r in 0..8 {
        prog.push(vec_mem(0x32, 0, 0, 0x0B, (r * 2) as u32, r as i32)); // LTV v0[2*r], r*16(r0)
    }
    for c in 0..8 {
        prog.push(vec_mem(0x3A, 0, 0, 0x0B, (c * 2) as u32, (8 + c) as i32)); // STV v0[2*c], (8+c)*16(r0)
    }
    prog.push(0x0000_000D); // BREAK
    load_imem(&mut rsp, &prog);

    rsp.status = 0;
    rsp.step_cycles(64, &mut rdram, &mut rdp, &mut mi);

    // DMEM 0x080..0x100 must hold M^T[r][c] = M[c][r] = (c << 4) | r
    for r in 0..8usize {
        for c in 0..8usize {
            let got = rsp.read_dmem16((0x80 + r * 16 + c * 2) as u32);
            let want = ((c << 4) | r) as u16;
            assert_eq!(got, want, "transpose mismatch at ({r}, {c})");
        }
    }
}

#[test]
fn rsp_vrcp_and_vrsq_accuracy() {
    let mut rsp = Rsp::new();
    let mut rdram = vec![0u8; 0x1000];
    let mut rdp = Rdp::new();
    let mut mi = Mi::new();

    // 32-bit input 0x0001_0000 (1.0 in s15.16): VRCP -> ~0x0000_8000, VRSQ -> ~0x007F_FFFF
    rsp.vu.vpr[1][0] = 0x0001; // hi
    rsp.vu.vpr[2][0] = 0x0000; // lo

    load_imem(&mut rsp, &[
        cop2_op(0, 1, 0, 3, 0x32), // VRCPH v3[0], v1[0]
        cop2_op(0, 2, 0, 4, 0x31), // VRCPL v4[0], v2[0]
        cop2_op(0, 1, 0, 5, 0x32), // VRCPH v5[0], v1[0] (reads hi of previous VRCPL)
        cop2_op(0, 1, 0, 6, 0x36), // VRSQH v6[0], v1[0]
        cop2_op(0, 2, 0, 7, 0x35), // VRSQL v7[0], v2[0]
        cop2_op(0, 1, 0, 8, 0x36), // VRSQH v8[0], v1[0] (reads hi of previous VRSQL)
        0x0000_000D,
    ]);
    rsp.status = 0;
    rsp.step_cycles(16, &mut rdram, &mut rdp, &mut mi);

    let rcp = ((rsp.vu.vpr[5][0] as u32) << 16) | (rsp.vu.vpr[4][0] as u32);
    let rsq = ((rsp.vu.vpr[8][0] as u32) << 16) | (rsp.vu.vpr[7][0] as u32);
    assert!((rcp as i32 - 0x0000_8000).abs() <= 2, "rcp={rcp:08X}");
    assert!((rsq as i32 - 0x0080_0000).abs() <= 0x80, "rsq={rsq:08X}");
}
