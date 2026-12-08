#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// Antigravity profile launcher: lists profiles under %APPDATA%\Antigravity*,
// labels each with its signed-in Google account, and opens the chosen one.
// GUI only (no console window in release builds).
// Profiles are launched one at a time: Antigravity keeps its login in a single Windows
// Credential Manager entry, so two live instances overwrite each other's account.
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct Profile {
    name: String,
    dir: PathBuf,
    account: String,
}

fn main() {
    run_gui();
}

// ---------- GUI ----------

struct App {
    profiles: Vec<Profile>,
    status: String,
    running: bool,
    last_check: Instant,
}

impl App {
    fn new() -> Self {
        let (profiles, status) = match discover_profiles() {
            Ok(p) if p.is_empty() => (p, "No profiles found. Use 'New profile'.".to_string()),
            Ok(p) => {
                let n = p.len();
                (p, format!("{n} profile(s)."))
            }
            Err(e) => (Vec::new(), format!("error: {e}")),
        };
        Self {
            profiles,
            status,
            running: antigravity_running(),
            last_check: Instant::now(),
        }
    }

    fn reload(&mut self) {
        match discover_profiles() {
            Ok(p) => {
                self.status = format!("{} profile(s).", p.len());
                self.profiles = p;
            }
            Err(e) => self.status = format!("error: {e}"),
        }
    }

    fn open(&mut self, i: usize) {
        if antigravity_running() {
            self.running = true;
            self.status = "Close Antigravity before opening another profile.".to_string();
            return;
        }
        let p = &self.profiles[i];
        self.status = match launch(p) {
            Ok(()) => {
                self.running = true;
                format!("Launched {} ({})", p.name, p.account)
            }
            Err(e) => format!("error: {e}"),
        };
    }

    fn new_profile(&mut self) {
        if antigravity_running() {
            self.running = true;
            self.status = "Close Antigravity before creating a new profile.".to_string();
            return;
        }
        self.status = match create_new_profile(&self.profiles) {
            Ok(name) => {
                self.running = true;
                format!("Launched {name} — sign in, then Refresh.")
            }
            Err(e) => format!("error: {e}"),
        };
        self.reload();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut eframe::egui::Ui, _frame: &mut eframe::Frame) {
        use eframe::egui;
        let mut open_idx = None;
        let mut do_refresh = false;
        let mut do_new = false;

        // Re-check once a second so the buttons unlock as soon as Antigravity exits.
        if self.last_check.elapsed() >= Duration::from_secs(1) {
            self.running = antigravity_running();
            self.last_check = Instant::now();
        }
        ui.ctx()
            .request_repaint_after(Duration::from_secs(1));
        let can_launch = !self.running;

        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Antigravity Launcher").heading());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(can_launch, egui::Button::new("New profile"))
                        .clicked()
                    {
                        do_new = true;
                    }
                    if ui.button("Refresh").clicked() {
                        do_refresh = true;
                    }
                });
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);

            if self.running {
                ui.colored_label(
                    egui::Color32::from_rgb(224, 168, 74),
                    "Antigravity is running — close it before opening another profile.",
                );
                ui.add_space(6.0);
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.profiles.is_empty() {
                        ui.label("No profiles yet. Click 'New profile' to create one.");
                        return;
                    }
                    for (i, p) in self.profiles.iter().enumerate() {
                        egui::Frame::group(ui.style())
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(egui::RichText::new(&p.name).strong());
                                        ui.label(
                                            egui::RichText::new(&p.account).monospace().weak(),
                                        );
                                    });
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .add_enabled(
                                                    can_launch,
                                                    egui::Button::new("Open")
                                                        .min_size(egui::vec2(72.0, 28.0)),
                                                )
                                                .clicked()
                                            {
                                                open_idx = Some(i);
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(6.0);
                    }
                });

            ui.separator();
            ui.label(egui::RichText::new(&self.status).small().weak());
        });

        if do_refresh {
            self.reload();
        }
        if do_new {
            self.new_profile();
        }
        if let Some(i) = open_idx {
            self.open(i);
        }
    }
}

fn run_gui() {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([520.0, 440.0])
            .with_min_inner_size([420.0, 280.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "Antigravity Launcher",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    ) {
        eprintln!("gui error: {e}");
        std::process::exit(1);
    }
}

// ---------- shared ----------

fn discover_profiles() -> io::Result<Vec<Profile>> {
    let appdata = env::var("APPDATA")
        .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "APPDATA not set"))?;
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
        profiles.push(Profile { name, dir, account });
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

fn read_account(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join("app_storage.json")).ok()?;
    account_from_storage(&raw)
}

// Pulls one string value out of the app's storage JSON without pulling in a JSON crate.
fn account_from_storage(raw: &str) -> Option<String> {
    let key = "\"agy.onboarding.lastLoginUsername\"";
    let after_key = &raw[raw.find(key)? + key.len()..];
    let after_colon = &after_key[after_key.find(':')? + 1..];
    let value = &after_colon[after_colon.find('"')? + 1..];
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

fn app_exe() -> PathBuf {
    let local = env::var("LOCALAPPDATA").unwrap_or_default();
    PathBuf::from(local)
        .join("Programs")
        .join("Antigravity")
        .join("Antigravity.exe")
}

fn require_exe() -> io::Result<PathBuf> {
    let exe = app_exe();
    if exe.exists() {
        Ok(exe)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Antigravity.exe not found at {}", exe.display()),
        ))
    }
}

// True when any Antigravity.exe image is running. Every profile shares one Windows
// Credential Manager login, so running two at once makes them overwrite each other's account.
fn antigravity_running() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq Antigravity.exe", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| process_listed(&o.stdout))
        .unwrap_or(false)
}

fn process_listed(stdout: &[u8]) -> bool {
    String::from_utf8_lossy(stdout).contains("Antigravity.exe")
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
    Command::new(&exe)
        .arg(format!("--user-data-dir={}", dir.display()))
        .spawn()?;
    Ok(name)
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
    fn detects_running_process() {
        let running = b"Antigravity.exe           3868 Console        1     94,312 K";
        let idle = b"INFO: No tasks are running which match the specified criteria.";
        assert!(process_listed(running));
        assert!(!process_listed(idle));
    }

    #[test]
    fn picks_next_profile_name() {
        let mk = |n: &str| Profile {
            name: n.to_string(),
            dir: PathBuf::new(),
            account: String::new(),
        };
        assert_eq!(next_profile_name(&[mk("Antigravity")]), "Antigravity2");
        assert_eq!(
            next_profile_name(&[mk("Antigravity"), mk("Antigravity2"), mk("Antigravity7")]),
            "Antigravity8"
        );
    }
}
