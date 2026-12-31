use std::time::Duration;

use super::sync_watch::SETTLE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Restart {
    Done,
    Before(Option<i64>),
    Unproven(i64),
}

pub struct ShownPosition {
    restart: Restart,
    reported: bool,
    picture_us: Option<i64>,
    secs: f64,
    follows_sound: bool,
    missing_since: Option<Duration>,
}

impl ShownPosition {
    pub fn starting_at(secs: f64) -> ShownPosition {
        ShownPosition {
            restart: Restart::Done,
            reported: false,
            picture_us: None,
            secs,
            follows_sound: true,
            missing_since: None,
        }
    }

    pub fn restart(&mut self, secs: f64, reading_us: Option<i64>) {
        self.restart = Restart::Before(reading_us);
        self.picture_us = None;
        self.secs = secs;
        self.follows_sound = false;
        self.missing_since = None;
    }

    pub fn observe(
        &mut self,
        now: Duration,
        reading_us: Option<i64>,
        sound_secs: f64,
        playing: bool,
    ) {
        self.picture_us = self.proven(reading_us);
        if let Some(us) = self.picture_us {
            self.reported = true;
            self.follows_sound = false;
            self.missing_since = None;
            self.secs = us.max(0) as f64 / 1e6;
            return;
        }
        if !self.reported {
            self.follow_sound(sound_secs);
            return;
        }
        if !playing {
            self.missing_since = None;
            return;
        }
        let since = *self.missing_since.get_or_insert(now);
        if now.saturating_sub(since) >= SETTLE {
            self.follow_sound(sound_secs);
        }
    }

    fn follow_sound(&mut self, sound_secs: f64) {
        self.follows_sound = true;
        self.secs = sound_secs;
    }

    pub fn for_event(&self, sound_secs: f64) -> f64 {
        if self.follows_sound {
            sound_secs
        } else {
            self.secs
        }
    }

    fn proven(&mut self, reading_us: Option<i64>) -> Option<i64> {
        let us = reading_us?;
        match self.restart {
            Restart::Done => return Some(us),
            Restart::Before(old) if old == Some(us) => {}
            Restart::Before(_) => self.restart = Restart::Unproven(us),
            Restart::Unproven(first) if first == us => {}
            Restart::Unproven(_) => {
                self.restart = Restart::Done;
                return Some(us);
            }
        }
        None
    }

    pub fn picture_us(&self) -> Option<i64> {
        self.picture_us
    }

    pub fn secs(&self) -> f64 {
        self.secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK: Duration = Duration::from_millis(40);

    #[test]
    fn the_position_is_the_picture_and_the_sound_only_without_one() {
        let mut p = ShownPosition::starting_at(540.0);
        assert_eq!(p.secs(), 540.0);
        p.observe(TICK, None, 540.3, true);
        assert_eq!(p.secs(), 540.3, "no picture has been reported yet");
        assert_eq!(p.for_event(540.31), 540.31);
        p.observe(TICK * 2, Some(540_040_000), 541.0, true);
        assert_eq!(p.secs(), 540.04);
        assert_eq!(p.for_event(541.0), 540.04);
        assert_eq!(p.picture_us(), Some(540_040_000));
    }

    #[test]
    fn a_restart_holds_the_target_until_the_new_picture_moves() {
        let mut p = ShownPosition::starting_at(0.0);
        p.observe(TICK, Some(9_000_000), 10.0, true);
        p.restart(200.0, Some(9_000_000));
        let before_the_first_picture = [Some(9_000_000), None, Some(209_000_000)];
        for reading in before_the_first_picture {
            p.observe(TICK * 2, reading, 200.5, true);
            assert_eq!(p.secs(), 200.0, "{reading:?}");
            assert_eq!(p.picture_us(), None, "{reading:?}");
        }
        p.observe(TICK * 3, Some(200_040_000), 201.0, true);
        assert_eq!(p.secs(), 200.04);
    }

    #[test]
    fn a_platform_that_stops_reporting_hands_the_position_to_the_sound() {
        let mut p = ShownPosition::starting_at(0.0);
        p.observe(TICK, Some(5_000_000), 6.0, true);
        p.observe(TICK * 2, None, 6.1, true);
        assert_eq!(p.secs(), 5.0);
        p.observe(SETTLE * 2, None, 6.1, false);
        assert_eq!(p.secs(), 5.0, "a pause is not silence");
        p.observe(SETTLE * 2, None, 6.2, true);
        p.observe(SETTLE * 3, None, 9.2, true);
        assert_eq!(p.secs(), 9.2);
    }
}
