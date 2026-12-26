#[cfg(all(target_os = "linux", feature = "alsa"))]
mod alsa;
#[cfg(all(target_os = "linux", feature = "alsa"))]
mod output;
#[cfg(all(target_os = "linux", feature = "alsa"))]
mod reserve;
#[cfg(all(target_os = "windows", feature = "wasapi"))]
mod wasapi;
mod wave_format;

#[cfg(all(target_os = "linux", feature = "alsa"))]
pub use alsa::{iec958_device_name, AlsaPassthroughSink};
#[cfg(all(target_os = "linux", feature = "alsa"))]
pub use output::{
    choose_output, default_output, read_hdmi_ports, AlsaBitstream, DefaultOutput, HdmiPort,
    HeldTarget, Target,
};
#[cfg(all(target_os = "linux", feature = "alsa"))]
pub use reserve::CardReservation;
#[cfg(all(target_os = "windows", feature = "wasapi"))]
pub use wasapi::{wasapi_caps, WasapiPassthroughSink};
pub use wave_format::{iec61937_wave_format, Iec61937WaveFormat};
