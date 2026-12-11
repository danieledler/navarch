//! Claude plan usage limits via the OAuth usage endpoint. The token is read from the macOS
//! keychain on each fetch and never logged, cached, or returned.
//!
//! Every Navarch process on the Mac (the installed app, dev windows) shares one cache file beside
//! the database, so they make one request per interval between them. After a 429 nobody asks again
//! until the backoff is over, and a failed request keeps the last good numbers, marked with the error.
//!
//! The keychain token lasts 8 hours, and only Claude Code renews it, when it makes a request of its own; the
//! desktop app's Code tab never renews this copy. So when it has expired, Navarch has Claude Code make the
//! smallest request it can (`renew`), at most every half hour, and asks again.
//!
//! Renewing needs Claude Code's refresh token, which runs out too (its own expiry, weeks on). Then Claude
//! Code clears the keychain copy and is signed out: only a new sign-in helps, so the usage says
//! `needs_sign_in`, `sign_in` runs `claude auth login` (it opens the browser), and the limit watch
//! posts one notification per sign-out, claimed through the shared file so only one process posts it.

use crate::db::now_ms;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const CACHE_FILE: &str = "usage-cache.json";
/// Usage is read again once it's this old. The endpoint is undocumented and rate-limits hard: one
/// request a minute drew 429s within minutes, so the base pace is slow and only the limit watch, near a
/// threshold, asks sooner (`limits::max_age`).
pub const MAX_AGE_MS: i64 = 10 * 60_000;
/// The soonest any caller may ask again, such as the usage popover when it opens.
pub const MIN_AGE_MS: i64 = 60_000;
/// For an hour after a 429, nothing asks more often than every 5 minutes, so the pace that drew it
/// doesn't come back the moment a request gets through.
const CALM_FOR_MS: i64 = 60 * 60_000;
const CALM_MIN_AGE_MS: i64 = 5 * 60_000;
/// Backoff after 429s in a row: 5, 10, 20, then 30 minutes. A longer Retry-After wins; a shorter one
/// doesn't, since the endpoint has kept answering 429 for many minutes while asking for under a minute.
const BACKOFF_FIRST_MS: i64 = 5 * 60_000;
const BACKOFF_MAX_MS: i64 = 30 * 60_000;
/// Retry-After is honoured up to this, so a garbled value can't stop updates for good.
const RETRY_AFTER_MAX_MS: i64 = 60 * 60_000;
/// At most one renewal per this, so a Claude Code that can't renew (signed out) isn't run every 5 minutes.
const RENEW_EVERY_MS: i64 = 30 * 60_000;
const RENEW_TIMEOUT: Duration = Duration::from_secs(60);
/// A notification goes out this long before the sign-in runs out (the UI warns from 3 days before).
/// Signing in again early moves the end out (about 30 days), so the heads-up can prevent the gap.
const SIGN_IN_NOTICE_MS: i64 = 24 * 3_600_000;
/// How long `claude auth login` may wait for the browser before Navarch gives up on it.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub percent: f64,
    pub resets_at: Option<String>,
}

/// A weekly limit of one model's own, beside the weekly limit for all models (Fable has one).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelWindow {
    /// The model as Claude names it: "Fable".
    pub model: String,
    #[serde(flatten)]
    pub window: UsageWindow,
}

/// With `error` set, the windows (if any) are the last good numbers, from `fetched_at`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    #[serde(default)]
    pub model_weekly: Vec<ModelWindow>,
    pub error: Option<String>,
    pub fetched_at: i64,
    /// Claude Code is signed out, or its sign-in expired and couldn't be renewed: only a new sign-in helps.
    #[serde(default)]
    pub needs_sign_in: bool,
    /// When Claude Code's sign-in runs out (its refresh token's expiry), as of the last good request.
    #[serde(default)]
    pub sign_in_ends_at: Option<i64>,
}

/// The shared cache file's contents: usage plus request bookkeeping. Never the token.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
struct Shared {
    usage: Usage,
    /// When some process last asked the server, whatever the answer.
    asked_at: i64,
    /// After a 429: no request before this time, forced or not.
    retry_at: i64,
    /// 429s in a row, for the backoff.
    rate_limited: u32,
    /// When the last 429 came, kept after later successes: for an hour after it, requests stay slow.
    limited_at: i64,
    /// When some process last had Claude Code renew the token.
    renewed_at: i64,
    /// Why that renewal failed; cleared once a request works again.
    renew_error: Option<String>,
    /// Some process has posted the notification for this sign-out; cleared once a request works again.
    sign_in_noticed: bool,
    /// The sign-in end the "runs out soon" notification went out for.
    ends_noticed: Option<i64>,
}

/// A notification to post, claimed by one Navarch process.
#[derive(Debug, PartialEq)]
pub enum Notice {
    SignedOut,
    /// The sign-in runs out at this time, within a day.
    EndsSoon(i64),
}

enum Outcome {
    /// The 5-hour and weekly windows, the models' own weekly windows, and when the sign-in runs out.
    Usage(Option<UsageWindow>, Option<UsageWindow>, Vec<ModelWindow>, Option<i64>),
    RateLimited(Option<i64>),
    /// The token has expired (or was refused): time to renew it.
    Expired,
    /// The keychain holds no token: Claude Code is signed out, and renewing can't help.
    SignedOut,
    Failed(String),
}

/// Whether to ask the server now, for a caller that wants numbers at most `max_age` old, or serve the
/// cached ones.
fn should_fetch(s: &Shared, max_age: i64, now: i64) -> bool {
    if now < s.retry_at {
        return false;
    }
    let floor = if now - s.limited_at < CALM_FOR_MS { CALM_MIN_AGE_MS } else { MIN_AGE_MS };
    now - s.asked_at >= max_age.max(floor)
}

/// Wait after the n-th 429 in a row (n ≥ 1), unless Retry-After asks for longer.
fn backoff_ms(n: u32) -> i64 {
    (BACKOFF_FIRST_MS << n.saturating_sub(1).min(8)).min(BACKOFF_MAX_MS)
}

/// Retry-After as milliseconds from `now`: delay-seconds or an HTTP date.
fn retry_after_ms(v: &str, now: i64) -> Option<i64> {
    let v = v.trim();
    if let Ok(s) = v.parse::<i64>() {
        return Some(s.max(0) * 1000);
    }
    let at = chrono::DateTime::parse_from_rfc2822(v).ok()?.timestamp_millis();
    Some((at - now).max(0))
}

fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

const SIGNED_OUT: &str = "Claude Code is signed out, so Navarch can't read plan usage or warn sessions near a limit. Sign in again to fix it.";

fn expired_message(renew_error: Option<&str>) -> String {
    match renew_error {
        Some(e) => format!("Claude Code's sign-in expired and Navarch couldn't renew it ({e}). Sign in again to fix it."),
        None => "Claude Code's sign-in expired".into(),
    }
}

/// The cache after a request made at `now`.
fn record(prev: Shared, outcome: Outcome, now: i64) -> Shared {
    let failed = |error: String, retry_at, rate_limited, needs_sign_in| {
        let had_numbers = prev.usage.five_hour.is_some() || prev.usage.seven_day.is_some();
        let fetched_at = if had_numbers { prev.usage.fetched_at } else { now };
        Shared {
            usage: Usage { error: Some(error), fetched_at, needs_sign_in, ..prev.usage.clone() },
            asked_at: now,
            retry_at,
            rate_limited,
            ..prev.clone()
        }
    };
    match outcome {
        Outcome::Usage(five_hour, seven_day, model_weekly, sign_in_ends_at) => Shared {
            usage: Usage { five_hour, seven_day, model_weekly, error: None, fetched_at: now, needs_sign_in: false, sign_in_ends_at },
            asked_at: now,
            retry_at: 0,
            rate_limited: 0,
            limited_at: prev.limited_at,
            renewed_at: prev.renewed_at,
            renew_error: None,
            sign_in_noticed: false,
            ends_noticed: prev.ends_noticed,
        },
        Outcome::RateLimited(retry_after) => {
            let n = prev.rate_limited + 1;
            let wait = backoff_ms(n).max(retry_after.map_or(0, |ms| ms.min(RETRY_AFTER_MAX_MS)));
            let retry_at = now + wait;
            let s = failed(format!("Usage requests rate-limited (HTTP 429); next try at {}", clock(retry_at)), retry_at, n, false);
            Shared { limited_at: now, ..s }
        }
        Outcome::Expired => {
            let renew_failed = prev.renew_error.is_some();
            failed(expired_message(prev.renew_error.as_deref()), 0, prev.rate_limited, renew_failed)
        }
        Outcome::SignedOut => failed(SIGNED_OUT.into(), 0, prev.rate_limited, true),
        Outcome::Failed(e) => failed(e, 0, prev.rate_limited, false),
    }
}

pub struct UsageCache {
    file: Option<PathBuf>,
    /// This process's copy, used when the file can't be opened; the lock also keeps its threads in line.
    mem: Mutex<Shared>,
}

impl UsageCache {
    /// `file` is shared by every Navarch process; None keeps the cache in memory.
    pub fn new(file: Option<PathBuf>) -> Self {
        UsageCache { file, mem: Mutex::new(Shared::default()) }
    }

    /// A cache holding `u` from 2 minutes ago: fresh for `get(MAX_AGE_MS)`, stale enough that
    /// `get(MIN_AGE_MS)` would ask the server, so tests can tell the two apart without the network.
    #[cfg(test)]
    pub fn holding(u: Usage) -> Self {
        let shared = Shared { usage: u, asked_at: now_ms() - 2 * 60_000, ..Shared::default() };
        UsageCache { file: None, mem: Mutex::new(shared) }
    }

    /// Usage at most `max_age` old (`MAX_AGE_MS` for the base pace), asking the server if the cache is
    /// older, within the limits above. A rate-limited or failed request returns the cache with its error.
    pub fn get(&self, max_age: i64) -> Usage {
        self.get_with(max_age, now_ms(), request, renew)
    }

    /// Holds the file lock while deciding, fetching and renewing, so other processes wait for the
    /// answer instead of asking (or renewing) too.
    fn get_with(
        &self,
        max_age: i64,
        now: i64,
        mut request: impl FnMut() -> Outcome,
        renew: impl FnOnce() -> Result<(), String>,
    ) -> Usage {
        self.update(|shared| {
            if should_fetch(shared, max_age, now) {
                let mut outcome = request();
                if matches!(outcome, Outcome::Expired) && now - shared.renewed_at >= RENEW_EVERY_MS {
                    shared.renewed_at = now;
                    shared.renew_error = match renew() {
                        Ok(()) => {
                            outcome = request();
                            matches!(outcome, Outcome::Expired).then(|| "still expired after renewing".to_string())
                        }
                        Err(e) => Some(e),
                    };
                }
                *shared = record(shared.clone(), outcome, now);
            }
            shared.usage.clone()
        })
    }

    /// The notification due at `now`, for the one caller across Navarch processes that should post it:
    /// once per sign-out, and once per sign-in end that's less than a day away.
    pub fn claim_notice(&self, now: i64) -> Option<Notice> {
        self.update(|s| {
            if s.usage.needs_sign_in {
                return (!std::mem::replace(&mut s.sign_in_noticed, true)).then_some(Notice::SignedOut);
            }
            let ends = s.usage.sign_in_ends_at.filter(|e| *e > now && *e - now <= SIGN_IN_NOTICE_MS)?;
            (s.ends_noticed.replace(ends) != Some(ends)).then_some(Notice::EndsSoon(ends))
        })
    }

    /// After a sign-in: the next `get` asks the server, and may renew right away should that be needed.
    pub fn signed_in(&self) {
        self.update(|s| {
            s.asked_at = 0;
            s.renewed_at = 0;
            s.renew_error = None;
        })
    }

    /// Runs `f` on the shared state under the file lock, and writes back what it changed.
    fn update<R>(&self, f: impl FnOnce(&mut Shared) -> R) -> R {
        let mut mem = lock(&self.mem);
        let mut file = self.file.as_ref().and_then(|p| open_locked(p).ok());
        let mut shared = file.as_mut().and_then(read_shared).unwrap_or_else(|| mem.clone());
        let before = shared.clone();
        let r = f(&mut shared);
        if let Some(file) = file.as_mut().filter(|_| shared != before) {
            let _ = write_shared(file, &shared);
        }
        *mem = shared;
        r
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Opens the cache file with an exclusive lock, released when the file is dropped.
fn open_locked(path: &Path) -> std::io::Result<File> {
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    f.lock()?;
    Ok(f)
}

fn read_shared(f: &mut File) -> Option<Shared> {
    let mut s = String::new();
    f.read_to_string(&mut s).ok()?;
    serde_json::from_str(&s).ok()
}

fn write_shared(f: &mut File, s: &Shared) -> std::io::Result<()> {
    f.set_len(0)?;
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&serde_json::to_vec(s).map_err(std::io::Error::other)?)
}

struct Token {
    access: String,
    expires_at: Option<i64>,
    /// The refresh token's expiry: past it Claude Code can't renew, and signs out.
    sign_in_ends_at: Option<i64>,
}

/// The keychain token, or None when Claude Code is signed out: no keychain item, no Claude login in
/// it, or the empty token Claude Code leaves behind when its sign-in runs out.
fn read_token() -> Result<Option<Token>, String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", "Claude Code-credentials", "-w"])
        .output()
        .map_err(|_| "Could not run security".to_string())?;
    if !out.status.success() {
        return Ok(None);
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|_| "Unreadable Claude Code credentials".to_string())?;
    let oauth = v.get("claudeAiOauth");
    let Some(token) = oauth.and_then(|o| o.get("accessToken")).and_then(|t| t.as_str()).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    let ms = |key| oauth.and_then(|o| o.get(key)).and_then(|e| e.as_f64()).map(|e| e as i64);
    let sign_in_ends_at = ms("refreshTokenExpiresAt").filter(|e| *e > 0);
    Ok(Some(Token { access: token.to_string(), expires_at: ms("expiresAt"), sign_in_ends_at }))
}

fn window(v: &serde_json::Value, key: &str) -> Option<UsageWindow> {
    let w = v.get(key)?;
    if w.is_null() {
        return None;
    }
    Some(UsageWindow {
        percent: w.get("utilization").and_then(|x| x.as_f64()).unwrap_or(0.0),
        resets_at: w.get("resets_at").and_then(|x| x.as_str()).map(|s| s.to_string()),
    })
}

/// The weekly limits scoped to one model, from the response's `limits` list: `{"kind": "weekly_scoped",
/// "percent": 72, "resets_at": …, "scope": {"model": {"id": null, "display_name": "Fable"}}}`.
fn model_weekly(v: &serde_json::Value) -> Vec<ModelWindow> {
    let limits = v.get("limits").and_then(|l| l.as_array()).map(Vec::as_slice).unwrap_or_default();
    limits
        .iter()
        .filter(|l| l.get("kind").and_then(|k| k.as_str()) == Some("weekly_scoped"))
        .filter_map(|l| {
            let model = l.pointer("/scope/model")?;
            let name = ["display_name", "id"].iter().find_map(|k| model.get(*k).and_then(|n| n.as_str()))?;
            Some(ModelWindow {
                model: name.to_string(),
                window: UsageWindow {
                    percent: l.get("percent").and_then(|x| x.as_f64())?,
                    resets_at: l.get("resets_at").and_then(|x| x.as_str()).map(|s| s.to_string()),
                },
            })
        })
        .collect()
}

fn request() -> Outcome {
    let Token { access: token, expires_at, sign_in_ends_at } = match read_token() {
        Ok(Some(t)) => t,
        Ok(None) => return Outcome::SignedOut,
        Err(e) => return Outcome::Failed(e),
    };
    if expires_at.is_some_and(|e| e <= now_ms()) {
        return Outcome::Expired;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into();
    let res = agent
        .get(URL)
        .header("Authorization", &format!("Bearer {token}"))
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("User-Agent", "navarch/0.1")
        .call();
    drop(token);
    let Ok(mut res) = res else { return Outcome::Failed("Usage request failed (network)".into()) };
    match res.status().as_u16() {
        200..=299 => {}
        401 => return Outcome::Expired,
        429 => {
            let retry_after = res.headers().get("retry-after").and_then(|v| v.to_str().ok());
            return Outcome::RateLimited(retry_after.and_then(|v| retry_after_ms(v, now_ms())));
        }
        c => return Outcome::Failed(format!("Usage request failed (HTTP {c})")),
    }
    let Ok(body) = res.body_mut().read_to_string() else {
        return Outcome::Failed("Could not read usage response".into());
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) else {
        return Outcome::Failed("Unexpected usage response".into());
    };
    Outcome::Usage(window(&v, "five_hour"), window(&v, "seven_day"), model_weekly(&v), sign_in_ends_at)
}

/// Has Claude Code renew its keychain token by making the smallest request it can: Haiku, no tools, no
/// settings (so no hooks), and no saved session (so nothing for the scanner). Navarch never touches the
/// token itself.
fn renew() -> Result<(), String> {
    let mut cmd = claude_command()?;
    cmd.args(["-p", "Reply with OK.", "--model", "haiku", "--no-session-persistence", "--tools", "", "--setting-sources", ""]);
    let mut child = cmd.spawn().map_err(|_| "couldn't run claude".to_string())?;
    let deadline = Instant::now() + RENEW_TIMEOUT;
    loop {
        if let Some(result) = ended(&mut child, deadline) {
            return result;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The `claude auth login` under way, with its number: starting another one replaces it.
static SIGN_IN: Mutex<Option<(u64, Child)>> = Mutex::new(None);

/// Starts `claude auth login`, which opens Claude's sign-in page in the browser and waits for it to come
/// back with a new token for the keychain. `done` hears how it ended, unless a later sign-in replaced it.
pub fn sign_in(done: impl FnOnce(Result<(), String>) + Send + 'static) -> Result<(), String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut cmd = claude_command()?;
    cmd.args(["auth", "login"]);
    let child = cmd.spawn().map_err(|_| "Couldn't run claude".to_string())?;
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Some((_, mut old)) = lock(&SIGN_IN).replace((id, child)) {
        let _ = old.kill();
        let _ = old.wait();
    }
    let deadline = Instant::now() + SIGN_IN_TIMEOUT;
    std::thread::Builder::new()
        .name("navarch-sign-in".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(500));
            let mut slot = lock(&SIGN_IN);
            let Some((_, child)) = slot.as_mut().filter(|(current, _)| *current == id) else { return };
            if let Some(result) = ended(child, deadline) {
                *slot = None;
                drop(slot);
                return done(result.map_err(|e| if e == "claude timed out" { "Sign-in timed out".into() } else { e }));
            }
        })
        .map_err(|_| "Couldn't wait for claude".to_string())?;
    Ok(())
}

/// Stops a sign-in still waiting for the browser, so it doesn't outlive Navarch.
pub fn cancel_sign_in() {
    if let Some((_, mut child)) = lock(&SIGN_IN).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// `claude` set up to run on its own: in the temp folder, with no input, and output kept for the error.
/// Inherited CLAUDE*/ANTHROPIC* variables are dropped: a dev window started from a Claude session carries
/// them, and a token or key in them would leave the keychain copy as it is.
fn claude_command() -> Result<Command, String> {
    let bin = claude_bin().ok_or("no claude command found")?;
    let mut cmd = Command::new(bin);
    cmd.current_dir(std::env::temp_dir()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(|k| k.starts_with("CLAUDE") || k.starts_with("ANTHROPIC")) {
            cmd.env_remove(k);
        }
    }
    Ok(cmd)
}

/// How `child` ended, once it has: on failure, the last thing it said. Kills it past `deadline`.
fn ended(child: &mut Child, deadline: Instant) -> Option<Result<(), String>> {
    match child.try_wait() {
        Ok(Some(status)) if status.success() => Some(Ok(())),
        Ok(Some(status)) => Some(Err(last_words(child).unwrap_or_else(|| format!("claude exited with {}", status.code().unwrap_or(-1))))),
        Ok(None) if Instant::now() < deadline => None,
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            Some(Err("claude timed out".into()))
        }
        Err(_) => Some(Err("couldn't run claude".into())),
    }
}

/// The last line an ended `claude` wrote, stderr first (`-p` puts its errors on stdout), skipping
/// `auth login`'s prompt for a pasted code. Short, so it fits in the usage error.
fn last_words(child: &mut Child) -> Option<String> {
    let read = |r: Option<&mut dyn Read>| {
        let mut s = String::new();
        r.map(|r| r.read_to_string(&mut s));
        s.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("Paste code")).last().map(str::to_string)
    };
    let line = read(child.stderr.as_mut().map(|r| r as &mut dyn Read)).or_else(|| read(child.stdout.as_mut().map(|r| r as &mut dyn Read)))?;
    Some(match line.char_indices().nth(160) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line,
    })
}

/// The claude command: an app from Finder gets a bare PATH, so the usual install places come first.
fn claude_bin() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let known = home
        .iter()
        .flat_map(|h| [h.join(".local/bin/claude"), h.join(".claude/local/claude")])
        .chain(["/opt/homebrew/bin/claude", "/usr/local/bin/claude"].map(PathBuf::from));
    let on_path = std::env::var_os("PATH").into_iter().flat_map(|p| std::env::split_paths(&p).map(|d| d.join("claude")).collect::<Vec<_>>());
    known.chain(on_path).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const MIN: i64 = 60_000;

    fn ok(five: f64) -> Outcome {
        Outcome::Usage(Some(UsageWindow { percent: five, resets_at: None }), None, vec![], None)
    }

    #[test]
    fn model_weekly_reads_scoped_limits() {
        let v = serde_json::json!({ "limits": [
            { "kind": "session", "percent": 10, "resets_at": "2026-12-11T11:00:00Z", "scope": null },
            { "kind": "weekly_all", "percent": 46, "resets_at": "2026-12-12T16:00:00Z", "scope": null },
            { "kind": "weekly_scoped", "percent": 72, "resets_at": "2026-12-12T16:00:00Z",
              "scope": { "model": { "id": null, "display_name": "Fable" }, "surface": null } },
            { "kind": "weekly_scoped", "percent": 5, "scope": { "model": null, "surface": "cowork" } },
        ] });
        let fable = UsageWindow { percent: 72.0, resets_at: Some("2026-12-12T16:00:00Z".into()) };
        assert_eq!(model_weekly(&v), vec![ModelWindow { model: "Fable".into(), window: fable }]);
        assert_eq!(model_weekly(&serde_json::json!({ "limits": null })), vec![]);
        // The UI gets the window's fields beside the model's name.
        let json = serde_json::to_value(&model_weekly(&v)[0]).unwrap();
        assert_eq!(json, serde_json::json!({ "model": "Fable", "percent": 72.0, "resetsAt": "2026-12-12T16:00:00Z" }));
    }

    #[test]
    fn freshness() {
        let s = Shared { asked_at: 1_000 * MIN, ..Default::default() };
        let at = |m: i64| 1_000 * MIN + m;
        assert!(should_fetch(&Shared::default(), MAX_AGE_MS, at(0)));
        assert!(!should_fetch(&s, MAX_AGE_MS, at(9 * MIN)) && should_fetch(&s, MAX_AGE_MS, at(10 * MIN)));
        // Nobody asks more often than once a minute, however fresh they want it.
        assert!(!should_fetch(&s, 0, at(59_000)) && should_fetch(&s, 0, at(MIN)));
        // During backoff nothing fetches.
        let s = Shared { retry_at: at(20 * MIN), ..s };
        assert!(!should_fetch(&s, MIN_AGE_MS, at(19 * MIN)) && should_fetch(&s, MAX_AGE_MS, at(20 * MIN)));
        // For an hour after a 429, every 5 minutes at most.
        let s = Shared { retry_at: 0, limited_at: at(0), asked_at: at(MIN), ..s };
        assert!(!should_fetch(&s, MIN_AGE_MS, at(5 * MIN)) && should_fetch(&s, MIN_AGE_MS, at(6 * MIN)));
        let s = Shared { asked_at: at(56 * MIN), ..s };
        assert!(!should_fetch(&s, MIN_AGE_MS, at(59 * MIN)) && should_fetch(&s, MIN_AGE_MS, at(61 * MIN)));
    }

    #[test]
    fn backoff_after_429() {
        assert_eq!((1..=5).map(backoff_ms).map(|ms| ms / MIN).collect::<Vec<_>>(), [5, 10, 20, 30, 30]);
        assert_eq!(backoff_ms(u32::MAX), BACKOFF_MAX_MS);
        let now = 1_000 * MIN;
        let good = record(Shared::default(), ok(42.0), now - 10 * MIN);
        let s = record(good.clone(), Outcome::RateLimited(None), now);
        assert_eq!((s.rate_limited, s.retry_at, s.asked_at, s.limited_at), (1, now + 5 * MIN, now, now));
        // The last good numbers stay, with their time, beside the error.
        assert_eq!(s.usage.five_hour, good.usage.five_hour);
        assert_eq!(s.usage.fetched_at, now - 10 * MIN);
        assert!(s.usage.error.as_deref().is_some_and(|e| e.contains("HTTP 429")));
        let s = record(s, Outcome::RateLimited(None), now + 5 * MIN);
        assert_eq!((s.rate_limited, s.retry_at), (2, now + 15 * MIN));
        // The longer of Retry-After (up to an hour) and the backoff wins.
        let wait = |retry_after| (record(s.clone(), Outcome::RateLimited(retry_after), now).retry_at - now) / MIN;
        assert_eq!([wait(Some(0)), wait(Some(MIN)), wait(Some(45 * MIN)), wait(Some(86_400_000))], [20, 20, 45, 60]);
        // Other failures keep the numbers and the count but don't hold requests back.
        let f = record(s.clone(), Outcome::Failed("x".into()), now);
        assert_eq!((f.rate_limited, f.retry_at, f.usage.five_hour.is_some()), (2, 0, true));
        // Success clears it all, except the time of the 429, which keeps requests slow for an hour.
        let s = record(s, ok(50.0), now + 20 * MIN);
        assert_eq!((s.rate_limited, s.retry_at, s.usage.error, s.limited_at), (0, 0, None, now + 5 * MIN));
        // Without earlier numbers, the error carries the time of the attempt.
        assert_eq!(record(Shared::default(), Outcome::Failed("x".into()), now).usage.fetched_at, now);
    }

    #[test]
    fn retry_after_header() {
        assert_eq!(retry_after_ms(" 120 ", 0), Some(120_000));
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-31T12:00:00Z").unwrap().timestamp_millis();
        assert_eq!(retry_after_ms("Sat, 31 Oct 2026 12:02:00 GMT", now), Some(2 * MIN));
        assert_eq!(retry_after_ms("soon", now), None);
    }

    fn no_renew() -> Result<(), String> {
        panic!("nothing expired, so nothing to renew")
    }

    #[test]
    fn expired_token_is_renewed_at_most_every_half_hour() {
        let cache = UsageCache::new(None);
        let now = 1_000 * MIN;
        let script = std::cell::RefCell::new(std::collections::VecDeque::new());
        let renewals = Cell::new(0);
        let run = |at: i64, outcomes: Vec<Outcome>, renewal: Result<(), String>| {
            script.borrow_mut().extend(outcomes);
            let next = || script.borrow_mut().pop_front().expect("one request too many");
            let u = cache.get_with(MIN_AGE_MS, at, next, || {
                renewals.set(renewals.get() + 1);
                renewal
            });
            assert!(script.borrow().is_empty(), "a scripted request wasn't made");
            u
        };
        // Expired: Claude Code renews it and the second request works.
        let u = run(now, vec![Outcome::Expired, ok(10.0)], Ok(()));
        assert_eq!((renewals.get(), u.error, u.five_hour.map(|w| w.percent)), (1, None, Some(10.0)));
        // A failed renewal keeps the numbers and says why.
        let u = run(now + 31 * MIN, vec![Outcome::Expired], Err("claude timed out".into()));
        let e = u.error.unwrap();
        assert!(e.contains("claude timed out") && e.contains("Sign in again"), "{e}");
        assert_eq!((renewals.get(), u.five_hour.map(|w| w.percent), u.needs_sign_in), (2, Some(10.0), true));
        // Within half an hour it isn't tried again, and the reason stays.
        let u = run(now + 37 * MIN, vec![Outcome::Expired], Ok(()));
        assert_eq!(renewals.get(), 2);
        assert!(u.error.unwrap().contains("claude timed out"));
        let u = run(now + 62 * MIN, vec![Outcome::Expired, ok(20.0)], Ok(()));
        assert_eq!((renewals.get(), u.error, u.five_hour.map(|w| w.percent), u.needs_sign_in), (3, None, Some(20.0), false));
        // Renewed, yet still refused.
        let u = run(now + 93 * MIN, vec![Outcome::Expired, Outcome::Expired], Ok(()));
        assert!(u.error.unwrap().contains("still expired after renewing"));
        assert!(u.needs_sign_in);
        // After a sign-in the next read asks at once, and may renew again.
        cache.signed_in();
        let u = run(now + 94 * MIN, vec![Outcome::Expired, ok(30.0)], Ok(()));
        assert_eq!((renewals.get(), u.error, u.needs_sign_in), (5, None, false));
    }

    #[test]
    fn signed_out_needs_a_sign_in_and_one_notice() {
        let cache = UsageCache::new(None);
        let now = 1_000 * MIN;
        let get = |at: i64, outcome: Outcome| {
            let mut outcome = Some(outcome);
            cache.get_with(MIN_AGE_MS, at, || outcome.take().expect("one request"), || panic!("signed out: nothing to renew"))
        };
        get(now, ok(10.0));
        assert_eq!(cache.claim_notice(now), None, "nothing to tell while signed in");
        // Signed out: no renewal, the numbers stay, and one notice goes out.
        let u = get(now + 5 * MIN, Outcome::SignedOut);
        assert_eq!((u.needs_sign_in, u.five_hour.map(|w| w.percent)), (true, Some(10.0)));
        assert!(u.error.unwrap().contains("signed out"));
        assert_eq!(cache.claim_notice(now), Some(Notice::SignedOut));
        assert_eq!(cache.claim_notice(now), None);
        assert!(get(now + 10 * MIN, Outcome::SignedOut).needs_sign_in && cache.claim_notice(now).is_none());
        // Signed in again: clear, and the next sign-out gets a notice of its own.
        assert!(!get(now + 15 * MIN, ok(12.0)).needs_sign_in);
        // A network failure says nothing about the sign-in.
        assert!(!get(now + 20 * MIN, Outcome::Failed("x".into())).needs_sign_in);
        get(now + 25 * MIN, Outcome::SignedOut);
        assert_eq!(cache.claim_notice(now), Some(Notice::SignedOut));
    }

    #[test]
    fn one_heads_up_a_day_before_the_sign_in_runs_out() {
        const DAY: i64 = 24 * 60 * MIN;
        let cache = UsageCache::new(None);
        let ends = 1_000 * DAY;
        let mut at = ends - 3 * DAY;
        let mut get = |ends: i64| {
            at += 10 * MIN;
            let mut outcome = Some(Outcome::Usage(None, None, vec![], Some(ends)));
            cache.get_with(MIN_AGE_MS, at, || outcome.take().expect("one request"), || panic!("nothing to renew"));
        };
        get(ends);
        assert_eq!(cache.claim_notice(ends - 2 * DAY), None, "too early");
        assert_eq!(cache.claim_notice(ends - DAY + MIN), Some(Notice::EndsSoon(ends)));
        assert_eq!(cache.claim_notice(ends - MIN), None, "once per end");
        assert_eq!(cache.claim_notice(ends + MIN), None, "past it, the sign-out notice takes over");
        // Signed in again: a new end, a heads-up of its own when it comes near.
        get(ends + 30 * DAY);
        assert_eq!(cache.claim_notice(ends + MIN), None);
        assert_eq!(cache.claim_notice(ends + 29 * DAY + MIN), Some(Notice::EndsSoon(ends + 30 * DAY)));
    }

    #[test]
    fn processes_share_one_request() {
        let dir = std::env::temp_dir().join(format!("navarch-usage-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(CACHE_FILE);
        let _ = std::fs::remove_file(&path);
        let (a, b) = (UsageCache::new(Some(path.clone())), UsageCache::new(Some(path.clone())));
        let calls = Cell::new(0);
        let fetch = |o: Outcome| {
            calls.set(calls.get() + 1);
            o
        };
        let now = 1_000 * MIN;
        let get = |c: &UsageCache, max_age: i64, at: i64, o: Outcome| {
            let mut o = Some(o);
            c.get_with(max_age, at, || fetch(o.take().expect("one request")), no_renew)
        };
        assert_eq!(get(&a, MAX_AGE_MS, now, ok(10.0)).five_hour.unwrap().percent, 10.0);
        // B reads A's answer from the file instead of asking.
        assert_eq!(get(&b, MAX_AGE_MS, now + MIN, ok(99.0)).five_hour.unwrap().percent, 10.0);
        assert_eq!(calls.get(), 1);
        // A 429 seen by B holds A back too, and both keep showing the numbers.
        let u = get(&b, MAX_AGE_MS, now + 10 * MIN, Outcome::RateLimited(None));
        assert!(u.error.is_some() && u.five_hour.is_some());
        let u = get(&a, MIN_AGE_MS, now + 14 * MIN, ok(99.0));
        assert_eq!((calls.get(), u.five_hour.unwrap().percent), (2, 10.0));
        // Past the backoff the next read asks again, and the error clears.
        assert_eq!(get(&a, MIN_AGE_MS, now + 16 * MIN, ok(20.0)).error, None);
        // Then the calm hour: B can't ask again within 5 minutes.
        assert_eq!(get(&b, MIN_AGE_MS, now + 20 * MIN, ok(30.0)).five_hour.unwrap().percent, 20.0);
        assert_eq!(calls.get(), 3);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("Bearer"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
