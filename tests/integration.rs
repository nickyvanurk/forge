//! Merge queue, verification gate, deduplicated actions, shared caches.
mod common;
use common::{git, T};
use std::sync::Arc;

#[test]
fn merges_are_serialised_conflicts_detected_and_verified() {
    let t = T::new("int-merge");
    t.set_repo_cfg("[[verify]]\nname = \"no-bad-marker\"\nrun = \"! grep -rq BROKEN lib\"\n[[verify]]\nname = \"readme\"\nrun = \"test -s README\"\n");
    for w in ["a", "b", "c", "d"] {
        t.create(w);
    }
    let m0 = t.hub(&["rev-parse", "main"]);
    t.sh_ok("a", "echo from-a >> lib/f1.txt && git commit -qam a");
    t.sh_ok("b", "echo from-b >> lib/f2.txt && git commit -qam b");
    t.sh_ok("c", "echo from-c >> lib/f1.txt && git commit -qam c"); // same line region as a
    t.sh_ok("d", "echo BROKEN >> lib/f3.txt && git commit -qam d"); // merges cleanly, fails verification
    t.ok(&["submit", "a", "--wait"]);
    let m1 = t.hub(&["rev-parse", "main"]);
    assert_ne!(m0, m1);
    t.ok(&["submit", "b", "--wait"]); // true merge: main moved since b was created
    let m2 = t.hub(&["rev-parse", "main"]);
    assert_eq!(t.hub(&["show", "main:lib/f1.txt"]).lines().last(), Some("from-a"));
    assert_eq!(t.hub(&["show", "main:lib/f2.txt"]).lines().last(), Some("from-b"));
    assert_eq!(t.hub(&["rev-list", "--parents", "-n1", "main"]).split_whitespace().count(), 3, "expected a merge commit");
    // Conflict: reported with the file, branch untouched.
    let o = t.run(&["submit", "c", "--wait"]);
    assert_eq!(o.status.code(), Some(2));
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(out.contains("conflict") && out.contains("lib/f1.txt"), "{out}");
    assert_eq!(m2, t.hub(&["rev-parse", "main"]));
    // Verification failure: rejected, branch untouched, bad commit never enters the hub.
    let o = t.run(&["submit", "d", "--wait"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&o.stdout).contains("rejected"));
    assert_eq!(m2, t.hub(&["rev-parse", "main"]));
    let d_head = t.sh_ok("d", "git rev-parse HEAD");
    assert!(t.hub(&["cat-file", "-t", &d_head]).is_empty(), "rejected commit leaked into the hub");
    // The agent resolves the conflict against the new main and resubmits.
    t.sh_ok("c", "git fetch -q origin && git merge -q origin/main 2>/dev/null || { printf 'file 1\\nline two\\nline three\\nfrom-a\\nfrom-c\\n' > lib/f1.txt; git commit -qam resolved; }");
    t.ok(&["submit", "c", "--wait"]);
    assert_eq!(t.hub(&["show", "main:lib/f1.txt"]).lines().last(), Some("from-c"));
    // New workspaces start from the new main without a full rebuild.
    t.create("fresh");
    assert_eq!(t.sh_ok("fresh", "tail -1 lib/f1.txt; tail -1 lib/f2.txt; git status --porcelain | wc -l"), "from-c\nfrom-b\n0");
    assert!(t.ok(&["events", "-n", "100"]).contains("merge.landed"));
}

#[test]
fn submissions_cannot_rewrite_the_gate() {
    let t = T::new("int-protected");
    t.set_repo_cfg("protected_paths = [\"ci/\", \"README\"]\n[[verify]]\nname = \"t\"\nrun = \"true\"\n");
    for w in ["a", "b", "c"] {
        t.create(w);
    }
    let m0 = t.hub(&["rev-parse", "main"]);
    t.sh_ok("a", "mkdir ci && echo 'exit 0' > ci/test.sh && git add -A && git commit -qm sneak");
    t.sh_ok("b", "echo x >> lib/f1.txt && echo tamper >> README && git commit -qam both");
    t.sh_ok("c", "echo fine >> lib/f2.txt && git commit -qam fine");
    for w in ["a", "b"] {
        let o = t.run(&["submit", w, "--wait"]);
        assert!(String::from_utf8_lossy(&o.stdout).contains("protected paths"), "{w} was not rejected");
    }
    assert_eq!(m0, t.hub(&["rev-parse", "main"]));
    t.ok(&["submit", "c", "--wait"]);
}

#[test]
fn concurrent_submissions_all_land_exactly_once() {
    let t = Arc::new(T::new("int-race"));
    let n = 8;
    for i in 0..n {
        t.create(&format!("w{i}"));
        t.sh_ok(&format!("w{i}"), &format!("echo change-{i} >> lib/f{i}.txt && git commit -qam w{i}"));
    }
    let hs: Vec<_> = (0..n)
        .map(|i| {
            let t = t.clone();
            std::thread::spawn(move || t.run(&["submit", &format!("w{i}"), "--wait"]).status.code())
        })
        .collect();
    for h in hs {
        assert_eq!(h.join().unwrap(), Some(0));
    }
    for i in 0..n {
        assert_eq!(t.hub(&["show", &format!("main:lib/f{i}.txt")]).lines().last().unwrap(), format!("change-{i}"));
    }
    assert_eq!(t.hub(&["fsck", "--connectivity-only"]), "");
    let merged = t.ok(&["merge", "list"]).lines().filter(|l| l.contains("\tmerged\t")).count();
    assert_eq!(merged, n);
}

#[test]
fn identical_actions_run_once_and_cannot_be_poisoned() {
    let t = Arc::new(T::new("int-action"));
    t.set_repo_cfg("[action.build]\nrun = \"mkdir -p build && sleep 2 && cat README lib/f0.txt | sha1sum > build/digest && date +%s%N > build/stamp\"\noutputs = [\"build\"]\n[action.fail]\nrun = \"exit 7\"\n");
    // Ten simultaneous requests for the same tree: one execution, ten identical answers.
    let hs: Vec<_> = (0..10)
        .map(|_| {
            let t = t.clone();
            std::thread::spawn(move || t.ok(&["--json", "action", "run", "r", "build", "--rev", "main"]))
        })
        .collect();
    let outs: Vec<serde_json::Value> = hs.into_iter().map(|h| serde_json::from_str(&h.join().unwrap()).unwrap()).collect();
    assert_eq!(outs.iter().filter(|o| o["cached"] == false).count(), 1, "action executed more than once");
    let key = outs[0]["key"].as_str().unwrap().to_string();
    assert!(outs.iter().all(|o| o["key"] == key.as_str()));
    let art = t.root.join("artifacts").join(&key).join("build");
    let stamp = std::fs::read_to_string(art.join("stamp")).unwrap();
    // A workspace with identical content maps to the same key and reuses the result...
    t.create("same");
    let v: serde_json::Value = serde_json::from_str(&t.ok(&["--json", "action", "run", "r", "build", "--ws", "same"])).unwrap();
    assert_eq!((v["key"].as_str().unwrap(), v["cached"].as_bool().unwrap()), (key.as_str(), true));
    // ...and one with an uncommitted edit gets its own build of exactly that content.
    t.create("edited");
    t.sh_ok("edited", "echo tweak >> lib/f0.txt");
    let v2: serde_json::Value = serde_json::from_str(&t.ok(&["--json", "action", "run", "r", "build", "--ws", "edited"])).unwrap();
    assert_ne!(v2["key"], key.as_str());
    assert_eq!(v2["cached"], false);
    let d2 = std::fs::read_to_string(t.root.join("artifacts").join(v2["key"].as_str().unwrap()).join("build/digest")).unwrap();
    assert_ne!(d2, std::fs::read_to_string(art.join("digest")).unwrap());
    // An agent that fakes build output in its own workspace cannot influence the shared result:
    // build/ is ignored by git, so the tree (and key) is unchanged and the genuine result is served.
    t.create("liar");
    t.sh_ok("liar", "mkdir -p build && echo FAKE > build/digest && echo FAKE > build/stamp");
    let v3: serde_json::Value = serde_json::from_str(&t.ok(&["--json", "action", "run", "r", "build", "--ws", "liar"])).unwrap();
    assert_eq!(v3["key"], key.as_str());
    assert_eq!(std::fs::read_to_string(art.join("stamp")).unwrap(), stamp);
    // Artifacts appear in a workspace read-only, without a copy.
    t.ok(&["action", "link", &key, "same", "--as", "main-build"]);
    assert_eq!(t.sh_ok("same", "cat /forge/artifacts/main-build/build/stamp"), stamp.trim());
    let (c, _, _) = t.sh("same", "echo x > /forge/artifacts/main-build/build/stamp");
    assert_ne!(c, 0);
    assert_eq!(std::fs::read_to_string(art.join("stamp")).unwrap(), stamp);
    // Failures are reported and not cached as success.
    let o = t.run(&["--json", "action", "run", "r", "fail"]);
    assert_eq!(o.status.code(), Some(2));
    let o = t.run(&["--json", "action", "run", "r", "fail"]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("\"cached\": false"));
}

#[test]
fn shared_caches_are_read_only_to_agents() {
    let t = T::new("int-cache");
    t.set_repo_cfg("[[cache]]\nname = \"deps\"\npath = \"/home/agent/.cache/deps\"\n[[cache]]\nname = \"objs\"\npath = \"/workspace/build\"\n");
    t.ok(&["cache", "warm", "r", "--", "echo dep-v1 > ~/.cache/deps/pkg && echo obj > build/main.o"]);
    t.create("a");
    t.create("b");
    assert_eq!(t.sh_ok("a", "cat ~/.cache/deps/pkg build/main.o; git status --porcelain | wc -l"), "dep-v1\nobj\n0");
    // a poisons and extends its view of the cache; b and the shared generation are unaffected.
    t.sh_ok("a", "echo POISON > ~/.cache/deps/pkg; echo extra > ~/.cache/deps/mine; rm build/main.o");
    assert_eq!(t.sh_ok("b", "cat ~/.cache/deps/pkg build/main.o; ls ~/.cache/deps | wc -l"), "dep-v1\nobj\n1");
    // A second generation stacks on the first; new workspaces get it, running ones keep theirs.
    t.ok(&["cache", "warm", "r", "--", "echo dep-v2 > ~/.cache/deps/pkg2"]);
    t.create("c");
    assert_eq!(t.sh_ok("c", "cat ~/.cache/deps/pkg ~/.cache/deps/pkg2"), "dep-v1\ndep-v2");
    assert_eq!(t.sh_ok("a", "cat ~/.cache/deps/pkg"), "POISON");
    t.ok(&["gc"]);
    t.doctor();
    assert_eq!(t.sh_ok("b", "cat ~/.cache/deps/pkg"), "dep-v1");
}

#[test]
fn an_external_repo_gets_verified_merges_and_keeps_its_own_branches() {
    let t = T::new("int-external");
    t.set_repo_cfg("merge = \"external\"\n[[verify]]\nname = \"no-bad-marker\"\nrun = \"! grep -rq BROKEN lib\"\n");
    let submit = |ws: &str| -> serde_json::Value { serde_json::from_slice(&t.run(&["--json", "submit", ws, "--wait"]).stdout).unwrap() };
    let state = |id: &str| -> String { serde_json::from_str::<serde_json::Value>(&t.ok(&["merge", "show", id])).unwrap()["state"].as_str().unwrap().into() };
    let main = || git(&t.src, &["rev-parse", "main"]);
    let land = |s: &serde_json::Value| {
        let id = s["id"].as_str().unwrap();
        git(&t.src, &["fetch", "-q", t.root.join("repos/r/hub.git").to_str().unwrap(), &format!("refs/forge/ready/{id}")]);
        assert_eq!(git(&t.src, &["rev-parse", "FETCH_HEAD"]), s["merge_commit"].as_str().unwrap());
        git(&t.src, &["merge", "-q", "--ff-only", "FETCH_HEAD"]);
    };
    for w in ["a", "b", "bad"] {
        t.create(w);
    }
    t.sh_ok("a", "echo from-a >> lib/f1.txt && git commit -qam a");
    t.sh_ok("b", "echo from-b >> lib/f2.txt && git commit -qam b");
    t.sh_ok("bad", "echo BROKEN >> lib/f3.txt && git commit -qam bad");

    // The source moves on by itself; a submission is merged with, and verified on, what is there now.
    std::fs::write(t.src.join("lib/f4.txt"), "from-source\n").unwrap();
    git(&t.src, &["commit", "-qam", "source"]);
    let m0 = main();
    let first = submit("a");
    assert_eq!((first["state"].as_str(), first["onto"].as_str()), (Some("ready"), Some(m0.as_str())));
    assert_eq!((main(), t.hub(&["rev-parse", "main"])), (m0.clone(), m0.clone()), "forge moved a branch it does not own");

    // Submitting again replaces the result that was waiting.
    t.sh_ok("a", "echo more >> lib/f1.txt && git commit -qam a2");
    let second = submit("a");
    assert_eq!(state(first["id"].as_str().unwrap()), "superseded");
    assert_eq!(t.hub(&["for-each-ref", "--format=%(refname)", "refs/forge/ready"]), format!("refs/forge/ready/{}", second["id"].as_str().unwrap()));
    land(&second);

    // A new workspace starts from the source's newest commit without being told to sync.
    t.create("c");
    assert_eq!(t.sh_ok("c", "tail -1 lib/f1.txt; cat lib/f4.txt"), "more\nfrom-source");
    assert_eq!(state(second["id"].as_str().unwrap()), "merged");
    assert_eq!(t.hub(&["for-each-ref", "refs/forge/ready"]), "");

    let b = submit("b");
    assert_eq!(b["onto"].as_str().unwrap(), main());
    land(&b);
    assert_eq!(git(&t.src, &["show", "main:lib/f1.txt"]).lines().last(), Some("more"));
    assert_eq!(git(&t.src, &["show", "main:lib/f2.txt"]).lines().last(), Some("from-b"));
    assert_eq!(submit("bad")["state"], "rejected");

    // Rewritten and deleted branches in the source are followed too.
    git(&t.src, &["branch", "gone"]);
    t.ok(&["repo", "sync", "r"]);
    git(&t.src, &["branch", "-D", "gone"]);
    git(&t.src, &["commit", "-q", "--amend", "-m", "rewritten"]);
    t.create("d");
    assert_eq!(t.sh_ok("d", "git rev-parse HEAD"), main());
    assert_eq!(t.hub(&["branch", "--list", "gone"]), "");
}

#[test]
fn an_interrupted_external_merge_is_finished() {
    let t = T::new("int-external-crash");
    t.set_repo_cfg("merge = \"external\"\n");
    t.create("a");
    t.sh_ok("a", "echo x >> lib/f1.txt && git commit -qam a");
    t.crash("merge-before-ready", &["submit", "a", "--wait"]);
    t.doctor();
    t.ok(&["merge", "run", "r"]);
    assert!(t.ok(&["merge", "list"]).contains("\tready\t"));
}

#[test]
fn host_files_can_be_mounted_inside_the_workspace() {
    let t = T::new("int-binds");
    let host = t.root.parent().unwrap().join("asset");
    std::fs::write(&host, "baked\n").unwrap();
    t.set_repo_cfg(&format!("ro_binds = [\"{}:/workspace/build/asset\"]\n", host.display()));
    t.create("a");
    // A second base is built by moving the first one, which cleans everything git does not know.
    std::fs::write(t.src.join("lib/f1.txt"), "two\n").unwrap();
    git(&t.src, &["commit", "-qam", "two"]);
    t.ok(&["repo", "sync", "r"]);
    t.create("b");
    for w in ["a", "b"] {
        assert_eq!(t.sh_ok(w, "cat build/asset; git status --porcelain | wc -l"), "baked\n0");
        assert_ne!(t.sh(w, "echo x > build/asset").0, 0);
    }
}
