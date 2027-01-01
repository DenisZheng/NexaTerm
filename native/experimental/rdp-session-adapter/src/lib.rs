//! Standalone loopback-only RDP session adapter and synthetic protocol tests.
//! No production dial, GUI, credential store, clipboard or file channels.

pub mod session_adapter;

#[cfg(test)]
mod fixture {
    use anyhow::{Result, bail, ensure};
    use ironrdp_connector::{self as connector, ConnectorErrorExt};
    use ironrdp_graphics::image_processing::PixelFormat;
    use ironrdp_pdu::{
        gcc::{ConnectionType, KeyboardType, RdpVersion},
        nego::SecurityProtocol,
        rdp::{
            capability_sets::{MajorPlatformType, MinorPlatformType, RailSupportLevel},
            client_info::{PerformanceFlags, TimezoneInfo},
        },
    };
    use ironrdp_server::{
        BitmapUpdate, CredentialDecision, CredentialOrigin, CredentialValidationError,
        CredentialValidator, Credentials as ServerCredentials, CredsspBackend, DesktopSize,
        DisplayContext, DisplayUpdate, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates,
        ServerResult,
    };
    use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput, image::DecodedImage};
    use ironrdp_tokio::{FramedWrite, NetworkClient, TokioFramed};
    use rustls::{
        ClientConfig, RootCertStore, ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName},
    };
    use std::{
        num::{NonZeroU16, NonZeroUsize},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::{
        net::{TcpListener, TcpStream},
        time::timeout,
    };
    use tokio_rustls::{TlsAcceptor, TlsConnector};
    use x509_cert::der::Decode as _;

    mod persistent;
    use persistent::{Session, Ticket};

    const WIDTH: u16 = 320;
    const HEIGHT: u16 = 200;
    const BYTES: usize = WIDTH as usize * HEIGHT as usize * 4;
    const HOST: &str = "fixture.invalid";
    const USER: &str = "fixture-user";
    const PASSWORD: &str = "fixture-only-password";
    const DEADLINE: Duration = Duration::from_secs(12);
    const RDP_MAX_PDU: usize = 1024 * 1024;

    #[derive(Clone, Copy)]
    enum Mode {
        Hybrid,
        TlsOnly,
        Legacy,
    }

    #[derive(Default)]
    struct Audit {
        accepted: AtomicUsize,
        frames: AtomicUsize,
        unexpected_network: AtomicUsize,
        client_phase: AtomicUsize,
        advance: AtomicUsize,
        disconnect: AtomicUsize,
    }

    struct Validator(Arc<Audit>);

    #[async_trait::async_trait]
    impl CredentialValidator for Validator {
        async fn validate(
            &self,
            _: &ServerCredentials,
        ) -> Result<CredentialDecision, CredentialValidationError> {
            // ClientInfo-only or any path lacking exact provenance is refused.
            Ok(CredentialDecision::Reject)
        }

        async fn validate_received(
            &self,
            creds: &ServerCredentials,
            origin: CredentialOrigin,
        ) -> Result<CredentialDecision, CredentialValidationError> {
            if origin == CredentialOrigin::CredSspDelegated
                && creds.username == USER
                && creds.password == PASSWORD
                && creds.domain.as_deref().is_none_or(str::is_empty)
            {
                self.0.accepted.fetch_add(1, Ordering::SeqCst);
                Ok(CredentialDecision::Accept)
            } else {
                Ok(CredentialDecision::Reject)
            }
        }
    }

    struct NoNetwork(Arc<Audit>);

    impl NetworkClient for NoNetwork {
        async fn send(
            &mut self,
            _: &connector::sspi::generator::NetworkRequest,
        ) -> connector::ConnectorResult<Vec<u8>> {
            self.0.unexpected_network.fetch_add(1, Ordering::SeqCst);
            Err(connector::ConnectorError::reason(
                "fixture",
                "external network prohibited",
            ))
        }
    }

    struct Display(Arc<Audit>);
    struct Updates {
        audit: Arc<Audit>,
        sent: bool,
        sent_incremental: bool,
    }

    // Actual protocol encoder is IronRDP's DisplayUpdate::Bitmap. The
    // fixture generates pixels only (no handwritten RDP/graphics wire codec).
    #[async_trait::async_trait]
    impl RdpServerDisplay for Display {
        async fn size(&mut self) -> DesktopSize {
            DesktopSize {
                width: WIDTH,
                height: HEIGHT,
            }
        }

        async fn updates(
            &mut self,
            _: DisplayContext,
        ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
            Ok(Box::new(Updates {
                audit: self.0.clone(),
                sent: false,
                sent_incremental: false,
            }))
        }
    }

    #[async_trait::async_trait]
    impl RdpServerDisplayUpdates for Updates {
        async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
            if self.sent {
                if self.sent_incremental {
                    return std::future::pending().await;
                }
                while self.audit.advance.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                self.sent_incremental = true;
                self.audit.frames.fetch_add(1, Ordering::SeqCst);
                return Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
                    x: 16,
                    y: 16,
                    width: NonZeroU16::new(32).unwrap(),
                    height: NonZeroU16::new(16).unwrap(),
                    format: PixelFormat::BgrA32,
                    data: [0, 255, 0, 255].repeat(32 * 16).into(),
                    stride: NonZeroUsize::new(32 * 4).unwrap(),
                })));
            }
            self.sent = true;
            // Distinguish successful decoded pixels from an empty image.
            let mut data = Vec::with_capacity(BYTES);
            for _ in 0..HEIGHT {
                for x in 0..WIDTH {
                    let bgra = if x < WIDTH / 2 {
                        [0, 0, 255, 255]
                    } else {
                        [255, 0, 0, 255]
                    };
                    data.extend_from_slice(&bgra);
                }
            }
            self.audit.frames.fetch_add(1, Ordering::SeqCst);
            Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
                x: 0,
                y: 0,
                width: NonZeroU16::new(WIDTH).unwrap(),
                height: NonZeroU16::new(HEIGHT).unwrap(),
                format: PixelFormat::BgrA32,
                data: data.into(),
                stride: NonZeroUsize::new(usize::from(WIDTH) * 4).unwrap(),
            })))
        }
    }

    struct FixtureIdentity {
        certificate: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
        root: CertificateDer<'static>,
    }

    fn make_ca() -> Result<(rcgen::Certificate, rcgen::KeyPair)> {
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new())?;
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        Ok((params.self_signed(&key)?, key))
    }

    fn make_identity() -> Result<FixtureIdentity> {
        let (ca, ca_key) = make_ca()?;
        let leaf_key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(vec![HOST.to_owned()])?;
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let cert = params.signed_by(&leaf_key, &ca, &ca_key)?;
        Ok(FixtureIdentity {
            certificate: cert.der().clone(),
            key: PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
            root: ca.der().clone(),
        })
    }

    fn leaf_public_key(certificate: &[u8]) -> Result<Vec<u8>> {
        let parsed = x509_cert::Certificate::from_der(certificate)?;
        let Some(key) = parsed
            .tbs_certificate()
            .subject_public_key_info()
            .subject_public_key
            .as_bytes()
        else {
            bail!("fixture public key is not a byte-aligned BIT STRING");
        };
        Ok(key.to_owned())
    }

    // Same native ring provider; TLS 1.2/1.3, no PQ negotiation.
    #[allow(deprecated)]
    fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
        rustls::crypto::ring::default_provider().into()
    }

    fn tls_server(identity: &FixtureIdentity) -> Result<TlsAcceptor> {
        // No helper::TlsIdentityCtx: it enables SSLKEYLOGFILE.
        let config = ServerConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![identity.certificate.clone()], identity.key.clone_key())?;
        Ok(TlsAcceptor::from(Arc::new(config)))
    }

    // Field set follows the pinned upstream screenshot example, with only
    // direct NLA enabled and every optional transport/channel off.
    #[expect(
        deprecated,
        reason = "pinned connector Config literal includes deprecated audio flag"
    )]
    fn config(password: &str) -> connector::Config {
        connector::Config {
            credentials: connector::Credentials::UsernamePassword {
                username: USER.into(),
                password: password.into(),
            },
            domain: None,
            enable_tls: false,
            enable_credssp: true,
            enable_standard_rdp_security: false,
            keyboard_type: KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_layout: 0,
            keyboard_functional_keys_count: 12,
            connection_type: ConnectionType::Lan,
            ime_file_name: String::new(),
            dig_product_id: String::new(),
            desktop_size: connector::DesktopSize {
                width: WIDTH,
                height: HEIGHT,
            },
            monitor_layout: None,
            bitmap: None,
            client_build: 0,
            client_name: "fixture".into(),
            client_dir: String::new(),
            platform: MajorPlatformType::UNIX,
            minor_platform: MinorPlatformType::UNSPECIFIED,
            enable_server_pointer: false,
            request_data: Some(ironrdp_pdu::nego::NegoRequestData::cookie(
                "nexaterm-fixture".to_owned(),
            )),
            autologon: true,
            enable_audio_playback: false,
            enable_audio_capture: false,
            redirect_multiple_audio_devices: false,
            audio_playback_mode: None,
            compression_type: None,
            pointer_software_rendering: false,
            multitransport_flags: None,
            support_dyn_vc_gfx_protocol: false,
            rdp_version: RdpVersion::V5_PLUS,
            performance_flags: PerformanceFlags::default(),
            desktop_scale_factor: 0,
            desktop_physical_size: None,
            desktop_orientation: None,
            device_scale_factor: None,
            monitor_extended_layout: None,
            relative_mouse_input: false,
            hardware_id: None,
            license_cache: None,
            timezone_info: TimezoneInfo::default(),
            dynamic_time_zone: None,
            alternate_shell: String::new(),
            work_dir: String::new(),
            remote_application_mode: false,
            rail_support_level: RailSupportLevel::empty(),
        }
    }

    async fn client(
        tcp: TcpStream,
        name: &str,
        root: CertificateDer<'static>,
        password: &str,
        audit: Arc<Audit>,
        persistent: Option<(&Session, &Ticket)>,
    ) -> Result<()> {
        tcp.set_nodelay(true)?;
        let address = tcp.local_addr()?;
        let mut framed = TokioFramed::new(tcp);
        framed.enable_strict_framing()?;
        let mut connector = connector::ClientConnector::new(config(password), address);
        connector.enable_strict_activation()?;
        let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await?;
        let connector::ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol } =
            &connector.state
        else {
            bail!("fixture security upgrade missing");
        };
        ensure!(matches!(
            *selected_protocol,
            SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX
        ));
        audit.client_phase.store(1, Ordering::SeqCst);
        let (tcp, leftover) = framed.into_inner();
        ensure!(leftover.is_empty(), "unexpected bytes before strict TLS");
        let mut roots = RootCertStore::empty();
        roots.add(root)?;
        let config = ClientConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tls = TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from(name.to_owned())?, tcp)
            .await?;
        let Some(leaf) = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
        else {
            bail!("strict TLS peer leaf missing");
        };
        // Same verified leaf's BIT STRING, not whole certificate/SPKI.
        let public_key = leaf_public_key(leaf)?;
        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        ensure!(connector.should_perform_credssp());
        let mut framed = TokioFramed::new(tls);
        framed.enable_strict_framing()?;
        audit.client_phase.store(2, Ordering::SeqCst);
        let mut denied = NoNetwork(audit.clone());
        let connection = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut denied,
            name.to_owned().into(),
            public_key,
            None,
        )
        .await?
        .into_connected()?;
        ensure!(matches!(
            connection.selected_protocol,
            SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX
        ));
        ensure!(connection.desktop_size.width == WIDTH && connection.desktop_size.height == HEIGHT);
        if let Some((session, _)) = persistent {
            use ironrdp_pdu::rdp::capability_sets::InputFlags;
            session.set_fastpath_supported(
                connection
                    .input_flags
                    .intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2),
            );
        }
        audit.client_phase.store(3, Ordering::SeqCst);
        let mut image = DecodedImage::new_bounded_rgba(WIDTH, HEIGHT)?;
        let mut stage = ActiveStageBuilder {
            static_channels: connection.static_channels,
            user_channel_id: connection.user_channel_id,
            io_channel_id: connection.io_channel_id,
            message_channel_id: connection.message_channel_id,
            share_id: connection.share_id,
            compression_type: connection.compression_type,
            enable_server_pointer: connection.enable_server_pointer,
            pointer_software_rendering: connection.pointer_software_rendering,
        }
        .build();
        stage.enable_strict_bitmap(WIDTH, HEIGHT)?;
        let mut complete = false;
        let mut pdu_count = 0usize;
        loop {
            pdu_count = pdu_count
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("PDU count overflow"))?;
            ensure!(
                complete || pdu_count <= 256,
                "first full fixture frame not decoded"
            );
            let (action, payload) = if let Some((session, _)) = persistent.filter(|_| complete) {
                // Framed::read_pdu is explicitly cancellation safe; write_all is
                // NOT, so we only cancel writes on terminal session retirement.
                tokio::select! {
                    biased;
                    _ = session.input_ready() => { session.service_input(&mut framed).await?; continue; }
                    packet = framed.read_pdu() => packet?,
                }
            } else {
                framed.read_pdu().await?
            };
            // Secondary check; strict framing caps before payload allocation.
            ensure!(payload.len() <= RDP_MAX_PDU);
            let outputs = stage.process(&mut image, action, &payload, framed.last_read_at())?;
            let mut graphics = false;
            for output in outputs {
                match output {
                    ActiveStageOutput::ResponseFrame(bytes) => framed.write_all(&bytes).await?,
                    ActiveStageOutput::GraphicsUpdate(_) => graphics = true,
                    ActiveStageOutput::Terminate(_)
                    | ActiveStageOutput::DeactivateAll
                    | ActiveStageOutput::ServerRedirection(_)
                    | ActiveStageOutput::MultitransportRequest(_)
                    | ActiveStageOutput::AutoReconnectCookie(_)
                    | ActiveStageOutput::AutoReconnectFailed
                    | ActiveStageOutput::LogonErrors(_)
                    | ActiveStageOutput::WindowSurfaceUpdates(_)
                    | ActiveStageOutput::WindowingOrders(_) => {
                        bail!("unexpected fixture session transition")
                    }
                    _ => {}
                }
            }
            if graphics {
                let pixels = image.data();
                ensure!(pixels.len() == BYTES);
                // Require the complete known pattern, not just a graphics
                // event or any nonzero pixel. Alpha semantics are ignored.
                if !complete
                    && pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .enumerate()
                        .all(|(i, pixel)| {
                            let x = i % usize::from(WIDTH);
                            pixel[..3]
                                == if x < usize::from(WIDTH) / 2 {
                                    [255, 0, 0]
                                } else {
                                    [0, 0, 255]
                                }
                        })
                {
                    complete = true;
                    if persistent.is_none() {
                        return Ok(());
                    }
                }
                if complete && let Some((session, ticket)) = persistent {
                    ensure!(session.publish(ticket, pixels), "retired owner or mailbox");
                }
            }
        }
    }

    async fn run_case(
        mode: Mode,
        server_name: &str,
        trust: bool,
        password: &str,
    ) -> Result<(bool, Arc<Audit>)> {
        let audit = Arc::new(Audit::default());
        let identity = make_identity()?;
        let trust_root = if trust {
            identity.root.clone()
        } else {
            make_ca()?.0.der().clone()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = listener.local_addr()?;
        let builder = RdpServer::builder().with_addr(endpoint);
        let builder = match mode {
            Mode::Hybrid => builder.with_hybrid(
                tls_server(&identity)?,
                leaf_public_key(&identity.certificate)?,
            ),
            Mode::TlsOnly => builder.with_tls(tls_server(&identity)?),
            Mode::Legacy => builder.with_no_security(),
        };
        let mut server = builder
            .with_no_input()
            .with_display_handler(Display(audit.clone()))
            .with_max_request_size(RDP_MAX_PDU as u32)
            .with_negotiation_timeout(Duration::from_secs(5))
            .with_credential_validator(Some(Arc::new(Validator(audit.clone()))))
            .build();
        server.set_credssp_backend(CredsspBackend::Rust);
        server.set_credentials(Some(ServerCredentials {
            username: USER.into(),
            password: PASSWORD.into(),
            domain: None,
        }));
        drop(identity);
        // Keep one fixture server and one client in the same timed ownership
        // scope; no detached task, no listener after the one accepted socket.
        let server_job = async move {
            let (tcp, _) = listener.accept().await?;
            drop(listener);
            tcp.set_nodelay(true)?;
            // EOF after the client's first-frame close may be reported as
            // protocol/transport closure. No server error text is exposed.
            let _ = server.run_connection(tcp).await;
            Ok::<(), std::io::Error>(())
        };
        let client_job = async {
            let tcp = TcpStream::connect(endpoint).await?;
            let result = timeout(
                Duration::from_secs(6),
                client(tcp, server_name, trust_root, password, audit.clone(), None),
            )
            .await?;
            if matches!(mode, Mode::Hybrid)
                && server_name == HOST
                && password == PASSWORD
                && let Err(ref error) = result
            {
                eprintln!("synthetic positive failure: {error:#}");
            }
            Ok::<bool, anyhow::Error>(result.is_ok())
        };
        let (server_result, client_result) =
            timeout(DEADLINE, async { tokio::join!(server_job, client_job) }).await?;
        server_result?;
        Ok((client_result?, audit))
    }

    // High-level IronRDP server has an internal network client. Run this
    // synthetic suite only inside an egress-disabled execution environment.
    #[tokio::test]
    #[ignore = "source-only first-frame fixture; run in loopback-only no-egress environment after dependency audit"]
    async fn strict_nla_auth_and_first_frame() {
        let (ok, audit) = run_case(Mode::Hybrid, HOST, true, PASSWORD).await.unwrap();
        assert!(ok);
        assert_eq!(audit.accepted.load(Ordering::SeqCst), 1);
        assert_eq!(audit.frames.load(Ordering::SeqCst), 1);
        assert_eq!(audit.unexpected_network.load(Ordering::SeqCst), 0);
        assert_eq!(audit.client_phase.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    #[ignore = "run only in loopback-only no-egress environment after dependency audit"]
    async fn strict_rejections_before_first_frame() {
        for (mode, name, trust, password, phase) in [
            (Mode::Hybrid, "other.invalid", true, PASSWORD, 1),
            (Mode::Hybrid, HOST, false, PASSWORD, 1),
            (Mode::Hybrid, HOST, true, "wrong-fixture-password", 2),
            (Mode::TlsOnly, HOST, true, PASSWORD, 0),
            (Mode::Legacy, HOST, true, PASSWORD, 0),
        ] {
            let (ok, audit) = run_case(mode, name, trust, password).await.unwrap();
            assert!(!ok);
            assert_eq!(audit.accepted.load(Ordering::SeqCst), 0);
            assert_eq!(audit.frames.load(Ordering::SeqCst), 0);
            assert_eq!(audit.unexpected_network.load(Ordering::SeqCst), 0);
            assert_eq!(audit.client_phase.load(Ordering::SeqCst), phase);
        }
    }
    #[derive(Clone)]
    struct AdapterInputRecorder(Arc<std::sync::Mutex<Vec<(u16, u16)>>>);
    impl ironrdp_server::RdpServerInputHandler for AdapterInputRecorder {
        fn keyboard(&mut self, _: ironrdp_server::KeyboardEvent) {
            self.0.lock().unwrap().push((u16::MAX, u16::MAX));
        }
        fn mouse(&mut self, event: ironrdp_server::MouseEvent) {
            let value = match event {
                ironrdp_server::MouseEvent::Move { x, y } => (x, y),
                _ => (u16::MAX, u16::MAX),
            };
            let mut events = self.0.lock().unwrap();
            if events.len() < 8 {
                events.push(value);
            }
        }
    }
    async fn adapter_case(case: usize, direct: bool) -> Result<()> {
        use crate::session_adapter as a;
        use sha2::{Digest, Sha256};
        use zeroize::Zeroizing;
        let audit = Arc::new(Audit::default());
        let supplied = Arc::new(AtomicUsize::new(0));
        let identity = make_identity()?;
        let pin: [u8; 32] = Sha256::digest(identity.certificate.as_ref()).into();
        let root = if case == 3 {
            make_ca()?.0.der().clone()
        } else {
            identity.root.clone()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = listener.local_addr()?;
        let builder = RdpServer::builder().with_addr(endpoint);
        let builder = if case == 4 {
            builder.with_tls(tls_server(&identity)?)
        } else {
            builder.with_hybrid(
                tls_server(&identity)?,
                leaf_public_key(&identity.certificate)?,
            )
        };
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut server = builder
            .with_input_handler(AdapterInputRecorder(recorded.clone()))
            .with_display_handler(Display(audit.clone()))
            .with_max_request_size(RDP_MAX_PDU as u32)
            .with_negotiation_timeout(Duration::from_secs(5))
            .with_credential_validator(Some(Arc::new(Validator(audit.clone()))))
            .build();
        server.set_credssp_backend(CredsspBackend::Rust);
        server.set_credentials(Some(ServerCredentials {
            username: USER.into(),
            password: PASSWORD.into(),
            domain: None,
        }));
        drop(identity);
        enum Attempt {
            Fixture(a::SessionAttempt),
            #[cfg(feature = "reviewed-direct-dial")]
            Direct(a::DirectSessionAttempt),
        }
        let mut owner = a::SessionOwner::default();
        let identity_text = if case == 2 { "other.invalid" } else { HOST }.to_owned();
        let fingerprint = if case == 1 { [1; 32] } else { pin };
        let attempt = if direct {
            #[cfg(feature = "reviewed-direct-dial")]
            {
                let review = a::DirectEndpointReview::new(
                    endpoint,
                    identity_text,
                    vec![root],
                    fingerprint,
                    (WIDTH, HEIGHT),
                    a::Access::Interactive,
                    a::Mode::NlaOnly,
                    Duration::from_secs(8),
                )
                .unwrap();
                assert_eq!(review.summary().route(), a::Route::ReviewedDirect);
                Attempt::Direct(owner.reserve_direct(review.confirm()).unwrap())
            }
            #[cfg(not(feature = "reviewed-direct-dial"))]
            {
                bail!("direct adapter feature not enabled")
            }
        } else {
            let review = a::EndpointReview::new(
                endpoint,
                identity_text,
                vec![root],
                fingerprint,
                (WIDTH, HEIGHT),
                a::Access::Interactive,
                a::Mode::NlaOnly,
                Duration::from_secs(8),
            )
            .unwrap();
            assert_eq!(review.summary().route(), a::Route::SuppliedLoopbackFixture);
            Attempt::Fixture(owner.reserve(review.confirm()).unwrap())
        };
        let server_job = async move {
            let (tcp, _) = listener.accept().await?;
            drop(listener);
            let _ = server.run_connection(tcp).await;
            Ok::<_, anyhow::Error>(())
        };
        let client_job = async {
            let supplied = supplied.clone();
            let supply = move |proof: a::CredentialReview| async move {
                assert_eq!(proof.summary().endpoint(), endpoint);
                assert_eq!(proof.summary().leaf_fingerprint(), pin);
                assert_eq!(
                    proof.summary().route(),
                    if direct {
                        a::Route::ReviewedDirect
                    } else {
                        a::Route::SuppliedLoopbackFixture
                    }
                );
                supplied.fetch_add(1, Ordering::SeqCst);
                if case == 6 {
                    std::future::pending::<()>().await;
                }
                a::RdpCredential::new(
                    Zeroizing::new(USER.into()),
                    Zeroizing::new(if case == 5 { "bad" } else { PASSWORD }.into()),
                )
            };
            let receipt = match attempt {
                Attempt::Fixture(attempt) => {
                    attempt
                        .run(TcpStream::connect(endpoint).await?, supply)
                        .await
                }
                #[cfg(feature = "reviewed-direct-dial")]
                Attempt::Direct(attempt) => attempt.run(supply).await,
            };
            Ok::<_, anyhow::Error>(receipt)
        };
        let control = async {
            if case == 6 {
                let until = tokio::time::Instant::now() + Duration::from_secs(5);
                while supplied.load(Ordering::SeqCst) == 0 {
                    ensure!(
                        tokio::time::Instant::now() < until,
                        "post-TLS credential callback did not arrive"
                    );
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                owner.cancel_current();
                return Ok::<_, anyhow::Error>(());
            }
            if case != 0 {
                return Ok::<_, anyhow::Error>(());
            }
            let until = tokio::time::Instant::now() + Duration::from_secs(5);
            let first = loop {
                if let Some(f) = owner.take_latest() {
                    break f;
                }
                ensure!(
                    tokio::time::Instant::now() < until,
                    "adapter first-frame timeout"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            ensure!(
                first
                    .rgba()
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .enumerate()
                    .all(|(i, p)| p[..3]
                        == if i % usize::from(WIDTH) < usize::from(WIDTH) / 2 {
                            [255, 0, 0]
                        } else {
                            [0, 0, 255]
                        })
            );
            ensure!(owner.frame_is_current(&first));
            ensure!(
                owner
                    .submit(&first, a::ManualInput::Move { x: 23, y: 31 })
                    .is_none()
            );
            ensure!(owner.enable_reviewed_input(&first));
            let id = owner
                .submit(&first, a::ManualInput::Move { x: 23, y: 31 })
                .unwrap();
            loop {
                if let Some(receipt) = owner.take_input_receipt() {
                    ensure!(receipt == a::InputReceipt::WrittenLocal(id));
                    break;
                }
                ensure!(tokio::time::Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            loop {
                if !recorded.lock().unwrap().is_empty() {
                    break;
                }
                ensure!(tokio::time::Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            ensure!(&*recorded.lock().unwrap() == &[(23, 31)]);
            audit.advance.store(1, Ordering::SeqCst);
            let second = loop {
                if let Some(f) = owner.take_latest() {
                    break f;
                }
                ensure!(tokio::time::Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            ensure!(!owner.frame_is_current(&first));
            ensure!(owner.frame_is_current(&second));
            ensure!(
                second.rgba().as_chunks::<4>().0[16 * usize::from(WIDTH) + 16][..3] == [0, 255, 0]
            );
            owner.cancel_current();
            ensure!(owner.take_latest().is_none());
            Ok(())
        };
        let (server, receipt, control) = timeout(DEADLINE, async {
            tokio::join!(server_job, client_job, control)
        })
        .await?;
        server?;
        control?;
        let receipt = receipt?;
        if case == 0 {
            ensure!(receipt.end() == a::SessionEnd::Stopped);
            ensure!(supplied.load(Ordering::SeqCst) == 1);
            ensure!(audit.accepted.load(Ordering::SeqCst) == 1);
        } else if case == 6 {
            ensure!(receipt.end() == a::SessionEnd::Stopped);
            ensure!(supplied.load(Ordering::SeqCst) == 1);
            ensure!(audit.accepted.load(Ordering::SeqCst) == 0);
        } else {
            ensure!(matches!(receipt.end(), a::SessionEnd::Failed(_)));
            ensure!(supplied.load(Ordering::SeqCst) == usize::from(case == 5));
            ensure!(audit.accepted.load(Ordering::SeqCst) == 0);
        }
        ensure!(owner.take_latest().is_none() && owner.release_joined(receipt));
        Ok(())
    }
    #[tokio::test]
    #[ignore = "adapter synthetic loopback only, no egress"]
    async fn adapter_verified_credential_full_coverage_input_cleanup() {
        adapter_case(0, false).await.unwrap();
    }
    #[tokio::test]
    #[ignore = "adapter synthetic loopback only, no egress"]
    async fn adapter_rejected_tls_mode_and_password_do_not_retrieve_early() {
        for case in 1..=5 {
            adapter_case(case, false).await.unwrap();
        }
    }
    #[cfg(feature = "reviewed-direct-dial")]
    #[tokio::test]
    #[ignore = "reviewed direct-dial synthetic loopback only, no egress"]
    async fn reviewed_direct_dial_same_nla_frame_input_and_rejections() {
        for case in 0..=6 {
            adapter_case(case, true).await.unwrap();
        }
    }
    #[tokio::test]
    #[ignore = "GUI runner synthetic loopback only, no egress/no window"]
    async fn gui_runner_owned_frame_witness_and_terminal_scope_receipt() {
        use crate::session_adapter as a;
        use sha2::{Digest, Sha256};
        use zeroize::Zeroizing;
        let audit = Arc::new(Audit::default());
        let identity = make_identity().unwrap();
        let pin: [u8; 32] = Sha256::digest(identity.certificate.as_ref()).into();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = listener.local_addr().unwrap();
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut server = RdpServer::builder()
            .with_addr(endpoint)
            .with_hybrid(
                tls_server(&identity).unwrap(),
                leaf_public_key(&identity.certificate).unwrap(),
            )
            .with_input_handler(AdapterInputRecorder(recorded.clone()))
            .with_display_handler(Display(audit.clone()))
            .with_max_request_size(RDP_MAX_PDU as u32)
            .with_negotiation_timeout(Duration::from_secs(5))
            .with_credential_validator(Some(Arc::new(Validator(audit.clone()))))
            .build();
        server.set_credssp_backend(CredsspBackend::Rust);
        server.set_credentials(Some(ServerCredentials {
            username: USER.into(),
            password: PASSWORD.into(),
            domain: None,
        }));
        let review = a::EndpointReview::new(
            endpoint,
            HOST.into(),
            vec![identity.root.clone()],
            pin,
            (WIDTH, HEIGHT),
            a::Access::Interactive,
            a::Mode::NlaOnly,
            Duration::from_secs(8),
        )
        .unwrap();
        drop(identity);
        let mut owner = a::SessionOwner::default();
        let (mut handle, runner) = owner.reserve(review.confirm()).unwrap().into_gui_runner();
        let server_job = async move {
            let (tcp, _) = listener.accept().await.unwrap();
            drop(listener);
            let _ = server.run_connection(tcp).await;
        };
        let worker = async {
            runner
                .run(TcpStream::connect(endpoint).await.unwrap(), |_| async {
                    a::RdpCredential::new(
                        Zeroizing::new(USER.into()),
                        Zeroizing::new(PASSWORD.into()),
                    )
                })
                .await;
        };
        let ui = async {
            let until = tokio::time::Instant::now() + Duration::from_secs(5);
            let frame = loop {
                match handle.poll_frame(&owner) {
                    a::FramePoll::Frame(f) => break f,
                    a::FramePoll::Retired => panic!("retired before first frame"),
                    a::FramePoll::Empty => {
                        assert!(tokio::time::Instant::now() < until);
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            };
            let (witness, rgba) = frame.into_render_parts();
            assert_eq!(rgba.len(), BYTES);
            assert!(handle.frame_witness_is_current(&owner, &witness));
            assert!(
                handle
                    .submit_manual_witness(&owner, &witness, a::ManualInput::Move { x: 23, y: 31 })
                    .is_err()
            );
            assert!(handle.grant_manual_witness(&owner, &witness));
            let id = handle
                .submit_manual_witness(&owner, &witness, a::ManualInput::Move { x: 23, y: 31 })
                .unwrap();
            loop {
                match handle.poll_input(&owner, id) {
                    a::InputPoll::WrittenLocally => break,
                    a::InputPoll::Unconfirmed => panic!("input failed"),
                    a::InputPoll::Pending => {
                        assert!(tokio::time::Instant::now() < until);
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            }
            while recorded.lock().unwrap().is_empty() {
                assert!(tokio::time::Instant::now() < until);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(&*recorded.lock().unwrap(), &[(23, 31)]);
            assert!(handle.revoke_manual(&owner));
            assert!(
                handle
                    .submit_manual_witness(&owner, &witness, a::ManualInput::Move { x: 1, y: 1 })
                    .is_err()
            );
            handle.request_stop();
            assert_eq!(
                handle
                    .join_bounded(tokio::time::sleep(Duration::from_secs(2)))
                    .await
                    .unwrap(),
                a::SessionEnd::Stopped
            );
            assert!(handle.release_joined(&mut owner));
            assert!(!handle.frame_witness_is_current(&owner, &witness));
        };
        timeout(DEADLINE, async { tokio::join!(server_job, worker, ui) })
            .await
            .unwrap();
        assert_eq!(audit.accepted.load(Ordering::SeqCst), 1);
    }
}
