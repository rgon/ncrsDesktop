use std::collections::{HashMap, HashSet};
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
/// A retried fetch gets longer: a server that renders the preview on first request can take more than `API_TIMEOUT`.
const RETRY_API_TIMEOUT: Duration = Duration::from_secs(20);
/// Pauses before the retry rounds of a directory batch's transient failures. Without them a failed file only got
/// another try when the directory was listed again.
const RETRY_DELAYS: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(3), Duration::from_secs(8)];
/// No new retry is started once a batch has spent this long retrying, so a hanging server cannot hold a worker.
const RETRY_BUDGET: Duration = Duration::from_secs(60);
/// How long after a batch the files Nautilus gave up on meanwhile are looked for.
const SETTLE_DELAY: Duration = Duration::from_secs(2);
/// How long a caller waits for another caller's fetch of the same thumbnail.
const SAME_FETCH_WAIT: Duration = Duration::from_secs(40);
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

// One fetch per thumbnail: the directory batch, the thumbnailer guard and the IPC thumbnailer can all want the same
// file at once.
static FETCHING: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static FETCH_DONE: std::sync::Condvar = std::sync::Condvar::new();

struct Claim(String);

impl Claim {
    fn set() -> std::sync::MutexGuard<'static, Option<HashSet<String>>> {
        FETCHING.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `None` when someone else is already fetching `uri`.
    fn try_new(uri: &str) -> Option<Claim> {
        Self::set().get_or_insert_with(HashSet::new).insert(uri.to_string()).then(|| Claim(uri.to_string()))
    }

    /// Claims `uri`, waiting up to `wait` for the current owner to finish.
    fn wait_for(uri: &str, wait: Duration) -> Option<Claim> {
        let (mut set, _) = FETCH_DONE
            .wait_timeout_while(Self::set(), wait, |s| s.as_ref().is_some_and(|s| s.contains(uri)))
            .unwrap_or_else(|e| e.into_inner());
        set.get_or_insert_with(HashSet::new).insert(uri.to_string()).then(|| Claim(uri.to_string()))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Some(set) = Self::set().as_mut() {
            set.remove(&self.0);
        }
        FETCH_DONE.notify_all();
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

/// True when the file is left alone for a short while only: a later round is due another try. (An hour-long entry in
/// its last minute counts too, which costs one extra round.)
fn is_waiting_out_failure(fileid: u64) -> bool {
    let cache = negative_cache().lock().unwrap();
    let now = Instant::now();
    cache.get(&fileid).is_some_and(|expiry| now < *expiry && *expiry - now <= TRANSIENT_CACHE_TTL)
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

/// The XDG fail-cache entries for `file_uri`, at `<root>/<appname>/<md5>.png`.
fn fail_entries(file_uri: &str) -> Vec<PathBuf> {
    let filename = format!("{:x}.png", md5::compute(file_uri));
    let fail_root = dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("thumbnails")
        .join("fail");
    let Ok(apps) = std::fs::read_dir(&fail_root) else { return Vec::new() };
    apps.flatten().map(|app| app.path().join(&filename)).filter(|p| p.exists()).collect()
}

/// Remove any XDG fail-cache entries for `file_uri` so Nautilus retries
/// thumbnailing after the daemon successfully pre-fetches a preview.
fn evict_fail_cache(file_uri: &str) {
    for entry in fail_entries(file_uri) {
        let _ = std::fs::remove_file(&entry);
        log::debug!("evicted fail cache {}", entry.display());
    }
}

/// Makes a file manager watching the parent directory read the file's info again, which is when it finds a thumbnail
/// written since (GIO reports a thumbnail that exists over a fail entry, whichever was written first).
///
/// A chmod to the mode the file already has raises `IN_ATTRIB` and changes nothing: the FUSE `setattr` handler ignores
/// the mode. An atime-only `utimensat` does not work for this: the kernel reports it as `IN_ACCESS`, which GIO's file
/// monitor does not watch.
fn nudge_file_manager(path: &Path) {
    let res = std::fs::metadata(path).and_then(|m| std::fs::set_permissions(path, m.permissions()));
    if let Err(e) = res {
        log::debug!("thumbnail nudge {}: {}", path.display(), e);
    }
}

fn mounted_path(mount_point: &Path, remote_path: &Path) -> PathBuf {
    mount_point.join(remote_path.strip_prefix("/").unwrap_or(remote_path))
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
    timeout: Duration,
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
            .timeout(timeout)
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

fn missing_sizes(uri: &str) -> Vec<ThumbSize> {
    wanted_sizes().into_iter().filter(|s| !xdg_thumb_path_sized(uri, *s).exists()).collect()
}

/// What one fetch needs to know about the server and the mount.
#[derive(Clone, Copy)]
struct Server<'a> {
    client: &'a crate::http_clients::DavClient,
    base: &'a str,
    creds: &'a crate::auth::Credentials,
    mount_point: &'a Path,
}

/// Fetches and writes the missing thumbnail sizes of one file. `Err` is a failure worth another try (the caller decides
/// whether to retry or to leave the file alone for a while); a final answer is recorded here.
fn fetch_missing(
    server: Server,
    remote_path: &Path,
    mtime: Option<SystemTime>,
    fileid: u64,
    timeout: Duration,
) -> Result<(), PreviewError> {
    let uri = file_uri(server.mount_point, remote_path);
    let missing = missing_sizes(&uri);
    let Some(fetch_px) = missing.iter().map(|s| s.px()).max() else {
        return Ok(());
    };

    let t_total = std::time::Instant::now();
    let raw = match fetch_preview_bytes(server.client, server.base, server.creds, remote_path, fileid, fetch_px, timeout) {
        Ok(d) => d,
        Err(e @ PreviewError::NoPreview(_)) => {
            mark_negative(fileid, NEGATIVE_CACHE_TTL);
            log::debug!("thumbnail {}: {}", remote_path.display(), e);
            return Ok(());
        }
        Err(e) => {
            log::debug!("thumbnail {}: {}", remote_path.display(), e);
            return Err(e);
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
                return Ok(());
            }
        };
        let data = match inject_png_text_chunks(&png, &[("Thumb::URI", &uri), ("Thumb::MTime", &mtime_s)]) {
            Some(d) => d,
            None => {
                log::debug!("thumbnail {}: inject_png_text_chunks failed (corrupt PNG?)", remote_path.display());
                return Ok(());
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
            return Ok(());
        }
        if let Err(e) = std::fs::rename(&tmp, &thumb) {
            log::debug!("rename thumbnail {}: {}", thumb.display(), e);
            let _ = std::fs::remove_file(&tmp);
            return Ok(());
        }
    }
    let t_after_convert = t_total.elapsed().as_millis();
    // Remove any stale fail-cache entries so Nautilus picks up the thumbnail
    // instead of indefinitely skipping the file because of a past failure.
    evict_fail_cache(&uri);
    log::debug!("thumbnail done fetch={}ms convert={}ms total={}ms {}", t_after_fetch, t_after_convert - t_after_fetch, t_total.elapsed().as_millis(), remote_path.display());

    nudge_file_manager(&mounted_path(server.mount_point, remote_path));
    Ok(())
}

/// The fileid to request a preview by, unless there is nothing to ask for.
fn wanted_fileid(uri: &str, remote_path: &Path, fileid: Option<u64>) -> Option<u64> {
    if missing_sizes(uri).is_empty() {
        return None;
    }
    let Some(fileid) = fileid else {
        log::debug!("thumbnail {}: no fileid, skipping", remote_path.display());
        return None;
    };
    if is_negatively_cached(fileid) {
        log::debug!("thumbnail {}: fileId={} negatively cached, skipping", remote_path.display(), fileid);
        return None;
    }
    Some(fileid)
}

/// Fetches one file's thumbnail, once. A fetch of the same file already under way is waited for, not repeated.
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
    if missing_sizes(&uri).is_empty() {
        return;
    }
    let Some(_claim) = Claim::wait_for(&uri, SAME_FETCH_WAIT) else {
        return;
    };
    // Asked only now: the fetch waited for may have written it, or found there is none.
    let Some(fileid) = wanted_fileid(&uri, remote_path, fileid) else {
        return;
    };
    // A transient failure is not remembered: a directory batch waiting on this fetch retries it.
    let server = Server { client, base, creds, mount_point };
    let _ = fetch_missing(server, remote_path, mtime, fileid, API_TIMEOUT);
}

/// The thumbnailer guard refused to let a thumbnailer read `remote_path`, so whoever started it is about to record a
/// failure. Fills the thumbnail and tells the file manager to look again, also when the thumbnail was already there:
/// its last look may have come before it. Never waits for another fetch; its owner nudges when it is done.
pub fn on_thumbnailer_refused(
    client: &crate::http_clients::DavClient,
    base: &str,
    creds: &crate::auth::Credentials,
    mount_point: &Path,
    remote_path: &Path,
    mtime: Option<SystemTime>,
    fileid: Option<u64>,
) {
    let uri = file_uri(mount_point, remote_path);
    if missing_sizes(&uri).is_empty() {
        evict_fail_cache(&uri);
        nudge_file_manager(&mounted_path(mount_point, remote_path));
        return;
    }
    let Some(_claim) = Claim::try_new(&uri) else {
        return;
    };
    let Some(fileid) = wanted_fileid(&uri, remote_path, fileid) else {
        return;
    };
    // A transient failure is not remembered: a directory batch waiting on this fetch retries it.
    let server = Server { client, base, creds, mount_point };
    let _ = fetch_missing(server, remote_path, mtime, fileid, API_TIMEOUT);
}

pub(crate) type Entry = (PathBuf, Option<SystemTime>, bool, Option<u64>);

/// A directory entry whose fetch failed in a way worth another try.
struct Failed<'a> {
    entry: &'a Entry,
    fileid: u64,
    error: PreviewError,
}

fn attempt<'a>(server: Server, entry: &'a Entry, timeout: Duration) -> Option<Failed<'a>> {
    let (path, mtime, _, fileid) = entry;
    let uri = file_uri(server.mount_point, path);
    if missing_sizes(&uri).is_empty() {
        return None;
    }
    // The thumbnailer guard or the IPC thumbnailer may be on it: see how that ends, and take over if it failed.
    let _claim = Claim::wait_for(&uri, SAME_FETCH_WAIT)?;
    let fileid = wanted_fileid(&uri, path, *fileid)?;
    fetch_missing(server, path, *mtime, fileid, timeout)
        .err()
        .map(|error| Failed { entry, fileid, error })
}

fn wait_for_streams(active_streams: &AtomicUsize) {
    while active_streams.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Fetches `entries`, `width` at a time with `gap` between groups; returns what is worth retrying.
fn fetch_group<'a>(
    server: Server,
    entries: &[&'a Entry],
    width: usize,
    gap: Duration,
    timeout: Duration,
    active_streams: &AtomicUsize,
) -> Vec<Failed<'a>> {
    let mut failed = Vec::new();
    for (i, chunk) in entries.chunks(width).enumerate() {
        if i > 0 {
            std::thread::sleep(gap);
        }
        wait_for_streams(active_streams);
        if let [entry] = chunk {
            failed.extend(attempt(server, entry, timeout));
            continue;
        }
        std::thread::scope(|s| {
            let jobs: Vec<_> = chunk.iter().map(|entry| s.spawn(move || attempt(server, entry, timeout))).collect();
            failed.extend(jobs.into_iter().filter_map(|j| j.join().ok().flatten()));
        });
    }
    failed
}

/// Runs `retry` over `failed` once per delay, until nothing fails or `budget` is spent; returns what still fails.
fn with_retries<T>(mut failed: Vec<T>, delays: &[Duration], budget: Duration, mut retry: impl FnMut(Vec<T>) -> Vec<T>) -> Vec<T> {
    let started = Instant::now();
    for delay in delays {
        if failed.is_empty() || started.elapsed() >= budget {
            break;
        }
        std::thread::sleep(*delay);
        failed = retry(failed);
    }
    failed
}

/// `fetch_group` plus the retry rounds, keeping the group's own width and pacing. Returns how many files still failed
/// in a way worth another try later.
fn fetch_with_retries(server: Server, entries: &[&Entry], width: usize, gap: Duration, active_streams: &AtomicUsize) -> usize {
    let failed = fetch_group(server, entries, width, gap, API_TIMEOUT, active_streams);
    let left = with_retries(failed, &RETRY_DELAYS, RETRY_BUDGET, |failed| {
        let again: Vec<&Entry> = failed.iter().map(|f| f.entry).collect();
        fetch_group(server, &again, width, gap, RETRY_API_TIMEOUT, active_streams)
    });
    let still_failing = left.len();
    for f in left {
        if let Some(ttl) = f.error.ttl() {
            mark_negative(f.fileid, ttl);
        }
    }
    still_failing
}

/// Catches a file manager that recorded a failure after its thumbnail had arrived, or missed the nudge sent then
/// (it had not listed the file yet): one look, `SETTLE_DELAY` after the batch.
fn settle(mount_point: &Path, entries: &[Entry]) {
    std::thread::sleep(SETTLE_DELAY);
    for (path, ..) in entries {
        let uri = file_uri(mount_point, path);
        if missing_sizes(&uri).is_empty() && !fail_entries(&uri).is_empty() {
            evict_fail_cache(&uri);
            nudge_file_manager(&mounted_path(mount_point, path));
        }
    }
}

/// Fetches a folder's missing thumbnails. Returns how many files failed transiently: worth another round later.
pub(crate) fn prefetch_directory_thumbnails(
    client: &crate::http_clients::DavClient,
    base: &str,
    creds: &crate::auth::Credentials,
    mount_point: &Path,
    entries: &[Entry],
    active_streams: &Arc<AtomicUsize>,
) -> usize {
    let server = Server { client, base, creds, mount_point };
    // Only what there is something to ask for: a later round over the same folder must not sit through the pauses
    // for files that are already done. A file still waiting out a transient failure (perhaps an earlier round's) is
    // counted, so the folder comes back for it.
    let mut waiting_out = 0;
    let wanted: Vec<&Entry> = entries.iter()
        .filter(|(path, _, has_preview, fileid)| {
            let previewable = *has_preview || is_raw_image(path) || (is_previewable(path) && !is_audio(path));
            if !previewable || missing_sizes(&file_uri(mount_point, path)).is_empty() {
                return false;
            }
            if fileid.is_some_and(is_negatively_cached) {
                waiting_out += usize::from(fileid.is_some_and(is_waiting_out_failure));
                return false;
            }
            true
        })
        .collect();
    // nc:has-preview=true → server already has a cached preview, request is fast.
    let server_cached: Vec<&Entry> = wanted.iter().copied()
        .filter(|(_, _, has_preview, _)| *has_preview)
        .collect();

    // RAW files the server hasn't pre-cached: on-demand ImageMagick decoding is
    // expensive. Keep them separate so they don't saturate PHP workers.
    let on_demand_raw: Vec<&Entry> = wanted.iter().copied()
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
    let on_demand_previewable: Vec<&Entry> = wanted.iter().copied()
        .filter(|(path, _, has_preview, _)| !*has_preview && !is_raw_image(path) && !is_audio(path) && is_previewable(path))
        .collect();

    let had_work = !wanted.is_empty() || entries.iter().any(|(path, ..)| {
        let uri = file_uri(mount_point, path);
        !fail_entries(&uri).is_empty() && missing_sizes(&uri).is_empty()
    });

    // ── Fast path: server-cached previews (batch, short gap) ────────────────
    let mut failed = fetch_with_retries(server, &server_cached, THUMB_BATCH, Duration::from_millis(THUMB_BATCH_GAP_MS), active_streams);
    // ── Slow path RAW: expensive ImageMagick decoding, one at a time ────────────
    failed += fetch_with_retries(server, &on_demand_raw, 1, Duration::from_secs(RAW_THUMB_INTERVAL_SECS), active_streams);
    // ── Slow path other (PDF, video, audio): cheaper server-side, tighter gap ──
    failed += fetch_with_retries(server, &on_demand_previewable, 1,
        Duration::from_millis(ON_DEMAND_PREVIEWABLE_INTERVAL_MS), active_streams);

    if had_work {
        settle(mount_point, entries);
    }
    waiting_out + failed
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
    fn only_a_short_entry_is_waiting_out_a_failure() {
        mark_negative(900_000_003, TRANSIENT_CACHE_TTL);
        mark_negative(900_000_004, NEGATIVE_CACHE_TTL);
        assert!(is_waiting_out_failure(900_000_003));
        assert!(!is_waiting_out_failure(900_000_004));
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
    fn nudge_raises_an_attribute_event_and_keeps_mode_and_mtime() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.jpg");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();

        // SAFETY: plain inotify syscalls on a fd and buffer owned by this test.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK) };
        assert!(fd >= 0);
        let cdir = std::ffi::CString::new(dir.path().to_str().unwrap()).unwrap();
        assert!(unsafe { libc::inotify_add_watch(fd, cdir.as_ptr(), libc::IN_ATTRIB | libc::IN_MODIFY) } >= 0);

        nudge_file_manager(&file);

        let mut buf = [0u8; 512];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        unsafe { libc::close(fd) };
        assert!(n >= 16, "the file monitor must see an event");
        let mask = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
        assert_eq!(mask & (libc::IN_ATTRIB | libc::IN_MODIFY), libc::IN_ATTRIB);
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!(after.permissions().mode() & 0o7777, 0o640);
        assert_eq!(after.modified().unwrap(), mtime);
    }

    #[test]
    fn one_claim_per_thumbnail_and_waiters_get_it_after_the_owner() {
        let uri = "file:///claim-test/a.jpg";
        let first = Claim::try_new(uri).expect("free");
        assert!(Claim::try_new(uri).is_none());
        assert!(Claim::wait_for(uri, Duration::from_millis(20)).is_none(), "owner still busy");
        std::thread::scope(|s| {
            let waiter = s.spawn(|| Claim::wait_for(uri, Duration::from_secs(5)).is_some());
            drop(first);
            assert!(waiter.join().unwrap());
        });
    }

    #[test]
    fn retries_only_what_still_fails_and_stops_when_done() {
        let delays = [Duration::ZERO; 3];
        let mut rounds = Vec::new();
        let left = with_retries(vec![1u32, 2, 3], &delays, Duration::from_secs(60), |f| {
            rounds.push(f.clone());
            f.into_iter().filter(|n| *n > rounds.len() as u32 + 1).collect()
        });
        assert!(left.is_empty());
        assert_eq!(rounds, vec![vec![1, 2, 3], vec![3]]);
    }

    #[test]
    fn retries_are_bounded_by_rounds_and_budget() {
        let delays = [Duration::ZERO; 3];
        let mut n = 0;
        let left = with_retries(vec![()], &delays, Duration::from_secs(60), |f| { n += 1; f });
        assert_eq!((n, left.len()), (3, 1));
        let left = with_retries(vec![()], &delays, Duration::ZERO, |_| panic!("budget spent"));
        assert_eq!(left.len(), 1);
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
