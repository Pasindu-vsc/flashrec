//! Settings window (egui). Recording itself runs on other threads; this window only
//! edits settings and shows status, so it can be minimised while you play.

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke, Vec2};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

use crate::capture::list_monitors;
use crate::ctl::Controller;
use crate::session::Config;
use crate::settings::Settings;
use crate::util::{sanitize_name, Res};
use crate::winlist::{self, WinInfo};

const ACCENT_DARK: Color32 = Color32::from_rgb(96, 165, 250);
const ACCENT_LIGHT: Color32 = Color32::from_rgb(37, 99, 235);
const REC_RED: Color32 = Color32::from_rgb(220, 53, 69);

pub fn run() -> Res<()> {
    let settings = Settings::load();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("flashrec")
            .with_inner_size([480.0, 760.0])
            .with_min_inner_size([440.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "flashrec",
        options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, settings)))),
    )
    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.to_string().into() })
}

struct App {
    s: Settings,
    saved: Settings,
    ctl: Controller,
    monitors: Vec<String>,
    windows: Vec<WinInfo>,
    sel_window: Option<isize>,
    // fps meter
    last_n: u64,
    last_t: Instant,
    fps_now: f32,
    applied_theme: Option<u8>,
    was_recording: bool,
    hevc_ok: bool,
    speed: std::sync::Arc<std::sync::Mutex<(bool, String)>>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, s: Settings) -> Self {
        let ctx = cc.egui_ctx.clone();
        let ctl = Controller::spawn(move || ctx.request_repaint());
        let mut app = Self {
            saved: s.clone(),
            s,
            ctl,
            monitors: list_monitors(),
            windows: Vec::new(),
            sel_window: None,
            last_n: 0,
            last_t: Instant::now(),
            fps_now: 0.0,
            applied_theme: None,
            was_recording: false,
            hevc_ok: crate::encoder::hevc_hw_available(),
            speed: Default::default(),
        };
        if !app.hevc_ok {
            app.s.hevc = false;
        }
        app.refresh_windows();
        app
    }

    fn refresh_windows(&mut self) {
        self.windows = winlist::enumerate();
        let still_there = self
            .sel_window
            .map(|h| self.windows.iter().any(|w| w.hwnd == h))
            .unwrap_or(false);
        if !still_there {
            // Re-find the window we remembered by title (the HWND changes between runs).
            self.sel_window = self
                .windows
                .iter()
                .find(|w| !self.s.window_title.is_empty() && w.title == self.s.window_title)
                .map(|w| w.hwnd);
        }
    }

    fn config(&self) -> Option<Config> {
        let window = if self.s.window_mode {
            Some(self.sel_window?)
        } else {
            None
        };
        Some(Config {
            monitor: self.s.monitor,
            window,
            fps: self.s.fps,
            bitrate_mbps: self.s.bitrate_mbps,
            hevc: self.s.hevc,
            cfr: self.s.cfr,
            audio: self.s.audio,
            out_dir: self.s.folder.clone(),
            start_now: false,
            max_height: self.s.max_height(),
            auto_stop_min: self.s.auto_stop_min,
            beep: self.s.beep,
            name_prefix: if self.s.window_mode {
                sanitize_name(&self.s.window_title)
            } else {
                "flashrec".into()
            },
        })
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.s.save();
        self.ctl.shutdown(); // stops + finalizes a running recording
    }
}

// ------------------------------------------------------------------ styling

fn apply_theme(ctx: &egui::Context, theme: u8) {
    ctx.set_theme(match theme {
        1 => egui::ThemePreference::Light,
        2 => egui::ThemePreference::Dark,
        _ => egui::ThemePreference::System,
    });
}

fn style_once(ctx: &egui::Context) {
    ctx.all_styles_mut(|st| {
        st.spacing.item_spacing = Vec2::new(10.0, 10.0);
        st.spacing.button_padding = Vec2::new(14.0, 7.0);
        st.spacing.interact_size.y = 28.0;
        st.spacing.slider_width = 200.0;
        let r = CornerRadius::same(8);
        st.visuals.widgets.noninteractive.corner_radius = r;
        st.visuals.widgets.inactive.corner_radius = r;
        st.visuals.widgets.hovered.corner_radius = r;
        st.visuals.widgets.active.corner_radius = r;
        st.visuals.widgets.open.corner_radius = r;
        st.visuals.window_corner_radius = CornerRadius::same(12);
        st.visuals.menu_corner_radius = CornerRadius::same(10);
    });
    ctx.style_mut_of(egui::Theme::Dark, |st| {
        st.visuals.selection.bg_fill = ACCENT_DARK.gamma_multiply(0.55);
        st.visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        st.visuals.panel_fill = Color32::from_rgb(24, 25, 28);
        st.visuals.faint_bg_color = Color32::from_rgb(33, 35, 39);
    });
    ctx.style_mut_of(egui::Theme::Light, |st| {
        st.visuals.selection.bg_fill = ACCENT_LIGHT.gamma_multiply(0.85);
        st.visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        st.visuals.panel_fill = Color32::from_rgb(243, 244, 247);
        st.visuals.faint_bg_color = Color32::WHITE;
    });
}

fn accent(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        ACCENT_DARK
    } else {
        ACCENT_LIGHT
    }
}

fn muted(ui: &egui::Ui, text: &str) -> RichText {
    RichText::new(text).size(12.5).color(ui.visuals().weak_text_color())
}

/// A rounded card with a small section title.
fn card(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    let fill = ui.visuals().faint_bg_color;
    let stroke = Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color);
    egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(title.to_uppercase())
                    .size(11.5)
                    .strong()
                    .color(ui.visuals().weak_text_color()),
            );
            ui.add_space(2.0);
            add(ui);
        });
}

/// Pill-style segmented selector. Returns true when the value changed.
fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, options: &[(T, &str)]) -> bool {
    let mut changed = false;
    let acc = accent(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (v, label) in options {
            let selected = *value == *v;
            let text = if selected {
                RichText::new(*label).strong().color(Color32::WHITE)
            } else {
                RichText::new(*label)
            };
            let mut b = egui::Button::new(text).min_size(Vec2::new(0.0, 30.0));
            if selected {
                b = b.fill(acc.gamma_multiply(if ui.visuals().dark_mode { 0.6 } else { 0.9 }));
            }
            if ui.add(b).clicked() && !selected {
                *value = *v;
                changed = true;
            }
        }
    });
    changed
}

/// iOS-style toggle switch.
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let size = Vec2::new(40.0, 22.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(resp.id, *on);
        let off_col = ui.visuals().widgets.inactive.bg_fill;
        let col = off_col.lerp_to_gamma(accent(ui), t);
        let radius = rect.height() / 2.0;
        ui.painter().rect_filled(rect, CornerRadius::same(radius as u8), col);
        let x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
        ui.painter()
            .circle_filled(egui::pos2(x, rect.center().y), radius - 3.0, Color32::WHITE);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn browse_folder() -> Option<String> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().ok()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        dlg.Show(None).ok()?;
        let item = dlg.GetResult().ok()?;
        let pw = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = pw.to_string().ok();
        CoTaskMemFree(Some(pw.0 as *const _));
        s
    }
}

// ------------------------------------------------------------------ the window

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        let ctx = &ctx;
        if self.applied_theme.is_none() {
            style_once(ctx);
        }
        if self.applied_theme != Some(self.s.theme) {
            apply_theme(ctx, self.s.theme);
            self.applied_theme = Some(self.s.theme);
        }

        // Snapshot of controller state.
        let (recording, message, saved, hotkey_ok, busy, rec_view) = {
            let g = self.ctl.shared.lock().unwrap();
            let view = g.rec.as_ref().map(|r| {
                (
                    r.began.elapsed().as_secs(),
                    r.stats.encoded.load(std::sync::atomic::Ordering::Relaxed),
                    r.stats.missed_by_capture.load(std::sync::atomic::Ordering::Relaxed),
                    r.stats.dropped_encoder.load(std::sync::atomic::Ordering::Relaxed),
                    r.stats.skipped_ticks.load(std::sync::atomic::Ordering::Relaxed),
                    r.width,
                    r.height,
                    r.fps,
                    r.stats.idle_ms.load(std::sync::atomic::Ordering::Relaxed),
                )
            });
            (
                g.rec.is_some(),
                g.message.clone(),
                g.saved.clone(),
                g.hotkeys_ok,
                g.busy,
                view,
            )
        };

        if busy.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // Keep the global hotkeys in sync with the settings.
        self.ctl.set_hotkeys(self.s.hotkey_rec, self.s.hotkey_shot);

        // Get out of the way when a recording starts (but not if it started long ago).
        if recording && !self.was_recording && self.s.minimize {
            let fresh = rec_view.map(|v| v.0 < 3).unwrap_or(false);
            let already_min = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
            if fresh && !already_min {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }
        self.was_recording = recording;

        // fps meter
        if let Some((_, n, ..)) = rec_view {
            let dt = self.last_t.elapsed().as_secs_f32();
            if dt >= 0.5 {
                self.fps_now = n.saturating_sub(self.last_n) as f32 / dt;
                self.last_n = n;
                self.last_t = Instant::now();
            }
            ctx.request_repaint_after(Duration::from_millis(500));
        } else {
            self.last_n = 0;
            self.last_t = Instant::now();
            self.fps_now = 0.0;
        }

        egui::CentralPanel::default().show(root, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                // ---------------- header
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("flashrec").size(26.0).strong());
                        ui.label(muted(ui, concat!("Lightweight game recorder · v", env!("CARGO_PKG_VERSION"))));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                        let mut t = self.s.theme;
                        // right-to-left layout: add in reverse order
                        segmented(ui, &mut t, &[(0u8, "Auto"), (1u8, "Light"), (2u8, "Dark")]);
                        self.s.theme = t;
                    });
                });
                ui.add_space(4.0);

                ui.add_enabled_ui(!recording, |ui| {
                    // ---------------- capture source
                    card(ui, "Capture", |ui| {
                        let mut mode = self.s.window_mode;
                        if segmented(ui, &mut mode, &[(false, "Display"), (true, "Window")]) {
                            self.s.window_mode = mode;
                            if mode {
                                self.refresh_windows();
                            }
                        }
                        if !self.s.window_mode {
                            let cur = self
                                .monitors
                                .get(self.s.monitor)
                                .cloned()
                                .unwrap_or_else(|| "0: primary display".into());
                            egui::ComboBox::from_id_salt("monitor")
                                .width(ui.available_width())
                                .selected_text(cur)
                                .show_ui(ui, |ui| {
                                    for (i, m) in self.monitors.iter().enumerate() {
                                        ui.selectable_value(&mut self.s.monitor, i, m);
                                    }
                                });
                            ui.label(muted(
                                ui,
                                "Lowest overhead. Use a borderless / windowed-fullscreen game.",
                            ));
                        } else {
                            let cur = self
                                .sel_window
                                .and_then(|h| self.windows.iter().find(|w| w.hwnd == h))
                                .map(|w| w.label())
                                .unwrap_or_else(|| "Choose a window…".into());
                            let mut picked: Option<WinInfo> = None;
                            ui.horizontal(|ui| {
                                let w = ui.available_width() - 90.0;
                                egui::ComboBox::from_id_salt("window")
                                    .width(w)
                                    .selected_text(cur)
                                    .show_ui(ui, |ui| {
                                        for win in &self.windows {
                                            let sel = self.sel_window == Some(win.hwnd);
                                            if ui.selectable_label(sel, win.label()).clicked() {
                                                picked = Some(win.clone());
                                            }
                                        }
                                    });
                                if ui.button("Refresh").clicked() {
                                    self.refresh_windows();
                                }
                            });
                            if let Some(w) = picked {
                                self.sel_window = Some(w.hwnd);
                                self.s.window_title = w.title;
                            }
                            ui.label(muted(
                                ui,
                                "Records just that window, even if other windows cover it. Keep it un-minimised.",
                            ));
                        }
                    });

                    // ---------------- video
                    card(ui, "Video", |ui| {
                        ui.horizontal(|ui| {
                            ui.label("Frame rate");
                            for p in [30u32, 60, 120, 144] {
                                if ui.selectable_label(self.s.fps == p, p.to_string()).clicked() {
                                    self.s.fps = p;
                                }
                            }
                            ui.add(egui::DragValue::new(&mut self.s.fps).range(1..=480).suffix(" fps"));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Bitrate");
                            ui.add(egui::Slider::new(&mut self.s.bitrate_mbps, 5..=100).suffix(" Mbit/s"));
                        });
                        ui.label(muted(
                            ui,
                            &format!("≈ {:.0} MB per minute", self.s.bitrate_mbps as f32 / 8.0 * 60.0),
                        ));
                        ui.horizontal(|ui| {
                            ui.label("Scale");
                            segmented(
                                ui,
                                &mut self.s.scale,
                                &[(0u8, "Native"), (1u8, "1080p"), (2u8, "720p"), (3u8, "480p")],
                            );
                        });
                        ui.horizontal(|ui| {
                            if ui.small_button("Low-load preset").clicked() {
                                self.s.scale = 2;
                                self.s.bitrate_mbps = 12;
                            }
                            ui.label(muted(ui, "720p, 12 Mbit/s: much lighter on integrated graphics"));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Codec");
                            segmented(
                                ui,
                                &mut self.s.hevc,
                                &[(false, "H.264 (best compatibility)"), (true, "HEVC")],
                            );
                        });
                    });

                    // ---------------- audio
                    card(ui, "Audio", |ui| {
                        ui.horizontal(|ui| {
                            toggle(ui, &mut self.s.audio);
                            ui.label("Record system audio");
                        });
                    });

                    // ---------------- output
                    card(ui, "Output", |ui| {
                        ui.horizontal(|ui| {
                            let w = ui.available_width() - 100.0;
                            ui.add(egui::TextEdit::singleline(&mut self.s.folder).desired_width(w));
                            if ui.button("Browse…").clicked() {
                                if let Some(p) = browse_folder() {
                                    self.s.folder = p;
                                }
                            }
                        });
                    });

                    // ---------------- hotkeys & extras
                    card(ui, "Controls", |ui| {
                        let fkey = |n: u8| if n == 0 { "Off".to_string() } else { format!("F{n}") };
                        ui.horizontal(|ui| {
                            ui.label("Record hotkey");
                            egui::ComboBox::from_id_salt("hk_rec")
                                .width(70.0)
                                .selected_text(fkey(self.s.hotkey_rec))
                                .show_ui(ui, |ui| {
                                    for n in 1..=12u8 {
                                        if n != self.s.hotkey_shot {
                                            ui.selectable_value(&mut self.s.hotkey_rec, n, fkey(n));
                                        }
                                    }
                                });
                            ui.label("Screenshot");
                            egui::ComboBox::from_id_salt("hk_shot")
                                .width(70.0)
                                .selected_text(fkey(self.s.hotkey_shot))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.s.hotkey_shot, 0, "Off");
                                    for n in 1..=12u8 {
                                        if n != self.s.hotkey_rec {
                                            ui.selectable_value(&mut self.s.hotkey_shot, n, fkey(n));
                                        }
                                    }
                                });
                        });
                        ui.horizontal(|ui| {
                            toggle(ui, &mut self.s.beep);
                            ui.label("Beep on start / stop / screenshot");
                        });
                        ui.horizontal(|ui| {
                            toggle(ui, &mut self.s.minimize);
                            ui.label("Minimise this window when recording starts");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Auto-stop after");
                            ui.add(
                                egui::DragValue::new(&mut self.s.auto_stop_min)
                                    .range(0..=1440)
                                    .suffix(" min"),
                            );
                            ui.label(muted(ui, "(0 = never)"));
                        });
                    });
                });

                ui.add_space(4.0);

                // ---------------- start / stop
                let rec_key = format!("F{}", self.s.hotkey_rec);
                let (label, fill) = if let Some(b) = busy {
                    (b.to_string(), Color32::from_rgb(90, 94, 102))
                } else if recording {
                    (
                        format!("■   Stop recording  ({rec_key})"),
                        Color32::from_rgb(70, 74, 82),
                    )
                } else {
                    (format!("●   Start recording  ({rec_key})"), REC_RED)
                };
                let can_start = busy.is_none() && (recording || self.config().is_some());
                let btn = egui::Button::new(RichText::new(label.as_str()).size(17.0).strong().color(Color32::WHITE))
                    .fill(fill)
                    .corner_radius(CornerRadius::same(12))
                    .min_size(Vec2::new(ui.available_width(), 50.0));
                if ui.add_enabled(can_start, btn).clicked() {
                    self.ctl.toggle();
                }
                if !hotkey_ok {
                    ui.label(
                        RichText::new("A hotkey is used by another program - pick another one under Controls.")
                            .color(Color32::from_rgb(230, 160, 40)),
                    );
                }

                // ---------------- status
                card(ui, "Status", |ui| {
                    if let Some((secs, n, missed, dropped, skipped, w, h, fps, idle_ms)) = rec_view {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("● REC").color(REC_RED).strong());
                            ui.label(
                                RichText::new(format!("{:02}:{:02}", secs / 60, secs % 60))
                                    .monospace()
                                    .size(16.0),
                            );
                            ui.label(muted(ui, &format!("{w}×{h} @ {fps}")));
                        });
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("{:.0} fps", self.fps_now)).strong());
                            let ok = Color32::from_rgb(52, 168, 83);
                            let warn = Color32::from_rgb(230, 160, 40);
                            let c = |n: u64| if n == 0 { ok } else { warn };
                            ui.label(RichText::new(format!("missed {missed}")).color(c(missed)));
                            ui.label(RichText::new(format!("encoder-dropped {dropped}")).color(c(dropped)));
                            if skipped > 0 {
                                ui.label(RichText::new(format!("skipped {skipped}")).color(warn));
                            }
                        });
                        if idle_ms > 3000 && !self.s.window_mode {
                            ui.label(
                                RichText::new(
                                    "No screen changes captured for a few seconds. Normal for a still screen, but if a game \
                                     is running it may be in exclusive fullscreen: switch it to borderless windowed, or use Window capture.",
                                )
                                .color(Color32::from_rgb(230, 160, 40)),
                            );
                        }
                        // Share of frames lost so far: suggest what to turn down.
                        let lost = missed + dropped + skipped;
                        if n > 180 && lost * 100 > (n + lost) * 2 {
                            let what = if dropped + skipped >= missed {
                                "The encoder cannot keep up"
                            } else {
                                "The GPU is too busy to grab every frame"
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{what} - after stopping, try Scale 720p, a lower frame rate or a lower bitrate."
                                ))
                                .color(Color32::from_rgb(230, 160, 40)),
                            );
                        }
                    } else {
                        ui.label(RichText::new("Ready").strong());
                        ui.label(muted(
                            ui,
                            &format!(
                                "Press F{} in-game to start or stop - the window can stay minimised.",
                                self.s.hotkey_rec
                            ),
                        ));
                    }
                    if !message.is_empty() {
                        ui.label(RichText::new(&message).color(ui.visuals().warn_fg_color));
                    }
                    ui.horizontal(|ui| {
                        if let Some(p) = crate::log::path() {
                            if ui.small_button("Open log").clicked() {
                                let _ = std::process::Command::new("notepad").arg(p).spawn();
                            }
                        }
                        let speed_running = self.speed.lock().map(|g| g.0).unwrap_or(false);
                        if ui
                            .add_enabled(!recording && !speed_running, egui::Button::new("Speed test").small())
                            .clicked()
                        {
                            // ~15-30 s: run off the UI thread, show the result in this window and in Notepad.
                            if let Ok(mut g) = self.speed.lock() {
                                *g = (true, String::new());
                            }
                            let (state, ctx2) = (self.speed.clone(), ui.ctx().clone());
                            std::thread::spawn(move || {
                                let text = crate::diag::speed_test();
                                crate::log::log(&text);
                                if let Some(p) = crate::diag::save_text("speedtest.txt", &text) {
                                    let _ = std::process::Command::new("notepad").arg(p).spawn();
                                }
                                if let Ok(mut g) = state.lock() {
                                    *g = (false, text);
                                }
                                ctx2.request_repaint();
                            });
                        }
                        if ui.small_button("Hardware report").clicked() {
                            if let Some(p) = crate::diag::write_report() {
                                let _ = std::process::Command::new("notepad").arg(p).spawn();
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        let can = recording || self.config().is_some();
                        let shot_key = if self.s.hotkey_shot == 0 {
                            String::new()
                        } else {
                            format!("  (F{})", self.s.hotkey_shot)
                        };
                        if ui
                            .add_enabled(can, egui::Button::new(format!("Take screenshot{shot_key}")))
                            .clicked()
                        {
                            self.ctl.screenshot();
                        }
                    });
                    let (speed_running, speed_text) = self.speed.lock().map(|g| g.clone()).unwrap_or_default();
                    if speed_running {
                        ui.label(RichText::new("Speed test running... (about 15-30 seconds)").strong());
                        ctx.request_repaint_after(Duration::from_millis(500));
                    } else if !speed_text.is_empty() {
                        ui.separator();
                        ui.label(RichText::new(speed_text.trim()).monospace().size(11.5));
                    }
                    if let Some(p) = saved.as_ref() {
                        ui.separator();
                        ui.label(RichText::new("Last recording").strong());
                        ui.label(muted(ui, p));
                        if ui.button("Show in folder").clicked() {
                            let _ = std::process::Command::new("explorer")
                                .arg(format!("/select,{p}"))
                                .spawn();
                        }
                    }
                });
            });
        });

        // Push the config to the controller (so F9 uses what you see) and persist changes.
        let cfg = self.config();
        if let Ok(mut g) = self.ctl.shared.lock() {
            g.cfg = cfg;
        }
        if self.s != self.saved {
            self.s.save();
            self.saved = self.s.clone();
        }
    }
}
