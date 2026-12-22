use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};

// Characters that must be percent-encoded in file: URI path segments.
// Matches what GLib's g_filename_to_uri encodes so our XDG cache keys
// agree with what Nautilus (GIO) computes when looking up thumbnails.
const FILE_PATH_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// freedesktop thumbnail sizes ncrs can pre-fill. Which ones are wanted comes
/// from the active desktop profiles (`desktop::DesktopPolicy::thumbnails`):
/// GLib only reads `normal`; KIO also reads `large` at bigger zoom/HiDPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThumbSize {
    Normal,
    Large,
}

impl ThumbSize {
    fn dir(self) -> &'static str {
        match self {
            ThumbSize::Normal => "normal",
            ThumbSize::Large => "large",
        }
    }

    fn px(self) -> u32 {
        match self {
            ThumbSize::Normal => 128,
            ThumbSize::Large => 256,
        }
    }
}

fn wanted_sizes() -> Vec<ThumbSize> {
    let t = crate::desktop::policy().thumbnails;
    let mut v = Vec::new();
    // `normal` is also the fallback when no profile asks for anything: the
    // IPC THUMBNAIL path and the thumbnailer script look there.
    if t.normal || !t.large {
        v.push(ThumbSize::Normal);
    }
    if t.large {
        v.push(ThumbSize::Large);
    }
    v
}
const API_TIMEOUT: Duration = Duration::from_secs(5);
const PNG_SIG: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
// Server-cached previews (has_preview=true) are pre-generated JPEGs served as static
// files — cheap for the server. Fetch up to 8 concurrently with only a tiny gap
// between batches so we race ahead of Nautilus's per-file thumbnail checks.
const THUMB_BATCH: usize = crate::bg::THUMB_SCOPE_WIDTH;
const THUMB_BATCH_GAP_MS: u64 = 100;
// On-demand RAW preview generation (nc:has-preview=false) is expensive server-side
// (ImageMagick decoding). Process one at a time and pause between requests so the
// server keeps PHP workers free for FUSE HTTP operations.
const RAW_THUMB_INTERVAL_SECS: u64 = 2;
// On-demand non-RAW previews (PDF via libpoppler, video via ffmpeg) are much cheaper
// server-side than RAW. A tighter interval keeps prefetch manageable for large PDF dirs
// (1500 files × 300 ms ≈ 7.5 min vs 50 min at the RAW rate).
const ON_DEMAND_PREVIEWABLE_INTERVAL_MS: u64 = 300;

// Global cap on concurrent NC preview API requests, shared by every caller
// (directory prefetch batches across however many directories are being read
// at once, plus the per-file Nautilus-thumbnailer IPC path). Without this, a
// burst of readdir()s across many sibling directories — e.g. Nautilus computing
// list-view item counts for a whole library — fans out into an unbounded
// number of simultaneous requests and starves the server of PHP workers for
// ordinary FUSE/sync traffic.
const MAX_CONCURRENT_PREVIEW_FETCHES: usize = 6;
static INFLIGHT_PREVIEW_FETCHES: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
static PREVIEW_SLOT_FREED: std::sync::Condvar = std::sync::Condvar::new();
/// How long a fetch waits for a slot before giving up on this thumbnail. A
/// Condvar wait, not the 20 ms sleep-poll this used to be: thousands of
/// pollers waking 50×/s is load in its own right.
const PREVIEW_SLOT_WAIT: Duration = Duration::from_secs(10);

struct FetchPermit;

impl FetchPermit {
    fn acquire_timeout(wait: Duration) -> Option<Self> {
        let n = INFLIGHT_PREVIEW_FETCHES.lock().unwrap_or_else(|e| e.into_inner());
        let (mut n, _) = PREVIEW_SLOT_FREED
            .wait_timeout_while(n, wait, |n| *n >= MAX_CONCURRENT_PREVIEW_FETCHES)
            .unwrap_or_else(|e| e.into_inner());
        if *n >= MAX_CONCURRENT_PREVIEW_FETCHES {
            return None;
        }
        *n += 1;
        Some(FetchPermit)
    }

    #[cfg(test)]
    fn in_flight() -> usize {
        *INFLIGHT_PREVIEW_FETCHES.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for FetchPermit {
    fn drop(&mut self) {
        *INFLIGHT_PREVIEW_FETCHES.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        PREVIEW_SLOT_FREED.notify_one();
    }
}

// Remembers fileIds whose preview we already failed to get, so repeated readdirs of the same directory don't re-request
// it right away. Each entry carries its own expiry: an hour when the server answered that there is no preview, a minute
// when the failure was transient (timeout, rate limit, busy server), so a file is retried soon instead of staying
// without a thumbnail for an hour.
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(3600);
const TRANSIENT_CACHE_TTL: Duration = Duration::from_secs(60);

/// Why a preview fetch failed; it decides how long the file is left alone.
#[derive(Debug, PartialEq, Eq)]
enum PreviewError {
    /// The server answered: there is no preview for this file.
    NoPreview(String),
    /// Transport error, timeout, body read error or a struggling server: worth another try soon.
    Transient(String),
    /// Our own cap on in-flight fetches; no request was sent.
    NoSlot,
}

impl PreviewError {
    /// How long the file stays in the negative cache; `None` = not cached at all.
    fn ttl(&self) -> Option<Duration> {
        match self {
            PreviewError::NoPreview(_) => Some(NEGATIVE_CACHE_TTL),
            PreviewError::Transient(_) => Some(TRANSIENT_CACHE_TTL),
            PreviewError::NoSlot => None,
        }
    }
}

impl std::fmt::Display for PreviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PreviewError::NoPreview(e) | PreviewError::Transient(e) => f.write_str(e),
            PreviewError::NoSlot => f.write_str("preview fetch skipped: no free preview slot"),
        }
    }
}

/// Classifies a non-success preview status. Only a status that says "this file has no preview" is a `NoPreview`;
/// an auth hiccup, a timeout-like status or a rate-limited/busy server (`backoff::is_struggling`) is `Transient`.
fn classify_status(code: u16) -> PreviewError {
    let msg = format!("preview API returned {}", code);
    if matches!(code, 401 | 403 | 408 | 425) || crate::backoff::is_struggling(code) {
        PreviewError::Transient(msg)
    } else {
        PreviewError::NoPreview(msg)
    }
}

fn negative_cache() -> &'static Mutex<HashMap<u64, Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The map stores each entry's expiry.
fn is_negatively_cached(fileid: u64) -> bool {
    let cache = negative_cache().lock().unwrap();
    cache.get(&fileid).is_some_and(|expiry| Instant::now() < *expiry)
}

fn mark_negative(fileid: u64, ttl: Duration) {
    let mut cache = negative_cache().lock().unwrap();
    let now = Instant::now();
    cache.insert(fileid, now + ttl);
    if cache.len() > 20_000 {
        cache.retain(|_, expiry| now < *expiry);
    }
}

const PREVIEWABLE: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "heic",
    "mp3", "flac", "ogg", "m4a", "wav", "opus",
    "mp4", "mkv", "avi", "mov", "webm",
    "pdf",
];

// Audio formats never get a Nextcloud preview unless the server already found
// embedded cover art (nc:has-preview=true). Unlike RAW images, there is no
// on-demand generation path worth trying — attempting one is a guaranteed 404.
const AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "ogg", "m4a", "wav", "opus"];

// RAW camera formats whose MIME types Nextcloud may not report as has_preview=true
// even when a server-side preview provider (Imagick/VIPS) can generate them.
// We attempt a preview fetch for these regardless of the has_preview flag.
const RAW_EXTENSIONS: &[&str] = &[
    "cr2", "cr3",        // Canon
    "nef", "nrw",        // Nikon
    "arw", "srf", "sr2", // Sony
    "srw",               // Samsung
    "orf",               // Olympus
    "raf",               // Fujifilm
    "dng",               // Adobe DNG (universal raw)
    "rw2",               // Panasonic
    "pef", "ptx",        // Pentax
    "x3f",               // Sigma
    "3fr",               // Hasselblad
    "mrw",               // Konica-Minolta
    "erf",               // Epson
    "kdc", "dcr",        // Kodak
    "rwl",               // Leica
    "iiq",               // Phase One
    "raw",               // generic raw
];

pub fn is_previewable(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| PREVIEWABLE.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn is_raw_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| RAW_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn file_uri(mount_point: &Path, remote_path: &Path) -> String {
    let rel = remote_path.strip_prefix("/").unwrap_or(remote_path);
    let full = mount_point.join(rel);
    // Percent-encode the path so the URI matches what GLib/Nautilus produces.
    // Without this, paths with spaces produce a different MD5 hash than Nautilus
    // expects, so pre-fetched thumbnails are never found in the XDG cache.
    let encoded = utf8_percent_encode(&full.to_string_lossy(), FILE_PATH_ENCODE).to_string();
    format!("file://{}", encoded)
}

fn xdg_thumb_dir(size: ThumbSize) -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("thumbnails")
        .join(size.dir())
}

fn xdg_thumb_path_sized(file_uri: &str, size: ThumbSize) -> PathBuf {
    let hash = format!("{:x}", md5::compute(file_uri));
    xdg_thumb_dir(size).join(format!("{}.png", hash))
}

fn xdg_thumb_path(file_uri: &str) -> PathBuf {
    xdg_thumb_path_sized(file_uri, ThumbSize::Normal)
}

/// Remove any XDG fail-cache entries for `file_uri` so Nautilus retries
/// thumbnailing after the daemon successfully pre-fetches a preview.
/// Each entry lives at `thumbnails/fail/<appname>/<md5>.png`.
fn evict_fail_cache(file_uri: &str) {
    let hash = format!("{:x}", md5::compute(file_uri));
    let filename = format!("{}.png", hash);
    let fail_root = dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("thumbnails")
        .join("fail");
    let Ok(apps) = std::fs::read_dir(&fail_root) else { return };
    for app in apps.flatten() {
        let entry = app.path().join(&filename);
        if entry.exists() {
            let _ = std::fs::remove_file(&entry);
            log::debug!("evicted fail cache {}", entry.display());
        }
    }
}

/// Public accessor for the XDG thumbnail cache path for a given file URI.
/// The thumbnailer script uses this to find what the daemon has pre-fetched.
pub fn xdg_thumbnail_path(file_uri: &str) -> PathBuf {
    xdg_thumb_path(file_uri)
}

// ── NC preview API ────────────────────────────────────────────────────────────

fn fetch_preview_bytes(
    client: &crate::http_clients::DavClient,
    base: &str,
    creds: &crate::auth::Credentials,
    remote_path: &Path,
    fileid: u64,
    px: u32,
) -> Result<Vec<u8>, PreviewError> {
    let Some(_permit) = FetchPermit::acquire_timeout(PREVIEW_SLOT_WAIT) else {
        return Err(PreviewError::NoSlot);
    };
    let t0 = std::time::Instant::now();
    let url = format!("{}/core/preview", base);
    let size = px.to_string();
    let fid_str = fileid.to_string();
    let file = preview_file_param(remote_path);
    // `file` is Nextcloud's own path parameter of the preview call. A Nextcloud server names the file by `fileId` and ignores it;
    // a server whose `oc:fileid` is only a label (the suite's WebDAV mount, where the file's name is its id) names it by this path.
    let resp = creds.apply(
        client.get(&url)
            .timeout(API_TIMEOUT)
            .query(&[("fileId", &fid_str as &str), ("file", &file as &str), ("x", &size as &str), ("y", &size as &str), ("a", "0")])
    )
    .send()
    .map_err(|e| PreviewError::Transient(e.to_string()))?;

    if !resp.status().is_success() {
        return Err(classify_status(resp.status().as_u16()));
    }
    let bytes = resp.bytes().map(|b| b.to_vec()).map_err(|e| PreviewError::Transient(e.to_string()))?;
    log::debug!("GET_THUMB fileId={} {}ms {} {}", fileid, t0.elapsed().as_millis(), bytes.len(), remote_path.display());
    Ok(bytes)
}

/// The `file` query value for a preview: the remote path with exactly one leading slash.
fn preview_file_param(remote_path: &Path) -> String {
    format!("/{}", remote_path.to_string_lossy().trim_start_matches('/'))
}

/// NC's preview API returns JPEG even for JPEG source files. Convert to PNG
/// so the result can be written to the XDG thumbnail cache, which requires PNG.
fn ensure_png(data: Vec<u8>) -> Result<Vec<u8>, String> {
    if data.len() >= 8 && data[..8] == PNG_SIG {
        return Ok(data);
    }
    if data.len() >= 2 && data[0] == 0xFF && data[1] == 0xD8 {
        let img = image::load_from_memory(&data).map_err(|e| format!("jpeg decode: {}", e))?;
        let mut out = Vec::with_capacity(data.len() * 4);
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .map_err(|e| format!("png encode: {}", e))?;
        return Ok(out);
    }
    Err(format!("unexpected preview format (first bytes: {:02x?})", &data[..data.len().min(4)]))
}

/// PNG for a `px` box. A preview already within the box is passed through
/// `ensure_png` untouched; a larger one (fetched once for `large`) is scaled
/// down for `normal`, so both sizes cost a single server request.
fn png_for_size(raw: &[u8], fetched_px: u32, px: u32) -> Result<Vec<u8>, String> {
    if px >= fetched_px {
        return ensure_png(raw.to_vec());
    }
    let img = image::load_from_memory(raw).map_err(|e| format!("preview decode: {}", e))?;
    let img = if img.width().max(img.height()) > px { img.thumbnail(px, px) } else { img };
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(|e| format!("png encode: {}", e))?;
    Ok(out)
}

// ── XDG thumbnail PNG writer ──────────────────────────────────────────────────

fn inject_png_text_chunks(png: &[u8], entries: &[(&str, &str)]) -> Option<Vec<u8>> {
    if png.len() < 12 || png[..8] != PNG_SIG {
        return None;
    }
    let ihdr_data_len = u32::from_be_bytes(png[8..12].try_into().ok()?) as usize;
    let ihdr_end = 8 + 4 + 4 + ihdr_data_len + 4;
    if ihdr_end > png.len() {
        return None;
    }

    let mut out = Vec::with_capacity(png.len() + entries.len() * 80);
    out.extend_from_slice(&png[..ihdr_end]);

    for (key, val) in entries {
        let mut data = Vec::with_capacity(key.len() + 1 + val.len());
        data.extend_from_slice(key.as_bytes());
        data.push(0);
        data.extend_from_slice(val.as_bytes());

        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(b"tEXt");
        out.extend_from_slice(&data);

        let mut h = crc32fast::Hasher::new();
        h.update(b"tEXt");
        h.update(&data);
        out.extend_from_slice(&h.finalize().to_be_bytes());
    }

    out.extend_from_slice(&png[ihdr_end..]);
    Some(out)
}

// ── Public interface ──────────────────────────────────────────────────────────

pub fn prefetch_thumbnail(
    client: &crate::http_clients::DavClient,
    base: &str,
    creds: &crate::auth::Credentials,
    mount_point: &Path,
    remote_path: &Path,
    mtime: Option<SystemTime>,
    fileid: Option<u64>,
) {
    let uri = file_uri(mount_point, remote_path);
    let missing: Vec<ThumbSize> = wanted_sizes()
        .into_iter()
        .filter(|s| !xdg_thumb_path_sized(&uri, *s).exists())
        .collect();
    let Some(fetch_px) = missing.iter().map(|s| s.px()).max() else {
        return;
    };

    let Some(fileid) = fileid else {
        log::debug!("thumbnail {}: no fileid, skipping", remote_path.display());
        return;
    };

    if is_negatively_cached(fileid) {
        log::debug!("thumbnail {}: fileId={} negatively cached, skipping", remote_path.display(), fileid);
        return;
    }

    let t_total = std::time::Instant::now();
    let raw = match fetch_preview_bytes(client, base, creds, remote_path, fileid, fetch_px) {
        Ok(d) => d,
        Err(e) => {
            if let Some(ttl) = e.ttl() {
                mark_negative(fileid, ttl);
            }
            log::debug!("thumbnail {}: {}", remote_path.display(), e);
            return;
        }
    };
    let t_after_fetch = t_total.elapsed().as_millis();

    let mtime_s = mtime
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|| "0".into());

    for size in &missing {
        let png = match png_for_size(&raw, fetch_px, size.px()) {
            Ok(d) => d,
            Err(e) => {
                // The server answered 200 but what it sent cannot be decoded: it has no usable preview.
                mark_negative(fileid, NEGATIVE_CACHE_TTL);
                log::debug!("thumbnail {}: {}", remote_path.display(), e);
                return;
            }
        };
        let data = match inject_png_text_chunks(&png, &[("Thumb::URI", &uri), ("Thumb::MTime", &mtime_s)]) {
            Some(d) => d,
            None => {
                log::debug!("thumbnail {}: inject_png_text_chunks failed (corrupt PNG?)", remote_path.display());
                return;
            }
        };
        let thumb = xdg_thumb_path_sized(&uri, *size);
        if let Some(parent) = thumb.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Write to a sibling .tmp then rename so concurrent writers can't corrupt
        // a partially-written PNG that Nautilus has already opened and cached.
        let tmp = thumb.with_extension("png.tmp");
        if let Err(e) = std::fs::write(&tmp, &data) {
            log::debug!("write thumbnail {}: {}", thumb.display(), e);
            return;
        }
        if let Err(e) = std::fs::rename(&tmp, &thumb) {
            log::debug!("rename thumbnail {}: {}", thumb.display(), e);
            let _ = std::fs::remove_file(&tmp);
            return;
        }
    }
    let t_after_convert = t_total.elapsed().as_millis();
    // Remove any stale fail-cache entries so Nautilus picks up the thumbnail
    // instead of indefinitely skipping the file because of a past failure.
    evict_fail_cache(&uri);
    log::debug!("thumbnail done fetch={}ms convert={}ms total={}ms {}", t_after_fetch, t_after_convert - t_after_fetch, t_total.elapsed().as_millis(), remote_path.display());

    // Touch the file's atime on the FUSE mount (atime only, mtime unchanged so the
    // XDG Thumb::MTime chunk stays valid). The FUSE setattr handler returns success
    // without forwarding atime-only changes to the server, which causes the kernel
    // to emit IN_ATTRIB via fsnotify. Nautilus's GFileMonitor sees the event,
    // re-reads the file, finds the thumbnail in the XDG cache, and shows it — no
    // F5 required.
    let fuse_path = mount_point.join(remote_path.strip_prefix("/").unwrap_or(remote_path));
    if let Ok(cstr) = std::ffi::CString::new(fuse_path.as_os_str().as_bytes()) {
        let times = [
            libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW },
            libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
        ];
        unsafe { libc::utimensat(libc::AT_FDCWD, cstr.as_ptr(), times.as_ptr(), 0); }
    }
}

fn prefetch_slow_path(
    client: &crate::http_clients::DavClient,
    base: &str,
    creds: &crate::auth::Credentials,
    mount_point: &Path,
    items: &[&(PathBuf, Option<SystemTime>, bool, Option<u64>)],
    interval: Duration,
    active_streams: &AtomicUsize,
) {
    for (i, (path, mtime, _, fileid)) in items.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(interval);
        }
        while active_streams.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        prefetch_thumbnail(client, base, creds, mount_point, path, *mtime, *fileid);
    }
}

pub fn prefetch_directory_thumbnails(
    client: &crate::http_clients::DavClient,
    base: &str,
    creds: &crate::auth::Credentials,
    mount_point: &Path,
    entries: &[(PathBuf, Option<SystemTime>, bool, Option<u64>)],
    active_streams: &Arc<AtomicUsize>,
) {
    // nc:has-preview=true → server already has a cached preview, request is fast.
    let server_cached: Vec<_> = entries.iter()
        .filter(|(_, _, has_preview, _)| *has_preview)
        .collect();

    // RAW files the server hasn't pre-cached: on-demand ImageMagick decoding is
    // expensive. Keep them separate so they don't saturate PHP workers.
    let on_demand_raw: Vec<_> = entries.iter()
        .filter(|(path, _, has_preview, _)| !*has_preview && is_raw_image(path))
        .collect();

    // Other previewable types (PDF, video…) without a server-cached preview.
    // The NC preview API generates these on-demand; rate-limit like RAW to avoid
    // starving PHP workers of capacity for FUSE ops.
    //
    // Audio is excluded here: Nextcloud only has a preview for audio when it
    // already found embedded cover art, which is exactly what has_preview=true
    // reports (handled in the fast path above). Attempting one on-demand for
    // audio without has_preview is a guaranteed 404.
    let on_demand_previewable: Vec<_> = entries.iter()
        .filter(|(path, _, has_preview, _)| !*has_preview && !is_raw_image(path) && !is_audio(path) && is_previewable(path))
        .collect();

    // ── Fast path: server-cached previews (batch, short gap) ────────────────
    for (i, chunk) in server_cached.chunks(THUMB_BATCH).enumerate() {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(THUMB_BATCH_GAP_MS));
        }
        while active_streams.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        std::thread::scope(|s| {
            for (path, mtime, _, fileid) in chunk {
                s.spawn(|| {
                    prefetch_thumbnail(client, base, creds, mount_point, path, *mtime, *fileid);
                });
            }
        });
    }

    // ── Slow path RAW: expensive ImageMagick decoding, one at a time ────────────
    prefetch_slow_path(client, base, creds, mount_point, &on_demand_raw,
        Duration::from_secs(RAW_THUMB_INTERVAL_SECS), active_streams);
    // ── Slow path other (PDF, video, audio): cheaper server-side, tighter gap ──
    prefetch_slow_path(client, base, creds, mount_point, &on_demand_previewable,
        Duration::from_millis(ON_DEMAND_PREVIEWABLE_INTERVAL_MS), active_streams);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_encodes_spaces() {
        let mount = Path::new("/home/user/ncrs/logoclc");
        let remote = Path::new("/marketing/Content by LOGO/photo.jpg");
        let uri = file_uri(mount, remote);
        assert_eq!(
            uri,
            "file:///home/user/ncrs/logoclc/marketing/Content%20by%20LOGO/photo.jpg"
        );
    }

    #[test]
    fn file_uri_encodes_special_chars() {
        let mount = Path::new("/mnt");
        let remote = Path::new("/dir/file#1.jpg");
        let uri = file_uri(mount, remote);
        assert!(!uri.contains(' '), "URI must not contain raw spaces");
        assert!(uri.contains("%23"), "# must be encoded as %23");
    }

    #[test]
    fn file_uri_plain_ascii_unchanged() {
        let mount = Path::new("/home/user/ncrs");
        let remote = Path::new("/docs/report.pdf");
        let uri = file_uri(mount, remote);
        assert_eq!(uri, "file:///home/user/ncrs/docs/report.pdf");
    }

    #[test]
    fn png_for_size_passes_small_previews_through_and_scales_large_ones() {
        let img = image::DynamicImage::new_rgb8(256, 192);
        let mut jpeg = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let normal = png_for_size(&jpeg, 256, 128).unwrap();
        let back = image::load_from_memory(&normal).unwrap();
        assert_eq!((back.width(), back.height()), (128, 96));
        let large = png_for_size(&jpeg, 256, 256).unwrap();
        assert_eq!(&large[..8], &PNG_SIG);
        assert_eq!(image::load_from_memory(&large).unwrap().width(), 256);
    }

    #[test]
    fn large_thumbnails_live_next_to_normal_ones() {
        let uri = "file:///m/a.jpg";
        let n = xdg_thumb_path_sized(uri, ThumbSize::Normal);
        let l = xdg_thumb_path_sized(uri, ThumbSize::Large);
        assert!(n.ends_with(format!("thumbnails/normal/{}", n.file_name().unwrap().to_str().unwrap())));
        assert_eq!(n.file_name(), l.file_name());
        assert!(l.parent().unwrap().ends_with("thumbnails/large"));
    }

    #[test]
    fn xdg_thumbnail_path_matches_encoded_uri() {
        // Thumbnail path must be keyed on the percent-encoded URI so Nautilus/GIO
        // can find it. Before the fix file_uri() returned an unencoded URI whose
        // MD5 hash differed from what Nautilus computed for paths with spaces.
        let mount = Path::new("/mnt/ncrs");
        let remote = Path::new("/my folder/photo.jpg");
        let uri = file_uri(mount, remote);
        assert!(uri.contains("%20"), "space must be encoded so Nautilus finds the thumbnail");
        let path = xdg_thumbnail_path(&uri);
        let expected_hash = format!("{:x}", md5::compute(uri.as_bytes()));
        assert_eq!(path.file_stem().unwrap().to_str().unwrap(), expected_hash);
    }

    #[test]
    fn is_audio_matches_known_extensions_only() {
        assert!(is_audio(Path::new("/Music/track.mp3")));
        assert!(is_audio(Path::new("/Music/track.FLAC")));
        assert!(!is_audio(Path::new("/Music/cover.jpg")));
        assert!(!is_audio(Path::new("/Music/album")));
    }

    #[test]
    fn preview_file_param_has_one_leading_slash() {
        assert_eq!(preview_file_param(Path::new("a/b.jpg")), "/a/b.jpg");
        assert_eq!(preview_file_param(Path::new("/a/b.jpg")), "/a/b.jpg");
    }

    #[test]
    fn negative_cache_round_trip() {
        // Use a fileId unlikely to collide with other tests sharing the process-wide cache.
        let fileid = 900_000_001;
        assert!(!is_negatively_cached(fileid));
        mark_negative(fileid, NEGATIVE_CACHE_TTL);
        assert!(is_negatively_cached(fileid));
    }

    #[test]
    fn zero_ttl_entry_is_expired() {
        let fileid = 900_000_002;
        mark_negative(fileid, Duration::ZERO);
        assert!(!is_negatively_cached(fileid));
    }

    #[test]
    fn classify_status_separates_no_preview_from_transient() {
        for code in [404u16, 415, 400, 410] {
            assert!(matches!(classify_status(code), PreviewError::NoPreview(_)), "{code}");
        }
        for code in [401u16, 403, 408, 425, 429, 500, 502, 503] {
            assert!(matches!(classify_status(code), PreviewError::Transient(_)), "{code}");
        }
    }

    #[test]
    fn error_ttls_and_no_slot_is_not_cached() {
        assert_eq!(classify_status(404).ttl(), Some(NEGATIVE_CACHE_TTL));
        assert_eq!(classify_status(503).ttl(), Some(TRANSIENT_CACHE_TTL));
        assert_eq!(PreviewError::NoSlot.ttl(), None);
    }

    #[test]
    fn fetch_permit_caps_concurrency() {
        // Drain the global permit pool down to zero, confirm acquiring one more blocks
        // until a permit is released.
        let mut permits: Vec<FetchPermit> = (0..MAX_CONCURRENT_PREVIEW_FETCHES)
            .map(|_| FetchPermit::acquire_timeout(Duration::from_secs(5)).expect("free slot"))
            .collect();
        assert_eq!(FetchPermit::in_flight(), MAX_CONCURRENT_PREVIEW_FETCHES);
        // Full: a bounded wait gives up instead of blocking forever.
        assert!(FetchPermit::acquire_timeout(Duration::from_millis(30)).is_none());
        permits.pop(); // release one permit
        let _p = FetchPermit::acquire_timeout(Duration::from_secs(5)).expect("freed slot");
        assert_eq!(FetchPermit::in_flight(), MAX_CONCURRENT_PREVIEW_FETCHES);
    }
}
