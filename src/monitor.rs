//! Recovery, enforcement and observability. `reconcile` makes the database, the directories
//! and the running systemd units agree again after any crash or reboot; `tick` enforces disk
//! limits and the host reserve and records resource use; `daemon` runs both plus the merge
//! queue forever. Workspaces do not depend on the daemon to keep running.
use crate::store::Forge;
use crate::util::*;
use crate::ws::Ws;
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;

#[derive(Debug, Default, Serialize)]
pub struct WsStats {
    pub memory_bytes: u64,
    pub memory_peak_bytes: u64,
    pub swap_bytes: u64,
    pub cpu_usec: u64,
    pub pids: u64,
    pub oom_kills: u64,
}

/// How long a workspace has been doing next to nothing.
struct Quiet {
    cpu: u64,
    at: std::time::Instant,
    since: std::time::Instant,
    asleep: bool,
}

/// What the enforcement loop remembers between passes.
#[derive(Default)]
pub struct TickState {
    quiet: std::collections::HashMap<String, Quiet>,
    oom: HashMap<String, u64>,
    measured: HashMap<String, i64>,
    was_low: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub fixed: Vec<String>,
}

/// Bytes a cgroup holds that are not a droppable copy of files.
pub fn memory_of(cg: &std::path::Path) -> u64 {
    let stat = cg.join("memory.stat");
    read_kv(&stat, "anon") + read_kv(&stat, "shmem")
}

fn read_u64(p: &std::path::Path) -> u64 {
    fs::read_to_string(p).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}

fn read_kv(p: &std::path::Path, key: &str) -> u64 {
    fs::read_to_string(p).ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix(key).and_then(|r| r.trim().parse().ok()))).unwrap_or(0)
}

impl Forge {
    pub fn ws_stats(&self, id: &str) -> WsStats {
        let cg = self.cgroup(&self.ws_unit(id));
        WsStats {
            memory_bytes: read_u64(&cg.join("memory.current")),
            memory_peak_bytes: read_u64(&cg.join("memory.peak")),
            swap_bytes: read_u64(&cg.join("memory.swap.current")),
            cpu_usec: read_kv(&cg.join("cpu.stat"), "usage_usec "),
            pids: read_u64(&cg.join("pids.current")),
            oom_kills: read_kv(&cg.join("memory.events"), "oom_kill "),
        }
    }

    /// Bring recorded state and reality back in line. Safe to run at any time, concurrently
    /// with normal operations: it only touches a workspace whose lock it can take immediately.
    pub fn reconcile(&mut self) -> Result<Report> {
        let mut rep = Report::default();
        let all = self.ws_list()?;
        let known: HashSet<String> = all.iter().map(|w| w.id.clone()).collect();
        for w in &all {
            let Some(_l) = Flock::try_exclusive(&self.root.join("sched").join(format!("ws-{}.lock", w.id)))? else { continue };
            let w = match self.ws(&w.id) {
                Ok(w) => w,
                Err(_) => continue,
            };
            let unit = self.ws_unit(&w.id);
            let active = self.unit_active(&unit);
            match w.state.as_str() {
                "creating" | "destroying" => {
                    self.ws_destroy_locked(&w.id)?;
                    rep.fixed.push(format!("removed half-{} workspace {}", if w.state == "creating" { "created" } else { "destroyed" }, w.name));
                }
                "restoring" => {
                    if self.stop_unit(&unit).is_err() {
                        continue;
                    }
                    self.finish_restore(&w.id)?;
                    rep.fixed.push(format!("completed interrupted restore of {}", w.name));
                }
                "running" | "frozen" if !active => {
                    self.db.execute("UPDATE workspaces SET state='stopped', updated=?2 WHERE id=?1", params![w.id, now()])?;
                    self.event("warn", &w.id, "ws.lost", "sandbox was gone (crash, kill or reboot); files are intact, processes are not");
                    rep.fixed.push(format!("workspace {} was recorded {} but its sandbox was gone; marked stopped", w.name, w.state));
                }
                "stopped" if active => {
                    let _ = self.stop_unit(&unit);
                    rep.fixed.push(format!("stopped stray sandbox of {}", w.name));
                }
                _ => {}
            }
            // Interrupted O(1) checkpoints: roll forward if the layer was already moved, else roll back.
            let pend: Vec<(String, String, String)> = {
                let mut st = self.db.prepare("SELECT id, layer, layers FROM checkpoints WHERE ws=?1 AND state='pending'")?;
                let v = st.query_map([&w.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
                v
            };
            for (cid, layer, stack) in pend {
                if self.layer_dir(&layer).is_dir() {
                    if self.stop_unit(&unit).is_err() {
                        continue;
                    }
                    self.finish_checkpoint(&w.id, &cid, &layer, &stack)?;
                    rep.fixed.push(format!("completed interrupted checkpoint of {}", w.name));
                } else {
                    self.db.execute("DELETE FROM checkpoints WHERE id=?1", [&cid])?;
                    rep.fixed.push(format!("rolled back interrupted checkpoint of {}", w.name));
                }
            }
            if known.contains(&w.id) && self.ws(&w.id).is_ok() {
                let d = self.ws_dir(&w.id);
                for s in ["upper", "work"] {
                    if !d.join(s).is_dir() {
                        fs::create_dir_all(d.join(s))?;
                        rep.fixed.push(format!("recreated missing {s} directory of {}", w.name));
                    }
                }
            }
        }
        // Units without an owner: workspaces the database no longer knows, jobs whose owner died.
        let slice_dir = self.cgroup("x").parent().unwrap().to_path_buf();
        if let Ok(rd) = fs::read_dir(&slice_dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                let Some(rest) = name.strip_prefix(&format!("forge-{}-", self.tag)).and_then(|r| r.strip_suffix(".service")) else { continue };
                if let Some(id) = rest.strip_prefix("w-") {
                    if self.ws(id).is_err() {
                        let _ = self.stop_unit(&name);
                        rep.fixed.push(format!("stopped orphan sandbox {name}"));
                    }
                } else if let Some(id) = rest.strip_prefix("j-") {
                    let lock = self.root.join("jobs").join(format!("{id}.lock"));
                    if !lock.exists() || Flock::try_exclusive(&lock)?.is_some() {
                        if self.stop_unit(&name).is_err() {
                            continue;
                        }
                        let _ = fs::remove_file(&lock);
                        rep.fixed.push(format!("stopped orphan job {name}"));
                    }
                }
            }
        }
        // Job scratch directories, leases and locks whose owner is gone.
        if let Ok(rd) = fs::read_dir(self.root.join("jobs")) {
            let mut ids = HashSet::new();
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.ends_with(".log") {
                    continue;
                }
                ids.insert(name.trim_end_matches(".lock").trim_end_matches(".layers").to_string());
            }
            for id in ids {
                let jobs = self.root.join("jobs");
                let lock = jobs.join(format!("{id}.lock"));
                if let Some(_l) = Flock::try_exclusive(&lock)? {
                    if !self.unit_active(&self.job_unit(&id)) {
                        if jobs.join(&id).is_dir() {
                            self.trash(&jobs.join(&id))?;
                            rep.fixed.push(format!("removed scratch of dead job {id}"));
                        }
                        let _ = fs::remove_file(jobs.join(format!("{id}.layers")));
                        let _ = fs::remove_file(&lock);
                    }
                }
            }
        }
        // Workspace directories nobody owns.
        if let Ok(rd) = fs::read_dir(self.root.join("ws")) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().to_string();
                if self.ws(&id).is_err() {
                    self.trash(&e.path())?;
                    rep.fixed.push(format!("removed orphan workspace directory {id}"));
                }
            }
        }
        // Layer directories with no row (rows without directories are handled by gc).
        if let Ok(rd) = fs::read_dir(self.root.join("l")) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().to_string();
                let n: i64 = self.db.query_row("SELECT count(*) FROM layers WHERE id=?1", [&id], |r| r.get(0))?;
                if n == 0 {
                    self.trash(&e.path())?;
                    rep.fixed.push(format!("removed orphan layer directory {id}"));
                }
            }
        }
        // Actions and submissions whose runner died.
        let running: Vec<String> = {
            let mut st = self.db.prepare("SELECT key FROM actions WHERE state='running'")?;
            let v = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for key in running {
            if let Some(_l) = Flock::try_exclusive(&self.root.join("sched").join(format!("action-{key}.lock")))? {
                self.db.execute("UPDATE actions SET state='failed', exit_code=-1 WHERE key=?1 AND state='running'", [&key])?;
                rep.fixed.push(format!("marked interrupted action {key} failed"));
            }
        }
        let repos: Vec<String> = {
            let mut st = self.db.prepare("SELECT DISTINCT repo FROM submissions WHERE state='verifying'")?;
            let v = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for repo in repos {
            if let Some(_l) = Flock::try_exclusive(&self.root.join("sched").join(format!("merge-{repo}.lock")))? {
                let n = self.db.execute("UPDATE submissions SET state='queued' WHERE repo=?1 AND state='verifying'", [&repo])?;
                if n > 0 {
                    rep.fixed.push(format!("re-queued {n} interrupted submission(s) for {repo}"));
                }
            }
        }
        // Quarantine repositories whose submission is finished or unknown.
        if let Ok(rd) = fs::read_dir(self.root.join("subs")) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().trim_end_matches(".git").to_string();
                let st: Option<String> = rusqlite::OptionalExtension::optional(self.db.query_row("SELECT state FROM submissions WHERE id=?1", [&id], |r| r.get(0)))?;
                let age = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0);
                let stale = match st.as_deref() {
                    Some("queued") | Some("verifying") => false,
                    Some(_) => true,
                    None => age > 3600, // snapshots for actions are short-lived
                };
                if stale {
                    self.trash(&e.path())?;
                }
            }
        }
        // A slice left frozen by a disk guard that is no longer running, with space available again.
        let slice = self.slice_cgroup();
        if fs::read_to_string(slice.join("cgroup.freeze")).map(|s| s.trim() == "1").unwrap_or(false) {
            let guard_alive = matches!(Flock::try_exclusive(&self.root.join("sched").join("guard.lock")), Ok(None));
            let low = fs_low(&self.root, parse_size(&self.cfg.disk_reserve)?).map(|r| r.0).unwrap_or(true);
            if !guard_alive && !low {
                let _ = fs::write(slice.join("cgroup.freeze"), "0");
                rep.fixed.push("released a host-disk freeze that nothing was watching any more".to_string());
            }
        }
        let n = self.gc_layers(300)?;
        if n > 0 {
            rep.fixed.push(format!("collected {n} unreferenced layer(s)"));
        }
        self.empty_trash();
        for f in &rep.fixed {
            self.event("warn", "", "reconcile", f);
        }
        Ok(rep)
    }

    /// One enforcement pass. Never waits: a workspace that is busy with another operation
    /// is looked at again on the next pass, so one slow workspace cannot stall enforcement
    /// for the others.
    pub fn tick(&self, st: &mut TickState) -> Result<()> {
        let reserve = parse_size(&self.cfg.disk_reserve)?;
        let (low, free) = fs_low(&self.root, reserve)?;
        let all = self.ws_list()?;
        st.measured.retain(|id, _| all.iter().any(|w| &w.id == id));
        st.quiet.retain(|id, _| all.iter().any(|w| &w.id == id));
        for w in all {
            let unit = self.ws_unit(&w.id);
            let active = self.unit_active(&unit);
            // A stopped workspace's files do not change by themselves: measure those rarely.
            let due = active || now() - st.measured.get(&w.id).copied().unwrap_or(0) >= 300;
            let (bytes, inodes) = if due {
                let m = self.ws_du(&w.id);
                st.measured.insert(w.id.clone(), now());
                if m != (w.disk_bytes, w.disk_inodes) {
                    self.db.execute("UPDATE workspaces SET disk_bytes=?2, disk_inodes=?3 WHERE id=?1", params![w.id, m.0 as i64, m.1 as i64])?;
                }
                m
            } else {
                (w.disk_bytes, w.disk_inodes)
            };
            if !active {
                continue;
            }
            let lim = self.effective_limits(&w)?;
            let over_disk = lim.disk.as_deref().map(parse_size).transpose()?.map(|d| bytes > d).unwrap_or(false);
            let over_inodes = lim.inodes.map(|n| inodes > n).unwrap_or(false);
            if w.state == "running" && (over_disk || over_inodes || low) {
                let why = if over_disk {
                    format!("disk quota exceeded ({} used, {} allowed)", human(bytes), lim.disk.clone().unwrap_or_default())
                } else if inodes >= DU_TOO_DEEP {
                    "directory tree nested too deep to measure".to_string()
                } else if over_inodes {
                    format!("file-count quota exceeded ({inodes} files)")
                } else {
                    "host disk low".to_string()
                };
                if let Some(_l) = self.ws_lock_try(&w.id)? {
                    let _ = self.ws_freeze_locked(&w.id, &why);
                }
            } else if w.state == "frozen" && w.flag == "host disk low" && !low {
                if let Some(_l) = self.ws_lock_try(&w.id)? {
                    self.db.execute("UPDATE workspaces SET flag='' WHERE id=?1 AND flag='host disk low'", [&w.id])?;
                    let _ = self.ws_thaw_locked(&w.id);
                }
            }
            let stats = self.ws_stats(&w.id);
            let prev = st.oom.insert(w.id.clone(), stats.oom_kills).unwrap_or(0);
            if stats.oom_kills > prev {
                self.event("warn", &w.id, "ws.oom", &format!("{} process(es) killed at the memory limit", stats.oom_kills - prev));
            }
            if self.cfg.sleep_after_secs > 0 && w.state == "running" {
                self.sleep_check(&w, &unit, st);
            }
            if self.cfg.idle_stop_secs > 0 && w.state == "running" {
                self.idle_check(&w)?;
            }
        }
        if low && !st.was_low {
            self.event("error", "", "host.disk_low", &format!("{} free, reserve {}", human(free), human(reserve)));
        }
        st.was_low = low;
        atomic_write(&self.root.join("metrics.prom"), self.metrics()?.as_bytes())?;
        Ok(())
    }

    /// Slow, periodic upkeep that keeps a long-running store from growing without bound:
    /// base images nobody uses, loose objects in the hubs, old events and old logs.
    pub fn housekeeping(&self) -> Result<Vec<String>> {
        let mut done = vec![];
        let repos: Vec<String> = {
            let mut st = self.db.prepare("SELECT name FROM repos")?;
            let v = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for r in repos {
            match self.prune_bases(&r, 3) {
                Ok(n) if n > 0 => done.push(format!("dropped {n} unused base image(s) of {r}")),
                Ok(_) => {}
                Err(e) => self.event("warn", "", "housekeeping", &format!("prune bases of {r}: {e:#}")),
            }
            match self.repo_maintain(&r) {
                Ok(true) => done.push(format!("packed the object store of {r}")),
                Ok(false) => {}
                Err(e) => self.event("warn", "", "housekeeping", &format!("maintain {r}: {e:#}")),
            }
        }
        let n = self.db.execute("DELETE FROM events WHERE id <= (SELECT max(id) FROM events) - 100000", [])?;
        if n > 0 {
            done.push(format!("dropped {n} old event(s)"));
        }
        let n = self.db.execute("DELETE FROM submissions WHERE state NOT IN ('queued','verifying','ready') AND updated < ?1", [now() - 90 * 86400])?;
        if n > 0 {
            done.push(format!("dropped {n} submission record(s) older than 90 days"));
        }
        let mut old = 0;
        for d in ["logs", "jobs"] {
            if let Ok(rd) = fs::read_dir(self.root.join(d)) {
                for e in rd.flatten() {
                    let age = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0);
                    if e.file_name().to_string_lossy().ends_with(".log") && age > 14 * 86400 && fs::remove_file(e.path()).is_ok() {
                        old += 1;
                    }
                }
            }
        }
        if old > 0 {
            done.push(format!("removed {old} log file(s) older than 14 days"));
        }
        Ok(done)
    }

    /// A workspace whose processes used under 2% of one core since `sleep_after_secs` ago is
    /// waiting (for a model, a job, a person): its memory goes to swap, once per quiet spell.
    fn sleep_check(&self, w: &Ws, unit: &str, st: &mut TickState) {
        let used = read_kv(&self.cgroup(unit).join("cpu.stat"), "usage_usec");
        let now = std::time::Instant::now();
        let q = st.quiet.entry(w.id.clone()).or_insert(Quiet { cpu: used, at: now, since: now, asleep: false });
        let busy = used < q.cpu || (used - q.cpu) as f64 > now.duration_since(q.at).as_micros() as f64 * 0.02;
        (q.cpu, q.at) = (used, now);
        if busy {
            (q.since, q.asleep) = (now, false);
        } else if !q.asleep && now.duration_since(q.since).as_secs() >= self.cfg.sleep_after_secs {
            q.asleep = true;
            if memory_of(&self.cgroup(unit)) > 8 << 20 {
                match self.send_to_swap(unit) {
                    Ok(freed) => self.event("info", &w.id, "ws.sleep", &format!("{} moved to swap", human(freed))),
                    Err(e) => self.event("warn", &w.id, "ws.sleep", &format!("{e:#}")),
                }
            }
        }
    }

    fn idle_check(&self, w: &Ws) -> Result<()> {
        let live = crate::initproc::status(&self.ws_sock(&w.id)).unwrap_or(1);
        if live > 0 {
            self.db.execute("UPDATE workspaces SET idle_since=?2 WHERE id=?1", params![w.id, now()])?;
        } else if now() - w.idle_since > self.cfg.idle_stop_secs as i64 {
            if let Some(_l) = Flock::try_exclusive(&self.root.join("sched").join(format!("ws-{}.lock", w.id)))? {
                if crate::initproc::status(&self.ws_sock(&w.id)).unwrap_or(1) == 0 && self.stop_unit(&self.ws_unit(&w.id)).is_ok() {
                    self.db.execute("UPDATE workspaces SET state='stopped', updated=?2 WHERE id=?1", params![w.id, now()])?;
                    self.event("info", &w.id, "ws.idle_stop", "no processes; sandbox stopped to free memory");
                }
            }
        }
        Ok(())
    }

    /// Prometheus text exposition of everything forge knows.
    pub fn metrics(&self) -> Result<String> {
        let mut o = String::new();
        let all = self.ws_list()?;
        let mut by_state: HashMap<String, u64> = HashMap::new();
        for w in &all {
            *by_state.entry(w.state.clone()).or_default() += 1;
        }
        o.push_str("# TYPE forge_workspaces gauge\n");
        for (s, n) in &by_state {
            o.push_str(&format!("forge_workspaces{{state=\"{s}\"}} {n}\n"));
        }
        for w in &all {
            let l = format!("{{workspace=\"{}\",repo=\"{}\"}}", w.name, w.repo);
            o.push_str(&format!("forge_ws_disk_bytes{l} {}\nforge_ws_disk_inodes{l} {}\n", w.disk_bytes, w.disk_inodes));
            if w.state == "running" || w.state == "frozen" {
                let s = self.ws_stats(&w.id);
                o.push_str(&format!(
                    "forge_ws_memory_bytes{l} {}\nforge_ws_memory_peak_bytes{l} {}\nforge_ws_swap_bytes{l} {}\nforge_ws_cpu_seconds_total{l} {:.3}\nforge_ws_pids{l} {}\nforge_ws_oom_kills_total{l} {}\n",
                    s.memory_bytes, s.memory_peak_bytes, s.swap_bytes, s.cpu_usec as f64 / 1e6, s.pids, s.oom_kills
                ));
            }
        }
        let slice = self.slice_cgroup();
        o.push_str(&format!("forge_total_memory_bytes {}\nforge_total_pids {}\n", read_u64(&slice.join("memory.current")), read_u64(&slice.join("pids.current"))));
        let (free, ifree) = fs_free(&self.root)?;
        o.push_str(&format!("forge_store_free_bytes {free}\nforge_store_free_inodes {ifree}\n"));
        let q = |sql: &str| -> u64 { self.db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0) as u64 };
        o.push_str(&format!("forge_layers {}\n", q("SELECT count(*) FROM layers")));
        o.push_str(&format!("forge_bases {}\n", q("SELECT count(*) FROM bases")));
        for st in ["queued", "verifying", "ready", "merged", "conflict", "rejected", "error"] {
            o.push_str(&format!("forge_submissions{{state=\"{st}\"}} {}\n", q(&format!("SELECT count(*) FROM submissions WHERE state='{st}'"))));
        }
        o.push_str(&format!("forge_action_runs_total {}\n", q("SELECT coalesce(sum(runs),0) FROM actions")));
        o.push_str(&format!("forge_events_total{{level=\"warn\"}} {}\nforge_events_total{{level=\"error\"}} {}\n", q("SELECT count(*) FROM events WHERE level='warn'"), q("SELECT count(*) FROM events WHERE level='error'")));
        Ok(o)
    }
}

/// Freeze everything forge runs the moment the store filesystem drops below the reserve.
/// Measuring each workspace takes time a fast writer can use to fill the disk; one statvfs
/// five times a second does not. This is what makes the host reserve hold against hostile
/// code. Workspaces resume by themselves when space is back.
fn disk_guard(root: std::path::PathBuf) {
    let Ok(f) = Forge::open(&root) else { return };
    let Ok(Some(_alive)) = Flock::try_exclusive(&root.join("sched").join("guard.lock")) else { return };
    let reserve = parse_size(&f.cfg.disk_reserve).unwrap_or(5 << 30);
    let cg = f.slice_cgroup();
    let mut frozen = fs::read_to_string(cg.join("cgroup.freeze")).map(|s| s.trim() == "1").unwrap_or(false);
    loop {
        // Thaw only with a tenth more than the reserve free, so it does not flap at the edge.
        let limit = if frozen { reserve + reserve / 10 } else { reserve };
        if let Ok((low, free)) = fs_low(&f.root, limit) {
            if !cg.exists() {
                frozen = false; // no units, nothing to hold; a new slice starts thawed
            } else if low != frozen && fs::write(cg.join("cgroup.freeze"), if low { "1" } else { "0" }).is_ok() {
                frozen = low;
                if low {
                    f.event("error", "", "host.freeze", &format!("store filesystem down to {} free: every workspace and job frozen", human(free)));
                } else {
                    f.event("info", "", "host.thaw", &format!("{} free again: workspaces resumed", human(free)));
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// Run forever. Four independent loops, so that none can hold up another: the disk guard,
/// enforcement (quotas, OOM reporting, idle stop, metrics), the merge queue, and recovery plus
/// upkeep (which can spend minutes deleting a large destroyed workspace).
pub fn daemon(root: &std::path::Path) -> Result<()> {
    let _one = match Flock::try_exclusive(&root.join("sched").join("daemon.lock"))? {
        Some(l) => l,
        None => anyhow::bail!("a forge daemon is already running for {}", root.display()),
    };
    let mut f = Forge::open(root)?;
    f.apply_slice_limits();
    let rep = f.reconcile()?;
    for line in &rep.fixed {
        eprintln!("reconcile: {line}");
    }
    let root1 = root.to_path_buf();
    std::thread::spawn(move || disk_guard(root1));
    let root0 = root.to_path_buf();
    std::thread::spawn(move || crate::door::serve_all(&root0));
    let root2 = root.to_path_buf();
    std::thread::spawn(move || loop {
        let run = || -> Result<()> {
            let f = Forge::open(&root2)?;
            let repos: Vec<String> = {
                let mut st = f.db.prepare("SELECT DISTINCT repo FROM submissions WHERE state='queued'")?;
                let v = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
                v
            };
            for r in repos {
                f.merge_run(&r)?;
            }
            Ok(())
        };
        if let Err(e) = run() {
            eprintln!("merge runner: {e:#}");
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    });
    let root4 = root.to_path_buf();
    std::thread::spawn(move || {
        // A fill that failed is tried again after ten minutes, or when its inputs change.
        let failed = std::cell::RefCell::new(std::collections::HashMap::<(String, String), (String, std::time::Instant)>::new());
        loop {
            let run = || -> Result<()> {
                let f = Forge::open(&root4)?;
                let repos: Vec<String> = {
                    let mut st = f.db.prepare("SELECT name FROM repos")?;
                    let v = st.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
                    v
                };
                for r in repos {
                    if !f.repo_cfg(&r)?.caches.iter().any(|c| c.fill.is_some()) {
                        continue;
                    }
                    f.repo_follow(&r)?;
                    // Marked as failed while it is tried; a success makes the mark moot.
                    let skip = |cache: &str, stamp: &str| {
                        let mut m = failed.borrow_mut();
                        let k = (r.clone(), cache.to_string());
                        if m.get(&k).is_some_and(|(s, t)| s == stamp && t.elapsed().as_secs() < 600) {
                            return true;
                        }
                        m.insert(k, (stamp.to_string(), std::time::Instant::now()));
                        false
                    };
                    if let Err(e) = f.cache_fill(&r, false, &skip) {
                        f.event("error", "", "cache.fill", &format!("{r}: {e:#}"));
                    }
                }
                Ok(())
            };
            if let Err(e) = run() {
                eprintln!("cache filler: {e:#}");
            }
            std::thread::sleep(std::time::Duration::from_secs(20));
        }
    });
    let root3 = root.to_path_buf();
    std::thread::spawn(move || {
        let mut last_upkeep = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let run = |upkeep: bool| -> Result<()> {
                let mut f = Forge::open(&root3)?;
                f.reconcile()?;
                if upkeep {
                    for line in f.housekeeping()? {
                        f.event("info", "", "housekeeping", &line);
                    }
                }
                Ok(())
            };
            let upkeep = now() - last_upkeep >= 3600;
            if upkeep {
                last_upkeep = now();
            }
            if let Err(e) = run(upkeep) {
                eprintln!("reconcile: {e:#}");
            }
        }
    });
    let mut st = TickState::default();
    eprintln!("forge daemon running for {}", root.display());
    loop {
        if let Err(e) = f.tick(&mut st) {
            eprintln!("tick: {e:#}");
        }
        std::thread::sleep(std::time::Duration::from_secs(f.cfg.monitor_interval_secs.max(1)));
    }
}

/// Install (or remove) the daemon as a systemd user service that starts at login and is
/// restarted if it dies.
pub fn install_service(root: &std::path::Path, exe: &std::path::Path, tag: &str, remove: bool) -> Result<String> {
    let home = std::env::var("HOME").map_err(|_| anyhow::anyhow!("HOME is not set"))?;
    let dir = std::path::Path::new(&home).join(".config/systemd/user");
    let name = format!("forge-daemon-{tag}.service");
    let path = dir.join(&name);
    let sc = |args: &[&str]| run(std::process::Command::new("systemctl").arg("--user").args(args));
    if remove {
        let _ = sc(&["disable", "--now", &name]);
        let _ = fs::remove_file(&path);
        let _ = sc(&["daemon-reload"]);
        return Ok(format!("removed {name}"));
    }
    fs::create_dir_all(&dir)?;
    let unit = format!(
        "[Unit]\nDescription=forge daemon for {root}\n\n[Service]\nExecStart={exe} --root {root} daemon\nRestart=always\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n",
        root = root.display(),
        exe = exe.display()
    );
    atomic_write(&path, unit.as_bytes())?;
    sc(&["daemon-reload"])?;
    sc(&["enable", "--now", &name])?;
    Ok(format!("installed and started {name}\nIt starts when you log in. To keep it (and the agents) running while you are logged out: loginctl enable-linger"))
}
