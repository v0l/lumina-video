#![cfg(all(target_os = "linux", feature = "hwmedia", feature = "ffmpeg"))]

use lumina_video_core::probe::{frame_ability, ProbeOptions};

const VIDEO_DRIVERS: [&str; 4] = ["libcuda", "libnvcuvid", "libva.so", "_drv_video"];

fn loaded_video_drivers() -> Vec<String> {
    std::fs::read_to_string("/proc/self/maps")
        .unwrap()
        .lines()
        .filter_map(|line| line.split_whitespace().nth(5))
        .filter(|path| VIDEO_DRIVERS.iter().any(|name| path.contains(name)))
        .map(str::to_string)
        .collect()
}

#[test]
fn reading_the_sound_output_starts_no_video_driver() {
    let before = loaded_video_drivers();
    frame_ability(&ProbeOptions::default()).unwrap();
    assert_eq!(loaded_video_drivers(), before);
}
