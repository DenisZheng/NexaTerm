use super::{Client, Negotiated, ReadRequest, Reply, canonical_path, poll_response};
use russh_sftp::protocol::FileAttributes;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Type is decoded from the complete POSIX type mask, not overlapping mode bits.
/// None means the server omitted mode or provided no type bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Regular,
    Directory,
    Symlink,
    BlockDevice,
    CharacterDevice,
    Fifo,
    Socket,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileProperties {
    /// Path as requested; not canonicalized through REALPATH.
    pub path: String,
    pub kind: Option<FileKind>,
    pub size: Option<u64>,
    /// Low twelve POSIX permission and special mode bits; file type is separate.
    pub permissions: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// Unix epoch seconds if present in the SFTP response.
    pub modified: Option<u32>,
    pub accessed: Option<u32>,
}

impl FileProperties {
    fn from_attrs(path: &str, attrs: FileAttributes) -> Self {
        let kind = attrs.permissions.and_then(|mode| {
            Some(match mode & 0o170000 {
                0 => return None,
                0o100000 => FileKind::Regular,
                0o040000 => FileKind::Directory,
                0o120000 => FileKind::Symlink,
                0o060000 => FileKind::BlockDevice,
                0o020000 => FileKind::CharacterDevice,
                0o010000 => FileKind::Fifo,
                0o140000 => FileKind::Socket,
                _ => FileKind::Other,
            })
        });
        Self {
            path: path.into(),
            kind,
            size: attrs.size,
            permissions: attrs.permissions.map(|mode| mode & 0o7777),
            uid: attrs.uid,
            gid: attrs.gid,
            modified: attrs.mtime,
            accessed: attrs.atime,
        }
    }
}

/// Dropping the receiving task stops the pending read without a write or replay.
pub struct PropertiesTask {
    response: Option<oneshot::Receiver<Reply<FileProperties>>>,
    stop: CancellationToken,
}

impl PropertiesTask {
    pub fn poll(&mut self) -> Option<Reply<FileProperties>> {
        let closed = "SFTP 属性读取已中止。";
        if self.stop.is_cancelled() {
            return self.response.take().map(|_| Err(closed.into()));
        }
        poll_response(&mut self.response, closed)
    }
}

impl Client {
    pub fn file_properties(&self, path: &str) -> Reply<PropertiesTask> {
        if path.len() > 4096 || !canonical_path(path) {
            return Err("请选择有效的远端绝对路径。".into());
        }
        let (reply, response) = oneshot::channel();
        self.properties
            .try_send(ReadRequest {
                path: path.into(),
                reply,
            })
            .map_err(|_| "属性读取繁忙或连接已结束，请重试。")?;
        Ok(PropertiesTask {
            response: Some(response),
            stop: self.stop.clone(),
        })
    }
}

/// SFTP v3 LSTAT, not STAT or REALPATH, so the final path component is
/// inspected as-is (including dangling symlinks). Earlier components may
/// resolve symlinks according to the remote server's normal path rules.
pub(super) async fn read_properties(sftp: &Negotiated, path: &str) -> Reply<FileProperties> {
    let attrs = sftp
        .lstat(path)
        .await
        .map_err(|_| "无法读取远端属性，请刷新。")?;
    Ok(FileProperties::from_attrs(path, attrs.attrs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use russh_sftp::protocol::{Attrs, StatusCode};
    use std::sync::{Arc, Mutex};

    #[test]
    fn missing_and_zero_attributes_are_distinct_and_modes_not_guessed() {
        let empty = FileProperties::from_attrs("/", FileAttributes::default());
        assert_eq!(empty.kind, None);
        assert_eq!(empty.permissions, None);
        assert_eq!(empty.size, None);
        assert_eq!(empty.uid, None);
        assert_eq!(empty.gid, None);
        assert_eq!(empty.modified, None);
        assert_eq!(empty.accessed, None);
        let zero = FileProperties::from_attrs(
            "/zero",
            FileAttributes {
                permissions: Some(0),
                uid: Some(0),
                gid: Some(0),
                size: Some(0),
                atime: Some(0),
                mtime: Some(0),
                ..Default::default()
            },
        );
        assert_eq!(zero.kind, None);
        assert_eq!(zero.permissions, Some(0));
        assert_eq!(zero.size, Some(0));
        assert_eq!(zero.uid, Some(0));
        assert_eq!(zero.gid, Some(0));
        assert_eq!(zero.modified, Some(0));
        assert_eq!(zero.accessed, Some(0));
        for (mode, kind) in [
            (0o100000, FileKind::Regular),
            (0o040000, FileKind::Directory),
            (0o120000, FileKind::Symlink),
            (0o060000, FileKind::BlockDevice),
            (0o020000, FileKind::CharacterDevice),
            (0o010000, FileKind::Fifo),
            (0o140000, FileKind::Socket),
            (0o050000, FileKind::Other),
        ] {
            let attrs = FileAttributes {
                permissions: Some(mode | 0o4750),
                ..Default::default()
            };
            let result = FileProperties::from_attrs("/item", attrs);
            assert_eq!(result.kind, Some(kind));
            assert_eq!(result.permissions, Some(0o4750));
        }
    }

    #[test]
    fn bounded_path_queue_and_retired_connection_discard_result() {
        let (client, mut worker) = super::super::pair();
        for path in [
            "",
            ".",
            "relative",
            "/../x",
            "/a/./x",
            "/a//x",
            "/a/",
            "/a\\x",
            "/a\n",
            "/a\u{fffd}",
            &format!("/{}", "x".repeat(4096)),
        ] {
            assert!(client.file_properties(path).is_err(), "{path:?}");
        }
        assert_eq!(worker.properties.len(), 0);
        let mut first = client.file_properties("/中文 链接").unwrap();
        let mut second = client.file_properties("/").unwrap();
        assert!(client.file_properties("/more").is_err());
        let request = worker.properties.try_recv().unwrap();
        assert_eq!(request.path, "/中文 链接");
        assert!(
            request
                .reply
                .send(Ok(FileProperties::from_attrs(
                    &request.path,
                    FileAttributes::default(),
                )))
                .is_ok()
        );
        client.stop();
        assert!(first.poll().unwrap().is_err());
        assert!(first.poll().is_none());
        assert!(second.poll().unwrap().is_err());
        assert!(second.poll().is_none());
    }

    struct LstatOnly(Arc<Mutex<Vec<String>>>);

    impl russh_sftp::server::Handler for LstatOnly {
        type Error = StatusCode;

        fn unimplemented(&self) -> Self::Error {
            StatusCode::OpUnsupported
        }

        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            self.0.lock().unwrap().push(path.clone());
            let permissions = match path.as_str() {
                "/link" => Some(0o120777),
                "/dir" => Some(0o040755),
                "/sparse" => None,
                "/missing" => return Err(StatusCode::NoSuchFile),
                _ => return Err(StatusCode::Failure),
            };
            Ok(Attrs {
                id,
                attrs: FileAttributes {
                    permissions,
                    ..Default::default()
                },
            })
        }
    }

    #[tokio::test]
    async fn properties_use_only_sftp_lstat_without_following_symlink() {
        use super::super::{Sftp, bounded_stream};

        let (stream, peer) = tokio::io::duplex(64 * 1024);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let _server = tokio::spawn(russh_sftp::server::run(peer, LstatOnly(calls.clone())));
        let raw = Sftp::new(bounded_stream(stream));
        assert_eq!(raw.init().await.unwrap().version, 3);
        let sftp = Negotiated {
            raw,
            posix_rename: false,
        };
        let link = read_properties(&sftp, "/link").await.unwrap();
        assert_eq!(link.kind, Some(FileKind::Symlink));
        assert_eq!(link.permissions, Some(0o777));
        let dir = read_properties(&sftp, "/dir").await.unwrap();
        assert_eq!(dir.kind, Some(FileKind::Directory));
        let sparse = read_properties(&sftp, "/sparse").await.unwrap();
        assert_eq!(sparse.permissions, None);
        assert_eq!(sparse.kind, None);
        assert!(read_properties(&sftp, "/missing").await.is_err());
        assert_eq!(
            *calls.lock().unwrap(),
            ["/link", "/dir", "/sparse", "/missing"]
        );
    }
}
