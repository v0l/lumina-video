#![cfg(all(
    feature = "ffmpeg",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::ffmpeg_media::FfmpegDemuxerProvider;
use lumina_video_core::media_backend::{
    ticks_to_duration, Demuxer, DemuxerProvider, MediaError, StreamKind, REQUEST_DEADLINE,
};
use lumina_video_core::media_decoder::MediaVideoDecoder;
use lumina_video_core::video::VideoDecoderBackend;

#[derive(Debug, Clone)]
struct Request {
    path: String,
    agent: String,
    connection: String,
    range: Option<(u64, u64)>,
}

type Playlist = Box<dyn Fn(usize) -> String + Send + Sync>;

#[derive(Default)]
struct Options {
    playlists: BTreeMap<String, Playlist>,
    cut_once: Vec<String>,
    cut_always: Vec<String>,
    hang: Vec<String>,
    trickle: Vec<String>,
    no_ranges: bool,
    missing: Vec<String>,
}

struct Server {
    port: u16,
    log: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn url(&self, name: &str) -> String {
        format!("http://127.0.0.1:{}/{name}", self.port)
    }

    fn requests(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }

    fn paths(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.path).collect()
    }

    fn assert_only_lumina(&self) {
        let requests = self.requests();
        assert!(!requests.is_empty());
        for r in &requests {
            assert!(
                r.agent.starts_with("lumina-video/"),
                "a request not from lumina: {r:?}"
            );
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn respond(mut stream: TcpStream, dir: &Path, options: &Options, state: &Shared) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let path = first
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .trim_start_matches('/')
        .to_string();
    let mut agent = String::new();
    let mut connection = String::new();
    let mut range = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("user-agent") {
            agent = value.trim().to_string();
        }
        if name.eq_ignore_ascii_case("connection") {
            connection = value.trim().to_ascii_lowercase();
        }
        if name.eq_ignore_ascii_case("range") {
            range = value
                .trim()
                .strip_prefix("bytes=")
                .and_then(|r| r.split_once('-'))
                .map(|(a, b)| (a.parse().unwrap_or(0), b.parse().unwrap_or(u64::MAX)));
        }
    }
    state.log.lock().unwrap().push(Request {
        path: path.clone(),
        agent,
        connection,
        range,
    });
    let name = path.split('?').next().unwrap_or("").to_string();
    let seen = {
        let mut counts = state.counts.lock().unwrap();
        let n = counts.entry(name.clone()).or_default();
        n.fetch_add(1, Ordering::Relaxed)
    };
    let body = match options.playlists.get(&name) {
        Some(make) => Some(make(seen).into_bytes()),
        None => std::fs::read(dir.join(&name)).ok(),
    };
    let Some(body) = body.filter(|_| !options.missing.contains(&name)) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let total = body.len();
    let range = range.filter(|_| !options.no_ranges && !options.cut_always.contains(&name));
    let (status, slice) = match range {
        Some((from, to)) => {
            let from = (from as usize).min(total);
            let to = (to as usize).saturating_add(1).min(total).max(from);
            (
                format!(
                    "206 Partial Content\r\nContent-Range: bytes {from}-{}/{total}",
                    to.saturating_sub(1)
                ),
                body[from..to].to_vec(),
            )
        }
        None => ("200 OK".to_string(), body),
    };
    let kind = match name.as_str() {
        "listing" => "Content-Type: application/vnd.apple.mpegurl\r\n",
        _ => "",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{kind}Content-Length: {}\r\nConnection: close\r\n\r\n",
        slice.len()
    );
    if options.hang.contains(&name) {
        let _ = stream.write_all(&slice[..slice.len() / 3]);
        while !state.stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        return;
    }
    if options.trickle.contains(&name) {
        for byte in slice.chunks(1) {
            if state.stop.load(Ordering::Relaxed) || stream.write_all(byte).is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        return;
    }
    let cut = options.cut_always.contains(&name) || (seen == 0 && options.cut_once.contains(&name));
    let send = if cut { slice.len() / 3 } else { slice.len() };
    let _ = stream.write_all(&slice[..send]);
}

#[derive(Default)]
struct Shared {
    log: Arc<Mutex<Vec<Request>>>,
    counts: Mutex<BTreeMap<String, AtomicUsize>>,
    stop: Arc<AtomicBool>,
}

fn serve(dir: PathBuf, options: Options) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(Shared::default());
    let options = Arc::new(options);
    let server = Server {
        port,
        log: Arc::clone(&shared.log),
        stop: Arc::clone(&shared.stop),
    };
    let stop = Arc::clone(&server.stop);
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            let Ok((stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            stream.set_nonblocking(false).ok();
            let (dir, options, shared) = (dir.clone(), Arc::clone(&options), Arc::clone(&shared));
            std::thread::spawn(move || respond(stream, &dir, &options, &shared));
        }
    });
    server
}

const FPS: f64 = 25.0;

fn ffmpeg(dir: &Path, args: &[&str]) {
    assert!(common::ffmpeg_available(), "ffmpeg missing");
    let ok = Command::new("ffmpeg")
        .current_dir(dir)
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg {args:?}");
}

fn source_args(seconds: u32) -> [String; 2] {
    [
        format!("testsrc=s=320x180:r=25:d={seconds}"),
        format!("sine=frequency=440:sample_rate=48000:duration={seconds}"),
    ]
}

fn hls(dir: &Path, seconds: u32, name: &str, extra: &[&str]) {
    let [video, audio] = source_args(seconds);
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &video,
        "-f",
        "lavfi",
        "-i",
        &audio,
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-g",
        "25",
        "-bf",
        "0",
        "-c:a",
        "aac",
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_list_size",
        "0",
    ];
    args.extend_from_slice(extra);
    let playlist = format!("{name}.m3u8");
    args.push(&playlist);
    ffmpeg(dir, &args);
}

fn lines_of(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap()
}

#[derive(Default)]
struct Read {
    video: Vec<f64>,
    audio: Vec<f64>,
    error: Option<String>,
}

fn open(url: &str) -> Box<dyn Demuxer> {
    FfmpegDemuxerProvider.open(url).expect("open")
}

fn read_up_to(demuxer: &mut dyn Demuxer, video_packets: usize) -> Read {
    let mut out = Read::default();
    let until = Instant::now() + Duration::from_secs(40);
    while out.video.len() < video_packets && Instant::now() < until {
        match demuxer.read() {
            Ok(Some(p)) => {
                let stream = demuxer.info().streams[p.stream].clone();
                let at = p
                    .dts
                    .and_then(|t| ticks_to_duration(t, stream.time_base))
                    .expect("timestamp")
                    .as_secs_f64();
                match stream.kind {
                    StreamKind::Video => out.video.push(at),
                    StreamKind::Audio => out.audio.push(at),
                    _ => {}
                }
            }
            Ok(None) => break,
            Err(MediaError::Decode(why)) | Err(MediaError::Open(why)) => {
                out.error = Some(why);
                break;
            }
            Err(e) => {
                out.error = Some(e.to_string());
                break;
            }
        }
    }
    out
}

fn assert_continuous(times: &[f64], step: f64) {
    for pair in times.windows(2) {
        let gap = pair[1] - pair[0];
        assert!(
            (gap - step).abs() < step * 0.6,
            "timestamps jump by {gap:.4} s at {:.4}, expected {step:.4}",
            pair[0]
        );
    }
}

fn assert_played_through(read: &Read, seconds: u32) {
    assert_eq!(read.error, None);
    assert_eq!(read.video.len(), (seconds as f64 * FPS) as usize);
    assert_continuous(&read.video, 1.0 / FPS);
    assert!(!read.audio.is_empty());
}

#[test]
fn vod_is_fetched_by_lumina_and_plays_through() {
    let dir = common::scratch_dir("hls-fetch-vod");
    hls(&dir, 6, "vod", &["-hls_playlist_type", "vod"]);
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("vod.m3u8"));
    assert!(demuxer.can_seek() && !demuxer.is_live());
    let duration = demuxer.info().duration.expect("duration").as_secs_f64();
    assert!((duration - 6.0).abs() < 0.2, "{duration}");
    assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 6);
    server.assert_only_lumina();
    let paths = server.paths();
    for i in 0..6 {
        let segment = format!("vod{i}.ts");
        assert_eq!(
            paths.iter().filter(|p| **p == segment).count(),
            1,
            "{paths:?}"
        );
    }
}

#[test]
fn vod_seeks_to_the_segment_that_holds_the_target() {
    let dir = common::scratch_dir("hls-fetch-seek");
    hls(&dir, 6, "vod", &["-hls_playlist_type", "vod"]);
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("vod.m3u8"));
    let origin = demuxer.info().origin();
    let first = read_up_to(demuxer.as_mut(), 5);
    demuxer
        .seek(origin + Duration::from_millis(3500))
        .expect("seek");
    let after = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!(after.error, None);
    let from = after.video[0] - first.video[0];
    assert!((from - 3.0).abs() < 0.1, "resumed {from} s into the stream");
    let heard = after.audio[0] - first.video[0];
    assert!((heard - 3.5).abs() < 0.1, "audio resumed {heard} s in");
    assert_eq!(after.video.len(), 75);
    assert_continuous(&after.video, 1.0 / FPS);
    server.assert_only_lumina();
}

#[test]
fn a_discontinuity_keeps_timestamps_continuous() {
    let dir = common::scratch_dir("hls-fetch-disc");
    hls(&dir, 3, "a", &["-hls_playlist_type", "vod"]);
    hls(&dir, 3, "b", &["-hls_playlist_type", "vod"]);
    let tail: String = lines_of(&dir, "b.m3u8")
        .lines()
        .skip_while(|l| !l.starts_with("#EXTINF"))
        .map(|l| format!("{l}\n"))
        .collect();
    let joined = lines_of(&dir, "a.m3u8")
        .replace("#EXT-X-ENDLIST\n", &format!("#EXT-X-DISCONTINUITY\n{tail}"));
    std::fs::write(dir.join("joined.m3u8"), joined).unwrap();
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("joined.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!((read.error, read.video.len()), (None, 150));
    let frame = 1.0 / FPS;
    let steps: Vec<f64> = read.video.windows(2).map(|p| p[1] - p[0]).collect();
    assert!(
        steps.iter().all(|s| *s > frame * 0.4 && *s < frame * 2.0),
        "{steps:?}"
    );
    let uneven = steps.iter().filter(|s| (*s - frame).abs() > 0.001).count();
    assert!(uneven <= 1, "{steps:?}");
    assert!(read.audio.windows(2).all(|p| p[1] > p[0]));
    assert_eq!(demuxer.hls().expect("counters").report().discontinuities, 1);
    server.assert_only_lumina();
}

#[test]
fn the_decoder_reports_the_fetch_counts_in_media_info() {
    let dir = common::scratch_dir("hls-fetch-info");
    hls(&dir, 3, "v", &["-hls_playlist_type", "vod"]);
    let server = serve(dir.clone(), Options::default());
    let providers = lumina_video_core::ffmpeg_media::providers();
    let decoder =
        MediaVideoDecoder::open(&server.url("v.m3u8"), Arc::new(providers)).expect("open");
    let report = decoder
        .media_info()
        .expect("media info")
        .snapshot()
        .hls
        .expect("hls report");
    assert!(report.fetched_by_lumina && report.bytes > 0, "{report:?}");
}

#[test]
fn a_page_that_is_not_a_playlist_is_not_read_as_segment_addresses() {
    let dir = common::scratch_dir("hls-fetch-html");
    std::fs::write(
        dir.join("v.m3u8"),
        "<html>\n<body>\nnot found\n</body>\n</html>\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let error = FfmpegDemuxerProvider
        .open(&server.url("v.m3u8"))
        .err()
        .expect("an error")
        .to_string();
    assert!(error.contains("not an HLS playlist"), "{error}");
    assert_eq!(server.paths(), ["v.m3u8"]);
}

#[test]
fn an_address_without_the_extension_is_fetched_by_lumina() {
    let dir = common::scratch_dir("hls-fetch-noext");
    hls(&dir, 2, "v", &["-hls_playlist_type", "vod"]);
    std::fs::copy(dir.join("v.m3u8"), dir.join("listing")).unwrap();
    for no_ranges in [false, true] {
        let options = Options {
            no_ranges,
            ..Options::default()
        };
        let server = serve(dir.clone(), options);
        let mut demuxer = open(&server.url("listing"));
        assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 2);
        let report = demuxer.hls().expect("counters").report();
        assert!(report.fetched_by_lumina, "{report:?}");
        assert_eq!(report.segments, 2, "{report:?}");
    }
}

#[test]
fn every_ffmpeg_hls_open_asks_the_server_to_close_the_connection() {
    let dir = common::scratch_dir("hls-fetch-close");
    hls(&dir, 2, "v", &["-hls_playlist_type", "vod"]);
    std::fs::copy(dir.join("v.m3u8"), dir.join("listing")).unwrap();
    type Opener = fn(&str);
    let demux: Opener = |url| drop(open(url));
    let probe: Opener = |url| {
        drop(lumina_video_core::stream_probe::probe(
            url,
            Duration::from_secs(5),
        ))
    };
    let cases = [
        ("demuxer, no extension", "listing", demux),
        ("probe, no extension", "listing", probe),
    ];
    for (case, address, opener) in cases {
        let options = Options {
            no_ranges: true,
            ..Options::default()
        };
        let server = serve(dir.clone(), options);
        opener(&server.url(address));
        let by_ffmpeg: Vec<Request> = server
            .requests()
            .into_iter()
            .filter(|r| !r.agent.starts_with("lumina-video/"))
            .collect();
        assert!(!by_ffmpeg.is_empty(), "{case}: FFmpeg asked for nothing");
        for request in by_ffmpeg {
            assert_eq!(request.connection, "close", "{case}: {request:?}");
        }
    }
}

#[test]
fn fmp4_segments_get_their_init_segment_once() {
    let dir = common::scratch_dir("hls-fetch-fmp4");
    hls(
        &dir,
        4,
        "f",
        &[
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
        ],
    );
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("f.m3u8"));
    assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 4);
    server.assert_only_lumina();
    let paths = server.paths();
    assert_eq!(
        paths.iter().filter(|p| *p == "init.mp4").count(),
        1,
        "{paths:?}"
    );
}

#[test]
fn byte_ranges_are_asked_for_as_listed() {
    for (kind, no_ranges) in [
        ("mpegts", false),
        ("fmp4", false),
        ("mpegts", true),
        ("fmp4", true),
    ] {
        let dir = common::scratch_dir(&format!("hls-fetch-range-{kind}-{no_ranges}"));
        hls(
            &dir,
            4,
            "r",
            &[
                "-hls_playlist_type",
                "vod",
                "-hls_segment_type",
                kind,
                "-hls_flags",
                "single_file",
            ],
        );
        assert!(lines_of(&dir, "r.m3u8").contains("#EXT-X-BYTERANGE:"));
        let options = Options {
            no_ranges,
            ..Options::default()
        };
        let server = serve(dir.clone(), options);
        let mut demuxer = open(&server.url("r.m3u8"));
        assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 4);
        server.assert_only_lumina();
        let ranged = server
            .requests()
            .iter()
            .filter(|r| r.range.is_some())
            .count();
        assert!(ranged >= 4, "{kind}: {:?}", server.requests());
    }
}

fn window(source: &str, first: usize, count: usize, end: bool) -> String {
    let entries: Vec<&str> = source
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .collect();
    let mut body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
    );
    for name in entries.iter().skip(first).take(count) {
        body.push_str(&format!("#EXTINF:1.000000,\n{name}\n"));
    }
    if end {
        body.push_str("#EXT-X-ENDLIST\n");
    }
    body
}

fn live(dir: &Path, make: impl Fn(&str, usize) -> String + Send + Sync + 'static) -> Server {
    let source = lines_of(dir, "v.m3u8");
    let mut options = Options::default();
    options.playlists.insert(
        "live.m3u8".into(),
        Box::new(move |fetch| make(&source, fetch)),
    );
    serve(dir.to_path_buf(), options)
}

#[test]
fn live_reloads_the_playlist_and_ends_at_the_end_of_list() {
    let dir = common::scratch_dir("hls-fetch-live");
    hls(&dir, 8, "v", &[]);
    let server = live(&dir, |source, fetch| {
        let published = (3 + fetch).min(8);
        let first = published.saturating_sub(5);
        window(source, first, published - first, published == 8)
    });
    let mut demuxer = open(&server.url("live.m3u8"));
    assert!(demuxer.is_live() && !demuxer.can_seek());
    assert!(demuxer.seek(Duration::from_secs(2)).is_err());
    assert_eq!(demuxer.info().duration, None);
    assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 8);
    server.assert_only_lumina();
    let paths = server.paths();
    assert!(
        paths.iter().filter(|p| *p == "live.m3u8").count() >= 5,
        "{paths:?}"
    );
}

#[test]
fn a_live_join_starts_three_segments_from_the_edge() {
    let dir = common::scratch_dir("hls-fetch-edge");
    hls(&dir, 8, "v", &[]);
    let server = live(&dir, |source, _| window(source, 0, 8, false));
    let _demuxer = open(&server.url("live.m3u8"));
    let first = server.paths().into_iter().find(|p| p.ends_with(".ts"));
    assert_eq!(first.as_deref(), Some("v5.ts"));
}

#[test]
fn a_live_join_just_before_a_discontinuity_plays_across_it() {
    let dir = common::scratch_dir("hls-fetch-edge-disc");
    hls(&dir, 8, "v", &[]);
    let server = live(&dir, |source, fetch| {
        window(source, 0, 8, fetch > 0).replace(
            "#EXTINF:1.000000,\nv6.ts",
            "#EXT-X-DISCONTINUITY\n#EXTINF:1.000000,\nv6.ts",
        )
    });
    let mut demuxer = open(&server.url("live.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!((read.error, read.video.len()), (None, 75));
    assert!(read
        .video
        .windows(2)
        .all(|p| p[1] > p[0] && p[1] - p[0] < 2.0 / FPS));
    let first = server.paths().into_iter().find(|p| p.ends_with(".ts"));
    assert_eq!(first.as_deref(), Some("v5.ts"));
}

#[test]
fn huge_durations_in_a_playlist_do_not_panic() {
    let dir = common::scratch_dir("hls-fetch-huge");
    hls(&dir, 2, "v", &["-hls_playlist_type", "vod"]);
    std::fs::write(
        dir.join("huge.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:18446744073709551615\n#EXTINF:10000000000000000000,\nv0.ts\n#EXTINF:10000000000000000000,\nv1.ts\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("huge.m3u8"));
    let origin = demuxer.info().origin();
    demuxer.seek(origin + Duration::from_secs(1)).expect("seek");
    assert_eq!(read_up_to(demuxer.as_mut(), usize::MAX).error, None);
}

#[test]
fn a_raised_cancel_flag_ends_a_wait_for_the_next_live_segment() {
    let dir = common::scratch_dir("hls-fetch-cancel");
    hls(&dir, 3, "v", &[]);
    let server = live(&dir, |source, _| window(source, 0, 3, false));
    let cancel = Arc::new(AtomicBool::new(false));
    let mut demuxer = FfmpegDemuxerProvider
        .open_cancellable(&server.url("live.m3u8"), Arc::clone(&cancel))
        .expect("open");
    let raised = Arc::clone(&cancel);
    let timer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        raised.store(true, Ordering::Relaxed);
        Instant::now()
    });
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    let raised_at = timer.join().unwrap();
    assert!(read.error.expect("an error").contains("cancelled"));
    assert!(raised_at.elapsed() < Duration::from_secs(1));
}

#[test]
fn a_playlist_at_the_top_of_the_sequence_range_is_read() {
    let body = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{}\n#EXTINF:1,\na.ts\n#EXTINF:1,\nb.ts\n",
        u64::MAX
    );
    let media = lumina_video_core::media_info::parse_hls_media("http://h/v.m3u8", &body);
    assert_eq!(media.segment_count(), 2);
}

#[test]
fn falling_behind_the_window_rejoins_and_keeps_the_stream_clock() {
    let dir = common::scratch_dir("hls-fetch-behind");
    hls(&dir, 12, "v", &[]);
    let server = live(&dir, |source, fetch| match fetch {
        0 => window(source, 0, 3, false),
        _ => window(source, 8, 4, true),
    });
    let mut demuxer = open(&server.url("live.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!((read.error, read.video.len()), (None, 150));
    let jumps: Vec<f64> = read
        .video
        .windows(2)
        .map(|p| p[1] - p[0])
        .filter(|gap| (gap - 1.0 / FPS).abs() > 0.001)
        .collect();
    assert!(
        jumps.len() == 1 && (jumps[0] - 6.04).abs() < 0.1,
        "{jumps:?}"
    );
    let paths = server.paths();
    assert!(paths.contains(&"v11.ts".to_string()), "{paths:?}");
    assert!(!paths.contains(&"v5.ts".to_string()), "{paths:?}");
    assert_eq!(demuxer.hls().expect("counters").report().skipped, 6);
    server.assert_only_lumina();
}

#[test]
fn a_live_segment_that_is_gone_is_left_out_and_the_stream_goes_on() {
    let dir = common::scratch_dir("hls-fetch-gone");
    hls(&dir, 3, "v", &[]);
    let source = lines_of(&dir, "v.m3u8");
    let options = Options {
        missing: vec!["v1.ts".into()],
        playlists: BTreeMap::from([(
            "live.m3u8".to_string(),
            Box::new(move |fetch: usize| window(&source, 0, 3, fetch > 0)) as Playlist,
        )]),
        ..Options::default()
    };
    let server = serve(dir.clone(), options);
    let mut demuxer = open(&server.url("live.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!((read.error, read.video.len()), (None, 50));
    let report = demuxer.hls().expect("counters").report();
    assert_eq!((report.segments, report.skipped), (2, 1), "{report:?}");
    server.assert_only_lumina();
}

#[test]
fn a_stalled_live_playlist_is_counted_and_ends_with_the_reason() {
    let dir = common::scratch_dir("hls-fetch-stall");
    hls(&dir, 3, "v", &[]);
    let server = live(&dir, |source, _| window(source, 0, 3, false));
    let mut demuxer = open(&server.url("live.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    let why = read.error.expect("an error");
    assert!(why.contains("no new segment"), "{why}");
    assert_eq!(demuxer.hls().expect("counters").report().stalls, 1);
}

#[test]
fn a_restarted_media_sequence_is_joined_again() {
    let dir = common::scratch_dir("hls-fetch-restart");
    hls(&dir, 6, "v", &[]);
    let server = live(&dir, |source, fetch| match fetch {
        0 => window(source, 0, 3, false).replace("SEQUENCE:0", "SEQUENCE:500"),
        _ => window(source, 3, 3, true).replace("SEQUENCE:3", "SEQUENCE:0"),
    });
    let mut demuxer = open(&server.url("live.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!((read.error, read.video.len()), (None, 150));
    let report = demuxer.hls().expect("counters").report();
    assert_eq!(
        (report.segments, report.discontinuities),
        (6, 1),
        "{report:?}"
    );
}

#[test]
fn a_cut_segment_is_resumed_and_counted_as_a_retry() {
    let dir = common::scratch_dir("hls-fetch-cut");
    hls(&dir, 4, "v", &["-hls_playlist_type", "vod"]);
    let options = Options {
        cut_once: vec!["v1.ts".into()],
        ..Options::default()
    };
    let server = serve(dir.clone(), options);
    let mut demuxer = open(&server.url("v.m3u8"));
    assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 4);
    let report = demuxer.hls().expect("counters").report();
    assert_eq!((report.segments, report.retries), (4, 1), "{report:?}");
    let again: Vec<Request> = server
        .requests()
        .into_iter()
        .filter(|r| r.path == "v1.ts")
        .collect();
    assert!(again.len() == 2 && again[1].range.is_some(), "{again:?}");
}

#[test]
fn a_live_segment_that_breaks_every_time_is_dropped_and_the_stream_goes_on() {
    let dir = common::scratch_dir("hls-fetch-broken");
    hls(
        &dir,
        3,
        "v",
        &[
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
        ],
    );
    let entries = lines_of(&dir, "v.m3u8");
    let options = Options {
        cut_always: vec!["v1.m4s".into()],
        playlists: BTreeMap::from([(
            "live.m3u8".to_string(),
            Box::new(move |fetch: usize| {
                window(&entries, 0, 3, fetch > 0).replace(
                    "#EXT-X-TARGETDURATION:1\n",
                    "#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n",
                )
            }) as Playlist,
        )]),
        ..Options::default()
    };
    let server = serve(dir.clone(), options);
    let mut demuxer = open(&server.url("live.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    assert_eq!(read.error, None);
    assert!(
        read.video.len() >= 50 && read.video.len() < 75,
        "{}",
        read.video.len()
    );
    assert!(read.video.windows(2).all(|p| p[1] > p[0]));
    let report = demuxer.hls().expect("counters").report();
    assert_eq!((report.segments, report.skipped), (2, 1), "{report:?}");
}

#[test]
fn a_stuck_open_errors_by_the_request_deadline() {
    let dir = common::scratch_dir("hls-fetch-stuck");
    hls(&dir, 3, "v", &["-hls_playlist_type", "vod"]);
    std::fs::write(
        dir.join("two.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=320x180\nv.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=640x360\nv.m3u8\n",
    )
    .unwrap();
    let entries = lines_of(&dir, "v.m3u8");
    hls(
        &dir,
        3,
        "f",
        &[
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
        ],
    );
    let fmp4_entries = lines_of(&dir, "f.m3u8");
    let cases = [
        ("playlist", "v.m3u8", "v.m3u8", false),
        ("segment", "v.m3u8", "v0.ts", false),
        ("trickled segment", "v.m3u8", "v0.ts", true),
        ("live segments", "live.m3u8", "v0.ts", false),
        ("live fmp4 init segment", "live-f.m3u8", "init.mp4", false),
        ("master, stuck variant", "two.m3u8", "v.m3u8", false),
        (
            "master, trickled segment",
            "two.m3u8",
            "v0.ts",
            true,
        ),
    ];
    let (done, results) = std::sync::mpsc::channel();
    let mut servers = Vec::new();
    for (case, address, stuck, trickle) in cases {
        let entries = entries.clone();
        let fmp4_entries = fmp4_entries.clone();
        let mut options = Options {
            playlists: BTreeMap::from([
                (
                    "live.m3u8".to_string(),
                    Box::new(move |_| window(&entries, 0, 1, false)) as Playlist,
                ),
                (
                    "live-f.m3u8".to_string(),
                    Box::new(move |_| {
                        window(&fmp4_entries, 0, 1, false).replace(
                            "#EXT-X-TARGETDURATION:1\n",
                            "#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n",
                        )
                    }) as Playlist,
                ),
            ]),
            ..Options::default()
        };
        match trickle {
            true => options.trickle = vec![stuck.into()],
            false => options.hang = vec![stuck.into()],
        }
        let server = serve(dir.clone(), options);
        let url = server.url(address);
        servers.push(server);
        let done = done.clone();
        std::thread::spawn(move || {
            let error = FfmpegDemuxerProvider.open(&url).err();
            done.send((case, error.map(|e| e.to_string()))).ok();
        });
    }
    let until = Instant::now() + REQUEST_DEADLINE + Duration::from_secs(5);
    let mut ended = BTreeMap::new();
    while ended.len() < cases.len() {
        let left = until.saturating_duration_since(Instant::now());
        let Ok((case, error)) = results.recv_timeout(left) else {
            break;
        };
        ended.insert(case, error);
    }
    for (case, ..) in cases {
        let error = ended.get(case).unwrap_or_else(|| {
            panic!("{case}: still opening past the request deadline, ended: {ended:?}")
        });
        assert!(error.is_some(), "{case}: opened");
        assert!(
            !error.as_ref().unwrap().contains("I0VYVE0zVQ"),
            "{case}: {error:?}"
        );
    }
}

#[test]
fn probing_a_live_stream_that_stops_ends_by_the_probe_timeout() {
    let dir = common::scratch_dir("hls-fetch-probe");
    hls(&dir, 3, "v", &[]);
    let server = live(&dir, |source, _| window(source, 0, 2, false));
    let started = Instant::now();
    let facts =
        lumina_video_core::stream_probe::probe(&server.url("live.m3u8"), Duration::from_secs(3));
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    assert!(facts.unread.is_none());
    server.assert_only_lumina();
}

#[test]
fn a_segment_missing_from_vod_ends_with_the_reason() {
    let dir = common::scratch_dir("hls-fetch-404");
    hls(&dir, 6, "v", &["-hls_playlist_type", "vod"]);
    let options = Options {
        missing: vec!["v4.ts".into()],
        ..Options::default()
    };
    let server = serve(dir.clone(), options);
    let mut demuxer = open(&server.url("v.m3u8"));
    let read = read_up_to(demuxer.as_mut(), usize::MAX);
    let why = read.error.expect("an error");
    assert!(why.contains("404") && why.contains("segment 4"), "{why}");
}

#[test]
fn a_master_with_one_muxed_variant_is_fetched_by_lumina() {
    let dir = common::scratch_dir("hls-fetch-master");
    hls(&dir, 4, "v", &["-hls_playlist_type", "vod"]);
    std::fs::write(
        dir.join("master.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=320x180\nv.m3u8\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let url = server.url("master.m3u8");
    for url in [
        url.clone(),
        lumina_video_core::hls_open::with_wanted_height(&url, Some(180)),
    ] {
        let mut demuxer = open(&url);
        assert_played_through(&read_up_to(demuxer.as_mut(), usize::MAX), 4);
        assert_eq!(demuxer.hls().expect("counters").report().segments, 4);
    }
    server.assert_only_lumina();
}

#[test]
fn a_variant_asked_for_is_fetched_from_the_next_segment_without_reopening() {
    let dir = common::scratch_dir("hls-fetch-switch");
    hls(&dir, 8, "low", &["-hls_playlist_type", "vod"]);
    hls(&dir, 8, "high", &["-hls_playlist_type", "vod"]);
    std::fs::write(
        dir.join("master.m3u8"),
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=320x180\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1800000,RESOLUTION=640x360\nhigh.m3u8\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("master.m3u8"));
    let variants = demuxer.variants().expect("two variants");
    assert_eq!((variants.fetching(), variants.variants().len()), (0, 2));
    let video = demuxer.info().best(StreamKind::Video).expect("video").index;
    let mut pts = Vec::new();
    let mut tagged = Vec::new();
    let mut asked = None;
    while let Some(packet) = demuxer.read().expect("read") {
        if packet.stream != video {
            continue;
        }
        pts.push(packet.pts.expect("pts"));
        let tag = packet.payload.variant().map(|v| v.variant);
        if tagged.last() != Some(&tag) {
            tagged.push(tag);
        }
        if pts.len() == 10 && asked.is_none() {
            variants.request(1);
            asked = Some(1);
        }
        if pts.len() == 100 && asked == Some(1) {
            variants.request(0);
            asked = Some(0);
        }
    }
    assert_eq!(tagged, [None, Some(1), Some(0)]);
    assert_eq!(pts.len(), 200);
    pts.sort_unstable();
    assert!(pts.windows(2).all(|w| w[1] - w[0] == 3600), "{pts:?}");
    let segments: Vec<String> = server
        .paths()
        .into_iter()
        .filter(|p| p.ends_with(".ts"))
        .collect();
    assert_eq!(
        segments.len(),
        8,
        "a segment was fetched twice: {segments:?}"
    );
    server.assert_only_lumina();
}

#[test]
fn each_audio_rendition_is_a_track_and_only_the_chosen_one_is_fetched_on_from_the_switch() {
    let dir = common::scratch_dir("hls-fetch-renditions");
    hls(&dir, 12, "v", &["-hls_playlist_type", "vod", "-an"]);
    hls(&dir, 12, "en", &["-hls_playlist_type", "vod", "-vn"]);
    hls(&dir, 12, "fr", &["-hls_playlist_type", "vod", "-vn"]);
    std::fs::write(
        dir.join("master.m3u8"),
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"en.m3u8\"\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"French\",LANGUAGE=\"fr\",URI=\"fr.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=320x180,AUDIO=\"a\"\nv.m3u8\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("master.m3u8"));
    let streams = demuxer.info().streams.clone();
    let audio: Vec<_> = streams
        .iter()
        .filter(|s| s.kind == StreamKind::Audio)
        .map(|s| (s.language.as_deref(), s.default, s.index))
        .collect();
    assert_eq!(audio, [(Some("en"), true, 1), (Some("fr"), false, 2)]);
    demuxer.set_active_streams(&[0, 1]).expect("english");
    let mut heard = [Vec::new(), Vec::new(), Vec::new()];
    let read = |demuxer: &mut dyn Demuxer, video: usize, heard: &mut [Vec<f64>; 3]| {
        while heard[0].len() < video {
            let Some(p) = demuxer.read().expect("read") else {
                break;
            };
            let base = streams[p.stream].time_base;
            let Some(ticks) = p.dts.or(p.pts) else {
                continue;
            };
            let at = ticks_to_duration(ticks, base).expect("time");
            heard[p.stream].push(at.as_secs_f64());
        }
    };
    read(demuxer.as_mut(), 100, &mut heard);
    assert!(heard[2].is_empty(), "french was not asked for");
    demuxer.set_active_streams(&[0, 2]).expect("french");
    let english = heard[1].len();
    read(demuxer.as_mut(), usize::MAX, &mut heard);
    assert_eq!(heard[0].len(), 300);
    assert_eq!(heard[1].len(), english, "english was dropped");
    let switched_at = heard[0][99];
    let first = heard[2][0];
    assert!(
        (first - switched_at).abs() < 0.1,
        "french starts at {first} s, switched at {switched_at} s"
    );
    assert!(heard[2].last().unwrap() - heard[0][0] > 11.9);
    let french: Vec<String> = server
        .paths()
        .into_iter()
        .filter(|p| p.starts_with("fr") && p.ends_with(".ts"))
        .collect();
    assert!(
        !french.iter().any(|p| p == "fr1.ts"),
        "french was fetched before the switch: {french:?}"
    );
    server.assert_only_lumina();
}

#[test]
fn split_audio_and_video_stay_together_across_a_discontinuity() {
    let dir = common::scratch_dir("hls-fetch-split-disc");
    let vod = |seconds, name: &str, only: &str| {
        hls(&dir, seconds, name, &["-hls_playlist_type", "vod", only]);
    };
    vod(2, "va", "-an");
    vod(2, "vb", "-an");
    vod(3, "aa", "-vn");
    vod(2, "ab", "-vn");
    for (name, first, second) in [("video", "va", "vb"), ("audio", "aa", "ab")] {
        let tail: String = lines_of(&dir, &format!("{second}.m3u8"))
            .lines()
            .skip_while(|l| !l.starts_with("#EXTINF"))
            .map(|l| format!("{l}\n"))
            .collect();
        let joined = lines_of(&dir, &format!("{first}.m3u8"))
            .replace("#EXT-X-ENDLIST\n", &format!("#EXT-X-DISCONTINUITY\n{tail}"));
        std::fs::write(dir.join(format!("{name}.m3u8")), joined).unwrap();
    }
    std::fs::write(
        dir.join("master.m3u8"),
        "#EXTM3U\n\
         #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
         #EXT-X-STREAM-INF:BANDWIDTH=900000,AUDIO=\"a\"\nvideo.m3u8\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let mut demuxer = open(&server.url("master.m3u8"));
    let streams = demuxer.info().streams.clone();
    let mut times = [Vec::new(), Vec::new()];
    while let Some(p) = demuxer.read().expect("read") {
        if let Some(ticks) = p.pts {
            let at = ticks_to_duration(ticks, streams[p.stream].time_base).expect("time");
            times[p.stream].push(at.as_secs_f64());
        }
    }
    let after_the_gap = |times: &[f64]| {
        times
            .windows(2)
            .find(|w| w[1] - w[0] > 0.5 || w[1] < w[0] - 0.5)
            .map(|w| w[1])
    };
    let video_start = times[0][0];
    let video_resumed = times[0]
        .iter()
        .copied()
        .find(|t| *t >= video_start + 1.999)
        .expect("video goes on");
    let audio_resumed = after_the_gap(&times[1]).unwrap_or_else(|| {
        times[1]
            .iter()
            .copied()
            .find(|t| *t >= times[1][0] + 2.999)
            .expect("audio goes on")
    });
    assert!(
        (audio_resumed - video_resumed).abs() < 0.1,
        "after the discontinuity video resumes at {video_resumed} s and audio at {audio_resumed} s"
    );
}

fn encrypt_file(path: &Path, key: [u8; 16], iv: [u8; 16]) {
    use aes::cipher::generic_array::GenericArray;
    use aes::cipher::{BlockEncryptMut, KeyIvInit};
    let mut data = std::fs::read(path).unwrap();
    let padding = 16 - data.len() % 16;
    data.extend(std::iter::repeat_n(padding as u8, padding));
    let mut cipher = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into());
    for block in data.as_chunks_mut::<16>().0 {
        cipher.encrypt_block_mut(GenericArray::from_mut_slice(block));
    }
    std::fs::write(path, data).unwrap();
}

#[test]
fn aes_128_segments_are_decrypted_by_lumina() {
    let dir = common::scratch_dir("hls-fetch-aes");
    std::fs::write(dir.join("key"), [7u8; 16]).unwrap();
    std::fs::write(
        dir.join("key.info"),
        format!("key\n{}\n", dir.join("key").display()),
    )
    .unwrap();
    let encrypted = [
        "-hls_playlist_type",
        "vod",
        "-hls_key_info_file",
        "key.info",
    ];
    hls(&dir, 3, "ts", &encrypted);
    hls(
        &dir,
        3,
        "mp4",
        &[
            "-hls_playlist_type",
            "vod",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
        ],
    );
    let clear_init = lines_of(&dir, "mp4.m3u8");
    let mut sequence = 0u128;
    let mut locked = String::new();
    for line in clear_init.lines() {
        if line.starts_with("#EXT-X-MAP") {
            locked.push_str("#EXT-X-KEY:METHOD=AES-128,URI=\"key\"\n");
        }
        if !line.starts_with('#') {
            encrypt_file(&dir.join(line), [7; 16], sequence.to_be_bytes());
            sequence += 1;
        }
        locked.push_str(line);
        locked.push('\n');
    }
    assert_eq!(sequence, 3, "{locked}");
    std::fs::write(dir.join("mp4.m3u8"), locked).unwrap();
    let listed = lines_of(&dir, "ts.m3u8");
    let implicit: String = listed
        .lines()
        .map(|l| match l.split_once(",IV=") {
            Some((head, _)) => format!("{head}\n"),
            None => format!("{l}\n"),
        })
        .collect();
    assert_ne!(implicit, listed, "ffmpeg wrote no IV to take away");
    std::fs::write(dir.join("implicit.m3u8"), implicit).unwrap();
    let server = serve(dir.clone(), Options::default());
    for name in ["ts.m3u8", "implicit.m3u8", "mp4.m3u8"] {
        let mut demuxer = open(&server.url(name));
        let read = read_up_to(demuxer.as_mut(), usize::MAX);
        assert_eq!((read.error, read.video.len()), (None, 75), "{name}");
        let report = demuxer.hls().expect("counters").report();
        assert!(report.fetched_by_lumina, "{name}: {report:?}");
    }
    server.assert_only_lumina();
}

#[test]
fn an_encryption_lumina_does_not_decrypt_is_refused_with_its_name() {
    let dir = common::scratch_dir("hls-fetch-sample-aes");
    std::fs::write(
        dir.join("sample.m3u8"),
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key\"\n#EXTINF:1,\na.ts\n#EXT-X-ENDLIST\n",
    )
    .unwrap();
    let server = serve(dir.clone(), Options::default());
    let error = FfmpegDemuxerProvider
        .open(&server.url("sample.m3u8"))
        .err()
        .expect("an error")
        .to_string();
    assert!(error.contains("SAMPLE-AES"), "{error}");
}
