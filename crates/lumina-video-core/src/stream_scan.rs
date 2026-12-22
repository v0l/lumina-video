use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Interlace {
    #[default]
    None,
    TopFirst,
    BottomFirst,
    Mixed,
}

impl Interlace {
    pub fn is_interlaced(self) -> bool {
        self != Interlace::None
    }

    pub fn bottom_first(self) -> bool {
        self == Interlace::BottomFirst
    }

    pub fn words(self) -> &'static str {
        match self {
            Interlace::None => "Progressive",
            Interlace::TopFirst => "Interlaced, top field first",
            Interlace::BottomFirst => "Interlaced, bottom field first",
            Interlace::Mixed => "Interlaced, field order varies",
        }
    }

    pub fn from_caps(mode: Option<&str>, field_order: Option<&str>) -> Option<Interlace> {
        match mode? {
            "progressive" => Some(Interlace::None),
            "interleaved" | "mixed" => Some(match field_order {
                Some("top-field-first") => Interlace::TopFirst,
                Some("bottom-field-first") => Interlace::BottomFirst,
                _ => Interlace::Mixed,
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanCodec {
    H264,
    Mpeg2,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamFacts {
    pub container: Option<String>,
    pub video_codec: Option<String>,
    pub profile: Option<String>,
    pub level: Option<f32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f32>,
    pub interlace: Option<Interlace>,
    pub bitrate: Option<u64>,
}

impl StreamFacts {
    pub fn from_scan(scan: &VideoScan) -> StreamFacts {
        StreamFacts {
            video_codec: Some(
                match scan.codec {
                    ScanCodec::H264 => "h264",
                    ScanCodec::Mpeg2 => "mpeg2video",
                }
                .to_string(),
            ),
            profile: scan.profile.clone(),
            level: scan.level,
            width: scan.width,
            height: scan.height,
            frame_rate: scan.frame_rate,
            interlace: Some(scan.interlace),
            ..StreamFacts::default()
        }
    }
}

pub fn container_name(raw: &str) -> String {
    match raw.to_lowercase().as_str() {
        "mpegts" | "mpeg-ts" | "video/mpegts" => "MPEG-TS".into(),
        "matroska" | "mkv" => "Matroska".into(),
        "mp4" => "MP4".into(),
        _ => raw.to_string(),
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoScan {
    pub codec: ScanCodec,
    pub profile: Option<String>,
    pub level: Option<f32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f32>,
    pub interlace: Interlace,
}

#[derive(Default)]
struct Tally {
    top: bool,
    bottom: bool,
    progressive_frame: bool,
    unknown: bool,
    pending_field: Option<bool>,
}

impl Tally {
    fn field(&mut self, bottom: bool) {
        match self.pending_field.take() {
            Some(_) => {}
            None => {
                if bottom {
                    self.bottom = true;
                } else {
                    self.top = true;
                }
                self.pending_field = Some(bottom);
            }
        }
    }

    fn frame_top_first(&mut self, top_first: bool) {
        self.pending_field = None;
        if top_first {
            self.top = true;
        } else {
            self.bottom = true;
        }
    }

    fn frame_progressive(&mut self) {
        self.pending_field = None;
        self.progressive_frame = true;
    }

    fn frame_unknown(&mut self) {
        self.pending_field = None;
        self.unknown = true;
    }

    fn verdict(&self) -> Interlace {
        let interlaced = self.top || self.bottom || self.unknown;
        if !interlaced {
            return Interlace::None;
        }
        if self.unknown || (self.top && self.bottom) || self.progressive_frame {
            return Interlace::Mixed;
        }
        if self.top {
            Interlace::TopFirst
        } else {
            Interlace::BottomFirst
        }
    }
}

struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn new(escaped: &[u8]) -> Bits {
        let mut data = Vec::with_capacity(escaped.len());
        let mut zeros = 0;
        for &b in escaped {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Bits { data, pos: 0 }
    }

    fn left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    fn u(&mut self, n: usize) -> Option<u32> {
        if n > 32 || self.left() < n {
            return None;
        }
        let mut v = 0u64;
        for _ in 0..n {
            let byte = self.data[self.pos >> 3];
            v = (v << 1) | ((byte >> (7 - (self.pos & 7))) & 1) as u64;
            self.pos += 1;
        }
        Some(v as u32)
    }

    fn flag(&mut self) -> Option<bool> {
        self.u(1).map(|v| v == 1)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = if zeros == 0 { 0 } else { self.u(zeros)? as u64 };
        Some((((1u64 << zeros) - 1) + rest).min(u32::MAX as u64) as u32)
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k & 1 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }
}

fn nal_units(es: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= es.len() {
        if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut end = starts.get(k + 1).map(|n| n - 3).unwrap_or(es.len());
        while end > s && es[end - 1] == 0 {
            end -= 1;
        }
        if end > s {
            out.push(&es[s..end]);
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
struct H264Params {
    profile: u8,
    level: u8,
    log2_max_frame_num: usize,
    chroma_format: u32,
    frame_mbs_only: bool,
    width: u32,
    height: u32,
    frame_rate: Option<f32>,
    pic_struct_present: bool,
    hrd_delays: Option<(usize, usize)>,
}

fn skip_scaling_list(r: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn skip_hrd(r: &mut Bits) -> Option<(usize, usize)> {
    let cpb_cnt = r.ue()? + 1;
    r.u(8)?;
    for _ in 0..cpb_cnt.min(32) {
        r.ue()?;
        r.ue()?;
        r.u(1)?;
    }
    r.u(5)?;
    let removal = r.u(5)? as usize + 1;
    let dpb = r.u(5)? as usize + 1;
    r.u(5)?;
    Some((removal, dpb))
}

fn parse_vui(r: &mut Bits, p: &mut H264Params) -> Option<()> {
    if r.flag()? && r.u(8)? == 255 {
        r.u(32)?;
    }
    if r.flag()? {
        r.u(1)?;
    }
    if r.flag()? {
        r.u(4)?;
        if r.flag()? {
            r.u(24)?;
        }
    }
    if r.flag()? {
        r.ue()?;
        r.ue()?;
    }
    if r.flag()? {
        let units = r.u(32)?;
        let scale = r.u(32)?;
        r.u(1)?;
        if units > 0 && scale > 0 {
            p.frame_rate = Some(scale as f32 / (2.0 * units as f32));
        }
    }
    let nal = r.flag()?;
    let mut delays = None;
    if nal {
        delays = Some(skip_hrd(r)?);
    }
    if r.flag()? {
        delays = Some(skip_hrd(r)?);
    }
    if nal || delays.is_some() {
        r.u(1)?;
    }
    p.hrd_delays = delays;
    p.pic_struct_present = r.flag()?;
    Some(())
}

fn parse_sps(body: &[u8]) -> Option<H264Params> {
    let mut r = Bits::new(body);
    let mut p = H264Params {
        profile: r.u(8)? as u8,
        ..H264Params::default()
    };
    r.u(8)?;
    p.level = r.u(8)? as u8;
    r.ue()?;
    p.chroma_format = 1;
    if matches!(
        p.profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        p.chroma_format = r.ue()?;
        if p.chroma_format == 3 {
            r.u(1)?;
        }
        r.ue()?;
        r.ue()?;
        r.u(1)?;
        if r.flag()? {
            let lists = if p.chroma_format == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.flag()? {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    p.log2_max_frame_num = r.ue()? as usize + 4;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.u(1)?;
            r.se()?;
            r.se()?;
            for _ in 0..r.ue()?.min(255) {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?;
    r.u(1)?;
    let mbs_w = r.ue()? + 1;
    let map_h = r.ue()? + 1;
    p.frame_mbs_only = r.flag()?;
    if !p.frame_mbs_only {
        r.u(1)?;
    }
    r.u(1)?;
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.flag()? {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let (sub_w, sub_h) = match p.chroma_format {
        0 | 3 => (1, 1),
        2 => (2, 1),
        _ => (2, 2),
    };
    let frame_h_mul = if p.frame_mbs_only { 1 } else { 2 };
    let crop_y_unit = sub_h * frame_h_mul;
    p.width = (mbs_w * 16).saturating_sub((cl + cr) * sub_w);
    p.height = (map_h * 16 * frame_h_mul).saturating_sub((ct + cb) * crop_y_unit);
    if r.flag()? {
        let _ = parse_vui(&mut r, &mut p);
    }
    Some(p)
}

fn pic_struct_of(sei: &[u8], p: &H264Params) -> Option<u32> {
    let mut i = 0;
    while i + 2 <= sei.len() {
        let mut ptype = 0usize;
        while *sei.get(i)? == 255 {
            ptype += 255;
            i += 1;
        }
        ptype += *sei.get(i)? as usize;
        i += 1;
        let mut size = 0usize;
        while *sei.get(i)? == 255 {
            size += 255;
            i += 1;
        }
        size += *sei.get(i)? as usize;
        i += 1;
        let payload = sei.get(i..(i + size).min(sei.len()))?;
        if ptype == 1 && p.pic_struct_present {
            let mut r = Bits::new(payload);
            if let Some((removal, dpb)) = p.hrd_delays {
                r.u(removal)?;
                r.u(dpb)?;
            }
            return r.u(4);
        }
        i += size;
    }
    None
}

fn profile_name(idc: u8) -> Option<String> {
    Some(
        match idc {
            66 => "Baseline",
            77 => "Main",
            88 => "Extended",
            100 => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4 Predictive",
            _ => return None,
        }
        .to_string(),
    )
}

pub fn scan_h264(es: &[u8]) -> Option<VideoScan> {
    let mut params: Option<H264Params> = None;
    let mut tally = Tally::default();
    let mut pic_struct: Option<u32> = None;
    let mut pictures = 0;
    for nal in nal_units(es) {
        let kind = nal[0] & 0x1F;
        let body = &nal[1..];
        match kind {
            7 if params.is_none() => params = parse_sps(body),
            6 => {
                if let Some(p) = &params {
                    pic_struct = pic_struct_of(body, p).or(pic_struct);
                }
            }
            1 | 5 => {
                let Some(p) = &params else { continue };
                let mut r = Bits::new(body);
                let first_mb = r.ue();
                if first_mb != Some(0) {
                    continue;
                }
                r.ue();
                r.ue();
                if p.chroma_format == 3 {
                    r.u(2);
                }
                r.u(p.log2_max_frame_num);
                pictures += 1;
                if p.frame_mbs_only {
                    pic_struct = None;
                    continue;
                }
                let field = r.flag();
                let bottom = if field == Some(true) { r.flag() } else { None };
                match (field, bottom, pic_struct.take()) {
                    (Some(true), Some(b), _) => tally.field(b),
                    (Some(false), _, Some(3 | 5)) => tally.frame_top_first(true),
                    (Some(false), _, Some(4 | 6)) => tally.frame_top_first(false),
                    (Some(false), _, Some(0 | 7 | 8)) => tally.frame_progressive(),
                    (Some(false), _, _) => tally.frame_unknown(),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    let p = params?;
    let interlace = if p.frame_mbs_only || pictures == 0 {
        if p.frame_mbs_only {
            Interlace::None
        } else {
            Interlace::Mixed
        }
    } else {
        tally.verdict()
    };
    Some(VideoScan {
        codec: ScanCodec::H264,
        profile: profile_name(p.profile),
        level: Some(p.level as f32 / 10.0),
        width: Some(p.width),
        height: Some(p.height),
        frame_rate: p.frame_rate,
        interlace,
    })
}

fn mpeg2_frame_rate(code: u8) -> Option<f32> {
    Some(match code {
        1 => 24000.0 / 1001.0,
        2 => 24.0,
        3 => 25.0,
        4 => 30000.0 / 1001.0,
        5 => 30.0,
        6 => 50.0,
        7 => 60000.0 / 1001.0,
        8 => 60.0,
        _ => return None,
    })
}

fn mpeg2_profile(code: u8) -> Option<String> {
    Some(
        match (code >> 4) & 7 {
            1 => "High",
            2 => "Spatially Scalable",
            3 => "SNR Scalable",
            4 => "Main",
            5 => "Simple",
            _ => return None,
        }
        .to_string(),
    )
}

pub fn scan_mpeg2(es: &[u8]) -> Option<VideoScan> {
    let mut width = None;
    let mut height = None;
    let mut rate = None;
    let mut progressive_sequence = None;
    let mut profile = None;
    let mut tally = Tally::default();
    let mut i = 0;
    let mut saw_sequence = false;
    while i + 4 <= es.len() {
        if es[i] != 0 || es[i + 1] != 0 || es[i + 2] != 1 {
            i += 1;
            continue;
        }
        let code = es[i + 3];
        let body = &es[i + 4..];
        match code {
            0xB3 if body.len() >= 4 => {
                saw_sequence = true;
                width = Some(((body[0] as u32) << 4) | (body[1] as u32 >> 4));
                height = Some((((body[1] & 0xF) as u32) << 8) | body[2] as u32);
                rate = mpeg2_frame_rate(body[3] & 0xF);
            }
            0xB5 if !body.is_empty() => {
                let mut r = Bits::new(&body[..body.len().min(12)]);
                match r.u(4) {
                    Some(1) => {
                        let pl = r.u(8);
                        progressive_sequence = r.flag();
                        if let Some(pl) = pl {
                            profile = mpeg2_profile(pl as u8);
                        }
                    }
                    Some(8) => {
                        r.u(16);
                        r.u(2);
                        let structure = r.u(2);
                        let top_first = r.flag();
                        r.u(5);
                        r.u(1);
                        r.u(1);
                        let progressive_frame = r.flag();
                        match (structure, top_first, progressive_frame) {
                            (Some(1), _, _) => tally.field(false),
                            (Some(2), _, _) => tally.field(true),
                            (Some(3), _, Some(true)) => tally.frame_progressive(),
                            (Some(3), Some(t), _) => tally.frame_top_first(t),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        i += 4;
    }
    if !saw_sequence {
        return None;
    }
    let interlace = match progressive_sequence {
        Some(true) => Interlace::None,
        Some(false) => {
            let v = tally.verdict();
            if v == Interlace::None {
                Interlace::Mixed
            } else {
                v
            }
        }
        None => Interlace::Mixed,
    };
    Some(VideoScan {
        codec: ScanCodec::Mpeg2,
        profile,
        level: None,
        width,
        height,
        frame_rate: rate,
        interlace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD_1080I: &[u8] = include_bytes!("../tests/fixtures/hd_1080i_h264.bin");
    const SD_576I: &[u8] = include_bytes!("../tests/fixtures/sd_576i_mpeg2.bin");
    const BFF: &[u8] = include_bytes!("../tests/fixtures/bff_h264.bin");
    const PROG: &[u8] = include_bytes!("../tests/fixtures/prog_h264.bin");

    #[test]
    fn a_real_1080i_satellite_service_is_top_field_first_high_4_0() {
        let s = scan_h264(HD_1080I).unwrap();
        assert_eq!(s.interlace, Interlace::TopFirst);
        assert_eq!(s.profile.as_deref(), Some("High"));
        assert_eq!(s.level, Some(4.0));
        assert_eq!((s.width, s.height), (Some(1920), Some(1080)));
        assert_eq!(s.frame_rate, Some(25.0));
    }

    #[test]
    fn a_real_576i_service_is_mpeg2_top_field_first() {
        let s = scan_mpeg2(SD_576I).unwrap();
        assert_eq!(s.interlace, Interlace::TopFirst);
        assert_eq!((s.width, s.height), (Some(720), Some(576)));
        assert_eq!(s.frame_rate, Some(25.0));
        assert_eq!(s.profile.as_deref(), Some("Main"));
    }

    #[test]
    fn a_bottom_field_first_stream_is_told_apart() {
        let s = scan_h264(BFF).unwrap();
        assert_eq!(s.interlace, Interlace::BottomFirst);
        assert_eq!(s.profile.as_deref(), Some("Main"));
        assert_eq!((s.width, s.height), (Some(320), Some(180)));
    }

    #[test]
    fn a_progressive_file_is_progressive() {
        let s = scan_h264(PROG).unwrap();
        assert_eq!(s.interlace, Interlace::None);
        assert_eq!((s.width, s.height), (Some(320), Some(180)));
    }

    #[test]
    fn garbage_and_short_input_never_panic_and_find_nothing() {
        assert_eq!(scan_h264(&[]), None);
        assert_eq!(scan_mpeg2(&[]), None);
        assert_eq!(scan_h264(&[0, 0, 1, 0x67]), None);
        for cut in 0..HD_1080I.len() {
            let _ = scan_h264(&HD_1080I[..cut]);
        }
        for cut in 0..SD_576I.len() {
            let _ = scan_mpeg2(&SD_576I[..cut]);
        }
        let noise: Vec<u8> = (0..4000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let _ = scan_h264(&noise);
        let _ = scan_mpeg2(&noise);
    }

    #[test]
    fn caps_words_map_to_the_same_enum() {
        assert_eq!(
            Interlace::from_caps(Some("progressive"), None),
            Some(Interlace::None)
        );
        assert_eq!(
            Interlace::from_caps(Some("interleaved"), Some("top-field-first")),
            Some(Interlace::TopFirst)
        );
        assert_eq!(
            Interlace::from_caps(Some("interleaved"), Some("bottom-field-first")),
            Some(Interlace::BottomFirst)
        );
        assert_eq!(
            Interlace::from_caps(Some("mixed"), None),
            Some(Interlace::Mixed)
        );
        assert_eq!(Interlace::from_caps(Some("fields"), None), None);
        assert_eq!(Interlace::from_caps(None, None), None);
    }

    #[test]
    fn mixed_frames_and_fields_are_mixed() {
        let mut t = Tally::default();
        t.frame_progressive();
        t.frame_top_first(true);
        assert_eq!(t.verdict(), Interlace::Mixed);
        let mut t = Tally::default();
        t.field(false);
        t.field(true);
        t.field(false);
        t.field(true);
        assert_eq!(t.verdict(), Interlace::TopFirst);
        let mut t = Tally::default();
        t.field(true);
        t.field(false);
        assert_eq!(t.verdict(), Interlace::BottomFirst);
    }

    #[test]
    fn labels_read_as_the_panel_wants() {
        assert_eq!(Interlace::None.words(), "Progressive");
        assert_eq!(Interlace::TopFirst.words(), "Interlaced, top field first");
        assert!(Interlace::Mixed.is_interlaced());
        assert!(!Interlace::None.is_interlaced());
    }
}
