use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use clap::Parser;
use eframe::egui;
use egui::{Align2, Color32, Rect, Vec2, ViewportCommand};

const SUPPORTED_EXTS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];
const PRELOAD_BEFORE: usize = 2;
const PRELOAD_AFTER: usize = 3;

#[derive(Parser)]
#[command(name = "tavs-viewer", about = "Быстрый просмотрщик изображений (egui/glow)")]
struct Cli {
    /// Файл изображения или каталог для просмотра
    path: Option<PathBuf>,

    /// Print PNG text-chunk metadata and exit (diagnostic mode)
    #[arg(long)]
    meta: bool,
}

/// Decoded image ready to render.
struct CachedImage {
    texture: egui::TextureHandle,
    width: u32,
    height: u32,
}

#[derive(Clone)]
struct PngInfo {
    width: u32,
    height: u32,
    text: Vec<(String, String)>,
}

/// Message from a background preload worker.
struct PreloadMsg {
    gen: u64,
    path: PathBuf,
    result: Result<egui::ColorImage, String>,
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Normal,
    ConfirmHardDelete,
}

struct ViewerApp {
    images: Vec<PathBuf>,
    index: usize,
    cache: HashMap<PathBuf, CachedImage>,
    png_info: HashMap<PathBuf, PngInfo>,
    rx: mpsc::Receiver<PreloadMsg>,
    tx: mpsc::Sender<PreloadMsg>,
    gen: u64,
    zoom: Option<f32>, // None = "fit to window"
    pan: Vec2,
    show_info: bool,
    mode: Mode,
    fullscreen: bool,
    status: String,
}

fn main() {
    let cli = Cli::parse();

    // Diagnostic mode: dump PNG metadata without opening a window.
    if cli.meta {
        if let Some(path) = &cli.path {
            match parse_png(path) {
                Ok(info) => {
                    println!("{}x{}", info.width, info.height);
                    for (k, v) in &info.text {
                        println!("[{k}] {v}");
                    }
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        std::process::exit(0);
    }

    let native_options = eframe::NativeOptions::default();
    let res = eframe::run_native(
        "tavs-viewer",
        native_options,
        Box::new(move |cc| {
            // Semi-transparent window fill for the metadata overlay.
            let mut visuals = cc.egui_ctx.style().visuals.clone();
            visuals.window_fill = Color32::from_rgba_premultiplied(18, 20, 26, 235);
            cc.egui_ctx.set_visuals(visuals);
            Ok(Box::new(ViewerApp::new(cc, cli)))
        }),
    );
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

impl ViewerApp {
    fn new(_cc: &eframe::CreationContext, cli: Cli) -> Self {
        let (images, index) = resolve_start(&cli.path);
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            images,
            index,
            cache: HashMap::new(),
            png_info: HashMap::new(),
            rx,
            tx,
            gen: 0,
            zoom: None,
            pan: Vec2::ZERO,
            show_info: false,
            mode: Mode::Normal,
            fullscreen: false,
            status: String::new(),
        };
        app.request_preload();
        app
    }

    fn current(&self) -> Option<&Path> {
        self.images.get(self.index).map(|p| p.as_path())
    }

    /// Natural ("human") comparison: digit runs are compared numerically.
    fn natural_cmp(a: &str, b: &str) -> Ordering {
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

    fn goto(&mut self, index: usize) {
        if index >= self.images.len() || index == self.index {
            return;
        }
        self.index = index;
        self.reset_view();
        self.evict_cache();
        self.request_preload();
    }

    fn reset_view(&mut self) {
        self.zoom = None;
        self.pan = Vec2::ZERO;
    }

    /// Ask the worker to decode the window [index-2 .. index+3] (includes current).
    fn request_preload(&mut self) {
        self.gen += 1;
        let gen = self.gen;
        let last = self.images.len().saturating_sub(1);
        let from = self.index.saturating_sub(PRELOAD_BEFORE);
        let to = (self.index + PRELOAD_AFTER).min(last);
        let paths: Vec<PathBuf> = (from..=to)
            .filter_map(|i| self.images.get(i).cloned())
            .collect();
        if paths.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            for p in paths {
                let result = load_color_image(&p);
                let _ = tx.send(PreloadMsg { gen, path: p, result });
            }
        });
    }

    /// Collect finished preloads of the current generation into the cache.
    fn drain_preloads(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.rx.try_recv() {
            if m.gen != self.gen {
                continue;
            }
            match m.result {
                Ok(ci) => {
                    let (w, h) = (ci.size[0] as u32, ci.size[1] as u32);
                    let texture = ctx.load_texture(
                        m.path.to_string_lossy(),
                        ci,
                        egui::TextureOptions::LINEAR,
                    );
                    self.cache.insert(m.path, CachedImage { texture, width: w, height: h });
                }
                Err(e) => self.status = format!("Ошибка декодирования: {e}"),
            }
        }
    }

    /// Texture for the current image; falls back to a synchronous decode.
    fn ensure_texture(&mut self, ctx: &egui::Context) -> Option<&CachedImage> {
        let path = self.current()?.to_path_buf();
        if !self.cache.contains_key(&path) {
            if let Ok(ci) = load_color_image(&path) {
                let (w, h) = (ci.size[0] as u32, ci.size[1] as u32);
                let texture =
                    ctx.load_texture(path.to_string_lossy().into_owned(), ci, egui::TextureOptions::LINEAR);
                self.cache.insert(path.clone(), CachedImage { texture, width: w, height: h });
            }
        }
        self.cache.get(&path)
    }

    /// Drop cached images outside the visible window to bound memory usage.
    fn evict_cache(&mut self) {
        if self.cache.len() <= 8 {
            return;
        }
        let lo = self.index.saturating_sub(PRELOAD_BEFORE);
        let hi = (self.index + PRELOAD_AFTER + 1).min(self.images.len());
        self.cache.retain(|p, _| {
            self.images[..hi]
                .iter()
                .position(|q| q == p)
                .is_some_and(|i| i >= lo && i < hi)
        });
    }

    fn delete_to_trash(&mut self) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else {
            return;
        };
        match trash::delete(&path) {
            Ok(()) => {
                self.cache.remove(&path);
                self.remove_file(&path, "Перемещено в корзину");
            }
            Err(e) => self.status = format!("Не удалось удалить: {e}"),
        }
    }

    fn hard_delete(&mut self) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else {
            return;
        };
        match fs::remove_file(&path) {
            Ok(()) => {
                self.cache.remove(&path);
                self.remove_file(&path, "Удалено безвозвратно");
            }
            Err(e) => self.status = format!("Не удалось удалить: {e}"),
        }
    }

    fn remove_file(&mut self, path: &Path, msg: &str) {
        if let Some(pos) = self.images.iter().position(|p| p == path) {
            self.images.remove(pos);
            if self.index >= self.images.len() {
                self.index = self.images.len().saturating_sub(1);
            }
            self.reset_view();
            self.request_preload();
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            self.status = format!("{msg}: {name}");
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        ctx.input(|i| {
            if self.mode == Mode::ConfirmHardDelete {
                if i.key_pressed(egui::Key::Escape) {
                    self.mode = Mode::Normal;
                }
                return;
            }
            if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::A) {
                self.goto(self.index.saturating_sub(1));
            }
            if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::D) {
                if self.index + 1 < self.images.len() {
                    self.goto(self.index + 1);
                }
            }
            if i.key_pressed(egui::Key::Num0) {
                self.reset_view();
            }
            if i.key_pressed(egui::Key::F) || i.key_pressed(egui::Key::F11) {
                self.fullscreen = !self.fullscreen;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
            }
            if i.key_pressed(egui::Key::I) || i.key_pressed(egui::Key::Tab) {
                self.show_info = !self.show_info;
            }
            if i.key_pressed(egui::Key::Delete) {
                if i.modifiers.shift {
                    if self.current().is_some() {
                        self.mode = Mode::ConfirmHardDelete;
                    }
                } else {
                    self.delete_to_trash();
                }
            }
            if i.key_pressed(egui::Key::Escape) {
                if self.fullscreen {
                    self.fullscreen = false;
                    ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
                } else {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        });
    }

    fn png_info_for(&mut self, path: &Path) -> Option<PngInfo> {
        if !self.png_info.contains_key(path) {
            match parse_png(path) {
                Ok(info) => {
                    self.png_info.insert(path.to_path_buf(), info.clone());
                }
                Err(e) => {
                    self.status = format!("PNG-метаданные: {e}");
                    return None;
                }
            }
        }
        self.png_info.get(path).cloned()
    }

    fn show_info_panel(&mut self, ctx: &egui::Context) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else {
            return;
        };
        let disk_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_uppercase())
            .unwrap_or_else(|| "—".into());
        let png = if ext == "PNG" { self.png_info_for(&path) } else { None };
        let (w, h) = match self.cache.get(&path) {
            Some(c) => (c.width, c.height),
            None => (0, 0),
        };
        let (pw, ph) = png.as_ref().map(|p| (p.width, p.height)).unwrap_or((0, 0));
        let (dw, dh) = if w > 0 { (w, h) } else { (pw, ph) };

        egui::Window::new("Свойства файла")
            .anchor(Align2::RIGHT_TOP, Vec2::new(-12.0, 44.0))
            .resizable(true)
            .default_width(420.0)
            .show(ctx, |ui| {
                egui::Grid::new("props").show(ui, |ui| {
                    ui.strong("Файл");
                    ui.label(
                        path.file_name()
                            .unwrap_or_default()
                            .to_string_lossy(),
                    );
                    ui.end_row();
                    ui.strong("Каталог");
                    ui.label(
                        path.parent()
                            .unwrap_or_else(|| Path::new("."))
                            .to_string_lossy(),
                    );
                    ui.end_row();
                    ui.strong("Разрешение");
                    if dw > 0 {
                        ui.label(format!("{dw} × {dh} px"));
                    } else {
                        ui.label("—");
                    }
                    ui.end_row();
                    ui.strong("Размер на диске");
                    ui.label(human_size(disk_size));
                    ui.end_row();
                    ui.strong("Формат");
                    ui.label(ext);
                    ui.end_row();
                });

                if let Some(info) = &png {
                    if let Some(prompt) = prompt_text(info) {
                        ui.separator();
                        ui.strong("Промпт / параметры");
                        egui::ScrollArea::vertical()
                            .max_height(220.0)
                            .show(ui, |ui| {
                                ui.add_space(2.0);
                                ui.label(&prompt);
                            });
                        if ui.button("Копировать промпт").clicked() {
                            ui.ctx().copy_text(prompt);
                            self.status = "Промпт скопирован в буфер обмена".to_string();
                        }
                    }
                    if !info.text.is_empty() {
                        ui.separator();
                        ui.strong("Текстовые чанки PNG");
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .show(ui, |ui| {
                                for (k, v) in &info.text {
                                    ui.add_space(2.0);
                                    ui.strong(k);
                                    ui.add_space(2.0);
                                    ui.label(v);
                                }
                            });
                    }
                }
            });
    }

    fn show_hard_delete_confirm(&mut self, ctx: &egui::Context) {
        let Some(path) = self.current().map(|p| p.to_path_buf()) else {
            return;
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        egui::Window::new("Безвозвратное удаление")
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!("Удалить «{name}» навсегда?"));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let del = ui.add(
                        egui::Button::new("Удалить навсегда")
                            .fill(Color32::from_rgb(170, 40, 40)),
                    );
                    if del.clicked() {
                        self.hard_delete();
                        self.mode = Mode::Normal;
                    }
                    if ui.button("Отмена").clicked() {
                        self.mode = Mode::Normal;
                    }
                });
            });
    }
}

impl eframe::App for ViewerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_input(ctx);
        self.drain_preloads(ctx);

        // Top bar: counter, file name, status.
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if !self.images.is_empty() {
                    ui.strong(format!("{}/{}", self.index + 1, self.images.len()));
                    ui.separator();
                    if let Some(p) = self.current() {
                        ui.monospace(
                            p.file_name().unwrap_or_default().to_string_lossy().as_ref(),
                        );
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !self.status.is_empty() {
                        ui.colored_label(egui::Color32::LIGHT_GRAY, &self.status);
                    }
                });
            });
        });

        // Main image area.
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::BLACK))
            .show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                let (response, painter) =
                    ui.allocate_painter(rect.size(), egui::Sense::drag());

                if self.images.is_empty() {
                    ui.vertical_centered_justified(|ui| {
                        ui.add_space(rect.height() / 2.0 - 40.0);
                        ui.colored_label(
                            Color32::GRAY,
                            "В каталоге нет поддерживаемых изображений (png/jpg/jpeg/webp)",
                        );
                        ui.label("Escape — выход");
                    });
                    return;
                }

                // Copy out what we need so `self` can be mutated below.
                let (texture_id, img_w, img_h) = match self.ensure_texture(ctx) {
                    Some(c) => (c.texture.id(), c.width as f32, c.height as f32),
                    None => {
                        ui.vertical_centered_justified(|ui| {
                            ui.add_space(rect.height() / 2.0 - 20.0);
                            ui.spinner();
                            ui.label("Не удалось загрузить изображение");
                        });
                        return;
                    }
                };
                if img_w <= 0.0 || img_h <= 0.0 {
                    return;
                }
                let fit = (rect.width() / img_w).min(rect.height() / img_h);
                let scale = self.zoom.unwrap_or(fit);

                // Wheel zoom anchored at the cursor position.
                let scroll = ui.input(|i| i.raw_scroll_delta.y);
                if scroll != 0.0 {
                    let cursor = ui.input(|i| {
                        i.pointer.interact_pos().or(i.pointer.latest_pos())
                    });
                    if let Some(cur) = cursor {
                        if rect.contains(cur) {
                            let factor = if scroll > 0.0 { 1.1 } else { 1.0 / 1.1 };
                            let new_scale = (scale * factor).clamp(0.005, 64.0);
                            let center = rect.center() + self.pan;
                            let p = (cur - center) / scale;
                            self.pan = cur - p * new_scale - rect.center();
                            self.zoom = Some(new_scale);
                        }
                    }
                }

                // Double click — reset to fit.
                if response.double_clicked() {
                    self.reset_view();
                }
                // Drag — pan.
                if response.dragged() {
                    self.pan += response.drag_delta();
                }

                let size = Vec2::new(img_w * scale, img_h * scale);
                let draw_rect =
                    Rect::from_center_size(rect.center() + self.pan, size);
                painter.image(
                    texture_id,
                    draw_rect,
                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            });

        if self.show_info {
            self.show_info_panel(ctx);
        }
        if self.mode == Mode::ConfirmHardDelete {
            self.show_hard_delete_confirm(ctx);
        }
    }
}

// ---------------------------------------------------------------------------
// Filesystem / decoding helpers
// ---------------------------------------------------------------------------

fn resolve_start(arg: &Option<PathBuf>) -> (Vec<PathBuf>, usize) {
    let path = arg.clone().unwrap_or_else(|| PathBuf::from("."));
    let meta = fs::metadata(&path);
    match meta {
        Ok(m) if m.is_dir() => (scan_dir(&path), 0),
        Ok(_) => {
            let dir = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."));
            let images = scan_dir(&dir);
            let index = images
                .iter()
                .position(|p| p == &path)
                .unwrap_or(0);
            (images, index)
        }
        Err(_) => (Vec::new(), 0),
    }
}

fn scan_dir(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .map(|e| {
                            SUPPORTED_EXTS.contains(&e.to_string_lossy().to_ascii_lowercase().as_str())
                        })
                        .unwrap_or(false)
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    out.sort_by(|a, b| {
        ViewerApp::natural_cmp(
            &a.file_name().unwrap_or_default().to_string_lossy(),
            &b.file_name().unwrap_or_default().to_string_lossy(),
        )
    });
    out
}

fn load_color_image(path: &Path) -> Result<egui::ColorImage, String> {
    let reader = image::ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let img = reader.decode().map_err(|e| e.to_string())?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let pixels: Vec<Color32> = rgba
        .pixels()
        .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
        .collect();
    Ok(egui::ColorImage {
        size: [w as usize, h as usize],
        pixels,
    })
}

fn human_size(bytes: u64) -> String {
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

// ---------------------------------------------------------------------------
// PNG metadata: direct chunk scan (tEXt / iTXt / zTXt), no extra overhead
// ---------------------------------------------------------------------------

fn parse_png(path: &Path) -> Result<PngInfo, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() < 8 || bytes[..8] != [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'] {
        return Err("файл не является PNG".into());
    }

    // Dimensions via the png crate (header parse only, pixels are not decoded).
    let (width, height) = match png_dimensions(path) {
        Ok(d) => d,
        Err(_) => (0, 0),
    };

    let mut text: Vec<(String, String)> = Vec::new();
    let mut pos = 8usize;
    while pos + 8 <= bytes.len() {
        let len = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start + len;
        if data_end > bytes.len() {
            break;
        }
        let data = &bytes[data_start..data_end];
        match kind {
            b"tEXt" => {
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let key = String::from_utf8_lossy(&data[..nul]).into_owned();
                    let val = String::from_utf8_lossy(&data[nul + 1..]).into_owned();
                    text.push((key, val));
                }
            }
            b"zTXt" => {
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let key = String::from_utf8_lossy(&data[..nul]).into_owned();
                    let rest = &data[nul + 1..];
                    // compression method (1 byte) + compression type (1 byte) + zlib data
                    if rest.len() >= 2 {
                        if let Some(dec) = zlib_decompress(&rest[2..]) {
                            text.push((key, String::from_utf8_lossy(&dec).into_owned()));
                        }
                    }
                }
            }
            b"iTXt" => {
                if let Some(nul) = data.iter().position(|&b| b == 0) {
                    let key = String::from_utf8_lossy(&data[..nul]).into_owned();
                    let mut p = nul + 1;
                    if p + 2 <= data.len() {
                        let compressed = data[p] == 1;
                        p += 2; // compression method
                        // language tag
                        if let Some(n2) = data[p..].iter().position(|&b| b == 0) {
                            p += n2 + 1;
                        }
                        // translated keyword
                        if let Some(n3) = data[p..].iter().position(|&b| b == 0) {
                            p += n3 + 1;
                        }
                        let raw = &data[p..];
                        let val = if compressed {
                            zlib_decompress(raw)
                                .map(|d| String::from_utf8_lossy(&d).into_owned())
                                .unwrap_or_default()
                        } else {
                            String::from_utf8_lossy(raw).into_owned()
                        };
                        text.push((key, val));
                    }
                }
            }
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4; // skip CRC
    }

    Ok(PngInfo { width, height, text })
}

fn png_dimensions(path: &Path) -> Result<(u32, u32), String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let reader = png::Decoder::new(file).read_info().map_err(|e| e.to_string())?;
    let info = reader.info();
    Ok((info.width, info.height))
}

fn zlib_decompress(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(data)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// Collect prompt-like chunks (Automatic1111 "parameters", ComfyUI/SD "prompt",
/// Description, Comment) into one readable block.
fn prompt_text(info: &PngInfo) -> Option<String> {
    const WANTED: [&str; 4] = ["parameters", "prompt", "description", "comment"];
    let mut parts: Vec<String> = Vec::new();
    for (k, v) in &info.text {
        let lk = k.to_ascii_lowercase();
        if WANTED.contains(&lk.as_str()) && !v.trim().is_empty() {
            parts.push(v.trim().to_string());
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("\n\n"))
}