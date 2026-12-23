//! Stop/start, freeze/thaw, checkpoints, restore, fork.
mod common;
use common::T;

#[test]
fn stop_start_keeps_files_and_frees_processes() {
    let t = T::new("life-stop");
    t.create("a");
    t.sh_ok("a", "echo kept > kept.txt; echo home > ~/h; echo tmp > /tmp/t; (sleep 300 >/dev/null 2>&1 &)");
    assert_eq!(t.sh_ok("a", "pgrep -c sleep"), "1");
    t.ok(&["ws", "stop", "a"]);
    assert_eq!(t.state("a"), "stopped");
    // Stopped workspaces hold no processes and no memory, only their changed files.
    assert_eq!(t.sh_ok("a", "cat kept.txt ~/h; pgrep -c sleep || true; ls /tmp | wc -l"), "kept\nhome\n0\n0");
}

#[test]
fn freeze_suspends_and_thaw_resumes_in_place() {
    let t = T::new("life-freeze");
    t.create("a");
    t.sh_ok("a", "(i=0; while true; do i=$((i+1)); echo $i > counter; sleep 0.05; done >/dev/null 2>&1 &)");
    std::thread::sleep(std::time::Duration::from_millis(400));
    t.ok(&["ws", "freeze", "a"]);
    let read = || std::fs::read_to_string(t.root.join("ws").read_dir().unwrap().next().unwrap().unwrap().path().join("upper/counter")).unwrap();
    let c1 = read();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(c1, read(), "processes ran while frozen");
    assert!(t.fail(&["ws", "exec", "a", "--", "true"]).contains("frozen"));
    t.ok(&["ws", "thaw", "a"]);
    std::thread::sleep(std::time::Duration::from_millis(400));
    assert_ne!(c1, read(), "processes did not resume");
}

#[test]
fn checkpoint_restore_roundtrip_idle_and_live() {
    let t = T::new("life-ckpt");
    t.create("a");
    t.sh_ok("a", "echo v1 > state; rm lib/f1.txt; echo one >> README; git commit -qam one");
    t.ok(&["ws", "checkpoint", "a", "c1"]); // idle: O(1) layer move
    t.sh_ok("a", "echo v2 > state; rm -rf lib; echo two >> README; git commit -qam two; git checkout -qb other");
    // Live checkpoint: a process is running and must survive it.
    t.sh_ok("a", "(sleep 300 >/dev/null 2>&1 &)");
    t.ok(&["ws", "checkpoint", "a", "c2"]);
    assert_eq!(t.sh_ok("a", "pgrep -c sleep"), "1");
    t.sh_ok("a", "echo v3 > state; echo scratch > junk");
    // Back to c1: files, deletions and git state are exactly as they were.
    t.ok(&["ws", "restore", "a", "c1"]);
    assert_eq!(t.sh_ok("a", "cat state; ls lib | wc -l; test ! -e lib/f1.txt && echo gone; git log --oneline | wc -l; git branch --show-current; git status --porcelain | grep -v state | wc -l; ls junk 2>/dev/null | wc -l"), "v1\n19\ngone\n2\nws/a\n0\n0");
    // Forward to c2 (taken live): directory deletion and branch switch are there.
    t.ok(&["ws", "restore", "a", "c2"]);
    assert_eq!(t.sh_ok("a", "cat state; test ! -e lib && echo nolib; git log --oneline | wc -l; git branch --show-current"), "v2\nnolib\n3\nother");
    // Restore never silently drops work: the replaced states were checkpointed automatically.
    let list = t.ok(&["ws", "checkpoints", "a"]);
    assert_eq!(list.matches("pre-restore-").count(), 2, "{list}");
    let auto = list.lines().find(|l| l.starts_with("pre-restore-")).unwrap().split('\t').next().unwrap().to_string();
    t.ok(&["ws", "restore", "a", &auto, "--discard"]);
    assert_eq!(t.sh_ok("a", "cat state junk"), "v3\nscratch");
    t.fail(&["ws", "checkpoint", "a", "c1"]);
    t.fail(&["ws", "restore", "a", "nope"]);
}

#[test]
fn fork_shares_layers_and_diverges() {
    let t = T::new("life-fork");
    t.create("a");
    t.sh_ok("a", "echo base > shared; dd if=/dev/urandom of=blob bs=1M count=8 2>/dev/null; git add -A; git commit -qm work");
    t.ok(&["ws", "checkpoint", "a", "p"]);
    for n in ["f1", "f2", "f3"] {
        t.ok(&["ws", "fork", "a", "p", n]);
    }
    t.sh_ok("f1", "echo f1 > shared");
    t.sh_ok("a", "echo a > shared");
    assert_eq!(t.sh_ok("f2", "cat shared; git log --oneline | wc -l; stat -c %s blob"), "base\n2\n8388608");
    assert_eq!(t.sh_ok("f1", "cat shared"), "f1");
    // Three forks of an 8 MB change cost far less than three copies.
    let du = |p: std::path::PathBuf| String::from_utf8(std::process::Command::new("du").arg("-sk").arg(p).output().unwrap().stdout).unwrap().split_whitespace().next().unwrap().parse::<u64>().unwrap();
    let ws_total = du(t.root.join("ws"));
    assert!(ws_total < 4 * 1024, "forks duplicated data: {ws_total} KB in workspace dirs");
    // The source can be destroyed; forks keep working because layers are reference-counted.
    t.ok(&["ws", "destroy", "a"]);
    t.ok(&["gc"]);
    t.doctor();
    assert_eq!(t.sh_ok("f3", "cat shared; stat -c %s blob"), "base\n8388608");
}
