use super::valid_address;
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QuickTarget {
    pub address: String,
    pub user: Option<String>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuickError {
    Empty,
    Address,
    Password,
    Port,
}
pub fn offer_quick(input: &str, saved_matches: usize) -> bool {
    let v = input.trim();
    !v.is_empty()
        && (v.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("ssh://"))
            || v.contains('@')
            || saved_matches == 0)
}
pub fn parse_quick(input: &str) -> Result<QuickTarget, QuickError> {
    let value = input.trim();
    if value.is_empty() {
        return Err(QuickError::Empty);
    }
    if value.len() > 1024 || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(QuickError::Address);
    }
    let url = value
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("ssh://"));
    let mut v = if url { &value[6..] } else { value };
    if url {
        v = v.strip_suffix('/').unwrap_or(v);
    }
    if v.contains(['/', '?', '#', '\\', '%']) {
        return Err(QuickError::Address);
    }
    let (user, a) = if let Some((u, a)) = v.split_once('@') {
        if u.contains(':') {
            return Err(QuickError::Password);
        }
        if u.is_empty()
            || a.contains('@')
            || u.chars()
                .any(|c| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.' | '+' | '$'))
        {
            return Err(QuickError::Address);
        }
        (Some(u.to_owned()), a)
    } else {
        (None, v)
    };
    let (host, port) = if a.starts_with('[') {
        let end = a.find(']').ok_or(QuickError::Address)?;
        let h = &a[..=end];
        let tail = &a[end + 1..];
        if tail.is_empty() {
            (h, 22)
        } else if url {
            (
                h,
                parse_port(tail.strip_prefix(':').ok_or(QuickError::Address)?)?,
            )
        } else {
            return Err(QuickError::Address);
        }
    } else if let Some((h, p)) = a.split_once(':') {
        if !url || p.contains(':') {
            return Err(QuickError::Address);
        }
        (h, parse_port(p)?)
    } else {
        (a, 22)
    };
    let address = format!("{host}:{port}");
    if !valid_address(&address) {
        return Err(QuickError::Address);
    }
    Ok(QuickTarget { address, user })
}
fn parse_port(p: &str) -> Result<u16, QuickError> {
    if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
        return Err(QuickError::Port);
    }
    p.parse::<u16>()
        .ok()
        .filter(|n| *n != 0)
        .ok_or(QuickError::Port)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn examples() {
        assert_eq!(
            parse_quick("ops@example.com").unwrap(),
            QuickTarget {
                address: "example.com:22".into(),
                user: Some("ops".into())
            }
        );
        assert_eq!(
            parse_quick("ssh://ops@[2001:db8::1]:2222/")
                .unwrap()
                .address,
            "[2001:db8::1]:2222"
        );
        assert_eq!(parse_quick("SSH://host").unwrap().address, "host:22");
        assert_eq!(parse_quick("ops:secret@host"), Err(QuickError::Password));
        assert_eq!(
            parse_quick("ssh://ops:secret@host"),
            Err(QuickError::Password)
        );
        for x in [
            "host:2202",
            "ops@host:2202",
            "ssh://host/path",
            "ssh://host?x",
            "ssh://host#x",
            "evil@host;rm",
            "ssh://%6fps@host",
            "ssh://a@b@host",
            "ssh://2001:db8::1",
            "ssh://host//",
        ] {
            assert!(parse_quick(x).is_err());
        }
        assert_eq!(parse_quick("ssh://host:65536"), Err(QuickError::Port));
        assert_eq!(parse_quick("ssh://host:0"), Err(QuickError::Port));
        assert!(!offer_quick("host", 2));
        assert!(offer_quick("ops@host", 2));
        assert!(offer_quick("host", 0));
    }
}
