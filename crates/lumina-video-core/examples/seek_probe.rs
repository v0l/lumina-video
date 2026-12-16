use std::time::{Duration, Instant};

use lumina_video_core::audio_decoder::AudioDecoder;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(url) = args.next() else {
        eprintln!("usage: seek_probe <file or url> [target_seconds]");
        std::process::exit(1);
    };
    let target: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(270.0);
    let target = Duration::from_secs_f64(target);

    let mut decoder = AudioDecoder::new(&url, 48_000).expect("open");
    let mut played = 0usize;
    let began = Instant::now();
    while played < 48_000 && began.elapsed() < Duration::from_secs(30) {
        match decoder.decode_next().expect("decode") {
            Some(samples) => played += samples.data.len(),
            None => break,
        }
    }
    println!("warm: played {played} samples in {:?}", began.elapsed());

    decoder.seek(target).expect("seek");
    let began = Instant::now();
    let mut played = 0usize;
    while played == 0 && began.elapsed() < Duration::from_secs(30) {
        match decoder.decode_next().expect("decode after seek") {
            Some(samples) => {
                println!(
                    "first block after seek to {target:?}: pts={:?} len={}",
                    samples.pts,
                    samples.data.len()
                );
                played += samples.data.len();
            }
            None => {
                println!("no samples after the seek within 30 s");
                std::process::exit(2);
            }
        }
    }
    if played == 0 {
        std::process::exit(2);
    }
}
