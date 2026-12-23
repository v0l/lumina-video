#![cfg(all(target_os = "linux", feature = "hwmedia", feature = "device-audio"))]

use std::sync::Arc;

use hwmedia::fake::{FakeBackend, Script};
use hwmedia::{
    Capabilities, ClockOwner, Codec, CodecCaps, Direction, Implementation, Media, OutputModes,
    PresentCaps, PresentTargetKind,
};
use lumina_video_core::audio_policy::OutputPreference;
use lumina_video_core::decode_open::Pin;
use lumina_video_core::playback_plan::OptionState;
use lumina_video_core::player_api::{Aspect, PlayerEvent, VideoRect};
use lumina_video_core::player_builder::{
    BuiltPlayer, PlayerBuilder, PlayerRoute, PresentedLayer, FRAMES_ROUTE, PRESENTED_ROUTE,
    ROUTE_STAGE,
};

fn clip() -> String {
    format!("{}/tests/data/bench_clip.mp4", env!("CARGO_MANIFEST_DIR"))
}

fn backend(video: &[Codec], on_a_layer: bool) -> Arc<dyn hwmedia::Backend> {
    let mut caps = Capabilities::empty("fake tv");
    for codec in video {
        let mut v = CodecCaps::new(
            Media::Video,
            Direction::Decode,
            codec.clone(),
            Implementation::Hardware,
        );
        v.max_width = 3840;
        v.max_height = 2160;
        v.max_instances = 1;
        if on_a_layer {
            v.output = OutputModes::present_only(PresentCaps {
                targets: vec![PresentTargetKind::Layer],
                clocks: vec![ClockOwner::Platform],
            });
        }
        caps.entries.push(v);
    }
    FakeBackend::shared(Script::new(caps))
}

fn null_audio() -> lumina_video_core::player_builder::LayerAudioOutput {
    Arc::new(|decoder, handle| {
        Ok(lumina_video_core::packet_audio::PacketAudio::open_null(
            decoder, handle, 1.0,
        ))
    })
}

struct Cell {
    name: &'static str,
    layer: Option<PresentedLayer>,
    route: PlayerRoute,
    refusal: Option<&'static str>,
}

fn cells() -> Vec<Cell> {
    vec![
        Cell {
            name: "no layer given",
            layer: None,
            route: PlayerRoute::Frames,
            refusal: Some("gave no platform layer"),
        },
        Cell {
            name: "a layer whose backend shows video itself",
            layer: Some(PresentedLayer::new(
                backend(&[Codec::H264, Codec::Hevc], true),
                (1920, 1080),
            )),
            route: PlayerRoute::Presented,
            refusal: None,
        },
        Cell {
            name: "a layer whose backend decodes video but only to frames",
            layer: Some(PresentedLayer::new(
                backend(&[Codec::H264], false),
                (1920, 1080),
            )),
            route: PlayerRoute::Frames,
            refusal: Some("lists no video codec it can show on a layer"),
        },
        Cell {
            name: "a layer whose backend lists nothing",
            layer: Some(PresentedLayer::new(backend(&[], true), (1920, 1080))),
            route: PlayerRoute::Frames,
            refusal: Some("lists no video codec it can show on a layer"),
        },
    ]
}

#[test]
fn every_cell_of_the_route_matrix_has_one_chosen_route_and_a_reason_for_the_other() {
    for cell in cells() {
        let mut b = PlayerBuilder::new(clip());
        if let Some(layer) = cell.layer.clone() {
            b = b.with_presented_layer(layer);
        }
        let config = b.negotiate();
        assert_eq!(config.route(), cell.route, "{}", cell.name);
        let options = config.route_options();
        assert_eq!(options.len(), 2, "{}", cell.name);
        assert!(options.iter().all(|o| o.stage == ROUTE_STAGE));
        let chosen: Vec<_> = options
            .iter()
            .filter(|o| o.state == OptionState::Chosen)
            .collect();
        assert_eq!(chosen.len(), 1, "{}: {options:?}", cell.name);
        assert_eq!(chosen[0].name, cell.route.name(), "{}", cell.name);
        assert!(options.iter().all(|o| !o.reason.is_empty()));
        let presented = options.iter().find(|o| o.name == PRESENTED_ROUTE).unwrap();
        match cell.refusal {
            Some(why) => {
                assert_eq!(presented.state, OptionState::Refused, "{}", cell.name);
                assert!(
                    presented.reason.contains(why),
                    "{}: {presented:?}",
                    cell.name
                );
            }
            None => {
                let frames = options.iter().find(|o| o.name == FRAMES_ROUTE).unwrap();
                assert_eq!(frames.state, OptionState::Alternative, "{}", cell.name);
            }
        }
    }
}

#[test]
fn a_bare_path_becomes_a_file_url_and_a_url_is_kept() {
    assert_eq!(
        PlayerBuilder::new("/media/a.mkv").negotiate().url(),
        "file:///media/a.mkv"
    );
    assert_eq!(
        PlayerBuilder::new("http://host/a.m3u8").negotiate().url(),
        "http://host/a.m3u8"
    );
}

#[test]
fn the_plan_lists_the_route_first_and_then_what_the_chosen_route_negotiated() {
    std::env::set_var("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
    std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", "/nonexistent");
    let frames = PlayerBuilder::new(clip())
        .gpu(lumina_video_core::capabilities::GpuSelection {
            pci_bus: None,
            masked: wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
        })
        .audio_preference(OutputPreference::Auto)
        .sink_max_channels(2)
        .negotiate()
        .plan()
        .unwrap();
    assert!(
        frames.iter().all(|o| o.stage != ROUTE_STAGE),
        "no layer was offered, so there is no route to choose between: {frames:?}"
    );
    assert!(
        frames.iter().any(|o| o.state == OptionState::Chosen),
        "{frames:?}"
    );

    let presented = PlayerBuilder::new(clip())
        .with_presented_layer(PresentedLayer::new(
            backend(&[Codec::H264], true),
            (1920, 1080),
        ))
        .negotiate()
        .plan()
        .unwrap();
    assert_eq!(presented[0].name, PRESENTED_ROUTE);
    assert_eq!(presented[0].state, OptionState::Chosen);
    assert!(presented.len() > 2, "{presented:?}");
    assert_ne!(
        frames.iter().map(|o| &o.name).collect::<Vec<_>>(),
        presented.iter().map(|o| &o.name).collect::<Vec<_>>(),
        "each route plans with its own capabilities"
    );
}

#[test]
fn opening_the_negotiated_config_gives_the_player_of_the_chosen_route() {
    std::env::set_var("LUMINA_DECODE", "software");
    let built = PlayerBuilder::new(clip())
        .pin_decoder(Pin::Any)
        .deliver_frames()
        .attach_audio_after_open()
        .negotiate()
        .open()
        .unwrap();
    assert!(matches!(built, BuiltPlayer::Frames(_)));

    let layer = PresentedLayer::new(backend(&[Codec::H264], true), (1280, 720))
        .with_window("window-1")
        .with_audio_output(null_audio());
    let built = PlayerBuilder::new(clip())
        .with_presented_layer(layer)
        .aspect(Aspect::Fit)
        .video_rect(VideoRect::full((1280, 720)))
        .start_at(2)
        .negotiate()
        .open()
        .unwrap();
    let BuiltPlayer::Presented(mut session) = built else {
        panic!("the layer route was negotiated, so the layer player opens");
    };
    assert!(session.is_running());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut position = None;
    while position.is_none() && std::time::Instant::now() < until {
        for e in session.poll() {
            if let PlayerEvent::Position(p) = e {
                position = Some(p);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let position = position.expect("a position from the layer player");
    assert!(position >= 1.5, "it started at 2 s, got {position}");
    assert_eq!(session.video_size(), Some((1280, 720)));
    assert!(session.reading().presented.is_some());
    session.stop();
    assert!(!session.is_running());
}

#[test]
fn a_file_the_layer_cannot_show_is_refused_at_open_with_the_reason() {
    let layer = PresentedLayer::new(backend(&[Codec::Hevc], true), (1280, 720))
        .with_window("window-1")
        .with_audio_output(null_audio());
    let err = match PlayerBuilder::new(clip())
        .with_presented_layer(layer)
        .negotiate()
        .open()
    {
        Err(e) => e,
        Ok(_) => panic!("an h264 file opened on a layer that lists only hevc"),
    };
    assert!(err.contains("H.264"), "{err}");
}
