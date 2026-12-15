//! Small Linux integration helpers.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Opens a URL or file with the desktop's default handler.
///
/// Uses `xdg-open` with a single argument vector, and never opens anything
/// automatically: callers must have an explicit user action behind the click.
pub fn open_url(url: &str) -> Result<(), String> {
    // Refuse anything that is not a well-formed http(s) or mailto URL, so a
    // crafted terminal escape sequence cannot launch arbitrary programs.
    if !is_safe_url(url) {
        return Err(format!("refusing to open unsupported URL: {url}"));
    }
    let status = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("could not run xdg-open: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("xdg-open failed with {status}"))
    }
}

/// Opens an existing local file or directory with the desktop's default handler.
///
/// Uses `xdg-open` with a single argument vector and refuses missing paths or
/// strings carrying NUL bytes.
pub fn open_path(path: &Path) -> Result<(), String> {
    let raw = path.as_os_str().to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        return Err("refusing to open an empty or invalid path".to_owned());
    }
    if !path.exists() {
        return Err(format!("path does not exist: {}", path.display()));
    }
    let status = Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("could not run xdg-open: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("xdg-open failed with {status}"))
    }
}

/// Parses a local `file://` URI into a filesystem path.
///
/// Accepts empty host (`file:///...`), `localhost`, or the local machine hostname,
/// strips `#fragment` / `?query` suffixes, and percent-decodes UTF-8 bytes.
pub fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.contains('\0') {
        return None;
    }
    let prefix = trimmed.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &trimmed[7..];
    let slash_idx = rest.find('/')?;
    let host = &rest[..slash_idx];
    if !is_local_uri_host(host) {
        return None;
    }
    let raw_path = &rest[slash_idx..];
    let raw_path = raw_path
        .split(['#', '?'])
        .next()
        .filter(|part| !part.is_empty())?;
    let decoded = percent_decode(raw_path)?;
    if decoded.is_empty() || decoded.contains('\0') {
        return None;
    }
    Some(PathBuf::from(decoded))
}

/// Returns whether `uri` is a well-formed local `file://` URI.
pub fn is_safe_file_uri(uri: &str) -> bool {
    parse_file_uri(uri).is_some()
}

/// Resolves a terminal token (`file://...`, `/abs`, `~/rel`, `./rel`, `rel/path:line[:col]`,
/// or a bare filename existing in `cwd`) into an existing filesystem path.
pub fn resolve_local_path(raw: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 4096 || trimmed.contains('\0') {
        return None;
    }
    if trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        let path = parse_file_uri(trimmed)?;
        return path.exists().then_some(path);
    }
    if has_uri_scheme(trimmed) {
        return None;
    }

    let mut candidates = Vec::with_capacity(4);
    candidates.push(trimmed);
    if let Some((before_hash, fragment)) = trimmed.split_once('#')
        && !before_hash.is_empty()
        && fragment
            .strip_prefix('L')
            .unwrap_or(fragment)
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    {
        candidates.push(before_hash);
    }
    if let Some(without_col) = strip_trailing_numeric_segment(trimmed) {
        candidates.push(without_col);
        if let Some(without_line) = strip_trailing_numeric_segment(without_col) {
            candidates.push(without_line);
        }
    }

    for candidate in candidates {
        if let Some(path) = expand_candidate_path(candidate, cwd)
            && path.exists()
        {
            return Some(path);
        }
    }
    None
}

fn is_local_uri_host(host: &str) -> bool {
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(env_host) = std::env::var("HOSTNAME") {
        let env_host = env_host.trim();
        if !env_host.is_empty() && env_host.eq_ignore_ascii_case(host) {
            return true;
        }
    }
    if let Ok(etc_host) = std::fs::read_to_string("/etc/hostname") {
        let etc_host = etc_host.trim();
        if !etc_host.is_empty() && etc_host.eq_ignore_ascii_case(host) {
            return true;
        }
    }
    false
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn has_uri_scheme(text: &str) -> bool {
    let Some(pos) = text.find("://") else {
        return text
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"));
    };
    pos > 0
        && text[..pos]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn strip_trailing_numeric_segment(text: &str) -> Option<&str> {
    let (prefix, tail) = text.rsplit_once(':')?;
    if !prefix.is_empty() && !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) {
        Some(prefix)
    } else {
        None
    }
}

fn expand_candidate_path(candidate: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if candidate.is_empty() || candidate == "." || candidate == ".." {
        return None;
    }
    if candidate.starts_with('/') {
        return Some(PathBuf::from(candidate));
    }
    if candidate == "~" {
        return std::env::var_os("HOME").map(PathBuf::from);
    }
    if let Some(rest) = candidate.strip_prefix("~/") {
        return std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest));
    }
    cwd.map(|base| base.join(candidate))
}

/// Accepts only schemes a terminal user would expect to click.
pub fn is_safe_url(url: &str) -> bool {
    let lowered = url.trim().to_ascii_lowercase();
    if lowered.len() < 9 || lowered.len() > 4096 {
        return false;
    }
    let allowed = ["http://", "https://", "mailto:", "ftp://"];
    if !allowed.iter().any(|prefix| lowered.starts_with(prefix)) {
        return false;
    }
    // Require something after the scheme separator.
    lowered
        .split_once("://")
        .or_else(|| lowered.strip_prefix("mailto:").map(|rest| ("mailto", rest)))
        .is_some_and(|(_, rest)| !rest.is_empty())
}

/// Whether the current session runs on Wayland.
pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
}

/// Whether the current session runs on X11.
pub fn is_x11() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_web_and_mail_urls() {
        assert!(is_safe_url("https://example.com"));
        assert!(is_safe_url("http://localhost:8080/x"));
        assert!(is_safe_url("mailto:someone@example.com"));
    }

    #[test]
    fn refuses_other_schemes_and_junk() {
        assert!(!is_safe_url("file:///etc/passwd"));
        assert!(!is_safe_url("javascript:alert(1)"));
        assert!(!is_safe_url("ssh://host"));
        assert!(!is_safe_url(""));
        assert!(!is_safe_url("https:/"), "too short to be a URL");
        assert!(!is_safe_url("https://"), "a bare scheme has no host");
    }

    #[test]
    fn display_detection_reflects_the_environment() {
        // The test environment has no display guarantee; the calls must simply be
        // side-effect free and consistent.
        let _ = is_wayland();
        let _ = is_x11();
    }

    #[test]
    fn parses_local_file_uris_and_rejects_remote_hosts() {
        assert_eq!(
            parse_file_uri("file:///tmp/my%20doc.txt#L10-L20"),
            Some(PathBuf::from("/tmp/my doc.txt"))
        );
        assert_eq!(
            parse_file_uri("file://localhost/etc/hosts"),
            Some(PathBuf::from("/etc/hosts"))
        );
        assert_eq!(parse_file_uri("file://remote.example/etc/passwd"), None);
        assert_eq!(parse_file_uri("file://localhost/tmp/\0bad"), None);
        assert_eq!(parse_file_uri("https://example.com/a"), None);
    }

    #[test]
    fn resolves_existing_local_paths_against_cwd_and_strips_line_col() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "astraterm-path-test-{}-{stamp}",
            std::process::id()
        ));
        let sub = dir.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        let file = sub.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        assert_eq!(
            resolve_local_path("src/main.rs:42:7", Some(&dir)),
            Some(file.clone())
        );
        assert_eq!(
            resolve_local_path("src/main.rs#L12", Some(&dir)),
            Some(file.clone())
        );
        assert_eq!(
            resolve_local_path(&format!("{}#L1", file.display()), None),
            Some(file.clone())
        );
        assert_eq!(resolve_local_path(".", Some(&dir)), None);
        assert_eq!(resolve_local_path("missing.rs", Some(&dir)), None);
        assert_eq!(
            open_path(&dir.join("missing.rs")),
            Err(format!(
                "path does not exist: {}",
                dir.join("missing.rs").display()
            ))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
