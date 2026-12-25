//! Background image decoding: one persistent worker thread (no thread churn
//! per navigation), generation-based cancellation, and a decoded-image cache
//! with shared pixel buffers so texture re-filtering never re-decodes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

use eframe::egui;
use image::Limits;

/// Hard decode limits: images above this are rejected instead of allocated.
/// 16384 px covers every realistic generated image; 512 MB caps decoder RAM.
const MAX_TEX_DIM: u32 = 16384;
const MAX_ALLOC: u64 = 512 * 1024 * 1024;

/// Scale above which texels are drawn with nearest-neighbour filtering.
const NEAREST_ABOVE: f32 = 2.0;

/// Texture filtering for a given display scale:
/// - scale > 200%: Nearest (crisp pixels, no interpolation blur);
/// - scale < 100%: Linear with mipmaps (smooth downscale, no stair steps);
/// - otherwise: plain Linear.
pub fn texture_options_for(scale: f32) -> egui::TextureOptions {
    if scale > NEAREST_ABOVE {
        egui::TextureOptions::NEAREST
    } else if scale < 1.0 {
        egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))
    } else {
        egui::TextureOptions::LINEAR
    }
}

/// Decoded image ready to render. `pixels` is shared (Arc) so the UI can
/// re-upload the texture with a different filter without re-decoding, and
/// clones of the entry are cheap.
pub struct CachedImage {
    pub texture: egui::TextureHandle,
    pub pixels: Arc<egui::ColorImage>,
    pub width: u32,
    pub height: u32,
    /// Filtering currently applied to `texture` (for threshold switches).
    pub options: egui::TextureOptions,
}

/// A decode request: preload `paths` for the given generation.
struct PreloadTask {
    generation: u64,
    paths: Vec<PathBuf>,
}

/// A finished decode of one image.
pub struct PreloadMsg {
    pub generation: u64,
    pub path: PathBuf,
    pub result: Result<Arc<egui::ColorImage>, String>,
}

/// One persistent worker thread. Stale generations are skipped between
/// images, so fast paging never burns CPU on images the user already
/// scrolled past — and no thread is spawned per navigation.
pub struct DecodeWorker {
    /// Current generation; the worker mirrors it and abandons stale work.
    current_gen: Arc<AtomicU64>,
    task_tx: mpsc::Sender<PreloadTask>,
    /// Finished decodes for the UI to drain into the cache.
    pub msg_rx: mpsc::Receiver<PreloadMsg>,
}

impl DecodeWorker {
    /// Spawn the worker. It exits when the UI drops the sender (shutdown).
    pub fn spawn() -> Self {
        let (task_tx, task_rx) = mpsc::channel::<PreloadTask>();
        let (msg_tx, msg_rx) = mpsc::channel::<PreloadMsg>();
        let current_gen = Arc::new(AtomicU64::new(0));
        let w_gen = Arc::clone(&current_gen);
        std::thread::spawn(move || {
            while let Ok(task) = task_rx.recv() {
                // Skip whole stale requests (user paged away).
                if task.generation != w_gen.load(Ordering::Relaxed) {
                    continue;
                }
                for p in task.paths {
                    // Abandon a stale request mid-list.
                    if task.generation != w_gen.load(Ordering::Relaxed) {
                        break;
                    }
                    let result = load_color_image(&p);
                    // UI gone → stop.
                    if msg_tx
                        .send(PreloadMsg {
                            generation: task.generation,
                            path: p,
                            result,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
        Self {
            current_gen,
            task_tx,
            msg_rx,
        }
    }

    /// Mark the given generation as current: older in-flight work is abandoned
    /// at the next image boundary (at most one image is finished wastefully).
    pub fn set_gen(&self, generation: u64) {
        self.current_gen.store(generation, Ordering::Relaxed);
    }

    /// Queue a preload request. Sending fails only after UI shutdown.
    pub fn request(&self, generation: u64, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let _ = self.task_tx.send(PreloadTask { generation, paths });
    }
}

/// Decode a file into a shared pixel buffer. `Limits` reject oversized images
/// and bound decoder allocations (corrupt or hostile files).
pub fn load_color_image(path: &Path) -> Result<Arc<egui::ColorImage>, String> {
    let mut reader = image::ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    // `Limits` is #[non_exhaustive]: build from the default and set fields.
    let mut lim = Limits::default();
    lim.max_image_width = Some(MAX_TEX_DIM);
    lim.max_image_height = Some(MAX_TEX_DIM);
    lim.max_alloc = Some(MAX_ALLOC);
    reader.limits(lim);
    let img = reader.decode().map_err(|e| e.to_string())?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let pixels: Vec<egui::Color32> = rgba
        .pixels()
        .map(|p| egui::Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
        .collect();
    Ok(Arc::new(egui::ColorImage {
        size: [w as usize, h as usize],
        pixels,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_options_switch_at_thresholds() {
        // >200%: nearest (crisp pixels).
        assert_eq!(
            texture_options_for(2.5).magnification,
            egui::TextureFilter::Nearest
        );
        // <100%: linear + mipmaps (smooth downscale).
        let o = texture_options_for(0.5);
        assert_eq!(o.magnification, egui::TextureFilter::Linear);
        assert_eq!(o.minification, egui::TextureFilter::Linear);
        assert!(o.mipmap_mode.is_some());
        // 100..200%: plain linear, no mipmaps.
        let o = texture_options_for(1.0);
        assert!(o.mipmap_mode.is_none());
        assert_eq!(o.magnification, egui::TextureFilter::Linear);
    }

    #[test]
    fn load_color_image_decodes_a_real_png() {
        let mut rgba = image::RgbaImage::new(3, 2);
        for (x, px) in rgba.pixels_mut().enumerate() {
            *px = image::Rgba([x as u8, 0, 0, 255]);
        }
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        let dir = std::env::temp_dir().join("tavs_viewer_decode_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.png");
        std::fs::write(&path, &buf).unwrap();
        let ci = load_color_image(&path).unwrap();
        assert_eq!(ci.size, [3, 2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_color_image_rejects_missing_files() {
        assert!(load_color_image(Path::new("/nonexistent/tavs.png")).is_err());
    }
}
