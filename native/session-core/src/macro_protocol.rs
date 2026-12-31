//! Explicit in-memory command macro boundary: based on Tauri
//! macroRecorder/macroReplay/macroLimits/commandPrivacy. No keyboard capture,
//! output parsing, persistent history, shell execution, route fallback or retry.
//! Caller must provide exact current connected SSH owner and actual channel
//! write acknowledgement; QueueReceipt alone is deliberately insufficient.
use crate::{
    multi_exec::{CommandText, MAX_COMMAND_BYTES},
    profiles::command_history::SessionStamp,
};
use regex::RegexSet;
use std::{sync::OnceLock, time::Duration};

pub const MAX_STEPS: usize = 20;
pub const TOTAL_BYTES: usize = 65_536;
pub const MAX_DELAY: Duration = Duration::from_secs(60);
pub const TOTAL_DELAY: Duration = Duration::from_secs(300);

/// Known sensitive patterns from the existing Tauri privacy filter. This is
/// a conservative heuristic, not a proof that arbitrary text contains no
/// secrets. The caller must explain that limitation and only record explicitly
/// confirmed ordinary commands, never interactive terminal input.
pub(crate) fn sensitive(command: &str) -> bool {
    static PATTERNS: OnceLock<RegexSet> = OnceLock::new();
    PATTERNS.get_or_init(||RegexSet::new([
        r"(?i)\b(?:passwd|sshpass)\b",
        r"(?i)\bsudo\s+-s\b",
        r"(?i)\b(?:mysql|mariadb|psql|redis-cli)\b[^\n\r]*\s-p(?:\S+)?",
        r"(?i)\b[\w-]*(?:password|passwd|token|secret|access[_-]?key|api[_-]?key|private[_-]?key)[\w-]*\s*=",
        r"(?i)(?:^|\s)--?(?:[\w-]*[_-])?(?:password|passwd|passphrase|token|secret|api[_-]?key|access[_-]?key|private[_-]?key|pw|oauth2-bearer)(?:\b|=)",
        r#"(?i)\bauthorization\b["']?\s*[:=]\s*["']?\s*(?:basic|bearer)\b"#,
        r"(?i)\b[a-z][\w+.-]*://[^\s/@]+(?::[^\s/@]*)?@",
        r"(?i)\b(?:curl|wget)\b[^\r\n]*\s(?:-u\b|--user(?:\s|=))",
        r"(?i)\b(?:cmdkey|convertto-securestring|set-secret)\b",
        r"(?i)\bsecurity\s+(?:add|find)-(?:generic|internet)-password\b",
        r#"(?i)\b(?:cookie|set-cookie)\b["']?\s*:\s*\S"#,
        r"(?i)(?:^|[\s;|&])(?:sudo|su|ssh|sftp|login|mysql|mariadb|psql|redis-cli)(?:\s|$)",
        r"(?i)\b(?:read\s+-s|aws\s+configure|gcloud\s+auth|az\s+login|getpass)\b",
    ]).expect("fixed macro privacy patterns")).is_match(command)
}

#[derive(Clone, Eq, PartialEq)]
pub struct Owner {
    session: SessionStamp,
    tab: u64,
    pane: u64,
    generation: u64,
}
impl Owner {
    pub fn new(session: &SessionStamp, tab: u64, pane: u64, generation: u64) -> Self {
        Self {
            session: session.clone(),
            tab,
            pane,
            generation,
        }
    }
}
#[derive(Clone, Eq, PartialEq)]
pub struct Step {
    command: String,
    delay: Duration,
}
impl Step {
    pub fn new(command: String, delay: Duration) -> Result<Self, Validation> {
        validate_command(&command)?;
        if delay > MAX_DELAY {
            return Err(Validation::Delay);
        }
        Ok(Self { command, delay })
    }
    pub fn command(&self) -> &str {
        &self.command
    }
    pub fn delay(&self) -> Duration {
        self.delay
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Validation {
    Steps,
    Command,
    Sensitive,
    Delay,
    Pending,
    Owner,
    Limit,
}
fn validate_command(command: &str) -> Result<(), Validation> {
    // Use actual native single-command bound (currently 4 KiB); Tauri had
    // 16 KiB per step. Do not silently extend native queue limits here.
    if command.len() > MAX_COMMAND_BYTES {
        return Err(Validation::Command);
    }
    if sensitive(command) {
        return Err(Validation::Sensitive);
    }
    if CommandText::new(command, true).is_none() {
        return Err(Validation::Command);
    }
    Ok(())
}
/// A database row or local queue admission is not proof of actual delivery.
/// Only the transport's explicit channel write result may return Accepted.
/// Never means shell command execution or success on the remote host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteOutcome {
    ChannelAccepted,
    NotAdmitted,
    QueuedOnly,
    PotentiallyWritten,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordStop {
    User,
    StaleOwner,
    Partial,
    Sensitive,
    Invalid,
    Limit,
    WriteUnconfirmed,
}
#[derive(Clone, Eq, PartialEq)]
pub struct RecordTicket {
    nonce: u128,
    sequence: u64,
}
struct Pending {
    ticket: RecordTicket,
    step: Step,
    at: Duration,
}
pub struct Recorder {
    owner: Option<Owner>,
    nonce: u128,
    seq: u64,
    steps: Vec<Step>,
    total_bytes: usize,
    total_delay: Duration,
    last_at: Option<Duration>,
    pending: Option<Pending>,
    recording: bool,
    stopped: Option<RecordStop>,
}
impl Default for Recorder {
    fn default() -> Self {
        Self {
            owner: None,
            nonce: rand::random(),
            seq: 0,
            steps: Vec::new(),
            total_bytes: 0,
            total_delay: Duration::ZERO,
            last_at: None,
            pending: None,
            recording: false,
            stopped: None,
        }
    }
}
impl Recorder {
    /// User explicitly cleared any existing macro first. Starting does not
    /// silently discard an earlier reviewed macro or pending write.
    pub fn start(&mut self, owner: Owner) -> Result<(), Validation> {
        if self.recording || self.pending.is_some() || !self.steps.is_empty() {
            return Err(Validation::Pending);
        }
        self.nonce = rand::random();
        self.seq = 0;
        self.owner = Some(owner);
        self.recording = true;
        self.stopped = None;
        self.last_at = None;
        self.total_bytes = 0;
        self.total_delay = Duration::ZERO;
        Ok(())
    }
    pub fn recording(&self) -> bool {
        self.recording
    }
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }
    pub fn stopped(&self) -> Option<RecordStop> {
        self.stopped
    }
    pub fn stop(&mut self, reason: RecordStop) {
        self.recording = false;
        self.pending = None;
        self.stopped = Some(reason);
        self.nonce = rand::random();
    }
    pub fn clear(&mut self) {
        *self = Self::default();
    }
    pub fn reconcile(&mut self, current: Option<&Owner>) {
        if self.recording && self.owner.as_ref() != current {
            self.stop(RecordStop::StaleOwner);
        }
    }
    /// Only a single explicit reviewed sender action, with app-defined
    /// monotonic relative time, may be offered. Multi-target or raw PTY input
    /// never calls this method. No-CR (partial) stops recording.
    pub fn begin(
        &mut self,
        owner: &Owner,
        command: &str,
        append_enter: bool,
        at: Duration,
    ) -> Option<RecordTicket> {
        if !self.recording {
            return None;
        }
        if self.pending.is_some() {
            // A second command arrived before the first receipt: stop rather
            // than silently omit an intervening command from the macro.
            self.stop(RecordStop::Partial);
            return None;
        }
        if self.owner.as_ref() != Some(owner) {
            self.stop(RecordStop::StaleOwner);
            return None;
        }
        if !append_enter {
            self.stop(RecordStop::Partial);
            return None;
        }
        if let Err(e) = validate_command(command) {
            self.stop(if e == Validation::Sensitive {
                RecordStop::Sensitive
            } else {
                RecordStop::Invalid
            });
            return None;
        }
        let delay = match self.last_at {
            None => Duration::ZERO,
            Some(previous) => match at.checked_sub(previous) {
                Some(d) => d,
                None => {
                    self.stop(RecordStop::Invalid);
                    return None;
                }
            },
        };
        if self.steps.len() >= MAX_STEPS
            || self.total_bytes + command.len() > TOTAL_BYTES
            || delay > MAX_DELAY
            || self
                .total_delay
                .checked_add(delay)
                .is_none_or(|d| d > TOTAL_DELAY)
        {
            self.stop(RecordStop::Limit);
            return None;
        }
        let Some(sequence) = self.seq.checked_add(1) else {
            self.stop(RecordStop::Limit);
            return None;
        };
        self.seq = sequence;
        let ticket = RecordTicket {
            nonce: self.nonce,
            sequence,
        };
        self.pending = Some(Pending {
            ticket: ticket.clone(),
            step: Step {
                command: command.to_owned(),
                delay,
            },
            at,
        });
        Some(ticket)
    }
    pub fn finish(&mut self, owner: &Owner, ticket: &RecordTicket, result: WriteOutcome) -> bool {
        if !self.recording || self.pending.as_ref().is_none_or(|p| &p.ticket != ticket) {
            return false;
        }
        if self.owner.as_ref() != Some(owner) {
            self.stop(RecordStop::StaleOwner);
            return false;
        }
        if result != WriteOutcome::ChannelAccepted {
            self.stop(RecordStop::WriteUnconfirmed);
            return false;
        }
        let Some(p) = self.pending.take() else {
            return false;
        };
        self.total_bytes += p.step.command.len();
        self.total_delay += p.step.delay;
        self.last_at = Some(p.at);
        self.steps.push(p.step);
        if self.steps.len() == MAX_STEPS {
            self.stop(RecordStop::Limit);
        }
        true
    }
}

/// A visible, inert plan row. An authored or edited row is not evidence
/// that its command has ever been accepted by an SSH channel.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum DraftOrigin {
    Recorded,
    Authored,
}

#[derive(Clone, Eq, PartialEq)]
pub struct DraftStep {
    step: Step,
    origin: DraftOrigin,
}
impl DraftStep {
    pub fn step(&self) -> &Step {
        &self.step
    }
    pub fn origin(&self) -> DraftOrigin {
        self.origin
    }
}

/// User-only, in-memory editing. No transport, command queue or persistence
/// handle. ReviewedPlan validation is shared with the actual playback path.
pub enum DraftEdit {
    Append(Step),
    Replace {
        index: usize,
        expected: DraftStep,
        step: Step,
    },
    Delay {
        index: usize,
        expected: DraftStep,
        delay: Duration,
    },
    Remove {
        index: usize,
        expected: DraftStep,
    },
}
pub struct DraftPlan {
    owner: Owner,
    rows: Vec<DraftStep>,
}
impl DraftPlan {
    pub fn new(owner: Owner) -> Self {
        Self {
            owner,
            rows: Vec::new(),
        }
    }
    pub fn rows(&self) -> &[DraftStep] {
        &self.rows
    }
    pub fn steps(&self) -> Vec<Step> {
        self.rows.iter().map(|row| row.step.clone()).collect()
    }
    pub fn clear(&mut self) {
        self.rows.clear();
    }
    pub fn edit(&mut self, current: &Owner, action: DraftEdit) -> Result<(), Validation> {
        if current != &self.owner {
            return Err(Validation::Owner);
        }
        let mut candidate = self.rows.clone();
        let authored = |step| DraftStep {
            step,
            origin: DraftOrigin::Authored,
        };
        match action {
            DraftEdit::Append(step) => candidate.push(authored(step)),
            DraftEdit::Replace {
                index,
                expected,
                step,
            } => {
                if candidate.get(index) != Some(&expected) {
                    return Err(Validation::Steps);
                }
                candidate[index] = authored(step);
            }
            DraftEdit::Delay {
                index,
                expected,
                delay,
            } => {
                if candidate.get(index) != Some(&expected) {
                    return Err(Validation::Steps);
                }
                let step = Step::new(expected.step.command, delay)?;
                candidate[index] = authored(step);
            }
            DraftEdit::Remove { index, expected } => {
                if candidate.get(index) != Some(&expected) {
                    return Err(Validation::Steps);
                }
                candidate.remove(index);
            }
        }
        if !candidate.is_empty() {
            ReviewedPlan::new(
                self.owner.clone(),
                candidate.iter().map(|row| row.step.clone()).collect(),
            )?;
        }
        self.rows = candidate;
        Ok(())
    }
    /// Only copies the Recorder's own accepted-step list; a manual edit
    /// can never create a recorded row. The caller keeps actual recording
    /// mutually exclusive with authoring and playback.
    pub fn copy_recorded(
        &mut self,
        current: &Owner,
        recorder: &Recorder,
    ) -> Result<(), Validation> {
        if current != &self.owner || recorder.owner.as_ref() != Some(current) {
            return Err(Validation::Owner);
        }
        if self
            .rows
            .iter()
            .any(|row| row.origin != DraftOrigin::Recorded)
        {
            return Err(Validation::Pending);
        }
        let steps = recorder.steps();
        if !steps.is_empty() {
            ReviewedPlan::new(self.owner.clone(), steps.to_vec())?;
        }
        self.rows = steps
            .iter()
            .cloned()
            .map(|step| DraftStep {
                step,
                origin: DraftOrigin::Recorded,
            })
            .collect();
        Ok(())
    }
}

/// Exact one-owner plan, reviewed anew before playback. No profile or
/// recipient title resolution. Private command strings are not Debug.
pub struct ReviewedPlan {
    owner: Owner,
    steps: Vec<Step>,
}
impl ReviewedPlan {
    pub fn new(owner: Owner, steps: Vec<Step>) -> Result<Self, Validation> {
        if steps.is_empty() || steps.len() > MAX_STEPS {
            return Err(Validation::Steps);
        }
        let mut bytes = 0usize;
        let mut delay = Duration::ZERO;
        for step in &steps {
            validate_command(&step.command)?;
            bytes += step.command.len();
            delay = delay.checked_add(step.delay).ok_or(Validation::Delay)?;
            if bytes > TOTAL_BYTES {
                return Err(Validation::Limit);
            }
            if step.delay > MAX_DELAY || delay > TOTAL_DELAY {
                return Err(Validation::Delay);
            }
        }
        Ok(Self { owner, steps })
    }
    pub fn owner(&self) -> &Owner {
        &self.owner
    }
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }
}
#[derive(Clone, Eq, PartialEq)]
pub struct DispatchId {
    nonce: u128,
    index: usize,
}
pub struct Dispatch {
    pub id: DispatchId,
    pub command: CommandText,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Finish {
    Completed,
    CancelledBeforeNext,
    CancelledPossiblyWritten,
    StaleOwner,
    StaleOwnerPossiblyWritten,
    Unconfirmed,
    InvalidTime,
}
pub enum Next {
    Wait(Duration),
    AwaitReceipt,
    Dispatch(Dispatch),
    Done(Finish),
}
pub struct Playback {
    plan: ReviewedPlan,
    nonce: u128,
    index: usize,
    last: Duration,
    pending: Option<DispatchId>,
    done: Option<Finish>,
}
impl Playback {
    pub fn start(plan: ReviewedPlan, now: Duration) -> Self {
        Self {
            plan,
            nonce: rand::random(),
            index: 0,
            last: now,
            pending: None,
            done: None,
        }
    }
    pub fn completed_steps(&self) -> usize {
        self.index
    }
    /// One dispatch at a time. Caller must perform fresh owner/generation and
    /// actual transport checks even after this method returns.
    pub fn next(&mut self, current: Option<&Owner>, now: Duration) -> Next {
        if let Some(done) = self.done {
            return Next::Done(done);
        }
        if current != Some(&self.plan.owner) {
            let done = if self.pending.take().is_some() {
                Finish::StaleOwnerPossiblyWritten
            } else {
                Finish::StaleOwner
            };
            self.done = Some(done);
            return Next::Done(done);
        }
        if self.pending.is_some() {
            return Next::AwaitReceipt;
        }
        if self.index == self.plan.steps.len() {
            self.done = Some(Finish::Completed);
            return Next::Done(Finish::Completed);
        }
        let step = &self.plan.steps[self.index];
        let Some(elapsed) = now.checked_sub(self.last) else {
            self.done = Some(Finish::InvalidTime);
            return Next::Done(Finish::InvalidTime);
        };
        if elapsed < step.delay {
            return Next::Wait(step.delay - elapsed);
        }
        let Some(command) = CommandText::new(&step.command, true) else {
            self.done = Some(Finish::Unconfirmed);
            return Next::Done(Finish::Unconfirmed);
        };
        let id = DispatchId {
            nonce: self.nonce,
            index: self.index,
        };
        self.pending = Some(id.clone());
        Next::Dispatch(Dispatch { id, command })
    }
    pub fn finish(
        &mut self,
        current: Option<&Owner>,
        id: &DispatchId,
        outcome: WriteOutcome,
        now: Duration,
    ) -> bool {
        if self.done.is_some() || self.pending.as_ref() != Some(id) {
            return false;
        }
        self.pending = None;
        if current != Some(&self.plan.owner) {
            self.done = Some(Finish::StaleOwnerPossiblyWritten);
            return false;
        }
        if now < self.last {
            self.done = Some(Finish::Unconfirmed);
            return false;
        }
        if outcome != WriteOutcome::ChannelAccepted {
            self.done = Some(Finish::Unconfirmed);
            return false;
        }
        self.index += 1;
        self.last = now;
        if self.index == self.plan.steps.len() {
            self.done = Some(Finish::Completed);
        }
        true
    }
    /// Already issued bytes may have been admitted; don't promise rollback.
    /// A late old write receipt cannot revive playback.
    pub fn cancel(&mut self) -> Finish {
        if let Some(done) = self.done {
            return done;
        }
        let done = if self.pending.take().is_some() {
            Finish::CancelledPossiblyWritten
        } else {
            Finish::CancelledBeforeNext
        };
        self.done = Some(done);
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn owner() -> Owner {
        Owner::new(&SessionStamp::new(), 1, 2, 3)
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }
    #[test]
    fn manual_draft_is_inert_and_only_reviewed_exact_owner_can_start_playback() {
        let own = owner();
        let mut draft = DraftPlan::new(own.clone());
        let recorder = Recorder::default();
        let step = Step::new("echo manual".into(), ms(20)).unwrap();
        assert!(matches!(
            draft.edit(&owner(), DraftEdit::Append(step.clone())),
            Err(Validation::Owner)
        ));
        assert!(draft.rows().is_empty());
        draft.edit(&own, DraftEdit::Append(step.clone())).unwrap();
        assert!(recorder.steps().is_empty());
        assert!(draft.rows()[0].origin() == DraftOrigin::Authored);
        assert!(draft.rows()[0].step() == &step);
        let old = draft.rows()[0].clone();
        draft
            .edit(
                &own,
                DraftEdit::Delay {
                    index: 0,
                    expected: old.clone(),
                    delay: ms(40),
                },
            )
            .unwrap();
        assert!(draft.rows()[0].step().command() == "echo manual");
        assert_eq!(draft.rows()[0].step().delay(), ms(40));
        assert!(matches!(
            draft.edit(
                &own,
                DraftEdit::Remove {
                    index: 0,
                    expected: old
                }
            ),
            Err(Validation::Steps)
        ));
        let reviewed = ReviewedPlan::new(own.clone(), draft.steps()).unwrap();
        let mut unrelated = Playback::start(reviewed, ms(0));
        assert!(matches!(
            unrelated.next(Some(&owner()), ms(100)),
            Next::Done(Finish::StaleOwner)
        ));
        let reviewed = ReviewedPlan::new(own.clone(), draft.steps()).unwrap();
        let mut playback = Playback::start(reviewed, ms(0));
        assert!(matches!(playback.next(Some(&own), ms(39)), Next::Wait(_)));
        assert!(matches!(
            playback.next(Some(&own), ms(40)),
            Next::Dispatch(_)
        ));
        // All draft edits are purely local and never touch the Recorder or transport.
        assert!(recorder.steps().is_empty());
    }
    #[test]
    fn recording_provenance_cannot_be_forged_by_manual_edit_or_unaccepted_receipt() {
        let own = owner();
        let mut draft = DraftPlan::new(own.clone());
        let mut recorder = Recorder::default();
        recorder.start(own.clone()).unwrap();
        let ticket = recorder.begin(&own, "echo recorded", true, ms(10)).unwrap();
        draft.copy_recorded(&own, &recorder).unwrap();
        assert!(draft.rows().is_empty());
        assert!(recorder.finish(&own, &ticket, WriteOutcome::ChannelAccepted));
        draft.copy_recorded(&own, &recorder).unwrap();
        assert!(draft.rows()[0].origin() == DraftOrigin::Recorded);
        let original = draft.rows()[0].clone();
        draft
            .edit(
                &own,
                DraftEdit::Replace {
                    index: 0,
                    expected: original,
                    step: Step::new("echo changed".into(), ms(0)).unwrap(),
                },
            )
            .unwrap();
        assert!(draft.rows()[0].origin() == DraftOrigin::Authored);
        assert!(matches!(
            draft.copy_recorded(&own, &recorder),
            Err(Validation::Pending)
        ));
        assert_eq!(draft.rows()[0].step().command(), "echo changed");
        assert!(matches!(
            draft.copy_recorded(&owner(), &recorder),
            Err(Validation::Owner)
        ));
    }
    #[test]
    fn manual_draft_obeys_atomic_step_delay_byte_and_privacy_limits() {
        let own = owner();
        let mut draft = DraftPlan::new(own.clone());
        for _ in 0..5 {
            draft
                .edit(
                    &own,
                    DraftEdit::Append(Step::new("echo x".into(), MAX_DELAY).unwrap()),
                )
                .unwrap();
        }
        assert!(matches!(
            draft.edit(
                &own,
                DraftEdit::Append(Step::new("echo y".into(), ms(1)).unwrap())
            ),
            Err(Validation::Delay)
        ));
        assert_eq!(draft.rows().len(), 5);
        assert!(matches!(
            Step::new("password=synthetic".into(), ms(0)),
            Err(Validation::Sensitive)
        ));
        assert!(matches!(
            Step::new("echo x".into(), MAX_DELAY + ms(1)),
            Err(Validation::Delay)
        ));
        draft.clear();
        for _ in 0..MAX_STEPS {
            draft
                .edit(
                    &own,
                    DraftEdit::Append(Step::new("echo x".into(), ms(0)).unwrap()),
                )
                .unwrap();
        }
        assert!(matches!(
            draft.edit(
                &own,
                DraftEdit::Append(Step::new("echo y".into(), ms(0)).unwrap())
            ),
            Err(Validation::Steps)
        ));
        assert_eq!(draft.rows().len(), MAX_STEPS);
        draft.clear();
        let step = Step::new("x".repeat(MAX_COMMAND_BYTES), ms(0)).unwrap();
        for _ in 0..TOTAL_BYTES / MAX_COMMAND_BYTES {
            draft.edit(&own, DraftEdit::Append(step.clone())).unwrap();
        }
        assert!(matches!(
            draft.edit(&own, DraftEdit::Append(step)),
            Err(Validation::Limit)
        ));
        assert_eq!(draft.rows().len(), TOTAL_BYTES / MAX_COMMAND_BYTES);
    }
    #[test]
    fn recorder_masks_known_secrets_and_requires_exact_actual_channel_receipt() {
        let own = owner();
        let mut r = Recorder::default();
        r.start(own.clone()).unwrap();
        let ticket = r.begin(&own, "echo A", true, ms(10)).unwrap();
        assert!(!r.finish(
            &own,
            &RecordTicket {
                nonce: 0,
                sequence: 1
            },
            WriteOutcome::ChannelAccepted
        ));
        assert!(r.finish(&own, &ticket, WriteOutcome::ChannelAccepted));
        let ticket = r.begin(&own, "echo B", true, ms(25)).unwrap();
        assert!(r.finish(&own, &ticket, WriteOutcome::ChannelAccepted));
        assert_eq!(r.steps()[1].delay(), ms(15));
        assert!(
            r.begin(&own, "export API_KEY=synthetic", true, ms(26))
                .is_none()
        );
        assert_eq!(r.stopped(), Some(RecordStop::Sensitive));
        assert_eq!(r.steps().len(), 2);
        assert!(r.start(own.clone()).is_err());
        r.clear();
        r.start(own.clone()).unwrap();
        let ticket = r.begin(&own, "echo C", true, ms(0)).unwrap();
        assert!(!r.finish(&own, &ticket, WriteOutcome::QueuedOnly));
        assert!(r.steps().is_empty());
        assert_eq!(r.stopped(), Some(RecordStop::WriteUnconfirmed));
    }
    #[test]
    fn recorder_rejects_partial_owner_change_duration_and_privacy_patterns() {
        for text in [
            "ssh user@host",
            "sudo -S foo",
            "mysql -psynthetic",
            "curl -u bob:secret https://a",
            "set-cookie: abc",
            "aws configure",
            "read -s x",
            "password=synthetic",
        ] {
            assert!(
                matches!(
                    Step::new(text.into(), Duration::ZERO),
                    Err(Validation::Sensitive)
                ),
                "{text}"
            );
        }
        let own = owner();
        let mut r = Recorder::default();
        r.start(own.clone()).unwrap();
        assert!(r.begin(&own, "echo ok", false, ms(0)).is_none());
        assert_eq!(r.stopped(), Some(RecordStop::Partial));
        r.clear();
        r.start(own.clone()).unwrap();
        r.reconcile(Some(&owner()));
        assert_eq!(r.stopped(), Some(RecordStop::StaleOwner));
        r.clear();
        r.start(own.clone()).unwrap();
        let ticket = r.begin(&own, "echo A", true, ms(5)).unwrap();
        r.finish(&own, &ticket, WriteOutcome::ChannelAccepted);
        assert!(r.begin(&own, "echo B", true, ms(65_000)).is_none());
        assert_eq!(r.stopped(), Some(RecordStop::Limit));
    }
    #[test]
    fn replay_requires_current_exact_owner_delay_and_single_channel_write() {
        let own = owner();
        let plan = ReviewedPlan::new(
            own.clone(),
            vec![
                Step::new("echo A".into(), ms(10)).unwrap(),
                Step::new("echo B".into(), ms(20)).unwrap(),
            ],
        )
        .unwrap();
        let mut p = Playback::start(plan, ms(100));
        assert!(matches!(p.next(Some(&own),ms(109)),Next::Wait(d) if d==ms(1)));
        let Next::Dispatch(a) = p.next(Some(&own), ms(110)) else {
            panic!("first dispatch")
        };
        assert!(matches!(p.next(Some(&own), ms(111)), Next::AwaitReceipt));
        assert!(!p.finish(
            Some(&own),
            &DispatchId { nonce: 0, index: 1 },
            WriteOutcome::ChannelAccepted,
            ms(115)
        ));
        assert!(p.finish(Some(&own), &a.id, WriteOutcome::ChannelAccepted, ms(115)));
        assert!(matches!(p.next(Some(&own), ms(134)), Next::Wait(_)));
        let Next::Dispatch(b) = p.next(Some(&own), ms(135)) else {
            panic!("second dispatch")
        };
        assert!(!p.finish(Some(&own), &b.id, WriteOutcome::QueuedOnly, ms(136)));
        assert!(matches!(
            p.next(Some(&own), ms(200)),
            Next::Done(Finish::Unconfirmed)
        ));
        assert_eq!(p.completed_steps(), 1);
    }
    #[test]
    fn overlapping_receipts_and_owner_change_after_dispatch_fail_closed() {
        let own = owner();
        let mut r = Recorder::default();
        r.start(own.clone()).unwrap();
        let first = r.begin(&own, "echo A", true, ms(1)).unwrap();
        assert!(r.begin(&own, "echo B", true, ms(2)).is_none());
        assert_eq!(r.stopped(), Some(RecordStop::Partial));
        assert!(!r.finish(&own, &first, WriteOutcome::ChannelAccepted));
        assert!(r.steps().is_empty());
        let plan = ReviewedPlan::new(
            own.clone(),
            vec![Step::new("echo A".into(), ms(0)).unwrap()],
        )
        .unwrap();
        let mut p = Playback::start(plan, ms(0));
        let Next::Dispatch(d) = p.next(Some(&own), ms(0)) else {
            panic!("dispatch")
        };
        assert!(matches!(
            p.next(Some(&owner()), ms(1)),
            Next::Done(Finish::StaleOwnerPossiblyWritten)
        ));
        assert!(!p.finish(Some(&own), &d.id, WriteOutcome::ChannelAccepted, ms(2)));
    }
    #[test]
    fn cancel_or_other_owner_never_produces_next_command_and_late_reply_cannot_revive() {
        let own = owner();
        let make = || {
            ReviewedPlan::new(
                own.clone(),
                vec![Step::new("echo A".into(), ms(0)).unwrap()],
            )
            .unwrap()
        };
        let mut p = Playback::start(make(), ms(0));
        assert_eq!(p.cancel(), Finish::CancelledBeforeNext);
        assert!(matches!(
            p.next(Some(&own), ms(1)),
            Next::Done(Finish::CancelledBeforeNext)
        ));
        let mut p = Playback::start(make(), ms(0));
        let Next::Dispatch(d) = p.next(Some(&own), ms(0)) else {
            panic!("dispatch")
        };
        assert_eq!(p.cancel(), Finish::CancelledPossiblyWritten);
        assert!(!p.finish(Some(&own), &d.id, WriteOutcome::ChannelAccepted, ms(1)));
        assert!(matches!(
            p.next(Some(&own), ms(100)),
            Next::Done(Finish::CancelledPossiblyWritten)
        ));
        let mut p = Playback::start(make(), ms(0));
        assert!(matches!(
            p.next(Some(&owner()), ms(1)),
            Next::Done(Finish::StaleOwner)
        ));
    }
}
