pub mod clio;
pub mod madam;
pub mod threedo_bus;
pub mod threedo_system;
pub mod xbus;

pub use threedo_system::ThreeDoSystem;
pub use threedo_bus::BIOS_SIZE;

pub fn is_bios(data: &[u8], file: &str) -> bool {
    let f = file.to_ascii_lowercase();
    data.len() == BIOS_SIZE && (f.starts_with("panafz") || f.contains("3do"))
}

pub fn open_disc(data: &[u8]) -> Result<String, String> {
    let path = crate::segacd::disc_path(data).ok_or("not a disc path")?;
    let mut disc = crate::common::disc::Disc::open(&path)?;
//    let mut sec0 = [0u8; 2048];
    let sec0 = disc.read_data(0).ok_or("can't read sector 0")?;

    let is_opera = sec0[0] == 0x01
        && sec0[1..6] == [0x5A; 5]
        && sec0[6] == 0x01
        && u32::from_be_bytes([sec0[0x4C], sec0[0x4D], sec0[0x4E], sec0[0x4F]]) == 2048;

    if !is_opera {
        return Err("missing 3DO OperaFS header".into());
    }

    let id = &sec0[0x28..0x48];
    let end = id.iter().position(|&b| b == 0).unwrap_or(id.len());
    let title = String::from_utf8_lossy(&id[..end]).trim().to_string();
    Ok(title)
}