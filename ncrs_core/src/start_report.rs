//! Why the daemon's last start failed, for a GUI that did not see it happen.
//!
//! A daemon started by systemd or detached from the GUI writes its fatal error to
//! stderr (the journal), which the GUI cannot read back reliably. It also leaves
//! it in a small owner-only file next to its IPC socket. A file rather than a pipe:
//! the daemon can outlive the GUI, and must never block or die on a reader that
//! went away. The GUI removes the file before it starts a daemon, so what it reads
//! afterwards belongs to that start.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::account::{self, AccountId};

/// Longest reason kept: it ends up in a desktop notification.
const MAX_REASON_CHARS: usize = 300;

pub fn path(id: &AccountId) -> PathBuf {
    account::socket_path_for(id).with_extension("start-error")
}

/// Records `reason` for `id`. Best effort: the daemon is already failing.
pub fn record(id: &AccountId, reason: &str) {
    if let Err(e) = record_at(&path(id), reason) {
        log::warn!("could not record the start failure: {}", e);
    }
}

pub fn clear(id: &AccountId) {
    let _ = std::fs::remove_file(path(id));
}

pub fn read(id: &AccountId) -> Option<String> {
    read_at(&path(id))
}

fn record_at(path: &Path, reason: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(sanitize(reason).as_bytes())
}

fn read_at(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    Some(sanitize(&text)).filter(|s| !s.is_empty())
}

/// One line, without credentials embedded in a URL, of bounded length.
fn sanitize(reason: &str) -> String {
    let words: Vec<String> = reason.split_whitespace().map(strip_userinfo).collect();
    words.join(" ").chars().take(MAX_REASON_CHARS).collect()
}

/// `https://user:secret@host/x` → `https://host/x`.
fn strip_userinfo(word: &str) -> String {
    let Some(start) = word.find("://").map(|i| i + 3) else { return word.to_string() };
    let authority_end = word[start..].find(['/', '?', '#']).map_or(word.len(), |i| start + i);
    match word[start..authority_end].rfind('@') {
        Some(at) => format!("{}{}", &word[..start], &word[start + at + 1..]),
        None => word.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_reason_reads_back_owner_only_and_is_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let file = std::env::temp_dir().join(format!("ncrs-start-report-{}", std::process::id()));
        record_at(&file, "first").unwrap();
        record_at(&file, "WebDAV connect failed: server unreachable").unwrap();
        assert_eq!(read_at(&file).as_deref(), Some("WebDAV connect failed: server unreachable"));
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(read_at(&file), None);
    }

    #[test]
    fn credentials_in_urls_are_dropped_and_the_length_is_bounded() {
        assert_eq!(
            sanitize("cannot reach https://bob:hunter2@cloud.example.com/dav\nretry a@b.cl"),
            "cannot reach https://cloud.example.com/dav retry a@b.cl",
        );
        assert_eq!(sanitize(&"x".repeat(1000)).len(), MAX_REASON_CHARS);
    }
}
