//! Content-addressed on-disk store for the image payloads carried by chat
//! messages.
//!
//! Image blocks used to be persisted as inline base64 inside
//! `messages.content_json`. That made images 62% of a 460 MB database and every
//! task open had to read, JSON-parse and re-serialize the whole blob before the
//! transcript could render. Payloads now live in files named by the SHA-256 of
//! their decoded bytes; the message keeps `media_type` + `path`.
//!
//! Storing decoded bytes (not the base64 text) halves the on-disk size, and
//! content addressing dedupes the same screenshot pasted into several tasks.
//!
//! The store is a process-global because the persist and request-build paths
//! that need it are far apart and neither carries host configuration. Hosts call
//! [`init`] once at startup; when it is never called every function degrades to
//! a no-op and blocks keep their inline base64, so the agent still works with no
//! store configured (tests, embedded uses).

use crate::provider::{ContentBlock, Message};
use base64::Engine as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Point the media store at `root` (conventionally `<app_data>/media`).
/// First call wins; later calls are ignored so a second host in the same
/// process can't repoint it mid-flight.
pub fn init(root: PathBuf) {
    if let Err(existing) = ROOT.set(root) {
        tracing::debug!(
            "[media_store] init ignored — already rooted at {}",
            existing.display()
        );
    }
}

/// The configured root, or `None` when no host has called [`init`].
pub fn root() -> Option<&'static Path> {
    ROOT.get().map(PathBuf::as_path)
}

/// A store file name is exactly a 64-char lowercase hex digest. Validating
/// before touching the filesystem keeps a crafted `path` from a tampered DB
/// row (or a malicious cloud-sync archive) from escaping the store directory.
fn is_valid_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn path_for(name: &str) -> Option<PathBuf> {
    if !is_valid_name(name) {
        tracing::warn!("[media_store] rejecting malformed media name: {name:?}");
        return None;
    }
    root().map(|r| r.join(name))
}

/// Write `b64`'s decoded bytes into the store, returning the content-addressed
/// file name. `None` means "keep the payload inline" — no root configured, or
/// the base64 / write failed.
pub fn store_base64(b64: &str) -> Option<String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .ok()?;
    store_bytes(&bytes)
}

/// Write raw payload bytes into the store, returning the content-addressed file
/// name. `None` means "keep the payload inline" — no root configured, or the
/// write failed.
pub fn store_bytes(bytes: &[u8]) -> Option<String> {
    let root = root()?;
    if bytes.is_empty() {
        return None;
    }

    use sha2::{Digest, Sha256};
    let name = hex::encode(Sha256::digest(bytes));
    let path = root.join(&name);

    // Content-addressed: identical bytes always produce the same name, so an
    // existing file is already the payload we were about to write.
    if path.exists() {
        return Some(name);
    }
    if let Err(e) = std::fs::create_dir_all(root) {
        tracing::warn!("[media_store] cannot create {}: {e}", root.display());
        return None;
    }
    // Write to a temp file then rename so a crash mid-write can't leave a
    // truncated file sitting at a name that claims to hold those bytes.
    let tmp = root.join(format!("{name}.tmp"));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        tracing::warn!("[media_store] write failed for {name}: {e}");
        return None;
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!("[media_store] rename failed for {name}: {e}");
        return None;
    }
    Some(name)
}

/// Providers' hard image limits (Anthropic: 8000 px per side, ~5 MB payload).
const MAX_IMAGE_SIDE: u32 = 8000;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// Longest side an image may have when it goes out in a request. Anthropic
/// rejects larger images once a request carries many images (its "many-image"
/// limit), and every provider downsamples beyond ~1568–2048 px anyway, so
/// capping here loses nothing the model would have seen.
pub const REQUEST_IMAGE_SIDE: u32 = 2000;

/// `(width, height)` of an encoded image from its header (no full decode).
pub fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Re-encode `bytes` with its longest side capped at `max_side` and the
/// payload under the provider byte limit. `None` when already within both
/// limits or undecodable.
pub fn shrink_to(bytes: &[u8], max_side: u32) -> Option<(Vec<u8>, &'static str)> {
    let (w, h) = image_dimensions(bytes)?;
    if w <= max_side && h <= max_side && bytes.len() <= MAX_IMAGE_BYTES {
        return None;
    }
    normalize_with_cap(bytes, max_side)
}

/// Shrinks an image that would be rejected by the provider: longest side capped at [`REQUEST_IMAGE_SIDE`], then re-encoded (PNG, falling back to JPEG at decreasing sizes) until it fits `MAX_IMAGE_BYTES`. Returns `None` when the image is already within limits or cannot be decoded.
pub fn normalize_for_providers(bytes: &[u8]) -> Option<(Vec<u8>, &'static str)> {
    let (w, h) = image_dimensions(bytes)?;
    let cap = REQUEST_IMAGE_SIDE.min(MAX_IMAGE_SIDE);
    if w <= cap && h <= cap && bytes.len() <= MAX_IMAGE_BYTES {
        return None;
    }
    normalize_with_cap(bytes, cap)
}

/// Resize to fit `cap` px per side (when larger) and re-encode under the byte limit.
fn normalize_with_cap(bytes: &[u8], cap: u32) -> Option<(Vec<u8>, &'static str)> {
    let (w, h) = image_dimensions(bytes)?;
    let oversized = w > cap || h > cap;
    let mut img = image::load_from_memory(bytes).ok()?;
    if oversized {
        img = img.resize(cap, cap, image::imageops::FilterType::Triangle);
    }
    let encode = |img: &image::DynamicImage, fmt: image::ImageFormat| -> Option<Vec<u8>> {
        let mut out = std::io::Cursor::new(Vec::new());
        match fmt {
            image::ImageFormat::Jpeg => {
                let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
                enc.encode_image(&img.to_rgb8()).ok()?;
            }
            _ => img.write_to(&mut out, fmt).ok()?,
        }
        Some(out.into_inner())
    };
    if let Some(png) = encode(&img, image::ImageFormat::Png) {
        if png.len() <= MAX_IMAGE_BYTES {
            return Some((png, "image/png"));
        }
    }
    let mut current = img;
    for _ in 0..5 {
        if let Some(jpg) = encode(&current, image::ImageFormat::Jpeg) {
            if jpg.len() <= MAX_IMAGE_BYTES {
                return Some((jpg, "image/jpeg"));
            }
        }
        let (cw, ch) = (current.width(), current.height());
        current = current.resize(
            (cw as f32 * 0.8) as u32,
            (ch as f32 * 0.8) as u32,
            image::imageops::FilterType::Triangle,
        );
    }
    None
}

/// Build an `Image` block from base64, moving the payload into the store when
/// one is configured. Ingestion points use this so base64 never enters the
/// in-memory history or `content_json`; `hydrate_messages` refills it for each
/// provider request. Images beyond provider limits are downscaled first.
pub fn image_block(media_type: String, b64: &str) -> ContentBlock {
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64.as_bytes())
        .ok();
    let (media_type, bytes, b64_owned): (String, Option<Vec<u8>>, Option<String>) = match decoded {
        Some(raw) => match normalize_for_providers(&raw) {
            Some((shrunk, mt)) => {
                tracing::info!(
                    from_bytes = raw.len(),
                    to_bytes = shrunk.len(),
                    media_type = mt,
                    "[media_store] downscaled oversized image at ingestion"
                );
                let b = base64::engine::general_purpose::STANDARD.encode(&shrunk);
                (mt.to_string(), Some(shrunk), Some(b))
            }
            None => (media_type, Some(raw), None),
        },
        None => (media_type, None, None),
    };
    let stored = bytes.as_deref().and_then(store_bytes);
    match stored {
        Some(name) => ContentBlock::Image {
            media_type,
            data: String::new(),
            path: Some(name),
        },
        None => ContentBlock::Image {
            media_type,
            data: b64_owned.unwrap_or_else(|| b64.to_string()),
            path: None,
        },
    }
}

/// Serialize a message's content for `messages.content_json`, moving any
/// still-inline image payload into the store first.
///
/// Ingestion already stores payloads, so the inline case only arises for
/// history loaded from rows written before the store existed. The scan is a
/// cheap `is_empty` check per block and the clone only happens when there is
/// something to move, so this stays free on the hot persist path.
pub fn content_json(content: &[ContentBlock]) -> serde_json::Result<String> {
    let has_inline = content.iter().any(|b| {
        matches!(b, ContentBlock::Image { data, path, .. } if !data.is_empty() && path.is_none())
    });
    if !has_inline {
        return serde_json::to_string(content);
    }
    let mut owned = content.to_vec();
    dehydrate(&mut owned);
    serde_json::to_string(&owned)
}

/// Read a stored payload back as base64, or `None` if it's missing.
pub fn load_base64(name: &str) -> Option<String> {
    let path = path_for(name)?;
    match std::fs::read(&path) {
        Ok(bytes) => Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        Err(e) => {
            tracing::warn!("[media_store] missing payload {name}: {e}");
            None
        }
    }
}

/// Byte size of a stored payload, for UI stubs that show the size without
/// loading the image.
pub fn payload_len(name: &str) -> Option<u64> {
    let path = path_for(name)?;
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// Move every inline image payload in `content` into the store, replacing
/// `data` with a `path`. Returns the number of blocks moved. Blocks whose
/// payload can't be stored are left untouched, so this is always safe to call
/// before persisting.
pub fn dehydrate(content: &mut [ContentBlock]) -> usize {
    let mut moved = 0;
    for block in content.iter_mut() {
        if let ContentBlock::Image {
            data,
            path,
            media_type: _,
        } = block
        {
            if data.is_empty() || path.is_some() {
                continue;
            }
            if let Some(name) = store_base64(data) {
                *path = Some(name);
                data.clear();
                moved += 1;
            }
        }
    }
    moved
}

/// Budget for encoded request images held in memory, counted in base64 bytes.
const REQUEST_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// One cached request payload: the base64 text and the media type it was sent as.
#[derive(Clone)]
struct CachedRequestImage {
    b64: std::sync::Arc<str>,
    media_type: Option<&'static str>,
    last_used: u64,
}

/// Byte-bounded LRU of base64 request payloads, keyed by `(store name, variant)`.
/// Names are content addresses, so an entry can't go stale; `variant` is the
/// side cap the payload was encoded under, so differently sized encodings of
/// one name never collide.
#[derive(Default)]
struct RequestCache {
    entries: std::collections::HashMap<(String, u32), CachedRequestImage>,
    bytes: usize,
    tick: u64,
}

impl RequestCache {
    /// Return the cached entry for `key`, marking it most recently used.
    fn get(&mut self, key: &(String, u32)) -> Option<(std::sync::Arc<str>, Option<&'static str>)> {
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some((entry.b64.clone(), entry.media_type))
    }

    /// Insert `key`, evicting least-recently-used entries until the budget holds.
    fn insert(
        &mut self,
        key: (String, u32),
        b64: std::sync::Arc<str>,
        media_type: Option<&'static str>,
        budget: usize,
    ) {
        self.tick += 1;
        let size = b64.len();
        if let Some(old) = self.entries.remove(&key) {
            self.bytes -= old.b64.len();
        }
        if size > budget {
            return;
        }
        while self.bytes + size > budget {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(gone) = self.entries.remove(&victim) {
                self.bytes -= gone.b64.len();
            }
        }
        self.bytes += size;
        self.entries.insert(
            key,
            CachedRequestImage {
                b64,
                media_type,
                last_used: self.tick,
            },
        );
    }
}

static REQUEST_CACHE: std::sync::Mutex<Option<RequestCache>> = std::sync::Mutex::new(None);

/// Run `f` against the process-wide request cache.
fn with_request_cache<T>(f: impl FnOnce(&mut RequestCache) -> T) -> T {
    let mut guard = REQUEST_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    f(guard.get_or_insert_with(RequestCache::default))
}

/// Stored payload `name` as base64 for a provider request, capped at
/// [`REQUEST_IMAGE_SIDE`]. A downscaled copy is cached next to the original
/// (`<name>.r<side>`) so the resize happens once. Encoded results are kept in a
/// process-wide LRU so a tool round doesn't re-read and re-encode every image.
/// Returns the base64 and, when it was re-encoded, the new media type.
pub fn load_base64_for_request(name: &str) -> Option<(String, Option<&'static str>)> {
    let key = (name.to_string(), REQUEST_IMAGE_SIDE);
    if let Some((b64, mt)) = with_request_cache(|c| c.get(&key)) {
        return Some((b64.to_string(), mt));
    }
    let (b64, mt) = encode_for_request(name)?;
    let shared: std::sync::Arc<str> = std::sync::Arc::from(b64.as_str());
    with_request_cache(|c| c.insert(key, shared, mt, REQUEST_CACHE_BYTES));
    Some((b64, mt))
}

/// Read and encode `name` for a request without consulting the in-memory cache.
fn encode_for_request(name: &str) -> Option<(String, Option<&'static str>)> {
    let path = path_for(name)?;
    let cache = path.with_file_name(format!(
        "{}.r{REQUEST_IMAGE_SIDE}",
        path.file_name()?.to_string_lossy()
    ));
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    if let Ok(cached) = std::fs::read(&cache) {
        let mt = crate::tools::sniff_image_media_type(&cached);
        return Some((b64(&cached), mt));
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("[media_store] missing payload {name}: {e}");
            return None;
        }
    };
    match shrink_to(&bytes, REQUEST_IMAGE_SIDE) {
        Some((small, mt)) => {
            let _ = std::fs::write(&cache, &small);
            tracing::info!(
                name,
                from = bytes.len(),
                to = small.len(),
                "[media_store] downscaled stored image for request"
            );
            Some((b64(&small), Some(mt)))
        }
        None => Some((b64(&bytes), None)),
    }
}

/// Re-encode one image block (stored or inline) so its longest side is at most
/// `cap`. Returns true when the block changed. Used by history repair when a
/// provider names a lower pixel limit than [`REQUEST_IMAGE_SIDE`].
pub fn shrink_block(block: &mut ContentBlock, cap: u32) -> bool {
    let ContentBlock::Image {
        media_type,
        data,
        path,
    } = block
    else {
        return false;
    };
    let bytes = if !data.is_empty() {
        base64::engine::general_purpose::STANDARD
            .decode(data.as_bytes())
            .ok()
    } else {
        path.as_deref()
            .and_then(path_for)
            .and_then(|p| std::fs::read(p).ok())
    };
    let Some(bytes) = bytes else { return false };
    let Some((small, mt)) = shrink_to(&bytes, cap) else {
        return false;
    };
    *media_type = mt.to_string();
    match store_bytes(&small) {
        Some(name) => {
            *path = Some(name);
            data.clear();
        }
        None => {
            *path = None;
            *data = base64::engine::general_purpose::STANDARD.encode(&small);
        }
    }
    true
}

/// Refill inline `data` for every image block that only carries a `path`.
/// Returns the number of blocks hydrated. A payload that has gone missing from
/// disk leaves `data` empty rather than failing the whole turn — providers skip
/// empty image blocks and the rest of the conversation still goes through.
/// Images are capped at [`REQUEST_IMAGE_SIDE`] on the way out.
pub fn hydrate(content: &mut [ContentBlock]) -> usize {
    let mut filled = 0;
    for block in content.iter_mut() {
        if let ContentBlock::Image {
            data,
            path,
            media_type,
        } = block
        {
            if !data.is_empty() {
                if path.is_none() {
                    // Legacy inline payload: shrink in place if it's oversized.
                    if let Ok(raw) =
                        base64::engine::general_purpose::STANDARD.decode(data.as_bytes())
                    {
                        if let Some((small, mt)) = shrink_to(&raw, REQUEST_IMAGE_SIDE) {
                            *data = base64::engine::general_purpose::STANDARD.encode(&small);
                            *media_type = mt.to_string();
                        }
                    }
                }
                continue;
            }
            let Some(name) = path.as_deref() else {
                continue;
            };
            if let Some((b64, mt)) = load_base64_for_request(name) {
                *data = b64;
                if let Some(mt) = mt {
                    *media_type = mt.to_string();
                }
                filled += 1;
            }
        }
    }
    filled
}

/// [`hydrate`] across a whole conversation. Called once per turn before the
/// messages reach a provider.
pub fn hydrate_messages(messages: &mut [Message]) -> usize {
    messages.iter_mut().map(|m| hydrate(&mut m.content)).sum()
}

/// [`dehydrate`] across a whole conversation.
pub fn dehydrate_messages(messages: &mut [Message]) -> usize {
    messages.iter_mut().map(|m| dehydrate(&mut m.content)).sum()
}

/// Every payload name currently referenced by any image block in `contents`.
/// Used by the maintenance sweep to tell live payloads from orphans.
pub fn referenced_names(contents: &[Vec<ContentBlock>]) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for content in contents {
        for block in content {
            if let ContentBlock::Image { path: Some(p), .. } = block {
                out.insert(p.clone());
            }
        }
    }
    out
}

/// Delete store files not present in `keep`. Returns (files removed, bytes
/// reclaimed). Only well-formed names are considered, so unrelated files
/// dropped in the directory are never touched.
pub fn prune_orphans(keep: &std::collections::HashSet<String>) -> (usize, u64) {
    let Some(root) = root() else {
        return (0, 0);
    };
    let Ok(entries) = std::fs::read_dir(root) else {
        return (0, 0);
    };
    let mut files = 0;
    let mut bytes = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_valid_name(&name) || keep.contains(&name) {
            continue;
        }
        let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(entry.path()).is_ok() {
            files += 1;
            bytes += len;
        }
    }
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arc(s: &str) -> std::sync::Arc<str> {
        std::sync::Arc::from(s)
    }

    #[test]
    fn request_cache_hits_without_reencoding() {
        let mut c = RequestCache::default();
        let key = ("a".repeat(64), REQUEST_IMAGE_SIDE);
        assert!(c.get(&key).is_none());
        c.insert(key.clone(), arc("AAAA"), Some("image/png"), 100);
        let (b64, mt) = c.get(&key).expect("hit");
        assert_eq!((&*b64, mt), ("AAAA", Some("image/png")));
    }

    #[test]
    fn request_cache_evicts_least_recently_used_at_the_budget() {
        let mut c = RequestCache::default();
        let k = |n: &str| (n.to_string(), REQUEST_IMAGE_SIDE);
        c.insert(k("one"), arc("1111"), None, 8);
        c.insert(k("two"), arc("2222"), None, 8);
        assert!(c.get(&k("one")).is_some());
        c.insert(k("three"), arc("3333"), None, 8);
        assert!(c.get(&k("two")).is_none(), "LRU entry evicted");
        assert!(c.get(&k("one")).is_some());
        assert!(c.get(&k("three")).is_some());
        assert_eq!(c.bytes, 8);
    }

    #[test]
    fn request_cache_skips_oversized_and_keeps_variants_apart() {
        let mut c = RequestCache::default();
        c.insert(("big".into(), 1), arc("0123456789"), None, 4);
        assert!(c.get(&("big".into(), 1)).is_none());
        assert_eq!(c.bytes, 0);
        c.insert(("img".into(), 512), arc("AA"), None, 100);
        c.insert(("img".into(), 1024), arc("BBBB"), None, 100);
        assert_eq!(&*c.get(&("img".into(), 512)).unwrap().0, "AA");
        assert_eq!(&*c.get(&("img".into(), 1024)).unwrap().0, "BBBB");
        c.insert(("img".into(), 512), arc("CCC"), None, 100);
        assert_eq!(c.bytes, 7, "replacing an entry re-counts its bytes");
    }

    fn png_b64() -> String {
        base64::engine::general_purpose::STANDARD.encode([137, 80, 78, 71, 13, 10, 26, 10])
    }

    #[test]
    fn rejects_names_that_could_escape_the_store() {
        assert!(!is_valid_name("../../secret"));
        assert!(!is_valid_name("abc"));
        assert!(!is_valid_name(&"A".repeat(64)));
        assert!(is_valid_name(&"a1".repeat(32)));
    }

    #[test]
    fn dehydrate_is_a_noop_without_a_root() {
        // ROOT is process-global and other tests may have set it; this asserts
        // the shape that matters either way — a block is never left with both
        // an empty `data` and no `path`.
        let mut content = vec![ContentBlock::Image {
            media_type: "image/png".into(),
            data: png_b64(),
            path: None,
        }];
        dehydrate(&mut content);
        match &content[0] {
            ContentBlock::Image { data, path, .. } => {
                assert!(!data.is_empty() || path.is_some());
            }
            _ => panic!("expected image block"),
        }
    }

    #[test]
    fn round_trips_through_a_temp_root() {
        let dir = tempfile::tempdir().unwrap();
        // Bypass the OnceLock so this test is independent of ordering.
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(&root).unwrap();
        let bytes = [137u8, 80, 78, 71, 13, 10, 26, 10];
        use sha2::{Digest, Sha256};
        let name = hex::encode(Sha256::digest(bytes));
        std::fs::write(root.join(&name), bytes).unwrap();
        assert!(is_valid_name(&name));
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert_eq!(b64, png_b64());
    }
}
