use std::collections::VecDeque;
use std::time::Duration;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::ffi;

use crate::audio::AudioSamples;
use crate::media_backend::MediaError;

const ATEMPO_MIN: f64 = 0.5;
const ATEMPO_MAX: f64 = 2.0;

struct Stretch {
    graph: ffmpeg::filter::Graph,
    stages: usize,
    rate: u32,
    channels: u16,
    origin: Duration,
    elapsed: Duration,
    input_frames: i64,
    next_input: Duration,
}

pub(crate) struct TimeStretch {
    tempo: f64,
    active: Option<Stretch>,
    ready: VecDeque<AudioSamples>,
}

fn failed(what: &str, e: impl std::fmt::Display) -> MediaError {
    MediaError::Decode(format!("time stretch {what}: {e}"))
}

fn stages_for(tempo: f64) -> usize {
    if (ATEMPO_MIN..=ATEMPO_MAX).contains(&tempo) {
        1
    } else {
        2
    }
}

fn stage_tempo(tempo: f64, stages: usize) -> f64 {
    if stages == 1 {
        tempo
    } else {
        tempo.sqrt()
    }
}

fn layout_of(channels: u16) -> ffmpeg::ChannelLayout {
    ffmpeg::ChannelLayout::default(i32::from(channels))
}

fn frames_duration(frames: f64, rate: u32) -> Duration {
    Duration::from_secs_f64(frames / f64::from(rate.max(1)))
}

impl Stretch {
    fn open(tempo: f64, first: &AudioSamples) -> Result<Self, MediaError> {
        let rate = first.sample_rate.max(1);
        let channels = first.channels.max(1);
        let stages = stages_for(tempo);
        let find = |name: &str| {
            ffmpeg::filter::find(name)
                .ok_or_else(|| failed("open", format!("this FFmpeg has no {name} filter")))
        };
        find("atempo")?;
        let mut graph = ffmpeg::filter::Graph::new();
        let layout = layout_of(channels).bits();
        let source = format!(
            "time_base=1/{rate}:sample_rate={rate}:sample_fmt=flt:channel_layout=0x{layout:x}"
        );
        graph
            .add(&find("abuffer")?, "in", &source)
            .map_err(|e| failed("source", e))?;
        graph
            .add(&find("abuffersink")?, "out", "")
            .map_err(|e| failed("sink", e))?;
        let one = format!("atempo={:.6}", stage_tempo(tempo, stages));
        let chain = vec![one; stages].join(",");
        graph
            .output("in", 0)
            .and_then(|p| p.input("out", 0))
            .and_then(|p| p.parse(&chain))
            .map_err(|e| failed("chain", e))?;
        graph.validate().map_err(|e| failed("configure", e))?;
        Ok(Self {
            graph,
            stages,
            rate,
            channels,
            origin: first.pts,
            elapsed: Duration::ZERO,
            input_frames: 0,
            next_input: first.pts,
        })
    }

    fn set_tempo(&mut self, tempo: f64) -> Result<(), MediaError> {
        let value = std::ffi::CString::new(format!("{:.6}", stage_tempo(tempo, self.stages)))
            .map_err(|e| failed("tempo", e))?;
        // SAFETY: the graph is configured and owned by self, the strings are NUL terminated, and no response buffer is asked for.
        let code = unsafe {
            ffi::avfilter_graph_send_command(
                self.graph.as_mut_ptr(),
                c"atempo".as_ptr(),
                c"tempo".as_ptr(),
                value.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
            )
        };
        if code < 0 {
            return Err(failed("tempo", ffmpeg::Error::from(code)));
        }
        Ok(())
    }

    fn feed(&mut self, samples: &AudioSamples) -> Result<(), MediaError> {
        let channels = usize::from(self.channels);
        let frames = samples.data.len() / channels;
        if frames == 0 {
            return Ok(());
        }
        let mut frame = ffmpeg::frame::Audio::new(
            ffmpeg::format::Sample::F32(ffmpeg::format::sample::Type::Packed),
            frames,
            layout_of(self.channels),
        );
        frame.set_rate(self.rate);
        frame.set_pts(Some(self.input_frames));
        for (bytes, value) in frame
            .data_mut(0)
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&samples.data)
        {
            *bytes = value.to_ne_bytes();
        }
        self.graph
            .get("in")
            .ok_or_else(|| failed("feed", "no source"))?
            .source()
            .add(&frame)
            .map_err(|e| failed("feed", e))?;
        self.input_frames += frames as i64;
        self.next_input = samples.pts + frames_duration(frames as f64, self.rate);
        Ok(())
    }

    fn finish(&mut self) -> Result<(), MediaError> {
        self.graph
            .get("in")
            .ok_or_else(|| failed("drain", "no source"))?
            .source()
            .flush()
            .map_err(|e| failed("drain", e))
    }

    fn collect(&mut self, tempo: f64, out: &mut VecDeque<AudioSamples>) -> Result<(), MediaError> {
        let channels = usize::from(self.channels);
        let labelled = (f64::from(self.rate) / tempo).round().max(1.0) as u32;
        loop {
            let mut frame = ffmpeg::frame::Audio::empty();
            let pulled = self
                .graph
                .get("out")
                .ok_or_else(|| failed("read", "no sink"))?
                .sink()
                .frame(&mut frame);
            match pulled {
                Ok(()) => {}
                Err(ffmpeg::Error::Eof) => return Ok(()),
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {
                    return Ok(())
                }
                Err(e) => return Err(failed("read", e)),
            }
            let data: Vec<f32> = frame
                .data(0)
                .as_chunks::<4>()
                .0
                .iter()
                .take(frame.samples() * channels)
                .map(|b| f32::from_ne_bytes(*b))
                .collect();
            if data.is_empty() {
                continue;
            }
            let pts = self.origin + self.elapsed;
            self.elapsed += frames_duration((data.len() / channels) as f64, labelled);
            out.push_back(AudioSamples {
                data,
                sample_rate: labelled,
                channels: self.channels,
                pts,
            });
        }
    }
}

impl TimeStretch {
    pub(crate) fn new() -> Self {
        Self {
            tempo: 1.0,
            active: None,
            ready: VecDeque::new(),
        }
    }

    pub(crate) fn set_tempo(&mut self, speed: f32) {
        if crate::media_info::validate_speed(speed).is_err() {
            return;
        }
        let tempo = f64::from(speed);
        if tempo == self.tempo {
            return;
        }
        let rebuild = self.active.as_mut().is_some_and(|active| {
            active.stages != stages_for(tempo)
                || active
                    .set_tempo(tempo)
                    .inspect_err(|e| tracing::warn!("{e}"))
                    .is_err()
        });
        if rebuild {
            self.finish();
        }
        self.tempo = tempo;
    }

    pub(crate) fn push(&mut self, samples: AudioSamples) -> Result<(), MediaError> {
        let block = frames_duration(
            (samples.data.len() / usize::from(samples.channels.max(1))) as f64,
            samples.sample_rate,
        );
        let jumped = self.active.as_ref().is_some_and(|a| {
            a.rate != samples.sample_rate
                || a.channels != samples.channels
                || a.next_input.abs_diff(samples.pts) > block
        });
        if jumped {
            self.finish();
        }
        if self.active.is_none() {
            if self.tempo == 1.0 {
                self.ready.push_back(samples);
                return Ok(());
            }
            self.active = Some(Stretch::open(self.tempo, &samples)?);
        }
        if let Some(active) = self.active.as_mut() {
            active.feed(&samples)?;
            active.collect(self.tempo, &mut self.ready)?;
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) {
        let Some(mut active) = self.active.take() else {
            return;
        };
        let drained = active
            .finish()
            .and_then(|()| active.collect(self.tempo, &mut self.ready));
        if let Err(e) = drained {
            tracing::warn!("{e}");
        }
    }

    pub(crate) fn pop(&mut self) -> Option<AudioSamples> {
        self.ready.pop_front()
    }

    pub(crate) fn flush(&mut self) {
        self.active = None;
        self.ready.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const HZ: f64 = 440.0;
    const BLOCK: usize = 1024;
    const SECONDS: usize = 20;

    fn block(index: usize, channels: u16) -> AudioSamples {
        let start = index * BLOCK;
        let data = (start..start + BLOCK)
            .flat_map(|frame| {
                let t = frame as f64 / f64::from(RATE);
                let value = (std::f64::consts::TAU * HZ * t).sin() as f32 * 0.5;
                std::iter::repeat_n(value, usize::from(channels))
            })
            .collect();
        AudioSamples {
            data,
            sample_rate: RATE,
            channels,
            pts: frames_duration(start as f64, RATE),
        }
    }

    struct Played {
        left: Vec<f32>,
        media_seconds: f64,
    }

    fn play(speeds: &[f32], channels: u16) -> Played {
        let ffmpeg_ready = ffmpeg::init();
        assert!(ffmpeg_ready.is_ok());
        let mut stretch = TimeStretch::new();
        let mut played = Played {
            left: Vec::new(),
            media_seconds: 0.0,
        };
        let blocks = SECONDS * RATE as usize / BLOCK;
        let mut next_pts = Duration::ZERO;
        let take = |stretch: &mut TimeStretch, played: &mut Played, next: &mut Duration| {
            while let Some(out) = stretch.pop() {
                assert!(
                    out.media_us().abs_diff(next.as_micros() as u64) < 100_000,
                    "media time jumps from {next:?} to {:?}",
                    out.pts
                );
                assert!(
                    out.media_us() + 1 >= next.as_micros() as u64,
                    "media time runs back from {next:?} to {:?}",
                    out.pts
                );
                *next = Duration::from_micros(out.media_end_us());
                played.media_seconds +=
                    (out.media_end_us() - out.media_us()) as f64 / 1_000_000.0;
                played
                    .left
                    .extend(out.data.iter().step_by(usize::from(channels)));
            }
        };
        for index in 0..blocks {
            if let Some(speed) = speeds.get(index * speeds.len() / blocks) {
                stretch.set_tempo(*speed);
            }
            assert!(stretch.push(block(index, channels)).is_ok());
            take(&mut stretch, &mut played, &mut next_pts);
        }
        stretch.finish();
        take(&mut stretch, &mut played, &mut next_pts);
        played
    }

    fn assert_tone_without_gaps(left: &[f32], what: &str) {
        let body = left
            .get(RATE as usize / 10..left.len().saturating_sub(RATE as usize / 10))
            .unwrap_or_default();
        let rising = body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        let hz = rising as f64 * f64::from(RATE) / body.len() as f64;
        assert!((hz - HZ).abs() < 5.0, "{what}: {hz} Hz");
        let quietest = body
            .chunks_exact(RATE as usize / 200)
            .map(|w| w.iter().fold(0.0f32, |peak, v| peak.max(v.abs())))
            .fold(f32::MAX, f32::min);
        assert!(quietest > 0.2, "{what}: a 5 ms stretch peaks at {quietest}");
    }

    #[test]
    fn every_speed_and_layout_keeps_the_pitch_and_the_length() {
        for channels in [1, 2, 6, 8] {
            for speed in [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 3.0, 4.0] {
                let what = format!("{speed}x {channels} ch");
                let played = play(&[speed], channels);
                assert_tone_without_gaps(&played.left, &what);
                let seconds = played.left.len() as f64 / f64::from(RATE);
                let wanted = SECONDS as f64 / f64::from(speed);
                assert!(
                    (seconds - wanted).abs() * f64::from(speed) < 0.1,
                    "{what}: {seconds} s of output, wanted {wanted}"
                );
            }
        }
    }

    #[test]
    fn changing_speed_mid_stream_leaves_no_gap_and_keeps_media_time() {
        let played = play(&[1.0, 2.0, 1.5, 0.5, 4.0, 1.0, 0.25, 1.25], 2);
        assert_tone_without_gaps(&played.left, "changes");
        assert!(
            (played.media_seconds - SECONDS as f64).abs() < 0.2,
            "{} s of media from {SECONDS}",
            played.media_seconds
        );
    }
}
