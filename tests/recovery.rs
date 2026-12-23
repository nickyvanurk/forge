//! Crashes, kills, interrupted operations and races.
mod common;
use common::T;
use std::sync::Arc;

#[test]
fn killed_sandbox_is_detected_and_files_survive() {
    let t = T::new("rec-kill");
    t.create("a");
    t.sh_ok("a", "echo precious > data; git add data; git commit -qm data; echo uncommitted > wip");
    // Simulate a host crash for this workspace: SIGKILL the whole cgroup behind forge's back.
    let unit = String::from_utf8(std::process::Command::new("sh").arg("-c").arg("systemctl --user list-units --plain --no-legend 'forge-*-w-*' | awk '{print $1}'").output().unwrap().stdout).unwrap();
    let id = std::fs::read_dir(t.root.join("ws")).unwrap().next().unwrap().unwrap().file_name().to_string_lossy().to_string();
    let mine = unit.lines().find(|u| u.contains(&id)).expect("unit of the workspace").to_string();
    assert!(std::process::Command::new("systemctl").args(["--user", "kill", "--signal=KILL", &mine]).status().unwrap().success());
    std::thread::sleep(std::time::Duration::from_millis(500));
    let rep = t.doctor();
    assert!(rep.contains("sandbox was gone"), "{rep}");
    assert_eq!(t.state("a"), "stopped");
    assert_eq!(t.sh_ok("a", "cat data wip; git log --oneline | wc -l; git status --porcelain | wc -l"), "precious\nuncommitted\n2\n1");
    assert!(t.ok(&["events", "--ws", "a"]).contains("ws.lost"));
    assert_eq!(t.doctor(), "ok: nothing to repair");
}

#[test]
fn interrupted_operations_recover_without_losing_data() {
    let t = T::new("rec-crash");
    t.create("keep");
    t.sh_ok("keep", "echo v1 > state");
    t.ok(&["ws", "checkpoint", "keep", "good"]);
    t.sh_ok("keep", "echo v2 > state");
    t.ok(&["ws", "stop", "keep"]);

    // Crash between recording a workspace and creating it: the half-made workspace disappears.
    t.crash("create-after-insert", &["ws", "create", "half", "--repo", "r"]);
    assert!(t.doctor().contains("half-created"));
    t.fail(&["ws", "show", "half"]);
    t.create("half"); // the name is free again

    // Crash before the checkpoint's layer move: rolled back, state intact.
    t.crash("ckpt-before-rename", &["ws", "checkpoint", "keep", "c-early"]);
    assert!(t.doctor().contains("rolled back"));
    assert_eq!(t.sh_ok("keep", "cat state"), "v2");
    t.ok(&["ws", "stop", "keep"]);

    // Crash right after the layer move: rolled forward, checkpoint usable, state intact.
    t.crash("ckpt-after-rename", &["ws", "checkpoint", "keep", "c-late"]);
    assert!(t.doctor().contains("completed interrupted checkpoint"));
    assert_eq!(t.sh_ok("keep", "cat state"), "v2");
    assert!(t.ok(&["ws", "checkpoints", "keep"]).contains("c-late"));
    t.sh_ok("keep", "echo v3 > state");

    // Crash in the middle of a restore: finishes as the requested restore, and the state it
    // replaced is still reachable through the automatic checkpoint.
    t.crash("restore-after-commit", &["ws", "restore", "keep", "good"]);
    assert!(t.doctor().contains("completed interrupted restore"));
    assert_eq!(t.sh_ok("keep", "cat state"), "v1");
    let auto = t.ok(&["ws", "checkpoints", "keep"]).lines().find(|l| l.starts_with("pre-restore-")).unwrap().split('\t').next().unwrap().to_string();
    t.ok(&["ws", "restore", "keep", &auto, "--discard"]);
    assert_eq!(t.sh_ok("keep", "cat state"), "v3");

    // Crash during destroy, at both points: the workspace ends up fully gone, nothing else is touched.
    t.crash("destroy-after-state", &["ws", "destroy", "half"]);
    assert!(t.doctor().contains("half-destroyed"));
    t.fail(&["ws", "show", "half"]);
    t.create("gone");
    t.sh_ok("gone", "true");
    t.crash("destroy-after-trash", &["ws", "destroy", "gone"]);
    t.doctor();
    t.fail(&["ws", "show", "gone"]);
    assert_eq!(std::fs::read_dir(t.root.join("ws")).unwrap().count(), 1);

    // Crash while landing a merge, after verification but before the branch moves: nothing is
    // half-applied; the submission can simply be processed again.
    let main0 = t.hub(&["rev-parse", "main"]);
    t.sh_ok("keep", "git add -A && git commit -qm work");
    let sid = t.ok(&["submit", "keep"]);
    t.crash("merge-before-cas", &["merge", "run", "r"]);
    assert_eq!(main0, t.hub(&["rev-parse", "main"]));
    t.doctor();
    t.ok(&["merge", "run", "r"]);
    assert!(t.ok(&["merge", "show", &sid]).contains("\"merged\""));
    assert_ne!(main0, t.hub(&["rev-parse", "main"]));
    assert_eq!(t.hub(&["fsck", "--connectivity-only"]), "");
    assert_eq!(t.doctor(), "ok: nothing to repair");
}

#[test]
fn interrupted_base_build_leaves_no_broken_image() {
    let t = T::new("rec-base");
    // Add a second commit upstream, sync, crash while building its base image.
    std::fs::write(t.src.join("lib/new.txt"), "new\n").unwrap();
    let g = |a: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&t.src).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(a).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap().success());
    t.create("old");
    g(&["add", "-A"]);
    g(&["commit", "-qm", "second"]);
    t.ok(&["repo", "sync", "r"]);
    t.crash("base-after-job", &["ws", "create", "w", "--repo", "r"]);
    t.doctor();
    t.create("w");
    assert_eq!(t.sh_ok("w", "cat lib/new.txt; git status --porcelain | wc -l; git log --oneline | wc -l"), "new\n0\n2");
    assert_eq!(t.sh_ok("old", "ls lib/new.txt 2>/dev/null | wc -l; git log --oneline | wc -l"), "0\n1");
}

#[test]
fn concurrent_operations_do_not_corrupt_state() {
    let t = Arc::new(T::new("rec-race"));
    // Many creators racing for one name: exactly one wins. Racing for distinct names: all win,
    // and the base image is built once.
    let hs: Vec<_> = (0..12)
        .map(|i| {
            let t = t.clone();
            std::thread::spawn(move || {
                let same = t.run(&["ws", "create", "dup", "--repo", "r"]).status.success();
                let own = t.run(&["ws", "create", &format!("w{i}"), "--repo", "r"]).status.success();
                (same, own)
            })
        })
        .collect();
    let res: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(res.iter().filter(|r| r.0).count(), 1, "duplicate name created more than once");
    assert!(res.iter().all(|r| r.1));
    assert_eq!(std::fs::read_dir(t.root.join("l")).unwrap().count(), 1, "base image built more than once");
    // Hammer one workspace with parallel execs, checkpoints, stop/start and reconcile+gc while
    // other workspaces are created and destroyed.
    let mut hs = vec![];
    for i in 0..6 {
        let t = t.clone();
        hs.push(std::thread::spawn(move || {
            for j in 0..6 {
                let (c, _, e) = t.sh("dup", &format!("echo {i}-{j} > file-{i}-{j} && sync"));
                // A concurrent stop may kill an exec; it must fail cleanly, never hang or corrupt.
                assert!(c == 0 || c == 1 || c == 137, "exec exit {c}: {e}");
            }
        }));
    }
    {
        let t = t.clone();
        hs.push(std::thread::spawn(move || {
            for j in 0..4 {
                let _ = t.run(&["ws", "checkpoint", "dup", &format!("k{j}")]);
                let _ = t.run(&["doctor"]);
                let _ = t.run(&["gc"]);
            }
        }));
    }
    {
        let t = t.clone();
        hs.push(std::thread::spawn(move || {
            for j in 0..4 {
                let n = format!("churn{j}");
                t.create(&n);
                t.sh_ok(&n, "echo x > x");
                t.ok(&["ws", "destroy", &n]);
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    t.doctor();
    // Everything every successful exec wrote is still there or in a checkpoint; all workspaces work.
    for i in 0..12 {
        assert_eq!(t.sh_ok(&format!("w{i}"), "cat README; git status --porcelain | wc -l"), "hello\n0");
    }
    let n: usize = t.sh_ok("dup", "ls file-* | wc -l").parse().unwrap();
    assert!(n >= 30, "writes lost under concurrency: only {n} of 36 files present");
    assert_eq!(t.doctor(), "ok: nothing to repair");
}

#[test]
#[ignore = "scale run: 100 workspaces; run with --ignored"]
fn hundred_workspaces() {
    let t = Arc::new(T::new("scale"));
    let n = 100;
    let t0 = std::time::Instant::now();
    t.create("w0");
    let first = t0.elapsed();
    let t1 = std::time::Instant::now();
    for i in 1..n {
        t.create(&format!("w{i}"));
    }
    let create = t1.elapsed();
    let t2 = std::time::Instant::now();
    let hs: Vec<_> = (0..10)
        .map(|k| {
            let t = t.clone();
            std::thread::spawn(move || {
                for i in (k..n).step_by(10) {
                    t.sh_ok(&format!("w{i}"), &format!("echo {i} > mine && git add mine && git commit -qm c{i} && (sleep 600 >/dev/null 2>&1 &)"));
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let start = t2.elapsed();
    let v: serde_json::Value = serde_json::from_str(&t.ok(&["--json", "status"])).unwrap();
    let wss = v["workspaces"].as_array().unwrap();
    assert_eq!(wss.iter().filter(|w| w["state"] == "running").count(), n);
    let mem: u64 = wss.iter().map(|w| w["stats"]["memory_bytes"].as_u64().unwrap()).sum();
    for i in [0, 37, 99] {
        assert_eq!(t.sh_ok(&format!("w{i}"), "cat mine; ls | wc -l; git log --oneline | wc -l"), format!("{i}\n3\n2"));
    }
    let du = |p: &str| String::from_utf8(std::process::Command::new("du").arg("-sk").arg(t.root.join(p)).output().unwrap().stdout).unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap();
    println!("SCALE first-create(with base) {:?}; {} more creates {:?} ({:.1} ms each); start+commit all {:?}", first, n - 1, create, create.as_secs_f64() * 1000.0 / (n - 1) as f64, start);
    println!("SCALE memory all sandboxes {:.1} MB ({:.2} MB each); disk layers {} KB, all workspaces {} KB ({:.0} KB each)", mem as f64 / 1e6, mem as f64 / 1e6 / n as f64, du("l"), du("ws"), du("ws") as f64 / n as f64);
}
