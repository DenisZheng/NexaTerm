// Run on a separate exec channel; do not print the command or its reply in the PTY.
pub(super) const COMMAND: &str = r#"command printf '\000NEXATERM_HOME\000%s\000' "${HOME-}""#;
pub(super) const MAX_OUTPUT_BYTES: usize = 8192;
const MARKER: &[u8] = b"\0NEXATERM_HOME\0";

pub(super) fn parse(stdout: &[u8]) -> Option<String> {
    let mut frames = stdout
        .windows(MARKER.len())
        .enumerate()
        .filter(|(_, window)| *window == MARKER);
    let (index, _) = frames.next()?;
    if frames.next().is_some() {
        return None;
    }
    let payload = &stdout[index + MARKER.len()..];
    let end = payload.iter().position(|byte| *byte == 0)?;
    let path = std::str::from_utf8(&payload[..end]).ok()?;
    if !path.starts_with('/') || path.chars().any(char::is_control) {
        return None;
    }
    Some(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_servers_absolute_home_and_separates_shell_banners() {
        assert_eq!(
            parse(b"login banner\n\0NEXATERM_HOME\0/mnt/localhome/fixture user\0"),
            Some("/mnt/localhome/fixture user".into())
        );
        assert_eq!(parse(b"\0NEXATERM_HOME\0/root\0"), Some("/root".into()));
        assert_eq!(parse(b"\0NEXATERM_HOME\0/\0"), Some("/".into()));
    }

    #[test]
    fn rejects_unframed_empty_relative_truncated_and_ambiguous_values() {
        for output in [
            b"/home/fixture".as_slice(),
            b"\0NEXATERM_HOME\0\0",
            b"\0NEXATERM_HOME\0tmp\0",
            b"\0NEXATERM_HOME\0/home/fixture",
            b"\0NEXATERM_HOME\0/x\n/y\0",
            b"\0NEXATERM_HOME\0/x\0NEXATERM_HOME\0/y\0",
        ] {
            assert_eq!(parse(output), None);
        }
    }
}
