//! Repositories. Each repo has one bare "hub" object store that holds the protected branches.
//! Sandboxes see it read-only; only forge's integration path ever writes to it.
//!
//! A *base* is an immutable checkout of one commit, stored as a stack of overlay layers: the
//! first base of a repo is a full checkout, later ones are delta layers produced by letting git
//! itself move a throwaway overlay from an existing base to the new commit. Cost and size of a
//! new base are therefore proportional to the diff, not to the repository.
use crate::config::{CacheCfg, Limits};
use crate::sandbox::{parse_bind, Overlay, Spec};
use crate::store::Forge;
use crate::util::*;
use anyhow::{bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const GIT: &str = "/usr/bin/git";
/// Marks the error of a job whose layers were collected before it could lease them; retry.
pub const LAYERS_GONE: &str = "layers were pruned before the job started";
const MAX_BASE_DEPTH: usize = 8;

pub fn ws_git_config(user: &str) -> String {
    format!(
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n\tsplitIndex = true\n\
[index]\n\tversion = 4\n[splitIndex]\n\tmaxPercentChange = 50\n\tsharedIndexExpire = never\n\
[remote \"origin\"]\n\turl = /forge/hub\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
[user]\n\tname = {user}\n\temail = {user}@forge.local\n[advice]\n\tdetachedHead = false\n"
    )
}

/// What a throwaway job sandbox is built from.
pub struct JobEnv<'a> {
    pub repo: &'a str,
    /// Overlay stack for /workspace, bottom to top.
    pub lowers: Vec<String>,
    /// Upper directory for /workspace; receives everything the job writes there.
    pub upper: PathBuf,
    /// Extra object directory (a quarantined submission) made readable at /forge/sub/objects.
    pub sub_objects: Option<PathBuf>,
    /// Cache overlays: (config, lower layers, upper dir or None for a throwaway one).
    pub caches: Vec<(CacheCfg, Vec<String>, Option<PathBuf>)>,
    pub limits: Limits,
    pub net_host: bool,
    pub timeout_secs: u64,
    pub log: PathBuf,
    /// Builds the shared checkout itself: nothing is mounted inside /workspace, so the layer
    /// holds exactly the commit.
    pub bare_workspace: bool,
}

impl Forge {
    pub fn repo_add(&self, name: &str, source: &str) -> Result<()> {
        if !valid_name(name) {
            bail!("invalid repo name {name:?}");
        }
        let dir = self.repo_dir(name);
        let known: i64 = self.db.query_row("SELECT count(*) FROM repos WHERE name=?1", [name], |r| r.get(0))?;
        if dir.exists() {
            if known == 0 && dir.join("hub.git").is_dir() {
                // A previous add was interrupted after the import was complete and durable.
                self.db.execute("INSERT OR IGNORE INTO repos(name, created) VALUES(?1, ?2)", params![name, now()])?;
                self.event("info", "", "repo.add", &format!("{name} (completed interrupted import)"));
                return Ok(());
            }
            bail!("repo {name:?} already exists");
        }
        let source = if Path::new(source).exists() { fs::canonicalize(source)?.to_string_lossy().to_string() } else { source.to_string() };
        let tmp = self.tmp_path();
        fs::create_dir_all(&tmp)?;
        let hub = tmp.join("hub.git");
        run(Command::new("git").args(["init", "-q", "--bare"]).arg(&hub))?;
        // The import is the operator's own action against their own upstream, so it runs with
        // their environment (credentials, ssh agent). Nothing from a sandbox is involved.
        run(Command::new("git").arg("-C").arg(&hub).args(["fetch", "-q", "--no-tags", &source, "+refs/heads/*:refs/heads/*"])).context("import from source")?;
        run(git(&hub).args(["config", "gc.auto", "0"]))?;
        if let Ok(head) = run_out(Command::new("git").args(["ls-remote", "--symref", &source, "HEAD"])) {
            if let Some(r) = head.lines().find_map(|l| l.strip_prefix("ref: ")).and_then(|l| l.split_whitespace().next()) {
                let _ = run(git(&hub).args(["symbolic-ref", "HEAD", r]));
            }
        }
        fs::write(tmp.join("source"), &source)?;
        fs::write(
            tmp.join("repo.toml"),
            "# Per-repository policy. Agents cannot read or change this file.\n# net = \"none\"\n# [limits]\n# memory_max = \"8G\"\n# [[cache]]\n# name = \"cargo\"\n# path = \"/home/agent/.cargo/registry\"\n# [[verify]]\n# name = \"tests\"\n# run = \"make test\"\n# [action.build]\n# run = \"make\"\n# outputs = [\"build\"]\n",
        )?;
        syncfs(&tmp)?;
        fs::rename(&tmp, &dir)?;
        fsync_dir(&self.root.join("repos"))?;
        self.db.execute("INSERT OR IGNORE INTO repos(name, created) VALUES(?1, ?2)", params![name, now()])?;
        self.event("info", "", "repo.add", &format!("{name} from {source}"));
        Ok(())
    }

    /// Whether the source repository owns the branches (`merge = "external"`).
    pub fn merges_externally(&self, name: &str) -> Result<bool> {
        match self.repo_cfg(name)?.merge.as_str() {
            "internal" => Ok(false),
            "external" => Ok(true),
            m => bail!("unknown merge mode {m:?} in repo.toml of {name} (use \"internal\" or \"external\")"),
        }
    }

    /// With `merge = "external"`, make the hub's branches equal to the source's, whatever happened
    /// there (new commits, rewritten or deleted branches), and settle submissions that landed.
    /// Does nothing for a repo whose branches forge moves itself.
    pub fn repo_follow(&self, name: &str) -> Result<()> {
        self.require_repo(name)?;
        if !self.merges_externally(name)? {
            return Ok(());
        }
        let _l = Flock::exclusive_within(&self.root.join("sched").join(format!("follow-{name}.lock")), std::time::Duration::from_secs(900))?;
        let hub = self.hub(name);
        let source = fs::read_to_string(self.repo_dir(name).join("source"))?.trim().to_string();
        // The operator's own environment (credentials), as for `repo add`; bounded, so a source
        // that does not answer or asks for a password cannot hold up whoever waits here.
        let mut c = Command::new("timeout");
        c.args(["-k", "10", "300", "git", "-C"]).arg(&hub).args(["-c", "gc.auto=0", "fetch", "-q", "--no-tags", "--prune", &source, "+refs/heads/*:refs/heads/*"]);
        run(c.env("GIT_TERMINAL_PROMPT", "0").stdin(std::process::Stdio::null())).with_context(|| format!("follow {source}"))?;
        let ready: Vec<(String, String, String)> = {
            let mut st = self.db.prepare("SELECT id, target, merge_commit FROM submissions WHERE repo=?1 AND state='ready'")?;
            let v = st.query_map([name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for (id, target, merge) in ready {
            if git(&hub).args(["merge-base", "--is-ancestor", &merge, &format!("refs/heads/{target}")]).output()?.status.success() {
                self.close_ready(name, &id, "merged")?;
                self.event("info", "", "merge.landed", &format!("{id}: in {target} of the source at {}", &merge[..12]));
            }
        }
        Ok(())
    }

    /// Bring the hub's branches up to date with the upstream source. Never drops work of forge's own.
    pub fn repo_sync(&self, name: &str) -> Result<String> {
        self.require_repo(name)?;
        if self.merges_externally(name)? {
            self.repo_follow(name)?;
            return Ok("follows the source".into());
        }
        let _l = self.lock(&format!("merge-{name}"))?;
        let source = fs::read_to_string(self.repo_dir(name).join("source"))?.trim().to_string();
        let out = Command::new("git").arg("-C").arg(self.hub(name)).args(["fetch", "--no-tags", &source, "refs/heads/*:refs/heads/*"]).output()?;
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            bail!("sync refused (upstream and hub have diverged, or fetch failed):\n{msg}");
        }
        Ok(msg)
    }

    pub fn rev(&self, repo: &str, rev: &str) -> Result<String> {
        self.require_repo(repo)?;
        if rev.starts_with('-') {
            bail!("invalid revision {rev:?}");
        }
        run_out(git(&self.hub(repo)).args(["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{rev}^{{commit}}")])).with_context(|| format!("unknown revision {rev:?} in {repo}"))
    }

    pub fn default_branch(&self, repo: &str) -> Result<String> {
        let h = run_out(git(&self.hub(repo)).args(["symbolic-ref", "--short", "HEAD"]))?;
        Ok(h)
    }

    pub fn latest_cache_gens(&self, repo: &str) -> Result<BTreeMap<String, Vec<String>>> {
        let mut m = BTreeMap::new();
        let mut st = self.db.prepare("SELECT cache, layers FROM cache_gens c WHERE repo=?1 AND gen=(SELECT max(gen) FROM cache_gens WHERE repo=c.repo AND cache=c.cache)")?;
        for r in st.query_map([repo], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (c, l) = r?;
            m.insert(c, serde_json::from_str(&l)?);
        }
        Ok(m)
    }

    /// Run a script in a throwaway sandbox. Holds a job slot and a liveness lock for its duration.
    pub fn run_in_job(&self, env: &JobEnv, script: &str) -> Result<i32> {
        let rc = self.repo_cfg(env.repo)?;
        let jid = new_id();
        let scratch = self.root.join("jobs").join(&jid);
        // Liveness lock first: reconcile treats scratch without a held lock as abandoned.
        let _alive = Flock::exclusive(&self.root.join("jobs").join(format!("{jid}.lock")))?;
        for d in ["work", "home", "tmp", "cw"] {
            fs::create_dir_all(scratch.join(d))?;
        }
        fs::create_dir_all(&env.upper)?;
        // Lease the layers this job mounts, then confirm inside a write transaction (which
        // serialises with garbage collection) that they all still exist.
        let lease = self.root.join("jobs").join(format!("{jid}.layers"));
        let mut leased: Vec<String> = env.lowers.clone();
        for (_, l, _) in &env.caches {
            leased.extend(l.iter().cloned());
        }
        fs::write(&lease, serde_json::to_string(&leased)?)?;
        let cleanup = |f: &Forge| {
            let _ = remove_tree(&scratch);
            let _ = fs::remove_file(&lease);
            let _ = fs::remove_file(f.root.join("jobs").join(format!("{jid}.lock")));
        };
        {
            let tx = self.tx()?;
            let ok = Forge::assert_layers(&tx, &leased);
            drop(tx);
            if let Err(e) = ok {
                cleanup(self);
                return Err(e.context(LAYERS_GONE));
            }
        }
        // Jobs that wait for `job_command` take no slot, or a full queue would hold up base images
        // and with them every new workspace.
        let turn = (!env.bare_workspace && !self.cfg.job_command.is_empty()).then_some(env.repo);
        let _slot = if turn.is_none() { Some(self.job_slot()?) } else { None };
        let mut overlays = vec![Overlay { dest: "/workspace".into(), lowers: self.layer_paths(&env.lowers), upper: env.upper.clone(), work: scratch.join("work") }];
        for (i, (c, lowers, upper)) in env.caches.iter().enumerate() {
            let up = match upper {
                Some(u) => u.clone(),
                None => scratch.join("cw").join(format!("u{i}")),
            };
            let work = scratch.join("cw").join(format!("w{i}"));
            fs::create_dir_all(&up)?;
            fs::create_dir_all(&work)?;
            overlays.push(Overlay { dest: c.path.clone(), lowers: self.layer_paths(lowers), upper: up, work });
        }
        let mut ro = vec![(self.hub(env.repo), "/forge/hub".to_string())];
        if let Some(s) = &env.sub_objects {
            ro.push((s.clone(), "/forge/sub/objects".into()));
        }
        for b in self.cfg.sandbox.ro_binds.iter().chain(rc.ro_binds.iter()) {
            let bind = parse_bind(b)?;
            if !(env.bare_workspace && Path::new(&bind.1).starts_with("/workspace")) {
                ro.push(bind);
            }
        }
        let rw = vec![(scratch.join("home"), "/home/agent".to_string()), (scratch.join("tmp"), "/tmp".to_string())];
        let spec = Spec {
            unit: self.job_unit(&jid),
            overlays,
            ro,
            rw,
            net_host: env.net_host,
            limits: env.limits.over(&rc.limits).over(&self.cfg.limits).over(&Limits::builtin()),
            env: rc.env.clone(),
            log: env.log.clone(),
        };
        let res = self.run_job(&spec, script, env.timeout_secs, turn);
        // The caller reads what the job wrote: nothing of the job may still be running then.
        // If it cannot be confirmed dead, leave everything for reconcile and report failure.
        self.stop_unit(&spec.unit)?;
        cleanup(self);
        res
    }

    /// Layers of the base for `commit`, building it if needed. Serialised per repo; concurrent
    /// requests for the same commit build it once.
    pub fn ensure_base(&self, repo: &str, commit: &str) -> Result<Vec<String>> {
        if !is_hex_oid(commit) {
            bail!("ensure_base needs a full commit id");
        }
        let lookup = |f: &Forge| -> Result<Option<Vec<String>>> {
            let l: Option<String> = f.db.query_row("SELECT layers FROM bases WHERE repo=?1 AND commit_sha=?2", params![repo, commit], |r| r.get(0)).optional()?;
            Ok(match l {
                Some(l) => Some(serde_json::from_str(&l)?),
                None => None,
            })
        };
        if let Some(l) = lookup(self)? {
            return Ok(l);
        }
        let _lock = self.lock(&format!("base-{repo}"))?;
        if let Some(l) = lookup(self)? {
            return Ok(l);
        }
        self.check_reserve()?;
        let hub = self.hub(repo);
        // Pin the commit so the hub can never lose objects a base depends on.
        run(git(&hub).args(["update-ref", &format!("refs/forge/base/{commit}"), commit]))?;
        let parent: Option<(String, String)> = self
            .db
            .query_row("SELECT commit_sha, layers FROM bases WHERE repo=?1 ORDER BY created DESC, rowid DESC LIMIT 1", [repo], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let parent_layers: Vec<String> = match &parent {
            Some((_, l)) => {
                let v: Vec<String> = serde_json::from_str(l)?;
                if v.len() < MAX_BASE_DEPTH { v } else { vec![] }
            }
            None => vec![],
        };
        let layer = self.new_layer("base")?;
        let dir = self.layer_dir(&layer);
        let log = self.root.join("jobs").join(format!("base-{layer}.log"));
        let script = if parent_layers.is_empty() {
            format!(
                "{GIT} init -q .\nprintf '/forge/hub/objects\\n' > .git/objects/info/alternates\ncat > .git/config <<'FORGE_EOF'\n{}FORGE_EOF\n{GIT} checkout -q -f --detach {commit}\ntest -z \"$({GIT} status --porcelain | head -1)\"\n",
                ws_git_config("agent")
            )
        } else {
            format!("{GIT} checkout -q -f --detach {commit}\n{GIT} clean -qfdx\ntest -z \"$({GIT} status --porcelain | head -1)\"\n")
        };
        let env = JobEnv {
            repo,
            lowers: parent_layers.clone(),
            upper: dir.clone(),
            sub_objects: None,
            caches: vec![],
            limits: Limits::default(),
            net_host: false,
            timeout_secs: 3600,
            log: log.clone(),
            bare_workspace: true,
        };
        let code = self.run_in_job(&env, &script)?;
        if code != 0 {
            let tail = fs::read_to_string(&log).unwrap_or_default();
            self.trash(&dir)?;
            bail!("building base for {commit} failed (exit {code}): {}", tail.trim());
        }
        let _ = fs::remove_file(&log);
        failpoint("base-after-job");
        syncfs(&dir)?;
        let mut layers = parent_layers;
        layers.push(layer.clone());
        let tx = self.tx()?;
        tx.execute("UPDATE layers SET state='ready' WHERE id=?1", [&layer])?;
        Forge::assert_layers(&tx, &layers)?;
        tx.execute("INSERT INTO bases(repo, commit_sha, layers, created) VALUES(?1,?2,?3,?4)", params![repo, commit, serde_json::to_string(&layers)?, now()])?;
        tx.commit()?;
        self.event("info", "", "base.built", &format!("{repo}@{} depth {}", &commit[..12], layers.len()));
        Ok(layers)
    }

    /// Drop bases no workspace or checkpoint stack depends on, except the newest `keep`.
    pub fn prune_bases(&self, repo: &str, keep: usize) -> Result<usize> {
        let _lock = self.lock(&format!("base-{repo}"))?;
        let mut st = self.db.prepare("SELECT commit_sha FROM bases WHERE repo=?1 ORDER BY created DESC, rowid DESC")?;
        let all: Vec<String> = st.query_map([repo], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let mut n = 0;
        for c in all.iter().skip(keep) {
            let used: i64 = self.db.query_row("SELECT count(*) FROM workspaces WHERE repo=?1 AND base_commit=?2", params![repo, c], |r| r.get(0))?;
            if used == 0 {
                self.db.execute("DELETE FROM bases WHERE repo=?1 AND commit_sha=?2", params![repo, c])?;
                let _ = git(&self.hub(repo)).args(["update-ref", "-d", &format!("refs/forge/base/{c}")]).output();
                n += 1;
            }
        }
        Ok(n)
    }

    /// Keep the hub fast: every landed merge leaves loose objects, and thousands of those
    /// slow every git command in every workspace. Packs them; never drops an object.
    pub fn repo_maintain(&self, repo: &str) -> Result<bool> {
        let hub = self.hub(repo);
        let stat = run_out(git(&hub).args(["count-objects", "-v"]))?;
        let field = |k: &str| stat.lines().find_map(|l| l.strip_prefix(k)).and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0);
        if field("count:") < 2000 && field("packs:") < 50 {
            return Ok(false);
        }
        // Not while a merge is landing; the next round will do.
        let Some(_l) = Flock::try_exclusive(&self.root.join("sched").join(format!("merge-{repo}.lock")))? else { return Ok(false) };
        run(git(&hub).args(["repack", "-d", "-q", "--geometric=2"]))?;
        run(git(&hub).args(["pack-refs", "--all"]))?;
        self.event("info", "", "repo.maintain", &format!("{repo}: packed loose objects"));
        Ok(true)
    }
}
