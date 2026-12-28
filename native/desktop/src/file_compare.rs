//! Read-only, bounded line comparison for two complete text snapshots.
use std::time::Duration;

use gpui_kit::component::diff::DiffFile;
use session_core::sftp::TEXT_MAX_BYTES;
use similar::{ChangeTag, TextDiff};

const MAX_LINES: usize = 16_384;
const MAX_LINE_BYTES: usize = 32 * 1024;
const ALIGN_TIMEOUT: Duration = Duration::from_millis(120);

/// Shared preflight for local reads and the complete remote snapshot. In particular,
/// no remote read needs to start for a local file which fails this validation.
pub(crate) fn validate_text(bytes: &[u8]) -> Result<&str, &'static str> {
    if bytes.len() > TEXT_MAX_BYTES {
        return Err("仅支持 1 MiB 以内的文本比较。");
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "仅支持 UTF-8 文本比较。")?;
    if text.contains('\0') {
        return Err("不支持含 NUL 的文本比较。");
    }
    for (index, line) in text.split_inclusive('\n').enumerate() {
        if index >= MAX_LINES || line.len() > MAX_LINE_BYTES {
            return Err("文本比较最多支持 16,384 行、每行 32 KiB。");
        }
    }
    Ok(text)
}

/// Produce one complete, read-only GPUI document. The actual source names are
/// shown separately by the caller; patch headers never contain untrusted paths.
/// The deadline may yield a non-minimal alignment, so callers must not present
/// the hunk counts as an exact shortest edit script. Byte equality is exact.
pub(crate) fn build_diff(left: &str, right: &str) -> Result<DiffFile, &'static str> {
    let patch = comparison_patch(left, right)?;
    let mut files = DiffFile::parse(&patch).map_err(|_| "无法生成文本比较视图。")?;
    if files.len() != 1 || files[0].is_truncated() || files[0].is_binary() {
        return Err("无法生成完整的文本比较视图。");
    }
    Ok(files.remove(0))
}

fn comparison_patch(left: &str, right: &str) -> Result<String, &'static str> {
    let left = validate_text(left.as_bytes())?;
    let right = validate_text(right.as_bytes())?;
    let old_lines: Vec<_> = left.split_inclusive('\n').collect();
    let new_lines: Vec<_> = right.split_inclusive('\n').collect();
    let mut patch =
        String::with_capacity(left.len() + right.len() + old_lines.len() + new_lines.len() + 256);
    patch.push_str("--- a/comparison.txt\n+++ b/comparison.txt\n");
    if old_lines.is_empty() && new_lines.is_empty() {
        return Ok(patch);
    }
    patch.push_str(&format!(
        "@@ -{},{} +{},{} @@\n",
        usize::from(!old_lines.is_empty()),
        old_lines.len(),
        usize::from(!new_lines.is_empty()),
        new_lines.len()
    ));
    // Use complete lines including LF or CRLF. A conventional unified writer
    // may normalize endings; here literal source bytes are retained and the
    // final incomplete line is represented with Git's newline marker.
    // Equal snapshots never enter the deadline-limited aligner: they must
    // remain unchanged even on a heavily loaded workstation.
    if left == right {
        for line in old_lines {
            append_patch_line(&mut patch, ' ', line);
        }
    } else {
        let diff = TextDiff::configure()
            .timeout(ALIGN_TIMEOUT)
            .diff_slices(&old_lines, &new_lines);
        for change in diff.iter_all_changes() {
            let tag = match change.tag() {
                ChangeTag::Equal => ' ',
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
            };
            append_patch_line(&mut patch, tag, change.value());
        }
    }
    Ok(patch)
}

fn append_patch_line(patch: &mut String, tag: char, line: &str) {
    patch.push(tag);
    patch.push_str(line);
    if !line.ends_with('\n') {
        patch.push_str("\n\\ No newline at end of file\n");
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_LINE_BYTES, MAX_LINES, build_diff, comparison_patch, validate_text};

    #[test]
    fn compare_preflight_rejects_invalid_or_excessive_text() {
        assert!(validate_text(b"x\xFF").is_err());
        assert!(validate_text(b"x\0").is_err());
        assert!(validate_text(&vec![b'x'; super::TEXT_MAX_BYTES + 1]).is_err());
        assert!(validate_text(&vec![b'x'; MAX_LINE_BYTES + 1]).is_err());
        assert!(validate_text(&vec![b'\n'; MAX_LINES + 1]).is_err());
        assert_eq!(validate_text("中文\r\n末行".as_bytes()), Ok("中文\r\n末行"));
        assert!(validate_text(&vec![b'\n'; MAX_LINES]).is_ok());
        assert!(validate_text(&vec![b'x'; MAX_LINE_BYTES]).is_ok());
    }

    #[test]
    fn compare_preserves_crlf_bom_and_final_newline() {
        let old = "\u{feff}中文\r\n末行\n";
        let new = "中文\n末行";
        let patch = comparison_patch(old, new).expect("valid patch");
        assert!(patch.contains("-\u{feff}中文\r\n"));
        assert!(patch.contains("+中文\n"));
        assert!(patch.contains("+末行\n\\ No newline at end of file\n"));
        let file = build_diff(old, new).expect("GPUI should parse the patch");
        assert_eq!((file.additions(), file.deletions()), (2, 2));
        assert!(file.has_changes());
        assert!(!file.is_truncated());
    }

    #[test]
    fn compare_equal_empty_and_one_empty_side() {
        for text in ["", "同样\r\n", "同样", "\n\n"] {
            assert!(!build_diff(text, text).expect("equal text").has_changes());
        }
        let file = build_diff("", "new\nline").expect("empty old");
        assert_eq!((file.additions(), file.deletions()), (2, 0));
        let file = build_diff("old\nline", "").expect("empty new");
        assert_eq!((file.additions(), file.deletions()), (0, 2));
    }

    #[test]
    fn compare_patch_like_content_stays_one_document() {
        let old = "-- fake\n++ fake\n@@ -1,1 +1,1 @@\n";
        let new = "--- /other\n+++ /secret\n\\ No newline at end of file\n";
        let file = build_diff(old, new).expect("literal patch-looking source");
        assert_eq!((file.additions(), file.deletions()), (3, 3));
        assert_eq!(file.path().as_ref(), "comparison.txt");
        assert_eq!(file.source_lines().count(), 6);
    }
}
