//! Read-only saved Telnet picker. Management is available solely through
//! standalone Session Templates. Selection still only prepares inert config.
use super::*;
use session_core::profiles::protocol_templates::{
    ProtocolDraft, ProtocolKind, ProtocolStore, ProtocolTemplate,
};
use std::{
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

pub(super) struct Catalog {
    token: Rc<()>,
    pending: Option<Receiver<std::io::Result<ProtocolStore>>>,
    store: Option<ProtocolStore>,
    notice: Option<&'static str>,
}
impl Workspace {
    fn saved_picker_live(
        &self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        w: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.telnet_setup_live(panel, w, cx)
            && self.telnet_setup.as_ref().is_some_and(|p| {
                p.review.is_none()
                    && p.saved.is_none()
                    && p.catalog
                        .as_ref()
                        .is_some_and(|c| Rc::ptr_eq(&c.token, catalog))
            })
    }
    fn open_catalog(&mut self, panel: &Rc<()>, w: &mut Window, cx: &mut Context<Self>) {
        if !self.telnet_setup_live(panel, w, cx) || self.protocol_template_commit.is_some() {
            return;
        }
        let p = self.telnet_setup.as_mut().unwrap();
        if p.saved.is_some() || p.review.is_some() || p.catalog.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let started = thread::Builder::new()
            .name("native-telnet-template-read".into())
            .spawn(move || {
                let _ = tx.send(ProtocolStore::open());
            })
            .is_ok();
        p.catalog = Some(Catalog {
            token: Rc::new(()),
            pending: started.then_some(rx),
            store: None,
            notice: (!started).then_some("无法读取协议模板。"),
        });
        cx.notify();
    }
    pub(super) fn poll_catalog(&mut self, cx: &mut Context<Self>) {
        if let Some(c) = self.telnet_setup.as_mut().and_then(|p| p.catalog.as_mut())
            && let Some(rx) = &c.pending
        {
            match rx.try_recv() {
                Ok(Ok(store)) => {
                    c.store = Some(store);
                    c.pending = None;
                    cx.notify();
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    c.pending = None;
                    c.notice = Some("模板读取失败；保留原文件。");
                    cx.notify();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }
    pub(super) fn invalidate_saved_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = self.telnet_setup.as_mut()
            && p.catalog.take().is_some()
        {
            cx.notify();
        }
    }
    fn choose_saved(
        &mut self,
        panel: &Rc<()>,
        catalog: &Rc<()>,
        row: &ProtocolTemplate,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.saved_picker_live(panel, catalog, w, cx) {
            return;
        }
        let p = self.telnet_setup.as_mut().unwrap();
        let Some(store) = p.catalog.as_ref().and_then(|c| c.store.as_ref()) else {
            return;
        };
        let Ok(prepared) = store.prepare(row) else {
            p.notice = Some("模板已变化；关闭选择器后重新读取。");
            cx.notify();
            return;
        };
        let ProtocolDraft::Telnet(config) = prepared.draft() else {
            return;
        };
        p.saved = Some((row.label().to_owned(), config.clone(), prepared));
        p.catalog = None;
        p.notice = None;
        p.scope.focus(w, cx);
        cx.notify();
    }
    pub(super) fn render_catalog(&self, p: &TelnetSetup, cx: &Context<Self>) -> AnyElement {
        let panel = p.ticket.clone();
        let Some(c) = &p.catalog else {
            return Button::new("telnet-template-open")
                .small()
                .label("选择本机 Telnet 模板")
                .disabled(self.protocol_template_commit.is_some())
                .on_click(cx.listener(move |this, _, w, cx| this.open_catalog(&panel, w, cx)))
                .into_any_element();
        };
        let catalog = c.token.clone();
        let closepanel = panel.clone();
        let closecatalog = catalog.clone();
        let mut body = div()
            .flex()
            .flex_col()
            .gap_1()
            .child("本机 Telnet 模板 · 管理：会话模板")
            .child(
                Button::new("telnet-template-close")
                    .small()
                    .label("关闭选择器")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.telnet_setup_matches(&closepanel)
                            && let Some(p) = this.telnet_setup.as_mut()
                            && p.catalog
                                .as_ref()
                                .is_some_and(|c| Rc::ptr_eq(&c.token, &closecatalog))
                        {
                            p.catalog = None;
                            cx.notify();
                        }
                    })),
            )
            .children(c.notice);
        let Some(store) = &c.store else {
            return body
                .child(if c.pending.is_some() {
                    "读取中…"
                } else {
                    "目录不可用。"
                })
                .into_any_element();
        };
        let rows: Vec<_> = store
            .templates()
            .iter()
            .filter(|r| r.kind() == ProtocolKind::Telnet)
            .collect();
        if rows.is_empty() {
            body = body.child("没有本机 Telnet 模板。");
        }
        for (i, row) in rows.into_iter().enumerate() {
            let Ok(ProtocolDraft::Telnet(config)) = row.preview() else {
                continue;
            };
            let (panel, catalog, row) = (panel.clone(), catalog.clone(), row.clone());
            body = body.child(
                Button::new(("telnet-template-row", i))
                    .small()
                    .label(format!(
                        "{} · {} · Enter {} · Backspace {}",
                        row.label(),
                        config.authority(),
                        enter_label(config.enter()),
                        backspace_label(config.backspace())
                    ))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.choose_saved(&panel, &catalog, &row, w, cx)
                    })),
            );
        }
        body.into_any_element()
    }
}
