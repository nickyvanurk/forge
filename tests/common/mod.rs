#![allow(dead_code)]
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub struct T {
    pub root: PathBuf,
    pub src: PathBuf,
}

pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_forge")
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

impl T {
    /// Fresh store plus a small source repo imported as `r`.
    pub fn new(name: &str) -> T {
        let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("lib")).unwrap();
        git(&src, &["init", "-q", "-b", "main", "."]);
        for i in 0..20 {
            std::fs::write(src.join(format!("lib/f{i}.txt")), format!("file {i}\nline two\nline three\n")).unwrap();
        }
        std::fs::write(src.join("README"), "hello\n").unwrap();
        std::fs::write(src.join(".gitignore"), "build/\n").unwrap();
        git(&src, &["add", "-A"]);
        git(&src, &["commit", "-qm", "init"]);
        let t = T { root: base.join("root"), src };
        t.ok(&["repo", "add", "r", t.src.to_str().unwrap()]);
        t
    }

    pub fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(bin());
        c.arg("--root").arg(&self.root).args(args).stdin(Stdio::null());
        c
    }
    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    pub fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "forge {args:?} failed: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
    pub fn fail(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(!o.status.success(), "forge {args:?} unexpectedly succeeded: {}", String::from_utf8_lossy(&o.stdout));
        String::from_utf8_lossy(&o.stderr).trim().to_string()
    }
    /// Crash forge at a named point (exit code 99).
    pub fn crash(&self, point: &str, args: &[&str]) {
        let o = self.cmd(args).env("FORGE_FAILPOINT", point).output().unwrap();
        assert_eq!(o.status.code(), Some(99), "failpoint {point} not hit: {}", String::from_utf8_lossy(&o.stderr));
    }
    pub fn create(&self, ws: &str) {
        self.ok(&["ws", "create", ws, "--repo", "r"]);
    }
    /// Run a shell script in a workspace: (exit code, stdout, stderr).
    pub fn sh(&self, ws: &str, script: &str) -> (i32, String, String) {
        // Bounded, so a test can fail but never hang.
        let o = self.run(&["ws", "exec", ws, "--timeout", "120", "--", "/bin/sh", "-c", script]);
        (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).trim().to_string(), String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
    pub fn sh_ok(&self, ws: &str, script: &str) -> String {
        let (c, o, e) = self.sh(ws, script);
        assert_eq!(c, 0, "script failed in {ws}: {script}\n{o}\n{e}");
        o
    }
    pub fn state(&self, ws: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(&self.ok(&["ws", "show", ws])).unwrap();
        v["workspace"]["state"].as_str().unwrap().to_string()
    }
    pub fn flag(&self, ws: &str) -> String {
        let v: serde_json::Value = serde_json::from_str(&self.ok(&["ws", "show", ws])).unwrap();
        v["workspace"]["flag"].as_str().unwrap().to_string()
    }
    pub fn hub(&self, args: &[&str]) -> String {
        let o = Command::new("git").arg("-C").arg(self.root.join("repos/r/hub.git")).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }
    pub fn set_repo_cfg(&self, toml: &str) {
        std::fs::write(self.root.join("repos/r/repo.toml"), toml).unwrap();
    }
    pub fn set_cfg(&self, toml: &str) {
        std::fs::write(self.root.join("config.toml"), toml).unwrap();
    }
    pub fn doctor(&self) -> String {
        self.ok(&["doctor"])
    }
    /// Hash of every file under the shared layers: must never change once built.
    pub fn layers_fingerprint(&self) -> String {
        let o = Command::new("sh")
            .arg("-c")
            .arg(format!("cd {} && find . -type f -not -path '*/.git/*' -print0 | sort -z | xargs -0 sha1sum | sha1sum", self.root.join("l").display()))
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).to_string()
    }
}

impl Drop for T {
    fn drop(&mut self) {
        // Stop every sandbox this store started, whatever state the test left behind.
        if let Ok(o) = self.cmd(&["ws", "list"]).output() {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                if let Some(name) = line.split('\t').next() {
                    let _ = self.cmd(&["ws", "destroy", name]).output();
                }
            }
        }
        let _ = self.cmd(&["down"]).output();
        let _ = self.cmd(&["doctor"]).output();
        if !std::thread::panicking() {
            // Overlay work directories are mode 000; open them up so the tree can be removed.
            fn open_up(p: &Path) {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(md) = std::fs::symlink_metadata(p) {
                    if md.is_dir() {
                        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
                        if let Ok(rd) = std::fs::read_dir(p) {
                            rd.flatten().for_each(|e| open_up(&e.path()));
                        }
                    }
                }
            }
            if let Some(base) = self.root.parent() {
                open_up(base);
                let _ = std::fs::remove_dir_all(base);
            }
        }
    }
}
