//! Workspace lifecycle. A workspace is a private overlay upper directory on top of shared
//! immutable layers, plus a private home, tmp and cache-write area. Creating one writes a few
//! small files; nothing is copied. A sandbox (and so any RAM) exists only while it is started.
use crate::config::Limits;
use crate::initproc;
use crate::sandbox::{parse_bind, Overlay, Spec};
use crate::store::Forge;
use crate::util::*;
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Serialize)]
pub struct Ws {
    pub id: String,
    pub name: String,
    pub repo: String,
    pub base_commit: String,
    pub branch: String,
    pub layers: Vec<String>,
    pub caches: BTreeMap<String, Vec<String>>,
    pub state: String,
    pub flag: String,
    pub limits: Limits,
    pub net: String,
    pub created: i64,
    pub disk_bytes: u64,
    pub disk_inodes: u64,
    pub idle_since: i64,
}

pub struct CreateOpts {
    pub name: String,
    pub repo: String,
    pub rev: Option<String>,
    pub branch: Option<String>,
    pub limits: Limits,
    pub net: Option<String>,
}

const WS_COLS: &str = "id, name, repo, base_commit, branch, layers, caches, state, flag, limits, net, created, disk_bytes, disk_inodes, idle_since";

fn row_ws(r: &rusqlite::Row) -> rusqlite::Result<Ws> {
    let j = |s: String| s;
    Ok(Ws {
        id: r.get(0)?,
        name: r.get(1)?,
        repo: r.get(2)?,
        base_commit: r.get(3)?,
        branch: r.get(4)?,
        layers: serde_json::from_str(&j(r.get(5)?)).unwrap_or_default(),
        caches: serde_json::from_str(&j(r.get(6)?)).unwrap_or_default(),
        state: r.get(7)?,
        flag: r.get(8)?,
        limits: serde_json::from_str(&j(r.get(9)?)).unwrap_or_default(),
        net: r.get(10)?,
        created: r.get(11)?,
        disk_bytes: r.get::<_, i64>(12)? as u64,
        disk_inodes: r.get::<_, i64>(13)? as u64,
        idle_since: r.get(14)?,
    })
}

impl Forge {
    pub fn ws(&self, name_or_id: &str) -> Result<Ws> {
        self.db
            .query_row(&format!("SELECT {WS_COLS} FROM workspaces WHERE name=?1 OR id=?1"), [name_or_id], row_ws)
            .optional()?
            .ok_or_else(|| anyhow!("no workspace {name_or_id:?}"))
    }

    pub fn ws_list(&self) -> Result<Vec<Ws>> {
        let mut st = self.db.prepare(&format!("SELECT {WS_COLS} FROM workspaces ORDER BY created, name"))?;
        let v = st.query_map([], row_ws)?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }

    pub fn ws_lock(&self, id: &str) -> Result<Flock> {
        self.lock(&format!("ws-{id}"))
    }

    pub fn ws_sock(&self, id: &str) -> PathBuf {
        self.ws_dir(id).join("ctl").join("init.sock")
    }

    fn set_state(&self, id: &str, state: &str) -> Result<()> {
        self.db.execute("UPDATE workspaces SET state=?2, updated=?3 WHERE id=?1", params![id, state, now()])?;
        Ok(())
    }

    fn make_ws_dirs(&self, id: &str) -> Result<()> {
        let d = self.ws_dir(id);
        for s in ["upper", "work", "home", "tmp", "out", "ctl", "art", "caches", "door"] {
            fs::create_dir_all(d.join(s))?;
        }
        Ok(())
    }

    pub fn ws_create(&self, o: CreateOpts) -> Result<Ws> {
        if !valid_name(&o.name) {
            bail!("invalid workspace name {:?} (letters, digits, . _ - only)", o.name);
        }
        self.check_reserve()?;
        self.repo_follow(&o.repo)?;
        let rev = match &o.rev {
            Some(r) => r.clone(),
            None => self.default_branch(&o.repo)?,
        };
        let commit = self.rev(&o.repo, &rev)?;
        let branch = o.branch.clone().unwrap_or_else(|| format!("ws/{}", o.name));
        run(git(&self.hub(&o.repo)).args(["check-ref-format", "--branch", &branch])).with_context(|| format!("invalid branch name {branch:?}"))?;
        let id = new_id();
        // Lock before the row exists, so recovery can never mistake a create in progress for
        // one that crashed.
        let _l = self.ws_lock(&id)?;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let layers = self.ensure_base(&o.repo, &commit)?;
            let caches = self.latest_cache_gens(&o.repo)?;
            let tx = self.tx()?;
            // A base or cache generation can be pruned between the lookup and this
            // transaction; look again rather than fail.
            if attempt < 3 && (Forge::assert_layers(&tx, &layers).is_err() || caches.values().any(|l| Forge::assert_layers(&tx, l).is_err())) {
                continue;
            }
            Forge::assert_layers(&tx, &layers)?;
            for l in caches.values() {
                Forge::assert_layers(&tx, l)?;
            }
            tx.execute(
                "INSERT INTO workspaces(id, name, repo, base_commit, branch, layers, caches, state, limits, net, created, updated) VALUES(?1,?2,?3,?4,?5,?6,?7,'creating',?8,?9,?10,?10)",
                params![id, o.name, o.repo, commit, branch, serde_json::to_string(&layers)?, serde_json::to_string(&caches)?, serde_json::to_string(&o.limits)?, o.net.clone().unwrap_or_default(), now()],
            )
            .map_err(|e| if e.to_string().contains("UNIQUE") { anyhow!("workspace {:?} already exists", o.name) } else { e.into() })?;
            tx.commit()?;
            break;
        }
        failpoint("create-after-insert");
        self.make_ws_dirs(&id)?;
        // Give the workspace its own branch by pre-seeding the private upper layer. Index,
        // refs, config and new objects all live inside the overlay, so git state is private.
        let g = self.ws_dir(&id).join("upper/.git");
        let refp = g.join("refs/heads").join(&branch);
        fs::create_dir_all(refp.parent().unwrap())?;
        fs::write(&refp, format!("{commit}\n"))?;
        fs::write(g.join("HEAD"), format!("ref: refs/heads/{branch}\n"))?;
        fs::write(g.join("config"), crate::repo::ws_git_config(&o.name))?;
        self.set_state(&id, "stopped")?;
        self.event("info", &id, "ws.create", &format!("{} on {}@{}", o.name, o.repo, &commit[..12]));
        self.ws(&id)
    }

    pub fn effective_limits(&self, ws: &Ws) -> Result<Limits> {
        let rc = self.repo_cfg(&ws.repo)?;
        Ok(ws.limits.over(&rc.limits).over(&self.cfg.limits).over(&Limits::builtin()))
    }

    fn ws_spec(&self, ws: &Ws) -> Result<Spec> {
        let rc = self.repo_cfg(&ws.repo)?;
        let d = self.ws_dir(&ws.id);
        let mut overlays = vec![Overlay { dest: "/workspace".into(), lowers: self.layer_paths(&ws.layers), upper: d.join("upper"), work: d.join("work") }];
        for c in &rc.caches {
            if !valid_name(&c.name) || !c.path.starts_with('/') || c.path.contains("..") {
                bail!("bad cache definition {:?}", c.name);
            }
            let cd = d.join("caches").join(&c.name);
            fs::create_dir_all(cd.join("upper"))?;
            fs::create_dir_all(cd.join("work"))?;
            let lowers = ws.caches.get(&c.name).cloned().unwrap_or_default();
            overlays.push(Overlay { dest: c.path.clone(), lowers: self.layer_paths(&lowers), upper: cd.join("upper"), work: cd.join("work") });
        }
        let mut ro = vec![(self.hub(&ws.repo), "/forge/hub".to_string()), (d.join("art"), "/forge/artifacts".to_string()), (d.join("door"), "/forge/door".to_string())];
        for b in self.cfg.sandbox.ro_binds.iter().chain(rc.ro_binds.iter()) {
            ro.push(parse_bind(b)?);
        }
        let rw = vec![
            (d.join("home"), "/home/agent".to_string()),
            (d.join("tmp"), "/tmp".to_string()),
            (d.join("tmp"), "/var/tmp".to_string()),
            (d.join("out"), "/forge/out".to_string()),
        ];
        let net = if ws.net.is_empty() { rc.net.clone() } else { ws.net.clone() };
        if net != "none" && net != "host" {
            bail!("unknown net mode {net:?} (use \"none\" or \"host\")");
        }
        let mut env = rc.env.clone();
        env.insert("FORGE_WORKSPACE".into(), ws.name.clone());
        Ok(Spec { unit: self.ws_unit(&ws.id), overlays, ro, rw, net_host: net == "host", limits: self.effective_limits(ws)?, env, log: d.join("sandbox.log") })
    }

    /// Bring the sandbox up if it is not. Idempotent. Caller must not hold the workspace lock.
    pub fn ws_start(&self, name: &str) -> Result<Ws> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        self.ws_start_locked(&id)
    }

    fn ws_start_locked(&self, id: &str) -> Result<Ws> {
        let mut ws = self.ws(id)?;
        let unit = self.ws_unit(id);
        match ws.state.as_str() {
            "creating" | "destroying" | "restoring" => bail!("workspace {} is {}", ws.name, ws.state),
            "frozen" if self.unit_active(&unit) => bail!("workspace {} is frozen{}; thaw it first", ws.name, if ws.flag.is_empty() { String::new() } else { format!(" ({})", ws.flag) }),
            "running" if self.unit_active(&unit) => {
                // The supervisor is PID 1 of the sandbox: while the unit has processes it is
                // alive. No answer means the workspace is starved by its own load, not broken,
                // and killing it would throw away what is running.
                for _ in 0..3 {
                    if initproc::status(&self.ws_sock(id)).is_ok() {
                        return Ok(ws);
                    }
                }
                bail!("workspace {} is running but not answering, most likely starved of CPU or memory by its own processes; wait, or `forge ws stop {}` to kill them", ws.name, ws.name);
            }
            _ => {}
        }
        if !ws.flag.is_empty() {
            bail!("workspace {} is blocked: {}. Free space or raise the limit, then `forge ws clear {}`", ws.name, ws.flag, ws.name);
        }
        self.check_reserve()?;
        self.stop_unit(&unit)?;
        // Adopt the newest shared cache generation while the private cache layer is still empty.
        let latest = self.latest_cache_gens(&ws.repo)?;
        let mut changed = false;
        for (name, layers) in latest {
            let up = self.ws_dir(id).join("caches").join(&name).join("upper");
            let empty = fs::read_dir(&up).map(|mut d| d.next().is_none()).unwrap_or(true);
            if empty && ws.caches.get(&name) != Some(&layers) {
                ws.caches.insert(name, layers);
                changed = true;
            }
        }
        if changed {
            let tx = self.tx()?;
            for l in ws.caches.values() {
                Forge::assert_layers(&tx, l)?;
            }
            tx.execute("UPDATE workspaces SET caches=?2 WHERE id=?1", params![id, serde_json::to_string(&ws.caches)?])?;
            tx.commit()?;
        }
        self.make_ws_dirs(id)?;
        let tmp = self.ws_dir(id).join("tmp");
        remove_tree(&tmp)?;
        fs::create_dir_all(&tmp)?;
        let spec = self.ws_spec(&ws)?;
        self.start_holder(&spec, &self.ws_sock(id))?;
        let t0 = std::time::Instant::now();
        loop {
            if initproc::status(&self.ws_sock(id)).is_ok() {
                break;
            }
            if t0.elapsed() > Duration::from_secs(20) || (t0.elapsed() > Duration::from_secs(2) && !self.unit_active(&spec.unit)) {
                let _ = self.stop_unit(&spec.unit);
                let log = fs::read_to_string(&spec.log).unwrap_or_default();
                let tail: Vec<&str> = log.lines().rev().take(5).collect();
                bail!("sandbox for {} failed to start: {}", ws.name, tail.into_iter().rev().collect::<Vec<_>>().join(" | "));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.db.execute("UPDATE workspaces SET state='running', updated=?2, idle_since=?2 WHERE id=?1", params![id, now()])?;
        self.event("info", id, "ws.start", "");
        self.ws(id)
    }

    pub fn ws_exec(&self, name: &str, argv: &[String], env: &BTreeMap<String, String>, cwd: &str, timeout: Option<Duration>, tty: bool) -> Result<i32> {
        let ws = self.ws_start(name)?;
        self.db.execute("UPDATE workspaces SET idle_since=?2 WHERE id=?1", params![ws.id, now()])?;
        // A workspace frozen for a reason (quota, host disk) stays frozen until someone acts;
        // report that instead of waiting on it forever. A plain `ws freeze` is just a pause.
        let blocked = || -> Option<String> {
            let (state, flag): (String, String) = self.db.query_row("SELECT state, flag FROM workspaces WHERE id=?1", [&ws.id], |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
            (state == "frozen" && !flag.is_empty()).then(|| format!("workspace {} was frozen while the command ran: {flag}. The command is abandoned; fix the cause, then `forge ws clear {}`", ws.name, ws.name))
        };
        initproc::exec_from_terminal(&self.ws_sock(&ws.id), argv, env, cwd, timeout, tty, &blocked)
    }

    pub fn ws_stop(&self, name: &str) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        let ws = self.ws(&id)?;
        if ws.state == "creating" || ws.state == "destroying" {
            bail!("workspace {} is {}", ws.name, ws.state);
        }
        self.stop_unit(&self.ws_unit(&id))?;
        self.set_state(&id, "stopped")?;
        self.event("info", &id, "ws.stop", "");
        Ok(())
    }

    pub fn ws_lock_try(&self, id: &str) -> Result<Option<Flock>> {
        Flock::try_exclusive(&self.root.join("sched").join(format!("ws-{id}.lock")))
    }

    pub fn ws_freeze(&self, name: &str, flag: &str) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        self.ws_freeze_locked(&id, flag)
    }

    pub(crate) fn ws_freeze_locked(&self, id: &str, flag: &str) -> Result<()> {
        let ws = self.ws(id)?;
        if ws.state != "running" && ws.state != "frozen" {
            bail!("workspace {} is {}, not running", ws.name, ws.state);
        }
        self.set_frozen(&self.cgroup(&self.ws_unit(id)), true)?;
        self.db.execute("UPDATE workspaces SET state='frozen', flag=CASE WHEN ?2='' THEN flag ELSE ?2 END, updated=?3 WHERE id=?1", params![id, flag, now()])?;
        self.event(if flag.is_empty() { "info" } else { "warn" }, id, "ws.freeze", flag);
        Ok(())
    }

    pub fn ws_thaw(&self, name: &str) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        self.ws_thaw_locked(&id)
    }

    pub(crate) fn ws_thaw_locked(&self, id: &str) -> Result<()> {
        let ws = self.ws(id)?;
        if ws.state != "frozen" {
            bail!("workspace {} is not frozen", ws.name);
        }
        if !ws.flag.is_empty() {
            bail!("workspace {} is blocked: {}. Resolve it, then `forge ws clear {}`", ws.name, ws.flag, ws.name);
        }
        self.set_frozen(&self.cgroup(&self.ws_unit(id)), false)?;
        self.set_state(id, "running")?;
        self.event("info", id, "ws.thaw", "");
        Ok(())
    }

    /// Clear a block (disk quota, host disk low) after re-measuring. Thaws if frozen.
    pub fn ws_clear(&self, name: &str) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let ws = self.ws(&id)?;
        let (bytes, inodes) = self.ws_du(&id);
        let lim = self.effective_limits(&ws)?;
        if let Some(d) = &lim.disk {
            if bytes > parse_size(d)? {
                bail!("workspace {} still uses {} of {} allowed", ws.name, human(bytes), d);
            }
        }
        if let Some(n) = lim.inodes {
            if inodes >= DU_TOO_DEEP {
                bail!("workspace {} still has a directory tree too deep to measure", ws.name);
            }
            if inodes > n {
                bail!("workspace {} still uses {inodes} of {n} allowed files", ws.name);
            }
        }
        self.check_reserve()?;
        self.db.execute("UPDATE workspaces SET flag='' WHERE id=?1", [&id])?;
        if ws.state == "frozen" {
            self.ws_thaw(&id)?;
        }
        Ok(())
    }

    pub fn ws_du(&self, id: &str) -> (u64, u64) {
        let d = self.ws_dir(id);
        ["upper", "work", "home", "tmp", "out", "caches"].iter().map(|s| du(&d.join(s))).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }

    pub fn ws_destroy(&self, name: &str) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        self.ws_destroy_locked(&id)
    }

    pub(crate) fn ws_destroy_locked(&self, id: &str) -> Result<()> {
        self.set_state(id, "destroying")?;
        self.stop_unit(&self.ws_unit(id))?;
        failpoint("destroy-after-state");
        self.trash(&self.ws_dir(id))?;
        failpoint("destroy-after-trash");
        let tx = self.tx()?;
        tx.execute("DELETE FROM checkpoints WHERE ws=?1", [id])?;
        tx.execute("DELETE FROM workspaces WHERE id=?1", [id])?;
        tx.commit()?;
        self.event("info", id, "ws.destroy", "");
        Ok(())
    }

    /// Save the workspace's filesystem state (including its git state) under `name`.
    ///
    /// With no process running in the workspace this is O(1): the private layer is renamed
    /// into the layer store and a fresh empty one takes its place. With processes running, the
    /// workspace is frozen, its private layer copied (cost proportional to its changes, not to
    /// the repository), and thawed; nothing running is disturbed.
    pub fn ws_checkpoint(&self, name: &str, ckpt: &str) -> Result<String> {
        if !valid_name(ckpt) {
            bail!("invalid checkpoint name {ckpt:?}");
        }
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        self.ws_checkpoint_locked(&id, ckpt)
    }

    fn ws_checkpoint_locked(&self, id: &str, ckpt: &str) -> Result<String> {
        let ws = self.ws(id)?;
        if ws.state == "creating" || ws.state == "destroying" {
            bail!("workspace {} is {}", ws.name, ws.state);
        }
        if ws.layers.len() + 1 > self.cfg.max_layers {
            bail!("workspace {} already has {} layers (max_layers); fork it to a fresh workspace or raise the limit", ws.name, ws.layers.len());
        }
        let dup: i64 = self.db.query_row("SELECT count(*) FROM checkpoints WHERE ws=?1 AND name=?2", params![id, ckpt], |r| r.get(0))?;
        if dup > 0 {
            bail!("checkpoint {ckpt:?} already exists for {}", ws.name);
        }
        self.check_reserve()?;
        let unit = self.ws_unit(id);
        let d = self.ws_dir(id);
        let active = self.unit_active(&unit);
        let live = if active { initproc::status(&self.ws_sock(id)).unwrap_or(1) } else { 0 };
        let cid = new_id();
        let layer = self.new_layer("ckpt")?;
        let mut stack = ws.layers.clone();
        stack.push(layer.clone());
        let stack_json = serde_json::to_string(&stack)?;
        if active && (live > 0 || ws.state == "frozen") {
            let cg = self.cgroup(&unit);
            let was_frozen = ws.state == "frozen";
            if let Err(e) = self.set_frozen(&cg, true) {
                let _ = self.trash(&self.layer_dir(&layer));
                return Err(e.context("freeze for checkpoint"));
            }
            let res = copy_tree(&d.join("upper"), &self.layer_dir(&layer)).and_then(|_| syncfs(&self.layer_dir(&layer)));
            if !was_frozen {
                let _ = fs::write(cg.join("cgroup.freeze"), "0");
            }
            if let Err(e) = res {
                let _ = self.trash(&self.layer_dir(&layer));
                return Err(e.context("copy workspace layer"));
            }
            let tx = self.tx()?;
            tx.execute("UPDATE layers SET state='ready' WHERE id=?1", [&layer])?;
            Forge::assert_layers(&tx, &stack)?;
            tx.execute("INSERT INTO checkpoints(id, ws, name, layer, layers, state, created) VALUES(?1,?2,?3,?4,?5,'ready',?6)", params![cid, id, ckpt, layer, stack_json, now()])?;
            tx.commit()?;
            self.event("info", id, "ws.checkpoint", &format!("{ckpt} (live copy)"));
            return Ok(cid);
        }
        // Idle: stop the (process-free) sandbox, move the layer, restart.
        self.stop_unit(&unit)?;
        self.db.execute("INSERT INTO checkpoints(id, ws, name, layer, layers, state, created) VALUES(?1,?2,?3,?4,?5,'pending',?6)", params![cid, id, ckpt, layer, stack_json, now()])?;
        failpoint("ckpt-before-rename");
        fs::rename(d.join("upper"), self.layer_dir(&layer)).context("move layer")?;
        failpoint("ckpt-after-rename");
        self.finish_checkpoint(id, &cid, &layer, &stack_json)?;
        self.event("info", id, "ws.checkpoint", ckpt);
        if active {
            self.set_state(id, "stopped")?;
            self.ws_start_locked(id)?;
        }
        Ok(cid)
    }

    /// Second half of the O(1) checkpoint; also what crash recovery replays.
    pub(crate) fn finish_checkpoint(&self, ws: &str, cid: &str, layer: &str, stack_json: &str) -> Result<()> {
        let d = self.ws_dir(ws);
        fs::create_dir_all(d.join("upper"))?;
        remove_tree(&d.join("work"))?;
        fs::create_dir_all(d.join("work"))?;
        fsync_dir(&d)?;
        fsync_dir(&self.root.join("l"))?;
        let tx = self.tx()?;
        tx.execute("UPDATE layers SET state='ready' WHERE id=?1", [layer])?;
        tx.execute("UPDATE checkpoints SET state='ready' WHERE id=?1", [cid])?;
        tx.execute("UPDATE workspaces SET layers=?2, updated=?3 WHERE id=?1", params![ws, stack_json, now()])?;
        tx.commit()?;
        Ok(())
    }

    pub fn checkpoints(&self, name: &str) -> Result<Vec<(String, String, i64)>> {
        let id = self.resolve_ws(name)?;
        let mut st = self.db.prepare("SELECT id, name, created FROM checkpoints WHERE ws=?1 AND state='ready' ORDER BY created, rowid")?;
        let v = st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
        Ok(v)
    }

    /// Forget a checkpoint. Its layer is freed once nothing else (the workspace itself, a
    /// later checkpoint, a fork) still builds on it.
    pub fn ws_checkpoint_rm(&self, name: &str, ckpt: &str) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        let n = self.db.execute("DELETE FROM checkpoints WHERE ws=?1 AND (name=?2 OR id=?2) AND state='ready'", params![id, ckpt])?;
        if n == 0 {
            bail!("no checkpoint {ckpt:?}");
        }
        self.event("info", &id, "ws.checkpoint_rm", ckpt);
        Ok(())
    }

    fn ckpt_stack(&self, ws_id: &str, ckpt: &str) -> Result<Vec<String>> {
        let l: Option<String> = self.db.query_row("SELECT layers FROM checkpoints WHERE ws=?1 AND (name=?2 OR id=?2) AND state='ready'", params![ws_id, ckpt], |r| r.get(0)).optional()?;
        Ok(serde_json::from_str(&l.ok_or_else(|| anyhow!("no checkpoint {ckpt:?}"))?)?)
    }

    /// Return the workspace to a checkpoint. The state being replaced is itself checkpointed
    /// first (as `pre-restore-<time>`) unless `discard` is set, so a restore never loses work
    /// silently. All processes in the workspace are stopped.
    pub fn ws_restore(&self, name: &str, ckpt: &str, discard: bool) -> Result<()> {
        let id = self.resolve_ws(name)?;
        let _l = self.ws_lock(&id)?;
        let ws = self.ws(&id)?;
        if ws.state == "creating" || ws.state == "destroying" || ws.state == "restoring" {
            bail!("workspace {} is {}", ws.name, ws.state);
        }
        let stack = self.ckpt_stack(&id, ckpt)?;
        let was_active = self.unit_active(&self.ws_unit(&id));
        self.stop_unit(&self.ws_unit(&id))?;
        self.set_state(&id, "stopped")?;
        if !discard {
            self.ws_checkpoint_locked(&id, &format!("pre-restore-{}", now_ms()))?;
        }
        // Commit the new stack first: after this point a crash leaves a consistent workspace
        // (new stack, stale private layer removed by the steps below or by reconcile).
        let tx = self.tx()?;
        Forge::assert_layers(&tx, &stack)?;
        tx.execute("UPDATE workspaces SET layers=?2, state='restoring', updated=?3 WHERE id=?1", params![id, serde_json::to_string(&stack)?, now()])?;
        tx.commit()?;
        failpoint("restore-after-commit");
        self.finish_restore(&id)?;
        self.event("info", &id, "ws.restore", ckpt);
        if was_active && ws.flag.is_empty() {
            self.ws_start_locked(&id)?;
        }
        Ok(())
    }

    pub(crate) fn finish_restore(&self, id: &str) -> Result<()> {
        let d = self.ws_dir(id);
        self.trash(&d.join("upper"))?;
        self.trash(&d.join("work"))?;
        fs::create_dir_all(d.join("upper"))?;
        fs::create_dir_all(d.join("work"))?;
        self.db.execute("UPDATE workspaces SET state='stopped' WHERE id=?1 AND state='restoring'", [id])?;
        Ok(())
    }

    /// New workspace starting from a checkpoint of another. Shares every layer; copies nothing.
    pub fn ws_fork(&self, src: &str, ckpt: &str, new_name: &str) -> Result<Ws> {
        if !valid_name(new_name) {
            bail!("invalid workspace name {new_name:?}");
        }
        self.check_reserve()?;
        let s = self.ws(src)?;
        let stack = self.ckpt_stack(&s.id, ckpt)?;
        let id = new_id();
        let _l = self.ws_lock(&id)?;
        let tx = self.tx()?;
        Forge::assert_layers(&tx, &stack)?;
        for l in s.caches.values() {
            Forge::assert_layers(&tx, l)?;
        }
        tx.execute(
            "INSERT INTO workspaces(id, name, repo, base_commit, branch, layers, caches, state, limits, net, created, updated) VALUES(?1,?2,?3,?4,?5,?6,?7,'creating',?8,?9,?10,?10)",
            params![id, new_name, s.repo, s.base_commit, s.branch, serde_json::to_string(&stack)?, serde_json::to_string(&s.caches)?, serde_json::to_string(&s.limits)?, s.net, now()],
        )
        .map_err(|e| if e.to_string().contains("UNIQUE") { anyhow!("workspace {new_name:?} already exists") } else { e.into() })?;
        tx.commit()?;
        self.make_ws_dirs(&id)?;
        self.set_state(&id, "stopped")?;
        self.event("info", &id, "ws.fork", &format!("{new_name} from {}@{ckpt}", s.name));
        self.ws(&id)
    }
}
