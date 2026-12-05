//! Playback resource policy, separate from UI and mpv for deterministic tests.
use std::time::{Duration, Instant};

const PAUSE_GRACE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct PrewarmPolicy {
    paused_since: Option<Instant>,
    minimized: bool,
    grid: bool,
    pub suspended: bool,
}

impl PrewarmPolicy {
    /// Returns true when prewarming should resume. Focus loss alone does not
    /// suspend anything; minimized windows keep current playback/audio running.
    pub fn update(&mut self, now: Instant, paused: bool, minimized: bool, grid: bool) -> bool {
        self.minimized = minimized;
        self.grid = grid;
        if paused {
            self.paused_since.get_or_insert(now);
        } else {
            self.paused_since = None;
        }
        let suspended = minimized
            || grid
            || self
                .paused_since
                .is_some_and(|since| now.duration_since(since) >= PAUSE_GRACE);
        let resume = self.suspended && !suspended;
        self.suspended = suspended;
        resume
    }

    /// Clears pause-induced suspension immediately when a new item begins playing
    /// (e.g., scrolling to the next video after a long pause), without overriding
    /// minimized or grid-mode suspension.
    pub fn on_playback_started(&mut self, grid: bool) {
        self.grid = grid;
        self.paused_since = None;
        self.suspended = self.minimized || self.grid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_pause_keeps_prewarm_long_pause_releases_and_resume_reloads() {
        let mut p = PrewarmPolicy::default();
        let now = Instant::now();
        p.update(now, true, false, false);
        p.update(now + Duration::from_secs(59), true, false, false);
        assert!(!p.suspended);
        p.update(now + Duration::from_secs(60), true, false, false);
        assert!(p.suspended);
        assert!(p.update(now + Duration::from_secs(61), false, false, false));
        assert!(!p.update(now + Duration::from_secs(62), false, false, false));
    }

    #[test]
    fn playback_started_clears_pause_suspension_unless_minimized_or_grid() {
        let mut p = PrewarmPolicy::default();
        let now = Instant::now();
        p.update(now, true, false, false);
        p.update(now + Duration::from_secs(60), true, false, false);
        assert!(p.suspended);
        p.on_playback_started(false);
        assert!(!p.suspended);

        p.update(now + Duration::from_secs(61), false, true, false);
        assert!(p.suspended);
        p.on_playback_started(false);
        assert!(p.suspended);

        // Exiting grid mode into playback clears grid suspension immediately.
        p.update(now + Duration::from_secs(62), false, false, true);
        assert!(p.suspended);
        p.on_playback_started(false);
        assert!(!p.suspended);
    }

    #[test]
    fn minimized_and_grid_suspend_immediately() {
        let mut p = PrewarmPolicy::default();
        let now = Instant::now();
        p.update(now, false, true, false);
        assert!(p.suspended);
        p.update(now, false, false, true);
        assert!(p.suspended);
        assert!(p.update(now, false, false, false));
    }
}
