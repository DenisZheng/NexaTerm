//! Pure final-close reducer, deliberately free of GPUI, filesystem and worker
//! calls. The later window integration supplies exact freeze and readbacks.
//! This module itself cannot start a write or remove a window.
#![forbid(unsafe_code)]

/// Scope must be the complete immutable reviewed close identity: WindowId,
/// close epoch, current owner/pane/layout/member/generation, and exact dirty
/// editor consent (including the acknowledged buffers). No label/row-only
/// projection is sufficient. Capture is the separate validated final layout;
/// None means only a blank/unsupported-only successful capture, not failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Freeze<S, C> {
    pub scope: S,
    pub capture: Option<C>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteKind {
    Checkpoint,
    Final,
}

/// Integration must use a fresh never-reused local identity for each actual
/// worker submission, including checkpoints preceding close. The whole
/// submitted ticket, not only its identity, binds the receipt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Ticket<B, C> {
    pub id: u128,
    pub kind: WriteKind,
    pub expected: B,
    pub capture: C,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome<B, C> {
    /// Caller must derive both fields from the same actual returned document;
    /// never synthesize a successful result from the submitted request.
    Confirmed {
        document: B,
        current: C,
    },
    RejectedBeforeWrite,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    CheckpointRejected,
    CheckpointUnknown,
    PriorCaptureUnconfirmed,
    FinalRejected,
    FinalUnknown,
    ReadbackUnconfirmed,
}

pub enum Prior<B, C> {
    Idle,
    /// The accepted checkpoint remains owned and drained by this ledger.
    Accepted(Ticket<B, C>),
    AcceptedWithFault(Ticket<B, C>, Failure),
    /// A retained earlier terminal fault prohibits a new final submission.
    Unconfirmed(Failure),
}

enum Phase<B, C> {
    Draining(Ticket<B, C>),
    Ready,
    FinalPending(Ticket<B, C>),
    Confirmed,
    Skipped,
    Unconfirmed(Failure),
    Finished,
}

/// Intent only: the integration owns worker dispatch and exit. SubmitFinal
/// is emitted once; if dispatch/receipt is lost, feed Unknown for that exact
/// ticket, never claim success or re-run the request.
#[derive(Debug, Eq, PartialEq)]
pub enum Action<B, C> {
    AwaitReceipt,
    SubmitFinal(Ticket<B, C>),
    VerifyConfirmed,
    VerifySkipped,
    DecideUnconfirmed(Failure),
    ReturnRequired,
    Finished,
}

/// Consumed, immediate, local close authorization. Caller still owns actual
/// guarded immediate window removal, with no asynchronous gap after recheck.
#[derive(Debug, Eq, PartialEq)]
pub enum Exit {
    Confirmed,
    Skipped,
    ExplicitUnconfirmed(Failure),
}

#[derive(Debug, Eq, PartialEq)]
pub struct Returned<B> {
    pub last_confirmed: B,
    pub unresolved: Option<Failure>,
    pub final_receipt_confirmed: bool,
}

pub struct CloseSnapshotLedger<S, B, C> {
    frozen: Freeze<S, C>,
    baseline: B,
    final_id: u128,
    phase: Phase<B, C>,
    invalidated: bool,
    final_receipt_confirmed: bool,
    final_enabled: bool,
    prior_fault: Option<Failure>,
}

impl<S: Eq, B: Clone + Eq, C: Clone + Eq> CloseSnapshotLedger<S, B, C> {
    /// No final submission here. The caller must already retire the normal
    /// recorder dispatch lane and freeze the reviewed close. Invalid accepted
    /// checkpoint identity/baseline fails closed rather than losing the job.
    pub fn new(
        frozen: Freeze<S, C>,
        baseline: B,
        final_id: u128,
        final_enabled: bool,
        prior: Prior<B, C>,
    ) -> Option<Self> {
        let mut prior_fault = None;
        let phase = match prior {
            Prior::Idle => Phase::Ready,
            Prior::Accepted(ticket)
                if ticket.kind == WriteKind::Checkpoint
                    && ticket.id != final_id
                    && ticket.expected == baseline =>
            {
                Phase::Draining(ticket)
            }
            Prior::AcceptedWithFault(ticket, fault)
                if ticket.kind == WriteKind::Checkpoint
                    && ticket.id != final_id
                    && ticket.expected == baseline =>
            {
                prior_fault = Some(fault);
                Phase::Draining(ticket)
            }
            Prior::Accepted(_) | Prior::AcceptedWithFault(_, _) => return None,
            Prior::Unconfirmed(fault) => Phase::Unconfirmed(fault),
        };
        Some(Self {
            frozen,
            baseline,
            final_id,
            phase,
            invalidated: false,
            final_receipt_confirmed: false,
            final_enabled,
            prior_fault,
        })
    }

    /// Any observed loss of exact review/guard remains retired, even if
    /// values subsequently return to A (ABA). An accepted writer is never
    /// discarded on invalidation.
    fn review_live(&mut self, current: &Freeze<S, C>, guards_clear: bool) -> bool {
        self.invalidated |= !guards_clear || current != &self.frozen;
        !self.invalidated
    }

    pub fn pending(&self) -> Option<&Ticket<B, C>> {
        match &self.phase {
            Phase::Draining(ticket) | Phase::FinalPending(ticket) => Some(ticket),
            _ => None,
        }
    }

    /// Ignore unrelated/late/duplicate receipts without mutating the active
    /// writer. A malformed positive receipt for the actual ticket is Unknown,
    /// never confirmation. Only terminal exact receipts advance baseline.
    pub fn receive(&mut self, completed: &Ticket<B, C>, outcome: Outcome<B, C>) -> bool {
        if self.pending() != Some(completed) {
            return false;
        }
        let kind = completed.kind;
        self.phase = match outcome {
            Outcome::Confirmed { document, current } if current == completed.capture => {
                self.baseline = document;
                match kind {
                    WriteKind::Checkpoint => self
                        .prior_fault
                        .take()
                        .map_or(Phase::Ready, Phase::Unconfirmed),
                    WriteKind::Final => {
                        self.final_receipt_confirmed = true;
                        Phase::Confirmed
                    }
                }
            }
            Outcome::RejectedBeforeWrite => Phase::Unconfirmed(match kind {
                WriteKind::Checkpoint => Failure::CheckpointRejected,
                WriteKind::Final => Failure::FinalRejected,
            }),
            _ => Phase::Unconfirmed(match kind {
                WriteKind::Checkpoint => Failure::CheckpointUnknown,
                WriteKind::Final => Failure::FinalUnknown,
            }),
        };
        true
    }

    /// Never emits a second ticket: Phase::FinalPending is set before returning
    /// SubmitFinal. The actual worker must use ticket.expected CAS and the
    /// frozen capture, not recapture or fresh-retry at callback time.
    pub fn advance(&mut self, current: &Freeze<S, C>, guards_clear: bool) -> Action<B, C> {
        if matches!(&self.phase, Phase::Finished) {
            return Action::Finished;
        }
        let live = self.review_live(current, guards_clear);
        if self.pending().is_some() {
            return Action::AwaitReceipt;
        }
        if !live {
            return Action::ReturnRequired;
        }
        match &self.phase {
            Phase::Ready => {
                if let Some(capture) = self.frozen.capture.as_ref().filter(|_| self.final_enabled) {
                    let ticket = Ticket {
                        id: self.final_id,
                        kind: WriteKind::Final,
                        expected: self.baseline.clone(),
                        capture: capture.clone(),
                    };
                    self.phase = Phase::FinalPending(ticket.clone());
                    Action::SubmitFinal(ticket)
                } else {
                    self.phase = Phase::Skipped;
                    Action::VerifySkipped
                }
            }
            Phase::Confirmed => Action::VerifyConfirmed,
            Phase::Skipped => Action::VerifySkipped,
            Phase::Unconfirmed(fault) => Action::DecideUnconfirmed(*fault),
            _ => unreachable!("pending and finished phases handled above"),
        }
    }

    /// Exact freshly read actual document required, not an earlier cached
    /// baseline. The caller also reruns all pre-existing close guards and
    /// exact dirty consent. If verification is unavailable/changed, no
    /// successful exit authorization; a separate explicit choice is required.
    pub fn verify_exit(
        &mut self,
        current: &Freeze<S, C>,
        guards_clear: bool,
        fresh: Option<&B>,
    ) -> Option<Exit> {
        if !self.review_live(current, guards_clear) {
            return None;
        }
        let reason = match &self.phase {
            Phase::Confirmed => Exit::Confirmed,
            Phase::Skipped => Exit::Skipped,
            _ => return None,
        };
        if fresh != Some(&self.baseline) {
            self.phase = Phase::Unconfirmed(Failure::ReadbackUnconfirmed);
            return None;
        }
        self.phase = Phase::Finished;
        Some(reason)
    }

    /// Separate affirmative user action, never inferred from repeated
    /// window-close, timeout, or a missing reply. No outstanding accepted
    /// writer; exact current review/dirty consent/all close guards still pass.
    pub fn leave_unconfirmed(
        &mut self,
        current: &Freeze<S, C>,
        guards_clear: bool,
    ) -> Option<Exit> {
        if !self.review_live(current, guards_clear) {
            return None;
        }
        let Phase::Unconfirmed(fault) = &self.phase else {
            return None;
        };
        let exit = Exit::ExplicitUnconfirmed(*fault);
        self.phase = Phase::Finished;
        Some(exit)
    }

    /// Explicit cancel/return only when all accepted writers are terminal.
    /// Carry the baseline/fault back to the stopped recorder; do not
    /// implicitly re-arm or discard an unresolved write.
    pub fn return_to_workspace(&mut self) -> Option<Returned<B>> {
        if self.pending().is_some() || matches!(&self.phase, Phase::Finished) {
            return None;
        }
        let result = Returned {
            last_confirmed: self.baseline.clone(),
            unresolved: match &self.phase {
                Phase::Unconfirmed(fault) => Some(*fault),
                _ => None,
            },
            final_receipt_confirmed: self.final_receipt_confirmed,
        };
        self.phase = Phase::Finished;
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Small exact synthetic owner projection; no GPUI/runtime objects.
    #[derive(Clone, Debug, Eq, PartialEq)]
    struct Scope {
        window: u64,
        close_epoch: u64,
        tab: u64,
        pane_generation: u64,
        layout_revision: u64,
        dirty_buffer: Option<&'static str>,
    }

    fn freeze() -> Freeze<Scope, &'static str> {
        Freeze {
            scope: Scope {
                window: 1,
                close_epoch: 7,
                tab: 2,
                pane_generation: 3,
                layout_revision: 4,
                dirty_buffer: Some("acknowledged draft"),
            },
            capture: Some("clean layout"),
        }
    }

    type Ledger = CloseSnapshotLedger<Scope, u64, &'static str>;
    fn checkpoint() -> Ticket<u64, &'static str> {
        Ticket {
            id: 90,
            kind: WriteKind::Checkpoint,
            expected: 11,
            capture: "checkpoint",
        }
    }
    fn submitted(action: Action<u64, &'static str>) -> Ticket<u64, &'static str> {
        let Action::SubmitFinal(ticket) = action else {
            panic!("one final submission expected");
        };
        ticket
    }

    #[test]
    fn prior_drain_final_uses_latest_document_only_once_and_exact_readback() {
        let frozen = freeze();
        let old = checkpoint();
        let mut ledger =
            Ledger::new(frozen.clone(), 11, 91, true, Prior::Accepted(old.clone())).unwrap();
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);
        assert!(ledger.return_to_workspace().is_none());
        assert!(ledger.leave_unconfirmed(&frozen, true).is_none());
        let wrong = Ticket {
            id: 89,
            ..old.clone()
        };
        assert!(!ledger.receive(&wrong, Outcome::Unknown));
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);
        assert!(ledger.receive(
            &old,
            Outcome::Confirmed {
                document: 12,
                current: "checkpoint"
            }
        ));
        assert!(!ledger.receive(&old, Outcome::Unknown));
        let final_ticket = submitted(ledger.advance(&frozen, true));
        assert_eq!(final_ticket.expected, 12);
        assert_eq!(final_ticket.capture, "clean layout");
        assert_eq!(final_ticket.kind, WriteKind::Final);
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);
        assert!(ledger.verify_exit(&frozen, true, Some(&12)).is_none());
        assert!(ledger.receive(
            &final_ticket,
            Outcome::Confirmed {
                document: 13,
                current: "clean layout"
            }
        ));
        assert_eq!(ledger.advance(&frozen, true), Action::VerifyConfirmed);
        assert_eq!(
            ledger.verify_exit(&frozen, true, Some(&13)),
            Some(Exit::Confirmed)
        );
        assert_eq!(ledger.advance(&frozen, true), Action::Finished);
        assert!(ledger.verify_exit(&frozen, true, Some(&13)).is_none());
    }

    #[test]
    fn rejected_or_unknown_checkpoint_never_submits_final() {
        let frozen = freeze();
        for (outcome, fault) in [
            (Outcome::RejectedBeforeWrite, Failure::CheckpointRejected),
            (Outcome::Unknown, Failure::CheckpointUnknown),
            (
                Outcome::Confirmed {
                    document: 12,
                    current: "different",
                },
                Failure::CheckpointUnknown,
            ),
        ] {
            let old = checkpoint();
            let mut ledger =
                Ledger::new(frozen.clone(), 11, 91, true, Prior::Accepted(old.clone())).unwrap();
            assert!(ledger.receive(&old, outcome));
            assert_eq!(
                ledger.advance(&frozen, true),
                Action::DecideUnconfirmed(fault)
            );
            assert!(ledger.verify_exit(&frozen, true, Some(&11)).is_none());
            assert_eq!(
                ledger.return_to_workspace(),
                Some(Returned {
                    last_confirmed: 11,
                    unresolved: Some(fault),
                    final_receipt_confirmed: false,
                })
            );
        }
    }

    #[test]
    fn final_unknown_or_rejected_requires_separate_explicit_choice() {
        let frozen = freeze();
        for (outcome, fault) in [
            (Outcome::RejectedBeforeWrite, Failure::FinalRejected),
            (Outcome::Unknown, Failure::FinalUnknown),
        ] {
            let mut ledger = Ledger::new(frozen.clone(), 11, 91, true, Prior::Idle).unwrap();
            let final_ticket = submitted(ledger.advance(&frozen, true));
            assert!(ledger.leave_unconfirmed(&frozen, true).is_none());
            assert!(ledger.return_to_workspace().is_none());
            assert!(ledger.receive(&final_ticket, outcome));
            assert_eq!(
                ledger.advance(&frozen, true),
                Action::DecideUnconfirmed(fault)
            );
            assert_eq!(
                ledger.advance(&frozen, true),
                Action::DecideUnconfirmed(fault)
            );
            assert!(ledger.verify_exit(&frozen, true, Some(&11)).is_none());
            assert_eq!(
                ledger.leave_unconfirmed(&frozen, true),
                Some(Exit::ExplicitUnconfirmed(fault))
            );
            assert!(ledger.leave_unconfirmed(&frozen, true).is_none());
        }
    }

    #[test]
    fn changed_owner_layout_dirty_consent_or_guard_retires_even_if_aba() {
        let frozen = freeze();
        let changes = [
            Freeze {
                scope: Scope {
                    window: 9,
                    ..frozen.scope.clone()
                },
                ..frozen.clone()
            },
            Freeze {
                scope: Scope {
                    close_epoch: 9,
                    ..frozen.scope.clone()
                },
                ..frozen.clone()
            },
            Freeze {
                scope: Scope {
                    pane_generation: 9,
                    ..frozen.scope.clone()
                },
                ..frozen.clone()
            },
            Freeze {
                scope: Scope {
                    layout_revision: 9,
                    ..frozen.scope.clone()
                },
                ..frozen.clone()
            },
            Freeze {
                scope: Scope {
                    dirty_buffer: Some("new draft"),
                    ..frozen.scope.clone()
                },
                ..frozen.clone()
            },
            Freeze {
                capture: Some("changed layout"),
                ..frozen.clone()
            },
        ];
        for changed in changes {
            let mut ledger = Ledger::new(frozen.clone(), 11, 91, true, Prior::Idle).unwrap();
            let final_ticket = submitted(ledger.advance(&frozen, true));
            assert_eq!(ledger.advance(&changed, true), Action::AwaitReceipt);
            assert!(ledger.receive(
                &final_ticket,
                Outcome::Confirmed {
                    document: 12,
                    current: "clean layout"
                }
            ));
            assert_eq!(ledger.advance(&frozen, true), Action::ReturnRequired);
            assert!(ledger.verify_exit(&frozen, true, Some(&12)).is_none());
            assert!(ledger.leave_unconfirmed(&frozen, true).is_none());
            assert_eq!(
                ledger.return_to_workspace(),
                Some(Returned {
                    last_confirmed: 12,
                    unresolved: None,
                    final_receipt_confirmed: true,
                })
            );
        }
        let mut ledger = Ledger::new(
            frozen.clone(),
            11,
            91,
            true,
            Prior::Unconfirmed(Failure::CheckpointUnknown),
        )
        .unwrap();
        assert!(ledger.leave_unconfirmed(&frozen, false).is_none());
        assert!(ledger.leave_unconfirmed(&frozen, true).is_none());
        assert_eq!(ledger.advance(&frozen, true), Action::ReturnRequired);
    }

    #[test]
    fn no_nonempty_layout_skips_final_but_still_drains_and_rechecks() {
        let frozen = Freeze {
            capture: None,
            ..freeze()
        };
        let old = checkpoint();
        let mut ledger =
            Ledger::new(frozen.clone(), 11, 91, true, Prior::Accepted(old.clone())).unwrap();
        assert_eq!(ledger.advance(&frozen, true), Action::AwaitReceipt);
        assert!(ledger.receive(
            &old,
            Outcome::Confirmed {
                document: 12,
                current: "checkpoint"
            }
        ));
        assert_eq!(ledger.advance(&frozen, true), Action::VerifySkipped);
        assert_eq!(
            ledger.verify_exit(&frozen, true, Some(&12)),
            Some(Exit::Skipped)
        );
    }

    #[test]
    fn readback_stale_is_not_confirmed_and_never_rewrites() {
        let frozen = freeze();
        let mut ledger = Ledger::new(frozen.clone(), 11, 91, true, Prior::Idle).unwrap();
        let ticket = submitted(ledger.advance(&frozen, true));
        assert!(ledger.receive(
            &ticket,
            Outcome::Confirmed {
                document: 12,
                current: "clean layout"
            }
        ));
        assert!(ledger.verify_exit(&frozen, true, Some(&99)).is_none());
        assert_eq!(
            ledger.advance(&frozen, true),
            Action::DecideUnconfirmed(Failure::ReadbackUnconfirmed)
        );
        assert_eq!(
            ledger.return_to_workspace(),
            Some(Returned {
                last_confirmed: 12,
                unresolved: Some(Failure::ReadbackUnconfirmed),
                final_receipt_confirmed: true,
            })
        );
    }

    #[test]
    fn rejects_non_checkpoint_duplicate_identity_and_wrong_prior_baseline() {
        let frozen = freeze();
        let old = checkpoint();
        assert!(
            Ledger::new(
                frozen.clone(),
                11,
                old.id,
                true,
                Prior::Accepted(old.clone())
            )
            .is_none()
        );
        assert!(Ledger::new(frozen.clone(), 99, 91, true, Prior::Accepted(old.clone())).is_none());
        assert!(
            Ledger::new(
                frozen,
                11,
                91,
                true,
                Prior::Accepted(Ticket {
                    kind: WriteKind::Final,
                    ..old
                })
            )
            .is_none()
        );
    }
    #[test]
    fn same_id_different_ticket_and_late_receipt_do_not_retire_actual_job() {
        let frozen = freeze();
        let mut ledger = Ledger::new(frozen.clone(), 11, 91, true, Prior::Idle).unwrap();
        let final_ticket = submitted(ledger.advance(&frozen, true));
        let wrong = Ticket {
            capture: "different",
            ..final_ticket.clone()
        };
        assert!(!ledger.receive(&wrong, Outcome::Unknown));
        let wrong = Ticket {
            expected: 12,
            ..final_ticket.clone()
        };
        assert!(!ledger.receive(&wrong, Outcome::Unknown));
        assert_eq!(ledger.pending(), Some(&final_ticket));
        assert!(ledger.receive(&final_ticket, Outcome::Unknown));
        assert!(!ledger.receive(
            &final_ticket,
            Outcome::Confirmed {
                document: 12,
                current: "clean layout"
            }
        ));
        assert_eq!(
            ledger.advance(&frozen, true),
            Action::DecideUnconfirmed(Failure::FinalUnknown)
        );
        assert!(ledger.verify_exit(&frozen, true, Some(&12)).is_none());
    }
    #[test]
    fn stopped_recorder_drains_only_and_prior_fault_survives_confirmed_checkpoint() {
        let frozen = freeze();
        let old = checkpoint();
        let mut drain =
            Ledger::new(frozen.clone(), 11, 91, false, Prior::Accepted(old.clone())).unwrap();
        assert_eq!(drain.advance(&frozen, true), Action::AwaitReceipt);
        assert!(drain.receive(
            &old,
            Outcome::Confirmed {
                document: 12,
                current: "checkpoint"
            }
        ));
        assert_eq!(drain.advance(&frozen, true), Action::VerifySkipped);
        assert_eq!(
            drain.verify_exit(&frozen, true, Some(&12)),
            Some(Exit::Skipped)
        );
        let mut fault = Ledger::new(
            frozen.clone(),
            11,
            91,
            false,
            Prior::AcceptedWithFault(old.clone(), Failure::PriorCaptureUnconfirmed),
        )
        .unwrap();
        assert!(fault.receive(
            &old,
            Outcome::Confirmed {
                document: 12,
                current: "checkpoint"
            }
        ));
        assert_eq!(
            fault.advance(&frozen, true),
            Action::DecideUnconfirmed(Failure::PriorCaptureUnconfirmed)
        );
        assert_eq!(fault.return_to_workspace().unwrap().last_confirmed, 12);
    }
}
