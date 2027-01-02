//! 单窗格连接生命周期。每一代的传输、队列和终端状态只属于该窗格。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use terminal_runtime::{Frame, MouseInput, MouseKind, Terminal, Viewport};

use crate::{
    AttemptInputs, AttemptSecret, Connection, Input, KeyPassphrase, PasteError, RemoteDirectories,
    SendError, SshPassword, Status, Target, TargetAuth,
};

pub(crate) mod mcp_monitor;

const SECRET_LAYOUT_TTL: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneStatus {
    WaitingForLayout,
    Connecting,
    Connected,
    PassphraseRequired,
    PassphraseRejected,
    PasswordRequired,
    PasswordRejected,
    ProxyCredentialRequired,
    ProxyCredentialRejected,
    Disconnecting,
    Closed(Option<u32>),
    Failed(String),
}

// The initial proxy-only phase has no SSH secret. Only the precise
// subsequent SSH prompt, produced after pin verification, permits a
// matching SSH credential AND a fresh proxy credential for the new attempt.
fn saved_advanced_inputs_match_prompt(
    state: &PaneStatus,
    profile: &crate::profiles::Profile,
    inputs: &AttemptInputs,
) -> bool {
    if let Some(route) = &profile.proxy {
        if route.validate_credential(inputs.proxy.as_ref()).is_err() {
            return false;
        }
    } else if inputs.proxy.is_some() {
        return false;
    }
    match (state, &inputs.ssh, profile.auth) {
        (PaneStatus::ProxyCredentialRequired | PaneStatus::ProxyCredentialRejected, None, _) => {
            profile
                .proxy
                .as_ref()
                .is_some_and(|route| route.auth_mode == crate::proxy::ProxyAuthMode::UserPassword)
        }
        (
            PaneStatus::PassphraseRequired | PaneStatus::PassphraseRejected,
            Some(AttemptSecret::KeyPassphrase(_)),
            crate::profiles::ProfileAuth::PrivateKey,
        )
        | (
            PaneStatus::PasswordRequired | PaneStatus::PasswordRejected,
            Some(AttemptSecret::Password(_)),
            crate::profiles::ProfileAuth::Password,
        ) => true,
        _ => false,
    }
}

impl PaneStatus {
    pub fn can_disconnect(&self) -> bool {
        matches!(
            self,
            Self::WaitingForLayout
                | Self::Connecting
                | Self::Connected
                | Self::PassphraseRequired
                | Self::PassphraseRejected
                | Self::PasswordRequired
                | Self::PasswordRejected
                | Self::ProxyCredentialRequired
                | Self::ProxyCredentialRejected
        )
    }

    pub fn awaits_secret(&self) -> bool {
        matches!(
            self,
            Self::PassphraseRequired
                | Self::PassphraseRejected
                | Self::PasswordRequired
                | Self::PasswordRejected
                | Self::ProxyCredentialRequired
                | Self::ProxyCredentialRejected
        )
    }

    pub fn can_reconnect(&self) -> bool {
        matches!(self, Self::Closed(_) | Self::Failed(_))
    }
}

// No raw final Target can be used by the ordinary poll/reconnect path.
struct SavedJumpPane {
    target: crate::profiles::SavedProfile,
    review: Option<crate::profiles::ReviewedKeyJump>,
}

// Never holds a raw generic Target. Fresh exact saved review is required
// for every generation, including each separately reviewed credential retry.
struct SavedAdvancedPane {
    target: crate::profiles::SavedProfile,
    options: crate::ssh_advanced::AdvancedOptions,
    ephemeral_proxy: bool,
    ephemeral_catalog: Option<Box<crate::profiles::EphemeralAdvancedProxyCatalog>>,
    ephemeral_receipt: Option<crate::ephemeral_proxy_transfer::TransferReceipt>,
    review_id: u128,
    review: Option<crate::profiles::ReviewedSavedAdvanced>,
}

struct MixedSavedPane {
    selected: crate::profiles::MixedSavedSlot,
    review_id: u128,
    pending: Option<MixedSavedReview>,
}

struct MixedSavedReview {
    ticket: crate::profiles::ReviewedMixedSaved,
    size: Viewport,
    phase: PaneStatus,
}

struct SavedVaultPane {
    target: crate::profiles::SavedProfile,
    attempt: Option<crate::vault_worker::ReviewedPasswordAttempt>,
}

#[cfg(target_os = "linux")]
struct SavedX11Pane {
    target: crate::profiles::SavedProfile,
    attempt: Option<crate::profiles::x11_review::SavedX11Attempt>,
}

// A parked selected executable uses one runtime-only nonce. Never reopen it
// or switch it to the clone-able default/WSL lane, even after failure.
struct ReviewedLocalPane {
    review_id: u128,
    pending: bool,
}

// A saved/explicitly reviewed serial pane is never an ordinary polling
// lane. The immutable config is held by pane.serial; one random runtime
// nonce grants at most one initial start, even after failure/cancellation.
struct ReviewedSerialPane {
    review_id: u128,
    pending: bool,
}

struct TelnetPane {
    config: crate::telnet::Config,
    review_id: u64,
    pending: bool,
}

pub struct PaneSession {
    target: Option<Target>,
    saved_jump: Option<Box<SavedJumpPane>>,
    saved_advanced: Option<Box<SavedAdvancedPane>>,
    mixed_saved: Option<Box<MixedSavedPane>>,
    saved_vault: Option<Box<SavedVaultPane>>,
    #[cfg(target_os = "linux")]
    saved_x11: Option<Box<SavedX11Pane>>,
    telnet: Option<TelnetPane>,
    local_program: crate::local::LocalProgram,
    reviewed_local: Option<ReviewedLocalPane>,
    serial: Option<crate::serial::SerialConfig>,
    reviewed_serial: Option<ReviewedSerialPane>,
    state: PaneStatus,
    connection: Option<Connection>,
    frame: Arc<Frame>,
    stop_error: Option<&'static str>,
    notice: Option<PasteError>,
    generation: u64,
    log_pane_id: Option<u64>,
    log_capture: Option<crate::session_log::CaptureSlot>,
    observed_ready_generation: Option<u64>,
    pending_ready: Option<Instant>,
    batch: Option<crate::batch_launch::BatchLaunch>,
    restore_controlled: bool,
    secret: Option<(Instant, AttemptInputs, PaneStatus)>,
}

impl PaneSession {
    pub fn new(target: Target) -> Self {
        Self::with_target(Some(target))
    }

    /// Inert ordinary single pane. Only a matching consumed reviewed route,
    /// supplied with a real visible viewport by the owner, can admit it.
    pub fn new_parked_saved_jump(review: crate::profiles::ReviewedKeyJump) -> Self {
        let mut pane = Self::with_target(None);
        pane.saved_jump = Some(Box::new(SavedJumpPane {
            target: review.target().clone(),
            review: Some(review),
        }));
        pane.state = PaneStatus::Closed(None);
        pane
    }

    pub fn is_saved_jump(&self) -> bool {
        self.saved_jump.is_some()
    }
    pub fn pending_saved_jump(&self) -> bool {
        self.saved_jump
            .as_ref()
            .is_some_and(|jump| jump.review.is_some())
    }
    pub fn cancel_pending_saved_jump(&mut self) -> bool {
        let removed = self
            .saved_jump
            .as_mut()
            .is_some_and(|jump| jump.review.take().is_some());
        if removed {
            self.state = PaneStatus::Closed(None);
        }
        removed
    }

    /// No delayed waiting-for-layout or direct fallback. Even a failed or
    /// stale admission retires the one-shot pane; a fresh explicit selection
    /// must create a new pane and review ticket.
    pub fn admit_saved_key_jump(
        &mut self,
        expected_generation: u64,
        store: &crate::profiles::ProfileStore,
        viewport: Option<Viewport>,
    ) -> bool {
        let Some(review) = self.saved_jump.as_mut().and_then(|jump| jump.review.take()) else {
            return false;
        };
        let valid = self.generation == expected_generation
            && self.state == PaneStatus::Closed(None)
            && self.connection.is_none()
            && self.batch.is_none()
            && !self.restore_controlled;
        let Some(size) = viewport.filter(|_| valid) else {
            self.state = PaneStatus::Failed("跳板窗格或审核已变化，请重新选择保存连接。".into());
            return false;
        };
        let Some(generation) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("跳板窗格代次已耗尽。".into());
            return false;
        };
        // The core holds the catalog guard through fresh whole-catalog CAS
        // and worker admission, and never returns a raw final target.
        match Connection::start_saved_key_jump(store, review, size) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = generation;
                self.notice = None;
                self.frame = blank(size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(error) => {
                self.state = PaneStatus::Failed(error.to_string());
                false
            }
        }
    }

    /// Inert saved advanced SSH. No socket or layout polling may
    /// start it until its exact visible pane consumes this review.
    pub fn new_parked_saved_advanced(review: crate::profiles::ReviewedSavedAdvanced) -> Self {
        let mut pane = Self::with_target(None);
        pane.saved_advanced = Some(Box::new(SavedAdvancedPane {
            target: review.target().clone(),
            options: review.options(),
            ephemeral_proxy: review.is_ephemeral_proxy(),
            ephemeral_catalog: review.ephemeral_catalog().map(Box::new),
            ephemeral_receipt: None,
            review_id: rand::random::<u128>(),
            review: Some(review),
        }));
        pane.state = PaneStatus::Closed(None);
        pane
    }

    /// Parking a mixed slot never issues a review or opens a worker.
    /// Ordinary direct peers retain their legacy input/auth metadata, but
    /// generic restore, poll, reconnect and retry cannot admit this route.
    pub fn new_parked_mixed_saved(
        selected: crate::profiles::MixedSavedSlot,
    ) -> std::io::Result<Self> {
        let row = selected.row();
        let review_id = rand::random::<u128>();
        let mut pane = if let Some(options) = row.profile.advanced_options() {
            let mut pane = Self::with_target(None);
            pane.saved_advanced = Some(Box::new(SavedAdvancedPane {
                target: row.clone(),
                options,
                ephemeral_proxy: false,
                ephemeral_catalog: None,
                ephemeral_receipt: None,
                review_id,
                review: None,
            }));
            pane
        } else {
            Self::new_parked_ssh(row.profile.target()?)
        };
        pane.mixed_saved = Some(Box::new(MixedSavedPane {
            selected,
            review_id,
            pending: None,
        }));
        pane.state = PaneStatus::Closed(None);
        Ok(pane)
    }

    pub fn mixed_saved_slot(&self) -> Option<&crate::profiles::MixedSavedSlot> {
        self.mixed_saved.as_ref().map(|mixed| &mixed.selected)
    }
    pub fn mixed_saved_review_id(&self) -> Option<u128> {
        self.mixed_saved.as_ref().map(|mixed| mixed.review_id)
    }
    pub fn pending_mixed_saved_review(&self) -> bool {
        self.mixed_saved
            .as_ref()
            .is_some_and(|mixed| mixed.pending.is_some())
    }

    /// The owner must supply the actual current active slot generation and
    /// measured size. A fresh review rotates the per-pane nonce. Inactive
    /// slots need no ticket and remain inert for arbitrary time.
    pub fn begin_mixed_saved_review(
        &mut self,
        generation: u64,
        expected_id: u128,
        store: &crate::profiles::ProfileStore,
        viewport: Option<Viewport>,
    ) -> Option<u128> {
        let size = viewport?;
        let mixed = self.mixed_saved.as_mut()?;
        if self.generation != generation
            || mixed.review_id != expected_id
            || mixed.pending.is_some()
            || self.connection.is_some()
            || !(self.state.can_reconnect() || self.state.awaits_secret())
        {
            return None;
        }
        let ticket = store
            .review_mixed_saved_slot(&mixed.selected, generation == 0)
            .ok()?;
        let mut fresh = rand::random::<u128>();
        while fresh == expected_id {
            fresh = rand::random::<u128>();
        }
        mixed.review_id = fresh;
        mixed.pending = Some(MixedSavedReview {
            ticket,
            size,
            phase: self.state.clone(),
        });
        Some(fresh)
    }

    /// Cancel only an outstanding slot review; preserve the inert selection.
    pub fn cancel_mixed_saved_review(&mut self) -> bool {
        self.mixed_saved
            .as_mut()
            .is_some_and(|mixed| mixed.pending.take().is_some())
    }

    /// Consume the exact current review, rechecking the measured viewport.
    /// Wrong slot/nonce or generation is inert; a matching but stale layout
    /// or catalog consumes authorization and never starts a worker.
    pub fn admit_mixed_saved(
        &mut self,
        generation: u64,
        review_id: u128,
        store: &crate::profiles::ProfileStore,
        viewport: Option<Viewport>,
        inputs: AttemptInputs,
    ) -> bool {
        if self.generation != generation || self.mixed_saved_review_id() != Some(review_id) {
            return false;
        }
        let Some(mixed) = self.mixed_saved.as_mut() else {
            return false;
        };
        let Some(review) = mixed.pending.take() else {
            return false;
        };
        let auth = mixed.selected.row().profile.auth;
        let compatible = inputs.proxy.is_none()
            && matches!(
                (&self.state, &inputs.ssh, auth),
                (PaneStatus::Closed(_) | PaneStatus::Failed(_), None, _)
                    | (
                        PaneStatus::PassphraseRequired | PaneStatus::PassphraseRejected,
                        Some(AttemptSecret::KeyPassphrase(_)),
                        crate::profiles::ProfileAuth::PrivateKey,
                    )
                    | (
                        PaneStatus::PasswordRequired | PaneStatus::PasswordRejected,
                        Some(AttemptSecret::Password(_)),
                        crate::profiles::ProfileAuth::Password,
                    )
            );
        if viewport != Some(review.size)
            || self.state != review.phase
            || self.connection.is_some()
            || self.batch.is_some()
            || !compatible
        {
            return false;
        }
        let Some(next) = self.generation.checked_add(1) else {
            return false;
        };
        match store.with_verified_mixed_saved(&mixed.selected, review.ticket, |target, options| {
            match options {
                Some(options) => {
                    Connection::start_direct_advanced(target, review.size, inputs, options)
                }
                None => Connection::start_with_inputs(target, review.size, inputs),
            }
        }) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = next;
                self.stop_error = None;
                self.notice = None;
                self.frame = blank(review.size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(error) => {
                self.state = PaneStatus::Failed(error.to_string());
                false
            }
        }
    }

    pub fn is_saved_advanced(&self) -> bool {
        self.saved_advanced.is_some()
    }

    pub fn is_ephemeral_advanced_proxy(&self) -> bool {
        self.saved_advanced
            .as_ref()
            .is_some_and(|saved| saved.ephemeral_proxy)
    }

    /// Validate the original ephemeral V6 catalog without reissuing a
    /// ticket. The UI uses this before reading credentials and while an
    /// attempt is still connecting. A stale catalog cannot be refreshed.
    pub fn ephemeral_proxy_catalog_current(&self, store: &crate::profiles::ProfileStore) -> bool {
        self.saved_advanced.as_ref().is_some_and(|saved| {
            saved.ephemeral_catalog.as_deref().is_some_and(|witness| {
                store
                    .verify_ephemeral_proxy_catalog(witness, &saved.target)
                    .is_ok()
            })
        })
    }

    /// A fresh prompt ticket remains tied to the holder's ORIGINAL
    /// catalog and typed runtime settings, not just its current row ID.
    pub fn fresh_ephemeral_proxy_review(
        &self,
        store: &crate::profiles::ProfileStore,
    ) -> Option<crate::profiles::ReviewedSavedAdvanced> {
        let saved = self.saved_advanced.as_ref()?;
        let witness = saved.ephemeral_catalog.as_deref()?;
        let review = store
            .review_ephemeral_advanced_proxy(&saved.target, saved.options)
            .ok()?;
        (review.ephemeral_catalog().as_ref() == Some(witness)).then_some(review)
    }

    pub fn ephemeral_proxy_transfer_receipt(
        &self,
    ) -> Option<crate::ephemeral_proxy_transfer::TransferSnapshot> {
        self.saved_advanced
            .as_ref()?
            .ephemeral_receipt
            .as_ref()
            .map(|receipt| receipt.snapshot())
    }

    pub fn saved_advanced_profile(&self) -> Option<&crate::profiles::SavedProfile> {
        self.saved_advanced.as_ref().map(|saved| &saved.target)
    }

    /// Runtime policy of this frozen advanced holder. For an ephemeral
    /// reviewed attempt this is deliberately absent from the saved profile.
    pub fn saved_advanced_options(&self) -> Option<crate::ssh_advanced::AdvancedOptions> {
        self.saved_advanced.as_ref().map(|saved| saved.options)
    }

    pub fn saved_advanced_review_id(&self) -> Option<u128> {
        self.saved_advanced.as_ref().map(|saved| saved.review_id)
    }

    pub fn pending_saved_advanced(&self) -> bool {
        self.saved_advanced
            .as_ref()
            .is_some_and(|saved| saved.review.is_some())
    }

    pub fn cancel_pending_saved_advanced(&mut self) -> bool {
        let removed = self
            .saved_advanced
            .as_mut()
            .is_some_and(|saved| saved.review.take().is_some());
        if removed {
            self.state = PaneStatus::Closed(None);
        }
        removed
    }

    /// The owner supplies the actually measured current visible viewport.
    /// Wrong owner/generation is inert; the matching first ticket is consumed
    /// on failure as well as success.
    pub fn admit_saved_advanced(
        &mut self,
        generation: u64,
        review_id: u128,
        store: &crate::profiles::ProfileStore,
        viewport: Option<Viewport>,
    ) -> bool {
        if self.mixed_saved.is_some()
            || self.generation != generation
            || self.saved_advanced_review_id() != Some(review_id)
        {
            return false;
        }
        let Some(review) = self
            .saved_advanced
            .as_mut()
            .and_then(|saved| saved.review.take())
        else {
            return false;
        };
        if self.state != PaneStatus::Closed(None) || self.connection.is_some() {
            return false;
        }
        let Some(size) = viewport else {
            self.state = PaneStatus::Failed("SSH 高级设置窗格布局已失效，请重新审核。".into());
            return false;
        };
        self.start_saved_advanced_attempt(store, review, size, AttemptInputs::new(), None)
    }

    /// Explicit reconnect only. A changed or removed profile cannot be
    /// silently substituted in an existing pane; open a newly reviewed pane.
    pub fn reconnect_saved_advanced(
        &mut self,
        generation: u64,
        review_id: u128,
        store: &crate::profiles::ProfileStore,
        review: crate::profiles::ReviewedSavedAdvanced,
        viewport: Option<Viewport>,
    ) -> bool {
        if self.mixed_saved.is_some()
            || self.is_ephemeral_advanced_proxy()
            || self.generation != generation
            || self.saved_advanced_review_id() != Some(review_id)
            || self.pending_saved_advanced()
            || !self.state.can_reconnect()
            || self.connection.is_some()
        {
            return false;
        }
        let Some(size) = viewport else {
            return false;
        };
        self.start_saved_advanced_attempt(store, review, size, AttemptInputs::new(), None)
    }

    /// Secret belongs only to this fresh attempt. There is no queued
    /// waiting-for-layout retry, and no generic direct/UTF8 fallback.
    pub fn retry_saved_advanced(
        &mut self,
        generation: u64,
        review_id: u128,
        store: &crate::profiles::ProfileStore,
        review: crate::profiles::ReviewedSavedAdvanced,
        viewport: Option<Viewport>,
        inputs: AttemptInputs,
    ) -> bool {
        if self.is_ephemeral_advanced_proxy() {
            return false;
        }
        self.retry_saved_advanced_inner(
            generation, review_id, store, review, viewport, inputs, None,
        )
    }

    /// Every credential-bearing ephemeral attempt must move exactly one
    /// independently authorized worker revocation witness. An ordinary
    /// saved advanced ticket can never accept this path.
    #[allow(clippy::too_many_arguments)]
    pub fn retry_guarded_ephemeral_advanced_proxy(
        &mut self,
        generation: u64,
        review_id: u128,
        store: &crate::profiles::ProfileStore,
        review: crate::profiles::ReviewedSavedAdvanced,
        viewport: Option<Viewport>,
        inputs: AttemptInputs,
        transfer: crate::ephemeral_proxy_transfer::EphemeralProxyTransfer,
    ) -> bool {
        if !self.is_ephemeral_advanced_proxy() {
            return false;
        }
        self.retry_saved_advanced_inner(
            generation,
            review_id,
            store,
            review,
            viewport,
            inputs,
            Some(transfer),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn retry_saved_advanced_inner(
        &mut self,
        generation: u64,
        review_id: u128,
        store: &crate::profiles::ProfileStore,
        review: crate::profiles::ReviewedSavedAdvanced,
        viewport: Option<Viewport>,
        inputs: AttemptInputs,
        transfer: Option<crate::ephemeral_proxy_transfer::EphemeralProxyTransfer>,
    ) -> bool {
        if self.mixed_saved.is_some()
            || self.generation != generation
            || self.saved_advanced_review_id() != Some(review_id)
            || self.pending_saved_advanced()
            || self.connection.is_some()
        {
            return false;
        }
        let Some(saved) = self.saved_advanced_profile() else {
            return false;
        };
        let compatible = saved_advanced_inputs_match_prompt(&self.state, &saved.profile, &inputs);
        let Some(size) = viewport.filter(|_| compatible) else {
            return false;
        };
        self.start_saved_advanced_attempt(store, review, size, inputs, transfer)
    }

    fn start_saved_advanced_attempt(
        &mut self,
        store: &crate::profiles::ProfileStore,
        review: crate::profiles::ReviewedSavedAdvanced,
        size: Viewport,
        inputs: AttemptInputs,
        transfer: Option<crate::ephemeral_proxy_transfer::EphemeralProxyTransfer>,
    ) -> bool {
        if self.saved_advanced_profile() != Some(review.target())
            || self.is_ephemeral_advanced_proxy() != review.is_ephemeral_proxy()
            || (review.is_ephemeral_proxy()
                && self
                    .saved_advanced
                    .as_ref()
                    .and_then(|saved| saved.ephemeral_catalog.as_deref())
                    != review.ephemeral_catalog().as_ref())
            || self.saved_advanced_options() != Some(review.options())
            || self.target.is_some()
            || self.batch.is_some()
            || self.restore_controlled
            || self.connection.is_some()
        {
            self.state = PaneStatus::Failed("SSH 高级设置或保存连接已变化，请重新选择。".into());
            return false;
        }
        let Some(next) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("SSH 窗格代次已耗尽。".into());
            return false;
        };
        let ephemeral = self.is_ephemeral_advanced_proxy();
        if let Some(saved) = self
            .saved_advanced
            .as_mut()
            .filter(|saved| saved.ephemeral_proxy)
        {
            saved.ephemeral_receipt = transfer.as_ref().map(|guard| guard.receipt());
        }
        let credential_bearing = inputs.proxy.is_some() || inputs.ssh.is_some();
        if (ephemeral && credential_bearing && transfer.is_none())
            || (transfer.is_some() && (!ephemeral || !credential_bearing))
            || transfer.as_ref().is_some_and(|guard| !guard.current())
        {
            self.state = PaneStatus::Failed("单次代理凭据审核已撤销，未启动连接。".into());
            return false;
        }
        // Hold exact catalog writer guard through worker admission.
        match store.with_verified_saved_advanced(review, |target, options| {
            // Exact saved row selects the only allowed route. No retries or
            // fallback to the direct/legacy worker after a route failure.
            match target.proxy.as_ref().map(|route| route.auth_mode) {
                None => Connection::start_direct_advanced(target, size, inputs, options).map(Some),
                Some(crate::proxy::ProxyAuthMode::UserPassword)
                    if inputs.proxy.is_none() && inputs.ssh.is_none() =>
                {
                    // No proxy secret: park for the one-time prompt, without
                    // opening a worker or socket.
                    Ok(None)
                }
                Some(_) if ephemeral => {
                    let transfer = transfer
                        .ok_or_else(|| std::io::Error::other("单次代理凭据审核已撤销。"))?;
                    Connection::start_guarded_ephemeral_proxy(
                        target, size, inputs, options, transfer,
                    )
                    .map(Some)
                }
                Some(_) => {
                    Connection::start_proxy_advanced(target, size, inputs, options).map(Some)
                }
            }
        }) {
            Ok(connection) => {
                self.connection = connection;
                self.generation = next;
                self.stop_error = None;
                self.notice = None;
                self.frame = blank(size);
                self.state = if self.connection.is_some() {
                    PaneStatus::Connecting
                } else {
                    PaneStatus::ProxyCredentialRequired
                };
                true
            }
            Err(error) => {
                self.state = PaneStatus::Failed(error.to_string());
                false
            }
        }
    }

    pub fn new_parked_saved_vault(attempt: crate::vault_worker::ReviewedPasswordAttempt) -> Self {
        let mut pane = Self::with_target(None);
        pane.saved_vault = Some(Box::new(SavedVaultPane {
            target: attempt.profile().clone(),
            attempt: Some(attempt),
        }));
        pane.state = PaneStatus::Closed(None);
        pane
    }
    pub fn is_saved_vault(&self) -> bool {
        self.saved_vault.is_some()
    }
    pub fn vault_shell_admitted(&self) -> bool {
        self.saved_vault.is_some()
            && (self.state == PaneStatus::Connected
                || self
                    .connection
                    .as_ref()
                    .is_some_and(|c| c.shell_ready().is_some()))
    }
    pub fn vault_launch_pending(&self) -> bool {
        self.pending_saved_vault()
            || (self.saved_vault.is_some()
                && self.connection.is_some()
                && !self.vault_shell_admitted())
    }
    /// UI scope revocation retires a parked ticket. An already-started
    /// attempt is revoked by its vault owner token, not a racy disconnect
    /// that could terminate a shell whose ACK just won admission.
    pub fn retire_vault_launch(&mut self) -> bool {
        self.cancel_pending_saved_vault()
    }
    pub fn pending_saved_vault(&self) -> bool {
        self.saved_vault
            .as_ref()
            .is_some_and(|s| s.attempt.is_some())
    }
    pub fn cancel_pending_saved_vault(&mut self) -> bool {
        let removed = self
            .saved_vault
            .as_mut()
            .is_some_and(|s| s.attempt.take().is_some());
        if removed {
            self.state = PaneStatus::Closed(None);
        }
        removed
    }
    /// Only explicit visible owner admission can consume the parked ticket.
    pub fn admit_saved_vault(
        &mut self,
        expected_generation: u64,
        viewport: Option<Viewport>,
    ) -> bool {
        let Some(attempt) = self.saved_vault.as_mut().and_then(|s| s.attempt.take()) else {
            return false;
        };
        let valid = self.generation == expected_generation
            && self.state == PaneStatus::Closed(None)
            && self.connection.is_none()
            && self.batch.is_none()
            && !self.restore_controlled;
        let Some(size) = viewport.filter(|_| valid) else {
            self.state = PaneStatus::Failed("凭据库窗格或审核已变化，请重新选择。".into());
            return false;
        };
        let Some(generation) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("窗格代次已耗尽。".into());
            return false;
        };
        match Connection::start_reviewed_vault_password(attempt, size) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = generation;
                self.notice = None;
                self.frame = blank(size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(error) => {
                self.state = PaneStatus::Failed(error.to_string());
                false
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub fn new_parked_saved_x11(attempt: crate::profiles::x11_review::SavedX11Attempt) -> Self {
        let mut pane = Self::with_target(None);
        pane.saved_x11 = Some(Box::new(SavedX11Pane {
            target: attempt.profile().clone(),
            attempt: Some(attempt),
        }));
        pane.state = PaneStatus::Closed(None);
        pane
    }

    pub fn is_saved_x11(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.saved_x11.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    pub fn pending_saved_x11(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.saved_x11.as_ref().is_some_and(|x| x.attempt.is_some())
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    pub fn cancel_pending_saved_x11(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        {
            let removed = self
                .saved_x11
                .as_mut()
                .is_some_and(|x| x.attempt.take().is_some());
            if removed {
                self.state = PaneStatus::Closed(None);
            }
            removed
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    #[cfg(target_os = "linux")]
    pub fn admit_saved_x11(
        &mut self,
        expected_generation: u64,
        store: &crate::profiles::ProfileStore,
        viewport: Option<Viewport>,
    ) -> bool {
        let Some(attempt) = self.saved_x11.as_mut().and_then(|x| x.attempt.take()) else {
            return false;
        };
        let valid = self.generation == expected_generation
            && self.state == PaneStatus::Closed(None)
            && self.connection.is_none()
            && self.batch.is_none()
            && !self.restore_controlled;
        let Some(size) = viewport.filter(|_| valid) else {
            self.state = PaneStatus::Failed("X11 窗格或审核已变化，请重新选择。".into());
            return false;
        };
        let Some(generation) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("窗格代次已耗尽。".into());
            return false;
        };
        match store.start_saved_x11(attempt, size) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = generation;
                self.notice = None;
                self.frame = blank(size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(_) => {
                self.state =
                    PaneStatus::Failed("X11 审核或任务启动失败；不会自动重试或直连。".into());
                false
            }
        }
    }

    /// A restored layout is inert. Only a new, explicitly authorized
    /// admission with a measured visible viewport can start an SSH attempt.
    pub fn new_parked_ssh(target: Target) -> Self {
        let mut pane = Self::new(target);
        pane.state = PaneStatus::Closed(None);
        pane.restore_controlled = true;
        pane
    }

    pub fn is_restore_controlled(&self) -> bool {
        self.restore_controlled
    }

    /// The caller must revalidate the stored profile binding, pane owner,
    /// review and live layout before every call. This method never schedules
    /// a later start on a copied or hidden layout.
    pub fn admit_restored(
        &mut self,
        expected_generation: u64,
        gate: crate::batch_launch::BatchLaunch,
        viewport: Option<Viewport>,
    ) -> bool {
        use crate::batch_launch::Decision;
        let Some(size) = viewport else {
            return false;
        };
        let next = gate.snapshot();
        if self.mixed_saved.is_some()
            || !self.restore_controlled
            || self.generation != expected_generation
            || !self.state.can_reconnect()
            || self.connection.is_some()
            || next.decision != Decision::Pending
            || next.workers != 0
            || self
                .batch
                .as_ref()
                .is_some_and(|old| old.same(&gate) || old.snapshot().workers != 0)
        {
            return false;
        }
        if !self.next_attempt(None) {
            return false;
        }
        if let Some(old) = self.batch.replace(gate) {
            old.cancel_pending();
        }
        self.poll_impl(Some(size), true);
        true
    }

    /// A shell is started only after a UI action creates and lays out this pane.
    pub fn new_local() -> Self {
        Self::with_target(None)
    }

    /// Inert, non-SSH selected-profile pane. It can only consume a fresh
    /// reviewed local launch from its exact visible, measured pane callback.
    pub fn new_parked_reviewed_local() -> Self {
        let mut pane = Self::with_target(None);
        pane.reviewed_local = Some(ReviewedLocalPane {
            review_id: rand::random::<u128>(),
            pending: true,
        });
        pane.state = PaneStatus::Closed(None);
        pane
    }

    pub fn is_reviewed_local(&self) -> bool {
        self.reviewed_local.is_some()
    }

    pub fn pending_reviewed_local_review(&self) -> Option<u128> {
        self.reviewed_local
            .as_ref()
            .filter(|r| r.pending)
            .map(|r| r.review_id)
    }

    pub fn cancel_pending_reviewed_local(&mut self) -> bool {
        let Some(review) = self.reviewed_local.as_mut().filter(|r| r.pending) else {
            return false;
        };
        review.pending = false;
        self.state = PaneStatus::Closed(None);
        true
    }

    /// The caller must supply the actual current measured viewport and exact
    /// pane nonce/generation. Different stale callbacks do not consume the
    /// current review. A matching failure consumes it permanently.
    pub fn admit_reviewed_local(
        &mut self,
        generation: u64,
        review_id: u128,
        viewport: Option<Viewport>,
        launch: crate::local_profiles::ReviewedShell,
    ) -> bool {
        if self.generation != generation || self.pending_reviewed_local_review() != Some(review_id)
        {
            return false;
        }
        let Some(review) = self.reviewed_local.as_mut() else {
            return false;
        };
        review.pending = false;
        let valid = self.state == PaneStatus::Closed(None)
            && self.connection.is_none()
            && !self.is_ssh()
            && !self.is_serial()
            && !self.is_telnet()
            && self.batch.is_none()
            && !self.restore_controlled;
        let Some(size) = viewport.filter(|_| valid) else {
            self.state = PaneStatus::Failed("本地 Shell 审核或实际布局已失效；请重新选择。".into());
            return false;
        };
        let Some(next) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("本地 Shell 连接代次已耗尽。".into());
            return false;
        };

        match Connection::start_reviewed_local(size, launch) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = next;
                self.stop_error = None;
                self.notice = None;
                self.frame = blank(size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(_) => {
                self.state = PaneStatus::Failed("无法启动本地 Shell 后台任务；请重新选择。".into());
                false
            }
        }
    }

    #[cfg(windows)]
    pub fn new_wsl(launch: crate::wsl::WslLaunch) -> Self {
        let mut pane = Self::new_local();
        pane.local_program = crate::local::LocalProgram::Wsl(launch);
        pane
    }

    pub fn new_serial(config: crate::serial::SerialConfig) -> Self {
        let mut pane = Self::with_target(None);
        pane.serial = Some(config);
        pane
    }

    /// Inert serial pane. This does not enumerate or open a device. The
    /// caller must explicitly select the current device name and review
    /// its exact settings, then supply a measured viewport on admission.
    pub fn new_parked_reviewed_serial(config: crate::serial::SerialConfig) -> Result<Self, String> {
        config.validate()?;
        let mut pane = Self::new_serial(config);
        pane.reviewed_serial = Some(ReviewedSerialPane {
            review_id: rand::random::<u128>(),
            pending: true,
        });
        pane.state = PaneStatus::Closed(None);
        Ok(pane)
    }

    pub fn is_reviewed_serial(&self) -> bool {
        self.reviewed_serial.is_some()
    }

    pub fn reviewed_serial_config(&self) -> Option<&crate::serial::SerialConfig> {
        self.reviewed_serial.as_ref()?;
        self.serial.as_ref()
    }

    pub fn pending_reviewed_serial_review(&self) -> Option<u128> {
        self.reviewed_serial
            .as_ref()
            .filter(|review| review.pending)
            .map(|review| review.review_id)
    }

    pub fn cancel_pending_reviewed_serial(&mut self) -> bool {
        let Some(review) = self
            .reviewed_serial
            .as_mut()
            .filter(|review| review.pending)
        else {
            return false;
        };
        review.pending = false;
        self.state = PaneStatus::Closed(None);
        true
    }

    /// Sole initial admission for reviewed Serial. The device identity here
    /// is an enumerated OS name, not a hardware attestation. The real worker
    /// also checks a freshly enumerated current list before opening that
    /// exact name. The UI must verify its selected name, final review and
    /// any saved catalog guard before calling this with the actual viewport.
    /// Matching but failed confirmation is consumed; stale other IDs are inert.
    pub fn admit_reviewed_serial(
        &mut self,
        generation: u64,
        review_id: u128,
        viewport: Option<Viewport>,
        selected: &crate::serial::SerialConfig,
        device_open_acknowledged: bool,
    ) -> bool {
        self.admit_reviewed_serial_with(
            generation,
            review_id,
            viewport,
            selected,
            device_open_acknowledged,
            Connection::start_serial,
        )
    }

    // Private constructor seam: tests exercise the same gate and existing
    // serial worker/pump with an isolated fake port, never physical hardware.
    fn admit_reviewed_serial_with(
        &mut self,
        generation: u64,
        review_id: u128,
        viewport: Option<Viewport>,
        selected: &crate::serial::SerialConfig,
        device_open_acknowledged: bool,
        start: impl FnOnce(Viewport, crate::serial::SerialConfig) -> std::io::Result<Connection>,
    ) -> bool {
        if self.generation != generation || self.pending_reviewed_serial_review() != Some(review_id)
        {
            return false;
        }
        let Some(review) = self.reviewed_serial.as_mut() else {
            return false;
        };
        review.pending = false;
        let valid = self.state == PaneStatus::Closed(None)
            && self.connection.is_none()
            && !self.is_ssh()
            && !self.is_telnet()
            && !self.is_reviewed_local()
            && self.serial.as_ref() == Some(selected)
            && selected.validate().is_ok()
            && self.batch.is_none()
            && !self.restore_controlled
            && device_open_acknowledged;
        let Some(size) = viewport.filter(|_| valid) else {
            self.state =
                PaneStatus::Failed("串口审核、设备选择或实际布局已失效；请重新选择。".into());
            return false;
        };
        let Some(next) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("串口连接代次已耗尽。".into());
            return false;
        };
        match start(size, selected.clone()) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = next;
                self.stop_error = None;
                self.notice = None;
                self.frame = blank(size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(_) => {
                self.state = PaneStatus::Failed("无法启动串口后台任务；请重新选择。".into());
                false
            }
        }
    }

    /// An inert, non-SSH pane. Neither polling nor generic reconnect may
    /// start its TCP connection; a current actual viewport and explicit
    /// plaintext review are required for each attempt.
    pub fn new_parked_telnet(config: crate::telnet::Config) -> Self {
        let mut pane = Self::with_target(None);
        pane.telnet = Some(TelnetPane {
            config,
            review_id: 1,
            pending: true,
        });
        pane.state = PaneStatus::Closed(None);
        pane
    }

    pub fn is_telnet(&self) -> bool {
        self.telnet.is_some()
    }
    pub fn telnet_config(&self) -> Option<&crate::telnet::Config> {
        self.telnet.as_ref().map(|t| &t.config)
    }
    pub fn telnet_review_id(&self) -> Option<u64> {
        self.telnet.as_ref().map(|t| t.review_id)
    }
    pub fn pending_telnet_review(&self) -> Option<u64> {
        self.telnet
            .as_ref()
            .filter(|t| t.pending)
            .map(|t| t.review_id)
    }
    pub fn cancel_pending_telnet(&mut self) -> bool {
        let Some(t) = self.telnet.as_mut().filter(|t| t.pending) else {
            return false;
        };
        t.pending = false;
        self.state = PaneStatus::Closed(None);
        true
    }

    /// Explicitly reopen an inert review for the same immutable endpoint and
    /// modes. Old confirm/reopen callbacks cannot admit this fresh nonce.
    pub fn reopen_telnet_review(&mut self, generation: u64, previous: u64) -> bool {
        if self.generation != generation
            || !self.state.can_reconnect()
            || self.connection.is_some()
            || self.generation.checked_add(1).is_none()
            || self.batch.is_some()
            || self.restore_controlled
        {
            return false;
        }
        let Some(t) = self
            .telnet
            .as_mut()
            .filter(|t| !t.pending && t.review_id == previous)
        else {
            return false;
        };
        let Some(next) = t.review_id.checked_add(1) else {
            return false;
        };
        t.review_id = next;
        t.pending = true;
        self.state = PaneStatus::Closed(None);
        true
    }

    /// The caller owns the actual render/visibility proof. A matching but
    /// failed review consumes its ticket; a stale different nonce cannot
    /// retire a newer pending review.
    pub fn admit_telnet(
        &mut self,
        generation: u64,
        review_id: u64,
        viewport: Option<Viewport>,
        plaintext_acknowledged: bool,
    ) -> bool {
        if self.generation != generation || self.pending_telnet_review() != Some(review_id) {
            return false;
        }
        let Some(t) = self.telnet.as_mut() else {
            return false;
        };
        t.pending = false;
        let valid = self.state == PaneStatus::Closed(None)
            && self.connection.is_none()
            && self.batch.is_none()
            && !self.restore_controlled
            && plaintext_acknowledged;
        let Some(size) = viewport.filter(|_| valid) else {
            self.state = PaneStatus::Failed("Telnet 审核或实际布局已失效；请重新审核。".into());
            return false;
        };
        let Some(next) = self.generation.checked_add(1) else {
            self.state = PaneStatus::Failed("Telnet 连接代次已耗尽。".into());
            return false;
        };
        let Ok(reviewed) = t.config.clone().review(size, plaintext_acknowledged) else {
            self.state = PaneStatus::Failed("Telnet 明文审核无效。".into());
            return false;
        };
        match Connection::start_telnet(reviewed) {
            Ok(connection) => {
                self.connection = Some(connection);
                self.generation = next;
                self.stop_error = None;
                self.notice = None;
                self.frame = blank(size);
                self.state = PaneStatus::Connecting;
                true
            }
            Err(_) => {
                self.state = PaneStatus::Failed("无法启动 Telnet 后台任务；请重新审核。".into());
                false
            }
        }
    }

    pub fn is_serial(&self) -> bool {
        self.serial.is_some()
    }

    pub fn may_reconnect(&self) -> bool {
        !self.restore_controlled
            && !self.is_saved_jump()
            && !self.is_saved_advanced()
            && !self.is_saved_vault()
            && !self.is_saved_x11()
            && !self.is_serial()
            && !self.is_telnet()
            && !self.is_reviewed_local()
            && self.state.can_reconnect()
    }

    pub fn is_ssh(&self) -> bool {
        self.target.is_some()
            || self.is_saved_jump()
            || self.is_saved_advanced()
            || self.is_saved_vault()
            || self.is_saved_x11()
    }

    /// Ordinary platform-default local launch only. Never infer a local shell
    /// from "not SSH": serial, Telnet, WSL and reviewed custom executables
    /// must retain their separate identity/admission routes.
    pub fn is_default_local(&self) -> bool {
        !self.is_ssh()
            && self.telnet.is_none()
            && self.serial.is_none()
            && self.reviewed_local.is_none()
            && !self.restore_controlled
            && self.batch.is_none()
            && matches!(&self.local_program, crate::local::LocalProgram::Default)
    }

    fn with_target(target: Option<Target>) -> Self {
        Self {
            target,
            saved_jump: None,
            saved_advanced: None,
            mixed_saved: None,
            saved_vault: None,
            #[cfg(target_os = "linux")]
            saved_x11: None,
            telnet: None,
            local_program: crate::local::LocalProgram::default(),
            reviewed_local: None,
            serial: None,
            reviewed_serial: None,
            state: PaneStatus::WaitingForLayout,
            connection: None,
            frame: blank(Viewport::new(2, 2)),
            stop_error: None,
            notice: None,
            generation: 0,
            log_pane_id: None,
            log_capture: None,
            observed_ready_generation: None,
            pending_ready: None,
            batch: None,
            restore_controlled: false,
            secret: None,
        }
    }

    pub fn bind_batch_launch(&mut self, batch: crate::batch_launch::BatchLaunch) -> bool {
        if !self.is_ssh()
            || self.is_saved_jump()
            || self.is_saved_advanced()
            || self.is_saved_vault()
            || self.is_saved_x11()
            || self.state != PaneStatus::WaitingForLayout
            || self.generation != 0
            || self.connection.is_some()
            || self.batch.is_some()
            || batch.snapshot().decision != crate::batch_launch::Decision::Pending
        {
            return false;
        }
        self.batch = Some(batch);
        true
    }

    pub fn matches_batch_launch(&self, batch: &crate::batch_launch::BatchLaunch) -> bool {
        self.batch
            .as_ref()
            .is_some_and(|current| current.same(batch))
    }

    fn batch_allows_attempt(&self) -> bool {
        self.batch
            .as_ref()
            .is_none_or(|b| b.snapshot().decision == crate::batch_launch::Decision::Pending)
    }

    pub fn cancel_batch_launch(&mut self, batch: &crate::batch_launch::BatchLaunch) -> bool {
        if !self.matches_batch_launch(batch) || !batch.cancel_pending() {
            return false;
        }
        self.disconnect();
        true
    }

    pub fn status(&self) -> &PaneStatus {
        &self.state
    }

    pub fn frame(&self) -> &Frame {
        &self.frame
    }

    pub fn snapshot(&self) -> Arc<Frame> {
        self.frame.clone()
    }

    /// Bind the actual view identity once; it cannot be relabeled on tab move or reconnect.
    pub fn bind_output_log_pane(&mut self, pane: u64) -> bool {
        if self.log_pane_id.is_some() || pane == 0 {
            return false;
        }
        self.log_pane_id = Some(pane);
        true
    }
    pub fn output_log_owner(&self) -> Option<crate::session_log::Owner> {
        let pane = self.log_pane_id?;
        let connection = self.connection.as_ref()?;
        if self.state != PaneStatus::Connected
            || *connection.status.borrow() != Status::Connected
            || connection
                .cancel
                .as_ref()
                .is_none_or(tokio::sync::oneshot::Sender::is_closed)
        {
            return None;
        }
        Some(crate::session_log::Owner {
            pane,
            generation: self.generation,
        })
    }
    /// Ordinary sessions retain strict UTF-8 log validation. Explicitly
    /// selected legacy advanced panes require a separately reviewed raw-byte
    /// capture so the original receive stream is not silently normalized.
    pub fn output_log_format(&self) -> crate::session_log::Format {
        if self
            .saved_advanced_profile()
            .and_then(|row| row.profile.advanced_options())
            .is_some_and(|policy| {
                policy.encoding() != crate::terminal_encoding::TerminalEncoding::Utf8
            })
        {
            crate::session_log::Format::RawBytes
        } else {
            crate::session_log::Format::Utf8
        }
    }

    /// Only a current, explicitly reviewed destination can begin a capture.
    /// Old unacknowledged receipts block new captures, even after reconnect.
    pub fn start_output_log(
        &mut self,
        reviewed: crate::session_log::ReviewedDestination,
    ) -> Result<crate::session_log::Ticket, crate::session_log::Admission> {
        use crate::session_log::{Admission, CaptureSlot};
        let owner = self.output_log_owner().ok_or(Admission::Stale)?;
        if reviewed.owner() != owner || reviewed.format() != self.output_log_format() {
            return Err(Admission::Stale);
        }
        if self.log_capture.is_some() {
            return Err(Admission::Busy);
        }
        let mut slot = CaptureSlot::new(owner);
        let ticket = self
            .connection
            .as_ref()
            .ok_or(Admission::Stale)?
            .output_log
            .start(&mut slot, owner, reviewed)?;
        self.log_capture = Some(slot);
        Ok(ticket)
    }
    pub fn output_log_status(&self) -> Option<crate::session_log::Status> {
        self.log_capture.as_ref()?.active_status()
    }
    pub fn stop_output_log(
        &mut self,
        ticket: crate::session_log::Ticket,
    ) -> Result<crate::session_log::Status, crate::session_log::Admission> {
        let slot = self
            .log_capture
            .as_ref()
            .ok_or(crate::session_log::Admission::Stale)?;
        let status = slot.stop(ticket)?;
        if let Some(connection) = &self.connection {
            connection.output_log.retire(ticket);
        }
        Ok(status)
    }
    pub fn clear_output_log(
        &mut self,
        ticket: crate::session_log::Ticket,
    ) -> Result<(), crate::session_log::Admission> {
        let slot = self
            .log_capture
            .as_mut()
            .ok_or(crate::session_log::Admission::Stale)?;
        slot.clear(ticket)?;
        if let Some(connection) = &self.connection {
            connection.output_log.retire(ticket);
        }
        self.log_capture = None;
        Ok(())
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// A real SSH shell ACK, once per connection attempt, even if the status
    /// changed again before the UI polled. Only the latest unconsumed success
    /// in this pane is needed for the same saved profile's recency.
    pub fn take_ssh_ready(&mut self) -> Option<Instant> {
        self.observe_ready();
        self.pending_ready.take()
    }

    fn observe_ready(&mut self) {
        if self.observed_ready_generation != Some(self.generation)
            && let Some(ready) = self.connection.as_ref().and_then(Connection::shell_ready)
        {
            self.observed_ready_generation = Some(self.generation);
            self.pending_ready = Some(ready);
        }
    }

    pub fn reported_directories(&self) -> RemoteDirectories {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection.reported_directories(),
            _ => RemoteDirectories::default(),
        }
    }

    fn files(&self) -> Result<&crate::sftp::Client, String> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection
                .files
                .as_ref()
                .ok_or_else(|| "本地终端不使用远程文件面板。".into()),
            _ => Err("SSH 尚未连接，无法使用远程文件。".into()),
        }
    }

    /// 首次打开用 "."，后续使用本窗格实际列出的绝对路径。
    pub fn delete_remote(
        &self,
        directory: &str,
        confirmed: &crate::sftp::Entry,
    ) -> Result<crate::sftp::ChangeTask, String> {
        self.files()?.delete(directory, confirmed)
    }

    /// Read-only bounded tree plan; no deletion occurs until the same connection
    /// consumes the returned opaque plan by explicit delete_tree.
    pub fn plan_delete_tree(
        &self,
        directory: &str,
        root: &crate::sftp::Entry,
    ) -> Result<crate::sftp::TreeDeletePlanTask, String> {
        self.files()?.plan_delete_tree(directory, root)
    }

    pub fn delete_tree(
        &self,
        plan: crate::sftp::TreeDeletePlan,
    ) -> Result<crate::sftp::TreeDeleteTask, String> {
        self.files()?.delete_tree(plan)
    }

    pub fn create_empty_remote(
        &self,
        directory: &str,
        name: &str,
    ) -> Result<crate::sftp::ChangeTask, String> {
        self.files()?.create_empty(directory, name)
    }

    pub fn change_remote(
        &self,
        directory: &str,
        source: Option<&str>,
        name: &str,
    ) -> Result<crate::sftp::ChangeTask, String> {
        self.files()?.change(directory, source, name)
    }

    pub fn list(&self, path: &str) -> Result<crate::sftp::ListTask, String> {
        self.files()?.list(path)
    }

    /// 只读取这一代 SSH 的 SFTP LSTAT 属性，不跟随末级符号链接。
    /// 调用方按连接代次与请求身份校验迟到的结果。
    pub fn file_properties(&self, path: &str) -> Result<crate::sftp::PropertiesTask, String> {
        self.files()?.file_properties(path)
    }

    /// 路径来自本窗格的列表。调用方按连接代次校验迟到的结果。
    pub fn read_text(&self, path: &str) -> Result<crate::sftp::TextTask, String> {
        self.files()?.read_text(path)
    }

    /// 只创建新文件；目标已存在时沿用上传的拒绝覆盖语义。
    pub fn save_text_as(
        &self,
        path: &str,
        text: String,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.save_text_as(path, text)
    }

    pub fn save_text(
        &self,
        path: &str,
        baseline: &crate::sftp::TextBaseline,
        text: String,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.save_text(path, baseline, text)
    }

    pub fn upload(
        &self,
        local: std::path::PathBuf,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload(local, directory)
    }

    pub fn upload_tree(
        &self,
        local: std::path::PathBuf,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload_tree(local, directory)
    }

    pub fn upload_stamped(
        &self,
        stamp: crate::sftp::LocalSourceStamp,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload_stamped(stamp, directory)
    }
    pub fn upload_tree_stamped(
        &self,
        stamp: crate::sftp::LocalSourceStamp,
        directory: &str,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.upload_tree_stamped(stamp, directory)
    }

    pub fn download(
        &self,
        remote: &str,
        local: std::path::PathBuf,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download(remote, local)
    }

    pub fn download_tree(
        &self,
        remote: &str,
        local: std::path::PathBuf,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download_tree(remote, local)
    }

    pub fn download_stamped(
        &self,
        remote: &str,
        local: crate::sftp::LocalDestinationStamp,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download_stamped(remote, local)
    }

    pub fn download_stamped_checked(
        &self,
        remote: &str,
        local: crate::sftp::LocalDestinationStamp,
        expected: crate::sftp::RemoteDownloadStamp,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?
            .download_stamped_checked(remote, local, expected)
    }

    pub fn download_tree_stamped(
        &self,
        remote: &str,
        local: crate::sftp::LocalDestinationStamp,
    ) -> Result<crate::sftp::UploadTask, String> {
        self.files()?.download_tree_stamped(remote, local)
    }

    pub fn download_batch(
        &self,
        directory: &str,
        entries: &[crate::sftp::Entry],
        local_parent: &std::path::Path,
    ) -> Result<Vec<crate::sftp::UploadTask>, String> {
        self.files()?
            .download_batch(directory, entries, local_parent)
    }

    /// 只从已连接的这一代窗格读取，调用方按代次校验迟到的结果。
    pub fn request_history(&self) -> Result<crate::HistoryRequest, SendError> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection.request_history(),
            _ => Err(SendError::Closed),
        }
    }

    /// Bound to the exact observed pane generation and terminal frame.
    pub fn request_search(
        &self,
        generation: u64,
        expected: terminal_runtime::search::GridStamp,
        query: terminal_runtime::search::SearchQuery,
    ) -> Result<crate::terminal_local::SearchTask, SendError> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection))
                if self.generation == generation && self.frame().grid_stamp() == Some(expected) =>
            {
                connection.request_search(generation, expected, query)
            }
            _ => Err(SendError::Closed),
        }
    }

    /// Recheck a complete previously acquired selection at explicit Copy time.
    /// The worker verifies only its actual grid stamp, not the selection text.
    /// The caller must still own the exact UI request/selection when copying.
    pub fn request_verify_copy(
        &self,
        generation: u64,
        selection: &terminal_runtime::SelectAllText,
    ) -> Result<crate::terminal_local::VerifyCopyTask, SendError> {
        if selection.completeness() != terminal_runtime::CopyCompleteness::Complete {
            return Err(SendError::Closed);
        }
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection))
                if self.generation == generation
                    && self.frame().grid_stamp() == Some(selection.stamp()) =>
            {
                connection.request_verify_copy(generation, selection.stamp())
            }
            _ => Err(SendError::Closed),
        }
    }

    /// Explicit select-all snapshot of the exact currently observed active buffer.
    pub fn request_select_all(
        &self,
        generation: u64,
        expected: terminal_runtime::search::GridStamp,
    ) -> Result<crate::terminal_local::SelectAllTask, SendError> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection))
                if self.generation == generation && self.frame().grid_stamp() == Some(expected) =>
            {
                connection.request_select_all(generation, expected)
            }
            _ => Err(SendError::Closed),
        }
    }

    pub fn request_search_navigation(
        &self,
        generation: u64,
        plan: Arc<terminal_runtime::search::SearchPlan>,
        index: usize,
    ) -> Result<crate::terminal_local::NavigationTask, SendError> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection))
                if self.generation == generation
                    && self.frame().grid_stamp() == Some(plan.stamp()) =>
            {
                connection.request_search_navigation(generation, plan, index)
            }
            _ => Err(SendError::Closed),
        }
    }

    pub fn take_notice(&mut self) -> Option<PasteError> {
        self.notice.take()
    }

    pub fn reconnect(&mut self) -> bool {
        if !self.may_reconnect() {
            return false;
        }
        self.batch = None; // User reconnect is a distinct, nonbatch attempt.
        self.next_attempt(None)
    }

    /// Does this frozen target require a fresh proxy username/password on
    /// every new attempt? The pane exposes method metadata, never a secret.
    pub fn requires_proxy_credential(&self) -> bool {
        self.target
            .as_ref()
            .and_then(|t| t.proxy.as_ref())
            .is_some_and(|r| r.auth_mode == crate::proxy::ProxyAuthMode::UserPassword)
            || self
                .saved_advanced_profile()
                .and_then(|row| row.profile.proxy.as_ref())
                .is_some_and(|r| r.auth_mode == crate::proxy::ProxyAuthMode::UserPassword)
    }

    fn inputs_match_prompt(&self, inputs: &AttemptInputs) -> bool {
        let Some(target) = &self.target else {
            return false;
        };
        if let Some(route) = &target.proxy {
            if route.validate_credential(inputs.proxy.as_ref()).is_err() {
                return false;
            }
        } else if inputs.proxy.is_some() {
            return false;
        }
        match (&self.state, &inputs.ssh) {
            (PaneStatus::ProxyCredentialRequired | PaneStatus::ProxyCredentialRejected, None) => {
                self.requires_proxy_credential()
            }
            (
                PaneStatus::PassphraseRequired | PaneStatus::PassphraseRejected,
                Some(AttemptSecret::KeyPassphrase(_)),
            ) => matches!(target.auth, TargetAuth::PrivateKey(_)),
            (
                PaneStatus::PasswordRequired | PaneStatus::PasswordRejected,
                Some(AttemptSecret::Password(_)),
            ) => matches!(target.auth, TargetAuth::Password),
            _ => false,
        }
    }

    /// Accept only the current prompt's exact phase. On a proxy-only prompt
    /// SSH credentials are not accepted because the SSH host pin is unproven.
    /// A later SSH phase requires BOTH fresh proxy and SSH credentials.
    pub fn retry_with_inputs(&mut self, expected_generation: u64, inputs: AttemptInputs) -> bool {
        if self.restore_controlled
            || self.generation != expected_generation
            || !self.batch_allows_attempt()
            || !self.inputs_match_prompt(&inputs)
        {
            return false;
        }
        self.next_attempt(Some(inputs))
    }

    pub fn retry_with_passphrase(
        &mut self,
        expected_generation: u64,
        passphrase: KeyPassphrase,
    ) -> bool {
        self.retry_with_inputs(
            expected_generation,
            AttemptInputs::new().with_passphrase(passphrase),
        )
    }

    pub fn retry_with_password(&mut self, expected_generation: u64, password: SshPassword) -> bool {
        self.retry_with_inputs(
            expected_generation,
            AttemptInputs::new().with_password(password),
        )
    }

    pub fn retry_restored_with_passphrase(
        &mut self,
        expected_generation: u64,
        gate: &crate::batch_launch::BatchLaunch,
        viewport: Option<Viewport>,
        passphrase: KeyPassphrase,
    ) -> bool {
        self.retry_restored_with_inputs(
            expected_generation,
            gate,
            viewport,
            AttemptInputs::new().with_passphrase(passphrase),
        )
    }

    pub fn retry_restored_with_password(
        &mut self,
        expected_generation: u64,
        gate: &crate::batch_launch::BatchLaunch,
        viewport: Option<Viewport>,
        password: SshPassword,
    ) -> bool {
        self.retry_restored_with_inputs(
            expected_generation,
            gate,
            viewport,
            AttemptInputs::new().with_password(password),
        )
    }

    pub fn retry_restored_with_inputs(
        &mut self,
        generation: u64,
        gate: &crate::batch_launch::BatchLaunch,
        viewport: Option<Viewport>,
        inputs: AttemptInputs,
    ) -> bool {
        use crate::batch_launch::Decision;
        let Some(size) = viewport else {
            return false;
        };
        let gate_state = gate.snapshot();
        if self.mixed_saved.is_some()
            || !self.restore_controlled
            || self.generation != generation
            || !self.matches_batch_launch(gate)
            || self.connection.is_some()
            || gate_state.decision != Decision::Pending
            || gate_state.workers != 0
            || !self.inputs_match_prompt(&inputs)
            || !self.next_attempt(Some(inputs))
        {
            return false;
        }
        self.poll_impl(Some(size), true);
        true
    }

    fn next_attempt(&mut self, secret: Option<AttemptInputs>) -> bool {
        let Some(generation) = self.generation.checked_add(1) else {
            return false;
        };
        self.generation = generation;
        self.notice = None;
        self.frame = blank(Viewport::new(2, 2));
        self.secret = secret.map(|secret| {
            (
                Instant::now() + SECRET_LAYOUT_TTL,
                secret,
                self.state.clone(),
            )
        });
        self.state = PaneStatus::WaitingForLayout;
        true
    }

    pub fn disconnect(&mut self) -> bool {
        if self.cancel_mixed_saved_review()
            || self.cancel_pending_saved_jump()
            || self.cancel_pending_saved_advanced()
            || self.cancel_pending_saved_vault()
            || self.cancel_pending_saved_x11()
            || self.cancel_pending_telnet()
            || self.cancel_pending_reviewed_local()
            || self.cancel_pending_reviewed_serial()
        {
            return true;
        }
        if (self.state.can_disconnect() || self.state.awaits_secret())
            && let Some(batch) = &self.batch
        {
            batch.cancel_pending();
        }
        match self.state {
            PaneStatus::WaitingForLayout
            | PaneStatus::PassphraseRequired
            | PaneStatus::PassphraseRejected
            | PaneStatus::PasswordRequired
            | PaneStatus::PasswordRejected
            | PaneStatus::ProxyCredentialRequired
            | PaneStatus::ProxyCredentialRejected => {
                self.secret = None;
                self.state = PaneStatus::Closed(None);
            }
            PaneStatus::Connecting | PaneStatus::Connected => self.begin_stop(None),
            _ => return false,
        }
        true
    }

    /// One reviewed exec on this exact live SSH generation. No PTY bytes or
    /// independently authenticated transport; stale and local panes refuse.
    pub fn exec_reviewed(
        &self,
        expected_generation: u64,
        command: crate::remote_exec::ReviewedCommand,
    ) -> Result<crate::remote_exec::ExecTask, crate::remote_exec::Admission> {
        use crate::remote_exec::Admission;
        if self.generation != expected_generation {
            return Err(Admission::Stale);
        }
        if self.is_saved_jump()
            || self.is_saved_advanced()
            || self.is_saved_vault()
            || self.is_saved_x11()
            || !self.is_ssh()
            || self.state != PaneStatus::Connected
        {
            return Err(Admission::NotConnected);
        }
        let connection = self.connection.as_ref().ok_or(Admission::NotConnected)?;
        if *connection.status.borrow() != Status::Connected {
            return Err(Admission::Closed);
        }
        connection
            .exec
            .as_ref()
            .ok_or(Admission::NotConnected)?
            .request(command)
    }

    /// Only display the actual SSH endpoint; never expose the key path or
    /// any authentication secret to the command sender.
    pub fn ssh_endpoint(&self) -> Option<(&str, &str)> {
        #[cfg(target_os = "linux")]
        {
            self.non_x11_ssh_endpoint().or_else(|| {
                self.saved_x11.as_ref().map(|s| {
                    (
                        s.target.profile.user.as_str(),
                        s.target.profile.address.as_str(),
                    )
                })
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.non_x11_ssh_endpoint()
        }
    }

    fn non_x11_ssh_endpoint(&self) -> Option<(&str, &str)> {
        self.target
            .as_ref()
            .map(|target| (target.user.as_str(), target.address.as_str()))
            .or_else(|| {
                self.saved_jump.as_ref().map(|jump| {
                    (
                        jump.target.profile.user.as_str(),
                        jump.target.profile.address.as_str(),
                    )
                })
            })
            .or_else(|| {
                self.saved_advanced.as_ref().map(|saved| {
                    (
                        saved.target.profile.user.as_str(),
                        saved.target.profile.address.as_str(),
                    )
                })
            })
            .or_else(|| {
                self.saved_vault.as_ref().map(|s| {
                    (
                        s.target.profile.user.as_str(),
                        s.target.profile.address.as_str(),
                    )
                })
            })
    }

    /// One synchronous admission into this generation's real bounded PTY input
    /// queue. Unlike input(), true/consumed semantics and disconnect-on-full
    /// do not apply. No await, reconnect, replay or fallback to another pane.
    pub fn queue_ssh_command(
        &self,
        expected_generation: u64,
        command: &crate::multi_exec::CommandText,
    ) -> crate::multi_exec::QueueReceipt {
        use crate::multi_exec::QueueReceipt;
        if self.generation != expected_generation {
            return QueueReceipt::Stale;
        }
        if self.is_saved_jump()
            || self.is_saved_advanced()
            || self.is_saved_vault()
            || self.is_saved_x11()
            || !self.is_ssh()
            || self.state != PaneStatus::Connected
        {
            return QueueReceipt::NotConnected;
        }
        let Some(connection) = self.connection.as_ref() else {
            return QueueReceipt::NotConnected;
        };
        // The worker may retire before the view's next poll. The try_send
        // result below is authoritative if it closes after this check.
        if *connection.status.borrow() != Status::Connected {
            return QueueReceipt::Closed;
        }
        match connection.input(Input::Bytes(command.bytes().to_vec())) {
            Ok(()) => QueueReceipt::Queued,
            Err(SendError::Full) => QueueReceipt::Full,
            Err(SendError::Closed) => QueueReceipt::Closed,
        }
    }

    /// One move-only reviewed direct SSH channel input. Actual receipt comes
    /// from the transport, not from this local admission. Caller additionally
    /// owns exact visible pane/IME/command review and must not replay on error.
    pub fn reviewed_ssh_input(
        &self,
        expected_generation: u64,
        command: crate::multi_exec::CommandText,
    ) -> Result<crate::reviewed_input::Task, crate::reviewed_input::Admission> {
        let connection = self.reviewed_input_connection(expected_generation)?;
        connection
            .reviewed_input
            .as_ref()
            .ok_or(crate::reviewed_input::Admission::Unsupported)?
            .request(expected_generation, command)
    }

    /// One exact reviewed control byte, no command text or arbitrary raw input.
    /// Uses the same ordinary direct SSH-only, generation-bound receipt lane.
    pub fn reviewed_ssh_special_key(
        &self,
        expected_generation: u64,
        key: crate::reviewed_input::SpecialKey,
    ) -> Result<crate::reviewed_input::Task, crate::reviewed_input::Admission> {
        let connection = self.reviewed_input_connection(expected_generation)?;
        connection
            .reviewed_input
            .as_ref()
            .ok_or(crate::reviewed_input::Admission::Unsupported)?
            .request_special(expected_generation, key)
    }

    /// Same-grid transient style. Keep ordinary SSH reviewed admission
    /// unchanged; actual connected local/WSL/reviewed shell, Serial and
    /// Telnet workers have their own appearance lane, never SSH input access.
    pub fn live_display_ready(&self, generation: u64) -> bool {
        self.live_display_connection(generation)
            .is_ok_and(|c| c.display_requests.is_some())
    }

    fn live_display_connection(
        &self,
        generation: u64,
    ) -> Result<&Connection, crate::live_display::Error> {
        use crate::live_display::Error;
        if self.is_ssh() {
            return self
                .reviewed_input_connection(generation)
                .map_err(|_| Error::Unsupported);
        }
        if self.generation != generation {
            return Err(Error::Stale);
        }
        if self.state != PaneStatus::Connected {
            return Err(Error::Unsupported);
        }
        let connection = self.connection.as_ref().ok_or(Error::Unsupported)?;
        if *connection.status.borrow() != Status::Connected
            || connection
                .cancel
                .as_ref()
                .is_none_or(tokio::sync::oneshot::Sender::is_closed)
            || connection.frames.borrow().is_none()
        {
            return Err(Error::Closed);
        }
        Ok(connection)
    }
    pub fn request_live_display(
        &self,
        generation: u64,
        expected: u64,
        visual: terminal_runtime::display::VisualSettings,
    ) -> Result<crate::live_display::Task, crate::live_display::Error> {
        use crate::live_display::Error;
        if self.generation != generation || self.frame.display_revision != expected {
            return Err(Error::Stale);
        }
        let connection = self.live_display_connection(generation)?;
        let sender = connection
            .display_requests
            .as_ref()
            .ok_or(Error::Unsupported)?;
        crate::live_display::request(sender, generation, expected, visual)
    }

    /// Per-pane measured-size review on the same bounded appearance lane.
    /// Caller owns exact visible pane identity and verified measurement for
    /// the current canvas; the worker rechecks live revision and viewport.
    pub fn request_live_geometry(
        &self,
        generation: u64,
        request: terminal_runtime::GeometryRequest,
    ) -> Result<crate::live_display::GeometryTask, crate::live_display::Error> {
        use crate::live_display::Error;
        let viewport = request.expected_viewport();
        if self.generation != generation
            || self.frame.display_revision != request.expected_revision()
            || self.frame.grid_dimensions()
                != (
                    usize::from(viewport.columns()),
                    usize::from(viewport.rows()),
                )
        {
            return Err(Error::Stale);
        }
        if self.frame.display.measured_geometry().is_none() {
            return Err(Error::Unsupported);
        }
        self.live_display_connection(generation)?
            .request_geometry(generation, request)
    }

    /// Eligibility check for the explicit macro UI; does not queue any input.
    pub fn reviewed_input_ready(&self, generation: u64) -> bool {
        self.reviewed_input_connection(generation)
            .is_ok_and(|connection| connection.reviewed_input.is_some())
    }

    fn reviewed_input_connection(
        &self,
        expected_generation: u64,
    ) -> Result<&Connection, crate::reviewed_input::Admission> {
        use crate::reviewed_input::Admission;
        if self.generation != expected_generation {
            return Err(Admission::Stale);
        }
        if self.is_saved_jump()
            || self.is_saved_advanced()
            || self.is_saved_vault()
            || self.is_saved_x11()
            || self.restore_controlled
            || self.batch.is_some()
            || self
                .target
                .as_ref()
                .is_none_or(|target| target.proxy.is_some())
            || !self.is_ssh()
        {
            return Err(Admission::Unsupported);
        }
        if self.state != PaneStatus::Connected {
            return Err(Admission::NotConnected);
        }
        let connection = self.connection.as_ref().ok_or(Admission::NotConnected)?;
        if *connection.status.borrow() != Status::Connected
            || connection.shell_ready().is_none()
            || connection
                .cancel
                .as_ref()
                .is_none_or(tokio::sync::oneshot::Sender::is_closed)
        {
            return Err(Admission::Closed);
        }
        Ok(connection)
    }

    // 返回事件是否被当前连接消费。失败时撤销当前连接，不丢给另一格，也不重放。
    pub fn input(&mut self, input: Input) -> bool {
        if self.state != PaneStatus::Connected {
            return false;
        }
        let connection = self.connection.as_ref().expect("连接态持有当前传输");
        let motion = matches!(
            &input,
            Input::Mouse(MouseInput {
                kind: MouseKind::Move { .. },
                ..
            })
        );
        if let Err(error) = connection.input(input) {
            if motion && error == SendError::Full {
                return true;
            }
            let message = match error {
                SendError::Full => "发送队列已满，连接已停止，本次按键未发送。",
                SendError::Closed => "连接已关闭，本次按键未发送。",
            };
            self.begin_stop(Some(message));
        }
        true
    }

    fn begin_stop(&mut self, error: Option<&'static str>) {
        let connection = self.connection.as_mut().expect("运行态持有当前传输");
        self.stop_error = error;
        self.state = PaneStatus::Disconnecting;
        connection.cancel();
    }

    // 返回可见状态或画面是否变化。无有效布局时不自动用整窗/旧尺寸建立连接。
    pub fn poll(&mut self, viewport: Option<Viewport>) -> bool {
        self.poll_impl(viewport, false)
    }

    fn poll_impl(&mut self, viewport: Option<Viewport>, restore_authorized: bool) -> bool {
        if self.state == PaneStatus::WaitingForLayout {
            if self.is_reviewed_serial() {
                self.cancel_pending_reviewed_serial();
                self.state =
                    PaneStatus::Failed("须在当前可见窗格明确审核串口；不自动打开设备。".into());
                return true;
            }
            if self.is_reviewed_local() {
                self.cancel_pending_reviewed_local();
                self.state = PaneStatus::Failed(
                    "须在当前可见窗格明确审核本地 Shell；不回退默认终端。".into(),
                );
                return true;
            }
            if self.is_telnet() {
                self.cancel_pending_telnet();
                self.state = PaneStatus::Failed("Telnet 必须由可见窗格明确审核启动。".into());
                return true;
            }
            // A jump is never an ordinary waiting pane (and must never fall
            // through to a local shell when its direct Target is absent).
            if self.is_saved_jump()
                || self.is_saved_advanced()
                || self.is_saved_vault()
                || self.is_saved_x11()
            {
                self.cancel_pending_saved_jump();
                self.cancel_pending_saved_advanced();
                self.cancel_pending_saved_vault();
                self.cancel_pending_saved_x11();
                self.state =
                    PaneStatus::Failed("专用 SSH 路由必须由可见窗格单次明确审核启动。".into());
                return true;
            }
            // Ordinary paint/poll can never launch a restored session.
            if self.restore_controlled && !restore_authorized {
                self.secret = None;
                if let Some(gate) = &self.batch {
                    gate.cancel_pending();
                }
                self.state = PaneStatus::Closed(None);
                return true;
            }
            if !self.batch_allows_attempt() {
                self.secret = None;
                self.state = PaneStatus::Closed(None);
                return true;
            }
            if self
                .secret
                .as_ref()
                .is_some_and(|(deadline, _, _)| Instant::now() >= *deadline)
            {
                let (_, inputs, phase) = self.secret.take().expect("expired queued attempt");
                drop(inputs);
                self.state = phase;
                return true;
            }
            let Some(size) = viewport else {
                return false;
            };
            let start = if let Some(target) = self.target.clone() {
                Connection::start_with_inputs_and_batch(
                    target,
                    size,
                    self.secret
                        .take()
                        .map(|(_, inputs, _)| inputs)
                        .unwrap_or_default(),
                    self.batch.clone(),
                )
            } else if let Some(config) = self.serial.clone() {
                Connection::start_serial(size, config)
            } else {
                Connection::start_local(size, self.local_program.clone())
            };
            match start {
                Ok(connection) => {
                    self.connection = Some(connection);
                    self.frame = blank(size);
                    self.state = PaneStatus::Connecting;
                }
                Err(_) => {
                    if self.restore_controlled
                        && let Some(gate) = &self.batch
                    {
                        gate.cancel_pending();
                    }
                    let message = if self.is_ssh() {
                        "无法启动 SSH 后台任务。"
                    } else {
                        "无法启动本地终端后台任务。"
                    };
                    self.state = PaneStatus::Failed(message.into());
                }
            }
            return true;
        }

        let local = !self.is_ssh();
        let saved_jump = self.is_saved_jump();
        let saved_vault = self.is_saved_vault();
        let saved_x11 = self.is_saved_x11();
        let telnet = self.is_telnet();
        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        let stopping = self.state == PaneStatus::Disconnecting;
        if !stopping && let Some(size) = viewport {
            connection.resize(size);
        }

        // 先观察终态后读取最后的完整快照；手动断开时则冻结断开前已显示的画面。
        let (status, frame) = connection.take_update();
        if self.observed_ready_generation != Some(self.generation)
            && let Some(ready) = connection.shell_ready()
        {
            self.observed_ready_generation = Some(self.generation);
            self.pending_ready = Some(ready);
        }
        if stopping {
            if !matches!(
                status,
                Some(
                    Status::Closed(_)
                        | Status::Failed(_)
                        | Status::PassphraseRequired
                        | Status::PassphraseRejected
                        | Status::PasswordRequired
                        | Status::PasswordRejected
                        | Status::ProxyCredentialRequired
                        | Status::ProxyCredentialRejected
                )
            ) {
                return false;
            }
            self.connection = None;
            if (local || saved_vault)
                && let Some(Status::Failed(reason)) = status
            {
                self.stop_error = None;
                self.state = PaneStatus::Failed(reason);
                return true;
            }
            self.state = self
                .stop_error
                .take()
                .map_or(PaneStatus::Closed(None), |message| {
                    PaneStatus::Failed(message.into())
                });
            return true;
        }

        let notice = connection.take_notice();
        let mut changed = notice.is_some();
        if let Some(notice) = notice {
            self.notice = Some(notice);
        }
        if let Some(status) = status {
            let next = match status {
                Status::Connecting => PaneStatus::Connecting,
                Status::Connected => PaneStatus::Connected,
                Status::PassphraseRequired => PaneStatus::PassphraseRequired,
                Status::PassphraseRejected => PaneStatus::PassphraseRejected,
                Status::PasswordRequired => PaneStatus::PasswordRequired,
                Status::PasswordRejected => PaneStatus::PasswordRejected,
                Status::ProxyCredentialRequired => PaneStatus::ProxyCredentialRequired,
                Status::ProxyCredentialRejected => PaneStatus::ProxyCredentialRejected,
                Status::Closed(code) => PaneStatus::Closed(code),
                Status::Failed(error) => PaneStatus::Failed(error),
            };
            let next = if telnet && next.awaits_secret() {
                PaneStatus::Failed("Telnet 不支持 SSH 认证；会话已停止。".into())
            } else if saved_x11 && next.awaits_secret() {
                PaneStatus::Failed(
                    "X11 当前仅支持无口令私钥；请重新选择，不自动回退或重试。".into(),
                )
            } else if saved_vault && next.awaits_secret() {
                PaneStatus::Failed("凭据库单次认证失败，请重新审核；不自动回退。".into())
            } else if saved_jump && next.awaits_secret() {
                PaneStatus::Failed("单跳仅支持两节点无口令私钥，请重新选择。".into())
            } else {
                next
            };
            changed |= self.state != next;
            self.state = next;
        }
        if let Some(frame) = frame {
            self.frame = frame;
            changed = true;
        }
        if self.state.can_reconnect() || self.state.awaits_secret() {
            self.connection = None;
        }
        changed
    }
}

impl Drop for PaneSession {
    fn drop(&mut self) {
        if (self.is_telnet()
            || self.is_saved_advanced()
            || self.is_saved_x11()
            || self.is_reviewed_local()
            || self.is_reviewed_serial())
            && let Some(connection) = self.connection.as_mut()
        {
            connection.cancel();
        }
        if let Some(batch) = &self.batch {
            batch.cancel_pending();
        }
    }
}

fn blank(size: Viewport) -> Arc<Frame> {
    Arc::new(Terminal::new(size).frame())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Fingerprint;

    fn inert_reviewed_local_fixture(
        root: &std::path::Path,
    ) -> crate::local_profiles::ReviewedShell {
        let name = if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        };
        let executable = root.join(name);
        if !executable.exists() {
            std::fs::write(&executable, b"synthetic file; never execute").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
                    .unwrap();
            }
        }
        crate::local_profiles::ShellReview::custom(&executable, vec![], root)
            .unwrap()
            .confirm()
    }

    #[test]
    fn parked_reviewed_local_never_polls_or_reconnects_and_wrong_nonce_is_inert() {
        let tmp = tempfile::tempdir().unwrap();
        let size = Viewport::new(80, 24);
        let mut a = PaneSession::new_parked_reviewed_local();
        let mut b = PaneSession::new_parked_reviewed_local();
        let a_id = a.pending_reviewed_local_review().unwrap();
        let b_id = b.pending_reviewed_local_review().unwrap();
        assert_ne!(a_id, b_id);
        assert!(a.is_reviewed_local() && !a.is_ssh());
        assert!(!a.poll(None) && !a.poll(Some(size)));
        assert!(!a.reconnect());
        assert!(!a.admit_reviewed_local(
            1,
            a_id,
            Some(size),
            inert_reviewed_local_fixture(tmp.path())
        ));
        assert!(!b.admit_reviewed_local(
            0,
            a_id,
            Some(size),
            inert_reviewed_local_fixture(tmp.path())
        ));
        assert_eq!(a.pending_reviewed_local_review(), Some(a_id));
        assert_eq!(b.pending_reviewed_local_review(), Some(b_id));
        assert!(a.connection.is_none() && b.connection.is_none());
        assert!(a.list(".").is_err());
        // The matching nonce but absent real measured layout consumes the
        // attempt; a subsequent callback cannot revive it.
        assert!(!a.admit_reviewed_local(0, a_id, None, inert_reviewed_local_fixture(tmp.path())));
        assert!(matches!(a.status(), PaneStatus::Failed(_)));
        assert!(a.pending_reviewed_local_review().is_none());
        assert!(!a.admit_reviewed_local(
            0,
            a_id,
            Some(size),
            inert_reviewed_local_fixture(tmp.path())
        ));
        assert!(!a.poll(Some(size)) && !a.reconnect() && a.connection.is_none());
        assert!(b.disconnect());
        assert!(b.pending_reviewed_local_review().is_none());
        assert!(!b.admit_reviewed_local(
            0,
            b_id,
            Some(size),
            inert_reviewed_local_fixture(tmp.path())
        ));
        assert!(b.connection.is_none());
    }

    #[test]
    fn reviewed_local_lane_never_falls_through_to_default_even_if_waiting() {
        let mut pane = PaneSession::new_parked_reviewed_local();
        pane.state = PaneStatus::WaitingForLayout;
        assert!(pane.poll(Some(Viewport::new(80, 24))));
        assert!(matches!(pane.status(), PaneStatus::Failed(_)));
        assert!(pane.pending_reviewed_local_review().is_none());
        assert!(pane.is_reviewed_local() && !pane.reconnect());
        assert!(pane.connection.is_none());
    }

    const FIXTURE_CHILD_ARGS: [&str; 4] = [
        "--exact",
        "pane::tests::reviewed_local_fixture_child",
        "--ignored",
        "--nocapture",
    ];
    const FIXTURE_SENTINEL: &str = ".nexaterm-reviewed-pty-test-only";
    const FIXTURE_MARKER: &str = "reviewed-local-fixture-executed";
    const FIXTURE_OUTPUT: &str = "NEXATERM_REVIEWED_LOCAL_FIXTURE";
    const FIXTURE_ENV_GATE: &str = "reviewed-local-explicit-environment";
    const FIXTURE_ENV_KEY: &str = "NEXATERM_REVIEWED_LOCAL_FIXTURE_ENV";
    const FIXTURE_ENV_VALUE: &str = "  synthetic = literal  ";

    #[cfg(unix)]
    const FIXTURE_SEARCH_GATE: &str = "reviewed-local-search-fixture";
    #[cfg(unix)]
    const FIXTURE_SEARCH_RELEASE: &str = "reviewed-local-search-release";
    #[cfg(unix)]
    const FIXTURE_SEARCH_NEEDLE: &str = "REVIEWED_LOCAL_OLD_NEEDLE";
    #[cfg(unix)]
    const FIXTURE_SEARCH_TAIL: &str = "REVIEWED_LOCAL_SEARCH_READY";

    // Only launched by the parent test with exact argv and a synthetic cwd.
    // Ordinary cargo test --ignored cannot write anything via this test.
    #[test]
    #[ignore = "child-only harmless PTY fixture; no user shell or startup files"]
    fn reviewed_local_fixture_child() {
        use std::io::Write;
        if !std::env::args_os()
            .skip(1)
            .eq(FIXTURE_CHILD_ARGS.iter().map(std::ffi::OsStr::new))
        {
            return;
        }
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            std::fs::read(cwd.join(FIXTURE_SENTINEL)).unwrap(),
            b"synthetic fixture"
        );
        if cwd.join(FIXTURE_ENV_GATE).exists() {
            assert_eq!(
                std::env::var_os(FIXTURE_ENV_KEY).as_deref(),
                Some(std::ffi::OsStr::new(FIXTURE_ENV_VALUE))
            );
        }
        let mut marker = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(cwd.join(FIXTURE_MARKER))
            .unwrap();
        marker.write_all(b"exact argv and cwd").unwrap();
        // Test-only direct stty configures just this synthetic slave PTY,
        // not any user's terminal or shell. Noncanonical VMIN=VTIME=0 makes
        // the final read detect arbitrary unexpected wire bytes, not only
        // complete newline-terminated input.
        #[cfg(unix)]
        if cwd.join(FIXTURE_SEARCH_GATE).exists() {
            use std::io::Read;
            assert!(
                std::process::Command::new("/bin/stty")
                    .args(["-icanon", "-echo", "min", "0", "time", "0"])
                    .status()
                    .unwrap()
                    .success()
            );
            // Read the actual synthetic slave PTY geometry without a new
            // dependency or a shell. The query is read-only.
            let read_winsize = || {
                let output = std::process::Command::new("/bin/stty")
                    .arg("size")
                    .stdin(std::process::Stdio::inherit())
                    .output()
                    .unwrap();
                assert!(output.status.success());
                let values = std::str::from_utf8(&output.stdout)
                    .unwrap()
                    .split_whitespace()
                    .map(|v| v.parse::<u16>().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(values.len(), 2);
                (values[1], values[0])
            };
            let initial_geometry = read_winsize();
            assert_eq!(initial_geometry, (44, 6));
            println!("\n{FIXTURE_SEARCH_NEEDLE}");
            for i in 0..40 {
                println!("synthetic scrollback {i:02}");
            }
            println!("{FIXTURE_SEARCH_TAIL}");
            std::io::stdout().flush().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !cwd.join(FIXTURE_SEARCH_RELEASE).exists() {
                assert!(
                    Instant::now() < deadline,
                    "search fixture release timed out"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(
                read_winsize(),
                initial_geometry,
                "local display/search changed actual PTY size"
            );
            let mut unexpected = [0; 64];
            assert_eq!(
                std::io::stdin().read(&mut unexpected).unwrap(),
                0,
                "local search wrote unexpected PTY input"
            );
        }
        println!("\n{FIXTURE_OUTPUT}");
    }

    fn wait_reviewed_local_terminal(pane: &mut PaneSession, size: Viewport) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            pane.poll(Some(size));
            if pane.status().can_reconnect() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("reviewed local PTY fixture timed out: {:?}", pane.status());
    }

    #[test]
    #[ignore = "explicit PTY/ConPTY-capable host test; executes only the synthetic Rust unit-test child"]
    fn reviewed_local_pty_exact_fixture_argv_cwd_exit_no_replay() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join(FIXTURE_SENTINEL), b"synthetic fixture").unwrap();
        std::fs::write(root.join(FIXTURE_ENV_GATE), b"explicit environment").unwrap();
        let executable = std::env::current_exe().unwrap();
        let review = crate::local_profiles::ShellReview::custom(
            &executable,
            FIXTURE_CHILD_ARGS.iter().map(|s| (*s).into()).collect(),
            root,
        )
        .unwrap()
        .with_environment(
            crate::local_profiles::EnvironmentOverrides::new(vec![(
                FIXTURE_ENV_KEY.into(),
                FIXTURE_ENV_VALUE.into(),
            )])
            .unwrap(),
        );
        let size = Viewport::new(80, 24);
        let mut pane = PaneSession::new_parked_reviewed_local();
        let nonce = pane.pending_reviewed_local_review().unwrap();
        assert!(!pane.poll(Some(size)));
        assert!(!root.join(FIXTURE_MARKER).exists());
        assert!(pane.admit_reviewed_local(0, nonce, Some(size), review.confirm()));
        assert_eq!(pane.generation(), 1);
        assert!(pane.pending_reviewed_local_review().is_none());
        wait_reviewed_local_terminal(&mut pane, size);
        assert_eq!(pane.status(), &PaneStatus::Closed(Some(0)));
        assert_eq!(
            std::fs::read(root.join(FIXTURE_MARKER)).unwrap(),
            b"exact argv and cwd"
        );
        assert!(pane.frame().rows.iter().any(|row| {
            row.iter()
                .map(|run| run.text.as_str())
                .collect::<String>()
                .contains(FIXTURE_OUTPUT)
        }));
        assert!(!pane.reconnect());
        assert!(!pane.poll(Some(size)));
        assert!(pane.list(".").is_err());
        assert!(!pane.is_ssh());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "explicit Unix PTY-capable host test; synthetic Rust child checks zero input bytes after local search"]
    fn reviewed_local_pty_search_navigates_scrollback_without_wire_input() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join(FIXTURE_SENTINEL), b"synthetic fixture").unwrap();
        std::fs::write(root.join(FIXTURE_SEARCH_GATE), b"search").unwrap();
        let review = crate::local_profiles::ShellReview::custom(
            &std::env::current_exe().unwrap(),
            FIXTURE_CHILD_ARGS.iter().map(|s| (*s).into()).collect(),
            root,
        )
        .unwrap();
        let size = Viewport::new(44, 6);
        let mut pane = PaneSession::new_parked_reviewed_local();
        let nonce = pane.pending_reviewed_local_review().unwrap();
        assert!(pane.admit_reviewed_local(0, nonce, Some(size), review.confirm()));
        let has = |pane: &PaneSession, text: &str| {
            pane.frame().rows.iter().any(|row| {
                row.iter()
                    .map(|run| run.text.as_str())
                    .collect::<String>()
                    .contains(text)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            pane.poll(Some(size));
            if pane.status() == &PaneStatus::Connected && has(&pane, FIXTURE_SEARCH_TAIL) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "search child did not produce fixture output"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!has(&pane, FIXTURE_SEARCH_NEEDLE));
        assert_eq!(pane.frame().display_offset, 0);
        let generation = pane.generation();
        let query =
            terminal_runtime::search::SearchQuery::new(FIXTURE_SEARCH_NEEDLE, true).unwrap();
        // The child flushes its last marker then waits behind the explicit
        // release file. Wait for its final split PTY bytes/frame to settle,
        // not merely for the first frame showing the marker.
        let mut stamp = pane.frame().grid_stamp().unwrap();
        let mut settled_since = Instant::now();
        loop {
            pane.poll(Some(size));
            let current = pane.frame().grid_stamp().unwrap();
            if current != stamp {
                stamp = current;
                settled_since = Instant::now();
            }
            if settled_since.elapsed() >= Duration::from_millis(30) {
                break;
            }
            assert!(Instant::now() < deadline, "search fixture did not settle");
            std::thread::sleep(Duration::from_millis(5));
        }
        use terminal_runtime::search::{Completeness, PartialReason};
        // A loaded test host can exhaust the explicit cooperative wall-time
        // budget even on a tiny fixture. Verify a COMPLETE plan on the same
        // stable grid; do not accept a partial/zero result or relax the
        // production scan limit. Retry only the time-budget outcome.
        let plan = loop {
            assert_eq!(pane.frame().grid_stamp(), Some(stamp));
            let mut search = pane
                .request_search(generation, stamp, query.clone())
                .unwrap();
            let result = loop {
                pane.poll(Some(size));
                if let Some(result) = search.poll() {
                    break result.unwrap();
                }
                assert!(Instant::now() < deadline, "search result timed out");
                std::thread::sleep(Duration::from_millis(5));
            };
            match result.completeness() {
                Completeness::Complete => break result,
                Completeness::Partial(PartialReason::Time) => {
                    assert!(
                        Instant::now() < deadline,
                        "complete search fixture timed out"
                    );
                }
                other => panic!("tiny search fixture unexpectedly incomplete: {other:?}"),
            }
        };
        assert_eq!(plan.count(), 1);
        assert!(pane.live_display_ready(generation));
        assert!(!pane.live_display_ready(generation + 1));
        let before = pane.snapshot();
        let visual = crate::live_display::fixture_visual(&before);
        let mut display = pane
            .request_live_display(generation, before.display_revision, visual)
            .unwrap();
        let receipt = loop {
            pane.poll(Some(size));
            if let Some(result) = display.poll() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "local visual result timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(receipt.generation, generation);
        assert_eq!(receipt.revision, before.display_revision + 1);
        assert_eq!(receipt.visual, visual);
        while pane.frame().display_revision != receipt.revision {
            pane.poll(Some(size));
            assert!(Instant::now() < deadline, "local visual frame timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        crate::live_display::assert_fixture_visual(&before, pane.frame(), visual);
        // Same-grid display did not invalidate the old opaque search plan.
        let mut navigation = pane.request_search_navigation(generation, plan, 0).unwrap();
        let receipt = loop {
            pane.poll(Some(size));
            if let Some(result) = navigation.poll() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "search navigation timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(receipt.display_offset > 0);
        loop {
            pane.poll(Some(size));
            if pane.frame().display_offset > 0 && has(&pane, FIXTURE_SEARCH_NEEDLE) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "navigated frame did not contain old needle"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let stamp = pane.frame().grid_stamp().unwrap();
        let offset = pane.frame().display_offset;
        let mut select_all = pane.request_select_all(generation, stamp).unwrap();
        let selected = loop {
            pane.poll(Some(size));
            if let Some(result) = select_all.poll() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "select-all result timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            selected.completeness(),
            terminal_runtime::CopyCompleteness::Complete
        );
        assert_eq!(selected.stamp(), stamp);
        assert!(selected.as_str().contains(FIXTURE_SEARCH_NEEDLE));
        assert!(selected.as_str().contains(FIXTURE_SEARCH_TAIL));
        assert_eq!(pane.frame().display_offset, offset);
        let mut verify = pane.request_verify_copy(generation, &selected).unwrap();
        let receipt = loop {
            pane.poll(Some(size));
            if let Some(result) = verify.poll() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "copy verification timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(receipt.stamp(), stamp);
        // No Input request was made. The child checks its noncanonical
        // stdin for zero bytes before exiting; an accidental write fails it.
        std::fs::write(root.join(FIXTURE_SEARCH_RELEASE), b"release").unwrap();
        wait_reviewed_local_terminal(&mut pane, size);
        assert_eq!(pane.status(), &PaneStatus::Closed(Some(0)));
        assert!(!pane.live_display_ready(generation));
        assert!(!pane.reconnect());
    }

    #[test]
    #[ignore = "explicit PTY/ConPTY-capable host test; stale synthetic files must not start any program"]
    fn reviewed_local_pty_stale_executable_and_cwd_fail_without_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let first = inert_reviewed_local_fixture(root);
        let name = if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        };
        std::fs::rename(root.join(name), root.join("retired")).unwrap();
        let _ = inert_reviewed_local_fixture(root);
        let size = Viewport::new(80, 24);
        let mut pane = PaneSession::new_parked_reviewed_local();
        let nonce = pane.pending_reviewed_local_review().unwrap();
        assert!(pane.admit_reviewed_local(0, nonce, Some(size), first));
        wait_reviewed_local_terminal(&mut pane, size);
        assert!(
            matches!(pane.status(), PaneStatus::Failed(reason) if reason.contains("审阅后的本地程序或工作目录已变化"))
        );
        assert!(!pane.reconnect() && !pane.poll(Some(size)));

        let cwd = root.join("cwd");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join(FIXTURE_SENTINEL), b"synthetic fixture").unwrap();
        let executable = std::env::current_exe().unwrap();
        let review = crate::local_profiles::ShellReview::custom(
            &executable,
            FIXTURE_CHILD_ARGS.iter().map(|s| (*s).into()).collect(),
            &cwd,
        )
        .unwrap();
        let retired = root.join("old-cwd");
        std::fs::rename(&cwd, &retired).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(cwd.join(FIXTURE_SENTINEL), b"synthetic fixture").unwrap();
        let mut pane = PaneSession::new_parked_reviewed_local();
        let nonce = pane.pending_reviewed_local_review().unwrap();
        assert!(pane.admit_reviewed_local(0, nonce, Some(size), review.confirm()));
        wait_reviewed_local_terminal(&mut pane, size);
        assert!(
            matches!(pane.status(), PaneStatus::Failed(reason) if reason.contains("审阅后的本地程序或工作目录已变化"))
        );
        assert!(!cwd.join(FIXTURE_MARKER).exists());
        assert!(!retired.join(FIXTURE_MARKER).exists());
        assert!(!pane.reconnect() && !pane.poll(Some(size)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn saved_x11_route_cannot_reconnect_or_fall_through_without_ticket() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store =
            crate::profiles::ProfileStore::at(tmp.path().join("profiles.json")).unwrap();
        store
            .insert(crate::profiles::Profile {
                label: "fixture".into(),
                address: "never-used.invalid:22".into(),
                user: "fixture".into(),
                auth: crate::profiles::ProfileAuth::PrivateKey,
                identity: Some(tmp.path().join("unused-key")),
                host_key: Fingerprint::Sha256([7; 32]).to_string(),
                proxy: None,
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        let target = store.get_record("fixture").unwrap().clone();
        let mut pane = PaneSession::with_target(None);
        pane.saved_x11 = Some(Box::new(SavedX11Pane {
            target,
            attempt: None,
        }));
        pane.state = PaneStatus::Closed(None);
        assert!(pane.is_saved_x11() && pane.is_ssh());
        assert!(!pane.may_reconnect() && !pane.reconnect());
        assert!(!pane.admit_saved_x11(0, &store, Some(Viewport::new(25, 80))));
        assert!(!pane.pending_saved_x11());
        assert!(pane.connection.is_none());
        assert_eq!(
            pane.ssh_endpoint(),
            Some(("fixture", "never-used.invalid:22"))
        );
        assert!(matches!(
            pane.reviewed_ssh_input(
                0,
                crate::multi_exec::CommandText::new("echo fixture", true).unwrap()
            ),
            Err(crate::reviewed_input::Admission::Unsupported)
        ));
        pane.state = PaneStatus::WaitingForLayout;
        assert!(pane.poll(Some(Viewport::new(25, 80))));
        assert!(matches!(pane.state, PaneStatus::Failed(_)));
        assert!(pane.connection.is_none());
    }

    #[test]
    fn default_local_identity_does_not_reclassify_other_launches() {
        use crate::telnet_protocol::{BackspaceMode, EnterMode};
        let default = PaneSession::new_local();
        assert!(default.is_default_local());
        assert!(!PaneSession::new_parked_reviewed_local().is_default_local());
        assert!(
            !PaneSession::new_serial(crate::serial::SerialConfig::default()).is_default_local()
        );
        let config =
            crate::telnet::Config::new("127.0.0.1", 2323, EnterMode::CrLf, BackspaceMode::CtrlH)
                .unwrap();
        assert!(!PaneSession::new_parked_telnet(config).is_default_local());
        let target = Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::Password,
            host_key: Fingerprint::Sha256([0; 32]),
            proxy: None,
        };
        assert!(!PaneSession::new(target.clone()).is_default_local());
        assert!(!PaneSession::new_parked_ssh(target).is_default_local());
        #[cfg(unix)]
        {
            let mut fixture = PaneSession::new_local();
            fixture.local_program =
                crate::local::LocalProgram::Fixture(portable_pty::CommandBuilder::new("/bin/sh"));
            assert!(!fixture.is_default_local());
        }
    }
    #[test]
    fn reviewed_ssh_write_refuses_inert_local_proxy_and_restore_paths() {
        use crate::multi_exec::CommandText;
        use crate::reviewed_input::Admission;
        let command = || CommandText::new("echo fixture", true).unwrap();
        let target = Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::Password,
            host_key: Fingerprint::Sha256([0; 32]),
            proxy: None,
        };
        let direct = PaneSession::new(target.clone());
        assert!(matches!(
            direct.reviewed_ssh_input(direct.generation(), command()),
            Err(Admission::NotConnected)
        ));
        let restored = PaneSession::new_parked_ssh(target.clone());
        assert!(matches!(
            restored.reviewed_ssh_input(restored.generation(), command()),
            Err(Admission::Unsupported)
        ));
        let mut proxy = target;
        proxy.proxy = Some(crate::proxy::ProxyRoute {
            kind: crate::proxy::ProxyKind::Socks5,
            address: "127.0.0.1:1080".into(),
            auth_mode: crate::proxy::ProxyAuthMode::NoAuth,
        });
        let routed = PaneSession::new(proxy);
        assert!(matches!(
            routed.reviewed_ssh_input(routed.generation(), command()),
            Err(Admission::Unsupported)
        ));
        let local = PaneSession::new_local();
        assert!(matches!(
            local.reviewed_ssh_input(local.generation(), command()),
            Err(Admission::Unsupported)
        ));
    }

    #[tokio::test]
    async fn reviewed_input_owner_drop_retires_pending_before_worker_claim() {
        use crate::{macro_protocol::WriteOutcome, multi_exec::CommandText};
        use tokio::sync::{mpsc, oneshot, watch};
        let mut pane = PaneSession::new(Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::Password,
            host_key: Fingerprint::Sha256([0; 32]),
            proxy: None,
        });
        let (input, _keys) = mpsc::channel(64);
        let (history, _history_rx) = mpsc::channel(1);
        let (files, _requests) = crate::sftp::pair();
        let (sizes, _sizes_rx) = watch::channel(Viewport::new(40, 12));
        let (_frame_tx, frames) = watch::channel(None);
        let (_status_tx, status) = watch::channel(Status::Connected);
        let (_notice_tx, notices) = watch::channel(None);
        let (_cwd_tx, cwd) = watch::channel(crate::RemoteDirectories::default());
        let (cancel, _cancelled) = oneshot::channel();
        let (client, mut worker) = crate::reviewed_input::pair();
        let ready = Arc::new(std::sync::OnceLock::new());
        ready.set(Instant::now()).unwrap();
        pane.state = PaneStatus::Connected;
        pane.connection = Some(Connection {
            history,
            input,
            files: Some(files),
            exec: None,
            reviewed_input: Some(client),
            display_requests: None,
            geometry_barrier: Default::default(),
            sizes,
            frames,
            status,
            shell_ready: Some(ready),
            notices,
            cwd,
            cancel: Some(cancel),
            require_connected_input: false,
            x11_revocation: None,
            output_log: Default::default(),
        });
        let mut task = pane
            .reviewed_ssh_input(0, CommandText::new("echo fixture", true).unwrap())
            .ok()
            .unwrap();
        drop(pane);
        let mut job = worker.recv().await.unwrap();
        assert!(job.claim().is_none());
        drop(job);
        assert_eq!(task.poll().unwrap().outcome, WriteOutcome::NotAdmitted);
    }

    #[test]
    fn explicit_command_actual_bounded_queue_reports_full_and_closed_without_stopping() {
        use crate::multi_exec::{CommandText, QueueReceipt};
        use tokio::sync::{mpsc, oneshot, watch};

        let mut pane = PaneSession::new(Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::PrivateKey("never-opened".into()),
            host_key: Fingerprint::Sha256([0; 32]),
            proxy: None,
        });
        let (input, mut keys) = mpsc::channel(64);
        let (history, _history_rx) = mpsc::channel(1);
        let (files, _requests) = crate::sftp::pair();
        let (sizes, _sizes_rx) = watch::channel(Viewport::new(40, 12));
        let (_frame_tx, frames) = watch::channel(None);
        let (status_tx, status) = watch::channel(Status::Connected);
        let (_notice_tx, notices) = watch::channel(None);
        let (_cwd_tx, cwd) = watch::channel(crate::RemoteDirectories::default());
        let (cancel, mut cancelled) = oneshot::channel();
        pane.state = PaneStatus::Connected;
        pane.generation = 4;
        pane.connection = Some(Connection {
            history,
            input,
            files: Some(files),
            exec: None,
            reviewed_input: None,
            display_requests: None,
            geometry_barrier: Default::default(),
            sizes,
            frames,
            status,
            shell_ready: None,
            notices,
            cwd,
            cancel: Some(cancel),
            require_connected_input: false,
            x11_revocation: None,
            output_log: Default::default(),
        });
        let command = CommandText::new("echo 雪", true).unwrap();
        assert_eq!(pane.queue_ssh_command(3, &command), QueueReceipt::Stale);
        assert!(keys.try_recv().is_err());
        for _ in 0..64 {
            assert_eq!(pane.queue_ssh_command(4, &command), QueueReceipt::Queued);
        }
        assert_eq!(pane.queue_ssh_command(4, &command), QueueReceipt::Full);
        assert_eq!(pane.status(), &PaneStatus::Connected);
        assert!(cancelled.try_recv().is_err());
        for _ in 0..64 {
            assert_eq!(
                keys.try_recv().unwrap(),
                Input::Bytes("echo 雪\r".as_bytes().to_vec())
            );
        }
        assert!(keys.try_recv().is_err());
        // Neither worker status retirement nor a closed actual receiver is queued.
        status_tx.send_replace(Status::Closed(None));
        assert_eq!(pane.queue_ssh_command(4, &command), QueueReceipt::Closed);
        assert!(keys.try_recv().is_err());
        status_tx.send_replace(Status::Connected);
        drop(keys);
        assert_eq!(pane.queue_ssh_command(4, &command), QueueReceipt::Closed);
        assert!(cancelled.try_recv().is_err());
        assert_eq!(
            PaneSession::new_local().queue_ssh_command(0, &command),
            QueueReceipt::NotConnected
        );
    }

    fn serial_review_fixture_config() -> crate::serial::SerialConfig {
        crate::serial::SerialConfig {
            port: if cfg!(windows) {
                "COM42"
            } else {
                "/dev/ttyNexaSynthetic42"
            }
            .into(),
            baud_rate: 115200,
            backspace: crate::serial::SerialBackspace::Backspace,
            ..Default::default()
        }
    }

    #[test]
    fn reviewed_serial_exact_owner_nonce_config_and_layout_no_auto_open() {
        let config = serial_review_fixture_config();
        let size = Viewport::new(24, 10);
        let mut invalid = config.clone();
        invalid.baud_rate = 0;
        assert!(PaneSession::new_parked_reviewed_serial(invalid).is_err());
        let mut a = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        let mut b = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        let a_id = a.pending_reviewed_serial_review().unwrap();
        let b_id = b.pending_reviewed_serial_review().unwrap();
        assert_ne!(a_id, b_id);
        assert!(a.is_serial() && a.is_reviewed_serial() && !a.is_ssh() && !a.is_default_local());
        assert_eq!(a.reviewed_serial_config(), Some(&config));
        assert!(!a.poll(Some(size)) && !a.reconnect() && a.connection.is_none());
        let no_start = |_, _| panic!("stale reviewed serial must not invoke opener");
        assert!(!a.admit_reviewed_serial_with(0, b_id, Some(size), &config, true, no_start));
        assert!(!a.admit_reviewed_serial_with(1, a_id, Some(size), &config, true, no_start));
        assert_eq!(a.pending_reviewed_serial_review(), Some(a_id));
        let mut changed = config.clone();
        changed.baud_rate = 9600;
        assert!(!a.admit_reviewed_serial_with(0, a_id, Some(size), &changed, true, no_start));
        assert!(a.pending_reviewed_serial_review().is_none());
        assert!(!a.admit_reviewed_serial_with(0, a_id, Some(size), &config, true, no_start));
        assert!(!a.poll(Some(size)) && !a.reconnect() && a.connection.is_none());
        assert!(b.disconnect());
        assert!(!b.admit_reviewed_serial_with(0, b_id, Some(size), &config, true, no_start));
        assert!(!b.poll(Some(size)) && !b.reconnect());
        let mut c = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        let nonce = c.pending_reviewed_serial_review().unwrap();
        assert!(!c.admit_reviewed_serial_with(0, nonce, None, &config, true, no_start));
        assert!(!c.poll(Some(size)) && !c.reconnect());
        let mut d = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        let nonce = d.pending_reviewed_serial_review().unwrap();
        assert!(!d.admit_reviewed_serial_with(0, nonce, Some(size), &config, false, no_start));
        assert!(!d.poll(Some(size)) && !d.reconnect());
        let mut e = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        e.state = PaneStatus::WaitingForLayout;
        assert!(e.poll(Some(size)) && e.connection.is_none());
        assert!(matches!(e.status(), PaneStatus::Failed(_)));
        assert!(!e.reconnect());
        let mut f = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        let nonce = f.pending_reviewed_serial_review().unwrap();
        assert!(
            !f.admit_reviewed_serial_with(0, nonce, Some(size), &config, true, |_, _| Err(
                std::io::Error::other("fixture start failure")
            ))
        );
        assert!(matches!(f.status(), PaneStatus::Failed(_)));
        assert!(!f.admit_reviewed_serial_with(0, nonce, Some(size), &config, true, no_start));
        assert!(!f.poll(Some(size)) && !f.reconnect());
    }

    #[test]
    fn reviewed_serial_admission_exact_one_fake_worker_and_close_no_replay() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let config = serial_review_fixture_config();
        let size = Viewport::new(24, 10);
        let mut pane = PaneSession::new_parked_reviewed_serial(config.clone()).unwrap();
        let nonce = pane.pending_reviewed_serial_review().unwrap();
        let count = AtomicUsize::new(0);
        let (wire_tx, wire_rx) = std::sync::mpsc::channel();
        assert!(pane.admit_reviewed_serial_with(
            0,
            nonce,
            Some(size),
            &config,
            true,
            |measured, exact| {
                assert_eq!(measured, size);
                assert_eq!(exact, config);
                count.fetch_add(1, Ordering::SeqCst);
                Connection::start_serial_synthetic_fixture(measured, exact, wire_tx)
            }
        ));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(pane.generation(), 1);
        assert!(pane.pending_reviewed_serial_review().is_none());
        let no_start = |_, _| panic!("consumed review must not replay");
        assert!(!pane.admit_reviewed_serial_with(1, nonce, Some(size), &config, true, no_start));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            pane.poll(Some(size));
            if pane.status() == &PaneStatus::Connected
                && pane.frame().rows.iter().any(|row| {
                    row.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains("serial-reviewed")
                })
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "synthetic serial receive timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(wire_rx.try_recv().is_err(), "received DSR must never write");
        assert!(pane.input(Input::Bytes(vec![0x7f])));
        assert_eq!(
            wire_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            vec![0x08]
        );
        assert!(pane.disconnect());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pane.status().can_reconnect() {
            pane.poll(Some(size));
            assert!(
                Instant::now() < deadline,
                "synthetic serial close timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(pane.connection.is_none());
        assert!(!pane.reconnect() && !pane.poll(Some(size)));
        assert!(!pane.admit_reviewed_serial_with(1, nonce, Some(size), &config, true, no_start));
    }

    #[test]
    fn closed_serial_pane_requires_explicit_new_port_selection() {
        let mut pane = PaneSession::new_serial(crate::serial::SerialConfig::default());
        assert!(pane.is_serial());
        assert!(!pane.is_ssh());
        assert!(pane.disconnect());
        assert_eq!(pane.status(), &PaneStatus::Closed(None));
        assert!(!pane.may_reconnect());
        assert!(!pane.reconnect());
        assert!(!pane.poll(Some(Viewport::new(24, 10))));
        assert!(pane.connection.is_none());
    }

    #[test]
    fn expired_phrase_waiting_for_layout_is_dropped_without_starting_ssh() {
        let mut pane = PaneSession::new(Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::PrivateKey("never-opened".into()),
            host_key: Fingerprint::Sha256([0; 32]),
            proxy: None,
        });
        pane.secret = Some((
            Instant::now(),
            AttemptInputs::new().with_passphrase(KeyPassphrase::new("synthetic".into()).unwrap()),
            PaneStatus::PassphraseRequired,
        ));
        assert!(pane.poll(None));
        assert!(pane.secret.is_none());
        assert!(pane.connection.is_none());
        assert_eq!(pane.status(), &PaneStatus::PassphraseRequired);
    }

    #[test]
    fn ephemeral_advanced_proxy_parked_phase_and_cas_never_open_worker() {
        use crate::{
            profiles::{Profile, ProfileAuth, ProfileStore},
            proxy::{ProxyAuthMode, ProxyCredential, ProxyKind, ProxyRoute},
            ssh_advanced::AdvancedOptions,
            terminal_encoding::TerminalEncoding,
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut store = ProfileStore::at(path.clone()).unwrap();
        let options = AdvancedOptions::new(30_000, 45_000, 20_000, TerminalEncoding::Utf8).unwrap();
        let id = store
            .insert_with_id(Profile {
                label: "fixture".into(),
                address: "127.0.0.1:1".into(),
                user: "fixture".into(),
                auth: ProfileAuth::Password,
                identity: None,
                host_key: Fingerprint::Sha256([0; 32]).to_string(),
                proxy: Some(Box::new(ProxyRoute {
                    kind: ProxyKind::Socks5,
                    address: "127.0.0.1:2".into(),
                    auth_mode: ProxyAuthMode::UserPassword,
                })),
                jump_profile_id: None,
                vault_password_ref: None,
                advanced: None,
                initial_dir: None,
            })
            .unwrap();
        let row = store.get_by_id(&id).unwrap().clone();
        let v5 = std::fs::read(&path).unwrap();
        assert!(!store.ephemeral_advanced_proxy_available(&row));
        assert!(store.begin_ephemeral_advanced_proxy(&row).is_err());
        assert!(
            store
                .review_ephemeral_advanced_proxy(&row, options)
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), v5);
        let upgrade = store.review_portable_upgrade().unwrap();
        store.enable_reviewed_portable_metadata(upgrade).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(store.ephemeral_advanced_proxy_available(&row));
        assert!(store.review_saved_advanced(&row).is_err());
        let mut illegal = row.profile.clone();
        illegal.advanced = Some(Box::new(options));
        assert!(illegal.validate().is_err());
        assert!(store.save_with_advanced_options(&row, illegal).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let reviewed = store
            .review_ephemeral_advanced_proxy(&row, options)
            .unwrap();
        assert!(reviewed.is_ephemeral_proxy());
        assert!(
            store
                .verify_ephemeral_advanced_proxy_review(&reviewed)
                .is_ok()
        );
        let mut pane = PaneSession::new_parked_saved_advanced(reviewed);
        assert!(pane.is_ephemeral_advanced_proxy());
        assert!(pane.ephemeral_proxy_catalog_current(&store));
        assert!(pane.fresh_ephemeral_proxy_review(&store).is_some());
        let review_id = pane.saved_advanced_review_id().unwrap();
        let size = Viewport::new(80, 24);
        assert!(pane.requires_proxy_credential());
        assert!(!pane.poll(Some(size)));
        assert!(pane.admit_saved_advanced(0, review_id, &store, Some(size)));
        assert_eq!(pane.generation(), 1);
        assert_eq!(pane.saved_advanced_options(), Some(options));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(pane.status(), &PaneStatus::ProxyCredentialRequired);
        assert!(pane.connection.is_none() && pane.secret.is_none());
        assert!(!pane.poll(Some(size)) && !pane.reconnect());
        // Closing this one-shot holder never authorizes a fresh attempt,
        // even when the same saved row/options can still be reviewed.
        let mut closed = PaneSession::new_parked_saved_advanced(
            store
                .review_ephemeral_advanced_proxy(&row, options)
                .unwrap(),
        );
        let closed_id = closed.saved_advanced_review_id().unwrap();
        assert!(closed.cancel_pending_saved_advanced());
        assert!(
            !closed.reconnect_saved_advanced(
                closed.generation(),
                closed_id,
                &store,
                store
                    .review_ephemeral_advanced_proxy(&row, options)
                    .unwrap(),
                Some(size),
            )
        );
        assert!(closed.connection.is_none());
        let proxy = || ProxyCredential::new("fixture".into(), "synthetic".into()).unwrap();
        let mut retired = PaneSession::new_parked_saved_advanced(
            store
                .review_ephemeral_advanced_proxy(&row, options)
                .unwrap(),
        );
        let retired_id = retired.saved_advanced_review_id().unwrap();
        assert!(retired.admit_saved_advanced(0, retired_id, &store, Some(size)));
        assert!(retired.disconnect());
        assert!(!retired.retry_saved_advanced(
            1,
            retired_id,
            &store,
            retired.fresh_ephemeral_proxy_review(&store).unwrap(),
            Some(size),
            AttemptInputs::new().with_proxy(proxy()),
        ));
        assert!(retired.connection.is_none() && retired.secret.is_none());
        // Real PaneSession guarded admission: stale owner/epoch must
        // consume no worker and issue an exact not-dispatched receipt.
        use crate::ephemeral_proxy_transfer::{EphemeralProxyTransfer, TransferPhase};
        let mut stale_owner = PaneSession::new_parked_saved_advanced(
            store
                .review_ephemeral_advanced_proxy(&row, options)
                .unwrap(),
        );
        let owner_id = stale_owner.saved_advanced_review_id().unwrap();
        assert!(stale_owner.admit_saved_advanced(0, owner_id, &store, Some(size)));
        assert!(!stale_owner.retry_saved_advanced(
            1,
            owner_id,
            &store,
            stale_owner.fresh_ephemeral_proxy_review(&store).unwrap(),
            Some(size),
            AttemptInputs::new().with_proxy(proxy()),
        ));
        assert!(!stale_owner.retry_guarded_ephemeral_advanced_proxy(
            1,
            owner_id,
            &store,
            stale_owner.fresh_ephemeral_proxy_review(&store).unwrap(),
            Some(size),
            AttemptInputs::new().with_proxy(proxy()),
            EphemeralProxyTransfer::new(|| false),
        ));
        let receipt = stale_owner.ephemeral_proxy_transfer_receipt().unwrap();
        assert!(receipt.revoked);
        assert_eq!(receipt.phase, TransferPhase::NotDispatched);
        assert!(stale_owner.connection.is_none() && stale_owner.secret.is_none());
        let password = || SshPassword::new("synthetic".into()).unwrap();
        let review = || {
            store
                .review_ephemeral_advanced_proxy(&row, options)
                .unwrap()
        };
        assert!(!pane.retry_saved_advanced(
            0,
            review_id,
            &store,
            review(),
            Some(size),
            AttemptInputs::new().with_proxy(proxy())
        ));
        assert!(
            !pane.retry_saved_advanced(
                1,
                review_id,
                &store,
                review(),
                Some(size),
                AttemptInputs::new()
                    .with_proxy(proxy())
                    .with_password(password())
            )
        );
        assert!(!pane.retry_saved_advanced(
            1,
            review_id,
            &store,
            review(),
            None,
            AttemptInputs::new().with_proxy(proxy())
        ));
        // The later pin-proven SSH phase needs fresh credentials for both
        // roles; this tests the pure matcher (no transport is launched).
        let later = PaneStatus::PasswordRequired;
        assert!(!saved_advanced_inputs_match_prompt(
            &later,
            &row.profile,
            &AttemptInputs::new().with_password(password())
        ));
        assert!(!saved_advanced_inputs_match_prompt(
            &later,
            &row.profile,
            &AttemptInputs::new().with_proxy(proxy())
        ));
        assert!(saved_advanced_inputs_match_prompt(
            &later,
            &row.profile,
            &AttemptInputs::new()
                .with_proxy(proxy())
                .with_password(password())
        ));
        let alternate =
            AdvancedOptions::new(31_000, 45_000, 20_000, TerminalEncoding::Utf8).unwrap();
        let wrong_options = store
            .review_ephemeral_advanced_proxy(&row, alternate)
            .unwrap();
        let mut wrong_pane = PaneSession::new_parked_saved_advanced(review());
        let wrong_id = wrong_pane.saved_advanced_review_id().unwrap();
        assert!(wrong_pane.admit_saved_advanced(0, wrong_id, &store, Some(size)));
        assert!(!wrong_pane.retry_saved_advanced(
            1,
            wrong_id,
            &store,
            wrong_options,
            Some(size),
            AttemptInputs::new().with_proxy(proxy())
        ));
        assert!(wrong_pane.connection.is_none());
        assert_eq!(wrong_pane.generation(), 1);
        // First, test an edit/revert while the editable draft is open.
        let draft = store.begin_ephemeral_advanced_proxy(&row).unwrap();
        let stale = review();
        let mut changed = row.profile.clone();
        changed.label = "renamed".into();
        store.save(&row, changed).unwrap();
        // Even valid one-time credentials cannot launch a stale saved row.
        assert!(!pane.retry_saved_advanced(
            1,
            review_id,
            &store,
            stale,
            Some(size),
            AttemptInputs::new().with_proxy(proxy())
        ));
        assert!(pane.connection.is_none() && pane.secret.is_none());
        assert_eq!(pane.generation(), 1);
        let changed_row = store.get_by_id(&id).unwrap().clone();
        store.save(&changed_row, row.profile.clone()).unwrap();
        assert!(store.get_by_id(&id) == Some(&row));
        assert!(
            store
                .confirm_ephemeral_advanced_proxy(draft, options)
                .is_err()
        );
        // A freshly reviewed row after ABA still cannot resurrect the
        // original holder. Use a separate original holder in waiting state.
        let fresh_before_edit = store
            .review_ephemeral_advanced_proxy(&row, options)
            .unwrap();
        let mut original = PaneSession::new_parked_saved_advanced(fresh_before_edit);
        let original_id = original.saved_advanced_review_id().unwrap();
        assert!(original.admit_saved_advanced(0, original_id, &store, Some(size)));
        let mut changed = row.profile.clone();
        changed.label = "second-rename".into();
        store.save(&row, changed).unwrap();
        let changed_row = store.get_by_id(&id).unwrap().clone();
        store.save(&changed_row, row.profile.clone()).unwrap();
        assert!(!original.ephemeral_proxy_catalog_current(&store));
        assert!(original.fresh_ephemeral_proxy_review(&store).is_none());
        let fresh_after_aba = store
            .review_ephemeral_advanced_proxy(&row, options)
            .unwrap();
        assert!(!original.retry_guarded_ephemeral_advanced_proxy(
            1,
            original_id,
            &store,
            fresh_after_aba,
            Some(size),
            AttemptInputs::new().with_proxy(proxy()),
            EphemeralProxyTransfer::new(|| true)
        ));
        assert!(original.connection.is_none() && original.secret.is_none());
        assert_eq!(original.generation(), 1);
    }

    #[test]
    fn expired_compound_proxy_inputs_restore_exact_prompt_and_never_start() {
        use crate::proxy::{ProxyAuthMode, ProxyCredential, ProxyKind, ProxyRoute};
        let mut pane = PaneSession::new(Target {
            address: "never-used.invalid:22".into(),
            user: "fixture".into(),
            auth: TargetAuth::Password,
            host_key: Fingerprint::Sha256([0; 32]),
            proxy: Some(ProxyRoute {
                kind: ProxyKind::HttpConnect,
                address: "proxy.invalid:8080".into(),
                auth_mode: ProxyAuthMode::UserPassword,
            }),
        });
        let proxy = || ProxyCredential::new("fixture".into(), "synthetic".into()).unwrap();
        pane.state = PaneStatus::ProxyCredentialRequired;
        assert!(
            pane.retry_with_inputs(pane.generation(), AttemptInputs::new().with_proxy(proxy()))
        );
        pane.secret.as_mut().unwrap().0 = Instant::now();
        assert!(pane.poll(None));
        assert_eq!(pane.status(), &PaneStatus::ProxyCredentialRequired);
        assert!(pane.secret.is_none() && pane.connection.is_none());
        pane.state = PaneStatus::PasswordRejected;
        assert!(
            pane.retry_with_inputs(
                pane.generation(),
                AttemptInputs::new()
                    .with_proxy(proxy())
                    .with_password(SshPassword::new("synthetic".into()).unwrap())
            )
        );
        pane.secret.as_mut().unwrap().0 = Instant::now();
        assert!(pane.poll(None));
        assert_eq!(pane.status(), &PaneStatus::PasswordRejected);
        assert!(pane.secret.is_none() && pane.connection.is_none());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "explicit native Unix PTY fixture; run on PTY-capable host, never uses user shell or startup files"]
    fn local_pty_receive_only_output_log_explicit_no_echo() {
        use crate::session_log::{DEFAULT_LOG_BYTES, PreparedDestination, State};
        use portable_pty::CommandBuilder;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "/bin/stty -echo -echonl opost onlcr || exit 90; printf 'BEFORE_LOCAL\\n'; IFS= read -r ignored || exit 91; printf 'DURING_LOCAL\\n'; IFS= read -r ignored || exit 92; printf 'AFTER_LOCAL\\n'; IFS= read -r ignored || exit 93; printf 'CLOSE_LOCAL\\n'"]);
        command.env_clear();
        command.env("PATH", "/usr/bin:/bin");
        command.env("HOME", &root);
        command.env("TERM", "xterm-256color");
        command.cwd(&root);
        let mut pane = PaneSession::new_local();
        pane.local_program = crate::local::LocalProgram::Fixture(command);
        assert!(pane.bind_output_log_pane(1011));
        let size = Viewport::new(80, 24);
        let wait = |pane: &mut PaneSession, condition: &dyn Fn(&PaneSession) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                pane.poll(Some(size));
                if condition(pane) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "PTY fixture timed out: {:?}",
                    pane.status()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let has = |pane: &PaneSession, marker: &str| {
            pane.frame().rows.iter().any(|r| {
                r.iter()
                    .map(|run| run.text.as_str())
                    .collect::<String>()
                    .contains(marker)
            })
        };
        wait(&mut pane, &|p| {
            p.status() == &PaneStatus::Connected && has(p, "BEFORE_LOCAL")
        });
        let owner = pane.output_log_owner().unwrap();
        let first = root.join("local-first.log");
        let review = PreparedDestination::prepare(first.clone())
            .unwrap()
            .review(owner, true, DEFAULT_LOG_BYTES)
            .unwrap();
        let ticket = pane.start_output_log(review).unwrap();
        wait(&mut pane, &|p| {
            p.output_log_status()
                .is_some_and(|s| s.state == State::Recording)
        });
        assert!(pane.input(Input::Bytes(b"NO_ECHO_LOCAL_INPUT_1\r".to_vec())));
        wait(&mut pane, &|p| has(p, "DURING_LOCAL"));
        pane.stop_output_log(ticket).unwrap();
        wait(&mut pane, &|p| {
            p.output_log_status().is_some_and(|s| !s.state.active())
        });
        let stopped = pane.output_log_status().unwrap();
        assert_eq!(stopped.ticket, ticket);
        assert_eq!(stopped.state, State::Stopped);
        assert_eq!(stopped.bytes_written, b"DURING_LOCAL\r\n".len() as u64);
        assert!(pane.input(Input::Bytes(b"NO_ECHO_LOCAL_INPUT_2\r".to_vec())));
        wait(&mut pane, &|p| has(p, "AFTER_LOCAL"));
        assert_eq!(std::fs::read(&first).unwrap(), b"DURING_LOCAL\r\n");
        pane.clear_output_log(ticket).unwrap();
        let second = root.join("local-close.log");
        let review = PreparedDestination::prepare(second.clone())
            .unwrap()
            .review(owner, true, DEFAULT_LOG_BYTES)
            .unwrap();
        let ticket = pane.start_output_log(review).unwrap();
        wait(&mut pane, &|p| {
            p.output_log_status()
                .is_some_and(|s| s.state == State::Recording)
        });
        assert!(pane.input(Input::Bytes(b"NO_ECHO_LOCAL_INPUT_3\r".to_vec())));
        wait(&mut pane, &|p| {
            p.status() == &PaneStatus::Closed(Some(0))
                && p.output_log_status().is_some_and(|s| !s.state.active())
        });
        let stopped = pane.output_log_status().unwrap();
        assert_eq!((stopped.ticket, stopped.state), (ticket, State::Stopped));
        assert_eq!(std::fs::read(second).unwrap(), b"CLOSE_LOCAL\r\n");
        pane.clear_output_log(ticket).unwrap();
    }

    // Add to pane.rs's existing #[cfg(test)] module.
    #[test]
    #[ignore = "requires native PTY/ConPTY and the platform default shell"]
    fn local_shell_uses_pty_without_ssh_and_exits() {
        let mut pane = PaneSession::new_local();
        assert!(!pane.is_ssh());
        assert!(!pane.poll(None));
        assert_eq!(pane.status(), &PaneStatus::WaitingForLayout);
        assert!(pane.list(".").is_err());

        let size = Viewport::new(80, 22);
        let wait = |pane: &mut PaneSession, size, done: &dyn Fn(&PaneSession) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                pane.poll(Some(size));
                if done(pane) {
                    return;
                }
                if pane.status().can_reconnect() {
                    panic!("local shell closed early: {:?}", pane.status());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!(
                "local shell did not reach expected state: {:?}",
                pane.status()
            );
        };
        wait(&mut pane, size, &|pane| {
            *pane.status() == PaneStatus::Connected
        });
        assert!(pane.list(".").is_err());

        let changed = Viewport::new(73, 28);
        // Echoed command omits the literal marker; only its executed output has it.
        #[cfg(unix)]
        let command = b"printf '\\116EXATERM-LOCAL\\n'\r";
        #[cfg(windows)]
        let command = b"Write-Output ([string][char]78 + 'EXATERM-LOCAL')\r";
        assert!(pane.input(Input::Bytes(command.to_vec())));
        wait(&mut pane, changed, &|pane| {
            pane.frame().rows.len() == usize::from(changed.rows())
                && pane.frame().rows.iter().any(|row| {
                    row.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains("NEXATERM-LOCAL")
                })
        });
        assert!(pane.input(Input::Bytes(b"exit\r".to_vec())));
        wait(&mut pane, changed, &|pane| {
            *pane.status() == PaneStatus::Closed(Some(0))
        });
        assert!(pane.reconnect());
        wait(&mut pane, changed, &|pane| {
            *pane.status() == PaneStatus::Connected
        });
        assert!(pane.disconnect());
        wait(&mut pane, changed, &|pane| {
            *pane.status() == PaneStatus::Closed(None)
        });
    }

    #[test]
    #[ignore = "requires the supported native PTY and shell"]
    fn local_shell_stops_under_output_load_without_growing_windows_handles() {
        #[cfg(windows)]
        fn handle_count() -> u32 {
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
            let mut count = 0;
            // The current-process pseudo-handle stays valid for the call.
            assert_ne!(
                unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
                0
            );
            count
        }

        let cycle = || {
            let mut pane = PaneSession::new_local();
            let size = Viewport::new(80, 24);
            let wait = |pane: &mut PaneSession, done: &dyn Fn(&PaneSession) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(12);
                while Instant::now() < deadline {
                    pane.poll(Some(size));
                    if done(pane) {
                        return;
                    }
                    if pane.status().can_reconnect() {
                        panic!("local PTY stopped early: {:?}", pane.status());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                panic!("local PTY close or startup stalled: {:?}", pane.status());
            };
            wait(&mut pane, &|pane| pane.status() == &PaneStatus::Connected);
            #[cfg(unix)]
            let output: &[u8] = b"while :; do printf '\\116XT-PTY-LOAD\\n'; done\r";
            #[cfg(windows)]
            let output: &[u8] =
                b"while ($true) { [Console]::WriteLine([string][char]78 + 'XT-PTY-LOAD') }\r";
            assert!(pane.input(Input::Bytes(output.to_vec())));
            wait(&mut pane, &|pane| {
                pane.frame().rows.iter().any(|row| {
                    row.iter()
                        .map(|run| run.text.as_str())
                        .collect::<String>()
                        .contains("NXT-PTY-LOAD")
                })
            });
            assert!(pane.disconnect());
            wait(&mut pane, &|pane| {
                pane.status() == &PaneStatus::Closed(None)
            });
        };

        cycle(); // warm platform libraries before sampling handle counts
        #[cfg(windows)]
        let baseline = handle_count();
        for _ in 0..8 {
            cycle();
        }
        #[cfg(windows)]
        assert!(
            handle_count() <= baseline + 4,
            "local shell cycles leaked Windows handles"
        );
    }

    #[test]
    #[ignore = "requires native PTY/ConPTY and the platform default shell"]
    fn local_shell_reports_tail_and_nonzero_status_after_same_command() {
        let mut pane = PaneSession::new_local();
        let size = Viewport::new(80, 24);
        let deadline = Instant::now() + Duration::from_secs(12);
        while pane.status() != &PaneStatus::Connected {
            pane.poll(Some(size));
            assert!(!pane.status().can_reconnect(), "{:?}", pane.status());
            assert!(Instant::now() < deadline, "local shell startup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Generate across multiple PTY read chunks, then emit the marker
        // from the same command that exits. Its literal is absent from echo.
        #[cfg(unix)]
        let command = b"i=0; while [ $i -lt 700 ]; do printf 'bounded-tail-fixture-data\\n'; i=$((i+1)); done; printf '\\116EXATERM-TAIL\\n'; exit 23\r";
        #[cfg(windows)]
        let command = b"for ($i=0; $i -lt 700; $i++) { [Console]::WriteLine('bounded-tail-fixture-data') }; [Console]::WriteLine([string][char]78 + 'EXATERM-TAIL'); exit 23\r";
        assert!(pane.input(Input::Bytes(command.to_vec())));
        let deadline = Instant::now() + Duration::from_secs(12);
        while !pane.status().can_reconnect() {
            pane.poll(Some(size));
            assert!(Instant::now() < deadline, "local shell exit timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(pane.status(), &PaneStatus::Closed(Some(23)));
        assert!(pane.frame().rows.iter().any(|row| {
            row.iter()
                .map(|run| run.text.as_str())
                .collect::<String>()
                .contains("NEXATERM-TAIL")
        }));
    }
    #[tokio::test]
    async fn telnet_parked_stale_reopen_and_visible_admit_isolated_from_ssh() {
        use crate::{
            telnet::Config,
            telnet_protocol::{BackspaceMode, EnterMode},
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            time::{sleep, timeout},
        };
        timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let config = Config::new(
                "127.0.0.1",
                listener.local_addr().unwrap().port(),
                EnterMode::CrLf,
                BackspaceMode::CtrlH,
            )
            .unwrap();
            let size = Viewport::new(80, 24);
            let mut pane = PaneSession::new_parked_telnet(config);
            assert!(pane.is_telnet() && !pane.is_ssh() && !pane.is_serial());
            assert!(!pane.may_reconnect() && !pane.reconnect());
            assert!(pane.ssh_endpoint().is_none() && pane.take_ssh_ready().is_none());
            let first = pane.pending_telnet_review().unwrap();
            pane.poll(Some(size));
            assert!(!pane.input(Input::Bytes(b"no".to_vec())));
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            assert!(!pane.admit_telnet(0, first, None, true));
            assert!(pane.pending_telnet_review().is_none());
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            assert!(pane.reopen_telnet_review(0, first));
            let second = pane.pending_telnet_review().unwrap();
            assert_ne!(first, second);
            assert!(!pane.admit_telnet(0, first, Some(size), true));
            assert_eq!(pane.pending_telnet_review(), Some(second));
            assert!(!pane.reopen_telnet_review(0, first));
            assert!(!pane.admit_telnet(0, second, Some(size), false));
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            assert!(pane.reopen_telnet_review(0, second));
            let cancelled_review = pane.pending_telnet_review().unwrap();
            assert!(pane.cancel_pending_telnet());
            pane.poll(Some(size));
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            assert!(pane.reopen_telnet_review(0, cancelled_review));
            let third = pane.pending_telnet_review().unwrap();
            assert!(pane.admit_telnet(0, third, Some(size), true));
            let (mut peer, _) = listener.accept().await.unwrap();
            while pane.status() != &PaneStatus::Connected {
                pane.poll(Some(size));
                sleep(Duration::from_millis(5)).await;
            }
            let generation = pane.generation();
            assert_eq!(generation, 1);
            assert!(!pane.admit_telnet(0, third, Some(size), true));
            assert!(!pane.admit_telnet(generation, third, Some(size), true));
            assert!(pane.list("/").is_err());
            assert!(
                pane.exec_reviewed(generation, crate::remote_monitor::command())
                    .is_err()
            );
            assert_eq!(
                pane.queue_ssh_command(
                    generation,
                    &crate::multi_exec::CommandText::new("echo no", true).unwrap()
                ),
                crate::multi_exec::QueueReceipt::NotConnected
            );
            peer.write_all(b"pane marker\r\n").await.unwrap();
            loop {
                pane.poll(Some(size));
                if pane.frame().rows.iter().any(|r| {
                    r.iter()
                        .map(|r| r.text.as_str())
                        .collect::<String>()
                        .contains("pane marker")
                }) {
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
            let history = pane.request_history().unwrap().await.unwrap().unwrap();
            assert!(history.as_str().contains("pane marker"));
            assert!(pane.input(Input::Bytes(vec![b'x', b'\r', 0x7f])));
            let mut received = [0u8; 4];
            peer.read_exact(&mut received).await.unwrap();
            assert_eq!(received, [b'x', b'\r', b'\n', 8]);
            peer.write_all(&[255, 253, 31]).await.unwrap();
            let mut initial = [0u8; 12];
            peer.read_exact(&mut initial).await.unwrap();
            assert_eq!(
                initial,
                [255, 251, 31, 255, 250, 31, 0, 80, 0, 24, 255, 240]
            );
            pane.poll(Some(Viewport::new(100, 40)));
            let mut naws = [0u8; 9];
            peer.read_exact(&mut naws).await.unwrap();
            assert_eq!(naws, [255, 250, 31, 0, 100, 0, 40, 255, 240]);
            assert!(pane.disconnect());
            let mut byte = [0u8; 1];
            assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
            while !pane.status().can_reconnect() {
                pane.poll(Some(size));
                sleep(Duration::from_millis(5)).await;
            }
            assert!(!pane.reconnect());
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            assert!(pane.reopen_telnet_review(generation, third));
            let fourth = pane.pending_telnet_review().unwrap();
            assert!(!pane.admit_telnet(generation, third, Some(size), true));
            pane.poll(Some(size));
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
            assert!(pane.admit_telnet(generation, fourth, Some(size), true));
            let (mut reopened, _) = listener.accept().await.unwrap();
            while pane.status() != &PaneStatus::Connected {
                pane.poll(Some(size));
                sleep(Duration::from_millis(5)).await;
            }
            assert_eq!(pane.generation(), generation + 1);
            // Window/pane entity retirement also explicitly cancels this
            // Telnet generation without opening another connection.
            drop(pane);
            assert_eq!(reopened.read(&mut byte).await.unwrap(), 0);
            assert!(
                timeout(Duration::from_millis(40), listener.accept())
                    .await
                    .is_err()
            );
        })
        .await
        .expect("bounded Telnet pane fixture");
    }
}
