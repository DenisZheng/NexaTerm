//! 仅预览用户明确选中的 MobaXterm 会话导出文件。不得读取默认安装路径、凭据或执行命令。
//! 字段约定沿用本仓库 Tauri `mobaxterm_import.rs` (98fb921)，原生端只接纳 SSH 元数据。
use crate::profiles::{Profile, valid_address};
use encoding_rs::{UTF_16BE, UTF_16LE, WINDOWS_1252};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs::{File, Metadata},
    io::Read,
    net::Ipv6Addr,
    path::{Component, Path},
};
use zeroize::Zeroizing;

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_LINE: usize = 64 * 1024;
const MAX_ITEMS: usize = 10_000;
const MAX_FIELDS: usize = 256;
const MAX_FIELD: usize = 4096;
const MAX_NAME: usize = 256;
const MAX_FOLDER: usize = 1024;
const MAX_PATH: usize = 4096;
const MAX_PATH_COMPONENTS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewError {
    InvalidPath,
    UnsafeFile,
    Unavailable,
    FileChanged,
    Limit,
    InvalidEncoding,
    NoSessions,
}

/// 只绑定本次选中文件的原始字节；不得用于凭据匹配或文件内容日志。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceDigest([u8; 32]);
impl SourceDigest {
    pub fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1252,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionKind {
    Ssh,
    Telnet,
    Rdp,
    Vnc,
    Sftp,
    Serial,
    Wsl,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requirement {
    Username,
    TrustedHostFingerprint,
    AuthenticationChoice,
    SelectPrivateKey,
    NetworkSettingsReview,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    InvalidRecord,
    InvalidName,
    InvalidFolder,
    InvalidHost,
    InvalidPort,
    InvalidUsername,
    FieldLimit,
    UnsupportedProtocol,
    PrivateKeyReferenceNotImported,
    CurrentDrivePlaceholder,
    StartupCommandNotImported,
    GatewayNotImported,
    ProxyNotImported,
    X11NotImported,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Duplicate {
    #[default]
    None,
    SameTarget,
    SameName,
    ExactMetadata,
}
/// 所有可识别 SSH 条目仍需人工补充信任和认证，预览没有 Ready/Connect 状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    NeedsInput,
    Unsupported,
    Malformed,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshMetadata {
    pub address: String,
    pub username: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub source_index: usize,
    pub line_number: usize,
    pub name: Option<String>,
    /// 原始文件夹标签仅供预览；不是本地路径或可直接创建的分组。
    pub folder: Option<String>,
    pub kind: SessionKind,
    pub source_type_code: Option<u32>,
    pub status: Status,
    pub ssh: Option<SshMetadata>,
    pub requirements: Vec<Requirement>,
    pub notices: Vec<Notice>,
    pub source_duplicate: Duplicate,
    pub existing_duplicate: Duplicate,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub total: usize,
    pub needs_input: usize,
    pub unsupported: usize,
    pub malformed: usize,
    pub source_conflicts: usize,
    pub existing_conflicts: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub digest: SourceDigest,
    pub encoding: Encoding,
    pub rows: Vec<Row>,
    pub summary: Summary,
}

impl Preview {
    /// 调用者在文件读取结束后使用当前只读连接快照更新冲突；无需将已保存
    /// 配置或认证引用复制到后台文件读取任务。无磁盘读写或连接操作。
    pub fn reconcile_existing(&mut self, existing: &[&Profile]) {
        mark_duplicates(&mut self.rows, existing);
        self.summary.source_conflicts = self
            .rows
            .iter()
            .filter(|r| r.source_duplicate != Duplicate::None)
            .count();
        self.summary.existing_conflicts = self
            .rows
            .iter()
            .filter(|r| r.existing_duplicate != Duplicate::None)
            .count();
    }
}

/// 输入必须来自显式文件选择。已有配置仅为调用者提供的只读快照；不会打开配置库。
/// 返回独立预览，不含 profile、命令、密钥路径、密码或认证指纹。
pub fn preview_selected_file(path: &Path, existing: &[&Profile]) -> Result<Preview, PreviewError> {
    validate_selected_path(path)?;
    let mut file = open_selected(path)?;
    let before = file.metadata().map_err(|_| PreviewError::Unavailable)?;
    let size = usize::try_from(before.len()).map_err(|_| PreviewError::Limit)?;
    if size > MAX_BYTES {
        return Err(PreviewError::Limit);
    }
    // 已选中的 INI 可能含有其他节的凭据；限制分配并在释放时清零。
    let mut bytes = Zeroizing::new(Vec::with_capacity(size + 1));
    (&mut file)
        .take(size as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PreviewError::Unavailable)?;
    if bytes.len() != size
        || !same_read_metadata(
            &before,
            &file.metadata().map_err(|_| PreviewError::Unavailable)?,
        )
    {
        return Err(PreviewError::FileChanged);
    }
    parse_bytes(&bytes, existing)
}

fn validate_selected_path(path: &Path) -> Result<(), PreviewError> {
    let text = path.to_str().ok_or(PreviewError::InvalidPath)?;
    if !path.is_absolute()
        || path.file_name().is_none()
        || text.len() > MAX_PATH
        || text.chars().any(char::is_control)
        || text.ends_with(std::path::MAIN_SEPARATOR)
        || path.components().count() > MAX_PATH_COMPONENTS
        || path.components().any(|part| part == Component::ParentDir)
        || !path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("mxtsessions") || ext.eq_ignore_ascii_case("ini")
            })
    {
        return Err(PreviewError::InvalidPath);
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            || text.ends_with('/')
        {
            return Err(PreviewError::InvalidPath);
        }
        for part in path.components() {
            if let Component::Normal(leaf) = part {
                let leaf = leaf.to_str().ok_or(PreviewError::InvalidPath)?;
                let stem = leaf
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .trim_end()
                    .to_ascii_uppercase();
                if leaf.contains([':', '<', '>', '"', '|', '?', '*'])
                    || leaf.ends_with([' ', '.'])
                    || matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    )
                    || ["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(*prefix).is_some_and(|suffix| {
                            matches!(
                                suffix,
                                "1" | "2"
                                    | "3"
                                    | "4"
                                    | "5"
                                    | "6"
                                    | "7"
                                    | "8"
                                    | "9"
                                    | "¹"
                                    | "²"
                                    | "³"
                            )
                        })
                    })
                {
                    return Err(PreviewError::InvalidPath);
                }
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn open_selected(path: &Path) -> Result<File, PreviewError> {
    // 与 local_tree_manifest 相同的逐段 no-follow 策略，直接使用打开的父目录
    // 描述符，避免父目录和叶子被替换成 symlink/FIFO 后打开其目标。
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, openat, statat};
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let mut parent = File::from(
        open("/", flags | OFlags::DIRECTORY, Mode::empty())
            .map_err(|_| PreviewError::Unavailable)?,
    );
    let mut parts = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .peekable();
    while let Some(name) = parts.next() {
        let directory = parts.peek().is_some();
        let expected = if directory {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        let before = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| PreviewError::Unavailable)?;
        if FileType::from_raw_mode(before.st_mode) != expected {
            return Err(PreviewError::UnsafeFile);
        }
        let file = File::from(
            openat(
                &parent,
                name,
                if directory {
                    flags | OFlags::DIRECTORY
                } else {
                    flags
                },
                Mode::empty(),
            )
            .map_err(|_| PreviewError::UnsafeFile)?,
        );
        let after = fstat(&file).map_err(|_| PreviewError::Unavailable)?;
        if FileType::from_raw_mode(after.st_mode) != expected
            || (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino)
        {
            return Err(PreviewError::FileChanged);
        }
        if !directory {
            return Ok(file);
        }
        parent = file;
    }
    Err(PreviewError::InvalidPath)
}

#[cfg(windows)]
fn open_selected(path: &Path) -> Result<File, PreviewError> {
    use std::{
        fs,
        os::windows::{
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
        path::PathBuf,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_TYPE_DISK,
        GetFileType,
    };
    // 逐段拒绝重解析点，保留目录句柄且不共享删除，避免路径替换。
    let mut directory_handles = Vec::new();
    let mut prefix = PathBuf::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        prefix.push(component.as_os_str());
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        let directory = components.peek().is_some();
        let before = fs::symlink_metadata(&prefix).map_err(|_| PreviewError::Unavailable)?;
        let valid = |meta: &Metadata| {
            meta.file_attributes() & 0x400 == 0
                && if directory {
                    meta.is_dir()
                } else {
                    meta.is_file()
                }
        };
        if !valid(&before) {
            return Err(PreviewError::UnsafeFile);
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(
                FILE_FLAG_OPEN_REPARSE_POINT
                    | if directory {
                        FILE_FLAG_BACKUP_SEMANTICS
                    } else {
                        0
                    },
            )
            .open(&prefix)
            .map_err(|_| PreviewError::UnsafeFile)?;
        // SAFETY: File 持有句柄直至调用结束；仅查询对象类型。
        if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
            || !valid(&file.metadata().map_err(|_| PreviewError::Unavailable)?)
        {
            return Err(PreviewError::UnsafeFile);
        }
        if !directory {
            if !same_read_metadata(
                &before,
                &file.metadata().map_err(|_| PreviewError::Unavailable)?,
            ) {
                return Err(PreviewError::FileChanged);
            }
            return Ok(file);
        }
        directory_handles.push(file);
    }
    Err(PreviewError::InvalidPath)
}

fn same_read_metadata(before: &Metadata, after: &Metadata) -> bool {
    if !before.is_file()
        || !after.is_file()
        || before.len() != after.len()
        || !matches!((before.modified(), after.modified()), (Ok(a), Ok(b)) if a == b)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) == (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
    }
    #[cfg(windows)]
    {
        matches!((before.created(), after.created()), (Ok(a), Ok(b)) if a == b)
    }
}

fn decode(bytes: &[u8]) -> Result<(Cow<'_, str>, Encoding), PreviewError> {
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return std::str::from_utf8(rest)
            .map(|v| (Cow::Borrowed(v), Encoding::Utf8))
            .map_err(|_| PreviewError::InvalidEncoding);
    }
    for (bom, decoder, enc) in [
        ([0xff, 0xfe], UTF_16LE, Encoding::Utf16Le),
        ([0xfe, 0xff], UTF_16BE, Encoding::Utf16Be),
    ] {
        if let Some(rest) = bytes.strip_prefix(&bom) {
            return decoder
                .decode_without_bom_handling_and_without_replacement(rest)
                .map(|v| (v, enc))
                .ok_or(PreviewError::InvalidEncoding);
        }
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok((Cow::Borrowed(text), Encoding::Utf8));
    }
    WINDOWS_1252
        .decode_without_bom_handling_and_without_replacement(bytes)
        .map(|v| (v, Encoding::Windows1252))
        .ok_or(PreviewError::InvalidEncoding)
}
fn parse_bytes(bytes: &[u8], existing: &[&Profile]) -> Result<Preview, PreviewError> {
    if bytes.len() > MAX_BYTES {
        return Err(PreviewError::Limit);
    }
    let (decoded, encoding) = decode(bytes)?;
    // 避免复制 UTF-8；兼容解码的独立缓冲也应清零。
    let owned;
    let text = match decoded {
        Cow::Borrowed(text) => text,
        Cow::Owned(text) => {
            owned = Zeroizing::new(text);
            owned.as_str()
        }
    };
    if text.contains('\0') {
        return Err(PreviewError::InvalidEncoding);
    }
    let mut in_bookmarks = false;
    let mut folder = None;
    let mut bad_folder = false;
    let mut rows = Vec::new();
    for (line_index, raw_line) in text.lines().enumerate() {
        if raw_line.len() > MAX_LINE {
            return Err(PreviewError::Limit);
        }
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        let bracketed_record = line.split_once('=').is_some_and(|(key, value)| {
            key.starts_with('[') && key.contains(']') && value.trim_start().starts_with('#')
        });
        if let Some(header) = line.strip_prefix('[').filter(|_| !bracketed_record) {
            // 即便下一节标题损坏，也必须退出 Bookmark 解析；不能把后续凭据节
            // 误当作 SSH 会话。若原来在 Bookmark 节，则为损坏边界保留行号。
            if let Some(section) = header.strip_suffix(']') {
                in_bookmarks = section == "Bookmarks" || section.starts_with("Bookmarks_");
            } else {
                if in_bookmarks {
                    push_bad_boundary(&mut rows, line_index + 1)?;
                }
                in_bookmarks = false;
            }
            folder = None;
            bad_folder = false;
            continue;
        }
        // 不解析或返回 Passwords/Credentials 等其他配置节。
        if !in_bookmarks {
            continue;
        }
        let pair = line.split_once('=');
        if let Some((key, value)) = pair {
            if key.trim().eq_ignore_ascii_case("SubRep") {
                let value = value.trim();
                bad_folder = !value.is_empty() && !safe_display(value, MAX_FOLDER);
                folder = (!value.is_empty() && !bad_folder).then_some(value);
                continue;
            }
            if key.trim().eq_ignore_ascii_case("ImgNum") {
                continue;
            }
        }
        if rows.len() == MAX_ITEMS {
            return Err(PreviewError::Limit);
        }
        let mut row = Row {
            source_index: rows.len(),
            line_number: line_index + 1,
            name: None,
            folder: folder.map(str::to_owned),
            kind: SessionKind::Other,
            source_type_code: None,
            status: Status::Malformed,
            ssh: None,
            requirements: vec![],
            notices: vec![],
            source_duplicate: Duplicate::None,
            existing_duplicate: Duplicate::None,
        };
        if bad_folder {
            row.notices.push(Notice::InvalidFolder);
        }
        if let Some((key, value)) = pair {
            parse_row(&mut row, key.trim(), value.trim_start());
        } else {
            row.notices.push(Notice::InvalidRecord);
        }
        rows.push(row);
    }
    if rows.is_empty() {
        return Err(PreviewError::NoSessions);
    }
    mark_duplicates(&mut rows, existing);
    let mut summary = Summary {
        total: rows.len(),
        ..Default::default()
    };
    for row in &rows {
        match row.status {
            Status::NeedsInput => summary.needs_input += 1,
            Status::Unsupported => summary.unsupported += 1,
            Status::Malformed => summary.malformed += 1,
        }
        summary.source_conflicts += usize::from(row.source_duplicate != Duplicate::None);
        summary.existing_conflicts += usize::from(row.existing_duplicate != Duplicate::None);
    }
    Ok(Preview {
        digest: SourceDigest(Sha256::digest(bytes).into()),
        encoding,
        rows,
        summary,
    })
}

fn push_bad_boundary(rows: &mut Vec<Row>, line_number: usize) -> Result<(), PreviewError> {
    if rows.len() == MAX_ITEMS {
        return Err(PreviewError::Limit);
    }
    rows.push(Row {
        source_index: rows.len(),
        line_number,
        name: None,
        folder: None,
        kind: SessionKind::Other,
        source_type_code: None,
        status: Status::Malformed,
        ssh: None,
        requirements: vec![],
        notices: vec![Notice::InvalidRecord],
        source_duplicate: Duplicate::None,
        existing_duplicate: Duplicate::None,
    });
    Ok(())
}
fn safe_display(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(|c| {
        c.is_control()
            || matches!(c, '\u{fffd}'|'\u{feff}'|'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
    }) && !value.contains("PRIVATE KEY-----") && !value.contains("PuTTY-User-Key-File-") && !(value.contains(':') && value.contains('@'))
}
fn parse_row(row: &mut Row, name: &str, value: &str) {
    let Some(value) = value.strip_prefix('#') else {
        row.notices.push(Notice::InvalidRecord);
        return;
    };
    let Some((icon, rest)) = value.split_once('#') else {
        row.notices.push(Notice::InvalidRecord);
        return;
    };
    // 第一组 % 字段含协议元数据；其他 # 块可能包含命令等，只检查预算，不保存内容。
    let primary = rest.split('#').next().unwrap_or_default();
    if icon.len() > MAX_FIELD
        || rest.split(['#', '%']).take(MAX_FIELDS).count() >= MAX_FIELDS
        || rest.split(['#', '%']).any(|v| v.len() > MAX_FIELD)
    {
        row.notices.push(Notice::FieldLimit);
        return;
    }
    if safe_display(name, MAX_NAME) {
        row.name = Some(name.to_owned());
    } else {
        row.notices.push(Notice::InvalidName);
    }
    let fields: Vec<_> = primary.split('%').collect();
    let field = |index| {
        fields
            .get(index)
            .copied()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let Some(code) =
        field(0).filter(|v| v.len() <= 8 && v.bytes().all(|byte| byte.is_ascii_digit()))
    else {
        row.notices.push(Notice::InvalidRecord);
        return;
    };
    row.source_type_code = code.parse().ok();
    // 不把未知协议按图标猜为 SSH：图标编号不是连接类型的认证依据。
    row.kind = match code {
        "0" => SessionKind::Ssh,
        "1" => SessionKind::Telnet,
        "4" => SessionKind::Rdp,
        "5" => SessionKind::Vnc,
        "7" => SessionKind::Sftp,
        "8" => SessionKind::Serial,
        "14" => SessionKind::Wsl,
        _ => SessionKind::Other,
    };
    if row.kind != SessionKind::Ssh {
        row.notices.push(Notice::UnsupportedProtocol);
        if row.name.is_some() && !row.notices.contains(&Notice::InvalidFolder) {
            row.status = Status::Unsupported;
        }
        return;
    }
    let port = field(2).unwrap_or("22");
    let port = port
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| port.parse::<u16>().ok())
        .flatten()
        .filter(|p| *p > 0);
    if port.is_none() {
        row.notices.push(Notice::InvalidPort);
    }
    let host = field(1).and_then(canonical_host);
    if host.is_none() {
        row.notices.push(Notice::InvalidHost);
    }
    let user = field(3);
    let valid_user = user.filter(|v| {
        safe_display(v, MAX_NAME)
            && !v.contains([':', '/', '@'])
            && !v.chars().any(char::is_whitespace)
    });
    if user.is_some() && valid_user.is_none() {
        row.notices.push(Notice::InvalidUsername);
    }
    if valid_user.is_none() {
        row.requirements.push(Requirement::Username);
    }
    row.requirements.extend([
        Requirement::TrustedHostFingerprint,
        Requirement::AuthenticationChoice,
    ]);
    if let Some(key) = field(14) {
        row.notices.push(Notice::PrivateKeyReferenceNotImported);
        row.requirements.push(Requirement::SelectPrivateKey);
        if key.contains("_CurrentDrive_") {
            row.notices.push(Notice::CurrentDrivePlaceholder);
        }
    }
    if field(7).is_some() {
        row.notices.push(Notice::StartupCommandNotImported);
    }
    if field(8).is_some() {
        row.notices.push(Notice::GatewayNotImported);
    }
    if field(19).is_some_and(|v| v != "0") {
        row.notices.push(Notice::ProxyNotImported);
    }
    if row.notices.contains(&Notice::GatewayNotImported)
        || row.notices.contains(&Notice::ProxyNotImported)
    {
        row.requirements.push(Requirement::NetworkSettingsReview);
    }
    if field(5) == Some("-1") {
        row.notices.push(Notice::X11NotImported);
    }
    if let (Some(host), Some(port)) = (host, port) {
        let address = format!("{host}:{port}");
        if valid_address(&address)
            && row.name.is_some()
            && !row.notices.contains(&Notice::InvalidFolder)
            && !row.notices.contains(&Notice::InvalidUsername)
        {
            row.ssh = Some(SshMetadata {
                address,
                username: valid_user.map(str::to_owned),
            });
            row.status = Status::NeedsInput;
        }
    }
}
fn canonical_host(host: &str) -> Option<String> {
    if host.starts_with('[') && host.ends_with(']') {
        return host[1..host.len() - 1]
            .parse::<Ipv6Addr>()
            .ok()
            .map(|ip| format!("[{ip}]"));
    }
    if let Ok(ip) = host.parse::<Ipv6Addr>() {
        return Some(format!("[{ip}]"));
    }
    if host.contains(':') {
        return None;
    }
    let host = host.to_ascii_lowercase();
    valid_address(&format!("{host}:22")).then_some(host)
}
fn canonical_address(address: &str) -> Option<String> {
    let (host, port) = address.rsplit_once(':')?;
    let port = port.parse::<u16>().ok().filter(|p| *p > 0)?;
    Some(format!("{}:{port}", canonical_host(host)?))
}

#[derive(Default)]
struct DuplicateIndex {
    names: BTreeMap<String, usize>,
    targets: BTreeMap<(String, String), usize>,
    exact: BTreeMap<(String, String, String), usize>,
}
impl DuplicateIndex {
    fn add(&mut self, name: &str, address: &str, user: Option<&str>) {
        *self.names.entry(name.to_owned()).or_default() += 1;
        if let Some(user) = user {
            *self
                .targets
                .entry((address.to_owned(), user.to_owned()))
                .or_default() += 1;
            *self
                .exact
                .entry((name.to_owned(), address.to_owned(), user.to_owned()))
                .or_default() += 1;
        }
    }
    fn classify(
        &self,
        name: &str,
        address: &str,
        user: Option<&str>,
        threshold: usize,
    ) -> Duplicate {
        if let Some(user) = user
            && self
                .exact
                .get(&(name.to_owned(), address.to_owned(), user.to_owned()))
                .copied()
                .unwrap_or_default()
                > threshold
        {
            return Duplicate::ExactMetadata;
        }
        if self.names.get(name).copied().unwrap_or_default() > threshold {
            return Duplicate::SameName;
        }
        if let Some(user) = user
            && self
                .targets
                .get(&(address.to_owned(), user.to_owned()))
                .copied()
                .unwrap_or_default()
                > threshold
        {
            return Duplicate::SameTarget;
        }
        Duplicate::None
    }
}
fn mark_duplicates(rows: &mut [Row], existing: &[&Profile]) {
    let mut from_source = DuplicateIndex::default();
    let mut from_existing = DuplicateIndex::default();
    for row in rows.iter() {
        if let (Some(name), Some(ssh)) = (&row.name, &row.ssh) {
            from_source.add(name, &ssh.address, ssh.username.as_deref());
        }
    }
    for entry in existing {
        if let Some(address) = canonical_address(&entry.address) {
            from_existing.add(&entry.label, &address, Some(&entry.user));
        }
    }
    for row in rows.iter_mut() {
        if let (Some(name), Some(ssh)) = (&row.name, &row.ssh) {
            row.source_duplicate =
                from_source.classify(name, &ssh.address, ssh.username.as_deref(), 1);
            row.existing_duplicate =
                from_existing.classify(name, &ssh.address, ssh.username.as_deref(), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::ProfileAuth;
    use std::fs;

    // Tauri 测试使用的真实字段布局，只替换为合成元数据和明显不可用的 key 引用。
    const SSH_WITH_KEY: &str = "Prod=#109#0%host.example.com%2222%deploy%%-1%-1%%%%%0%0%0%C:\\Keys\\synthetic.ppk%%-1%0%0%0%%1080%%0%0%1#MobaFont%10%0%0%-1%15%236,236,236%30,30,30%180,180,192%0%-1%0%%xterm%-1%0%_Std_Colors_0_%80%24%0%1%-1%<none>%%0%0%-1%-1#0# #-1";
    fn parse(text: &str) -> Preview {
        parse_bytes(text.as_bytes(), &[]).unwrap()
    }
    fn fixture() -> String {
        format!(
            "[Bookmarks]\r\nSubRep=生产\\Web\r\nImgNum=42\r\n{SSH_WITH_KEY}\r\n[Bookmarks_1]\r\nLegacy=#109#0%fd00::12%%\r\n[Passwords]\r\nnot-a-session=synthetic-secret\r\n"
        )
    }
    #[test]
    fn reads_original_layout_and_gates_pin_key_and_default_username() {
        let preview = parse(&fixture());
        assert_eq!(
            preview.summary,
            Summary {
                total: 2,
                needs_input: 2,
                ..Default::default()
            }
        );
        let first = &preview.rows[0];
        assert_eq!(first.folder.as_deref(), Some("生产\\Web"));
        assert_eq!(first.name.as_deref(), Some("Prod"));
        assert_eq!(first.source_index, 0);
        assert_eq!(first.line_number, 4);
        assert_eq!(
            first.ssh,
            Some(SshMetadata {
                address: "host.example.com:2222".into(),
                username: Some("deploy".into())
            })
        );
        assert!(
            first
                .requirements
                .contains(&Requirement::TrustedHostFingerprint)
        );
        assert!(
            first
                .requirements
                .contains(&Requirement::AuthenticationChoice)
        );
        assert!(first.requirements.contains(&Requirement::SelectPrivateKey));
        assert!(
            first
                .notices
                .contains(&Notice::PrivateKeyReferenceNotImported)
        );
        assert!(first.notices.contains(&Notice::X11NotImported));
        let second = &preview.rows[1];
        assert_eq!(second.folder, None);
        assert_eq!(
            second.ssh,
            Some(SshMetadata {
                address: "[fd00::12]:22".into(),
                username: None
            })
        );
        assert!(second.requirements.contains(&Requirement::Username));
        assert!(!format!("{preview:?}").contains("synthetic.ppk"));
        assert!(!format!("{preview:?}").contains("synthetic-secret"));
    }
    #[test]
    fn encoding_and_digest_are_exact_original_bytes() {
        let text = fixture();
        let utf = parse(&text);
        let mut utf8_bom = vec![0xef, 0xbb, 0xbf];
        utf8_bom.extend_from_slice(text.as_bytes());
        for (enc, bytes) in [
            (Encoding::Utf8, utf8_bom),
            (
                Encoding::Utf16Le,
                [
                    vec![0xff, 0xfe],
                    text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                ]
                .concat(),
            ),
            (
                Encoding::Utf16Be,
                [
                    vec![0xfe, 0xff],
                    text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                ]
                .concat(),
            ),
        ] {
            let next = parse_bytes(&bytes, &[]).unwrap();
            assert_eq!(next.rows, utf.rows);
            assert_eq!(next.encoding, enc);
            assert_ne!(next.digest, utf.digest);
            assert_eq!(next.digest.hex().len(), 64);
            assert_eq!(next.digest, parse_bytes(&bytes, &[]).unwrap().digest);
        }
        let cp1252 = parse_bytes(b"[Bookmarks]\nCaf\xe9=#109#0%host%22%user\n", &[]).unwrap();
        assert_eq!(cp1252.encoding, Encoding::Windows1252);
        assert_eq!(cp1252.rows[0].name.as_deref(), Some("Café"));
        let a = parse("[Bookmarks]\nA=#109#0%host%22%user\n");
        assert_ne!(
            a.digest,
            parse("[Bookmarks]\nA=#109#0%host%22%user\r\n").digest
        );
        assert_eq!(
            parse_bytes(&[0xff, 0xfe, 0x41], &[]),
            Err(PreviewError::InvalidEncoding)
        );
        assert_eq!(
            parse_bytes(&[0xef, 0xbb, 0xbf, 0xff], &[]),
            Err(PreviewError::InvalidEncoding)
        );
        assert_eq!(
            parse_bytes(b"[\0B\0o\0", &[]),
            Err(PreviewError::InvalidEncoding)
        );
    }
    #[test]
    fn never_guesses_protocol_and_counts_all_unknown_and_malformed_records() {
        let mut text = String::from("[Bookmarks]\nSubRep=Test\nImgNum=42\n");
        for (i, code) in ["1", "4", "5", "7", "8", "14", "99"].iter().enumerate() {
            text.push_str(&format!("Unsupported{i}=#109#{code}%host%22%user\n"));
        }
        text.push_str("BadRecord=#109\nnot-an-assignment\nNoMarker=synthetic-secret\nBadCode=#109#synthetic-secret%host\nBadHost=#109#0%ops:secret@host%22%user\nBadPort=#109#0%host%65536%user\nBadUser=#109#0%host%22%ops:secret\nBad\u{202e}Name=#109#0%host%22%user\n");
        let result = parse(&text);
        assert_eq!(result.summary.unsupported, 7);
        assert_eq!(result.summary.malformed, 8);
        assert_eq!(result.summary.total, 15);
        assert_eq!(result.rows[0].kind, SessionKind::Telnet);
        assert_eq!(result.rows[5].kind, SessionKind::Wsl);
        assert_eq!(result.rows[6].kind, SessionKind::Other);
        assert_eq!(result.rows[6].source_type_code, Some(99));
        assert!(result.rows.iter().all(|row| row.ssh.is_none()));
        assert!(!format!("{result:?}").contains("secret"));
        assert_eq!(
            parse_bytes(b"[Passwords]\nsecret=value\n", &[]),
            Err(PreviewError::NoSessions)
        );
    }
    #[test]
    fn malformed_section_boundary_stops_bookmark_parsing() {
        let p = parse(
            "[Bookmarks]\n[A] office=#109#0%host%22%user\n[Passwords ; broken header\nCredential=#109#0%secret-host%22%secret-user\n[Bookmarks_2]\nB=#109#0%host%22%other\n",
        );
        assert_eq!(p.summary.total, 3);
        assert_eq!(p.rows[0].name.as_deref(), Some("[A] office"));
        assert_eq!(p.summary.malformed, 1);
        assert_eq!(p.summary.needs_input, 2);
        assert!(!format!("{p:?}").contains("secret-"));
    }
    #[test]
    fn omitted_network_command_and_key_material_are_not_retained() {
        let mut fields = vec![""; 20];
        fields[0] = "0";
        fields[1] = "host";
        fields[2] = "22";
        fields[3] = "ops";
        fields[5] = "-1";
        fields[7] = "secret-startup";
        fields[8] = "secret-gateway";
        fields[14] = "_CurrentDrive_\\secret-path";
        fields[19] = "1";
        let preview = parse(&format!(
            "[Bookmarks]\nRead=#109#{}#secret-display-option\n",
            fields.join("%")
        ));
        let row = &preview.rows[0];
        for warning in [
            Notice::StartupCommandNotImported,
            Notice::GatewayNotImported,
            Notice::ProxyNotImported,
            Notice::PrivateKeyReferenceNotImported,
            Notice::CurrentDrivePlaceholder,
            Notice::X11NotImported,
        ] {
            assert!(row.notices.contains(&warning));
        }
        assert!(
            row.requirements
                .contains(&Requirement::NetworkSettingsReview)
        );
        assert!(!format!("{preview:?}").contains("secret-"));
    }
    #[test]
    fn duplicate_metadata_reports_both_source_rows_and_existing_without_profile_write() {
        let existing = Profile {
            label: "Existing".into(),
            address: "[FD00::12]:022".into(),
            user: "ops".into(),
            auth: ProfileAuth::Password,
            identity: None,
            host_key: "not-imported".into(),
            proxy: None,
            jump_profile_id: None,
            vault_password_ref: None,
            initial_dir: None,
        };
        let text = "[Bookmarks]\nA=#109#0%HOST.example%22%u\nA=#109#0%host.example%22%u\nB=#109#0%elsewhere%22%u\nB=#109#0%more%22%u\nC=#109#0%fd00:0:0:0:0:0:0:12%22%ops\nExisting=#109#0%fd00::12%22%ops\nD=#109#0%host.example%22%u\n";
        let result = parse_bytes(text.as_bytes(), &[&existing]).unwrap();
        assert_eq!(result.rows[0].source_duplicate, Duplicate::ExactMetadata);
        assert_eq!(result.rows[1].source_duplicate, Duplicate::ExactMetadata);
        assert_eq!(result.rows[2].source_duplicate, Duplicate::SameName);
        assert_eq!(result.rows[3].source_duplicate, Duplicate::SameName);
        assert_eq!(result.rows[4].source_duplicate, Duplicate::SameTarget);
        assert_eq!(result.rows[4].existing_duplicate, Duplicate::SameTarget);
        assert_eq!(result.rows[5].existing_duplicate, Duplicate::ExactMetadata);
        assert_eq!(result.rows[6].source_duplicate, Duplicate::SameTarget);
        assert_eq!(result.summary.source_conflicts, 7);
        assert_eq!(result.summary.existing_conflicts, 2);
        assert!(!format!("{result:?}").contains("not-imported"));
    }
    #[test]
    fn size_line_field_and_item_limits_never_silently_truncate() {
        let oversized = vec![b'a'; MAX_BYTES + 1];
        assert_eq!(parse_bytes(&oversized, &[]), Err(PreviewError::Limit));
        assert_eq!(
            parse_bytes(
                format!("[Bookmarks]\n{}\n", "a".repeat(MAX_LINE + 1)).as_bytes(),
                &[]
            ),
            Err(PreviewError::Limit)
        );
        let field = parse(&format!(
            "[Bookmarks]\nA=#109#0%host%22%user%{}\n",
            "a".repeat(MAX_FIELD + 1)
        ));
        assert_eq!(field.rows[0].status, Status::Malformed);
        assert_eq!(field.rows[0].notices, vec![Notice::FieldLimit]);
        let split = parse(&format!(
            "[Bookmarks]\nA=#109#0%host%22%user{}\n",
            "%".repeat(MAX_FIELDS)
        ));
        assert_eq!(split.rows[0].notices, vec![Notice::FieldLimit]);
        let rows = format!(
            "[Bookmarks]\n{}",
            "A=#109#0%host%22%u\n".repeat(MAX_ITEMS + 1)
        );
        assert_eq!(parse_bytes(rows.as_bytes(), &[]), Err(PreviewError::Limit));
    }
    #[test]
    fn selected_path_is_read_only_and_digest_changes_with_content() {
        let dir = tempfile::tempdir().unwrap();
        // macOS 的系统临时目录可能由 /var 链接；已选路径必须为真实普通目录。
        #[cfg(unix)]
        let root = dir.path().canonicalize().unwrap();
        #[cfg(windows)]
        let root = dir.path().to_path_buf();
        let path = root.join("Demo.MXTSESSIONS");
        let input = fixture();
        fs::write(&path, &input).unwrap();
        let first = preview_selected_file(&path, &[]).unwrap();
        assert_eq!(first, preview_selected_file(&path, &[]).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), input);
        fs::write(&path, input + "\n").unwrap();
        assert_ne!(
            first.digest,
            preview_selected_file(&path, &[]).unwrap().digest
        );
        assert_eq!(
            preview_selected_file(Path::new("Demo.ini"), &[]),
            Err(PreviewError::InvalidPath)
        );
        assert_eq!(
            preview_selected_file(&path.with_extension("txt"), &[]),
            Err(PreviewError::InvalidPath)
        );
        assert_eq!(
            preview_selected_file(&path.parent().unwrap().join("..").join("Demo.ini"), &[]),
            Err(PreviewError::InvalidPath)
        );
        let directory = path.with_extension("ini");
        fs::create_dir(&directory).unwrap();
        assert_eq!(
            preview_selected_file(&directory, &[]),
            Err(PreviewError::UnsafeFile)
        );
    }
    #[cfg(unix)]
    #[test]
    fn symlink_leaf_and_parent_are_refused() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("outside.ini");
        fs::write(&path, fixture()).unwrap();
        let alias = root.join("leaf.ini");
        symlink(&path, &alias).unwrap();
        assert_eq!(
            preview_selected_file(&alias, &[]),
            Err(PreviewError::UnsafeFile)
        );
        let other = tempfile::tempdir().unwrap();
        let parent = other.path().canonicalize().unwrap().join("parent");
        symlink(&root, &parent).unwrap();
        assert_eq!(
            preview_selected_file(&parent.join("outside.ini"), &[]),
            Err(PreviewError::UnsafeFile)
        );
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn fifo_rejected_without_waiting_for_writer() {
        use rustix::fs::{CWD, Mode, mkfifoat};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("pipe.ini");
        mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
        assert_eq!(
            preview_selected_file(&path, &[]),
            Err(PreviewError::UnsafeFile)
        );
    }
    #[cfg(windows)]
    #[test]
    fn windows_rejects_unc_devices_ads_and_reserved_names() {
        for p in [
            r"\\server\share\x.ini",
            r"\\.\pipe\x.ini",
            r"\\?\C:\x.ini",
            r"C:\x.ini:stream",
            r"C:\NUL.ini",
            r"C:\COM¹.ini",
            r"C:\dir.\x.ini",
        ] {
            assert_eq!(
                validate_selected_path(Path::new(p)),
                Err(PreviewError::InvalidPath)
            );
        }
    }
}
