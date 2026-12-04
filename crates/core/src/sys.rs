//! Process and system sampling straight from `/proc` (no `sysinfo`, no `libc`), plus the kill flow.
use std::{collections::HashMap, fs, path::Path, process::Command, time::Instant};

use crate::settings::Alerts;

/// Why a process is flagged. Only `Deleted` and `TempDir` count for the "suspicious only" filter:
/// `NameMismatch` fires on Firefox/Electron children that rename themselves, so it is shown but not filtered on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    Deleted,
    TempDir,
    NameMismatch,
}

impl Reason {
    pub fn is_strong(self) -> bool {
        self != Reason::NameMismatch
    }
}

/// Worse is bigger; no warning is 0.
pub fn severity(w: Option<Reason>) -> u8 {
    match w {
        None => 0,
        Some(Reason::NameMismatch) => 1,
        Some(Reason::TempDir) => 2,
        Some(Reason::Deleted) => 3,
    }
}

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    /// Start time in ticks since boot; with `pid` it identifies one process even after PID reuse.
    pub start: u64,
    pub name: String,
    pub user: String,
    /// 100 = one full core (top style).
    pub cpu_pct: f32,
    /// Private resident memory (`RssAnon`): what GNOME System Monitor calls "Memory". Resident (`VmRSS`) also counts
    /// shared libraries once per process that maps them, so it overstates usage and double-counts in tree totals.
    pub mem_kb: u64,
    pub warn: Option<Reason>,
    /// `/proc/<pid>/stat` state letter; `T` = stopped, which the menu offers to resume.
    pub state: char,
    /// Parent PID, for the tree view.
    pub ppid: u32,
    /// Target of `/proc/<pid>/exe`; `None` for kernel threads and other users' processes. Used to find the icon.
    pub exe: Option<String>,
    /// Process group, session and whether it has a controlling terminal (`stat` fields 5 to 7): what tells a job a
    /// shell started (its own group) from a desktop app (the session's group).
    pub pgrp: u32,
    pub sid: u32,
    pub tty: bool,
}

/// One physical disk's throughput in bytes per second.
#[derive(Clone, Debug, Default)]
pub struct DiskStats {
    pub name: String,
    pub read: f64,
    pub write: f64,
}

#[derive(Clone, Default, Debug)]
pub struct SysStats {
    pub cpu_pct: f32,
    /// Logical CPUs in `/proc/stat` (0 until the first sample); what `Proc::cpu_pct` is scaled by.
    pub cores: usize,
    /// Each logical CPU's load, 0..100.
    pub cores_pct: Vec<f32>,
    pub mem_used_kb: u64,
    pub mem_total_kb: u64,
    pub swap_used_kb: u64,
    /// 0 when the system has no swap.
    pub swap_total_kb: u64,
    /// Bytes per second.
    pub net_rx: f64,
    pub net_tx: f64,
    pub disks: Vec<DiskStats>,
    pub gpus: Vec<crate::gpu::GpuStats>,
    /// Kernel pressure (PSI) 10 s averages, 0..100: share of time tasks were stalled. 0 when the kernel has none.
    pub psi_cpu: f32,
    pub psi_mem: f32,
    pub psi_io: f32,
}

/// What is slowing the machine down, worst first (memory, then disk, then CPU).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pressure {
    Memory,
    Io,
    Cpu,
}

// The limits are user settings (`settings::Alerts`, with the reasoning behind the defaults).
const MAX_CULPRITS: usize = 3;

/// What to warn about: `danger` is false for the early memory watch, true when the system is already stalling.
/// `culprits` are the likeliest processes, worst first (empty when none stands out, e.g. disk wait with no `D` process).
pub struct Alert<'a> {
    pub kind: Pressure,
    pub danger: bool,
    pub culprits: Vec<&'a Proc>,
    /// For a CPU alert, each culprit's CPU together with the workers that belong to it (same order as `culprits`).
    pub cpu: Vec<f32>,
    /// For a CPU alert, the busy processes that were folded into each culprit (same order), without the culprit.
    pub workers: Vec<Vec<&'a Proc>>,
}

/// Whole-machine CPU at or above this for `SATURATED_TICKS` samples in a row warns even when nothing queues (PSI
/// stays low when the load just fills the cores, yet audio and the desktop already stutter).
pub const SATURATED_PCT: f32 = 95.0;
pub const SATURATED_TICKS: u8 = 3;

/// The busiest jobs: a busy process answers for the topmost ancestor it belongs to, and each root is worth the CPU of
/// everything that climbed into it (a `make` for its `cc1` workers). Ending a worker only makes the parent start the
/// next one; the parent is what to end. No program names: a parent is climbed into only when it is the same user and
/// either (1) the same program as the child (browser and Electron helpers, a script's subshells), except a terminal's
/// session leader, which is the shell somebody typed the command into, or (2) in the child's process group, which
/// is not the session's own (a shell gives every command line its own group: `cc1 -> gcc -> make`, never the shell).
/// A desktop app shares the session's group with its launcher, so it never climbs into `cinnamon`, `plasmashell`
/// or any other session process.
/// (3) A parent with two or more busy children of one program is their job even when they share its session group
/// (`cargo -> rustc` run from a tool that has no job control, so every process is in the session's own group), unless
/// the parent is a session leader (a shell, `systemd --user`).
/// shortcut: orphans (their parent was ended, so PID 1 owns them) stay one root each; rule (3) also joins two busy
/// copies of one program started straight from a session process, narrow enough to leave as is.
/// Each root comes with the busy processes that climbed into it, so the UI can show them as one group.
fn cpu_roots(procs: &[Proc], min: f32) -> Vec<(&Proc, f32, Vec<&Proc>)> {
    let by_pid: HashMap<u32, usize> = procs.iter().enumerate().map(|(i, p)| (p.pid, i)).collect();
    let parent = |i: usize| by_pid.get(&procs[i].ppid).copied().filter(|&p| p != i);
    let mut busy_kids: HashMap<(u32, &str), u32> = HashMap::new();
    for p in procs.iter().filter(|p| p.cpu_pct > 0.0) {
        if let Some(exe) = p.exe.as_deref() {
            *busy_kids.entry((p.ppid, exe)).or_default() += 1;
        }
    }
    let climbs = |c: usize, p: usize| {
        let (c, p) = (&procs[c], &procs[p]);
        let shell_of_a_terminal = p.pid == p.sid && p.tty;
        let busy_siblings = c
            .exe
            .as_deref()
            .is_some_and(|exe| p.pid != p.sid && busy_kids.get(&(p.pid, exe)).is_some_and(|&n| n >= 2));
        p.pid > 2
            && p.user == c.user
            && ((c.exe.is_some() && c.exe == p.exe && !shell_of_a_terminal)
                || (c.pgrp != 0 && c.pgrp == p.pgrp && p.pgrp != p.sid)
                || busy_siblings)
    };
    let mut value = vec![0.0_f32; procs.len()];
    let mut workers: Vec<Vec<&Proc>> = vec![vec![]; procs.len()];
    for i in (0..procs.len()).filter(|&i| procs[i].cpu_pct > 0.0) {
        let mut top = i;
        // Depth cap: a corrupt table must not loop forever.
        for _ in 0..64 {
            match parent(top).filter(|&p| climbs(top, p)) {
                Some(p) => top = p,
                None => break,
            }
        }
        value[top] += procs[i].cpu_pct;
        if top != i {
            workers[top].push(&procs[i]);
        }
    }
    let mut roots: Vec<usize> = (0..procs.len())
        .filter(|&r| value[r] >= min && value[r] > 0.0)
        .collect();
    roots.sort_by(|&a, &b| value[b].total_cmp(&value[a]));
    roots.truncate(MAX_CULPRITS);
    roots
        .into_iter()
        .map(|r| (&procs[r], value[r], std::mem::take(&mut workers[r])))
        .collect()
}

/// The worst pressure right now (memory, then disk, then CPU) with up to three culprits: the biggest memory users,
/// the processes in disk wait (`D`) or the busiest ones.
pub fn pressure<'a>(s: &SysStats, procs: &'a [Proc], lim: &Alerts, saturated: bool) -> Option<Alert<'a>> {
    let avail_under =
        |pct: u64| s.mem_total_kb > 0 && s.mem_total_kb.saturating_sub(s.mem_used_kb) * 100 < s.mem_total_kb * pct;
    let top = |mut v: Vec<&'a Proc>, key: fn(&Proc) -> f32| {
        v.sort_by(|a, b| key(b).total_cmp(&key(a)));
        v.truncate(MAX_CULPRITS);
        v
    };
    let (psi_mem, psi_io, psi_cpu) = (lim.psi_mem as f32, lim.psi_io as f32, lim.psi_cpu as f32);
    if s.psi_mem > psi_mem || avail_under(lim.mem_watch_pct.into()) {
        Some(Alert {
            kind: Pressure::Memory,
            // Danger can never be earlier than watch, whatever the two numbers say.
            danger: s.psi_mem > psi_mem || avail_under(lim.mem_danger_pct.min(lim.mem_watch_pct).into()),
            culprits: top(procs.iter().collect(), |p| p.mem_kb as f32),
            cpu: vec![],
            workers: vec![],
        })
    } else if s.psi_io > psi_io {
        Some(Alert {
            kind: Pressure::Io,
            danger: true,
            culprits: top(procs.iter().filter(|p| p.state == 'D').collect(), |p| p.mem_kb as f32),
            cpu: vec![],
            workers: vec![],
        })
    } else if s.psi_cpu > psi_cpu || saturated {
        let roots = cpu_roots(procs, lim.cpu_culprit_min as f32);
        Some(Alert {
            kind: Pressure::Cpu,
            // Saturation alone is amber: nothing waits yet, the machine is just full.
            danger: s.psi_cpu > psi_cpu,
            culprits: roots.iter().map(|r| r.0).collect(),
            cpu: roots.iter().map(|r| r.1).collect(),
            workers: roots.into_iter().map(|r| r.2).collect(),
        })
    } else {
        None
    }
}

pub struct Sample {
    pub procs: Vec<Proc>,
    pub sys: SysStats,
}

/// Keeps the previous counters so each `sample()` can turn them into rates. `new()` takes a priming reading,
/// so the first real `sample()` (a few hundred ms later) already has deltas.
pub struct Sampler {
    prev_ticks: HashMap<(u32, u64), u64>,
    prev_total: u64,
    prev_busy: u64,
    prev_net: HashMap<String, (u64, u64)>,
    prev_cores: Vec<(u64, u64)>,
    prev_disk: HashMap<String, (u64, u64)>,
    /// Opened after the priming reading, so NVML's start-up overlaps the first wait.
    gpu: Option<crate::gpu::Reader>,
    prev_at: Instant,
    users: HashMap<u32, String>,
    /// Where Flatpak runtimes live (see `is_runtime_loader`).
    runtimes: Runtimes,
    /// By `(pid, start)`: what reading a command line said, so it is read once per program (see `identify`).
    idents: HashMap<(u32, u64), Ident>,
}

/// The system's and the user's runtime folders, resolved as `/proc/<pid>/exe` is (people move `/var/lib/flatpak`,
/// and Silverblue's `/home` is a link). `user` is empty without `HOME`.
struct Runtimes {
    system: String,
    user: String,
}

impl Runtimes {
    fn find() -> Self {
        let real = |p: String| fs::canonicalize(&p).map_or(p, |r| r.to_string_lossy().into_owned());
        let user = std::env::var("HOME").ok().filter(|h| !h.is_empty()).map(|h| {
            // The home folder first, so a runtime folder that does not exist yet still resolves.
            real(format!("{}/.local/share/flatpak/runtime", real(h)))
        });
        Runtimes {
            system: real("/var/lib/flatpak/runtime".into()),
            user: user.unwrap_or_default(),
        }
    }
}

/// A name and program path read from a command line, and what they were read for. `args_at` is the address of the
/// arguments (`stat` field 48): an `exec` normally moves it even when `exe` and `comm` stay, so a re-launched loader
/// is read again. The warning itself is never kept.
// shortcut: with ASLR off (`setarch -R`) the address can survive an `exec`; read every tick if that matters.
struct Ident {
    exe: String,
    comm: String,
    args_at: u64,
    name: String,
    program: String,
}

/// The name and program a process is listed and judged as. Only two kinds need the command line: a Flatpak helper
/// under the runtime's loader (it is the program it loads), and a script whose name the kernel cut to 15 bytes (its
/// program path only says which interpreter it is). `cmdline` can block on a process stuck swapping, so its answer is
/// kept in `now` and reused from `before`. `args_at` 0 (unreadable) is never reused.
#[allow(clippy::too_many_arguments)]
fn identify(
    before: &mut HashMap<(u32, u64), Ident>,
    now: &mut HashMap<(u32, u64), Ident>,
    key: (u32, u64),
    comm: String,
    exe: Option<String>,
    args_at: u64,
    runtimes: &Runtimes,
    cmdline: impl FnOnce() -> Option<Vec<u8>>,
) -> (String, Option<String>) {
    let Some(exe) = exe else { return (comm, None) };
    let loader = is_runtime_loader(&exe, runtimes);
    if !loader && !(comm.len() == 15 && is_interpreter(&exe)) {
        return (comm, Some(exe));
    }
    if let Some(known) = before.remove(&key)
        && args_at != 0
        && (known.args_at, &known.exe, &known.comm) == (args_at, &exe, &comm)
    {
        let found = (known.name.clone(), Some(known.program.clone()));
        now.insert(key, known);
        return found;
    }
    // An empty or unreadable command line is asked again next time.
    let Some(line) = cmdline().filter(|l| !l.is_empty()) else {
        return (comm, Some(exe));
    };
    let (mut name, mut program) = (comm.clone(), exe.clone());
    if loader && let Some(loaded) = loaded_program(&line) {
        if name.starts_with("ld-linux") {
            name = loaded.rsplit('/').next().unwrap_or_default().to_string();
        }
        program = loaded;
    }
    // Two scripts (`cinnamon-settings`, `cinnamon-settings-users`) must not end up with one name.
    if name.len() == 15
        && is_interpreter(&program)
        && let Some(full) = script_of(&line, &name)
    {
        name = full;
    }
    let ident = Ident {
        exe,
        comm,
        args_at,
        name: name.clone(),
        program: program.clone(),
    };
    now.insert(key, ident);
    (name, Some(program))
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        let mut s = Sampler {
            prev_ticks: HashMap::new(),
            prev_total: 0,
            prev_busy: 0,
            prev_net: HashMap::new(),
            prev_cores: Vec::new(),
            prev_disk: HashMap::new(),
            gpu: None,
            prev_at: Instant::now(),
            users: parse_passwd(&read("/etc/passwd")),
            runtimes: Runtimes::find(),
            idents: HashMap::new(),
        };
        s.sample();
        s.gpu = Some(crate::gpu::Reader::new());
        s
    }

    pub fn sample(&mut self) -> Sample {
        let now = Instant::now();
        let secs = now.duration_since(self.prev_at).as_secs_f64().max(0.001);
        self.prev_at = now;

        let ((busy, total), core_ticks) = parse_cpu(&read("/proc/stat"));
        let cores = core_ticks.len().max(1);
        let d_total = total.saturating_sub(self.prev_total);
        let d_busy = busy.saturating_sub(self.prev_busy);
        self.prev_total = total;
        self.prev_busy = busy;
        // A changed core count (CPU hotplug) shifts the indices: start the per-core deltas over.
        let cores_pct: Vec<f32> = if self.prev_cores.len() == core_ticks.len() {
            core_ticks
                .iter()
                .zip(&self.prev_cores)
                .map(|(n, p)| pct(n.0.saturating_sub(p.0), n.1.saturating_sub(p.1), 1))
                .collect()
        } else {
            vec![0.0; core_ticks.len()]
        };
        self.prev_cores = core_ticks;

        let mut procs = Vec::with_capacity(self.prev_ticks.len());
        let mut ticks = HashMap::with_capacity(self.prev_ticks.len());
        let mut idents = HashMap::with_capacity(self.idents.len());
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            let dir = format!("/proc/{pid}");
            // The process may exit between listing and reading: skip it silently on any error.
            let stat = read(&format!("{dir}/stat"));
            // Split once for both: this runs for every process on every tick.
            let Some((name, fields)) = split_stat(&stat) else {
                continue;
            };
            let (Some((name, t, start, state, ppid)), Some((pgrp, sid, tty))) =
                (stat_fields(name, &fields), job_fields(&fields))
            else {
                continue;
            };
            let Some((uid, mem_kb)) = parse_status(&read(&format!("{dir}/status"))) else {
                continue;
            };
            // EACCES for other users' processes and ENOENT for kernel threads both give None: no verdict.
            // Lossy, so a path with invalid UTF-8 (`/tmp/\xff/x`) is still judged.
            let exe = fs::read_link(format!("{dir}/exe"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            let args_at = fields.get(45).and_then(|f| f.parse().ok()).unwrap_or(0);
            let (name, exe) = identify(
                &mut self.idents,
                &mut idents,
                (pid, start),
                name,
                exe,
                args_at,
                &self.runtimes,
                || fs::read(format!("{dir}/cmdline")).ok(),
            );
            let warn = suspicious(&name, exe.as_deref());
            let cpu_pct = self
                .prev_ticks
                .get(&(pid, start))
                .map_or(0.0, |p| pct(t.saturating_sub(*p), d_total, cores));
            ticks.insert((pid, start), t);
            // Not in /etc/passwd (LDAP, SSSD, homed, or added since start): ask NSS once; a miss is cached as the number.
            let user = self.users.entry(uid).or_insert_with(|| lookup_user(uid)).clone();
            procs.push(Proc {
                pid,
                start,
                name,
                user,
                cpu_pct,
                mem_kb,
                warn,
                state,
                ppid,
                exe,
                pgrp,
                sid,
                tty,
            });
        }
        self.prev_ticks = ticks;
        self.idents = idents;

        let (mem_total_kb, avail, swap_total_kb, swap_free) = parse_meminfo(&read("/proc/meminfo"));
        // Only physical devices: loop, zram, dm-*, md*, bridges, veth and VPNs would double-count traffic.
        let net = parse_net_dev(&read("/proc/net/dev"), |n| {
            Path::new("/sys/class/net").join(n).join("device").exists()
        });
        let disk = parse_diskstats(&read("/proc/diskstats"), |n| {
            Path::new("/sys/block").join(n).join("device").exists()
        });
        let rate = |now: u64, prev: u64| now.saturating_sub(prev) as f64 / secs;
        let disks: Vec<DiskStats> = disk
            .iter()
            .map(|(name, r, w)| {
                // A disk seen for the first time has no previous reading: 0, not its lifetime total.
                let (pr, pw) = self.prev_disk.get(name).copied().unwrap_or((*r, *w));
                DiskStats {
                    name: name.clone(),
                    read: rate(*r, pr),
                    write: rate(*w, pw),
                }
            })
            .collect();
        self.prev_disk = disk.into_iter().map(|(n, r, w)| (n, (r, w))).collect();
        // Per adapter, like the disks: an adapter that appears (dock, USB) has no previous reading, so it counts 0
        // for this tick instead of its lifetime total.
        let (net_rx, net_tx) = net_rates(&self.prev_net, &net, secs);
        self.prev_net = net.into_iter().map(|(n, r, t)| (n, (r, t))).collect();
        let sys = SysStats {
            cpu_pct: pct(d_busy, d_total, 1),
            cores,
            cores_pct,
            mem_used_kb: mem_total_kb.saturating_sub(avail),
            mem_total_kb,
            swap_used_kb: swap_total_kb.saturating_sub(swap_free),
            swap_total_kb,
            net_rx,
            net_tx,
            disks,
            gpus: self.gpu.as_mut().map(|g| g.read()).unwrap_or_default(),
            psi_cpu: parse_psi(&read("/proc/pressure/cpu"), "some"),
            psi_mem: parse_psi(&read("/proc/pressure/memory"), "some"),
            psi_io: parse_psi(&read("/proc/pressure/io"), "full"),
        };
        Sample { procs, sys }
    }
}

/// Lossy: a process may rename itself to invalid UTF-8, and it must not vanish from the list for that.
/// Valid UTF-8 (nearly always) keeps the buffer as it is instead of copying it again.
fn read(path: &str) -> String {
    fs::read(path)
        .map(|b| String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
        .unwrap_or_default()
}

fn pct(delta: u64, delta_total: u64, cores: usize) -> f32 {
    if delta_total == 0 {
        return 0.0;
    }
    delta as f32 / delta_total as f32 * 100.0 * cores as f32
}

/// `avg10` of the `some` or `full` line of a `/proc/pressure/*` file; 0 when the file or line is missing.
fn parse_psi(text: &str, kind: &str) -> f32 {
    text.lines()
        .find_map(|l| {
            l.strip_prefix(kind)?
                .split_whitespace()
                .find_map(|f| f.strip_prefix("avg10="))
        })
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0)
}

/// `(name, fields after the name)`. The name sits between the first `(` and the LAST `)` because it may contain `) `.
/// In the fields, field 3 (state) is index 0.
fn split_stat(text: &str) -> Option<(&str, Vec<&str>)> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    Some((
        text.get(open + 1..close)?,
        text.get(close + 1..)?.split_whitespace().collect(),
    ))
}

/// `(name, utime+stime, starttime, state, ppid)`.
fn parse_stat(text: &str) -> Option<(String, u64, u64, char, u32)> {
    let (name, rest) = split_stat(text)?;
    stat_fields(name, &rest)
}

fn stat_fields(name: &str, rest: &[&str]) -> Option<(String, u64, u64, char, u32)> {
    // utime = field 14 -> index 11, stime = 15 -> 12, starttime = 22 -> 19, ppid = 4 -> 1.
    let ticks = rest.get(11)?.parse::<u64>().ok()? + rest.get(12)?.parse::<u64>().ok()?;
    let start = rest.get(19)?.parse().ok()?;
    let ppid = rest.get(1)?.parse().ok()?;
    Some((name.to_string(), ticks, start, rest.first()?.chars().next()?, ppid))
}

/// `(process group, session, has a controlling terminal)`: stat fields 5, 6 and 7 -> indexes 2, 3, 4.
fn job_fields(rest: &[&str]) -> Option<(u32, u32, bool)> {
    let tty: i64 = rest.get(4)?.parse().ok()?;
    Some((rest.get(2)?.parse().ok()?, rest.get(3)?.parse().ok()?, tty != 0))
}

/// A `/proc/<pid>/status` line's number in kB: `VmRSS:   2048 kB` -> 2048.
fn kb(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
}

/// `(real uid, RssAnon in kB)`; kernel threads have no memory lines.
fn parse_status(text: &str) -> Option<(u32, u64)> {
    let uid = text
        .lines()
        .find_map(|l| l.strip_prefix("Uid:"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok());
    Some((uid?, kb(text, "RssAnon:").unwrap_or(0)))
}

/// `(resident, shared, virtual)` in kB for Properties. Shared is file-backed plus shared-memory pages, so that
/// resident - shared is the private part (`RssAnon`), as in GNOME System Monitor.
fn parse_mem(text: &str) -> (Option<u64>, Option<u64>, Option<u64>) {
    let shared = match (kb(text, "RssFile:"), kb(text, "RssShmem:")) {
        (None, None) => None,
        (f, s) => Some(f.unwrap_or(0) + s.unwrap_or(0)),
    };
    (kb(text, "VmRSS:"), shared, kb(text, "VmSize:"))
}

/// `(busy, total)` of a `cpu` line's numbers. Total sums the first 8 fields (guest is already inside user);
/// busy = total - idle - iowait.
fn cpu_line(rest: &str) -> Option<(u64, u64)> {
    let f: Vec<u64> = rest.split_whitespace().take(8).filter_map(|x| x.parse().ok()).collect();
    (f.len() == 8).then(|| {
        let total: u64 = f.iter().sum();
        (total.saturating_sub(f[3] + f[4]), total)
    })
}

/// `(busy, total)` of the whole machine and of each `cpuN` line, from `/proc/stat`.
fn parse_cpu(text: &str) -> ((u64, u64), Vec<(u64, u64)>) {
    let mut all = (0, 0);
    let mut cores = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("cpu") else { continue };
        let line = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        let per_core = line.len() != rest.len();
        let v = cpu_line(line).unwrap_or((0, 0));
        if per_core {
            cores.push(v);
        } else {
            all = v;
        }
    }
    (all, cores)
}

/// `(MemTotal, MemAvailable, SwapTotal, SwapFree)` in kB.
pub(crate) fn parse_meminfo(text: &str) -> (u64, u64, u64, u64) {
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|x| x.parse().ok())
            .unwrap_or(0)
    };
    (
        get("MemTotal:"),
        get("MemAvailable:"),
        get("SwapTotal:"),
        get("SwapFree:"),
    )
}

/// `(name, rx bytes, tx bytes)` of each interface `keep` accepts.
fn parse_net_dev(text: &str, keep: impl Fn(&str) -> bool) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if !keep(name) {
            continue;
        }
        let f: Vec<&str> = rest.split_whitespace().collect();
        let n = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        out.push((name.to_string(), n(0), n(8)));
    }
    out
}

/// Total `(rx, tx)` bytes per second over `secs`. An adapter missing from `prev` is new: it counts 0, not its
/// lifetime total.
fn net_rates(prev: &HashMap<String, (u64, u64)>, now: &[(String, u64, u64)], secs: f64) -> (f64, f64) {
    now.iter().fold((0.0, 0.0), |(rx, tx), (name, r, t)| {
        let (pr, pt) = prev.get(name).copied().unwrap_or((*r, *t));
        (
            rx + r.saturating_sub(pr) as f64 / secs,
            tx + t.saturating_sub(pt) as f64 / secs,
        )
    })
}

/// `(name, bytes read, bytes written)` of each device `keep` accepts; sectors are always 512 bytes here.
fn parse_diskstats(text: &str, keep: impl Fn(&str) -> bool) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 || !keep(f[2]) {
            continue;
        }
        let n = |i: usize| f[i].parse::<u64>().unwrap_or(0) * 512;
        out.push((f[2].to_string(), n(5), n(9)));
    }
    out
}

fn parse_passwd(text: &str) -> HashMap<u32, String> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(':');
            let name = f.next()?;
            let uid = f.nth(1)?.parse().ok()?;
            Some((uid, name.to_string()))
        })
        .collect()
}

/// User name of `uid` through NSS (`getent`, so no libc), or the number when unknown. `timeout` keeps a dead LDAP
/// server from freezing the sampler.
fn lookup_user(uid: u32) -> String {
    Command::new("timeout")
        .args(["2", "getent", "passwd", &uid.to_string()])
        .env("LC_ALL", "C")
        .output()
        .ok()
        .and_then(|o| parse_passwd(&String::from_utf8_lossy(&o.stdout)).remove(&uid))
        .unwrap_or_else(|| uid.to_string())
}

/// `exe` is the `/proc/<pid>/exe` target; `None` (no permission, kernel thread) never gets a verdict.
pub fn suspicious(name: &str, exe: Option<&str>) -> Option<Reason> {
    suspicious_in(name, exe, is_appimage_mount)
}

/// AppImages run from `/tmp/.mount_XXXX`, which is a mount of its own (FUSE). Any user can make a plain folder with
/// that name, so the exemption holds only when the folder sits on a different device than `/tmp`.
// shortcut: an unprivileged user can still FUSE-mount there (any AppImage does), check the filesystem type in
// /proc/self/mountinfo if that ever matters.
fn is_appimage_mount(path: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(rest) = path.strip_prefix("/tmp/.mount_") else {
        return false;
    };
    let dir = format!("/tmp/.mount_{}", rest.split('/').next().unwrap_or(""));
    match (fs::metadata(dir), fs::metadata("/tmp")) {
        (Ok(d), Ok(t)) => d.dev() != t.dev(),
        _ => false,
    }
}

/// Programs that run scripts, so one exe stands for many unrelated applications (`python3.12`, `wish8.6`).
pub fn is_interpreter(exe: &str) -> bool {
    // A package upgrade leaves running scripts on a "deleted" interpreter.
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    let base = exe.rsplit('/').next().unwrap_or_default();
    let base = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(
        base,
        "python" | "perl" | "ruby" | "gjs-console" | "bash" | "dash" | "sh" | "wish" | "tclsh" | "lua" | "php"
    )
}

/// The whole name behind a cut-off process name: the file name of the argument that starts with it.
fn script_of(cmdline: &[u8], name: &str) -> Option<String> {
    cmdline
        .split(|b| *b == 0)
        .filter_map(|a| a.rsplit(|b| *b == b'/').next())
        .find(|a| a.starts_with(name.as_bytes()))
        .map(|a| String::from_utf8_lossy(a).trim_end().to_string())
}

/// The dynamic loader of an installed Flatpak runtime, run as a program. Only the real installation folders: this
/// decides whether a command-line argument replaces the program, so a copy in `/tmp/flatpak/runtime/` must not count.
/// A deleted loader counts only in the root-owned one (a runtime update); in the user's it stays flagged.
// shortcut: custom installations (`/etc/flatpak/installations.d`) show as the loader; add them if anyone has one.
fn is_runtime_loader(exe: &str, runtimes: &Runtimes) -> bool {
    let (path, deleted) = match exe.strip_suffix(" (deleted)") {
        Some(p) => (p, true),
        None => (exe, false),
    };
    let under = |dir: &str| !dir.is_empty() && path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'));
    (under(&runtimes.system) || !deleted && under(&runtimes.user))
        && path.rsplit('/').next().is_some_and(|base| base.starts_with("ld-linux"))
}

/// The program a loader's command line runs, only if it belongs to a Flatpak app: `ld.so [--library-path DIRS] PROG`.
/// Any other shape gives `None`, so the process stays judged as the loader it is.
fn loaded_program(cmdline: &[u8]) -> Option<String> {
    let mut args = cmdline.split(|b| *b == 0).skip(1);
    let mut arg = args.next()?;
    if arg == b"--library-path" {
        arg = args.nth(1)?;
    }
    let program = String::from_utf8_lossy(arg).into_owned();
    (program.contains("/flatpak/app/") && !program.contains("/../")).then_some(program)
}

/// `suspicious` with the mount check injected, so the rules can be tested without a real mount.
fn suspicious_in(name: &str, exe: Option<&str>, is_mount: impl Fn(&str) -> bool) -> Option<Reason> {
    let exe = exe?;
    let (path, deleted) = match exe.strip_suffix(" (deleted)") {
        Some(p) => (p, true),
        None => (exe, false),
    };
    // A package upgrade leaves running apps "deleted" under these; `/memfd:...` (code living only in RAM) stays flagged.
    if deleted
        && !["/usr/", "/opt/", "/snap/", "/app/"]
            .iter()
            .any(|p| path.starts_with(p))
    {
        return Some(Reason::Deleted);
    }
    // AppImages (this app too) run from a /tmp/.mount_* mount.
    if !is_mount(path) && ["/tmp/", "/var/tmp/", "/dev/shm/"].iter().any(|p| path.starts_with(p)) {
        return Some(Reason::TempDir);
    }
    let base = path.rsplit('/').next().unwrap_or(path);
    // `is_interpreter` plus the runtimes whose scripts keep their own icon key.
    let wrapper = is_interpreter(path)
        || matches!(base, "zsh" | "node" | "java")
        || base.starts_with("python")
        || base.starts_with("wine");
    // comm is cut at 15 chars, so a prefix match is a match.
    (!wrapper && !base.starts_with(name)).then_some(Reason::NameMismatch)
}

#[derive(Debug, PartialEq, Eq)]
pub enum KillError {
    /// The process is gone, or its PID now belongs to another process.
    Exited,
    /// The polkit dialog was dismissed or not authorized.
    Cancelled,
    /// PID 1, or stopping/killing this app itself.
    Refused,
    /// Some of a family were signalled, then the dialog for the rest was dismissed.
    Partial,
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Signal {
    Term,
    Kill,
    Stop,
    Cont,
}

impl Signal {
    fn arg(self) -> &'static str {
        match self {
            Signal::Term => "-TERM",
            Signal::Kill => "-KILL",
            Signal::Stop => "-STOP",
            Signal::Cont => "-CONT",
        }
    }
}

/// How long the polkit dialog may stay open before it is cancelled.
const PKEXEC_WAIT_SECS: &str = "60";

/// Guards against PID reuse and the table re-sorting under the cursor.
/// shortcut: only checked before acting. With pkexec the dialog can stay open, and if the target exits meanwhile and
/// its PID is reused, root signals the new process. `PKEXEC_WAIT_SECS` caps that window (a forgotten dialog was the
/// realistic case). Closing it fully needs a root helper that re-checks and signals through a pidfd (pkexec drops open
/// file descriptors, so the app cannot hand one over); upgrade only if a wrong signal is ever seen.
fn same_process(pid: u32, start: u64) -> bool {
    parse_stat(&read(&format!("/proc/{pid}/stat"))).is_some_and(|(_, _, s, _, _)| s == start)
}

/// Runs `tool args` and retries it through pkexec when it is not allowed. Blocking (pkexec waits for the polkit
/// dialog): call it from a thread.
fn run_with_pkexec(tool: &str, args: &[String]) -> Result<(), KillError> {
    // LC_ALL=C: the error text below is matched in English, and the tools' messages are translated otherwise.
    let out = Command::new(tool)
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .map_err(|e| KillError::Failed(e.to_string()))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    // kill says "not permitted", renice says "Permission denied". Checked first: a list of PIDs can give both lines
    // (one child belongs to root, another already exited), and the permitted ones still need the retry.
    if !(err.contains("not permitted") || err.contains("Permission denied")) {
        return Err(if err.contains("No such process") {
            KillError::Exited
        } else {
            KillError::Failed(err)
        });
    }
    // Retry only what was refused: signalling the rest again, as root, could hit a PID that was freed and reused
    // while the dialog was open. A message that names no PID (renice, one target) retries everything.
    let denied = denied_pids(&err);
    let partial = partly_done(&err, args.len().saturating_sub(1));
    let retry: Vec<&str> = match args.first() {
        Some(sig) if !denied.is_empty() => std::iter::once(sig.as_str()).chain(denied).collect(),
        _ => args.iter().map(String::as_str).collect(),
    };
    let out = Command::new("timeout")
        .args([PKEXEC_WAIT_SECS, "pkexec"])
        .env("LC_ALL", "C")
        .arg(tool)
        .args(retry)
        .output()
        .map_err(|e| KillError::Failed(e.to_string()))?;
    match pkexec_result(out.status.code(), String::from_utf8_lossy(&out.stderr).trim()) {
        Err(KillError::Cancelled) if partial => Err(KillError::Partial),
        r => r,
    }
}

/// The PIDs `kill` was not allowed to signal. procps writes `kill: (1): Operation not permitted`, util-linux
/// `kill: sending signal to 1 failed: Operation not permitted`.
fn denied_pids(err: &str) -> Vec<&str> {
    err.lines()
        .filter(|l| l.contains("not permitted"))
        .filter_map(|l| match l.split_once("sending signal to ") {
            Some((_, rest)) => Some(rest.split_once(" failed")?.0),
            None => Some(l.split_once('(')?.1.split_once(')')?.0),
        })
        .filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .collect()
}

/// Some of the `targets` were signalled: not all of them were refused or already gone.
fn partly_done(err: &str, targets: usize) -> bool {
    let denied = denied_pids(err).len();
    let gone = err.lines().filter(|l| l.contains("No such process")).count();
    denied > 0 && targets > denied + gone
}

/// Maps pkexec's exit code (or `timeout`'s). 126 is a dismissed dialog and 124 one left open for `PKEXEC_WAIT_SECS`;
/// 127 also means "no authentication agent", "not authorized" or a failed launch, so it stays a failure with pkexec's
/// own message.
fn pkexec_result(code: Option<i32>, err: &str) -> Result<(), KillError> {
    match code {
        Some(0) => Ok(()),
        Some(124 | 126) => Err(KillError::Cancelled),
        // The process can exit while the polkit dialog is open.
        _ if err.contains("No such process") => Err(KillError::Exited),
        _ => Err(KillError::Failed(err.to_string())),
    }
}

/// Sends `sig` to the process `(pid, start)`.
pub fn signal(pid: u32, start: u64, sig: Signal) -> Result<(), KillError> {
    // Stopping, ending or killing ourselves would freeze or close the window that asked (without saving its size).
    if pid == 1 || (pid == std::process::id() && matches!(sig, Signal::Term | Signal::Stop | Signal::Kill)) {
        return Err(KillError::Refused);
    }
    if !same_process(pid, start) {
        return Err(KillError::Exited);
    }
    run_with_pkexec("/usr/bin/kill", &[sig.arg().into(), pid.to_string()])
}

/// Every descendant of `root` in a `(pid, ppid, start)` table, nearest first. A visited set stops a corrupt table
/// (a ppid loop) from running forever.
fn descendants_of(table: &[(u32, u32, u64)], root: u32) -> Vec<(u32, u64)> {
    let mut seen = std::collections::HashSet::from([root]);
    let mut out: Vec<(u32, u64)> = vec![];
    // A set: this runs every tick on the UI thread, and a fork bomb makes one level thousands wide.
    let mut frontier = std::collections::HashSet::from([root]);
    while !frontier.is_empty() {
        let mut next = std::collections::HashSet::new();
        for &(pid, ppid, start) in table {
            if frontier.contains(&ppid) && seen.insert(pid) {
                out.push((pid, start));
                next.insert(pid);
            }
        }
        frontier = next;
    }
    out
}

/// How many processes are under `pid` in the sampled table (what the confirmation offers to include).
pub fn count_descendants(procs: &[Proc], pid: u32) -> usize {
    let table: Vec<_> = procs.iter().map(|p| (p.pid, p.ppid, p.start)).collect();
    descendants_of(&table, pid).len()
}

/// Sends `sig` to `(pid, start)` and everything under it, found by a fresh `/proc` scan (the sampled table can be a
/// refresh old and miss workers a parent just forked). The root goes first in one `kill` call, so a parent that
/// respawns workers (`xargs`, `make`) is gone before the rest is signalled, and one polkit dialog covers the lot.
/// Never PID 1, nor this app (ending the terminal that started it must not end it).
/// shortcut: a child forked after the scan is missed; with pkexec, a child that exits while the dialog is open and
/// whose PID is reused could be signalled (the window `PKEXEC_WAIT_SECS` bounds, as in `same_process`).
pub fn signal_tree(pid: u32, start: u64, sig: Signal) -> Result<(), KillError> {
    if pid == 1 || pid == std::process::id() {
        return Err(KillError::Refused);
    }
    if !same_process(pid, start) {
        return Err(KillError::Exited);
    }
    let mut table = vec![];
    for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(p) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if let Some((_, _, st, _, pp)) = parse_stat(&read(&format!("/proc/{p}/stat"))) {
            table.push((p, pp, st));
        }
    }
    let me = std::process::id();
    let mut args = vec![sig.arg().to_string(), pid.to_string()];
    args.extend(
        descendants_of(&table, pid)
            .into_iter()
            .filter(|&(p, _)| p != 1 && p != me)
            .map(|(p, _)| p.to_string()),
    );
    // A worker that exited since the scan makes `kill` complain about it alone: the root was alive, so that is done.
    match run_with_pkexec("/usr/bin/kill", &args) {
        Err(KillError::Exited) => Ok(()),
        r => r,
    }
}

/// Sets the nice value (-20..=19) of the process `(pid, start)`. Raising the priority needs root, hence pkexec.
pub fn renice(pid: u32, start: u64, nice: i32) -> Result<(), KillError> {
    if pid == 1 {
        return Err(KillError::Refused);
    }
    if !same_process(pid, start) {
        return Err(KillError::Exited);
    }
    // On Linux the nice value belongs to a thread, so every thread is named.
    // shortcut: a thread started after this listing by a not-yet-changed one keeps the old value; apply again.
    let before = thread_nices(pid);
    if before.is_empty() {
        return Err(KillError::Exited);
    }
    let mut args = vec!["-n".to_string(), nice.clamp(-20, 19).to_string(), "-p".into()];
    args.extend(before.keys().cloned());
    match run_with_pkexec("/usr/bin/renice", &args) {
        // A thread that ended since the listing is not the process ending.
        Err(KillError::Exited) if same_process(pid, start) => Ok(()),
        // Threads that needed no password were already changed when the dialog was dismissed.
        Err(KillError::Cancelled) if any_changed(&before, &thread_nices(pid)) => Err(KillError::Partial),
        r => r,
    }
}

/// Thread id → nice value (`stat` field 19) of every thread of `pid`.
fn thread_nices(pid: u32) -> HashMap<String, String> {
    fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let stat = read(&format!("{}/stat", e.path().display()));
            let nice = split_stat(&stat)?.1.get(16)?.to_string();
            Some((e.file_name().into_string().ok()?, nice))
        })
        .collect()
}

/// A thread in both readings has another value now (one that ended or started in between says nothing).
fn any_changed(before: &HashMap<String, String>, after: &HashMap<String, String>) -> bool {
    before.iter().any(|(t, n)| after.get(t).is_some_and(|now| now != n))
}

/// What the Properties dialog shows. `None` fields could not be read (other users' processes, kernel threads).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Details {
    pub ppid: u32,
    pub state: char,
    pub threads: u32,
    pub nice: i32,
    /// Seconds since the process started.
    pub age_secs: u64,
    pub cmdline: Option<String>,
    pub exe: Option<String>,
    pub cwd: Option<String>,
    /// `(read_bytes, write_bytes)` since the process started; `/proc/<pid>/io` is owner-only.
    pub io: Option<(u64, u64)>,
    /// Memory in kB (`None` for kernel threads): resident (`VmRSS`), shared (`RssFile` + `RssShmem`), virtual
    /// (`VmSize`). The private part is `Proc::mem_kb`.
    pub resident_kb: Option<u64>,
    pub shared_kb: Option<u64>,
    pub virtual_kb: Option<u64>,
}

fn parse_io(text: &str) -> Option<(u64, u64)> {
    let get = |key: &str| text.lines().find_map(|l| l.strip_prefix(key)?.trim().parse().ok());
    Some((get("read_bytes:")?, get("write_bytes:")?))
}

/// Arguments are NUL-separated; a process that blanked its own cmdline (or a kernel thread) gives `None`.
fn parse_cmdline(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes).replace('\0', " ");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Reads `/proc/<pid>` on demand (never on the sampling path). `None` when the process is gone or its PID was reused.
pub fn details(pid: u32, start: u64) -> Option<Details> {
    let dir = format!("/proc/{pid}");
    let stat = read(&format!("{dir}/stat"));
    let (_, rest) = split_stat(&stat)?;
    if parse_stat(&stat)?.2 != start {
        return None;
    }
    let field = |i: usize| rest.get(i).copied().unwrap_or("");
    let uptime: f64 = read("/proc/uptime")
        .split_whitespace()
        .next()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0.0);
    let link = |name: &str| {
        fs::read_link(format!("{dir}/{name}"))
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    };
    let (resident_kb, shared_kb, virtual_kb) = parse_mem(&read(&format!("{dir}/status")));
    Some(Details {
        // Fields 4 (ppid), 19 (nice) and 20 (threads) are indexes 1, 16 and 17.
        ppid: field(1).parse().unwrap_or(0),
        state: field(0).chars().next().unwrap_or('?'),
        threads: field(17).parse().unwrap_or(0),
        nice: field(16).parse().unwrap_or(0),
        // shortcut: assumes 100 ticks per second (true on every Linux desktop kernel), upgrade if one ever differs.
        age_secs: (uptime - start as f64 / 100.0).max(0.0) as u64,
        cmdline: fs::read(format!("{dir}/cmdline")).ok().and_then(|b| parse_cmdline(&b)),
        exe: link("exe"),
        cwd: link("cwd"),
        io: parse_io(&read(&format!("{dir}/io"))),
        resident_kb,
        shared_kb,
        virtual_kb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child forked while another test still holds a freshly copied binary open for writing makes that binary's
    /// exec fail with ETXTBSY, so every test that spawns takes this lock around its copy + spawn.
    static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn spawn_lock() -> std::sync::MutexGuard<'static, ()> {
        SPAWN.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn stat_with_paren_in_name() {
        let line = "42 (we) ird) S 1 42 42 0 -1 4194560 1 0 0 0 7 5 0 0 20 0 1 0 12345 1000 10 18446744073709551615";
        assert_eq!(parse_stat(line), Some(("we) ird".into(), 12, 12345, 'S', 1)));
    }

    #[test]
    fn status_without_memory_lines_is_zero() {
        assert_eq!(parse_status("Name:\tkthreadd\nUid:\t0\t0\t0\t0\n"), Some((0, 0)));
        // Memory is the private part, not VmRSS.
        assert_eq!(
            parse_status("Uid:\t1000\t0\t0\t0\nVmRSS:\t  4096 kB\nRssAnon:\t  2048 kB\n"),
            Some((1000, 2048))
        );
    }

    #[test]
    fn properties_memory_is_resident_shared_and_virtual() {
        // The numbers of GNOME System Monitor's screenshot: resident - shared = private.
        let text = "VmSize:\t 1500000 kB\nVmRSS:\t  405200 kB\nRssAnon:\t 282000 kB\nRssFile:\t 100000 kB\nRssShmem:\t  23200 kB\n";
        assert_eq!(parse_mem(text), (Some(405_200), Some(123_200), Some(1_500_000)));
        assert_eq!(parse_mem("Name:\tkthreadd\n"), (None, None, None));
    }

    #[test]
    fn cpu_total_skips_guest_and_counts_cores() {
        let text = "cpu  10 0 10 70 10 0 0 0 5 0\ncpu0 5 0 5 35 5 0 0 0 0 0\ncpu1 5 0 5 35 5 0 0 0 0 0\n";
        // busy = 100 - 70 idle - 10 iowait
        assert_eq!(parse_cpu(text), ((20, 100), vec![(10, 50), (10, 50)]));
    }

    #[test]
    fn cpu_percent_is_per_core_and_safe_on_zero() {
        assert_eq!(pct(50, 100, 4), 200.0);
        assert_eq!(pct(5, 0, 4), 0.0);
    }

    #[test]
    fn meminfo() {
        assert_eq!(
            parse_meminfo(
                "MemTotal:  1000 kB\nMemFree: 1 kB\nMemAvailable:  400 kB\nSwapTotal: 200 kB\nSwapFree: 150 kB\n"
            ),
            (1000, 400, 200, 150)
        );
    }

    #[test]
    fn psi_reads_avg10_and_defaults_to_zero() {
        let text = "some avg10=1.50 avg60=0.16 avg300=0.47 total=1\nfull avg10=12.25 avg60=0.16 avg300=0.41 total=2\n";
        assert_eq!(parse_psi(text, "some"), 1.5);
        assert_eq!(parse_psi(text, "full"), 12.25);
        assert_eq!(parse_psi("", "full"), 0.0);
        assert_eq!(parse_psi("some avg10=oops", "some"), 0.0);
    }

    #[test]
    fn pressure_names_the_culprit() {
        let p = |pid, cpu_pct, mem_kb, state| Proc {
            pid,
            start: 0,
            name: format!("p{pid}"),
            user: String::new(),
            cpu_pct,
            mem_kb,
            warn: None,
            state,
            ppid: 1,
            exe: None,
            pgrp: 0,
            sid: 0,
            tty: false,
        };
        let procs = [
            p(1, 90.0, 10, 'S'),
            p(2, 5.0, 500, 'S'),
            p(3, 0.0, 1, 'D'),
            p(4, 60.0, 300, 'S'),
            p(5, 0.0, 200, 'S'),
        ];
        // (kind, danger, culprit PIDs) of the alert, if any.
        let alert = |s: &SysStats, procs: &[Proc]| {
            pressure(s, procs, &Alerts::default(), false)
                .map(|a| (a.kind, a.danger, a.culprits.iter().map(|p| p.pid).collect::<Vec<_>>()))
        };
        let mut s = SysStats::default();
        assert!(alert(&s, &procs).is_none());
        // CPU: only processes using at least half a core are named, busiest first.
        s.psi_cpu = 80.0;
        assert_eq!(alert(&s, &procs), Some((Pressure::Cpu, true, vec![1, 4])));
        s.psi_io = 30.0;
        assert_eq!(alert(&s, &procs), Some((Pressure::Io, true, vec![3])));
        // Memory outranks the rest and names the three biggest users, not the busiest.
        s.psi_mem = 15.0;
        assert_eq!(alert(&s, &procs), Some((Pressure::Memory, true, vec![2, 4, 5])));
        // Little memory left warns with no stall at all: watch under 20% available, danger under 10%.
        s.psi_mem = 0.0;
        s.psi_io = 0.0;
        s.psi_cpu = 0.0;
        s.mem_total_kb = 1000;
        s.mem_used_kb = 700;
        assert!(alert(&s, &procs).is_none());
        s.mem_used_kb = 850;
        assert_eq!(alert(&s, &procs), Some((Pressure::Memory, false, vec![2, 4, 5])));
        s.mem_used_kb = 950;
        assert_eq!(alert(&s, &procs), Some((Pressure::Memory, true, vec![2, 4, 5])));
        // Disk wait with no process in `D` still warns, without a name.
        s.mem_total_kb = 0;
        s.psi_io = 30.0;
        assert_eq!(alert(&s, &procs[..2]), Some((Pressure::Io, true, vec![])));
        // The limits are the user's: a stricter CPU stall limit and a higher culprit floor change what is flagged.
        let s = SysStats {
            psi_cpu: 40.0,
            ..SysStats::default()
        };
        assert!(pressure(&s, &procs, &Alerts::default(), false).is_none());
        // Danger above watch counts as watch: 15% free with watch 10 and danger 50 is no alert, and with watch 20
        // and danger 5 it is amber.
        let m = SysStats {
            mem_total_kb: 1000,
            mem_used_kb: 850,
            ..SysStats::default()
        };
        let odd = Alerts {
            mem_watch_pct: 20,
            mem_danger_pct: 5,
            ..Alerts::default()
        };
        assert!(!pressure(&m, &procs, &odd, false).unwrap().danger);
        let odd = Alerts {
            mem_watch_pct: 10,
            mem_danger_pct: 50,
            ..Alerts::default()
        };
        assert!(pressure(&m, &procs, &odd, false).is_none());
        let strict = Alerts {
            psi_cpu: 30,
            cpu_culprit_min: 70,
            ..Alerts::default()
        };
        let a = pressure(&s, &procs, &strict, false).unwrap();
        assert_eq!(a.culprits.iter().map(|p| p.pid).collect::<Vec<_>>(), [1]);
    }

    /// Prints the culprits of the live machine: `cargo test -p fastprocman-core live_cpu_roots -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_cpu_roots() {
        let mut sampler = Sampler::new();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let sample = sampler.sample();
        for (p, cpu, workers) in cpu_roots(&sample.procs, 1.0) {
            println!(
                "{} {} {cpu:.0}% + {} (pgrp {} sid {} tty {})",
                p.pid,
                p.name,
                workers.len(),
                p.pgrp,
                p.sid,
                p.tty
            );
        }
    }

    #[test]
    fn only_refused_pids_are_retried_and_a_partial_kill_is_known() {
        let err = "/usr/bin/kill: (1): Operation not permitted\n/usr/bin/kill: (99999999): No such process";
        assert_eq!(denied_pids(err), ["1"]);
        assert!(partly_done(err, 3));
        assert!(!partly_done(err, 2), "one refused, one gone: nothing was signalled");
        let util_linux = "kill: sending signal to 1 failed: Operation not permitted\n\
                          kill: sending signal to 99999999 failed: No such process";
        assert_eq!(denied_pids(util_linux), ["1"]);
        assert!(partly_done(util_linux, 3) && !partly_done(util_linux, 2));
        // renice names no PID in parentheses this way: retry as it was, and never "partial".
        let renice = "renice: failed to set priority for 7 (process ID): Operation not permitted";
        assert!(denied_pids(renice).is_empty() && !partly_done(renice, 3));
    }

    #[test]
    fn a_flatpak_helper_under_the_runtime_loader_is_the_program_it_loads() {
        let ld = "/var/lib/flatpak/runtime/org.freedesktop.Platform/x86_64/26.08/abc/files/lib/ld-linux-x86-64.so.2";
        let runtimes = Runtimes {
            system: "/var/lib/flatpak/runtime".into(),
            user: "/home/u/.local/share/flatpak/runtime".into(),
        };
        let loader = |e: &str| is_runtime_loader(e, &runtimes);
        // A moved system folder is known by where it really is.
        let moved = Runtimes {
            system: "/data/flatpak/runtime".into(),
            user: String::new(),
        };
        assert!(is_runtime_loader(
            "/data/flatpak/runtime/x/ld-linux-x86-64.so.2",
            &moved
        ));
        assert!(!is_runtime_loader("/ld-linux-x86-64.so.2", &moved));
        assert!(loader(ld) && loader(&format!("{ld} (deleted)")));
        let own = "/home/u/.local/share/flatpak/runtime/x/files/lib/ld-linux-x86-64.so.2";
        assert!(loader(own) && !loader(&format!("{own} (deleted)")));
        assert!(!loader("/usr/lib/ld-linux-x86-64.so.2"));
        // A look-alike folder must not let a command line rename the program (and drop its warning).
        assert!(!loader("/tmp/flatpak/runtime/ld-linux-x"));
        assert!(!loader("/tmp/var/lib/flatpak/runtime/ld-linux-x"));
        let app = "/var/lib/flatpak/app/org.x.Y/x86_64/master/abc/files/bin/tool";
        let line = format!("{ld}\0--library-path\0/a:/b\0{app}\0-v\0");
        assert_eq!(loaded_program(line.as_bytes()).as_deref(), Some(app));
        assert_eq!(
            loaded_program(format!("{ld}\0{app}\0").as_bytes()).as_deref(),
            Some(app)
        );
        // A program elsewhere is not renamed, whatever an argument after it says; nor is a path that climbs out.
        assert_eq!(loaded_program(format!("{ld}\0/tmp/evil\0{app}\0").as_bytes()), None);
        assert_eq!(
            loaded_program(format!("{ld}\0/x/flatpak/app/../../../tmp/evil\0").as_bytes()),
            None
        );
        assert_eq!(loaded_program(b"ld\0--library-path\0"), None);
    }

    #[test]
    fn a_cut_off_script_name_is_read_from_the_command_line() {
        let line = b"/usr/bin/python3\0/usr/bin/cinnamon-launcher\0--x\0";
        assert_eq!(script_of(line, "cinnamon-launch").as_deref(), Some("cinnamon-launcher"));
        let title = b"cinnamon-settings-users\0\0";
        assert_eq!(
            script_of(title, "cinnamon-settin").as_deref(),
            Some("cinnamon-settings-users")
        );
        assert_eq!(script_of(b"python3\0-c\0pass\0", "cinnamon-launch"), None);
        assert!(is_interpreter("/usr/bin/python3.12"));
        assert!(is_interpreter("/usr/bin/python3.12 (deleted)"));
        assert!(is_interpreter("/usr/bin/wish8.6"));
        assert!(!is_interpreter("/usr/bin/shotwell"));
    }

    #[test]
    fn stat_job_fields() {
        let line =
            "42 (we) ird) S 1 77 88 34816 -1 4194560 1 0 0 0 7 5 0 0 20 0 1 0 12345 1000 10 18446744073709551615";
        let job = |line| split_stat(line).and_then(|(_, rest)| job_fields(&rest));
        assert_eq!(job(line), Some((77, 88, true)));
        assert_eq!(job("42 (x) S 1 5 5 0 -1"), Some((5, 5, false)));
        assert_eq!(job("42 (x) S 1"), None);
    }

    #[test]
    fn cpu_alert_names_the_job_root_not_its_workers() {
        // `exe` is `/bin/<name>` unless given: two processes of one program share it.
        let p = |pid, ppid, name: &str, user: &str, cpu_pct, (pgrp, sid, tty): (u32, u32, bool)| Proc {
            pid,
            start: 0,
            name: name.into(),
            user: user.into(),
            cpu_pct,
            mem_kb: 0,
            warn: None,
            state: 'S',
            ppid,
            exe: Some(format!("/bin/{name}")),
            pgrp,
            sid,
            tty,
        };
        let top = |procs: &[Proc]| {
            let a = pressure(&SysStats::default(), procs, &Alerts::default(), true).unwrap();
            assert_eq!((a.kind, a.danger), (Pressure::Cpu, false));
            a.culprits
                .iter()
                .map(|p| p.pid)
                .zip(a.cpu.iter().copied())
                .collect::<Vec<_>>()
        };
        // In a terminal (session 100, tty): the shell leads it; every command line gets its own group.
        let term = (100, 100, true);
        let job = (200, 100, true);
        let build = [
            p(1, 0, "systemd", "root", 0.0, (1, 1, false)),
            p(90, 1, "kitty", "me", 0.0, (90, 90, false)),
            p(100, 90, "zsh", "me", 0.0, term),
            p(200, 100, "make", "me", 1.0, job),
            p(201, 200, "gcc", "me", 0.0, job),
            p(202, 201, "cc1", "me", 60.0, job),
            p(203, 200, "cc1", "me", 60.0, job),
            p(204, 200, "cc1", "me", 60.0, job),
            p(205, 200, "cc1", "me", 60.0, job),
        ];
        assert_eq!(top(&build), [(200, 241.0)]);
        // A script run from a shell is the job even though its workers are shells too, also from an interactive
        // `bash` (same program as the script, but the leader of the terminal).
        for shell in ["zsh", "bash"] {
            let script = [
                p(100, 90, shell, "me", 0.0, term),
                p(200, 100, "bash", "me", 0.0, job),
                p(201, 200, "bash", "me", 40.0, job),
                p(202, 200, "bash", "me", 40.0, job),
            ];
            assert_eq!(top(&script), [(200, 80.0)], "run from {shell}");
        }
        // Desktop apps share the session's group with their launcher (a session of any name, even `mate-session`):
        // Firefox's helpers join it, the launcher answers for its own CPU only and is not blamed under the floor.
        let ses = (300, 300, false);
        let desk = [
            p(300, 1, "mate-session", "me", 0.0, ses),
            p(310, 300, "marco", "me", 14.0, ses),
            p(320, 310, "firefox", "me", 55.0, ses),
            p(321, 320, "firefox", "me", 100.0, ses),
            p(322, 320, "firefox", "me", 100.0, ses),
        ];
        assert_eq!(top(&desk), [(320, 255.0)]);
        // A build from a tool with no job control: everything shares the session's group, no tty. The parent of the
        // busy `rustc` workers is the job (cargo), not the idle wrappers above it and not each worker.
        let sess = (500, 500, false);
        let cargo = [
            p(500, 1, "zsh", "me", 0.0, sess),
            p(510, 500, "claude", "me", 6.0, sess),
            p(520, 510, "cargo-clippy", "me", 0.0, sess),
            p(530, 520, "cargo", "me", 6.0, sess),
            p(531, 530, "rustc", "me", 50.0, sess),
            p(532, 530, "rustc", "me", 70.0, sess),
            p(533, 530, "rustc", "me", 60.0, sess),
            p(534, 530, "rustc", "me", 0.0, sess),
        ];
        assert_eq!(top(&cargo), [(530, 186.0)]);
        let a = pressure(&SysStats::default(), &cargo, &Alerts::default(), true).unwrap();
        assert_eq!(a.workers[0].iter().map(|p| p.pid).collect::<Vec<_>>(), [531, 532, 533]);
        // A session leader with two busy children of one program is not their job (they stay separate).
        let leader = [
            p(600, 1, "zsh", "me", 0.0, (600, 600, false)),
            p(601, 600, "rustc", "me", 60.0, (600, 600, false)),
            p(602, 600, "rustc", "me", 70.0, (600, 600, false)),
        ];
        assert_eq!(top(&leader), [(602, 70.0), (601, 60.0)]);
        // Another user's process is never climbed into.
        let other = [
            p(40, 1, "daemon", "root", 0.0, (40, 40, false)),
            p(41, 40, "daemon", "me", 80.0, (40, 40, false)),
        ];
        assert_eq!(top(&other), [(41, 80.0)]);
        // Over the stall limit it is red; neither stalled nor saturated: nothing.
        let hot = SysStats {
            psi_cpu: 80.0,
            ..SysStats::default()
        };
        assert!(pressure(&hot, &build, &Alerts::default(), false).unwrap().danger);
        assert!(pressure(&SysStats::default(), &build, &Alerts::default(), false).is_none());
    }

    #[test]
    fn net_dev_keeps_only_accepted_interfaces() {
        let text = "Inter-|   Receive\n face |bytes\n    lo: 500 1 0 0 0 0 0 0 500 1 0 0 0 0 0 0\n  eth0: 100 1 0 0 0 0 0 0 200 1 0 0 0 0 0 0\n";
        assert_eq!(parse_net_dev(text, |n| n == "eth0"), [("eth0".to_string(), 100, 200)]);
    }

    #[test]
    fn a_new_adapter_counts_zero_for_its_first_tick() {
        let prev = HashMap::from([("eth0".to_string(), (100, 200))]);
        // eth0 moved 50 / 100 bytes in 2 s; usb0 appears with 20 GB of lifetime traffic.
        let now = [
            ("eth0".to_string(), 150, 300),
            ("usb0".to_string(), 20_000_000_000, 20_000_000_000),
        ];
        assert_eq!(net_rates(&prev, &now, 2.0), (25.0, 50.0));
    }

    #[test]
    fn diskstats_uses_512_byte_sectors_and_filters() {
        let text = "8 0 sda 1 0 10 0 1 0 20 0 0 0 0\n8 1 sda1 1 0 99 0 1 0 99 0 0 0 0\n";
        assert_eq!(
            parse_diskstats(text, |n| n == "sda"),
            vec![("sda".to_string(), 5120, 10240)]
        );
        let both = parse_diskstats(text, |_| true);
        assert_eq!(both.len(), 2);
        assert_eq!(both[1], ("sda1".to_string(), 99 * 512, 99 * 512));
    }

    #[test]
    fn passwd() {
        assert_eq!(
            parse_passwd("root:x:0:0:r:/root:/bin/sh\n").get(&0).map(String::as_str),
            Some("root")
        );
    }

    #[test]
    fn suspicious_rules() {
        let s = |name, exe| suspicious_in(name, exe, |p: &str| p.starts_with("/tmp/.mount_"));
        assert_eq!(s("x", None), None);
        assert_eq!(s("evil", Some("/home/u/evil (deleted)")), Some(Reason::Deleted));
        assert_eq!(s("memfd", Some("/memfd:memfd (deleted)")), Some(Reason::Deleted));
        assert_eq!(s("firefox", Some("/usr/lib/firefox/firefox (deleted)")), None);
        assert_eq!(s("x", Some("/tmp/x")), Some(Reason::TempDir));
        assert_eq!(s("x", Some("/dev/shm/x")), Some(Reason::TempDir));
        assert_eq!(
            s("fastprocman", Some("/tmp/.mount_FastPrXYZ/usr/bin/fastprocman")),
            None
        );
        assert_eq!(
            s("Web Content", Some("/usr/lib/firefox/firefox")),
            Some(Reason::NameMismatch)
        );
        // comm is cut at 15 chars
        assert_eq!(s("systemd-journal", Some("/usr/lib/systemd/systemd-journald")), None);
        assert_eq!(s("myscript.py", Some("/usr/bin/python3.12")), None);
        assert_eq!(s("myscript", Some("/usr/bin/lua5.4")), None);
        assert_eq!(s("mytool", Some("/usr/bin/gjs-console")), None);
        for shell in [
            "/usr/bin/sh",
            "/usr/bin/bash",
            "/usr/bin/dash",
            "/usr/bin/perl",
            "/usr/bin/ruby3.2",
        ] {
            assert_eq!(s("myscript", Some(shell)), None, "{shell}");
        }
    }

    #[test]
    fn a_plain_folder_named_like_an_appimage_mount_is_still_flagged() {
        let dir = format!("/tmp/.mount_fastprocman-test-{}", std::process::id());
        fs::create_dir_all(&dir).unwrap();
        let exe = format!("{dir}/evil");
        let flagged = suspicious("evil", Some(&exe));
        let mount = is_appimage_mount(&exe);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(flagged, Some(Reason::TempDir));
        assert!(!mount);
        // Not under /tmp/.mount_ at all.
        assert!(!is_appimage_mount("/usr/bin/x"));
    }

    #[test]
    fn name_mismatch_is_not_strong() {
        assert!(Reason::Deleted.is_strong() && Reason::TempDir.is_strong() && !Reason::NameMismatch.is_strong());
    }

    /// The first stage of `run_with_pkexec` maps the tool's stderr; the pkexec retry ("not permitted") needs a real
    /// polkit agent and stays on the manual list.
    #[test]
    fn tool_errors_map_to_exited_or_failed() {
        let _g = spawn_lock();
        let sh = |msg: &str| run_with_pkexec("/bin/sh", &["-c".into(), format!("echo '{msg}' >&2; exit 1")]);
        assert_eq!(sh("kill: No such process"), Err(KillError::Exited));
        assert_eq!(sh("boom"), Err(KillError::Failed("boom".into())));
    }

    #[test]
    fn pkexec_exit_codes_map_to_results() {
        assert_eq!(pkexec_result(Some(0), ""), Ok(()));
        assert_eq!(pkexec_result(Some(126), ""), Err(KillError::Cancelled));
        // A dialog left open too long: `timeout` ends pkexec with 124.
        assert_eq!(pkexec_result(Some(124), ""), Err(KillError::Cancelled));
        // No polkit agent: must not look like a cancel.
        assert_eq!(
            pkexec_result(Some(127), "No authentication agent found."),
            Err(KillError::Failed("No authentication agent found.".into()))
        );
        assert_eq!(pkexec_result(Some(1), "kill: No such process"), Err(KillError::Exited));
        assert_eq!(pkexec_result(None, "x"), Err(KillError::Failed("x".into())));
    }

    /// The cap relies on `timeout` ending its command with exit code 124.
    #[test]
    fn a_command_over_the_time_limit_exits_with_124() {
        let _g = spawn_lock();
        let code = Command::new("timeout")
            .args(["0.2", "sleep", "5"])
            .status()
            .unwrap()
            .code();
        assert_eq!(pkexec_result(code, ""), Err(KillError::Cancelled));
    }

    #[test]
    fn unknown_uid_falls_back_to_a_number_and_root_is_found() {
        let _g = spawn_lock();
        assert_eq!(lookup_user(0), "root");
        assert_eq!(lookup_user(4_000_000_123), "4000000123");
    }

    #[test]
    fn signal_refuses_pid_1_ourselves_and_stale_start() {
        assert_eq!(signal(1, 0, Signal::Term), Err(KillError::Refused));
        let me = std::process::id();
        // Ending, stopping or killing this app is refused even with the right start time.
        let start = parse_stat(&read(&format!("/proc/{me}/stat"))).unwrap().2;
        assert_eq!(signal(me, start, Signal::Term), Err(KillError::Refused));
        assert_eq!(signal(me, start, Signal::Stop), Err(KillError::Refused));
        assert_eq!(signal(me, start, Signal::Kill), Err(KillError::Refused));
        // A wrong start time must never be signalled.
        assert_eq!(signal(me, 0, Signal::Cont), Err(KillError::Exited));
        assert_eq!(renice(me, 0, 0), Err(KillError::Exited));
    }

    #[test]
    fn descendants_are_found_through_every_level_and_loops_end() {
        // 1 -> 2 -> {3, 4}; 4 -> 5; 9 is unrelated; 6 <-> 7 point at each other.
        let t = [
            (2, 1, 20),
            (3, 2, 30),
            (4, 2, 40),
            (5, 4, 50),
            (9, 8, 90),
            (6, 7, 60),
            (7, 6, 70),
        ];
        let mut d = descendants_of(&t, 2);
        d.sort();
        assert_eq!(d, [(3, 30), (4, 40), (5, 50)]);
        assert_eq!(descendants_of(&t, 9), []);
        assert_eq!(descendants_of(&t, 6), [(7, 70)]);
    }

    #[test]
    fn a_command_line_is_read_once_until_the_process_execs() {
        let runtimes = Runtimes {
            system: "/var/lib/flatpak/runtime".into(),
            user: String::new(),
        };
        let ld = "/var/lib/flatpak/runtime/x/ld-linux-x86-64.so.2";
        let (mut before, mut reads) = (HashMap::new(), 0);
        let mut tick = |args_at, program: &str| {
            let mut now = HashMap::new();
            let got = identify(
                &mut before,
                &mut now,
                (1, 1),
                "ld-linux-x86-64".into(),
                Some(ld.into()),
                args_at,
                &runtimes,
                || {
                    reads += 1;
                    Some(format!("{ld}\0{program}\0").into_bytes())
                },
            );
            before = now;
            (got.0, reads)
        };
        assert_eq!(tick(100, "/x/flatpak/app/a/one"), ("one".into(), 1));
        assert_eq!(tick(100, "/x/flatpak/app/a/two"), ("one".into(), 1));
        // Same loader and name, arguments elsewhere in memory: it ran `exec`.
        assert_eq!(tick(200, "/x/flatpak/app/a/two"), ("two".into(), 2));
        // Unknown address: never trusted.
        assert_eq!(tick(0, "/x/flatpak/app/a/two"), ("two".into(), 3));
        assert_eq!(tick(0, "/x/flatpak/app/a/two"), ("two".into(), 4));
    }

    #[test]
    fn a_cancelled_priority_change_is_partial_only_if_a_thread_changed() {
        let nices = |v: &[(&str, &str)]| v.iter().map(|(t, n)| (t.to_string(), n.to_string())).collect();
        let before: HashMap<_, _> = nices(&[("1", "0"), ("2", "10")]);
        assert!(!any_changed(&before, &nices(&[("1", "0"), ("2", "10")])));
        assert!(!any_changed(&before, &nices(&[("1", "0"), ("3", "5")])));
        assert!(any_changed(&before, &nices(&[("1", "0"), ("2", "5")])));
    }

    #[test]
    fn renice_changes_every_thread() {
        // This test binary is multi-threaded: renice a thread-owning child that is safe to change.
        let mut child = {
            let _g = spawn_lock();
            Command::new("python3")
                .args([
                    "-c",
                    "import threading,time\nthreading.Thread(target=time.sleep,args=(60,)).start()\ntime.sleep(60)",
                ])
                .spawn()
                .unwrap()
        };
        let pid = child.id();
        let tasks = || -> Vec<String> {
            fs::read_dir(format!("/proc/{pid}/task"))
                .unwrap()
                .flatten()
                .map(|e| read(&format!("{}/stat", e.path().display())))
                .collect()
        };
        for _ in 0..250 {
            if tasks().len() == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let start = parse_stat(&read(&format!("/proc/{pid}/stat"))).unwrap().2;
        let result = renice(pid, start, 10);
        // Field 19 (nice) is index 16 after the name.
        let nices: Vec<String> = tasks()
            .iter()
            .map(|s| split_stat(s).unwrap().1[16].to_string())
            .collect();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(result, Ok(()));
        assert_eq!(nices, ["10", "10"]);
    }

    #[test]
    fn signal_tree_ends_the_workers_a_plain_signal_would_orphan() {
        let mut parent = {
            let _g = spawn_lock();
            Command::new("sh")
                .args(["-c", "sleep 60 & sleep 60 & wait"])
                .spawn()
                .unwrap()
        };
        let pid = parent.id();
        let start = parse_stat(&read(&format!("/proc/{pid}/stat"))).unwrap().2;
        let kids = |n: usize| {
            for _ in 0..100 {
                let table: Vec<_> = fs::read_dir("/proc")
                    .unwrap()
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                    .filter_map(|p| parse_stat(&read(&format!("/proc/{p}/stat"))).map(|s| (p, s.4, s.2)))
                    .collect();
                let d = descendants_of(&table, pid);
                if d.len() >= n {
                    return d;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("the shell never started its sleeps");
        };
        let children = kids(2);
        assert_eq!(signal_tree(pid, start, Signal::Term), Ok(()));
        parent.wait().unwrap();
        for (c, _) in children {
            // Gone, or a zombie waiting for PID 1 to reap it.
            for _ in 0..100 {
                let alive = parse_stat(&read(&format!("/proc/{c}/stat"))).is_some_and(|s| s.3 != 'Z');
                if !alive {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(
                !parse_stat(&read(&format!("/proc/{c}/stat"))).is_some_and(|s| s.3 != 'Z'),
                "child {c} survived"
            );
        }
    }

    #[test]
    fn signal_tree_refuses_pid_1_and_ourselves_and_a_stale_start() {
        assert_eq!(signal_tree(1, 0, Signal::Term), Err(KillError::Refused));
        assert_eq!(renice(1, 0, 5), Err(KillError::Refused));
        let me = std::process::id();
        assert_eq!(signal_tree(me, 0, Signal::Kill), Err(KillError::Refused));
        assert_eq!(signal_tree(2_000_000_000, 5, Signal::Term), Err(KillError::Exited));
    }

    #[test]
    fn signal_ends_a_real_child_with_term_then_reports_it_gone() {
        let mut child = {
            let _g = spawn_lock();
            Command::new("sleep").arg("60").spawn().unwrap()
        };
        let pid = child.id();
        let start = parse_stat(&read(&format!("/proc/{pid}/stat"))).unwrap().2;
        assert_eq!(signal(pid, start, Signal::Term), Ok(()));
        let status = child.wait().unwrap();
        assert!(!status.success());
        // Reaped: the same (pid, start) must now read as gone, not be signalled again.
        assert_eq!(signal(pid, start, Signal::Kill), Err(KillError::Exited));
    }

    #[test]
    fn stop_and_cont_change_the_state_and_renice_lowers_priority() {
        let mut child = {
            let _g = spawn_lock();
            Command::new("sleep").arg("60").spawn().unwrap()
        };
        let pid = child.id();
        let (_, _, start, _, _) = parse_stat(&read(&format!("/proc/{pid}/stat"))).unwrap();
        let state = || parse_stat(&read(&format!("/proc/{pid}/stat"))).unwrap().3;
        assert_eq!(signal(pid, start, Signal::Stop), Ok(()));
        // The state flips once the kernel delivers the signal; wait for it briefly.
        for _ in 0..50 {
            if state() == 'T' {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(state(), 'T');
        assert_eq!(signal(pid, start, Signal::Cont), Ok(()));
        // Lowering priority never needs root.
        assert_eq!(renice(pid, start, 10), Ok(()));
        assert_eq!(details(pid, start).map(|d| d.nice), Some(10));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(details(pid, start), None);
    }

    #[test]
    fn details_of_this_process() {
        let me = std::process::id();
        let start = parse_stat(&read(&format!("/proc/{me}/stat"))).unwrap().2;
        let d = details(me, start).unwrap();
        assert!(d.threads >= 1 && d.ppid > 0);
        assert!(d.cmdline.is_some() && d.exe.is_some() && d.cwd.is_some());
        assert_eq!(details(me, 0), None);
    }

    #[test]
    fn read_keeps_valid_text_and_repairs_invalid_utf8() {
        let dir = std::env::temp_dir().join(format!("fpm-read-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (good, bad) = (dir.join("good"), dir.join("bad"));
        fs::write(&good, "7 (é) S\n").unwrap();
        fs::write(&bad, b"7 (a\xffb) S\n").unwrap();
        let got = (
            read(good.to_str().unwrap()),
            read(bad.to_str().unwrap()),
            read("/nonexistent/x"),
        );
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, ("7 (é) S\n".into(), "7 (a\u{fffd}b) S\n".into(), String::new()));
    }

    #[test]
    fn io_and_cmdline_parsing() {
        assert_eq!(
            parse_io("rchar: 1\nread_bytes: 4096\nwrite_bytes: 8192\n"),
            Some((4096, 8192))
        );
        assert_eq!(parse_io(""), None);
        assert_eq!(
            parse_cmdline(b"/bin/sh\0-c\0echo hi\0"),
            Some("/bin/sh -c echo hi".into())
        );
        assert_eq!(parse_cmdline(b""), None);
    }

    #[test]
    fn live_sample_flags_a_program_running_from_tmp() {
        let exe = format!("/tmp/fastprocman-test-{}", std::process::id());
        let mut child = {
            let _g = spawn_lock();
            fs::copy("/usr/bin/sleep", &exe).unwrap();
            Command::new(&exe).arg("30").spawn().unwrap()
        };
        let sample = Sampler::new().sample();
        let found = sample.procs.iter().find(|p| p.pid == child.id()).map(|p| p.warn);
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_file(&exe).unwrap();
        assert_eq!(found, Some(Some(Reason::TempDir)));
    }

    #[test]
    fn live_sample_keeps_and_flags_a_non_utf8_path() {
        use std::os::unix::ffi::OsStrExt;
        // A lone 0xff byte is not valid UTF-8.
        let mut bytes = b"/tmp/fastprocman-".to_vec();
        bytes.push(0xff);
        bytes.extend(std::process::id().to_string().bytes());
        let exe = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&bytes));
        let mut child = {
            let _g = spawn_lock();
            fs::copy("/usr/bin/sleep", &exe).unwrap();
            Command::new(&exe).arg("30").spawn().unwrap()
        };
        let sample = Sampler::new().sample();
        let found = sample.procs.iter().find(|p| p.pid == child.id()).map(|p| p.warn);
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_file(&exe).unwrap();
        assert_eq!(found, Some(Some(Reason::TempDir)));
    }

    #[test]
    fn live_sample_sees_this_process() {
        let _g = spawn_lock();
        let mut s = Sampler::new();
        let sample = s.sample();
        assert!(sample.procs.iter().any(|p| p.pid == std::process::id()));
        assert!(sample.sys.mem_total_kb > 0);
    }
}
