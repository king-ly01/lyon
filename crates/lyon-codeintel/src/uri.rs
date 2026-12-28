use std::io;
use std::path::{Component, Path, PathBuf};

/// Percent-decodes a URI path segment, rejecting NUL bytes (`%00`) and malformed escapes.
pub fn percent_decode(input: &str) -> io::Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "truncated percent-escape in file URI",
                ));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid hex escape in file URI")
            })?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid hex escape in file URI")
            })?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL byte forbidden in file URI",
                ));
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL byte forbidden in file URI",
                ));
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "file URI path is not valid UTF-8",
        )
    })
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-encodes a normalized POSIX-style URI path (preserving `/`, `:` on drive letters, and RFC 3986 unreserved chars).
pub fn percent_encode_path(path_str: &str) -> String {
    let mut out = String::with_capacity(path_str.len());
    for b in path_str.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Pure cross-platform formatter converting a POSIX or Windows path string to a canonical `file://` URI.
pub fn format_file_uri_str(raw: &str) -> io::Result<String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot format empty or NUL-containing path as file URI",
        ));
    }
    if raw.starts_with(r"\\") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "UNC network paths are rejected for local file URIs",
        ));
    }
    let normalized = raw.replace('\\', "/");
    let bytes = normalized.as_bytes();
    // Windows drive letter path `C:/...` -> `file:///C:/...`
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let rest = &normalized[2..];
        let tail = if rest.is_empty() {
            "/"
        } else if rest.starts_with('/') {
            rest
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Windows drive-relative path is not absolute",
            ));
        };
        return Ok(format!(
            "file:///{drive}:{}",
            percent_encode_path(tail)
        ));
    }
    if !normalized.starts_with('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path must be absolute to format as file URI: {raw}"),
        ));
    }
    Ok(format!("file://{}", percent_encode_path(&normalized)))
}

/// Pure cross-platform parser converting a `file://` URI into a normalized local path string.
/// Rejects non-`file://` schemes, remote hosts (anything other than empty or `localhost`),
/// query/fragment suffixes, NUL bytes, and `..` traversal components.
pub fn parse_file_uri_str(uri: &str, target_windows: bool) -> io::Result<String> {
    let rest = uri.strip_prefix("file://").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("only local file:// URIs are allowed, got: {uri}"),
        )
    })?;
    if rest.contains('?') || rest.contains('#') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "query or fragment forbidden in file URI",
        ));
    }
    let path_part = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
        format!("/{after_localhost}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("remote host authority forbidden in file URI: {uri}"),
        ));
    };

    let decoded = percent_decode(&path_part)?;
    for seg in decoded.split(['/', '\\']) {
        if seg == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("path traversal '..' forbidden in file URI: {uri}"),
            ));
        }
    }

    let bytes = decoded.as_bytes();
    // `/C:/...` or `/c:/...` Windows drive form inside URI
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        if bytes.len() > 3 && bytes[3] != b'/' {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("malformed Windows drive URI: {uri}"),
            ));
        }
        let drive = (bytes[1] as char).to_ascii_uppercase();
        let tail = if bytes.len() == 3 { "/" } else { &decoded[3..] };
        if target_windows {
            return Ok(format!("{drive}:{}", tail.replace('/', "\\")));
        }
        return Ok(format!("{drive}:{tail}"));
    }

    if target_windows {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Windows file URI must include drive letter (e.g. file:///C:/...): {uri}"),
        ));
    }
    Ok(decoded)
}

/// Converts a local filesystem path to a canonical `file://` URI.
pub fn path_to_file_uri(path: &Path) -> io::Result<String> {
    let s = path.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8")
    })?;
    format_file_uri_str(s)
}

/// Converts a local `file://` URI to a host `PathBuf`.
pub fn file_uri_to_path(uri: &str) -> io::Result<PathBuf> {
    let s = parse_file_uri_str(uri, cfg!(windows))?;
    Ok(PathBuf::from(s))
}

/// Resolves a `file://` URI or workspace-relative path strictly inside `workspace_root`.
/// Fails closed on `..` traversal, non-`file://` schemes, or symlinks escaping `workspace_root`.
pub fn resolve_confined_path(workspace_root: &Path, uri_or_path: &str) -> io::Result<PathBuf> {
    let canon_root = std::fs::canonicalize(workspace_root)?;
    let raw_path = if uri_or_path.contains("://") {
        file_uri_to_path(uri_or_path)?
    } else {
        let p = PathBuf::from(uri_or_path);
        if p.is_absolute() {
            p
        } else {
            canon_root.join(p)
        }
    };

    for comp in raw_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("path traversal '..' rejected: {uri_or_path}"),
            ));
        }
    }

    if raw_path.exists() {
        let canon = std::fs::canonicalize(&raw_path)?;
        if !canon.starts_with(&canon_root) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "path escapes workspace root {}: {}",
                    canon_root.display(),
                    raw_path.display()
                ),
            ));
        }
        return Ok(canon);
    }

    // For a not-yet-existing file, canonicalize the nearest existing ancestor and verify confinement.
    let mut ancestor = raw_path.as_path();
    let mut tail_parts = Vec::new();
    while !ancestor.exists() {
        let name = ancestor.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "path has no existing ancestor")
        })?;
        tail_parts.push(name.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "path has no parent")
        })?;
    }
    let canon_ancestor = std::fs::canonicalize(ancestor)?;
    if !canon_ancestor.starts_with(&canon_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "path ancestor escapes workspace root {}: {}",
                canon_root.display(),
                raw_path.display()
            ),
        ));
    }
    let mut resolved = canon_ancestor;
    for part in tail_parts.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cross_platform_file_uri_round_trips_posix_and_windows() {
        assert_eq!(
            format_file_uri_str("/home/linyang/my proj/src/lib.rs").unwrap(),
            "file:///home/linyang/my%20proj/src/lib.rs"
        );
        assert_eq!(
            parse_file_uri_str("file:///home/linyang/my%20proj/src/lib.rs", false).unwrap(),
            "/home/linyang/my proj/src/lib.rs"
        );
        assert_eq!(
            format_file_uri_str(r"C:\Users\dev\my proj\src\main.rs").unwrap(),
            "file:///C:/Users/dev/my%20proj/src/main.rs"
        );
        assert_eq!(
            parse_file_uri_str("file:///c:/Users/dev/my%20proj/src/main.rs", true).unwrap(),
            r"C:\Users\dev\my proj\src\main.rs"
        );
    }

    #[test]
    fn rejects_non_file_remote_unc_nul_and_traversal_uris() {
        assert!(parse_file_uri_str("https://example.com/a.rs", false).is_err());
        assert!(parse_file_uri_str("file://evil.host/etc/passwd", false).is_err());
        assert!(parse_file_uri_str("file:///home/a/../etc/passwd", false).is_err());
        assert!(parse_file_uri_str("file:///home/a%00b.rs", false).is_err());
        assert!(format_file_uri_str(r"\\server\share\a.rs").is_err());
    }
}
