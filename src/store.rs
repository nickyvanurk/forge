//! The on-disk store: one SQLite database (WAL) for all metadata plus plain directories for
//! layers and workspaces. Every multi-step operation records intent in the database before it
//! touches the filesystem, so `reconcile` can finish or undo it after a crash.
use crate::config::{self, GlobalConfig, RepoConfig};
use crate::util::*;
use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

pub struct Forge {
    pub root: PathBuf,
    pub cfg: GlobalConfig,
    pub db: Connection,
    /// Six hex chars derived from the root path; namespaces systemd units per store.
    pub tag: String,
    pub exe: PathBuf,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS repos(name TEXT PRIMARY KEY, created INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS layers(id TEXT PRIMARY KEY, kind TEXT NOT NULL, state TEXT NOT NULL, created INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS bases(repo TEXT NOT NULL, commit_sha TEXT NOT NULL, layers TEXT NOT NULL, created INTEGER NOT NULL, PRIMARY KEY(repo, commit_sha));
CREATE TABLE IF NOT EXISTS workspaces(
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, repo TEXT NOT NULL, base_commit TEXT NOT NULL, branch TEXT NOT NULL,
  layers TEXT NOT NULL, caches TEXT NOT NULL DEFAULT '{}', state TEXT NOT NULL, flag TEXT NOT NULL DEFAULT '',
  limits TEXT NOT NULL DEFAULT '{}', net TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL, updated INTEGER NOT NULL,
  disk_bytes INTEGER NOT NULL DEFAULT 0, disk_inodes INTEGER NOT NULL DEFAULT 0, idle_since INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS checkpoints(id TEXT PRIMARY KEY, ws TEXT NOT NULL, name TEXT NOT NULL, layer TEXT NOT NULL, layers TEXT NOT NULL,
  state TEXT NOT NULL, created INTEGER NOT NULL, UNIQUE(ws, name));
CREATE TABLE IF NOT EXISTS cache_gens(repo TEXT NOT NULL, cache TEXT NOT NULL, gen INTEGER NOT NULL, layers TEXT NOT NULL, created INTEGER NOT NULL,
  PRIMARY KEY(repo, cache, gen));
CREATE TABLE IF NOT EXISTS submissions(id TEXT PRIMARY KEY, ws TEXT NOT NULL, ws_name TEXT NOT NULL, repo TEXT NOT NULL, target TEXT NOT NULL,
  head TEXT NOT NULL, state TEXT NOT NULL, detail TEXT NOT NULL DEFAULT '', merge_commit TEXT NOT NULL DEFAULT '', created INTEGER NOT NULL, updated INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS actions(key TEXT PRIMARY KEY, repo TEXT NOT NULL, name TEXT NOT NULL, tree TEXT NOT NULL, state TEXT NOT NULL,
  exit_code INTEGER NOT NULL DEFAULT -1, created INTEGER NOT NULL, dur_ms INTEGER NOT NULL DEFAULT 0, runs INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS events(id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, level TEXT NOT NULL, ws TEXT NOT NULL, kind TEXT NOT NULL, msg TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS events_ws ON events(ws, id);
";

pub fn default_root() -> PathBuf {
    if let Ok(r) = std::env::var("FORGE_ROOT") {
        return PathBuf::from(r);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/var/tmp".into());
    PathBuf::from(home).join(".local/share/forge")
}

impl Forge {
    pub fn open(root: &Path) -> Result<Forge> {
        fs::create_dir_all(root).with_context(|| format!("create {}", root.display()))?;
        let root = fs::canonicalize(root)?;
        if root.to_string_lossy().contains([':', ',', '\\', ' ']) {
            bail!("store path {} contains characters overlayfs mount options cannot carry", root.display());
        }
        for d in ["l", "ws", "repos", "trash", "tmp", "empty", "etc", "jobs", "artifacts", "sched", "subs"] {
            fs::create_dir_all(root.join(d))?;
        }
        let db = Connection::open(root.join("forge.db")).context("open database")?;
        db.busy_timeout(std::time::Duration::from_secs(60))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        // Create or upgrade the schema once: the version is read again under the write lock, so
        // concurrent first opens cannot collide.
        let version = |c: &Connection| c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
        if version(&db)? < 4 {
            let tx = rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
            let ver = version(&tx)?;
            if ver < 1 {
                tx.execute_batch(SCHEMA)?;
            }
            if ver < 2 {
                tx.execute_batch("ALTER TABLE submissions ADD COLUMN onto TEXT NOT NULL DEFAULT ''; PRAGMA user_version = 2;")?;
            }
            if ver < 3 {
                tx.execute_batch("ALTER TABLE cache_gens ADD COLUMN stamp TEXT NOT NULL DEFAULT ''; PRAGMA user_version = 3;")?;
            }
            if ver < 4 {
                tx.execute_batch(
                    "CREATE TABLE cache_variants(repo TEXT NOT NULL, cache TEXT NOT NULL, stamp TEXT NOT NULL, layers TEXT NOT NULL, used INTEGER NOT NULL, PRIMARY KEY(repo, cache, stamp));
                     PRAGMA user_version = 4;",
                )?;
            }
            tx.commit()?;
        }
        let cfg: GlobalConfig = config::load(&root.join("config.toml"))?;
        let tag: String = Sha256::digest(root.to_string_lossy().as_bytes()).iter().take(3).map(|b| format!("{b:02x}")).collect();
        let exe = std::env::current_exe().context("current_exe")?;
        let f = Forge { root, cfg, db, tag, exe };
        f.write_etc()?;
        Ok(f)
    }

    fn write_etc(&self) -> Result<()> {
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let files = [
            ("passwd", format!("root:x:0:0:root:/root:/usr/sbin/nologin\nagent:x:{uid}:{gid}:agent:/home/agent:/bin/bash\nnobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n")),
            ("group", format!("root:x:0:\nagent:x:{gid}:\nnogroup:x:65534:\n")),
            ("hosts", "127.0.0.1 localhost forge\n::1 localhost ip6-localhost\n".to_string()),
            ("nsswitch.conf", "passwd: files\ngroup: files\nhosts: files dns\n".to_string()),
        ];
        for (n, c) in files {
            let p = self.root.join("etc").join(n);
            if fs::read_to_string(&p).ok().as_deref() != Some(c.as_str()) {
                atomic_write(&p, c.as_bytes())?;
            }
        }
        Ok(())
    }

    /// Write transaction. Always IMMEDIATE: a deferred transaction that reads and then writes
    /// fails at once with SQLITE_BUSY under contention instead of waiting its turn.
    pub fn tx(&self) -> Result<rusqlite::Transaction<'_>> {
        Ok(rusqlite::Transaction::new_unchecked(&self.db, rusqlite::TransactionBehavior::Immediate)?)
    }

    pub fn ws_dir(&self, id: &str) -> PathBuf {
        self.root.join("ws").join(id)
    }
    pub fn layer_dir(&self, id: &str) -> PathBuf {
        self.root.join("l").join(id)
    }
    pub fn repo_dir(&self, name: &str) -> PathBuf {
        self.root.join("repos").join(name)
    }
    pub fn hub(&self, repo: &str) -> PathBuf {
        self.repo_dir(repo).join("hub.git")
    }
    pub fn slice(&self) -> String {
        format!("forge-{}.slice", self.tag)
    }
    pub fn ws_unit(&self, id: &str) -> String {
        format!("forge-{}-w-{id}.service", self.tag)
    }
    pub fn job_unit(&self, id: &str) -> String {
        format!("forge-{}-j-{id}.service", self.tag)
    }
    pub fn cgroup(&self, unit: &str) -> PathBuf {
        let uid = unsafe { libc::getuid() };
        PathBuf::from(format!("/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/forge.slice/{}/{unit}", self.slice()))
    }

    pub fn repo_cfg(&self, repo: &str) -> Result<RepoConfig> {
        config::load(&self.repo_dir(repo).join("repo.toml"))
    }
    pub fn require_repo(&self, repo: &str) -> Result<()> {
        let n: i64 = self.db.query_row("SELECT count(*) FROM repos WHERE name=?1", [repo], |r| r.get(0))?;
        if n == 0 {
            bail!("unknown repo {repo:?}");
        }
        Ok(())
    }

    pub fn event(&self, level: &str, ws: &str, kind: &str, msg: &str) {
        let _ = self.db.execute("INSERT INTO events(ts, level, ws, kind, msg) VALUES(?1,?2,?3,?4,?5)", params![now(), level, ws, kind, msg]);
    }

    /// Refuse new work when the store filesystem is nearly full.
    pub fn check_reserve(&self) -> Result<()> {
        let reserve = parse_size(&self.cfg.disk_reserve)?;
        let (low, free) = fs_low(&self.root, reserve)?;
        if low {
            bail!("store filesystem is nearly full ({} free, reserve {}, or almost out of inodes)", human(free), human(reserve));
        }
        Ok(())
    }

    // ---- layers: immutable directories used as overlay lower layers ----

    /// Reserve a layer id. The row is `pending` until `layer_ready`; reconcile removes pending leftovers.
    pub fn new_layer(&self, kind: &str) -> Result<String> {
        let id = new_id();
        self.db.execute("INSERT INTO layers(id, kind, state, created) VALUES(?1,?2,'pending',?3)", params![id, kind, now()])?;
        Ok(id)
    }

    pub fn layer_paths(&self, ids: &[String]) -> Vec<PathBuf> {
        ids.iter().map(|i| self.layer_dir(i)).collect()
    }

    /// Check inside the caller's transaction that every layer is still present, so a reference
    /// can never be created to a layer that garbage collection is removing.
    pub fn assert_layers(tx: &Connection, ids: &[String]) -> Result<()> {
        for id in ids {
            let st: Option<String> = tx.query_row("SELECT state FROM layers WHERE id=?1", [id], |r| r.get(0)).optional()?;
            if st.as_deref() != Some("ready") {
                bail!("layer {id} is not available (state {st:?})");
            }
        }
        Ok(())
    }

    fn referenced_layers(tx: &Connection) -> Result<std::collections::HashSet<String>> {
        let mut set = std::collections::HashSet::new();
        for sql in ["SELECT layers FROM workspaces", "SELECT layers FROM bases", "SELECT layers FROM checkpoints", "SELECT layers FROM cache_gens", "SELECT layers FROM cache_variants"] {
            let mut st = tx.prepare(sql)?;
            for row in st.query_map([], |r| r.get::<_, String>(0))? {
                let v: Vec<String> = serde_json::from_str(&row?).unwrap_or_default();
                set.extend(v);
            }
        }
        let mut st = tx.prepare("SELECT caches FROM workspaces")?;
        for row in st.query_map([], |r| r.get::<_, String>(0))? {
            let m: std::collections::BTreeMap<String, Vec<String>> = serde_json::from_str(&row?).unwrap_or_default();
            for v in m.into_values() {
                set.extend(v);
            }
        }
        Ok(set)
    }

    /// Layers that running jobs have mounted. A job records them in `jobs/<id>.layers` and
    /// holds `jobs/<id>.lock` for as long as it lives.
    fn leased_layers(&self) -> std::collections::HashSet<String> {
        let mut set = std::collections::HashSet::new();
        let Ok(rd) = fs::read_dir(self.root.join("jobs")) else { return set };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(id) = name.strip_suffix(".layers") else { continue };
            let lock = self.root.join("jobs").join(format!("{id}.lock"));
            let alive = lock.exists() && matches!(Flock::try_exclusive(&lock), Ok(None));
            if alive {
                if let Ok(v) = serde_json::from_str::<Vec<String>>(&fs::read_to_string(e.path()).unwrap_or_default()) {
                    set.extend(v);
                }
            }
        }
        set
    }

    /// Delete layers nothing references. A finished layer becomes referenced in the same
    /// transaction that marks it ready, so an unreferenced ready layer is garbage after a
    /// short `grace`. A layer still being built is unreferenced for as long as its build
    /// runs, so those are only collected once older than any build may take.
    pub fn gc_layers(&self, grace_secs: i64) -> Result<usize> {
        const BUILD_GRACE: i64 = 3 * 3600;
        let tx = self.tx()?;
        let mut used = Self::referenced_layers(&tx)?;
        used.extend(self.leased_layers());
        let mut dead = vec![];
        {
            let mut st = tx.prepare("SELECT id FROM layers WHERE (state='ready' AND created <= ?1) OR created <= ?2")?;
            for id in st.query_map([now() - grace_secs, now() - grace_secs.max(BUILD_GRACE)], |r| r.get::<_, String>(0))? {
                let id = id?;
                if !used.contains(&id) {
                    dead.push(id);
                }
            }
        }
        for id in &dead {
            tx.execute("DELETE FROM layers WHERE id=?1", [id])?;
        }
        tx.commit()?;
        for id in &dead {
            self.trash(&self.layer_dir(id))?;
        }
        Ok(dead.len())
    }

    /// O(1) removal: rename into trash, delete later.
    pub fn trash(&self, path: &Path) -> Result<()> {
        if fs::symlink_metadata(path).is_err() {
            return Ok(());
        }
        let dst = self.root.join("trash").join(new_id());
        fs::rename(path, &dst).with_context(|| format!("trash {}", path.display()))
    }

    pub fn empty_trash(&self) -> usize {
        let mut n = 0;
        for d in ["trash", "tmp"] {
            if let Ok(rd) = fs::read_dir(self.root.join(d)) {
                for e in rd.flatten() {
                    // tmp entries younger than an hour may belong to a live operation
                    if d == "tmp" {
                        let age = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0);
                        if age < 3600 {
                            continue;
                        }
                    }
                    if remove_tree(&e.path()).is_ok() {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    pub fn tmp_path(&self) -> PathBuf {
        self.root.join("tmp").join(new_id())
    }

    /// Take one of `max_parallel_jobs` host-wide job slots. Blocks until one is free; the slot
    /// is a file lock, so a crashed holder frees it automatically.
    pub fn job_slot(&self) -> Result<Flock> {
        let n = self.cfg.max_parallel_jobs.max(1);
        let t0 = std::time::Instant::now();
        loop {
            if t0.elapsed() > std::time::Duration::from_secs(6 * 3600) {
                bail!("no job slot became free in 6 hours");
            }
            for i in 0..n {
                if let Some(l) = Flock::try_exclusive(&self.root.join("sched").join(format!("slot-{i}")))? {
                    return Ok(l);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    pub fn lock(&self, name: &str) -> Result<Flock> {
        // Workspace operations are short (the longest copies one workspace's changes); queues
        // behind builds and merges can legitimately be long.
        let max = if name.starts_with("ws-") { 900 } else { 4 * 3600 };
        Flock::exclusive_within(&self.root.join("sched").join(format!("{name}.lock")), std::time::Duration::from_secs(max))
    }

    pub fn resolve_ws(&self, name_or_id: &str) -> Result<String> {
        self.db
            .query_row("SELECT id FROM workspaces WHERE name=?1 OR id=?1", [name_or_id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| anyhow!("no workspace {name_or_id:?}"))
    }
}
