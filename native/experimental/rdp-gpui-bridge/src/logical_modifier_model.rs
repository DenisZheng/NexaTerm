//! Test-only protocol model. Deliberately not connected to GPUI, the session
//! worker, or any transport. An aggregate modifier observation does not prove
//! physical key identity, AltGr, or input provenance.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scope {
    owner: u64,
    frame: u64,
    lease: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Logical {
    Shift,
    Ctrl,
    Alt,
}

impl Logical {
    const ORDER: [Self; 3] = [Self::Shift, Self::Ctrl, Self::Alt];

    fn bit(self) -> u8 {
        match self {
            Self::Shift => 1,
            Self::Ctrl => 2,
            Self::Alt => 4,
        }
    }

    // Canonical logical-left Set-1 make/break bytes, not physical identity.
    fn bytes(self, release: bool) -> u8 {
        let make = match self {
            Self::Shift => 0x2a,
            Self::Ctrl => 0x1d,
            Self::Alt => 0x38,
        };
        make | if release { 0x80 } else { 0 }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Step {
    scope: Scope,
    serial: u64,
    key: Logical,
    release: bool,
}

impl Step {
    fn byte(&self) -> u8 {
        self.key.bytes(self.release)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Confirmed,
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
enum Refuse {
    Closed,
    Invalid,
    Busy,
    Held,
}

struct Model {
    scope: Scope,
    serial: u64,
    confirmed: u8,
    pending: Option<(u64, Logical, bool)>,
    closed: bool,
}

impl Model {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            serial: 0,
            confirmed: 0,
            pending: None,
            closed: false,
        }
    }

    // A new, independently reviewed logical observation is required for
    // every step. Never store a target or schedule a subsequent send.
    fn step(
        &mut self,
        scope: Scope,
        desired: u8,
        nonmodifier_held: bool,
        button_held: bool,
    ) -> Result<Option<Step>, Refuse> {
        if self.closed {
            return Err(Refuse::Closed);
        }
        if self.scope != scope || desired & !7 != 0 {
            self.revoke();
            return Err(Refuse::Invalid);
        }
        if self.pending.is_some() {
            self.revoke();
            return Err(Refuse::Busy);
        }
        if desired == self.confirmed {
            return Ok(None);
        }
        if nonmodifier_held || button_held {
            self.revoke();
            return Err(Refuse::Held);
        }
        let release_bits = self.confirmed & !desired;
        let press_bits = desired & !self.confirmed;
        // Release in reverse canonical order, before any new press.
        let choice = Logical::ORDER
            .into_iter()
            .rev()
            .find(|key| release_bits & key.bit() != 0)
            .map(|key| (key, true))
            .or_else(|| {
                Logical::ORDER
                    .into_iter()
                    .find(|key| press_bits & key.bit() != 0)
                    .map(|key| (key, false))
            });
        let Some((key, release)) = choice else {
            self.revoke();
            return Err(Refuse::Invalid);
        };
        let Some(serial) = self.serial.checked_add(1) else {
            self.revoke();
            return Err(Refuse::Invalid);
        };
        self.serial = serial;
        self.pending = Some((serial, key, release));
        Ok(Some(Step {
            scope,
            serial,
            key,
            release,
        }))
    }

    // The receipt is move-only. Confirmation means exact delivery of the
    // named step; a local queue acceptance alone must not satisfy this.
    fn receipt(&mut self, scope: Scope, step: Step, outcome: Outcome) -> Result<(), Refuse> {
        if self.closed {
            return Err(Refuse::Closed);
        }
        if scope != self.scope
            || step.scope != scope
            || self.pending != Some((step.serial, step.key, step.release))
            || outcome != Outcome::Confirmed
        {
            self.revoke();
            return Err(Refuse::Invalid);
        }
        self.pending = None;
        if step.release {
            self.confirmed &= !step.key.bit();
        } else {
            self.confirmed |= step.key.bit();
        }
        Ok(())
    }

    fn revoke(&mut self) {
        self.closed = true;
        self.pending = None;
        // Retain the confirmed set as historical evidence only. Do not
        // synthesize releases, retry uncertain sends, or rearm this lease.
    }
}

const SCOPE: Scope = Scope {
    owner: 101,
    frame: 202,
    lease: 303,
};

fn drive(model: &mut Model, desired: u8, byte: u8) {
    let step = model.step(SCOPE, desired, false, false).unwrap().unwrap();
    assert_eq!(step.byte(), byte);
    model.receipt(SCOPE, step, Outcome::Confirmed).unwrap();
}

#[test]
fn exact_canonical_order() {
    let mut model = Model::new(SCOPE);
    drive(&mut model, 7, 0x2a);
    drive(&mut model, 7, 0x1d);
    drive(&mut model, 7, 0x38);
    assert_eq!(model.confirmed, 7);
    drive(&mut model, 0, 0xb8);
    drive(&mut model, 0, 0x9d);
    drive(&mut model, 0, 0xaa);
    assert_eq!(model.step(SCOPE, 0, false, false), Ok(None));
}

#[test]
fn changes_release_before_press_and_never_advance_implicitly() {
    let mut model = Model::new(SCOPE);
    drive(&mut model, 4, 0x38);
    drive(&mut model, 3, 0xb8);
    assert_eq!(model.pending, None);
    // The next independently reviewed observation differs from the last
    // target. No delayed Ctrl or Shift from that earlier target exists.
    drive(&mut model, 2, 0x1d);
    assert_eq!(model.confirmed, 2);
}

#[test]
fn busy_revokes_and_late_receipt_cannot_rearm() {
    let mut model = Model::new(SCOPE);
    let step = model.step(SCOPE, 1, false, false).unwrap().unwrap();
    assert_eq!(model.step(SCOPE, 1, false, false), Err(Refuse::Busy));
    assert_eq!(
        model.receipt(SCOPE, step, Outcome::Confirmed),
        Err(Refuse::Closed)
    );
    assert_eq!(model.step(SCOPE, 0, false, false), Err(Refuse::Closed));
}

#[test]
fn stale_owner_frame_lease_each_revoke() {
    for scope in [
        Scope { owner: 9, ..SCOPE },
        Scope { frame: 9, ..SCOPE },
        Scope { lease: 9, ..SCOPE },
    ] {
        let mut model = Model::new(SCOPE);
        assert_eq!(model.step(scope, 1, false, false), Err(Refuse::Invalid));
        assert_eq!(model.step(SCOPE, 1, false, false), Err(Refuse::Closed));
        let mut model = Model::new(SCOPE);
        let step = model.step(SCOPE, 1, false, false).unwrap().unwrap();
        assert_eq!(
            model.receipt(scope, step, Outcome::Confirmed),
            Err(Refuse::Invalid)
        );
        assert_eq!(model.confirmed, 0);
        assert!(model.closed);
    }
}

#[test]
fn unknown_release_does_not_retry_or_claim_neutrality() {
    let mut model = Model::new(SCOPE);
    drive(&mut model, 1, 0x2a);
    let release = model.step(SCOPE, 0, false, false).unwrap().unwrap();
    assert_eq!(release.byte(), 0xaa);
    assert_eq!(
        model.receipt(SCOPE, release, Outcome::Unknown),
        Err(Refuse::Invalid)
    );
    assert_eq!(model.confirmed, 1);
    assert_eq!(model.step(SCOPE, 0, false, false), Err(Refuse::Closed));
}

#[test]
fn held_nonmodifier_or_button_rejects_change() {
    for (key, button) in [(true, false), (false, true)] {
        let mut model = Model::new(SCOPE);
        drive(&mut model, 1, 0x2a);
        assert_eq!(model.step(SCOPE, 0, key, button), Err(Refuse::Held));
        assert_eq!(model.confirmed, 1);
        assert!(model.closed);
    }
}

#[test]
fn incorrect_receipt_and_explicit_close_are_terminal() {
    let mut model = Model::new(SCOPE);
    let mut step = model.step(SCOPE, 1, false, false).unwrap().unwrap();
    step.serial += 1;
    assert_eq!(
        model.receipt(SCOPE, step, Outcome::Confirmed),
        Err(Refuse::Invalid)
    );
    assert_eq!(model.step(SCOPE, 0, false, false), Err(Refuse::Closed));
    let mut model = Model::new(SCOPE);
    let step = model.step(SCOPE, 1, false, false).unwrap().unwrap();
    model.revoke();
    assert_eq!(
        model.receipt(SCOPE, step, Outcome::Confirmed),
        Err(Refuse::Closed)
    );
}

#[test]
fn unsupported_bits_and_serial_exhaustion_reject() {
    let mut model = Model::new(SCOPE);
    assert_eq!(model.step(SCOPE, 8, false, false), Err(Refuse::Invalid));
    let mut model = Model::new(SCOPE);
    model.serial = u64::MAX;
    assert_eq!(model.step(SCOPE, 1, false, false), Err(Refuse::Invalid));
}
