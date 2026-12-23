//! The one thing sandboxed code may ask of the host: run a job the repository's policy allows
//! agents to ask for, on the workspace's current files.
//!
//! The daemon listens on a socket in a directory that each sandbox sees read-only at
//! /forge/door. A request is a job name and nothing else: no arguments, no paths, no
//! environment. Which workspace asks is known from the socket it came in on, never from what
//! it says. The job runs in a clean sandbox of its own and its result is shared (see
//! `action_run`), so asking for work that was already done costs nothing.
use crate::integrate::Source;
use crate::store::Forge;
use crate::util::*;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DOOR: &str = "/forge/door/sock";
const MAX_REQUEST: usize = 4096;
const MAX_LOG: u64 = 64 << 10;
/// Requests one workspace may have open at a time.
const MAX_OPEN: usize = 4;

#[derive(Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Ask {
    /// Empty: list the jobs that may be asked for.
    job: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Answer {
    error: Option<String>,
    jobs: Vec<String>,
    exit_code: i32,
    cached: bool,
    dur_ms: i64,
    /// The end of the job's output.
    log: String,
}

// ------------------------------------------------------------------ host

/// One line, bounded in size and in total time however slowly it is sent.
fn read_ask(s: &UnixStream) -> Result<Ask> {
    let until = Instant::now() + Duration::from_secs(5);
    let (mut got, mut buf, mut r) = (vec![], [0u8; 1024], s);
    while !got.contains(&b'\n') {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || got.len() > MAX_REQUEST {
            bail!("bad request");
        }
        s.set_read_timeout(Some(left))?;
        match r.read(&mut buf)? {
            0 => bail!("bad request"),
            n => got.extend_from_slice(&buf[..n]),
        }
    }
    serde_json::from_slice(&got).map_err(|_| anyhow!("bad request"))
}

fn tail(p: &Path) -> String {
    let mut v = vec![];
    if let Ok(mut f) = fs::File::open(p) {
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let _ = f.seek(SeekFrom::Start(len.saturating_sub(MAX_LOG)));
        let _ = f.take(MAX_LOG).read_to_end(&mut v);
    }
    String::from_utf8_lossy(&v).to_string()
}

fn answer(root: &Path, ws_id: &str, ask: &Ask) -> Result<Answer> {
    let f = Forge::open(root)?;
    let ws = f.ws(ws_id)?;
    let jobs: Vec<String> = f.repo_cfg(&ws.repo)?.actions.into_iter().filter(|(_, j)| j.agents).map(|(n, _)| n).collect();
    if ask.job.is_empty() {
        return Ok(Answer { jobs, ..Default::default() });
    }
    if !jobs.contains(&ask.job) {
        bail!("no such job; agents may ask for: {}", if jobs.is_empty() { "nothing".into() } else { jobs.join(", ") });
    }
    let r = f.action_run(&ws.repo, &ask.job, Source::Ws(ws.id.clone()), false)?;
    Ok(Answer { exit_code: r.exit_code, cached: r.cached, dur_ms: r.dur_ms, log: tail(&r.log), ..Default::default() })
}

fn serve(root: &Path, ws_id: &str, s: &UnixStream, open: &AtomicUsize) {
    let a = if open.load(Ordering::SeqCst) > MAX_OPEN {
        Err(anyhow!("this workspace already has {MAX_OPEN} requests open; wait for one to finish"))
    } else {
        read_ask(s).and_then(|ask| answer(root, ws_id, &ask))
    };
    let a = a.unwrap_or_else(|e| Answer { error: Some(format!("{e:#}")), ..Default::default() });
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    let mut w = s;
    let _ = w.write_all(&serde_json::to_vec(&a).unwrap_or_default());
}

fn listen(dir: &Path) -> Result<UnixListener> {
    let p = dir.join("sock");
    let _ = fs::remove_file(&p);
    let l = with_short_path(&p, |p| UnixListener::bind(p))?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// Answer the requests of every workspace of the store. Runs on a daemon thread, for good.
pub fn serve_all(root: &Path) {
    let mut doors: HashMap<String, (UnixListener, Arc<AtomicUsize>)> = HashMap::new();
    loop {
        let ids: Option<Vec<String>> = Forge::open(root).and_then(|f| f.ws_list()).ok().map(|v| v.into_iter().map(|w| w.id).collect());
        if let Some(ids) = ids {
            doors.retain(|id, _| ids.contains(id));
            for id in ids {
                let dir = root.join("ws").join(&id).join("door");
                if !doors.contains_key(&id) && dir.is_dir() {
                    match listen(&dir) {
                        Ok(l) => drop(doors.insert(id, (l, Arc::default()))),
                        Err(e) => eprintln!("door of {id}: {e:#}"),
                    }
                }
            }
        }
        // Look for new workspaces once a second; answer requests as they come.
        let until = Instant::now() + Duration::from_secs(1);
        while let Some(left) = until.checked_duration_since(Instant::now()).filter(|d| d.as_millis() > 0) {
            let mut p: Vec<libc::pollfd> = doors.values().map(|(l, _)| libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
            if unsafe { libc::poll(p.as_mut_ptr(), p.len() as _, left.as_millis() as i32) } <= 0 {
                continue;
            }
            for (id, (l, open)) in &doors {
                // One per round, and none beyond twice the limit: a flood waits in its own
                // socket's backlog and costs the host no threads.
                if open.load(Ordering::SeqCst) >= 2 * MAX_OPEN {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let Ok((s, _)) = l.accept() else { continue };
                let _ = s.set_nonblocking(false);
                open.fetch_add(1, Ordering::SeqCst);
                let (root, id, open) = (root.to_path_buf(), id.clone(), open.clone());
                std::thread::spawn(move || {
                    serve(&root, &id, &s, &open);
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        }
    }
}

// ------------------------------------------------------------------ sandbox

/// `forge job`, run by the agent. Exits with the job's own code.
pub fn ask_main(job: Option<String>, timeout: Duration) -> Result<i32> {
    // The daemon finds a new workspace within a second or two, and may be restarting.
    let t0 = Instant::now();
    let s = loop {
        match UnixStream::connect(DOOR) {
            Err(_) if t0.elapsed() < Duration::from_secs(8) => std::thread::sleep(Duration::from_millis(100)),
            r => break r,
        }
    };
    let s = s.context("cannot reach forge on the host: this works only inside a workspace, while the forge daemon runs")?;
    let mut line = serde_json::to_vec(&Ask { job: job.clone().unwrap_or_default() })?;
    line.push(b'\n');
    (&s).write_all(&line)?;
    s.set_read_timeout(Some(timeout))?;
    let mut got = vec![];
    (&s).read_to_end(&mut got).with_context(|| format!("no answer within {} s", timeout.as_secs()))?;
    let a: Answer = serde_json::from_slice(&got).map_err(|_| anyhow!("forge stopped before it answered; ask again"))?;
    if let Some(e) = a.error {
        bail!("{e}");
    }
    let Some(job) = job else {
        a.jobs.iter().for_each(|j| println!("{j}"));
        return Ok(0);
    };
    print!("{}", a.log);
    eprintln!("forge: {job} exit {} ({} in {} ms)", a.exit_code, if a.cached { "same files as an earlier run, which took its result" } else { "ran" }, a.dur_ms);
    Ok(a.exit_code)
}
