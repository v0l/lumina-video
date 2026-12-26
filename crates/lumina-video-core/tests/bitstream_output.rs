#![cfg(all(
    feature = "ffmpeg",
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::audio_buffer::AudioBufferPolicy;
use lumina_video_core::audio_passthrough::{
    hdmi_route, BitstreamCodec, BitstreamDevice, BitstreamOutput, BitstreamTracks, Bitstreaming,
    Carrier, Eld, PassthroughRoute, PassthroughSink, SinkError, PREFERS_PCM,
};
use lumina_video_core::audio_policy::{AudioCodec, OutputPreference, TrackDesc};
use lumina_video_core::frame_queue::AudioThread;
use lumina_video_core::media_info::MediaInfoHandle;
use lumina_video_core::player_builder::audio_ability;

const LPCM: [u8; 3] = [0x0f, 0x7f, 0x07];
const AC3: [u8; 3] = [0x15, 0x07, 0x50];
const EAC3: [u8; 3] = [0x57, 0x06, 0x00];
const DTS: [u8; 3] = [0x3d, 0x1e, 0xc0];
const DTS_HD: [u8; 3] = [0x5f, 0x7e, 0x01];
const TRUEHD: [u8; 3] = [0x67, 0x04, 0x00];

fn route(sads: &[[u8; 3]]) -> PassthroughRoute {
    hdmi_route(
        "tv",
        "test",
        &Eld::from_sad_bytes("LG TV", sads.concat()),
    )
}

fn lg_tv() -> PassthroughRoute {
    route(&[LPCM, EAC3, AC3, DTS, DTS_HD, TRUEHD])
}

#[derive(Default)]
struct Seen {
    opened: Vec<Carrier>,
    bytes: usize,
    open: bool,
    sinks: usize,
    refuse_open: bool,
    fail_writes_after: Option<usize>,
}

#[derive(Clone)]
struct Device {
    route: PassthroughRoute,
    seen: Arc<Mutex<Seen>>,
}

struct Sink(Arc<Mutex<Seen>>);

impl PassthroughSink for Sink {
    fn open(&mut self, carrier: Carrier) -> Result<(), SinkError> {
        let mut seen = self.0.lock().unwrap();
        if seen.refuse_open {
            return Err(SinkError::Open("the card is busy".into()));
        }
        seen.opened.push(carrier);
        seen.open = true;
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), SinkError> {
        let mut seen = self.0.lock().unwrap();
        if seen.fail_writes_after.is_some_and(|n| seen.bytes >= n) {
            return Err(SinkError::Write("the cable was pulled".into()));
        }
        seen.bytes += bytes.len();
        Ok(())
    }

    fn close(&mut self) {
        self.0.lock().unwrap().open = false;
    }
}

impl BitstreamDevice for Device {
    fn route(&self) -> PassthroughRoute {
        self.route.clone()
    }

    fn sink(&self) -> Result<Box<dyn PassthroughSink>, SinkError> {
        self.seen.lock().unwrap().sinks += 1;
        Ok(Box::new(Sink(self.seen.clone())))
    }
}

fn device(route: PassthroughRoute) -> Device {
    Device {
        route,
        seen: Arc::default(),
    }
}

fn file(dir: &Path, codecs: &[&str]) -> PathBuf {
    let out = dir.join(format!("{}.mkv", codecs.join("-")));
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    for _ in codecs {
        cmd.args(["-f", "lavfi", "-i", "sine=f=440:r=48000:d=4"]);
    }
    for (i, codec) in codecs.iter().enumerate() {
        cmd.args(["-map", &format!("{i}:a")]);
        cmd.args([&format!("-c:a:{i}"), *codec, &format!("-ac:a:{i}"), "6"]);
    }
    cmd.args(["-strict", "-2"]).arg(&out);
    assert!(cmd.status().unwrap().success(), "ffmpeg could not make {out:?}");
    out
}

struct Playing {
    thread: AudioThread,
    media: MediaInfoHandle,
    seen: Arc<Mutex<Seen>>,
}

fn play(file: &Path, device: Device, preference: OutputPreference) -> Playing {
    lumina_video_core::audio_output::set_null_output(true);
    let media = MediaInfoHandle::default();
    let seen = device.seen.clone();
    let thread = AudioThread::with_passthrough(
        file.to_str().unwrap(),
        None,
        Some(media.clone()),
        Default::default(),
        Some(Bitstreaming {
            output: BitstreamOutput::new(device),
            preference,
        }),
        AudioBufferPolicy::default(),
    )
    .unwrap();
    thread.handle().enable_playback_epoch();
    thread.play();
    Playing {
        thread,
        media,
        seen,
    }
}

fn wait(what: &str, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(8), "no {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Playing {
    fn passing(&self) -> bool {
        !self.thread.handle().volume_applies()
    }

    fn wait_passing(&self) {
        wait("bitstream", || {
            self.passing() && self.seen.lock().unwrap().bytes > 0
        });
    }

    fn wait_pcm(&self) {
        wait("PCM", || !self.passing() && !self.refusal().is_empty());
        let from = self.thread.handle().position();
        wait("PCM clock", || {
            self.thread.handle().position() > from + Duration::from_millis(100)
        });
    }

    fn refusal(&self) -> String {
        self.thread
            .handle()
            .status()
            .bitstream_refusal
            .unwrap_or_default()
    }
}

#[test]
fn a_listed_format_goes_out_as_a_bitstream_and_is_reported() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("bs-listed");
    let cases = [
        ("ac3", AudioCodec::Ac3, 48_000),
        ("eac3", AudioCodec::Eac3, 192_000),
        ("truehd", AudioCodec::TrueHd, 192_000),
    ];
    for (codec, name, carrier) in cases {
        let playing = play(
            &file(&dir, &[codec]),
            device(lg_tv()),
            OutputPreference::PreferPassthrough,
        );
        playing.wait_passing();
        wait("clock", || {
            playing.thread.handle().position() >= Duration::from_millis(200)
        });
        let out = playing.media.audio_out().expect("audio out");
        assert!(out.passthrough, "{codec}");
        assert_eq!(out.codec, name.display());
        assert_eq!(out.sample_rate, Some(carrier), "{codec}");
        assert_eq!(playing.refusal(), "");
        let seen = playing.seen.clone();
        drop(playing);
        assert!(!seen.lock().unwrap().open, "{codec}: the sink stayed open");
    }
}

#[test]
fn a_format_the_sink_does_not_list_plays_as_pcm_with_the_reason() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("bs-unlisted");
    let playing = play(
        &file(&dir, &["ac3"]),
        device(route(&[LPCM, TRUEHD])),
        OutputPreference::PreferPassthrough,
    );
    playing.wait_pcm();
    assert!(
        playing.refusal().contains("does not list Dolby Digital"),
        "{}",
        playing.refusal()
    );
    assert_eq!(playing.seen.lock().unwrap().sinks, 0);
}

#[test]
fn a_pcm_preference_never_touches_the_bitstream_device() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("bs-pcm-pref");
    let playing = play(
        &file(&dir, &["ac3"]),
        device(lg_tv()),
        OutputPreference::PreferPcm,
    );
    playing.wait_pcm();
    assert_eq!(playing.refusal(), PREFERS_PCM);
    assert_eq!(playing.seen.lock().unwrap().sinks, 0);
}

#[test]
fn a_sink_that_will_not_open_plays_as_pcm_with_its_error() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("bs-busy");
    let tv = device(lg_tv());
    tv.seen.lock().unwrap().refuse_open = true;
    let playing = play(
        &file(&dir, &["ac3"]),
        tv,
        OutputPreference::PreferPassthrough,
    );
    playing.wait_pcm();
    assert!(
        playing.refusal().contains("the card is busy"),
        "{}",
        playing.refusal()
    );
}

#[test]
fn a_sink_that_fails_while_playing_hands_over_to_pcm() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("bs-pulled");
    let tv = device(lg_tv());
    tv.seen.lock().unwrap().fail_writes_after = Some(100_000);
    let playing = play(
        &file(&dir, &["ac3"]),
        tv,
        OutputPreference::PreferPassthrough,
    );
    playing.wait_pcm();
    assert!(
        playing.refusal().contains("the cable was pulled"),
        "{}",
        playing.refusal()
    );
    assert!(!playing.seen.lock().unwrap().open);
}

#[test]
fn the_bitstream_comes_back_after_a_pcm_track_or_speed() {
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("bs-return");
    let playing = play(
        &file(&dir, &["ac3", "aac"]),
        device(lg_tv()),
        OutputPreference::PreferPassthrough,
    );
    playing.wait_passing();

    playing.thread.select_audio(1);
    wait("PCM track", || {
        !playing.passing() && playing.media.snapshot().selected_audio == Some(1)
    });
    assert!(
        playing.refusal().contains("not a bitstream"),
        "{}",
        playing.refusal()
    );
    playing.thread.select_audio(0);
    wait("bitstream track", || playing.passing());
    assert_eq!(playing.refusal(), "");

    playing.thread.set_speed(1.5);
    wait("PCM speed", || !playing.passing());
    playing.thread.set_speed(1.0);
    wait("bitstream speed", || playing.passing());
}

#[test]
fn the_drawing_players_ability_follows_the_bitstream_device_it_is_given() {
    lumina_video_core::audio_output::set_null_output(true);
    let listed = BitstreamOutput::new(device(route(&[LPCM, TRUEHD])));
    let without = audio_ability(None, None, None).unwrap();
    let with = audio_ability(None, None, Some(&listed)).unwrap();
    let yes = |ability: &lumina_video_core::audio_outlook::AudioAbility| -> Vec<AudioCodec> {
        ability
            .bitstreams(OutputPreference::PreferPassthrough)
            .into_iter()
            .filter(|v| v.refusal.is_none())
            .map(|v| v.codec)
            .collect()
    };
    assert_eq!(yes(&with), vec![AudioCodec::TrueHd]);
    assert!(yes(&without).is_empty());
}

#[test]
fn every_bitstream_codec_has_a_yes_or_a_reason_on_every_sink_and_preference() {
    let listed = [AC3, EAC3, DTS, DTS_HD, TRUEHD];
    let formats = [
        (AudioCodec::Ac3, 0),
        (AudioCodec::Eac3, 1),
        (AudioCodec::Dts, 2),
        (AudioCodec::DtsHd, 3),
        (AudioCodec::TrueHd, 4),
    ];
    let mut passed = 0;
    for mask in 0u32..(1 << listed.len()) {
        let mut sads = vec![LPCM];
        sads.extend(
            listed
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, sad)| *sad),
        );
        for preference in OutputPreference::ALL {
            for pcm_channels in [2, 8] {
                let tracks: Vec<(TrackDesc, u32)> = formats
                    .iter()
                    .map(|(codec, i)| {
                        let track = TrackDesc {
                            index: *i,
                            codec: *codec,
                            channels: 6,
                            language: None,
                            default: true,
                            object_audio: false,
                            description: false,
                        };
                        (track, 48_000)
                    })
                    .collect();
                let plan =
                    BitstreamTracks::plan(&route(&sads), preference, pcm_channels, &tracks, 0);
                for ((codec, i), verdict) in formats.iter().zip(&plan.tracks) {
                    let takes = mask & (1 << i) != 0;
                    match verdict {
                        Ok(()) => {
                            assert!(takes, "{codec:?} {mask:b} {preference:?}");
                            passed += 1;
                        }
                        Err(why) => assert!(!why.is_empty()),
                    }
                    if takes && preference == OutputPreference::PreferPassthrough {
                        assert_eq!(*verdict, Ok(()), "{codec:?} {mask:b} {pcm_channels}");
                    }
                    if !takes {
                        assert!(verdict.is_err(), "{codec:?} {mask:b}");
                    }
                }
            }
        }
    }
    assert!(passed > 0);
    assert!(BitstreamCodec::TrueHd.needs_hbr());
}
