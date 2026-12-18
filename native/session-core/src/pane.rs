//! 单窗格连接生命周期。每一代的传输、队列和终端状态只属于该窗格。

use std::sync::Arc;
use terminal_runtime::{Frame, MouseInput, MouseKind, Terminal, Viewport};

use crate::{Connection, Input, PasteError, SendError, Status, Target};

#[derive(Debug, PartialEq, Eq)]
pub enum PaneStatus {
    WaitingForLayout,
    Connecting,
    Connected,
    Disconnecting,
    Closed(Option<u32>),
    Failed(String),
}

impl PaneStatus {
    pub fn can_disconnect(&self) -> bool {
        matches!(
            self,
            Self::WaitingForLayout | Self::Connecting | Self::Connected
        )
    }

    pub fn can_reconnect(&self) -> bool {
        matches!(self, Self::Closed(_) | Self::Failed(_))
    }
}

pub struct PaneSession {
    target: Target,
    state: PaneStatus,
    connection: Option<Connection>,
    frame: Arc<Frame>,
    stop_error: Option<&'static str>,
    notice: Option<PasteError>,
    generation: u64,
}

impl PaneSession {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            state: PaneStatus::WaitingForLayout,
            connection: None,
            frame: blank(Viewport::new(2, 2)),
            stop_error: None,
            notice: None,
            generation: 0,
        }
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

    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn files(&self) -> Result<&crate::sftp::Client, String> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => Ok(&connection.files),
            _ => Err("SSH 尚未连接，无法使用远程文件。".into()),
        }
    }

    /// 首次打开用 "."，后续使用本窗格实际列出的绝对路径。
    pub fn list(&self, path: &str) -> Result<crate::sftp::ListTask, String> {
        self.files()?.list(path)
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

    /// 只从已连接的这一代窗格读取，调用方按代次校验迟到的结果。
    pub fn request_history(&self) -> Result<crate::HistoryRequest, SendError> {
        match (&self.state, &self.connection) {
            (PaneStatus::Connected, Some(connection)) => connection.request_history(),
            _ => Err(SendError::Closed),
        }
    }

    pub fn take_notice(&mut self) -> Option<PasteError> {
        self.notice.take()
    }

    pub fn reconnect(&mut self) -> bool {
        if !self.state.can_reconnect() {
            return false;
        }
        self.generation += 1;
        self.notice = None;
        self.frame = blank(Viewport::new(2, 2));
        self.state = PaneStatus::WaitingForLayout;
        true
    }

    pub fn disconnect(&mut self) -> bool {
        match self.state {
            PaneStatus::WaitingForLayout => self.state = PaneStatus::Closed(None),
            PaneStatus::Connecting | PaneStatus::Connected => self.begin_stop(None),
            _ => return false,
        }
        true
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
        if self.state == PaneStatus::WaitingForLayout {
            let Some(size) = viewport else {
                return false;
            };
            match Connection::start(self.target.clone(), size) {
                Ok(connection) => {
                    self.connection = Some(connection);
                    self.frame = blank(size);
                    self.state = PaneStatus::Connecting;
                }
                Err(_) => self.state = PaneStatus::Failed("无法启动 SSH 后台任务。".into()),
            }
            return true;
        }

        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        let stopping = self.state == PaneStatus::Disconnecting;
        if !stopping && let Some(size) = viewport {
            connection.resize(size);
        }

        // 先观察终态后读取最后的完整快照；手动断开时则冻结断开前已显示的画面。
        let (status, frame) = connection.take_update();
        if stopping {
            if !matches!(status, Some(Status::Closed(_) | Status::Failed(_))) {
                return false;
            }
            self.connection = None;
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
                Status::Closed(code) => PaneStatus::Closed(code),
                Status::Failed(error) => PaneStatus::Failed(error),
            };
            changed |= self.state != next;
            self.state = next;
        }
        if let Some(frame) = frame {
            self.frame = frame;
            changed = true;
        }
        if self.state.can_reconnect() {
            self.connection = None;
        }
        changed
    }
}

fn blank(size: Viewport) -> Arc<Frame> {
    Arc::new(Terminal::new(size).frame())
}
