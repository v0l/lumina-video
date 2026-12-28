#![cfg(all(
    feature = "ffmpeg",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lumina_video_core::media_backend::default_providers;
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::video::VideoDecoderBackend;

const SEGMENTS: usize = 60;
const WINDOW: usize = 12;
const PUBLISH_EVERY: Duration = Duration::from_millis(500);
const FRAME: Duration = Duration::from_millis(40);
const SLOW_LINK_BYTES_PER_SECOND: usize = 60_000;

#[derive(Clone, Copy, Debug)]
enum Segments {
    MpegTs,
    FragmentedMp4,
}

impl Segments {
    const ALL: [Segments; 2] = [Segments::MpegTs, Segments::FragmentedMp4];

    fn muxer(self) -> (&'static str, &'static str) {
        match self {
            Segments::MpegTs => ("mpegts", "ts"),
            Segments::FragmentedMp4 => ("fmp4", "m4s"),
        }
    }
}

fn build_variants(dir: &Path, kind: Segments) -> bool {
    let (segment_type, extension) = kind.muxer();
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!("testsrc2=s=640x360:r=25:d={SEGMENTS}"))
        .args([
            "-filter_complex",
            "[0:v]split=3[a][b][c];[b]scale=480:270[mid];[c]scale=320:180[small]",
        ])
        .args(["-map", "[a]", "-map", "[mid]", "-map", "[small]"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-bf", "0"])
        .args(["-pix_fmt", "yuv420p", "-g", "25", "-sc_threshold", "0"])
        .args(["-x264-params", "nal-hrd=cbr"])
        .args(["-b:v:0", "1200k", "-maxrate:v:0", "1200k"])
        .args(["-bufsize:v:0", "600k"])
        .args(["-b:v:1", "600k", "-maxrate:v:1", "600k"])
        .args(["-bufsize:v:1", "300k"])
        .args(["-b:v:2", "200k", "-maxrate:v:2", "200k"])
        .args(["-bufsize:v:2", "100k"])
        .args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"])
        .args(["-hls_segment_type", segment_type])
        .args(["-hls_fmp4_init_filename", "init_%v.mp4"])
        .args(["-master_pl_name", "master.m3u8"])
        .args(["-var_stream_map", "v:0 v:1 v:2"])
        .arg("-hls_segment_filename")
        .arg(format!("s_%v_%d.{extension}"))
        .arg("v_%v.m3u8")
        .current_dir(dir)
        .status()
        .is_ok_and(|s| s.success())
}

fn publish(dir: &Path, kind: Segments, first: usize) {
    let (_, extension) = kind.muxer();
    for variant in 0..3 {
        let mut body = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
        );
        if matches!(kind, Segments::FragmentedMp4) {
            body.push_str(&format!("#EXT-X-MAP:URI=\"init_{variant}.mp4\"\n"));
        }
        for n in first..(first + WINDOW).min(SEGMENTS) {
            body.push_str(&format!("#EXTINF:1.0,\ns_{variant}_{n}.{extension}\n"));
        }
        if first + WINDOW >= SEGMENTS {
            body.push_str("#EXT-X-ENDLIST\n");
        }
        let fresh = dir.join(format!("v_{variant}.new"));
        std::fs::write(&fresh, body).unwrap();
        std::fs::rename(&fresh, dir.join(format!("v_{variant}.m3u8"))).unwrap();
    }
}

struct Live {
    url: String,
    rate: Arc<AtomicUsize>,
    on_air: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn live(kind: Segments) -> Option<Live> {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return None;
    }
    let dir: PathBuf = common::scratch_dir(&format!("live-switch-{kind:?}"));
    if !build_variants(&dir, kind) {
        common::fixture_failed("ffmpeg cannot build the live variants");
        return None;
    }
    publish(&dir, kind, 0);
    let stop = Arc::new(AtomicBool::new(false));
    let on_air = Arc::new(AtomicBool::new(false));
    let rate = Arc::new(AtomicUsize::new(0));
    let port = common::serve_with_rate(dir.clone(), Arc::clone(&stop), Arc::clone(&rate));
    let stopped = Arc::clone(&stop);
    let started = Arc::clone(&on_air);
    std::thread::spawn(move || {
        while !started.load(Ordering::Relaxed) && !stopped.load(Ordering::Relaxed) {
            std::thread::sleep(FRAME);
        }
        for first in 1..=SEGMENTS - WINDOW {
            std::thread::sleep(PUBLISH_EVERY);
            if stopped.load(Ordering::Relaxed) {
                return;
            }
            publish(&dir, kind, first);
        }
    });
    Some(Live {
        url: format!("http://127.0.0.1:{port}/master.m3u8"),
        rate,
        on_air,
        stop,
    })
}

struct Viewer {
    decoder: MediaVideoDecoder,
    last: Option<Duration>,
    largest_gap: (Duration, Duration, u32),
}

impl Viewer {
    fn until_height(&mut self, height: u32, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.decoder.metadata().height != height {
            assert!(
                Instant::now() < deadline,
                "{what} never happened, the picture is still {} lines at {:?}: {:?}",
                self.decoder.metadata().height,
                self.last,
                self.decoder.media_info().unwrap().variant_switches()
            );
            let Some(frame) = self.decoder.decode_next().unwrap() else {
                assert!(
                    !self.decoder.is_eof(),
                    "the stream ended before {what}: {:?}",
                    self.decoder.media_info().unwrap().variant_switches()
                );
                continue;
            };
            if let Some(last) = self.last {
                assert!(
                    frame.pts > last,
                    "went back from {last:?} to {:?}",
                    frame.pts
                );
                let height = self.decoder.metadata().height;
                self.largest_gap = self.largest_gap.max((frame.pts - last, last, height));
            }
            self.last = Some(frame.pts);
        }
    }
}

fn a_live_stream_follows_the_bandwidth(kind: Segments) {
    let Some(live) = live(kind) else { return };
    let decoder =
        MediaVideoDecoder::open(&live.url, Arc::new(default_providers().unwrap())).expect("open");
    live.on_air.store(true, Ordering::Relaxed);
    let mut viewer = Viewer {
        decoder,
        last: None,
        largest_gap: Default::default(),
    };
    assert_eq!(viewer.decoder.metadata().height, 180);
    viewer.until_height(270, "the first step up");
    viewer.until_height(360, "the second step up");
    live.rate
        .store(SLOW_LINK_BYTES_PER_SECOND, Ordering::Relaxed);
    viewer.until_height(180, "the step down on a slow link");
    live.rate.store(0, Ordering::Relaxed);
    viewer.until_height(270, "the climb back on a fast link");
    let switches = viewer.decoder.media_info().unwrap().variant_switches();
    assert_eq!(switches.refused, 0, "{switches:?}");
    let (gap, after, height) = viewer.largest_gap;
    assert!(
        gap <= FRAME * 3 / 2,
        "{gap:?} of picture went missing after {after:?}, before a {height} line picture: {switches:?}"
    );
}

#[test]
fn a_live_mpegts_stream_follows_the_bandwidth_without_losing_a_frame() {
    a_live_stream_follows_the_bandwidth(Segments::ALL[0]);
}

#[test]
fn a_live_fragmented_mp4_stream_follows_the_bandwidth_without_losing_a_frame() {
    a_live_stream_follows_the_bandwidth(Segments::ALL[1]);
}
