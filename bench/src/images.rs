//! Artwork pipeline: disk cache (SHA-256 names, LRU budget), off-thread
//! JPEG/PNG decode, downscale to bucket. Backdrop discipline (max two
//! full-res) is enforced by the caller holding only current+next
//! `slint::Image`s; this module never retains decoded backdrops.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::core;

pub const DISK_BUDGET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;

static GENERATION: AtomicU64 = AtomicU64::new(1);

// Poster pipeline diagnostics (readable in Settings, exportable via
// breadcrumbs). Counts only; last pattern is host + size segment +
// extension, never a full URL.
pub static STAT_OK: AtomicU64 = AtomicU64::new(0);
pub static STAT_CACHE_HIT: AtomicU64 = AtomicU64::new(0);
pub static STAT_NETWORK: AtomicU64 = AtomicU64::new(0);
pub static STAT_HTTP_FAIL: AtomicU64 = AtomicU64::new(0);
pub static STAT_DECODE_FAIL: AtomicU64 = AtomicU64::new(0);
pub static STAT_BYTES: AtomicU64 = AtomicU64::new(0);
pub static STAT_THUMB_HIT: AtomicU64 = AtomicU64::new(0);
pub static STAT_MS: AtomicU64 = AtomicU64::new(0);
static LAST_PATTERN: Mutex<String> = Mutex::new(String::new());
static MS_SAMPLES: Mutex<Vec<u64>> = Mutex::new(Vec::new());

pub fn url_pattern(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or("?");
    let size = ["/w92/","/w154/","/w185/","/w300/","/w342/","/w500/","/w780/","/w1280/","/original/"]
        .iter().find(|seg| rest.contains(**seg)).map(|seg| seg.trim_matches('/')).unwrap_or("-");
    let ext = rest.rsplit('.').next().unwrap_or("-");
    let ext = if ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) { ext } else { "-" };
    format!("{host}/{size}.{ext}")
}

fn record(pattern: String) {
    if let Ok(mut last) = LAST_PATTERN.lock() { *last = pattern; }
}

pub fn stats_line() -> String {
    let ok = STAT_OK.load(Ordering::SeqCst);
    let ms = STAT_MS.load(Ordering::SeqCst);
    let avg = if ok > 0 { ms / ok } else { 0 };
    let p95 = {
        let mut v = MS_SAMPLES.lock().map(|g| g.clone()).unwrap_or_default();
        if v.is_empty() { 0 } else { v.sort_unstable(); v[(v.len() * 95 / 100).min(v.len() - 1)] }
    };
    format!(
        "بوسترات: ناجح {} • كاش {} • مصغّرات {} • شبكة {} • فشل {} • فك {} • متوسط {}ms • p95 {}ms • {}MB • آخر {}",
        ok,
        STAT_CACHE_HIT.load(Ordering::SeqCst),
        STAT_THUMB_HIT.load(Ordering::SeqCst),
        STAT_NETWORK.load(Ordering::SeqCst),
        STAT_HTTP_FAIL.load(Ordering::SeqCst),
        STAT_DECODE_FAIL.load(Ordering::SeqCst),
        avg,
        p95,
        STAT_BYTES.load(Ordering::SeqCst) / (1024 * 1024),
        LAST_PATTERN.lock().map(|l| l.clone()).unwrap_or_default(),
    )
}

fn magic_ok(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8])
        || bytes.starts_with(&[0x89, b'P', b'N', b'G'])
        || (bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP")
}

/// Bump on focus change; stale decode completions are dropped.
pub fn next_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst)
}
pub fn generation_current(g: u64) -> bool {
    GENERATION.load(Ordering::SeqCst) == g
}

/// Single-copy poster (Claude batch B): the decoded pixels live in
/// a SharedPixelBuffer (refcounted, Send). Cloning a DecodedImage
/// and converting to slint::Image are both O(1) — no second RGBA
/// copy in a UI-thread cache.
#[derive(Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub buffer: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
}

impl DecodedImage {
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Self {
        let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            &rgba, width, height,
        );
        DecodedImage { width, height, buffer }
    }
    pub fn rgba_bytes(&self) -> &[u8] {
        self.buffer.as_bytes()
    }
    pub fn byte_len(&self) -> usize {
        (self.width as usize) * (self.height as usize) * 4
    }
    pub fn to_slint(&self) -> slint::Image {
        slint::Image::from_rgba8(self.buffer.clone())
    }
}

fn cache_key(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn cache_file(dir: &Path, url: &str) -> PathBuf {
    dir.join(cache_key(url))
}

/// Fetch encoded bytes: disk cache first (7-day TTL), then network,
/// atomic write. URLs are never used as filenames or logged.
pub fn fetch_encoded(cache_dir: &Path, url: &str) -> Option<Vec<u8>> {
    let _ = std::fs::create_dir_all(cache_dir);
    let file = cache_file(cache_dir, url);
    if let Ok(meta) = std::fs::metadata(&file) {
        let fresh = meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|age| age.as_secs() < 7 * 24 * 3600)
            .unwrap_or(false);
        if fresh {
            if let Ok(bytes) = std::fs::read(&file) {
                if magic_ok(&bytes) {
                    STAT_CACHE_HIT.fetch_add(1, Ordering::SeqCst);
                    record(format!("{} cache", url_pattern(url)));
                    return Some(bytes);
                }
                // Poisoned cache entry (error page etc.): drop it.
                let _ = std::fs::remove_file(&file);
            }
        }
    }
    let bytes = match core::get_bytes(url, MAX_IMAGE_BYTES) {
        Ok(bytes) if magic_ok(&bytes) => {
            STAT_NETWORK.fetch_add(1, Ordering::SeqCst);
            STAT_BYTES.fetch_add(bytes.len() as u64, Ordering::SeqCst);
            record(format!("{} 200", url_pattern(url)));
            bytes
        }
        Ok(_) => {
            STAT_DECODE_FAIL.fetch_add(1, Ordering::SeqCst);
            record(format!("{} bad-magic", url_pattern(url)));
            return None;
        }
        Err(tag) => {
            STAT_HTTP_FAIL.fetch_add(1, Ordering::SeqCst);
            record(format!("{} {tag}", url_pattern(url)));
            // Offline: serve the stale copy rather than a placeholder.
            if let Ok(bytes) = std::fs::read(&file) {
                if magic_ok(&bytes) {
                    return Some(bytes);
                }
            }
            return None;
        }
    };
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmp = file.with_extension(format!("tmp{}-{unique}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
    Some(bytes)
}

pub fn cache_size_bytes(cache_dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                total += meta.len();
            }
        }
    }
    total
}

pub fn clear_cache(cache_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Evict oldest files until under budget. Called on startup.
pub fn evict_to_budget(cache_dir: &Path) {
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                total += meta.len();
                files.push((
                    entry.path(),
                    meta.len(),
                    meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                ));
            }
        }
    }
    if total <= DISK_BUDGET_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, t)| *t);
    for (path, len, _) in files {
        if total <= DISK_BUDGET_BYTES {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Decode JPEG/PNG and downscale so neither dimension exceeds the
/// bucket (aspect preserved). Runs on worker threads only.
pub fn decode_bucket(bytes: &[u8], max_w: u32, max_h: u32) -> Option<DecodedImage> {
    let decoded = decode_any(bytes)?;
    Some(downscale(decoded, max_w, max_h))
}

/// Reject absurd dimensions before allocating: a small encoded file
/// can claim e.g. 20000x20000 and OOM the process on decode.
fn dimensions_ok(w: u32, h: u32) -> bool {
    w > 0 && h > 0 && w <= 8192 && h <= 8192 && (w as u64) * (h as u64) <= 40_000_000
}

fn decode_any(bytes: &[u8]) -> Option<DecodedImage> {
    if bytes.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg(bytes)
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        decode_png(bytes)
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        decode_webp(bytes)
    } else {
        None
    }
}

fn decode_jpeg(bytes: &[u8]) -> Option<DecodedImage> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let (w, h) = (info.width as u32, info.height as u32);
    if !dimensions_ok(w, h) {
        return None;
    }
    let pixels = decoder.decode().ok()?;
    let npix = (w as usize).checked_mul(h as usize)?;
    if npix == 0 || pixels.len() % npix != 0 {
        return None;
    }
    let channels = pixels.len() / npix;
    let mut rgba = Vec::with_capacity(npix * 4);
    match channels {
        3 => {
            for px in pixels.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        1 => {
            for &g in &pixels {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        4 => rgba.extend_from_slice(&pixels),
        _ => return None,
    }
    if rgba.len() != npix * 4 {
        return None;
    }
    Some(DecodedImage::from_rgba(w, h, rgba))
}

fn decode_webp(bytes: &[u8]) -> Option<DecodedImage> {
    let mut decoder = image_webp::WebPDecoder::new(std::io::Cursor::new(bytes)).ok()?;
    let (w, h) = decoder.dimensions();
    if !dimensions_ok(w, h) {
        return None;
    }
    let mut buf = vec![0u8; decoder.output_buffer_size()?];
    decoder.read_image(&mut buf).ok()?;
    let npix = (w as usize).checked_mul(h as usize)?;
    let mut rgba = Vec::with_capacity(npix * 4);
    if decoder.has_alpha() {
        if buf.len() != npix * 4 { return None; }
        rgba.extend_from_slice(&buf);
    } else {
        if buf.len() != npix * 3 { return None; }
        for px in buf.chunks_exact(3) {
            rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
        }
    }
    Some(DecodedImage::from_rgba(w, h, rgba))
}

fn decode_png(bytes: &[u8]) -> Option<DecodedImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    // Expand palette/gray<8/tRNS and strip 16-bit so logos decode.
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16,
    );
    let mut reader = decoder.read_info().ok()?;
    {
        let info = reader.info();
        if !dimensions_ok(info.width, info.height) {
            return None;
        }
    }
    let out_size = reader.output_buffer_size()?;
    if out_size > 160 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; out_size];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let (w, h) = (info.width, info.height);
    if !dimensions_ok(w, h) {
        return None;
    }
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(&buf),
        png::ColorType::Rgb => {
            for px in buf.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in &buf {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in buf.chunks_exact(2) {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        _ => return None,
    }
    if rgba.len() != (w as usize) * (h as usize) * 4 {
        return None;
    }
    Some(DecodedImage::from_rgba(w, h, rgba))
}

/// Box-average downscale (integer factor steps then exact resize by
/// nearest-neighbour sampling of box averages is overkill; a single
/// area-average pass is fast enough off-thread for poster buckets,
/// and backdrops usually decode near screen size already).
fn downscale(img: DecodedImage, max_w: u32, max_h: u32) -> DecodedImage {
    if img.rgba_bytes().len() != (img.width as usize) * (img.height as usize) * 4 {
        return DecodedImage::from_rgba(1, 1, vec![0, 0, 0, 0]);
    }
    if img.width <= max_w && img.height <= max_h {
        return img;
    }
    let scale = (max_w as f64 / img.width as f64).min(max_h as f64 / img.height as f64);
    let out_w = ((img.width as f64 * scale).round() as u32).max(1);
    let out_h = ((img.height as f64 * scale).round() as u32).max(1);
    let mut out = vec![0u8; (out_w * out_h * 4) as usize];
    let x_ratio = img.width as f64 / out_w as f64;
    let y_ratio = img.height as f64 / out_h as f64;
    for oy in 0..out_h {
        let y0 = (oy as f64 * y_ratio) as u32;
        let y1 = (((oy + 1) as f64 * y_ratio).ceil() as u32).min(img.height).max(y0 + 1);
        for ox in 0..out_w {
            let x0 = (ox as f64 * x_ratio) as u32;
            let x1 = (((ox + 1) as f64 * x_ratio).ceil() as u32).min(img.width).max(x0 + 1);
            let mut sums = [0u64; 4];
            let mut count = 0u64;
            for y in y0..y1 {
                let row = (y * img.width * 4) as usize;
                for x in x0..x1 {
                    let i = row + (x * 4) as usize;
                    for c in 0..4 {
                        sums[c] += img.rgba_bytes()[i + c] as u64;
                    }
                    count += 1;
                }
            }
            let o = ((oy * out_w + ox) * 4) as usize;
            for c in 0..4 {
                out[o + c] = (sums[c] / count.max(1)) as u8;
            }
        }
    }
    DecodedImage::from_rgba(out_w, out_h, out)
}

fn thumb_file(dir: &Path, url: &str, max_w: u32, max_h: u32) -> PathBuf {
    dir.join(format!("{}-{}x{}.thumb", cache_key(url), max_w, max_h))
}

/// Final-size thumbnail on disk (raw RGBA + 8-byte header): warm
/// starts skip JPEG decode + downscale entirely (Claude batch B).
/// Disk thumbnail only, no network: the instant-poster fast lane.
pub fn cached_thumb(dir: &Path, url: &str, max_w: u32, max_h: u32) -> Option<DecodedImage> {
    read_thumb(dir, url, max_w, max_h)
}

fn read_thumb(dir: &Path, url: &str, max_w: u32, max_h: u32) -> Option<DecodedImage> {
    let bytes = std::fs::read(thumb_file(dir, url, max_w, max_h)).ok()?;
    if bytes.len() < 8 {
        return None;
    }
    let w = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let h = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    if !dimensions_ok(w, h) || w > max_w || h > max_h {
        return None;
    }
    if bytes.len() != 8 + (w as usize) * (h as usize) * 4 {
        return None;
    }
    STAT_THUMB_HIT.fetch_add(1, Ordering::SeqCst);
    Some(DecodedImage::from_rgba(w, h, bytes[8..].to_vec()))
}

fn write_thumb(dir: &Path, url: &str, max_w: u32, max_h: u32, img: &DecodedImage) {
    let file = thumb_file(dir, url, max_w, max_h);
    let mut bytes = Vec::with_capacity(8 + img.byte_len());
    bytes.extend_from_slice(&img.width.to_le_bytes());
    bytes.extend_from_slice(&img.height.to_le_bytes());
    bytes.extend_from_slice(img.rgba_bytes());
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmp = file.with_extension(format!("tmp{}-{unique}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_ok() {
        let _ = std::fs::rename(&tmp, &file);
    }
}

/// Fetch + decode one artwork URL at a bucket. Worker-thread only.
/// Card-size buckets (posters/stills) use the thumbnail cache;
/// backdrops/logos decode from the encoded cache as before.
pub fn load_artwork(cache_dir: &Path, url: &str, max_w: u32, max_h: u32) -> Option<DecodedImage> {
    let started = std::time::Instant::now();
    let thumbable = max_w <= 640 && max_h <= 640;
    if thumbable {
        if let Some(img) = read_thumb(cache_dir, url, max_w, max_h) {
            STAT_OK.fetch_add(1, Ordering::SeqCst);
            return Some(img);
        }
    }
    let bytes = fetch_encoded(cache_dir, url)?;
    match decode_bucket(&bytes, max_w, max_h) {
        Some(img) => {
            STAT_OK.fetch_add(1, Ordering::SeqCst);
            let elapsed = started.elapsed().as_millis() as u64;
            STAT_MS.fetch_add(elapsed, Ordering::SeqCst);
            if let Ok(mut v) = MS_SAMPLES.lock() {
                if v.len() >= 1024 { v.remove(0); }
                v.push(elapsed);
            }
            if thumbable {
                write_thumb(cache_dir, url, max_w, max_h, &img);
            }
            Some(img)
        }
        None => {
            STAT_DECODE_FAIL.fetch_add(1, Ordering::SeqCst);
            record(format!("{} decode-fail", url_pattern(url)));
            let _ = std::fs::remove_file(cache_file(cache_dir, url));
            None
        }
    }
}

/// Decode/load p50+p95 for the perf lab.
pub fn decode_percentiles() -> (u64, u64) {
    let mut v = MS_SAMPLES.lock().map(|g| g.clone()).unwrap_or_default();
    if v.is_empty() {
        return (0, 0);
    }
    v.sort_unstable();
    (v[v.len() / 2], v[(v.len() * 95 / 100).min(v.len() - 1)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_hex_and_url_free() {
        let key = cache_key("https://example.invalid/secret-path/poster.jpg");
        assert_eq!(key.len(), 64);
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn downscale_preserves_aspect_and_alpha() {
        let img = DecodedImage::from_rgba(4, 2, vec![255u8; 4 * 2 * 4]);
        let out = downscale(img, 2, 2);
        assert_eq!((out.width, out.height), (2, 1));
        assert!(out.rgba_bytes().iter().all(|&b| b == 255));
    }

    #[test]
    fn unknown_format_is_placeholder() {
        assert!(decode_bucket(b"not-an-image", 100, 100).is_none());
        assert!(!magic_ok(b"<html>error</html>"));
    }

    #[test]
    fn url_pattern_hides_path() {
        assert_eq!(
            url_pattern("https://image.tmdb.org/t/p/w342/secretfile.jpg"),
            "image.tmdb.org/w342.jpg"
        );
    }
}
