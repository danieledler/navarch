pub mod awake;
pub mod claude_unread;
mod commands;
pub mod db;
pub mod http;
pub mod limits;
pub mod mobile;
pub mod procs;
pub mod repo;
pub mod scanner;
pub mod tailscale;
pub mod usage;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{Emitter, Manager};

pub struct AppState {
    pub db: Mutex<rusqlite::Connection>,
    pub db_file: String,
    pub sessions: Arc<Mutex<Vec<scanner::Session>>>,
    /// Sessions Navarch opened in Claude, and when (scanner.rs `is_unread`).
    pub opened: Arc<Mutex<std::collections::HashMap<String, i64>>>,
    pub cpu: Mutex<procs::CpuMeter>,
    pub usage: Arc<usage::UsageCache>,
    pub limits: Mutex<limits::Watch>,
    pub mobile: mobile::Mobile,
    pub awake: awake::KeepAwake,
}

/// The managed state reached through the app handle, for the phone server (mobile.rs).
#[derive(Clone)]
pub struct AppRef(pub tauri::AppHandle);

impl AsRef<AppState> for AppRef {
    fn as_ref(&self) -> &AppState {
        self.0.state::<AppState>().inner()
    }
}

const SCAN_INTERVAL: Duration = Duration::from_secs(3);
const LIMIT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Only the app installed in /Applications (scripts/install-app.sh) opens the real database. Every other
/// build (dev windows, `cargo build`, `--dump-sessions`, bundles left in target/) gets a copy per checkout,
/// made on first launch, so a branch can't change real data or run an unfinished migration on it.
/// Delete `navarch-dev-<checkout>.db` to copy afresh.
fn database_path(data_dir: &Path) -> db::Res<PathBuf> {
    let real = data_dir.join("navarch.db");
    let Some(name) = dev_name() else { return Ok(real) };
    let dev = data_dir.join(format!("navarch-dev-{name}.db"));
    if !dev.exists() && real.exists() {
        db::copy_database(&real, &dev)?;
        mobile::forget(&rusqlite::Connection::open(&dev).map_err(db::err)?)?;
    }
    Ok(dev)
}

/// None for the app installed in /Applications; otherwise this checkout's name, for its own copies.
pub(crate) fn dev_name() -> Option<String> {
    if std::env::current_exe().is_ok_and(|p| p.starts_with("/Applications")) {
        return None;
    }
    let checkout = Path::new(env!("NAVARCH_CHECKOUT")).file_name().unwrap_or_default().to_string_lossy();
    Some(checkout.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect())
}

/// Keeps the usage-limit alert file in step with plan usage: read every 10 minutes, or every 1 to 5
/// near or past a threshold (`limits::max_age`). Tells the UI when a new alert goes
/// out to sessions. Dev builds keep the 10 minutes: their alerts go to a file no hook reads.
fn start_limit_watch(app: tauri::AppHandle) {
    let installed = dev_name().is_none();
    std::thread::Builder::new()
        .name("navarch-limits".into())
        .spawn(move || {
            let mut max_age = usage::MAX_AGE_MS;
            // The last two good readings, for how fast usage rises.
            let (mut prev, mut last): (Option<usage::Usage>, Option<usage::Usage>) = (None, None);
            loop {
                let st = app.state::<AppState>();
                let usage = st.usage.get(max_age);
                if let Some(notice) = st.usage.claim_notice(db::now_ms()) {
                    notify(&app, notice);
                }
                // A failed fetch says nothing about usage: keep the alert as it is.
                if usage.error.is_none() {
                    if last.as_ref().is_none_or(|l| l.fetched_at != usage.fetched_at) {
                        prev = last.replace(usage.clone());
                    }
                    if let Ok(mut w) = st.limits.lock() {
                        if installed {
                            max_age = limits::max_age(prev.as_ref(), &usage, &w.thresholds);
                        }
                        if let Some(summary) = w.update(&usage) {
                            let _ = app.emit("limit-alert", summary);
                        }
                    }
                }
                std::thread::sleep(LIMIT_CHECK_INTERVAL);
            }
        })
        .expect("spawn limit watch thread");
}

/// A sign-out, or a sign-in about to run out: usage and limit alerts stop until Claude Code is signed
/// in again. Clicking it brings Navarch forward, where the fix is.
fn notify(app: &tauri::AppHandle, notice: usage::Notice) {
    use tauri_plugin_notification::NotificationExt;
    let (title, body) = match notice {
        usage::Notice::SignedOut => (
            "Claude Code is signed out".to_string(),
            "Navarch can't read plan usage or warn sessions near a limit. Click Claude in Navarch's status bar to sign in again.".to_string(),
        ),
        usage::Notice::EndsSoon(at) => {
            let when = chrono::DateTime::from_timestamp_millis(at).map(|t| t.with_timezone(&chrono::Local).format("%a %-d %b, %H:%M").to_string());
            (
                format!("Claude Code's sign-in runs out {}", when.unwrap_or_else(|| "soon".into())),
                "Sign in again now to keep plan usage and limit alerts working: click Claude in Navarch's status bar.".to_string(),
            )
        }
    };
    let _ = app.notification().builder().title(title).body(body).show();
}

fn start_scanner(
    app: tauri::AppHandle,
    db_path: std::path::PathBuf,
    sessions: Arc<Mutex<Vec<scanner::Session>>>,
    opened: Arc<Mutex<std::collections::HashMap<String, i64>>>,
) {
    std::thread::Builder::new()
        .name("navarch-scanner".into())
        .spawn(move || {
            let mut sc = match db::open(&db_path).and_then(scanner::Scanner::new) {
                Ok(mut s) => {
                    s.opened = opened;
                    s
                }
                Err(e) => {
                    eprintln!("navarch: scanner failed to start: {e}");
                    return;
                }
            };
            let mut prev = String::new();
            let mut first = true;
            loop {
                // First pass publishes metadata + stored totals immediately; the full
                // (possibly slow, first-run) transcript parse follows right after.
                let list = if first { sc.scan_quick() } else { sc.scan() };
                let json = serde_json::to_string(&list).unwrap_or_default();
                if json != prev {
                    if let Ok(mut g) = sessions.lock() {
                        *g = list.clone();
                    }
                    let _ = app.emit("sessions-updated", &list);
                    prev = json;
                }
                if !first {
                    std::thread::sleep(SCAN_INTERVAL);
                }
                first = false;
            }
        })
        .expect("spawn scanner thread");
}

/// When the UI last asked for CPU numbers (ms): the CPU popover's history, polled every 2 s while
/// it's open, and the status bar's stats, polled every 10 s while a window shows.
static CPU_WATCHED_AT: AtomicI64 = AtomicI64::new(0);
static CPU_SHOWN_AT: AtomicI64 = AtomicI64::new(0);
static CPU_SAMPLER: OnceLock<std::thread::Thread> = OnceLock::new();

/// Sample every 2 s while you watch the CPU popover, every 10 s while the status bar shows, and
/// every minute otherwise, which keeps the popover's 10-minute history filled.
fn cpu_interval() -> Duration {
    let now = db::now_ms();
    if now - CPU_WATCHED_AT.load(Ordering::Relaxed) < 6_000 {
        procs::CPU_SAMPLE_INTERVAL
    } else if now - CPU_SHOWN_AT.load(Ordering::Relaxed) < 25_000 {
        Duration::from_secs(10)
    } else {
        Duration::from_secs(60)
    }
}

/// The UI asked for CPU numbers (`watched`: the popover); wake the sampler if it's now due.
pub fn cpu_wanted(watched: bool) {
    let at = if watched { &CPU_WATCHED_AT } else { &CPU_SHOWN_AT };
    at.store(db::now_ms(), Ordering::Relaxed);
    if let Some(t) = CPU_SAMPLER.get() {
        t.unpark();
    }
}

fn start_cpu_sampler(app: tauri::AppHandle) {
    std::thread::Builder::new()
        .name("navarch-cpu".into())
        .spawn(move || {
            let _ = CPU_SAMPLER.set(std::thread::current());
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
            let mut last: Option<std::time::Instant> = None;
            loop {
                let every = cpu_interval();
                if last.is_none_or(|t| t.elapsed() >= every) {
                    if let Ok(mut m) = app.state::<AppState>().cpu.lock() {
                        m.sample();
                    }
                    last = Some(std::time::Instant::now());
                }
                // Woken early by `cpu_wanted` when the popover opens.
                std::thread::park_timeout(last.map_or(every, |t| every.saturating_sub(t.elapsed())));
            }
        })
        .expect("spawn cpu sampler thread");
}

/// Edit › Undo, kept so the UI can name the action it will undo.
struct UndoMenuItem(tauri::menu::MenuItem<tauri::Wry>);

#[tauri::command]
fn set_undo_menu(app: tauri::AppHandle, text: String, enabled: bool) -> Result<(), String> {
    if let Some(item) = app.try_state::<UndoMenuItem>() {
        item.0.set_text(text).map_err(|e| e.to_string())?;
        item.0.set_enabled(enabled).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The default macOS menu, except Edit › Undo (⌘Z) is ours: it asks the UI to undo, which
/// undoes the last Navarch action, or the text edit when a field has focus.
#[cfg(target_os = "macos")]
fn app_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, MenuItemKind};
    let menu = Menu::default(app)?;
    for item in menu.items()? {
        let Some(edit) = item.as_submenu() else { continue };
        if edit.text()? != "Edit" {
            continue;
        }
        for (i, it) in edit.items()?.into_iter().enumerate() {
            if matches!(&it, MenuItemKind::Predefined(p) if p.text().is_ok_and(|t| t == "Undo")) {
                let undo = MenuItem::with_id(app, "undo", "Undo", true, Some("CmdOrCtrl+Z"))?;
                edit.remove(&it)?;
                edit.insert(&undo, i)?;
                app.manage(UndoMenuItem(undo));
                break;
            }
        }
    }
    Ok(menu)
}

/// Dev builds get a dark-red Dock icon, so a dev window can't pass for the installed app. Runs on
/// `Ready`, right after Tauri has set the dev build's icon from `icons/icon.icns`.
#[cfg(all(dev, target_os = "macos"))]
fn set_dev_dock_icon() {
    use objc2::{AllocAnyThread, MainThreadMarker};
    use objc2_app_kit::{NSApplication, NSImage};
    use objc2_foundation::NSData;
    let Some(mtm) = MainThreadMarker::new() else { return };
    let data = NSData::with_bytes(include_bytes!("../icons/icon-dev.png"));
    if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &data) {
        unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&icon)) };
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .on_menu_event(|app, event| {
            if event.id().as_ref() == "undo" {
                let _ = app.emit("menu-undo", ());
            }
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_menu(app_menu(app.handle())?)?;
            let dir = app.path().app_data_dir()?;
            let db_path = database_path(&dir)?;
            let conn = db::open(&db_path)?;
            let thresholds = limits::load(&conn)?;
            let keep_awake = awake::load(&conn)?;
            let watch = limits::Watch::new(limits::Files::new(&dir, dev_name().as_deref()), thresholds);
            let sessions = Arc::new(Mutex::new(Vec::new()));
            let opened = Arc::new(Mutex::new(std::collections::HashMap::new()));
            let port = mobile::port_for(dev_name().is_none(), std::env::var(mobile::PORT_ENV).ok().as_deref());
            let handle = app.handle().clone();
            let mobile = mobile::Mobile::new(&conn, port, Box::new(move |event| {
                let _ = handle.emit(event, ());
            }));
            app.manage(AppState {
                db: Mutex::new(conn),
                db_file: db_path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                sessions: sessions.clone(),
                opened: opened.clone(),
                cpu: Mutex::new(procs::CpuMeter::new()),
                usage: Arc::new(usage::UsageCache::new(Some(dir.join(usage::CACHE_FILE)))),
                limits: Mutex::new(watch),
                mobile,
                awake: awake::KeepAwake::new(match dev_name() {
                    Some(dev) => format!("Navarch ({dev} dev build) keeps this Mac awake for Claude sessions"),
                    None => "Navarch keeps this Mac awake for Claude sessions".into(),
                }),
            });
            // Off until the status bar's coffee cup turns it on; the choice outlasts a restart.
            if let Err(e) = app.state::<AppState>().awake.set(keep_awake) {
                eprintln!("keep awake: {e}");
            }
            start_scanner(app.handle().clone(), db_path, sessions, opened);
            start_cpu_sampler(app.handle().clone());
            start_limit_watch(app.handle().clone());
            if app.state::<AppState>().mobile.enabled() {
                let app = AppRef(app.handle().clone());
                std::thread::spawn(move || {
                    if mobile::start_if_enabled(app.clone(), 10) && dev_name().is_none() {
                        // The installed app takes https://<this Mac>/ back from a dev build, or sets it up.
                        // Told to the UI as a toast: from Finder, stderr goes nowhere. (Not MOBILE_CHANGED, which
                        // would end a pairing code on screen; the popover reads Serve each time it opens.)
                        let s = tailscale::serve(port, true, true, false);
                        let error = s.error.is_some();
                        if let Some(msg) = s.changed.or(s.error) {
                            eprintln!("phone access: {msg}");
                            let _ = app.0.emit("phone-serve", serde_json::json!({ "message": msg, "error": error }));
                        }
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_snapshot,
            commands::create_space,
            commands::update_space,
            commands::delete_space,
            commands::create_project,
            commands::update_project,
            commands::change_project_folder,
            commands::reorder_projects,
            commands::delete_project,
            commands::create_task,
            commands::update_task,
            commands::delete_task,
            commands::restore_task,
            commands::create_period,
            commands::update_period,
            commands::delete_period,
            commands::set_period_task,
            commands::set_week_task,
            commands::link_session,
            commands::open_new_session,
            commands::open_session,
            commands::reveal_path,
            commands::get_sessions,
            commands::get_system_stats,
            commands::get_cpu_history,
            commands::get_build_info,
            commands::get_usage,
            commands::sign_in_claude,
            commands::get_limit_alerts,
            commands::set_limit_thresholds,
            commands::get_keep_awake,
            commands::set_keep_awake,
            commands::get_mobile_access,
            commands::set_mobile_access,
            commands::new_pairing_code,
            commands::reset_mobile_token,
            commands::detect_tailscale,
            commands::tailscale_serve_status,
            commands::tailscale_serve,
            commands::open_tailscale_login,
            commands::get_repo_overview,
            commands::get_repo_github,
            commands::find_repos,
            commands::git_fetch,
            commands::git_push,
            commands::git_pull,
            commands::open_url,
            set_undo_menu,
        ])
        .build(tauri::generate_context!())
        .expect("error while running Navarch")
        .run(|_app, event| {
            if let tauri::RunEvent::Exit = event {
                usage::cancel_sign_in();
            }
            #[cfg(all(dev, target_os = "macos"))]
            if let tauri::RunEvent::Ready = event {
                set_dev_dock_icon();
            }
        });
}

/// `navarch --dump-sessions`: one full scan without the GUI, compact JSON summary to stdout.
pub fn dump_sessions() -> Result<(), String> {
    let path = database_path(&dirs::data_dir().ok_or("no data dir")?.join("se.icelab.navarch"))?;
    let t0 = std::time::Instant::now();
    let mut sc = scanner::Scanner::new(db::open(&path)?)?;
    sc.procs.refresh(); // CPU baseline
    std::thread::sleep(Duration::from_millis(500));
    let list = sc.scan();
    let mut by_status = serde_json::Map::new();
    for s in &list {
        let e = by_status.entry(s.status.clone()).or_insert(serde_json::json!(0));
        *e = serde_json::json!(e.as_i64().unwrap_or(0) + 1);
    }
    let sample: Vec<_> = list
        .iter()
        .take(5)
        .map(|s| {
            serde_json::json!({
                "id": s.id, "title": s.title, "cwd": s.cwd, "status": s.status,
                "procs": s.procs, "cpu": s.cpu, "tokens": s.tokens, "tokenRate": s.token_rate, "activeMs": s.active_ms,
                "days": s.days.len(), "taskId": s.task_id,
                "lastPrompt": s.last_prompt.as_deref().map(|p| p.chars().take(60).collect::<String>()),
                "lastReply": s.last_reply.as_deref().map(|p| p.chars().take(60).collect::<String>()),
            })
        })
        .collect();
    let out = serde_json::json!({
        "count": list.len(),
        "byStatus": by_status,
        "running": list.iter().filter(|s| s.running).count(),
        "totalTokens": list.iter().map(|s| s.tokens).sum::<i64>(),
        "tokenRate": list.iter().map(|s| s.token_rate).sum::<i64>(),
        "scanMs": t0.elapsed().as_millis() as u64,
        "sample": sample,
    });
    println!("{}", serde_json::to_string_pretty(&out).map_err(db::err)?);
    Ok(())
}
