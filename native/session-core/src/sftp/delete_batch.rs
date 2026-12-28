// Pure batch-delete execution reducer. The workspace adapter owns one exact
// FileTicket, immutable reviewed entries and one nonce, and supplies current
// authority synchronously. It must retain accepted ChangeTask across reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Complete,
    Cancelled,
    Rejected(String),
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Receipt {
    Waiting,
    Accepted,
    Complete,
    Cancelled,
    Rejected(String),
    Unknown,
    NotSent(String),
}

pub struct Batch<E, T> {
    entries: Vec<E>,
    receipts: Vec<Receipt>,
    current: Option<(usize, T)>,
    closed: bool,
}

impl<E, T> Batch<E, T> {
    pub fn new(entries: Vec<E>) -> Option<Self> {
        if !(2..=16).contains(&entries.len()) {
            return None;
        }
        Some(Self {
            receipts: vec![Receipt::Waiting; entries.len()],
            entries,
            current: None,
            closed: false,
        })
    }

    pub fn entries(&self) -> &[E] {
        &self.entries
    }

    pub fn receipts(&self) -> &[Receipt] {
        &self.receipts
    }

    // Current accepted task is never discarded. Undispatched tail is stopped
    // without asking the server or changing a receipt that already settled.
    pub fn stop_tail(&mut self, reason: &str) -> bool {
        let changed = !self.closed;
        self.closed = true;
        for receipt in &mut self.receipts {
            if *receipt == Receipt::Waiting {
                *receipt = Receipt::NotSent(reason.to_owned());
            }
        }
        changed
    }

    pub fn has_pending(&self) -> bool {
        self.current.is_some() || self.receipts.contains(&Receipt::Waiting)
    }

    pub fn needs_acknowledgement(&self) -> bool {
        self.receipts.contains(&Receipt::Unknown)
    }

    // One exact local synchronous reducer invocation. For an already
    // accepted task the real backend result wins, including on reconnect.
    // No dispatch may occur if original ticket is stale. Submit failure
    // means known not accepted; subsequent items remain unsent.
    pub fn step(
        &mut self,
        can_dispatch: bool,
        observe: impl FnOnce(&T) -> Outcome,
        submit: impl FnOnce(&E) -> Result<T, String>,
    ) -> bool {
        let mut changed = false;
        if !can_dispatch && !self.closed {
            self.stop_tail("已停止：原窗格、连接或目录上下文变化。");
            changed = true;
        }
        if let Some((index, task)) = &self.current {
            let receipt = match observe(task) {
                Outcome::Pending => return changed,
                Outcome::Complete => Receipt::Complete,
                Outcome::Cancelled => Receipt::Cancelled,
                Outcome::Rejected(error) => Receipt::Rejected(error),
                Outcome::Unknown => Receipt::Unknown,
            };
            let complete = receipt == Receipt::Complete;
            self.receipts[*index] = receipt;
            self.current = None;
            changed = true;
            if !complete {
                self.stop_tail("前一项未获确认成功；余项未发送。");
            }
        }
        if self.closed {
            return changed;
        }
        if let Some(index) = self.receipts.iter().position(|r| *r == Receipt::Waiting) {
            match submit(&self.entries[index]) {
                Ok(task) => {
                    self.receipts[index] = Receipt::Accepted;
                    self.current = Some((index, task));
                }
                Err(error) => {
                    self.receipts[index] = Receipt::NotSent(error);
                    self.stop_tail("前一项未被后端接收；余项未发送。");
                }
            }
            true
        } else {
            self.closed = true;
            changed
        }
    }
}

impl From<super::ChangeState> for Outcome {
    fn from(state: super::ChangeState) -> Self {
        use super::ChangeState;
        match state {
            ChangeState::Queued | ChangeState::Publishing => Self::Pending,
            ChangeState::Complete => Self::Complete,
            ChangeState::Cancelled => Self::Cancelled,
            ChangeState::Rejected(error) => Self::Rejected(error),
            ChangeState::Unknown => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};
    type Task = Rc<RefCell<Outcome>>;

    fn observe(task: &Task) -> Outcome {
        task.borrow().clone()
    }

    #[test]
    fn exact_order_one_in_flight_no_duplicate_and_all_complete() {
        let mut b = Batch::new(vec!["a", "b", "c"]).unwrap();
        let mut sent = Vec::new();
        let mut submit = |entry: &&str| {
            sent.push((*entry).to_owned());
            Ok(Rc::new(RefCell::new(Outcome::Pending)))
        };
        assert!(b.step(true, observe, &mut submit));
        for expected in 0..3 {
            assert!(b.has_pending());
            assert!(!b.step(true, observe, &mut submit));
            *b.current.as_ref().unwrap().1.borrow_mut() = Outcome::Complete;
            assert_eq!(b.current.as_ref().unwrap().0, expected);
            assert!(b.step(true, observe, &mut submit));
        }
        assert_eq!(sent, ["a", "b", "c"]);
        assert_eq!(b.receipts, vec![Receipt::Complete; 3]);
        assert!(!b.has_pending());
        assert!(!b.needs_acknowledgement());
        assert!(!b.step(true, observe, |_| panic!("no duplicate")));
    }

    #[test]
    fn rejected_cancelled_unknown_stop_without_touching_tail() {
        for (outcome, receipt) in [
            (
                Outcome::Rejected("denied".into()),
                Receipt::Rejected("denied".into()),
            ),
            (Outcome::Cancelled, Receipt::Cancelled),
            (Outcome::Unknown, Receipt::Unknown),
        ] {
            let mut b = Batch::new(vec![1, 2, 3]).unwrap();
            b.step(true, observe, |_| {
                Ok(Rc::new(RefCell::new(Outcome::Pending)))
            });
            *b.current.as_ref().unwrap().1.borrow_mut() = outcome;
            assert!(b.step(true, observe, |_| panic!("tail must not dispatch")));
            assert_eq!(b.receipts[0], receipt);
            assert!(matches!(b.receipts[1], Receipt::NotSent(_)));
            assert!(matches!(b.receipts[2], Receipt::NotSent(_)));
            assert!(!b.has_pending());
            assert_eq!(b.needs_acknowledgement(), receipt == Receipt::Unknown);
        }
    }

    #[test]
    fn reconnect_stops_tail_but_preserves_actual_accepted_receipt() {
        let mut b = Batch::new(vec![1, 2, 3]).unwrap();
        b.step(true, observe, |_| {
            Ok(Rc::new(RefCell::new(Outcome::Pending)))
        });
        assert!(b.step(false, observe, |_| panic!("wrong generation")));
        assert!(b.has_pending());
        assert_eq!(b.receipts[0], Receipt::Accepted);
        *b.current.as_ref().unwrap().1.borrow_mut() = Outcome::Complete;
        assert!(b.step(false, observe, |_| panic!("wrong generation")));
        assert_eq!(b.receipts[0], Receipt::Complete);
        assert!(matches!(b.receipts[1], Receipt::NotSent(_)));
        assert!(!b.has_pending());
        assert!(!b.step(true, observe, |_| panic!(
            "later generation must not revive"
        )));
    }

    #[test]
    fn admission_failure_after_one_completed_is_known_not_sent() {
        let mut b = Batch::new(vec![1, 2, 3]).unwrap();
        b.step(true, observe, |_| {
            Ok(Rc::new(RefCell::new(Outcome::Complete)))
        });
        assert!(b.step(true, observe, |_| Err("queue full".to_owned())));
        assert_eq!(b.receipts[0], Receipt::Complete);
        assert_eq!(b.receipts[1], Receipt::NotSent("queue full".to_owned()));
        assert!(matches!(b.receipts[2], Receipt::NotSent(_)));
        assert!(!b.has_pending());
    }

    #[test]
    fn explicit_stop_before_first_submit_and_invalid_count_do_nothing() {
        assert!(Batch::<i32, Task>::new(vec![1]).is_none());
        assert!(Batch::<i32, Task>::new(vec![1; 17]).is_none());
        let mut b = Batch::<i32, Task>::new(vec![1, 2]).unwrap();
        assert!(b.stop_tail("cancelled before dispatch"));
        assert!(!b.stop_tail("second stop"));
        assert_eq!(
            b.receipts[0],
            Receipt::NotSent("cancelled before dispatch".into())
        );
        assert!(!b.step(true, observe, |_| panic!(
            "explicit cancel must not dispatch"
        )));
        assert!(!b.has_pending());
    }
}
