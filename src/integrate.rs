//! Getting work out of workspaces: collection, the merge queue, shared build actions and
//! shared cache generations.
//!
//! A workspace's repository is hostile input. forge never reads it directly. Collection asks
//! git *inside the sandbox* to write a bundle, then imports that bundle on the host into a
//! per-submission quarantine repository with full object checking. Protected branches move
//! only by compare-and-swap after the merge result passed verification in a clean sandbox.
//! With `merge = "external"` forge stops one step earlier: the verified merge commit waits in the
//! hub at `refs/forge/ready/<id>` for whoever owns the source repository to land it.
use crate::config::{JobCfg, Limits};
use crate::initproc;
use crate::repo::{JobEnv, GIT};
use crate::store::Forge;
use crate::util::*;
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_BUNDLE: u64 = 4 << 30;

#[derive(Debug, Serialize)]
pub struct Submission {
    pub id: String,
    pub ws_name: String,
    pub repo: String,
    pub target: String,
    pub head: String,
    pub state: String,
    pub detail: String,
    pub merge_commit: String,
    /// The target commit the merge was computed on and verified against. Land the merge only
    /// while the target still points here; otherwise submit again.
    pub onto: String,
    pub created: i64,
}

#[derive(Debug, Serialize)]
pub struct ActionResult {
    pub key: String,
    pub exit_code: i32,
    pub cached: bool,
    pub artifacts: PathBuf,
    pub log: PathBuf,
    pub dur_ms: i64,
}

pub enum Source {
    Rev(String),
    Ws(String),
}

impl Forge {
    pub fn sub_dir(&self, id: &str) -> PathBuf {
        self.root.join("subs").join(format!("{id}.git"))
    }
    pub fn log_path(&self, name: &str) -> PathBuf {
        let d = self.root.join("logs");
        let _ = fs::create_dir_all(&d);
        d.join(name)
    }

    /// Import a workspace's HEAD (or, with `snapshot`, its complete working state including
    /// uncommitted and untracked files) into a fresh quarantine repository.
    /// Returns (quarantine id, commit).
    pub fn collect(&self, ws_name: &str, snapshot: bool) -> Result<(String, String)> {
        let ws = self.ws_start(ws_name)?;
        let sock = self.ws_sock(&ws.id);
        let n = new_id();
        let base = &ws.base_commit;
        let script = if snapshot {
            format!(
                "export GIT_INDEX_FILE=/tmp/.forge-snap-{n}\n{GIT} read-tree HEAD\n{GIT} add -A\nT=$({GIT} write-tree)\nC=$({GIT} commit-tree $T -p HEAD -m 'forge snapshot')\n{GIT} update-ref refs/forge/snap $C\n{GIT} bundle create -q /forge/out/{n}.bundle refs/forge/snap ^{base}\n"
            )
        } else {
            format!("test \"$({GIT} rev-list --count HEAD ^{base})\" != 0 || {{ echo forge-nothing-to-submit >&2; exit 3; }}\n{GIT} bundle create -q /forge/out/{n}.bundle HEAD ^{base}\n")
        };
        let (code, _, err) = initproc::exec_capture(&sock, &["/bin/sh", "-e", "-c", &script], Duration::from_secs(900))?;
        if code == 3 && err.contains("forge-nothing-to-submit") {
            bail!("workspace {} has no commits beyond its base; nothing to submit", ws.name);
        }
        if code != 0 {
            bail!("collecting from {} failed (exit {code}): {}", ws.name, err.trim());
        }
        // The out directory is writable by the sandbox: open without following links, insist on
        // a regular file, bound the size, and work from a private copy.
        let outp = self.ws_dir(&ws.id).join("out").join(format!("{n}.bundle"));
        let f = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&outp).context("open bundle")?;
        let md = f.metadata()?;
        if !md.is_file() || md.len() > MAX_BUNDLE {
            bail!("workspace produced an invalid bundle");
        }
        let private = self.root.join("tmp").join(format!("{n}.bundle"));
        {
            let mut w = fs::File::create(&private)?;
            std::io::copy(&mut f.take(MAX_BUNDLE), &mut w)?;
        }
        let _ = fs::remove_file(&outp);
        let sub = self.sub_dir(&n);
        let res = (|| -> Result<String> {
            run(git(&self.root).args(["init", "-q", "--bare"]).arg(&sub))?;
            fs::write(sub.join("objects/info/alternates"), format!("{}\n", self.hub(&ws.repo).join("objects").display()))?;
            let refname = if snapshot { "refs/forge/snap" } else { "HEAD" };
            run(git(&sub).args(["-c", "fetch.fsckObjects=true", "-c", "transfer.fsckObjects=true", "fetch", "-q", "--no-tags"]).arg(&private).arg(format!("{refname}:refs/sub/head")))
                .context("import rejected")?;
            run_out(git(&sub).args(["rev-parse", "--verify", "refs/sub/head^{commit}"]))
        })();
        let _ = fs::remove_file(&private);
        match res {
            Ok(c) => Ok((n, c)),
            Err(e) => {
                let _ = self.trash(&sub);
                Err(e)
            }
        }
    }

    // ------------------------------------------------------------------ merge queue

    pub fn submit(&self, ws_name: &str, target: Option<&str>) -> Result<String> {
        let ws = self.ws(ws_name)?;
        let target = match target {
            Some(t) => t.to_string(),
            None => self.default_branch(&ws.repo)?,
        };
        run(git(&self.hub(&ws.repo)).args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{target}")])).with_context(|| format!("no branch {target:?} in {}", ws.repo))?;
        let (id, head) = self.collect(ws_name, false)?;
        self.db.execute(
            "INSERT INTO submissions(id, ws, ws_name, repo, target, head, state, created, updated) VALUES(?1,?2,?3,?4,?5,?6,'queued',?7,?7)",
            params![id, ws.id, ws.name, ws.repo, target, head, now()],
        )?;
        self.event("info", &ws.id, "submit", &format!("{} -> {target} ({})", &head[..12], id));
        Ok(id)
    }

    pub fn submission(&self, id: &str) -> Result<Submission> {
        self.db
            .query_row("SELECT id, ws_name, repo, target, head, state, detail, merge_commit, onto, created FROM submissions WHERE id=?1", [id], |r| {
                Ok(Submission { id: r.get(0)?, ws_name: r.get(1)?, repo: r.get(2)?, target: r.get(3)?, head: r.get(4)?, state: r.get(5)?, detail: r.get(6)?, merge_commit: r.get(7)?, onto: r.get(8)?, created: r.get(9)? })
            })
            .optional()?
            .ok_or_else(|| anyhow!("no submission {id:?}"))
    }

    pub fn submissions(&self, limit: usize) -> Result<Vec<Submission>> {
        let mut st = self.db.prepare("SELECT id FROM submissions ORDER BY created DESC, rowid DESC LIMIT ?1")?;
        let ids: Vec<String> = st.query_map([limit as i64], |r| r.get(0))?.collect::<Result<_, _>>()?;
        ids.iter().map(|i| self.submission(i)).collect()
    }

    fn sub_state(&self, id: &str, state: &str, detail: &str, merge: &str) -> Result<()> {
        self.db.execute("UPDATE submissions SET state=?2, detail=?3, merge_commit=?4, updated=?5 WHERE id=?1", params![id, state, detail, merge, now()])?;
        Ok(())
    }

    pub fn ready_ref(id: &str) -> String {
        format!("refs/forge/ready/{id}")
    }

    /// End a submission that waited in the hub, and let its merge commit go.
    pub fn close_ready(&self, repo: &str, id: &str, state: &str) -> Result<()> {
        self.db.execute("UPDATE submissions SET state=?2, updated=?3 WHERE id=?1 AND state='ready'", params![id, state, now()])?;
        run(git(&self.hub(repo)).args(["update-ref", "-d", &Self::ready_ref(id)]))?;
        Ok(())
    }

    /// Process every queued submission for `repo`, oldest first. One runner per repo at a time.
    pub fn merge_run(&self, repo: &str) -> Result<usize> {
        self.require_repo(repo)?;
        let _l = self.lock(&format!("merge-{repo}"))?;
        let mut done = 0;
        loop {
            let next: Option<String> = self.db.query_row("SELECT id FROM submissions WHERE repo=?1 AND state='queued' ORDER BY created, rowid LIMIT 1", [repo], |r| r.get(0)).optional()?;
            let Some(id) = next else { break };
            if let Err(e) = self.merge_one(&id) {
                self.sub_state(&id, "error", &format!("{e:#}"), "")?;
                self.event("error", "", "merge.error", &format!("{id}: {e:#}"));
            }
            let s = self.submission(&id)?;
            if s.state != "queued" {
                let _ = self.trash(&self.sub_dir(&id));
            }
            done += 1;
        }
        Ok(done)
    }

    fn merge_one(&self, id: &str) -> Result<()> {
        let s = self.submission(id)?;
        let (hub, sub) = (self.hub(&s.repo), self.sub_dir(id));
        if !sub.exists() {
            bail!("quarantine for submission is missing");
        }
        let rc = self.repo_cfg(&s.repo)?;
        self.repo_follow(&s.repo)?;
        // The verify steps should meet the packages of the newest target, not of an older one.
        // If that fails they still run, and tell what is missing.
        if let Err(e) = self.cache_fill(&s.repo, true, &|_, _| false) {
            self.event("error", "", "cache.fill", &format!("{}: {e:#}", s.repo));
        }
        for _attempt in 0..5 {
            let tip = run_out(git(&hub).args(["rev-parse", "--verify", &format!("refs/heads/{}", s.target)]))?;
            let is_anc = |a: &str, b: &str| git(&sub).args(["merge-base", "--is-ancestor", a, b]).output().map(|o| o.status.success()).unwrap_or(false);
            if is_anc(&s.head, &tip) {
                return self.sub_state(id, "merged", "already contained in target", &tip);
            }
            let merge = if is_anc(&tip, &s.head) {
                s.head.clone()
            } else {
                let out = git(&sub).args(["merge-tree", "--write-tree", "--name-only", "--no-messages", &tip, &s.head]).output()?;
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                let mut lines = text.lines();
                let tree = lines.next().unwrap_or("").to_string();
                match out.status.code() {
                    Some(0) => {}
                    Some(1) => {
                        let files: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();
                        self.event("warn", "", "merge.conflict", &format!("{id}: {}", files.join(", ")));
                        return self.sub_state(id, "conflict", &format!("conflicts with {} in: {}", s.target, files.join(", ")), "");
                    }
                    _ => bail!("merge-tree failed: {}", String::from_utf8_lossy(&out.stderr).trim()),
                }
                run_out(git(&sub).args(["commit-tree", &tree, "-p", &tip, "-p", &s.head, "-m", &format!("Merge workspace {} into {}\n\nforge-submission: {id}", s.ws_name, s.target)]))?
            };
            if !rc.protected_paths.is_empty() {
                let out = run(git(&sub).args(["diff", "--name-only", "--no-renames", "-z", &tip, &merge]))?;
                let changed = String::from_utf8_lossy(&out.stdout).to_string();
                let hit: Vec<&str> = changed
                    .split('\0')
                    .filter(|f| !f.is_empty())
                    .filter(|f| rc.protected_paths.iter().any(|p| *f == p.trim_end_matches('/') || f.starts_with(&format!("{}/", p.trim_end_matches('/')))))
                    .collect();
                if !hit.is_empty() {
                    self.event("warn", "", "merge.rejected", &format!("{id}: touches protected paths"));
                    return self.sub_state(id, "rejected", &format!("changes protected paths: {}", hit.join(", ")), "");
                }
            }
            run(git(&sub).args(["update-ref", "refs/sub/merge", &merge]))?;
            if !rc.verify.is_empty() {
                self.sub_state(id, "verifying", "", "")?;
                let log = self.log_path(&format!("verify-{id}.log"));
                let _ = fs::remove_file(&log);
                let mut script = String::new();
                for st in &rc.verify {
                    script.push_str(&format!("echo '=== verify: {}'\n( {}\n)\n", st.name.replace('\'', ""), st.run));
                }
                let code = self.run_at(&s.repo, &tip, Some((&sub, &merge)), &script, &rc.verify_limits, rc.verify_timeout_secs, false, &log, None)?;
                if code != 0 {
                    let why = if code == 124 { "timed out".to_string() } else { format!("exit {code}") };
                    self.event("warn", "", "merge.rejected", &format!("{id}: verification {why}"));
                    return self.sub_state(id, "rejected", &format!("verification failed ({why}); log: {}", log.display()), "");
                }
            }
            if self.merges_externally(&s.repo)? {
                run(git(&hub).args(["fetch", "-q", "--no-tags"]).arg(&sub).arg(format!("+refs/sub/merge:{}", Self::ready_ref(id))))?;
                failpoint("merge-before-ready");
                self.db.execute("UPDATE submissions SET state='ready', detail='', merge_commit=?2, onto=?3, updated=?4 WHERE id=?1", params![id, merge, tip, now()])?;
                self.event("info", "", "merge.ready", &format!("{id}: {} -> {} at {}", s.ws_name, s.target, &merge[..12]));
                // A workspace has one result per target: its newest replaces the ones before it.
                let older: Vec<String> = {
                    let mut st = self.db.prepare("SELECT o.id FROM submissions o, submissions n WHERE n.id=?1 AND o.ws=n.ws AND o.target=n.target AND o.state='ready' AND o.id<>n.id")?;
                    let v = st.query_map([id], |r| r.get(0))?.collect::<Result<_, _>>()?;
                    v
                };
                for o in older {
                    self.close_ready(&s.repo, &o, "superseded")?;
                }
                return Ok(());
            }
            // Land: copy the verified objects into the hub, then move the branch only if it
            // still points where the merge was computed from.
            run(git(&hub).args(["fetch", "-q", "--no-tags"]).arg(&sub).arg(format!("refs/sub/merge:refs/forge/landed/{id}")))?;
            failpoint("merge-before-cas");
            let cas = git(&hub).args(["update-ref", &format!("refs/heads/{}", s.target), &merge, &tip]).output()?;
            if cas.status.success() {
                let _ = run(git(&hub).args(["update-ref", "-d", &format!("refs/forge/landed/{id}")]));
                self.event("info", "", "merge.landed", &format!("{id}: {} -> {} at {}", s.ws_name, s.target, &merge[..12]));
                return self.sub_state(id, "merged", "", &merge);
            }
            // Target moved underneath us (an upstream sync): recompute against the new tip.
        }
        bail!("target branch kept moving; giving up after 5 attempts")
    }

    /// Run `script` in a clean sandbox whose /workspace is `base` (a hub commit), optionally
    /// moved to `checkout` — a commit that lives in a quarantine repository. If `keep_upper`
    /// is given, everything the job wrote to /workspace is left there for the caller.
    #[allow(clippy::too_many_arguments)]
    pub fn run_at(&self, repo: &str, base: &str, checkout: Option<(&Path, &str)>, script: &str, limits: &Limits, timeout: u64, net_host: bool, log: &Path, keep_upper: Option<&Path>) -> Result<i32> {
        // The base can be pruned between looking it up and leasing it; build it again then.
        for _ in 0..2 {
            match self.run_at_once(repo, base, checkout, script, limits, timeout, net_host, log, keep_upper) {
                Err(e) if format!("{e:#}").contains(crate::repo::LAYERS_GONE) => continue,
                r => return r,
            }
        }
        self.run_at_once(repo, base, checkout, script, limits, timeout, net_host, log, keep_upper)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_at_once(&self, repo: &str, base: &str, checkout: Option<(&Path, &str)>, script: &str, limits: &Limits, timeout: u64, net_host: bool, log: &Path, keep_upper: Option<&Path>) -> Result<i32> {
        let lowers = self.ensure_base(repo, base)?;
        let tmp_upper = self.tmp_path();
        let upper = keep_upper.map(|p| p.to_path_buf()).unwrap_or(tmp_upper);
        fs::create_dir_all(&upper)?;
        let mut full = String::new();
        let mut sub_objects = None;
        if let Some((sub, commit)) = checkout {
            let info = upper.join(".git/objects/info");
            fs::create_dir_all(&info)?;
            fs::write(info.join("alternates"), "/forge/hub/objects\n/forge/sub/objects\n")?;
            sub_objects = Some(sub.join("objects"));
            full.push_str(&format!("{GIT} checkout -q -f --detach {commit}\n"));
        }
        full.push_str(script);
        let mut gens = match checkout {
            Some((sub, commit)) => self.caches_for(repo, sub, commit)?,
            None => self.caches_for(repo, &self.hub(repo), base)?,
        };
        let caches = self.repo_cfg(repo)?.caches.into_iter().map(|c| {
            let l = gens.remove(&c.name).unwrap_or_default();
            (c, l, None)
        });
        let env = JobEnv { repo, lowers, upper: upper.clone(), sub_objects, caches: caches.collect(), limits: limits.clone(), net_host, timeout_secs: timeout, log: log.to_path_buf(), bare_workspace: false };
        let res = self.run_in_job(&env, &full);
        if keep_upper.is_none() || res.is_err() {
            let _ = self.trash(&upper);
        }
        res
    }

    // ------------------------------------------------------------------ actions

    /// Run a configured build/test action against an exact source tree, at most once.
    ///
    /// The cache key is the hash of the tree's git id, the action definition, the sandbox
    /// definition and the shared caches it runs with. The action always runs in a clean sandbox created by forge from that tree,
    /// never in an agent's own sandbox, so a result can only ever be a real build of its key:
    /// agents cannot plant results for each other. Concurrent identical requests wait for the
    /// one execution.
    pub fn action_run(&self, repo: &str, name: &str, src: Source, force: bool) -> Result<ActionResult> {
        let rc = self.repo_cfg(repo)?;
        let job: JobCfg = rc.actions.get(name).cloned().ok_or_else(|| anyhow!("repo {repo} has no action {name:?}"))?;
        let (base, checkout, tree) = match &src {
            Source::Rev(r) => {
                self.repo_follow(repo)?;
                let c = self.rev(repo, r)?;
                let t = run_out(git(&self.hub(repo)).args(["rev-parse", &format!("{c}^{{tree}}")]))?;
                (c, None, t)
            }
            Source::Ws(w) => {
                let ws = self.ws(w)?;
                if ws.repo != repo {
                    bail!("workspace {} belongs to repo {}", ws.name, ws.repo);
                }
                let (sid, c) = self.collect(w, true)?;
                let t = run_out(git(&self.sub_dir(&sid)).args(["rev-parse", &format!("{c}^{{tree}}")]))?;
                (ws.base_commit.clone(), Some((sid, c)), t)
            }
        };
        let cleanup = |f: &Forge| {
            if let Some((sid, _)) = &checkout {
                let _ = f.trash(&f.sub_dir(sid));
            }
        };
        let mut gens = match &checkout {
            Some((sid, c)) => self.caches_for(repo, &self.sub_dir(sid), c),
            None => self.caches_for(repo, &self.hub(repo), &base),
        }
        .inspect_err(|_| cleanup(self))?;
        gens.retain(|n, _| !rc.caches.iter().any(|c| c.hint && &c.name == n));
        let mut h = Sha256::new();
        for part in [repo, name, &tree, &serde_json::to_string(&job)?, &serde_json::to_string(&self.cfg.sandbox)?, &serde_json::to_string(&rc.ro_binds)?, &serde_json::to_string(&rc.env)?, &self.toolchain_fingerprint(&rc.ro_binds), &serde_json::to_string(&gens)?] {
            h.update(part.as_bytes());
            h.update([0]);
        }
        let key: String = h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect();
        let art = self.root.join("artifacts").join(&key);
        let log = self.log_path(&format!("action-{key}.log"));
        let waited_from = now_ms();
        let _l = self.lock(&format!("action-{key}"))?;
        let prev: Option<(String, i32, i64, i64)> = self.db.query_row("SELECT state, exit_code, created, dur_ms FROM actions WHERE key=?1", [&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
        if let Some((state, code, finished_ms, dur)) = prev {
            // Successes are reused forever. A failure is reused only by requests that were
            // already waiting for it, so a transient failure does not stick.
            if !force && ((state == "done" && art.exists()) || (state == "failed" && finished_ms >= waited_from)) {
                cleanup(self);
                return Ok(ActionResult { key, exit_code: code, cached: true, artifacts: art, log, dur_ms: dur });
            }
        }
        self.check_reserve()?;
        self.db.execute(
            "INSERT INTO actions(key, repo, name, tree, state, created, runs) VALUES(?1,?2,?3,?4,'running',?5,1) ON CONFLICT(key) DO UPDATE SET state='running', runs=runs+1",
            params![key, repo, name, tree, now_ms()],
        )?;
        let _ = fs::remove_file(&log);
        let upper = self.tmp_path();
        let t0 = std::time::Instant::now();
        let sub_path = checkout.as_ref().map(|(sid, c)| (self.sub_dir(sid), c.clone()));
        let res = self.run_at(repo, &base, sub_path.as_ref().map(|(p, c)| (p.as_path(), c.as_str())), &job.run, &job.limits, job.timeout_secs.unwrap_or(3600), job.net.as_deref() == Some("host"), &log, Some(&upper));
        cleanup(self);
        let dur = t0.elapsed().as_millis() as i64;
        let finish = |state: &str, code: i32| self.db.execute("UPDATE actions SET state=?2, exit_code=?3, created=?4, dur_ms=?5 WHERE key=?1", params![key, state, code, now_ms(), dur]);
        let code = match res {
            Ok(c) => c,
            Err(e) => {
                finish("failed", -1)?;
                let _ = self.trash(&upper);
                return Err(e);
            }
        };
        if code == 0 {
            let stage = self.tmp_path();
            fs::create_dir_all(&stage)?;
            for o in &job.outputs {
                let from = safe_join(&upper, o)?;
                if fs::symlink_metadata(&from).is_ok() {
                    let to = safe_join(&stage, o)?;
                    fs::create_dir_all(to.parent().unwrap())?;
                    fs::rename(&from, &to)?;
                }
            }
            syncfs(&stage)?;
            self.trash(&art)?;
            fs::rename(&stage, &art)?;
            finish("done", 0)?;
        } else {
            finish("failed", code)?;
        }
        let _ = self.trash(&upper);
        self.event(if code == 0 { "info" } else { "warn" }, "", "action", &format!("{repo}/{name} tree {} exit {code} in {dur}ms", &tree[..12]));
        Ok(ActionResult { key, exit_code: code, cached: false, artifacts: art, log, dur_ms: dur })
    }

    /// What the host contributes to a build besides the source tree: the installed packages
    /// and the toolchains bound into the sandbox. Part of every action key, so a compiler
    /// upgrade never serves artifacts built by the old one. Errs towards rebuilding.
    fn toolchain_fingerprint(&self, repo_binds: &[String]) -> String {
        use std::os::unix::fs::MetadataExt;
        let mut paths: Vec<String> = ["/var/lib/dpkg/status", "/var/lib/pacman/local", "/var/lib/rpm/rpmdb.sqlite", "/usr/lib/sysimage/rpm/rpmdb.sqlite", "/usr/bin", "/usr/lib", "/usr/local/bin"].iter().map(|s| s.to_string()).collect();
        for b in self.cfg.sandbox.ro_binds.iter().chain(repo_binds.iter()) {
            if let Ok((host, _)) = crate::sandbox::parse_bind(b) {
                paths.push(host.to_string_lossy().to_string());
            }
        }
        let mut out = String::new();
        for p in paths {
            if let Ok(md) = fs::metadata(&p) {
                out.push_str(&format!("{p}:{}:{}:{};", md.mtime(), md.mtime_nsec(), if md.is_file() { md.len() } else { 0 }));
            }
        }
        out
    }

    /// Make an action's artifacts visible in a workspace at /forge/artifacts/<name>, read-only,
    /// as hard links (no copy).
    pub fn action_link(&self, key: &str, ws_name: &str, as_name: &str) -> Result<()> {
        if !valid_name(as_name) || !key.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("invalid artifact name or key");
        }
        let ws = self.ws(ws_name)?;
        let src = self.root.join("artifacts").join(key);
        if !src.is_dir() {
            bail!("no artifacts for action {key}");
        }
        let dst = self.ws_dir(&ws.id).join("art").join(as_name);
        self.trash(&dst)?;
        let stage = self.ws_dir(&ws.id).join(format!(".art-{}", new_id()));
        link_tree(&src, &stage)?;
        fs::rename(&stage, &dst)?;
        Ok(())
    }

    // ------------------------------------------------------------------ shared caches

    /// Produce a new generation of the repo's shared caches by running `script` at `rev` in a
    /// job sandbox whose cache mounts write into fresh layers. Workspaces mount generations
    /// read-only underneath a private writable layer: they all benefit, none can alter them.
    pub fn cache_warm(&self, repo: &str, rev: Option<&str>, script: &str, net_host: bool, fresh: bool) -> Result<Vec<(String, i64)>> {
        self.cache_generation(repo, rev, script, net_host, fresh, None)
    }

    /// Refill the caches whose `fill` is due at the default branch, in the order they are
    /// configured. `inputs_only` leaves out those without `when`: they only save time.
    /// Every due cache is tried; the first error is returned.
    pub fn cache_fill(&self, repo: &str, inputs_only: bool, skip: &dyn Fn(&str, &str) -> bool) -> Result<Vec<(String, i64)>> {
        let (mut done, mut failed) = (vec![], None);
        for c in self.repo_cfg(repo)?.caches {
            let Some(fill) = &c.fill else { continue };
            if inputs_only && c.when.is_empty() {
                continue;
            }
            let stamp = self.cache_stamp(&self.hub(repo), &self.rev(repo, &self.default_branch(repo)?)?, &c)?;
            if !self.cache_due(repo, &c, &stamp)? || skip(&c.name, &stamp) {
                continue;
            }
            match self.cache_generation(repo, None, fill, c.net.as_deref() == Some("host"), true, Some(&c)) {
                Ok(v) => done.extend(v),
                Err(e) => failed = failed.or(Some(e.context(format!("fill cache {}", c.name)))),
            }
        }
        failed.map_or(Ok(done), Err)
    }

    /// What a cache's content was made from: its script, and its input files (or the commit).
    fn cache_stamp(&self, objects: &Path, commit: &str, c: &crate::config::CacheCfg) -> Result<String> {
        let mut h = Sha256::new();
        h.update(serde_json::to_string(c)?);
        if c.when.is_empty() {
            h.update(commit);
        }
        for p in &c.when {
            let id = git(objects).args(["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{commit}:{p}")]).output()?;
            h.update(p);
            h.update([0]);
            h.update(&id.stdout);
        }
        Ok(h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect())
    }

    fn cache_due(&self, repo: &str, c: &crate::config::CacheCfg, stamp: &str) -> Result<bool> {
        let last: Option<(String, i64)> =
            self.db.query_row("SELECT stamp, created FROM cache_gens WHERE repo=?1 AND cache=?2 ORDER BY gen DESC LIMIT 1", params![repo, c.name], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(match last {
            Some((s, at)) => s != stamp && (!c.when.is_empty() || now() - at >= c.every_secs as i64),
            None => true,
        })
    }

    /// The cache layers for a job on `commit` (found in the repository `objects`): the newest
    /// generation, or for a `branches` cache whose inputs differ there, a copy made from those.
    fn caches_for(&self, repo: &str, objects: &Path, commit: &str) -> Result<std::collections::BTreeMap<String, Vec<String>>> {
        let mut gens = self.latest_cache_gens(repo)?;
        for c in self.repo_cfg(repo)?.caches.iter().filter(|c| c.branches && c.fill.is_some() && !c.when.is_empty()) {
            let stamp = self.cache_stamp(objects, commit, c)?;
            if let Some(l) = self.cache_with(repo, &c.name, &stamp)? {
                gens.insert(c.name.clone(), l);
            } else {
                let l = self.cache_variant(repo, objects, commit, c, &stamp).with_context(|| format!("fill cache {} for changed {}", c.name, c.when.join(", ")))?;
                gens.insert(c.name.clone(), l);
            }
        }
        Ok(gens)
    }

    fn cache_with(&self, repo: &str, cache: &str, stamp: &str) -> Result<Option<Vec<String>>> {
        self.db.execute("UPDATE cache_variants SET used=?4 WHERE repo=?1 AND cache=?2 AND stamp=?3", params![repo, cache, stamp, now_ms()])?;
        let l: Option<String> = self
            .db
            .query_row(
                "SELECT layers FROM (SELECT layers, gen FROM cache_gens WHERE repo=?1 AND cache=?2 AND stamp=?3 UNION ALL SELECT layers, -1 FROM cache_variants WHERE repo=?1 AND cache=?2 AND stamp=?3) ORDER BY gen DESC LIMIT 1",
                params![repo, cache, stamp],
                |r| r.get(0),
            )
            .optional()?;
        Ok(l.map(|l| serde_json::from_str(&l)).transpose()?)
    }

    /// Fill a cache from the default branch with only the `when` files taken from `commit`: the
    /// result depends on nothing else in it, so whoever has the same files can share it.
    fn cache_variant(&self, repo: &str, objects: &Path, commit: &str, c: &crate::config::CacheCfg, stamp: &str) -> Result<Vec<String>> {
        let _l = self.lock(&format!("cache-{repo}-{stamp}"))?;
        if let Some(l) = self.cache_with(repo, &c.name, stamp)? {
            return Ok(l);
        }
        self.check_reserve()?;
        let rc = self.repo_cfg(repo)?;
        let lowers = self.ensure_base(repo, &self.rev(repo, &self.default_branch(repo)?)?)?;
        let upper = self.tmp_path();
        let info = upper.join(".git/objects/info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("alternates"), "/forge/hub/objects\n/forge/sub/objects\n")?;
        let mut script = String::new();
        for p in &c.when {
            let q = format!("'{}'", p.replace('\'', "'\\''"));
            script.push_str(&format!("rm -rf -- ./{q}\n"));
            if git(objects).args(["cat-file", "-e", &format!("{commit}:{p}")]).output()?.status.success() {
                script.push_str(&format!("{GIT} checkout -q {commit} -- {q}\n"));
            }
        }
        script.push_str(c.fill.as_deref().unwrap_or_default());
        let layer = self.new_layer("cache")?;
        let latest = self.latest_cache_gens(repo)?;
        let caches = rc.caches.iter().map(|o| if o.name == c.name { (o.clone(), vec![], Some(self.layer_dir(&layer))) } else { (o.clone(), latest.get(&o.name).cloned().unwrap_or_default(), None) }).collect();
        let log = self.log_path(&format!("cache-{repo}-{}.log", new_id()));
        let env = JobEnv {
            repo,
            lowers,
            upper: upper.clone(),
            sub_objects: Some(objects.join("objects")),
            caches,
            limits: rc.verify_limits.clone(),
            net_host: c.net.as_deref() == Some("host"),
            timeout_secs: 1800,
            log: log.clone(),
            bare_workspace: false,
        };
        let res = self.run_in_job(&env, &script);
        let _ = self.trash(&upper);
        if !matches!(res, Ok(0)) {
            let _ = self.trash(&self.layer_dir(&layer));
            bail!("{}; log: {}", res.map_or_else(|e| format!("{e:#}"), |code| format!("exit {code}")), log.display());
        }
        syncfs(&self.root)?;
        let stack = vec![layer];
        let tx = self.tx()?;
        tx.execute("UPDATE layers SET state='ready' WHERE id=?1", [&stack[0]])?;
        tx.execute("INSERT INTO cache_variants(repo, cache, stamp, layers, used) VALUES(?1,?2,?3,?4,?5)", params![repo, c.name, stamp, serde_json::to_string(&stack)?, now_ms()])?;
        // The four used last stay; a running job holds its own lease on the layers it mounts.
        tx.execute(
            "DELETE FROM cache_variants WHERE repo=?1 AND cache=?2 AND stamp NOT IN (SELECT stamp FROM cache_variants WHERE repo=?1 AND cache=?2 ORDER BY used DESC LIMIT 4)",
            params![repo, c.name],
        )?;
        tx.commit()?;
        self.event("info", "", "cache.variant", &format!("{repo}: {} for changed {}", c.name, c.when.join(", ")));
        Ok(stack)
    }

    /// Produce a generation of every cache, or of `only` one with the others as they are.
    fn cache_generation(&self, repo: &str, rev: Option<&str>, script: &str, net_host: bool, fresh: bool, only: Option<&crate::config::CacheCfg>) -> Result<Vec<(String, i64)>> {
        let rc = self.repo_cfg(repo)?;
        if rc.caches.is_empty() {
            bail!("repo {repo} defines no caches");
        }
        let _l = self.lock(&format!("cache-{repo}"))?;
        self.repo_follow(repo)?;
        let rev = match rev {
            Some(r) => r.to_string(),
            None => self.default_branch(repo)?,
        };
        let commit = self.rev(repo, &rev)?;
        let stamp = match only {
            Some(c) => {
                let s = self.cache_stamp(&self.hub(repo), &self.rev(repo, &self.default_branch(repo)?)?, c)?;
                if !self.cache_due(repo, c, &s)? {
                    return Ok(vec![]); // someone else filled it while this waited for the lock
                }
                s
            }
            None => String::new(),
        };
        let lowers = self.ensure_base(repo, &commit)?;
        let latest = self.latest_cache_gens(repo)?;
        let current = if fresh { Default::default() } else { latest.clone() };
        let mut caches = vec![];
        let mut new_layers = vec![];
        for c in &rc.caches {
            if only.is_some_and(|o| o.name != c.name) {
                caches.push((c.clone(), latest.get(&c.name).cloned().unwrap_or_default(), None));
                continue;
            }
            let prev: Vec<String> = current.get(&c.name).cloned().unwrap_or_default();
            if prev.len() + 1 > self.cfg.max_layers {
                bail!("cache {} has {} layers; rebuild it with --fresh", c.name, prev.len());
            }
            let layer = self.new_layer("cache")?;
            caches.push((c.clone(), prev.clone(), Some(self.layer_dir(&layer))));
            new_layers.push((c.name.clone(), prev, layer));
        }
        let log = self.log_path(&format!("cache-{repo}-{}.log", new_id()));
        let upper = self.tmp_path();
        let env = JobEnv { repo, lowers, upper: upper.clone(), sub_objects: None, caches, limits: rc.verify_limits.clone(), net_host, timeout_secs: 7200, log: log.clone(), bare_workspace: false };
        let res = self.run_in_job(&env, script);
        let _ = self.trash(&upper);
        let code = res?;
        if code != 0 {
            for (_, _, l) in &new_layers {
                let _ = self.trash(&self.layer_dir(l));
            }
            bail!("cache warm script failed (exit {code}); log: {}", log.display());
        }
        syncfs(&self.root)?;
        let mut out = vec![];
        let tx = self.tx()?;
        for (name, mut stack, layer) in new_layers {
            tx.execute("UPDATE layers SET state='ready' WHERE id=?1", [&layer])?;
            stack.push(layer);
            Forge::assert_layers(&tx, &stack)?;
            let gen: i64 = tx.query_row("SELECT coalesce(max(gen), 0) + 1 FROM cache_gens WHERE repo=?1 AND cache=?2", params![repo, name], |r| r.get(0))?;
            tx.execute("INSERT INTO cache_gens(repo, cache, gen, layers, created, stamp) VALUES(?1,?2,?3,?4,?5,?6)", params![repo, name, gen, serde_json::to_string(&stack)?, now(), stamp])?;
            // Keep the two newest generations; older ones stay alive only while a workspace still mounts them.
            tx.execute("DELETE FROM cache_gens WHERE repo=?1 AND cache=?2 AND gen < ?3", params![repo, name, gen - 1])?;
            out.push((name, gen));
        }
        tx.commit()?;
        self.event("info", "", "cache.warm", &format!("{repo}@{}: {:?}", &commit[..12], out));
        Ok(out)
    }
}
