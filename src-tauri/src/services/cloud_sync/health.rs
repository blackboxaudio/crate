//! Turns sync successes and failures into the status the UI shows.
//!
//! One failed request says little: the first request after a wake often reuses a connection
//! that died during sleep, and the next poll succeeds. So a transient failure keeps the last
//! good status until failures persist, while a hard failure shows at once.

use std::time::{Duration, SystemTime};

use crate::error::CrateError;

use super::runtime::{classify_error, SyncPhase, SyncStatus};

/// Transient failures stay hidden until there are this many in a row…
const MIN_FAILURES: u32 = 3;
/// …spanning at least this long.
const MIN_DURATION: Duration = Duration::from_secs(20);
/// Failures further apart than this (sleep, a suspended app) aren't one outage. Longer than the
/// 10-minute download limit, so transfers that keep timing out still count as one.
const MAX_GAP: Duration = Duration::from_secs(12 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SyncOp {
    Pull,
    Push,
}

impl SyncOp {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            SyncOp::Pull => "pull",
            SyncOp::Push => "push",
        }
    }
}

/// Only a failure to connect suggests the device is offline. Once a connection was made, the
/// problem is the service or the session.
fn phase_for_error(e: &CrateError) -> SyncPhase {
    match e {
        CrateError::CloudSyncNetwork(_) => SyncPhase::Offline,
        _ => SyncPhase::Error,
    }
}

/// Consecutive transient failures of one op. Wall-clock time, because `Instant` stops while a
/// Mac sleeps and would hide the gap.
#[derive(Clone, Copy, Debug)]
struct Streak {
    count: u32,
    first: SystemTime,
    last: SystemTime,
}

impl Streak {
    fn persists(&self) -> bool {
        self.count >= MIN_FAILURES
            && self.last.duration_since(self.first).unwrap_or_default() >= MIN_DURATION
    }
}

/// Pull and push are tracked separately: pulls keep succeeding while an upload is stuck, and
/// must neither hide nor clear that failure.
#[derive(Debug, Default)]
pub(super) struct SyncHealth {
    pull: Option<Streak>,
    push: Option<Streak>,
    /// The op whose failure the status currently shows.
    shown: Option<SyncOp>,
    /// Whether the latest result was a failure that stayed hidden.
    hidden: bool,
}

impl SyncHealth {
    fn streak(&mut self, op: SyncOp) -> &mut Option<Streak> {
        match op {
            SyncOp::Pull => &mut self.pull,
            SyncOp::Push => &mut self.push,
        }
    }

    /// Record a failed op. `before` is the phase from before the op started, restored when the
    /// failure stays hidden. Returns the phase shown for the failure, if it is shown.
    pub(super) fn failed(
        &mut self,
        status: &mut SyncStatus,
        op: SyncOp,
        before: SyncPhase,
        e: &CrateError,
        now: SystemTime,
    ) -> Option<SyncPhase> {
        self.hidden = false;
        // Signed out while the op was running: its failure no longer matters.
        if !status.phase.is_signed_in() {
            return None;
        }
        let show = if e.is_transient() {
            let streak = self.streak(op);
            let next = match *streak {
                Some(s) if now.duration_since(s.last).unwrap_or_default() <= MAX_GAP => Streak {
                    count: s.count + 1,
                    last: now,
                    ..s
                },
                _ => Streak {
                    count: 1,
                    first: now,
                    last: now,
                },
            };
            *streak = Some(next);
            next.persists()
        } else {
            *self.streak(op) = None;
            true
        };
        if !show {
            self.hidden = true;
            if status.phase == SyncPhase::Syncing {
                status.phase = match before {
                    SyncPhase::Syncing => SyncPhase::Idle,
                    other => other,
                };
            }
            return None;
        }
        let phase = match phase_for_error(e) {
            // Pulls get through, so only part of the service is unreachable.
            SyncPhase::Offline if op == SyncOp::Push && self.pull.is_none() => SyncPhase::Error,
            phase => phase,
        };
        self.shown = Some(op);
        status.phase = phase;
        status.last_error = Some(e.to_string());
        status.last_error_kind = Some(classify_error(e));
        Some(phase)
    }

    /// Record a successful op. Any success proves the device is online, but only the op that
    /// failed can clear its own error.
    pub(super) fn succeeded(&mut self, status: &mut SyncStatus, op: SyncOp) {
        self.hidden = false;
        *self.streak(op) = None;
        let own_error = self.shown == Some(op);
        if own_error {
            self.shown = None;
        }
        if status.phase == SyncPhase::Offline || (status.phase == SyncPhase::Error && own_error) {
            status.phase = SyncPhase::Idle;
            status.last_error = None;
            status.last_error_kind = None;
        }
    }

    /// Whether the latest op failed without being shown, i.e. a retry is due soon.
    pub(super) fn retrying_quietly(&self) -> bool {
        self.hidden
    }

    /// Whether a push failed transiently and hasn't succeeded since. It needs a retry even when
    /// the dirty queue is empty ("Sync now", the first upload after signing in).
    pub(super) fn push_owed(&self) -> bool {
        self.push.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::super::runtime::SyncErrorKind;
    use super::*;

    fn status() -> SyncStatus {
        SyncStatus {
            phase: SyncPhase::Idle,
            email: None,
            display_name: None,
            photo_url: None,
            device_id: String::new(),
            device_name: String::new(),
            last_error: None,
            last_error_kind: None,
            last_synced_at: None,
            onboarding: None,
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
    }

    fn network() -> CrateError {
        CrateError::CloudSyncNetwork("device get request".into())
    }

    fn interrupted() -> CrateError {
        CrateError::CloudSyncInterrupted("blob upload request".into())
    }

    fn http(status: u16) -> CrateError {
        CrateError::CloudSyncHttp {
            context: "manifest read".into(),
            status,
            code: "X".into(),
        }
    }

    /// Fail `op` at each time in `times`; returns the resulting phase.
    fn fail(
        h: &mut SyncHealth,
        st: &mut SyncStatus,
        op: SyncOp,
        e: &CrateError,
        times: &[u64],
    ) -> SyncPhase {
        for t in times {
            let before = st.phase;
            h.failed(st, op, before, e, at(*t));
        }
        st.phase
    }

    #[test]
    fn a_brief_failure_keeps_the_last_good_status() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &network(), &[0, 10]),
            SyncPhase::Idle
        );
        assert!(st.last_error.is_none());
        assert!(h.retrying_quietly());
        h.succeeded(&mut st, SyncOp::Pull);
        assert!(!h.retrying_quietly());
        // The streak restarts, so two more failures stay hidden too.
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &network(), &[30, 40]),
            SyncPhase::Idle
        );
    }

    #[test]
    fn persistent_connection_failures_show_offline_until_the_next_success() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &network(), &[0, 10, 20]),
            SyncPhase::Offline
        );
        assert_eq!(st.last_error_kind, Some(SyncErrorKind::Network));
        assert!(!h.retrying_quietly());
        h.succeeded(&mut st, SyncOp::Pull);
        assert_eq!(st.phase, SyncPhase::Idle);
        assert!(st.last_error.is_none() && st.last_error_kind.is_none());
    }

    #[test]
    fn rapid_failures_wait_for_the_minimum_duration() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &network(), &[0, 1, 2, 3]),
            SyncPhase::Idle
        );
    }

    #[test]
    fn failures_separated_by_sleep_are_not_one_outage() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        let every_16_min: Vec<u64> = (0..6).map(|i| i * 16 * 60).collect();
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &network(), &every_16_min),
            SyncPhase::Idle
        );
    }

    #[test]
    fn offline_before_sleep_clears_on_the_first_success_after_wake() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        fail(&mut h, &mut st, SyncOp::Pull, &network(), &[0, 10, 20]);
        // One stale connection on wake: still offline, not a new state.
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &network(), &[8 * 3600]),
            SyncPhase::Offline
        );
        h.succeeded(&mut st, SyncOp::Pull);
        assert_eq!(st.phase, SyncPhase::Idle);
    }

    #[test]
    fn persistent_server_trouble_is_an_error_not_offline() {
        for (e, kind) in [
            (http(503), SyncErrorKind::Server),
            (http(429), SyncErrorKind::Quota),
            (CrateError::CloudSyncConflict, SyncErrorKind::Conflict),
            (interrupted(), SyncErrorKind::Network),
        ] {
            let (mut h, mut st) = (SyncHealth::default(), status());
            assert_eq!(
                fail(&mut h, &mut st, SyncOp::Pull, &e, &[0, 10]),
                SyncPhase::Idle
            );
            assert_eq!(
                fail(&mut h, &mut st, SyncOp::Pull, &e, &[20]),
                SyncPhase::Error
            );
            assert_eq!(st.last_error_kind, Some(kind));
            h.succeeded(&mut st, SyncOp::Pull);
            assert_eq!(st.phase, SyncPhase::Idle);
        }
    }

    #[test]
    fn sign_in_problems_show_at_once() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        let e = CrateError::CloudSyncAuth("INVALID_REFRESH_TOKEN".into());
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &e, &[0]),
            SyncPhase::Error
        );
        assert_eq!(st.last_error_kind, Some(SyncErrorKind::Auth));
    }

    #[test]
    fn a_hidden_push_failure_restores_the_phase_from_before_the_push() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        st.phase = SyncPhase::Syncing;
        h.failed(
            &mut st,
            SyncOp::Push,
            SyncPhase::Idle,
            &interrupted(),
            at(0),
        );
        assert_eq!(st.phase, SyncPhase::Idle);
    }

    #[test]
    fn a_good_pull_neither_hides_nor_clears_a_stuck_push() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        for t in [0, 90, 180] {
            fail(&mut h, &mut st, SyncOp::Push, &interrupted(), &[t]);
            h.succeeded(&mut st, SyncOp::Pull);
        }
        assert_eq!(st.phase, SyncPhase::Error);
        h.succeeded(&mut st, SyncOp::Push);
        assert_eq!(st.phase, SyncPhase::Idle);
    }

    #[test]
    fn an_old_push_failure_does_not_keep_a_shown_outage_quiet() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        fail(&mut h, &mut st, SyncOp::Push, &interrupted(), &[0]);
        assert!(h.retrying_quietly() && h.push_owed());
        fail(&mut h, &mut st, SyncOp::Pull, &network(), &[5, 15, 25]);
        assert_eq!(st.phase, SyncPhase::Offline);
        assert!(!h.retrying_quietly());
        h.succeeded(&mut st, SyncOp::Pull);
        assert!(h.push_owed());
        h.succeeded(&mut st, SyncOp::Push);
        assert!(!h.push_owed());
    }

    #[test]
    fn an_unreachable_upload_host_is_an_error_while_pulls_get_through() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        for t in [0, 10, 20] {
            fail(&mut h, &mut st, SyncOp::Push, &network(), &[t]);
            h.succeeded(&mut st, SyncOp::Pull);
        }
        assert_eq!(st.phase, SyncPhase::Error);
        assert_eq!(st.last_error_kind, Some(SyncErrorKind::Network));
    }

    #[test]
    fn transfers_that_keep_timing_out_are_shown() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        assert_eq!(
            fail(
                &mut h,
                &mut st,
                SyncOp::Pull,
                &interrupted(),
                &[600, 1210, 1820]
            ),
            SyncPhase::Error
        );
    }

    #[test]
    fn a_failure_after_sign_out_is_ignored() {
        let (mut h, mut st) = (SyncHealth::default(), status());
        st.phase = SyncPhase::SignedOut;
        let e = CrateError::CloudSyncAuth("not signed in".into());
        assert_eq!(
            fail(&mut h, &mut st, SyncOp::Pull, &e, &[0]),
            SyncPhase::SignedOut
        );
    }
}
