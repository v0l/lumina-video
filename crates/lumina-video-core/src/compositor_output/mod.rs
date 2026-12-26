#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::read_outputs;

#[cfg(not(target_os = "linux"))]
pub fn read_outputs() -> Result<Vec<crate::display_probe::OutputNow>, String> {
    Err("the compositor outputs are read over wayland, only on linux".into())
}
