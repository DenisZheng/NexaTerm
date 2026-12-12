use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

pub(super) fn validate_local_copy_name(name: &str) -> io::Result<()> {
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    let stem_prefix = name.split('.').next().unwrap_or_default().trim_end();
    let reserved = stem_prefix.to_ascii_uppercase();
    let serial_device_suffix = |suffix: &str| {
        matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    };
    let device = matches!(reserved.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || reserved.strip_prefix("COM").is_some_and(serial_device_suffix)
        || reserved.strip_prefix("LPT").is_some_and(serial_device_suffix);
    if !extension.is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
        || stem_prefix.is_empty()
        || device
        || name.chars().any(|c| c.is_control() || matches!(c, '\\' | '/' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "new .txt file required"));
    }
    Ok(())
}

pub(super) fn write_new_text_copy(path: &Path, text: &str) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "absolute path required"));
    }
    #[cfg(windows)]
    if !matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_))
    ) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "drive path required"));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "file name required"))?;
    validate_local_copy_name(name)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.flush()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use super::{validate_local_copy_name, write_new_text_copy};

    #[test]
    fn requires_txt_and_rejects_windows_device_and_stream_names() {
        for name in ["test.exe", "test.txt.ps1", "test.txt:secret.txt", "NUL.txt", "CON .txt",
            "Com¹.txt", "LPT9.txt", "name.txt ", "folder/sub.txt"] {
            assert!(validate_local_copy_name(name).is_err(), "{name}");
        }
        for name in ["config.bashrc.txt", "应用配置.TXT"] {
            assert!(validate_local_copy_name(name).is_ok(), "{name}");
        }
        assert!(write_new_text_copy(Path::new("relative.txt"), "text").is_err());
    }

    #[test]
    fn preserves_utf8_and_crlf_and_never_overwrites() {
        // The fixture starts with a directory allocated exclusively by this test.
        let base = std::env::temp_dir().join(format!("nexaterm-copy-test-{}-{:#x}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir(&base).unwrap();
        let path = base.join("远程 文件.txt");
        write_new_text_copy(&path, "原内容\r\nline two").unwrap();
        assert_eq!(
            write_new_text_copy(&path, "replacement").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists,
        );
        assert_eq!(fs::read(&path).unwrap(), "原内容\r\nline two".as_bytes());
        #[cfg(unix)]
        {
            let link = base.join("existing-link.txt");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert_eq!(
                write_new_text_copy(&link, "replacement").unwrap_err().kind(),
                std::io::ErrorKind::AlreadyExists,
            );
            assert_eq!(fs::read(&path).unwrap(), "原内容\r\nline two".as_bytes());
        }
        fs::remove_dir_all(&base).unwrap();
    }
}
