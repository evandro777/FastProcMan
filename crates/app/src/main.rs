use fastprocman_core::{
    mounts::{self, Mount},
    services,
    settings::{Alerts, INTERVALS, Settings},
    sys::{self, KillError, Proc, Reason, Sample, Sampler, Signal, SysStats},
    tree::{self, Node},
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write,
    rc::Rc,
    sync::mpsc,
    thread,
    time::Duration,
};

slint::include_modules!();

mod fixtures;
mod host;
mod icons;
mod instance;
mod svc;

/// Samples kept per chart: 60 x the refresh interval (1 minute at the default 1 s).
const HIST: usize = 60;
/// Icon keys remembered as already asked before the set is emptied (see `request_icons`).
const ASKED_MAX: usize = 5000;
/// Lowest chart scale for network and disk, so idle noise does not fill the whole card.
const RATE_FLOOR: f64 = 64.0 * 1024.0;

enum Cmd {
    Interval(u32),
    /// Resample soon (after a kill).
    Now,
}

/// For a tab's listing thread (Services, File systems).
enum Poll {
    /// The tab was shown or hidden: list only while it is visible.
    Shown(bool),
    Interval(u32),
    /// List again soon (after a start or stop).
    Now,
}

#[derive(Default)]
struct Hist {
    cpu: VecDeque<f64>,
    mem: VecDeque<f64>,
    swap: VecDeque<f64>,
    rx: VecDeque<f64>,
    tx: VecDeque<f64>,
    /// One series per logical CPU.
    cores: Vec<VecDeque<f64>>,
    /// `(name, read, write)` per disk, in the order the sampler lists them; a disk that vanishes is dropped.
    disks: Vec<(String, VecDeque<f64>, VecDeque<f64>)>,
    /// Per GPU: busy, video encode, video decode, memory %.
    gpus: Vec<[VecDeque<f64>; 4]>,
}

fn push(q: &mut VecDeque<f64>, v: f64) {
    if q.len() == HIST {
        q.pop_front();
    }
    q.push_back(v);
}

impl Hist {
    /// Appends one sample to every series. Disks are matched by name, GPUs and cores by position.
    fn record(&mut self, m: &SysStats) {
        let pct = |used: u64, total: u64| {
            if total == 0 {
                0.0
            } else {
                used as f64 / total as f64 * 100.0
            }
        };
        push(&mut self.cpu, m.cpu_pct as f64);
        push(&mut self.mem, pct(m.mem_used_kb, m.mem_total_kb));
        push(&mut self.swap, pct(m.swap_used_kb, m.swap_total_kb));
        push(&mut self.rx, m.net_rx);
        push(&mut self.tx, m.net_tx);
        self.cores.resize_with(m.cores_pct.len(), VecDeque::new);
        for (q, v) in self.cores.iter_mut().zip(&m.cores_pct) {
            push(q, *v as f64);
        }
        let mut old = std::mem::take(&mut self.disks);
        self.disks = m
            .disks
            .iter()
            .map(|d| {
                let mut e = old
                    .iter()
                    .position(|o| o.0 == d.name)
                    .map(|i| old.swap_remove(i))
                    .unwrap_or_else(|| (d.name.clone(), VecDeque::new(), VecDeque::new()));
                push(&mut e.1, d.read);
                push(&mut e.2, d.write);
                e
            })
            .collect();
        self.gpus.resize_with(m.gpus.len(), Default::default);
        for (q, g) in self.gpus.iter_mut().zip(&m.gpus) {
            for (series, v) in q.iter_mut().zip([
                g.busy as f64,
                g.enc.unwrap_or(0.0) as f64,
                g.dec.unwrap_or(0.0) as f64,
                pct(g.mem_used, g.mem_total),
            ]) {
                push(series, v);
            }
        }
    }
}

struct State {
    procs: Vec<Proc>,
    sys: SysStats,
    /// `(pid, start)` of the rows now in the table, in order: the table is re-sorted every tick, so a row index
    /// is never trusted past the next refresh.
    shown: Vec<(u32, u64)>,
    selected: Option<(u32, u64, String)>,
    /// Key of a selected tree group row (no process, so `selected` stays `None`); kept so a refresh does not drop it.
    selected_group: Option<(u32, u64)>,
    /// The processes the slowdown banner names, in its order; a click on one selects it.
    alert: Vec<(u32, u64, String)>,
    /// Consecutive samples with the whole machine at `sys::SATURATED_PCT` or more (the amber CPU warning).
    cpu_busy: u8,
    /// `(pid, start)` the Properties dialog shows. Not the selection: that follows the table, this is fixed at open.
    props: Option<(u32, u64)>,
    /// Processes whose Properties are being read right now (see `read_details`).
    reading: HashSet<(u32, u64)>,
    /// Column and ascending; Memory descending to start.
    sort: (usize, bool),
    filter: String,
    strong_only: bool,
    /// `settings.alerts`: when the slowdown banner shows and who it blames (the amber rows).
    alerts: Alerts,
    /// `settings.cpu_whole_machine`: show process CPU % over all cores instead of one core.
    cpu_whole: bool,
    /// `settings.tree`: parents with their children under them instead of a flat list.
    tree: bool,
    /// `settings.group_apps`: in tree mode, application group rows on top.
    group_apps: bool,
    /// Whether a tree row with children is open unless it is in `flipped`: true at start, and set by Expand all
    /// and Collapse all, so a program that appears later follows the last choice.
    open_by_default: bool,
    /// Tree rows, by `(pid, start)`, that differ from `open_by_default` (the ones clicked since).
    flipped: HashSet<(u32, u64)>,
    /// Like `open_by_default`, for the application group rows (they start closed, "Processes" starts open).
    apps_open_by_default: bool,
    /// Icons found so far, by `icon_key`. A program with no icon is simply absent.
    icons: HashMap<String, slint::Image>,
    /// Application name of a program, by `icon_key`, from its visible launcher. Absent for most processes.
    apps: HashMap<String, String>,
    /// Keys already sent to the resolver thread, so none is asked twice (a miss is not retried either).
    asked: HashSet<String>,
    /// The resolver thread, started with the first batch so the window never waits for it.
    icon_tx: Option<mpsc::Sender<Vec<icons::Request>>>,
    hist: Hist,
    model: Rc<VecModel<ProcRow>>,
    /// The Graphs page's cards; rows are updated in place while their number is unchanged, so the page keeps its
    /// scroll position.
    graphs: Rc<VecModel<GraphData>>,
    svc: svc::Svc,
    /// The File systems table; empty until its tab is first opened.
    mounts: Rc<VecModel<FsRow>>,
}

/// What an icon is filed under: the program's path, else its name (other users' processes have no readable path).
/// A script runs as its interpreter, which many unrelated programs share, so those are filed by name too.
fn icon_key(p: &Proc) -> &str {
    p.exe.as_deref().filter(|e| !sys::is_interpreter(e)).unwrap_or(&p.name)
}

impl State {
    fn is_open(&self, p: &Proc) -> bool {
        self.open_by_default != self.flipped.contains(&(p.pid, p.start))
    }

    /// An application group row by name; `""` is the "Processes" group.
    fn group_open(&self, name: &str) -> bool {
        let default = if name.is_empty() {
            self.open_by_default
        } else {
            self.apps_open_by_default
        };
        default != self.flipped.contains(&tree::group_key(name))
    }

    /// A process's CPU % as shown. Sorting uses the raw value: a constant divisor keeps the order.
    fn cpu_shown(&self, pct: f32) -> f32 {
        if self.cpu_whole {
            pct / self.sys.cores.max(1) as f32
        } else {
            pct
        }
    }
}

// The sampler thread hands plain data to the UI thread, which owns all of this.
thread_local! {
    static APP: RefCell<State> = RefCell::new(State {
        procs: Vec::new(),
        sys: SysStats::default(),
        shown: Vec::new(),
        selected: None,
        selected_group: None,
        alert: Vec::new(),
        cpu_busy: 0,
        props: None,
        reading: HashSet::new(),
        sort: (4, false),
        filter: String::new(),
        strong_only: false,
        alerts: Alerts::default(),
        cpu_whole: false,
        tree: false,
        group_apps: true,
        open_by_default: true,
        flipped: HashSet::new(),
        apps_open_by_default: false,
        icons: HashMap::new(),
        apps: HashMap::new(),
        asked: HashSet::new(),
        icon_tx: None,
        hist: Hist::default(),
        model: Rc::new(VecModel::default()),
        graphs: Rc::new(VecModel::default()),
        svc: svc::Svc::new(),
        mounts: Rc::new(VecModel::default()),
    });
}

/// Everything `refresh` puts on screen, built while `APP` is borrowed and applied after the borrow is released,
/// so no `RefCell` borrow is ever held across a call into Slint.
struct View {
    model: Rc<VecModel<ProcRow>>,
    /// `None` while the Processes tab is hidden: the order and selection are still kept, only the strings are skipped.
    rows: Option<Vec<ProcRow>>,
    selected_row: i32,
    selected_label: SharedString,
    selected_stopped: bool,
    selected_kids: i32,
    count: SharedString,
    alert_text: SharedString,
    alert_danger: bool,
    alert_items: Vec<SharedString>,
    ready: bool,
    graph_model: Rc<VecModel<GraphData>>,
    /// `None` while the Graphs tab is hidden: the history is still recorded, only the strings are skipped.
    graphs: Option<Vec<GraphData>>,
}

fn warning_text(tr: &Tr, w: Option<Reason>) -> SharedString {
    match w {
        None => SharedString::new(),
        Some(Reason::Deleted) => tr.invoke_warning_deleted(),
        Some(Reason::TempDir) => tr.invoke_warning_temp(),
        Some(Reason::NameMismatch) => tr.invoke_warning_name(),
    }
}

/// Orders rows (siblings, in tree mode) by the sorted column. CPU and Memory use the node's totals, which are the
/// process's own values in a flat list. Ties go by PID so the order is stable between ticks.
fn compare((col, asc): (usize, bool), a: &Node, b: &Node) -> Ordering {
    let o = match col {
        // `Node.name`, not `p.name`: an application group row shows the application's name, not its first process's.
        0 => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        1 => a.p.pid.cmp(&b.p.pid),
        2 => a.p.user.cmp(&b.p.user),
        3 => a.cpu.total_cmp(&b.cpu),
        4 => a.mem_kb.cmp(&b.mem_kb),
        _ => sys::severity(a.p.warn).cmp(&sys::severity(b.p.warn)),
    };
    (if asc { o } else { o.reverse() }).then(a.p.pid.cmp(&b.p.pid))
}

/// One table row before it is turned into text: where it is in `procs`, how deep, and the values it shows.
struct Shown {
    key: (u32, u64),
    /// Application group row: its name (`""` for "Processes"). `idx` is then its first process, for the icon.
    group: Option<String>,
    idx: usize,
    depth: usize,
    /// 0 none, 1 collapsed, 2 expanded.
    expander: i32,
    cpu: f32,
    mem_kb: u64,
    /// A strong warning inside what this row hides (`tree::Row::hidden_warn`).
    hidden_warn: Option<Reason>,
}

/// The slowdown banner and the processes whose rows are drawn amber.
struct Banner {
    text: SharedString,
    danger: bool,
    items: Vec<SharedString>,
    risky: HashSet<(u32, u64)>,
}

/// Unit (0 B, 1 KB, 2 MB, 3 GB, 4 TB) and number text of `bytes`. The unit is picked from the value as it will be printed,
/// so 1,047,900 bytes is "1.0 MB", not "1024 KB" (KB prints no decimals, MB one).
fn scale(bytes: f64) -> (u8, String) {
    const K: f64 = 1024.0;
    if bytes < K - 0.5 {
        (0, format!("{bytes:.0}"))
    } else if bytes < K * (K - 0.5) {
        (1, format!("{:.0}", bytes / K))
    } else if bytes < K * K * (K - 0.05) {
        (2, format!("{:.1}", bytes / K / K))
    } else if bytes < K * K * K * (K - 0.005) {
        (3, format!("{:.2}", bytes / K / K / K))
    } else {
        (4, format!("{:.2}", bytes / K / K / K / K))
    }
}

/// A formatted number with the language's decimal separator. Never for SVG path data.
fn localized(tr: &Tr, n: String) -> SharedString {
    n.replace('.', &tr.invoke_decimal_point()).into()
}

fn size(tr: &Tr, bytes: f64) -> SharedString {
    let (unit, n) = scale(bytes);
    let n = localized(tr, n);
    match unit {
        0 => tr.invoke_size_b(n),
        1 => tr.invoke_size_kb(n),
        2 => tr.invoke_size_mb(n),
        3 => tr.invoke_size_gb(n),
        _ => tr.invoke_size_tb(n),
    }
}

fn rate(tr: &Tr, bytes: f64) -> SharedString {
    tr.invoke_rate(size(tr, bytes))
}

fn on_mounts(ui: &Main, list: Vec<Mount>) {
    let tr = ui.global::<Tr>();
    let share = |bytes: u64, pct: u8| tr.invoke_size_share(size(&tr, bytes as f64), pct.to_string().into());
    let rows: Vec<FsRow> = list
        .into_iter()
        .map(|m| {
            let pct = m.used_pct();
            FsRow {
                total: size(&tr, m.total as f64),
                used: share(m.used, pct),
                free: share(m.avail, 100u8.saturating_sub(pct)),
                fill: f32::from(pct) / 100.0,
                device: m.device.into(),
                target: m.target.into(),
                kind: m.fstype.into(),
            }
        })
        .collect();
    let model = APP.with_borrow(|s| s.mounts.clone());
    model.set_vec(rows);
    ui.set_file_systems_ready(true);
}

/// SVG path in the 59 x 100 box of `GraphData`; right-aligned so the newest sample is always at the right edge.
fn path(q: &VecDeque<f64>, scale: f64) -> SharedString {
    let mut s = String::new();
    let x0 = (HIST - q.len()) as f64;
    for (i, v) in q.iter().enumerate() {
        let y = 100.0 - (v / scale * 100.0).clamp(0.0, 100.0);
        let _ = write!(s, "{} {:.1} {y:.1} ", if i == 0 { 'M' } else { 'L' }, x0 + i as f64);
    }
    s.into()
}

/// `path` closed down to the bottom edge: the soft area under a card's first line. Empty with no samples.
fn area(q: &VecDeque<f64>, scale: f64) -> SharedString {
    if q.is_empty() {
        return SharedString::new();
    }
    let x0 = (HIST - q.len()) as f64;
    format!("{}L {} 100 L {x0} 100 Z", path(q, scale), HIST - 1).into()
}

/// A pie slice in the 2 x 2 box of the `Pie` gauge, from 12 o'clock clockwise. Empty at 0%; a full disc at 100%
/// because an arc whose end is its start draws nothing.
fn pie(pct: f64) -> SharedString {
    let pct = pct.clamp(0.0, 100.0);
    if pct < 0.05 {
        return SharedString::new();
    }
    if pct > 99.95 {
        return "M 0 1 A 1 1 0 1 1 2 1 A 1 1 0 1 1 0 1 Z".into();
    }
    let a = pct / 100.0 * std::f64::consts::TAU;
    let large = u8::from(pct > 50.0);
    format!(
        "M 1 1 L 1 0 A 1 1 0 {large} 1 {:.3} {:.3} Z",
        1.0 + a.sin(),
        1.0 - a.cos()
    )
    .into()
}

fn peak(a: &VecDeque<f64>, b: &VecDeque<f64>) -> f64 {
    a.iter().chain(b).copied().fold(RATE_FLOOR, f64::max)
}

impl State {
    /// The selected process is stopped (`T`/`t`), so the menu offers Resume instead of Suspend.
    fn selected_stopped(&self) -> bool {
        self.selected.as_ref().is_some_and(|(pid, start, _)| {
            self.procs
                .iter()
                .any(|p| (p.pid, p.start) == (*pid, *start) && matches!(p.state, 'T' | 't'))
        })
    }

    /// How many processes are under the selected one: the confirmation offers to end them too.
    fn selected_kids(&self) -> i32 {
        self.selected
            .as_ref()
            .map_or(0, |(pid, _, _)| sys::count_descendants(&self.procs, *pid) as i32)
    }

    /// The text filter or "Suspicious only" is on.
    fn filtering(&self) -> bool {
        !self.filter.trim().is_empty() || self.strong_only
    }

    /// The table's rows in order, (tree mode) every process's parent, and how many processes match the filter.
    fn list_rows(&self) -> (Vec<Shown>, Vec<Option<usize>>, usize) {
        let needle = self.filter.trim().to_lowercase();
        let filtering = self.filtering();
        let matches = |p: &Proc| {
            (!self.strong_only || p.warn.is_some_and(Reason::is_strong))
                && (needle.is_empty() || p.name.to_lowercase().contains(&needle) || p.pid.to_string().contains(&needle))
        };
        let sort = self.sort;
        let cmp = move |a: &Node, b: &Node| compare(sort, a, b);

        // Which processes are shown, in order, and (tree mode) every process's parent, for a hidden selection.
        if self.tree {
            let filter = filtering.then_some(&matches as &dyn Fn(&Proc) -> bool);
            let app = |p: &Proc| {
                self.apps
                    .get(icon_key(p))
                    .filter(|_| self.group_apps)
                    .map(String::as_str)
            };
            let t = tree::build(
                &self.procs,
                &app,
                &|name| self.group_open(name),
                &|p| self.is_open(p),
                filter,
                &cmp,
            );
            let list = t
                .rows
                .iter()
                .map(|r| Shown {
                    key: r.key,
                    group: r.group.clone(),
                    idx: r.idx,
                    depth: r.depth,
                    expander: match (r.has_kids, r.expanded) {
                        (false, _) => 0,
                        (true, false) => 1,
                        (true, true) => 2,
                    },
                    cpu: r.cpu,
                    mem_kb: r.mem_kb,
                    hidden_warn: r.hidden_warn,
                })
                .collect();
            // The count is of matching processes: with everything collapsed, the rows shown are only the roots.
            (list, t.parent, self.procs.iter().filter(|p| matches(p)).count())
        } else {
            let mut nodes: Vec<(usize, Node)> = self
                .procs
                .iter()
                .enumerate()
                .filter(|(_, p)| matches(p))
                .map(|(i, p)| {
                    let node = Node {
                        p,
                        name: &p.name,
                        cpu: p.cpu_pct,
                        mem_kb: p.mem_kb,
                    };
                    (i, node)
                })
                .collect();
            nodes.sort_by(|a, b| cmp(&a.1, &b.1));
            let list: Vec<Shown> = nodes
                .iter()
                .map(|(i, n)| Shown {
                    key: (n.p.pid, n.p.start),
                    group: None,
                    idx: *i,
                    depth: 0,
                    expander: 0,
                    cpu: n.cpu,
                    mem_kb: n.mem_kb,
                    hidden_warn: None,
                })
                .collect();
            let n = list.len();
            (list, vec![], n)
        }
    }

    /// The slowdown banner. Also remembers the processes it names, for a click on one.
    fn banner(&mut self, tr: &Tr) -> Banner {
        let alert = sys::pressure(
            &self.sys,
            &self.procs,
            &self.alerts,
            self.cpu_busy >= sys::SATURATED_TICKS,
        );
        let left = size(
            tr,
            self.sys.mem_total_kb.saturating_sub(self.sys.mem_used_kb) as f64 * 1024.0,
        );
        let (text, danger) = match &alert {
            None => (SharedString::new(), false),
            Some(a) => (
                match (a.kind, a.danger) {
                    (sys::Pressure::Memory, false) => tr.invoke_alert_memory_watch(left),
                    (sys::Pressure::Memory, true) => tr.invoke_alert_memory_danger(left),
                    (sys::Pressure::Io, _) => tr.invoke_alert_io(),
                    (sys::Pressure::Cpu, _) => tr.invoke_alert_cpu(),
                },
                a.danger,
            ),
        };
        let items: Vec<SharedString> = alert
            .iter()
            .flat_map(|a| {
                a.culprits.iter().enumerate().map(|(i, p)| {
                    let value = match a.kind {
                        // The job's whole tree, not the process alone: that is what ending it frees.
                        sys::Pressure::Cpu => tr.invoke_percent(format!("{:.0}", self.cpu_shown(a.cpu[i])).into()),
                        _ => size(tr, p.mem_kb as f64 * 1024.0),
                    };
                    match a.workers.get(i).map(Vec::len).filter(|&n| n > 0) {
                        Some(n) => tr.invoke_alert_group(p.name.as_str().into(), n.to_string().into(), value),
                        None => tr.invoke_alert_item(p.name.as_str().into(), value),
                    }
                })
            })
            .collect();
        let culprits: Vec<(u32, u64, String)> = alert
            .iter()
            .flat_map(|a| a.culprits.iter().map(|p| (p.pid, p.start, p.name.clone())))
            .collect();
        // The workers folded into a culprit are drawn amber with it: one job, one colour.
        let risky: HashSet<(u32, u64)> = culprits
            .iter()
            .map(|(pid, start, _)| (*pid, *start))
            .chain(
                alert
                    .iter()
                    .flat_map(|a| a.workers.iter().flatten().map(|p| (p.pid, p.start))),
            )
            .collect();
        self.alert = culprits;
        Banner {
            text,
            danger,
            items,
            risky,
        }
    }

    fn row(&self, tr: &Tr, s: &Shown, risky: &HashSet<(u32, u64)>) -> ProcRow {
        let p = &self.procs[s.idx];
        if let Some(name) = &s.group {
            // An application (or "Processes") has no PID, user or warning of its own: its totals are all
            // there is, and the first process lends the icon.
            let processes = name.is_empty();
            return ProcRow {
                icon: if processes {
                    Default::default()
                } else {
                    self.icons.get(icon_key(p)).cloned().unwrap_or_default()
                },
                depth: 0,
                expander: s.expander,
                name: if processes {
                    tr.invoke_group_processes()
                } else {
                    name.as_str().into()
                },
                pid: SharedString::new(),
                user: SharedString::new(),
                cpu: localized(tr, format!("{:.1}", self.cpu_shown(s.cpu))),
                memory: size(tr, s.mem_kb as f64 * 1024.0),
                // Only a strong warning inside the closed group, so the red flag is not lost behind it.
                warning: warning_text(tr, s.hidden_warn),
                strong: s.hidden_warn.is_some(),
                risky: false,
                group: true,
            };
        }
        // A collapsed row also shows a strong warning of its hidden children, unless its own is strong.
        let reason = if p.warn.is_some_and(Reason::is_strong) {
            p.warn
        } else {
            s.hidden_warn.or(p.warn)
        };
        ProcRow {
            icon: self.icons.get(icon_key(p)).cloned().unwrap_or_default(),
            depth: s.depth as i32,
            expander: s.expander,
            name: p.name.as_str().into(),
            pid: p.pid.to_string().into(),
            user: p.user.as_str().into(),
            cpu: localized(tr, format!("{:.1}", self.cpu_shown(s.cpu))),
            memory: size(tr, s.mem_kb as f64 * 1024.0),
            warning: warning_text(tr, reason),
            strong: reason.is_some_and(Reason::is_strong),
            risky: risky.contains(&(p.pid, p.start)),
            group: false,
        }
    }

    /// Takes the new row keys and returns the selected row, if the selection survives.
    fn keep_selection(&mut self, shown: Vec<(u32, u64)>, parent: &[Option<usize>]) -> Option<usize> {
        let walk = self.tree && !self.filtering();
        // The selection follows its process across re-sorts, and is dropped when the process is gone or filtered out.
        // Hidden inside a collapsed parent (not filtered out): the nearest parent that is shown takes it over.
        let followed = self
            .selected
            .as_ref()
            .and_then(|(pid, start, _)| tree::follow_selection(&shown, &self.procs, parent, (*pid, *start), walk));
        let mut pos = followed.as_ref().map(|f| f.row);
        if let Some(a) = followed.and_then(|f| f.moved_to) {
            let p = &self.procs[a];
            self.selected = Some((p.pid, p.start, p.name.clone()));
        }
        if self.selected.is_none() {
            pos = self.selected_group.and_then(|g| shown.iter().position(|k| *k == g));
        }
        self.shown = shown;
        if pos.is_none() {
            self.selected = None;
            self.selected_group = None;
        }
        pos
    }

    /// `page` is the tab shown: the table's and the graphs' strings are built only for their own tab.
    fn view(&mut self, tr: &Tr, page: i32) -> View {
        let (list, parent, matching) = self.list_rows();
        let banner = self.banner(tr);
        let rows = (page == 0).then(|| list.iter().map(|s| self.row(tr, s, &banner.risky)).collect());
        let pos = self.keep_selection(list.iter().map(|s| s.key).collect(), &parent);
        let selected_label = self
            .selected
            .as_ref()
            .map(|(pid, _, name)| tr.invoke_process_label(name.as_str().into(), *pid as i32))
            .unwrap_or_default();

        View {
            model: self.model.clone(),
            rows,
            selected_row: pos.map_or(-1, |i| i as i32),
            selected_label,
            selected_stopped: self.selected_stopped(),
            selected_kids: self.selected_kids(),
            count: tr.invoke_count(matching as i32),
            alert_text: banner.text,
            alert_danger: banner.danger,
            alert_items: banner.items,
            ready: self.hist.cpu.len() >= 2,
            graph_model: self.graphs.clone(),
            graphs: (page == 1).then(|| self.graph_cards(tr)),
        }
    }

    /// The Graphs page's cards: CPU (total line plus each core's load as text), Memory (and swap), Network, each GPU,
    /// then each disk.
    fn graph_cards(&self, tr: &Tr) -> Vec<GraphData> {
        let (h, s) = (&self.hist, &self.sys);
        let last = |q: &VecDeque<f64>| q.back().copied().unwrap_or(0.0);
        let pct_text = |v: f64| SharedString::from(format!("{v:.0}"));
        let list = |v: Vec<SharedString>| ModelRc::from(v.as_slice());
        let mut cards = vec![GraphData {
            title: tr.invoke_graph_cpu(),
            value: tr.invoke_percent(pct_text(last(&h.cpu))),
            extra: SharedString::new(),
            legend: list(vec![]),
            paths: list(vec![path(&h.cpu, 100.0)]),
            fill: area(&h.cpu, 100.0),
            cores: list(
                h.cores
                    .iter()
                    .enumerate()
                    .map(|(i, c)| tr.invoke_labelled((i + 1).to_string().into(), tr.invoke_percent(pct_text(last(c)))))
                    .collect(),
            ),
            loads: ModelRc::from(
                h.cores
                    .iter()
                    .map(|c| (last(c) / 100.0) as f32)
                    .collect::<Vec<_>>()
                    .as_slice(),
            ),
            top: tr.invoke_percent(pct_text(100.0)),
            ..Default::default()
        }];

        let mem = |used_kb: u64, total_kb: u64, series: &VecDeque<f64>| {
            tr.invoke_mem_summary(
                size(tr, used_kb as f64 * 1024.0),
                size(tr, total_kb as f64 * 1024.0),
                pct_text(last(series)),
            )
        };
        // No swap: no second line, line or legend.
        let has_swap = s.swap_total_kb > 0;
        cards.push(GraphData {
            title: tr.invoke_graph_memory(),
            value: mem(s.mem_used_kb, s.mem_total_kb, &h.mem),
            extra: if has_swap {
                tr.invoke_labelled(tr.invoke_graph_swap(), mem(s.swap_used_kb, s.swap_total_kb, &h.swap))
            } else {
                SharedString::new()
            },
            legend: list(if has_swap {
                vec![tr.invoke_graph_memory(), tr.invoke_graph_swap()]
            } else {
                vec![]
            }),
            paths: list(if has_swap {
                vec![path(&h.mem, 100.0), path(&h.swap, 100.0)]
            } else {
                vec![path(&h.mem, 100.0)]
            }),
            fill: area(&h.mem, 100.0),
            top: tr.invoke_percent(pct_text(100.0)),
            pie: pie(last(&h.mem)),
            extra_pie: if has_swap {
                pie(last(&h.swap))
            } else {
                SharedString::new()
            },
            ..Default::default()
        });

        let net_scale = peak(&h.rx, &h.tx);
        cards.push(GraphData {
            title: tr.invoke_graph_network(),
            value: tr.invoke_net_summary(rate(tr, last(&h.rx)), rate(tr, last(&h.tx))),
            extra: tr.invoke_graph_peak(rate(tr, net_scale)),
            legend: list(vec![tr.invoke_graph_download(), tr.invoke_graph_upload()]),
            paths: list(vec![path(&h.rx, net_scale), path(&h.tx, net_scale)]),
            fill: area(&h.rx, net_scale),
            top: rate(tr, net_scale),
            ..Default::default()
        });

        for (g, q) in s.gpus.iter().zip(&h.gpus) {
            // Encode, decode and memory are absent when the driver does not report them (AMD, Intel in part): drop their
            // lines and legend.
            let video = if g.video_both {
                tr.invoke_graph_video()
            } else {
                tr.invoke_graph_encode()
            };
            // The video figures have no place of their own on the card, so the legend carries them.
            let now = |name, v: &VecDeque<f64>| tr.invoke_labelled(name, tr.invoke_percent(pct_text(last(v))));
            let parts = [
                (tr.invoke_graph_processing(), true, &q[0]),
                (now(video, &q[1]), g.enc.is_some(), &q[1]),
                (now(tr.invoke_graph_decode(), &q[2]), g.dec.is_some(), &q[2]),
                (tr.invoke_graph_memory(), g.mem_total > 0, &q[3]),
            ];
            let shown: Vec<_> = parts.iter().filter(|p| p.1).collect();
            cards.push(GraphData {
                title: g.name.as_str().into(),
                value: tr.invoke_percent(pct_text(last(&q[0]))),
                extra: if g.mem_total > 0 {
                    tr.invoke_labelled(
                        tr.invoke_graph_memory(),
                        mem(g.mem_used / 1024, g.mem_total / 1024, &q[3]),
                    )
                } else {
                    SharedString::new()
                },
                legend: list(shown.iter().map(|p| p.0.clone()).collect()),
                paths: list(shown.iter().map(|p| path(p.2, 100.0)).collect()),
                fill: area(&q[0], 100.0),
                top: tr.invoke_percent(pct_text(100.0)),
                ..Default::default()
            });
        }

        for (name, rd, wr) in &h.disks {
            let scale = peak(rd, wr);
            cards.push(GraphData {
                title: tr.invoke_graph_disk(name.as_str().into()),
                value: tr.invoke_disk_summary(rate(tr, last(rd)), rate(tr, last(wr))),
                extra: tr.invoke_graph_peak(rate(tr, scale)),
                legend: list(vec![tr.invoke_graph_read(), tr.invoke_graph_write()]),
                paths: list(vec![path(rd, scale), path(wr, scale)]),
                fill: area(rd, scale),
                top: rate(tr, scale),
                ..Default::default()
            });
        }
        cards
    }
}

fn refresh(ui: &Main) {
    let v = APP.with_borrow_mut(|s| s.view(&ui.global::<Tr>(), ui.get_page()));
    if let Some(rows) = v.rows {
        v.model.set_vec(rows);
        // After the model: the table does not clamp its current row when the row count changes.
        ui.set_selected_row(v.selected_row);
    }
    if let Some(graphs) = v.graphs {
        if v.graph_model.row_count() == graphs.len() {
            for (i, g) in graphs.into_iter().enumerate() {
                v.graph_model.set_row_data(i, g);
            }
        } else {
            v.graph_model.set_vec(graphs);
        }
    }
    ui.set_selected_label(v.selected_label);
    ui.set_selected_stopped(v.selected_stopped);
    ui.set_selected_kids(v.selected_kids);
    ui.set_count_text(v.count);
    ui.set_alert_text(v.alert_text);
    ui.set_alert_danger(v.alert_danger);
    ui.set_alert_items(ModelRc::from(v.alert_items.as_slice()));
    ui.set_graphs_ready(v.ready);
}

fn on_sample(ui: &Main, sample: Sample) {
    APP.with_borrow_mut(|s| {
        s.hist.record(&sample.sys);
        s.cpu_busy = if sample.sys.cpu_pct >= sys::SATURATED_PCT {
            s.cpu_busy.saturating_add(1)
        } else {
            0
        };
        s.sys = sample.sys;
        s.procs = sample.procs;
        if !s.flipped.is_empty() {
            let live: HashSet<_> = s.procs.iter().map(|p| (p.pid, p.start)).collect();
            // Group rows have PID 0 and live as long as the app is on screen: nothing to expire.
            s.flipped.retain(|k| k.0 == 0 || live.contains(k));
        }
    });
    request_icons(ui);
    refresh(ui);
    update_properties(ui);
}

/// Sends the programs whose icon is not known yet to the resolver thread (started on the first call). The rows are
/// already on screen by then; `on_icons` redraws them when the answer comes back.
fn request_icons(ui: &Main) {
    // Fixtures never read the real system.
    if fixtures::mode().is_some() {
        return;
    }
    let sent = APP.with_borrow_mut(|s| {
        let State { procs, asked, .. } = &mut *s;
        // Programs that run from a new path every time (build scripts) would grow this set for as long as the app
        // runs. Forgetting it costs one cheap re-ask per running program; icons already found stay in `State.icons`.
        if asked.len() > ASKED_MAX {
            asked.clear();
        }
        let batch: Vec<icons::Request> = procs
            .iter()
            // Kernel threads (children of kthreadd) have no program.
            .filter(|p| p.pid != 2 && !(p.exe.is_none() && p.ppid == 2))
            .filter(|p| asked.insert(icon_key(p).to_string()))
            .map(|p| icons::Request {
                key: icon_key(p).to_string(),
                name: p.name.clone(),
                exe: p.exe.clone(),
                pid: p.pid,
            })
            .collect();
        if batch.is_empty() {
            return None;
        }
        let weak = ui.as_weak();
        let tx = s.icon_tx.get_or_insert_with(|| {
            icons::spawn(move |found| {
                let _ = weak.upgrade_in_event_loop(move |ui| on_icons(&ui, found));
            })
        });
        Some((tx.clone(), batch))
    });
    if let Some((tx, batch)) = sent {
        let _ = tx.send(batch);
    }
}

/// The resolver's answer: decode the files here (a `slint::Image` is not `Send`) and redraw once for the batch.
fn on_icons(ui: &Main, found: icons::Found) {
    APP.with_borrow_mut(|s| {
        for (key, path, app) in found {
            if let Some(img) = path.as_deref().and_then(icons::load) {
                s.icons.insert(key.clone(), img);
            }
            if let Some(app) = app {
                s.apps.insert(key, app);
            }
        }
    });
    refresh(ui);
}

/// Opens or closes the tree row at table row `row`.
fn toggle_expand(ui: &Main, row: i32) {
    APP.with_borrow_mut(|s| {
        if let Some(key) = usize::try_from(row).ok().and_then(|i| s.shown.get(i).copied())
            && !s.flipped.remove(&key)
        {
            s.flipped.insert(key);
        }
    });
    refresh(ui);
}

/// Expand all / Collapse all: the new default for every row, including programs that start later.
fn set_all_open(ui: &Main, open: bool) {
    APP.with_borrow_mut(|s| {
        s.open_by_default = open;
        s.apps_open_by_default = open;
        s.flipped.clear();
    });
    refresh(ui);
}

/// Remembers the process behind table row `row` (`-1` for none).
fn select(ui: &Main, row: i32) {
    let (label, stopped, kids) = APP.with_borrow_mut(|s| {
        let key = usize::try_from(row).ok().and_then(|i| s.shown.get(i).copied());
        s.selected = key.and_then(|(pid, start)| {
            s.procs
                .iter()
                .find(|p| (p.pid, p.start) == (pid, start))
                .map(|p| (pid, start, p.name.clone()))
        });
        s.selected_group = key.filter(|_| s.selected.is_none());
        (s.selected.clone(), s.selected_stopped(), s.selected_kids())
    });
    let label = label.map(|(pid, _, name)| ui.global::<Tr>().invoke_process_label(name.as_str().into(), pid as i32));
    ui.set_selected_label(label.unwrap_or_default());
    ui.set_selected_stopped(stopped);
    ui.set_selected_kids(kids);
}

/// What the menu and the confirmation can do to the selected process.
#[derive(Clone, Copy)]
enum Action {
    Signal(Signal),
    Nice(i32),
}

/// Whether the dialog (End, Kill) or the context menu (the rest) that asked for `action` named the `selected` process.
fn was_named(action: Action, confirm_label: &str, menu_label: &str, selected: &str) -> bool {
    let named = match action {
        Action::Signal(Signal::Term | Signal::Kill) => confirm_label,
        _ => menu_label,
    };
    named == selected
}

fn act_selected(ui: &Main, tx: &mpsc::Sender<Cmd>, action: Action) {
    // Fixtures use made-up PIDs; never signal anything for them.
    if fixtures::mode().is_some() {
        return;
    }
    let Some((pid, start, name)) = APP.with_borrow(|s| s.selected.clone()) else {
        // The process left the list while the dialog was open: say so instead of doing nothing.
        ui.set_status(ui.global::<Tr>().invoke_status_exited());
        return;
    };
    // End and Kill come from the Confirm dialog, the rest from the context menu. In tree mode the selection can move
    // to an ancestor while either is open (the process lost its parent and the new one is collapsed): never act on
    // something the dialog or the menu did not name.
    let current = ui.global::<Tr>().invoke_process_label(name.as_str().into(), pid as i32);
    if !was_named(action, &ui.get_confirm_label(), &ui.get_menu_label(), &current) {
        ui.set_status(ui.global::<Tr>().invoke_status_exited());
        return;
    }
    let with_children = ui.get_confirm_tree() && ui.get_confirm_kids() > 0;
    let (weak, tx) = (ui.as_weak(), tx.clone());
    // pkexec waits for the polkit dialog, so this must never run on the UI thread.
    thread::spawn(move || {
        let result = match action {
            // The confirmation's checkbox: the process and everything under it (only End and Kill show it).
            Action::Signal(sig @ (Signal::Term | Signal::Kill)) if with_children => sys::signal_tree(pid, start, sig),
            Action::Signal(sig) => sys::signal(pid, start, sig),
            Action::Nice(n) => sys::renice(pid, start, n),
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let tr = ui.global::<Tr>();
            let label = tr.invoke_process_label(name.as_str().into(), pid as i32);
            ui.set_status(match result {
                Ok(()) => match action {
                    Action::Signal(Signal::Term) => tr.invoke_status_ended(label),
                    Action::Signal(Signal::Kill) => tr.invoke_status_killed(label),
                    Action::Signal(Signal::Stop) => tr.invoke_status_suspended(label),
                    Action::Signal(Signal::Cont) => tr.invoke_status_resumed(label),
                    Action::Nice(n) => tr.invoke_status_priority(label, n.to_string().into()),
                },
                Err(KillError::Exited) => tr.invoke_status_exited(),
                Err(KillError::Cancelled) => tr.invoke_status_cancelled(),
                Err(KillError::Refused) => tr.invoke_status_refused(),
                Err(KillError::Partial) if matches!(action, Action::Nice(_)) => tr.invoke_status_priority_partial(),
                Err(KillError::Partial) => tr.invoke_status_partial(),
                Err(KillError::Failed(e)) => tr.invoke_status_failed(e.into()),
            });
        });
        let _ = tx.send(Cmd::Now);
    });
}

/// Whether a key's text should start filtering: anything but control characters and Slint's private-use key codes
/// (arrows, F-keys, Menu…, U+F700 to U+F8FF).
fn printable(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| !c.is_control() && !('\u{f700}'..='\u{f8ff}').contains(&c))
}

/// Appends typed `text` to the filter `field` picks and returns the whole filter, or `None` when the key is not used.
/// Shared by the Processes and Services tabs.
fn push_typed(text: &str, field: fn(&mut State) -> &mut String) -> Option<String> {
    if !printable(text) {
        return None;
    }
    APP.with_borrow_mut(|s| {
        let filter = field(s);
        // A space as the first character would only hide that the box has text (the filter is trimmed).
        if filter.is_empty() && text.trim().is_empty() {
            return None;
        }
        filter.push_str(text);
        Some(filter.clone())
    })
}

/// Typing while the table has focus goes into the filter box. Returns whether the key was used.
fn type_char(ui: &Main, text: &str) -> bool {
    // Only Processes and Services reach here (`Main.key-pressed` filters the other tabs out).
    if ui.get_page() == 2 {
        return svc::type_char(ui, text);
    }
    let Some(filter) = push_typed(text, |s| &mut s.filter) else {
        return false;
    };
    ui.set_filter(filter.as_str().into());
    // Byte offset: the box also takes UTF-8 text, so a character count would put the cursor in the wrong place.
    ui.invoke_focus_filter(filter.len() as i32);
    refresh(ui);
    true
}

/// At most `max` characters, with an ellipsis when cut: a command line can be kilobytes long.
fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn age(tr: &Tr, secs: u64) -> SharedString {
    let n = |v: u64| SharedString::from(v.to_string());
    match secs {
        0..60 => tr.invoke_age_s(n(secs)),
        60..3600 => tr.invoke_age_min(n(secs / 60), n(secs % 60)),
        3600..86400 => tr.invoke_age_h(n(secs / 3600), n(secs % 3600 / 60)),
        _ => tr.invoke_age_d(n(secs / 86400), n(secs % 86400 / 3600)),
    }
}

fn state_text(tr: &Tr, state: char) -> SharedString {
    match state {
        'R' => tr.invoke_state_running(),
        'S' | 'I' => tr.invoke_state_sleeping(),
        'D' => tr.invoke_state_disk(),
        'T' | 't' => tr.invoke_state_stopped(),
        'Z' => tr.invoke_state_zombie(),
        other => other.to_string().into(),
    }
}

/// A memory value from `/proc` status (kB), or "Unavailable" (kernel threads have none).
fn kb_text(tr: &Tr, kb: Option<u64>) -> SharedString {
    kb.map_or_else(|| tr.invoke_unavailable(), |k| size(tr, k as f64 * 1024.0))
}

fn prop_data(tr: &Tr, p: &Proc, d: &sys::Details) -> PropData {
    let text = |v: &Option<String>| {
        v.as_deref()
            .map_or_else(|| tr.invoke_unavailable(), |s| clip(s, 600).into())
    };
    PropData {
        name: p.name.as_str().into(),
        pid: p.pid.to_string().into(),
        ppid: d.ppid.to_string().into(),
        user: p.user.as_str().into(),
        state: state_text(tr, d.state),
        threads: d.threads.to_string().into(),
        priority: d.nice.to_string().into(),
        age: age(tr, d.age_secs),
        cpu: tr.invoke_percent(localized(
            tr,
            format!("{:.1}", APP.with_borrow(|s| s.cpu_shown(p.cpu_pct))),
        )),
        memory: size(tr, p.mem_kb as f64 * 1024.0),
        resident: kb_text(tr, d.resident_kb),
        shared: kb_text(tr, d.shared_kb),
        virtual_mem: kb_text(tr, d.virtual_kb),
        io: d.io.map_or_else(
            || tr.invoke_unavailable(),
            |(r, w)| tr.invoke_disk_summary(size(tr, r as f64), size(tr, w as f64)),
        ),
        warning: warning_text(tr, p.warn),
        warning_note: match p.warn {
            None => SharedString::new(),
            Some(Reason::Deleted) => tr.invoke_warning_deleted_note(),
            Some(Reason::TempDir) => tr.invoke_warning_temp_note(),
            Some(Reason::NameMismatch) => tr.invoke_warning_name_note(),
        },
        exe: text(&d.exe),
        cmdline: text(&d.cmdline),
        cwd: text(&d.cwd),
    }
}

/// Reads `/proc/<pid>` on its own thread: reading the command line of a process stuck on memory (a thrashing machine)
/// can block, and the window must not. One read per process at a time, so a stuck one does not pile up threads.
fn read_details(ui: &Main, p: Proc, opening: bool) {
    let key = (p.pid, p.start);
    if !APP.with_borrow_mut(|s| s.reading.insert(key)) {
        return;
    }
    let weak = ui.as_weak();
    thread::spawn(move || {
        let details = sys::details(p.pid, p.start);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            APP.with_borrow_mut(|s| s.reading.remove(&key));
            show_details(&ui, &p, details, opening);
        });
    });
}

fn show_details(ui: &Main, p: &Proc, details: Option<sys::Details>, opening: bool) {
    // Asked for another process since, or closed while a refresh was reading: the answer is stale.
    if APP.with_borrow(|s| s.props) != Some((p.pid, p.start)) || (!opening && !ui.get_properties_open()) {
        return;
    }
    // A late answer must not open over a dialog the user has moved on to.
    if opening && (ui.get_confirm_open() || ui.get_settings_open() || ui.get_about_open()) {
        return;
    }
    let tr = ui.global::<Tr>();
    match details {
        Some(d) => {
            ui.set_prop_data(prop_data(&tr, p, &d));
            ui.set_properties_open(true);
        }
        None if opening => ui.set_status(tr.invoke_status_exited()),
        None => show_exited(ui),
    }
}

fn show_exited(ui: &Main) {
    let mut data = ui.get_prop_data();
    data.state = ui.global::<Tr>().invoke_state_exited();
    ui.set_prop_data(data);
}

/// Opens the Properties of the selected process, as soon as they are read.
fn open_properties(ui: &Main) {
    let selected = APP.with_borrow(|s| {
        let (pid, start, _) = s.selected.as_ref()?;
        s.procs.iter().find(|p| (p.pid, p.start) == (*pid, *start)).cloned()
    });
    let Some(p) = selected else {
        return;
    };
    APP.with_borrow_mut(|s| s.props = Some((p.pid, p.start)));
    if fixtures::mode().is_some() {
        show_details(ui, &p, Some(fixtures::details()), true);
    } else {
        read_details(ui, p, true);
    }
}

/// Keeps an open Properties dialog current: CPU, running time, state, threads, memory and disk change every tick.
/// It follows the process it was opened for, not the table selection, and says "Exited" once that process is gone.
fn update_properties(ui: &Main) {
    // Fixtures use made-up PIDs and a fixed dialog.
    if !ui.get_properties_open() || fixtures::mode().is_some() {
        return;
    }
    let Some((pid, start)) = APP.with_borrow(|s| s.props) else {
        return;
    };
    let proc = APP.with_borrow(|s| s.procs.iter().find(|p| (p.pid, p.start) == (pid, start)).cloned());
    match proc {
        Some(p) => read_details(ui, p, false),
        None => show_exited(ui),
    }
}

fn spawn_sampler(weak: slint::Weak<Main>, rx: mpsc::Receiver<Cmd>, secs: u32) {
    thread::spawn(move || {
        let mut sampler = Sampler::new();
        let mut interval = Duration::from_secs(secs.into());
        // `Sampler::new` took a priming reading; a short wait makes the first CPU % real instead of zero.
        let settle = Duration::from_millis(300);
        thread::sleep(settle);
        loop {
            let sample = sampler.sample();
            if weak.upgrade_in_event_loop(move |ui| on_sample(&ui, sample)).is_err() {
                return;
            }
            match rx.recv_timeout(interval) {
                Ok(first) => {
                    // Counters are in 10 ms ticks: a sample right after the last one would be mostly noise.
                    thread::sleep(settle);
                    // Everything waiting is answered by one sample (a burst of kills must not add a point each).
                    for cmd in std::iter::once(first).chain(rx.try_iter()) {
                        if let Cmd::Interval(s) = cmd {
                            interval = Duration::from_secs(s.into());
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

/// One tab's listing on its own thread, so a stuck `systemctl` or network share never stops the process sampling.
/// `read(opened)` runs only while the tab is shown (`opened`: it just was), one at a time; `apply` gets the result
/// on the UI thread.
fn spawn_lister<T: Send + 'static>(
    weak: slint::Weak<Main>,
    rx: mpsc::Receiver<Poll>,
    secs: u32,
    mut read: impl FnMut(bool) -> T + Send + 'static,
    apply: fn(&Main, T),
) {
    thread::spawn(move || {
        let mut interval = Duration::from_secs(secs.into());
        let (mut shown, mut opened) = (false, false);
        loop {
            // Hidden: sleep until told otherwise.
            let first = if shown {
                match rx.recv_timeout(interval) {
                    Ok(cmd) => Some(cmd),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => return,
                }
            };
            // Drained first: tabs flipped while a slow listing ran must not queue one listing each.
            for cmd in first.into_iter().chain(rx.try_iter()) {
                match cmd {
                    Poll::Shown(on) => {
                        opened |= on && !shown;
                        shown = on;
                    }
                    Poll::Interval(s) => interval = Duration::from_secs(s.into()),
                    Poll::Now => {}
                }
            }
            if !shown {
                continue;
            }
            let data = read(std::mem::take(&mut opened));
            if weak.upgrade_in_event_loop(move |ui| apply(&ui, data)).is_err() {
                return;
            }
        }
    });
}

fn spawn_services(weak: slint::Weak<Main>, rx: mpsc::Receiver<Poll>, secs: u32) {
    // The unit-file states take 0.7 s: read when the tab opens, not every time.
    let mut files = HashMap::new();
    let read = move |opened| {
        // An empty map means that read timed out: try again instead of keeping a blank Startup column.
        if opened || files.is_empty() {
            let fresh = services::unit_files();
            if !fresh.is_empty() {
                files = fresh;
            }
        }
        services::read(&files)
    };
    spawn_lister(weak, rx, secs, read, |ui, listing| {
        // `None` (systemctl gave nothing): the tab keeps its last list.
        if let Some(listing) = listing {
            let list = APP.with_borrow(|s| listing.services(&s.procs));
            svc::on_services(ui, list);
        }
        // Answered, even with nothing: no more "Collecting…".
        ui.set_services_ready(true);
    });
}

fn spawn_mounts(weak: slint::Weak<Main>, rx: mpsc::Receiver<Poll>, secs: u32) {
    spawn_lister(
        weak,
        rx,
        secs,
        |_| mounts::list(),
        |ui, list| match list {
            Some(list) => on_mounts(ui, list),
            // Keep the last list; with none yet, say "not found" instead of "Collecting…" for good.
            None => ui.set_file_systems_ready(true),
        },
    );
}

fn main() {
    if std::env::args().skip(1).any(|a| a == "-V" || a == "--version") {
        return println!("fastprocman {}", env!("CARGO_PKG_VERSION"));
    }
    // Fixtures (scripts/ui-snapshot.sh) never touch a real running instance.
    let fixture_run = fixtures::mode().is_some();
    // One window: a copy is already open, so it comes to the front and this one leaves before setting anything up.
    // Before `host::run`, so a second Flatpak start does not spawn another host copy.
    if !fixture_run && instance::send("show") {
        return;
    }
    // In a Flatpak this relaunches the app on the host, where /proc shows every process. It has to come before
    // any Slint object exists, and falls back to the sandbox when the host cannot be reached.
    let host_failed = match host::run() {
        host::Outcome::Exited(code) => std::process::exit(code),
        host::Outcome::Failed => true,
        host::Outcome::NotNeeded => false,
    };
    // Forced so the 100 MB GL renderer is never pulled in by accident.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .expect("cannot start the Slint software renderer");
    // Before the window exists. Wayland's app id and X11's WM_CLASS; only the panel's matching is lost on error.
    let _ = slint::set_xdg_app_id(host::app_id());

    let settings = Rc::new(RefCell::new(Settings::load()));
    let ui = Main::new().unwrap();
    // Take the socket now that the window exists; a later start sends "show" and this window is raised.
    if !fixture_run {
        let weak = ui.as_weak();
        let raise = move |_command: String| {
            let _ = weak.upgrade_in_event_loop(|ui| instance::raise(ui.window()));
        };
        if instance::claim("show", raise) {
            return;
        }
    }
    apply_language(&settings.borrow());
    ui.set_language_index(
        LANGUAGES
            .iter()
            .position(|l| *l == settings.borrow().language)
            .unwrap_or(0) as i32,
    );
    ui.set_color_scheme_index(theme_index(&settings.borrow().theme));
    ui.set_rows(ModelRc::from(APP.with_borrow(|s| s.model.clone())));
    ui.set_graphs(ModelRc::from(APP.with_borrow(|s| s.graphs.clone())));
    ui.set_interval_index(
        INTERVALS
            .iter()
            .position(|&i| i == settings.borrow().interval_secs)
            .unwrap_or(0) as i32,
    );
    let cpu_whole = settings.borrow().cpu_whole_machine;
    let tree = settings.borrow().tree;
    let group_apps = settings.borrow().group_apps;
    let alerts = settings.borrow().alerts;
    APP.with_borrow_mut(|s| {
        s.alerts = alerts;
        s.cpu_whole = cpu_whole;
        s.tree = tree;
        s.group_apps = group_apps;
    });
    ui.set_limits(limits_to_ui(&alerts));
    ui.set_cpu_whole_machine(cpu_whole);
    ui.set_group_apps(group_apps);
    ui.set_tree(tree);
    if host_failed {
        ui.set_sandboxed(true);
    }

    let (tx, rx) = mpsc::channel::<Cmd>();
    let weak = ui.as_weak();
    let (svc_tx, svc_rx) = mpsc::channel::<Poll>();
    let (fs_tx, fs_rx) = mpsc::channel::<Poll>();
    svc::connect(&ui, &tx, &svc_tx);
    ui.on_row_selected({
        let weak = weak.clone();
        move |row| weak.upgrade().iter().for_each(|ui| select(ui, row))
    });
    // Show the process a slowdown-banner button names: back to the Processes tab with nothing hiding it, selected and
    // scrolled to. Ending it is still Delete, which asks first.
    ui.on_alert_clicked({
        let weak = weak.clone();
        move |i| {
            let Some(ui) = weak.upgrade() else { return };
            APP.with_borrow_mut(|s| {
                s.filter.clear();
                s.strong_only = false;
                // Tree mode: the culprit may sit in a closed app group or collapsed parent, where no row can be
                // selected. Open everything, like "Expand all".
                s.open_by_default = true;
                s.apps_open_by_default = true;
                s.flipped.clear();
                s.selected = usize::try_from(i).ok().and_then(|i| s.alert.get(i).cloned());
            });
            ui.set_filter(SharedString::new());
            ui.set_suspicious_only(false);
            ui.set_page(0);
            refresh(&ui);
            ui.invoke_reveal(ui.get_selected_row());
        }
    });
    ui.set_file_systems(ModelRc::from(APP.with_borrow(|s| s.mounts.clone())));
    ui.on_file_systems_shown({
        let fs_tx = fs_tx.clone();
        move |shown| _ = fs_tx.send(Poll::Shown(shown))
    });
    ui.on_page_changed({
        let weak = weak.clone();
        move || weak.upgrade().iter().for_each(refresh)
    });
    ui.on_filter_changed({
        let weak = weak.clone();
        move |text| {
            APP.with_borrow_mut(|s| s.filter = text.to_string());
            weak.upgrade().iter().for_each(refresh);
        }
    });
    ui.on_suspicious_toggled({
        let weak = weak.clone();
        move |on| {
            APP.with_borrow_mut(|s| s.strong_only = on);
            weak.upgrade().iter().for_each(refresh);
        }
    });
    ui.on_tree_toggled({
        let (weak, settings) = (weak.clone(), settings.clone());
        move |on| {
            settings.borrow_mut().tree = on;
            settings.borrow().save();
            APP.with_borrow_mut(|s| s.tree = on);
            weak.upgrade().iter().for_each(refresh);
        }
    });
    ui.on_toggle_expand({
        let weak = weak.clone();
        move |row| weak.upgrade().iter().for_each(|ui| toggle_expand(ui, row))
    });
    ui.on_expand_all({
        let weak = weak.clone();
        move || weak.upgrade().iter().for_each(|ui| set_all_open(ui, true))
    });
    ui.on_collapse_all({
        let weak = weak.clone();
        move || weak.upgrade().iter().for_each(|ui| set_all_open(ui, false))
    });
    // The table reports the column only; sorting is ours so it can use the numbers, not the formatted text.
    ui.on_sort_ascending({
        let weak = weak.clone();
        move |col| {
            APP.with_borrow_mut(|s| s.sort = (col as usize, true));
            weak.upgrade().iter().for_each(refresh);
        }
    });
    ui.on_sort_descending({
        let weak = weak.clone();
        move |col| {
            APP.with_borrow_mut(|s| s.sort = (col as usize, false));
            weak.upgrade().iter().for_each(refresh);
        }
    });
    // End and kill arrive here only after the confirmation dialog.
    let on_action = |action: fn() -> Action| {
        let (weak, tx) = (weak.clone(), tx.clone());
        move || weak.upgrade().iter().for_each(|ui| act_selected(ui, &tx, action()))
    };
    ui.on_end(on_action(|| Action::Signal(Signal::Term)));
    ui.on_kill(on_action(|| Action::Signal(Signal::Kill)));
    ui.on_suspend(on_action(|| Action::Signal(Signal::Stop)));
    ui.on_resume(on_action(|| Action::Signal(Signal::Cont)));
    ui.on_renice({
        let (weak, tx) = (weak.clone(), tx.clone());
        move |nice| {
            weak.upgrade()
                .iter()
                .for_each(|ui| act_selected(ui, &tx, Action::Nice(nice)))
        }
    });
    ui.on_properties({
        let weak = weak.clone();
        move || weak.upgrade().iter().for_each(open_properties)
    });
    ui.on_type_char({
        let weak = weak.clone();
        move |text| weak.upgrade().is_some_and(|ui| type_char(&ui, &text))
    });
    ui.on_interval_changed({
        let (settings, tx) = (settings.clone(), tx.clone());
        move |index| {
            let Some(&secs) = usize::try_from(index).ok().and_then(|i| INTERVALS.get(i)) else {
                return;
            };
            settings.borrow_mut().interval_secs = secs;
            settings.borrow().save();
            let _ = tx.send(Cmd::Interval(secs));
            let _ = svc_tx.send(Poll::Interval(secs));
            let _ = fs_tx.send(Poll::Interval(secs));
        }
    });
    ui.on_group_apps_changed({
        let (weak, settings) = (weak.clone(), settings.clone());
        move |on| {
            settings.borrow_mut().group_apps = on;
            settings.borrow().save();
            APP.with_borrow_mut(|s| s.group_apps = on);
            weak.upgrade().iter().for_each(refresh);
        }
    });
    ui.on_language_changed({
        let (weak, settings) = (weak.clone(), settings.clone());
        move |i| {
            let Some(code) = usize::try_from(i).ok().and_then(|i| LANGUAGES.get(i)) else {
                return;
            };
            settings.borrow_mut().language = code.to_string();
            settings.borrow().save();
            apply_language(&settings.borrow());
            // The rows, charts and counts hold text built in Rust: build it again in the new language.
            weak.upgrade().iter().for_each(|ui| {
                refresh(ui);
                svc::refresh(ui);
                update_properties(ui);
            });
        }
    });
    // Saved as soon as it changes, like the other options. The window already shows the new mode (`color-scheme-index`).
    ui.on_theme_changed({
        let settings = settings.clone();
        move |i| {
            let Some(theme) = usize::try_from(i).ok().and_then(|i| THEMES.get(i)) else {
                return;
            };
            settings.borrow_mut().theme = theme.to_string();
            settings.borrow().save();
        }
    });
    // Typed values are clamped here, and the clamped numbers go back to the spin boxes. Next tick uses them.
    ui.on_limits_changed({
        let (weak, settings) = (weak.clone(), settings.clone());
        move |l| set_alerts(&weak, &settings, limits_from_ui(&l))
    });
    ui.on_limits_reset({
        let (weak, settings) = (weak.clone(), settings.clone());
        move || set_alerts(&weak, &settings, Alerts::default())
    });
    ui.on_cpu_scope_changed({
        let (weak, settings) = (weak.clone(), settings.clone());
        move |whole| {
            settings.borrow_mut().cpu_whole_machine = whole;
            settings.borrow().save();
            APP.with_borrow_mut(|s| s.cpu_whole = whole);
            // Show it now, not at the next tick.
            weak.upgrade().iter().for_each(|ui| {
                refresh(ui);
                update_properties(ui);
            });
        }
    });
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.on_open_website(|| {
        // Waiting in a thread reaps the child; a dropped `Child` would stay a zombie until exit.
        std::thread::spawn(|| {
            if let Err(e) = std::process::Command::new("xdg-open")
                .arg(env!("CARGO_PKG_REPOSITORY"))
                .status()
            {
                eprintln!("cannot open the website: {e}");
            }
        });
    });

    // With fixtures (scripts/ui-snapshot.sh) nothing is sampled, so the real system is never read or changed.
    match fixtures::mode() {
        Some(mode) => fixtures::apply(&ui, mode),
        None => {
            let secs = settings.borrow().interval_secs;
            spawn_sampler(ui.as_weak(), rx, secs);
            spawn_services(ui.as_weak(), svc_rx, secs);
            spawn_mounts(ui.as_weak(), fs_rx, secs);
        }
    }
    let s = settings.borrow();
    instance::place(ui.window(), (s.width, s.height), s.x.zip(s.y), s.maximized);
    drop(s);
    // Remember the size for the next start. Not with fixtures (snapshots must not change the owner's settings), and
    // not while fullscreen, where the size is the screen's, not the user's choice.
    if fixtures::mode().is_none() {
        let (weak, settings) = (ui.as_weak(), settings.clone());
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade() {
                let w = ui.window();
                if !w.is_fullscreen() {
                    let mut s = settings.borrow_mut();
                    s.maximized = w.is_maximized();
                    if let Some((w, h, x, y)) = instance::normal_geometry(w) {
                        (s.width, s.height, s.x, s.y) = (w, h, Some(x), Some(y));
                    }
                    s.save();
                }
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    // After the size: one of the screenshot pages asks for its own.
    fixtures::open_page(&ui);
    // Ask the window manager to activate the window, so typing works without a click first.
    ui.show().unwrap();
    instance::activate_when_mapped(&ui);
    slint::run_event_loop().unwrap();
}

/// What the Preferences language box offers, in its order: `""` follows the system, then the bundled languages.
const LANGUAGES: [&str; 3] = ["", "en", "pt_BR"];

/// `settings.theme` for each entry of the Appearance box: system, light, dark.
const THEMES: [&str; 3] = ["", "light", "dark"];

/// The Appearance box index of a `settings.theme` value; anything unknown follows the system.
fn theme_index(theme: &str) -> i32 {
    THEMES.iter().position(|t| *t == theme).unwrap_or(0) as i32
}

fn limits_to_ui(a: &Alerts) -> AlertLimits {
    AlertLimits {
        mem_watch: a.mem_watch_pct as i32,
        mem_danger: a.mem_danger_pct as i32,
        psi_mem: a.psi_mem as i32,
        psi_io: a.psi_io as i32,
        psi_cpu: a.psi_cpu as i32,
        cpu_culprit: a.cpu_culprit_min as i32,
    }
}

/// A spin box can never go below its minimum, but a typed value is still checked by `Alerts::normalize` (which `u32`
/// of a negative number would defeat: `max(0)` first).
fn limits_from_ui(l: &AlertLimits) -> Alerts {
    let n = |v: i32| v.max(0) as u32;
    Alerts {
        mem_watch_pct: n(l.mem_watch),
        mem_danger_pct: n(l.mem_danger),
        psi_mem: n(l.psi_mem),
        psi_io: n(l.psi_io),
        psi_cpu: n(l.psi_cpu),
        cpu_culprit_min: n(l.cpu_culprit),
    }
}

/// Normalizes, saves and applies new slowdown limits, then shows the clamped numbers back in the spin boxes.
fn set_alerts(weak: &slint::Weak<Main>, settings: &RefCell<Settings>, mut a: Alerts) {
    a.normalize();
    settings.borrow_mut().alerts = a;
    settings.borrow().save();
    APP.with_borrow_mut(|s| s.alerts = a);
    if let Some(ui) = weak.upgrade() {
        ui.set_limits(limits_to_ui(&a));
    }
}

/// Selects the language now. A locale with no translation (`de_DE`, or `en_US`) falls back to English explicitly:
/// Slint keeps the previous language on an error, which would leave Portuguese on screen after choosing System.
fn apply_language(settings: &Settings) {
    // The first one with a translation. English is the source text, so nothing listed after it counts.
    let found = languages(settings)
        .iter()
        .take_while(|l| !l.starts_with("en"))
        .any(|l| slint::select_bundled_translation(l).is_ok());
    if !found {
        let _ = slint::select_bundled_translation("en");
    }
}

/// `settings.language`, or the system's, in order of preference.
fn languages(settings: &Settings) -> Vec<String> {
    if !settings.language.is_empty() {
        return vec![settings.language.clone()];
    }
    system_languages(|v| std::env::var(v).ok())
}

/// gettext's order: the locale is `LC_ALL`, `LC_MESSAGES` or `LANG`, and the `LANGUAGE` list overrides it unless it is
/// `C`. The encoding (`.UTF-8`) is cut.
fn system_languages(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"].iter().find_map(|v| set(v));
    // No locale at all is `C` too.
    let c = locale
        .as_deref()
        .is_none_or(|l| l == "C" || l == "POSIX" || l.starts_with("C."));
    let chosen = set("LANGUAGE").filter(|_| !c).or(locale).unwrap_or_default();
    chosen
        .split(':')
        .filter_map(|l| l.split('.').next())
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpreters_do_not_share_an_icon_key() {
        let proc = |name: &str, exe: &str| Proc {
            pid: 1,
            start: 0,
            name: name.into(),
            user: String::new(),
            cpu_pct: 0.0,
            mem_kb: 0,
            warn: None,
            state: 'S',
            ppid: 1,
            exe: Some(exe.into()),
            pgrp: 0,
            sid: 0,
            tty: false,
        };
        let python = "/usr/bin/python3.12";
        assert_ne!(
            icon_key(&proc("mintreport", python)),
            icon_key(&proc("mintreport-tray", python))
        );
        assert_eq!(icon_key(&proc("Web Content", "/usr/lib/ff")), "/usr/lib/ff");
    }

    #[test]
    fn a_selection_whose_row_went_away_is_dropped() {
        APP.with_borrow_mut(|s| {
            s.procs = vec![Proc {
                pid: 7,
                start: 1,
                name: "x".into(),
                user: String::new(),
                cpu_pct: 0.0,
                mem_kb: 0,
                warn: None,
                state: 'S',
                ppid: 1,
                exe: None,
                pgrp: 0,
                sid: 0,
                tty: false,
            }];
            s.selected = Some((7, 1, "x".into()));
            assert_eq!(s.keep_selection(vec![(7, 1)], &[None]), Some(0));
            assert!(s.selected.is_some());
            // Filtered out or gone: nothing is left for Delete to act on.
            assert_eq!(s.keep_selection(vec![], &[None]), None);
            assert!(s.selected.is_none());
            // A group row has no process, and is remembered by its key.
            let group = tree::group_key("App");
            s.selected_group = Some(group);
            assert_eq!(s.keep_selection(vec![(7, 1), group], &[None]), Some(1));
            assert!(s.selected.is_none());
            assert_eq!(s.keep_selection(vec![(7, 1)], &[None]), None);
            assert!(s.selected_group.is_none());
        });
    }

    #[test]
    fn disk_history_follows_the_name_when_a_disk_goes() {
        let disk = |name: &str, read| sys::DiskStats {
            name: name.into(),
            read,
            write: 0.0,
        };
        let sys = |disks| SysStats {
            disks,
            ..SysStats::default()
        };
        let mut h = Hist::default();
        h.record(&sys(vec![disk("sda", 1.0), disk("sdb", 2.0)]));
        h.record(&sys(vec![disk("sdb", 3.0)]));
        assert_eq!(h.disks.len(), 1);
        assert_eq!(h.disks[0].0, "sdb");
        assert_eq!(h.disks[0].1, [2.0, 3.0]);
    }

    #[test]
    fn language_wins_over_the_locale_except_in_c() {
        let lang = |vars: &[(&str, &str)]| {
            system_languages(|n| vars.iter().find(|v| v.0 == n).map(|v| v.1.to_string())).join(" ")
        };
        assert_eq!(
            lang(&[("LC_MESSAGES", "en_US.UTF-8"), ("LANGUAGE", "pt_BR:en")]),
            "pt_BR en"
        );
        // The whole list, so a language without a translation does not hide the next one.
        assert_eq!(lang(&[("LANG", "de_DE.UTF-8"), ("LANGUAGE", "de::pt_BR")]), "de pt_BR");
        assert_eq!(lang(&[("LC_ALL", "C.UTF-8"), ("LANGUAGE", "pt_BR")]), "C");
        assert_eq!(lang(&[("LANG", "pt_BR.UTF-8"), ("LANGUAGE", "")]), "pt_BR");
        assert_eq!(lang(&[]), "");
        assert_eq!(lang(&[("LANGUAGE", "pt_BR")]), "");
    }

    #[test]
    fn pie_slices() {
        assert_eq!(pie(0.0).as_str(), "");
        assert_eq!(pie(100.0).matches('A').count(), 2);
        assert!(pie(25.0).contains("A 1 1 0 0 1 2.000 1.000"));
        assert!(pie(75.0).contains("A 1 1 0 1 1 0.000 1.000"));
        assert_eq!(pie(-5.0).as_str(), "");
        assert_eq!(pie(250.0).matches('A').count(), 2);
    }

    #[test]
    fn area_closes_the_line_along_the_bottom_edge() {
        assert_eq!(area(&VecDeque::new(), 100.0).as_str(), "");
        // Part-filled history: the line starts at x = HIST - 2, the area must close back to that same x (no slant).
        let q: VecDeque<f64> = [0.0, 100.0].into();
        let a = area(&q, 100.0);
        assert!(a.starts_with("M 58.0 100.0 "), "{a}");
        assert!(a.ends_with("L 59 100 L 58 100 Z"), "{a}");
    }

    #[test]
    fn themes_and_their_indexes_agree() {
        for (i, t) in THEMES.iter().enumerate() {
            assert_eq!(theme_index(t), i as i32);
        }
        assert_eq!(theme_index("bogus"), 0);
    }

    #[test]
    fn name_sort_uses_the_label_shown_on_a_group_row() {
        let proc = |pid, name: &str| Proc {
            pid,
            start: 0,
            name: name.into(),
            user: String::new(),
            cpu_pct: 0.0,
            mem_kb: 0,
            warn: None,
            state: 'S',
            ppid: 1,
            exe: None,
            pgrp: 0,
            sid: 0,
            tty: false,
        };
        // A group labelled "Alpha" is led by Xorg: it must sort before "bash" by its label, not after it as "xorg".
        let (xorg, bash) = (proc(1, "Xorg"), proc(2, "bash"));
        let group = Node {
            p: &xorg,
            name: "Alpha",
            cpu: 0.0,
            mem_kb: 0,
        };
        let plain = Node {
            p: &bash,
            name: "bash",
            cpu: 0.0,
            mem_kb: 0,
        };
        assert_eq!(compare((0, true), &group, &plain), Ordering::Less);
        assert_eq!(compare((0, false), &group, &plain), Ordering::Greater);
    }

    #[test]
    fn an_action_only_hits_the_process_it_named() {
        let (shown, moved) = ("firefox (10)", "systemd (1000)");
        for sig in [Signal::Term, Signal::Kill] {
            assert!(was_named(Action::Signal(sig), shown, moved, shown));
            // The selection moved while the dialog was open; a stale menu label must not let it through.
            assert!(!was_named(Action::Signal(sig), shown, moved, moved));
        }
        for action in [
            Action::Signal(Signal::Stop),
            Action::Signal(Signal::Cont),
            Action::Nice(5),
        ] {
            assert!(was_named(action, moved, shown, shown));
            assert!(!was_named(action, moved, shown, moved));
        }
    }

    /// A new `@tr` string with no entry in `dev/gen_po.py` would silently show in English.
    #[test]
    fn every_ui_string_has_a_translation() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let po = std::fs::read_to_string(dir.join("translations/pt_BR/LC_MESSAGES/fastprocman.po")).unwrap();
        let mut found = 0;
        for file in std::fs::read_dir(dir.join("ui")).unwrap().flatten() {
            let mut context = String::new();
            for line in std::fs::read_to_string(file.path()).unwrap_or_default().lines() {
                // Slint's gettext context is the component (or global) the string sits in.
                let decl = line.strip_prefix("export ").unwrap_or(line);
                if let Some(rest) = decl.strip_prefix("component ").or_else(|| decl.strip_prefix("global ")) {
                    context = rest.split([' ', '{']).next().unwrap().to_string();
                }
                for part in line.split("@tr(\"").skip(1) {
                    let end = part.match_indices('"').find(|(i, _)| !part[..*i].ends_with('\\'));
                    let id = &part[..end.unwrap().0];
                    let entry = format!("msgctxt \"{context}\"\nmsgid \"{id}\"\n");
                    assert!(po.contains(&entry), "no translation for {context}: {id}");
                    found += 1;
                }
            }
        }
        assert!(found > 100, "the scan stopped finding strings: {found}");
    }

    #[test]
    fn only_printable_text_starts_a_filter() {
        assert!(printable("a") && printable("Z") && printable("é") && printable(" ") && printable("7"));
        // Delete, Backspace, Escape, Tab, Return.
        for key in ["\u{7f}", "\u{8}", "\u{1b}", "\t", "\n", ""] {
            assert!(!printable(key), "{key:?}");
        }
        // Slint's codes for the arrows, F-keys and Menu.
        for key in ["\u{f700}", "\u{f701}", "\u{f704}", "\u{f735}"] {
            assert!(!printable(key), "{key:?}");
        }
    }

    #[test]
    fn sizes_step_up_before_the_number_would_print_as_1024() {
        let s = |b: f64| scale(b);
        assert_eq!(s(0.0), (0, "0".into()));
        assert_eq!(s(1023.0), (0, "1023".into()));
        assert_eq!(s(1024.0), (1, "1".into()));
        // 1023.54 KB would print as "1024 KB".
        assert_eq!(s(1_048_100.0), (2, "1.0".into()), "not 1024 KB");
        assert_eq!(s(1_048_576.0), (2, "1.0".into()));
        // 1023.96 MB would print as "1024.0 MB".
        assert_eq!(s(1_073_700_000.0), (3, "1.00".into()), "not 1024.0 MB");
        assert_eq!(s(1_073_741_824.0), (3, "1.00".into()));
        assert_eq!(s(4_000_000_000_000.0), (4, "3.64".into()));
        // Just below the step: still the smaller unit.
        assert_eq!(s(1_048_000.0), (1, "1023".into()));
        assert_eq!(s(1_072_000_000.0), (2, "1022.3".into()));
    }

    #[test]
    fn clip_cuts_on_a_character_boundary() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("abcd", 3), "abc…");
        assert_eq!(clip("ééé", 2), "éé…");
    }
}
