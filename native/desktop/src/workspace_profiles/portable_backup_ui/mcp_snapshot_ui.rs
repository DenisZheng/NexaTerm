//! Explicit offline disclosure only, sharing the portable panel's visibility,
//! chooser identity, close barrier and mutually exclusive profile selection.
use super::*;
use session_core::{
    mcp_protocol::MAX_ROWS,
    profiles::mcp_export::{Destination, ExportError, ExportReview},
};

pub(in crate::workspace_profiles) struct McpUi {
    pub(super) ticket: Ticket,
    phase: Phase,
}
enum Phase {
    Select {
        rows: Vec<SavedProfile>,
        selected: BTreeSet<ProfileId>,
        page: usize,
        recipient: Entity<InputState>,
        seconds: u16,
    },
    Review {
        review: Box<ExportReview>,
        destination: Option<Destination>,
        choosing: bool,
    },
    Writing,
}
impl McpUi {
    pub(super) fn writing(&self) -> bool {
        matches!(self.phase, Phase::Writing)
    }
    fn choosing(&self) -> bool {
        matches!(self.phase, Phase::Review { choosing: true, .. })
    }
}
fn error_text(error: ExportError) -> &'static str {
    match error {
        ExportError::NeedSavedCatalog => "需要已保存的原生 V5 或 V6 连接库。",
        ExportError::Stale => "连接库已变化或不可核对；重新选择。",
        ExportError::InvalidSelection => {
            "请明确选中 1–64 个有效 SSH 连接；不接受重复或不支持的字段。"
        }
        ExportError::Declined => "未确认导出。",
        ExportError::Snapshot(_) => "无法生成有效的离线快照。",
        ExportError::File(e) => match e {
            BackupFileError::InvalidPath => "请选择绝对普通 .nxpmcp 文件路径。",
            BackupFileError::UnsafeFile => "拒绝链接、重解析点或特殊文件。",
            BackupFileError::Unavailable => "不能安全访问选择的位置。",
            BackupFileError::Changed => "目标目录已变化，请重新选择。",
            BackupFileError::Limit => "快照超出 128 KiB 限制。",
            BackupFileError::InvalidEnvelope => "文件格式无效。",
            BackupFileError::Occupied => "目标已经存在；不会覆盖。",
            BackupFileError::WriteUnknown => {
                "写入未经确认，可能留下部分或完整明文；请手工核对，不自动删除或重试。"
            }
        },
    }
}
impl Workspace {
    pub(super) fn begin_mcp_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.profiles.selection_idle() {
            return;
        }
        let Some(context) = self.profile_test_context(window) else {
            return;
        };
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        let rows = store.search_records("").into_iter().cloned().collect();
        let recipient =
            cx.new(|cx| InputState::new(window, cx).placeholder("明确的本地 MCP 客户端名称"));
        self.profiles.message = None;
        self.invalidate_owner_transition(window);
        self.profiles.portable_backup = BackupUi::Mcp(Box::new(McpUi {
            ticket: Ticket::new(context),
            phase: Phase::Select {
                rows,
                selected: BTreeSet::new(),
                page: 0,
                recipient,
                seconds: 300,
            },
        }));
        cx.notify();
    }
    pub(super) fn poll_mcp_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let BackupUi::Mcp(d) = &self.profiles.portable_backup else {
            return;
        };
        if !d.writing()
            && (self.profile_import_context(window) != Some(d.ticket.context)
                || (!d.choosing() && !window.is_window_active()))
        {
            self.backup_fail("MCP 离线快照审阅已撤销，未写入。", window, cx);
        }
    }
    fn review_mcp_snapshot(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Mcp(d) = &self.profiles.portable_backup else {
            return;
        };
        let Phase::Select {
            rows,
            selected,
            recipient,
            seconds,
            ..
        } = &d.phase
        else {
            return;
        };
        let field = recipient.read(cx);
        if field.is_composing() {
            return;
        }
        let recipient = field.text().to_string();
        let chosen = rows
            .iter()
            .filter(|r| selected.contains(&r.id))
            .cloned()
            .collect::<Vec<_>>();
        let Some(store) = self.profiles.store.as_ref() else {
            return;
        };
        match store.review_mcp_export(&chosen, recipient, *seconds) {
            Ok(review) => {
                self.profiles.message = None;
                self.profiles.portable_backup = BackupUi::Mcp(Box::new(McpUi {
                    ticket: Ticket::new(ticket.context),
                    phase: Phase::Review {
                        review: Box::new(review),
                        destination: None,
                        choosing: false,
                    },
                }));
                cx.notify();
            }
            Err(e) => {
                self.profiles.message = Some(error_text(e).into());
                cx.notify();
            }
        }
    }
    fn choose_mcp_destination(
        &mut self,
        ticket: &Ticket,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        let BackupUi::Mcp(d) = &mut self.profiles.portable_backup else {
            return;
        };
        let Phase::Review {
            destination,
            choosing,
            ..
        } = &mut d.phase
        else {
            return;
        };
        if *choosing || destination.is_some() {
            return;
        }
        *choosing = true;
        let folder = std::env::home_dir().or_else(|| std::env::current_dir().ok());
        let selected = cx.prompt_for_new_path(
            folder.as_deref().unwrap_or(std::path::Path::new("")),
            Some("nexaterm-offline.nxpmcp"),
        );
        let ticket = ticket.clone();
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |this, cx| {
            let selected = selected.await;
            let current = this
                .update_in(cx, |this, window, _| {
                    this.backup_current(&ticket, window, false)
                        && matches!(&this.profiles.portable_backup,BackupUi::Mcp(d) if d.choosing())
                })
                .unwrap_or(false);
            if !current {
                return;
            }
            let result = match selected {
                Ok(Ok(Some(path))) => {
                    executor
                        .spawn(async move { Destination::review(&path) })
                        .await
                }
                _ => Err(ExportError::Declined),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.backup_current(&ticket, window, false) {
                    return;
                }
                let BackupUi::Mcp(d) = &mut this.profiles.portable_backup else {
                    return;
                };
                let Phase::Review {
                    destination,
                    choosing,
                    ..
                } = &mut d.phase
                else {
                    return;
                };
                if !*choosing {
                    return;
                }
                *choosing = false;
                match result {
                    Ok(dest) => {
                        *destination = Some(dest);
                        d.ticket = Ticket::new(ticket.context);
                        cx.notify();
                    }
                    Err(e) => {
                        this.profiles.message = Some(error_text(e).into());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn write_mcp_snapshot(&mut self, ticket: &Ticket, window: &mut Window, cx: &mut Context<Self>) {
        if !self.backup_current(ticket, window, true) {
            return;
        }
        if !matches!(&self.profiles.portable_backup,BackupUi::Mcp(d) if matches!(&d.phase,Phase::Review{destination:Some(_),choosing:false,..}))
        {
            return;
        }
        let BackupUi::Mcp(d) = std::mem::take(&mut self.profiles.portable_backup) else {
            return;
        };
        let Phase::Review {
            review,
            destination: Some(destination),
            ..
        } = d.phase
        else {
            return;
        };
        let ticket = Ticket::new(ticket.context);
        self.profiles.portable_backup = BackupUi::Mcp(Box::new(McpUi {
            ticket: ticket.clone(),
            phase: Phase::Writing,
        }));
        let executor = cx.background_executor().clone();
        cx.spawn_in(window,async move|this,cx|{
            let result=executor.spawn(async move{(*review).write(destination,true)}).await;
            let _=this.update_in(cx,|this,_,cx|{
                if !matches!(&this.profiles.portable_backup,BackupUi::Mcp(d) if d.writing()&&d.ticket.same(&ticket)){return;}
                this.profiles.portable_backup=BackupUi::Idle;
                this.profiles.message=Some(match result{
                    Ok(r)=>format!("MCP 离线明文快照已创建：{}；SHA256 {}；UTC Unix 到期秒 {}。未选择、确认实际原生读取器路径，因此不生成启动命令或参数，也未启动任何进程或服务。",r.file.path.display(),r.file.sha256,r.expires_at),
                    Err(ExportError::File(BackupFileError::WriteUnknown))=>"文件写入未经确认，可能留下部分或完整明文；请手工核对，不自动删除、重试或启动。".into(),
                    Err(e)=>error_text(e).into(),
                });
                cx.notify();
            });
        }).detach();
        cx.notify();
    }
    pub(super) fn render_mcp_snapshot(&self, d: &McpUi, cx: &Context<Self>) -> Div {
        let close = d.ticket.clone();
        let base=div().flex().flex_col().gap_2().p_1()
            .child(div().flex().gap_1().child(div().flex_1().child("MCP 离线快照")).child(Button::new("mcp-cancel").small().ghost().label("取消").disabled(d.writing()).on_click(cx.listener(move|this,_,window,cx|this.cancel_backup(&close,window,cx)))))
            .child(div().text_xs().child("仅选中 SSH 名称、ID、主机、端口及用户名；无指纹、凭据或终端数据。明文文件，请仅保存在私人本地目录（Windows继承目录ACL）。到期只限制原生读取器，复制可在到期前重放；无法实时撤销或收回已复制数据。不会启动服务。"))
            .children(self.profiles.message.iter().map(|m|div().text_xs().child(m.clone())));
        match &d.phase {
            Phase::Writing => base.child("正在独占创建并复核明文文件，请等待明确收据。"),
            Phase::Review {
                review,
                destination,
                choosing,
            } => {
                let t = d.ticket.clone();
                let write = t.clone();
                base.child(format!(
                    "本地客户端：{}；连接库快照 {}；从确认时起最多 {} 秒有效。",
                    review.recipient(),
                    review.revision().map_or_else(
                        || "V5（内容相等核对）".to_owned(),
                        |r| format!("V6 修订 {r}")
                    ),
                    review.ttl_seconds()
                ))
                .child(
                    div().text_xs().children(
                        review
                            .preview()
                            .lines()
                            .map(|line| div().child(line.to_owned())),
                    ),
                )
                .child(if let Some(dest) = destination {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(format!("将创建：{}", dest.path().display()))
                        .child(
                            Button::new("mcp-write")
                                .small()
                                .label("确认披露上述明文并独占创建文件")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.write_mcp_snapshot(&write, window, cx)
                                })),
                        )
                } else {
                    div().child(
                        Button::new("mcp-demand-path")
                            .small()
                            .label("选择新 .nxpmcp 文件")
                            .disabled(*choosing)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.choose_mcp_destination(&t, window, cx)
                            })),
                    )
                })
            }
            Phase::Select {
                rows,
                selected,
                page,
                recipient,
                seconds,
            } => {
                let t = d.ticket.clone();
                let count = rows.len();
                let page = *page;
                base.child(Input::new(recipient).small())
                    .child(div().text_xs().child(format!(
                        "已选 {} / 最多 {MAX_ROWS} 项，页 {}。",
                        selected.len(),
                        page + 1
                    )))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .children([60u16, 300, 600].into_iter().map(|value| {
                                let t = t.clone();
                                Button::new(("mcp-ttl", usize::from(value)))
                                    .small()
                                    .label(format!(
                                        "{} {}s",
                                        if *seconds == value { "✓" } else { "□" },
                                        value
                                    ))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !this.backup_current(&t, window, true) {
                                            return;
                                        }
                                        if let BackupUi::Mcp(d) = &mut this.profiles.portable_backup
                                            && let Phase::Select { seconds, .. } = &mut d.phase
                                        {
                                            *seconds = value;
                                            d.ticket = Ticket::new(t.context);
                                            cx.notify();
                                        }
                                    }))
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .children([false, true].into_iter().map(|next| {
                                let t = t.clone();
                                Button::new(("mcp-page", usize::from(next)))
                                    .small()
                                    .label(if next { "下页" } else { "上页" })
                                    .disabled(if next {
                                        (page + 1) * PAGE >= count
                                    } else {
                                        page == 0
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if !this.backup_current(&t, window, true) {
                                            return;
                                        }
                                        if let BackupUi::Mcp(d) = &mut this.profiles.portable_backup
                                            && let Phase::Select { page, .. } = &mut d.phase
                                        {
                                            *page = if next {
                                                page.saturating_add(1)
                                            } else {
                                                page.saturating_sub(1)
                                            };
                                            d.ticket = Ticket::new(t.context);
                                            cx.notify();
                                        }
                                    }))
                            })),
                    )
                    .children(rows.iter().enumerate().skip(page * PAGE).take(PAGE).map(
                        |(i, row)| {
                            let t = t.clone();
                            let id = row.id.clone();
                            let on = selected.contains(&id);
                            Button::new(("mcp-profile", i))
                                .small()
                                .ghost()
                                .label(format!(
                                    "{} {} · {}@{}",
                                    if on { "✓" } else { "□" },
                                    row.profile.label,
                                    row.profile.user,
                                    row.profile.address
                                ))
                                .disabled(!on && selected.len() >= MAX_ROWS)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !this.backup_current(&t, window, true) {
                                        return;
                                    }
                                    if let BackupUi::Mcp(d) = &mut this.profiles.portable_backup
                                        && let Phase::Select { selected, .. } = &mut d.phase
                                    {
                                        if on {
                                            selected.remove(&id);
                                        } else if selected.len() < MAX_ROWS {
                                            selected.insert(id.clone());
                                        }
                                        d.ticket = Ticket::new(t.context);
                                        cx.notify();
                                    }
                                }))
                        },
                    ))
                    .child(
                        Button::new("mcp-review")
                            .small()
                            .label("审阅完整明文投影")
                            .disabled(selected.is_empty())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.review_mcp_snapshot(&t, window, cx)
                            })),
                    )
            }
        }
    }
}
