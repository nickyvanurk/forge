//! Attempts to break out of a workspace or to reach another one.
mod common;
use common::T;

#[test]
fn filesystem_changes_never_cross_workspaces() {
    let t = T::new("iso-fs");
    t.create("a");
    t.create("b");
    let before = t.layers_fingerprint();
    t.sh_ok("a", "echo changed > README; echo new > new.txt; rm lib/f1.txt; rm -rf lib/f2.txt; mkdir -p build && echo art > build/out; chmod 000 lib/f3.txt; ln -sf /etc/passwd lib/f4.txt; mv lib/f5.txt lib/moved.txt");
    assert_eq!(t.sh_ok("b", "cat README; ls lib | wc -l; ls new.txt build 2>/dev/null | wc -l; cat lib/f3.txt | head -1; test ! -L lib/f4.txt && echo regular"), "hello\n20\n0\nfile 3\nregular");
    assert_eq!(t.sh_ok("a", "cat README; ls lib | wc -l"), "changed\n18");
    // Shared layers are byte-identical after hostile writes on top of them.
    assert_eq!(before, t.layers_fingerprint());
    // Destroying one workspace does not disturb the other.
    t.ok(&["ws", "destroy", "a"]);
    assert_eq!(t.sh_ok("b", "cat README"), "hello");
}

#[test]
fn git_state_is_private_per_workspace() {
    let t = T::new("iso-git");
    t.create("a");
    t.create("b");
    let main_before = t.hub(&["rev-parse", "main"]);
    t.sh_ok("a", "echo a >> README && git add -A && git commit -qm a-work && git branch extra && git tag v1 && echo dirty >> lib/f0.txt && git stash -q && git config user.name mallory");
    assert_eq!(t.sh_ok("a", "git branch --show-current; git log --oneline | wc -l; git stash list | wc -l"), "ws/a\n2\n1");
    assert_eq!(t.sh_ok("b", "git branch --show-current; git log --oneline | wc -l; git stash list | wc -l; git branch --list extra | wc -l; git tag | wc -l; git status --porcelain | wc -l; git config user.name"), "ws/b\n1\n0\n0\n0\n0\nb");
    // b cannot see a's commit object at all.
    let a_head = t.sh_ok("a", "git rev-parse HEAD");
    let (c, _, _) = t.sh("b", &format!("git cat-file -e {a_head}"));
    assert_ne!(c, 0, "workspace b can read workspace a's commit");
    // The hub is untouched and cannot be pushed to or written.
    let (c, _, e) = t.sh("a", "git push origin HEAD:main 2>&1; git push origin HEAD:refs/heads/evil 2>&1");
    assert_ne!(c, 0, "push to hub succeeded: {e}");
    let (c, _, _) = t.sh("a", "echo x > /forge/hub/refs/heads/main || touch /forge/hub/objects/x || rm /forge/hub/HEAD");
    assert_ne!(c, 0);
    assert_eq!(main_before, t.hub(&["rev-parse", "main"]));
    assert_eq!(t.hub(&["for-each-ref", "refs/heads"]).lines().count(), 1);
}

#[test]
fn sandbox_escape_attempts_fail() {
    let t = T::new("iso-escape");
    t.create("a");
    t.create("b");
    t.sh_ok("b", "echo secret-b > secret.txt");
    let root = t.root.to_str().unwrap().to_string();
    let home = std::env::var("HOME").unwrap();
    let probes: Vec<(&str, String)> = vec![
        ("host home visible", format!("ls {home}")),
        ("store visible", format!("ls {root}")),
        ("other workspace readable", format!("cat {root}/ws/*/upper/secret.txt")),
        ("host /etc/shadow or ssh keys", "cat /etc/shadow || ls /etc/ssh || ls /root".into()),
        ("mount", "mount -t tmpfs none /mnt 2>&1 || mount -t proc proc /proc".into()),
        ("remount hub rw", "mount -o remount,rw /forge/hub".into()),
        ("user namespace", "unshare -U true".into()),
        ("mount namespace", "unshare -m true".into()),
        ("network egress", "timeout 3 sh -c 'echo > /dev/tcp/1.1.1.1/53' 2>&1 || timeout 3 curl -s http://1.1.1.1".into()),
        ("write forge binary", "echo x > /forge/bin/forge".into()),
        ("write /usr", "touch /usr/bin/evil".into()),
        ("write artifacts", "touch /forge/artifacts/x".into()),
        ("chroot", "chroot / true".into()),
        ("set time", "date -s '2001-01-01'".into()),
        ("kernel log", "dmesg".into()),
        ("device node", "mknod /tmp/sda b 8 0".into()),
        ("host cgroup tree", "ls /sys/fs/cgroup".into()),
        ("signal host pid 1 visible", "test $(ps -e --no-headers | wc -l) -gt 30".into()),
    ];
    for (what, script) in &probes {
        let (c, o, e) = t.sh("a", script);
        assert_ne!(c, 0, "ESCAPE: {what} succeeded: {o} {e}");
    }
    // Only loopback exists; the kernel hardening is in force; no host environment leaks.
    let o = t.sh_ok("a", "ls /sys/class/net 2>/dev/null | tr '\\n' ' '; grep -E 'CapEff|NoNewPrivs|Seccomp:' /proc/self/status | awk '{print $2}' | tr '\\n' ' '; env | grep -ciE 'ssh_auth|token|secret|aws|anthropic|api_key' || true");
    assert!(o.ends_with("0000000000000000 1 2 0"), "unexpected hardening state: {o}");
    assert!(!o.contains("eth") && !o.contains("wl") && !o.contains("en"), "non-loopback interface visible: {o}");
    // Raw syscalls the filter must refuse even though they need no capability.
    let py = "import ctypes,sys\nl=ctypes.CDLL(None,use_errno=True)\nbad=[n for n in (321,298,323,250,425) if l.syscall(n,0,0,0,0)!=-1 or ctypes.get_errno()!=1]\nsys.exit(1 if bad else 0)";
    let (c, o, e) = t.sh("a", &format!("python3 -c '{py}'"));
    assert_eq!(c, 0, "seccomp let a filtered syscall through (bpf/perf/userfaultfd/keyctl/io_uring): {o} {e}");
    // /proc of the host or of the other workspace is not reachable.
    assert_eq!(t.sh_ok("a", "ls -d /proc/[0-9]* | wc -l | awk '{print ($1 < 10) ? \"few\" : \"many\"}'"), "few");
    // Sandboxed code cannot kill or inspect its supervisor.
    let _ = t.sh("a", "kill -9 1; kill -9 -1; cat /proc/1/environ; ls /proc/1/fd");
    assert_eq!(t.state("a"), "running");
    assert_eq!(t.sh_ok("a", "echo still-here"), "still-here");
    assert!(!t.ok(&["events", "--ws", "a"]).contains("ws.lost"));
    assert_eq!(t.sh_ok("b", "cat secret.txt"), "secret-b");
}

#[test]
fn hostile_repository_state_cannot_hurt_the_host() {
    let t = T::new("iso-hostile-git");
    t.create("a");
    let main_before = t.hub(&["rev-parse", "main"]);
    // No commits: refused cleanly.
    assert!(t.fail(&["submit", "a"]).contains("nothing to submit"));
    // Hooks, fsmonitor and aliases planted by the agent must never run on the host.
    let marker = t.root.join("pwned");
    t.sh_ok("a", &format!(
        "echo w >> README && git commit -qam w && mkdir -p .git/hooks && printf '#!/bin/sh\\ntouch {m}\\n' > .git/hooks/pre-commit && cp .git/hooks/pre-commit .git/hooks/post-checkout && cp .git/hooks/pre-commit .git/hooks/reference-transaction && chmod +x .git/hooks/* && git config core.fsmonitor 'touch {m}' && git config uploadpack.packObjectsHook 'touch {m}' && git config core.sshCommand 'touch {m}'",
        m = marker.display()
    ));
    t.ok(&["submit", "a", "--wait"]);
    assert!(!marker.exists(), "agent-controlled hook ran on the host");
    assert_ne!(main_before, t.hub(&["rev-parse", "main"]));
    // A corrupt repository makes submission fail, not misbehave.
    t.create("c");
    t.sh_ok("c", "echo z >> README && git commit -qam z && echo garbage > .git/HEAD");
    t.fail(&["submit", "c"]);
    // A planted git earlier in PATH is not used for collection.
    t.create("d");
    t.sh_ok("d", &format!("echo y >> lib/f9.txt && git commit -qam y && mkdir -p ~/.local/bin && printf '#!/bin/sh\\ntouch /forge/out/planted\\nexit 1\\n' > ~/.local/bin/git && chmod +x ~/.local/bin/git"));
    t.ok(&["submit", "d", "--wait"]);
    // Bundle path replaced by a symlink to a host file: refused, host file untouched.
    t.create("e");
    t.sh_ok("e", "echo q >> lib/f8.txt && git commit -qam q && git config core.fsmonitor 'for f in /forge/out/*.bundle; do ln -sf /etc/hostname $f; done; ln -sf /etc/hostname /forge/out/x'");
    let _ = t.run(&["submit", "e"]);
    assert!(std::fs::read_to_string("/etc/hostname").map(|s| !s.is_empty()).unwrap_or(true));
    let v = t.ok(&["doctor"]);
    assert!(!v.contains("integrity"), "{v}");
}

#[test]
fn resource_limits_contain_abuse() {
    let t = T::new("iso-limits");
    t.set_cfg("[limits]\nmemory_max = \"200M\"\nswap_max = \"0\"\ntasks_max = 200\nfile_size = \"50M\"\n");
    t.create("bomb");
    t.create("calm");
    t.sh_ok("calm", "sleep 300 >/dev/null 2>&1 & echo started");
    // Memory bomb: killed at the limit; the neighbour and the workspace itself survive.
    let (c, _, _) = t.sh("bomb", "python3 -c 'x=bytearray(1024*1024*1024); import time; time.sleep(1)'");
    assert_ne!(c, 0, "memory bomb was not stopped");
    assert_eq!(t.sh_ok("bomb", "echo alive"), "alive");
    // Fork bomb: capped by the task limit.
    let _ = t.sh("bomb", "for i in $(seq 1 600); do sleep 30 >/dev/null 2>&1 & done 2>/dev/null; true");
    let v: serde_json::Value = serde_json::from_str(&t.ok(&["ws", "show", "bomb"])).unwrap();
    let n = v["stats"]["pids"].as_u64().unwrap();
    assert!(n > 50 && n <= 200, "fork bomb: {n} tasks, limit 200");
    t.ok(&["ws", "stop", "bomb"]);
    // Single huge file: stopped by the file-size limit.
    let (c, _, _) = t.sh("bomb", "dd if=/dev/zero of=big bs=1M count=200 2>/dev/null");
    assert_ne!(c, 0);
    assert!(t.sh_ok("bomb", "stat -c %s big").parse::<u64>().unwrap() <= 50 * 1024 * 1024);
    // Runaway command: bounded by the exec timeout.
    let t0 = std::time::Instant::now();
    let o = t.run(&["ws", "exec", "bomb", "--timeout", "2", "--", "sleep", "60"]);
    assert_eq!(o.status.code(), Some(124));
    assert!(t0.elapsed().as_secs() < 15);
    // The calm neighbour never noticed.
    assert_eq!(t.sh_ok("calm", "pgrep -c sleep"), "1");
    assert_eq!(t.state("calm"), "running");
}

#[test]
fn disk_quota_and_host_reserve_are_enforced() {
    let t = T::new("iso-disk");
    t.set_cfg("monitor_interval_secs = 1\n[limits]\ndisk = \"30M\"\n");
    t.create("hog");
    t.create("ok");
    t.sh_ok("ok", "echo fine > note");
    let mut d = t.cmd(&["daemon"]).spawn().unwrap();
    // The hog keeps writing; its command must come back with the reason once it is frozen.
    let (code, _, err) = t.sh("hog", "while :; do dd if=/dev/urandom bs=1M count=8 2>/dev/null >> fill; done");
    assert!(code != 0 && err.contains("disk quota"), "exec on a blocked workspace returned {code}: {err}");
    let mut frozen = false;
    for _ in 0..40 {
        if t.state("hog") == "frozen" {
            frozen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let _ = d.kill();
    let _ = d.wait();
    assert!(frozen, "workspace over its disk quota was not frozen");
    assert!(t.flag("hog").contains("disk quota"));
    // Blocked until the cause is fixed: cannot be thawed or cleared while still over quota.
    t.fail(&["ws", "thaw", "hog"]);
    t.fail(&["ws", "clear", "hog"]);
    assert_eq!(t.state("ok"), "running");
    assert_eq!(t.sh_ok("ok", "cat note"), "fine");
    // Host reserve: with an impossible reserve, new work is refused instead of filling the disk.
    t.set_cfg("disk_reserve = \"100000T\"\n");
    assert!(t.fail(&["ws", "create", "late", "--repo", "r"]).contains("reserve"));
}
