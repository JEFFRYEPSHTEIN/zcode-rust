use std::time::{Duration, Instant};

const QUIET_PERIOD: Duration = Duration::from_secs(300);

/// One deadline for the whole panel. Repeated hidden geometry updates do not extend it.
#[derive(Default, Debug)]
pub(crate) enum IdleTimer {
    #[default]
    Off,
    Waiting(Instant),
    Elapsed,
}

impl IdleTimer {
    pub fn update(&mut self, closed_with_tabs: bool, now: Instant) {
        if !closed_with_tabs {
            *self = Self::Off;
        } else if matches!(self, Self::Off) {
            *self = Self::Waiting(now + QUIET_PERIOD);
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Waiting(end) => Some(*end),
            _ => None,
        }
    }

    pub fn expire(&mut self, now: Instant) -> bool {
        if self.deadline().is_some_and(|end| now >= end) {
            *self = Self::Elapsed;
            true
        } else {
            false
        }
    }
}

#[derive(Default, Debug, PartialEq)]
pub(crate) enum TabSleep {
    #[default]
    Awake,
    Pending(u64),
    Cancelled(u64),
    Suspended,
}

impl TabSleep {
    /// Pending callbacks retain their ticket across reopen, even after another close.
    pub fn wake(&mut self) -> bool {
        match *self {
            Self::Awake | Self::Cancelled(_) => false,
            Self::Suspended => {
                *self = Self::Awake;
                true
            }
            Self::Pending(ticket) => {
                *self = Self::Cancelled(ticket);
                true
            }
        }
    }

    /// Return true if a successful but obsolete suspension must be undone.
    pub fn complete(&mut self, ticket: u64, success: bool, still_idle: bool) -> bool {
        let cancelled = match *self {
            Self::Pending(id) if ticket == id => false,
            Self::Cancelled(id) if ticket == id => true,
            _ => return false,
        };
        let resume = success && (cancelled || !still_idle);
        *self = if success && !resume {
            Self::Suspended
        } else {
            Self::Awake
        };
        resume
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_shot_and_repeated_hidden_sync() {
        let t = Instant::now();
        let mut idle = IdleTimer::default();
        idle.update(true, t);
        idle.update(true, t + Duration::from_secs(299));
        assert!(!idle.expire(t + Duration::from_secs(299)));
        assert!(idle.expire(t + Duration::from_secs(300)));
        idle.update(true, t + Duration::from_secs(320));
        assert!(!idle.expire(t + Duration::from_secs(650)));
        assert!(idle.deadline().is_none());
    }

    #[test]
    fn reopen_glass_and_shutdown_cancel_deadline() {
        let t = Instant::now();
        let mut idle = IdleTimer::default();
        idle.update(true, t);
        idle.update(false, t + Duration::from_secs(299));
        assert!(!idle.expire(t + Duration::from_secs(300)));
        idle.update(true, t + Duration::from_secs(301));
        assert!(!idle.expire(t + Duration::from_secs(600)));
        assert!(idle.expire(t + Duration::from_secs(601)));
    }

    #[test]
    fn late_callback_after_reopen_or_audio_resumes() {
        let mut tab = TabSleep::Pending(7);
        assert!(tab.wake());
        assert!(tab.complete(7, true, true));
        assert_eq!(tab, TabSleep::Awake);
        tab = TabSleep::Pending(8);
        assert!(tab.complete(8, true, false));
        assert_eq!(tab, TabSleep::Awake);
    }

    #[test]
    fn failed_callback_and_reused_tab_id() {
        let mut tab = TabSleep::Pending(9);
        assert!(!tab.complete(8, true, true));
        assert_eq!(tab, TabSleep::Pending(9));
        assert!(!tab.complete(9, false, true));
        assert_eq!(tab, TabSleep::Awake);
        tab = TabSleep::Pending(10);
        assert!(!tab.complete(10, true, true));
        assert_eq!(tab, TabSleep::Suspended);
        assert!(tab.wake());
        assert!(!tab.wake());
    }
}
