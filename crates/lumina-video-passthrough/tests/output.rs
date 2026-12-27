#![cfg(all(target_os = "linux", feature = "alsa"))]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use lumina_video_core::audio_passthrough::{BitstreamCodec, Eld};
use lumina_video_core::audio_policy::OutputPreference;
use lumina_video_passthrough::{
    choose_output, default_output, CardReservation, DefaultOutput, HdmiPort, HeldTarget,
};
use pulseaudio::protocol::SinkInfo;

fn tv() -> Eld {
    Eld::from_sad_bytes(
        "LG TV SSCR2",
        [
            [0x0f_u8, 0x7f, 0x07],
            [0x57, 0x06, 0x00],
            [0x15, 0x07, 0x50],
            [0x67, 0x04, 0x00],
        ]
        .concat(),
    )
}

fn laptop_ports() -> Vec<HdmiPort> {
    [3, 7, 8, 9]
        .into_iter()
        .map(|device| HdmiPort {
            card: 0,
            device,
            eld: (device == 7).then(tv),
        })
        .collect()
}

fn output(card: Option<u32>, device: Option<u32>, profile: &str) -> DefaultOutput {
    DefaultOutput {
        name: "out".into(),
        card,
        device,
        profile: profile.into(),
    }
}

#[test]
fn the_default_hdmi_output_is_opened_by_its_port_index_with_its_eld() {
    let target = choose_output(
        Ok(Some(output(Some(0), Some(7), "HiFi: HDMI2: sink"))),
        &laptop_ports(),
    )
    .unwrap();
    assert_eq!(target.alsa, "hdmi:CARD=0,DEV=1");
    assert_eq!(target.card, 0);
    assert_eq!(target.pcm, Some(7));
    assert!(target.route.name.starts_with("LG TV SSCR2"));
    assert_eq!(
        target
            .route
            .refusal(BitstreamCodec::TrueHd, 48_000, OutputPreference::Auto),
        None
    );
}

#[test]
fn an_output_that_cannot_take_a_bitstream_is_refused_with_the_reason() {
    let cases = [
        (
            Ok(Some(output(Some(1), Some(0), "HiFi: Speaker: sink"))),
            "not an HDMI or S/PDIF output",
        ),
        (
            Ok(Some(output(Some(0), Some(3), "HiFi: HDMI1: sink"))),
            "not an HDMI or S/PDIF output",
        ),
        (
            Ok(Some(output(None, None, "bluez_output"))),
            "not a sound card",
        ),
        (
            Err("the server went away".to_string()),
            "the server went away",
        ),
    ];
    for (default, why) in cases {
        let refused = choose_output(default.clone(), &laptop_ports()).unwrap_err();
        assert!(refused.contains(why), "{default:?}: {refused}");
    }
    let none = choose_output(Ok(None), &[]).unwrap_err();
    assert!(none.contains("no HDMI port"), "{none}");
}

#[test]
fn without_a_sound_server_the_connected_hdmi_port_is_used() {
    let target = choose_output(Ok(None), &laptop_ports()).unwrap();
    assert_eq!(target.alsa, "hdmi:CARD=0,DEV=1");
}

#[test]
fn the_output_in_use_is_still_reported_after_the_default_moves_away() {
    let held = HeldTarget::default();
    let tv = choose_output(Ok(None), &laptop_ports()).unwrap();
    let moved = || Err("the default moved to the speakers".to_string());
    assert!(held.or_read(moved).is_err());
    let playing = held.hold(tv.clone());
    assert_eq!(held.clone().or_read(moved), Ok(tv));
    drop(playing);
    assert!(held.or_read(moved).is_err());
}

#[test]
fn an_spdif_default_output_passes_what_fits_the_link() {
    let target = choose_output(
        Ok(Some(output(Some(2), Some(1), "iec958-stereo"))),
        &laptop_ports(),
    )
    .unwrap();
    assert_eq!(target.alsa, "iec958:CARD=2");
    assert!(target
        .route
        .refusal(
            BitstreamCodec::TrueHd,
            48_000,
            OutputPreference::PreferPassthrough
        )
        .is_some());
}

#[test]
fn the_sound_servers_sink_names_its_card_and_pcm() {
    let mut sink = SinkInfo::new_dummy(1);
    sink.name = c"alsa_output.HiFi__HDMI2__sink".into();
    for (key, value) in [
        (c"alsa.card", "0"),
        (c"api.alsa.path", "hw:Generic,7"),
        (c"device.profile.name", "HiFi: HDMI2: sink"),
    ] {
        let value = std::ffi::CString::new(value).unwrap();
        sink.props.set_bytes(key, value.as_bytes_with_nul());
    }
    assert_eq!(
        default_output(&sink),
        DefaultOutput {
            name: "alsa_output.HiFi__HDMI2__sink".into(),
            card: Some(0),
            device: Some(7),
            profile: "HiFi: HDMI2: sink".into(),
        }
    );
}

struct Bus {
    daemon: Child,
    address: String,
}

impl Bus {
    fn start() -> Option<Bus> {
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut address = String::new();
        BufReader::new(daemon.stdout.take()?)
            .read_line(&mut address)
            .ok()?;
        Some(Bus {
            daemon,
            address: address.trim().to_string(),
        })
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

struct SoundServer(std::sync::mpsc::Sender<()>);

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl SoundServer {
    fn request_release(&self, priority: i32) -> bool {
        let gives = priority > -20;
        if gives {
            let _ = self.0.send(());
        }
        gives
    }
}

fn sound_server(address: &str, card: u32) -> std::thread::JoinHandle<()> {
    let (release, released) = std::sync::mpsc::channel();
    let name = format!("org.freedesktop.ReserveDevice1.Audio{card}");
    let connection = zbus::block_on(async {
        zbus::connection::Builder::address(address)
            .serve_at(
                format!("/org/freedesktop/ReserveDevice1/Audio{card}"),
                SoundServer(release),
            )
            .build()
            .await
            .unwrap()
    });
    zbus::block_on(async {
        connection
            .request_name_with_flags(
                name.as_str(),
                zbus::fdo::RequestNameFlags::ALLOW_REPLACEMENT,
            )
            .await
            .unwrap()
    });
    std::thread::spawn(move || {
        if released
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_ok()
        {
            zbus::block_on(async { connection.release_name(name.as_str()).await.unwrap() });
        }
    })
}

#[test]
fn a_card_the_sound_server_holds_is_asked_for_and_given_back() {
    let Some(bus) = Bus::start() else {
        return;
    };
    let server = sound_server(&bus.address, 0);
    let held = CardReservation::acquire_at(&bus.address, 0).unwrap();
    assert!(held.taken_from_another());
    server.join().unwrap();
    let refused = CardReservation::acquire_at(&bus.address, 0);
    assert!(refused.is_err_and(|why| why.contains("sound card 0")));
    drop(held);
    let again = CardReservation::acquire_at(&bus.address, 0).unwrap();
    assert!(!again.taken_from_another());
}
