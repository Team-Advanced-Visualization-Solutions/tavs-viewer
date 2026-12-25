//! Filesystem helpers (natural sort, directory scanning), display math and a
//! polling directory watcher. Pure functions are unit-tested.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::Vec2;

/// File extensions the viewer decodes.
pub const SUPPORTED_EXTS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// Interval between directory re-scans by [`DirWatcher`].
const WATCH_INTERVAL: Duration = Duration::from_secs(2);

/// True when `path` has a supported image extension (case-insensitive).
pub fn is_supported_ext(path: &Path) -> bool {
    path.extension()
        .map(|e| {
            SUPPORTED_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str())
        })
        .unwrap_or(false)
}

/// Natural ("human") comparison: digit runs are compared numerically, so
/// `img2.png` sorts before `img10.png`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut az = a.chars().peekable();
    let mut bz = b.chars().peekable();
    loop {
        match (az.peek().copied(), bz.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let mut na = String::new();
                    while let Some(&c) = az.peek() {
                        if c.is_ascii_digit() {
                            na.push(c);
                            az.next();
                        } else {
                            break;
                        }
                    }
                    let mut nb = String::new();
                    while let Some(&c) = bz.peek() {
                        if c.is_ascii_digit() {
                            nb.push(c);
                            bz.next();
                        } else {
                            break;
                        }
                    }
                    // Compare by significance: strip leading zeros, then by
                    // length (numeric magnitude), then lexicographically.
                    let ta = na.trim_start_matches('0');
                    let tb = nb.trim_start_matches('0');
                    let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    let ord = ca.cmp(&cb);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    az.next();
                    bz.next();
                }
            }
        }
    }
}

/// Sorted listing of supported image files in `dir` (empty on any error).
/// Directories are skipped, so a folder named `*.png` is not listed.
pub fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_supported_ext(p))
            .collect(),
        Err(_) => Vec::new(),
    };
    out.sort_by(|a, b| {
        natural_cmp(
            &a.file_name().unwrap_or_default().to_string_lossy(),
            &b.file_name().unwrap_or_default().to_string_lossy(),
        )
    });
    out
}

/// Resolve the start path (CLI argument or current directory) into the image
/// listing, the selected index and an optional human-readable note (missing
/// or unsupported path) instead of an empty silent window.
pub fn resolve_start(arg: Option<PathBuf>) -> (Vec<PathBuf>, usize, Option<String>) {
    let path = arg.unwrap_or_else(|| PathBuf::from("."));
    match fs::metadata(&path) {
        Ok(m) if m.is_dir() => (scan_dir(&path), 0, None),
        Ok(_) => {
            if !is_supported_ext(&path) {
                return (
                    Vec::new(),
                    0,
                    Some(format!(
                        "Файл не является изображением (png/jpg/jpeg/webp): {}",
                        path.display()
                    )),
                );
            }
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            let images = scan_dir(&dir);
            let index = images.iter().position(|p| p == &path).unwrap_or(0);
            (images, index, None)
        }
        Err(e) => (
            Vec::new(),
            0,
            Some(format!("Путь недоступен: {} ({e})", path.display())),
        ),
    }
}

/// Fit scale: a large image fits the available area, a small image stays at
/// exactly 1:1 — never upscaled (no blurry interpolation).
pub fn fit_scale(img_w: f32, img_h: f32, avail: Vec2) -> f32 {
    if img_w <= 0.0 || img_h <= 0.0 {
        return 1.0;
    }
    (avail.x / img_w).min(avail.y / img_h).min(1.0)
}

/// New pan offset such that the image point under `cursor` stays under the
/// cursor when the scale changes from `old_scale` to `new_scale` (both must
/// be positive). `center` is the undisturbed rect center.
pub fn zoom_pan_around(cursor: Vec2, center: Vec2, old_scale: f32, new_scale: f32) -> Vec2 {
    let p = (cursor - center) / old_scale;
    cursor - p * new_scale - center
}

/// Human-readable file size ("1.5 MB").
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut b = bytes as f64;
    let mut u = 0;
    while b >= 1024.0 && u < UNITS.len() - 1 {
        b /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{b:.1} {}", UNITS[u])
    }
}

/// Polling directory watcher: re-scans the watched directory on an interval
/// and reports changed listings. Handles files appearing/disappearing while
/// viewing (e.g. new generations saved into the folder) without extra deps.
///
/// A plain poll (no inotify) keeps the dependency list unchanged and costs
/// one `read_dir` per interval — negligible for a viewer.
pub struct DirWatcher {
    dir: Arc<Mutex<Option<PathBuf>>>,
    /// Changed listings; the UI drains it every frame.
    pub rx: mpsc::Receiver<Vec<PathBuf>>,
}

impl DirWatcher {
    /// Spawn the watcher thread. It exits when the UI drops the receiver.
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        let dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let wdir = Arc::clone(&dir);
        std::thread::spawn(move || {
            let mut last: Option<Vec<PathBuf>> = None;
            loop {
                std::thread::sleep(WATCH_INTERVAL);
                // Poison-safe: a panicked scan must not kill the watcher.
                let dir = wdir.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let Some(dir) = dir else {
                    continue;
                };
                let entries = scan_dir(&dir);
                if last.as_ref() == Some(&entries) {
                    continue;
                }
                last = Some(entries.clone());
                // UI gone → stop.
                if tx.send(entries).is_err() {
                    return;
                }
            }
        });
        Self { dir, rx }
    }

    /// Watch `dir` (None = stop watching).
    pub fn set_dir(&self, dir: Option<PathBuf>) {
        *self.dir.lock().unwrap_or_else(|e| e.into_inner()) = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_cmp_orders_digit_runs_numerically() {
        assert_eq!(natural_cmp("img2.png", "img10.png"), Ordering::Less);
        assert_eq!(natural_cmp("img10.png", "img2.png"), Ordering::Greater);
        assert_eq!(natural_cmp("007", "7"), Ordering::Equal);
        assert_eq!(natural_cmp("a", "ab"), Ordering::Less);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
        assert_eq!(natural_cmp("a", "a"), Ordering::Equal);
        assert_eq!(natural_cmp("cat2", "cat10"), Ordering::Less);
    }

    #[test]
    fn supported_extensions_are_case_insensitive() {
        assert!(is_supported_ext(Path::new("A.PNG")));
        assert!(is_supported_ext(Path::new("photo.Jpg")));
        assert!(is_supported_ext(Path::new("x.jpeg")));
        assert!(is_supported_ext(Path::new("x.webp")));
        assert!(!is_supported_ext(Path::new("notes.txt")));
        assert!(!is_supported_ext(Path::new("noext")));
    }

    #[test]
    fn human_size_formats_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn fit_scale_never_upscales() {
        // Small image in a big window: exactly 1:1.
        assert_eq!(fit_scale(100.0, 100.0, Vec2::new(800.0, 600.0)), 1.0);
        // Big image: fits, limited by the tighter axis.
        let s = fit_scale(4000.0, 3000.0, Vec2::new(800.0, 600.0));
        assert!((s - 0.2).abs() < 1e-6);
        // Wide image limited by width.
        let s = fit_scale(2000.0, 100.0, Vec2::new(800.0, 600.0));
        assert!((s - 0.4).abs() < 1e-6);
    }

    #[test]
    fn zoom_pan_keeps_cursor_point_fixed() {
        let center = Vec2::new(400.0, 200.0);
        let cursor = Vec2::new(500.0, 300.0);
        let pan = zoom_pan_around(cursor, center, 1.0, 2.0);
        // The image point under the cursor must not move.
        let p_before = (cursor - center) / 1.0;
        let p_after = (cursor - center - pan) / 2.0;
        assert!((p_before - p_after).length() < 1e-4);
    }

    #[test]
    fn scan_dir_sorts_naturally_and_filters() {
        let dir = std::env::temp_dir().join("tavs_viewer_scan_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("img10.png"), b"x").unwrap();
        fs::write(dir.join("img2.png"), b"x").unwrap();
        fs::write(dir.join("notes.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("sub.png")).unwrap();
        let out = scan_dir(&dir);
        let names: Vec<String> = out
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["img2.png", "img10.png"]);
        let _ = fs::remove_dir_all(&dir);
    }
}