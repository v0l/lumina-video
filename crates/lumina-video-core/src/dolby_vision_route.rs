use dolby_vision::rpu::dovi_rpu::DoviRpu;
use dolby_vision::rpu::ConversionMode;

use crate::colour::{DolbyVisionInfo, DolbyVisionProfile};

const HEVC_NAL_UNSPEC62: u8 = 62;
const HEVC_NAL_UNSPEC63: u8 = 63;
const PROFILE_8_HDR10_BASE: u8 = 1;
const ANNEX_B_START: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DolbyVisionRoute {
    AsIs(DolbyVisionInfo),
    ConvertTo81(DolbyVisionInfo),
}

impl DolbyVisionRoute {
    pub fn plan(info: DolbyVisionInfo) -> DolbyVisionRoute {
        if info.profile == DolbyVisionProfile::P7 {
            DolbyVisionRoute::ConvertTo81(info)
        } else {
            DolbyVisionRoute::AsIs(info)
        }
    }

    pub fn sent(&self) -> DolbyVisionInfo {
        match *self {
            DolbyVisionRoute::AsIs(info) => info,
            DolbyVisionRoute::ConvertTo81(info) => DolbyVisionInfo {
                profile: DolbyVisionProfile::P8,
                el_present: false,
                bl_compatibility_id: PROFILE_8_HDR10_BASE,
                ..info
            },
        }
    }

    pub fn label(&self) -> String {
        match self {
            DolbyVisionRoute::AsIs(info) => format!("{}, sent as is", info.label()),
            DolbyVisionRoute::ConvertTo81(info) => format!(
                "{}, enhancement layer dropped and sent as {}",
                info.label(),
                self.sent().label()
            ),
        }
    }
}

fn nal_header(nal: &[u8]) -> Option<(u8, u8)> {
    let (a, b) = (*nal.first()?, *nal.get(1)?);
    Some(((a >> 1) & 0x3f, ((a & 0x01) << 5) | (b >> 3)))
}

fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let mut end = starts.get(n + 1).map_or(data.len(), |next| next - 3);
            while end > s && data[end - 1] == 0 {
                end -= 1;
            }
            &data[s..end]
        })
        .collect()
}

pub fn convert_access_unit_to_81(annex_b: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(annex_b.len());
    for nal in split_annex_b(annex_b) {
        let Some((kind, layer)) = nal_header(nal) else {
            continue;
        };
        if layer > 0 || kind == HEVC_NAL_UNSPEC63 {
            continue;
        }
        out.extend_from_slice(&ANNEX_B_START);
        if kind == HEVC_NAL_UNSPEC62 {
            let mut rpu = DoviRpu::parse_unspec62_nalu(nal).map_err(|e| format!("RPU: {e}"))?;
            rpu.convert_with_mode(ConversionMode::To81)
                .map_err(|e| format!("RPU to 8.1: {e}"))?;
            out.extend_from_slice(
                &rpu.write_hevc_unspec62_nalu()
                    .map_err(|e| format!("RPU write: {e}"))?,
            );
        } else {
            out.extend_from_slice(nal);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(profile: DolbyVisionProfile, el: bool, compat: u8) -> DolbyVisionInfo {
        DolbyVisionInfo {
            profile,
            level: 6,
            rpu_present: true,
            el_present: el,
            bl_present: true,
            bl_compatibility_id: compat,
            inferred: false,
        }
    }

    #[test]
    fn profile_7_is_sent_as_single_layer_8_1_and_others_as_they_are() {
        let p7 = DolbyVisionRoute::plan(info(DolbyVisionProfile::P7, true, 6));
        let sent = p7.sent();
        assert_eq!(
            (sent.profile, sent.el_present, sent.bl_compatibility_id),
            (DolbyVisionProfile::P8, false, 1)
        );
        assert!(
            p7.label().contains("enhancement layer dropped"),
            "{}",
            p7.label()
        );
        for p in [DolbyVisionProfile::P5, DolbyVisionProfile::P8] {
            let r = DolbyVisionRoute::plan(info(p, false, 1));
            assert_eq!(r.sent(), info(p, false, 1));
        }
    }

    fn profile_7_rpu(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        let raw = std::fs::read(path).unwrap();
        let rpu = DoviRpu::parse_unspec62_nalu(&raw).unwrap();
        assert_eq!(rpu.dovi_profile, 7);
        rpu.write_hevc_unspec62_nalu().unwrap()
    }

    #[test]
    fn an_access_unit_loses_its_enhancement_layer_and_its_rpu_becomes_8_1() {
        for fixture in ["dovi_tool_fel_orig.bin", "dovi_tool_mel_orig.bin"] {
            let base_slice = [0x02u8, 0x01, 0xaa, 0xbb];
            let el_slice = [0x02u8, 0x09, 0xcc];
            let unspec63 = [0x7eu8, 0x01, 0xdd];
            let rpu = profile_7_rpu(fixture);
            let mut au = Vec::new();
            for nal in [&base_slice[..], &el_slice[..], &unspec63[..], &rpu[..]] {
                au.extend_from_slice(&ANNEX_B_START);
                au.extend_from_slice(nal);
            }
            let out = convert_access_unit_to_81(&au).unwrap();
            let nals = split_annex_b(&out);
            assert_eq!(nals.len(), 2, "{fixture}");
            assert_eq!(nals[0], &base_slice[..]);
            let converted = DoviRpu::parse_unspec62_nalu(nals[1]).unwrap();
            assert_eq!(converted.dovi_profile, 8, "{fixture}");
        }
    }

    #[test]
    fn a_broken_rpu_is_an_error_with_the_reason() {
        let mut au = ANNEX_B_START.to_vec();
        au.extend_from_slice(&[0x7c, 0x01, 0x19, 0x08, 0x09, 0x00]);
        assert!(convert_access_unit_to_81(&au)
            .unwrap_err()
            .starts_with("RPU"));
    }
}
