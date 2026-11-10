//! Process tracking: which desktop sessions have a live `claude` process (`--resume=<cliId>`,
//! or a fresh one known by its environment) or jobs they left running detached, plus system
//! CPU stats (total, per core, load averages) with a short history.

use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};
use sysinfo::System;

#[derive(Clone, Copy, Debug, Default)]
pub struct ProcInfo {
    pub procs: u32,
    pub cpu: f32,
}

/// Set by the Claude desktop app on every process of a session (undocumented): the
/// desktop session id, inherited by jobs that outlive their shell.
const HOST_VAR: &str = "CLAUDE_CODE_HOST_SESSION_ID";

/// Live processes per session.
#[derive(Default)]
pub struct Live {
    /// cliSessionId -> the `claude --resume=<id>` process tree.
    pub by_cli: HashMap<String, ProcInfo>,
    /// Desktop session id -> the tree of a `claude` started without `--resume` (a fresh session).
    pub by_host: HashMap<String, ProcInfo>,
    /// Desktop session id -> jobs that left that tree (reparented to launchd, e.g. `nohup … &`).
    pub detached: HashMap<String, ProcInfo>,
}

/// A process's desktop session, from the environment it was started with.
#[derive(Clone, Debug, PartialEq)]
enum Host {
    /// macOS shows no environment for platform binaries (`/bin/bash`, `/bin/sleep`): ask their children.
    Hidden,
    Known(Option<String>),
}

type Pid = i32;

/// Cheap facts about a process, read on every scan.
#[derive(Clone, Copy, PartialEq)]
struct Bsd {
    parent: Pid,
    /// Start time in µs: a pid reused by another process starts later.
    start: u64,
    /// Executable name, which `exec` changes while pid and start time stay.
    comm: [u8; 16],
}

/// One process. Its arguments and environment are read once per pid, start time and name.
struct Proc {
    bsd: Bsd,
    claude: bool,
    resume: Option<String>,
    host: Host,
    /// CPU time (ns) at the last sample, and the scan it was taken in.
    cpu_time: Option<(u64, Instant)>,
    sampled: u64,
    cpu: f32,
}

pub struct ProcTracker {
    procs: HashMap<Pid, Proc>,
    children: HashMap<Pid, Vec<Pid>>,
    /// Orphaned process trees (root's parent is launchd) and the session that started them.
    detached: Vec<(Pid, String)>,
    /// `claude` processes without `--resume` and the session that started them.
    fresh: Vec<(Pid, String)>,
    scan: u64,
    pids: Vec<Pid>,
    args: Vec<u8>,
}

impl ProcTracker {
    pub fn new() -> Self {
        Self {
            procs: HashMap::new(),
            children: HashMap::new(),
            detached: Vec::new(),
            fresh: Vec::new(),
            scan: 0,
            pids: Vec::new(),
            args: Vec::new(),
        }
    }

    /// One `proc_pidinfo` per process for parent, start time and name; arguments and
    /// environment only for processes not seen before, CPU only inside sessions' trees.
    pub fn refresh(&mut self) {
        self.scan += 1;
        list_pids(&mut self.pids);
        let mut old = std::mem::take(&mut self.procs);
        self.procs.reserve(self.pids.len());
        for &pid in &self.pids {
            let Some(bsd) = bsd_info(pid) else { continue };
            let p = match old.remove(&pid) {
                Some(mut p) if p.bsd.start == bsd.start && p.bsd.comm == bsd.comm => {
                    p.bsd.parent = bsd.parent; // reparented when its parent died
                    p
                }
                _ => Proc::read(pid, bsd, &mut self.args),
            };
            self.procs.insert(pid, p);
        }
        self.children.clear();
        for (pid, p) in &self.procs {
            if p.bsd.parent != 0 {
                self.children.entry(p.bsd.parent).or_default().push(*pid);
            }
        }
        self.detached.clear();
        self.fresh.clear();
        let mut roots = Vec::new();
        for (&pid, p) in &self.procs {
            if p.claude {
                if p.resume.is_some() {
                    roots.push(pid);
                } else if !under_claude(&self.procs, p) {
                    if let Host::Known(Some(id)) = &p.host {
                        self.fresh.push((pid, id.clone()));
                    }
                }
                continue;
            }
            if p.bsd.parent != 1 {
                continue;
            }
            // The first environment that shows, from the root down.
            let mut stack = vec![pid];
            while let Some(cur) = stack.pop() {
                let Some(cp) = self.procs.get(&cur) else { continue };
                match &cp.host {
                    Host::Hidden => stack.extend(self.children.get(&cur).into_iter().flatten().copied()),
                    Host::Known(Some(id)) => {
                        self.detached.push((pid, id.clone()));
                        break;
                    }
                    Host::Known(None) => {}
                }
            }
        }
        roots.extend(self.fresh.iter().chain(&self.detached).map(|(pid, _)| *pid));
        let now = Instant::now();
        let (procs, scan) = (&mut self.procs, self.scan);
        for root in roots {
            walk(&self.children, root, |pid| {
                if let Some(p) = procs.get_mut(&pid) {
                    p.sample(pid, scan, now);
                }
            });
        }
    }

    pub fn sessions(&self) -> Live {
        let tree = |root: Pid| {
            let mut info = ProcInfo::default();
            walk(&self.children, root, |pid| {
                if let Some(p) = self.procs.get(&pid) {
                    info.procs += 1;
                    info.cpu += p.cpu;
                }
            });
            info
        };
        let add = |map: &mut HashMap<String, ProcInfo>, id: &str, info: ProcInfo| {
            let e = map.entry(id.to_string()).or_default();
            e.procs += info.procs;
            e.cpu += info.cpu;
        };
        let mut live = Live::default();
        for (pid, p) in &self.procs {
            if let (true, Some(id)) = (p.claude, &p.resume) {
                add(&mut live.by_cli, id, tree(*pid));
            }
        }
        for (pid, host) in &self.fresh {
            add(&mut live.by_host, host, tree(*pid));
        }
        for (pid, host) in &self.detached {
            add(&mut live.detached, host, tree(*pid));
        }
        live
    }
}

impl Proc {
    fn read(pid: Pid, bsd: Bsd, buf: &mut Vec<u8>) -> Self {
        let (claude, resume, host) = read_procargs(pid, buf);
        Self { bsd, claude, resume, host, cpu_time: None, sampled: 0, cpu: 0.0 }
    }

    /// CPU % of one core since the last sample (0 on the first).
    fn sample(&mut self, pid: Pid, scan: u64, now: Instant) {
        if self.sampled == scan {
            return; // a nested `claude --resume` is in its parent's tree too
        }
        self.sampled = scan;
        let Some(t) = cpu_time(pid) else { return };
        if let Some((prev, at)) = self.cpu_time {
            let dt = now.duration_since(at).as_nanos() as f64;
            if dt > 0.0 {
                self.cpu = (t.saturating_sub(prev) as f64 / dt * 100.0) as f32;
            }
        }
        self.cpu_time = Some((t, now));
    }
}

/// Every process in the tree under `root`, `root` included.
fn walk(children: &HashMap<Pid, Vec<Pid>>, root: Pid, mut f: impl FnMut(Pid)) {
    let mut stack = vec![root];
    let mut guard = 0;
    while let Some(cur) = stack.pop() {
        guard += 1;
        if guard > 5000 {
            break;
        }
        f(cur);
        if let Some(ch) = children.get(&cur) {
            stack.extend(ch.iter().copied());
        }
    }
}

/// A `claude` run from inside a session (`claude -p` in its shell) inherits the session's
/// environment and is already counted in that session's tree.
fn under_claude(procs: &HashMap<Pid, Proc>, p: &Proc) -> bool {
    let mut cur = p.bsd.parent;
    for _ in 0..64 {
        let Some(pp) = procs.get(&cur) else { return false };
        if pp.claude {
            return true;
        }
        cur = pp.bsd.parent;
    }
    false
}

#[cfg(target_os = "macos")]
fn list_pids(buf: &mut Vec<Pid>) {
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    // Room for processes started between the two calls; a full buffer may have missed some.
    buf.resize(n.max(0) as usize + 256, 0);
    let size = (buf.len() * std::mem::size_of::<Pid>()) as libc::c_int;
    let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), size) };
    buf.truncate(n.max(0) as usize);
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: Pid) -> Option<Bsd> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) } != size {
        return None; // gone
    }
    let info = unsafe { info.assume_init() };
    Some(Bsd {
        parent: info.pbi_ppid as Pid,
        start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        comm: info.pbi_comm.map(|c| c as u8),
    })
}

/// Total CPU time in ns.
#[cfg(target_os = "macos")]
fn cpu_time(pid: Pid) -> Option<u64> {
    static NS_PER_TICK: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    let ns_per_tick = *NS_PER_TICK.get_or_init(ns_per_tick);
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, info.as_mut_ptr().cast(), size) } != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    Some((info.pti_total_user.saturating_add(info.pti_total_system) as f64 * ns_per_tick) as u64)
}

/// Task times are in Mach ticks (not ns on Apple silicon).
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc points to the mach2 crate for this call
fn ns_per_tick() -> f64 {
    let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
    let rc = unsafe { libc::mach_timebase_info(&mut tb) };
    if rc == 0 && tb.denom > 0 { tb.numer as f64 / tb.denom as f64 } else { 1.0 }
}

/// Whether the executable is `claude`, its `--resume=` id, and its session from the
/// environment as it was at exec (`KERN_PROCARGS2`). Only that variable is kept, and the
/// buffer is wiped: the rest can hold tokens.
#[cfg(target_os = "macos")]
fn read_procargs(pid: Pid, buf: &mut Vec<u8>) -> (bool, Option<String>, Host) {
    if buf.is_empty() {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut max: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 2, (&mut max as *mut libc::c_int).cast(), &mut size, std::ptr::null_mut(), 0) };
        buf.resize(if rc == 0 && max > 0 { max as usize } else { 1 << 20 }, 0);
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size = buf.len();
    let rc = unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
    if rc != 0 {
        return (false, None, Host::Known(None)); // gone, or another user's
    }
    let data = &buf[..size];
    let (claude, resume) = match split_procargs(data) {
        Some((exe, args, _)) => (
            exe.ends_with(b"/claude"),
            args.iter().find_map(|a| std::str::from_utf8(a.strip_prefix(b"--resume=")?).ok()).map(str::to_string),
        ),
        None => (false, None),
    };
    let host = parse_host(data, HOST_VAR);
    buf[..size].fill(0);
    (claude, resume, host)
}

#[cfg(not(target_os = "macos"))]
fn list_pids(buf: &mut Vec<Pid>) {
    buf.clear();
}

#[cfg(not(target_os = "macos"))]
fn bsd_info(_pid: Pid) -> Option<Bsd> {
    None
}

#[cfg(not(target_os = "macos"))]
fn cpu_time(_pid: Pid) -> Option<u64> {
    None
}

#[cfg(not(target_os = "macos"))]
fn read_procargs(_pid: Pid, _buf: &mut Vec<u8>) -> (bool, Option<String>, Host) {
    (false, None, Host::Known(None))
}

fn parse_host(data: &[u8], name: &str) -> Host {
    let env = split_procargs(data).map(|(_, _, env)| env);
    let mut vars = env.unwrap_or_default().split(|&b| b == 0).take_while(|kv| !kv.is_empty()).peekable();
    if vars.peek().is_none() {
        return Host::Hidden;
    }
    Host::Known(
        vars.find_map(|kv| kv.strip_prefix(name.as_bytes())?.strip_prefix(b"="))
            .and_then(|v| String::from_utf8(v.to_vec()).ok()),
    )
}

/// `KERN_PROCARGS2` layout: argc (i32), exec path, NUL padding, argc args, then `KEY=value`s,
/// each NUL-terminated. Returns the exec path, the args and the environment block.
fn split_procargs(data: &[u8]) -> Option<(&[u8], Vec<&[u8]>, &[u8])> {
    let argc = i32::from_ne_bytes(data.get(..4)?.try_into().ok()?) as usize;
    let mut rest = &data[4..];
    let end = memchr::memchr(0, rest)?;
    let exe = &rest[..end];
    rest = &rest[end..];
    while rest.first() == Some(&0) {
        rest = &rest[1..];
    }
    let mut args = Vec::with_capacity(argc.min(64));
    for _ in 0..argc {
        let end = memchr::memchr(0, rest)?;
        args.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some((exe, args, rest))
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct SystemStats {
    pub cpu: f32,
    /// Busy % per logical core, in the order macOS numbers them.
    pub cores: Vec<f32>,
    pub load1: f64,
    pub load5: f64,
    pub load15: f64,
    pub brand: String,
}

/// One point of the CPU history: unix ms, total CPU %, 1-minute load average.
#[derive(Serialize, Clone, Copy, Debug)]
pub struct CpuSample {
    pub t: i64,
    pub cpu: f32,
    pub load1: f64,
}

pub const CPU_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const HISTORY_LEN: usize = 300; // 10 min of samples

/// Sampled on its own thread (not on UI polls) so history keeps filling while the window is hidden.
pub struct CpuMeter {
    sys: System,
    latest: SystemStats,
    history: VecDeque<CpuSample>,
}

impl CpuMeter {
    pub fn new() -> Self {
        let mut sys = System::new().expect("sysinfo supports macOS");
        sys.refresh_cpu_usage();
        Self { sys, latest: SystemStats::default(), history: VecDeque::with_capacity(HISTORY_LEN) }
    }

    pub fn sample(&mut self) {
        self.sys.refresh_cpu_usage();
        let load = System::load_average().unwrap_or_default();
        let cpus = self.sys.cpus();
        self.latest = SystemStats {
            cpu: self.sys.global_cpu_usage(),
            cores: cpus.iter().map(|c| c.usage()).collect(),
            load1: load.one,
            load5: load.five,
            load15: load.fifteen,
            brand: cpus.first().map(|c| c.brand().to_string()).unwrap_or_default(),
        };
        if self.history.len() == HISTORY_LEN {
            self.history.pop_front();
        }
        self.history.push_back(CpuSample {
            t: chrono::Utc::now().timestamp_millis(),
            cpu: self.latest.cpu,
            load1: load.one,
        });
    }

    pub fn stats(&self) -> SystemStats {
        self.latest.clone()
    }

    pub fn history(&self) -> Vec<CpuSample> {
        self.history.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_meter_reads_every_core_and_records_history() {
        let mut m = CpuMeter::new();
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        m.sample();
        m.sample();
        let s = m.stats();
        assert!(!s.cores.is_empty());
        assert!(!s.brand.is_empty());
        assert!(s.load1 >= 0.0);
        assert_eq!(m.history().len(), 2);
    }

    #[test]
    fn reads_the_session_variable_past_empty_args() {
        let known = |v: &str| Host::Known(Some(v.to_string()));
        let mut d = 2i32.to_ne_bytes().to_vec();
        d.extend_from_slice(b"/bin/sh\0\0\0\0-c\0\0A=1\0CLAUDE_CODE_HOST_SESSION_ID_X=no\0CLAUDE_CODE_HOST_SESSION_ID=local_x\0\0junk=1\0");
        assert_eq!(parse_host(&d, HOST_VAR), known("local_x"));
        assert_eq!(parse_host(&d, "A"), known("1"));
        assert_eq!(parse_host(&d, "junk"), Host::Known(None));
        assert_eq!(parse_host(&d, "-c"), Host::Known(None));
        let mut hidden = 1i32.to_ne_bytes().to_vec();
        hidden.extend_from_slice(b"/bin/sleep\0\0\0sleep\0\0\0");
        assert_eq!(parse_host(&hidden, HOST_VAR), Host::Hidden);
    }

    #[test]
    fn detached_jobs_count_for_the_session_that_started_them() {
        let id = format!("local_navarch_test_{}", std::process::id());
        // The outer shell exits at once, leaving the inner one (environment hidden) to launchd,
        // with this test binary (environment visible) under it, as with `nohup ./run.sh &`.
        let script = r#"/bin/sh -c '"$0" --ignored --exact procs::tests::sleep_a_little >/dev/null 2>&1; true' "$0" &"#;
        std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .arg(std::env::current_exe().unwrap())
            .env(HOST_VAR, &id)
            .status()
            .unwrap();
        let mut t = ProcTracker::new();
        let mut procs = None;
        for _ in 0..30 {
            t.refresh();
            procs = t.sessions().detached.get(&id).map(|i| i.procs);
            if procs == Some(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(procs, Some(2));
    }

    #[test]
    fn a_fresh_claude_counts_for_its_session_once() {
        let id = format!("local_navarch_fresh_{}", std::process::id());
        // A copy of this test binary named `claude`, started without `--resume`, that runs
        // another `claude` under it, as `claude -p` from a session's shell would. It is left to
        // launchd, outside any `claude` this test may itself run under.
        let dir = std::env::temp_dir().join(format!("navarch-fresh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("claude");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        std::process::Command::new("/bin/sh")
            .args(["-c", r#""$0" --ignored --exact procs::tests::run_nested_claude >/dev/null 2>&1 &"#])
            .arg(&exe)
            .env(HOST_VAR, &id)
            .status()
            .unwrap();
        let mut procs = None;
        // One tracker throughout: if it sees the outer `claude` before `sh` exec'd it, the
        // new name makes it read the process again.
        let mut t = ProcTracker::new();
        for _ in 0..30 {
            t.refresh();
            procs = t.sessions().by_host.get(&id).map(|i| i.procs);
            if procs == Some(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(procs, Some(2));
    }

    /// `cargo test --release refresh_cost -- --ignored --nocapture`: the scanner's per-scan cost.
    #[test]
    #[ignore = "timing on this machine"]
    fn refresh_cost() {
        let mut t = ProcTracker::new();
        let first = std::time::Instant::now();
        t.refresh();
        let first = first.elapsed();
        let n = 20;
        let start = std::time::Instant::now();
        for _ in 0..n {
            t.refresh();
        }
        let live = t.sessions();
        eprintln!(
            "first refresh {:?}, then {:?} per refresh; {} resumed, {} fresh, {} detached sessions",
            first,
            start.elapsed() / n,
            live.by_cli.len(),
            live.by_host.len(),
            live.detached.len()
        );
    }

    #[test]
    #[ignore = "child process of a_fresh_claude_counts_for_its_session_once"]
    fn run_nested_claude() {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "procs::tests::sleep_a_little"])
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
    }

    #[test]
    #[ignore = "child process of detached_jobs_count_for_the_session_that_started_them"]
    fn sleep_a_little() {
        std::thread::sleep(Duration::from_secs(3));
    }
}
