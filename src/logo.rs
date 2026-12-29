//! Local channel-logo discovery, M3U rewriting and safe `/logo` path lookup.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

const SUPPORTED_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "svg", "webp", "gif"];

/// Errors returned while resolving a requested logo file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogoLookupError {
    Invalid(String),
    NotFound,
}

/// Finds the preferred local logo filename for a channel primary name.
pub fn detect_local_logo(dir: &Path, primary: &str, preferred_extension: &str) -> Option<String> {
    let primary = primary.trim();
    if primary.is_empty()
        || primary == "."
        || primary == ".."
        || primary.contains(['/', '\\', '\0'])
    {
        return None;
    }

    let preferred = preferred_extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    let mut extensions = Vec::with_capacity(SUPPORTED_EXTENSIONS.len() + 1);
    if !preferred.is_empty() {
        extensions.push(preferred.as_str());
    }
    for extension in SUPPORTED_EXTENSIONS {
        if !extensions.contains(extension) {
            extensions.push(extension);
        }
    }

    extensions.into_iter().find_map(|extension| {
        let filename = format!("{primary}.{extension}");
        dir.join(&filename).is_file().then_some(filename)
    })
}

/// Builds the public URL for a local logo file, percent-encoding one path segment.
pub fn public_logo_url(public_url: &str, filename: &str) -> String {
    format!(
        "{}/logo/{}",
        public_url.trim_end_matches('/'),
        percent_encode_segment(filename)
    )
}

/// Resolves a request path below a logo root without allowing traversal or symlink escapes.
pub fn resolve_logo_file(root: &Path, requested: &str) -> Result<PathBuf, LogoLookupError> {
    validate_logo_filename(requested)?;
    let root = std::fs::canonicalize(root).map_err(|_| LogoLookupError::NotFound)?;
    let candidate = root.join(requested);
    let canonical = std::fs::canonicalize(&candidate).map_err(|_| LogoLookupError::NotFound)?;
    if canonical.parent() != Some(root.as_path()) || !canonical.is_file() {
        return Err(LogoLookupError::Invalid(
            "logo path must resolve to a direct child of the logo directory".to_string(),
        ));
    }
    Ok(canonical)
}

/// Returns whether a path-like component is safe to look up below the logo root.
pub fn validate_logo_filename(requested: &str) -> Result<(), LogoLookupError> {
    if requested.is_empty() {
        return Err(LogoLookupError::Invalid("filename is required".to_string()));
    }
    if requested.contains(['/', '\\', '\0', ':'])
        || requested.chars().any(char::is_control)
        || requested.starts_with('.')
        || !requested.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, '-' | '_' | '.' | '+')
        })
    {
        return Err(LogoLookupError::Invalid(
            "invalid logo filename".to_string(),
        ));
    }
    let path = Path::new(requested);
    if path.components().count() != 1
        || path.components().next() != Some(Component::Normal(OsStr::new(requested)))
    {
        return Err(LogoLookupError::Invalid(
            "logo filename must be one path segment".to_string(),
        ));
    }
    let extension = path
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase);
    if !extension.is_some_and(|extension| SUPPORTED_EXTENSIONS.contains(&extension.as_str())) {
        return Err(LogoLookupError::Invalid(
            "logo must be png, jpg, svg, webp or gif".to_string(),
        ));
    }
    Ok(())
}

/// Returns the HTTP content type for a supported logo filename.
pub fn content_type(filename: &str) -> &'static str {
    match Path::new(filename)
        .extension()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml; charset=utf-8",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    }
}

/// Rewrites `tvg-logo` attributes for local files that exist below `logo_dir`.
pub fn rewrite_m3u_local_logos(
    content: &str,
    logo_dir: &Path,
    public_url: &str,
    preferred_extension: &str,
) -> String {
    let mut output = String::with_capacity(content.len());
    for segment in content.split_inclusive('\n') {
        let (line, newline) = segment
            .strip_suffix('\n')
            .map_or((segment, ""), |line| (line, "\n"));
        if !line.starts_with("#EXTINF") {
            output.push_str(segment);
            continue;
        }
        let Some(primary) = attribute_value(line, "tvg-id") else {
            output.push_str(segment);
            continue;
        };
        let Some(filename) = detect_local_logo(logo_dir, &primary, preferred_extension) else {
            output.push_str(segment);
            continue;
        };
        let url = public_logo_url(public_url, &filename);
        output.push_str(&set_attribute(line, "tvg-logo", &url));
        output.push_str(newline);
    }
    output
}

fn percent_encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'+') {
            encoded.push(char::from(*byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn attribute_value(line: &str, name: &str) -> Option<String> {
    let (_, range, value) = find_attribute(line, name)?;
    let _ = range;
    Some(value)
}

fn set_attribute(line: &str, name: &str, value: &str) -> String {
    let replacement = format!("{name}=\"{value}\"");
    if let Some((_, (start, end), _)) = find_attribute(line, name) {
        let mut output = String::with_capacity(line.len() + value.len());
        output.push_str(&line[..start]);
        output.push_str(&replacement);
        output.push_str(&line[end..]);
        return output;
    }

    // Attributes live between the #EXTINF duration and the unquoted comma that
    // introduces the display name.
    let insert = find_unquoted_comma(line).unwrap_or(line.len());
    let mut output = String::with_capacity(line.len() + value.len() + name.len() + 3);
    output.push_str(&line[..insert]);
    if !output.ends_with(' ') {
        output.push(' ');
    }
    output.push_str(&replacement);
    output.push_str(&line[insert..]);
    output
}

fn find_attribute(line: &str, name: &str) -> Option<(usize, (usize, usize), String)> {
    let bytes = line.as_bytes();
    let needle = name.as_bytes();
    let mut cursor = 0usize;
    while let Some(offset) = find_bytes(&bytes[cursor..], needle) {
        let start = cursor + offset;
        let before_ok =
            start == 0 || bytes[start - 1].is_ascii_whitespace() || bytes[start - 1] == b',';
        let mut index = start + needle.len();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if before_ok && index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index >= bytes.len() {
                return None;
            }
            let quote = if bytes[index] == b'"' || bytes[index] == b'\'' {
                let quote = bytes[index];
                index += 1;
                Some(quote)
            } else {
                None
            };
            let value_start = index;
            while index < bytes.len() {
                if quote.is_some_and(|quote| bytes[index] == quote)
                    || (quote.is_none()
                        && (bytes[index].is_ascii_whitespace() || bytes[index] == b','))
                {
                    break;
                }
                index += 1;
            }
            let value = line[value_start..index].to_string();
            let end = if quote.is_some_and(|quote| index < bytes.len() && bytes[index] == quote) {
                index + 1
            } else {
                index
            };
            return Some((start, (start, end), value));
        }
        cursor = start + needle.len();
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn find_unquoted_comma(line: &str) -> Option<usize> {
    let mut quoted = None;
    for (index, character) in line.char_indices() {
        if let Some(quote) = quoted {
            if character == quote {
                quoted = None;
            }
        } else if character == '"' || character == '\'' {
            quoted = Some(character);
        } else if character == ',' {
            return Some(index);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::{
        LogoLookupError, detect_local_logo, resolve_logo_file, rewrite_m3u_local_logos,
        validate_logo_filename,
    };

    #[test]
    fn rejects_traversal_and_unsupported_extensions() {
        for invalid in [
            "",
            "../secret.png",
            "..",
            "sub/logo.png",
            "sub\\logo.png",
            "/abs.png",
            ".hidden.png",
            "logo.txt",
            "logo 1.png",
            "C:\\logo.png",
        ] {
            assert!(
                validate_logo_filename(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
        assert!(validate_logo_filename("CCTV-1.png").is_ok());
        assert!(validate_logo_filename("CCTV-5+.svg").is_ok());
        assert!(validate_logo_filename("广东卫视.jpg").is_ok());
    }

    #[test]
    fn resolve_rejects_symlink_escape_and_missing_files() {
        let directory = tempdir().expect("temp dir");
        let root = directory.path().join("logo");
        fs::create_dir_all(&root).expect("logo dir");
        fs::write(root.join("CCTV-1.png"), b"png").expect("logo");
        assert!(resolve_logo_file(&root, "CCTV-1.png").is_ok());
        assert_eq!(
            resolve_logo_file(&root, "missing.png"),
            Err(LogoLookupError::NotFound)
        );

        #[cfg(unix)]
        {
            let outside = directory.path().join("outside.png");
            fs::write(&outside, b"outside").expect("outside file");
            std::os::unix::fs::symlink(&outside, root.join("escape.png")).expect("symlink");
            assert!(matches!(
                resolve_logo_file(&root, "escape.png"),
                Err(LogoLookupError::Invalid(_))
            ));
        }
    }

    #[test]
    fn detects_preferred_extension_and_rewrites_m3u() {
        let directory = tempdir().expect("temp dir");
        fs::write(directory.path().join("CCTV-1.svg"), b"<svg/>").expect("svg");
        fs::write(directory.path().join("CCTV-2.png"), b"png").expect("png");
        assert_eq!(
            detect_local_logo(directory.path(), "CCTV-1", "png").as_deref(),
            Some("CCTV-1.svg")
        );
        let content = "#EXTM3U x-tvg-url=\"http://example/epg.xml\"\n\
            #EXTINF:-1 tvg-id=\"CCTV-1\" tvg-logo=\"http://old/1.png\" group-title=\"央视\",CCTV-1\n\
            http://example/1.m3u8\n\
            #EXTINF:-1 tvg-id=\"CCTV-2\",CCTV-2\n\
            http://example/2.m3u8\n\
            #EXTINF:-1 tvg-id=\"CCTV-3\" tvg-logo=\"http://old/3.png\",CCTV-3\n\
            http://example/3.m3u8\n";
        let rewritten =
            rewrite_m3u_local_logos(content, directory.path(), "http://home.lan:28000", "png");
        assert!(rewritten.contains(
            "#EXTINF:-1 tvg-id=\"CCTV-1\" tvg-logo=\"http://home.lan:28000/logo/CCTV-1.svg\" group-title=\"央视\",CCTV-1"
        ));
        assert!(rewritten.contains(
            "#EXTINF:-1 tvg-id=\"CCTV-2\" tvg-logo=\"http://home.lan:28000/logo/CCTV-2.png\",CCTV-2"
        ));
        assert!(rewritten.contains("tvg-logo=\"http://old/3.png\""));
    }
}
