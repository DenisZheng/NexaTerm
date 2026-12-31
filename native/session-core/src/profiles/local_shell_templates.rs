//! Explicit device-local launch templates. A template is neither trust nor
//! runtime authority; loading only validates the bounded document, never
//! inspects its executable paths, creates panes or starts programs.
use super::{lower_hex, ordinary_path, writer_lock};
use crate::local_profiles::{
    EnvironmentOverrides, ReviewedShell, ShellKind, ShellReview, args_ok, known_name, path_ok,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Error, ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const SCHEMA: &str = "nexaterm-native-local-shell-templates";
const FILE: &str = "local-shell-templates.json";
const VERSION: u32 = 1;
const MAX_BYTES: u64 = 1024 * 1024;
pub const MAX_TEMPLATES: usize = 64;
pub const MAX_LABEL_CHARS: usize = 96;

fn invalid() -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        "本地 Shell 模板字段无效、重复或超限。",
    )
}
fn bad() -> Error {
    Error::new(
        ErrorKind::InvalidData,
        "本地 Shell 模板损坏、未知版本或超限；保留原文件。",
    )
}
fn stale() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "本地 Shell 模板已变化，请重新读取并审核。",
    )
}
fn target_changed() -> Error {
    Error::new(
        ErrorKind::WouldBlock,
        "本地 Shell 模板的程序或工作目录已变化，请重新选择并审核。",
    )
}
fn nonce() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Must be an explicit Save choice. Custom argv may carry passwords, tokens or
/// command text; opting in writes plaintext device-local JSON. No automatic
/// save on launch and no env/credential/vault fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArgumentPersistence {
    OneTimeOnly,
    ExplicitPlaintext,
}

/// Fixed shell arguments are always derived from the current known kind.
/// For custom templates with no persisted argv, a fresh explicit argv list
/// (possibly empty) is required at each review.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum ArgumentPolicy {
    Fixed,
    OneTime,
    Stored { argv: Vec<String> },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    label: String,
    kind: ShellKind,
    executable_source: String,
    executable_expected: String,
    cwd_source: String,
    cwd_expected: String,
    arguments: ArgumentPolicy,
}
impl Spec {
    fn validate(&self) -> io::Result<()> {
        if self.label.trim() != self.label
            || self.label.is_empty()
            || self.label.len() > MAX_LABEL_CHARS * 4
            || self.label.chars().count() > MAX_LABEL_CHARS
            || self.label.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        let source = Path::new(&self.executable_source);
        let expected = Path::new(&self.executable_expected);
        if !path_ok(source, false)
            || !path_ok(expected, true)
            || !known_name(self.kind, source)
            || !known_name(self.kind, expected)
            || !path_ok(Path::new(&self.cwd_source), false)
            || !path_ok(Path::new(&self.cwd_expected), true)
        {
            return Err(invalid());
        }
        match (&self.arguments, self.kind) {
            (ArgumentPolicy::Fixed, kind) if kind != ShellKind::Custom => Ok(()),
            (ArgumentPolicy::OneTime, ShellKind::Custom) => Ok(()),
            (ArgumentPolicy::Stored { argv }, ShellKind::Custom) if args_ok(argv) => Ok(()),
            _ => Err(invalid()),
        }
    }

    fn from_review(
        label: &str,
        review: &ShellReview,
        policy: ArgumentPersistence,
    ) -> io::Result<Self> {
        let path_text = |p: &Path| p.to_str().map(str::to_owned).ok_or_else(invalid);
        let arguments = match (review.kind(), policy) {
            (ShellKind::Custom, ArgumentPersistence::ExplicitPlaintext) => ArgumentPolicy::Stored {
                argv: review.args().to_vec(),
            },
            (ShellKind::Custom, ArgumentPersistence::OneTimeOnly) => ArgumentPolicy::OneTime,
            _ => ArgumentPolicy::Fixed,
        };
        let spec = Self {
            label: label.trim().to_owned(),
            kind: review.kind(),
            executable_source: path_text(review.source())?,
            executable_expected: path_text(review.executable())?,
            cwd_source: path_text(review.cwd_source())?,
            cwd_expected: path_text(review.cwd())?,
            arguments,
        };
        spec.validate()?;
        Ok(spec)
    }

    fn prepare(
        &self,
        one_time_args: Option<Vec<String>>,
        cwd_override: Option<&Path>,
    ) -> io::Result<ShellReview> {
        self.validate()?;
        let args = match (&self.arguments, one_time_args) {
            (ArgumentPolicy::Fixed, None) => None,
            (ArgumentPolicy::OneTime, Some(argv)) => Some(argv),
            (ArgumentPolicy::Stored { argv }, None) => Some(argv.clone()),
            // Never silently discard a changed draft or interpret omission as
            // the user selecting an empty one-time argument list.
            _ => return Err(invalid()),
        };
        let reviewed = ShellReview::prepare_template(
            self.kind,
            Path::new(&self.executable_source),
            args,
            cwd_override.unwrap_or(Path::new(&self.cwd_source)),
        )
        .map_err(|error| Error::other(error.to_string()))?;
        if reviewed.executable() != Path::new(&self.executable_expected)
            || (cwd_override.is_none() && reviewed.cwd() != Path::new(&self.cwd_expected))
        {
            return Err(target_changed());
        }
        Ok(reviewed)
    }
}

/// Move-only Save draft constructed from a current explicit review; no Debug
/// or automatic serialization of the caller's unsaved arguments.
pub struct TemplateInput(Spec);
impl TemplateInput {
    pub fn from_review(
        label: &str,
        review: &ShellReview,
        policy: ArgumentPersistence,
    ) -> io::Result<Self> {
        Ok(Self(Spec::from_review(label, review, policy)?))
    }
}

/// Immutable display record. No Debug because a stored custom argv can be
/// sensitive. This record has no command builder or launch authority.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    id: String,
    spec: Spec,
}
impl Template {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn label(&self) -> &str {
        &self.spec.label
    }
    pub fn kind(&self) -> ShellKind {
        self.spec.kind
    }
    pub fn executable_source(&self) -> &Path {
        Path::new(&self.spec.executable_source)
    }
    pub fn executable_expected(&self) -> &Path {
        Path::new(&self.spec.executable_expected)
    }
    pub fn cwd_source(&self) -> &Path {
        Path::new(&self.spec.cwd_source)
    }
    pub fn cwd_expected(&self) -> &Path {
        Path::new(&self.spec.cwd_expected)
    }
    pub fn requires_one_time_args(&self) -> bool {
        matches!(self.spec.arguments, ArgumentPolicy::OneTime)
    }
    pub fn stored_args(&self) -> Option<&[String]> {
        match &self.spec.arguments {
            ArgumentPolicy::Stored { argv } => Some(argv),
            _ => None,
        }
    }

    fn validate(&self) -> io::Result<()> {
        if !lower_hex(&self.id, 32) {
            return Err(invalid());
        }
        self.spec.validate()
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema: String,
    version: u32,
    revision: String,
    templates: Vec<Template>,
}
impl Document {
    fn new(templates: Vec<Template>) -> Self {
        Self {
            schema: SCHEMA.into(),
            version: VERSION,
            revision: nonce(),
            templates,
        }
    }
    fn validate(&self) -> io::Result<()> {
        if self.schema != SCHEMA
            || self.version != VERSION
            || !lower_hex(&self.revision, 32)
            || self.templates.len() > MAX_TEMPLATES
        {
            return Err(bad());
        }
        let mut ids = BTreeSet::new();
        let mut labels = BTreeSet::new();
        for row in &self.templates {
            row.validate().map_err(|_| bad())?;
            if !ids.insert(row.id()) || !labels.insert(row.label()) {
                return Err(bad());
            }
        }
        Ok(())
    }
}

fn read(path: &Path) -> io::Result<Option<Document>> {
    ordinary_path(path.parent().ok_or_else(invalid)?, true)?;
    ordinary_path(path, false)?;
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let bytes = crate::sftp::read_local_regular_bounded(path, MAX_BYTES).map_err(|_| bad())?;
    let doc: Document = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    doc.validate()?;
    Ok(Some(doc))
}

/// Stores only the explicit device-local templates file. Never loaded by
/// ordinary local-default/WSL or workspace snapshot/portable sync paths.
pub struct TemplateStore {
    path: PathBuf,
    doc: Option<Document>,
}
impl TemplateStore {
    pub fn open() -> io::Result<Self> {
        let dir = dirs::data_local_dir().ok_or_else(|| Error::other("找不到本机用户数据目录。"))?;
        Self::at(dir.join("NexaTermNativePreview").join(FILE))
    }

    pub fn at(path: PathBuf) -> io::Result<Self> {
        if !path_ok(&path, false) || path.file_name().and_then(|n| n.to_str()) != Some(FILE) {
            return Err(invalid());
        }
        let doc = read(&path)?;
        Ok(Self { path, doc })
    }

    pub fn templates(&self) -> &[Template] {
        self.doc
            .as_ref()
            .map_or(&[], |doc| doc.templates.as_slice())
    }
    pub fn reload(&mut self) -> io::Result<()> {
        let fresh = Self::at(self.path.clone())?;
        *self = fresh;
        Ok(())
    }
    fn verify(&self) -> io::Result<()> {
        if read(&self.path)? != self.doc {
            return Err(stale());
        }
        Ok(())
    }

    /// Explicit Save: no execution or mutation until cooperative CAS succeeds.
    pub fn create(&mut self, input: TemplateInput) -> io::Result<Template> {
        let mut rows = self.templates().to_vec();
        if rows.len() >= MAX_TEMPLATES {
            return Err(invalid());
        }
        let row = Template {
            id: nonce(),
            spec: input.0,
        };
        rows.push(row.clone());
        self.commit(rows)?;
        Ok(row)
    }

    /// Edit and remove require the exact displayed record, not just a label.
    pub fn replace(&mut self, expected: &Template, input: TemplateInput) -> io::Result<Template> {
        let mut rows = self.templates().to_vec();
        let row = rows
            .iter_mut()
            .find(|row| *row == expected)
            .ok_or_else(stale)?;
        row.spec = input.0;
        let saved = row.clone();
        self.commit(rows)?;
        Ok(saved)
    }
    pub fn remove(&mut self, expected: &Template) -> io::Result<()> {
        let mut rows = self.templates().to_vec();
        let index = rows
            .iter()
            .position(|row| row == expected)
            .ok_or_else(stale)?;
        rows.remove(index);
        self.commit(rows)
    }

    fn commit(&mut self, rows: Vec<Template>) -> io::Result<()> {
        let next = Document::new(rows);
        next.validate().map_err(|_| invalid())?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(|_| invalid())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let _lock = writer_lock(&self.path)?;
        self.verify()?;
        if self.templates() == next.templates {
            return Ok(());
        }
        let dir = self.path.parent().ok_or_else(invalid)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        ordinary_path(dir, true)?;
        ordinary_path(&self.path, false)?;
        self.verify()?;
        let result = if self.doc.is_some() {
            temp.persist(&self.path)
        } else {
            temp.persist_noclobber(&self.path)
        };
        result.map_err(|e| e.error)?;
        #[cfg(unix)]
        std::fs::File::open(dir)
            .and_then(|file| file.sync_all())
            .map_err(|_| {
                Error::other("本地 Shell 模板可能已保存，但目录持久化未确认；请重新读取。")
            })?;
        self.doc = Some(next);
        Ok(())
    }

    /// Explicit selection only: load is inert, this method checks current
    /// catalog and current paths, then returns a new review (not launch).
    pub fn prepare(
        &self,
        expected: &Template,
        one_time_args: Option<Vec<String>>,
    ) -> io::Result<TemplateReview> {
        self.prepare_with_cwd(expected, one_time_args, None)
    }

    /// Explicit caller-selected working directory for this launch only. No
    /// template modification; the executable and exact catalog are still
    /// bound, and the fresh directory is validated and shown in review.
    pub fn prepare_with_cwd(
        &self,
        expected: &Template,
        one_time_args: Option<Vec<String>>,
        cwd_override: Option<&Path>,
    ) -> io::Result<TemplateReview> {
        self.verify()?;
        if !self.templates().contains(expected) {
            return Err(stale());
        }
        let review = expected.spec.prepare(one_time_args, cwd_override)?;
        self.verify()?;
        let doc = self.doc.clone().ok_or_else(stale)?;
        Ok(TemplateReview {
            path: self.path.clone(),
            doc,
            review,
        })
    }
}

/// The document snapshot is only a stale-review guard. Explicit confirmation
/// rechecks it before consuming the one-shot launch; the actual PTY worker
/// still rechecks the reviewed executable/cwd metadata just before spawn.
pub struct TemplateReview {
    path: PathBuf,
    doc: Document,
    review: ShellReview,
}
impl TemplateReview {
    pub fn review(&self) -> &ShellReview {
        &self.review
    }
    /// Per-launch-only overrides; the captured exact document is unchanged
    /// and confirmation still performs the same stale-catalog CAS check.
    pub fn with_environment(mut self, environment: EnvironmentOverrides) -> Self {
        self.review = self.review.with_environment(environment);
        self
    }
    pub fn confirm(self) -> io::Result<ReviewedShell> {
        if read(&self.path)?.as_ref() != Some(&self.doc) {
            return Err(stale());
        }
        Ok(self.review.confirm())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{ffi::OsStr, fs};
    fn fixture(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"synthetic local profile, never execute").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }
    fn custom(dir: &Path, args: Vec<String>) -> ShellReview {
        let name = if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        };
        let file = fixture(dir, name);
        ShellReview::custom(&file, args, dir).unwrap()
    }
    fn input(
        dir: &Path,
        label: &str,
        args: Vec<String>,
        policy: ArgumentPersistence,
    ) -> TemplateInput {
        TemplateInput::from_review(label, &custom(dir, args), policy).unwrap()
    }

    #[test]
    fn unsaved_custom_argv_never_persisted_and_requires_explicit_fresh_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = TemplateStore::at(path.clone()).unwrap();
        assert!(!path.exists());
        let saved = store
            .create(input(
                dir.path(),
                "once",
                vec!["synthetic-not-stored".into()],
                ArgumentPersistence::OneTimeOnly,
            ))
            .unwrap();
        assert!(saved.requires_one_time_args());
        assert!(saved.stored_args().is_none());
        let bytes = fs::read_to_string(&path).unwrap();
        assert!(!bytes.contains("synthetic-not-stored"));
        assert!(!bytes.contains("argv"));
        let store = TemplateStore::at(path).unwrap();
        let row = &store.templates()[0];
        assert!(store.prepare(row, None).is_err());
        let prepared = store
            .prepare(row, Some(vec!["fresh literal".into(), "".into()]))
            .unwrap();
        assert_eq!(prepared.review().args(), ["fresh literal", ""]);
        let builder = prepared.confirm().unwrap().command().unwrap();
        assert_eq!(builder.get_argv()[1], OsStr::new("fresh literal"));
        assert_eq!(builder.get_argv()[2], OsStr::new(""));
    }

    #[test]
    fn explicit_cwd_override_is_fresh_and_never_changes_saved_directory_or_cas() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("saved-cwd");
        let alternate = dir.path().join("fresh-cwd");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&alternate).unwrap();
        let name = if cfg!(windows) {
            "fixture.exe"
        } else {
            "fixture"
        };
        let file = fixture(dir.path(), name);
        let reviewed = ShellReview::custom(&file, vec![], &original).unwrap();
        let path = dir.path().join(FILE);
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let row = store
            .create(
                TemplateInput::from_review("cwd", &reviewed, ArgumentPersistence::OneTimeOnly)
                    .unwrap(),
            )
            .unwrap();
        let before = fs::read(&path).unwrap();
        let normal = store.prepare(&row, Some(vec![])).unwrap();
        assert_eq!(normal.review().cwd(), original.canonicalize().unwrap());
        drop(normal);
        let overridden = store
            .prepare_with_cwd(&row, Some(vec![]), Some(&alternate))
            .unwrap();
        assert_eq!(overridden.review().cwd(), alternate.canonicalize().unwrap());
        assert_eq!(
            overridden.confirm().unwrap().command().unwrap().get_cwd(),
            Some(&alternate.canonicalize().unwrap().into_os_string())
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(
            store
                .prepare_with_cwd(&row, Some(vec![]), Some(Path::new("relative")))
                .is_err()
        );
        // A missing saved directory may only be bypassed by an explicit,
        // separately validated override, never an inferred default.
        drop(reviewed);
        fs::remove_dir(&original).unwrap();
        assert!(store.prepare(&row, Some(vec![])).is_err());
        let pending = store
            .prepare_with_cwd(&row, Some(vec![]), Some(&alternate))
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        store.remove(&row).unwrap();
        assert_eq!(
            pending.confirm().err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[test]
    fn explicit_plaintext_argv_roundtrip_exact_no_silent_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let args = vec!["literal ;&".into(), "".into(), "a b".into()];
        store
            .create(input(
                dir.path(),
                "stored",
                args.clone(),
                ArgumentPersistence::ExplicitPlaintext,
            ))
            .unwrap();
        let store = TemplateStore::at(path).unwrap();
        let row = &store.templates()[0];
        assert_eq!(row.stored_args(), Some(args.as_slice()));
        assert!(store.prepare(row, Some(vec![])).is_err());
        let review = store.prepare(row, None).unwrap();
        assert_eq!(review.review().args(), args);
        assert!(review.confirm().unwrap().command().is_ok());
    }

    #[test]
    fn fixed_args_are_derived_not_persisted_even_with_explicit_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let name = if cfg!(windows) { "pwsh.exe" } else { "pwsh" };
        let file = fixture(dir.path(), name);
        let review =
            ShellReview::prepare_template(ShellKind::PowerShell, &file, None, dir.path()).unwrap();
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let row = store
            .create(
                TemplateInput::from_review("pwsh", &review, ArgumentPersistence::ExplicitPlaintext)
                    .unwrap(),
            )
            .unwrap();
        assert!(!row.requires_one_time_args());
        assert!(row.stored_args().is_none());
        assert!(!fs::read_to_string(path).unwrap().contains("-NoLogo"));
        let prepared = store.prepare(&row, None).unwrap();
        assert_eq!(prepared.review().args(), ["-NoLogo", "-NoProfile"]);
        assert!(prepared.confirm().unwrap().command().is_ok());
    }

    #[test]
    fn environment_overrides_never_persist_even_when_argv_explicitly_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let key = "NEXATERM_FIXTURE_EPHEMERAL_ENV";
        let value = "synthetic override only";
        let environment = || EnvironmentOverrides::new(vec![(key.into(), value.into())]).unwrap();
        let review =
            custom(dir.path(), vec!["explicit argv".into()]).with_environment(environment());
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let row = store
            .create(
                TemplateInput::from_review(
                    "saved",
                    &review,
                    ArgumentPersistence::ExplicitPlaintext,
                )
                .unwrap(),
            )
            .unwrap();
        let before = fs::read_to_string(&path).unwrap();
        assert!(before.contains("explicit argv"));
        assert!(!before.contains(key) && !before.contains(value));
        let saved = store.prepare(&row, None).unwrap();
        assert!(saved.review().environment().is_empty());
        let saved = saved.with_environment(environment());
        assert_eq!(
            saved.review().environment().entries().collect::<Vec<_>>(),
            [(key, value)]
        );
        assert_eq!(
            saved.confirm().unwrap().command().unwrap().get_env(key),
            Some(OsStr::new(value))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        let pending = store
            .prepare(&row, None)
            .unwrap()
            .with_environment(environment());
        store.remove(&row).unwrap();
        assert_eq!(
            pending.confirm().err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[test]
    fn stale_writer_and_stale_confirmation_are_rejected_preserving_exact_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut one = TemplateStore::at(path.clone()).unwrap();
        let mut other = TemplateStore::at(path.clone()).unwrap();
        let row = one
            .create(input(
                dir.path(),
                "one",
                vec![],
                ArgumentPersistence::OneTimeOnly,
            ))
            .unwrap();
        let prior = fs::read(&path).unwrap();
        assert_eq!(
            other
                .create(input(
                    dir.path(),
                    "second",
                    vec![],
                    ArgumentPersistence::OneTimeOnly
                ))
                .err()
                .unwrap()
                .kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(fs::read(&path).unwrap(), prior);
        other.reload().unwrap();
        let review = one.prepare(&row, Some(vec![])).unwrap();
        other.remove(&row).unwrap();
        assert_eq!(
            review.confirm().err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        assert_eq!(one.remove(&row).unwrap_err().kind(), ErrorKind::WouldBlock);
        assert!(TemplateStore::at(path).unwrap().templates().is_empty());
    }

    #[test]
    fn missing_program_loads_inert_but_cannot_prepare_and_unknown_schema_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let row = store
            .create(input(
                dir.path(),
                "gone",
                vec![],
                ArgumentPersistence::OneTimeOnly,
            ))
            .unwrap();
        fs::remove_file(row.executable_source()).unwrap();
        let current = TemplateStore::at(path.clone()).unwrap();
        assert_eq!(current.templates().len(), 1);
        assert!(current.prepare(&row, Some(vec![])).is_err());
        let mut doc: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        doc["version"] = 99.into();
        let bad_data = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &bad_data).unwrap();
        assert!(TemplateStore::at(path.clone()).is_err());
        assert!(store.remove(&row).is_err());
        assert_eq!(fs::read(path).unwrap(), bad_data);
    }

    #[test]
    fn duplicates_and_unknown_fields_do_not_replace_current_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let row = store
            .create(input(
                dir.path(),
                "one",
                vec![],
                ArgumentPersistence::OneTimeOnly,
            ))
            .unwrap();
        let before = fs::read(&path).unwrap();
        assert!(
            store
                .create(input(
                    dir.path(),
                    "one",
                    vec![],
                    ArgumentPersistence::OneTimeOnly
                ))
                .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut doc: serde_json::Value = serde_json::from_slice(&before).unwrap();
        doc["templates"][0]["spec"]["env"] = serde_json::json!({"UNSUPPORTED":"value"});
        let bad_data = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &bad_data).unwrap();
        assert!(TemplateStore::at(path.clone()).is_err());
        assert!(store.remove(&row).is_err());
        assert_eq!(fs::read(path).unwrap(), bad_data);
    }

    #[test]
    fn over_capacity_and_over_size_file_are_not_repaired_or_executed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut store = TemplateStore::at(path.clone()).unwrap();
        let row = store
            .create(input(
                dir.path(),
                "one",
                vec![],
                ArgumentPersistence::OneTimeOnly,
            ))
            .unwrap();
        let mut doc = store.doc.clone().unwrap();
        doc.templates = (0..=MAX_TEMPLATES)
            .map(|i| {
                let mut next = row.clone();
                next.id = format!("{i:032x}");
                next.spec.label = format!("synthetic-{i}");
                next
            })
            .collect();
        let too_many = serde_json::to_vec(&doc).unwrap();
        fs::write(&path, &too_many).unwrap();
        assert!(TemplateStore::at(path.clone()).is_err());
        assert!(store.remove(&row).is_err());
        assert_eq!(fs::read(&path).unwrap(), too_many);
        let oversized = vec![b' '; MAX_BYTES as usize + 1];
        fs::write(&path, &oversized).unwrap();
        assert!(TemplateStore::at(path.clone()).is_err());
        assert_eq!(fs::read(path).unwrap(), oversized);
    }

    #[cfg(unix)]
    #[test]
    fn new_canonical_alias_target_requires_explicit_template_replacement() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let first = fixture(dir.path(), "first");
        let second = fixture(dir.path(), "second");
        let alias = dir.path().join("alias");
        symlink(&first, &alias).unwrap();
        let review = ShellReview::custom(&alias, vec![], dir.path()).unwrap();
        let mut store = TemplateStore::at(dir.path().join(FILE)).unwrap();
        let row = store
            .create(
                TemplateInput::from_review("alias", &review, ArgumentPersistence::OneTimeOnly)
                    .unwrap(),
            )
            .unwrap();
        fs::remove_file(&alias).unwrap();
        symlink(&second, &alias).unwrap();
        assert_eq!(
            store.prepare(&row, Some(vec![])).err().unwrap().kind(),
            ErrorKind::WouldBlock
        );
        let fresh = ShellReview::custom(&alias, vec![], dir.path()).unwrap();
        let updated = store
            .replace(
                &row,
                TemplateInput::from_review("alias", &fresh, ArgumentPersistence::OneTimeOnly)
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(row.id(), updated.id());
        assert_ne!(row.executable_expected(), updated.executable_expected());
        assert!(store.prepare(&row, Some(vec![])).is_err());
        assert!(
            store
                .prepare(&updated, Some(vec![]))
                .unwrap()
                .confirm()
                .unwrap()
                .command()
                .is_ok()
        );
    }
}
