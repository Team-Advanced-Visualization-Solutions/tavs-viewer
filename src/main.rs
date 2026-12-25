mod decode;
mod pnginfo;
mod util;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use eframe::egui;
use egui::{Align2, Color32, Pos2, Rect, Vec2, ViewportCommand};

use decode::{load_color_image, texture_options_for, CachedImage, DecodeWorker};
use pnginfo::{prompt_text, PngInfo};
use util::{
    fit_scale, human_size, is_supported_ext, natural_cmp, resolve_start, zoom_pan_around, DirWatcher,
};

/// Slightly lighter background for the image area and the modal dialogs;
/// the menu bar and status bar keep the default dark gray (27,27,27).
const BG_MAIN: Color32 = Color32::from_gray(44);
/// 1 px outline around custom dialogs so they stand out from the background.
const DIALOG_STROKE: Color32 = Color32::from_gray(96);
const PRELOAD_BEFORE: usize = 2;
const PRELOAD_AFTER: usize = 3;
/// Zoom bounds: no infinite zoom-out / zoom-in (fit-relative minimum, absolute maximum).
const MAX_ZOOM: f32 = 32.0;
const MIN_ZOOM_FIT_RATIO: f32 = 0.1;
/// Minimum window inner size: below this the interface breaks.
const MIN_INNER: Vec2 = Vec2::new(350.0, 200.0);
/// Breathing room around the image in 1:1 window sizing (px per side).
const IMG_PAD: f32 = 5.0;

#[cfg(target_os = "linux")]
const APP_ICON_BYTES: &[u8] = include_bytes!("icon.png");

#[derive(Parser)]
#[command(
    name = "tavs-viewer",
    version,
    about = "Быстрый просмотрщик изображений (egui/glow)"
)]
struct Cli {
    /// Файл изображения или каталог для просмотра
    path: Option<PathBuf>,

    /// Print PNG text-chunk metadata and exit (diagnostic mode)
    #[arg(long)]
    meta: bool,
}

/// Geometry of a modal dialog: content width cap and the minimum window
/// inner size required to show it fully.
#[derive(Clone, Copy)]
struct DialogSpec {
    width: f32,
    min_inner: Vec2,
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Normal,
    ConfirmHardDelete,
}

/// File deletion requested from the UI; executed outside the egui input lock
/// (the trash/filesystem syscalls must not run while the context is locked).
#[derive(PartialEq, Clone, Copy)]
enum PendingDelete {
    Trash,
    Hard,
}

/// Which top menu bar dropdown is open.
#[derive(PartialEq, Clone, Copy, Debug)]
enum TopMenu {
    None,
    File,
    View,
    Help,
}

struct ViewerApp {
    images: Vec<PathBuf>,
    index: usize,
    cache: HashMap<PathBuf, CachedImage>,
    png_info: HashMap<PathBuf, PngInfo>,
    /// Files whose PNG metadata failed to parse (parse once, never spam).
    png_failed: HashSet<PathBuf>,
    worker: DecodeWorker,
    watcher: DirWatcher,
    gen: u64,
    /// File deletion requested by the UI, executed outside the input lock.
    pending_delete: Option<PendingDelete>,
    zoom: Option<f32>, // None = "fit to window"
    pan: Vec2,
    /// Pending 1:1 window resize (sent outside the egui input lock).
    pending_1x1_resize: bool,
    /// Measured chrome height (menu bar + status bar), px.
    chrome_h: f32,
    /// Cached center of the virtual screen (union of monitors).
    /// One-shot flag: disable selectable labels in the first frame.
    style_done: bool,
    /// Center of the primary monitor (global logical px); None = keep WM placement.
    screen_center: Option<Vec2>,
    show_info: bool,
    mode: Mode,
    fullscreen: bool,
    status: String,
    /// When the transient status message was set (toast auto-hides).
    status_at: Option<std::time::Instant>,
    /// Open top menu bar dropdown (None = closed).
    top_menu: TopMenu,
    /// Anchor (bottom-left of the menu title button) of the open top menu.
    menu_pos: Pos2,
    /// Bounding rect of the top menu popup from the previous frame.
    menu_rect: Option<Rect>,
    /// Right-click context menu state.
    ctx_menu_open: bool,
    /// Anchor (right-click position) of the context menu.
    ctx_menu_pos: Pos2,
    /// Bounding rect of the context menu popup from the previous frame.
    ctx_menu_rect: Option<Rect>,
    /// Directory listing cache of the open dialog (re-read only on dir change).
    open_list_dir: Option<PathBuf>,
    open_list: Vec<(PathBuf, bool)>,
    /// Unified "Open" dialog (file or folder) state.
    open_dialog: bool,
    /// Keyboard selection index inside the open-dialog file list.
    open_sel: usize,
    open_input: String,
    /// Fit scale of the last frame, used for keyboard/menu zooming.
    last_fit: f32,
    show_about: bool,
    show_version: bool,
    /// Smart window sizing requested on the first frame (CLI start).
    pending_open_view: bool,
}

fn main() {
    let cli = Cli::parse();

    // Set the native window icon (X11 _NET_WM_ICON) in the background.
    #[cfg(target_os = "linux")]
    spawn_icon_setter();

    // Diagnostic mode: dump PNG metadata without opening a window.
    if cli.meta {
        let Some(path) = &cli.path else {
            eprintln!("--meta требует путь к PNG-файлу");
            // No semicolon: the let-else block must diverge (type `!`).
            std::process::exit(1)
        };
        match pnginfo::parse_png(path) {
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
        std::process::exit(0);
    }

    // Center of the primary monitor (winit), used for window placement.
    let center = ViewerApp::primary_monitor_center();
    let native_options = eframe::NativeOptions {
        // Minimum window size: below this the interface breaks.
        viewport: {
            let mut vb = egui::ViewportBuilder::default().with_min_inner_size(MIN_INNER);
            // Place at the center of the primary monitor on creation.
            if let Some(c) = center {
                vb = vb.with_position(egui::pos2(c.x - 400.0, c.y - 300.0));
            }
            vb
        },
        ..Default::default()
    };
    let res = eframe::run_native(
        "tavs-viewer",
        native_options,
        Box::new(move |cc| {
            // Semi-transparent window fill for the metadata overlay.
            let mut visuals = cc.egui_ctx.style().visuals.clone();
            visuals.window_fill = Color32::from_rgba_premultiplied(18, 20, 26, 235);
            cc.egui_ctx.set_visuals(visuals);
            Ok(Box::new(ViewerApp::new(cc, cli, center)))
        }),
    );
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

impl ViewerApp {
    fn new(_cc: &eframe::CreationContext, cli: Cli, screen_center: Option<Vec2>) -> Self {
        // CLI start: apply the smart window sizing on the first frame.
        let has_start = cli.path.is_some();
        let (images, index, note) = resolve_start(cli.path);
        let mut app = Self {
            images,
            index,
            cache: HashMap::new(),
            png_info: HashMap::new(),
            png_failed: HashSet::new(),
            worker: DecodeWorker::spawn(),
            watcher: DirWatcher::spawn(),
            gen: 0,
            pending_delete: None,
            zoom: None,
            pan: Vec2::ZERO,
            pending_1x1_resize: false,
            chrome_h: 56.0,
            style_done: false,
            screen_center,
            show_info: false,
            mode: Mode::Normal,
            fullscreen: false,
            status: String::new(),
            status_at: None,
            top_menu: TopMenu::None,
            menu_pos: egui::pos2(0.0, 0.0),
            menu_rect: None,
            ctx_menu_open: false,
            ctx_menu_pos: egui::pos2(0.0, 0.0),
            ctx_menu_rect: None,
            open_list_dir: None,
            open_list: Vec::new(),
            open_dialog: false,
            open_sel: 0,
            open_input: String::new(),
            last_fit: 0.0,
            show_about: false,
            show_version: false,
            pending_open_view: false,
        };
        if let Some(note) = note {
            app.set_status(note);
        }
        // CLI start with an image: apply the smart window sizing on frame 1.
        app.pending_open_view = !app.images.is_empty() && has_start;
        app.watch_current_dir();
        app.request_preload();
        app
    }

    fn current(&self) -> Option<&Path> {
        self.images.get(self.index).map(|p| p.as_path())
    }

    /// Truncate `text` to `max_w` pixels (monospace font of the current UI),
    /// appending "…" when the text does not fit.
    fn truncate_mono(ui: &egui::Ui, text: &str, max_w: f32) -> String {
        Self::truncate_with(ui, text, max_w, egui::TextStyle::Monospace)
    }

    /// Truncate `text` to `max_w` pixels using the UI font of `style`,
    /// appending "…" when the text does not fit.
    fn truncate_with(ui: &egui::Ui, text: &str, max_w: f32, style: egui::TextStyle) -> String {
        let font_id = ui.style().text_styles[&style].clone();
        let width = |s: &str| {
            ui.fonts(|f| {
                f.layout_no_wrap(s.to_owned(), font_id.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            })
        };
        if width(text) <= max_w {
            return text.to_owned();
        }
        const MARKER: &str = "…";
        // Binary search: the longest prefix that fits with the marker
        // (linear char-by-char probing was O(n) text layouts per call).
        let mut lo = 0usize;
        let mut hi = text.chars().count();
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let head: String = text.chars().take(mid).collect();
            if width(&format!("{head}{MARKER}")) <= max_w {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if lo == 0 {
            return String::new();
        }
        let head: String = text.chars().take(lo).collect();
        format!("{head}{MARKER}")
    }

    fn goto(&mut self, index: usize) {
        if index >= self.images.len() || index == self.index {
            return;
        }
        self.index = index;
        // Keep the display mode (fit / 1:1 / manual) across navigation;
        // only the pan offset is reset. In 1:1 mode the window follows the
        // new image, same clamped sizing as on open.
        self.pan = Vec2::ZERO;
        self.evict_cache();
        self.request_preload();
        if self.zoom == Some(1.0) {
            self.pending_1x1_resize = true;
        }
    }

    /// Image pixel dimensions straight from the file header (no decode).
    fn image_dims(&self) -> Option<(u32, u32)> {
        let path = self.current()?;
        image::ImageReader::open(path).ok()?.into_dimensions().ok()
    }

    /// Size the window to the current image at 1:1: its pixels plus the
    /// chrome (menu + status bars), clamped to [MIN_INNER, 80% of screen].
    fn resize_window_to_image(&mut self, ctx: &egui::Context) {
        let Some((w, h)) = self.image_dims() else {
            return;
        };
        let max = Self::monitor_size(ctx) * 0.8;
        let target = Vec2::new(
            w as f32 + 2.0 * IMG_PAD,
            h as f32 + 2.0 * IMG_PAD + self.chrome_h,
        )
        .max(MIN_INNER)
        .min(max);
        self.send_sized(ctx, target);
    }

    /// Apply a window size and recenter the window on the virtual screen;
    /// some WMs jump the window around on resize otherwise.
    fn send_sized(&mut self, ctx: &egui::Context, size: Vec2) {
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        // Keep the window centered on the primary monitor after resizing.
        if let Some(c) = self.screen_center {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(egui::pos2(
                c.x - size.x / 2.0,
                c.y - size.y / 2.0,
            )));
        }
    }

    /// Center of the primary monitor in global logical coordinates, via
    /// X11 RandR (same source winit uses: primary output + its CRTC).
    fn primary_monitor_center() -> Option<Vec2> {
        use x11rb::connection::Connection;
        use x11rb::protocol::randr::ConnectionExt as _;

        let (conn, _screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.first()?.root;
        let primary = conn
            .randr_get_output_primary(root)
            .ok()?
            .reply()
            .ok()?
            .output;
        let res = conn.randr_get_screen_resources(root).ok()?.reply().ok()?;
        for crtc in res.crtcs {
            let info = conn
                .randr_get_crtc_info(crtc, x11rb::CURRENT_TIME)
                .ok()?
                .reply()
                .ok()?;
            if info.outputs.first() == Some(&primary) && info.width > 0 && info.height > 0 {
                return Some(Vec2::new(
                    info.x as f32 + info.width as f32 / 2.0,
                    info.y as f32 + info.height as f32 / 2.0,
                ));
            }
        }
        None
    }

    /// Show a transient status message (toast); it auto-hides after a while.
    fn set_status(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_at = Some(std::time::Instant::now());
    }

    fn reset_view(&mut self) {
        self.zoom = None;
        self.pan = Vec2::ZERO;
    }

    /// Zoom around the window center, clamped to sane bounds.
    fn zoom_by(&mut self, factor: f32) {
        let cur = self.zoom.unwrap_or(self.last_fit);
        let min = (self.last_fit * MIN_ZOOM_FIT_RATIO).max(0.005);
        self.zoom = Some((cur * factor).clamp(min, MAX_ZOOM));
    }

    /// Switch to 1:1 mode and size the window to the image: its pixels plus
    /// the chrome (menu + status bars), clamped to [MIN_INNER, 80% of the
    /// active screen] — same limits as the smart open.
    fn set_zoom_100(&mut self) {
        self.zoom = Some(1.0);
        self.pan = Vec2::ZERO;
        self.pending_1x1_resize = true;
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.fullscreen));
    }

    /// Open a file or folder: rescan its directory and jump to it.
    fn open_path(&mut self, ctx: &egui::Context, path: &Path) {
        let (images, index, note) = resolve_start(Some(path.to_path_buf()));
        if images.is_empty() {
            self.set_status(
                note.unwrap_or_else(|| "В каталоге нет поддерживаемых изображений".to_string()),
            );
            return;
        }
        self.images = images;
        self.index = index;
        self.cache.clear();
        self.png_info.clear();
        self.png_failed.clear();
        self.reset_view();
        self.watch_current_dir();
        self.request_preload(); // bumps gen: in-flight preloads are invalidated
        self.apply_open_view(ctx);
        self.set_status(format!("Открыто: {}", path.display()));
    }

    /// Logical size of the monitor under the window: egui-winit fills
    /// `ViewportInfo::monitor_size` (the current monitor) every frame.
    fn monitor_size(ctx: &egui::Context) -> Vec2 {
        ctx.input(|i| {
            i.raw
                .viewports
                .get(&i.raw.viewport_id)
                .and_then(|v| v.monitor_size)
                .unwrap_or(Vec2::new(1920.0, 1080.0))
        })
    }

    /// Smart window sizing for a freshly opened file: 100% mode with the
    /// window matched to the image, clamped to [MIN_INNER, 80% of screen];
    /// an image bigger than 80% of the screen gets an 80%-screen window and
    /// fit mode instead.
    fn apply_open_view(&mut self, ctx: &egui::Context) {
        let Some(path) = self.current().map(PathBuf::from) else {
            return;
        };
        let (w, h) = match image::ImageReader::open(&path) {
            Ok(reader) => match reader.into_dimensions() {
                Ok(dims) => dims,
                Err(_) => return,
            },
            Err(_) => return,
        };
        let screen = Self::monitor_size(ctx);
        let max = screen * 0.8;
        let inner = Vec2::new(
            w as f32 + 2.0 * IMG_PAD,
            h as f32 + 2.0 * IMG_PAD + self.chrome_h,
        );
        if inner.x <= max.x && inner.y <= max.y {
            // Window matches the image at 100%, never smaller than the minimum.
            self.zoom = Some(1.0);
            let size = inner.max(MIN_INNER).min(max);
            self.send_sized(ctx, size);
        } else {
            // Image exceeds 80% of the screen: 80%-screen window, fit mode.
            self.zoom = None;
            let size = max.max(MIN_INNER).min(screen);
            self.send_sized(ctx, size);
        }
    }

    /// Prepare the unified open dialog: prefill with the current folder.
    /// Absolute path always (so `..` navigation works even at the start).
    fn begin_open(&mut self) {
        let start = self
            .current()
            .and_then(|p| {
                p.parent()
                    .filter(|q| !q.as_os_str().is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"));
        self.open_input = format!("{}/", start.display());
        self.open_sel = 0;
        self.open_dialog = true;
    }

    /// "Open file or folder": one dialog for both. A typed/selected path is
    /// opened depending on what it is — a directory or an image file.
    fn show_open_dialog(&mut self, ctx: &egui::Context) {
        let mut do_open = false;
        let mut do_close = false;
        if self.show_dialog(
            ctx,
            "Открыть файл или папку",
            Align2::CENTER_CENTER,
            Vec2::ZERO,
            DialogSpec {
                width: 460.0,
                min_inner: Vec2::new(540.0, 540.0),
            },
            |ui, app| {
                ui.horizontal(|ui| {
                    if Self::dialog_button(ui, "🏠 Домашний каталог").clicked() {
                        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
                        app.open_input = format!("{}/", home);
                    }
                });
                ui.add_space(4.0);
                // The path field gets its own frame and a readable fill
                // instead of the near-black default editing background.
                egui::Frame::default()
                    .fill(egui::Color32::from_gray(46))
                    .stroke(egui::Stroke::new(1.0_f32, DIALOG_STROKE))
                    .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                    .rounding(egui::Rounding::same(4.0))
                    .show(ui, |ui| {
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut app.open_input)
                                .hint_text("путь к файлу или папке")
                                .frame(false)
                                .desired_width(f32::INFINITY),
                        );
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            do_open = true;
                        }
                    });
                // Enter with an empty input opens the keyboard-selected entry.
                if app.open_input.trim().is_empty()
                    && app.open_sel < app.open_list.len()
                    && !app.open_list[app.open_sel].1
                {
                    app.open_input = app.open_list[app.open_sel].0.display().to_string();
                }
                let entered = PathBuf::from(app.open_input.trim());
                let dir = if entered.is_dir() {
                    entered
                } else {
                    entered
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| PathBuf::from("."))
                };
                ui.separator();
                // Fixed-size list region: the dialog keeps one constant size
                // no matter how many entries the directory holds.
                ui.allocate_ui(Vec2::new(436.0, 330.0), |ui| {
                    egui::ScrollArea::vertical()
                        // The bar is always visible so huge directories can be
                        // browsed by dragging it even without wheel scrolling.
                        .scroll_bar_visibility(
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                        )
                        .show(ui, |ui| {
                            if let Some(parent) = dir.parent() {
                                if !parent.as_os_str().is_empty()
                                    && ui.selectable_label(false, "⬆ ..").clicked()
                                {
                                    app.open_input = format!("{}/", parent.display());
                                }
                            }
                            // Re-read the directory only when it changes (no per-frame IO).
                            if app.open_list_dir.as_ref() != Some(&dir) {
                                app.open_list.clear();
                                app.open_sel = 0;
                                if let Ok(rd) = fs::read_dir(&dir) {
                                    for e in rd.flatten() {
                                        let p = e.path();
                                        if p.is_dir() {
                                            app.open_list.push((p, true));
                                        } else if is_supported_ext(&p) {
                                            app.open_list.push((p, false));
                                        }
                                    }
                                }
                                app.open_list.sort_by(|a, b| {
                                    natural_cmp(
                                        &a.0.file_name().unwrap_or_default().to_string_lossy(),
                                        &b.0.file_name().unwrap_or_default().to_string_lossy(),
                                    )
                                });
                                app.open_list_dir = Some(dir);
                            }
                            const MAX_LISTED: usize = 2000;
                            let mut sel_rect: Option<egui::Rect> = None;
                            let mut sel_moved = false;
                            ui.input(|i| {
                                let last = app.open_list.len().saturating_sub(1);
                                if i.key_pressed(egui::Key::ArrowDown) {
                                    app.open_sel = (app.open_sel + 1).min(last);
                                    sel_moved = true;
                                }
                                if i.key_pressed(egui::Key::ArrowUp) {
                                    app.open_sel = app.open_sel.saturating_sub(1);
                                    sel_moved = true;
                                }
                                if i.key_pressed(egui::Key::PageDown) {
                                    app.open_sel = (app.open_sel + 10).min(last);
                                    sel_moved = true;
                                }
                                if i.key_pressed(egui::Key::PageUp) {
                                    app.open_sel = app.open_sel.saturating_sub(10);
                                    sel_moved = true;
                                }
                                if i.key_pressed(egui::Key::Home) {
                                    app.open_sel = 0;
                                    sel_moved = true;
                                }
                                if i.key_pressed(egui::Key::End) {
                                    app.open_sel = last;
                                    sel_moved = true;
                                }
                            });
                            for i in 0..app.open_list.len().min(MAX_LISTED) {
                                // Copy the flag out so `if is_dir` works without a deref.
                                let (p, is_dir) = (&app.open_list[i].0, app.open_list[i].1);
                                let name = p.file_name().unwrap_or_default().to_string_lossy();
                                let label = if is_dir {
                                    format!("📁 {name}/")
                                } else {
                                    format!("🖼 {name}")
                                };
                                let resp = ui.add(
                                    egui::Button::new(egui::RichText::new(&label))
                                        .selected(i == app.open_sel)
                                        .frame(false)
                                        // Full-row hit area: a click anywhere in the
                                        // row selects the entry (native behavior).
                                        .min_size(egui::vec2(
                                            ui.available_width().max(120.0),
                                            20.0,
                                        )),
                                );
                                if i == app.open_sel {
                                    sel_rect = Some(resp.rect);
                                }
                                // Single click selects the entry and prefills the
                                // input; double click opens it (native behavior).
                                if resp.clicked() {
                                    app.open_sel = i;
                                    app.open_input = if is_dir {
                                        format!("{}/", p.display())
                                    } else {
                                        p.display().to_string()
                                    };
                                }
                                if resp.double_clicked() && !is_dir {
                                    do_open = true;
                                }
                            }
                            // Keep the selected row in view when navigation moved it.
                            if sel_moved {
                                if let Some(r) = sel_rect {
                                    ui.scroll_to_rect(r, Some(egui::Align::Center));
                                }
                            }
                            if app.open_list.len() > MAX_LISTED {
                                ui.colored_label(
                                    egui::Color32::GRAY,
                                    format!(
                                        "… ещё {} записей скрыто",
                                        app.open_list.len() - MAX_LISTED
                                    ),
                                );
                            }
                        });
                });
                ui.separator();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if Self::dialog_button(ui, "Отмена").clicked() {
                            do_close = true;
                        }
                        if Self::dialog_button(ui, "Открыть").clicked() {
                            do_open = true;
                        }
                    });
                });
            },
        ) {
            self.open_dialog = false;
        }
        if do_open {
            self.open_path(ctx, &PathBuf::from(self.open_input.trim()));
            self.open_dialog = false;
        }
        if do_close {
            self.open_dialog = false;
        }
    }

    /// A framed dialog button: native look with a visible border so the
    /// action is obvious before the click.
    fn dialog_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
        ui.add(
            egui::Button::new(egui::RichText::new(text))
                .stroke(egui::Stroke::new(1.0_f32, egui::Color32::GRAY)),
        )
    }

    /// Draw open popups (top menu dropdown and context menu) above everything.
    fn show_menus(&mut self, ctx: &egui::Context) {
        if self.top_menu != TopMenu::None {
            let mut pos = self.menu_pos;
            pos.x -= egui::Frame::menu(&ctx.style()).total_margin().left;
            // Unique id per menu: Area state (including size) persists in egui
            // memory, and a narrow dropdown left by a previously open menu
            // would otherwise force its items to wrap.
            let area_id = egui::Id::new(format!("top_menu_dropdown_{:?}", self.top_menu));
            let resp = egui::Area::new(area_id)
                .kind(egui::UiKind::Menu)
                .order(egui::Order::Foreground)
                .fixed_pos(pos)
                .sense(egui::Sense::click().union(egui::Sense::hover()))
                .show(ctx, |ui| {
                    Self::menu_popup_style(ui);
                    egui::Frame::menu(&ctx.style()).show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                            match self.top_menu {
                                TopMenu::File => self.file_menu(ui, ctx),
                                TopMenu::View => self.view_menu(ui, ctx),
                                TopMenu::Help => self.help_menu(ui),
                                TopMenu::None => {}
                            }
                        })
                    })
                });
            self.menu_rect = Some(resp.inner.response.rect);
        } else {
            self.menu_rect = None;
        }

        if self.ctx_menu_open {
            let mut pos = self.ctx_menu_pos;
            pos.x -= egui::Frame::menu(&ctx.style()).total_margin().left;
            let resp = egui::Area::new(egui::Id::new("ctx_menu"))
                .kind(egui::UiKind::Menu)
                .order(egui::Order::Foreground)
                .fixed_pos(pos)
                .sense(egui::Sense::click().union(egui::Sense::hover()))
                .show(ctx, |ui| {
                    Self::menu_popup_style(ui);
                    egui::Frame::menu(&ctx.style()).show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                            self.context_menu_items(ui, ctx)
                        })
                    })
                });
            self.ctx_menu_rect = Some(resp.inner.response.rect);
        } else {
            self.ctx_menu_rect = None;
        }
    }

    /// Native menu look, mirroring egui's built-in `set_menu_style`
    /// (egui-0.29.1/src/menu.rs:77): menu items are borderless buttons that
    /// only get a fill on hover, with tight padding.
    fn menu_popup_style(ui: &mut egui::Ui) {
        let style = ui.style_mut();
        style.spacing.button_padding = egui::vec2(6.0, 3.0);
        style.visuals.widgets.active.bg_stroke = egui::Stroke::NONE;
        style.visuals.widgets.hovered.bg_stroke = egui::Stroke::NONE;
        style.visuals.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
        style.visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
    }

    /// True while a modal dialog is open: the main window, menu bar and
    /// keyboard shortcuts ignore all interaction until the dialog is closed.
    fn any_modal(&self) -> bool {
        self.open_dialog
            || self.show_about
            || self.show_version
            || self.mode == Mode::ConfirmHardDelete
    }

    /// Custom dialog window (replaces `egui::Window`): left-aligned title,
    /// a × close button in the title bar, no collapse triangle. Returns true
    /// when the user closed it via the × button.
    fn show_dialog(
        &mut self,
        ctx: &egui::Context,
        title: &str,
        anchor: Align2,
        offset: Vec2,
        spec: DialogSpec,
        add_contents: impl FnOnce(&mut egui::Ui, &mut ViewerApp),
    ) -> bool {
        let mut closed = false;
        // Modals need room: a window smaller than the dialog is grown so the
        // whole dialog fits (native viewer behavior).
        let screen = ctx.screen_rect().size();
        if screen.x < spec.min_inner.x || screen.y < spec.min_inner.y {
            self.send_sized(
                ctx,
                egui::vec2(
                    screen.x.max(spec.min_inner.x),
                    screen.y.max(spec.min_inner.y),
                ),
            );
        }
        // `sense(hover)`: the Area's own move widget would otherwise own the
        // click sense over the whole dialog rect (Foreground layer) and steal
        // clicks from the child buttons (egui assigns one click target per
        // press, egui-0.29.1/src/context.rs get_response).
        egui::Area::new(egui::Id::new(("tavs_dialog", title)))
            .anchor(anchor, offset)
            .order(egui::Order::Foreground)
            .sense(egui::Sense::hover())
            .show(ctx, |ui| {
                let frame = egui::Frame::default()
                    .fill(BG_MAIN)
                    .inner_margin(egui::Margin::same(12.0))
                    .stroke(egui::Stroke::new(1.0_f32, DIALOG_STROKE))
                    .show(ui, |ui| {
                        if spec.width > 0.0 {
                            ui.set_max_width(spec.width);
                        }
                        ui.horizontal(|ui| {
                            ui.strong(title);
                        });
                        ui.separator();
                        ui.add_space(4.0);
                        add_contents(ui, self);
                    });
                // × button pinned to the top-right corner of the frame, 4 px
                // inside the 1 px border (outside the text margin).
                let r = frame.response.rect;
                let x_rect = Rect::from_min_size(
                    Pos2::new(r.right() - 26.0, r.top() + 9.0),
                    Vec2::new(22.0, 20.0),
                );
                if ui
                    .put(
                        x_rect,
                        egui::Button::new(egui::RichText::new("×").strong()).frame(false),
                    )
                    .clicked()
                {
                    closed = true;
                }
            });
        closed
    }

    fn file_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let b = ui.button("Открыть…");
        if b.clicked() {
            self.begin_open();
            self.top_menu = TopMenu::None;
        }
        ui.separator();
        if ui.button("Выход   Esc").clicked() {
            self.top_menu = TopMenu::None;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// Shared zoom/view items of the dropdown and context menus (one source
    /// of truth). `close` collapses the owning popup after an action.
    fn zoom_view_items(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        close: impl Fn(&mut Self),
    ) {
        if ui.button("Увеличить   +").clicked() {
            self.zoom_by(1.25);
            close(self);
        }
        if ui.button("Уменьшить   −").clicked() {
            self.zoom_by(0.8);
            close(self);
        }
        if ui.button("1:1   1").clicked() {
            self.set_zoom_100();
            close(self);
        }
        if ui.button("Вписать в окно   0").clicked() {
            self.reset_view();
            close(self);
        }
        ui.separator();
        if ui.button("Полный экран   F").clicked() {
            self.toggle_fullscreen(ctx);
            close(self);
        }
        if ui.button("Свойства файла   I").clicked() {
            self.show_info = !self.show_info;
            close(self);
        }
    }

    fn view_menu(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.zoom_view_items(ui, ctx, |app| app.top_menu = TopMenu::None);
    }

    fn help_menu(&mut self, ui: &mut egui::Ui) {
        if ui.button("Горячие клавиши").clicked() {
            self.show_about = true;
            self.top_menu = TopMenu::None;
        }
        if ui.button("О программе").clicked() {
            self.show_version = true;
            self.top_menu = TopMenu::None;
        }
    }

    /// Items of the right-click context menu over the image.
    fn context_menu_items(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        self.zoom_view_items(ui, ctx, |app| app.ctx_menu_open = false);
        ui.separator();
        if ui.button("Открыть…").clicked() {
            self.begin_open();
            self.ctx_menu_open = false;
        }
        if ui.button("Удалить в корзину   Del").clicked() {
            self.pending_delete = Some(PendingDelete::Trash);
            self.ctx_menu_open = false;
        }
        if ui.button("Удалить навсегда   Shift+Del").clicked() && self.current().is_some()
        {
            self.mode = Mode::ConfirmHardDelete;
            self.ctx_menu_open = false;
        }
        ui.separator();
        if ui.button("Выход   Esc").clicked() {
            self.ctx_menu_open = false;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// Ask the worker to decode the window [index-2 .. index+3] (includes
    /// current). The current image goes first, then forward, then backward:
    /// the most likely next views are decoded first. Bumping the generation
    /// makes the worker abandon in-flight stale work at the next boundary.
    fn request_preload(&mut self) {
        self.gen += 1;
        self.worker.set_gen(self.gen);
        let last = self.images.len().saturating_sub(1);
        let mut idx = vec![self.index];
        for d in 1..=PRELOAD_AFTER {
            if let Some(i) = self.index.checked_add(d) {
                if i > last {
                    break;
                }
                idx.push(i);
            }
        }
        for d in (1..=PRELOAD_BEFORE).rev() {
            if let Some(i) = self.index.checked_sub(d) {
                if i <= last {
                    idx.push(i);
                }
            }
        }
        let paths: Vec<PathBuf> = idx
            .into_iter()
            .filter_map(|i| self.images.get(i).cloned())
            .collect();
        self.worker.request(self.gen, paths);
    }

    /// Collect finished preloads of the current generation into the cache.
    fn drain_preloads(&mut self, ctx: &egui::Context) {
        while let Ok(m) = self.worker.msg_rx.try_recv() {
            // Stale generation: superseded by a newer navigation.
            if m.gen != self.gen {
                continue;
            }
            // Already cached (e.g. the sync fallback decoded it meanwhile).
            if self.cache.contains_key(&m.path) {
                continue;
            }
            match m.result {
                Ok(pixels) => {
                    let (w, h) = (pixels.size[0] as u32, pixels.size[1] as u32);
                    let options = texture_options_for(self.zoom.unwrap_or(self.last_fit));
                    let texture = ctx.load_texture(
                        m.path.to_string_lossy(),
                        Arc::clone(&pixels),
                        options,
                    );
                    self.cache.insert(
                        m.path,
                        CachedImage {
                            texture,
                            pixels,
                            width: w,
                            height: h,
                            options,
                        },
                    );
                }
                Err(e) => self.set_status(format!("Ошибка декодирования: {e}")),
            }
        }
    }

    /// Texture for the current image; falls back to a synchronous decode.
    fn ensure_texture(&mut self, ctx: &egui::Context) -> Option<&CachedImage> {
        let path = self.current()?.to_path_buf();
        if !self.cache.contains_key(&path) {
            if let Ok(pixels) = load_color_image(&path) {
                let (w, h) = (pixels.size[0] as u32, pixels.size[1] as u32);
                let options = texture_options_for(self.zoom.unwrap_or(self.last_fit));
                let texture = ctx.load_texture(
                    path.to_string_lossy().into_owned(),
                    Arc::clone(&pixels),
                    options,
                );
                self.cache.insert(
                    path.clone(),
                    CachedImage {
                        texture,
                        pixels,
                        width: w,
                        height: h,
                        options,
                    },
                );
            }
        }
        self.cache.get(&path)
    }

    /// Drop cached images outside the visible window to bound memory usage.
    /// Dropping a `TextureHandle` frees both RAM (pixels) and VRAM (GL texture).
    fn evict_cache(&mut self) {
        if self.cache.len() <= 8 {
            return;
        }
        let lo = self.index.saturating_sub(PRELOAD_BEFORE);
        let hi = (self.index + PRELOAD_AFTER + 1).min(self.images.len());
        let keep: HashSet<&PathBuf> = self.images[lo..hi].iter().collect();
        self.cache.retain(|p, _| keep.contains(&p));
    }

    /// Point the watcher at the directory of the current image (direct field
    /// access keeps the borrows disjoint: images vs watcher).
    fn watch_current_dir(&mut self) {
        let dir = self
            .images
            .get(self.index)
            .and_then(|p| p.parent())
            .filter(|d| !d.as_os_str().is_empty())
            .map(PathBuf::from);
        if let Some(dir) = dir {
            self.watcher.set_dir(Some(dir));
        }
    }

    /// Apply directory listings reported by the watcher (files added or
    /// removed on disk while viewing, e.g. new generations saved into the
    /// folder). The current file stays selected when it still exists.
    fn poll_dir_changes(&mut self) {
        while let Ok(entries) = self.watcher.rx.try_recv() {
            if entries == self.images {
                continue;
            }
            let current = self.images.get(self.index).cloned();
            let old_len = self.images.len();
            self.images = entries;
            self.index = match current.and_then(|p| self.images.iter().position(|q| q == &p)) {
                Some(i) => i,
                // Current file vanished: keep the position, clamped.
                None => self.index.min(self.images.len().saturating_sub(1)),
            };
            self.pan = Vec2::ZERO;
            if self.images.is_empty() {
                self.cache.clear();
                self.reset_view();
                self.set_status("Каталог опустел");
                continue;
            }
            self.evict_cache();
            self.request_preload();
            let delta = self.images.len() as i64 - old_len as i64;
            if delta > 0 {
                self.set_status(format!("Каталог обновлён: +{delta}"));
            } else if delta < 0 {
                self.set_status(format!("Каталог обновлён: удалено {} файлов", -delta));
            }
        }
    }

    /// Re-filter the current texture when the zoom crossed a threshold
    /// (>200% → Nearest, <100% → Linear+mipmaps). Direct field access keeps
    /// the borrows disjoint (images vs cache).
    fn sync_filter(&mut self, scale: f32) {
        let options = texture_options_for(scale);
        let Some(path) = self.images.get(self.index) else {
            return;
        };
        let Some(c) = self.cache.get_mut(path.as_path()) else {
            return;
        };
        if c.options != options {
            c.texture.set(Arc::clone(&c.pixels), options);
            c.options = options;
        }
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
            Err(e) => self.set_status(format!("Не удалось удалить: {e}")),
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
            Err(e) => self.set_status(format!("Не удалось удалить: {e}")),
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
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.set_status(format!("{msg}: {name}"));
        }
    }

    fn handle_input(&mut self, ctx: &egui::Context) {
        // NB: `ctx.input(..)` holds an exclusive lock on the egui context while
        // the closure runs, and `send_viewport_cmd` takes the same lock
        // (request_repaint -> write), so sending commands from inside the
        // closure deadlocks the UI thread. Collect them and send afterwards.
        let mut viewport_cmds: Vec<ViewportCommand> = Vec::new();
        let mut dropped: Option<PathBuf> = None;
        ctx.input(|i| {
            // A click outside an open popup closes it (native menu behavior).
            if i.pointer.any_pressed() {
                if let Some(pos) = i.pointer.interact_pos().or(i.pointer.latest_pos()) {
                    if self.ctx_menu_open
                        && !self.ctx_menu_rect.map(|r| r.contains(pos)).unwrap_or(true)
                    {
                        self.ctx_menu_open = false;
                    }
                    if self.top_menu != TopMenu::None
                        && !self.menu_rect.map(|r| r.contains(pos)).unwrap_or(true)
                    {
                        self.top_menu = TopMenu::None;
                    }
                }
            }
            // Modal dialogs (open / hotkeys / hard-delete confirm) block every
            // viewer action; Escape closes the topmost one.
            if self.any_modal() {
                if i.key_pressed(egui::Key::Escape) {
                    if self.mode == Mode::ConfirmHardDelete {
                        self.mode = Mode::Normal;
                    } else if self.open_dialog {
                        self.open_dialog = false;
                    } else if self.show_about {
                        self.show_about = false;
                    } else if self.show_version {
                        self.show_version = false;
                    }
                }
                return;
            }
            if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::A) {
                self.goto(self.index.saturating_sub(1));
            }
            if (i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::D))
                && self.index + 1 < self.images.len()
            {
                self.goto(self.index + 1);
            }
            if i.key_pressed(egui::Key::Num0) {
                self.reset_view();
            }
            if i.key_pressed(egui::Key::Plus) {
                self.zoom_by(1.25);
            }
            if i.key_pressed(egui::Key::Minus) {
                self.zoom_by(0.8);
            }
            if i.key_pressed(egui::Key::Num1) {
                self.set_zoom_100();
            }
            // Drag & drop: collect the first dropped file (opened after the
            // input closure releases the egui context lock).
            if dropped.is_none() {
                if let Some(file) = i.raw.dropped_files.first() {
                    if let Some(path) = &file.path {
                        dropped = Some(path.clone());
                    }
                }
            }
            if i.key_pressed(egui::Key::F) || i.key_pressed(egui::Key::F11) {
                self.fullscreen = !self.fullscreen;
                viewport_cmds.push(ViewportCommand::Fullscreen(self.fullscreen));
            }
            if i.key_pressed(egui::Key::O) && i.modifiers.command {
                self.begin_open();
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
                    // Defer the syscall: it must not run under the egui lock.
                    self.pending_delete = Some(PendingDelete::Trash);
                }
            }
            if i.key_pressed(egui::Key::Escape) {
                // Escape closes the topmost open layer first.
                if self.ctx_menu_open {
                    self.ctx_menu_open = false;
                } else if self.top_menu != TopMenu::None {
                    self.top_menu = TopMenu::None;
                } else if self.fullscreen {
                    self.fullscreen = false;
                    viewport_cmds.push(ViewportCommand::Fullscreen(false));
                } else {
                    viewport_cmds.push(ViewportCommand::Close);
                }
            }
        });
        for cmd in viewport_cmds {
            ctx.send_viewport_cmd(cmd);
        }
        if let Some(p) = dropped {
            self.open_path(ctx, &p);
        }
    }

    fn png_info_for(&mut self, path: &Path) -> Option<PngInfo> {
        if !self.png_info.contains_key(path) && !self.png_failed.contains(path) {
            match pnginfo::parse_png(path) {
                Ok(info) => {
                    self.png_info.insert(path.to_path_buf(), info);
                }
                Err(e) => {
                    // Record the failure: parse once per file, never spam.
                    self.png_failed.insert(path.to_path_buf());
                    self.set_status(format!("PNG-метаданные: {e}"));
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
        let png = if ext == "PNG" {
            self.png_info_for(&path)
        } else {
            None
        };
        let (w, h) = match self.cache.get(&path) {
            Some(c) => (c.width, c.height),
            None => (0, 0),
        };
        let (pw, ph) = png.as_ref().map(|p| (p.width, p.height)).unwrap_or((0, 0));
        let (dw, dh) = if w > 0 { (w, h) } else { (pw, ph) };

        if self.show_dialog(
            ctx,
            "Свойства файла",
            Align2::RIGHT_TOP,
            Vec2::new(-12.0, 44.0),
            DialogSpec {
                width: 420.0,
                min_inner: Vec2::new(460.0, 420.0),
            },
            |ui, app| {
                egui::Grid::new("props").show(ui, |ui| {
                    ui.strong("Файл");
                    let fname = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    ui.add(egui::Label::new(egui::RichText::new(Self::truncate_with(
                        ui,
                        &fname,
                        300.0,
                        egui::TextStyle::Body,
                    ))))
                    .on_hover_text(&fname);
                    ui.end_row();
                    ui.strong("Каталог");
                    let dir = path
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .to_string_lossy()
                        .into_owned();
                    ui.add(egui::Label::new(egui::RichText::new(Self::truncate_with(
                        ui,
                        &dir,
                        300.0,
                        egui::TextStyle::Body,
                    ))))
                    .on_hover_text(&dir);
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
                        if Self::dialog_button(ui, "Копировать промпт").clicked() {
                            ui.ctx().copy_text(prompt);
                            app.set_status("Промпт скопирован в буфер обмена");
                        }
                    }
                    // Show only chunks that are NOT already displayed in the
                    // "Промпт / параметры" block above (no duplicates).
                    const PROMPT_KEYS: [&str; 4] =
                        ["parameters", "prompt", "description", "comment"];
                    let other_chunks: Vec<(&String, &String)> = info
                        .text
                        .iter()
                        .filter(|(k, _)| !PROMPT_KEYS.contains(&k.to_ascii_lowercase().as_str()))
                        .map(|(k, v)| (k, v))
                        .collect();
                    if !other_chunks.is_empty() {
                        ui.separator();
                        ui.strong("Текстовые чанки PNG");
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .show(ui, |ui| {
                                for (k, v) in other_chunks {
                                    ui.add_space(2.0);
                                    ui.strong(k);
                                    ui.add_space(2.0);
                                    ui.label(v);
                                }
                            });
                    }
                }
                ui.add_space(6.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if Self::dialog_button(ui, "Закрыть").clicked() {
                        app.show_info = false;
                    }
                });
            },
        ) {
            self.show_info = false;
        }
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
        if self.show_dialog(
            ctx,
            "Безвозвратное удаление",
            Align2::CENTER_CENTER,
            Vec2::ZERO,
            DialogSpec {
                width: 380.0,
                min_inner: Vec2::new(400.0, 180.0),
            },
            |ui, app| {
                ui.label(format!("Удалить «{name}» навсегда?"));
                ui.add_space(6.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if Self::dialog_button(ui, "Отмена").clicked() {
                        app.mode = Mode::Normal;
                    }
                    let del = ui.add(
                        egui::Button::new("Удалить навсегда")
                            .fill(Color32::from_rgb(170, 40, 40))
                            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::GRAY)),
                    );
                    if del.clicked() {
                        // Defer the syscall: it must not run under the egui
                        // lock (update() executes it right after handle_input).
                        app.pending_delete = Some(PendingDelete::Hard);
                        app.mode = Mode::Normal;
                    }
                });
            },
        ) {
            self.mode = Mode::Normal;
        }
    }

    /// About window (Справка → О программе): shows the software version.
    fn show_version_window(&mut self, ctx: &egui::Context) {
        if self.show_dialog(
            ctx,
            "О программе",
            Align2::CENTER_CENTER,
            Vec2::ZERO,
            DialogSpec {
                width: 400.0,
                min_inner: Vec2::new(420.0, 170.0),
            },
            |ui, app| {
                ui.strong(format!("tavs-viewer {}", env!("CARGO_PKG_VERSION")));
                ui.add_space(4.0);
                ui.label("Быстрый просмотрщик изображений для Linux");
                ui.add_space(6.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if Self::dialog_button(ui, "Закрыть").clicked() {
                        app.show_version = false;
                    }
                });
            },
        ) {
            self.show_version = false;
        }
    }

    /// Hotkeys reference window (Справка → Горячие клавиши).
    fn show_about_window(&mut self, ctx: &egui::Context) {
        if self.show_dialog(
            ctx,
            "Горячие клавиши",
            Align2::CENTER_CENTER,
            Vec2::ZERO,
            DialogSpec {
                width: 460.0,
                min_inner: Vec2::new(460.0, 380.0),
            },
            |ui, app| {
                egui::Grid::new("hotkeys").show(ui, |ui| {
                    for (keys, desc) in [
                        ("← / → , A / D", "предыдущее / следующее"),
                        ("колесо мыши", "зум к курсору"),
                        ("+ / −", "зум вокруг центра"),
                        ("ЛКМ + перетаскивание", "панорамирование"),
                        ("двойной клик, 0", "вписать в окно"),
                        ("1", "1:1 масштаб, окно под картинку"),
                        ("F / F11", "полноэкранный режим"),
                        ("I / Tab", "панель свойств и промпта"),
                        ("ПКМ", "контекстное меню"),
                        ("Delete", "удалить в корзину"),
                        ("Shift+Delete", "удалить навсегда"),
                        ("Escape", "закрыть меню / фулскрин / выход"),
                        ("перетаскивание файла", "открыть файл"),
                    ] {
                        ui.monospace(keys);
                        ui.label(desc);
                        ui.end_row();
                    }
                });
                ui.add_space(6.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if Self::dialog_button(ui, "Закрыть").clicked() {
                        app.show_about = false;
                    }
                });
            },
        ) {
            self.show_about = false;
        }
    }
}

impl eframe::App for ViewerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Directory changed on disk while viewing (new generations saved
        // into the folder)?
        self.poll_dir_changes();
        // Flush deferred window sizing outside any egui lock; the chrome
        // height is measured from the previous frame, so the first-frame
        // sizing is exact.
        if std::mem::take(&mut self.pending_open_view) {
            self.apply_open_view(ctx);
        }
        if std::mem::take(&mut self.pending_1x1_resize) {
            self.resize_window_to_image(ctx);
        }
        // Solid scroll bars: constant width instead of the thin floating
        // bar that expands on hover.
        ctx.style_mut(|s| s.spacing.scroll.floating = false);
        self.handle_input(ctx);
        // Deferred deletion (requested inside the egui input lock): the
        // trash/filesystem syscalls run here, outside the lock.
        if let Some(kind) = self.pending_delete.take() {
            match kind {
                PendingDelete::Trash => self.delete_to_trash(),
                PendingDelete::Hard => self.hard_delete(),
            }
        }
        self.drain_preloads(ctx);

        // egui makes labels selectable by default, which turns the pointer
        // into a text caret over them; the viewer doesn't need text selection.
        if !self.style_done {
            ctx.style_mut(|style| style.interaction.selectable_labels = false);
            self.style_done = true;
        }

        // Transient status toast lifetime: hide after 3 s, keep repainting
        // while it is visible so the expiry happens even when idle.
        if let Some(t) = self.status_at {
            if t.elapsed() >= std::time::Duration::from_secs(3) {
                self.status.clear();
                self.status_at = None;
            } else {
                ctx.request_repaint();
            }
        }

        // Menu bar: File / View / Help. Dropdowns are drawn by `show_menus`.
        // While a modal dialog is open the menu bar is inert (native behavior).
        egui::TopBottomPanel::top("menu_bar").show(ctx, |ui| {
            // While a modal dialog is open the menu bar is fully inert:
            // no hover highlight and no clicks (native behavior).
            ui.add_enabled_ui(!self.any_modal(), |ui| {
                egui::menu::bar(ui, |ui| {
                    let titles: [(&str, TopMenu); 3] = [
                        ("Файл", TopMenu::File),
                        ("Вид", TopMenu::View),
                        ("Справка", TopMenu::Help),
                    ];
                    for (title, kind) in titles {
                        let mut button = egui::Button::new(egui::RichText::new(title));
                        if self.top_menu == kind {
                            button = button
                                .fill(ui.visuals().widgets.open.weak_bg_fill)
                                .stroke(ui.visuals().widgets.open.bg_stroke);
                        }
                        let resp = ui.add(button);
                        if resp.clicked() {
                            if self.top_menu == kind {
                                self.top_menu = TopMenu::None;
                            } else {
                                self.top_menu = kind;
                                self.ctx_menu_open = false;
                                self.menu_pos = resp.rect.left_bottom();
                            }
                        } else if self.top_menu != TopMenu::None
                            && self.top_menu != kind
                            && resp.hovered()
                        {
                            // Native behavior: hover switches between open menus.
                            self.top_menu = kind;
                            self.menu_pos = resp.rect.left_bottom();
                        }
                    }
                });
            });
        });

        // Status bar at the bottom: counter, file name, pixel size, zoom,
        // and transient status messages on the right.
        // Not resizable: the resize cursor over this thin panel is unwanted.
        egui::TopBottomPanel::bottom("status_bar")
            .resizable(false)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if !self.images.is_empty() {
                        ui.strong(format!("{}/{}", self.index + 1, self.images.len()))
                            .on_hover_text("Порядковый номер изображения в каталоге");
                        ui.separator();
                        if let Some(p) = self.current() {
                            // Truncate a long file name so the resolution and
                            // zoom fields on the right always stay on screen;
                            // the full name stays available as a hover hint.
                            let name = p
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned();
                            let avail = (ui.available_width() - 150.0).max(40.0);
                            let shown = Self::truncate_mono(ui, &name, avail);
                            ui.monospace(&shown).on_hover_text(name);
                            if let Some(c) = self.cache.get(p) {
                                ui.separator();
                                ui.monospace(format!("{}×{}", c.width, c.height))
                                    .on_hover_text("Разрешение изображения в пикселях");
                            }
                        }
                        if self.last_fit > 0.0 {
                            ui.separator();
                            // Display mode and scale in one column, mode first:
                            // "1:1" never sits next to a plain percent. The mode
                            // is kept across navigation; the buttons switch it.
                            let mode = match self.zoom {
                                None => "В окно",
                                Some(z) if (z - 1.0).abs() < 0.01 => "1:1",
                                Some(_) => "Свой",
                            };
                            let pct = self.zoom.unwrap_or(self.last_fit) * 100.0;
                            ui.monospace(format!("{mode} · {pct:.0}%"))
                                .on_hover_text(
                                    "Режим · масштаб: «В окно» и «1:1» переключаются кнопками «Вписать в окно» и «100%», колесо мыши задаёт свой масштаб; режим сохраняется при перелистывании",
                                );
                        }
                    }
                });
            });

        // Main image area.
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_MAIN))
            .show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                // Measure the chrome (menu + status bars) so the 1:1 window
                // sizing keeps the padding symmetric on every axis.
                let inner_h = ui.input(|i| i.screen_rect().height());
                self.chrome_h = (inner_h - rect.height()).max(24.0);
                let (response, painter) = ui.allocate_painter(rect.size(), egui::Sense::drag());

                // Right-click opens the context menu. `Sense::drag()` does not
                // register clicks, so re-interact with click sense (as egui's own
                // menu code does). Mutually exclusive with the top menu.
                if response.interact(egui::Sense::click()).secondary_clicked() && !self.any_modal()
                {
                    self.ctx_menu_open = true;
                    self.ctx_menu_pos = response
                        .interact_pointer_pos()
                        .unwrap_or_else(|| response.rect.center());
                    self.top_menu = TopMenu::None;
                }

                // Menus and modal dialogs are modal: while one is open the
                // image area ignores pan/zoom/double-click, like a native menu.
                let menu_open =
                    self.top_menu != TopMenu::None || self.ctx_menu_open || self.any_modal();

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
                // Fit scale: a large image fits the area, a small one stays
                // at exactly 1:1 — never upscaled (no blurry interpolation).
                let fit = fit_scale(img_w, img_h, rect.size());
                self.last_fit = fit;
                let scale = self.zoom.unwrap_or(fit);
                // Keep the texture filter in sync with the zoom thresholds.
                self.sync_filter(scale);

                // Wheel zoom anchored at the cursor position.
                let scroll = ui.input(|i| i.raw_scroll_delta.y);
                if scroll != 0.0 && !menu_open {
                    let cursor = ui.input(|i| i.pointer.interact_pos().or(i.pointer.latest_pos()));
                    if let Some(cur) = cursor.filter(|c| rect.contains(*c)) {
                        let factor = if scroll > 0.0 { 1.1 } else { 1.0 / 1.1 };
                        let min_scale = (fit * MIN_ZOOM_FIT_RATIO).max(0.005);
                        let new_scale = (scale * factor).clamp(min_scale, MAX_ZOOM);
                        // Screen positions are Pos2; the helper math is
                        // Vec2-based, so convert at the call site.
                        self.pan = zoom_pan_around(
                            cur.to_vec2(),
                            rect.center().to_vec2(),
                            scale,
                            new_scale,
                        );
                        self.zoom = Some(new_scale);
                    }
                }

                // Double click — reset to fit.
                if response.double_clicked() && !menu_open {
                    self.reset_view();
                }
                // Drag — pan.
                if response.dragged() && !menu_open {
                    self.pan += response.drag_delta();
                }

                let size = Vec2::new(img_w * scale, img_h * scale);
                let draw_rect = Rect::from_center_size(rect.center() + self.pan, size);
                painter.image(
                    texture_id,
                    draw_rect,
                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            });

        // Transient status toast (the status bar itself stays informational:
        // counter, file name, size, zoom).
        if !self.status.is_empty() {
            egui::Area::new(egui::Id::new("status_toast"))
                .anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -12.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::dark_canvas(ui.style())
                        .inner_margin(egui::vec2(10.0, 5.0))
                        .show(ui, |ui| {
                            ui.colored_label(egui::Color32::LIGHT_GRAY, &self.status);
                        });
                });
        }

        // Open popups (top menu dropdown, context menu) above everything.
        self.show_menus(ctx);

        // The properties panel is non-modal: draw it first so modal dialogs
        // opened on top of it stay fully visible.
        if self.show_info {
            self.show_info_panel(ctx);
        }
        if self.open_dialog {
            self.show_open_dialog(ctx);
        }
        if self.mode == Mode::ConfirmHardDelete {
            self.show_hard_delete_confirm(ctx);
        }
        if self.show_about {
            self.show_about_window(ctx);
        }
        if self.show_version {
            self.show_version_window(ctx);
        }
    }
}

// ---------------------------------------------------------------------------
// Native window icon (Linux/X11)
// ---------------------------------------------------------------------------

/// Set `_NET_WM_ICON` on our window in the background (egui/eframe does not
/// expose the winit window on Linux, so we find it by PID via the client list).
#[cfg(target_os = "linux")]
fn spawn_icon_setter() {
    std::thread::spawn(|| {
        // Decode the embedded icon once.
        let Ok(icon) = image::load_from_memory(APP_ICON_BYTES) else {
            return;
        };
        let rgba = icon.to_rgba8();

        // _NET_WM_ICON payload: for each size — width, height, ARGB pixels.
        let mut values: Vec<i32> = Vec::new();
        for size in [32u32, 48, 64, 128, 256] {
            let scaled =
                image::imageops::resize(&rgba, size, size, image::imageops::FilterType::Triangle);
            values.push(size as i32);
            values.push(size as i32);
            for p in scaled.pixels() {
                values.push(
                    ((p[3] as i32) << 24)
                        | ((p[0] as i32) << 16)
                        | ((p[1] as i32) << 8)
                        | (p[2] as i32),
                );
            }
        }

        // The window may be created lazily — retry for a while.
        for _ in 0..30 {
            if set_x11_icon(&values) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

#[cfg(target_os = "linux")]
fn set_x11_icon(values: &[i32]) -> bool {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    let Ok((conn, _screen)) = x11rb::connect(None) else {
        return false;
    };
    let root = conn.setup().roots.first().map(|s| s.root).unwrap_or(0);

    // Intern the atoms we need.
    let Ok(cookie) = conn.intern_atom(false, b"_NET_CLIENT_LIST") else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let client_list_atom = reply.atom;

    let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_PID") else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let pid_atom = reply.atom;

    let Ok(cookie) = conn.intern_atom(false, b"_NET_WM_ICON") else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let icon_atom = reply.atom;

    // All top-level windows managed by the window manager.
    let Ok(cookie) =
        conn.get_property(false, root, client_list_atom, AtomEnum::WINDOW, 0, u32::MAX)
    else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    if reply.format != 32 {
        return false;
    }
    let windows: Vec<u32> = reply
        .value
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();

    let pid = std::process::id() as i32;
    for &win in windows.iter() {
        // Match the window owned by this process.
        let Ok(cookie) = conn.get_property(false, win, pid_atom, AtomEnum::CARDINAL, 0, 4) else {
            continue;
        };
        let Ok(reply) = cookie.reply() else {
            continue;
        };
        let pids: Vec<i32> = reply
            .value
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        if pids.first() != Some(&pid) {
            continue;
        }

        let values_u32: Vec<u32> = values.iter().map(|v| *v as u32).collect();
        if conn
            .change_property32(
                PropMode::REPLACE,
                win,
                icon_atom,
                AtomEnum::CARDINAL,
                &values_u32,
            )
            .and_then(|_| conn.flush())
            .is_ok()
        {
            return true;
        }
    }
    false
}
