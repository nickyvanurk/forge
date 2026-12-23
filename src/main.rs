//! forge: isolated copy-on-write workspaces for fleets of autonomous coding agents.
mod config;
mod door;
mod initproc;
mod integrate;
mod link;
mod monitor;
mod repo;
mod sandbox;
mod store;
mod util;
mod ws;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::path::PathBuf;
use store::Forge;
use util::*;

#[derive(Parser)]
#[command(name = "forge", version, about = "Isolated copy-on-write workspaces for fleets of coding agents")]
struct Cli {
    /// Store directory (default: $FORGE_ROOT or ~/.local/share/forge)
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    /// Machine-readable output where supported
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Manage repositories
    #[command(subcommand)]
    Repo(RepoCmd),
    /// Manage workspaces
    #[command(subcommand)]
    Ws(WsCmd),
    /// Queue a workspace's commits for merging into a protected branch
    Submit {
        ws: String,
        #[arg(long)]
        into: Option<String>,
        /// Process the queue now and report the outcome
        #[arg(long)]
        wait: bool,
    },
    /// Merge queue
    #[command(subcommand)]
    Merge(MergeCmd),
    /// Shared, deduplicated build and test actions
    #[command(subcommand)]
    Action(ActionCmd),
    /// Inside a workspace: ask the host to run a job on the current files. Without a name, list them
    Job {
        name: Option<String>,
        /// Seconds to wait for the result
        #[arg(long, default_value_t = 7200)]
        timeout: u64,
    },
    /// Reach a server inside a workspace from this computer. Prints the address, serves until stopped
    Link {
        ws: String,
        /// Port the server listens on inside the workspace
        port: u16,
        /// Address on this computer; port 0 picks a free one
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: String,
    },
    /// The workspace's end of `link`
    #[command(hide = true)]
    Dial { port: u16 },
    /// Marks that a queued job got its turn, then becomes the job
    #[command(hide = true)]
    JobStart {
        started: PathBuf,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Shared dependency and build caches
    #[command(subcommand)]
    Cache(CacheCmd),
    /// Overview of workspaces and resource use
    Status,
    /// Recent events
    Events {
        #[arg(short, default_value_t = 30)]
        n: usize,
        #[arg(long)]
        ws: Option<String>,
    },
    /// Prometheus metrics
    Metrics,
    /// Check and repair store consistency
    Doctor,
    /// Run upkeep now: prune unused base images, delete unreferenced layers, empty the trash
    Gc {
        /// Seconds a finished, unreferenced layer is kept before it is deleted
        #[arg(long, default_value_t = 300)]
        grace: i64,
    },
    /// Run the monitor, recovery and merge-queue daemon
    Daemon {
        /// Install it as a systemd user service (starts at login, restarts if it dies)
        #[arg(long)]
        install: bool,
        #[arg(long, conflicts_with = "install")]
        uninstall: bool,
    },
    /// Stop every workspace of this store (files are kept) and release its systemd slice
    Down,
    #[command(hide = true)]
    Holder {
        #[arg(long)]
        sock: Option<PathBuf>,
        #[arg(last = true)]
        cmd: Vec<String>,
    },
    #[command(hide = true)]
    InitProc {
        #[arg(long)]
        listen_fd: i32,
    },
}

#[derive(Subcommand)]
enum RepoCmd {
    /// Import a repository (local path or URL) as a new hub
    Add { name: String, source: String },
    /// Bring the hub's branches up to date with its source
    Sync { name: String },
    List,
    /// Drop base images no workspace uses, keeping the newest N
    PruneBases {
        name: String,
        #[arg(long, default_value_t = 2)]
        keep: usize,
    },
}

#[derive(Subcommand)]
enum WsCmd {
    /// Create a workspace (instant; nothing is copied)
    Create {
        name: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        rev: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        memory: Option<String>,
        /// CPU cap, e.g. 200% for two cores
        #[arg(long)]
        cpu: Option<String>,
        #[arg(long)]
        disk: Option<String>,
        #[arg(long)]
        tasks: Option<u64>,
        /// none or host
        #[arg(long)]
        net: Option<String>,
    },
    /// Run a command inside the workspace (starts it if needed)
    Exec {
        ws: String,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long = "env", short = 'e')]
        env: Vec<String>,
        #[arg(long, default_value = "/workspace")]
        cwd: String,
        /// Give the command a terminal of its own (interactive shells, editors)
        #[arg(long, short = 't')]
        tty: bool,
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    Start { ws: String },
    /// Kill every process and free all memory; files are kept
    Stop { ws: String },
    /// Suspend every process in place
    Freeze { ws: String },
    Thaw { ws: String },
    /// Lift a quota block after the cause is fixed
    Clear { ws: String },
    Destroy { ws: String },
    Checkpoint { ws: String, name: String },
    Checkpoints { ws: String },
    /// Forget a checkpoint
    CheckpointRm { ws: String, name: String },
    /// Return to a checkpoint (the replaced state is checkpointed first unless --discard)
    Restore {
        ws: String,
        checkpoint: String,
        #[arg(long)]
        discard: bool,
    },
    /// New workspace from a checkpoint of another
    Fork { ws: String, checkpoint: String, new_name: String },
    List,
    Show { ws: String },
}

#[derive(Subcommand)]
enum MergeCmd {
    /// Process the queue for a repo now
    Run { repo: String },
    List,
    Show { id: String },
}

#[derive(Subcommand)]
enum ActionCmd {
    /// Run a configured action on a hub revision or on a workspace's current state
    Run {
        repo: String,
        name: String,
        #[arg(long)]
        rev: Option<String>,
        #[arg(long)]
        ws: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Expose an action's artifacts read-only inside a workspace at /forge/artifacts/<as>
    Link {
        key: String,
        ws: String,
        #[arg(long = "as")]
        as_name: String,
    },
}

#[derive(Subcommand)]
enum CacheCmd {
    /// Build a new shared cache generation by running a script in a clean sandbox
    Warm {
        repo: String,
        #[arg(long)]
        rev: Option<String>,
        /// Allow network access (dependency downloads)
        #[arg(long)]
        net: bool,
        /// Start from empty instead of on top of the previous generation
        #[arg(long)]
        fresh: bool,
        #[arg(last = true, required = true)]
        script: Vec<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    match run_cli(cli) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("forge: {e:#}");
            std::process::exit(1);
        }
    }
}

fn pj<T: serde::Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn age(ts: i64) -> String {
    let d = (now() - ts).max(0);
    if d < 120 { format!("{d}s") } else if d < 7200 { format!("{}m", d / 60) } else if d < 172800 { format!("{}h", d / 3600) } else { format!("{}d", d / 86400) }
}

fn run_cli(cli: Cli) -> Result<i32> {
    match cli.cmd {
        Cmd::Holder { sock, cmd } => {
            if cmd.is_empty() {
                bail!("holder: no command");
            }
            sandbox::holder_main(sock, cmd)?;
            return Ok(0);
        }
        Cmd::Job { name, timeout } => return door::ask_main(name, std::time::Duration::from_secs(timeout.max(1))),
        Cmd::Dial { port } => {
            link::dial_main(port)?;
            return Ok(0);
        }
        Cmd::JobStart { started, cmd } => {
            use std::os::unix::process::CommandExt;
            std::fs::write(&started, "")?;
            return Err(std::process::Command::new(&cmd[0]).args(&cmd[1..]).exec().into());
        }
        Cmd::InitProc { listen_fd } => {
            initproc::init_main(listen_fd)?;
            return Ok(0);
        }
        _ => {}
    }
    let root = cli.root.clone().unwrap_or_else(store::default_root);
    if let Cmd::Daemon { install, uninstall } = cli.cmd {
        let f = Forge::open(&root)?;
        if install || uninstall {
            println!("{}", monitor::install_service(&f.root, &f.exe, &f.tag, uninstall)?);
            return Ok(0);
        }
        drop(f);
        monitor::daemon(&std::fs::canonicalize(&root)?)?;
        return Ok(0);
    }
    let mut f = Forge::open(&root)?;
    let json = cli.json;
    match cli.cmd {
        Cmd::Repo(c) => match c {
            RepoCmd::Add { name, source } => {
                f.repo_add(&name, &source)?;
                println!("added {name}; policy file: {}", f.repo_dir(&name).join("repo.toml").display());
            }
            RepoCmd::Sync { name } => println!("{}", f.repo_sync(&name)?),
            RepoCmd::List => {
                let mut st = f.db.prepare("SELECT name FROM repos ORDER BY name")?;
                for n in st.query_map([], |r| r.get::<_, String>(0))? {
                    let n = n?;
                    println!("{n}\t{}", f.default_branch(&n).unwrap_or_default());
                }
            }
            RepoCmd::PruneBases { name, keep } => println!("dropped {} base(s)", f.prune_bases(&name, keep)?),
        },
        Cmd::Ws(c) => match c {
            WsCmd::Create { name, repo, rev, branch, memory, cpu, disk, tasks, net } => {
                let limits = config::Limits { memory_max: memory, cpu_quota: cpu, disk, tasks_max: tasks, ..Default::default() };
                let t0 = std::time::Instant::now();
                let w = f.ws_create(ws::CreateOpts { name, repo, rev, branch, limits, net })?;
                if json {
                    pj(&w)?;
                } else {
                    println!("created {} ({}) at {} in {} ms", w.name, w.id, &w.base_commit[..12], t0.elapsed().as_millis());
                }
            }
            WsCmd::Exec { ws, timeout, env, cwd, tty, cmd } => {
                let mut e = BTreeMap::new();
                for kv in env {
                    let Some((k, v)) = kv.split_once('=') else { bail!("--env wants KEY=VALUE") };
                    e.insert(k.to_string(), v.to_string());
                }
                return f.ws_exec(&ws, &cmd, &e, &cwd, timeout.map(std::time::Duration::from_secs), tty);
            }
            WsCmd::Start { ws } => {
                f.ws_start(&ws)?;
            }
            WsCmd::Stop { ws } => f.ws_stop(&ws)?,
            WsCmd::Freeze { ws } => f.ws_freeze(&ws, "")?,
            WsCmd::Thaw { ws } => f.ws_thaw(&ws)?,
            WsCmd::Clear { ws } => f.ws_clear(&ws)?,
            WsCmd::Destroy { ws } => f.ws_destroy(&ws)?,
            WsCmd::Checkpoint { ws, name } => {
                let id = f.ws_checkpoint(&ws, &name)?;
                println!("checkpoint {name} ({id})");
            }
            WsCmd::Checkpoints { ws } => {
                for (id, name, created) in f.checkpoints(&ws)? {
                    println!("{name}\t{id}\t{} ago", age(created));
                }
            }
            WsCmd::CheckpointRm { ws, name } => f.ws_checkpoint_rm(&ws, &name)?,
            WsCmd::Restore { ws, checkpoint, discard } => f.ws_restore(&ws, &checkpoint, discard)?,
            WsCmd::Fork { ws, checkpoint, new_name } => {
                let w = f.ws_fork(&ws, &checkpoint, &new_name)?;
                println!("created {} ({})", w.name, w.id);
            }
            WsCmd::List => {
                let l = f.ws_list()?;
                if json {
                    pj(&l)?;
                } else {
                    for w in l {
                        println!("{}\t{}\t{}\t{}\t{}", w.name, w.state, w.repo, &w.base_commit[..12], w.branch);
                    }
                }
            }
            WsCmd::Show { ws } => {
                let w = f.ws(&ws)?;
                let (b, i) = f.ws_du(&w.id);
                let v = serde_json::json!({"workspace": w, "stats": f.ws_stats(&w.id), "disk_bytes_now": b, "files_now": i, "limits": f.effective_limits(&w)?, "path": f.ws_dir(&w.id)});
                pj(&v)?;
            }
        },
        Cmd::Submit { ws, into, wait } => {
            let id = f.submit(&ws, into.as_deref())?;
            if wait {
                let repo = f.submission(&id)?.repo;
                loop {
                    f.merge_run(&repo)?;
                    let s = f.submission(&id)?;
                    if s.state != "queued" && s.state != "verifying" {
                        if json {
                            pj(&s)?;
                        } else {
                            println!("{}: {} {}{}", s.id, s.state, s.detail, if s.merge_commit.is_empty() { String::new() } else { format!(" -> {}", &s.merge_commit[..12]) });
                        }
                        if s.state == "ready" && !json {
                            println!("get it with: git fetch {} {}", f.hub(&repo).display(), Forge::ready_ref(&s.id));
                        }
                        return Ok(if s.state == "merged" || s.state == "ready" { 0 } else { 2 });
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
            println!("{id}");
        }
        Cmd::Merge(c) => match c {
            MergeCmd::Run { repo } => println!("processed {}", f.merge_run(&repo)?),
            MergeCmd::List => {
                let l = f.submissions(50)?;
                if json {
                    pj(&l)?;
                } else {
                    for s in l {
                        println!("{}\t{}\t{} -> {}/{}\t{}", s.id, s.state, s.ws_name, s.repo, s.target, s.detail);
                    }
                }
            }
            MergeCmd::Show { id } => pj(&f.submission(&id)?)?,
        },
        Cmd::Link { ws, port, listen } => {
            let root = f.root.clone();
            drop(f);
            link::link_main(&root, &ws, port, &listen)?;
            return Ok(0);
        }
        Cmd::Action(c) => match c {
            ActionCmd::Run { repo, name, rev, ws, force } => {
                let src = match (rev, ws) {
                    (Some(_), Some(_)) => bail!("give --rev or --ws, not both"),
                    (_, Some(w)) => integrate::Source::Ws(w),
                    (Some(r), None) => integrate::Source::Rev(r),
                    (None, None) => integrate::Source::Rev(f.default_branch(&repo)?),
                };
                let r = f.action_run(&repo, &name, src, force)?;
                if json {
                    pj(&r)?;
                } else {
                    println!("{} exit {} {} in {} ms\nartifacts: {}\nlog: {}", r.key, r.exit_code, if r.cached { "(reused)" } else { "(ran)" }, r.dur_ms, r.artifacts.display(), r.log.display());
                }
                return Ok(if r.exit_code == 0 { 0 } else { 2 });
            }
            ActionCmd::Link { key, ws, as_name } => f.action_link(&key, &ws, &as_name)?,
        },
        Cmd::Cache(CacheCmd::Warm { repo, rev, net, fresh, script }) => {
            for (name, gen) in f.cache_warm(&repo, rev.as_deref(), &script.join(" "), net, fresh)? {
                println!("{name}: generation {gen}");
            }
        }
        Cmd::Status => {
            let l = f.ws_list()?;
            let (free, _) = fs_free(&f.root)?;
            let rows: Vec<_> = l.iter().map(|w| (w, f.ws_stats(&w.id))).collect();
            if json {
                let v: Vec<_> = rows.iter().map(|(w, s)| serde_json::json!({"name": w.name, "state": w.state, "flag": w.flag, "repo": w.repo, "disk_bytes": w.disk_bytes, "stats": s})).collect();
                pj(&serde_json::json!({"store": f.root, "free_bytes": free, "workspaces": v}))?;
            } else {
                println!("store {}  free {}  workspaces {}", f.root.display(), human(free), l.len());
                println!("{:<24} {:<9} {:>9} {:>9} {:>6} {:>9}  NOTE", "NAME", "STATE", "MEM", "DISK", "PIDS", "CPU(s)");
                for (w, s) in rows {
                    println!("{:<24} {:<9} {:>9} {:>9} {:>6} {:>9.1}  {}", w.name, w.state, human(s.memory_bytes), human(w.disk_bytes), s.pids, s.cpu_usec as f64 / 1e6, w.flag);
                }
            }
        }
        Cmd::Events { n, ws } => {
            let wsid = match ws {
                Some(w) => f.resolve_ws(&w)?,
                None => String::new(),
            };
            let mut st = f.db.prepare("SELECT ts, level, ws, kind, msg FROM (SELECT * FROM events WHERE (?1='' OR ws=?1) ORDER BY id DESC LIMIT ?2) ORDER BY id")?;
            for r in st.query_map(rusqlite::params![wsid, n as i64], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?)))? {
                let (ts, level, ws, kind, msg) = r?;
                println!("{ts}\t{level}\t{ws}\t{kind}\t{msg}");
            }
        }
        Cmd::Metrics => print!("{}", f.metrics()?),
        Cmd::Doctor => {
            let ok: String = f.db.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            if ok != "ok" {
                bail!("database integrity check failed: {ok}");
            }
            let rep = f.reconcile()?;
            if json {
                pj(&rep)?;
            } else if rep.fixed.is_empty() {
                println!("ok: nothing to repair");
            } else {
                for l in rep.fixed {
                    println!("fixed: {l}");
                }
            }
        }
        Cmd::Down => {
            let mut n = 0;
            for w in f.ws_list()? {
                if w.state == "running" || w.state == "frozen" {
                    f.ws_stop(&w.id)?;
                    n += 1;
                }
            }
            let _ = std::process::Command::new("systemctl").args(["--user", "--quiet", "--no-block", "stop", &f.slice()]).output();
            println!("stopped {n} workspace(s)");
        }
        Cmd::Gc { grace } => {
            for line in f.housekeeping()? {
                println!("{line}");
            }
            let n = f.gc_layers(grace)?;
            let t = f.empty_trash();
            println!("removed {n} layer(s), {t} trash item(s)");
        }
        Cmd::Daemon { .. } | Cmd::Holder { .. } | Cmd::InitProc { .. } | Cmd::Job { .. } | Cmd::Dial { .. } | Cmd::JobStart { .. } => unreachable!(),
    }
    Ok(0)
}
