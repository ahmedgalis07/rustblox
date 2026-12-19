//! Disk-backed image loader for Roblox CDN images (game thumbnails, icons, avatars).
//!
//! Roblox CDN URLs (`*.rbxcdn.com`) are content-addressed: the hash in the path changes
//! whenever the picture changes. That makes them safe to keep on disk forever, so a
//! thumbnail is only ever downloaded once and shows instantly on every later launch.
//!
//! Loads run on a small worker pool with two queues: images that are on screen right
//! now go first, prefetches for cards further down the page fill in behind them.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use eframe::egui::{
    self,
    load::{Bytes, BytesLoadResult, BytesLoader, BytesPoll, LoadError},
};

const WORKERS: usize = 6;
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Prune the disk cache back to `PRUNE_TARGET` once it grows past `PRUNE_ABOVE`.
const PRUNE_ABOVE: u64 = 100 * 1024 * 1024;
const PRUNE_TARGET: u64 = 80 * 1024 * 1024;
/// Images not shown for this long are deleted, whatever the folder size.
const MAX_UNUSED: Duration = Duration::from_secs(14 * 24 * 60 * 60);

#[derive(Clone)]
enum Entry {
    /// Waiting in a queue. `low` is true while it sits in the prefetch queue.
    Queued { low: bool },
    /// Being fetched. `shown` is set once it is on screen, so its arrival repaints.
    Loading { shown: bool },
    Ready(Arc<[u8]>),
    Failed(String),
}

#[derive(Default)]
struct Queues {
    /// On-screen loads. Newest first, so whatever was scrolled to last wins.
    high: Vec<String>,
    /// Prefetches, oldest first (same order as the cards on the page).
    low: VecDeque<String>,
}

struct Shared {
    dir: PathBuf,
    cache: Mutex<HashMap<String, Entry>>,
    queues: Mutex<Queues>,
    wake: Condvar,
    ctx: OnceLock<egui::Context>,
}

pub struct DiskCacheLoader {
    shared: Arc<Shared>,
}

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();

impl DiskCacheLoader {
    pub const ID: &'static str = egui::generate_loader_id!(DiskCacheLoader);
}

/// Register the loader on `ctx`. Call after `egui_extras::install_image_loaders` so it
/// is tried before the plain HTTP loader.
pub fn install(ctx: &egui::Context, data_dir: &Path) {
    let shared = SHARED
        .get_or_init(|| {
            let dir = data_dir.join("image_cache");
            let _ = fs::create_dir_all(&dir);
            let shared = Arc::new(Shared {
                dir,
                cache: Mutex::new(HashMap::new()),
                queues: Mutex::new(Queues::default()),
                wake: Condvar::new(),
                ctx: OnceLock::new(),
            });
            for i in 0..WORKERS {
                let s = Arc::clone(&shared);
                let _ = thread::Builder::new()
                    .name(format!("img-cache-{i}"))
                    .spawn(move || worker(s));
            }
            let s = Arc::clone(&shared);
            let _ = thread::Builder::new()
                .name("img-cache-prune".into())
                .spawn(move || {
                    // Let startup traffic go first.
                    thread::sleep(Duration::from_secs(20));
                    prune(&s.dir);
                });
            shared
        })
        .clone();
    let _ = shared.ctx.set(ctx.clone());
    ctx.add_bytes_loader(Arc::new(DiskCacheLoader { shared }));
}

/// Download these images to the disk cache in the background, behind on-screen loads.
/// Already cached or queued URLs are skipped.
pub fn prefetch<'a>(urls: impl IntoIterator<Item = &'a String>) {
    let Some(shared) = SHARED.get() else { return };
    let mut added = false;
    {
        let mut cache = shared.cache.lock().unwrap();
        let mut queues = shared.queues.lock().unwrap();
        for url in urls {
            if !is_cacheable(url) || cache.contains_key(url.as_str()) {
                continue;
            }
            cache.insert(url.clone(), Entry::Queued { low: true });
            queues.low.push_back(url.clone());
            added = true;
        }
    }
    if added {
        shared.wake.notify_all();
    }
}

fn is_cacheable(uri: &str) -> bool {
    let Some(rest) = uri.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    host == "rbxcdn.com" || host.ends_with(".rbxcdn.com")
}

impl BytesLoader for DiskCacheLoader {
    fn id(&self) -> &str {
        Self::ID
    }

    fn load(&self, _ctx: &egui::Context, uri: &str) -> BytesLoadResult {
        if !is_cacheable(uri) {
            return Err(LoadError::NotSupported);
        }
        let shared = &self.shared;
        let mut cache = shared.cache.lock().unwrap();
        match cache.get(uri).cloned() {
            Some(Entry::Ready(bytes)) => Ok(BytesPoll::Ready {
                size: None,
                mime: sniff_mime(&bytes),
                bytes: Bytes::Shared(bytes),
            }),
            Some(Entry::Failed(err)) => Err(LoadError::Loading(err)),
            Some(Entry::Loading { shown: false }) => {
                cache.insert(uri.to_owned(), Entry::Loading { shown: true });
                Ok(BytesPoll::Pending { size: None })
            }
            Some(Entry::Loading { shown: true }) | Some(Entry::Queued { low: false }) => {
                Ok(BytesPoll::Pending { size: None })
            }
            Some(Entry::Queued { low: true }) => {
                // It just came on screen: move it from the prefetch queue to the front.
                cache.insert(uri.to_owned(), Entry::Queued { low: false });
                drop(cache);
                let mut queues = shared.queues.lock().unwrap();
                if let Some(pos) = queues.low.iter().position(|u| u == uri) {
                    queues.low.remove(pos);
                }
                queues.high.push(uri.to_owned());
                drop(queues);
                shared.wake.notify_one();
                Ok(BytesPoll::Pending { size: None })
            }
            None => {
                cache.insert(uri.to_owned(), Entry::Queued { low: false });
                drop(cache);
                shared.queues.lock().unwrap().high.push(uri.to_owned());
                shared.wake.notify_one();
                Ok(BytesPoll::Pending { size: None })
            }
        }
    }

    fn forget(&self, uri: &str) {
        // A queued job whose entry is gone is simply skipped by the worker.
        self.shared.cache.lock().unwrap().remove(uri);
    }

    fn forget_all(&self) {
        self.shared.cache.lock().unwrap().clear();
        let mut q = self.shared.queues.lock().unwrap();
        q.high.clear();
        q.low.clear();
    }

    fn byte_size(&self) -> usize {
        self.shared
            .cache
            .lock()
            .unwrap()
            .values()
            .map(|e| match e {
                Entry::Ready(b) => b.len(),
                Entry::Failed(s) => s.len(),
                _ => 0,
            })
            .sum()
    }

    fn has_pending(&self) -> bool {
        self.shared
            .cache
            .lock()
            .unwrap()
            .values()
            .any(|e| matches!(e, Entry::Queued { low: false } | Entry::Loading { shown: true }))
    }
}

fn worker(shared: Arc<Shared>) {
    loop {
        let uri = {
            let mut q = shared.queues.lock().unwrap();
            loop {
                if let Some(u) = q.high.pop() {
                    break u;
                }
                if let Some(u) = q.low.pop_front() {
                    break u;
                }
                q = shared.wake.wait(q).unwrap();
            }
        };

        // Claim the job; skip it if it was forgotten or another worker has it.
        {
            let mut cache = shared.cache.lock().unwrap();
            match cache.get(&uri) {
                Some(Entry::Queued { low }) => {
                    let shown = !*low;
                    cache.insert(uri.clone(), Entry::Loading { shown });
                }
                _ => continue,
            }
        }

        let result = load_or_download(&shared.dir, &uri);
        let mut cache = shared.cache.lock().unwrap();
        // Only publish if nobody called forget() while we were working.
        if let Some(&Entry::Loading { shown }) = cache.get(&uri) {
            cache.insert(
                uri,
                match result {
                    Ok(b) => Entry::Ready(b),
                    Err(e) => Entry::Failed(e),
                },
            );
            drop(cache);
            // Prefetches nobody is looking at yet finish silently: no idle repaints.
            if shown && let Some(ctx) = shared.ctx.get() {
                ctx.request_repaint();
            }
        }
    }
}

fn load_or_download(dir: &Path, uri: &str) -> Result<Arc<[u8]>, String> {
    let path = dir.join(cache_file_name(uri));
    if let Ok(bytes) = fs::read(&path) {
        if !bytes.is_empty() && sniff_mime(&bytes).is_some() {
            // Mark it as used, so pruning only drops images that haven't been seen lately.
            if let Ok(f) = fs::File::options().write(true).open(&path) {
                let _ = f.set_modified(SystemTime::now());
            }
            return Ok(bytes.into());
        }
        let _ = fs::remove_file(&path);
    }

    let resp = crate::api::agent()
        .get(uri)
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| format!("Failed to load image: {e}"))?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(MAX_IMAGE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read image: {e}"))?;
    if sniff_mime(&bytes).is_none() {
        return Err("Not an image".to_string());
    }

    // Write to a temp file then rename, so a crash never leaves half an image behind.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if fs::write(&tmp, &bytes).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(bytes.into())
}

fn sniff_mime(b: &[u8]) -> Option<String> {
    let m = if b.starts_with(b"\x89PNG") {
        "image/png"
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        "image/webp"
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if b.starts_with(b"GIF8") {
        "image/gif"
    } else {
        return None;
    };
    Some(m.to_string())
}

/// Stable file name for a URL (two independent FNV-1a hashes, 128 bits).
fn cache_file_name(uri: &str) -> String {
    let mut a: u64 = 0xcbf2_9ce4_8422_2325;
    let mut b: u64 = 0x6c62_272e_07bb_0142;
    for &byte in uri.as_bytes() {
        a = (a ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3);
        b = (b ^ byte as u64).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(5);
    }
    format!("{a:016x}{b:016x}.img")
}

fn prune(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file().then(|| {
                let t = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                (t, meta.len(), e.path())
            })
        })
        .collect();
    let now = SystemTime::now();
    files.retain(|(t, _, path)| {
        let unused = now.duration_since(*t).unwrap_or_default() > MAX_UNUSED;
        !(unused && fs::remove_file(path).is_ok())
    });
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    if total <= PRUNE_ABOVE {
        return;
    }
    files.sort_by_key(|f| f.0);
    for (_, len, path) in files {
        if total <= PRUNE_TARGET {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

const THUMB_URLS_FILE: &str = "thumb_urls.json";
/// Keep the saved map bounded; past this, the oldest-inserted ids are not worth keeping.
const MAX_SAVED_THUMBS: usize = 4000;

/// Game thumbnail URLs from the last session, so cards can draw from the disk cache
/// before the thumbnails API has even answered.
pub fn load_thumb_urls(data_dir: &Path) -> (HashMap<u64, String>, HashMap<u64, String>) {
    let parse = |v: &serde_json::Value| -> HashMap<u64, String> {
        v.as_object()
            .into_iter()
            .flatten()
            .filter_map(|(k, v)| Some((k.parse().ok()?, v.as_str()?.to_string())))
            .filter(|(_, u): &(u64, String)| is_cacheable(u))
            .collect()
    };
    let Ok(text) = fs::read_to_string(data_dir.join(THUMB_URLS_FILE)) else {
        return Default::default();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Default::default();
    };
    (parse(&v["wide"]), parse(&v["icon"]))
}

/// Save the URL maps in the background (atomic write, one writer at a time).
pub fn save_thumb_urls(data_dir: &Path, wide: &HashMap<u64, String>, icon: &HashMap<u64, String>) {
    let to_obj = |m: &HashMap<u64, String>| -> serde_json::Map<String, serde_json::Value> {
        m.iter()
            .take(MAX_SAVED_THUMBS)
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.clone())))
            .collect()
    };
    let body = serde_json::json!({ "wide": to_obj(wide), "icon": to_obj(icon) }).to_string();
    let path = data_dir.join(THUMB_URLS_FILE);
    thread::spawn(move || {
        static WRITE: Mutex<()> = Mutex::new(());
        let _guard = WRITE.lock();
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, body).is_ok() && fs::rename(&tmp, &path).is_err() {
            let _ = fs::remove_file(&tmp);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_roblox_cdn_is_cached() {
        assert!(is_cacheable("https://tr.rbxcdn.com/180DAY-abc/480/270/Image/Webp/noFilter"));
        assert!(is_cacheable("https://t3.rbxcdn.com/abc"));
        assert!(!is_cacheable("http://tr.rbxcdn.com/abc"));
        assert!(!is_cacheable("https://evilrbxcdn.com/abc"));
        assert!(!is_cacheable("https://thumbnails.roblox.com/v1/x"));
        assert!(!is_cacheable("file://C:/a.png"));
    }

    #[test]
    fn file_names_are_stable_and_distinct() {
        let a = cache_file_name("https://tr.rbxcdn.com/a");
        assert_eq!(a, cache_file_name("https://tr.rbxcdn.com/a"));
        assert_ne!(a, cache_file_name("https://tr.rbxcdn.com/b"));
        assert_eq!(a.len(), 36);
    }

    #[test]
    fn sniffs_image_formats() {
        assert_eq!(sniff_mime(b"\x89PNG\r\n").as_deref(), Some("image/png"));
        assert_eq!(sniff_mime(b"RIFF\0\0\0\0WEBPVP8 ").as_deref(), Some("image/webp"));
        assert_eq!(sniff_mime(b"<html>"), None);
    }

    #[test]
    fn prune_drops_unused_images() {
        let dir = std::env::temp_dir().join(format!("rbx-prune-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let old = dir.join("old.img");
        let fresh = dir.join("fresh.img");
        fs::write(&old, b"x").unwrap();
        fs::write(&fresh, b"x").unwrap();
        let month_ago = SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60);
        fs::File::options().write(true).open(&old).unwrap().set_modified(month_ago).unwrap();
        prune(&dir);
        assert!(!old.exists());
        assert!(fresh.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thumb_urls_round_trip() {
        let dir = std::env::temp_dir().join(format!("rbx-thumbs-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let wide = HashMap::from([(1u64, "https://tr.rbxcdn.com/w1".to_string())]);
        let icon = HashMap::from([
            (2u64, "https://tr.rbxcdn.com/i2".to_string()),
            (3u64, "https://example.com/not-cdn".to_string()),
        ]);
        save_thumb_urls(&dir, &wide, &icon);
        let mut loaded = Default::default();
        for _ in 0..50 {
            thread::sleep(Duration::from_millis(20));
            loaded = load_thumb_urls(&dir);
            if !loaded.0.is_empty() {
                break;
            }
        }
        assert_eq!(loaded.0, wide);
        assert_eq!(loaded.1.len(), 1);
        assert_eq!(loaded.1.get(&2).map(String::as_str), Some("https://tr.rbxcdn.com/i2"));
        let _ = fs::remove_dir_all(&dir);
    }
}
