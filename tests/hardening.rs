//! Attacks and failure modes found by the production audit; each test fails on the code as it
//! was before the corresponding fix.
mod common;
use common::*;
use std::process::Command;

fn script_tty(cmdline: &str) -> (i32, String) {
    // `script` gives the command a real terminal on stdin, stdout and stderr.
    let o = Command::new("script").args(["-qec", cmdline, "/dev/null"]).output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).replace('\r', ""))
}

#[test]
fn operator_terminal_never_enters_the_sandbox() {
    let t = T::new("hard-tty");
    t.create("a");
    let forge = format!("{} --root {}", bin(), t.root.display());
    // Run from a terminal: the command still sees no terminal, only pipes forge relays.
    let (code, out) = script_tty(&format!("{forge} ws exec a -- sh -c 'test -t 0; echo in=$?; test -t 1; echo out=$?; test -t 2; echo err=$?; echo relayed >&2; exit 7'"));
    assert_eq!(code, 7, "{out}");
    assert!(out.contains("in=1") && out.contains("out=1") && out.contains("err=1") && out.contains("relayed"), "{out}");
    // A process left behind holds nothing of the operator's: forge returns at once and the
    // straggler's output goes nowhere.
    let t0 = std::time::Instant::now();
    let (code, out) = script_tty(&format!("{forge} ws exec a -- sh -c '(sleep 3; echo LATE) & echo now'"));
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("now") && !out.contains("LATE"), "{out}");
    assert!(t0.elapsed().as_secs() < 3, "forge waited for a background process");
    // The same through pipes, which is how an agent driver calls forge: whoever reads forge's
    // output gets end of file when forge returns, not when the last straggler exits.
    let t0 = std::time::Instant::now();
    assert_eq!(t.sh_ok("a", "(sleep 5; echo LATE) & echo now; echo warn >&2"), "now");
    assert!(t0.elapsed().as_secs() < 4, "a background process held the caller's pipe");
    // Large output arrives complete even with a straggler holding the pipe.
    assert_eq!(t.sh_ok("a", "(sleep 5) & head -c 3000000 /dev/zero | tr '\\0' x").len(), 3_000_000);
    // With --tty the command gets a terminal, but one created for it, with job control.
    let (code, out) = script_tty(&format!("{forge} ws exec -t a -- sh -c 'test -t 0 && test -t 1 && echo has-tty; stty size >/dev/null && echo stty-ok; exit 5'"));
    assert_eq!(code, 5, "{out}");
    assert!(out.contains("has-tty") && out.contains("stty-ok"), "{out}");
    t.fail(&["ws", "exec", "-t", "a", "--", "true"]); // no terminal here: refused, not faked
}

#[test]
fn sparse_files_cannot_inflate_a_checkpoint() {
    let t = T::new("hard-sparse");
    t.create("a");
    t.sh_ok("a", "truncate -s 3G huge; printf data | dd of=huge bs=1 seek=1G conv=notrunc 2>/dev/null; setsid sleep 300 >/dev/null 2>&1 &");
    let du = |p: std::path::PathBuf| String::from_utf8(Command::new("du").arg("-sk").arg(p).output().unwrap().stdout).unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap();
    let before = du(t.root.join("l"));
    t.ok(&["ws", "checkpoint", "a", "live"]); // a process is running: this is the copying path
    assert!(t.ok(&["events"]).contains("live copy"));
    let grew = du(t.root.join("l")) - before;
    assert!(grew < 20 * 1024, "checkpoint of a 3G sparse file wrote {grew} KB");
    t.sh_ok("a", "rm huge");
    t.ok(&["ws", "restore", "a", "live", "--discard"]);
    assert_eq!(t.sh_ok("a", "stat -c %s huge; dd if=huge bs=1 skip=1G count=4 2>/dev/null"), "3221225472\ndata");
}

#[test]
fn deep_directory_trees_cannot_break_accounting_or_cleanup() {
    let t = T::new("hard-deep");
    t.set_cfg("monitor_interval_secs = 1\n");
    t.create("a");
    t.create("b");
    // 4000 levels (the kernel refuses to go much deeper): far past
    // PATH_MAX, past any recursion the host could afford.
    t.sh_ok("a", "python3 -c \"import os\nos.chdir(os.path.expanduser('~'))\nfor i in range(4000):\n    os.mkdir('d'); os.chdir('d')\nopen('leaf','w').write('x')\"");
    let show: serde_json::Value = serde_json::from_str(&t.ok(&["ws", "show", "a"])).unwrap();
    assert!(show["files_now"].as_u64().unwrap() >= 1 << 60, "depth was not detected: {}", show["files_now"]);
    let mut d = t.cmd(&["daemon"]).spawn().unwrap();
    let mut frozen = false;
    for _ in 0..40 {
        if t.state("a") == "frozen" {
            frozen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let _ = d.kill();
    let _ = d.wait();
    assert!(frozen && t.flag("a").contains("too deep"), "flag: {}", t.flag("a"));
    assert_eq!(t.sh_ok("b", "echo fine"), "fine");
    // Destroying it and emptying the trash must work, and must not crash.
    t.ok(&["ws", "destroy", "a"]);
    t.ok(&["gc"]);
    assert_eq!(std::fs::read_dir(t.root.join("trash")).unwrap().count(), 0, "trash not emptied");
    t.doctor();
}

#[test]
fn garbage_collection_never_takes_layers_from_a_running_job() {
    let t = T::new("hard-lease");
    t.set_repo_cfg("[action.slow]\nrun = \"sleep 4; mkdir out; cat lib/f1.txt > out/copy; ls lib | wc -l > out/count\"\noutputs = [\"out\"]\n");
    let first = t.hub(&["rev-parse", "HEAD"]);
    t.create("pin"); // builds the base image of the first commit
    t.ok(&["ws", "destroy", "pin"]);
    let layers = || std::fs::read_dir(t.root.join("l")).unwrap().count();
    assert_eq!(layers(), 1);
    std::thread::scope(|s| {
        let job = s.spawn(|| t.run(&["action", "run", "r", "slow", "--rev", &first]));
        std::thread::sleep(std::time::Duration::from_millis(1500));
        // While the action runs on that base: drop every base record and collect at once.
        t.ok(&["repo", "prune-bases", "r", "--keep", "0"]);
        t.ok(&["gc", "--grace", "0"]);
        assert_eq!(layers(), 1, "a layer mounted by a running job was collected");
        let o = job.join().unwrap();
        assert!(o.status.success(), "action failed: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
    });
    // Once the job is over the layer is ordinary garbage.
    t.ok(&["gc", "--grace", "0"]);
    assert_eq!(layers(), 0);
    t.doctor();
    // And everything still works from scratch.
    t.create("again");
    assert_eq!(t.sh_ok("again", "git status --porcelain | wc -l"), "0");
}

#[test]
fn host_disk_guard_freezes_everything_and_releases() {
    let t = T::new("hard-guard");
    t.create("a");
    t.sh_ok("a", "setsid sh -c 'while :; do date +%s%N > beat; sleep 0.1; done' >/dev/null 2>&1 &");
    t.set_cfg("monitor_interval_secs = 1\ndisk_reserve = \"100000T\"\n");
    let mut d = t.cmd(&["daemon"]).spawn().unwrap();
    let mut seen = false;
    for _ in 0..40 {
        if t.ok(&["events"]).contains("host.freeze") && t.state("a") == "frozen" {
            seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(seen, "disk guard did not freeze: {}", t.ok(&["events"]));
    assert!(t.flag("a").contains("host disk low"));
    // The daemon dies while everything is frozen; space comes back. Nothing may stay stuck.
    let _ = d.kill();
    let _ = d.wait();
    t.set_cfg("disk_reserve = \"1M\"\n");
    assert!(t.doctor().contains("released a host-disk freeze"));
    t.ok(&["ws", "clear", "a"]);
    assert_eq!(t.state("a"), "running");
    let b1 = t.sh_ok("a", "cat beat");
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_ne!(b1, t.sh_ok("a", "cat beat"), "workspace did not resume");
}

#[test]
fn checkpoints_can_be_removed_and_their_layers_reclaimed() {
    let t = T::new("hard-ckrm");
    t.create("a");
    t.sh_ok("a", "dd if=/dev/urandom of=blob bs=1M count=4 2>/dev/null");
    t.ok(&["ws", "checkpoint", "a", "one"]);
    t.ok(&["ws", "restore", "a", "one", "--discard"]);
    t.sh_ok("a", "echo more > more");
    t.ok(&["ws", "checkpoint", "a", "two"]);
    t.ok(&["ws", "checkpoint-rm", "a", "one"]);
    assert!(!t.ok(&["ws", "checkpoints", "a"]).contains("one"));
    t.fail(&["ws", "restore", "a", "one"]);
    t.ok(&["gc", "--grace", "0"]);
    // "two" was taken on top of "one": the data both depend on must survive.
    assert_eq!(t.sh_ok("a", "stat -c %s blob; cat more"), "4194304\nmore");
    t.ok(&["ws", "destroy", "a"]);
    t.ok(&["gc", "--grace", "0"]);
    assert_eq!(std::fs::read_dir(t.root.join("l")).unwrap().count(), 1, "only the base image should remain");
}

#[test]
fn a_store_in_a_deep_directory_works() {
    let t = T::new(&format!("hard-deep-root-{}", "x".repeat(120)));
    t.create("a");
    assert_eq!(t.sh_ok("a", "echo hi > f && cat f"), "hi");
    assert_eq!(t.state("a"), "running");
}
