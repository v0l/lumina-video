#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    Aac,
    Ac3,
    Eac3,
    Dts,
    DtsHd,
    TrueHd,
    Opus,
    Flac,
    Mp3,
    Vorbis,
    Pcm,
    Other,
}

impl AudioCodec {
    pub fn classify(text: &str) -> AudioCodec {
        let t = text.to_lowercase();
        let squeezed: String = t.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if squeezed.contains("truehd") || squeezed.contains("mlp") {
            AudioCodec::TrueHd
        } else if squeezed.contains("dtshd")
            || squeezed.contains("dtsma")
            || squeezed.contains("dtsx")
            || squeezed.contains("dtsuhd")
        {
            AudioCodec::DtsHd
        } else if squeezed == "ec3"
            || squeezed.contains("eac3")
            || squeezed.contains("enhancedac3")
            || squeezed.contains("ddp")
        {
            AudioCodec::Eac3
        } else if squeezed.contains("ac3")
            || squeezed.contains("dolbydigital")
            || squeezed.contains("a52")
        {
            AudioCodec::Ac3
        } else if squeezed.contains("dts")
            || squeezed.contains("dca")
            || squeezed.contains("coherentacoustics")
        {
            AudioCodec::Dts
        } else if squeezed.contains("aac")
            || squeezed.contains("mpeg4audio")
            || squeezed.contains("mp4a")
        {
            AudioCodec::Aac
        } else if squeezed.contains("opus") {
            AudioCodec::Opus
        } else if squeezed.contains("flac") {
            AudioCodec::Flac
        } else if squeezed.contains("vorbis") {
            AudioCodec::Vorbis
        } else if squeezed == "audiompeg"
            || squeezed.contains("mp3")
            || squeezed.contains("mpeglayer3")
            || squeezed.contains("mpeg1audio")
        {
            AudioCodec::Mp3
        } else if squeezed == "audioraw"
            || squeezed.contains("pcm")
            || squeezed.contains("rawaudio")
        {
            AudioCodec::Pcm
        } else {
            AudioCodec::Other
        }
    }

    pub const BITSTREAMS: [AudioCodec; 5] = [
        AudioCodec::Ac3,
        AudioCodec::Eac3,
        AudioCodec::Dts,
        AudioCodec::DtsHd,
        AudioCodec::TrueHd,
    ];

    pub fn bitstream(self) -> Option<crate::audio_passthrough::BitstreamCodec> {
        use crate::audio_passthrough::BitstreamCodec;
        match self {
            AudioCodec::Ac3 => Some(BitstreamCodec::Ac3),
            AudioCodec::Eac3 => Some(BitstreamCodec::Eac3),
            AudioCodec::Dts => Some(BitstreamCodec::Dts),
            AudioCodec::DtsHd => Some(BitstreamCodec::DtsHd),
            AudioCodec::TrueHd => Some(BitstreamCodec::TrueHd),
            _ => None,
        }
    }

    pub fn is_bitstream(self) -> bool {
        self.bitstream().is_some()
    }

    pub fn display(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Ac3 => "Dolby Digital",
            AudioCodec::Eac3 => "Dolby Digital Plus",
            AudioCodec::Dts => "DTS",
            AudioCodec::DtsHd => "DTS-HD",
            AudioCodec::TrueHd => "TrueHD",
            AudioCodec::Opus => "Opus",
            AudioCodec::Flac => "FLAC",
            AudioCodec::Mp3 => "MP3",
            AudioCodec::Vorbis => "Vorbis",
            AudioCodec::Pcm => "PCM",
            AudioCodec::Other => "Audio",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkCaps {
    pub max_channels: u32,
    pub passthrough: Vec<AudioCodec>,
    pub bitstream_channels: Vec<(AudioCodec, u32)>,
}

impl SinkCaps {
    pub fn pcm(max_channels: u32) -> SinkCaps {
        SinkCaps {
            max_channels: max_channels.max(1),
            passthrough: Vec::new(),
            bitstream_channels: Vec::new(),
        }
    }

    pub fn accepts_bitstream(&self, codec: AudioCodec) -> bool {
        self.passthrough.contains(&codec)
    }

    pub fn bitstream_limit(&self, codec: AudioCodec) -> u32 {
        self.bitstream_channels
            .iter()
            .find(|(c, _)| *c == codec)
            .map_or(self.limit(), |(_, channels)| *channels)
    }

    pub fn takes_bitstream(&self, track: &TrackDesc) -> bool {
        self.accepts_bitstream(track.codec)
    }

    pub fn maps_bitstream_down(&self, track: &TrackDesc) -> Option<u32> {
        let listed = self.bitstream_limit(track.codec);
        (self.accepts_bitstream(track.codec) && track.channels > listed).then_some(listed)
    }

    pub fn accept_bitstream(&mut self, codec: AudioCodec, max_channels: Option<u32>) {
        if !self.passthrough.contains(&codec) {
            self.passthrough.push(codec);
        }
        self.bitstream_channels.retain(|(c, _)| *c != codec);
        self.bitstream_channels
            .push((codec, max_channels.unwrap_or(u32::MAX)));
    }

    pub fn accept_route(&mut self, route: &crate::audio_passthrough::PassthroughRoute) {
        self.accept_route_with(route, OutputPreference::Auto);
    }

    pub fn accept_route_with(
        &mut self,
        route: &crate::audio_passthrough::PassthroughRoute,
        preference: OutputPreference,
    ) {
        use crate::audio_passthrough::Support;
        for codec in AudioCodec::BITSTREAMS {
            let verdict = codec.bitstream().and_then(|b| route.core_verdict(b));
            let taken = |v: &&crate::audio_passthrough::FormatVerdict| match v.support {
                Support::Yes => true,
                Support::Unknown(_) => preference == OutputPreference::PreferPassthrough,
                Support::No(_) => false,
            };
            if let Some(v) = verdict.filter(taken) {
                self.accept_bitstream(codec, v.max_channels.map(u32::from));
            }
        }
    }

    fn limit(&self) -> u32 {
        self.max_channels.max(1)
    }

    pub fn output_channels(&self, source_channels: u32) -> u32 {
        source_channels.clamp(1, self.limit())
    }

    pub fn channel_mask_candidates(&self) -> Vec<u32> {
        let limit = self.limit();
        let mut out = vec![1, 2, 6, 8];
        out.retain(|c| *c <= limit);
        if !out.contains(&limit) && limit > 1 {
            out.push(limit);
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDesc {
    pub index: u32,
    pub codec: AudioCodec,
    pub channels: u32,
    pub language: Option<String>,
    pub default: bool,
    pub object_audio: bool,
    pub description: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Playability {
    Playable { downmix: bool },
    Unavailable(String),
}

impl Playability {
    pub fn is_playable(&self) -> bool {
        matches!(self, Playability::Playable { .. })
    }
}

pub fn playability(
    track: &TrackDesc,
    sink: &SinkCaps,
    has_decoder: &dyn Fn(&TrackDesc) -> bool,
) -> Playability {
    let downmix = track.channels > sink.limit();
    let decodable = has_decoder(track);
    let as_is = sink.takes_bitstream(track);
    if !decodable && !as_is {
        if track.codec == AudioCodec::Other {
            return Playability::Unavailable("The format is not recognised".into());
        }
        return Playability::Unavailable(format!(
            "No decoder for {} and the output does not take it as is",
            track.codec.display()
        ));
    }
    Playability::Playable { downmix }
}

fn language_matches(track: &TrackDesc, preferred: Option<&str>) -> bool {
    match (preferred, track.language.as_deref()) {
        (Some(p), Some(l)) => crate::media_info::same_language(p, l),
        _ => false,
    }
}

pub fn rank_tracks(
    tracks: &[TrackDesc],
    sink: &SinkCaps,
    preferred_language: Option<&str>,
    has_decoder: &dyn Fn(&TrackDesc) -> bool,
) -> Vec<(u32, Playability)> {
    let none = |_: &TrackDesc| false;
    let decoders = Decoders {
        native: has_decoder,
        other: &none,
    };
    let plan = plan_audio(
        tracks,
        sink,
        &decoders,
        OutputPreference::Auto,
        preferred_language,
    );
    let mut rows: Vec<(u32, Playability)> = Vec::new();
    for c in &plan {
        if !rows.iter().any(|(i, _)| *i == c.track) {
            rows.push((
                c.track,
                Playability::Playable {
                    downmix: c.route == Route::DecodeDownmix,
                },
            ));
        }
    }
    for t in tracks {
        if !rows.iter().any(|(i, _)| *i == t.index) {
            rows.push((t.index, playability(t, sink, has_decoder)));
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Route {
    Passthrough,
    DecodeNative,
    DecodeOther,
    DecodeDownmix,
}

impl Route {
    pub fn cpu_cost(self) -> u8 {
        match self {
            Route::Passthrough => 0,
            Route::DecodeNative => 1,
            Route::DecodeOther => 2,
            Route::DecodeDownmix => 3,
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            Route::Passthrough => "passthrough",
            Route::DecodeNative | Route::DecodeOther => "decode",
            Route::DecodeDownmix => "decode and downmix",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tier {
    LosslessBitstream,
    LossyBitstream,
    LosslessPcm,
    LossyPcm,
    Downmix,
}

impl Tier {
    pub fn display(self) -> &'static str {
        match self {
            Tier::LosslessBitstream => "lossless bitstream",
            Tier::LossyBitstream => "lossy bitstream",
            Tier::LosslessPcm => "lossless PCM",
            Tier::LossyPcm => "lossy PCM",
            Tier::Downmix => "downmixed PCM",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OutputPreference {
    #[default]
    Auto,
    PreferPcm,
    PreferPassthrough,
}

impl OutputPreference {
    pub const ALL: [OutputPreference; 3] = [
        OutputPreference::Auto,
        OutputPreference::PreferPcm,
        OutputPreference::PreferPassthrough,
    ];

    pub fn label(self) -> &'static str {
        match self {
            OutputPreference::Auto => "Auto",
            OutputPreference::PreferPcm => "Prefer decoded PCM",
            OutputPreference::PreferPassthrough => "Prefer passthrough",
        }
    }

    pub fn index(self) -> usize {
        OutputPreference::ALL
            .iter()
            .position(|p| *p == self)
            .unwrap_or(0)
    }

    pub fn from_label(label: &str) -> Option<OutputPreference> {
        OutputPreference::ALL
            .iter()
            .copied()
            .find(|p| p.label() == label)
    }

    pub fn from_index(i: usize) -> OutputPreference {
        OutputPreference::ALL.get(i).copied().unwrap_or_default()
    }

    pub fn tier_order(self) -> [Tier; 5] {
        TIER_ORDER
            .iter()
            .find(|(p, _)| *p == self)
            .map(|(_, order)| *order)
            .unwrap_or(TIER_ORDER[0].1)
    }
}

pub const TIER_ORDER: [(OutputPreference, [Tier; 5]); 3] = [
    (
        OutputPreference::Auto,
        [
            Tier::LosslessBitstream,
            Tier::LossyBitstream,
            Tier::LosslessPcm,
            Tier::LossyPcm,
            Tier::Downmix,
        ],
    ),
    (
        OutputPreference::PreferPcm,
        [
            Tier::LosslessPcm,
            Tier::LossyPcm,
            Tier::Downmix,
            Tier::LosslessBitstream,
            Tier::LossyBitstream,
        ],
    ),
    (
        OutputPreference::PreferPassthrough,
        [
            Tier::LosslessBitstream,
            Tier::LossyBitstream,
            Tier::LosslessPcm,
            Tier::LossyPcm,
            Tier::Downmix,
        ],
    ),
];

const LOSSLESS: [AudioCodec; 4] = [
    AudioCodec::TrueHd,
    AudioCodec::DtsHd,
    AudioCodec::Flac,
    AudioCodec::Pcm,
];

fn is_lossless(codec: AudioCodec) -> bool {
    LOSSLESS.contains(&codec)
}

pub struct Decoders<'a> {
    pub native: &'a dyn Fn(&TrackDesc) -> bool,
    pub other: &'a dyn Fn(&TrackDesc) -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub track: u32,
    pub codec: AudioCodec,
    pub channels: u32,
    pub route: Route,
    pub tier: Tier,
}

fn tier_of(route: Route, codec: AudioCodec) -> Tier {
    match (route, is_lossless(codec)) {
        (Route::Passthrough, true) => Tier::LosslessBitstream,
        (Route::Passthrough, false) => Tier::LossyBitstream,
        (Route::DecodeNative | Route::DecodeOther, true) => Tier::LosslessPcm,
        (Route::DecodeNative | Route::DecodeOther, false) => Tier::LossyPcm,
        (Route::DecodeDownmix, _) => Tier::Downmix,
    }
}

fn routes_for(track: &TrackDesc, sink: &SinkCaps, decoders: &Decoders) -> Vec<Route> {
    let downmix = track.channels > sink.limit();
    let mut routes = Vec::new();
    if sink.takes_bitstream(track) {
        routes.push(Route::Passthrough);
    }
    let native = (decoders.native)(track);
    let other = (decoders.other)(track);
    if downmix {
        if native || other {
            routes.push(Route::DecodeDownmix);
        }
    } else {
        if native {
            routes.push(Route::DecodeNative);
        }
        if other {
            routes.push(Route::DecodeOther);
        }
    }
    routes
}

pub fn route_refusals(
    track: &TrackDesc,
    sink: &SinkCaps,
    decoders: &Decoders,
) -> Vec<(Route, String)> {
    let name = track.codec.display();
    let have = routes_for(track, sink, decoders);
    let mut out = Vec::new();
    if !have.contains(&Route::Passthrough) {
        let reason = if !track.codec.is_bitstream() {
            format!("{name} is not a bitstream format")
        } else {
            format!("the output does not accept {name} as a bitstream")
        };
        out.push((Route::Passthrough, reason));
    }
    let decodes = have.iter().any(|r| *r != Route::Passthrough);
    if !decodes {
        out.push((
            Route::DecodeNative,
            format!("no decoder for {name} in this build"),
        ));
    }
    out
}

pub fn opening_language(tracks: &[TrackDesc]) -> Option<&str> {
    let main = || tracks.iter().filter(|t| !t.description);
    main()
        .find(|t| t.default)
        .or_else(|| main().next())
        .or(tracks.first())?
        .language
        .as_deref()
}

pub fn language_to_open<'a>(tracks: &'a [TrackDesc], wanted: Option<&'a str>) -> Option<&'a str> {
    wanted
        .filter(|w| tracks.iter().any(|t| language_matches(t, Some(w))))
        .or_else(|| opening_language(tracks))
}

fn wanted_slot() -> &'static std::sync::RwLock<Option<String>> {
    static WANTED: std::sync::OnceLock<std::sync::RwLock<Option<String>>> =
        std::sync::OnceLock::new();
    WANTED.get_or_init(Default::default)
}

pub fn prefer_language(language: Option<&str>) {
    let language = language
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty());
    tracing::info!("audio language wanted by the user: {language:?}");
    *wanted_slot().write().unwrap_or_else(|e| e.into_inner()) = language;
}

pub fn wanted_language() -> Option<String> {
    wanted_slot()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

type PlanKey = (bool, bool, usize, u32, bool, u8, u32);

pub fn plan_audio(
    tracks: &[TrackDesc],
    sink: &SinkCaps,
    decoders: &Decoders,
    preference: OutputPreference,
    preferred_language: Option<&str>,
) -> Vec<Candidate> {
    let order = preference.tier_order();
    let mut keyed: Vec<(PlanKey, Candidate)> = Vec::new();
    for t in tracks {
        for route in routes_for(t, sink, decoders) {
            let tier = tier_of(route, t.codec);
            let tier_rank = order.iter().position(|x| *x == tier).unwrap_or(order.len());
            let heard = if route == Route::Passthrough {
                t.channels
            } else {
                t.channels.min(sink.limit())
            };
            let key = (
                t.description,
                !language_matches(t, preferred_language),
                tier_rank,
                u32::MAX - heard,
                !t.default,
                route.cpu_cost(),
                t.index,
            );
            keyed.push((
                key,
                Candidate {
                    track: t.index,
                    codec: t.codec,
                    channels: t.channels,
                    route,
                    tier,
                },
            ));
        }
    }
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, c)| c).collect()
}

pub fn track_order(
    tracks: &[TrackDesc],
    sink: &SinkCaps,
    decoders: &Decoders,
    preference: OutputPreference,
    preferred_language: Option<&str>,
) -> Vec<u32> {
    let mut order: Vec<u32> = Vec::new();
    for c in plan_audio(tracks, sink, decoders, preference, preferred_language) {
        if !order.contains(&c.track) {
            order.push(c.track);
        }
    }
    for t in tracks {
        if !order.contains(&t.index) {
            order.push(t.index);
        }
    }
    order
}

pub fn choose_track(
    tracks: &[TrackDesc],
    sink: &SinkCaps,
    preferred_language: Option<&str>,
    has_decoder: &dyn Fn(&TrackDesc) -> bool,
) -> Option<u32> {
    rank_tracks(tracks, sink, preferred_language, has_decoder)
        .into_iter()
        .find(|(_, p)| p.is_playable())
        .map(|(i, _)| i)
}

pub fn label_suffix(codec: AudioCodec, title: Option<&str>) -> Option<&'static str> {
    let atmos = title.is_some_and(|t| t.to_lowercase().contains("atmos"));
    (codec == AudioCodec::TrueHd && atmos).then_some("Atmos core")
}

pub fn sink_channel_choices(sink: &SinkCaps, source_channels: u32) -> Vec<u32> {
    let want = sink.output_channels(source_channels);
    let mut out = vec![want];
    for c in sink.channel_mask_candidates().into_iter().rev() {
        if c < want && !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(index: u32, codec: AudioCodec, channels: u32, lang: &str, default: bool) -> TrackDesc {
        TrackDesc {
            index,
            codec,
            channels,
            language: Some(lang.into()),
            default,
            object_audio: false,
            description: false,
        }
    }

    fn described(track: TrackDesc) -> TrackDesc {
        TrackDesc {
            description: true,
            ..track
        }
    }

    fn all_decoders(_: &TrackDesc) -> bool {
        true
    }

    fn lib() -> Vec<TrackDesc> {
        vec![
            t(0, AudioCodec::TrueHd, 8, "eng", true),
            t(1, AudioCodec::Ac3, 6, "eng", false),
            t(2, AudioCodec::Aac, 2, "eng", false),
        ]
    }

    #[test]
    fn stereo_sink_skips_the_first_truehd_track() {
        let pick = choose_track(&lib(), &SinkCaps::pcm(2), Some("eng"), &all_decoders);
        assert_eq!(pick, Some(2));
    }

    #[test]
    fn six_channel_sink_prefers_the_five_one_track() {
        let pick = choose_track(&lib(), &SinkCaps::pcm(6), Some("eng"), &all_decoders);
        assert_eq!(pick, Some(1));
    }

    #[test]
    fn a_sink_that_takes_truehd_as_is_may_pick_it_when_it_fits() {
        let sink = SinkCaps {
            max_channels: 8,
            passthrough: vec![AudioCodec::TrueHd],
            bitstream_channels: Vec::new(),
        };
        let pick = choose_track(&lib(), &sink, Some("eng"), &all_decoders);
        assert_eq!(pick, Some(0));
    }

    #[test]
    fn only_truehd_present_is_picked_and_downmixed() {
        let tracks = vec![t(0, AudioCodec::TrueHd, 8, "eng", true)];
        let sink = SinkCaps::pcm(2);
        assert_eq!(choose_track(&tracks, &sink, None, &all_decoders), Some(0));
        assert_eq!(
            playability(&tracks[0], &sink, &all_decoders),
            Playability::Playable { downmix: true }
        );
        assert_eq!(sink_channel_choices(&sink, 8), vec![2, 1]);
    }

    #[test]
    fn language_beats_channel_count() {
        let tracks = vec![
            t(0, AudioCodec::Ac3, 6, "eng", true),
            t(1, AudioCodec::Aac, 2, "jpn", false),
        ];
        let pick = choose_track(&tracks, &SinkCaps::pcm(6), Some("jpn"), &all_decoders);
        assert_eq!(pick, Some(1));
    }

    #[test]
    fn tracks_without_a_decoder_or_passthrough_are_unavailable_and_never_chosen() {
        let no_truehd = |t: &TrackDesc| t.codec != AudioCodec::TrueHd;
        let tracks = vec![
            t(0, AudioCodec::TrueHd, 8, "eng", true),
            t(1, AudioCodec::Aac, 2, "eng", false),
        ];
        let ranked = rank_tracks(&tracks, &SinkCaps::pcm(2), Some("eng"), &no_truehd);
        assert_eq!(ranked[0].0, 1);
        assert!(matches!(ranked[1].1, Playability::Unavailable(_)));
        let only = vec![tracks[0].clone()];
        assert_eq!(
            choose_track(&only, &SinkCaps::pcm(2), None, &no_truehd),
            None
        );
    }

    #[test]
    fn a_sink_with_zero_channels_never_panics_or_asks_for_zero() {
        let sink = SinkCaps {
            max_channels: 0,
            passthrough: Vec::new(),
            bitstream_channels: Vec::new(),
        };
        assert_eq!(sink.output_channels(6), 1);
        assert_eq!(sink_channel_choices(&sink, 6), vec![1]);
        assert!(sink.channel_mask_candidates().iter().all(|c| *c >= 1));
        let track = t(0, AudioCodec::Aac, 6, "eng", true);
        assert_eq!(
            playability(&track, &sink, &all_decoders),
            Playability::Playable { downmix: true }
        );
    }

    #[test]
    fn a_track_wider_than_the_sink_that_takes_its_format_plays_as_is_without_a_decoder() {
        let sink = SinkCaps {
            max_channels: 2,
            passthrough: vec![AudioCodec::TrueHd],
            bitstream_channels: Vec::new(),
        };
        let track = t(0, AudioCodec::TrueHd, 8, "eng", true);
        let none = |_: &TrackDesc| false;
        assert!(playability(&track, &sink, &none).is_playable());
        assert_eq!(sink.maps_bitstream_down(&track), Some(2));
        let dts = t(2, AudioCodec::Dts, 6, "eng", true);
        assert!(matches!(
            playability(&dts, &sink, &none),
            Playability::Unavailable(_)
        ));
        let stereo = t(1, AudioCodec::TrueHd, 2, "eng", true);
        assert!(playability(&stereo, &sink, &none).is_playable());
    }

    #[test]
    fn a_track_with_no_display_category_plays_when_a_decoder_takes_it() {
        let track = t(0, AudioCodec::Other, 2, "eng", true);
        let sink = SinkCaps::pcm(2);
        let takes_other = |t: &TrackDesc| t.codec == AudioCodec::Other;
        assert!(playability(&track, &sink, &takes_other).is_playable());
        let none = |_: &TrackDesc| false;
        assert!(!playability(&track, &sink, &none).is_playable());
    }

    #[test]
    fn requested_sink_channels_never_exceed_what_the_sink_listed() {
        for max in [1u32, 2, 6, 8] {
            let sink = SinkCaps::pcm(max);
            for source in [1u32, 2, 6, 8, 12] {
                for c in sink_channel_choices(&sink, source) {
                    assert!(c <= max, "asked {c} from a {max} channel sink");
                }
            }
        }
        assert_eq!(sink_channel_choices(&SinkCaps::pcm(6), 8), vec![6, 2, 1]);
    }

    #[test]
    fn classify_names_from_tags_and_caps() {
        assert_eq!(AudioCodec::classify("Dolby TrueHD"), AudioCodec::TrueHd);
        assert_eq!(AudioCodec::classify("audio/x-true-hd"), AudioCodec::TrueHd);
        assert_eq!(
            AudioCodec::classify("E-AC-3 (Enhanced AC-3)"),
            AudioCodec::Eac3
        );
        assert_eq!(AudioCodec::classify("AC-3 (ATSC A/52)"), AudioCodec::Ac3);
        assert_eq!(AudioCodec::classify("DTS-HD MA"), AudioCodec::DtsHd);
        assert_eq!(
            AudioCodec::classify("DTS Coherent Acoustics"),
            AudioCodec::Dts
        );
        assert_eq!(AudioCodec::classify("MPEG-4 AAC audio"), AudioCodec::Aac);
        assert_eq!(AudioCodec::classify("Opus"), AudioCodec::Opus);
    }

    fn receiver() -> SinkCaps {
        SinkCaps {
            max_channels: 8,
            passthrough: vec![
                AudioCodec::TrueHd,
                AudioCodec::DtsHd,
                AudioCodec::Dts,
                AudioCodec::Eac3,
                AudioCodec::Ac3,
            ],
            bitstream_channels: Vec::new(),
        }
    }

    #[test]
    fn a_bitstream_wider_than_the_sink_lists_still_passes_and_the_sink_maps_it_down() {
        let mut tv = SinkCaps::pcm(6);
        tv.accept_bitstream(AudioCodec::Eac3, Some(8));
        tv.accept_bitstream(AudioCodec::Ac3, Some(6));
        let atmos = t(0, AudioCodec::Eac3, 8, "eng", true);
        let wide_ac3 = t(1, AudioCodec::Ac3, 8, "eng", false);
        let got = plan(
            &[atmos.clone(), wide_ac3.clone()],
            &tv,
            OutputPreference::Auto,
        );
        assert_eq!(got[0], (0, Route::Passthrough, Tier::LossyBitstream));
        assert!(got.contains(&(1, Route::Passthrough, Tier::LossyBitstream)));
        let none = |_: &TrackDesc| false;
        assert!(playability(&atmos, &tv, &none).is_playable());
        assert!(playability(&wide_ac3, &tv, &none).is_playable());
        assert_eq!(tv.maps_bitstream_down(&atmos), None);
        assert_eq!(tv.maps_bitstream_down(&wide_ac3), Some(6));
        let stereo_bar = {
            let mut s = SinkCaps::pcm(2);
            s.accept_bitstream(AudioCodec::Ac3, Some(2));
            s
        };
        let film = t(0, AudioCodec::Ac3, 6, "eng", true);
        assert_eq!(
            plan(
                std::slice::from_ref(&film),
                &stereo_bar,
                OutputPreference::Auto
            )[0],
            (0, Route::Passthrough, Tier::LossyBitstream)
        );
        assert_eq!(stereo_bar.maps_bitstream_down(&film), Some(2));
        let dts = t(0, AudioCodec::Dts, 6, "eng", true);
        let d = Decoders {
            native: &none,
            other: &none,
        };
        assert_eq!(
            route_refusals(&dts, &stereo_bar, &d)[0].1,
            "the output does not accept DTS as a bitstream"
        );
    }

    fn atmos_film() -> Vec<TrackDesc> {
        vec![
            t(0, AudioCodec::TrueHd, 8, "eng", true),
            t(1, AudioCodec::Eac3, 6, "eng", false),
            t(2, AudioCodec::Ac3, 6, "eng", false),
        ]
    }

    fn dts_film() -> Vec<TrackDesc> {
        vec![
            t(0, AudioCodec::DtsHd, 8, "eng", true),
            t(1, AudioCodec::Dts, 6, "eng", false),
        ]
    }

    fn only_truehd() -> Vec<TrackDesc> {
        vec![t(0, AudioCodec::TrueHd, 8, "eng", true)]
    }

    fn ffmpeg_without_hd(t: &TrackDesc) -> bool {
        !matches!(t.codec, AudioCodec::TrueHd | AudioCodec::DtsHd)
    }

    fn plan(
        tracks: &[TrackDesc],
        sink: &SinkCaps,
        pref: OutputPreference,
    ) -> Vec<(u32, Route, Tier)> {
        let none = |_: &TrackDesc| false;
        let d = Decoders {
            native: &ffmpeg_without_hd,
            other: &none,
        };
        plan_audio(tracks, sink, &d, pref, Some("eng"))
            .into_iter()
            .map(|c| (c.track, c.route, c.tier))
            .collect()
    }

    #[test]
    fn atmos_film_on_a_pcm_only_tv_plays_the_core_decoded() {
        let got = plan(&atmos_film(), &SinkCaps::pcm(2), OutputPreference::Auto);
        assert_eq!(
            got,
            vec![
                (1, Route::DecodeDownmix, Tier::Downmix),
                (2, Route::DecodeDownmix, Tier::Downmix),
            ]
        );
    }

    #[test]
    fn atmos_film_on_a_six_channel_pcm_sink_decodes_the_lossy_core_to_pcm() {
        let got = plan(&atmos_film(), &SinkCaps::pcm(6), OutputPreference::Auto);
        assert_eq!(
            got,
            vec![
                (1, Route::DecodeNative, Tier::LossyPcm),
                (2, Route::DecodeNative, Tier::LossyPcm),
            ]
        );
    }

    #[test]
    fn atmos_film_on_a_receiver_passes_truehd_through_first_then_the_cores() {
        let got = plan(&atmos_film(), &receiver(), OutputPreference::Auto);
        assert_eq!(
            got,
            vec![
                (0, Route::Passthrough, Tier::LosslessBitstream),
                (1, Route::Passthrough, Tier::LossyBitstream),
                (2, Route::Passthrough, Tier::LossyBitstream),
                (1, Route::DecodeNative, Tier::LossyPcm),
                (2, Route::DecodeNative, Tier::LossyPcm),
            ]
        );
    }

    #[test]
    fn prefer_pcm_puts_decoded_tiers_ahead_of_the_lossy_bitstream() {
        let got = plan(&atmos_film(), &receiver(), OutputPreference::PreferPcm);
        assert_eq!(got[0], (1, Route::DecodeNative, Tier::LossyPcm));
        assert!(got.contains(&(0, Route::Passthrough, Tier::LosslessBitstream)));
        let lossless = got
            .iter()
            .position(|c| c.2 == Tier::LosslessBitstream)
            .unwrap();
        let lossy_pcm = got.iter().position(|c| c.2 == Tier::LossyPcm).unwrap();
        assert!(lossy_pcm < lossless);
    }

    #[test]
    fn prefer_passthrough_keeps_the_bitstream_tiers_first() {
        let got = plan(
            &atmos_film(),
            &receiver(),
            OutputPreference::PreferPassthrough,
        );
        assert_eq!(got[0], (0, Route::Passthrough, Tier::LosslessBitstream));
    }

    #[test]
    fn atmos_film_on_a_stereo_desktop_downmixes_the_core() {
        let got = plan(&atmos_film(), &SinkCaps::pcm(2), OutputPreference::Auto);
        assert_eq!(got[0].2, Tier::Downmix);
        assert!(got.iter().all(|c| c.0 != 0));
    }

    #[test]
    fn dts_hd_master_audio_passes_through_a_receiver_and_falls_to_the_core_on_pcm() {
        let on_receiver = plan(&dts_film(), &receiver(), OutputPreference::Auto);
        assert_eq!(
            on_receiver[0],
            (0, Route::Passthrough, Tier::LosslessBitstream)
        );
        assert_eq!(
            on_receiver[1],
            (1, Route::Passthrough, Tier::LossyBitstream)
        );
        let on_tv = plan(&dts_film(), &SinkCaps::pcm(2), OutputPreference::Auto);
        assert_eq!(on_tv, vec![(1, Route::DecodeDownmix, Tier::Downmix)]);
    }

    #[test]
    fn a_lossless_decoder_reaches_the_lossless_pcm_tier() {
        let all = |_: &TrackDesc| true;
        let none = |_: &TrackDesc| false;
        let d = Decoders {
            native: &none,
            other: &all,
        };
        let got = plan_audio(
            &only_truehd(),
            &SinkCaps::pcm(8),
            &d,
            OutputPreference::Auto,
            None,
        );
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].route, Route::DecodeOther);
        assert_eq!(got[0].tier, Tier::LosslessPcm);
    }

    #[test]
    fn only_truehd_has_a_candidate_on_a_receiver_and_none_on_a_tv_without_a_decoder() {
        let on_receiver = plan(&only_truehd(), &receiver(), OutputPreference::Auto);
        assert_eq!(
            on_receiver,
            vec![(0, Route::Passthrough, Tier::LosslessBitstream)]
        );
        let on_tv = plan(&only_truehd(), &SinkCaps::pcm(2), OutputPreference::Auto);
        assert!(on_tv.is_empty());
    }

    #[test]
    fn the_refusals_name_why_a_route_is_missing() {
        let none = |_: &TrackDesc| false;
        let d = Decoders {
            native: &none,
            other: &none,
        };
        let track = t(0, AudioCodec::TrueHd, 8, "eng", true);
        let reasons = route_refusals(&track, &SinkCaps::pcm(2), &d);
        assert_eq!(
            reasons,
            vec![
                (
                    Route::Passthrough,
                    "the output does not accept TrueHD as a bitstream".to_string()
                ),
                (
                    Route::DecodeNative,
                    "no decoder for TrueHD in this build".to_string()
                ),
            ]
        );
        let pcm_tv = SinkCaps::pcm(8);
        assert_eq!(
            route_refusals(&track, &pcm_tv, &d)[0].1,
            "the output does not accept TrueHD as a bitstream"
        );
    }

    #[test]
    fn the_opening_language_is_the_users_when_a_track_has_it_and_never_a_narration() {
        let bbc = vec![
            described(t(0, AudioCodec::Other, 2, "NAR", true)),
            t(1, AudioCodec::Other, 2, "eng", false),
            t(2, AudioCodec::Other, 2, "gle", false),
        ];
        assert_eq!(opening_language(&bbc), Some("eng"));
        assert_eq!(language_to_open(&bbc, Some("gle")), Some("gle"));
        assert_eq!(language_to_open(&bbc, Some("ga")), Some("ga"));
        assert_eq!(language_to_open(&bbc, Some("en-IE")), Some("en-IE"));
        assert_eq!(
            plan_audio(
                &bbc,
                &SinkCaps::pcm(2),
                &Decoders {
                    native: &all_decoders,
                    other: &|_| false,
                },
                OutputPreference::Auto,
                Some("ga"),
            )[0]
            .track,
            2
        );
        assert_eq!(language_to_open(&bbc, Some("deu")), Some("eng"));
        assert_eq!(language_to_open(&bbc, None), Some("eng"));
        let film = vec![
            t(0, AudioCodec::Ac3, 6, "jpn", true),
            t(1, AudioCodec::Ac3, 6, "eng", false),
        ];
        assert_eq!(language_to_open(&film, None), Some("jpn"));
        assert_eq!(language_to_open(&film, Some("eng")), Some("eng"));
        let only = vec![described(t(0, AudioCodec::Other, 2, "NAR", true))];
        assert_eq!(opening_language(&only), Some("NAR"));
    }

    #[test]
    fn a_narration_track_is_chosen_only_when_nothing_else_plays() {
        let none = |_: &TrackDesc| false;
        let all = |_: &TrackDesc| true;
        let d = Decoders {
            native: &all,
            other: &none,
        };
        let first = |tracks: &[TrackDesc], sink: &SinkCaps, language: Option<&str>| {
            plan_audio(tracks, sink, &d, OutputPreference::Auto, language)[0].track
        };
        let bbc = vec![
            described(t(0, AudioCodec::Other, 2, "NAR", true)),
            t(1, AudioCodec::Other, 2, "eng", false),
            t(2, AudioCodec::Ac3, 6, "eng", false),
        ];
        for language in [None, Some("eng"), Some("deu"), Some("nar")] {
            for (sink, best) in [(SinkCaps::pcm(2), 1), (SinkCaps::pcm(6), 2)] {
                assert_eq!(
                    first(&bbc, &sink, language),
                    best,
                    "language {language:?}, sink {} channels",
                    sink.limit()
                );
            }
        }
        let described_surround = vec![
            described(t(0, AudioCodec::Ac3, 6, "eng", true)),
            t(1, AudioCodec::Other, 2, "eng", false),
        ];
        assert_eq!(
            first(&described_surround, &SinkCaps::pcm(6), Some("eng")),
            1,
            "more channels do not make a description the main track"
        );
        let only = vec![described(t(0, AudioCodec::Other, 2, "NAR", true))];
        assert_eq!(first(&only, &SinkCaps::pcm(2), Some("eng")), 0);
    }

    #[test]
    fn tracks_are_listed_main_first_then_by_language_and_quality() {
        let none = |_: &TrackDesc| false;
        let all = |_: &TrackDesc| true;
        let d = Decoders {
            native: &all,
            other: &none,
        };
        let tracks = vec![
            described(t(0, AudioCodec::Other, 2, "NAR", true)),
            t(1, AudioCodec::Other, 2, "fra", false),
            t(2, AudioCodec::Other, 2, "eng", false),
            t(3, AudioCodec::Ac3, 6, "eng", false),
            t(4, AudioCodec::Ac3, 6, "fra", false),
        ];
        let order = track_order(
            &tracks,
            &SinkCaps::pcm(6),
            &d,
            OutputPreference::Auto,
            Some("eng"),
        );
        assert_eq!(order, vec![3, 2, 4, 1, 0]);
        let order = track_order(
            &tracks,
            &SinkCaps::pcm(6),
            &d,
            OutputPreference::Auto,
            Some("fra"),
        );
        assert_eq!(order, vec![4, 1, 3, 2, 0]);
    }

    #[test]
    fn language_leads_every_tier_and_channels_break_ties() {
        let tracks = vec![
            t(0, AudioCodec::Eac3, 6, "eng", true),
            t(1, AudioCodec::Ac3, 2, "jpn", false),
        ];
        let none = |_: &TrackDesc| false;
        let all = |_: &TrackDesc| true;
        let d = Decoders {
            native: &all,
            other: &none,
        };
        let got = plan_audio(
            &tracks,
            &SinkCaps::pcm(6),
            &d,
            OutputPreference::Auto,
            Some("jpn"),
        );
        assert_eq!(got[0].track, 1);
    }

    #[test]
    fn every_preference_orders_every_tier_once() {
        let all_tiers = [
            Tier::LosslessBitstream,
            Tier::LossyBitstream,
            Tier::LosslessPcm,
            Tier::LossyPcm,
            Tier::Downmix,
        ];
        for pref in OutputPreference::ALL {
            let order = pref.tier_order();
            for tier in all_tiers {
                assert_eq!(order.iter().filter(|t| **t == tier).count(), 1, "{pref:?}");
            }
        }
        assert_eq!(TIER_ORDER.len(), OutputPreference::ALL.len());
    }

    #[test]
    fn every_preference_has_a_label_and_round_trips_its_index() {
        for (i, pref) in OutputPreference::ALL.iter().enumerate() {
            assert_eq!(pref.index(), i);
            assert_eq!(OutputPreference::from_index(i), *pref);
            assert!(!pref.label().is_empty());
            assert_eq!(OutputPreference::from_label(pref.label()), Some(*pref));
        }
        assert_eq!(OutputPreference::from_index(99), OutputPreference::Auto);
    }

    #[test]
    fn prefer_pcm_decodes_whenever_a_decoder_exists_over_the_capability_matrix() {
        let all = |_: &TrackDesc| true;
        let none = |_: &TrackDesc| false;
        let codecs = [
            AudioCodec::Ac3,
            AudioCodec::Eac3,
            AudioCodec::Dts,
            AudioCodec::DtsHd,
            AudioCodec::TrueHd,
            AudioCodec::Aac,
        ];
        let mut cells = 0;
        for sink_channels in [1, 2, 6, 8] {
            for accepts in [false, true] {
                for (native, other) in [
                    (
                        &all as &dyn Fn(&TrackDesc) -> bool,
                        &none as &dyn Fn(&TrackDesc) -> bool,
                    ),
                    (&none, &all),
                    (&all, &all),
                ] {
                    for codec in codecs {
                        for channels in [1, 2, 6, 8] {
                            let mut sink = SinkCaps::pcm(sink_channels);
                            if accepts {
                                sink.accept_bitstream(codec, None);
                            }
                            let d = Decoders { native, other };
                            let track = t(0, codec, channels, "eng", true);
                            let got =
                                plan_audio(&[track], &sink, &d, OutputPreference::PreferPcm, None);
                            assert!(got[0].route != Route::Passthrough, "{codec:?} {channels}ch sink {sink_channels} accepts {accepts}: {got:?}");
                            cells += 1;
                        }
                    }
                }
            }
        }
        assert!(cells > 0);
    }

    #[test]
    fn every_tier_is_reached_by_a_plan() {
        let mut reached = std::collections::HashSet::new();
        let all = |_: &TrackDesc| true;
        let none = |_: &TrackDesc| false;
        let d = Decoders {
            native: &all,
            other: &none,
        };
        for sink in [SinkCaps::pcm(2), SinkCaps::pcm(8), receiver()] {
            for film in [atmos_film(), dts_film(), only_truehd()] {
                for c in plan_audio(&film, &sink, &d, OutputPreference::Auto, None) {
                    reached.insert(c.tier);
                }
            }
        }
        assert_eq!(reached.len(), 5, "{reached:?}");
    }
}
