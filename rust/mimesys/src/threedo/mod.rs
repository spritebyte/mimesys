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