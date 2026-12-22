use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::deinterlace::policy::{
    active, effective_interlace, CostGovernor, FieldClock, Mode, Pass, Quality, Settings,
};
use crate::gpu_video::VideoTexture;
use crate::stream_scan::Interlace;
use crate::video::PixelFormat;

use crate::deinterlace::engine::{Deinterlacer, FieldJob, Tuning};

const MEASURE_FIRST: u32 = 6;
const MEASURE_EVERY: u64 = 30;
const WINDOW: usize = 3;

pub struct DeintState {
    pub engine: Deinterlacer,
    pub settings: Settings,
    pub stream: Option<Interlace>,
    pub decoded: Option<Interlace>,
    window: VecDeque<VideoTexture>,
    governor: CostGovernor,
    clock: FieldClock,
    fields_shown: u8,
    presenting: bool,
    frames: u64,
    last_pass: Option<Pass>,
    pub tuning: Tuning,
    fields: crate::deinterlace::policy::RateMeter,
    frame_meter: crate::deinterlace::policy::RateMeter,
}

impl DeintState {
    pub fn new(engine: Deinterlacer) -> DeintState {
        DeintState {
            engine,
            settings: Settings::default(),
            stream: None,
            decoded: None,
            window: VecDeque::new(),
            governor: CostGovernor::new(Quality::Automatic),
            clock: FieldClock::new(Duration::from_millis(40)),
            fields_shown: 0,
            presenting: false,
            frames: 0,
            last_pass: None,
            tuning: Tuning::Normal,
            fields: Default::default(),
            frame_meter: Default::default(),
        }
    }

    pub fn reset_stream(&mut self) {
        self.stream = None;
        self.decoded = None;
        self.clear();
    }

    pub fn clear(&mut self) {
        self.fields.clear();
        self.frame_meter.clear();
        self.window.clear();
        self.fields_shown = 0;
        self.presenting = false;
        self.last_pass = None;
    }

    pub fn set_settings(&mut self, settings: Settings) {
        self.settings = settings;
        self.governor.set_quality(settings.quality);
        if settings.mode == Mode::Off {
            self.clear();
        }
    }

    pub fn interlace(&self) -> Interlace {
        effective_interlace(self.stream, self.decoded)
    }

    pub fn candidate(&self) -> bool {
        active(self.settings.mode, self.interlace())
    }

    pub fn supports(format: PixelFormat) -> bool {
        matches!(format, PixelFormat::Nv12 | PixelFormat::Yuv420p)
    }

    pub fn field_rate(&self) -> Option<f32> {
        self.fields.per_second()
    }

    pub fn frame_rate(&self) -> Option<f32> {
        self.frame_meter.per_second()
    }

    pub fn presenting(&self) -> bool {
        self.presenting
    }

    pub fn last_pass(&self) -> Option<Pass> {
        self.last_pass
    }

    pub fn adaptive_cost_ms(&self) -> Option<f32> {
        self.governor.adaptive_cost_ms()
    }

    pub fn spare(&mut self) -> Option<VideoTexture> {
        if self.window.len() >= WINDOW {
            self.window.pop_front()
        } else {
            None
        }
    }

    fn budget_ms(&self) -> f32 {
        1000.0 * self.clock.interval().as_secs_f32() / 2.0
    }

    pub fn frame_in(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        newest: VideoTexture,
        measured_gap: Option<Duration>,
        now: Instant,
    ) {
        self.clock.frame_arrived(now, measured_gap);
        self.frames += 1;
        self.fields_shown = 0;
        self.window.push_back(newest);
        if self.window.len() < 2 {
            self.presenting = false;
            return;
        }
        self.run_field(device, queue, false);
        self.fields_shown = 1;
        self.presenting = true;
        self.frame_meter.record(now);
        self.fields.record(now);
    }

    pub fn second_field_due(&self, now: Instant) -> bool {
        self.presenting && self.fields_shown == 1 && self.clock.second_field(now)
    }

    pub fn second_field(&mut self, device: &wgpu::Device, queue: &wgpu::Queue) {
        self.run_field(device, queue, true);
        self.fields_shown = 2;
        self.fields.record(Instant::now());
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.window.back().map(|t| t.dimensions())
    }

    pub fn has_frames(&self) -> bool {
        !self.window.is_empty()
    }

    pub fn latest(&self) -> Option<&VideoTexture> {
        self.window.back()
    }

    fn run_field(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, second: bool) {
        let n = self.window.len();
        let (Some(next), Some(cur)) = (self.window.get(n - 1), self.window.get(n - 2)) else {
            return;
        };
        let prev = n.checked_sub(3).and_then(|i| self.window.get(i));
        let (w, h) = cur.dimensions();
        let pass = self.governor.next_pass();
        let measure = self.settings.quality == Quality::Automatic
            && (self.governor.samples(pass) < MEASURE_FIRST
                || self.frames.is_multiple_of(MEASURE_EVERY));
        let job = FieldJob {
            cur: cur.planes(),
            prev: prev.map(|t| t.planes()),
            next: Some(next.planes()),
            width: w,
            height: h,
            planar: cur.format() == PixelFormat::Yuv420p,
            bottom_first: self.interlace().bottom_first(),
            second_field: second,
            pass,
            full_range: false,
            bt601: h < 720,
            tuning: self.tuning,
        };
        if measure {
            let ms = self.engine.run_timed(device, queue, &job);
            let budget = self.budget_ms();
            self.governor.record(pass, ms, budget);
        } else {
            self.engine.run(device, queue, &job);
            if self.settings.quality == Quality::Automatic && pass == Pass::Bob {
                self.governor.record(pass, 0.0, self.budget_ms());
            }
        }
        self.last_pass = Some(pass);
    }
}
