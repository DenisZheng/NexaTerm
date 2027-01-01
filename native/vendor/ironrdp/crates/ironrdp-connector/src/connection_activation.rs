use core::mem;

use ironrdp_core::WriteBuf;
use ironrdp_pdu::rdp;
use ironrdp_pdu::rdp::capability_sets::{
    BitmapCodecs, CapabilitySet, GeneralExtraFlags, InputFlags, Rail, RailSupportLevel, WindowList, WindowSupportLevel,
};
use ironrdp_pdu::rdp::server_redirection::ServerRedirectionPdu;
use ironrdp_rdpsec::SharedSecurity;
use tracing::{debug, info, warn};

use crate::connection::{decrypt_inbound_frame, security_pdu_hint};
use crate::{
    Config, ConnectionFinalizationSequence, ConnectorError, ConnectorErrorExt as _, ConnectorResult, DesktopSize,
    MonotonicInstant, Sequence, State, Written, general_err, reason_err,
};

/// The largest desktop width or height accepted from the server's Bitmap capability set.
///
/// The Bitmap capability itself leaves these fields unconstrained, so this reuses the virtual desktop limit of the
/// [Client Monitor Data], which servers enforce (`ERRINFO_VIRTUALDESKTOPTOOLARGE`). It bounds the framebuffer
/// clients allocate from the negotiated size.
///
/// [Client Monitor Data]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/a8029f8e-01e1-4f19-af67-bcad5bdef624
const MAX_DESKTOP_DIM: u16 = 32766;

/// Represents the Capability Exchange and Connection Finalization phases
/// of the connection sequence (section [1.3.1.1]).
///
/// This is abstracted into its own struct to allow it to be used for the ordinary
/// RDP connection sequence [`ClientConnector`] that occurs for every RDP connection,
/// as well as the Deactivation-Reactivation Sequence ([1.3.1.3]) that occurs when
/// a [Server Deactivate All PDU] is received.
///
/// [1.3.1.1]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/023f1e69-cfe8-4ee6-9ee0-7e759fb4e4ee
/// [1.3.1.3]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
/// [`ClientConnector`]: crate::ClientConnector
/// [Server Deactivate All PDU]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/8a29971a-df3c-48da-add2-8ed9a05edc89
#[derive(Debug, Clone)]
pub struct ConnectionActivationSequence {
    state: ConnectionActivationState,
    rdp_security: Option<SharedSecurity>,
    salted_checksum: bool,
    monitor_layout: Option<rdp::finalization_messages::MonitorLayoutPdu>,
    config: Config,
    strict_desktop: Option<DesktopSize>,
    // The MCS channel IDs are invariant for the whole life of the sequence: they are negotiated
    // once and never change, even across a Deactivation-Reactivation Sequence. They are stored
    // here (rather than duplicated into every state variant).
    io_channel_id: u16,
    user_channel_id: u16,
}

/// Factory producing fresh [`ConnectionActivationSequence`] instances.
///
/// The [`Config`] and MCS channel IDs required to build a connection activation sequence are
/// invariant for the whole lifetime of the connection: they are negotiated once and never change,
/// even across a [Deactivation-Reactivation Sequence]. This factory captures them so that a fresh,
/// correctly-initialized sequence can be produced each time one is needed, driven until it is
/// finalized, then dropped.
///
/// [Deactivation-Reactivation Sequence]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/dfc234ce-481a-4674-9a5d-2a7bafb14432
#[derive(Debug, Clone)]
pub struct ConnectionActivationFactory {
    config: Config,
    strict_desktop: Option<DesktopSize>,
    rdp_security: Option<SharedSecurity>,
    io_channel_id: u16,
    user_channel_id: u16,
    multitransport_soft_sync: bool,
}

impl ConnectionActivationFactory {
    pub fn new(config: Config, io_channel_id: u16, user_channel_id: u16) -> Self {
        Self {
            config,
            strict_desktop: None,
            io_channel_id,
            user_channel_id,
            multitransport_soft_sync: false,
            rdp_security: None,
        }
    }

    pub(crate) fn with_rdp_security(mut self, security: Option<SharedSecurity>) -> Self {
        self.rdp_security = security;
        self
    }

    pub(crate) fn with_strict_activation(mut self, desktop: Option<DesktopSize>) -> Self {
        self.strict_desktop = desktop;
        self
    }

    pub(crate) fn with_multitransport_soft_sync(mut self, multitransport_soft_sync: bool) -> Self {
        self.multitransport_soft_sync = multitransport_soft_sync;
        self
    }

    pub(crate) fn multitransport_soft_sync(&self) -> bool {
        self.multitransport_soft_sync
    }

    pub fn io_channel_id(&self) -> u16 {
        self.io_channel_id
    }

    pub fn user_channel_id(&self) -> u16 {
        self.user_channel_id
    }

    /// Produces a fresh [`ConnectionActivationSequence`] in the initial `CapabilitiesExchange` state.
    #[must_use]
    pub fn create(&self) -> ConnectionActivationSequence {
        ConnectionActivationSequence::new(self.config.clone(), self.io_channel_id, self.user_channel_id)
            .with_rdp_security(self.rdp_security.clone())
            .with_strict_activation(self.strict_desktop)
    }
}

impl Sequence for ConnectionActivationSequence {
    fn next_pdu_hint(&self) -> Option<&dyn ironrdp_pdu::PduHint> {
        let hint: Option<&dyn ironrdp_pdu::PduHint> = match &self.state {
            ConnectionActivationState::Consumed => None,
            ConnectionActivationState::Finalized { .. } | ConnectionActivationState::Redirected { .. } => None,
            ConnectionActivationState::CapabilitiesExchange => Some(&ironrdp_pdu::X224_HINT),
            ConnectionActivationState::ConnectionFinalization {
                connection_finalization,
                ..
            } => connection_finalization.next_pdu_hint(),
        };
        security_pdu_hint(self.rdp_security.as_ref(), hint)
    }

    fn state(&self) -> &dyn State {
        &self.state
    }

    fn step(
        &mut self,
        input: &[u8],
        received_at: Option<MonotonicInstant>,
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        // Standalone reactivation receives wire frames, not the connector's decrypted input.
        // It handles activation traffic only, not licensing or message-channel dispatch.
        let Some(input) = decrypt_inbound_frame(self.rdp_security.as_ref(), input, None, None)? else {
            return Ok(Written::Nothing);
        };
        self.step_decrypted(&input, received_at, output)
    }
}

impl ConnectionActivationSequence {
    pub fn new(config: Config, io_channel_id: u16, user_channel_id: u16) -> Self {
        // TODO/FIXME: Investigate whether we really need to carry around the whole `Config` struct.
        // RATIONALE(@CBenoit): Not very convenient when building in isolation.
        //   I doubt this type really needs every field there.
        Self {
            state: ConnectionActivationState::CapabilitiesExchange,
            rdp_security: None,
            salted_checksum: false,
            monitor_layout: None,
            config,
            strict_desktop: None,
            io_channel_id,
            user_channel_id,
        }
    }

    pub fn io_channel_id(&self) -> u16 {
        self.io_channel_id
    }

    pub fn user_channel_id(&self) -> u16 {
        self.user_channel_id
    }

    pub(crate) fn with_strict_activation(mut self, desktop: Option<DesktopSize>) -> Self {
        self.strict_desktop = desktop;
        self
    }

    /// Returns the current state as a distinct type, rather than `&dyn State` provided by [`Self::state`].
    pub fn connection_activation_state(&self) -> ConnectionActivationState {
        self.state.clone()
    }

    /// Returns the server-reported monitor layout received during this activation.
    pub fn monitor_layout(&self) -> Option<rdp::finalization_messages::MonitorLayoutPdu> {
        self.monitor_layout.clone()
    }

    pub(crate) fn with_rdp_security(mut self, security: Option<SharedSecurity>) -> Self {
        self.rdp_security = security;
        self
    }

    /// Accepts plaintext after inbound security processing and protects the resulting wire output.
    /// Initial activation enters here after the connector handles message-channel traffic.
    /// Calling `Sequence::step` on that input would decrypt it twice.
    pub(crate) fn step_decrypted(
        &mut self,
        input: &[u8],
        received_at: Option<MonotonicInstant>,
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        let Some(security) = self.rdp_security.clone() else {
            return self.step_plain(input, received_at, output);
        };
        let confirming = matches!(self.state, ConnectionActivationState::CapabilitiesExchange);
        let mut scratch = WriteBuf::new();
        let written = self.step_plain(input, received_at, &mut scratch)?;
        if written.is_nothing() {
            return Ok(written);
        }
        let frame = if confirming {
            security.encrypt_confirm_active(scratch.filled(), self.io_channel_id, self.salted_checksum)
        } else {
            security.encrypt_frame(scratch.filled(), self.io_channel_id, None)
        }
        .map_err(|e| ConnectorError::custom("encrypt activation frame", e))?;
        output.write_slice(&frame);
        Written::from_size(frame.len())
    }

    fn step_plain(
        &mut self,
        input: &[u8],
        received_at: Option<MonotonicInstant>,
        output: &mut WriteBuf,
    ) -> ConnectorResult<Written> {
        if let Some(desktop) = self.strict_desktop {
            if !input.is_empty() || matches!(self.state, ConnectionActivationState::CapabilitiesExchange) {
                let ctx = ironrdp_pdu::mcs::decode_send_data_indication(input).map_err(ConnectorError::decode)?;
                if ctx.channel_id != self.io_channel_id {
                    return Err(general_err!("strict activation I/O channel mismatch"));
                }
                match self.state {
                    ConnectionActivationState::CapabilitiesExchange => {
                        strict_capability_packet(ctx.user_data, desktop)?
                    }
                    ConnectionActivationState::ConnectionFinalization { share_id, .. } => {
                        strict_finalization_packet(ctx.user_data, share_id)?
                    }
                    _ => return Err(general_err!("strict activation unexpected sequence state")),
                }
            }
        }
        // The server may redirect the client instead of, or in the middle of, activating it
        // ([MS-RDPBCGR] 3.2.5.13.1).
        if self.strict_desktop.is_none()
            && matches!(
                self.state,
                ConnectionActivationState::CapabilitiesExchange
                    | ConnectionActivationState::ConnectionFinalization { .. }
            )
            && let Some(redirection) = server_redirection(input)?
        {
            if redirection.is_informational() {
                debug!(?redirection, "Ignoring informational Server Redirection PDU");
            } else {
                info!(session_id = redirection.session_id, "Server requested a redirection");
                debug!(?redirection, "Received");
                self.state = ConnectionActivationState::Redirected { redirection };
            }
            return Ok(Written::Nothing);
        }

        let (written, next_state) = match mem::take(&mut self.state) {
            ConnectionActivationState::Consumed
            | ConnectionActivationState::Finalized { .. }
            | ConnectionActivationState::Redirected { .. } => {
                return Err(general_err!(
                    "connector sequence state is finalized or consumed (this is a bug)"
                ));
            }
            ConnectionActivationState::CapabilitiesExchange => {
                debug!("Capabilities Exchange");

                let send_data_indication_ctx =
                    ironrdp_pdu::mcs::decode_send_data_indication(input).map_err(ConnectorError::decode)?;
                let share_control_ctx =
                    rdp::headers::decode_share_control(send_data_indication_ctx).map_err(ConnectorError::decode)?;

                debug!(message = ?share_control_ctx.pdu, "Received");

                if share_control_ctx.channel_id != self.io_channel_id {
                    warn!(
                        io_channel_id = self.io_channel_id,
                        share_control_ctx.channel_id, "Unexpected channel ID for received Share Control Pdu"
                    );
                }

                // Some servers (e.g. GNOME Remote Desktop) send a ServerDeactivateAll PDU
                // before ServerDemandActive as part of a Deactivation-Reactivation Sequence
                // (MS-RDPBCGR §1.3.1.3). Skip it and stay in the same state to wait for
                // the actual DemandActive PDU.
                //
                // The decoded PDU is intentionally discarded: the DeactivateAll body carries
                // no payload we need during initial activation.
                if matches!(
                    share_control_ctx.pdu,
                    rdp::headers::ShareControlPdu::ServerDeactivateAll(_)
                ) {
                    debug!(
                        "Skipping Server Deactivate All PDU received during Capabilities Exchange, awaiting Server Demand Active"
                    );
                    self.state = ConnectionActivationState::CapabilitiesExchange;
                    return Ok(Written::Nothing);
                }

                // A server can report progress with a Server Status Info PDU before it sends the Demand Active PDU,
                // for example while it starts the virtual machine that will host the session.
                if let rdp::headers::ShareControlPdu::Data(rdp::headers::ShareDataHeader {
                    share_data_pdu: rdp::headers::ShareDataPdu::StatusInfoPdu(data),
                    ..
                }) = &share_control_ctx.pdu
                {
                    crate::connection_finalization::log_server_status(data);
                    self.state = ConnectionActivationState::CapabilitiesExchange;
                    return Ok(Written::Nothing);
                }

                let mut capability_sets = if let rdp::headers::ShareControlPdu::ServerDemandActive(
                    server_demand_active,
                ) = share_control_ctx.pdu
                {
                    server_demand_active.pdu.capability_sets
                } else {
                    // Instead of reactivating after a Deactivate-All, a server may end the
                    // session (MS-RDPBCGR §1.3.1.3) by sending a Set Error Info PDU carrying the
                    // disconnect reason. FreeRDP-based servers such as GNOME Remote Desktop do
                    // this, for example when the backend screencast session cannot be created.
                    // Surface that reason so the disconnect is explained rather than reported as
                    // an unexpected PDU.
                    if let rdp::headers::ShareControlPdu::Data(rdp::headers::ShareDataHeader {
                        share_data_pdu:
                            rdp::headers::ShareDataPdu::ServerSetErrorInfo(rdp::server_error_info::ServerSetErrorInfoPdu(
                                error_info,
                            )),
                        ..
                    }) = share_control_ctx.pdu
                    {
                        // ERRINFO_NONE is informational (it clears a previously reported error),
                        // not a disconnect. Skip it and keep waiting for the Demand Active PDU,
                        // matching how the connection finalization sequence treats it.
                        if let rdp::server_error_info::ErrorInfo::ProtocolIndependentCode(
                            rdp::server_error_info::ProtocolIndependentCode::None,
                        ) = error_info
                        {
                            self.state = ConnectionActivationState::CapabilitiesExchange;
                            return Ok(Written::Nothing);
                        }

                        return Err(reason_err!(
                            "ConnectionActivation::CapabilitiesExchange",
                            "server ended the session with error info: {}",
                            error_info.description()
                        ));
                    }

                    return Err(reason_err!(
                        "ConnectionActivation::CapabilitiesExchange",
                        "unexpected Share Control PDU during capabilities exchange: got {} (expected Server Demand Active PDU)",
                        rdp::headers::describe_unexpected_share_control_pdu(&share_control_ctx.pdu),
                    ));
                };

                if self.strict_desktop.is_some() {
                    for capability in &mut capability_sets {
                        if let CapabilitySet::MultiFragmentUpdate(fragment) = capability {
                            fragment.max_request_size = if fragment.max_request_size == 0 {
                                1024 * 1024
                            } else {
                                fragment.max_request_size.min(1024 * 1024)
                            };
                        }
                    }
                }
                let window_list = server_window_list(&capability_sets);
                let window_support_level = negotiated_window_support_level(window_list.as_ref());
                let rail_support_level = negotiated_rail_support_level(
                    self.config.remote_application_mode,
                    self.config.rail_support_level,
                    &capability_sets,
                );

                let (refresh_rect_support, suppress_output_support, salted_checksum) = capability_sets
                    .iter()
                    .find_map(|capability_set| {
                        let CapabilitySet::General(general) = capability_set else {
                            return None;
                        };
                        if general.protocol_version != rdp::capability_sets::PROTOCOL_VER {
                            warn!(version = general.protocol_version, "Unexpected protocol version");
                        }
                        Some((
                            general.refresh_rect_support,
                            general.suppress_output_support,
                            general.extra_flags.contains(GeneralExtraFlags::ENC_SALTED_CHECKSUM),
                        ))
                    })
                    .unwrap_or_default();

                // Keep the server's Input capability flags so the session layer can tell whether
                // fast-path input was negotiated: per [MS-RDPBCGR] 2.2.8.1.2, the client MUST NOT
                // send fast-path input events unless the server advertised
                // `INPUT_FLAG_FASTPATH_INPUT` or `INPUT_FLAG_FASTPATH_INPUT2`. Servers that omit
                // both (e.g. VirtualBox VRDP) may reject fast-path input PDUs outright.
                let input_flags = capability_sets
                    .iter()
                    .find_map(|c| match c {
                        CapabilitySet::Input(i) => Some(i.input_flags),
                        _ => None,
                    })
                    .unwrap_or_else(InputFlags::empty);

                let static_channel_chunk_size = capability_sets
                    .iter()
                    .find_map(|c| match c {
                        CapabilitySet::VirtualChannel(channel) => channel
                            .chunk_size
                            .and_then(|chunk_size| usize::try_from(chunk_size).ok()),
                        _ => None,
                    })
                    .filter(|chunk_size| {
                        (ironrdp_svc::CHANNEL_CHUNK_LENGTH..=ironrdp_svc::MAX_CHANNEL_CHUNK_LENGTH).contains(chunk_size)
                    })
                    .unwrap_or(ironrdp_svc::CHANNEL_CHUNK_LENGTH);

                // At this point we have already sent a requested desktop size to the server -- either as a part of the
                // [`TS_UD_CS_CORE`] (on initial connection) or the [`DISPLAYCONTROL_MONITOR_LAYOUT`] (on resize event).
                //
                // The server is therefore responding with a desktop size here, which will be close to the requested size but
                // may be slightly different due to server-side constraints. We should use this negotiated size for the rest of
                // the session.
                //
                // [TS_UD_CS_CORE]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/00f1da4a-ee9c-421a-852f-c19f92343d73
                // [DISPLAYCONTROL_MONITOR_LAYOUT]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpedisp/ea2de591-9203-42cd-9908-be7a55237d1c
                let server_bitmap = capability_sets.iter().find_map(|c| match c {
                    CapabilitySet::Bitmap(b) => Some(b),
                    _ => None,
                });
                let desktop_size = server_bitmap
                    .map(|b| DesktopSize {
                        width: b.desktop_width,
                        height: b.desktop_height,
                    })
                    .unwrap_or(DesktopSize {
                        width: self.config.desktop_size.width,
                        height: self.config.desktop_size.height,
                    });

                // The server sets preferredBitsPerPixel to the session color depth ([MS-RDPBCGR] 2.2.7.1.2), which order
                // colors and cached bitmaps are encoded at.
                //
                // [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
                let drawing_orders_color_depth = self
                    .config
                    .bitmap
                    .as_ref()
                    .filter(|bitmap| bitmap.drawing_orders)
                    .map(|bitmap| {
                        server_bitmap
                            .map(|b| u32::from(b.pref_bits_per_pix))
                            .filter(|color_depth| matches!(color_depth, 8 | 15 | 16 | 24 | 32))
                            .unwrap_or(bitmap.color_depth)
                    });

                if !(1..=MAX_DESKTOP_DIM).contains(&desktop_size.width)
                    || !(1..=MAX_DESKTOP_DIM).contains(&desktop_size.height)
                {
                    return Err(reason_err!(
                        "ConnectionActivation::CapabilitiesExchange",
                        "negotiated desktop size {}x{} is outside the supported range",
                        desktop_size.width,
                        desktop_size.height
                    ));
                }

                if self.strict_desktop.is_some_and(|reviewed| reviewed != desktop_size) {
                    return Err(general_err!("strict activation negotiated desktop differs from review"));
                }
                let share_id = share_control_ctx.share_id;

                self.salted_checksum = self.rdp_security.is_some() && salted_checksum;
                let client_confirm_active =
                    rdp::headers::ShareControlPdu::ClientConfirmActive(create_client_confirm_active(
                        &self.config,
                        capability_sets,
                        desktop_size,
                        window_list,
                        self.salted_checksum,
                    )?);

                debug!(message = ?client_confirm_active, "Send");

                let written = rdp::headers::encode_share_control(
                    self.user_channel_id,
                    self.io_channel_id,
                    share_id,
                    client_confirm_active,
                    output,
                )
                .map_err(ConnectorError::encode)?;

                (
                    Written::from_size(written)?,
                    ConnectionActivationState::ConnectionFinalization {
                        desktop_size,
                        share_id,
                        input_flags,
                        static_channel_chunk_size,
                        refresh_rect_support,
                        suppress_output_support,
                        window_support_level,
                        rail_support_level,
                        drawing_orders_color_depth,
                        connection_finalization: ConnectionFinalizationSequence::new(
                            self.io_channel_id,
                            self.user_channel_id,
                            share_id,
                        ),
                    },
                )
            }
            ConnectionActivationState::ConnectionFinalization {
                desktop_size,
                share_id,
                input_flags,
                static_channel_chunk_size,
                refresh_rect_support,
                suppress_output_support,
                window_support_level,
                rail_support_level,
                drawing_orders_color_depth,
                mut connection_finalization,
            } => {
                debug!("Connection Finalization");

                let written = connection_finalization.step(input, received_at, output)?;

                let next_state = if !connection_finalization.state.is_terminal() {
                    ConnectionActivationState::ConnectionFinalization {
                        desktop_size,
                        share_id,
                        input_flags,
                        static_channel_chunk_size,
                        refresh_rect_support,
                        suppress_output_support,
                        window_support_level,
                        rail_support_level,
                        drawing_orders_color_depth,
                        connection_finalization,
                    }
                } else {
                    self.monitor_layout = connection_finalization.monitor_layout;
                    ConnectionActivationState::Finalized {
                        desktop_size,
                        share_id,
                        input_flags,
                        static_channel_chunk_size,
                        enable_server_pointer: self.config.enable_server_pointer,
                        pointer_software_rendering: self.config.pointer_software_rendering,
                        refresh_rect_support,
                        suppress_output_support,
                        window_support_level,
                        rail_support_level,
                        drawing_orders_color_depth,
                    }
                };

                (written, next_state)
            }
        };

        self.state = next_state;

        Ok(written)
    }
}

#[derive(Default, Debug, Clone)]
pub enum ConnectionActivationState {
    #[default]
    Consumed,
    CapabilitiesExchange,
    ConnectionFinalization {
        desktop_size: DesktopSize,
        share_id: u32,
        /// The server's Input capability flags from the Server Demand Active PDU.
        input_flags: InputFlags,
        /// The validated `VCChunkSize` from the server Virtual Channel Capability Set.
        static_channel_chunk_size: usize,
        refresh_rect_support: bool,
        suppress_output_support: bool,
        /// The server-negotiated Window List support level.
        window_support_level: Option<WindowSupportLevel>,
        /// The RemoteApp support levels both the client and the server advertise.
        rail_support_level: Option<RailSupportLevel>,
        /// The session color depth drawing orders are encoded at, when the client advertised them
        /// (`BitmapConfig::drawing_orders`): the server's `preferredBitsPerPixel` ([MS-RDPBCGR] 2.2.7.1.2).
        ///
        /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
        drawing_orders_color_depth: Option<u32>,
        connection_finalization: ConnectionFinalizationSequence,
    },
    Finalized {
        desktop_size: DesktopSize,
        share_id: u32,
        /// The server's Input capability flags from the Server Demand Active PDU.
        ///
        /// Per [MS-RDPBCGR] 2.2.8.1.2, fast-path input events may only be sent when
        /// `INPUT_FLAG_FASTPATH_INPUT` or `INPUT_FLAG_FASTPATH_INPUT2` is present.
        ///
        /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/b8e7c588-51cb-455b-bb73-92d480903133
        input_flags: InputFlags,
        /// The validated `VCChunkSize` from the server Virtual Channel Capability Set.
        static_channel_chunk_size: usize,
        enable_server_pointer: bool,
        pointer_software_rendering: bool,
        /// Whether the server permits client Refresh Rect PDUs for visual recovery.
        refresh_rect_support: bool,
        /// Whether the server permits Suppress Output PDUs for visual recovery.
        suppress_output_support: bool,
        /// The server-negotiated Window List support level.
        window_support_level: Option<WindowSupportLevel>,
        /// The RemoteApp support levels both the client and the server advertise ([MS-RDPERP] 2.2.1.1.1).
        ///
        /// `None` outside RemoteApp mode or when the server sent no Remote Programs Capability Set.
        ///
        /// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
        rail_support_level: Option<RailSupportLevel>,
        /// The session color depth drawing orders are encoded at, when the client advertised them
        /// (`BitmapConfig::drawing_orders`): the server's `preferredBitsPerPixel` ([MS-RDPBCGR] 2.2.7.1.2).
        ///
        /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
        drawing_orders_color_depth: Option<u32>,
    },
    /// The server sent a Server Redirection PDU: the client must close this connection and connect to the target it
    /// describes ([MS-RDPBCGR] 3.2.5.13.1).
    ///
    /// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/
    Redirected {
        redirection: Box<ServerRedirectionPdu>,
    },
}

impl State for ConnectionActivationState {
    fn name(&self) -> &'static str {
        match self {
            ConnectionActivationState::Consumed => "Consumed",
            ConnectionActivationState::CapabilitiesExchange => "CapabilitiesExchange",
            ConnectionActivationState::ConnectionFinalization { .. } => "ConnectionFinalization",
            ConnectionActivationState::Finalized { .. } => "Finalized",
            ConnectionActivationState::Redirected { .. } => "Redirected",
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self,
            ConnectionActivationState::Finalized { .. } | ConnectionActivationState::Redirected { .. }
        )
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

const DEFAULT_POINTER_CACHE_SIZE: u16 = 32;

/// Decodes `input` as a Server Redirection PDU received on the I/O channel, if it is one.
///
/// Anything that is not an MCS Send Data Indication is left for the regular decoding path to report.
fn strict_u16(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        <[u8; 2]>::try_from(data.get(offset..offset + 2)?).ok()?,
    ))
}

/// Bound the mature DemandActive decoder's allocations without implementing another codec.
fn strict_capability_packet(data: &[u8], desktop: DesktopSize) -> ConnectorResult<()> {
    if strict_u16(data, 2) == Some(0x0017) {
        // Some servers report a fixed status or error before DemandActive.
        return strict_fixed_activation_data(data, None, false);
    }
    if data.len() < 22
        || data.len() > 16 * 1024
        || strict_u16(data, 0).map(usize::from) != Some(data.len())
        || strict_u16(data, 2) != Some(0x0011)
    {
        return Err(general_err!("strict activation requires bounded DemandActive"));
    }
    let descriptor = usize::from(strict_u16(data, 10).ok_or_else(|| general_err!("strict capability header"))?);
    let combined = usize::from(strict_u16(data, 12).ok_or_else(|| general_err!("strict capability header"))?);
    if descriptor == 0 || descriptor > 256 || combined < 4 || 14 + descriptor + combined + 4 != data.len() {
        return Err(general_err!("strict activation invalid capability lengths"));
    }
    let caps = &data[14 + descriptor..14 + descriptor + combined];
    let count = usize::from(strict_u16(caps, 0).ok_or_else(|| general_err!("strict capability count"))?);
    if count == 0 || count > 32 {
        return Err(general_err!("strict activation capability count outside limit"));
    }
    let mut remaining = &caps[4..];
    let mut seen = 0u32;
    for _ in 0..count {
        let Some(kind) = strict_u16(remaining, 0) else {
            return Err(general_err!("strict capability header missing"));
        };
        let Some(len) = strict_u16(remaining, 2).map(usize::from) else {
            return Err(general_err!("strict capability length missing"));
        };
        if kind == 0
            || kind > 0x1e
            || matches!(kind, 0x17 | 0x18)
            || len < 4
            || len > 1024
            || len > remaining.len()
            || (seen & (1u32 << kind)) != 0
        {
            return Err(general_err!("strict activation capability envelope rejected"));
        }
        seen |= 1u32 << kind;
        let body = &remaining[4..len];
        if kind == 0x02
            && (body.len() != 24
                || strict_u16(body, 0) != Some(32)
                || strict_u16(body, 8) != Some(desktop.width)
                || strict_u16(body, 10) != Some(desktop.height))
        {
            return Err(general_err!("strict activation bitmap depth or reviewed size rejected"));
        }
        if kind == 0x1d && !strict_inert_codec_properties(body) {
            return Err(general_err!("strict activation codec property rejected"));
        }
        remaining = &remaining[len..];
    }
    if !remaining.is_empty() || (seen & (1 << 1)) == 0 || (seen & (1 << 2)) == 0 {
        return Err(general_err!("strict activation missing or trailing capabilities"));
    }
    Ok(())
}

/// The mature server advertises tiny all-zero RemoteFX server containers.
/// Never admit the nested nonzero RemoteFX client-container decoder.
fn strict_inert_codec_properties(body: &[u8]) -> bool {
    let Some((&count, mut rest)) = body.split_first() else {
        return false;
    };
    if count > 8 {
        return false;
    }
    for _ in 0..count {
        let Some(header) = rest.get(..19) else {
            return false;
        };
        let size = usize::from(u16::from_le_bytes([header[17], header[18]]));
        if header[16] != 0 || size > 16 || rest.len() < 19 + size || rest[19..19 + size].iter().any(|byte| *byte != 0) {
            return false;
        }
        rest = &rest[19 + size..];
    }
    rest.is_empty()
}

fn strict_finalization_packet(data: &[u8], share_id: u32) -> ConnectorResult<()> {
    strict_fixed_activation_data(data, Some(share_id), true)
}

/// The mature finalization parser only sees the fixed control types we admit.
fn strict_fixed_activation_data(data: &[u8], share_id: Option<u32>, finalizing: bool) -> ConnectorResult<()> {
    if data.len() < 18
        || strict_u16(data, 0).map(usize::from) != Some(data.len())
        || strict_u16(data, 2) != Some(0x0017)
        || data[15..18] != [0, 0, 0]
        || share_id.is_some_and(|expected| u32::from_le_bytes([data[6], data[7], data[8], data[9]]) != expected)
    {
        return Err(general_err!("strict activation invalid fixed data header"));
    }
    let body = &data[18..];
    let uncompressed = usize::from(strict_u16(data, 12).ok_or_else(|| general_err!("strict activation data length"))?);
    if ![body.len(), body.len() + 4, data.len()].contains(&uncompressed)
        || !(matches!(data[11], 1 | 2 | 4) || (data[11] == 0 && data[14] == 0x1f))
    {
        return Err(general_err!("strict activation fixed data header mismatch"));
    }
    let allowed = match data[14] {
        0x2f | 0x36 => body.len() == 4,        // ErrorInfo / StatusInfo
        0x1f if finalizing => body.len() == 4, // Synchronize
        0x14 if finalizing => body.len() == 8 && matches!(body.get(..2), Some([2, 0] | [4, 0])),
        0x28 if finalizing => matches!(body.len(), 0 | 8), // FontMap
        _ => false,
    };
    if !allowed {
        return Err(general_err!("strict activation fixed data type or extent rejected"));
    }
    Ok(())
}

fn server_redirection(input: &[u8]) -> ConnectorResult<Option<Box<ServerRedirectionPdu>>> {
    let Ok(ctx) = ironrdp_pdu::mcs::decode_send_data_indication(input) else {
        return Ok(None);
    };
    rdp::server_redirection::decode_server_redirection(ctx.user_data).map_err(ConnectorError::decode)
}

fn server_window_list(capability_sets: &[CapabilitySet]) -> Option<WindowList> {
    capability_sets.iter().find_map(|capability_set| {
        if let CapabilitySet::WindowList(window_list) = capability_set {
            Some(window_list.clone())
        } else {
            None
        }
    })
}

fn negotiated_window_support_level(window_list: Option<&WindowList>) -> Option<WindowSupportLevel> {
    window_list.and_then(|window_list| {
        (window_list.support_level != WindowSupportLevel::NotSupported).then_some(window_list.support_level)
    })
}

/// The RemoteApp support levels both the client, at `client_level`, and the server advertise, in
/// RemoteApp mode: optional RemoteApp features are used only when both endpoints support them
/// ([MS-RDPERP] 2.2.1.1.1).
///
/// [MS-RDPERP]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/
fn negotiated_rail_support_level(
    remote_application_mode: bool,
    client_level: RailSupportLevel,
    server_capability_sets: &[CapabilitySet],
) -> Option<RailSupportLevel> {
    if !remote_application_mode {
        return None;
    }
    server_capability_sets
        .iter()
        .find_map(|capability_set| match capability_set {
            CapabilitySet::Rail(rail) => Some(rail.support_level & client_level),
            _ => None,
        })
}

fn remote_app_rail_capability(
    remote_application_mode: bool,
    rail_support_level: RailSupportLevel,
    server_capability_sets: &[CapabilitySet],
    window_list: Option<&WindowList>,
) -> ConnectorResult<Option<Rail>> {
    if !remote_application_mode {
        return Ok(None);
    }
    if !rail_support_level.contains(RailSupportLevel::SUPPORTED) {
        return Err(reason_err!(
            "Capabilities Exchange",
            "client RemoteApp configuration does not support remote programs"
        ));
    }

    let rail_supported = server_capability_sets.iter().any(|capability_set| {
        matches!(
            capability_set,
            CapabilitySet::Rail(rail) if rail.support_level.contains(RailSupportLevel::SUPPORTED)
        )
    });
    let window_list_supported =
        window_list.is_some_and(|window_list| window_list.support_level != WindowSupportLevel::NotSupported);
    if !rail_supported || !window_list_supported {
        return Err(reason_err!(
            "Capabilities Exchange",
            "server does not support required RemoteApp capabilities"
        ));
    }

    Ok(Some(Rail {
        support_level: rail_support_level,
    }))
}

/// Build Client Confirm Active from the connection config and server capabilities.
///
/// Legacy graphics mode skips enhanced surface capabilities when no bitmap codecs are advertised.
fn create_client_confirm_active(
    config: &Config,
    mut server_capability_sets: Vec<CapabilitySet>,
    desktop_size: DesktopSize,
    window_list: Option<WindowList>,
    salted_checksum: bool,
) -> ConnectorResult<rdp::capability_sets::ClientConfirmActive> {
    use ironrdp_pdu::rdp::capability_sets::{
        Bitmap, BitmapDrawingFlags, ClientConfirmActive, CmdFlags, DemandActive, FrameAcknowledge, General, Input,
        LargePointer, LargePointerSupportFlags, MultifragmentUpdate, Pointer, SERVER_CHANNEL_ID, Sound, SoundFlags,
        SurfaceCommands, VirtualChannel, VirtualChannelFlags,
    };

    let remote_app_rail_capability = remote_app_rail_capability(
        config.remote_application_mode,
        config.rail_support_level,
        &server_capability_sets,
        window_list.as_ref(),
    )?;

    server_capability_sets.retain(|capability_set| matches!(capability_set, CapabilitySet::MultiFragmentUpdate(_)));

    let lossy_bitmap_compression = config
        .bitmap
        .as_ref()
        .map(|bitmap| bitmap.lossy_compression)
        .unwrap_or(false);
    let pref_bits_per_pix = requested_bitmap_color_depth(config.bitmap.as_ref())?;

    let drawing_flags = if lossy_bitmap_compression {
        BitmapDrawingFlags::ALLOW_SKIP_ALPHA
            | BitmapDrawingFlags::ALLOW_DYNAMIC_COLOR_FIDELITY
            | BitmapDrawingFlags::ALLOW_COLOR_SUBSAMPLING
    } else {
        BitmapDrawingFlags::ALLOW_SKIP_ALPHA
    };

    let bitmap_codecs = config.bitmap.as_ref().map(|bitmap| bitmap.codecs.clone());

    let drawing_orders = DrawingOrderCapabilities::new(
        config.bitmap.as_ref().is_some_and(|bitmap| bitmap.drawing_orders),
        bitmap_codecs.as_ref(),
    );
    let enable_surface_commands = bitmap_codecs.as_ref().is_some_and(|codecs| !codecs.0.is_empty());

    // Windows Server 2012 completes logon but sends no graphics without LONG_CREDENTIALS_SUPPORTED.
    let mut extra_flags = GeneralExtraFlags::FASTPATH_OUTPUT_SUPPORTED
        | GeneralExtraFlags::NO_BITMAP_COMPRESSION_HDR
        | GeneralExtraFlags::LONG_CREDENTIALS_SUPPORTED;
    extra_flags.set(GeneralExtraFlags::ENC_SALTED_CHECKSUM, salted_checksum);
    server_capability_sets.extend_from_slice(&[
        CapabilitySet::General(General {
            major_platform_type: config.platform,
            minor_platform_type: config.minor_platform,
            extra_flags,
            ..Default::default()
        }),
        CapabilitySet::Bitmap(Bitmap {
            pref_bits_per_pix,
            desktop_width: desktop_size.width,
            desktop_height: desktop_size.height,
            // This is required to be true in order for the Microsoft::Windows::RDS::DisplayControl DVC to work.
            desktop_resize_flag: true,
            drawing_flags,
        }),
        drawing_orders.order,
        drawing_orders.bitmap_cache,
        CapabilitySet::Input(Input {
            input_flags: InputFlags::all(),
            keyboard_layout: config.keyboard_layout,
            keyboard_type: Some(config.keyboard_type),
            keyboard_subtype: config.keyboard_subtype,
            keyboard_function_key: config.keyboard_functional_keys_count,
            keyboard_ime_filename: config.ime_file_name.clone(),
        }),
        CapabilitySet::Pointer(Pointer {
            // Pointer cache should be set to non-zero value to enable client-side pointer rendering.
            color_pointer_cache_size: DEFAULT_POINTER_CACHE_SIZE,
            pointer_cache_size: DEFAULT_POINTER_CACHE_SIZE,
        }),
        drawing_orders.brush,
        drawing_orders.glyph_cache,
        drawing_orders.offscreen_bitmap_cache,
        CapabilitySet::VirtualChannel(VirtualChannel {
            flags: VirtualChannelFlags::NO_COMPRESSION,
            chunk_size: Some(0), // ignored
        }),
        CapabilitySet::Sound(Sound {
            flags: SoundFlags::empty(),
        }),
        CapabilitySet::LargePointer(LargePointer {
            // Setting `LargePointerSupportFlags::UP_TO_384X384_PIXELS` allows server to send
            // `TS_FP_LARGEPOINTERATTRIBUTE` update messages, which are required for client-side
            // rendering of pointers bigger than 96x96 pixels.
            // `LargePointerSupportFlags::UP_TO_96X96_PIXELS` is needed for proper cursor behavior
            // in Windows 2019 and older
            flags: LargePointerSupportFlags::UP_TO_96X96_PIXELS | LargePointerSupportFlags::UP_TO_384X384_PIXELS,
        }),
    ]);

    if enable_surface_commands {
        // Advertise Surface Commands, Bitmap Codecs, and Frame Acknowledge only when a concrete
        // bitmap codec is present; otherwise keep basic bitmap updates for legacy servers.
        server_capability_sets.extend_from_slice(&[
            CapabilitySet::SurfaceCommands(SurfaceCommands {
                flags: CmdFlags::SET_SURFACE_BITS | CmdFlags::STREAM_SURFACE_BITS | CmdFlags::FRAME_MARKER,
            }),
            CapabilitySet::BitmapCodecs(bitmap_codecs.expect("checked by enable_surface_commands")),
            CapabilitySet::FrameAcknowledge(FrameAcknowledge {
                // FIXME(#447): Revert this to 2 per FreeRDP.
                // This is a temporary hack to fix a resize bug, see:
                // https://github.com/Devolutions/IronRDP/issues/447
                max_unacknowledged_frame_count: 20,
            }),
        ]);
    }

    if !server_capability_sets
        .iter()
        .any(|c| matches!(&c, CapabilitySet::MultiFragmentUpdate(_)))
    {
        server_capability_sets.push(CapabilitySet::MultiFragmentUpdate(MultifragmentUpdate {
            max_request_size: 8 * 1024 * 1024, // 8 MB
        }));
    }
    if let Some(rail) = remote_app_rail_capability {
        server_capability_sets.push(CapabilitySet::Rail(rail));
    }
    if let Some(window_list) = window_list {
        server_capability_sets.push(CapabilitySet::WindowList(window_list));
    }

    Ok(ClientConfirmActive {
        originator_id: SERVER_CHANNEL_ID,
        pdu: DemandActive {
            source_descriptor: "IRONRDP".to_owned(),
            capability_sets: server_capability_sets,
        },
    })
}

/// The capability sets that describe drawing order support ([MS-RDPBCGR] 2.2.7.1.3 to 2.2.7.1.9).
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr
struct DrawingOrderCapabilities {
    order: CapabilitySet,
    bitmap_cache: CapabilitySet,
    brush: CapabilitySet,
    glyph_cache: CapabilitySet,
    offscreen_bitmap_cache: CapabilitySet,
}

impl DrawingOrderCapabilities {
    /// `codecs` is the Bitmap Codecs Capability Set the client sends, if any.
    fn new(enabled: bool, codecs: Option<&BitmapCodecs>) -> Self {
        use ironrdp_pdu::orders::ClientCacheLimits;
        use ironrdp_pdu::rdp::capability_sets::{
            BITMAP_CACHE_ENTRIES_NUM, BitmapCache, BitmapCacheRev2, Brush, CODEC_ID_NSCODEC, CacheDefinition,
            CacheEntry, CacheFlags, CellInfo, CodecId, CodecProperty, GLYPH_CACHE_NUM, GlyphCache, GlyphSupportLevel,
            OffscreenBitmapCache, Order, OrderFlags, OrderSupportExFlags, OrderSupportIndex, SupportLevel,
        };

        if !enabled {
            return Self {
                order: CapabilitySet::Order(Order::new(
                    OrderFlags::NEGOTIATE_ORDER_SUPPORT | OrderFlags::ZERO_BOUNDS_DELTAS_SUPPORT,
                    OrderSupportExFlags::empty(),
                    0,
                    0,
                )),
                bitmap_cache: CapabilitySet::BitmapCache(BitmapCache {
                    caches: [CacheEntry {
                        entries: 0,
                        max_cell_size: 0,
                    }; BITMAP_CACHE_ENTRIES_NUM],
                }),
                brush: CapabilitySet::Brush(Brush {
                    support_level: SupportLevel::Default,
                }),
                glyph_cache: CapabilitySet::GlyphCache(GlyphCache {
                    glyph_cache: [CacheDefinition {
                        entries: 0,
                        max_cell_size: 0,
                    }; GLYPH_CACHE_NUM],
                    frag_cache: CacheDefinition {
                        entries: 0,
                        max_cell_size: 0,
                    },
                    glyph_support_level: GlyphSupportLevel::None,
                }),
                offscreen_bitmap_cache: CapabilitySet::OffscreenBitmapCache(OffscreenBitmapCache {
                    is_supported: false,
                    cache_size: 0,
                    cache_entries: 0,
                }),
            };
        }

        let limits = ClientCacheLimits::DEFAULT;

        // A Cache Bitmap (Revision 3) order may carry its bitmap uncompressed or encoded with any codec of the Bitmap
        // Codecs Capability Set ([MS-RDPEGDI] 2.2.2.2.1.2.8).
        // The session decodes uncompressed bitmaps and NSCodec bitmaps under the codec ID 1 only, so the order is
        // advertised only when no other codec is.
        let cache_bitmap_rev3 = codecs.is_none_or(|codecs| {
            codecs.0.iter().all(|codec| {
                matches!(codec.property, CodecProperty::NsCodec(_))
                    && CodecId::from_u8(codec.id) == Some(CODEC_ID_NSCODEC)
            })
        });
        let mut support_ex = OrderSupportExFlags::ALTSEC_FRAME_MARKER_SUPPORT;
        if cache_bitmap_rev3 {
            support_ex |= OrderSupportExFlags::CACHE_BITMAP_REV3_SUPPORT;
        }

        let mut order = Order::new(
            OrderFlags::NEGOTIATE_ORDER_SUPPORT
                | OrderFlags::ZERO_BOUNDS_DELTAS_SUPPORT
                | OrderFlags::COLOR_INDEX_SUPPORT
                | OrderFlags::ORDER_FLAGS_EXTRA_FLAGS,
            support_ex,
            ClientCacheLimits::DESKTOP_SAVE_SIZE,
            0,
        );
        // The client advertises exactly the primary orders that the session's GDI (`draw_primary`) renders: the server
        // may send any order whose orderSupport entry is set ([MS-RDPBCGR] 2.2.7.1.3), and an order it cannot render
        // would leave the screen wrong.
        // An index joins this list together with its renderer and drawing tests.
        // OpaqueRect has no index of its own: TS_NEG_PATBLT_INDEX covers it ([MS-RDPBCGR] 2.2.7.1.3).
        // The nine-grid orders draw from the NineGrid Bitmap Cache, which needs the Create NineGrid Bitmap order and
        // the DrawNineGrid Cache Capability Set ([MS-RDPEGDI] 2.2.2.2.1.1.2.21), neither of which the session has.
        for index in [
            OrderSupportIndex::DstBlt,
            OrderSupportIndex::PatBlt,
            OrderSupportIndex::ScrBlt,
            OrderSupportIndex::MemBlt,
            OrderSupportIndex::Mem3Blt,
            OrderSupportIndex::LineTo,
            OrderSupportIndex::MultiDstBlt,
            OrderSupportIndex::MultiPatBlt,
            OrderSupportIndex::MultiScrBlt,
            OrderSupportIndex::MultiOpaqueRect,
            OrderSupportIndex::Fast,
            OrderSupportIndex::Polyline,
            OrderSupportIndex::FastGlyph,
            OrderSupportIndex::Index,
            OrderSupportIndex::SaveBitmap,
            OrderSupportIndex::PolygonSC,
            OrderSupportIndex::PolygonCB,
            OrderSupportIndex::EllipseSC,
            OrderSupportIndex::EllipseCB,
        ] {
            order.set_support_flag(index, true);
        }

        let mut cache_cell_info = [CellInfo {
            num_entries: 0,
            is_cache_persistent: false,
        }; 5];
        for (cell, entries) in cache_cell_info.iter_mut().zip(limits.bitmap_cache_entries) {
            cell.num_entries = u32::from(entries);
        }

        let glyph_cache = limits
            .glyph_caches
            .map(|(entries, max_cell_size)| CacheDefinition { entries, max_cell_size });

        Self {
            order: CapabilitySet::Order(order),
            bitmap_cache: CapabilitySet::BitmapCacheRev2(BitmapCacheRev2 {
                cache_flags: CacheFlags::ALLOW_CACHE_WAITING_LIST_FLAG,
                num_cell_caches: 3,
                cache_cell_info,
            }),
            // The session draws 8x8 color brushes only.
            brush: CapabilitySet::Brush(Brush {
                support_level: SupportLevel::Color8x8,
            }),
            glyph_cache: CapabilitySet::GlyphCache(GlyphCache {
                glyph_cache,
                frag_cache: CacheDefinition {
                    entries: limits.fragment_cache.0,
                    max_cell_size: limits.fragment_cache.1,
                },
                glyph_support_level: GlyphSupportLevel::Full,
            }),
            offscreen_bitmap_cache: CapabilitySet::OffscreenBitmapCache(OffscreenBitmapCache {
                is_supported: true,
                cache_size: limits.offscreen_cache.0,
                cache_entries: limits.offscreen_cache.1,
            }),
        }
    }
}

/// Returns the color depth requested by the client configuration for the Bitmap Capability Set.
///
/// [MS-RDPBCGR] requires `preferredBitsPerPixel` to match the requested Client Core Data color
/// depth. Keeping these values aligned is particularly important for non-32-bpp clients: a 32-bpp
/// Bitmap Capability Set permits the server to select RDP 6.0 bitmap compression instead.
///
/// [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/49e7bcb9-a8d7-46f5-987e-46c63c44b2c4
fn requested_bitmap_color_depth(bitmap: Option<&crate::BitmapConfig>) -> ConnectorResult<u16> {
    match bitmap.map_or(32, |bitmap| bitmap.color_depth) {
        15 => Ok(15),
        16 => Ok(16),
        24 => Ok(24),
        32 => Ok(32),
        color_depth => Err(reason_err!(
            "create client confirm active",
            "unsupported bitmap color depth: {color_depth}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_pdu::gcc;
    use ironrdp_pdu::rdp::capability_sets::{
        BitmapCodecs, CapabilitySet, Codec, CodecProperty, FrameAcknowledge, Rail, RailSupportLevel, WindowList,
        WindowSupportLevel,
    };

    use super::{
        create_client_confirm_active, negotiated_rail_support_level, negotiated_window_support_level,
        remote_app_rail_capability, requested_bitmap_color_depth, server_window_list,
    };
    use crate::{BitmapConfig, Config, Credentials, DesktopSize};

    #[test]
    fn bitmap_capability_uses_requested_color_depth() {
        assert_eq!(requested_bitmap_color_depth(None).unwrap(), 32);
        for expected_color_depth in [15, 16, 24, 32] {
            let bitmap = BitmapConfig {
                color_depth: u32::from(expected_color_depth),
                lossy_compression: false,
                codecs: BitmapCodecs(Vec::new()),
                drawing_orders: false,
            };

            assert_eq!(
                requested_bitmap_color_depth(Some(&bitmap)).unwrap(),
                expected_color_depth
            );
        }
    }

    // oracle: spec MS-RDPERP §2.2.1.1.1 (an optional RemoteApp feature needs its RailSupportLevel bit
    // from both the client and the server)
    #[test]
    fn rail_support_level_is_what_both_endpoints_advertise() {
        let client = RailSupportLevel::SUPPORTED | RailSupportLevel::LANGUAGE_IME_SYNC_SUPPORTED;
        let server = |level| vec![CapabilitySet::Rail(Rail { support_level: level })];

        assert_eq!(
            negotiated_rail_support_level(
                true,
                client,
                &server(client | RailSupportLevel::DOCKED_LANGBAR_SUPPORTED)
            ),
            Some(client)
        );
        assert_eq!(
            negotiated_rail_support_level(true, client, &server(RailSupportLevel::SUPPORTED)),
            Some(RailSupportLevel::SUPPORTED)
        );
        assert_eq!(negotiated_rail_support_level(true, client, &[]), None);
        assert_eq!(negotiated_rail_support_level(false, client, &server(client)), None);
    }

    #[test]
    fn window_list_capability_preserves_supported_level() {
        let window_list = WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            num_icon_caches: 3,
            num_icon_cache_entries: 12,
        };
        let capabilities = vec![CapabilitySet::WindowList(window_list.clone())];

        assert_eq!(server_window_list(&capabilities), Some(window_list));
        assert_eq!(
            negotiated_window_support_level(server_window_list(&capabilities).as_ref()),
            Some(WindowSupportLevel::SupportedEx)
        );
        assert_eq!(negotiated_window_support_level(None), None);
        assert_eq!(
            negotiated_window_support_level(Some(&WindowList {
                support_level: WindowSupportLevel::NotSupported,
                num_icon_caches: 0,
                num_icon_cache_entries: 0,
            })),
            None
        );
    }

    #[test]
    fn remote_app_capabilities_require_server_rail_and_window_list() {
        let rail_support_level = RailSupportLevel::SUPPORTED;
        let window_list = WindowList {
            support_level: WindowSupportLevel::SupportedEx,
            num_icon_caches: 3,
            num_icon_cache_entries: 12,
        };
        let rail = CapabilitySet::Rail(Rail {
            support_level: RailSupportLevel::SUPPORTED,
        });

        assert_eq!(
            remote_app_rail_capability(
                true,
                rail_support_level,
                core::slice::from_ref(&rail),
                Some(&window_list)
            )
            .unwrap(),
            Some(Rail {
                support_level: rail_support_level,
            })
        );
        assert!(remote_app_rail_capability(true, rail_support_level, &[], Some(&window_list)).is_err());
        assert!(remote_app_rail_capability(true, rail_support_level, core::slice::from_ref(&rail), None).is_err());
    }

    #[test]
    fn remote_app_capabilities_require_client_rail_support() {
        let window_list = WindowList {
            support_level: WindowSupportLevel::Supported,
            num_icon_caches: 0,
            num_icon_cache_entries: 0,
        };
        let rail = CapabilitySet::Rail(Rail {
            support_level: RailSupportLevel::SUPPORTED,
        });

        assert!(
            remote_app_rail_capability(
                true,
                RailSupportLevel::empty(),
                core::slice::from_ref(&rail),
                Some(&window_list)
            )
            .is_err()
        );
    }

    #[test]
    fn input_capability_carries_configured_keyboard_layout() {
        // oracle: spec MS-RDPBCGR §2.2.7.1.6
        let mut config = test_config(None);
        config.keyboard_layout = 0x409;

        let confirm = create_client_confirm_active(
            &config,
            Vec::new(),
            DesktopSize {
                width: 1024,
                height: 768,
            },
            None,
            false,
        )
        .unwrap();

        let input = confirm
            .pdu
            .capability_sets
            .iter()
            .find_map(|capability| match capability {
                CapabilitySet::Input(input) => Some(input),
                _ => None,
            });
        assert_eq!(input.map(|input| input.keyboard_layout), Some(0x409));
    }

    #[test]
    fn confirm_active_omits_surface_capabilities_without_bitmap_codecs() {
        for bitmap in [
            None,
            Some(BitmapConfig {
                color_depth: 32,
                lossy_compression: false,
                codecs: BitmapCodecs(Vec::new()),
                drawing_orders: false,
            }),
        ] {
            let confirm = create_client_confirm_active(
                &test_config(bitmap),
                Vec::new(),
                DesktopSize {
                    width: 1024,
                    height: 768,
                },
                None,
                false,
            )
            .unwrap();

            assert!(
                !confirm
                    .pdu
                    .capability_sets
                    .iter()
                    .any(|capability| matches!(capability, CapabilitySet::SurfaceCommands(_))),
                "legacy graphics must omit SurfaceCommands"
            );
            assert!(
                !confirm
                    .pdu
                    .capability_sets
                    .iter()
                    .any(|capability| matches!(capability, CapabilitySet::BitmapCodecs(_))),
                "legacy graphics must omit BitmapCodecs"
            );
            assert!(
                !confirm
                    .pdu
                    .capability_sets
                    .iter()
                    .any(|capability| matches!(capability, CapabilitySet::FrameAcknowledge(_))),
                "legacy graphics must omit FrameAcknowledge"
            );
        }
    }

    #[test]
    fn confirm_active_advertises_surface_capabilities_with_bitmap_codecs() {
        let codecs = BitmapCodecs(vec![Codec {
            id: 1,
            property: CodecProperty::Ignore,
        }]);
        let confirm = create_client_confirm_active(
            &test_config(Some(BitmapConfig {
                color_depth: 32,
                lossy_compression: false,
                codecs: codecs.clone(),
                drawing_orders: false,
            })),
            Vec::new(),
            DesktopSize {
                width: 1024,
                height: 768,
            },
            None,
            false,
        )
        .unwrap();

        assert!(
            confirm
                .pdu
                .capability_sets
                .iter()
                .any(|capability| matches!(capability, CapabilitySet::SurfaceCommands(_)))
        );
        assert!(
            confirm
                .pdu
                .capability_sets
                .contains(&CapabilitySet::BitmapCodecs(codecs))
        );
        assert!(confirm.pdu.capability_sets.iter().any(|capability| matches!(
            capability,
            CapabilitySet::FrameAcknowledge(FrameAcknowledge {
                max_unacknowledged_frame_count: 20,
            })
        )));
    }

    #[expect(
        deprecated,
        reason = "a `Config` literal must name every field, including the deprecated one"
    )]
    fn test_config(bitmap: Option<BitmapConfig>) -> Config {
        Config {
            desktop_size: DesktopSize {
                width: 1024,
                height: 768,
            },
            monitor_layout: None,
            desktop_scale_factor: 0,
            desktop_physical_size: None,
            desktop_orientation: None,
            device_scale_factor: None,
            monitor_extended_layout: None,
            relative_mouse_input: false,
            enable_tls: true,
            enable_credssp: false,
            enable_standard_rdp_security: false,
            credentials: Credentials::UsernamePassword {
                username: "test".into(),
                password: "test".into(),
            },
            domain: None,
            client_build: 0,
            client_name: "test".into(),
            keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_layout: 0,
            keyboard_functional_keys_count: 12,
            connection_type: gcc::ConnectionType::Lan,
            ime_file_name: String::new(),
            bitmap,
            dig_product_id: String::new(),
            client_dir: String::new(),
            platform: ironrdp_pdu::rdp::capability_sets::MajorPlatformType::UNIX,
            minor_platform: ironrdp_pdu::rdp::capability_sets::MinorPlatformType::UNSPECIFIED,
            hardware_id: None,
            request_data: None,
            autologon: false,
            enable_audio_playback: false,
            enable_audio_capture: false,
            redirect_multiple_audio_devices: false,
            audio_playback_mode: None,
            license_cache: None,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
            multitransport_flags: None,
            support_dyn_vc_gfx_protocol: false,
            rdp_version: gcc::RdpVersion::V5_PLUS,
            performance_flags: Default::default(),
            timezone_info: Default::default(),
            dynamic_time_zone: None,
            alternate_shell: String::new(),
            work_dir: String::new(),
            remote_application_mode: false,
            rail_support_level: RailSupportLevel::SUPPORTED,
        }
    }
}

#[cfg(test)]
mod strict_activation_tests {
    use super::*;
    use ironrdp_core::encode_vec;
    use ironrdp_pdu::rdp::capability_sets::{
        Bitmap, BitmapDrawingFlags, CapabilitySet, DemandActive, General, ServerDemandActive,
        server_codecs_capabilities,
    };
    use ironrdp_pdu::rdp::headers::{
        CompressionFlags, ShareControlHeader, ShareControlPdu, ShareDataHeader, ShareDataPdu, StreamPriority,
    };

    const SIZE: DesktopSize = DesktopSize {
        width: 320,
        height: 200,
    };

    fn bitmap(width: u16, height: u16, bpp: u16) -> CapabilitySet {
        CapabilitySet::Bitmap(Bitmap {
            pref_bits_per_pix: bpp,
            desktop_width: width,
            desktop_height: height,
            desktop_resize_flag: true,
            drawing_flags: BitmapDrawingFlags::empty(),
        })
    }

    fn demand(capabilities: Vec<CapabilitySet>) -> Vec<u8> {
        encode_vec(&ShareControlHeader {
            share_control_pdu: ShareControlPdu::ServerDemandActive(ServerDemandActive {
                pdu: DemandActive {
                    source_descriptor: "synthetic".into(),
                    capability_sets: capabilities,
                },
            }),
            pdu_source: 1002,
            share_id: 7,
        })
        .unwrap()
    }

    fn valid_caps() -> Vec<CapabilitySet> {
        vec![
            CapabilitySet::General(General::default()),
            bitmap(320, 200, 32),
            CapabilitySet::BitmapCodecs(server_codecs_capabilities(&[]).unwrap()),
        ]
    }

    #[test]
    fn strict_activation_mature_server_caps_and_exact_bounds() {
        let data = demand(valid_caps());
        assert!(strict_capability_packet(&data, SIZE).is_ok());
        assert!(
            strict_capability_packet(
                &data,
                DesktopSize {
                    width: 319,
                    height: 200
                }
            )
            .is_err()
        );
        for bad in [bitmap(0, 200, 32), bitmap(320, 201, 32), bitmap(320, 200, 24)] {
            let mut caps = valid_caps();
            caps[1] = bad;
            assert!(strict_capability_packet(&demand(caps), SIZE).is_err());
        }
        let mut caps = valid_caps();
        caps.push(bitmap(320, 200, 32));
        assert!(strict_capability_packet(&demand(caps), SIZE).is_err());
        assert!(strict_capability_packet(&demand(vec![CapabilitySet::General(General::default())]), SIZE).is_err());
        let mut bad = data.clone();
        let descriptor = usize::from(strict_u16(&bad, 10).unwrap());
        bad[14 + descriptor..16 + descriptor].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(strict_capability_packet(&bad, SIZE).is_err());
        let mut bad = data.clone();
        bad[12..14].copy_from_slice(&0u16.to_le_bytes());
        assert!(strict_capability_packet(&bad, SIZE).is_err());
        let mut bad = data;
        bad[2..4].copy_from_slice(&0x001au16.to_le_bytes());
        assert!(strict_capability_packet(&bad, SIZE).is_err());
    }

    #[test]
    fn strict_activation_inert_server_codecs_only() {
        let encoded = encode_vec(&server_codecs_capabilities(&[]).unwrap()).unwrap();
        assert!(strict_inert_codec_properties(&encoded));
        let mut bad = encoded.clone();
        bad[0] = 255;
        assert!(!strict_inert_codec_properties(&bad));
        let mut bad = encoded.clone();
        bad[20] = 1; // First server property would select nested client container.
        assert!(!strict_inert_codec_properties(&bad));
        let mut bad = encoded;
        bad[18..20].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(!strict_inert_codec_properties(&bad));
    }

    #[test]
    fn strict_activation_fixed_finalization_and_no_redirect() {
        let valid = encode_vec(&ShareControlHeader {
            share_control_pdu: ShareControlPdu::Data(ShareDataHeader {
                share_data_pdu: ShareDataPdu::Synchronize(rdp::finalization_messages::SynchronizePdu {
                    target_user_id: 1002,
                }),
                stream_priority: StreamPriority::Medium,
                compression_flags: CompressionFlags::empty(),
                compression_type: rdp::client_info::CompressionType::K8,
            }),
            pdu_source: 1002,
            share_id: 7,
        })
        .unwrap();
        assert!(strict_finalization_packet(&valid, 7).is_ok());
        assert!(strict_finalization_packet(&valid, 8).is_err());
        assert!(strict_capability_packet(&valid, SIZE).is_err());
        for (offset, value) in [(2, 0x1a), (14, 0x37), (14, 0x26), (15, 0x20), (0, 0)] {
            let mut bad = valid.clone();
            bad[offset] = value;
            assert!(strict_finalization_packet(&bad, 7).is_err());
        }
    }
}
