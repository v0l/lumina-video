use crate::colour::DisplayCaps;
use crate::tonemap::{pq_eotf, pq_inverse_eotf};

const LINK_MAX_CODE: u16 = 1023;
const TOLERANCE_CODES: f32 = 2.0;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ColourPipeline {
    pub degamma: Vec<[u16; 3]>,
    pub ctm: Option<[f32; 9]>,
    pub gamma: Vec<[u16; 3]>,
}

fn ramp(blob: &[u8]) -> Vec<[u16; 3]> {
    blob.as_chunks::<8>()
        .0
        .iter()
        .map(|&[r0, r1, g0, g1, b0, b1, _, _]| {
            [
                u16::from_ne_bytes([r0, r1]),
                u16::from_ne_bytes([g0, g1]),
                u16::from_ne_bytes([b0, b1]),
            ]
        })
        .collect()
}

fn matrix(blob: &[u8]) -> Option<[f32; 9]> {
    let (words, _) = blob.as_chunks::<8>();
    let words: &[[u8; 8]; 9] = words.try_into().ok()?;
    Some(words.map(|w| {
        let raw = u64::from_ne_bytes(w);
        let magnitude = (raw & (u64::MAX >> 1)) as f64 / (1u64 << 32) as f64;
        let signed = if raw >> 63 == 1 {
            -magnitude
        } else {
            magnitude
        };
        signed as f32
    }))
}

fn lookup(lut: &[[u16; 3]], channel: usize, at: f32) -> f32 {
    let Some(last) = lut.len().checked_sub(1) else {
        return at;
    };
    let x = at.clamp(0.0, 1.0) * last as f32;
    let value = |i: usize| {
        lut.get(i.min(last))
            .and_then(|e| e.get(channel))
            .map_or(at, |&v| f32::from(v) / f32::from(u16::MAX))
    };
    let low = x.floor();
    let below = value(low as usize);
    below + (value(low as usize + 1) - below) * (x - low)
}

impl ColourPipeline {
    pub fn from_blobs(degamma: Option<&[u8]>, ctm: Option<&[u8]>, gamma: Option<&[u8]>) -> Self {
        Self {
            degamma: degamma.map(ramp).unwrap_or_default(),
            ctm: ctm.and_then(matrix),
            gamma: gamma.map(ramp).unwrap_or_default(),
        }
    }

    pub fn apply(&self, code: [f32; 3]) -> [f32; 3] {
        let [r, g, b] = code;
        let mut v = [
            lookup(&self.degamma, 0, r),
            lookup(&self.degamma, 1, g),
            lookup(&self.degamma, 2, b),
        ];
        if let Some(ctm) = self.ctm {
            let [x, y, z] = v;
            let [m0, m1, m2, m3, m4, m5, m6, m7, m8] = ctm;
            v = [
                m0 * x + m1 * y + m2 * z,
                m3 * x + m4 * y + m5 * z,
                m6 * x + m7 * y + m8 * z,
            ];
        }
        let [r, g, b] = v;
        [
            lookup(&self.gamma, 0, r),
            lookup(&self.gamma, 1, g),
            lookup(&self.gamma, 2, b),
        ]
    }

    pub fn alters_signal(&self) -> bool {
        let limit = TOLERANCE_CODES / f32::from(LINK_MAX_CODE);
        (0..=LINK_MAX_CODE).any(|code| {
            let v = f32::from(code) / f32::from(LINK_MAX_CODE);
            [[v, v, v], [v, 0.0, 0.0], [0.0, v, 0.0], [0.0, 0.0, v]]
                .into_iter()
                .any(|sent| {
                    self.apply(sent)
                        .iter()
                        .zip(sent)
                        .any(|(out, sent)| (out - sent).abs() > limit)
                })
        })
    }

    pub fn pq_light(&self, nits: [f32; 3]) -> [f32; 3] {
        self.apply(nits.map(pq_inverse_eotf)).map(pq_eotf)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputPipeline {
    pub connector: String,
    pub pipeline: ColourPipeline,
}

pub fn pq_warning(outputs: &[OutputPipeline], connector: &str) -> Option<String> {
    let pipeline = &outputs
        .iter()
        .find(|o| o.connector == connector && o.pipeline.alters_signal())?
        .pipeline;
    let white = DisplayCaps::sdr().sdr_white_nits;
    let [r, g, b] = pipeline.pq_light([white; 3]);
    Some(format!(
        "{connector} changes the HDR signal after the app (night light or gamma ramp): {white:.0} nit grey is shown as R {r:.0} G {g:.0} B {b:.0} nits"
    ))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::os::fd::{AsFd, BorrowedFd};
    use std::path::Path;

    use drm::control::{connector, crtc, Device as _};
    use drm::{ClientCapability, Device as _};

    use super::{ColourPipeline, OutputPipeline};

    struct Card(std::fs::File);

    impl AsFd for Card {
        fn as_fd(&self) -> BorrowedFd<'_> {
            self.0.as_fd()
        }
    }

    impl drm::Device for Card {}
    impl drm::control::Device for Card {}

    fn pipeline_of(card: &Card, crtc: crtc::Handle) -> std::io::Result<ColourPipeline> {
        let (mut degamma, mut ctm, mut gamma) = (None, None, None);
        for (&handle, &value) in card.get_properties(crtc)?.iter() {
            let info = card.get_property(handle)?;
            let slot = match info.name().to_bytes() {
                b"DEGAMMA_LUT" => &mut degamma,
                b"CTM" => &mut ctm,
                b"GAMMA_LUT" => &mut gamma,
                _ => continue,
            };
            if value != 0 {
                *slot = Some(card.get_property_blob(value)?);
            }
        }
        Ok(ColourPipeline::from_blobs(
            degamma.as_deref(),
            ctm.as_deref(),
            gamma.as_deref(),
        ))
    }

    fn read_card(path: &Path, out: &mut Vec<OutputPipeline>) -> std::io::Result<()> {
        let card = Card(std::fs::File::open(path)?);
        let _ = card.release_master_lock();
        card.set_client_capability(ClientCapability::Atomic, true)?;
        for &handle in card.resource_handles()?.connectors() {
            let info = card.get_connector(handle, false)?;
            if info.state() != connector::State::Connected {
                continue;
            }
            let Some(encoder) = info.current_encoder() else {
                continue;
            };
            let Some(crtc) = card.get_encoder(encoder)?.crtc() else {
                continue;
            };
            out.push(OutputPipeline {
                connector: format!("{}-{}", info.interface().as_str(), info.interface_id()),
                pipeline: pipeline_of(&card, crtc)?,
            });
        }
        Ok(())
    }

    pub fn output_pipelines(dri_dir: &Path) -> Result<Vec<OutputPipeline>, String> {
        let entries =
            std::fs::read_dir(dri_dir).map_err(|e| format!("{}: {e}", dri_dir.display()))?;
        let mut out = Vec::new();
        let mut failed = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with("card") {
                continue;
            }
            if let Err(e) = read_card(&entry.path(), &mut out) {
                failed.push(format!("{}: {e}", entry.path().display()));
            }
        }
        if out.is_empty() && !failed.is_empty() {
            return Err(failed.join(", "));
        }
        out.sort_by(|a, b| a.connector.cmp(&b.connector));
        Ok(out)
    }
}

#[cfg(target_os = "linux")]
pub use linux::output_pipelines;

#[cfg(not(target_os = "linux"))]
pub fn output_pipelines(_dri_dir: &std::path::Path) -> Result<Vec<OutputPipeline>, String> {
    Err("not read on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NIGHT_3000K: [f32; 3] = [1.0, 0.7191, 0.4282];

    fn lut_blob(scale: [f32; 3]) -> Vec<u8> {
        (0..1024u32)
            .flat_map(|i| {
                let x = i as f32 / 1023.0;
                let [r, g, b] = scale.map(|s| ((x * s * 65535.0).round() as u16).to_ne_bytes());
                [r, g, b, [0, 0]].concat()
            })
            .collect()
    }

    fn ctm_blob(m: [f64; 9]) -> Vec<u8> {
        m.iter()
            .flat_map(|&v| {
                let mut raw = (v.abs() * (1u64 << 32) as f64) as u64;
                if v < 0.0 {
                    raw |= 1 << 63;
                }
                raw.to_ne_bytes()
            })
            .collect()
    }

    #[test]
    fn a_night_light_ramp_turns_pq_white_red() {
        let night = ColourPipeline::from_blobs(None, None, Some(&lut_blob(NIGHT_3000K)));
        assert!(night.alters_signal());
        let [r, g, b] = night.pq_light([203.0; 3]);
        assert!((r - 203.0).abs() < 1.0, "{r}");
        assert!(g / r < 0.25, "{g}");
        assert!(b / r < 0.04, "{b}");
    }

    #[test]
    fn hdr_output_through_a_night_light_ramp_is_warned_about() {
        let outputs = [
            OutputPipeline {
                connector: "DP-5".into(),
                pipeline: ColourPipeline::from_blobs(None, None, Some(&lut_blob(NIGHT_3000K))),
            },
            OutputPipeline {
                connector: "HDMI-A-1".into(),
                pipeline: ColourPipeline::default(),
            },
        ];
        let warning = pq_warning(&outputs, "DP-5").expect("warning");
        assert!(warning.contains("DP-5"), "{warning}");
        assert!(warning.contains("R 203 G 39 B 5"), "{warning}");
        assert_eq!(pq_warning(&outputs, "HDMI-A-1"), None);
        assert_eq!(pq_warning(&outputs, "DP-1"), None);
    }

    #[test]
    fn every_pipeline_stage_that_changes_codes_is_seen() {
        let warm = lut_blob(NIGHT_3000K);
        let tint = ctm_blob([1.0, 0.0, 0.0, 0.0, 0.7, 0.0, 0.0, 0.0, 0.4]);
        let mix = ctm_blob([1.0, 0.0, 0.0, -0.1, 1.1, 0.0, 0.0, 0.0, 1.0]);
        for (stage, pipeline) in [
            (
                "degamma",
                ColourPipeline::from_blobs(Some(&warm), None, None),
            ),
            ("ctm", ColourPipeline::from_blobs(None, Some(&tint), None)),
            (
                "ctm mix",
                ColourPipeline::from_blobs(None, Some(&mix), None),
            ),
            ("gamma", ColourPipeline::from_blobs(None, None, Some(&warm))),
        ] {
            assert!(pipeline.alters_signal(), "{stage}");
        }
    }

    #[test]
    fn every_platform_answers_with_a_reason_when_there_is_nothing_to_read() {
        let why = output_pipelines(std::path::Path::new("/nonexistent-dri")).err();
        assert!(why.is_some_and(|w| !w.is_empty()));
    }

    #[test]
    fn an_unset_or_identity_pipeline_leaves_the_signal_alone() {
        let flat = lut_blob([1.0; 3]);
        let unit = ctm_blob([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
        assert!(!ColourPipeline::default().alters_signal());
        assert!(!ColourPipeline::from_blobs(Some(&flat), Some(&unit), Some(&flat)).alters_signal());
    }
}
