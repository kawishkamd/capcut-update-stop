//! egui front-end.
//!
//! The thread model that fixes the Python tool's unsafe UI: a single worker
//! thread owns the `SystemOps` impl and runs the engine; the UI talks to it over
//! channels and only ever renders state. No OS work and no shared mutable state
//! happen on the UI thread, and nothing but the worker touches the engine.

use capcut_blocker::app::download::{self, Verification, VERSIONS};
use capcut_blocker::app::engine::{self, BlockConfig};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, RichText, Stroke,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Palette: one near-black surface, one raised card, one accent. Everything
// else is a neutral step so the single blue element stays the focal point.
// ---------------------------------------------------------------------------

const BG: Color32 = Color32::from_rgb(0x0A, 0x0C, 0x10);
const CARD: Color32 = Color32::from_rgb(0x12, 0x16, 0x1D);
const CARD_HOVER: Color32 = Color32::from_rgb(0x18, 0x1D, 0x26);
const INSET: Color32 = Color32::from_rgb(0x0C, 0x0F, 0x14);
const BORDER: Color32 = Color32::from_rgb(0x22, 0x29, 0x35);
const BORDER_STRONG: Color32 = Color32::from_rgb(0x33, 0x3D, 0x4D);
const TEXT: Color32 = Color32::from_rgb(0xE9, 0xEC, 0xF2);
const MUTED: Color32 = Color32::from_rgb(0x96, 0xA0, 0xB0);
const DIM: Color32 = Color32::from_rgb(0x67, 0x71, 0x82);
const ACCENT: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
const ACCENT_HOVER: Color32 = Color32::from_rgb(0x54, 0x92, 0xF8);
const ACCENT_ACTIVE: Color32 = Color32::from_rgb(0x2C, 0x6E, 0xDC);
const SUCCESS: Color32 = Color32::from_rgb(0x3D, 0xDC, 0x84);
const WARN: Color32 = Color32::from_rgb(0xF5, 0xB5, 0x42);
const DANGER: Color32 = Color32::from_rgb(0xF8, 0x71, 0x71);

#[derive(Clone, Copy)]
enum Level {
    Info,
    Success,
    Warn,
    Error,
}

/// UI -> engine worker.
enum Command {
    Block {
        pin: Option<String>,
        harden_acl: bool,
        remove_watermark: bool,
    },
    Restore,
}

/// Workers -> UI.
enum Event {
    Log(String, Level),
    EngineFinished,
    DownloadLog(u64, String, Level),
    DownloadProgress(u64, f32),
    DownloadFinished(u64),
}

pub fn run() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 740.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_icon(Arc::new(app_icon()))
            .with_title("CapCut Update Blocker"),
        ..Default::default()
    };
    eframe::run_native(
        "CapCut Update Blocker",
        options,
        Box::new(|cc| Ok(Box::new(BlockerApp::new(cc)))),
    )
}

struct BlockerApp {
    cmd_tx: Sender<Command>,
    evt_tx: Sender<Event>,
    evt_rx: Receiver<Event>,
    root: PathBuf,
    backup_root: PathBuf,
    log: Vec<(String, Level)>,
    busy: bool,
    installed: bool,
    blocked: bool,
    pin_choices: Vec<String>,
    pin: Option<String>,
    harden_acl: bool,
    remove_watermark: bool,
    download_sel: usize,
    active_download: Option<(u64, Arc<AtomicBool>)>,
    next_download_id: u64,
    progress: f32,
    last_poll: Instant,
}

impl BlockerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        install_style(&cc.egui_ctx);

        let root = capcut_root();
        let backup_root = backup_root_path();
        let (evt_tx, evt_rx) = channel::<Event>();
        let cmd_tx = spawn_worker(
            root.clone(),
            backup_root.clone(),
            evt_tx.clone(),
            cc.egui_ctx.clone(),
        );

        let mut app = BlockerApp {
            cmd_tx,
            evt_tx,
            evt_rx,
            root,
            backup_root,
            log: Vec::new(),
            busy: false,
            installed: false,
            blocked: false,
            pin_choices: Vec::new(),
            pin: None,
            harden_acl: false,
            remove_watermark: true,
            download_sel: 1,
            active_download: None,
            next_download_id: 1,
            progress: 0.0,
            last_poll: Instant::now() - Duration::from_secs(10),
        };
        app.poll_status();
        app
    }

    fn is_working(&self) -> bool {
        self.busy || self.active_download.is_some()
    }

    fn is_active_download(&self, id: u64) -> bool {
        self.active_download
            .as_ref()
            .is_some_and(|(cur, _)| *cur == id)
    }

    fn cancel_download(&mut self) {
        if let Some((_, cancel)) = self.active_download.take() {
            cancel.store(true, Ordering::Relaxed);
            self.progress = 0.0;
            self.push_log("Download cancelled.".to_owned(), Level::Warn);
        }
    }

    fn poll_status(&mut self) {
        self.installed = engine::is_capcut_installed(&self.root);
        self.blocked = engine::is_blocked(&self.backup_root);
        self.pin_choices = engine::installed_versions(&self.root);
        let still_valid = self
            .pin
            .as_ref()
            .is_some_and(|p| self.pin_choices.iter().any(|v| v == p));
        if !still_valid {
            self.pin = self.pin_choices.first().cloned();
        }
        self.last_poll = Instant::now();
    }

    fn push_log(&mut self, msg: String, lvl: Level) {
        self.log.push((msg, lvl));
        // Keep only the tail: this is an activity feed, not a log file.
        if self.log.len() > 200 {
            self.log.drain(..self.log.len() - 200);
        }
    }

    fn version_label(&self) -> String {
        match &self.pin {
            Some(v) => v.clone(),
            None if self.installed => "Unknown".to_owned(),
            None => "Not installed".to_owned(),
        }
    }
}

impl eframe::App for BlockerApp {
    // eframe 0.37 renders into a provided `Ui` (no `update(ctx)` / `CentralPanel`).
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Drain worker events.
        while let Ok(ev) = self.evt_rx.try_recv() {
            match ev {
                Event::Log(msg, lvl) => self.push_log(msg, lvl),
                Event::EngineFinished => {
                    self.busy = false;
                    self.poll_status();
                }
                Event::DownloadLog(id, msg, lvl) => {
                    if self.is_active_download(id) {
                        self.push_log(msg, lvl);
                    }
                }
                Event::DownloadProgress(id, p) => {
                    if self.is_active_download(id) {
                        self.progress = p;
                    }
                }
                Event::DownloadFinished(id) => {
                    if self.is_active_download(id) {
                        self.active_download = None;
                        self.progress = 0.0;
                        self.poll_status();
                    }
                }
            }
        }
        // Keep status fresh even with no input.
        if self.last_poll.elapsed() >= Duration::from_millis(1500) {
            self.poll_status();
        }

        egui::Frame::new()
            .fill(BG)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                // Keep enough vertical budget so all cards fit without a
                // scrollbar in normal states while the activity log and footer
                // stay pinned below them.
                let bottom_reserve = if self.log.is_empty() { 96.0 } else { 204.0 };
                let cards_height = (ui.available_height() - bottom_reserve).max(160.0);
                egui::ScrollArea::vertical()
                    .id_salt("cards")
                    .max_height(cards_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        self.status_card(ui);
                        ui.add_space(8.0);
                        self.options_card(ui);
                        ui.add_space(8.0);
                        self.downloader_card(ui);
                    });
                ui.add_space(8.0);
                divider(ui);
                ui.add_space(8.0);
                self.activity_section(ui);
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    self.footer(ui);
                });
            });

        ui.ctx().request_repaint_after(Duration::from_millis(500));
    }
}

impl BlockerApp {
    fn status(&self) -> (Color32, &'static str, String) {
        if self.blocked {
            (
                SUCCESS,
                "Protected",
                "Updates are blocked. CapCut stays on this version.".to_owned(),
            )
        } else if self.installed {
            (
                ACCENT,
                "Ready",
                "CapCut is installed. Lock this version to stop automatic updates.".to_owned(),
            )
        } else {
            (
                DANGER,
                "Not detected",
                "CapCut wasn't found on this PC. Install it below and it will be detected automatically.".to_owned(),
            )
        }
    }

    fn status_card(&mut self, ui: &mut egui::Ui) {
        let (color, label, blurb) = self.status();
        let version = self.version_label();

        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new("CURRENT VERSION").size(10.5).color(DIM));
                    ui.label(
                        RichText::new(version)
                            .family(semibold())
                            .size(24.0)
                            .color(TEXT),
                    );
                });
                ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                    egui::Frame::new()
                        .fill(color.gamma_multiply(0.14))
                        .corner_radius(CornerRadius::same(20))
                        .inner_margin(Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            // Inside the right-to-left layout, the first widget added
                            // is the right-most one: label first, dot last.
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new(label).size(11.5).color(color));
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(6.0, 6.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(rect.center(), 3.0, color);
                            });
                        });
                });
            });
            ui.add_space(4.0);
            ui.label(RichText::new(blurb).size(12.5).color(MUTED));
            ui.add_space(12.0);

            if self.pin_choices.len() > 1 {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Protect version").size(12.0).color(MUTED));
                    egui::ComboBox::from_id_salt("pin")
                        .width(140.0)
                        .selected_text(self.pin.clone().unwrap_or_else(|| "-".to_owned()))
                        .show_ui(ui, |ui| {
                            let choices = self.pin_choices.clone();
                            for v in &choices {
                                ui.selectable_value(&mut self.pin, Some(v.clone()), v.as_str());
                            }
                        });
                });
                ui.add_space(8.0);
            }

            let enabled = !self.is_working();
            if self.blocked {
                if primary(ui, "Restore original files", 40.0, enabled).clicked() {
                    self.busy = true;
                    self.push_log("Restoring original files...".to_owned(), Level::Info);
                    self.cmd_tx.send(Command::Restore).ok();
                }
                ui.add_space(8.0);
                if ghost(ui, "Re-apply protection", 34.0, enabled).clicked() {
                    self.busy = true;
                    self.push_log("Applying protection...".to_owned(), Level::Info);
                    self.cmd_tx
                        .send(Command::Block {
                            pin: self.pin.clone(),
                            harden_acl: self.harden_acl,
                            remove_watermark: self.remove_watermark,
                        })
                        .ok();
                }
            } else {
                if primary(ui, "Block updates", 40.0, enabled).clicked() {
                    self.busy = true;
                    self.push_log("Applying protection...".to_owned(), Level::Info);
                    self.cmd_tx
                        .send(Command::Block {
                            pin: self.pin.clone(),
                            harden_acl: self.harden_acl,
                            remove_watermark: self.remove_watermark,
                        })
                        .ok();
                }
                ui.add_space(8.0);
                let _ = ghost(ui, "Restore original files", 34.0, false);
            }

            if self.busy {
                ui.add_space(10.0);
                ui.add(
                    egui::ProgressBar::new(0.0)
                        .fill(ACCENT)
                        .animate(true)
                        .desired_height(4.0)
                        .corner_radius(CornerRadius::same(2)),
                );
            }
        });
    }

    fn options_card(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            ui.label(RichText::new("OPTIONS").size(10.5).color(DIM));
            ui.add_space(6.0);
            setting_row(
                ui,
                &mut self.remove_watermark,
                "Remove export watermark",
                "Swaps CapCut's watermark image for a transparent one.",
            );
            ui.add_space(8.0);
            setting_row(
                ui,
                &mut self.harden_acl,
                "Stronger lock",
                "Experimental. Adds a Windows deny-write rule.",
            );
        });
    }

    fn downloader_card(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            ui.label(RichText::new("GET ANOTHER VERSION").size(10.5).color(DIM));
            ui.add_space(6.0);

            if self.active_download.is_some() {
                let label = VERSIONS
                    .get(self.download_sel)
                    .map(|v| v.label)
                    .unwrap_or("-");
                let pct = (self.progress.clamp(0.0, 1.0) * 100.0).round() as u32;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Downloading {label}"))
                            .size(11.5)
                            .color(MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(format!("{pct}%")).size(11.5).color(TEXT));
                    });
                });
                let bar_w = (ui.available_width() - 122.0).max(160.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::ProgressBar::new(self.progress)
                            .fill(ACCENT)
                            .animate(self.progress <= 0.0)
                            .desired_width(bar_w)
                            .desired_height(6.0)
                            .corner_radius(CornerRadius::same(3)),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ui.add(
                            egui::Button::new(RichText::new("Cancel").size(12.5).color(MUTED))
                                .min_size(egui::vec2(110.0, 30.0))
                                .corner_radius(CornerRadius::same(8)),
                        );
                        if resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.cancel_download();
                        }
                    });
                });
            } else {
                ui.label(RichText::new("Version").size(11.5).color(MUTED));
                let combo_w = (ui.available_width() - 122.0).max(200.0);
                let enabled = !self.is_working();
                ui.horizontal(|ui| {
                    let selected = VERSIONS
                        .get(self.download_sel)
                        .map(|v| v.label)
                        .unwrap_or("-");
                    egui::ComboBox::from_id_salt("dl")
                        .width(combo_w)
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for (i, v) in VERSIONS.iter().enumerate() {
                                ui.selectable_value(&mut self.download_sel, i, v.label);
                            }
                        });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let resp = ui.add_enabled(
                            enabled,
                            egui::Button::new("Download")
                                .min_size(egui::vec2(110.0, 30.0))
                                .corner_radius(CornerRadius::same(8)),
                        );
                        let resp = if enabled {
                            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
                        } else {
                            resp
                        };
                        if resp.clicked() {
                            let label = VERSIONS
                                .get(self.download_sel)
                                .map(|v| v.label)
                                .unwrap_or("-");
                            let id = self.next_download_id;
                            self.next_download_id += 1;
                            let cancel = Arc::new(AtomicBool::new(false));
                            self.active_download = Some((id, cancel.clone()));
                            self.progress = 0.0;
                            self.push_log(format!("Downloading {label}..."), Level::Info);
                            spawn_download(
                                id,
                                self.download_sel,
                                self.evt_tx.clone(),
                                ui.ctx().clone(),
                                cancel,
                            );
                        }
                    });
                });
            }
        });
    }

    fn activity_section(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("ACTIVITY").size(10.5).color(DIM));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.log.is_empty()
                    && ui
                        .add(
                            egui::Button::new(RichText::new("Clear").size(11.0).color(DIM))
                                .frame(false),
                        )
                        .clicked()
                {
                    self.log.clear();
                }
            });
        });
        ui.add_space(4.0);

        if self.log.is_empty() {
            ui.label(
                RichText::new("Nothing yet. Actions and download progress appear here.")
                    .size(11.5)
                    .color(DIM),
            );
            return;
        }

        // Reserve space for frame padding (20px) + footer strip (36px) so the
        // log box never clips or pushes the footer off-screen.
        let log_max_h = (ui.available_height() - 56.0).clamp(64.0, 120.0);
        egui::Frame::new()
            .fill(INSET)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .id_salt("activity")
                    .max_height(log_max_h)
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for (msg, lvl) in &self.log {
                            ui.label(
                                RichText::new(msg)
                                    .size(11.0)
                                    .monospace()
                                    .color(level_color(*lvl)),
                            );
                        }
                    });
            });
    }

    fn footer(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                    .size(11.0)
                    .color(DIM),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let clicked = ui
                    .scope(|ui| {
                        ui.style_mut().spacing.button_padding = egui::vec2(10.0, 4.0);
                        let w = &mut ui.style_mut().visuals.widgets;
                        w.inactive.weak_bg_fill = Color32::TRANSPARENT;
                        w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
                        w.hovered.weak_bg_fill = CARD_HOVER;
                        w.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
                        w.active.weak_bg_fill = CARD_HOVER;
                        w.active.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
                        ui.add(
                            egui::Button::new(
                                RichText::new("Support on Ko-fi").size(11.5).color(MUTED),
                            )
                            .min_size(egui::vec2(0.0, 26.0))
                            .corner_radius(CornerRadius::same(7)),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    })
                    .inner;
                if clicked {
                    ui.ctx()
                        .open_url(egui::OpenUrl::new_tab("https://ko-fi.com/kayz"));
                }
            });
        });
    }
}

// ---------------------------------------------------------------------------
// Styling helpers
// ---------------------------------------------------------------------------

fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "inter".to_owned(),
        Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/fonts/Inter-Regular.ttf"
        ))),
    );
    fonts.font_data.insert(
        "inter-semibold".to_owned(),
        Arc::new(egui::FontData::from_static(include_bytes!(
            "../assets/fonts/Inter-SemiBold.ttf"
        ))),
    );
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "inter".to_owned());
    fonts.families.insert(
        semibold(),
        vec!["inter-semibold".to_owned(), "inter".to_owned()],
    );
    ctx.set_fonts(fonts);
}

fn install_style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (egui::TextStyle::Heading, FontId::new(20.0, semibold())),
            (
                egui::TextStyle::Body,
                FontId::new(13.5, FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Button,
                FontId::new(13.5, FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Small,
                FontId::new(11.0, FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Monospace,
                FontId::new(11.0, FontFamily::Monospace),
            ),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(14.0, 7.0);
        style.spacing.interact_size.y = 30.0;
        style.spacing.scroll.floating = false;
        style.spacing.scroll.foreground_color = false;
        style.spacing.scroll.bar_width = 6.0;
        style.visuals = visuals();
    });
}

fn visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = INSET;
    v.faint_bg_color = CARD;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = ACCENT.gamma_multiply(0.5);
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.hyperlink_color = ACCENT_HOVER;
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(9);

    let w = &mut v.widgets;
    w.noninteractive.bg_fill = CARD;
    w.noninteractive.weak_bg_fill = CARD;
    w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    w.noninteractive.corner_radius = CornerRadius::same(8);

    w.inactive.bg_fill = BORDER_STRONG;
    w.inactive.weak_bg_fill = CARD_HOVER;
    w.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    w.inactive.corner_radius = CornerRadius::same(8);

    w.hovered.bg_fill = Color32::from_rgb(0x49, 0x56, 0x69);
    w.hovered.weak_bg_fill = Color32::from_rgb(0x20, 0x27, 0x33);
    w.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
    w.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    w.hovered.corner_radius = CornerRadius::same(8);

    w.active.bg_fill = Color32::from_rgb(0x59, 0x68, 0x7E);
    w.active.weak_bg_fill = Color32::from_rgb(0x27, 0x30, 0x3E);
    w.active.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
    w.active.fg_stroke = Stroke::new(1.0, TEXT);
    w.active.corner_radius = CornerRadius::same(8);

    w.open.bg_fill = CARD_HOVER;
    w.open.weak_bg_fill = CARD_HOVER;
    w.open.bg_stroke = Stroke::new(1.0, BORDER);
    w.open.corner_radius = CornerRadius::same(6);
    v
}

fn divider(ui: &mut egui::Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, BORDER);
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            add(ui);
        });
}

fn primary(ui: &mut egui::Ui, text: &str, height: f32, enabled: bool) -> egui::Response {
    let width = ui.available_width();
    let fg = if enabled {
        Color32::WHITE
    } else {
        Color32::from_rgb(0xC9, 0xD6, 0xF2).gamma_multiply(0.6)
    };
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        w.inactive.weak_bg_fill = ACCENT;
        w.inactive.bg_stroke = Stroke::NONE;
        w.hovered.weak_bg_fill = ACCENT_HOVER;
        w.hovered.bg_stroke = Stroke::NONE;
        w.active.weak_bg_fill = ACCENT_ACTIVE;
        w.active.bg_stroke = Stroke::NONE;
        w.noninteractive.weak_bg_fill = ACCENT.gamma_multiply(0.35);
        w.noninteractive.bg_stroke = Stroke::NONE;
        let resp = ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new(text).size(14.0).color(fg))
                .min_size(egui::vec2(width, height))
                .corner_radius(CornerRadius::same(9)),
        );
        if enabled {
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            resp
        }
    })
    .inner
}

fn ghost(ui: &mut egui::Ui, text: &str, height: f32, enabled: bool) -> egui::Response {
    let width = ui.available_width();
    let fg = if enabled { MUTED } else { DIM };
    ui.scope(|ui| {
        let w = &mut ui.style_mut().visuals.widgets;
        w.inactive.weak_bg_fill = Color32::TRANSPARENT;
        w.inactive.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.hovered.weak_bg_fill = CARD_HOVER;
        w.hovered.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.active.weak_bg_fill = CARD_HOVER;
        w.active.bg_stroke = Stroke::new(1.0, BORDER_STRONG);
        w.noninteractive.weak_bg_fill = Color32::TRANSPARENT;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, DIM);
        let resp = ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new(text).size(12.5).color(fg))
                .min_size(egui::vec2(width, height))
                .corner_radius(CornerRadius::same(9)),
        );
        if enabled {
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            resp
        }
    })
    .inner
}

fn setting_row(ui: &mut egui::Ui, on: &mut bool, title: &str, desc: &str) {
    let row_width = ui.available_width();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_max_width(row_width - 56.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(12.5).color(TEXT));
            ui.label(RichText::new(desc).size(11.5).color(DIM));
        });
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            switch(ui, on);
        });
    });
}

fn switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(38.0, 21.0), egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let track = if *on {
        if resp.hovered() {
            ACCENT_HOVER
        } else {
            ACCENT
        }
    } else if resp.hovered() {
        BORDER_STRONG
    } else {
        BORDER
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(11), track);
    let x = egui::lerp((rect.left() + 10.5)..=(rect.right() - 10.5), t);
    p.circle_filled(egui::pos2(x, rect.center().y), 7.5, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn level_color(l: Level) -> Color32 {
    match l {
        Level::Info => MUTED,
        Level::Success => SUCCESS,
        Level::Warn => WARN,
        Level::Error => DANGER,
    }
}

/// A 64x64 window/taskbar icon: accent rounded square with a pause glyph.
fn app_icon() -> egui::IconData {
    const N: u32 = 64;
    let mut rgba = vec![0u8; (N * N * 4) as usize];
    let radius = 14.0f32;
    let half = N as f32 / 2.0;
    for y in 0..N {
        for x in 0..N {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let qx = (px - half).abs() - (half - radius);
            let qy = (py - half).abs() - (half - radius);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let d = outside + qx.max(qy).min(0.0) - radius;
            let i = ((y * N + x) * 4) as usize;
            let alpha = (0.5 - d).clamp(0.0, 1.0);
            if alpha > 0.0 {
                let in_bar =
                    |cx: f32, w: f32| (px - cx).abs() <= w / 2.0 && (py - half).abs() <= 13.0;
                let a = (alpha * 255.0).round() as u8;
                let color = if in_bar(25.0, 7.0) || in_bar(39.0, 7.0) {
                    [255, 255, 255, a]
                } else {
                    [0x3B, 0x82, 0xF6, a]
                };
                rgba[i..i + 4].copy_from_slice(&color);
            }
        }
    }
    egui::IconData {
        rgba,
        width: N,
        height: N,
    }
}

// ---------------------------------------------------------------------------
// Background workers: engine thread owns SystemOps; downloads run detached so
// a slow or cancelled network call never blocks the UI or engine.
// ---------------------------------------------------------------------------

fn spawn_worker(
    root: PathBuf,
    backup_root: PathBuf,
    evt_tx: Sender<Event>,
    ctx: egui::Context,
) -> Sender<Command> {
    let (cmd_tx, cmd_rx) = channel::<Command>();

    thread::spawn(move || {
        let sys = make_sys();
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                Command::Block {
                    pin,
                    harden_acl,
                    remove_watermark,
                } => {
                    let cfg = BlockConfig {
                        pin_version: pin.as_deref(),
                        pinned_last_version: "1.0.0.0",
                        harden_acl,
                        remove_watermark,
                    };
                    let _ = evt_tx.send(Event::Log("Starting block...".to_owned(), Level::Info));
                    match engine::block(&root, &backup_root, &sys, &cfg) {
                        Ok(m) => {
                            let pinned = if m.capcut_version.is_empty() {
                                "(highest installed)".to_owned()
                            } else {
                                m.capcut_version.clone()
                            };
                            let _ = evt_tx.send(Event::Log(
                                format!(
                                    "Blocked - {} change(s) recorded, protecting {pinned}.",
                                    m.entries.len()
                                ),
                                Level::Success,
                            ));
                        }
                        Err(e) => {
                            let _ =
                                evt_tx.send(Event::Log(format!("Block failed: {e}"), Level::Error));
                        }
                    }
                }
                Command::Restore => {
                    let _ = evt_tx.send(Event::Log("Starting restore...".to_owned(), Level::Info));
                    match engine::restore(&root, &backup_root, &sys) {
                        Ok(()) => {
                            let _ = evt_tx.send(Event::Log(
                                "Restore complete - originals returned.".to_owned(),
                                Level::Success,
                            ));
                        }
                        Err(e) => {
                            let _ = evt_tx
                                .send(Event::Log(format!("Restore failed: {e}"), Level::Error));
                        }
                    }
                }
            }
            let _ = evt_tx.send(Event::EngineFinished);
            ctx.request_repaint(); // nudge the UI to drain events promptly
        }
    });

    cmd_tx
}

fn spawn_download(
    id: u64,
    index: usize,
    evt_tx: Sender<Event>,
    ctx: egui::Context,
    cancel: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        if let Some(entry) = VERSIONS.get(index) {
            let dest = downloads_dir().join(installer_filename(entry.label));
            let progress = |p: f32| {
                let _ = evt_tx.send(Event::DownloadProgress(id, p));
                ctx.request_repaint();
            };
            match download::download(entry.url, &dest, entry.sha256, &cancel, progress) {
                Ok(Verification::Verified) => {
                    let _ = evt_tx.send(Event::DownloadLog(
                        id,
                        format!("Saved & SHA-256 verified -> {}", dest.display()),
                        Level::Success,
                    ));
                }
                Ok(Verification::Unverified) => {
                    let _ = evt_tx.send(Event::DownloadLog(
                        id,
                        format!(
                            "Saved -> {} (integrity not pinned for this version)",
                            dest.display()
                        ),
                        Level::Warn,
                    ));
                }
                Err(download::DownloadError::Cancelled) => {
                    // The UI already logged cancellation when Cancel was clicked.
                }
                Err(e) => {
                    let _ = evt_tx.send(Event::DownloadLog(
                        id,
                        format!("Download failed: {e}"),
                        Level::Error,
                    ));
                }
            }
        }
        let _ = evt_tx.send(Event::DownloadFinished(id));
        ctx.request_repaint();
    });
}

#[cfg(windows)]
fn make_sys() -> capcut_blocker::platform::WindowsSystem {
    capcut_blocker::platform::WindowsSystem
}

#[cfg(not(windows))]
fn make_sys() -> capcut_blocker::platform::MockSystem {
    // Dev builds run with the in-memory fake, so the GUI can be exercised on
    // Linux without touching any real files.
    capcut_blocker::platform::MockSystem::default()
}

fn capcut_root() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(p).join("CapCut");
        }
        if let Some(p) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(p)
                .join("AppData")
                .join("Local")
                .join("CapCut");
        }
        PathBuf::from("CapCut")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir()
            .join("capcut-blocker-dev")
            .join("CapCut")
    }
}

fn backup_root_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(p).join("CapCutBlocker").join("backups");
        }
        PathBuf::from("CapCutBlocker").join("backups")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir()
            .join("capcut-blocker-dev")
            .join("backups")
    }
}

/// Where downloaded installers are saved.
fn downloads_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(p) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(p).join("Downloads");
        }
        PathBuf::from("Downloads")
    }
    #[cfg(not(windows))]
    {
        // Keep dev downloads out of the real ~/Downloads.
        std::env::temp_dir()
            .join("capcut-blocker-dev")
            .join("downloads")
    }
}

/// A tidy installer filename from a version label, e.g.
/// "v1.5.0 (Sweet Spot)" -> "CapCut_v1_5_0_installer.exe".
fn installer_filename(label: &str) -> String {
    let token = label.split_whitespace().next().unwrap_or("latest");
    let slug: String = token
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("CapCut_{slug}_installer.exe")
}
