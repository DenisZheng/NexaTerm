//! Device-local RDP/VNC template selection. The saved metadata is inert;
//! an explicit freshly probed runner/path/version and final review remain
//! mandatory. No client execution or credential/path persistence here.
use super::*;
use session_core::profiles::protocol_templates::{
    ExternalDraft, PreparedProtocolTemplate, ProtocolDraft, ProtocolKind, ProtocolStore,
    ProtocolTemplate,
};

pub(super) enum Saved {
    Loading(Receiver<std::io::Result<ProtocolStore>>),
    Directory(ProtocolStore),
    Selected {
        label: String,
        prepared: PreparedProtocolTemplate,
    },
    Failed,
}
impl Saved {
    pub(super) fn draft(&self) -> Option<&ExternalDraft> {
        match self {
            Self::Selected { prepared, .. } => match prepared.draft() {
                ProtocolDraft::External(draft) => Some(draft),
                _ => None,
            },
            _ => None,
        }
    }
}

fn probe() -> Option<Receiver<Vec<RunnerProbe>>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("nexaterm-saved-runner-probe".into())
        .spawn(move || {
            let _ = tx.send(probe_runners());
        })
        .ok()
        .map(|_| rx)
}

pub(super) fn confirmed_saved(
    prepared: PreparedProtocolTemplate,
    raw: &Raw,
    kind: RunnerKind,
) -> bool {
    matches!(prepared.confirm_current(), Ok(ProtocolDraft::External(draft))
        if Some(draft.protocol())==raw.protocol && draft.host()==raw.host
        && Some(draft.port())==raw.port() && draft.accepts_runner(kind))
}

impl ExternalDesktopPanel {
    pub(super) fn accepts_saved_runner(&self, kind: RunnerKind) -> bool {
        self.saved.as_ref().is_none_or(|saved| {
            saved
                .draft()
                .is_some_and(|draft| draft.accepts_runner(kind))
        })
    }
    pub(super) fn saved_ready(&self) -> bool {
        self.saved
            .as_ref()
            .is_none_or(|saved| saved.draft().is_some())
    }
    pub(super) fn reset_choices(&mut self) {
        self.choice_epoch = Rc::new(());
        self.selected = None;
        self.tiger_version = None;
        self.review = None;
    }
    pub(super) fn refresh_saved_probe(&mut self) {
        self.reset_choices();
        self.probes.clear();
        self.probing = probe();
        self.notice = self
            .probing
            .is_none()
            .then_some(M::ExternalSavedProbeFailed);
    }
}

impl Workspace {
    pub(super) fn invalidate_saved_external(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.external_desktop.as_mut()
            && p.run.is_none()
            && p.saved
                .as_ref()
                .is_some_and(|saved| !matches!(saved, Saved::Failed))
        {
            p.saved = Some(Saved::Failed);
            p.reset_choices();
            p.probing = None;
            p.probes.clear();
            cx.notify();
        }
    }
    fn open_saved_external(
        &mut self,
        panel: &Rc<()>,
        epoch: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.external_setup_live(panel, w, cx) {
            return;
        }
        let p = self.external_desktop.as_mut().unwrap();
        if !Rc::ptr_eq(&p.choice_epoch, epoch) || p.saved.is_some() || p.review.is_some() {
            return;
        }
        p.reset_choices();
        p.probing = None;
        p.probes.clear();
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("nexaterm-external-template-read".into())
            .spawn(move || {
                let _ = tx.send(ProtocolStore::open());
            })
            .is_ok();
        p.saved = Some(if started {
            Saved::Loading(rx)
        } else {
            Saved::Failed
        });
        p.notice = None;
        cx.notify();
    }
    pub(super) fn poll_saved_external(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.external_desktop.as_mut()
            && let Some(Saved::Loading(rx)) = &p.saved
        {
            match rx.try_recv() {
                Ok(Ok(store)) => {
                    p.saved = Some(Saved::Directory(store));
                    cx.notify();
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    p.saved = Some(Saved::Failed);
                    cx.notify();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }
    fn choose_saved_external(
        &mut self,
        panel: &Rc<()>,
        epoch: &Rc<()>,
        row: &ProtocolTemplate,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.external_setup_live(panel, w, cx) {
            return;
        }
        let p = self.external_desktop.as_mut().unwrap();
        if !Rc::ptr_eq(&p.choice_epoch, epoch) || p.review.is_some() {
            return;
        }
        let Some(Saved::Directory(store)) = &p.saved else {
            return;
        };
        let Ok(prepared) = store.prepare(row) else {
            p.saved = Some(Saved::Failed);
            p.reset_choices();
            cx.notify();
            return;
        };
        let ProtocolDraft::External(draft) = prepared.draft() else {
            return;
        };
        p.protocol = Some(draft.protocol());
        p.saved = Some(Saved::Selected {
            label: row.label().to_owned(),
            prepared,
        });
        // Never reuse previous manual or saved probes/selections. The new
        // probe is metadata-only, and each later runner click is epoch-bound.
        p.refresh_saved_probe();
        cx.notify();
    }
    fn detach_saved_external(
        &mut self,
        panel: &Rc<()>,
        epoch: &Rc<()>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.external_setup_live(panel, w, cx) {
            return;
        }
        let p = self.external_desktop.as_mut().unwrap();
        if !Rc::ptr_eq(&p.choice_epoch, epoch) || p.saved.is_none() || p.review.is_some() {
            return;
        }
        p.saved = None;
        p.protocol = None;
        p.host.update(cx, |field, cx| field.set_value("", w, cx));
        p.port.update(cx, |field, cx| field.set_value("", w, cx));
        p.refresh_saved_probe();
        cx.notify();
    }
    pub(super) fn render_saved_external(
        &self,
        p: &ExternalDesktopPanel,
        cx: &Context<Self>,
    ) -> AnyElement {
        let locale = active(cx).effective;
        let (panel, epoch) = (p.ticket.clone(), p.choice_epoch.clone());
        let Some(saved) = &p.saved else {
            return Button::new("external-template-open")
                .small()
                .label(tr(cx, M::ExternalPickTemplate))
                .on_click(cx.listener(move |this, _, w, cx| {
                    this.open_saved_external(&panel, &epoch, w, cx)
                }))
                .into_any_element();
        };
        let (detach_panel, detach_epoch) = (panel.clone(), epoch.clone());
        let mut d = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(tr(cx, M::ExternalTemplateDirectory))
            .child(
                Button::new("external-template-detach")
                    .small()
                    .label(tr(cx, M::ExternalDetachTemplate))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.detach_saved_external(&detach_panel, &detach_epoch, w, cx)
                    })),
            );
        d = match saved {
            Saved::Loading(_) => d.child(tr(cx, M::ExternalLoadingTemplates)),
            Saved::Failed => d.child(tr(cx, M::ExternalTemplateFailed)),
            Saved::Directory(store) => {
                let rows: Vec<_> = store
                    .templates()
                    .iter()
                    .filter(|row| matches!(row.kind(), ProtocolKind::Rdp | ProtocolKind::Vnc))
                    .collect();
                if rows.is_empty() {
                    d = d.child(tr(cx, M::ExternalNoTemplates));
                }
                for (i, row) in rows.into_iter().enumerate() {
                    let (panel, epoch, row) = (panel.clone(), epoch.clone(), row.clone());
                    let Ok(ProtocolDraft::External(draft)) = row.preview() else {
                        continue;
                    };
                    let text = format!(
                        "{} · {} · {}:{} · {}",
                        row.label(),
                        tr(
                            cx,
                            if draft.protocol() == Protocol::Rdp {
                                M::ExternalSavedRdp
                            } else {
                                M::ExternalSavedVnc
                            }
                        ),
                        draft.host(),
                        draft.port(),
                        draft
                            .desired_runner()
                            .map_or(tr(cx, M::ExternalSelectAtLaunch), |kind| runner_label(
                                kind, locale
                            ))
                    );
                    d = d.child(
                        Button::new(("external-template-row", i))
                            .small()
                            .label(text)
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.choose_saved_external(&panel, &epoch, &row, w, cx)
                            })),
                    );
                }
                d
            }
            Saved::Selected { label, prepared } => {
                if let ProtocolDraft::External(draft) = prepared.draft() {
                    d.child(format!(
                        "{}: {} · {:?} · {}:{}",
                        tr(cx, M::ExternalTemplateLabel),
                        label,
                        draft.protocol(),
                        draft.host(),
                        draft.port()
                    ))
                    .child(format!(
                        "{}: {}",
                        tr(cx, M::ExternalRunnerPreference),
                        draft
                            .desired_runner()
                            .map_or(tr(cx, M::ExternalSelectAtLaunch), |kind| runner_label(
                                kind, locale
                            ))
                    ))
                    .child(tr(cx, M::ExternalTemplateReviewWarning))
                } else {
                    d.child(tr(cx, M::ExternalTemplateInvalid))
                }
            }
        };
        d.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use session_core::profiles::protocol_templates::ProtocolInput;
    #[::core::prelude::v1::test]
    fn saved_external_exact_endpoint_runner_and_revision_no_client_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ProtocolStore::at(dir.path().join("protocol-templates.json")).unwrap();
        let row = store
            .create(
                ProtocolInput::external(
                    "Fixture",
                    Protocol::Vnc,
                    "example.invalid",
                    5900,
                    Some(RunnerKind::TigerVnc),
                )
                .unwrap(),
            )
            .unwrap();
        let raw = Raw {
            protocol: Some(Protocol::Vnc),
            selected: Some(0),
            tiger_version: Some(TigerVncVersion::V1_15),
            host: "example.invalid".into(),
            port: "5900".into(),
        };
        assert!(confirmed_saved(
            store.prepare(&row).unwrap(),
            &raw,
            RunnerKind::TigerVnc
        ));
        assert!(!confirmed_saved(
            store.prepare(&row).unwrap(),
            &raw,
            RunnerKind::WindowsMstsc
        ));
        let mut changed = raw.clone();
        changed.port = "5901".into();
        assert!(!confirmed_saved(
            store.prepare(&row).unwrap(),
            &changed,
            RunnerKind::TigerVnc
        ));
        let stale = store.prepare(&row).unwrap();
        store
            .replace(
                &row,
                ProtocolInput::external("Fixture", Protocol::Vnc, "example.invalid", 5901, None)
                    .unwrap(),
            )
            .unwrap();
        assert!(!confirmed_saved(stale, &raw, RunnerKind::TigerVnc));
    }
}
