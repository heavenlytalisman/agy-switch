#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// agy-switch: lists Antigravity profiles under %APPDATA%\Antigravity*,
// labels each with its signed-in Google account, and opens the chosen one.
// GUI only (no console window in release builds).
// Antigravity keeps its login in one shared Windows Credential Manager entry, so profiles
// are launched one at a time and the entry is snapshotted/restored per profile: on close the
// live token is saved to Windows Credential Manager (antigravity-launcher:<profile>), and on
// launch that profile's token is restored.
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

struct Profile {
    name: String,
    dir: PathBuf,
    account: String,
    login: Option<String>,
    label: Option<String>,
    last_used: Option<SystemTime>,
}

impl Profile {
    // What the UI shows: the user's label, else the data-dir name.
    fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }
}

struct Snapshot {
    user: String,
    email: String,
    blob: Vec<u8>,
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        for b in &mut self.blob {
            // SAFETY: `b` is a valid mutable reference to an initialized byte in `self.blob`.
            unsafe { std::ptr::write_volatile(b, 0) };
        }
        std::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
}

fn main() {
    let Some(_instance_guard) = acquire_single_instance() else {
        focus_existing_window();
        return;
    };
    run_gui();
}

// ---------- GUI ----------

struct App {
    profiles: Vec<Profile>,
    status: String,
    running: bool,
    saw_running: bool,
    active: Option<String>,
    pending_switch: Option<(String, Vec<CapturedWindow>)>,
    pending_restore: Option<PendingRestore>,
    managing: bool,
    confirm_delete: Option<String>,
    edit_name: Option<String>,
    edit_text: String,
    focus_edit: bool,
    last_check: Instant,
}

struct PlacedWindow {
    hwnd: isize,
    placed_at: Instant,
    verified: bool,
}

struct PendingRestore {
    windows: Vec<CapturedWindow>,
    placed: Vec<PlacedWindow>,
    last_spawn_try: Option<Instant>,
    deadline: Instant,
    last_step: Instant,
}

impl App {
    fn new() -> Self {
        let running = antigravity_running();
        let mut active = None;
        let mut saw_running = false;
        let mut save_error = None;
        // A launch can outlive this window; keep active.txt while still running,
        // and snapshot + clear it BEFORE discovering profiles if Antigravity has exited.
        if let Some(name) = peek_active() {
            if running {
                active = Some(name);
                saw_running = true;
            } else {
                clear_active();
                if let Err(e) = snapshot_live_credential(&name) {
                    save_error = Some(format!("could not save login for {name}: {e}"));
                }
            }
        }

        let (profiles, mut status) = match discover_profiles() {
            Ok(p) if p.is_empty() => (p, "No profiles yet".to_string()),
            Ok(p) => {
                let n = p.len();
                (p, format_profile_count(n))
            }
            Err(e) => (Vec::new(), format!("error: {e}")),
        };
        if let Some(err) = save_error {
            status = err;
        }

        Self {
            profiles,
            status,
            running,
            saw_running,
            active,
            pending_switch: None,
            pending_restore: None,
            managing: false,
            confirm_delete: None,
            edit_name: None,
            edit_text: String::new(),
            focus_edit: false,
            last_check: Instant::now(),
        }
    }

    fn reload(&mut self) {
        match discover_profiles() {
            Ok(p) => {
                self.status = if p.is_empty() {
                    "No profiles yet".to_string()
                } else {
                    format_profile_count(p.len())
                };
                self.profiles = p;
            }
            Err(e) => self.status = format!("error: {e}"),
        }
    }

    fn open(&mut self, i: usize) {
        if antigravity_running() {
            self.running = true;
            self.status = "Close Antigravity before opening another profile".to_string();
            return;
        }
        let name = self.profiles[i].name.clone();
        let display = self.profiles[i].display().to_string();
        let restored = restore_snapshot(&name);
        if !restored && should_clear_live_for_unsaved(&self.profiles[i].account, cred_read().as_ref()) {
            clear_live_credential();
        }
        let p = &self.profiles[i];
        self.status = match launch(p) {
            Ok(()) => {
                self.running = true;
                self.saw_running = false;
                self.active = Some(name.clone());
                set_active(&name);
                if restored {
                    format!("Launched {display} with saved login")
                } else {
                    format!("Launched {display} — sign in, then close Antigravity to save login")
                }
            }
            Err(e) => format!("error: {e}"),
        };
    }

    fn switch_to(&mut self, i: usize) {
        let name = self.profiles[i].name.clone();
        let display = self.profiles[i].display().to_string();
        let windows: Vec<CapturedWindow> = list_antigravity_windows()
            .into_iter()
            .map(|(_, win)| win)
            .collect();
        let desktop_note = windows
            .first()
            .and_then(|w| w.desktop_id)
            .and_then(|id| virtual_desktop_number(&id))
            .map(|n| format!(" (Desktop {n})"))
            .unwrap_or_default();
        self.pending_restore = None;
        self.pending_switch = Some((name, windows));
        let n = close_all_antigravity();
        self.status = if n == 0 {
            format!("Waiting for Antigravity to exit before opening {display}{desktop_note}")
        } else {
            let noun = if n == 1 { "window" } else { "windows" };
            format!("Switching to {display}{desktop_note} — closing {n} {noun}")
        };
    }

    fn step_restore(&mut self) {
        let Some(r) = self.pending_restore.as_mut() else {
            return;
        };
        if Instant::now() >= r.deadline {
            self.pending_restore = None;
            return;
        }
        if r.last_step.elapsed() < Duration::from_millis(250) {
            return;
        }
        r.last_step = Instant::now();
        for (hwnd, _) in list_antigravity_windows() {
            if !r.placed.iter().any(|p| p.hwnd == hwnd) && r.placed.len() < r.windows.len() {
                let idx = r.placed.len();
                apply_window_bounds(hwnd, &r.windows[idx]);
                r.placed.push(PlacedWindow {
                    hwnd,
                    placed_at: Instant::now(),
                    verified: false,
                });
            }
        }
        // Re-check once after 750ms in case Electron overwrote bounds during startup.
        for (idx, p) in r.placed.iter_mut().enumerate() {
            if !p.verified && p.placed_at.elapsed() >= Duration::from_millis(750) {
                if !window_matches_target(p.hwnd, &r.windows[idx]) {
                    apply_window_bounds(p.hwnd, &r.windows[idx]);
                }
                p.verified = true;
            }
        }
        if r.placed.len() >= r.windows.len() && r.placed.iter().all(|p| p.verified) {
            self.pending_restore = None;
            return;
        }
        // Antigravity ignores --new-window on second-instance; extra windows open via Ctrl+Shift+N
        // once Window 1's language server has booted (~1.5s after appearing).
        if let Some(first) = r.placed.first() {
            let ready = first.placed_at.elapsed() >= Duration::from_millis(1500);
            let cooldown_ok = r
                .last_spawn_try
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(1500));
            if r.placed.len() < r.windows.len() && ready && cooldown_ok {
                trigger_new_window(first.hwnd);
                r.last_spawn_try = Some(Instant::now());
            }
        }
    }

    fn new_profile(&mut self) {
        if antigravity_running() {
            self.running = true;
            self.status = "Close Antigravity before creating a new profile".to_string();
            return;
        }
        let msg = match create_new_profile(&self.profiles) {
            Ok(name) => {
                self.running = true;
                self.saw_running = false;
                self.active = Some(name.clone());
                set_active(&name);
                format!("Launched {name} — sign in, then close Antigravity to save login")
            }
            Err(e) => format!("error: {e}"),
        };
        self.reload();
        self.status = msg;
    }

    fn delete_profile(&mut self, name: &str) {
        self.confirm_delete = None;
        if antigravity_running() {
            self.running = true;
            self.status = "Close Antigravity before deleting a profile".to_string();
            return;
        }
        let result = remove_profile_data(name);
        self.reload();
        self.status = match result {
            Ok(()) => format!("Deleted {name}"),
            Err(e) => format!("could not delete {name}: {e}"),
        };
    }

    fn begin_rename(&mut self, i: usize) {
        self.confirm_delete = None;
        self.edit_name = Some(self.profiles[i].name.clone());
        self.edit_text = self.profiles[i].display().to_string();
        self.focus_edit = true;
    }

    fn save_rename(&mut self) {
        let Some(name) = self.edit_name.take() else {
            return;
        };
        self.focus_edit = false;
        let label = sanitize_label(&self.edit_text);
        let cleared = label.is_empty() || label == name;
        let result = write_label(&name, &label);
        self.reload();
        self.status = match result {
            Ok(()) if cleared => format!("Reset name for {name}"),
            Ok(()) => format!("Renamed {name} to {label}"),
            Err(e) => format!("could not rename {name}: {e}"),
        };
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut eframe::egui::Ui, _frame: &mut eframe::Frame) {
        use eframe::egui;
        let mut open_idx = None;
        let mut switch_idx = None;
        let mut do_refresh = false;
        let mut do_new = false;
        let mut toggle_manage = false;
        let mut do_close_all = false;
        let mut cancel_switch = false;
        let mut confirm_idx = None;
        let mut cancel_delete = false;
        let mut delete_idx = None;
        let mut rename_idx = None;
        let mut rename_save = false;
        let mut rename_cancel = false;

        // Re-check once a second: unlock on exit, save the live login, and complete pending switches.
        if self.last_check.elapsed() >= Duration::from_secs(1) {
            let now_running = antigravity_running();
            self.running = now_running;
            if now_running && !self.saw_running {
                self.saw_running = true;
                if let Some(name) = &self.active {
                    set_active(name);
                }
            }
            if !now_running && (self.saw_running || self.pending_switch.is_some()) {
                self.saw_running = false;
                let saved = self
                    .active
                    .take()
                    .map(|name| (name.clone(), snapshot_live_credential(&name)));
                clear_active();
                self.reload();
                if let Some((target, windows)) = self.pending_switch.take() {
                    if let Some(idx) = self.profiles.iter().position(|p| p.name == target) {
                        let target_dir = self.profiles[idx].dir.clone();
                        if let Some(first) = windows.first() {
                            if let Some(desktop_id) = first.desktop_id {
                                switch_to_virtual_desktop(&desktop_id);
                            }
                            let _ = fs::write(
                                target_dir.join("window_state.json"),
                                window_state_json(first),
                            );
                        }
                        self.open(idx);
                        if self.running && !windows.is_empty() {
                            self.pending_restore = Some(PendingRestore {
                                windows,
                                placed: Vec::new(),
                                last_spawn_try: None,
                                deadline: Instant::now() + Duration::from_secs(20),
                                last_step: Instant::now(),
                            });
                        }
                    } else {
                        self.status = format!("Could not find profile {target} to switch to");
                    }
                } else if let Some((name, Err(e))) = saved {
                    self.status = format!("could not save login for {name}: {e}");
                } else if let Some((name, Ok(()))) = saved {
                    self.status = format!("Saved login for {name}");
                }
            }
            self.last_check = Instant::now();
        }
        if self.pending_restore.is_some() {
            self.step_restore();
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        } else {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        let can_launch = !self.running;

        // Docked footer status bar (36px = 9 * 4px, deepest graphite surface)
        egui::Panel::bottom("footer_status_bar")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(36.0)
            .frame(
                egui::Frame::new()
                    .fill(GRAPHITE_DEEP)
                    .inner_margin(egui::Margin::symmetric(20, 8)),
            )
            .show(ui, |ui| {
                let top_rect = ui.max_rect();
                ui.painter().line_segment(
                    [
                        egui::pos2(top_rect.left() - 20.0, top_rect.top() - 8.0),
                        egui::pos2(top_rect.right() + 20.0, top_rect.top() - 8.0),
                    ],
                    egui::Stroke::new(1.0, HAIRLINE),
                );
                let footer_text = format_footer_status(self.profiles.len(), &self.status);
                let is_err = self.status.starts_with("error:")
                    || self.status.starts_with("could not");
                let text_color = if is_err {
                    SEMANTIC_NEGATIVE
                } else {
                    TEXT_MUTED
                };
                let footer_w = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(footer_w, 20.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(footer_text)
                                    .font(font_mono(12.0))
                                    .color(text_color),
                            )
                            .truncate(),
                        );
                    },
                );
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(GRAPHITE_BG)
                    .inner_margin(egui::Margin {
                        left: 20,
                        right: 20,
                        top: 20,
                        bottom: 16,
                    }),
            )
            .show(ui, |ui| {
                // 1. Header Bar (32px height, 8px control spacing)
                let header_w = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(header_w, 32.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if styled_button(
                            ui,
                            "Manage",
                            ButtonKind::Secondary {
                                active: self.managing,
                                radius: 8,
                            },
                            egui::vec2(72.0, 32.0),
                            true,
                        )
                        .clicked()
                        {
                            toggle_manage = true;
                        }
                        if styled_button(
                            ui,
                            "Refresh",
                            ButtonKind::Secondary {
                                active: false,
                                radius: 8,
                            },
                            egui::vec2(72.0, 32.0),
                            true,
                        )
                        .clicked()
                        {
                            do_refresh = true;
                        }
                        let new_resp = styled_button(
                            ui,
                            "New profile",
                            ButtonKind::Primary {
                                with_plus: true,
                                radius: 8,
                            },
                            egui::vec2(116.0, 32.0),
                            can_launch,
                        );
                        if new_resp.clicked() {
                            do_new = true;
                        } else if !can_launch {
                            new_resp.on_hover_text(
                                "Close Antigravity before creating a new profile",
                            );
                        }

                        ui.with_layout(
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(WINDOW_TITLE)
                                            .font(font_semibold(16.0))
                                            .color(TEXT_PRIMARY),
                                    )
                                    .truncate(),
                                );
                            },
                        );
                    },
                );

                ui.add_space(16.0);

                // 2. Running Interlock Bar (44px total height = 28px inner + 2 * 8px padding)
                if self.running {
                    egui::Frame::new()
                        .fill(WARNING_SURFACE)
                        .stroke(egui::Stroke::new(1.0, WARNING_HAIRLINE))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            let banner_w = ui.available_width();
                            ui.allocate_ui_with_layout(
                                egui::vec2(banner_w, 28.0),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if self.pending_switch.is_some() {
                                        if styled_button(
                                            ui,
                                            "Cancel",
                                            ButtonKind::Secondary {
                                                active: false,
                                                radius: 6,
                                            },
                                            egui::vec2(72.0, 28.0),
                                            true,
                                        )
                                        .clicked()
                                        {
                                            cancel_switch = true;
                                        }
                                    } else if styled_button(
                                        ui,
                                        "Close all",
                                        ButtonKind::Secondary {
                                            active: false,
                                            radius: 6,
                                        },
                                        egui::vec2(76.0, 28.0),
                                        true,
                                    )
                                    .clicked()
                                    {
                                        do_close_all = true;
                                    }

                                    ui.with_layout(
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            paint_warning_icon(ui);
                                            let msg = if self.pending_switch.is_some() {
                                                "Switching profile — waiting for Antigravity to exit"
                                            } else {
                                                "Antigravity is running — switch below or close all"
                                            };
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(msg)
                                                        .font(font_regular(13.0))
                                                        .color(SEMANTIC_WARNING),
                                                )
                                                .truncate(),
                                            );
                                        },
                                    );
                                },
                            );
                        });
                    ui.add_space(12.0);
                }

                // 3. Profile Slot List
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.profiles.is_empty() {
                            egui::Frame::new()
                                .fill(GRAPHITE_CARD)
                                .stroke(egui::Stroke::new(1.0, HAIRLINE))
                                .corner_radius(egui::CornerRadius::same(12))
                                .inner_margin(egui::Margin::symmetric(20, 24))
                                .show(ui, |ui| {
                                    let empty_w = ui.available_width();
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(empty_w, 44.0),
                                        egui::Layout::top_down(egui::Align::LEFT),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.y = 4.0;
                                            ui.label(
                                                egui::RichText::new("No profiles yet")
                                                    .font(font_semibold(14.0))
                                                    .color(TEXT_PRIMARY),
                                            );
                                            ui.label(
                                                egui::RichText::new(
                                                    "Use New profile to sign in with a separate Google account",
                                                )
                                                .font(font_regular(13.0))
                                                .color(TEXT_MUTED),
                                            );
                                        },
                                    );
                                });
                            return;
                        }

                        for (i, p) in self.profiles.iter().enumerate() {
                            let confirming =
                                self.confirm_delete.as_deref() == Some(p.name.as_str());
                            let editing = self.edit_name.as_deref() == Some(p.name.as_str());
                            let is_active = self.running
                                && self.active.as_deref() == Some(p.name.as_str());

                            let card_fill = if is_active {
                                GRAPHITE_CARD_ACTIVE
                            } else {
                                GRAPHITE_CARD
                            };
                            let border_color = if confirming {
                                egui::Color32::from_rgba_unmultiplied(229, 72, 77, 96)
                            } else if editing {
                                HAIRLINE_FOCUS
                            } else if is_active {
                                egui::Color32::from_rgba_unmultiplied(76, 195, 138, 72)
                            } else {
                                HAIRLINE
                            };

                            let card_resp = egui::Frame::new()
                                .fill(card_fill)
                                .stroke(egui::Stroke::new(1.0, border_color))
                                .corner_radius(egui::CornerRadius::same(12))
                                .inner_margin(egui::Margin::symmetric(16, 12))
                                .show(ui, |ui| {
                                    let card_w = ui.available_width();
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(card_w, 44.0),
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 8.0;
                                            if confirming {
                                                if styled_button(
                                                    ui,
                                                    "Delete",
                                                    ButtonKind::DangerSolid { radius: 6 },
                                                    egui::vec2(68.0, 32.0),
                                                    true,
                                                )
                                                .clicked()
                                                {
                                                    delete_idx = Some(i);
                                                }
                                                if styled_button(
                                                    ui,
                                                    "Cancel",
                                                    ButtonKind::Secondary {
                                                        active: false,
                                                        radius: 6,
                                                    },
                                                    egui::vec2(68.0, 32.0),
                                                    true,
                                                )
                                                .clicked()
                                                {
                                                    cancel_delete = true;
                                                }
                                            } else if editing {
                                                if styled_button(
                                                    ui,
                                                    "Save",
                                                    ButtonKind::Primary {
                                                        with_plus: false,
                                                        radius: 6,
                                                    },
                                                    egui::vec2(64.0, 32.0),
                                                    true,
                                                )
                                                .clicked()
                                                {
                                                    rename_save = true;
                                                }
                                                if styled_button(
                                                    ui,
                                                    "Cancel",
                                                    ButtonKind::Secondary {
                                                        active: false,
                                                        radius: 6,
                                                    },
                                                    egui::vec2(68.0, 32.0),
                                                    true,
                                                )
                                                .clicked()
                                                {
                                                    rename_cancel = true;
                                                }
                                            } else if self.managing {
                                                if styled_button(
                                                    ui,
                                                    "Rename",
                                                    ButtonKind::Secondary {
                                                        active: false,
                                                        radius: 6,
                                                    },
                                                    egui::vec2(68.0, 32.0),
                                                    can_launch,
                                                )
                                                .clicked()
                                                {
                                                    rename_idx = Some(i);
                                                }
                                                if styled_button(
                                                    ui,
                                                    "Delete",
                                                    ButtonKind::DangerSubtle { radius: 6 },
                                                    egui::vec2(68.0, 32.0),
                                                    can_launch,
                                                )
                                                .clicked()
                                                {
                                                    confirm_idx = Some(i);
                                                }
                                            } else if self.running {
                                                let label =
                                                    if is_active { "Running" } else { "Switch" };
                                                if styled_button(
                                                    ui,
                                                    label,
                                                    ButtonKind::Secondary {
                                                        active: false,
                                                        radius: 6,
                                                    },
                                                    egui::vec2(72.0, 32.0),
                                                    !is_active,
                                                )
                                                .clicked()
                                                {
                                                    switch_idx = Some(i);
                                                }
                                            } else if styled_button(
                                                ui,
                                                "Open",
                                                ButtonKind::Secondary {
                                                    active: false,
                                                    radius: 6,
                                                },
                                                egui::vec2(72.0, 32.0),
                                                true,
                                            )
                                            .clicked()
                                            {
                                                open_idx = Some(i);
                                            }

                                            ui.with_layout(
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.spacing_mut().item_spacing.x = 12.0;
                                                    // Signature: machined KVM slot keycap (01, 02, ...)
                                                    paint_slot_keycap(ui, i + 1, is_active);

                                                    let text_col_w = ui.available_width();
                                                    ui.allocate_ui_with_layout(
                                                        egui::vec2(text_col_w, 40.0),
                                                        egui::Layout::top_down(egui::Align::LEFT),
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.y = 4.0;
                                                            ui.allocate_ui_with_layout(
                                                                egui::vec2(text_col_w, 18.0),
                                                                egui::Layout::left_to_right(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    ui.spacing_mut()
                                                                        .item_spacing
                                                                        .x = 8.0;
                                                                    ui.label(
                                                                        egui::RichText::new(
                                                                            p.display(),
                                                                        )
                                                                        .font(font_semibold(14.0))
                                                                        .color(TEXT_PRIMARY),
                                                                    );
                                                                    if let Some(last_used) =
                                                                        p.last_used
                                                                    {
                                                                        let ago =
                                                                            format_relative_time(
                                                                                last_used,
                                                                                SystemTime::now(),
                                                                            );
                                                                        ui.label(
                                                                            egui::RichText::new(
                                                                                ago,
                                                                            )
                                                                            .font(font_mono(12.0))
                                                                            .color(TEXT_MUTED),
                                                                        );
                                                                    }
                                                                    if is_active {
                                                                        paint_vault_led(ui, true);
                                                                        ui.label(
                                                                            egui::RichText::new(
                                                                                "Active",
                                                                            )
                                                                            .font(font_mono(12.0))
                                                                            .color(
                                                                                SEMANTIC_POSITIVE,
                                                                            ),
                                                                        );
                                                                    }
                                                                },
                                                            );

                                                            if editing {
                                                                let edit_w = (text_col_w - 8.0)
                                                                    .clamp(120.0, 224.0);
                                                                let response = ui.add(
                                                                    egui::TextEdit::singleline(
                                                                        &mut self.edit_text,
                                                                    )
                                                                    .desired_width(edit_w)
                                                                    .font(font_regular(13.0))
                                                                    .hint_text("Profile label"),
                                                                );
                                                                if self.focus_edit {
                                                                    response.request_focus();
                                                                    self.focus_edit = false;
                                                                }
                                                                if ui.input(|inp| {
                                                                    inp.key_pressed(
                                                                        egui::Key::Escape,
                                                                    )
                                                                }) {
                                                                    rename_cancel = true;
                                                                } else if response.lost_focus()
                                                                    && ui.input(|inp| {
                                                                        inp.key_pressed(
                                                                            egui::Key::Enter,
                                                                        )
                                                                    })
                                                                {
                                                                    rename_save = true;
                                                                }
                                                            } else if confirming {
                                                                ui.allocate_ui_with_layout(
                                                                    egui::vec2(text_col_w, 18.0),
                                                                    egui::Layout::left_to_right(
                                                                        egui::Align::Center,
                                                                    ),
                                                                    |ui| {
                                                                        ui.label(
                                                                            egui::RichText::new(
                                                                                "Delete this profile and its saved login?",
                                                                            )
                                                                            .font(font_regular(
                                                                                13.0,
                                                                            ))
                                                                            .color(
                                                                                SEMANTIC_NEGATIVE,
                                                                            ),
                                                                        );
                                                                    },
                                                                );
                                                            } else {
                                                                let (account_str, vault_str, armed) =
                                                                    card_login_parts(
                                                                        &p.account,
                                                                        p.login.as_deref(),
                                                                    );
                                                                ui.allocate_ui_with_layout(
                                                                    egui::vec2(text_col_w, 18.0),
                                                                    egui::Layout::left_to_right(
                                                                        egui::Align::Center,
                                                                    ),
                                                                    |ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .x = 6.0;
                                                                        ui.add(
                                                                            egui::Label::new(
                                                                                egui::RichText::new(
                                                                                    account_str,
                                                                                )
                                                                                .font(font_mono(
                                                                                    12.0,
                                                                                ))
                                                                                .color(
                                                                                    TEXT_SECONDARY,
                                                                                ),
                                                                            )
                                                                            .truncate(),
                                                                        );
                                                                        ui.label(
                                                                            egui::RichText::new(
                                                                                "·",
                                                                            )
                                                                            .font(font_mono(12.0))
                                                                            .color(TEXT_MUTED),
                                                                        );
                                                                        paint_vault_led(ui, armed);
                                                                        ui.add(
                                                                            egui::Label::new(
                                                                                egui::RichText::new(
                                                                                    vault_str,
                                                                                )
                                                                                .font(font_mono(
                                                                                    12.0,
                                                                                ))
                                                                                .color(if armed {
                                                                                    TEXT_SECONDARY
                                                                                } else {
                                                                                    TEXT_MUTED
                                                                                }),
                                                                            )
                                                                            .truncate(),
                                                                        );
                                                                    },
                                                                );
                                                            }
                                                        },
                                                    );
                                                },
                                            );
                                        },
                                    );
                                });

                            // Subtle top-edge specular hairline on active running card
                            if is_active {
                                let r = card_resp.response.rect;
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(r.left() + 12.0, r.top() + 1.0),
                                        egui::pos2(r.right() - 12.0, r.top() + 1.0),
                                    ],
                                    egui::Stroke::new(1.0, SPECULAR_TOP),
                                );
                            }

                            ui.add_space(8.0);
                        }
                    });
            });

        if cancel_switch {
            self.pending_switch = None;
            self.status = "Switch cancelled".to_string();
        }
        if do_close_all {
            self.pending_switch = None;
            let n = close_all_antigravity();
            self.status = if n == 0 {
                "No Antigravity windows to close".to_string()
            } else {
                let noun = if n == 1 { "window" } else { "windows" };
                format!("Closing {n} Antigravity {noun}")
            };
        }
        if do_refresh {
            self.reload();
        }
        if do_new {
            self.pending_switch = None;
            self.new_profile();
        }
        if toggle_manage {
            self.managing = !self.managing;
            self.pending_switch = None;
            self.confirm_delete = None;
            self.edit_name = None;
            self.focus_edit = false;
        }
        if cancel_delete {
            self.confirm_delete = None;
        }
        if rename_cancel {
            self.edit_name = None;
            self.focus_edit = false;
        }
        if let Some(i) = confirm_idx {
            self.edit_name = None;
            self.focus_edit = false;
            self.confirm_delete = Some(self.profiles[i].name.clone());
        }
        if let Some(i) = rename_idx {
            self.begin_rename(i);
        }
        if rename_save {
            self.save_rename();
        }
        if let Some(i) = delete_idx {
            let name = self.profiles[i].name.clone();
            self.delete_profile(&name);
        }
        if let Some(i) = switch_idx {
            self.switch_to(i);
        }
        if let Some(i) = open_idx {
            self.open(i);
        }
    }
}

const WINDOW_TITLE: &str = "Antigravity Launcher";

// ---------- UI system (unslop methodology by Damir Sokolovsky / @heydamir, CC BY 4.0) ----------

// Neutral Graphite Dark ramp
const GRAPHITE_DEEP: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(15, 15, 16); // #0f0f10
const GRAPHITE_BG: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(20, 20, 21); // #141415
const GRAPHITE_CARD: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(25, 25, 27); // #19191b
const GRAPHITE_CARD_ACTIVE: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(30, 30, 33); // #1e1e21
const GRAPHITE_RAISED: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(35, 35, 37); // #232325
const GRAPHITE_HOVER: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(44, 44, 47); // #2c2c2f

// Hairlines & subtle top specular highlight (premultiplied RGBA)
const HAIRLINE: eframe::egui::Color32 =
    eframe::egui::Color32::from_rgba_premultiplied(19, 19, 19, 20); // ~8% primary text
const HAIRLINE_HOVER: eframe::egui::Color32 =
    eframe::egui::Color32::from_rgba_premultiplied(33, 33, 33, 36); // ~14%
const HAIRLINE_FOCUS: eframe::egui::Color32 =
    eframe::egui::Color32::from_rgba_premultiplied(100, 100, 100, 108); // ~42%
const SPECULAR_TOP: eframe::egui::Color32 =
    eframe::egui::Color32::from_rgba_premultiplied(22, 22, 22, 22);

// Strictly three text roles
const TEXT_PRIMARY: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(237, 237, 237); // #ededed
const TEXT_SECONDARY: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(161, 161, 166); // #a1a1a6
const TEXT_MUTED: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(133, 133, 139); // #85858b

// Semantic state colors (toned to sit inside Graphite)
const SEMANTIC_POSITIVE: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(76, 195, 138); // #4cc38a
const SEMANTIC_NEGATIVE: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(229, 72, 77); // #e5484d
const SEMANTIC_WARNING: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(212, 155, 75); // #d49b4b
const WARNING_SURFACE: eframe::egui::Color32 = eframe::egui::Color32::from_rgb(26, 24, 20);
const WARNING_HAIRLINE: eframe::egui::Color32 =
    eframe::egui::Color32::from_rgba_premultiplied(40, 29, 14, 48);

const FONT_SEMIBOLD_FAMILY: &str = "Semibold";

fn font_regular(size: f32) -> eframe::egui::FontId {
    eframe::egui::FontId::proportional(size)
}

fn font_semibold(size: f32) -> eframe::egui::FontId {
    eframe::egui::FontId::new(
        size,
        eframe::egui::FontFamily::Name(FONT_SEMIBOLD_FAMILY.into()),
    )
}

fn font_mono(size: f32) -> eframe::egui::FontId {
    eframe::egui::FontId::monospace(size)
}

fn configure_fonts(ctx: &eframe::egui::Context) {
    use eframe::egui;
    use std::sync::Arc;

    let mut defs = egui::FontDefinitions::default();
    let windir = env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let fonts_dir = PathBuf::from(windir).join("Fonts");

    if let Ok(bytes) = fs::read(fonts_dir.join("segoeui.ttf")) {
        defs.font_data.insert(
            "segoe_regular".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        if let Some(list) = defs.families.get_mut(&egui::FontFamily::Proportional) {
            list.insert(0, "segoe_regular".to_string());
        }
    }

    // Register real 600-weight Semibold family with proportional fallbacks
    let mut semibold_chain = defs
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if let Ok(bytes) = fs::read(fonts_dir.join("seguisb.ttf")) {
        defs.font_data.insert(
            "segoe_semibold".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        semibold_chain.insert(0, "segoe_semibold".to_string());
    }
    defs.families.insert(
        egui::FontFamily::Name(FONT_SEMIBOLD_FAMILY.into()),
        semibold_chain,
    );

    // Tabular monospace font (Cascadia Mono -> Consolas fallback)
    let mono_candidates = ["CascadiaMono.ttf", "consola.ttf"];
    for file in mono_candidates {
        if let Ok(bytes) = fs::read(fonts_dir.join(file)) {
            defs.font_data.insert(
                "win_mono".to_string(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            if let Some(list) = defs.families.get_mut(&egui::FontFamily::Monospace) {
                list.insert(0, "win_mono".to_string());
            }
            break;
        }
    }

    ctx.set_fonts(defs);
}

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary { with_plus: bool, radius: u8 },
    Secondary { active: bool, radius: u8 },
    DangerSubtle { radius: u8 },
    DangerSolid { radius: u8 },
}

fn configure_theme(ctx: &eframe::egui::Context) {
    use eframe::egui;
    let mut visuals = egui::Visuals::dark();

    visuals.panel_fill = GRAPHITE_BG;
    visuals.window_fill = GRAPHITE_BG;
    visuals.extreme_bg_color = GRAPHITE_DEEP;
    visuals.faint_bg_color = GRAPHITE_CARD;

    visuals.widgets.noninteractive.bg_fill = GRAPHITE_CARD;
    visuals.widgets.noninteractive.weak_bg_fill = GRAPHITE_CARD;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, HAIRLINE);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = GRAPHITE_DEEP;
    visuals.widgets.inactive.weak_bg_fill = GRAPHITE_RAISED;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, HAIRLINE);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = GRAPHITE_DEEP;
    visuals.widgets.hovered.weak_bg_fill = GRAPHITE_HOVER;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, HAIRLINE_HOVER);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = GRAPHITE_DEEP;
    visuals.widgets.active.weak_bg_fill = GRAPHITE_RAISED;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, HAIRLINE_FOCUS);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.active.expansion = 0.0;

    visuals.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(237, 237, 237, 40);
    visuals.selection.stroke = egui::Stroke::new(1.0, TEXT_PRIMARY);

    ctx.all_styles_mut(|style| {
        style.visuals = visuals.clone();
        style.animation_time = 0.14; // 140ms hover/press transitions
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.scroll.floating = true;
    });
}

fn lerp_color(a: eframe::egui::Color32, b: eframe::egui::Color32, t: f32) -> eframe::egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    eframe::egui::Color32::from_rgba_premultiplied(
        mix(a[0], b[0]),
        mix(a[1], b[1]),
        mix(a[2], b[2]),
        mix(a[3], b[3]),
    )
}

fn styled_button(
    ui: &mut eframe::egui::Ui,
    label: &str,
    kind: ButtonKind,
    min_size: eframe::egui::Vec2,
    enabled: bool,
) -> eframe::egui::Response {
    use eframe::egui::{self, Color32};

    let is_primary = matches!(kind, ButtonKind::Primary { .. });
    let font_id = if is_primary {
        font_semibold(13.0)
    } else {
        font_regular(13.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_id.clone(), Color32::WHITE);
    let has_plus = matches!(kind, ButtonKind::Primary { with_plus: true, .. });
    let icon_extra = if has_plus { 24.0 } else { 0.0 }; // 16px icon box + 8px gap
    let desired = egui::vec2(
        (galley.size().x + icon_extra + 24.0).max(min_size.x),
        min_size.y,
    );
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(desired, sense);
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let hovered = enabled && response.hovered();
    let focused = enabled && response.has_focus();
    let pressed = enabled && response.is_pointer_button_down_on();
    let hover_t = ui
        .ctx()
        .animate_bool_responsive(response.id.with("hover"), hovered);

    if ui.is_rect_visible(rect) {
        let (base_fill, hov_fill, base_border, hov_border, text_color, radius, show_specular) =
            match kind {
                ButtonKind::Primary { radius, .. } => {
                    if !enabled {
                        (
                            GRAPHITE_RAISED,
                            GRAPHITE_RAISED,
                            HAIRLINE,
                            HAIRLINE,
                            TEXT_MUTED,
                            radius,
                            false,
                        )
                    } else if pressed {
                        (
                            Color32::from_rgb(216, 216, 220),
                            Color32::from_rgb(216, 216, 220),
                            Color32::TRANSPARENT,
                            Color32::TRANSPARENT,
                            GRAPHITE_BG,
                            radius,
                            false,
                        )
                    } else {
                        (
                            TEXT_PRIMARY,
                            Color32::WHITE,
                            Color32::TRANSPARENT,
                            Color32::TRANSPARENT,
                            GRAPHITE_BG,
                            radius,
                            false,
                        )
                    }
                }
                ButtonKind::Secondary { active, radius } => {
                    if !enabled {
                        (
                            GRAPHITE_CARD,
                            GRAPHITE_CARD,
                            HAIRLINE,
                            HAIRLINE,
                            TEXT_MUTED,
                            radius,
                            false,
                        )
                    } else if active {
                        (
                            Color32::from_rgb(44, 44, 48),
                            Color32::from_rgb(52, 52, 56),
                            HAIRLINE_HOVER,
                            HAIRLINE_FOCUS,
                            TEXT_PRIMARY,
                            radius,
                            true,
                        )
                    } else if pressed {
                        (
                            GRAPHITE_CARD_ACTIVE,
                            GRAPHITE_CARD_ACTIVE,
                            HAIRLINE_HOVER,
                            HAIRLINE_HOVER,
                            TEXT_PRIMARY,
                            radius,
                            false,
                        )
                    } else {
                        (
                            GRAPHITE_RAISED,
                            GRAPHITE_HOVER,
                            HAIRLINE,
                            HAIRLINE_HOVER,
                            TEXT_PRIMARY,
                            radius,
                            true,
                        )
                    }
                }
                ButtonKind::DangerSubtle { radius } => {
                    if !enabled {
                        (
                            GRAPHITE_CARD,
                            GRAPHITE_CARD,
                            HAIRLINE,
                            HAIRLINE,
                            TEXT_MUTED,
                            radius,
                            false,
                        )
                    } else {
                        (
                            GRAPHITE_RAISED,
                            Color32::from_rgb(46, 26, 28),
                            HAIRLINE,
                            Color32::from_rgba_unmultiplied(229, 72, 77, 92),
                            if hovered {
                                SEMANTIC_NEGATIVE
                            } else {
                                TEXT_SECONDARY
                            },
                            radius,
                            true,
                        )
                    }
                }
                ButtonKind::DangerSolid { radius } => (
                    Color32::from_rgb(186, 52, 57),
                    Color32::from_rgb(208, 62, 67),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 44),
                    TEXT_PRIMARY,
                    radius,
                    false,
                ),
            };

        let fill = lerp_color(base_fill, hov_fill, hover_t);
        let border = if focused {
            HAIRLINE_FOCUS
        } else {
            lerp_color(base_border, hov_border, hover_t)
        };

        let cr = egui::CornerRadius::same(radius);
        let painter = ui.painter();
        painter.rect_filled(rect, cr, fill);
        if border != Color32::TRANSPARENT {
            painter.rect_stroke(
                rect,
                cr,
                egui::Stroke::new(1.0, border),
                egui::StrokeKind::Inside,
            );
        }
        if show_specular {
            let inset = (radius as f32).max(4.0);
            painter.line_segment(
                [
                    egui::pos2(rect.left() + inset, rect.top() + 1.0),
                    egui::pos2(rect.right() - inset, rect.top() + 1.0),
                ],
                egui::Stroke::new(1.0, SPECULAR_TOP),
            );
        }

        let colored_galley =
            painter.layout_no_wrap(label.to_string(), font_id, text_color);
        if has_plus {
            // 16x16 uniform icon box + 8px gap to label, 1.5px stroke
            let total_w = 16.0 + 6.0 + colored_galley.size().x;
            let start_x = rect.center().x - total_w * 0.5;
            let cy = rect.center().y;
            let pcx = start_x + 8.0;
            let stroke = egui::Stroke::new(1.5, text_color);
            painter.line_segment([egui::pos2(pcx - 4.5, cy), egui::pos2(pcx + 4.5, cy)], stroke);
            painter.line_segment([egui::pos2(pcx, cy - 4.5), egui::pos2(pcx, cy + 4.5)], stroke);
            let text_pos = egui::pos2(
                start_x + 22.0,
                cy - colored_galley.size().y * 0.5,
            );
            painter.galley(text_pos, colored_galley, text_color);
        } else {
            let text_pos = egui::pos2(
                rect.center().x - colored_galley.size().x * 0.5,
                rect.center().y - colored_galley.size().y * 0.5,
            );
            painter.galley(text_pos, colored_galley, text_color);
        }
    }

    response
}

// Uniform 16x16 line icon, 1.5px stroke, matching warning text role color
fn paint_warning_icon(ui: &mut eframe::egui::Ui) {
    use eframe::egui;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let stroke = egui::Stroke::new(1.5, SEMANTIC_WARNING);
    let top = egui::pos2(rect.center().x, rect.top() + 2.0);
    let br = egui::pos2(rect.right() - 1.5, rect.bottom() - 2.0);
    let bl = egui::pos2(rect.left() + 1.5, rect.bottom() - 2.0);
    painter.line_segment([top, br], stroke);
    painter.line_segment([br, bl], stroke);
    painter.line_segment([bl, top], stroke);

    let cx = rect.center().x;
    painter.line_segment(
        [
            egui::pos2(cx, rect.top() + 6.5),
            egui::pos2(cx, rect.top() + 10.0),
        ],
        stroke,
    );
    painter.circle_filled(egui::pos2(cx, rect.top() + 12.2), 0.85, SEMANTIC_WARNING);
}

// Credential-vault LED indicator: solid green when armed, quiet hollow ring when empty
fn paint_vault_led(ui: &mut eframe::egui::Ui, armed: bool) {
    use eframe::egui;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 16.0), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    if armed {
        ui.painter()
            .circle_filled(rect.center(), 3.0, SEMANTIC_POSITIVE);
    } else {
        ui.painter().circle_stroke(
            rect.center(),
            2.5,
            egui::Stroke::new(1.0, TEXT_MUTED),
        );
    }
}

// Signature detail: machined KVM hardware slot keycap (36x36, 6px nested radius, tabular mono index)
fn paint_slot_keycap(ui: &mut eframe::egui::Ui, slot_number: usize, is_active: bool) {
    use eframe::egui;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let cr = egui::CornerRadius::same(6);
    let fill = if is_active {
        egui::Color32::from_rgb(26, 38, 32)
    } else {
        GRAPHITE_RAISED
    };
    let border = if is_active {
        egui::Color32::from_rgba_unmultiplied(76, 195, 138, 88)
    } else {
        HAIRLINE
    };
    painter.rect_filled(rect, cr, fill);
    painter.rect_stroke(
        rect,
        cr,
        egui::Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            egui::pos2(rect.left() + 5.0, rect.top() + 1.0),
            egui::pos2(rect.right() - 5.0, rect.top() + 1.0),
        ],
        egui::Stroke::new(1.0, SPECULAR_TOP),
    );

    let label = format_slot_number(slot_number);
    let ink = if is_active {
        SEMANTIC_POSITIVE
    } else {
        TEXT_SECONDARY
    };
    let galley = painter.layout_no_wrap(label, font_mono(12.0), ink);
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(pos, galley, ink);
}

fn format_slot_number(slot_number: usize) -> String {
    format!("{slot_number:02}")
}

// Flat dark-graphite app window mark (no hue gradients or glows)
fn build_app_icon() -> eframe::egui::IconData {
    let width: u32 = 32;
    let height: u32 = 32;
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    let half = 15.5_f32;
    let box_half = 14.0_f32;
    let corner_r = 6.0_f32;

    for y in 0..height {
        for x in 0..width {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = (px - (half + 0.5)).abs() - (box_half - corner_r);
            let dy = (py - (half + 0.5)).abs() - (box_half - corner_r);
            let dist_sq = dx.max(0.0).powi(2) + dy.max(0.0).powi(2);
            let sdf_box = dist_sq.sqrt() + dx.min(0.0).max(dy.min(0.0)) - corner_r;
            let box_alpha = (0.5 - sdf_box).clamp(0.0, 1.0);
            if box_alpha <= 0.0 {
                continue;
            }

            // Flat dark graphite tile (#19191b) with subtle 1px inner hairline (#2e2e32)
            let is_border = sdf_box > -1.2;
            let (mut r, mut g, mut b) = if is_border {
                (46u8, 46u8, 50u8)
            } else {
                (25u8, 25u8, 27u8)
            };

            // Flat off-white (#ededed) geometric "A" mark
            let nx = (px - 16.0) / 14.0;
            let ny = (py - 15.5) / 14.0;
            let outer_tri =
                (ny + 0.58 >= 0.0) && (ny <= 0.54) && (nx.abs() <= (ny + 0.62) * 0.50);
            let inner_cut = (ny >= 0.16) && (nx.abs() <= (ny - 0.08) * 0.46);
            let crossbar_hole =
                (ny >= -0.20) && (ny <= 0.02) && (nx.abs() <= (ny + 0.34) * 0.28);
            if outer_tri && !inner_cut && !crossbar_hole {
                r = 237;
                g = 237;
                b = 237;
            }

            // Small armed LED dot at base (#4cc38a)
            let led_dist = ((px - 16.0).powi(2) + (py - 25.5).powi(2)).sqrt();
            if led_dist <= 1.6 {
                r = 76;
                g = 195;
                b = 138;
            }

            let idx = ((y * width + x) * 4) as usize;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = (box_alpha * 255.0) as u8;
        }
    }

    eframe::egui::IconData {
        rgba,
        width,
        height,
    }
}

fn format_profile_count(count: usize) -> String {
    if count == 1 {
        "1 profile".to_string()
    } else {
        format!("{count} profiles")
    }
}

fn card_login_parts(account: &str, login: Option<&str>) -> (String, String, bool) {
    match login {
        None => (account.to_string(), "login not saved".to_string(), false),
        Some(email) if email.eq_ignore_ascii_case(account) => {
            (account.to_string(), "login saved".to_string(), true)
        }
        Some(email) => (account.to_string(), format!("login {email}"), true),
    }
}

fn format_footer_status(profile_count: usize, status: &str) -> String {
    let count_label = format_profile_count(profile_count);
    if profile_count == 0
        || status == count_label
        || status.starts_with("No profiles")
    {
        status.to_string()
    } else {
        format!("{count_label}  ·  {status}")
    }
}

fn run_gui() {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(WINDOW_TITLE)
            .with_inner_size([520.0, 440.0])
            .with_min_inner_size([420.0, 280.0])
            .with_icon(std::sync::Arc::new(build_app_icon())),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(|cc| {
            configure_fonts(&cc.egui_ctx);
            configure_theme(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    ) {
        eprintln!("gui error: {e}");
        std::process::exit(1);
    }
}

// ---------- shared ----------

fn discover_profiles() -> io::Result<Vec<Profile>> {
    let appdata = env::var("APPDATA")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "APPDATA not set"))?;
    let labels = read_labels();
    let mut profiles = Vec::new();
    for entry in fs::read_dir(PathBuf::from(appdata))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_launchable(&name) {
            continue;
        }
        let dir = entry.path();
        let account = read_account(&dir).unwrap_or_else(|| "(not signed in)".to_string());
        let login = read_snapshot(&name)
            .map(|s| s.email.clone())
            .filter(|e| !e.is_empty());
        let label = labels.get(&name).cloned();
        let last_used = read_last_used(&dir);
        profiles.push(Profile {
            name,
            dir,
            account,
            login,
            label,
            last_used,
        });
    }
    profiles.sort_by_key(|p| profile_order(&p.name));
    Ok(profiles)
}

// Only the standalone app's own profiles: "Antigravity" or "Antigravity<N>".
// Excludes separate apps like "Antigravity IDE", whose data dir is not valid here.
fn is_launchable(name: &str) -> bool {
    name.strip_prefix("Antigravity")
        .map(|rest| rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

// "Antigravity" first, then "Antigravity<N>" in numeric order.
fn profile_order(name: &str) -> (u8, u32) {
    if name == "Antigravity" {
        (0, 0)
    } else {
        let n = name
            .trim_start_matches("Antigravity")
            .parse::<u32>()
            .unwrap_or(u32::MAX);
        (1, n)
    }
}

// Resolves a profile's data dir, refusing anything but a plain "Antigravity" / "Antigravity<N>"
// name so deletion can never walk outside %APPDATA%.
fn profile_dir(name: &str) -> Option<PathBuf> {
    if !is_launchable(name) {
        return None;
    }
    Some(PathBuf::from(env::var("APPDATA").ok()?).join(name))
}

fn remove_profile_data(name: &str) -> io::Result<()> {
    let dir = profile_dir(name).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "invalid profile name")
    })?;
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to delete symlinked profile directory",
            ));
        }
        Ok(_) => fs::remove_dir_all(&dir)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    delete_snapshot(name);
    let _ = write_label(name, "");
    Ok(())
}

fn read_account(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join("app_storage.json")).ok()?;
    account_from_storage(&raw)
}

fn read_last_used(dir: &Path) -> Option<SystemTime> {
    const MARKERS: [&str; 4] = [
        "app_storage.json",
        "Preferences",
        "window_state.json",
        "logs\\main.log",
    ];
    MARKERS
        .iter()
        .filter_map(|rel| fs::metadata(dir.join(rel)).ok()?.modified().ok())
        .max()
}

fn format_relative_time(when: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(when).unwrap_or_default().as_secs();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86400)
    }
}

#[cfg(test)]
fn format_profile_detail(account: &str, login: Option<&str>) -> String {
    match login {
        None => format!("{account}  ·  login: not saved"),
        Some(email) if email.eq_ignore_ascii_case(account) => format!("{account}  ·  saved"),
        Some(email) => format!("{account}  ·  login: {email}"),
    }
}

fn account_from_storage(raw: &str) -> Option<String> {
    json_string_value(raw, "\"agy.onboarding.lastLoginUsername\"")
}

fn cred_email(blob: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(blob);
    json_string_value(&text, "\"id_token_email\"")
}

// Pulls one string value out of flat JSON without pulling in a JSON crate.
fn json_string_value(raw: &str, quoted_key: &str) -> Option<String> {
    let after_key = &raw[raw.find(quoted_key)? + quoted_key.len()..];
    let after_colon = after_key[after_key.find(':')? + 1..].trim_start();
    let value = after_colon.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

fn require_exe() -> io::Result<PathBuf> {
    let local = env::var("LOCALAPPDATA")
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA not set"))?;
    let exe = PathBuf::from(local)
        .join("Programs")
        .join("Antigravity")
        .join("Antigravity.exe");
    if exe.exists() {
        Ok(exe)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Antigravity.exe not found at {}", exe.display()),
        ))
    }
}

// ---------- Win32 process detection, single-instance guard & window closing ----------

const WM_CLOSE: u32 = 0x0010;
const SW_MAXIMIZE: i32 = 3;
const SW_RESTORE: i32 = 9;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const MONITOR_DEFAULTTONEAREST: u32 = 2;
const INPUT_KEYBOARD: u32 = 1;
const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
const KEYEVENTF_KEYUP: u32 = 0x0002;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_LEFT: u16 = 0x25;
const VK_RIGHT: u16 = 0x27;
const VK_N: u16 = 0x4E;
const VK_LWIN: u16 = 0x5B;
const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
const RRF_RT_REG_BINARY: u32 = 0x0000_0008;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const CLSCTX_INPROC_SERVER: u32 = 0x1;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const INVALID_HANDLE_VALUE: isize = -1;
const ERROR_ALREADY_EXISTS: u32 = 183;

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MonitorInfo {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    dw_flags: u32,
}

#[repr(C)]
struct KeybdInput {
    w_vk: u16,
    w_scan: u16,
    dw_flags: u32,
    time: u32,
    dw_extra_info: usize,
}

#[repr(C)]
union InputUnion {
    ki: std::mem::ManuallyDrop<KeybdInput>,
    _pad: [u64; 4],
}

#[repr(C)]
struct Input {
    type_: u32,
    u: InputUnion,
}

#[derive(Clone, Copy)]
struct CapturedWindow {
    rect: Rect,
    maximized: bool,
    dpi: u32,
    desktop_id: Option<[u8; 16]>,
}

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; 260],
}

#[allow(non_snake_case)]
#[link(name = "user32")]
extern "system" {
    fn EnumWindows(cb: extern "system" fn(isize, isize) -> i32, lparam: isize) -> i32;
    fn IsWindowVisible(hwnd: isize) -> i32;
    fn GetWindowTextLengthW(hwnd: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> isize;
    fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn GetWindowRect(hwnd: isize, rect: *mut Rect) -> i32;
    fn IsZoomed(hwnd: isize) -> i32;
    fn MonitorFromWindow(hwnd: isize, flags: u32) -> isize;
    fn MonitorFromRect(rect: *const Rect, flags: u32) -> isize;
    fn GetMonitorInfoW(hmonitor: isize, info: *mut MonitorInfo) -> i32;
    fn SetWindowPos(
        hwnd: isize,
        insert_after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn GetDpiForWindow(hwnd: isize) -> u32;
    fn SendInput(c_inputs: u32, p_inputs: *const Input, cb_size: i32) -> u32;
}

#[allow(non_snake_case)]
#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut core::ffi::c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const [u8; 16],
        outer: *mut core::ffi::c_void,
        clsctx: u32,
        riid: *const [u8; 16],
        out: *mut *mut core::ffi::c_void,
    ) -> i32;
}

// Documented COM GUIDs for Microsoft's public IVirtualDesktopManager interface.
// CLSID {AA509086-5CA9-4C25-8F95-589D3C07B48A}
const CLSID_VIRTUAL_DESKTOP_MANAGER: [u8; 16] = [
    0x86, 0x90, 0x50, 0xAA, 0xA9, 0x5C, 0x25, 0x4C, 0x8F, 0x95, 0x58, 0x9D, 0x3C, 0x07, 0xB4, 0x8A,
];
// IID {A5CD92FF-29BE-454C-8D04-D82879FB3F1B}
const IID_IVIRTUAL_DESKTOP_MANAGER: [u8; 16] = [
    0xFF, 0x92, 0xCD, 0xA5, 0xBE, 0x29, 0x4C, 0x45, 0x8D, 0x04, 0xD8, 0x28, 0x79, 0xFB, 0x3F, 0x1B,
];

#[repr(C)]
struct VirtualDesktopManagerVtbl {
    _query_interface: usize,
    _add_ref: usize,
    release: extern "system" fn(*mut core::ffi::c_void) -> u32,
    _is_on_current: usize,
    get_window_desktop_id: extern "system" fn(*mut core::ffi::c_void, isize, *mut [u8; 16]) -> i32,
    _move_window_to_desktop: usize,
}

fn get_window_desktop_id(hwnd: isize) -> Option<[u8; 16]> {
    // SAFETY: Standard documented COM lifecycle for IVirtualDesktopManager.
    unsafe {
        let hr_init = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
        let need_uninit = hr_init >= 0;
        let mut mgr: *mut core::ffi::c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_VIRTUAL_DESKTOP_MANAGER,
            std::ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IVIRTUAL_DESKTOP_MANAGER,
            &mut mgr,
        );
        let mut result = None;
        if hr >= 0 && !mgr.is_null() {
            let vtbl = &*(*(mgr as *const *const VirtualDesktopManagerVtbl));
            let mut guid = [0u8; 16];
            if (vtbl.get_window_desktop_id)(mgr, hwnd, &mut guid) >= 0
                && guid.iter().any(|&b| b != 0)
            {
                result = Some(guid);
            }
            (vtbl.release)(mgr);
        }
        if need_uninit {
            CoUninitialize();
        }
        result
    }
}

fn read_reg_binary(subkey: &str, value: &str) -> Option<Vec<u8>> {
    let sub = to_wide(subkey);
    let val = to_wide(value);
    let mut size: u32 = 0;
    // SAFETY: Standard Win32 RegGetValueW two-pass size query + buffer read.
    unsafe {
        if RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        ) != 0
            || size == 0
        {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut size,
        ) != 0
        {
            return None;
        }
        buf.truncate(size as usize);
        Some(buf)
    }
}

fn desktop_index(ids_bytes: &[u8], guid: &[u8; 16]) -> Option<usize> {
    ids_bytes
        .chunks_exact(16)
        .position(|chunk| chunk == guid)
}

fn virtual_desktop_number(guid: &[u8; 16]) -> Option<usize> {
    const VD_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops";
    let ids = read_reg_binary(VD_KEY, "VirtualDesktopIDs")?;
    desktop_index(&ids, guid).map(|i| i + 1)
}

fn switch_to_virtual_desktop(target_guid: &[u8; 16]) {
    const VD_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops";
    let Some(ids) = read_reg_binary(VD_KEY, "VirtualDesktopIDs") else {
        return;
    };
    let Some(cur_bytes) = read_reg_binary(VD_KEY, "CurrentVirtualDesktop") else {
        return;
    };
    let Ok(cur_guid) = <[u8; 16]>::try_from(cur_bytes.as_slice()) else {
        return;
    };
    let (Some(cur_idx), Some(dst_idx)) = (
        desktop_index(&ids, &cur_guid),
        desktop_index(&ids, target_guid),
    ) else {
        return;
    };
    if cur_idx == dst_idx {
        return;
    }
    let (arrow_vk, arrow_scan) = if dst_idx > cur_idx {
        (VK_RIGHT, 0x4D)
    } else {
        (VK_LEFT, 0x4B)
    };
    let steps = cur_idx.abs_diff(dst_idx);
    for _ in 0..steps {
        // Explorer requires KEYEVENTF_EXTENDEDKEY + scan codes for Win+Ctrl+Left/Right.
        let inputs = [
            key_input_ext(VK_LWIN, 0x5B, true, false),
            key_input_ext(VK_CONTROL, 0x1D, false, false),
            key_input_ext(arrow_vk, arrow_scan, true, false),
            key_input_ext(arrow_vk, arrow_scan, true, true),
            key_input_ext(VK_CONTROL, 0x1D, false, true),
            key_input_ext(VK_LWIN, 0x5B, true, true),
        ];
        // SAFETY: correctly sized INPUT array.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<Input>() as i32,
            );
        }
        std::thread::sleep(Duration::from_millis(220));
    }
    std::thread::sleep(Duration::from_millis(250));
}

#[allow(non_snake_case)]
#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
    fn QueryFullProcessImageNameW(
        process: isize,
        flags: u32,
        buf: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn CloseHandle(handle: isize) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> isize;
    fn Process32FirstW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: isize, entry: *mut ProcessEntry32W) -> i32;
    fn CreateMutexW(
        security_attributes: *mut core::ffi::c_void,
        initial_owner: i32,
        name: *const u16,
    ) -> isize;
    fn GetLastError() -> u32;
}

struct InstanceGuard(isize);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: valid mutex handle owned by this guard.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn acquire_single_instance() -> Option<InstanceGuard> {
    let name = to_wide("Local\\agy-switch-single-instance");
    // SAFETY: NUL-terminated UTF-16 mutex name; handle closed on Drop or duplicate exit.
    unsafe {
        let handle = CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr());
        if handle == 0 {
            return Some(InstanceGuard(0));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(handle);
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

fn focus_existing_window() {
    let primary = to_wide(WINDOW_TITLE);
    let legacy = to_wide("agy-switch");
    // SAFETY: NUL-terminated UTF-16 window titles; standard Win32 window activation calls.
    unsafe {
        let mut hwnd = FindWindowW(std::ptr::null(), primary.as_ptr());
        if hwnd == 0 {
            hwnd = FindWindowW(std::ptr::null(), legacy.as_ptr());
        }
        if hwnd != 0 {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

// True when any Antigravity.exe process is running (in-process Win32 snapshot; no subprocess).
fn antigravity_running() -> bool {
    // SAFETY: Toolhelp snapshot handle is closed before returning; entry.dw_size is initialized.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap == 0 {
            return false;
        }
        let mut entry: ProcessEntry32W = std::mem::zeroed();
        entry.dw_size = std::mem::size_of::<ProcessEntry32W>() as u32;
        let mut found = false;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if is_antigravity_exe_name(&entry.sz_exe_file) {
                    found = true;
                    break;
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

fn is_antigravity_exe_name(wide: &[u16]) -> bool {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len]).eq_ignore_ascii_case("Antigravity.exe")
}

fn list_antigravity_windows() -> Vec<(isize, CapturedWindow)> {
    let mut out: Vec<(isize, CapturedWindow)> = Vec::new();
    // SAFETY: EnumWindows invokes collect_window synchronously before returning;
    // `out` lives for the entire call and is exclusively accessed inside the callback.
    unsafe {
        EnumWindows(
            collect_window,
            (&mut out as *mut Vec<(isize, CapturedWindow)>) as isize,
        );
    }
    out
}

extern "system" fn collect_window(hwnd: isize, lparam: isize) -> i32 {
    // SAFETY: `lparam` points to the Vec in `list_antigravity_windows` for this synchronous call.
    unsafe {
        if IsWindowVisible(hwnd) == 0 || GetWindowTextLengthW(hwnd) == 0 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 && is_antigravity_process(pid) {
            let mut rect = Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(hwnd, &mut rect) != 0 {
                let maximized = IsZoomed(hwnd) != 0;
                // For maximized windows, use the actual current monitor's work area so
                // windows moved across displays always reopen on the right monitor.
                if maximized {
                    let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    if hmon != 0 {
                        let mut mi: MonitorInfo = std::mem::zeroed();
                        mi.cb_size = std::mem::size_of::<MonitorInfo>() as u32;
                        if GetMonitorInfoW(hmon, &mut mi) != 0 {
                            rect = mi.rc_work;
                        }
                    }
                }
                let dpi = GetDpiForWindow(hwnd);
                let desktop_id = get_window_desktop_id(hwnd);
                let out = &mut *(lparam as *mut Vec<(isize, CapturedWindow)>);
                out.push((
                    hwnd,
                    CapturedWindow {
                        rect,
                        maximized,
                        dpi: if dpi == 0 { 96 } else { dpi },
                        desktop_id,
                    },
                ));
            }
        }
    }
    1
}

fn apply_window_bounds(hwnd: isize, target: &CapturedWindow) {
    let r = target.rect;
    let w = (r.right - r.left).max(400);
    let h = (r.bottom - r.top).max(300);
    let flags = SWP_NOZORDER | SWP_NOACTIVATE;
    // SAFETY: standard Win32 window positioning on a valid top-level window handle.
    unsafe {
        if IsZoomed(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        // Calling SetWindowPos twice handles per-monitor DPI transitions cleanly.
        SetWindowPos(hwnd, 0, r.left, r.top, w, h, flags);
        SetWindowPos(hwnd, 0, r.left, r.top, w, h, flags);
        if target.maximized {
            ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
}

fn window_matches_target(hwnd: isize, target: &CapturedWindow) -> bool {
    // SAFETY: standard Win32 read-only queries on a top-level window handle.
    unsafe {
        let cur_mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let dst_mon = MonitorFromRect(&target.rect, MONITOR_DEFAULTTONEAREST);
        let zoomed = IsZoomed(hwnd) != 0;
        cur_mon != 0 && cur_mon == dst_mon && zoomed == target.maximized
    }
}

fn scale_to_dip(px: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi as i64 };
    ((px as i64 * 96) / dpi) as i32
}

fn window_state_json(win: &CapturedWindow) -> String {
    let r = win.rect;
    let width = scale_to_dip((r.right - r.left).max(400), win.dpi);
    let height = scale_to_dip((r.bottom - r.top).max(300), win.dpi);
    format!(
        "{{\n  \"x\": {},\n  \"y\": {},\n  \"width\": {},\n  \"height\": {},\n  \"isMaximized\": {},\n  \"isFullScreen\": false\n}}\n",
        r.left, r.top, width, height, win.maximized
    )
}

static CLOSE_SENT: AtomicUsize = AtomicUsize::new(0);

// Sends WM_CLOSE to each visible Antigravity top-level window: an orderly quit, not a kill.
fn close_all_antigravity() -> usize {
    CLOSE_SENT.store(0, Ordering::SeqCst);
    // SAFETY: EnumWindows calls our callback synchronously with valid window handles.
    unsafe {
        EnumWindows(close_window, 0);
    }
    CLOSE_SENT.load(Ordering::SeqCst)
}

extern "system" fn close_window(hwnd: isize, _lparam: isize) -> i32 {
    // SAFETY: standard Win32 window queries; only handles provided by EnumWindows are used.
    unsafe {
        if IsWindowVisible(hwnd) == 0 || GetWindowTextLengthW(hwnd) == 0 {
            return 1;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 && is_antigravity_process(pid) && PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 {
            CLOSE_SENT.fetch_add(1, Ordering::SeqCst);
        }
    }
    1
}

fn is_antigravity_process(pid: u32) -> bool {
    // SAFETY: handle is closed before returning; buffer size is reported back in `len`.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle == 0 {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(handle);
        ok && is_antigravity_image(&String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn is_antigravity_image(path: &str) -> bool {
    path.rsplit('\\')
        .next()
        .is_some_and(|name| name.eq_ignore_ascii_case("Antigravity.exe"))
}

fn key_input_ext(vk: u16, scan: u16, extended: bool, key_up: bool) -> Input {
    let mut flags = 0;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    Input {
        type_: INPUT_KEYBOARD,
        u: InputUnion {
            ki: std::mem::ManuallyDrop::new(KeybdInput {
                w_vk: vk,
                w_scan: scan,
                dw_flags: flags,
                time: 0,
                dw_extra_info: 0,
            }),
        },
    }
}

fn key_input(vk: u16, key_up: bool) -> Input {
    key_input_ext(vk, 0, false, key_up)
}

// Antigravity opens additional windows via Ctrl+Shift+N on a focused Hub window.
fn trigger_new_window(hwnd: isize) {
    let inputs = [
        key_input(VK_CONTROL, false),
        key_input(VK_SHIFT, false),
        key_input(VK_N, false),
        key_input(VK_N, true),
        key_input(VK_SHIFT, true),
        key_input(VK_CONTROL, true),
    ];
    // SAFETY: valid top-level window handle and correctly sized INPUT array.
    unsafe {
        SetForegroundWindow(hwnd);
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            std::mem::size_of::<Input>() as i32,
        );
    }
}

fn launch(p: &Profile) -> io::Result<()> {
    let exe = require_exe()?;
    Command::new(&exe)
        .arg(format!("--user-data-dir={}", p.dir.display()))
        .spawn()?;
    Ok(())
}

// Highest existing "Antigravity<N>" + 1, so the new profile gets a free directory name.
fn next_profile_name(profiles: &[Profile]) -> String {
    let max = profiles
        .iter()
        .filter_map(|p| {
            p.name
                .strip_prefix("Antigravity")
                .filter(|r| !r.is_empty())
                .and_then(|r| r.parse::<u32>().ok())
        })
        .max()
        .unwrap_or(1);
    format!("Antigravity{}", max + 1)
}

fn create_new_profile(profiles: &[Profile]) -> io::Result<String> {
    let exe = require_exe()?;
    let appdata = env::var("APPDATA")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "APPDATA not set"))?;
    let name = next_profile_name(profiles);
    let dir = PathBuf::from(appdata).join(&name);
    // Clear any leftover live login so the new profile starts signed out.
    clear_live_credential();
    Command::new(&exe)
        .arg(format!("--user-data-dir={}", dir.display()))
        .spawn()?;
    Ok(name)
}

// ---------- shared login (Windows Credential Manager) ----------

const CRED_TARGET: &str = "gemini:antigravity";
const CRED_TYPE_GENERIC: u32 = 1;
const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;

#[repr(C)]
struct FileTime {
    low: u32,
    high: u32,
}

#[repr(C)]
struct CredentialW {
    flags: u32,
    type_: u32,
    target_name: *mut u16,
    comment: *mut u16,
    last_written: FileTime,
    blob_size: u32,
    blob: *mut u8,
    persist: u32,
    attribute_count: u32,
    attributes: *mut core::ffi::c_void,
    target_alias: *mut u16,
    user_name: *mut u16,
}

#[allow(non_snake_case)]
#[link(name = "advapi32")]
extern "system" {
    fn CredReadW(target: *const u16, type_: u32, flags: u32, out: *mut *mut CredentialW) -> i32;
    fn CredWriteW(cred: *const CredentialW, flags: u32) -> i32;
    fn CredDeleteW(target: *const u16, type_: u32, flags: u32) -> i32;
    fn CredFree(ptr: *mut core::ffi::c_void);
    fn RegGetValueW(
        hkey: isize,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        reg_type: *mut u32,
        data: *mut core::ffi::c_void,
        data_len: *mut u32,
    ) -> i32;
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: ptr is a NUL-terminated string owned by the credential entry.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn cred_read_target(target_name: &str) -> Option<Snapshot> {
    let target = to_wide(target_name);
    let mut ptr: *mut CredentialW = std::ptr::null_mut();
    // SAFETY: CredReadW allocates; CredFree releases it before returning.
    unsafe {
        if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 || ptr.is_null() {
            return None;
        }
        let c = &*ptr;
        let user = from_wide(c.user_name);
        let blob = if c.blob.is_null() || c.blob_size == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(c.blob, c.blob_size as usize).to_vec()
        };
        CredFree(ptr as *mut core::ffi::c_void);
        Some(Snapshot {
            user,
            email: cred_email(&blob).unwrap_or_default(),
            blob,
        })
    }
}

fn cred_write_target(target_name: &str, snap: &Snapshot) -> bool {
    let mut target = to_wide(target_name);
    let mut user = to_wide(&snap.user);
    let Ok(blob_size) = u32::try_from(snap.blob.len()) else {
        return false;
    };
    let blob_ptr = if snap.blob.is_empty() {
        std::ptr::null_mut()
    } else {
        // CredWriteW only reads CredentialBlob; casting avoids cloning secret bytes.
        snap.blob.as_ptr() as *mut u8
    };
    let cred = CredentialW {
        flags: 0,
        type_: CRED_TYPE_GENERIC,
        target_name: target.as_mut_ptr(),
        comment: std::ptr::null_mut(),
        last_written: FileTime { low: 0, high: 0 },
        blob_size,
        blob: blob_ptr,
        persist: CRED_PERSIST_LOCAL_MACHINE,
        attribute_count: 0,
        attributes: std::ptr::null_mut(),
        target_alias: std::ptr::null_mut(),
        user_name: user.as_mut_ptr(),
    };
    // SAFETY: buffers stay alive for the call; CredWriteW copies the data without mutating it.
    unsafe { CredWriteW(&cred, 0) != 0 }
}

fn cred_delete_target(target_name: &str) -> bool {
    let target = to_wide(target_name);
    // SAFETY: NUL-terminated UTF-16 target name.
    unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) != 0 }
}

fn cred_read() -> Option<Snapshot> {
    cred_read_target(CRED_TARGET)
}

fn cred_write(snap: &Snapshot) -> bool {
    cred_write_target(CRED_TARGET, snap)
}

fn clear_live_credential() {
    let _ = cred_delete_target(CRED_TARGET);
}

// Clear the shared live credential before opening an unsaved profile unless it already
// belongs to that same account (first-time launch of an existing signed-in profile).
fn should_clear_live_for_unsaved(profile_account: &str, live: Option<&Snapshot>) -> bool {
    let Some(snap) = live else {
        return false;
    };
    snap.email.is_empty() || !snap.email.eq_ignore_ascii_case(profile_account)
}

fn state_dir() -> Option<PathBuf> {
    let local = env::var("LOCALAPPDATA").ok().filter(|v| !v.is_empty())?;
    Some(PathBuf::from(local).join("AntigravityLauncher"))
}

// Per-profile snapshots live in Windows Credential Manager (DPAPI-encrypted),
// using our own prefix so Antigravity never enumerates them as its live credential.
fn snapshot_target(profile: &str) -> String {
    format!("antigravity-launcher:{profile}")
}

fn legacy_snapshot_file(profile: &str) -> Option<PathBuf> {
    Some(state_dir()?.join("credentials").join(format!("{profile}.cred")))
}

fn remove_legacy_snapshot(profile: &str) {
    let Some(file) = legacy_snapshot_file(profile) else {
        return;
    };
    let _ = fs::remove_file(&file);
    if let Some(dir) = file.parent() {
        let _ = fs::remove_dir(dir);
    }
}

// Display names live in the launcher's own state, so a rename never moves profile data.
fn labels_file() -> Option<PathBuf> {
    Some(state_dir()?.join("labels.txt"))
}

fn read_labels() -> HashMap<String, String> {
    labels_file()
        .and_then(|path| fs::read_to_string(path).ok())
        .map(|raw| decode_labels(&raw))
        .unwrap_or_default()
}

fn encode_labels(labels: &HashMap<String, String>) -> String {
    let mut keys: Vec<&String> = labels.keys().collect();
    keys.sort();
    let mut out = String::new();
    for key in keys {
        out.push_str(key);
        out.push('=');
        out.push_str(&labels[key]);
        out.push('\n');
    }
    out
}

fn decode_labels(raw: &str) -> HashMap<String, String> {
    raw.lines()
        .filter_map(|line| line.split_once('='))
        .filter_map(|(key, value)| {
            let key = key.trim();
            let value = value.trim();
            (!key.is_empty() && !value.is_empty()).then(|| (key.to_string(), value.to_string()))
        })
        .collect()
}

fn sanitize_label(label: &str) -> String {
    label.replace(['\r', '\n'], " ").trim().to_string()
}

fn write_label(dir_name: &str, label: &str) -> io::Result<()> {
    let dir = state_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA not set"))?;
    let mut labels = read_labels();
    let label = sanitize_label(label);
    // A label identical to the folder name is not a rename; drop it instead of echoing it.
    if label.is_empty() || label == dir_name {
        labels.remove(dir_name);
    } else {
        labels.insert(dir_name.to_string(), label);
    }
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("labels.txt"), encode_labels(&labels))
}

#[cfg(test)]
fn encode_snapshot(snap: &Snapshot) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(snap.user.as_bytes());
    data.push(b'\n');
    data.extend_from_slice(snap.email.as_bytes());
    data.push(b'\n');
    data.extend_from_slice(&snap.blob);
    data
}

fn decode_snapshot(data: &[u8]) -> Option<Snapshot> {
    let nl1 = data.iter().position(|&b| b == b'\n')?;
    let rest = &data[nl1 + 1..];
    let nl2 = rest.iter().position(|&b| b == b'\n')?;
    let blob = rest[nl2 + 1..].to_vec();
    if blob.is_empty() {
        return None;
    }
    Some(Snapshot {
        user: String::from_utf8_lossy(&data[..nl1]).to_string(),
        email: String::from_utf8_lossy(&rest[..nl2]).to_string(),
        blob,
    })
}

fn read_snapshot(profile: &str) -> Option<Snapshot> {
    let target = snapshot_target(profile);
    if let Some(snap) = cred_read_target(&target).filter(|s| !s.blob.is_empty()) {
        return Some(snap);
    }
    // One-time migration from legacy plaintext .cred files into Windows Credential Manager.
    let legacy = legacy_snapshot_file(profile)?;
    let snap = decode_snapshot(&fs::read(legacy).ok()?)?;
    if cred_write_target(&target, &snap) {
        remove_legacy_snapshot(profile);
    }
    Some(snap)
}

fn write_snapshot(profile: &str, snap: &Snapshot) -> io::Result<()> {
    if !cred_write_target(&snapshot_target(profile), snap) {
        return Err(io::Error::other(
            "failed to save credential to Windows Credential Manager",
        ));
    }
    remove_legacy_snapshot(profile);
    Ok(())
}

fn delete_snapshot(profile: &str) {
    let _ = cred_delete_target(&snapshot_target(profile));
    remove_legacy_snapshot(profile);
}

fn snapshot_live_credential(profile: &str) -> io::Result<()> {
    let snap = cred_read()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no Antigravity login found"))?;
    write_snapshot(profile, &snap)
}

fn restore_snapshot(profile: &str) -> bool {
    read_snapshot(profile).is_some_and(|snap| cred_write(&snap))
}

// Remembers a launch that may outlive this window, so its login still gets saved.
fn active_file() -> Option<PathBuf> {
    Some(state_dir()?.join("active.txt"))
}

fn set_active(profile: &str) {
    if let Some(dir) = state_dir() {
        let _ = fs::create_dir_all(&dir).and_then(|_| fs::write(dir.join("active.txt"), profile));
    }
}

fn clear_active() {
    if let Some(path) = active_file() {
        let _ = fs::remove_file(path);
    }
}

fn peek_active() -> Option<String> {
    let name = fs::read_to_string(active_file()?).ok()?.trim().to_string();
    is_launchable(&name).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_account() {
        let raw = r#"{"a": "0", "agy.onboarding.lastLoginUsername": "user@example.com", "b": "1"}"#;
        assert_eq!(
            account_from_storage(raw).as_deref(),
            Some("user@example.com")
        );
        assert_eq!(account_from_storage("{}"), None);
        assert_eq!(
            account_from_storage(r#"{"agy.onboarding.lastLoginUsername": "x@y.z"}"#).as_deref(),
            Some("x@y.z")
        );
        assert_eq!(
            account_from_storage(r#"{"agy.onboarding.lastLoginUsername": null, "other": "val"}"#),
            None
        );
    }

    #[test]
    fn clears_foreign_live_credential_for_unsaved_profile() {
        let live_a = Snapshot {
            user: "antigravity".to_string(),
            email: "a@example.com".to_string(),
            blob: b"tok".to_vec(),
        };
        assert!(!should_clear_live_for_unsaved("a@example.com", Some(&live_a)));
        assert!(!should_clear_live_for_unsaved("A@EXAMPLE.COM", Some(&live_a)));
        assert!(should_clear_live_for_unsaved("b@example.com", Some(&live_a)));
        assert!(should_clear_live_for_unsaved("(not signed in)", Some(&live_a)));
        assert!(!should_clear_live_for_unsaved("b@example.com", None));
    }

    #[test]
    fn filters_app_profiles() {
        assert!(is_launchable("Antigravity"));
        assert!(is_launchable("Antigravity2"));
        assert!(is_launchable("Antigravity10"));
        assert!(!is_launchable("Antigravity IDE"));
        assert!(!is_launchable("AntigravityBeta"));
        assert!(!is_launchable("Other"));
    }

    #[test]
    fn orders_profiles() {
        assert!(profile_order("Antigravity") < profile_order("Antigravity2"));
        assert!(profile_order("Antigravity2") < profile_order("Antigravity10"));
    }

    #[test]
    fn detects_antigravity_exe_name() {
        assert!(is_antigravity_exe_name(&to_wide("Antigravity.exe")));
        assert!(is_antigravity_exe_name(&to_wide("ANTIGRAVITY.EXE")));
        assert!(!is_antigravity_exe_name(&to_wide("Antigravity IDE.exe")));
        assert!(!is_antigravity_exe_name(&to_wide("notepad.exe")));
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<ProcessEntry32W>(), 568);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<Input>(), 40);
        assert_eq!(std::mem::size_of::<MonitorInfo>(), 40);
    }

    #[test]
    fn formats_window_state_json() {
        let win = CapturedWindow {
            rect: Rect {
                left: -1366,
                top: 45,
                right: 0,
                bottom: 765,
            },
            maximized: true,
            dpi: 96,
            desktop_id: None,
        };
        let json = window_state_json(&win);
        assert!(json.contains("\"x\": -1366"));
        assert!(json.contains("\"y\": 45"));
        assert!(json.contains("\"width\": 1366"));
        assert!(json.contains("\"height\": 720"));
        assert!(json.contains("\"isMaximized\": true"));
        assert_eq!(scale_to_dip(1200, 120), 960);

        let d0 = [1u8; 16];
        let d1 = [2u8; 16];
        let mut ids = Vec::new();
        ids.extend_from_slice(&d0);
        ids.extend_from_slice(&d1);
        assert_eq!(desktop_index(&ids, &d0), Some(0));
        assert_eq!(desktop_index(&ids, &d1), Some(1));
        assert_eq!(desktop_index(&ids, &[3u8; 16]), None);
    }

    #[test]
    fn formats_profile_detail_without_duplicate_email() {
        assert_eq!(
            format_profile_detail("a@example.com", Some("a@example.com")),
            "a@example.com  ·  saved"
        );
        assert_eq!(
            format_profile_detail("a@example.com", Some("A@EXAMPLE.COM")),
            "a@example.com  ·  saved"
        );
        assert_eq!(
            format_profile_detail("a@example.com", Some("b@example.com")),
            "a@example.com  ·  login: b@example.com"
        );
        assert_eq!(
            format_profile_detail("(not signed in)", None),
            "(not signed in)  ·  login: not saved"
        );
    }

    #[test]
    fn matches_antigravity_image_name() {
        assert!(is_antigravity_image(r"C:\Users\me\AppData\Local\Programs\antigravity\Antigravity.exe"));
        assert!(is_antigravity_image(r"C:\x\ANTIGRAVITY.EXE"));
        assert!(!is_antigravity_image(r"C:\x\Antigravity IDE\Antigravity IDE.exe"));
        assert!(!is_antigravity_image("Antigravity.exe.bak"));
    }

    #[test]
    fn round_trips_snapshot() {
        let snap = Snapshot {
            user: "antigravity".to_string(),
            email: "a@b.c".to_string(),
            blob: b"{\"id_token_email\":\"a@b.c\"}".to_vec(),
        };
        let back = decode_snapshot(&encode_snapshot(&snap)).expect("decodes");
        assert_eq!(back.user, "antigravity");
        assert_eq!(back.email, "a@b.c");
        assert_eq!(back.blob, snap.blob);
        assert!(decode_snapshot(b"only-one-line").is_none());
        assert!(decode_snapshot(b"u\ne\n").is_none());
    }

    #[test]
    fn reads_email_from_token() {
        let blob = br#"{"token":"...","id_token_email":"me@x.y"}"#;
        assert_eq!(cred_email(blob).as_deref(), Some("me@x.y"));
        assert_eq!(cred_email(b"not json"), None);
    }

    // Touches the real launcher state; run explicitly with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn writes_and_reads_real_labels() {
        write_label("_selftest", "Work 1").expect("write label");
        assert_eq!(
            read_labels().get("_selftest").map(String::as_str),
            Some("Work 1")
        );
        write_label("_selftest", "_selftest").expect("same-as-dir clears");
        assert!(!read_labels().contains_key("_selftest"));
        write_label("_selftest", "").expect("clear label");
        assert!(!read_labels().contains_key("_selftest"));
    }

    // Closes a live Antigravity session; run explicitly with `cargo test -- --ignored` while it is open.
    #[test]
    #[ignore]
    fn closes_running_antigravity() {
        let windows = close_all_antigravity();
        assert!(windows > 0, "expected at least one Antigravity window");
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(500));
            if !antigravity_running() {
                return;
            }
        }
        panic!("Antigravity still running after WM_CLOSE");
    }

    // Touches the real Credential Manager; run explicitly with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_credential_roundtrip() {
        let snap = cred_read().expect("Antigravity credential present");
        assert!(!snap.blob.is_empty());
        let profile = "_selftest";
        write_snapshot(profile, &snap).expect("write snapshot");
        assert_eq!(read_snapshot(profile).expect("read snapshot").blob, snap.blob);
        assert!(restore_snapshot(profile), "restore snapshot");
        assert_eq!(cred_read().expect("reread").blob, snap.blob);
        delete_snapshot(profile);
    }

    #[test]
    fn labels_round_trip() {
        let mut labels = HashMap::new();
        labels.insert("Antigravity2".to_string(), "Work = main".to_string());
        labels.insert("Antigravity3".to_string(), "Personal".to_string());
        let back = decode_labels(&encode_labels(&labels));
        assert_eq!(back, labels);
        let parsed = decode_labels("A=one\n\nB = two words \nbadline\n=empty\n");
        assert_eq!(parsed.get("A").map(String::as_str), Some("one"));
        assert_eq!(parsed.get("B").map(String::as_str), Some("two words"));
        assert_eq!(parsed.len(), 2);
        assert_eq!(sanitize_label("  Work\nAntigravity3=Evil\r\n "), "Work Antigravity3=Evil");
    }

    #[test]
    fn rejects_unsafe_profile_paths() {
        for name in ["..", ".", "Antigravity IDE", "Antigravity/..", "Other"] {
            assert!(profile_dir(name).is_none(), "{name} must be rejected");
        }
    }

    // Touches the real APPDATA; run explicitly with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn deletes_a_fake_profile() {
        let name = "Antigravity999";
        let dir = profile_dir(name).expect("APPDATA set");
        fs::create_dir_all(&dir).expect("create fake profile");
        fs::write(dir.join("junk.txt"), b"x").expect("write file");
        write_snapshot(
            name,
            &Snapshot {
                user: "antigravity".to_string(),
                email: "a@b.c".to_string(),
                blob: b"blob".to_vec(),
            },
        )
        .expect("write snapshot");
        remove_profile_data(name).expect("delete profile");
        assert!(!dir.exists(), "profile dir removed");
        assert!(read_snapshot(name).is_none(), "snapshot removed");
    }

    #[test]
    fn picks_next_profile_name() {
        let mk = |n: &str| Profile {
            name: n.to_string(),
            dir: PathBuf::new(),
            account: String::new(),
            login: None,
            label: None,
            last_used: None,
        };
        assert_eq!(next_profile_name(&[mk("Antigravity")]), "Antigravity2");
        assert_eq!(
            next_profile_name(&[mk("Antigravity"), mk("Antigravity2"), mk("Antigravity7")]),
            "Antigravity8"
        );
    }

    #[test]
    fn formats_relative_time() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 86400);
        assert_eq!(format_relative_time(now, now), "just now");
        assert_eq!(
            format_relative_time(now + Duration::from_secs(30), now),
            "just now"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(59), now),
            "just now"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(5 * 60), now),
            "5m ago"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(3 * 3600), now),
            "3h ago"
        );
        assert_eq!(
            format_relative_time(now - Duration::from_secs(4 * 86400), now),
            "4d ago"
        );
    }

    #[test]
    fn formats_card_login_and_footer_status() {
        assert_eq!(
            card_login_parts("veynisimmortal@gmail.com", Some("veynisimmortal@gmail.com")),
            (
                "veynisimmortal@gmail.com".to_string(),
                "login saved".to_string(),
                true
            )
        );
        assert_eq!(
            card_login_parts("a@example.com", Some("B@EXAMPLE.COM")),
            (
                "a@example.com".to_string(),
                "login B@EXAMPLE.COM".to_string(),
                true
            )
        );
        assert_eq!(
            card_login_parts("(not signed in)", None),
            (
                "(not signed in)".to_string(),
                "login not saved".to_string(),
                false
            )
        );

        assert_eq!(format_profile_count(1), "1 profile");
        assert_eq!(format_profile_count(2), "2 profiles");
        assert_eq!(format_footer_status(1, "1 profile"), "1 profile");
        assert_eq!(
            format_footer_status(2, "Launched Antigravity2 with saved login"),
            "2 profiles  ·  Launched Antigravity2 with saved login"
        );
        assert_eq!(
            format_footer_status(0, "No profiles yet"),
            "No profiles yet"
        );
    }

    #[test]
    fn builds_flat_app_icon_and_tabular_slot_numbers() {
        let icon = build_app_icon();
        assert_eq!(icon.width, 32);
        assert_eq!(icon.height, 32);
        assert_eq!(icon.rgba.len(), 32 * 32 * 4);
        assert!(icon.rgba.chunks_exact(4).any(|px| px[3] > 0));

        assert_eq!(format_slot_number(1), "01");
        assert_eq!(format_slot_number(2), "02");
        assert_eq!(format_slot_number(12), "12");
    }
}
