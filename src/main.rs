// Antigravity profile launcher: lists profiles under %APPDATA%\Antigravity*,
// labels each with its signed-in Google account, and opens the chosen one.
// Runs a small GUI window by default; `--list` or a numeric arg keeps CLI behaviour.
// shortcut: no running-instance detection; launching an already-open profile just focuses
// the existing window (Antigravity's single-instance lock). Add per-process cmdline checks
// only if focusing behaviour becomes confusing.
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Profile {
    name: String,
    dir: PathBuf,
    account: String,
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let cli = args.iter().any(|a| a == "--list")
        || args.get(1).and_then(|a| a.parse::<usize>().ok()).is_some();
    if cli {
        run_cli(&args);
    } else {
        run_gui();
    }
}

// ---------- CLI ----------

fn run_cli(args: &[String]) {
    let profiles = match discover_profiles() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    };
    if profiles.is_empty() {
        eprintln!("No Antigravity profiles found under %APPDATA%\\Antigravity*.");
        std::process::exit(1);
    }
    if args.iter().any(|a| a == "--list") {
        print_profiles(&profiles);
        return;
    }
    let choice = match args.get(1).and_then(|a| a.parse::<usize>().ok()) {
        Some(n) => n,
        None => {
            print_profiles(&profiles);
            print!("Open profile [1-{}] (blank = cancel): ", profiles.len());
            io::stdout().flush().ok();
            let mut line = String::new();
            io::stdin().read_line(&mut line).ok();
            match line.trim().parse::<usize>() {
                Ok(n) => n,
                Err(_) => return,
            }
        }
    };
    if choice == 0 || choice > profiles.len() {
        eprintln!("selection out of range");
        std::process::exit(1);
    }
    let p = &profiles[choice - 1];
    if let Err(e) = launch(p) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
    println!("Launched {} ({})", p.name, p.account);
}

fn print_profiles(profiles: &[Profile]) {
    println!("Antigravity profiles:");
    for (i, p) in profiles.iter().enumerate() {
        println!("  {}. {:<14} {}", i + 1, p.name, p.account);
    }
}

// ---------- GUI ----------

struct App {
    profiles: Vec<Profile>,
    status: String,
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
        Self { profiles, status }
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
        let p = &self.profiles[i];
        self.status = match launch(p) {
            Ok(()) => format!("Launched {} ({})", p.name, p.account),
            Err(e) => format!("error: {e}"),
        };
    }

    fn new_profile(&mut self) {
        self.status = match create_new_profile(&self.profiles) {
            Ok(name) => format!("Launched {name} — sign in, then Refresh."),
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

        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Antigravity Launcher");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Refresh").clicked() {
                    do_refresh = true;
                }
                if ui.button("New profile").clicked() {
                    do_new = true;
                }
            });
            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| {
                if self.profiles.is_empty() {
                    ui.label("No profiles found.");
                }
                for (i, p) in self.profiles.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.button(format!("Open {}", p.name)).clicked() {
                            open_idx = Some(i);
                        }
                        ui.monospace(&p.name);
                        ui.label(&p.account);
                    });
                }
            });
            ui.separator();
            ui.label(&self.status);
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

// Hide the console window Windows creates on a GUI double-click, but leave a terminal the
// user launched us from alone. A fresh console has only us attached (count == 1).
#[cfg(windows)]
fn hide_console_if_ours() {
    extern "system" {
        fn GetConsoleProcessList(process_list: *mut u32, count: u32) -> u32;
        fn GetConsoleWindow() -> isize;
        fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    }
    let mut buf = [0u32; 2];
    // SAFETY: standard Win32 queries; buffer sized for the count we pass.
    let attached = unsafe { GetConsoleProcessList(buf.as_mut_ptr(), buf.len() as u32) };
    if attached == 1 {
        let hwnd = unsafe { GetConsoleWindow() };
        if hwnd != 0 {
            unsafe {
                ShowWindow(hwnd, 0); // SW_HIDE
            }
        }
    }
}

fn run_gui() {
    #[cfg(windows)]
    hide_console_if_ours();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([480.0, 360.0])
            .with_min_inner_size([360.0, 220.0]),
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
