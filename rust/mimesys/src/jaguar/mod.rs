pub mod bus;
pub mod jaguar_system;
pub mod op;
pub mod jrisc;
pub mod blitter;
pub mod jerry;

pub use jaguar_system::JaguarSystem;

/// True for a 128 KB Atari Jaguar Boot ROM (`SSP = 0x00000000`, `PC = 0x00E00008`).
pub fn is_bios(data: &[u8], file_lower: &str) -> bool {
    if data.len() != 0x20000 {
        return false;
    }
    let ssp = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
    let pc = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    (ssp == 0 && pc == 0x00E0_0008) || file_lower.contains("jagboot")
}

/// True for a standard Atari Jaguar cartridge ROM (`.j64` / `.jag`):
/// 16/32-bit ROM bus width at `0x400` and even entry point in `0x800000..0xE00000` at `0x404`.
pub fn is_jaguar_rom(data: &[u8]) -> bool {
    if data.len() < 0x1000 || data.len() > 0x600000 {
        return false;
    }
    let width = u32::from_be_bytes([data[0x400], data[0x401], data[0x402], data[0x403]]);
    let entry = u32::from_be_bytes([data[0x404], data[0x405], data[0x406], data[0x407]]);
    matches!(width, 0x0404_0404 | 0x0202_0202 | 0x0404_0000)
        && (0x0080_0000..0x00E0_0000).contains(&entry)
        && (entry & 1) == 0
}
