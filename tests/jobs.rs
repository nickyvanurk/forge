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

fn until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !ok() {
        assert!(t0.elapsed() < Duration::from_secs(secs), "not within {secs} s: {what}");
        std::thread::sleep(Duration::from_millis(200));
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

fn daemon_only(t: &T) -> Daemon {
    Daemon(t.cmd(&["daemon"]).spawn().unwrap())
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

    // A workspace made a moment ago can ask at once.
    t.create("fresh");
    assert_eq!(t.sh_ok("fresh", "/forge/bin/forge job"), "check");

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
    let queue = format!("echo \\\"$1 $2 $3\\\" >> {}; while ! test -e {}; do sleep 0.1; done; shift 3; exec \\\"$@\\\"", seen.display(), open.display());
    t.set_cfg(&format!("max_parallel_jobs = 1\njob_wait_secs = 4\njob_command = [\"/bin/sh\", \"-c\", \"{queue}\", \"queue\", \"{{memory_gb}}\", \"{{name}}\", \"{{cgroup}}\"]\n"));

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
    let asked = std::fs::read_to_string(&seen).unwrap();
    assert!(asked.starts_with("1.50 r /sys/fs/cgroup/"), "{asked}");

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

#[test]
fn caches_refill_themselves_when_what_they_are_made_from_changes() {
    let t = T::new("jobs-fill");
    t.set_repo_cfg(
        "merge = \"external\"\n[[cache]]\nname = \"deps\"\npath = \"/workspace/build\"\nfill = \"cp README build/version\"\nwhen = [\"README\"]\n\
         [[cache]]\nname = \"speed\"\npath = \"/home/agent/speed\"\nfill = \"cat build/version lib/f0.txt > ~/speed/seen\"\nhint = true\n\
         [[verify]]\nname = \"deps\"\nrun = \"cmp README build/version\"\n[action.check]\nrun = \"cat build/version\"\n",
    );
    t.create("a");
    let d = daemon_only(&t);
    let peek = |f: &str| {
        t.ok(&["ws", "stop", "a"]);
        t.sh("a", &format!("cat {f}")).1
    };
    until("the first fill", 30, || peek("~/speed/seen").contains("hello\nfile 0"));
    let run = || serde_json::from_str::<serde_json::Value>(&t.ok(&["--json", "action", "run", "r", "check", "--ws", "a"])).unwrap()["cached"].as_bool().unwrap();
    assert!(!run());

    // A commit that touches no input refills only the cache that follows the branch, and
    // results stay valid because that one is a hint.
    std::fs::write(t.src.join("lib/f0.txt"), "changed\n").unwrap();
    git(&t.src, &["commit", "-qam", "code"]);
    until("the hint follows main", 40, || peek("~/speed/seen").contains("changed"));
    assert!(run(), "a refilled hint made a valid result stale");
    drop(d);

    // The input changes while no daemon runs: the merge fills it before it verifies.
    std::fs::write(t.src.join("README"), "new packages\n").unwrap();
    git(&t.src, &["commit", "-qam", "packages"]);
    t.sh_ok("a", "echo x > new.txt; git add new.txt; git commit -qm work");
    let o = t.ok(&["--json", "submit", "a", "--wait"]);
    assert!(o.contains("\"ready\""), "{o}");
    assert!(!run(), "a result of the old packages was served");

    // A fill that fails says so and leaves the last good one in place.
    let cfg = std::fs::read_to_string(t.root.join("repos/r/repo.toml")).unwrap();
    t.set_repo_cfg(&cfg.replace("cp README build/version", "exit 9"));
    let _d = daemon_only(&t);
    until("the failure is reported", 30, || t.ok(&["events", "-n", "50"]).contains("fill cache deps"));
    assert_eq!(peek("build/version"), "new packages");
}

#[test]
fn a_quiet_workspace_gives_its_memory_back_and_goes_on() {
    if std::fs::read_to_string("/proc/swaps").unwrap().lines().count() < 2 {
        return; // nowhere to move memory to
    }
    let t = T::new("jobs-sleep");
    t.set_repo_cfg("limits.memory_max = \"200M\"\nlimits.swap_max = \"0\"\n");
    t.set_cfg("sleep_after_secs = 3\nmonitor_interval_secs = 1\n");
    t.create("a");
    let _d = daemon_only(&t);
    let anon = || -> u64 {
        let v: serde_json::Value = serde_json::from_str(&t.ok(&["ws", "show", "a"])).unwrap();
        let id = v["workspace"]["id"].as_str().unwrap().to_string();
        let o = std::process::Command::new("find").args(["/sys/fs/cgroup/user.slice", "-path", &format!("*w-{id}*/memory.stat")]).output().unwrap();
        let p = String::from_utf8_lossy(&o.stdout).trim().to_string();
        std::fs::read_to_string(p).unwrap().lines().find_map(|l| l.strip_prefix("anon ").map(|n| n.parse().unwrap())).unwrap()
    };
    // Real content, so that it is really kept: the sum is checked after waking up.
    t.sh_ok("a", "cat > /tmp/hold.py <<'P'\nimport os,time\nb=os.urandom(1<<20)*100\ns=sum(b[::4096])\nopen('/tmp/up','w').close()\nwhile not os.path.exists('/tmp/go'): time.sleep(.2)\nopen('/tmp/ok','w').write(str(s==sum(b[::4096])))\nP\nsetsid python3 /tmp/hold.py >/dev/null 2>&1 & while ! test -e /tmp/up; do sleep .1; done");
    assert!(anon() > 90 << 20);
    until("it sleeps", 20, || anon() < 20 << 20);
    t.sh_ok("a", "touch /tmp/go; while ! test -s /tmp/ok; do sleep .1; done");
    assert_eq!(t.sh_ok("a", "cat /tmp/ok"), "True");
    // The limit was lifted only for the move: too much memory still ends in a kill, not in swap.
    assert_ne!(t.sh("a", "python3 -c \"b=bytearray(400<<20); print(len(b))\"").0, 0);
}
