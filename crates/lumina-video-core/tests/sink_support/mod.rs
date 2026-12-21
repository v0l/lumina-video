use hwmedia::sink::{Bitstream, Eld, OutputKind, Reading, Sink, SinkReading};
use hwmedia::{Codec, CodecCaps, Direction, Implementation, Media};

pub fn platform_audio(
    codec: &str,
    max_channels: u16,
    sample_rates: &[u32],
    unverified: Option<&str>,
    object_audio: Option<bool>,
) -> CodecCaps {
    let mut caps = CodecCaps::new(
        Media::Audio,
        Direction::Decode,
        Codec::Other(codec.to_string()),
        Implementation::Hardware,
    );
    caps.max_channels = max_channels;
    caps.sample_rates = sample_rates.to_vec();
    caps.unverified = unverified.map(str::to_string);
    caps.object_audio = object_audio;
    caps
}

fn output(kind: OutputKind, name: &str, bitstream: Bitstream) -> SinkReading {
    Reading::Read(Sink {
        name: name.to_string(),
        kind,
        source: "test".to_string(),
        profile: None,
        bitstream,
    })
}

pub fn speakers(name: &str) -> SinkReading {
    output(
        OutputKind::Speakers,
        name,
        Bitstream::Absent("speakers".into()),
    )
}

pub fn no_bitstream(name: &str) -> SinkReading {
    output(
        OutputKind::Bluetooth,
        name,
        Bitstream::Absent("bluetooth".into()),
    )
}

pub fn spdif(name: &str) -> SinkReading {
    output(
        OutputKind::Spdif,
        name,
        Bitstream::Unread("the receiver is not read".into()),
    )
}

pub fn hdmi(name: &str, eld: &Eld, object_audio: Option<bool>) -> SinkReading {
    let mut reading = Sink::from_eld(OutputKind::Hdmi, name, "test", eld);
    if let (Reading::Read(sink), Some(false)) = (&mut reading, object_audio) {
        if let Bitstream::Listed(entries) = &mut sink.bitstream {
            for entry in entries {
                if entry.object_audio == Reading::Read(true) {
                    entry.object_audio = Reading::Read(false);
                }
            }
        }
    }
    reading
}
