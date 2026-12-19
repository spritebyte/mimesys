//! RDP 1-cycle / 2-cycle Color Combiner, Blender, and 14-bit floating-point Z-buffer codec.

use super::tmem::Rgba;

#[derive(Clone, Copy)]
pub struct CombineInputs {
    pub tex0: Rgba,
    pub tex1: Rgba,
    pub prim: Rgba,
    pub shade: Rgba,
    pub env: Rgba,
    pub prim_lod_frac: u8,
    pub lod_frac: u8,
    pub noise: u8,
}

#[inline]
fn cc_rgb_a(sel: u8, combined: Rgba, inp: &CombineInputs) -> (i32, i32, i32) {
    match sel {
        0 => (combined.r as i32, combined.g as i32, combined.b as i32),
        1 => (inp.tex0.r as i32, inp.tex0.g as i32, inp.tex0.b as i32),
        2 => (inp.tex1.r as i32, inp.tex1.g as i32, inp.tex1.b as i32),
        3 => (inp.prim.r as i32, inp.prim.g as i32, inp.prim.b as i32),
        4 => (inp.shade.r as i32, inp.shade.g as i32, inp.shade.b as i32),
        5 => (inp.env.r as i32, inp.env.g as i32, inp.env.b as i32),
        6 => (255, 255, 255),
        7 => (inp.noise as i32, inp.noise as i32, inp.noise as i32),
        _ => (0, 0, 0),
    }
}

#[inline]
fn cc_rgb_b(sel: u8, combined: Rgba, inp: &CombineInputs) -> (i32, i32, i32) {
    match sel {
        0 => (combined.r as i32, combined.g as i32, combined.b as i32),
        1 => (inp.tex0.r as i32, inp.tex0.g as i32, inp.tex0.b as i32),
        2 => (inp.tex1.r as i32, inp.tex1.g as i32, inp.tex1.b as i32),
        3 => (inp.prim.r as i32, inp.prim.g as i32, inp.prim.b as i32),
        4 => (inp.shade.r as i32, inp.shade.g as i32, inp.shade.b as i32),
        5 => (inp.env.r as i32, inp.env.g as i32, inp.env.b as i32),
        _ => (0, 0, 0),
    }
}

#[inline]
fn cc_rgb_c(sel: u8, combined: Rgba, inp: &CombineInputs) -> (i32, i32, i32) {
    match sel {
        0 => (combined.r as i32, combined.g as i32, combined.b as i32),
        1 => (inp.tex0.r as i32, inp.tex0.g as i32, inp.tex0.b as i32),
        2 => (inp.tex1.r as i32, inp.tex1.g as i32, inp.tex1.b as i32),
        3 => (inp.prim.r as i32, inp.prim.g as i32, inp.prim.b as i32),
        4 => (inp.shade.r as i32, inp.shade.g as i32, inp.shade.b as i32),
        5 => (inp.env.r as i32, inp.env.g as i32, inp.env.b as i32),
        7 => (combined.a as i32, combined.a as i32, combined.a as i32),
        8 => (inp.tex0.a as i32, inp.tex0.a as i32, inp.tex0.a as i32),
        9 => (inp.tex1.a as i32, inp.tex1.a as i32, inp.tex1.a as i32),
        10 => (inp.prim.a as i32, inp.prim.a as i32, inp.prim.a as i32),
        11 => (inp.shade.a as i32, inp.shade.a as i32, inp.shade.a as i32),
        12 => (inp.env.a as i32, inp.env.a as i32, inp.env.a as i32),
        13 => (inp.lod_frac as i32, inp.lod_frac as i32, inp.lod_frac as i32),
        14 => (inp.prim_lod_frac as i32, inp.prim_lod_frac as i32, inp.prim_lod_frac as i32),
        _ => (0, 0, 0),
    }
}

#[inline]
fn cc_rgb_d(sel: u8, combined: Rgba, inp: &CombineInputs) -> (i32, i32, i32) {
    match sel {
        0 => (combined.r as i32, combined.g as i32, combined.b as i32),
        1 => (inp.tex0.r as i32, inp.tex0.g as i32, inp.tex0.b as i32),
        2 => (inp.tex1.r as i32, inp.tex1.g as i32, inp.tex1.b as i32),
        3 => (inp.prim.r as i32, inp.prim.g as i32, inp.prim.b as i32),
        4 => (inp.shade.r as i32, inp.shade.g as i32, inp.shade.b as i32),
        5 => (inp.env.r as i32, inp.env.g as i32, inp.env.b as i32),
        6 => (255, 255, 255),
        _ => (0, 0, 0),
    }
}

#[inline]
fn cc_alpha_abd(sel: u8, combined: Rgba, inp: &CombineInputs) -> i32 {
    match sel {
        0 => combined.a as i32,
        1 => inp.tex0.a as i32,
        2 => inp.tex1.a as i32,
        3 => inp.prim.a as i32,
        4 => inp.shade.a as i32,
        5 => inp.env.a as i32,
        6 => 255,
        _ => 0,
    }
}

#[inline]
fn cc_alpha_c(sel: u8, inp: &CombineInputs) -> i32 {
    match sel {
        0 => inp.lod_frac as i32,
        1 => inp.tex0.a as i32,
        2 => inp.tex1.a as i32,
        3 => inp.prim.a as i32,
        4 => inp.shade.a as i32,
        5 => inp.env.a as i32,
        6 => inp.prim_lod_frac as i32,
        _ => 0,
    }
}

#[inline]
fn eval_cc_cycle(
    a_rgb: u8,
    b_rgb: u8,
    c_rgb: u8,
    d_rgb: u8,
    a_a: u8,
    b_a: u8,
    c_a: u8,
    d_a: u8,
    combined: Rgba,
    inp: &CombineInputs,
) -> Rgba {
    let (ar, ag, ab) = cc_rgb_a(a_rgb, combined, inp);
    let (br, bg, bb) = cc_rgb_b(b_rgb, combined, inp);
    let (cr, cg, cb) = cc_rgb_c(c_rgb, combined, inp);
    let (dr, dg, db) = cc_rgb_d(d_rgb, combined, inp);

    let r = ((((ar - br) * cr + 128) >> 8) + dr).clamp(0, 255) as u8;
    let g = ((((ag - bg) * cg + 128) >> 8) + dg).clamp(0, 255) as u8;
    let b = ((((ab - bb) * cb + 128) >> 8) + db).clamp(0, 255) as u8;

    let aa = cc_alpha_abd(a_a, combined, inp);
    let ba = cc_alpha_abd(b_a, combined, inp);
    let ca = cc_alpha_c(c_a, inp);
    let da = cc_alpha_abd(d_a, combined, inp);
    let a = ((((aa - ba) * ca + 128) >> 8) + da).clamp(0, 255) as u8;

    Rgba::new(r, g, b, a)
}

/// Evaluate 1-cycle (`two_cycle == false`, uses cycle-1 fields per RDP hardware)
/// or 2-cycle (`two_cycle == true`) Color Combiner.
#[inline]
pub fn combine_color(mode: u64, two_cycle: bool, inp: &CombineInputs) -> Rgba {
    let a_rgb0 = ((mode >> 52) & 0xF) as u8;
    let c_rgb0 = ((mode >> 47) & 0x1F) as u8;
    let a_a0 = ((mode >> 44) & 0x7) as u8;
    let c_a0 = ((mode >> 41) & 0x7) as u8;
    let a_rgb1 = ((mode >> 37) & 0xF) as u8;
    let c_rgb1 = ((mode >> 32) & 0x1F) as u8;
    let b_rgb0 = ((mode >> 28) & 0xF) as u8;
    let b_rgb1 = ((mode >> 24) & 0xF) as u8;
    let a_a1 = ((mode >> 21) & 0x7) as u8;
    let c_a1 = ((mode >> 18) & 0x7) as u8;
    let d_rgb0 = ((mode >> 15) & 0x7) as u8;
    let b_a0 = ((mode >> 12) & 0x7) as u8;
    let d_a0 = ((mode >> 9) & 0x7) as u8;
    let d_rgb1 = ((mode >> 6) & 0x7) as u8;
    let b_a1 = ((mode >> 3) & 0x7) as u8;
    let d_a1 = (mode & 0x7) as u8;

    if !two_cycle {
        eval_cc_cycle(a_rgb1, b_rgb1, c_rgb1, d_rgb1, a_a1, b_a1, c_a1, d_a1, Rgba::ZERO, inp)
    } else {
        let c0 = eval_cc_cycle(a_rgb0, b_rgb0, c_rgb0, d_rgb0, a_a0, b_a0, c_a0, d_a0, Rgba::ZERO, inp);
        let inp1 = CombineInputs {
            tex0: inp.tex1,
            tex1: inp.tex0,
            ..*inp
        };
        eval_cc_cycle(a_rgb1, b_rgb1, c_rgb1, d_rgb1, a_a1, b_a1, c_a1, d_a1, c0, &inp1)
    }
}

#[inline]
fn eval_blend_cycle(
    m1a: u8,
    m1b: u8,
    m2a: u8,
    m2b: u8,
    inp: Rgba,
    mem: Rgba,
    blend_c: Rgba,
    fog_c: Rgba,
    shade_a: u8,
    pixel_a: u8,
) -> Rgba {
    let pick_rgb = |sel: u8| -> (i32, i32, i32) {
        match sel {
            0 => (inp.r as i32, inp.g as i32, inp.b as i32),
            1 => (mem.r as i32, mem.g as i32, mem.b as i32),
            2 => (blend_c.r as i32, blend_c.g as i32, blend_c.b as i32),
            _ => (fog_c.r as i32, fog_c.g as i32, fog_c.b as i32),
        }
    };
    let (pr, pg, pb) = pick_rgb(m1a);
    let (mr, mg, mb) = pick_rgb(m2a);
    let a = match m1b {
        0 => pixel_a as i32,
        1 => fog_c.a as i32,
        2 => shade_a as i32,
        _ => 0,
    };
    let b1 = match m2b {
        0 => 256 - a,
        1 => (mem.a as i32) + 1,
        2 => 256,
        _ => 0,
    };
    Rgba::new(
        ((pr * a + mr * b1) >> 8).clamp(0, 255) as u8,
        ((pg * a + mg * b1) >> 8).clamp(0, 255) as u8,
        ((pb * a + mb * b1) >> 8).clamp(0, 255) as u8,
        inp.a,
    )
}

/// Evaluate the RDP Blender (2-cycle fog/pass-through + `force_blend` translucency).
#[inline]
pub fn blend_pixel(
    other_modes: u64,
    two_cycle: bool,
    comb: Rgba,
    mem: Rgba,
    blend_c: Rgba,
    fog_c: Rgba,
    shade_a: u8,
) -> Rgba {
    let force_blend = (other_modes & (1 << 14)) != 0;
    let m1a_0 = ((other_modes >> 30) & 3) as u8;
    let m1a_1 = ((other_modes >> 28) & 3) as u8;
    let m1b_0 = ((other_modes >> 26) & 3) as u8;
    let m1b_1 = ((other_modes >> 24) & 3) as u8;
    let m2a_0 = ((other_modes >> 22) & 3) as u8;
    let m2a_1 = ((other_modes >> 20) & 3) as u8;
    let m2b_0 = ((other_modes >> 18) & 3) as u8;
    let m2b_1 = ((other_modes >> 16) & 3) as u8;

    let mut cur = comb;
    if two_cycle {
        let is_pass = (m1a_0 == 0 && m1b_0 == 3 && m2a_0 == 0 && (m2b_0 == 2 || m2b_0 == 3));
        let uses_mem = m1a_0 == 1 || m2a_0 == 1;
        if !is_pass && (!uses_mem || force_blend) {
            cur = eval_blend_cycle(m1a_0, m1b_0, m2a_0, m2b_0, cur, mem, blend_c, fog_c, shade_a, comb.a);
        }
        if force_blend {
            cur = eval_blend_cycle(m1a_1, m1b_1, m2a_1, m2b_1, cur, mem, blend_c, fog_c, shade_a, comb.a);
        }
    } else if force_blend {
        cur = eval_blend_cycle(m1a_0, m1b_0, m2a_0, m2b_0, cur, mem, blend_c, fog_c, shade_a, comb.a);
    }
    cur
}


/// Encode an 18-bit unsigned Z value (`0..=0x3_FFFF`) into N64's 14-bit floating-point Z
/// stored in bits 15..2 of the 16-bit RDRAM depth buffer.
#[inline]
pub fn encode_z16(z18: u32) -> u16 {
    let z = z18.min(0x3_FFFF);
    let enc = if z < 0x2_0000 {
        (0 << 11) | (z >> 6)
    } else if z < 0x3_0000 {
        (1 << 11) | ((z - 0x2_0000) >> 5)
    } else if z < 0x3_8000 {
        (2 << 11) | ((z - 0x3_0000) >> 4)
    } else if z < 0x3_C000 {
        (3 << 11) | ((z - 0x3_8000) >> 3)
    } else if z < 0x3_E000 {
        (4 << 11) | ((z - 0x3_C000) >> 2)
    } else if z < 0x3_F000 {
        (5 << 11) | ((z - 0x3_E000) >> 1)
    } else if z < 0x3_F800 {
        (6 << 11) | (z - 0x3_F000)
    } else {
        (7 << 11) | (z - 0x3_F800)
    };
    ((enc & 0x3FFF) as u16) << 2
}

/// Decode N64's 14-bit floating-point Z (bits 15..2) back to linear 18-bit Z and its quantization step.
#[inline]
pub fn decode_z16(raw: u16) -> (u32, u32) {
    let enc = (raw >> 2) as u32;
    let exp = ((enc >> 11) & 7) as usize;
    let mant = enc & 0x7FF;
    const BASE: [u32; 8] = [
        0x0_0000, 0x2_0000, 0x3_0000, 0x3_8000,
        0x3_C000, 0x3_E000, 0x3_F000, 0x3_F800,
    ];
    const SHIFT: [u32; 8] = [6, 5, 4, 3, 2, 1, 0, 0];
    let sh = SHIFT[exp];
    (BASE[exp] + (mant << sh), 1u32 << sh)
}
