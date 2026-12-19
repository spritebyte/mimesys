pub mod bus;
pub mod mi;
pub mod n64_system;
pub mod pi;
pub mod pif;
pub mod vi;
pub mod save;
pub mod rsp;
pub mod rdp;
pub mod ai;

pub use n64_system::N64System;

/// Detect and normalize `.z64` (big-endian), `.v64` (16-bit byte-swapped),
/// or `.n64` (32-bit little-endian) N64 ROMs into big-endian `.z64` order.
pub fn normalize_rom(raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.len() < 0x1000 {
        return Err("N64 ROM is too small (< 4 KB)".into());
    }
    let magic = [raw[0], raw[1], raw[2], raw[3]];
    let mut out = raw.to_vec();
    match magic {
        [0x80, 0x37, 0x12, 0x40] => {} // .z64 (big-endian)
        [0x37, 0x80, 0x40, 0x12] => {
            // .v64 (byte-swapped 16-bit)
            for chunk in out.chunks_exact_mut(2) {
                chunk.swap(0, 1);
            }
        }
        [0x40, 0x12, 0x37, 0x80] => {
            // .n64 (little-endian 32-bit)
            for chunk in out.chunks_exact_mut(4) {
                chunk.reverse();
            }
        }
        _ => return Err(format!("unrecognized N64 ROM magic {:02X?}", magic)),
    }
    Ok(out)
}

pub fn is_n64_rom(raw: &[u8]) -> bool {
    if raw.len() < 0x1000 {
        return false;
    }
    matches!(
        [raw[0], raw[1], raw[2], raw[3]],
        [0x80, 0x37, 0x12, 0x40] | [0x37, 0x80, 0x40, 0x12] | [0x40, 0x12, 0x37, 0x80]
    )
}
