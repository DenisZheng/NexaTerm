//! Per-pane passive CWD-follow policy. Network work is owned by the caller.
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FollowTarget {
    generation: u64,
    serial: u64,
    path: Arc<str>,
}

impl FollowTarget {
    pub(super) fn path(&self) -> &str {
        &self.path
    }
}

#[derive(Default)]
pub(super) struct FollowPolicy {
    generation: Option<u64>,
    enabled: bool,
    latest: Option<Arc<str>>,
    wanted: Option<FollowTarget>,
    serial: u64,
}

impl FollowPolicy {
    /// Call only with the actual current connection generation, never from an async reply.
    pub(super) fn reset(&mut self, generation: Option<u64>) {
        if self.generation != generation {
            self.generation = generation;
            self.enabled = false;
            self.latest = None;
            self.wanted = None;
        }
    }

    pub(super) fn enabled(&self, generation: u64) -> bool {
        self.generation == Some(generation) && self.enabled
    }

    pub(super) fn set_enabled(&mut self, generation: u64, enabled: bool, latest: Option<Arc<str>>) {
        if self.generation != Some(generation) {
            return;
        }
        self.observe(generation, latest);
        if self.enabled != enabled {
            self.enabled = enabled;
            self.wanted = None;
            if enabled {
                self.arm_latest(generation);
            }
        }
    }

    /// Observe before validating any reply, so A→B→A invalidates B even if
    /// A is already the current canonical directory and needs no SFTP request.
    pub(super) fn observe(&mut self, generation: u64, hint: Option<Arc<str>>) {
        if self.generation != Some(generation) {
            return;
        }
        let Some(path) = hint else { return };
        if self.latest.as_ref() == Some(&path) {
            return;
        }
        self.latest = Some(path);
        if self.enabled {
            self.arm_latest(generation);
        }
    }

    /// Consume the currently known report, including one not yet seen by the
    /// periodic poll. Manual browsing doesn't turn following off.
    pub(super) fn manual_navigation(&mut self, generation: u64, latest: Option<Arc<str>>) {
        if self.generation == Some(generation) {
            self.observe(generation, latest);
            self.wanted = None;
        }
    }

    pub(super) fn target(&self, generation: u64) -> Option<&FollowTarget> {
        if self.enabled(generation) {
            self.wanted.as_ref()
        } else {
            None
        }
    }

    pub(super) fn matches(&self, target: &FollowTarget) -> bool {
        self.target(target.generation) == Some(target)
    }

    /// Consume a success, failure, or no-op; only a new valid hint or a deliberate
    /// off/on cycle retries. A stale completion cannot consume a newer target.
    pub(super) fn complete(&mut self, target: &FollowTarget) {
        if self.matches(target) {
            self.wanted = None;
        }
    }

    fn arm_latest(&mut self, generation: u64) {
        let Some(path) = self.latest.clone() else {
            return;
        };
        self.serial = self.serial.wrapping_add(1);
        self.wanted = Some(FollowTarget {
            generation,
            serial: self.serial,
            path,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> Option<Arc<str>> {
        Some(Arc::from(value))
    }

    #[test]
    fn disabled_by_default_enabling_uses_known_latest_and_disabling_invalidates() {
        let mut p = FollowPolicy::default();
        p.reset(Some(1));
        p.observe(1, path("/a"));
        assert!(!p.enabled(1));
        assert!(p.target(1).is_none());
        p.set_enabled(1, true, None);
        let a = p.target(1).unwrap().clone();
        assert_eq!(a.path(), "/a");
        p.observe(1, path("/a"));
        assert!(p.matches(&a));
        p.set_enabled(1, false, None);
        assert!(!p.matches(&a));
        p.set_enabled(1, true, None);
        assert_ne!(p.target(1), Some(&a));
    }

    #[test]
    fn manual_navigation_consumes_unseen_hint_without_turning_follow_off() {
        let mut p = FollowPolicy::default();
        p.reset(Some(7));
        p.set_enabled(7, true, path("/old"));
        let old = p.target(7).unwrap().clone();
        p.manual_navigation(7, path("/already-in-watch"));
        assert!(!p.matches(&old));
        assert!(p.enabled(7));
        p.observe(7, path("/already-in-watch"));
        assert!(p.target(7).is_none());
        p.observe(7, path("/genuinely-new"));
        assert_eq!(p.target(7).unwrap().path(), "/genuinely-new");
    }

    #[test]
    fn a_to_b_to_a_invalidates_b_even_when_a_needs_no_request() {
        let mut p = FollowPolicy::default();
        p.reset(Some(1));
        p.set_enabled(1, true, path("/a"));
        let first = p.target(1).unwrap().clone();
        p.complete(&first);
        p.observe(1, path("/b"));
        let b = p.target(1).unwrap().clone();
        p.observe(1, path("/a"));
        let again = p.target(1).unwrap().clone();
        assert_eq!(again.path(), "/a");
        assert_ne!(first, again);
        assert!(!p.matches(&b));
        p.complete(&b);
        assert!(p.matches(&again));
        // Integration sees canonical /a already listed and consumes without I/O.
        p.complete(&again);
        p.observe(1, path("/a"));
        assert!(p.target(1).is_none());
    }

    #[test]
    fn a_failed_path_is_consumed_until_a_new_hint_or_deliberate_retry() {
        let mut p = FollowPolicy::default();
        p.reset(Some(9));
        p.set_enabled(9, true, path("/missing"));
        let failed = p.target(9).unwrap().clone();
        p.complete(&failed);
        for _ in 0..8 {
            p.observe(9, None);
            p.observe(9, path("/missing"));
            assert!(p.target(9).is_none());
        }
        p.set_enabled(9, false, path("/missing"));
        p.set_enabled(9, true, path("/missing"));
        assert_ne!(p.target(9), Some(&failed));
        assert_eq!(p.target(9).unwrap().path(), "/missing");
    }

    #[test]
    fn reconnect_and_separate_panes_do_not_inherit_enabled_or_deferred_work() {
        let mut a = FollowPolicy::default();
        let mut b = FollowPolicy::default();
        a.reset(Some(1));
        b.reset(Some(1));
        a.set_enabled(1, true, path("/a"));
        b.observe(1, path("/b"));
        let old = a.target(1).unwrap().clone();
        assert!(b.target(1).is_none());
        a.reset(Some(2));
        a.set_enabled(1, true, path("/old"));
        a.observe(1, path("/old"));
        assert!(!a.matches(&old));
        assert!(!a.enabled(2));
        a.observe(2, path("/current"));
        a.set_enabled(2, true, None);
        assert_eq!(a.target(2).unwrap().path(), "/current");
        a.complete(&old);
        assert!(a.target(2).is_some());
    }
}
