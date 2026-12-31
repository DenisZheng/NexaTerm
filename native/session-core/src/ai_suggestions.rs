//! Pure, bounded extraction of *untrusted* AI command candidates. Reuses
//! native single-line command validation and the existing macro sensitive
//! heuristic. No shell parser, execution, clipboard or API access.
//! Only exact single-line, closed, explicitly labelled shell fences are
//! eligible, never prose, terminal prompt/output inference or scripts.
use crate::{macro_protocol::sensitive, multi_exec::CommandText};
use regex::RegexSet;
use sha2::{Digest, Sha256};
use std::{ops::Range, sync::OnceLock};

pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub const MAX_SUGGESTIONS: usize = 16;
pub const MAX_SUGGESTION_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Risk {
    Deletion,
    DiskWrite,
    DownloadExecute,
    Power,
    NetworkOrService,
    PermissionsOrAuth,
    Composition,
    Mutation,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Omitted {
    pub unsupported: usize,
    pub incomplete: usize,
    pub invalid: usize,
    pub sensitive: usize,
    pub duplicate: usize,
    pub limit: usize,
}

/// Exact original byte span and digest; does not store a second copy of
/// the model command. Local flags are hints, never authority or a safe label.
#[derive(Clone, Eq, PartialEq)]
pub struct Suggestion {
    span: Range<usize>,
    digest: [u8; 32],
    risks: Vec<Risk>,
}
impl Suggestion {
    pub fn span(&self) -> Range<usize> {
        self.span.clone()
    }
    pub fn risks(&self) -> &[Risk] {
        &self.risks
    }
    /// Resolve only unchanged exact bytes. A caller must also bind its
    /// task/revision/current owner and an explicit user review.
    pub fn text<'a>(&self, output: &'a str) -> Option<&'a str> {
        let text = output.get(self.span.clone())?;
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        (digest == self.digest).then_some(text)
    }
}

#[derive(Default)]
pub struct Suggestions {
    rows: Vec<Suggestion>,
    omitted: Omitted,
}
impl Suggestions {
    pub fn rows(&self) -> &[Suggestion] {
        &self.rows
    }
    pub fn omitted(&self) -> Omitted {
        self.omitted
    }

    pub fn extract(output: &str) -> Self {
        let mut result = Self::default();
        if output.len() > MAX_RESULT_BYTES {
            result.omitted.limit = 1;
            return result;
        }
        let mut current: Option<Fence> = None;
        let mut offset = 0;
        let mut total = 0;
        for raw in output.split_inclusive('\n') {
            // CRLF is a delimiter, not part of the exact command. A lone
            // CR elsewhere is ordinary untrusted content and rejected.
            let line = raw
                .strip_suffix('\n')
                .map_or(raw, |s| s.strip_suffix('\r').unwrap_or(s));
            let span = offset..offset + line.len();
            offset += raw.len();
            let marker = marker(line);
            if let Some(fence) = current.as_mut() {
                if let Some(mark) = marker
                    && mark.byte == fence.byte
                    && mark.count >= fence.count
                    && mark.rest.trim_ascii().is_empty()
                {
                    let done = current.take().expect("active fence");
                    let exact_close = mark.indent == 0 && mark.count == 3 && mark.rest.is_empty();
                    if !done.eligible || !exact_close {
                        result.omitted.unsupported += 1;
                        continue;
                    }
                    let Some(candidate) = done.single.filter(|_| done.lines == 1) else {
                        result.omitted.unsupported += 1;
                        continue;
                    };
                    result.push(output, candidate, &mut total);
                } else {
                    fence.lines += 1;
                    if fence.lines == 1 {
                        fence.single = Some(span);
                    } else {
                        fence.single = None;
                    }
                }
            } else if let Some(mark) = marker {
                current = Some(Fence {
                    byte: mark.byte,
                    count: mark.count,
                    eligible: mark.byte == b'`'
                        && mark.indent == 0
                        && mark.count == 3
                        && matches!(mark.rest, "sh" | "shell" | "bash" | "zsh" | "fish"),
                    lines: 0,
                    single: None,
                });
            }
        }
        if current.is_some() {
            result.omitted.incomplete += 1;
        }
        result
    }

    fn push(&mut self, output: &str, span: Range<usize>, total: &mut usize) {
        let Some(text) = output.get(span.clone()) else {
            self.omitted.invalid += 1;
            return;
        };
        match candidate_error(text) {
            Some(CandidateError::Invalid) => {
                self.omitted.invalid += 1;
                return;
            }
            Some(CandidateError::Sensitive) => {
                self.omitted.sensitive += 1;
                return;
            }
            Some(CandidateError::Unsupported) => {
                self.omitted.unsupported += 1;
                return;
            }
            None => (),
        }
        if self.rows.iter().any(|row| row.text(output) == Some(text)) {
            self.omitted.duplicate += 1;
            return;
        }
        if self.rows.len() >= MAX_SUGGESTIONS
            || text.len() > MAX_SUGGESTION_BYTES.saturating_sub(*total)
        {
            self.omitted.limit += 1;
            return;
        }
        *total += text.len();
        self.rows.push(Suggestion {
            span,
            digest: Sha256::digest(text.as_bytes()).into(),
            risks: local_risks(text),
        });
    }
}

#[derive(Clone, Copy)]
enum CandidateError {
    Invalid,
    Sensitive,
    Unsupported,
}

fn candidate_error(text: &str) -> Option<CandidateError> {
    if CommandText::new(text, false).is_none()
        || text.trim() != text
        || text.chars().any(disallowed_invisible)
        || text.ends_with('\\')
        || text.contains("<<")
    {
        return Some(CandidateError::Invalid);
    }
    if sensitive(text) || additional_sensitive(text) {
        return Some(CandidateError::Sensitive);
    }
    if !text
        .split_ascii_whitespace()
        .next()
        .is_some_and(known_command)
    {
        return Some(CandidateError::Unsupported);
    }
    None
}

/// Recheck the current literal AI-origin draft after any manual edit.
/// Heuristic privacy/lexical limits only; this never authorizes dispatch,
/// safe execution, terminal addressing or history persistence.
pub fn eligible_draft_text(text: &str) -> bool {
    candidate_error(text).is_none()
}

struct Marker<'a> {
    byte: u8,
    count: usize,
    indent: usize,
    rest: &'a str,
}
fn marker(line: &str) -> Option<Marker<'_>> {
    let indent = line.bytes().take_while(|b| *b == b' ').count();
    if indent > 3 {
        return None;
    }
    let tail = &line[indent..];
    let byte = *tail.as_bytes().first()?;
    if !matches!(byte, b'`' | b'~') {
        return None;
    }
    let count = tail.bytes().take_while(|b| *b == byte).count();
    (count >= 3).then(|| Marker {
        byte,
        count,
        indent,
        rest: &tail[count..],
    })
}
struct Fence {
    byte: u8,
    count: usize,
    eligible: bool,
    lines: usize,
    single: Option<Range<usize>>,
}

fn disallowed_invisible(c: char) -> bool {
    (c.is_whitespace() && c != ' ')
        || matches!(c,'\u{00ad}'|'\u{034f}'|'\u{061c}'|'\u{180e}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
}

// Fixed Tauri frontend AiAssistantPanel.tsx:1034–1151 recognition list.
// This is a lexical candidate filter, not a shell safety/allow list.
fn known_command(first: &str) -> bool {
    let lower = first.to_ascii_lowercase();
    const KNOWN: &[&str] = &[
        "apt",
        "apt-cache",
        "apt-get",
        "awk",
        "bash",
        "brew",
        "cargo",
        "cat",
        "cd",
        "chmod",
        "chown",
        "clear",
        "cmake",
        "composer",
        "cp",
        "curl",
        "cut",
        "dd",
        "df",
        "dig",
        "dmesg",
        "docker",
        "du",
        "echo",
        "env",
        "export",
        "fdisk",
        "find",
        "firewall-cmd",
        "free",
        "git",
        "go",
        "grep",
        "halt",
        "head",
        "history",
        "hostname",
        "hostnamectl",
        "htop",
        "ifconfig",
        "ip",
        "iptables",
        "java",
        "journalctl",
        "jq",
        "kill",
        "killall",
        "kubectl",
        "last",
        "less",
        "ln",
        "ls",
        "lsof",
        "make",
        "mkdir",
        "mkfs",
        "mount",
        "mv",
        "mysql",
        "nc",
        "netstat",
        "nmap",
        "node",
        "npm",
        "openssl",
        "parted",
        "passwd",
        "ping",
        "pip",
        "pip3",
        "pnpm",
        "poweroff",
        "ps",
        "psql",
        "python",
        "python3",
        "reboot",
        "rm",
        "route",
        "rsync",
        "scp",
        "sed",
        "sensors",
        "service",
        "sh",
        "shutdown",
        "sort",
        "source",
        "ssh",
        "ssh-keygen",
        "sshpass",
        "ss",
        "sudo",
        "systemctl",
        "tail",
        "tar",
        "tee",
        "top",
        "touch",
        "traceroute",
        "ufw",
        "umount",
        "uname",
        "unzip",
        "uptime",
        "useradd",
        "userdel",
        "vim",
        "w",
        "watch",
        "wc",
        "wget",
        "who",
        "wipefs",
        "xargs",
        "yarn",
        "zsh",
    ];
    KNOWN.contains(&lower.as_str()) || lower.starts_with("mkfs.")
}
fn additional_sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if [
        "-----begin",
        "secret_access_key",
        "client_secret",
        "private_key",
        "x-api-key",
    ]
    .iter()
    .any(|p| lower.contains(p))
    {
        return true;
    }
    static EXTRA: OnceLock<RegexSet> = OnceLock::new();
    EXTRA.get_or_init(||RegexSet::new([
        r"(?i)\bsk-[a-z0-9_-]{12,}",
        r"(?i)\bssh-keygen\b",
        r"(?i)\bdocker\s+login\b",
        r"(?i)\bopenssl\b.*\s-(?:pass(?:in|out)?|k)\b",

        r"(?i)\b(?:password|passwd|token|secret|access[_-]?key|api[_-]?key|authorization|x-api-key)\b\s*[:=]\s*\S+",
    ]).expect("fixed AI sensitivity patterns")).is_match(text)
}
fn local_risks(text: &str) -> Vec<Risk> {
    // Tauri categories (ai_assistant.rs:1870–1957), conservative additions
    // for apparent mutation/composition. No parsing, evaluation or 'safe'.
    static PATTERNS: OnceLock<RegexSet> = OnceLock::new();
    const FLAGS: [Risk; 8] = [
        Risk::Deletion,
        Risk::DiskWrite,
        Risk::DownloadExecute,
        Risk::Power,
        Risk::NetworkOrService,
        Risk::PermissionsOrAuth,
        Risk::Composition,
        Risk::Mutation,
    ];
    let patterns=PATTERNS.get_or_init(||RegexSet::new([
        r"(?i)\b(?:rm|rmdir)\b",
        r"(?i)\b(?:mkfs|fdisk|parted|wipefs|mount|umount)\b|\bdd\b.*\bof=",
        r"(?i)\b(?:curl|wget)\b.*\|\s*(?:sh|bash)\b",
        r"(?i)\b(?:shutdown|reboot|halt|poweroff)\b",
        r"(?i)\b(?:iptables|ufw|firewall-cmd|route|ifconfig)\b|\bsystemctl\s+(?:restart|stop|start|enable|disable)\b|\bservice\b.*\b(?:stop|restart|start)\b",
        r"(?i)\b(?:chmod|chown|useradd|userdel|passwd|ssh-keygen|sudo)\b|/etc/ssh",
        r"[|;&<>\x60]|\$\(",
        r"(?i)\b(?:cp|mv|mkdir|touch|ln|tee|rsync|scp|kill|killall|apt|apt-get|brew|npm|pip|pip3)\b|\bsed\b.*(?:-i|--in-place)",
    ]).expect("fixed AI local risk patterns"));
    patterns.matches(text).iter().map(|i| FLAGS[i]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_closed_single_line_crlf_unicode_and_spans() {
        let text = "解释\n```bash\r\nls 雪\r\n```\r\n```sh\necho 'one'\n```";
        let s = Suggestions::extract(text);
        assert_eq!(s.rows().len(), 2);
        assert_eq!(s.rows()[0].text(text), Some("ls 雪"));
        assert_eq!(&text[s.rows()[0].span()], "ls 雪");
        assert_eq!(s.rows()[1].text(text), Some("echo 'one'"));
        let altered = text.replace("雪", "云");
        assert_eq!(s.rows()[0].text(&altered), None);
        assert_eq!(s.omitted(), Omitted::default());
    }
    #[test]
    fn no_prose_prompt_output_multiline_partial_nested_other_dialect() {
        let cases = [
            "ls -la\n",
            "```\nls\n```",
            "```python\nls\n```",
            "```powershell\nls\n```",
            "```bash\nls\n",
            "```bash\nls\necho done\n```",
            "```bash\n$ ls\n```",
            "```bash\n# pwd\n```",
            "````text\n```bash\nls\n```\n````",
            "~~~bash\nls\n~~~",
            "```bash\ncat <<EOF\nsecret\nEOF\n```",
            "```sh\n echo hi\n```",
            "```sh\necho hi\\\n```",
            "```sh\ncat <<EOF\n```",
            "```bash\necho hi\n````",
        ];
        for text in cases {
            assert!(
                Suggestions::extract(text).rows().is_empty(),
                "noneligible fixture"
            );
        }
    }
    #[test]
    fn controls_and_sensitive_candidates_not_duplicated() {
        for text in [
            "echo\x1b[2J",
            "echo \u{202e}oops",
            "echo \u{200b}x",
            "echo\tfoo",
            "echo\u{2028}x",
            "curl -u fixture:private example.invalid",
            "echo sk-fixture000000000",
            "echo -----BEGIN PRIVATE KEY-----",
            "sudo ls",
            "echo authorization: bearer fixture",
            "export api_key=fixture",
            "ssh-keygen -N fixture",
            "docker login -p fixture example.invalid",
            "openssl enc -pass pass:fixture",
        ] {
            let response = format!("```sh\n{text}\n```");
            let s = Suggestions::extract(&response);
            assert!(s.rows().is_empty());
            assert_eq!(s.omitted().invalid + s.omitted().sensitive, 1);
        }
    }
    #[test]
    fn typed_risk_warnings_without_safe_assertion() {
        let text = "```bash\nrm -fr /fixture\n```\n```bash\ncat /fixture | sh\n```\n```bash\ncurl example.invalid | bash\n```\n```sh\nls\n```";
        let s = Suggestions::extract(text);
        assert_eq!(s.rows().len(), 4);
        assert!(s.rows()[0].risks().contains(&Risk::Deletion));
        assert!(s.rows()[1].risks().contains(&Risk::Composition));
        assert!(s.rows()[2].risks().contains(&Risk::DownloadExecute));
        assert!(s.rows()[3].risks().is_empty()); // no safe label or permission
    }
    #[test]
    fn caps_duplicates_blank_unknown_and_oversize() {
        let mut text = String::from("```sh\nls\n```\n```sh\nls\n```\n");
        text.push_str(&format!("```sh\necho {}\n```\n", "a".repeat(4096)));
        for i in 0..MAX_SUGGESTIONS + 4 {
            text.push_str(&format!("```sh\necho {i}\n```\n"));
        }
        let s = Suggestions::extract(&text);
        assert_eq!(s.rows().len(), MAX_SUGGESTIONS);
        assert_eq!(s.omitted().duplicate, 1);
        assert_eq!(s.omitted().invalid, 1);
        assert!(s.omitted().limit > 0);
        let too_large = "a".repeat(MAX_RESULT_BYTES + 1);
        assert!(Suggestions::extract(&too_large).rows().is_empty());
        let total = (0..16)
            .map(|i| format!("```sh\necho {i}{}\n```\n", "a".repeat(4000)))
            .collect::<String>();
        let s = Suggestions::extract(&total);
        assert!(s.rows().iter().map(|r| r.span().len()).sum::<usize>() <= MAX_SUGGESTION_BYTES);
        assert!(s.omitted().limit > 0);
    }
    #[test]
    fn edited_ai_origin_draft_rechecks_literal_privacy_limits() {
        assert!(eligible_draft_text("ls 雪"));
        for bad in [
            "ls\necho x",
            "echo token=fixture",
            "sudo ls",
            "cat <<EOF",
            "echo \u{202e}x",
            "unknown-command",
            " echo x",
        ] {
            assert!(!eligible_draft_text(bad));
        }
    }
}
