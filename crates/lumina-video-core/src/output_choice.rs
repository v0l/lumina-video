#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputChoice {
    Default,
    Named(String),
    Alsa(String),
}

#[cfg(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
))]
pub fn choose(choice: &OutputChoice) {
    match choice {
        OutputChoice::Default => crate::audio_output::prefer_default(),
        OutputChoice::Named(n) => crate::audio_output::prefer_named(n),
        OutputChoice::Alsa(pcm) => crate::audio_output::prefer_alsa(pcm),
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
)))]
pub fn choose(choice: &OutputChoice) {
    tracing::info!(
        "audio output choice {choice:?} kept, this build plays audio through the platform pipeline"
    );
}

#[cfg(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
))]
pub fn silence(on: bool) {
    crate::audio_output::set_null_output(on);
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
)))]
pub fn silence(on: bool) {
    tracing::info!("silent audio {on} kept, this build has no device output to silence");
}
