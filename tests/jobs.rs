//! Jobs agents ask for from inside a workspace, and jobs that wait for the host's own queue.
mod common;
use common::*;
use std::process::Child;
use std::time::{Duration, Instant};

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn daemon(t: &T, ws: &str) -> Daemon {
    let d = Daemon(t.cmd(&["daemon"]).spawn().unwrap());
    let t0 = Instant::now();
    while t.sh(ws, "/forge/bin/forge job").0 != 0 {
        assert!(t0.elapsed() < Duration::from_secs(20), "the daemon never answered");
        std::thread::sleep(Duration::from_millis(100));
    }
    d
}

const JOBS: &str = "[action.check]\nrun = \"echo checking; cat lib/f0.txt; ! grep -q bad lib/f0.txt || exit 3\"\nagents = true\n[action.private]\nrun = \"true\"\n";

#[test]
fn an_agent_asks_for_the_jobs_it_may_and_no_others() {
    let t = T::new("jobs-door");
    t.set_repo_cfg(JOBS);
    t.create("a");
    t.create("b");
    let (c, _, e) = t.sh("a", "/forge/bin/forge job check");
    assert!(c != 0 && e.contains("daemon"), "without a daemon: {c} {e}");
    let d = daemon(&t, "a");

    assert_eq!(t.sh_ok("a", "/forge/bin/forge job"), "check");
    let (c, o, e) = t.sh("a", "echo mine >> lib/f0.txt; /forge/bin/forge job check");
    assert!(c == 0 && o.contains("checking") && o.contains("mine") && e.contains("(ran"), "{c} {o} {e}");
    // Another workspace with the same files gets that result; other files get their own.
    let (c, o, e) = t.sh("b", "echo mine >> lib/f0.txt; /forge/bin/forge job check");
    assert!(c == 0 && o.contains("mine") && e.contains("earlier run"), "{c} {o} {e}");
    assert_eq!(t.sh("b", "echo bad >> lib/f0.txt; /forge/bin/forge job check").0, 3);

    for name in ["private", "nope", "../check", "check --force"] {
        let (c, _, e) = t.sh("a", &format!("/forge/bin/forge job '{name}'"));
        assert!(c != 0 && e.contains("no such job"), "{name}: {c} {e}");
    }
    // Neither the socket nor its directory can be replaced from inside.
    assert_ne!(t.sh("a", "rm -f /forge/door/sock").0, 0);
    assert_ne!(t.sh("a", "touch /forge/door/x").0, 0);

    // A restarted daemon answers in sandboxes that were running all along.
    drop(d);
    let _d = daemon(&t, "a");
    assert_eq!(t.sh("a", "/forge/bin/forge job check").0, 0);
}

#[test]
fn garbage_and_silence_at_the_door_do_not_block_others() {
    let t = T::new("jobs-garbage");
    t.set_repo_cfg(JOBS);
    t.create("a");
    t.create("b");
    let _d = daemon(&t, "a");
    let py = "import socket,time\ndef c():\n s=socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect('/forge/door/sock'); return s\nfor junk in (b'\\0'*9000, b'{\"job\":\"check\",\"ws\":\"b\"}\\n', b'nonsense\\n'):\n s=c()\n try: s.sendall(junk)\n except OSError: pass\n try: assert b'bad request' in s.recv(999), junk\n except ConnectionError: pass\nquiet=[c() for _ in range(40)]\ntime.sleep(3)\n";
    std::fs::write(t.root.join("junk.py"), py).unwrap();
    std::thread::scope(|s| {
        let flood = s.spawn(|| {
            let f = std::fs::File::open(t.root.join("junk.py")).unwrap();
            t.cmd(&["ws", "exec", "a", "--timeout", "60", "--", "python3", "-"]).stdin(f).output().unwrap()
        });
        std::thread::sleep(Duration::from_secs(1));
        let t0 = Instant::now();
        assert_eq!(t.sh("b", "/forge/bin/forge job check").0, 0);
        assert!(t0.elapsed() < Duration::from_secs(20), "another workspace waited {:?}", t0.elapsed());
        let o = flood.join().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    });
    // Its own door works again once the silent connections are gone.
    assert_eq!(t.sh("a", "/forge/bin/forge job check").0, 0);
}

#[test]
fn a_job_waits_for_the_hosts_queue_but_never_for_good() {
    let t = T::new("jobs-queue");
    t.set_repo_cfg(&format!("limits.memory_max = \"1536M\"\n{JOBS}"));
    let (seen, open) = (t.root.join("seen"), t.root.join("open"));
    let queue = format!("echo \\\"$1 $2\\\" >> {}; while ! test -e {}; do sleep 0.1; done; shift 2; exec \\\"$@\\\"", seen.display(), open.display());
    t.set_cfg(&format!("max_parallel_jobs = 1\njob_wait_secs = 4\njob_command = [\"/bin/sh\", \"-c\", \"{queue}\", \"queue\", \"{{memory_gb}}\", \"{{name}}\"]\n"));

    std::thread::scope(|s| {
        let waiting = s.spawn(|| t.fail(&["action", "run", "r", "check"]));
        while !seen.exists() {
            std::thread::sleep(Duration::from_millis(50));
        }
        // New workspaces, base image included, do not stand in that line.
        std::fs::write(t.src.join("README"), "newer\n").unwrap();
        git(&t.src, &["commit", "-qam", "newer"]);
        t.ok(&["repo", "sync", "r"]);
        t.create("meanwhile");
        assert!(!waiting.is_finished(), "creating the workspace waited for the queue");
        assert!(waiting.join().unwrap().contains("never got its turn"));
    });
    assert_eq!(std::fs::read_to_string(&seen).unwrap().trim(), "1.50 r");

    std::fs::write(&open, "").unwrap();
    t.ok(&["action", "run", "r", "check"]);
    // The exit code of the job, not of the queue; and its time limit still holds.
    t.set_repo_cfg("[action.fails]\nrun = \"exit 7\"\n[action.slow]\nrun = \"sleep 60\"\ntimeout_secs = 2\n");
    for (job, code) in [("fails", 7), ("slow", 124)] {
        let o = t.run(&["--json", "action", "run", "r", job]);
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["exit_code"], code, "{job}");
    }
    // A queue that refuses is an error, not a failed job.
    t.set_cfg("job_command = [\"/bin/sh\", \"-c\", \"echo no room; exit 75\"]\n");
    assert!(t.fail(&["action", "run", "r", "fails"]).contains("no room"));
}

#[test]
fn new_shared_packages_make_old_results_stale() {
    let t = T::new("jobs-cache");
    t.set_repo_cfg("[[cache]]\nname = \"deps\"\npath = \"/workspace/build\"\n[action.check]\nrun = \"cat build/version\"\n");
    let check = || -> (bool, String) {
        let v: serde_json::Value = serde_json::from_str(&t.ok(&["--json", "action", "run", "r", "check"])).unwrap();
        (v["cached"].as_bool().unwrap(), std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap())
    };
    t.ok(&["cache", "warm", "r", "--fresh", "--", "echo one > build/version"]);
    let first = check();
    assert!(!first.0 && first.1.contains("one"), "{first:?}");
    assert!(check().0);
    t.ok(&["cache", "warm", "r", "--fresh", "--", "echo two > build/version"]);
    let after = check();
    assert!(!after.0 && after.1.contains("two"), "an old result was served for new packages: {after:?}");
}
