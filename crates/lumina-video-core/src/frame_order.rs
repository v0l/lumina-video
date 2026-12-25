use std::collections::VecDeque;

#[derive(Debug, Default)]
pub struct FrameOrder {
    last_ts: Option<i64>,
    pub out_of_order: u64,
}

impl FrameOrder {
    pub fn pop_latest<T>(&mut self, queue: &mut VecDeque<T>, ts: impl Fn(&T) -> i64) -> Option<T> {
        let mut latest = None;
        while let Some(frame) = queue.pop_front() {
            let t = ts(&frame);
            if self.last_ts.is_some_and(|last| t <= last) {
                self.out_of_order += 1;
                continue;
            }
            self.last_ts = Some(t);
            latest = Some(frame);
        }
        latest
    }

    pub fn pop_front_ordered<T>(
        &mut self,
        queue: &mut VecDeque<T>,
        ts: impl Fn(&T) -> i64,
    ) -> Option<T> {
        while let Some(frame) = queue.pop_front() {
            let t = ts(&frame);
            if self.last_ts.is_some_and(|last| t <= last) {
                self.out_of_order += 1;
                continue;
            }
            self.last_ts = Some(t);
            return Some(frame);
        }
        None
    }

    pub fn reset(&mut self) {
        self.last_ts = None;
    }
}

#[derive(Debug)]
pub struct DeferredRelease {
    delay: usize,
    pending: VecDeque<u64>,
    ready: Vec<u64>,
}

impl DeferredRelease {
    pub fn new(delay: usize) -> Self {
        Self {
            delay,
            pending: VecDeque::new(),
            ready: Vec::new(),
        }
    }

    pub fn frame_dropped(&mut self, id: u64) {
        self.pending.push_back(id);
        while self.pending.len() > self.delay {
            if let Some(old) = self.pending.pop_front() {
                self.ready.push(old);
            }
        }
    }

    pub fn take_ready(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.ready)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePool {
    pub handoff: usize,
    pub renderer: usize,
    pub deferred: usize,
    pub decoder: usize,
}

impl ImagePool {
    pub const ARRIVING: usize = 1;

    pub fn held_at_most(&self) -> usize {
        self.handoff + self.renderer + self.deferred + Self::ARRIVING
    }

    pub fn images(&self) -> usize {
        self.held_at_most() + self.decoder
    }
}

#[derive(Debug, Default)]
pub struct PoolTally {
    pub held: usize,
    pub most_held: usize,
    pub dropped_full: u64,
}

impl PoolTally {
    pub fn took(&mut self) {
        self.held += 1;
        self.most_held = self.most_held.max(self.held);
    }

    pub fn gave_back(&mut self, images: usize) {
        self.held = self.held.saturating_sub(images);
    }
}

#[derive(Debug, Default)]
pub struct ReleaseClock {
    known: VecDeque<(i64, i64)>,
    last: Option<(i64, i64)>,
    pub guessed: u64,
}

impl ReleaseClock {
    pub const REMEMBERED: usize = 64;

    pub fn note(&mut self, release_ns: i64, media_us: i64) {
        self.known.push_back((release_ns, media_us));
        while self.known.len() > Self::REMEMBERED {
            self.known.pop_front();
        }
    }

    pub fn forget(&mut self) {
        self.known.clear();
        self.last = None;
    }

    pub fn media_ns(&mut self, release_ns: i64, position_ns: i64) -> i64 {
        let found = self.known.iter().position(|(r, _)| *r == release_ns);
        let media_ns = match found {
            Some(at) => {
                let (_, media_us) = self.known[at];
                self.known.drain(..=at);
                media_us * 1000
            }
            None => {
                self.guessed += 1;
                match self.last {
                    Some((r, m)) if release_ns > r => m + (release_ns - r),
                    _ => position_ns,
                }
            }
        };
        self.last = Some((release_ns, media_ns));
        media_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_timed_by_the_film_not_by_how_long_the_device_has_been_on() {
        let uptime_ns = 52_000_000_000_000i64;
        let frame_ns = 41_708_333i64;
        let mut clock = ReleaseClock::default();
        let mut shown = Vec::new();
        for n in 0..240i64 {
            let release = uptime_ns + n * frame_ns;
            let media_us = 12_000_000 + n * frame_ns / 1000;
            clock.note(release, media_us);
            shown.push(clock.media_ns(release, 0));
        }
        assert_eq!(shown[0], 12_000_000_000, "the episode was opened at 12 s");
        let last = *shown.last().unwrap() as f64 / 1e9;
        assert!(
            (last - 21.968).abs() < 0.01,
            "ten seconds of frames end at {last:.3} s of the film, not at the device's uptime"
        );
        assert!(shown.windows(2).all(|w| w[1] > w[0]));
        assert_eq!(clock.guessed, 0);
    }

    #[test]
    fn a_frame_the_player_never_announced_follows_on_from_the_last_one() {
        let mut clock = ReleaseClock::default();
        let position_ns = 300_000_000_000i64;
        assert_eq!(
            clock.media_ns(9_000_000_000_000, position_ns),
            position_ns,
            "with nothing known the player's own position is the best reading"
        );
        let next = clock.media_ns(9_000_040_000_000, position_ns);
        assert_eq!(
            next,
            position_ns + 40_000_000,
            "then it advances by the gap between frames"
        );
        assert_eq!(clock.guessed, 2);
        clock.note(9_000_080_000_000, 12_000_000);
        assert_eq!(
            clock.media_ns(9_000_080_000_000, position_ns),
            12_000_000_000
        );
        for n in 0..500i64 {
            clock.note(n, n);
        }
        assert!(clock.known.len() <= ReleaseClock::REMEMBERED);
        clock.forget();
        assert_eq!(
            clock.media_ns(5, 77),
            77,
            "a seek starts again from the position"
        );
    }

    fn play(pool: ImagePool, bursts: &[(usize, usize)]) -> (usize, usize, u64) {
        let mut handoff: VecDeque<u64> = VecDeque::new();
        let mut renderer: VecDeque<u64> = VecDeque::new();
        let mut release = DeferredRelease::new(pool.deferred);
        let mut tally = PoolTally::default();
        let (mut next, mut refused) = (1u64, 0usize);
        for (decoded, drawn) in bursts {
            for _ in 0..*decoded {
                tally.gave_back(release.take_ready().len());
                if tally.held >= pool.images() {
                    refused += 1;
                    continue;
                }
                if handoff.len() >= pool.handoff {
                    if let Some(old) = handoff.pop_front() {
                        release.frame_dropped(old);
                        tally.dropped_full += 1;
                    }
                }
                handoff.push_back(next);
                tally.took();
                next += 1;
            }
            for _ in 0..*drawn {
                let Some(frame) = handoff.pop_front() else {
                    break;
                };
                renderer.push_back(frame);
                while renderer.len() > pool.renderer {
                    if let Some(old) = renderer.pop_front() {
                        release.frame_dropped(old);
                    }
                }
            }
            tally.gave_back(release.take_ready().len());
        }
        (tally.most_held, refused, tally.dropped_full)
    }

    #[test]
    fn the_decoder_always_has_an_image_to_write_whatever_the_app_is_holding() {
        let pool = ImagePool {
            handoff: 8,
            renderer: 6,
            deferred: 3,
            decoder: 3,
        };
        let worst: Vec<(usize, usize)> = [(40, 0), (1, 1), (30, 2), (0, 9), (60, 1), (5, 5)]
            .into_iter()
            .cycle()
            .take(600)
            .collect();
        let (most_held, refused, dropped) = play(pool, &worst);
        assert!(dropped > 0, "the burst really overran the handoff queue");
        assert!(
            most_held <= pool.held_at_most(),
            "the app held {most_held} images, the pool allows for {}",
            pool.held_at_most()
        );
        assert_eq!(
            refused,
            0,
            "the decoder found no free image {refused} times with {} images in the pool",
            pool.images()
        );
    }

    #[test]
    fn the_fixed_pool_of_twelve_ran_dry_under_the_same_load() {
        let fixed = ImagePool {
            handoff: 8,
            renderer: 6,
            deferred: 3,
            decoder: 0,
        };
        assert!(
            fixed.held_at_most() > 12,
            "the app could hold {}",
            fixed.held_at_most()
        );
        let load: Vec<(usize, usize)> = [(40, 0), (1, 1), (30, 2), (0, 9), (60, 1), (5, 5)]
            .into_iter()
            .cycle()
            .take(600)
            .collect();
        let mut tally = PoolTally::default();
        let mut handoff: VecDeque<u64> = VecDeque::new();
        let mut renderer: VecDeque<u64> = VecDeque::new();
        let mut release = DeferredRelease::new(fixed.deferred);
        let (mut next, mut stuck) = (1u64, false);
        'play: for (decoded, drawn) in load {
            for _ in 0..decoded {
                if tally.held >= 12 {
                    stuck = true;
                    break 'play;
                }
                tally.gave_back(release.take_ready().len());
                if handoff.len() >= fixed.handoff {
                    if let Some(old) = handoff.pop_front() {
                        release.frame_dropped(old);
                    }
                }
                handoff.push_back(next);
                tally.took();
                next += 1;
            }
            for _ in 0..drawn {
                let Some(frame) = handoff.pop_front() else {
                    break;
                };
                renderer.push_back(frame);
                while renderer.len() > fixed.renderer {
                    if let Some(old) = renderer.pop_front() {
                        release.frame_dropped(old);
                    }
                }
            }
        }
        assert!(
            stuck,
            "with images given back only when a new frame arrives, twelve images lock"
        );
    }

    #[test]
    fn frame_older_than_presented_is_dropped() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [300].into();
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(300));
        q.extend([200]);
        assert_eq!(order.pop_latest(&mut q, |t| *t), None);
        q.extend([250, 400]);
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(400));
        assert_eq!(order.out_of_order, 2);
    }

    #[test]
    fn repeated_timestamp_is_dropped() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [100].into();
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(100));
        q.extend([100, 150]);
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(150));
        assert_eq!(order.out_of_order, 1);
    }

    #[test]
    fn backlog_collapses_to_newest_frame() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [1, 2, 3].into();
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(3));
        assert!(q.is_empty());
        assert_eq!(order.out_of_order, 0);
    }

    #[test]
    fn dropped_frame_id_is_held_back_for_frames_in_flight() {
        let mut release = DeferredRelease::new(2);
        release.frame_dropped(1);
        release.frame_dropped(2);
        assert!(release.take_ready().is_empty());
        release.frame_dropped(3);
        assert_eq!(release.take_ready(), vec![1]);
        assert!(release.take_ready().is_empty());
        release.frame_dropped(4);
        release.frame_dropped(5);
        assert_eq!(release.take_ready(), vec![2, 3]);
    }

    #[test]
    fn ordered_pop_returns_every_frame_in_order() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [1, 2, 3].into();
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(1));
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(2));
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(3));
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), None);
        assert_eq!(order.out_of_order, 0);
    }

    #[test]
    fn ordered_pop_skips_stale_frames_and_keeps_rest() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [10, 5, 10, 20, 30].into();
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(10));
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(20));
        assert_eq!(q.len(), 1);
        assert_eq!(order.out_of_order, 2);
    }

    #[test]
    fn ordered_pop_after_backward_seek_needs_reset() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [5_000].into();
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(5_000));
        q.extend([1_000]);
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), None);
        order.reset();
        q.extend([1_000, 1_033]);
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(1_000));
        assert_eq!(order.pop_front_ordered(&mut q, |t| *t), Some(1_033));
    }

    #[test]
    fn frames_after_backward_seek_are_presented_once_reset() {
        let mut order = FrameOrder::default();
        let mut q: VecDeque<i64> = [5_000].into();
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(5_000));
        q.extend([1_000]);
        assert_eq!(order.pop_latest(&mut q, |t| *t), None);
        order.reset();
        q.extend([1_000, 1_033]);
        assert_eq!(order.pop_latest(&mut q, |t| *t), Some(1_033));
    }
}
