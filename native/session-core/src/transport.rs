use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use russh::{
    Channel, ChannelMsg, Disconnect, client,
    keys::{HashAlg, PrivateKeyWithHashAlg, load_secret_key, ssh_key::PublicKey},
};
use terminal_runtime::{Frame, Terminal, Viewport};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{MissedTickBehavior, interval, timeout},
};

use crate::{Fingerprint, Input, PasteError, Status, Target};

const START_LIMIT: Duration = Duration::from_secs(20);
const WRITE_LIMIT: Duration = Duration::from_secs(5);
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

struct Pin {
    expected: Fingerprint,
    rejected: Arc<Mutex<Option<Fingerprint>>>,
}

impl client::Handler for Pin {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        let actual = key.fingerprint(HashAlg::Sha256);
        if self.expected == actual {
            Ok(true)
        } else {
            *self.rejected.lock().unwrap() = Some(actual);
            Ok(false)
        }
    }
}

type SshChannel = Channel<client::Msg>;
type SshClient = client::Handle<Pin>;
type Result<T> = std::result::Result<T, String>;

async fn connect(
    target: Target,
    sizes: &mut watch::Receiver<Viewport>,
) -> Result<(SshClient, SshChannel, Terminal)> {
    let config = client::Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        nodelay: true,
        ..Default::default()
    };
    let rejected = Arc::new(Mutex::new(None));
    let pin = Pin {
        expected: target.host_key,
        rejected: rejected.clone(),
    };
    let mut connection = client::connect(Arc::new(config), target.address.as_str(), pin)
        .await
        .map_err(|_| match rejected.lock().unwrap().as_ref() {
            Some(actual) => format!("主机指纹不匹配，已拒绝登录。服务器返回：{actual}"),
            None => "SSH 握手失败，请核对地址、端口和服务器算法。".into(),
        })?;

    // 握手和可信指纹通过之后才读取私钥，更不会在拒绝分支发认证请求。
    let key = load_secret_key(&target.identity, None)
        .map_err(|_| "私钥无法读取：请使用无口令的临时测试密钥。")?;
    let hash = connection
        .best_supported_rsa_hash()
        .await
        .map_err(|_| "无法确定 RSA 认证算法。")?
        .flatten();
    let auth = connection
        .authenticate_publickey(target.user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
        .await
        .map_err(|_| "SSH 公钥认证失败。")?;
    if !auth.success() {
        return Err("SSH 公钥认证被服务器拒绝。".into());
    }

    let mut channel = connection
        .channel_open_session()
        .await
        .map_err(|_| "服务器未打开 SSH 会话。")?;
    let viewport = *sizes.borrow_and_update();
    channel
        .request_pty(
            true,
            "xterm-256color",
            viewport.columns().into(),
            viewport.rows().into(),
            0,
            0,
            &[],
        )
        .await
        .map_err(|_| "无法请求远端 PTY。")?;
    let mut terminal = Terminal::new(viewport);
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::Failure) => return Err("服务器拒绝 PTY 请求。".into()),
            Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                feed(&channel, &mut terminal, &data).await?;
            }
            Some(ChannelMsg::Close) | None => return Err("SSH 在 PTY 确认前关闭。".into()),
            _ => {}
        }
    }
    channel
        .request_shell(true)
        .await
        .map_err(|_| "无法请求远端 shell。")?;
    Ok((connection, channel, terminal))
}

pub(super) type HistoryReply = oneshot::Sender<Option<terminal_runtime::HistoryText>>;

pub(super) struct Inputs {
    pub keys: mpsc::Receiver<Input>,
    pub requests: crate::sftp::Worker,
    pub history: mpsc::Receiver<HistoryReply>,
}

pub(super) async fn run(
    target: Target,
    inputs: Inputs,
    mut sizes: watch::Receiver<Viewport>,
    frames: watch::Sender<Option<Arc<Frame>>>,
    status: &watch::Sender<Status>,
    notices: &watch::Sender<Option<PasteError>>,
    mut cancelled: oneshot::Receiver<()>,
) -> Status {
    let started = tokio::select! {
        _ = &mut cancelled => return Status::Closed(None),
        result = timeout(START_LIMIT, connect(target, &mut sizes)) => result,
    };
    let (connection, mut channel, mut terminal) = match started {
        Ok(Ok(open)) => open,
        Ok(Err(error)) => return Status::Failed(error),
        Err(_) => return Status::Failed("连接、认证或 PTY 请求超时。".into()),
    };

    // Files 只借用已认证的句柄；列表与传输各用独立 SSH 子通道，
    // SFTP 等待服务器确认时 PTY 仍可处理键鼠、回显和 VT 回复。
    let Inputs {
        keys,
        requests,
        history,
    } = inputs;
    let mut interactive = Interactive { keys, history };
    let stop = requests.stop.clone();
    let files = requests.run(&connection);
    tokio::pin!(files);
    let (outcome, files_done) = tokio::select! {
        _ = &mut cancelled => (Ok(None), false),
        result = pump(&mut channel, &mut terminal, &mut interactive, &mut sizes, &frames, status, notices) => (result, false),
        () = &mut files => (Ok(None), true),
    };
    frames.send_replace(Some(Arc::new(terminal.frame())));
    if !files_done {
        stop.cancel();
        // 清理已确认创建的临时文件；断网时不无限阻塞重连。
        let _ = timeout(CLOSE_LIMIT, files).await;
    }
    let _ = timeout(
        CLOSE_LIMIT,
        connection.disconnect(Disconnect::ByApplication, "", ""),
    )
    .await;
    match outcome {
        Ok(code) => Status::Closed(code),
        Err(error) => Status::Failed(error),
    }
}

async fn write(channel: &SshChannel, bytes: Vec<u8>) -> Result<()> {
    timeout(WRITE_LIMIT, channel.data_bytes(bytes))
        .await
        .map_err(|_| "SSH 发送超时，会话已断开。")?
        .map_err(|_| "SSH 通道不再接收数据。".into())
}

async fn feed(channel: &SshChannel, terminal: &mut Terminal, data: &[u8]) -> Result<()> {
    let replies = terminal.feed(data);
    if !replies.is_empty() {
        write(channel, replies.concat().into_bytes()).await?;
    }
    Ok(())
}

struct Interactive {
    keys: mpsc::Receiver<Input>,
    history: mpsc::Receiver<HistoryReply>,
}

async fn pump(
    channel: &mut SshChannel,
    terminal: &mut Terminal,
    interactive: &mut Interactive,
    sizes: &mut watch::Receiver<Viewport>,
    frames: &watch::Sender<Option<Arc<Frame>>>,
    status: &watch::Sender<Status>,
    notices: &watch::Sender<Option<PasteError>>,
) -> Result<Option<u32>> {
    let mut frames_tick = interval(Duration::from_millis(16));
    frames_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut shell_ack = Box::pin(tokio::time::sleep(START_LIMIT));
    let mut ready = false;
    let mut dirty = true;
    let mut code = None;
    loop {
        tokio::select! {
            _ = &mut shell_ack, if !ready => return Err("远端 shell 请求超时。".into()),
            incoming = channel.wait() => match incoming {
                Some(ChannelMsg::Success) if !ready => {
                    ready = true;
                    status.send_replace(Status::Connected);
                }
                Some(ChannelMsg::Failure) if !ready => return Err("服务器拒绝启动 shell。".into()),
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    feed(channel, terminal, &data).await?;
                    dirty = true;
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status),
                Some(ChannelMsg::ExitSignal { .. }) => return Err("远端 shell 被信号终止。".into()),
                None | Some(ChannelMsg::Close) if !ready => return Err("SSH 在 shell 确认前关闭。".into()),
                None | Some(ChannelMsg::Close) => return Ok(code),
                _ => {}
            },
            Some(reply) = interactive.history.recv(), if ready && !terminal.synchronizing() => {
                if !reply.is_closed() {
                    let _ = reply.send(terminal.history_text());
                }
            }
            input = interactive.keys.recv(), if ready => match input {
                Some(input) => {
                    let latest_size = *sizes.borrow();
                    match input.apply(terminal, latest_size) {
                        Ok((bytes, redraw)) => {
                            dirty |= redraw;
                            if !bytes.is_empty() {
                                write(channel, bytes).await?;
                            }
                        }
                        Err(error) => { notices.send_replace(Some(error)); }
                    }
                }
                None => return Ok(code),
            },
            changed = sizes.changed(), if ready => {
                if changed.is_err() { return Ok(code); }
                let size = *sizes.borrow_and_update();
                timeout(WRITE_LIMIT, channel.window_change(size.columns().into(), size.rows().into(), 0, 0))
                    .await.map_err(|_| "SSH 尺寸同步超时，会话已断开。")?
                    .map_err(|_| "远端尺寸同步失败。")?;
                terminal.resize(size);
                dirty = true;
            }
            _ = frames_tick.tick() => {
                let replies = terminal.finish_expired_sync(Instant::now());
                if !replies.is_empty() {
                    write(channel, replies.concat().into_bytes()).await?;
                }
                if dirty && !terminal.synchronizing() {
                    frames.send_replace(Some(Arc::new(terminal.frame())));
                    dirty = false;
                }
            }
        }
    }
}
