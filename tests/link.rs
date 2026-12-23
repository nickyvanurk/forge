//! Reaching a server inside a workspace, and packages for a branch that changes them.
mod common;
use common::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

struct Link(Child, String);
impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn link(t: &T, ws: &str, port: &str) -> Link {
    let mut c = t.cmd(&["link", ws, port]).stdout(Stdio::piped()).spawn().unwrap();
    let mut addr = String::new();
    BufReader::new(c.stdout.take().unwrap()).read_line(&mut addr).unwrap();
    Link(c, addr.trim().to_string())
}

fn get(addr: &str, path: &str) -> Vec<u8> {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let _ = write!(s, "GET {path} HTTP/1.0\r\n\r\n");
    let mut v = vec![];
    let _ = s.read_to_end(&mut v);
    v
}

#[test]
fn a_server_in_a_workspace_is_reached_through_its_link_only() {
    let t = T::new("link-server");
    for ws in ["a", "b"] {
        t.create(ws);
        // Both on the same port, each in a network of its own.
        t.sh_ok(ws, &format!("mkdir /tmp/www; cd /tmp/www; echo from-{ws} > who; head -c 5000000 /dev/urandom > big; sha1sum < big > sum; setsid python3 -m http.server 8000 >/dev/null 2>&1 & while ! python3 -c 'import socket;socket.create_connection((\"127.0.0.1\",8000))' 2>/dev/null; do sleep .1; done"));
    }
    let (a, b) = (link(&t, "a", "8000"), link(&t, "b", "8000"));
    assert!(a.1.starts_with("127.0.0.1:"), "{}", a.1);
    assert!(String::from_utf8_lossy(&get(&a.1, "/who")).contains("from-a"));
    assert!(String::from_utf8_lossy(&get(&b.1, "/who")).contains("from-b"));

    // Large answers arrive whole, many at a time.
    let sum = t.sh_ok("a", "cat /tmp/www/sum");
    std::thread::scope(|s| {
        for _ in 0..12 {
            s.spawn(|| {
                let r = get(&a.1, "/big");
                let at = r.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                let mut c = std::process::Command::new("sha1sum").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
                c.stdin.take().unwrap().write_all(&r[at..]).unwrap();
                assert_eq!(String::from_utf8_lossy(&c.wait_with_output().unwrap().stdout).trim(), sum);
            });
        }
    });
    // Closed connections leave no relays behind.
    let t0 = Instant::now();
    while t.sh_ok("a", "grep -lz '^dial$' /proc/[0-9]*/cmdline 2>/dev/null | wc -l") != "0" {
        assert!(t0.elapsed() < Duration::from_secs(10), "relays stay behind");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Nothing there, or a stopped workspace: closed at once, and it works again afterwards.
    let none = link(&t, "a", "9");
    assert!(get(&none.1, "/").is_empty());
    let mut idle = TcpStream::connect(&b.1).unwrap();
    idle.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    t.ok(&["ws", "stop", "b"]);
    assert!(matches!(idle.read(&mut [0; 9]), Ok(0)) || idle.peer_addr().is_err(), "a stopped workspace left the connection open");
    assert!(get(&b.1, "/who").is_empty());

    // The link ends with its workspace.
    let mut a = a;
    t.ok(&["ws", "destroy", "a"]);
    let t0 = Instant::now();
    while a.0.try_wait().unwrap().is_none() {
        assert!(t0.elapsed() < Duration::from_secs(10), "the link outlives its workspace");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_branch_that_changes_its_packages_is_checked_against_its_own() {
    let t = T::new("link-packages");
    let cfg = |extra: &str| {
        format!(
            "[[cache]]\nname = \"deps\"\npath = \"/workspace/build\"\nfill = \"cat README lib/f1.txt > build/made\"\nwhen = [\"README\"]\n{extra}\
             [[verify]]\nname = \"deps\"\nrun = \"head -1 build/made | cmp - README\"\n[action.check]\nrun = \"cat build/made\"\n"
        )
    };
    t.set_repo_cfg(&cfg(""));
    let work = "echo other > README; echo POISON > lib/f1.txt; git commit -qam w";
    t.create("off");
    t.sh_ok("off", work);
    assert!(t.fail(&["submit", "off", "--wait"]).len() + t.ok(&["merge", "list"]).matches("rejected").count() > 0);

    t.set_repo_cfg(&cfg("branches = true\n"));
    t.create("a");
    t.sh_ok("a", work);
    let check = |ws: &str| {
        let v: serde_json::Value = serde_json::from_str(&t.ok(&["--json", "action", "run", "r", "check", "--ws", ws])).unwrap();
        std::fs::read_to_string(v["log"].as_str().unwrap()).unwrap()
    };
    // Made from its own README, and from nothing else it changed: others may share it.
    let made = check("a");
    assert!(made.contains("other") && !made.contains("POISON"), "{made}");
    t.create("plain");
    assert!(check("plain").contains("hello"), "another workspace got the packages of a branch");
    t.ok(&["gc", "--grace", "0"]);
    t.sh_ok("a", "echo y > lib/f2.txt");
    assert!(check("a").contains("other"));
    assert_eq!(t.ok(&["events", "-n", "100"]).matches("cache.variant").count(), 2, "one for main's README, one for the branch's");

    t.ok(&["submit", "a", "--wait"]);
    assert_eq!(t.hub(&["show", "main:README"]), "other");
    t.doctor();
}
