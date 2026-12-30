//! Local metadata/history selection state. Does not initiate any request.
use session_core::{
    ai_http::StreamOutcome,
    ai_protocol::{ContextBlock, PreparedRequest, Provider},
    ai_worker::{Outcome, Snapshot},
    profiles::ai_catalog::{AiCatalog, Conversation, ProviderRow, SaveTurn, Turn},
};
use std::io;

fn stale() -> io::Error {
    io::Error::other("本地配置或会话已变化，须明确刷新并重新审核。")
}

pub(super) fn same_recipient(c: &Conversation, p: &ProviderRow) -> bool {
    let r = &c.recipient;
    let cfg = p.config();
    r.provider_id() == p.id()
        && r.provider_revision() == p.revision()
        && r.format == cfg.format
        && r.endpoint == cfg.endpoint
        && r.model == cfg.model
        && r.auth == cfg.auth
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Included {
    pub conversation: Conversation,
    pub destination: ProviderRow,
    pub cross: bool,
}
#[derive(Clone, Default, Eq, PartialEq)]
pub(super) struct Selection {
    pub provider: Option<ProviderRow>,
    pub conversation: Option<Conversation>,
    pub included: Option<Included>,
}
impl Selection {
    pub fn select_provider(&mut self, row: Option<ProviderRow>) {
        // Even selecting the same row anew requires an explicit history review.
        *self = Self {
            provider: row,
            ..Self::default()
        };
    }
    pub fn select_conversation(&mut self, c: Option<Conversation>) {
        self.conversation = c;
        self.included = None;
    }
    /// Local selection alone is never approval to include history. Caller
    /// presents both recipients, then chooses the separately labelled action.
    pub fn include(
        &mut self,
        store: &AiCatalog,
        expected: &Conversation,
        destination: &ProviderRow,
        cross: bool,
    ) -> io::Result<()> {
        if self.conversation.as_ref() != Some(expected)
            || self.provider.as_ref() != Some(destination)
            || cross == same_recipient(expected, destination)
        {
            return Err(stale());
        }
        let r = store.review_history(expected, destination, true, cross)?;
        if r.transfers_recipient() != cross {
            return Err(stale());
        }
        self.included = Some(Included {
            conversation: expected.clone(),
            destination: destination.clone(),
            cross,
        });
        Ok(())
    }
    /// Reconstruct at final confirmation, not merely at preview. For no
    /// selected provider there is no catalog history or save target.
    pub fn prepare(
        &self,
        store: Option<&AiCatalog>,
        provider: Provider,
        question: String,
        contexts: Vec<ContextBlock>,
    ) -> io::Result<PreparedRequest> {
        if let Some(row) = &self.provider {
            let store = store.ok_or_else(stale)?;
            let cfg = row.config();
            if provider.format() != cfg.format
                || provider.endpoint() != cfg.endpoint
                || provider.model() != cfg.model
            {
                return Err(stale());
            }
            store.verify_provider(row)?;
            if let Some(i) = &self.included {
                if i.destination != *row
                    || self.conversation.as_ref() != Some(&i.conversation)
                    || i.cross == same_recipient(&i.conversation, row)
                {
                    return Err(stale());
                }
                let review = store.review_history(&i.conversation, row, true, i.cross)?;
                return store.prepare_history_request(review, question, contexts, true);
            }
        } else if self.conversation.is_some() || self.included.is_some() {
            return Err(stale());
        }
        PreparedRequest::prepare(provider, vec![], question, contexts, true).map_err(|_| stale())
    }
    pub fn save_origin(&self, request: &PreparedRequest) -> Option<SaveOrigin> {
        let provider = self.provider.clone()?;
        let user = request.current_user_content()?;
        let existing = self
            .included
            .as_ref()
            .filter(|i| !i.cross)
            .map(|i| i.conversation.clone());
        Some(SaveOrigin {
            provider,
            existing,
            user,
        })
    }
}
#[derive(Clone, Eq, PartialEq)]
pub(super) struct SaveOrigin {
    pub provider: ProviderRow,
    pub existing: Option<Conversation>,
    pub user: String,
}
impl SaveOrigin {
    pub fn save(
        &self,
        catalog: &mut AiCatalog,
        title: String,
        completed: &Snapshot,
    ) -> io::Result<Option<Conversation>> {
        // The caller has just matched exact task and completed response
        // revision and explicit opt-in review. Reject incomplete here too.
        if completed.outcome != Some(Outcome::Stream(StreamOutcome::Completed)) {
            return Ok(None);
        }
        catalog.save_turn(SaveTurn {
            opt_in: true,
            completed: true,
            provider: &self.provider,
            existing: self.existing.as_ref(),
            title,
            turn: Turn {
                user: self.user.clone(),
                assistant: completed.output.clone(),
            },
        })
    }
}
