#![cfg(all(
    target_os = "linux",
    feature = "ffmpeg",
    feature = "device-audio",
    any(feature = "hwmedia", feature = "tv-pipeline")
))]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hwmedia::fake::{FakeBackend, Script};
use hwmedia::{
    Capabilities, ClockOwner, Codec, CodecCaps, Direction, Implementation, Media, OutputModes,
    PresentCaps, PresentTarget, PresentTargetKind,
};
use lumina_video_core::audio::{AudioHandle, AudioSamples};
use lumina_video_core::media_backend::{
    AudioDecode, AudioDecoderProvider, AudioOutput, ContainerInfo, Demuxer, DemuxerProvider,
    MediaError, NativeHandle, Packet, PacketPayload, Receive, StreamInfo, StreamKind,
};
use lumina_video_core::packet_audio::PacketAudio;
use lumina_video_core::player_api::{Aspect, PlayerEvent};
use lumina_video_core::presented::{video_rect, FeedMode, PresentedPlayer, VideoPlane, VideoRect};

fn tv_caps(hevc: bool) -> Capabilities {
    let mut caps = Capabilities::empty("fake tv");
    let layer = PresentCaps {
        targets: vec![PresentTargetKind::Layer],
        clocks: vec![ClockOwner::Platform],
    };
    let mut codecs = vec![Codec::H264];
    if hevc {
        codecs.push(Codec::Hevc);
    }
    for codec in codecs {
        let mut v = CodecCaps::new(
            Media::Video,
            Direction::Decode,
            codec,
            Implementation::Hardware,
        );
        v.max_width = 3840;
        v.max_height = 2160;
        v.max_instances = 2;
        v.output = OutputModes::present_only(layer.clone());
        caps.entries.push(v);
    }
    caps
}

fn stream(index: usize, kind: StreamKind, codec: &str) -> StreamInfo {
    StreamInfo {
        index,
        kind,
        codec: codec.into(),
        extradata: Vec::new(),
        native: NativeHandle::default(),
        profile: None,
        bit_depth: Some(8),
        language: Some("eng".into()),
        title: None,
        default: true,
        forced: false,
        hearing_impaired: false,
        bitmap_subtitle: false,
        width: 1920,
        height: 1080,
        frame_rate: Some(25.0),
        pixel_aspect_ratio: None,
        channels: 2,
        sample_rate: 48_000,
        bit_rate: 0,
        time_base: (1, 1_000_000),
        start_time: Some(Duration::ZERO),
    }
}

fn media(codec: &str, audio_codec: &str) -> ContainerInfo {
    ContainerInfo {
        duration: Some(Duration::from_secs(600)),
        streams: vec![
            stream(0, StreamKind::Video, codec),
            stream(1, StreamKind::Audio, audio_codec),
        ],
        chapters: Vec::new(),
        programs: Vec::new(),
    }
}

struct Bytes(Vec<u8>);

impl PacketPayload for Bytes {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

fn packet(stream: usize, pts_us: i64, key: bool) -> Packet {
    Packet {
        stream,
        pts: Some(pts_us),
        dts: Some(pts_us),
        duration: 40_000,
        keyframe: key,
        payload: Box::new(Bytes(vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }, 0])),
    }
}

fn packets_from(start: Duration, count: usize) -> Vec<(usize, i64, bool)> {
    let base = start.as_micros() as i64;
    let mut out = Vec::new();
    for i in 0..count {
        let pts = base + i as i64 * 40_000;
        out.push((0, pts, i % 5 == 0));
        out.push((1, pts, true));
    }
    out
}

const SHORT_SOURCE_PACKETS: usize = 1_000;

fn packets_after_a_seek(count: usize) -> usize {
    if count > SHORT_SOURCE_PACKETS {
        count
    } else {
        count.min(10)
    }
}

struct FakeDemux {
    info: ContainerInfo,
    opened: std::time::Instant,
    audio: Vec<usize>,
    pending: std::collections::VecDeque<(usize, i64, bool)>,
    packets: Vec<(usize, i64, bool)>,
    at: usize,
    seeks: Arc<Mutex<Vec<Duration>>>,
    count: usize,
    slow: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Demuxer for FakeDemux {
    fn info(&self) -> &ContainerInfo {
        &self.info
    }
    fn read(&mut self) -> Result<Option<Packet>, MediaError> {
        if let Some((s, pts, key)) = self.pending.pop_front() {
            return Ok(Some(packet(s, pts, key)));
        }
        let held = self
            .slow
            .as_ref()
            .filter(|h| h.load(std::sync::atomic::Ordering::SeqCst));
        if let (true, Some(hold)) = (self.at >= self.packets.len(), held) {
            while hold.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let next =
                Duration::from_micros(self.packets.last().map_or(0, |p| p.1 as u64 + 40_000));
            self.packets.extend(packets_from(next, self.count));
        }
        if let (false, Some((_, pts, _))) = (self.can_seek(), self.packets.get(self.at)) {
            let sent = Duration::from_micros(*pts as u64).saturating_sub(self.info.origin());
            std::thread::sleep(sent.saturating_sub(self.opened.elapsed()));
        }
        let next = self.packets.get(self.at).copied();
        self.at += 1;
        if let Some((1, pts, key)) = next {
            self.pending
                .extend(self.audio.iter().map(|s| (*s, pts, key)));
            return self.read();
        }
        Ok(next.map(|(s, pts, key)| packet(s, pts, key)))
    }
    fn seek(&mut self, position: Duration) -> Result<(), MediaError> {
        self.seeks.lock().unwrap().push(position);
        self.pending.clear();
        self.packets = packets_from(position, packets_after_a_seek(self.count));
        self.at = 0;
        Ok(())
    }
    fn set_active_streams(&mut self, streams: &[usize]) -> Result<(), MediaError> {
        self.audio = self
            .info
            .streams_of(StreamKind::Audio)
            .map(|s| s.index)
            .filter(|i| streams.contains(i))
            .collect();
        Ok(())
    }
    fn can_seek(&self) -> bool {
        self.info.duration.is_some()
    }
}

struct FakeOpener {
    info: ContainerInfo,
    seeks: Arc<Mutex<Vec<Duration>>>,
    count: usize,
    slow: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl DemuxerProvider for FakeOpener {
    fn name(&self) -> &str {
        "fake"
    }
    fn open(&self, _url: &str) -> Result<Box<dyn Demuxer>, MediaError> {
        Ok(Box::new(FakeDemux {
            info: self.info.clone(),
            opened: std::time::Instant::now(),
            audio: vec![1],
            pending: Default::default(),
            packets: packets_from(self.info.origin(), self.count),
            at: 0,
            seeks: self.seeks.clone(),
            count: self.count,
            slow: self.slow.clone(),
        }))
    }
}

struct ToneDecoder {
    pending: Option<Duration>,
}

impl AudioDecode for ToneDecoder {
    fn send(&mut self, packet: &Packet) -> Result<(), MediaError> {
        self.pending = packet.pts.map(|p| Duration::from_micros(p.max(0) as u64));
        Ok(())
    }
    fn drain(&mut self) {}
    fn receive(&mut self) -> Result<Receive<AudioSamples>, MediaError> {
        Ok(match self.pending.take() {
            Some(pts) => Receive::Item(AudioSamples {
                data: vec![0.1; 1920 * 2],
                sample_rate: 48_000,
                channels: 2,
                pts,
            }),
            None => Receive::NeedInput,
        })
    }
    fn flush(&mut self) {
        self.pending = None;
    }
    fn set_tempo(&mut self, _speed: f32) {}
    fn set_output_channels(&mut self, _channels: u16) {}
}

struct FakeDecoders;

impl AudioDecoderProvider for FakeDecoders {
    fn name(&self) -> &str {
        "fake"
    }
    fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
        self.supports_codec(&stream.codec)
    }
    fn supports_codec(&self, codec: &str) -> Result<(), String> {
        match codec {
            "dts" | "truehd" => Err("no decoder".into()),
            _ => Ok(()),
        }
    }
    fn open(
        &self,
        _stream: &StreamInfo,
        _output: AudioOutput,
    ) -> Result<Box<dyn AudioDecode>, MediaError> {
        Ok(Box::new(ToneDecoder { pending: None }))
    }
}

fn null_output() -> lumina_video_core::presented::AudioOutputFactory {
    Box::new(|decoder, handle: AudioHandle| Ok(PacketAudio::open_null(decoder, handle, 1.0)))
}

fn fake_player(
    info: ContainerInfo,
    hevc: bool,
    screen: (u32, u32),
    count: usize,
    slow: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> (PresentedPlayer, Arc<Mutex<Vec<Duration>>>) {
    let seeks = Arc::new(Mutex::new(Vec::new()));
    let p = PresentedPlayer::new(
        FakeBackend::shared(Script::new(tv_caps(hevc))),
        Arc::new(FakeOpener {
            info,
            seeks: seeks.clone(),
            count,
            slow,
        }),
        Arc::new(FakeDecoders),
        Some("window-1".into()),
        screen,
    )
    .with_audio_output(null_output());
    (p, seeks)
}

fn player_for(
    info: ContainerInfo,
    hevc: bool,
    screen: (u32, u32),
) -> (PresentedPlayer, Arc<Mutex<Vec<Duration>>>) {
    fake_player(info, hevc, screen, 10, None)
}

fn run_until(
    p: &mut PresentedPlayer,
    mut done: impl FnMut(&PlayerEvent) -> bool,
) -> Vec<PlayerEvent> {
    let mut all = Vec::new();
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < until {
        let got = p.poll();
        std::thread::sleep(Duration::from_millis(2));
        for e in got {
            let stop = done(&e);
            all.push(e);
            if stop {
                return all;
            }
        }
    }
    all
}

fn pcm_entry() -> CodecCaps {
    let mut a = CodecCaps::new(
        Media::Audio,
        Direction::Decode,
        Codec::Other("pcm_s16le".into()),
        Implementation::Hardware,
    );
    a.max_channels = 6;
    a.max_instances = 1;
    a.output = OutputModes::present_only(PresentCaps {
        targets: vec![PresentTargetKind::Default],
        clocks: vec![ClockOwner::Platform],
    });
    a
}

fn bitstream_entry(codec: &str, channels: u16) -> CodecCaps {
    let mut a = pcm_entry();
    a.codec = Codec::Other(codec.into());
    a.max_channels = channels;
    a.sample_rates = vec![48_000];
    a
}

fn sync_player(
    platform_pcm: bool,
    info: ContainerInfo,
) -> (PresentedPlayer, Arc<std::sync::atomic::AtomicU32>) {
    let entries = if platform_pcm {
        vec![pcm_entry()]
    } else {
        vec![]
    };
    sync_player_with(entries, info)
}

fn sync_player_with(
    audio_entries: Vec<CodecCaps>,
    info: ContainerInfo,
) -> (PresentedPlayer, Arc<std::sync::atomic::AtomicU32>) {
    let mut caps = tv_caps(true);
    caps.entries.extend(audio_entries);
    let device_opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counted = device_opens.clone();
    let p = PresentedPlayer::new(
        FakeBackend::shared(Script::new(caps)),
        Arc::new(FakeOpener {
            info,
            seeks: Arc::new(Mutex::new(Vec::new())),
            count: 40,
            slow: None,
        }),
        Arc::new(FakeDecoders),
        Some("window-1".into()),
        (1920, 1080),
    )
    .with_audio_output(Box::new(move |decoder, handle: AudioHandle| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(PacketAudio::open_null(decoder, handle, 1.0))
    }))
    .with_sound(c4_earc());
    (p, device_opens)
}

fn c4_earc() -> lumina_video_core::presented::sound_output::SoundSource {
    sound(hwmedia::webos::device::SoundOutput::Arc)
}

const DOLBY_SADS: [[u8; 3]; 2] = [[0x15, 0x07, 0x50], [0x57, 0x06, 0x03]];
const DTS_SAD: [u8; 3] = [0x3d, 0x1e, 0xc0];

fn sound(
    output: hwmedia::webos::device::SoundOutput,
) -> lumina_video_core::presented::sound_output::SoundSource {
    sound_with(output, DOLBY_SADS.to_vec())
}

fn sound_with(
    output: hwmedia::webos::device::SoundOutput,
    sads: Vec<[u8; 3]>,
) -> lumina_video_core::presented::sound_output::SoundSource {
    let reading = hwmedia::webos::device::SoundReading {
        output: Ok(output),
        arc: Ok(hwmedia::webos::device::ArcState {
            activation: "eARC".into(),
            sads,
            object_audio: Some(true),
        }),
        route: None,
    };
    let out = hwmedia::webos::device::sink_from(&reading);
    Arc::new(move || out.clone())
}

struct Recording {
    inner: Arc<dyn hwmedia::Backend>,
    audio: Arc<Mutex<Vec<hwmedia::AudioDecoderConfig>>>,
    video: Arc<Mutex<Vec<hwmedia::VideoDecoderConfig>>>,
}

impl hwmedia::Backend for Recording {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn open_presented_video_decoder(
        &self,
        config: hwmedia::PresentedVideoDecoderConfig,
    ) -> hwmedia::Result<Box<hwmedia::PresentedVideoDecoder>> {
        self.video.lock().unwrap().push(config.decoder.clone());
        self.inner.open_presented_video_decoder(config)
    }
    fn open_presented_audio_decoder(
        &self,
        config: hwmedia::PresentedAudioDecoderConfig,
    ) -> hwmedia::Result<Box<hwmedia::PresentedAudioDecoder>> {
        self.audio.lock().unwrap().push(config.decoder.clone());
        self.inner.open_presented_audio_decoder(config)
    }
}

fn atmos_entries() -> Vec<CodecCaps> {
    let mut eac3 = bitstream_entry("eac3", 8);
    eac3.object_audio = Some(true);
    vec![pcm_entry(), bitstream_entry("ac3", 6), eac3]
}

#[test]
fn an_atmos_dd_plus_track_is_flagged_to_the_tv_and_named_in_the_options_and_info() {
    let mut info = media("hevc", "eac3");
    info.streams[1].profile = Some(lumina_video_core::media_backend::OBJECT_AUDIO_PROFILE.into());
    info.streams[1].channels = 6;
    let mut caps = tv_caps(true);
    caps.entries.extend(atmos_entries());
    let audio = Arc::new(Mutex::new(Vec::new()));
    let backend: Arc<dyn hwmedia::Backend> = Arc::new(Recording {
        inner: FakeBackend::shared(Script::new(caps)),
        audio: audio.clone(),
        video: Arc::new(Mutex::new(Vec::new())),
    });
    let mut p = PresentedPlayer::new(
        backend.clone(),
        Arc::new(FakeOpener {
            info: info.clone(),
            seeks: Arc::new(Mutex::new(Vec::new())),
            count: 10,
            slow: None,
        }),
        Arc::new(FakeDecoders),
        Some("window-1".into()),
        (1920, 1080),
    )
    .with_audio_output(null_output())
    .with_sound(c4_earc());
    p.start("fake://movie", 0).unwrap();
    assert!(p.passes_audio_through(), "{:?}", p.log());
    let opened = audio.lock().unwrap().clone();
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].codec, Codec::Other("eac3".into()));
    assert!(opened[0].object_audio, "the Atmos flag reaches hwmedia");
    let reading = p.reading();
    let out = reading.audio_out.clone().unwrap();
    assert!(out.passthrough && out.atmos, "{out:?}");
    assert_eq!(out.display(), "Dolby Digital Plus Atmos bitstream, 5.1");
    assert!(
        out.display().chars().count() <= 48,
        "the screen shows this in one row: {}",
        out.display()
    );
    let options = lumina_video_core::player_builder::PlayerBuilder::new("fake://movie")
        .with_presented_layer(
            lumina_video_core::player_builder::PresentedLayer::new(backend.clone(), (1920, 1080))
                .with_window("window-1")
                .with_media(
                    Arc::new(FakeOpener {
                        info: info.clone(),
                        seeks: Arc::new(Mutex::new(Vec::new())),
                        count: 10,
                        slow: None,
                    }),
                    Arc::new(FakeDecoders),
                )
                .with_sound(c4_earc()),
        )
        .sink_max_channels(2)
        .negotiate()
        .plan()
        .unwrap();
    let chosen = options
        .iter()
        .find(|o| {
            o.stage == "audio route"
                && o.state == lumina_video_core::playback_plan::OptionState::Chosen
        })
        .unwrap();
    assert!(chosen.name.ends_with("Atmos"), "{chosen:?}");
    assert!(chosen.reason.contains("flagged as Atmos"), "{chosen:?}");
}

#[test]
fn tv_speakers_and_an_unread_sound_output_never_get_a_bitstream_under_auto() {
    use lumina_video_core::audio_policy::OutputPreference;
    for (name, source) in [
        (
            "speakers",
            sound(hwmedia::webos::device::SoundOutput::TvSpeaker),
        ),
        (
            "unread",
            Arc::new(|| {
                lumina_video_core::audio_passthrough::PlatformOutput::Unread("no luna-send".into())
            }) as lumina_video_core::presented::sound_output::SoundSource,
        ),
    ] {
        for preference in [OutputPreference::Auto, OutputPreference::PreferPassthrough] {
            let (p, _) = sync_player_with(atmos_entries(), media("hevc", "ac3"));
            let mut p = p.with_sound(source.clone());
            p.set_audio_preference(preference);
            p.start("fake://movie", 0).unwrap();
            let tried = name == "unread" && preference == OutputPreference::PreferPassthrough;
            assert_eq!(
                p.passes_audio_through(),
                tried,
                "{name} {preference:?}: {:?}",
                p.log()
            );
            p.stop();
        }
    }
}

#[test]
fn a_platform_that_takes_pcm_gets_the_audio_so_one_clock_times_sound_and_picture() {
    let (mut p, device_opens) = sync_player(true, media("hevc", "ac3"));
    p.start("fake://movie", 0).unwrap();
    let route = p.sync_route().expect("playing");
    assert_eq!(route.clocks(), 1, "{route:?}");
    assert!(route.platform_owns_the_clock, "{route:?}");
    assert_eq!(route.feed, Some(FeedMode::PlatformPaced));
    assert_eq!(
        device_opens.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the app must not open its own audio device beside the platform pipeline"
    );
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Ended { .. }));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Ended { finished: true })),
        "{:?} log {:?}",
        events.iter().rev().take(4).collect::<Vec<_>>(),
        p.log()
    );
    assert_eq!(device_opens.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn a_platform_that_takes_the_bitstream_gets_it_whole_and_still_times_the_picture() {
    let entries = vec![
        pcm_entry(),
        bitstream_entry("ac3", 6),
        bitstream_entry("eac3", 8),
    ];
    for codec in ["ac3", "eac3"] {
        let (mut p, device_opens) = sync_player_with(entries.clone(), media("hevc", codec));
        p.start("fake://movie", 0).unwrap();
        assert!(p.passes_audio_through(), "{codec}: {:?}", p.log());
        let route = p.sync_route().expect("playing");
        assert_eq!(route.clocks(), 1, "{codec} {route:?}");
        assert_eq!(route.feed, Some(FeedMode::PlatformPaced));
        let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Ended { .. }));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PlayerEvent::Ended { finished: true })),
            "{codec}: {:?} log {:?}",
            events.iter().rev().take(4).collect::<Vec<_>>(),
            p.log()
        );
        assert_eq!(device_opens.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[test]
fn the_bitstream_is_decoded_instead_when_the_platform_lacks_it_or_the_user_prefers_pcm() {
    let (mut p, _) = sync_player_with(
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
        media("hevc", "eac3"),
    );
    p.start("fake://movie", 0).unwrap();
    assert!(!p.passes_audio_through(), "the platform offers AC3 only");
    assert_eq!(p.sync_route().expect("playing").clocks(), 1);
    p.stop();

    let (mut p, _) = sync_player_with(
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
        media("hevc", "ac3"),
    );
    p.set_audio_preference(lumina_video_core::audio_policy::OutputPreference::PreferPcm);
    p.start("fake://movie", 0).unwrap();
    assert!(!p.passes_audio_through(), "the user prefers decoded PCM");
    p.stop();

    let mut wide = media("hevc", "ac3");
    wide.streams[1].channels = 8;
    let (mut p, _) = sync_player_with(vec![pcm_entry(), bitstream_entry("ac3", 6)], wide);
    p.start("fake://movie", 0).unwrap();
    assert!(
        p.passes_audio_through(),
        "a track wider than the platform lists is still sent whole, declared at the listed width"
    );
    p.stop();
}

#[test]
fn changing_the_preference_while_playing_reopens_the_audio_at_the_position() {
    use lumina_video_core::audio_policy::OutputPreference;
    let (mut p, opens) = sync_player_with(
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
        media("hevc", "ac3"),
    );
    p.start("fake://movie", 12).unwrap();
    assert!(p.passes_audio_through());
    p.stop();
    p.start("fake://movie", 12).unwrap();
    assert!(
        p.passes_audio_through(),
        "{:?}",
        p.reading().presented.map(|r| r.audio_plan)
    );
    p.set_audio_preference(OutputPreference::PreferPcm);
    assert!(!p.passes_audio_through(), "reopened as decoded PCM");
    let reopened = |p: &PresentedPlayer| {
        opens.load(std::sync::atomic::Ordering::SeqCst) >= 1
            || p.sync_route()
                .is_some_and(|r| r.audio && r.platform_owns_the_clock)
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !reopened(&p) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        reopened(&p),
        "the decoded audio opened neither the platform PCM pipeline nor the device: {:?}",
        p.sync_route()
    );
    p.set_audio_preference(OutputPreference::Auto);
    let events = p.poll();
    assert!(
        p.passes_audio_through(),
        "back to the bitstream {events:?} {:?}",
        p.reading().presented.map(|r| r.audio_plan)
    );
    p.stop();
}

#[test]
fn two_clocks_happen_only_when_the_platform_refused_the_audio_and_the_app_paces_the_video() {
    let (mut p, device_opens) = sync_player(false, media("hevc", "ac3"));
    p.start("fake://movie", 0).unwrap();
    let route = p.sync_route().expect("playing");
    assert_eq!(route.clocks(), 2, "{route:?}");
    assert_eq!(
        route.feed,
        Some(FeedMode::AppPaced),
        "video must follow the audio clock"
    );
    assert_eq!(device_opens.load(std::sync::atomic::Ordering::SeqCst), 1);
    p.stop();
}

#[test]
fn every_sync_route_is_one_clock_or_an_app_paced_fallback() {
    for platform_pcm in [true, false] {
        for audio in ["ac3", "aac", "eac3"] {
            let (mut p, _) = sync_player(platform_pcm, media("hevc", audio));
            p.start("fake://movie", 0).unwrap();
            let route = p.sync_route().expect("playing");
            let ok = match route.clocks() {
                1 => route.feed != Some(FeedMode::AppPaced),
                _ => !platform_pcm && route.feed == Some(FeedMode::AppPaced),
            };
            assert!(ok, "pcm {platform_pcm} audio {audio}: {route:?}");
            p.stop();
        }
    }
}

#[test]
fn a_resume_and_a_seek_keep_the_one_clock_route() {
    for bitstream in [false, true] {
        resume_and_seek_on_one_clock(bitstream);
    }
}

fn resume_and_seek_on_one_clock(bitstream: bool) {
    let mut entries = vec![pcm_entry()];
    if bitstream {
        entries.push(bitstream_entry("ac3", 6));
    }
    let (mut p, device_opens) = sync_player_with(entries, media("hevc", "ac3"));
    p.start("fake://movie", 1291).unwrap();
    assert_eq!(p.passes_audio_through(), bitstream);
    assert_eq!(p.sync_route().unwrap().clocks(), 1);
    let _ = p.poll();
    p.toggle_pause();
    p.toggle_pause();
    p.seek_to(4.0);
    assert_eq!(
        p.sync_route().map(|r| r.clocks()),
        Some(1),
        "still playing on one clock after the pause and the seek"
    );
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Ended { .. }));
    assert!(
        !events.iter().any(|e| matches!(e, PlayerEvent::Failed(_))),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Ended { finished: true })),
        "after a seek the stream must still end: {:?} log {:?} reading {:?}",
        events.iter().rev().take(3).collect::<Vec<_>>(),
        p.log(),
        p.reading()
            .feed
            .map(|f| (f.sent, f.held_video, f.position_secs))
    );
    assert_eq!(device_opens.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn a_slow_source_never_holds_the_frame_loop() {
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (mut p, _) = fake_player(
        media("h264", "aac"),
        false,
        (1920, 1080),
        1000,
        Some(hold.clone()),
    );
    p.start("fake://slow", 0).unwrap();
    hold.store(true, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..10 {
        let _ = p.poll();
        std::thread::sleep(Duration::from_millis(16));
    }
    hold.store(false, std::sync::atomic::Ordering::SeqCst);
    p.stop();
}

#[test]
fn plays_to_the_end_with_position_and_an_ended_event() {
    let (mut p, _) = player_for(media("h264", "aac"), false, (1920, 1080));
    p.start("fake://movie", 0).unwrap();
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Ended { .. }));
    assert!(matches!(events[0], PlayerEvent::Duration(d) if d == 600.0));
    assert!(events
        .iter()
        .any(|e| matches!(e, PlayerEvent::Tracks(t) if t.len() == 1)));
    assert!(events.iter().any(|e| matches!(e, PlayerEvent::Position(_))));
    assert!(
        matches!(events.last(), Some(PlayerEvent::Ended { finished: true })),
        "{events:?}"
    );
    assert!(!p.is_running());
    let log = p.log().join("\n");
    for line in ["video started", "video first presented", "video ended"] {
        assert!(log.contains(line), "{line} missing in {log}");
    }
}

#[test]
fn seek_resets_the_decoder_and_starts_the_picture_again() {
    let (mut p, seeks) = fake_player(media("h264", "aac"), false, (1920, 1080), 100, None);
    p.start("fake://movie", 0).unwrap();
    let _ = run_until(&mut p, |e| matches!(e, PlayerEvent::Position(_)));
    p.seek_to(120.0);
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Ended { .. }));
    assert_eq!(
        seeks.lock().unwrap().as_slice(),
        &[Duration::from_secs(120)]
    );
    assert!(events
        .iter()
        .any(|e| matches!(e, PlayerEvent::Position(s) if *s >= 120.0)));
    let log = p.log().join("\n");
    assert!(log.contains("seek to 120.0 s, decoders reset"));
    assert_eq!(log.matches("video first presented").count(), 2, "{log}");
}

#[test]
fn the_layer_follows_set_video_rect_on_resize() {
    let (mut p, _) = player_for(media("h264", "aac"), false, (1920, 1080));
    p.start("fake://movie", 0).unwrap();
    for screen in [(3840u32, 2160u32), (1920, 1080), (390, 844)] {
        let rect = video_rect(Some((1920, 1080)), screen, Aspect::Fit);
        p.set_video_rect(rect);
        assert_eq!(
            p.video_target(),
            Some(PresentTarget::Layer {
                window: Some("window-1".into()),
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            }),
            "{screen:?}"
        );
    }
}

#[test]
fn a_codec_the_tv_table_lacks_is_refused_with_a_plain_message() {
    let (mut p, _) = player_for(media("hevc", "aac"), false, (1920, 1080));
    let err = p.start("fake://movie", 0).unwrap_err();
    assert!(
        err.contains("HEVC") && err.contains("cannot decode"),
        "{err}"
    );
    assert!(!p.is_running());
    let (mut p, _) = player_for(media("hevc", "aac"), true, (1920, 1080));
    p.start("fake://movie", 0).unwrap();
}

#[test]
fn a_truehd_default_track_falls_back_to_the_playable_track_instead_of_failing_the_play() {
    let mut info = media("h264", "truehd");
    let mut core = stream(2, StreamKind::Audio, "eac3");
    core.default = false;
    core.channels = 6;
    info.streams.push(core);
    let (mut p, _) = player_for(info, false, (1920, 1080));
    p.start("fake://film", 0).unwrap();
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Tracks(_)));
    let selected: Vec<i64> = events
        .iter()
        .filter_map(|e| match e {
            PlayerEvent::Tracks(t) => Some(
                t.iter()
                    .filter(|t| t.selected)
                    .map(|t| t.id)
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(selected, vec![2]);
}

#[test]
fn a_dts_track_is_refused_naming_the_codec() {
    let (mut p, _) = player_for(media("h264", "dts"), false, (1920, 1080));
    let err = p.start("fake://x", 0).unwrap_err();
    assert!(err.contains("DTS") && err.contains("no decoder"), "{err}");
}

#[test]
fn without_an_audio_output_an_aac_file_is_refused_naming_the_codec() {
    let p = PresentedPlayer::new(
        FakeBackend::shared(Script::new(tv_caps(false))),
        Arc::new(FakeOpener {
            info: media("h264", "aac"),
            seeks: Default::default(),
            count: 10,
            slow: None,
        }),
        Arc::new(FakeDecoders),
        Some("window-1".into()),
        (1920, 1080),
    );
    let mut p = p;
    let err = p.start("fake://x", 0).unwrap_err();
    assert!(
        err.contains("AAC") && err.contains("no audio output"),
        "{err}"
    );
}

#[test]
fn without_the_app_window_a_video_is_refused_and_no_decoder_is_opened() {
    let mut p = real_player_with(None, (1920, 1080), false);
    let err = p.start(&clip_path(), 0).unwrap_err();
    assert!(err.contains("video window"), "{err}");
    assert!(!p.is_running());
    assert_eq!(p.video_target(), None);
}

#[derive(Default)]
struct PlaneLog {
    made: u32,
    placed: Vec<((u32, u32), VideoRect)>,
}

struct FakePlane(Arc<Mutex<PlaneLog>>, Result<String, String>);

impl VideoPlane for FakePlane {
    fn window(&mut self) -> Result<String, String> {
        self.0.lock().unwrap().made += 1;
        self.1.clone()
    }

    fn place(&mut self, video: (u32, u32), rect: VideoRect) {
        self.0.lock().unwrap().placed.push((video, rect));
    }
}

fn planed_player(window: Result<String, String>) -> (PresentedPlayer, Arc<Mutex<PlaneLog>>) {
    let log = Arc::new(Mutex::new(PlaneLog::default()));
    let p = real_player_with(None, (1920, 1080), false)
        .with_plane(Box::new(FakePlane(log.clone(), window)));
    (p, log)
}

#[test]
fn the_app_window_plane_is_handed_to_the_decoder_and_follows_the_fit_rectangle() {
    let (mut p, log) = planed_player(Ok("_Window_Id_7".into()));
    p.start(&clip_path(), 0).unwrap();
    let Some(PresentTarget::Layer { window, .. }) = p.video_target() else {
        panic!("no layer target");
    };
    assert_eq!(window.as_deref(), Some("_Window_Id_7"));
    let size = p.video_size().unwrap();
    assert_eq!(
        log.lock().unwrap().placed,
        vec![(size, VideoRect::full((1920, 1080)))]
    );
    let fit = video_rect(Some(size), (390, 844), Aspect::Fit);
    p.set_video_rect(fit);
    assert_eq!(log.lock().unwrap().placed.last(), Some(&(size, fit)));
    p.start(&clip_path(), 0).unwrap();
    assert_eq!(log.lock().unwrap().made, 2);
}

#[test]
fn a_tv_that_gives_no_video_window_is_a_plain_refusal() {
    let (mut p, log) = planed_player(Err("SDL_webOSCreateExportedWindow failed".into()));
    let err = p.start(&clip_path(), 0).unwrap_err();
    assert!(err.contains("video window"), "{err}");
    assert!(!p.is_running());
    assert!(log.lock().unwrap().placed.is_empty());
}

#[test]
fn the_fit_rectangle_keeps_the_aspect_and_centres() {
    let r = video_rect(Some((1920, 1080)), (390, 844), Aspect::Fit);
    assert_eq!((r.x, r.width), (0, 390));
    assert!(r.height == 219 || r.height == 220, "{r:?}");
    assert_eq!(r.y, ((844 - r.height) / 2) as i32);
    assert_eq!(
        video_rect(Some((1920, 1080)), (3840, 2160), Aspect::Fit),
        VideoRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160
        }
    );
    assert_eq!(
        video_rect(Some((1920, 1080)), (1920, 1080), Aspect::Fill),
        VideoRect::full((1920, 1080))
    );
}

fn data(file: &str) -> String {
    format!("{}/tests/data/{file}", env!("CARGO_MANIFEST_DIR"))
}

fn clip_path() -> String {
    data("bench_clip.mp4")
}

fn real_player_with(window: Option<&str>, screen: (u32, u32), hevc: bool) -> PresentedPlayer {
    PresentedPlayer::new(
        FakeBackend::shared(Script::new(tv_caps(hevc))),
        Arc::new(lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider),
        Arc::new(lumina_video_core::ffmpeg_media::FfmpegAudioProvider),
        window.map(str::to_string),
        screen,
    )
    .with_audio_output(null_output())
}

fn real_player(screen: (u32, u32)) -> PresentedPlayer {
    real_player_with(Some("window-1"), screen, true)
}

#[test]
fn a_real_mp4_opens_shows_a_first_frame_and_plays_to_the_end() {
    let mut p = real_player((1920, 1080));
    p.start(&clip_path(), 0).unwrap();
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Ended { .. }));
    assert!(events
        .iter()
        .any(|e| matches!(e, PlayerEvent::Duration(d) if *d > 5.0)));
    assert!(events.iter().any(|e| matches!(e, PlayerEvent::Position(_))));
    assert!(
        matches!(events.last(), Some(PlayerEvent::Ended { finished: true })),
        "{events:?}"
    );
    let log = p.log().join("\n");
    assert!(log.contains("video first presented"), "{log}");
    assert!(log.contains("audio: decoded by the app (AAC"), "{log}");
}

#[test]
fn the_webos_journeys_open_every_container_and_codec_on_the_new_path() {
    for file in [
        "synth_hevc_ac3.mp4",
        "synth_hevc_ac3.mkv",
        "synth_hevc_ac3.ts",
        "synth_h264_eac3.mp4",
        "synth_h264_eac3.mkv",
        "synth_h264_eac3.ts",
    ] {
        let mut p = real_player((1920, 1080));
        p.start(&data(file), 0)
            .unwrap_or_else(|e| panic!("{file}: {e}"));
        let events = run_until(
            &mut p,
            |e| matches!(e, PlayerEvent::Position(s) if *s > 0.5),
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, PlayerEvent::Position(s) if *s > 0.5)),
            "{file}: {events:?}"
        );
        let r = p.reading();
        let decoder = r
            .presented
            .as_ref()
            .map(|v| v.decoder_text())
            .unwrap_or_default();
        assert!(
            decoder.contains("4:2:0") && decoder.contains("level"),
            "{file}: {decoder}"
        );
        assert!(
            p.log().join("\n").contains("video first presented"),
            "{file}"
        );
        p.stop();
    }
}

#[test]
fn the_presented_decoder_line_reads_profile_level_depth_and_chroma_from_each_container() {
    let line = |file: &str| {
        let mut p = real_player((1920, 1080));
        p.start(&data(file), 0)
            .unwrap_or_else(|e| panic!("{file}: {e}"));
        let text = p.reading().presented.unwrap().decoder_text();
        p.stop();
        text
    };
    let mp4 = line("bench_clip.mp4");
    assert!(
        mp4.starts_with(
            "hwmedia fake hardware decoder, H.264 High level 3.1, 8 bit 4:2:0, 1280x720"
        ),
        "{mp4}"
    );
    let mkv = line("synth_hevc_ac3.mkv");
    assert!(
        mkv.starts_with("hwmedia fake hardware decoder, HEVC Main level 1.0, 8 bit 4:2:0, 128x72"),
        "{mkv}"
    );
    let hdr = line("hdr10.mp4");
    assert!(
        hdr.contains("HEVC Main 10 level 2.0, 10 bit 4:2:0, 320x180"),
        "{hdr}"
    );
    let ts = line("synth_h264_eac3.ts");
    assert!(
        ts.contains("H.264 Baseline level 1.0, 8 bit 4:2:0, 128x72"),
        "{ts}"
    );
}

#[test]
fn a_real_mp4_seeks_and_switches_to_the_same_track_and_stops() {
    let mut p = real_player((1920, 1080));
    p.start(&clip_path(), 0).unwrap();
    let _ = p.poll();
    p.seek_to(3.0);
    let events = run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s >= 2.0),
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Position(s) if *s >= 2.0)),
        "{events:?}"
    );
    let id = events
        .iter()
        .find_map(|e| match e {
            PlayerEvent::Tracks(t) => t.first().map(|t| t.id),
            _ => None,
        })
        .unwrap_or(1);
    p.set_audio(id);
    assert!(p.is_running());
    p.stop();
    assert!(!p.is_running());
    assert_eq!(p.video_target(), None);
}

#[test]
fn zapping_twenty_times_never_holds_two_streams_open() {
    let mut p = real_player((1920, 1080));
    for n in 0..20 {
        p.start(&clip_path(), 0)
            .unwrap_or_else(|e| panic!("zap {n}: {e}"));
        let _ = p.poll();
        assert!(p.is_running());
    }
    p.stop();
    assert!(!p.is_running());
}

#[test]
fn a_real_file_the_demuxer_cannot_read_is_refused_with_a_plain_message() {
    let mut p = real_player((1920, 1080));
    let err = p.start("/nonexistent/clip.mp4", 0).unwrap_err();
    assert!(err.contains("cannot open"), "{err}");
    assert!(!p.is_running());
}

#[test]
fn a_real_hevc_mp4_is_refused_when_the_tv_table_lacks_hevc() {
    let mut p = real_player_with(Some("window-1"), (3840, 2160), false);
    let err = p.start(&data("hdr10.mp4"), 0).unwrap_err();
    assert!(
        err.contains("HEVC") && err.contains("cannot decode"),
        "{err}"
    );
}

#[test]
fn the_reading_carries_the_feed_the_read_ahead_and_the_audio_buffer() {
    let mut p = real_player((1920, 1080));
    assert!(p.reading().feed.is_none());
    p.start(&clip_path(), 0).unwrap();
    let _ = run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s > 1.0),
    );
    let r = p.reading();
    assert_eq!(
        r.presented.as_ref().map(|v| v.video_codec.as_str()),
        Some("H.264"),
        "{r:?}"
    );
    let f = r.feed.clone().expect("feed reading while playing");
    assert!(
        f.read_ahead_kb.is_some() && r.buffer_percent.is_some(),
        "{r:?}"
    );
    assert!(f.sink_delay_ms.is_some(), "{r:?}");
    assert!(
        r.audio_health
            .as_ref()
            .is_some_and(|h| h.buffer_ms.is_some() && h.underruns.is_some()),
        "{r:?}"
    );
    assert!(f.frame_interval_ms.is_some(), "{r:?}");
    p.stop();
    assert!(p.reading().feed.is_none());
}

#[test]
fn video_goes_out_in_stream_order_with_none_dropped_while_the_ui_ticks_at_30_fps() {
    let mut p = real_player((1920, 1080));
    p.start(&clip_path(), 0).unwrap();
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_millis(1800) {
        let _ = p.poll();
        std::thread::sleep(Duration::from_micros(33_400));
    }
    let r = p.reading();
    p.stop();
    let f = r.feed.clone().expect("feed reading");
    assert!(f.sent > 25, "{f:?}");
    assert_eq!(r.dropped_frames, Some(0), "{r:?}");
    assert!(f.lead_ms.is_some(), "{f:?}");
    assert_eq!(f.due_jumps, 0, "a frame was skipped in the stream: {f:?}");
}

#[test]
fn a_radio_stream_with_no_video_plays_from_the_recorded_capture() {
    let mut p = real_player((1920, 1080));
    p.start(&data("synth_radio_mp2.ts"), 0).unwrap();
    let events = run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s > 1.0),
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Position(s) if *s > 1.0)),
        "{events:?}"
    );
    assert!(
        p.audio_reading().is_some_and(|a| a.frames >= 48_000),
        "position ran ahead of the audio clock"
    );
    assert_eq!(p.video_target(), None);
    assert!(p.audio_reading().is_some_and(|a| a.frames > 0));
    p.stop();
}

#[test]
fn the_app_decoded_audio_drives_the_position_and_seeks_reset_it() {
    let mut p = real_player((1920, 1080));
    p.start(&clip_path(), 0).unwrap();
    let _ = run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s > 0.5),
    );
    p.seek_to(2.0);
    let events = run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s >= 2.0),
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Position(s) if *s >= 2.0)),
        "{events:?}"
    );
    p.stop();
}

fn live_playlist_server(target_secs: u32) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target_secs}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXTINF:{target_secs}.0,\nseg0.ts\n"
    );
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    format!("http://127.0.0.1:{port}/live.m3u8")
}

#[test]
fn a_stalled_live_source_shows_buffering_and_clears_when_data_returns() {
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (mut p, _) = fake_player(
        media("hevc", "ac3"),
        true,
        (1920, 1080),
        50,
        Some(hold.clone()),
    );
    p.start(&live_playlist_server(4), 0).unwrap();
    run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s > 0.2),
    );
    hold.store(true, std::sync::atomic::Ordering::SeqCst);
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Buffering(0)));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Buffering(0))),
        "{:?} log {:?}",
        events.iter().rev().take(4).collect::<Vec<_>>(),
        p.log()
    );
    hold.store(false, std::sync::atomic::Ordering::SeqCst);
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Buffering(100)));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Buffering(100))),
        "{:?} log {:?}",
        events.iter().rev().take(4).collect::<Vec<_>>(),
        p.log()
    );
}

#[test]
fn a_source_that_never_returns_ends_with_the_stall_reason() {
    let hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (mut p, _) = fake_player(
        media("hevc", "ac3"),
        true,
        (1920, 1080),
        50,
        Some(hold.clone()),
    );
    p.start(&live_playlist_server(1), 0).unwrap();
    run_until(
        &mut p,
        |e| matches!(e, PlayerEvent::Position(s) if *s > 0.2),
    );
    hold.store(true, std::sync::atomic::Ordering::SeqCst);
    let events = run_until(&mut p, |e| matches!(e, PlayerEvent::Failed(_)));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed(m) if m.contains("the stream stalled"))),
        "{:?} log {:?}",
        events.iter().rev().take(4).collect::<Vec<_>>(),
        p.log()
    );
}

#[derive(Default)]
struct PipelineLog {
    shown_us: Option<i64>,
    loaded: bool,
    joined: bool,
    audio_codecs: Vec<String>,
    fed: Vec<(String, i64)>,
}

struct OnePipeline {
    inner: Arc<dyn hwmedia::Backend>,
    log: Arc<Mutex<PipelineLog>>,
    refuse: Vec<&'static str>,
}

struct Joined {
    inner: Box<dyn hwmedia::PresentedInstance>,
    log: Arc<Mutex<PipelineLog>>,
    audio: Option<String>,
}

impl hwmedia::Instance for Joined {
    type Input = hwmedia::Chunk;
    type Output = hwmedia::PresentEvent;

    fn submit(
        &mut self,
        input: hwmedia::Chunk,
    ) -> Result<(), hwmedia::SubmitError<hwmedia::Chunk>> {
        let pts = input.pts_us;
        self.inner.submit(input)?;
        let mut log = self.log.lock().unwrap();
        match &self.audio {
            Some(codec) => log.fed.push((codec.clone(), pts)),
            None => log.loaded = true,
        }
        Ok(())
    }
    fn poll(&mut self) -> Option<hwmedia::Event<hwmedia::PresentEvent>> {
        self.inner.poll()
    }
    fn flush(&mut self) -> hwmedia::Result<hwmedia::FlushId> {
        self.inner.flush()
    }
    fn reset(&mut self) -> hwmedia::Result<()> {
        self.inner.reset()
    }
    fn close(&mut self) {
        self.inner.close()
    }
}

impl hwmedia::PresentedInstance for Joined {
    fn displayed_pts_us(&self) -> Option<i64> {
        self.log.lock().unwrap().shown_us
    }
    fn target(&self) -> &PresentTarget {
        self.inner.target()
    }
    fn set_target(&mut self, target: PresentTarget) -> hwmedia::Result<()> {
        self.inner.set_target(target)
    }
}

impl hwmedia::Backend for OnePipeline {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    fn open_presented_video_decoder(
        &self,
        config: hwmedia::PresentedVideoDecoderConfig,
    ) -> hwmedia::Result<Box<hwmedia::PresentedVideoDecoder>> {
        let inner = self.inner.open_presented_video_decoder(config)?;
        let mut log = self.log.lock().unwrap();
        log.loaded = false;
        log.joined = false;
        Ok(Box::new(Joined {
            inner,
            log: self.log.clone(),
            audio: None,
        }))
    }
    fn open_presented_audio_decoder(
        &self,
        config: hwmedia::PresentedAudioDecoderConfig,
    ) -> hwmedia::Result<Box<hwmedia::PresentedAudioDecoder>> {
        let codec = config.decoder.codec.name().to_string();
        let mut log = self.log.lock().unwrap();
        if log.loaded || log.joined {
            return Err(hwmedia::Error::invalid_state(
                "open the audio decoder before the first video chunk",
            ));
        }
        if self.refuse.contains(&codec.as_str()) {
            return Err(hwmedia::Error::invalid_state("the TV refused it"));
        }
        let inner = self.inner.open_presented_audio_decoder(config)?;
        log.joined = true;
        log.audio_codecs.push(codec.clone());
        Ok(Box::new(Joined {
            inner,
            log: self.log.clone(),
            audio: Some(codec),
        }))
    }
}

struct RouteRig {
    player: PresentedPlayer,
    pipeline: Arc<Mutex<PipelineLog>>,
    device_opens: Arc<std::sync::atomic::AtomicU32>,
    sound: Arc<Mutex<hwmedia::webos::device::SoundOutput>>,
}

const SATIP_ORIGIN: Duration = Duration::from_secs(40_000);

fn satip_channel(live: bool) -> ContainerInfo {
    let mut info = media("hevc", "mp2");
    info.streams.push(stream(2, StreamKind::Audio, "ac3"));
    info.streams.push(stream(3, StreamKind::Audio, "dts"));
    info.streams[2].default = false;
    info.streams[2].language = Some("fra".into());
    info.streams[3].default = false;
    info.streams[3].language = Some("deu".into());
    if live {
        info.duration = None;
        for s in &mut info.streams {
            s.start_time = Some(SATIP_ORIGIN);
        }
    }
    info
}

fn route_rig(entries: Vec<CodecCaps>, live: bool, refuse: Vec<&'static str>) -> RouteRig {
    route_rig_from(
        entries,
        Arc::new(FakeOpener {
            info: satip_channel(live),
            seeks: Arc::new(Mutex::new(Vec::new())),
            count: 2_000,
            slow: None,
        }),
        Arc::new(FakeDecoders),
        refuse,
    )
}

fn route_rig_from(
    entries: Vec<CodecCaps>,
    demuxers: Arc<dyn DemuxerProvider>,
    decoders: Arc<dyn AudioDecoderProvider>,
    refuse: Vec<&'static str>,
) -> RouteRig {
    let mut caps = tv_caps(true);
    caps.entries.extend(entries);
    let pipeline = Arc::new(Mutex::new(PipelineLog::default()));
    let device_opens = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counted = device_opens.clone();
    let output = Arc::new(Mutex::new(hwmedia::webos::device::SoundOutput::Arc));
    let read = output.clone();
    let player = PresentedPlayer::new(
        Arc::new(OnePipeline {
            inner: FakeBackend::shared(Script::new(caps)),
            log: pipeline.clone(),
            refuse,
        }),
        demuxers,
        decoders,
        Some("window-1".into()),
        (1920, 1080),
    )
    .with_audio_output(Box::new(move |decoder, handle: AudioHandle| {
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(PacketAudio::open_null(decoder, handle, 1.0))
    }))
    .with_sound(Arc::new(move || {
        let now = read.lock().unwrap().clone();
        sound(now)()
    }));
    RouteRig {
        player,
        pipeline,
        device_opens,
        sound: output,
    }
}

impl RouteRig {
    fn device_opens(&self) -> u32 {
        self.device_opens.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn play_on(&mut self, secs: f64) -> Vec<PlayerEvent> {
        let from = std::cell::Cell::new(None);
        run_until(&mut self.player, |e| match e {
            PlayerEvent::Position(s) => {
                let first = from.get().unwrap_or(*s);
                from.set(Some(first));
                *s >= first + secs
            }
            PlayerEvent::Failed(_) => true,
            _ => false,
        })
    }

    fn last_fed(&self) -> Option<(String, i64)> {
        self.pipeline.lock().unwrap().fed.last().cloned()
    }
}

fn buffering_changes(events: &[PlayerEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, PlayerEvent::Buffering(_)))
        .count()
}

fn selected_track(events: &[PlayerEvent]) -> Option<i64> {
    events.iter().rev().find_map(|e| match e {
        PlayerEvent::Tracks(t) => t.iter().find(|t| t.selected).map(|t| t.id),
        _ => None,
    })
}

#[test]
fn switching_the_audio_track_of_a_live_channel_stays_on_the_tv_pipeline() {
    let mut rig = route_rig(vec![pcm_entry()], true, vec![]);
    rig.player.start("satip://channel", 0).unwrap();
    rig.play_on(0.3);
    rig.player.set_audio(2);
    let fed_before = rig.pipeline.lock().unwrap().fed.len();
    let events = rig.play_on(0.6);
    assert_eq!(
        rig.device_opens(),
        0,
        "the switch opened the audio device: {:?}",
        rig.player.log()
    );
    assert_eq!(selected_track(&events), Some(2), "{events:?}");
    let route = rig.player.sync_route().expect("still playing");
    assert_eq!(route.clocks(), 1, "{route:?}");
    let first = rig.pipeline.lock().unwrap().fed[fed_before].1;
    assert!(
        (0..60_000_000).contains(&first),
        "the new track is stamped from the channel's origin, not {first} us"
    );
    assert!(
        rig.player.reading().feed.unwrap().position_secs > 0.6,
        "the audio clock advances"
    );
    assert!(buffering_changes(&events) <= 1, "{events:?}");
}

fn live_channel_server(file: &str, lasts: Duration, ahead: Duration) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = std::fs::read(data(file)).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { break };
            let body = body.clone();
            std::thread::spawn(move || {
                let _ = s.read(&mut [0u8; 2048]);
                let _ = write!(
                    s,
                    "HTTP/1.0 200 OK\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n"
                );
                let began = std::time::Instant::now();
                let size = body.len();
                for (i, chunk) in body.chunks(188 * 7).enumerate() {
                    let due = lasts.mul_f64((i * 188 * 7) as f64 / size as f64);
                    std::thread::sleep(due.saturating_sub(began.elapsed() + ahead));
                    if s.write_all(chunk).is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://127.0.0.1:{port}/?src=1&freq=10847&msys=dvbs2")
}

fn positions(events: &[PlayerEvent]) -> Vec<f64> {
    events
        .iter()
        .filter_map(|e| match e {
            PlayerEvent::Position(s) => Some(*s),
            _ => None,
        })
        .collect()
}

#[test]
fn a_real_live_channel_keeps_its_position_when_the_audio_track_changes() {
    switch_tracks_on_a_real_live_channel(0);
}

#[test]
fn a_real_live_channel_read_two_seconds_ahead_keeps_its_position_too() {
    switch_tracks_on_a_real_live_channel(2);
}

fn switch_tracks_on_a_real_live_channel(ahead: u64) {
    let mut rig = route_rig_from(
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
        Arc::new(lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider),
        Arc::new(lumina_video_core::ffmpeg_media::FfmpegAudioProvider),
        vec![],
    );
    use lumina_video_core::presented::AudioRoute;
    let url = live_channel_server(
        "synth_live_mp2_ac3.ts",
        Duration::from_secs(7),
        Duration::from_secs(ahead),
    );
    rig.player.start(&url, 0).unwrap();
    rig.play_on(2.0);
    assert_eq!(
        rig.player.audio_route(),
        Some(AudioRoute::PlatformBitstream)
    );
    for (track, route) in [
        (1, AudioRoute::PlatformPcm),
        (2, AudioRoute::PlatformBitstream),
    ] {
        let before = rig.player.reading().feed.unwrap().position_secs;
        let fed_before = rig.pipeline.lock().unwrap().fed.len();
        rig.player.set_audio(track);
        let events = rig.play_on(1.0);
        assert_eq!(rig.player.audio_route(), Some(route));
        let lowest = positions(&events).into_iter().fold(f64::MAX, f64::min);
        let first = rig.pipeline.lock().unwrap().fed[fed_before].1 as f64 / 1e6;
        assert!(
            lowest >= before - 0.1 && first >= before - 0.1,
            "track {track}: at {before} s the position fell to {lowest} s and the TV was fed audio of {first} s: {:#?}",
            rig.player.log()
        );
        assert_eq!(buffering_changes(&events), 0, "{:#?}", rig.player.log());
    }
}

#[test]
fn a_track_the_plan_passes_through_becomes_a_bitstream_and_goes_back_to_pcm() {
    let mut rig = route_rig(vec![pcm_entry(), bitstream_entry("ac3", 6)], true, vec![]);
    rig.player.start("satip://channel", 0).unwrap();
    rig.play_on(0.2);
    for (track, codec) in [(2, "ac3"), (1, "pcm_s16le"), (2, "ac3")] {
        rig.player.set_audio(track);
        let events = rig.play_on(0.3);
        assert_eq!(rig.last_fed().unwrap().0, codec, "{:?}", rig.player.log());
        assert_eq!(selected_track(&events), Some(track));
        assert_eq!(rig.player.passes_audio_through(), codec == "ac3");
        assert_eq!(rig.device_opens(), 0);
    }
}

#[test]
fn a_track_that_cannot_be_played_leaves_the_playing_track_alone_and_says_why() {
    let mut rig = route_rig(vec![pcm_entry()], true, vec![]);
    rig.player.start("satip://channel", 0).unwrap();
    rig.play_on(0.2);
    let opened = rig.pipeline.lock().unwrap().audio_codecs.len();
    rig.player.set_audio(3);
    let events = rig.play_on(0.2);
    assert!(
        !events.iter().any(|e| matches!(e, PlayerEvent::Failed(_))),
        "{events:?}"
    );
    assert_eq!(selected_track(&events), Some(1));
    assert_eq!(rig.pipeline.lock().unwrap().audio_codecs.len(), opened);
    assert!(
        rig.player.log().iter().any(|l| l.contains("DTS")),
        "{:?}",
        rig.player.log()
    );
}

#[test]
fn a_bitstream_the_tv_refuses_is_replanned_to_pcm_with_the_reason() {
    let mut rig = route_rig(
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
        true,
        vec!["ac3"],
    );
    rig.player.start("satip://channel", 0).unwrap();
    rig.player.set_audio(2);
    rig.play_on(0.2);
    assert_eq!(rig.last_fed().unwrap().0, "pcm_s16le");
    assert_eq!(rig.device_opens(), 0);
    let tried = rig.player.reading().presented.unwrap().audio_plan.tried;
    assert!(
        tried.iter().any(|t| t.contains("the TV refused it")),
        "{tried:?}"
    );
}

#[test]
fn the_headless_check_switches_the_track_and_prints_the_route_before_and_after() {
    use lumina_video_core::player_builder::PresentedLayer;
    use lumina_video_core::presented::check_presented;
    use lumina_video_core::probe::{AudioSwitch, ProbeOptions};
    let mut caps = tv_caps(true);
    caps.entries
        .extend([pcm_entry(), bitstream_entry("ac3", 6)]);
    let layer = PresentedLayer::new(FakeBackend::shared(Script::new(caps)), (1920, 1080))
        .with_window("window-1")
        .with_media(
            Arc::new(FakeOpener {
                info: satip_channel(true),
                seeks: Arc::new(Mutex::new(Vec::new())),
                count: 2_000,
                slow: None,
            }),
            Arc::new(FakeDecoders),
        )
        .with_sound(c4_earc());
    let check = |track| {
        check_presented(
            "satip://channel",
            &ProbeOptions::default(),
            0.8,
            Some(&AudioSwitch {
                after_secs: 0.3,
                track,
            }),
            layer.clone(),
        )
    };
    let j = check(None).unwrap().json;
    assert_eq!(j["played"]["track"], 1, "{j:#}");
    assert_eq!(j["played"]["route"], "PlatformPcm", "{j:#}");
    assert_eq!(j["played_after_switch"]["track"], 2, "{j:#}");
    assert_eq!(j["played_after_switch"]["route"], "PlatformBitstream");
    assert_eq!(j["played_after_switch"]["buffering_changes"], 0);
    assert!(j["failure"].is_null(), "{j:#}");
    let refused = check(Some(9)).err().unwrap();
    assert!(refused.contains("no audio track to switch to"), "{refused}");
}

#[test]
fn the_headless_check_measures_cues_against_the_picture_of_the_platform_layer() {
    use lumina_video_core::player_builder::PresentedLayer;
    use lumina_video_core::presented::check_presented;
    use lumina_video_core::probe::{ProbeOptions, SubtitleChoice};
    let file = std::env::temp_dir().join(format!("presented-cues-{}.vtt", std::process::id()));
    std::fs::write(
        &file,
        "WEBVTT\n\n00:00:00.300 --> 00:00:00.500\none\n\n00:00:00.700 --> 00:00:00.900\ntwo\n",
    )
    .unwrap();
    let mut caps = tv_caps(true);
    caps.entries
        .extend([pcm_entry(), bitstream_entry("ac3", 6)]);
    let layer = PresentedLayer::new(FakeBackend::shared(Script::new(caps)), (1920, 1080))
        .with_window("window-1")
        .with_media(
            Arc::new(FakeOpener {
                info: satip_channel(true),
                seeks: Arc::new(Mutex::new(Vec::new())),
                count: 2_000,
                slow: None,
            }),
            Arc::new(FakeDecoders),
        )
        .with_sound(c4_earc());
    let check = |subtitles: &str| {
        let options = ProbeOptions {
            subtitles: Some(SubtitleChoice::from(subtitles)),
            ..ProbeOptions::default()
        };
        check_presented("satip://channel", &options, 1.5, None, layer.clone())
    };
    let j = check(file.to_str().unwrap()).unwrap().json;
    assert_eq!(j["subtitles"]["cues_in_file"], 2, "{j:#}");
    assert_eq!(j["subtitles"]["cues"][1]["text"], "two", "{j:#}");
    let refused = check("0").err().unwrap();
    assert!(refused.contains("no embedded subtitles"), "{refused}");
    let _ = std::fs::remove_file(file);
}

fn bbc_one_with_narration_first() -> ContainerInfo {
    let mut info = media("h264", "mp2");
    info.streams[1].language = Some("NAR".into());
    info.streams[1].default = true;
    info.streams.push(stream(2, StreamKind::Audio, "mp2"));
    info.streams.push(stream(3, StreamKind::Audio, "ac3"));
    info.streams.push(stream(4, StreamKind::Audio, "mp2"));
    for (i, language, channels) in [(2, "eng", 2), (3, "eng", 6), (4, "gle", 2)] {
        info.streams[i].default = false;
        info.streams[i].language = Some(language.into());
        info.streams[i].channels = channels;
    }
    info.duration = None;
    for s in &mut info.streams {
        s.start_time = Some(SATIP_ORIGIN);
    }
    info
}

fn opened_tracks(
    info: ContainerInfo,
    entries: Vec<CodecCaps>,
) -> (Option<i64>, Vec<i64>, Vec<i64>) {
    let (playing, listed, described, _) = opened_tracks_with_log(info, entries);
    (playing, listed, described)
}

fn opened_tracks_with_log(
    info: ContainerInfo,
    entries: Vec<CodecCaps>,
) -> (Option<i64>, Vec<i64>, Vec<i64>, String) {
    opened_on(info, entries, DOLBY_SADS.to_vec())
}

fn opened_on(
    info: ContainerInfo,
    entries: Vec<CodecCaps>,
    receiver: Vec<[u8; 3]>,
) -> (Option<i64>, Vec<i64>, Vec<i64>, String) {
    let mut rig = route_rig_from(
        entries,
        Arc::new(FakeOpener {
            info,
            seeks: Arc::new(Mutex::new(Vec::new())),
            count: 2_000,
            slow: None,
        }),
        Arc::new(FakeDecoders),
        vec![],
    );
    rig.player = rig.player.with_sound(sound_with(
        hwmedia::webos::device::SoundOutput::Arc,
        receiver,
    ));
    rig.player.start("fake://channel", 0).unwrap();
    let events = rig.play_on(0.05);
    let listed = events
        .iter()
        .rev()
        .find_map(|e| match e {
            PlayerEvent::Tracks(t) => Some(t.clone()),
            _ => None,
        })
        .unwrap_or_default();
    (
        selected_track(&events),
        listed.iter().map(|t| t.id).collect(),
        listed
            .iter()
            .filter(|t| t.description)
            .map(|t| t.id)
            .collect(),
        rig.player.log().join(" | "),
    )
}

static LANGUAGE_WISH: Mutex<()> = Mutex::new(());

fn film_with_a_commentary_track() -> ContainerInfo {
    let mut info = media("hevc", "dts");
    info.streams[1].language = Some("eng".into());
    info.streams[1].default = true;
    info.streams[1].channels = 8;
    info.streams.push(stream(2, StreamKind::Audio, "aac"));
    info.streams[2].language = Some("eng".into());
    info.streams[2].default = false;
    info.streams[2].channels = 2;
    info.streams[2].title = Some("Commentary with directors Chris Renaud and Pierre Coffin".into());
    info
}

#[test]
fn a_film_never_opens_on_its_commentary_track_while_the_main_track_can_play() {
    let _one_at_a_time = LANGUAGE_WISH.lock().unwrap_or_else(|e| e.into_inner());
    lumina_video_core::audio_policy::prefer_language(None);
    for (case, entries) in [
        (
            "the TV lists DTS with 6 channels, the track has 8",
            vec![pcm_entry(), bitstream_entry("dts", 6)],
        ),
        (
            "the TV takes 8 channel DTS",
            vec![pcm_entry(), bitstream_entry("dts", 8)],
        ),
    ] {
        let mut receiver = DOLBY_SADS.to_vec();
        receiver.push(DTS_SAD);
        let (playing, listed, described, log) =
            opened_on(film_with_a_commentary_track(), entries, receiver);
        assert_eq!(playing, Some(1), "{case}: the main track plays. {log}");
        assert_eq!(listed, vec![1, 2], "{case}: commentary is listed last");
        assert_eq!(
            described,
            Vec::<i64>::new(),
            "{case}: commentary is not labelled as audio description"
        );
    }

    let mut commentary_first = film_with_a_commentary_track();
    commentary_first.streams.swap(1, 2);
    commentary_first.streams[1].index = 1;
    commentary_first.streams[2].index = 2;
    commentary_first.streams[1].default = true;
    commentary_first.streams[2].default = false;
    let mut with_dts = DOLBY_SADS.to_vec();
    with_dts.push(DTS_SAD);
    let (playing, listed, _, log) = opened_on(
        commentary_first,
        vec![pcm_entry(), bitstream_entry("dts", 6)],
        with_dts,
    );
    assert_eq!(
        playing,
        Some(2),
        "a commentary flagged default still loses. {log}"
    );
    assert_eq!(listed, vec![2, 1]);

    let (playing, _, _, log) = opened_on(
        film_with_a_commentary_track(),
        vec![pcm_entry()],
        DOLBY_SADS.to_vec(),
    );
    assert_eq!(
        playing,
        Some(2),
        "with no way at all to play the main track, sound beats silence. {log}"
    );
}

#[test]
fn a_channel_whose_first_track_is_narration_opens_on_the_best_main_track() {
    let _one_at_a_time = LANGUAGE_WISH.lock().unwrap_or_else(|e| e.into_inner());
    lumina_video_core::audio_policy::prefer_language(None);
    let (playing, listed, described) =
        opened_tracks(bbc_one_with_narration_first(), vec![pcm_entry()]);
    assert_eq!(playing, Some(2), "stereo output: the English stereo track");
    assert_eq!(
        listed,
        vec![3, 2, 4, 1],
        "the list is the user's language first, best quality first, narration last"
    );
    assert_eq!(described, vec![1]);

    let (playing, listed, _) = opened_tracks(
        bbc_one_with_narration_first(),
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
    );
    assert_eq!(playing, Some(3), "a receiver that takes AC3: the 5.1 track");
    assert_eq!(listed.last(), Some(&1));

    lumina_video_core::audio_policy::prefer_language(Some("gle"));
    let (playing, listed, _) = opened_tracks(
        bbc_one_with_narration_first(),
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
    );
    lumina_video_core::audio_policy::prefer_language(None);
    assert_eq!(
        playing,
        Some(4),
        "the user's language wins over more channels"
    );
    assert_eq!(listed, vec![4, 3, 2, 1]);
}

fn film_rig(seeks: Arc<Mutex<Vec<Duration>>>, now: Arc<Mutex<f64>>) -> RouteRig {
    let mut info = media("hevc", "ac3");
    info.duration = Some(Duration::from_secs(600));
    let mut rig = route_rig_from(
        vec![pcm_entry(), bitstream_entry("ac3", 6)],
        Arc::new(FakeOpener {
            info,
            seeks,
            count: 20_000,
            slow: None,
        }),
        Arc::new(FakeDecoders),
        vec![],
    );
    rig.player = rig
        .player
        .with_clock(Arc::new(move || *now.lock().unwrap()));
    rig
}

fn play_with_a_picture(
    rig: &mut RouteRig,
    now: &Arc<Mutex<f64>>,
    secs: f64,
    picture: impl Fn(f64, f64) -> Option<f64>,
) {
    let from = *now.lock().unwrap();
    let real = std::time::Instant::now();
    while real.elapsed().as_secs_f64() < secs {
        let t = from + real.elapsed().as_secs_f64();
        *now.lock().unwrap() = t;
        let sound = rig.player.reading().feed.map_or(0.0, |f| f.position_secs);
        rig.pipeline.lock().unwrap().shown_us = picture(t, sound).map(|s| (s * 1e6) as i64);
        rig.player.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
}

const CUE_EVERY: f64 = 0.5;
const CUE_LENGTH: f64 = 0.25;
const PICTURE_BEHIND_FEED: f64 = 0.95;
const CUE_TOLERANCE: f64 = 0.06;

fn external_cues() -> lumina_video_core::subtitles::SubtitleTrack {
    let stamp = |secs: f64| {
        let ms = (secs * 1000.0).round() as u64;
        format!(
            "{:02}:{:02}:{:02},{:03}",
            ms / 3_600_000,
            ms / 60_000 % 60,
            ms / 1000 % 60,
            ms % 1000
        )
    };
    let srt: String = (0..1200)
        .map(|n| {
            let start = f64::from(n) * CUE_EVERY;
            format!(
                "{}\n{} --> {}\ncue {n}\n\n",
                n + 1,
                stamp(start),
                stamp(start + CUE_LENGTH)
            )
        })
        .collect();
    lumina_video_core::subtitles::SubtitleTrack::from_srt(&srt).unwrap()
}

struct CuedPlay {
    rig: RouteRig,
    now: Arc<Mutex<f64>>,
    cues: lumina_video_core::subtitles::SubtitleTrack,
    position: f64,
    base: f64,
    playtime: Option<f64>,
}

impl CuedPlay {
    fn start(origin: Duration, duration: Option<Duration>, at: u32) -> CuedPlay {
        let now = Arc::new(Mutex::new(0.0));
        let mut info = media("hevc", "ac3");
        info.duration = duration;
        for s in &mut info.streams {
            s.start_time = Some(origin);
        }
        let mut rig = route_rig_from(
            vec![pcm_entry(), bitstream_entry("ac3", 6)],
            Arc::new(FakeOpener {
                info,
                seeks: Arc::new(Mutex::new(Vec::new())),
                count: 20_000,
                slow: None,
            }),
            Arc::new(FakeDecoders),
            vec![],
        );
        let clock = now.clone();
        rig.player = rig
            .player
            .with_clock(Arc::new(move || *clock.lock().unwrap()));
        rig.player.start("fake://film", at).unwrap();
        CuedPlay {
            rig,
            now,
            cues: external_cues(),
            position: f64::from(at),
            base: f64::from(at),
            playtime: None,
        }
    }

    fn seek(&mut self, to: f64) {
        self.rig.player.seek_to(to);
        self.base = to;
    }

    fn run(&mut self, secs: f64) -> Vec<(f64, f64)> {
        let from = *self.now.lock().unwrap();
        let real = std::time::Instant::now();
        let mut appeared = Vec::new();
        let mut showing = self.cue();
        while real.elapsed().as_secs_f64() < secs {
            *self.now.lock().unwrap() = from + real.elapsed().as_secs_f64();
            let fed = self
                .rig
                .player
                .reading()
                .feed
                .map_or(0.0, |f| f.position_secs);
            let fresh = fed - PICTURE_BEHIND_FEED - self.base;
            if fresh >= 0.0 {
                self.playtime = Some(fresh);
            }
            let picture = self.playtime.map(|p| self.base + p);
            self.rig.pipeline.lock().unwrap().shown_us = picture.map(|p| (p * 1e6) as i64);
            for e in self.rig.player.poll() {
                if let PlayerEvent::Position(s) = e {
                    self.position = s;
                }
            }
            let cue = self.cue();
            if let (Some(start), Some(picture), true) = (cue, picture, cue != showing) {
                if fresh >= 0.0 && start > self.base {
                    appeared.push((start, picture));
                }
            }
            showing = cue;
            std::thread::sleep(Duration::from_millis(2));
        }
        appeared
    }

    fn cue(&self) -> Option<f64> {
        self.cues
            .get_cue_at(Duration::from_secs_f64(self.position.max(0.0)))
            .map(|c| c.start.as_secs_f64())
    }
}

fn assert_cues_meet_the_picture(what: &str, appeared: &[(f64, f64)]) {
    assert!(appeared.len() >= 2, "{what}: {appeared:?}");
    for (start, picture) in appeared {
        println!(
            "{what}: picture minus cue {:+.0} ms",
            (picture - start) * 1000.0
        );
        assert!(
            (picture - start).abs() < CUE_TOLERANCE,
            "{what}: the cue of {start:.2} s came up over the picture of {picture:.3} s, {:+.0} ms off",
            (picture - start) * 1000.0
        );
    }
}

#[test]
fn an_external_subtitle_comes_up_with_the_picture_the_platform_shows_not_with_the_sound_it_was_fed()
{
    let film = Some(Duration::from_secs(600));
    let sources = [
        ("film", Duration::ZERO, film, 0),
        ("resumed film", Duration::ZERO, film, 540),
        ("recording", SATIP_ORIGIN, film, 30),
        ("live channel", SATIP_ORIGIN, None, 0),
    ];
    for (what, origin, duration, at) in sources {
        let mut play = CuedPlay::start(origin, duration, at);
        assert_cues_meet_the_picture(what, &play.run(3.0));
        play.rig.player.stop();
    }
}

#[test]
fn a_pause_holds_the_position_on_the_picture_and_cues_still_meet_it_after() {
    let mut play = CuedPlay::start(Duration::ZERO, Some(Duration::from_secs(600)), 0);
    play.run(2.0);
    play.rig.player.toggle_pause();
    play.run(0.2);
    let held = play.position;
    play.run(0.6);
    let picture = play.base + play.playtime.unwrap();
    assert!(
        (play.position - held).abs() < CUE_TOLERANCE && (held - picture).abs() < CUE_TOLERANCE,
        "paused on the picture of {picture:.3} s, the position went from {held:.3} s to {:.3} s",
        play.position
    );
    play.rig.player.toggle_pause();
    assert_cues_meet_the_picture("after a pause", &play.run(2.0));
    play.rig.player.stop();
}

#[test]
fn without_a_picture_reading_the_position_follows_the_sound() {
    let mut play = CuedPlay::start(Duration::ZERO, Some(Duration::from_secs(600)), 0);
    let events = play.rig.play_on(1.0);
    let last = positions(&events).last().copied().unwrap();
    let sound = play.rig.player.reading().feed.unwrap().position_secs;
    assert!(
        last >= 1.0 && (sound - last).abs() < CUE_TOLERANCE,
        "the sound is at {sound:.3} s, the position says {last:.3} s"
    );
    play.rig.player.stop();
}

#[test]
fn after_a_seek_the_position_waits_for_the_new_picture() {
    for origin in [Duration::ZERO, SATIP_ORIGIN] {
        let mut play = CuedPlay::start(origin, Some(Duration::from_secs(600)), 0);
        play.run(1.6);
        for to in [200.0, 40.0] {
            play.seek(to);
            play.run(0.4);
            assert!(
                (play.position - to).abs() < CUE_TOLERANCE,
                "no picture of {to} s is up yet, the position says {:.3} s",
                play.position
            );
            assert_cues_meet_the_picture(&format!("seek to {to}"), &play.run(2.6));
        }
        play.rig.player.stop();
    }
}

#[test]
fn a_picture_and_sound_that_stay_together_are_never_restarted_and_ones_that_part_are() {
    use lumina_video_core::presented::sync_watch::{HOLD, SETTLE, TOLERANCE};
    let tv_delay = 0.4;
    let seeks = Arc::new(Mutex::new(Vec::new()));
    let now = Arc::new(Mutex::new(0.0));
    let mut rig = film_rig(seeks.clone(), now.clone());
    rig.player.start("fake://film", 0).unwrap();

    let settle = SETTLE.as_secs_f64() + 1.0;
    play_with_a_picture(&mut rig, &now, settle, |_, sound| Some(sound - tv_delay));
    assert_eq!(rig.player.resyncs(), 0, "in sync from the start");
    assert!(seeks.lock().unwrap().is_empty());

    let parted_at = *now.lock().unwrap();
    let apart = TOLERANCE.as_secs_f64() * 4.0;
    let before = Arc::new(Mutex::new((0u32, 0.0f64)));
    let seen = before.clone();
    let counted = seeks.clone();
    play_with_a_picture(&mut rig, &now, HOLD.as_secs_f64() + 1.5, move |_, sound| {
        let picture = sound - tv_delay + apart;
        if counted.lock().unwrap().is_empty() {
            *seen.lock().unwrap() = (1, picture);
        }
        Some(picture)
    });
    assert_eq!(rig.player.resyncs(), 1, "{:?}", rig.player.log());
    let to = seeks.lock().unwrap().last().copied().unwrap();
    let picture_then = before.lock().unwrap().1;
    assert!(parted_at >= 0.0);
    assert!(
        (to.as_secs_f64() - picture_then).abs() < 1.5,
        "playback starts again where the picture is ({picture_then:.1} s), not at {to:?}"
    );

    play_with_a_picture(&mut rig, &now, settle + 1.0, |_, sound| {
        Some(sound - tv_delay)
    });
    assert_eq!(
        rig.player.resyncs(),
        1,
        "once back in step it is left alone"
    );
}

#[test]
fn every_way_to_reopen_the_audio_keeps_the_planned_route() {
    use lumina_video_core::audio_policy::OutputPreference;
    use lumina_video_core::presented::AudioRoute;
    type Trigger = (&'static str, bool, fn(&mut RouteRig));
    let triggers: Vec<Trigger> = vec![
        ("open", true, |_| {}),
        ("track switch and back", true, |r| {
            r.player.set_audio(1);
            r.play_on(0.05);
            r.player.set_audio(2);
        }),
        ("preference change and back", true, |r| {
            r.player.set_audio_preference(OutputPreference::PreferPcm);
            r.play_on(0.05);
            r.player.set_audio_preference(OutputPreference::Auto);
        }),
        ("output change and back", true, |r| {
            let was = std::mem::replace(
                &mut *r.sound.lock().unwrap(),
                hwmedia::webos::device::SoundOutput::TvSpeaker,
            );
            r.player.audio_output_changed();
            assert!(!r.player.passes_audio_through());
            *r.sound.lock().unwrap() = was;
            r.player.audio_output_changed();
        }),
        ("pause and resume", true, |r| {
            r.player.toggle_pause();
            r.player.poll();
            r.player.toggle_pause();
        }),
        ("track switch while paused", true, |r| {
            r.player.toggle_pause();
            r.player.set_audio(1);
            r.player.set_audio(2);
            r.player.toggle_pause();
        }),
        ("seek", false, |r| r.player.seek_to(20.0)),
        ("live reconnect or variant switch", true, |r| {
            r.player.start("satip://channel", 0).unwrap();
            r.player.set_audio(2);
        }),
    ];
    let routes = [
        (AudioRoute::PlatformPcm, vec![pcm_entry()]),
        (
            AudioRoute::PlatformBitstream,
            vec![pcm_entry(), bitstream_entry("ac3", 6)],
        ),
        (AudioRoute::DevicePcm, vec![]),
    ];
    for (route, entries) in routes {
        for (name, live, trigger) in &triggers {
            let what = format!("{name} on {route:?}");
            let mut rig = route_rig(entries.clone(), *live, vec![]);
            rig.player.start("satip://channel", 0).unwrap();
            rig.player.set_audio(2);
            rig.play_on(0.05);
            assert_eq!(rig.player.audio_route(), Some(route), "before {what}");
            let before = rig.player.reading().feed.unwrap().position_secs;
            trigger(&mut rig);
            let events = rig.play_on(0.1);
            if !name.contains("reconnect") {
                let lowest = positions(&events).into_iter().fold(f64::MAX, f64::min);
                assert!(
                    lowest >= before - 0.1,
                    "{what}: the position fell from {before} to {lowest}"
                );
            }
            assert!(
                !events.iter().any(|e| matches!(e, PlayerEvent::Failed(_))),
                "{what}: {events:?}"
            );
            assert_eq!(rig.player.audio_route(), Some(route), "after {what}");
            assert_eq!(
                rig.device_opens() > 0,
                route == AudioRoute::DevicePcm,
                "{what}: {:?}",
                rig.player.log()
            );
            let fed = rig.last_fed().map(|f| f.0);
            match route {
                AudioRoute::PlatformPcm => assert_eq!(fed.as_deref(), Some("pcm_s16le")),
                AudioRoute::PlatformBitstream => assert_eq!(fed.as_deref(), Some("ac3")),
                AudioRoute::DevicePcm => assert_eq!(fed, None),
            }
        }
    }
}
