pub const AUDIO_TYPE_VISUAL_IMPAIRED_COMMENTARY: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioKind {
    Undefined,
    CleanEffects,
    HearingImpaired,
    VisualImpaired,
}

impl AudioKind {
    pub fn from_iso639_type(t: u8) -> AudioKind {
        match t {
            1 => AudioKind::CleanEffects,
            2 => AudioKind::HearingImpaired,
            3 => AudioKind::VisualImpaired,
            _ => AudioKind::Undefined,
        }
    }

    pub fn from_ac3_component(c: u8) -> AudioKind {
        match (c >> 3) & 7 {
            1 => AudioKind::CleanEffects,
            2 => AudioKind::VisualImpaired,
            3 => AudioKind::HearingImpaired,
            _ => AudioKind::Undefined,
        }
    }

    pub fn from_aac_type(t: u8) -> AudioKind {
        match t {
            0x40 => AudioKind::VisualImpaired,
            0x41 => AudioKind::HearingImpaired,
            _ => AudioKind::Undefined,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PmtAudio {
    pub pid: u16,
    pub stream_type: u8,
    pub language: Option<String>,
    pub kind: AudioKind,
}

fn descriptors(mut b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    while b.len() >= 2 {
        let len = b[1] as usize;
        let Some(body) = b.get(2..2 + len) else { break };
        out.push((b[0], body));
        b = &b[2 + len..];
    }
    out
}

pub fn parse_pmt_audio(section: &[u8]) -> Vec<PmtAudio> {
    let mut out = Vec::new();
    let Some(&0x02) = section.first() else {
        return out;
    };
    let Some(len) = section
        .get(1..3)
        .map(|b| (((b[0] & 0xF) as usize) << 8) | b[1] as usize)
    else {
        return out;
    };
    let end = (3 + len).min(section.len()).saturating_sub(4);
    let Some(info_len) = section
        .get(10..12)
        .map(|b| (((b[0] & 0xF) as usize) << 8) | b[1] as usize)
    else {
        return out;
    };
    let mut i = 12 + info_len;
    while i + 5 <= end {
        let stream_type = section[i];
        let pid = (((section[i + 1] & 0x1F) as u16) << 8) | section[i + 2] as u16;
        let dlen = (((section[i + 3] & 0xF) as usize) << 8) | section[i + 4] as usize;
        let Some(d) = section.get(i + 5..(i + 5 + dlen).min(end)) else {
            break;
        };
        i += 5 + dlen;
        let mut is_audio = matches!(stream_type, 0x03 | 0x04 | 0x0F | 0x11 | 0x81 | 0x87);
        let mut language = None;
        let mut kind = AudioKind::Undefined;
        let mut typed = false;
        for (tag, body) in descriptors(d) {
            match tag {
                0x0A if body.len() >= 4 => {
                    language = Some(String::from_utf8_lossy(&body[..3]).to_string());
                    let k = AudioKind::from_iso639_type(body[3]);
                    if k != AudioKind::Undefined {
                        kind = k;
                        typed = true;
                    }
                }
                0x6A | 0x7A => {
                    is_audio = true;
                    if let Some(c) = ac3_component_type(body).filter(|_| !typed) {
                        let k = AudioKind::from_ac3_component(c);
                        if k != AudioKind::Undefined {
                            kind = k;
                        }
                    }
                }
                0x7C => {
                    is_audio = true;
                    if !typed && body.len() >= 3 && body[1] & 0x80 != 0 {
                        let k = AudioKind::from_aac_type(body[2]);
                        if k != AudioKind::Undefined {
                            kind = k;
                        }
                    }
                }
                _ => {}
            }
        }
        if is_audio {
            out.push(PmtAudio {
                pid,
                stream_type,
                language,
                kind,
            });
        }
    }
    out
}

fn ac3_component_type(body: &[u8]) -> Option<u8> {
    let flags = *body.first()?;
    (flags & 0x80 != 0).then(|| body.get(1).copied()).flatten()
}

#[derive(Default)]
pub struct PmtFinder {
    partial: std::collections::HashMap<u16, Vec<u8>>,
}

impl PmtFinder {
    pub fn push(&mut self, packet: &[u8]) -> Option<Vec<PmtAudio>> {
        if packet.len() != 188 || packet[0] != 0x47 || packet[1] & 0x80 != 0 {
            return None;
        }
        let start = packet[1] & 0x40 != 0;
        let pid = (((packet[1] & 0x1F) as u16) << 8) | packet[2] as u16;
        let control = (packet[3] >> 4) & 3;
        if control & 1 == 0 || pid < 0x20 {
            return None;
        }
        let mut at = 4;
        if control & 2 != 0 {
            at += 1 + packet[4] as usize;
        }
        let body = packet.get(at..)?;
        let buf = self.partial.entry(pid).or_default();
        if start {
            let pointer = *body.first()? as usize;
            let section = body.get(1 + pointer..)?;
            if section.first() != Some(&0x02) {
                buf.clear();
                return None;
            }
            *buf = section.to_vec();
        } else if buf.is_empty() {
            return None;
        } else {
            buf.extend_from_slice(body);
        }
        if buf.len() < 3 {
            return None;
        }
        let total = 3 + ((((buf[1] & 0xF) as usize) << 8) | buf[2] as usize);
        if total > 1024 || buf.len() < total {
            return None;
        }
        let section = std::mem::take(buf);
        let audio = parse_pmt_audio(&section[..total]);
        (!audio.is_empty()).then_some(audio)
    }
}

pub fn pid_of_track_id(id: &str) -> Option<u16> {
    let tail = id.rsplit('/').next()?;
    u16::from_str_radix(tail.trim_start_matches("0x"), 16).ok()
}

const DESCRIPTION_CODES: [&str; 4] = ["nar", "ad", "qad", "vis"];

pub fn is_commentary(title: Option<&str>) -> bool {
    title.is_some_and(|t| t.to_lowercase().contains("commentary"))
}

pub fn is_audio_description(
    language: Option<&str>,
    title: Option<&str>,
    audio_type: Option<AudioKind>,
) -> bool {
    match audio_type {
        Some(AudioKind::VisualImpaired) => return true,
        Some(AudioKind::CleanEffects | AudioKind::HearingImpaired) => return false,
        _ => {}
    }
    let code = language.map(|l| l.trim().to_lowercase());
    if code
        .as_deref()
        .is_some_and(|c| DESCRIPTION_CODES.contains(&c))
    {
        return true;
    }
    title.is_some_and(|t| {
        let t = t.to_lowercase();
        t.contains("audio description")
            || t.contains("audio described")
            || t.contains("visually impaired")
            || t.split(|c: char| !c.is_alphanumeric()).any(|w| w == "ad")
    })
}

pub fn main_track<T>(
    tracks: &[T],
    is_description: impl Fn(&T) -> bool,
    preferred: impl Fn(&T) -> bool,
    playable: impl Fn(&T) -> bool,
) -> Option<usize> {
    let main = |t: &&T| !is_description(t) && playable(t);
    let mut candidates = tracks.iter().enumerate().filter(|(_, t)| main(t));
    let first = candidates.next()?;
    if preferred(first.1) {
        return Some(first.0);
    }
    tracks
        .iter()
        .enumerate()
        .find(|(_, t)| main(t) && preferred(t))
        .map(|(i, _)| i)
        .or(Some(first.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nar_is_the_description_track_and_eng_is_not() {
        assert!(is_audio_description(Some("NAR"), None, None));
        assert!(is_audio_description(Some("nar"), None, None));
        assert!(!is_audio_description(Some("eng"), None, None));
        assert!(!is_audio_description(Some("en"), None, None));
    }

    #[test]
    fn the_pmt_audio_type_wins_over_the_language() {
        assert!(is_audio_description(
            Some("eng"),
            None,
            Some(AudioKind::VisualImpaired)
        ));
        assert!(!is_audio_description(
            Some("NAR"),
            None,
            Some(AudioKind::HearingImpaired)
        ));
        assert!(is_audio_description(
            Some("NAR"),
            None,
            Some(AudioKind::Undefined)
        ));
        assert!(!is_audio_description(
            Some("eng"),
            None,
            Some(AudioKind::Undefined)
        ));
    }

    fn pmt(streams: &[(u8, u16, Vec<u8>)]) -> Vec<u8> {
        let mut body = vec![0xE1, 0x00, 0xF0, 0x00];
        for (t, pid, d) in streams {
            body.extend_from_slice(&[*t, 0xE0 | (pid >> 8) as u8, *pid as u8]);
            body.extend_from_slice(&[0xF0 | (d.len() >> 8) as u8, d.len() as u8]);
            body.extend_from_slice(d);
        }
        let len = 5 + body.len() + 4;
        let mut s = vec![
            0x02,
            0xB0 | (len >> 8) as u8,
            len as u8,
            0x00,
            0x01,
            0xC1,
            0,
            0,
        ];
        s.extend_from_slice(&body);
        s.extend_from_slice(&[0, 0, 0, 0]);
        s
    }

    #[test]
    fn the_iso_639_audio_type_maps_0_to_3() {
        for (t, want) in [
            (0u8, AudioKind::Undefined),
            (1, AudioKind::CleanEffects),
            (2, AudioKind::HearingImpaired),
            (3, AudioKind::VisualImpaired),
        ] {
            let s = pmt(&[(0x04, 0x100, vec![0x0A, 4, b'e', b'n', b'g', t])]);
            let got = parse_pmt_audio(&s);
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].kind, want, "type {t}");
            assert_eq!(got[0].language.as_deref(), Some("eng"));
        }
    }

    #[test]
    fn an_ac3_component_type_and_an_aac_type_carry_the_mix() {
        let s = pmt(&[
            (0x06, 0x101, vec![0x6A, 2, 0x80, 0b0000_0001]),
            (0x06, 0x102, vec![0x6A, 2, 0x80, 0b0001_1001]),
            (0x06, 0x103, vec![0x6A, 2, 0x00, 0xFF]),
            (0x11, 0x104, vec![0x7C, 3, 0x58, 0x80, 0x40]),
            (0x06, 0x105, vec![0x6A, 2, 0x80, 0b0001_0001]),
        ]);
        let kinds: Vec<_> = parse_pmt_audio(&s).iter().map(|a| a.kind).collect();
        assert_eq!(
            kinds,
            [
                AudioKind::Undefined,
                AudioKind::HearingImpaired,
                AudioKind::Undefined,
                AudioKind::VisualImpaired,
                AudioKind::VisualImpaired
            ]
        );
    }

    #[test]
    fn a_service_with_the_description_first_still_names_the_main_track() {
        let s = pmt(&[
            (0x1B, 0x100, vec![]),
            (0x03, 0x101, vec![0x0A, 4, b'N', b'A', b'R', 0]),
            (0x03, 0x102, vec![0x0A, 4, b'e', b'n', b'g', 0]),
            (0x03, 0x103, vec![0x0A, 4, b'e', b'n', b'g', 3]),
        ]);
        let audio = parse_pmt_audio(&s);
        assert_eq!(audio.len(), 3);
        let is_ad = |a: &PmtAudio| is_audio_description(a.language.as_deref(), None, Some(a.kind));
        assert!(is_ad(&audio[0]) && !is_ad(&audio[1]) && is_ad(&audio[2]));
        let at = main_track(&audio, is_ad, |_| true, |_| true);
        assert_eq!(at, Some(1));
    }

    const BBC_ONE_CI_HD_PMT: &[u8] = include_bytes!("../tests/fixtures/pmt_bbc_one_ci_hd.bin");

    #[test]
    fn the_recorded_pmt_of_a_real_service_lists_the_nar_description_and_the_main_audio() {
        let audio = parse_pmt_audio(BBC_ONE_CI_HD_PMT);
        let got: Vec<_> = audio
            .iter()
            .map(|a| {
                (
                    a.pid,
                    a.stream_type,
                    a.language.clone().unwrap_or_default(),
                    a.kind,
                )
            })
            .collect();
        eprintln!("{got:?}");
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!((got[0].0, got[0].1, got[0].2.as_str()), (5305, 0x03, "NAR"));
        assert_eq!((got[1].0, got[1].1, got[1].2.as_str()), (5301, 0x06, "eng"));
        assert_eq!(got[0].3, AudioKind::Undefined);
        assert_eq!(got[1].3, AudioKind::Undefined);
        let is_ad = |a: &PmtAudio| is_audio_description(a.language.as_deref(), None, Some(a.kind));
        assert!(
            is_ad(&audio[0]),
            "the real service tags NAR with audio type 0, so the code decides"
        );
        assert!(!is_ad(&audio[1]));
    }

    #[test]
    fn a_transport_stream_capture_yields_the_pmt_audio_without_any_other_table() {
        let mut finder = PmtFinder::default();
        let mut found = None;
        for (counter, chunk) in BBC_ONE_CI_HD_PMT.chunks(183).enumerate() {
            let start = if counter == 0 { 0x40 } else { 0x00 };
            let mut p = vec![0x47, start | 0x01, 0x00, 0x10 | counter as u8, 0x00];
            p.extend_from_slice(chunk);
            p.resize(188, 0xFF);
            found = finder.push(&p).or(found);
        }
        let audio = found.expect("the PMT split over two packets is reassembled");
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].language.as_deref(), Some("NAR"));
    }

    #[test]
    fn track_ids_end_in_the_pid() {
        assert_eq!(pid_of_track_id("abc:10310/000014b9"), Some(0x14b9));
        assert_eq!(pid_of_track_id("nothing"), None);
    }

    #[test]
    fn titles_naming_a_description_count_and_plain_words_do_not() {
        assert!(is_audio_description(
            None,
            Some("English (Audio Description)"),
            None
        ));
        assert!(is_audio_description(None, Some("English AD"), None));
        assert!(!is_audio_description(None, Some("Commentary"), None));
        assert!(is_commentary(Some(
            "Commentary with directors Chris Renaud and Pierre Coffin"
        )));
        assert!(is_commentary(Some("Director's COMMENTARY")));
        assert!(!is_commentary(Some("English 7.1")));
        assert!(!is_commentary(None));
        assert!(!is_audio_description(None, Some("Dad's cut"), None));
    }

    #[test]
    fn the_main_track_skips_descriptions_and_prefers_the_language() {
        let tracks = [("NAR", true), ("fra", false), ("eng", false)];
        let pick = main_track(&tracks, |t| t.1, |t| t.0 == "eng", |_| true);
        assert_eq!(pick, Some(2));
        let pick = main_track(&tracks, |t| t.1, |t| t.0 == "deu", |_| true);
        assert_eq!(pick, Some(1));
        let only = [("NAR", true)];
        assert_eq!(main_track(&only, |t| t.1, |_| true, |_| true), None);
    }
}
