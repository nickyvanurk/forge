//! Sandbox construction. A sandbox is a bubblewrap container (new user, mount, pid, ipc, uts,
//! cgroup and normally network namespaces, no capabilities, no-new-privs, seccomp filter) on a
//! root that contains only what is listed here, run inside a systemd transient unit that
//! enforces the cgroup limits. Nothing in here trusts the code that runs inside.
use crate::config::Limits;
use crate::store::Forge;
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Overlay {
    pub dest: String,
    /// Bottom to top.
    pub lowers: Vec<PathBuf>,
    pub upper: PathBuf,
    pub work: PathBuf,
}

pub struct Spec {
    pub unit: String,
    pub overlays: Vec<Overlay>,
    pub ro: Vec<(PathBuf, String)>,
    pub rw: Vec<(PathBuf, String)>,
    pub net_host: bool,
    pub limits: Limits,
    pub env: BTreeMap<String, String>,
    pub log: PathBuf,
}

const ETC_HOST: [&str; 12] = [
    "alternatives", "ssl", "ca-certificates", "ca-certificates.conf", "ld.so.cache", "ld.so.conf", "ld.so.conf.d", "localtime", "mime.types", "protocols", "services",
    "terminfo",
];

pub fn parse_bind(s: &str) -> Result<(PathBuf, String)> {
    let (h, d) = match s.split_once(':') {
        Some((h, d)) => (h, d),
        None => (s, s),
    };
    let h = if let Some(rest) = h.strip_prefix("~/") { format!("{}/{rest}", std::env::var("HOME").unwrap_or_default()) } else { h.to_string() };
    let d = if d.starts_with("~/") { h.clone() } else { d.to_string() };
    if !d.starts_with('/') || !h.starts_with('/') {
        bail!("bind {s:?}: paths must be absolute");
    }
    Ok((PathBuf::from(h), d))
}

impl Forge {
    pub fn bwrap_argv(&self, spec: &Spec) -> Vec<String> {
        let mut a: Vec<String> = vec!["bwrap".into()];
        let mut p = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
        p(&["--unshare-user", "--unshare-ipc", "--unshare-pid", "--unshare-uts", "--unshare-cgroup"]);
        if !spec.net_host {
            p(&["--unshare-net"]);
        }
        if !self.cfg.sandbox.allow_userns {
            p(&["--disable-userns"]);
        }
        p(&["--die-with-parent", "--new-session", "--hostname", "forge", "--clearenv"]);
        p(&["--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin", "--symlink", "usr/sbin", "/sbin", "--symlink", "usr/lib", "/lib"]);
        if Path::new("/usr/lib64").exists() {
            p(&["--symlink", "usr/lib64", "/lib64"]);
        }
        p(&["--proc", "/proc", "--dev", "/dev", "--dir", "/etc", "--dir", "/forge", "--dir", "/run", "--dir", "/var"]);
        for f in ETC_HOST {
            let h = format!("/etc/{f}");
            if Path::new(&h).exists() {
                p(&["--ro-bind", &h, &h]);
            }
        }
        for f in ["passwd", "group", "hosts", "nsswitch.conf"] {
            p(&["--ro-bind", &self.root.join("etc").join(f).to_string_lossy(), &format!("/etc/{f}")]);
        }
        if spec.net_host && Path::new("/etc/resolv.conf").exists() {
            p(&["--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf"]);
        }
        p(&["--ro-bind", &self.exe.to_string_lossy(), "/forge/bin/forge"]);
        // Order matters: later mounts cover earlier ones. Workspace first, then the private
        // writable binds (home, tmp), then cache overlays (which may sit inside either), then
        // read-only binds, which must never be shadowed by anything writable.
        let overlay = |a: &mut Vec<String>, o: &Overlay| {
            if o.lowers.is_empty() {
                a.extend(["--overlay-src".to_string(), self.root.join("empty").to_string_lossy().to_string()]);
            }
            for l in &o.lowers {
                a.extend(["--overlay-src".to_string(), l.to_string_lossy().to_string()]);
            }
            a.extend(["--overlay".to_string(), o.upper.to_string_lossy().to_string(), o.work.to_string_lossy().to_string(), o.dest.clone()]);
        };
        if let Some(o) = spec.overlays.first() {
            overlay(&mut a, o);
        }
        for (h, d) in &spec.rw {
            a.extend(["--bind".to_string(), h.to_string_lossy().to_string(), d.clone()]);
        }
        for o in spec.overlays.iter().skip(1) {
            overlay(&mut a, o);
        }
        for (h, d) in &spec.ro {
            a.extend(["--ro-bind".to_string(), h.to_string_lossy().to_string(), d.clone()]);
        }
        let mut p = |xs: &[&str]| a.extend(xs.iter().map(|s| s.to_string()));
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), self.cfg.sandbox.path.clone());
        env.insert("HOME".into(), "/home/agent".into());
        env.insert("USER".into(), "agent".into());
        env.insert("LOGNAME".into(), "agent".into());
        env.insert("SHELL".into(), "/bin/bash".into());
        env.insert("LANG".into(), "C.UTF-8".into());
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("TMPDIR".into(), "/tmp".into());
        env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
        env.extend(self.cfg.sandbox.env.clone());
        env.extend(spec.env.clone());
        for (k, v) in &env {
            p(&["--setenv", k, v]);
        }
        p(&["--chdir", "/workspace", "--seccomp", "4", "--"]);
        a
    }

    fn unit_props(&self, l: &Limits) -> Vec<String> {
        let mut v = vec![];
        let mut add = |k: &str, val: Option<String>| {
            if let Some(val) = val {
                v.push("-p".to_string());
                v.push(format!("{k}={val}"));
            }
        };
        add("MemoryMax", l.memory_max.clone());
        add("MemoryHigh", l.memory_high.clone());
        add("MemorySwapMax", l.swap_max.clone());
        add("CPUQuota", l.cpu_quota.clone());
        add("CPUWeight", l.cpu_weight.map(|x| x.to_string()));
        add("TasksMax", l.tasks_max.map(|x| x.to_string()));
        add("LimitFSIZE", l.file_size.clone());
        add("LimitNOFILE", l.open_files.map(|x| x.to_string()));
        add("LimitCORE", Some("0".into()));
        add("OOMPolicy", Some("continue".into()));
        add("TimeoutStopSec", Some("5".into()));
        add("KillSignal", Some("SIGKILL".into()));
        add("KillMode", Some("control-group".into()));
        v
    }

    fn systemd_run(&self, spec: &Spec) -> Command {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--quiet", "--collect", "--unit", &spec.unit, "--slice", &self.slice()]);
        c.args(self.unit_props(&spec.limits));
        c
    }

    /// Apply the host-wide ceiling to the slice all forge units live in.
    pub fn apply_slice_limits(&self) {
        let mut props = vec![];
        if let Some(m) = &self.cfg.total_memory_max {
            props.push(format!("MemoryMax={m}"));
        }
        if let Some(c) = &self.cfg.total_cpu_quota {
            props.push(format!("CPUQuota={c}"));
        }
        if let Some(t) = self.cfg.total_tasks_max {
            props.push(format!("TasksMax={t}"));
        }
        if !props.is_empty() {
            let _ = Command::new("systemctl").args(["--user", "--runtime", "set-property", &self.slice()]).args(props).output();
        }
    }

    /// Start the long-lived sandbox of a workspace. Its init process serves exec requests on `sock`.
    pub fn start_holder(&self, spec: &Spec, sock: &Path) -> Result<()> {
        let _ = fs::remove_file(sock);
        let log = spec.log.to_string_lossy().to_string();
        let mut c = self.systemd_run(spec);
        c.args(["-p", &format!("StandardOutput=append:{log}"), "-p", &format!("StandardError=append:{log}"), "--"]);
        c.arg(&self.exe).args(["holder", "--sock"]).arg(sock).arg("--");
        // init becomes PID 1 of the sandbox: the kernel then ignores signals sent to it from
        // inside, so sandboxed code cannot kill the process that supervises it.
        let mut argv = self.bwrap_argv(spec);
        argv.insert(1, "--as-pid-1".into());
        c.args(argv);
        c.args(["/forge/bin/forge", "init-proc", "--listen-fd", "3"]);
        run(&mut c).context("start sandbox unit")?;
        self.apply_slice_limits();
        Ok(())
    }

    /// Run a script to completion in a throwaway sandbox. Returns the exit code; 124 on timeout.
    /// With `turn` (the job's name) the configured `job_command` decides when it starts; the time
    /// it waits is limited apart from the time it runs.
    pub fn run_job(&self, spec: &Spec, script: &str, timeout_secs: u64, turn: Option<&str>) -> Result<i32> {
        let logf = fs::OpenOptions::new().create(true).append(true).open(&spec.log)?;
        let mut job = self.systemd_run(spec);
        job.args(["--wait", "--pipe", "-p", &format!("RuntimeMaxSec={timeout_secs}"), "--"]);
        job.arg(&self.exe).args(["holder", "--"]);
        job.args(self.bwrap_argv(spec));
        job.args(["/bin/sh", "-e", "-c", script]);
        let started = self.tmp_path();
        let mut c = match turn {
            Some(name) if !self.cfg.job_command.is_empty() => {
                let gb = parse_size(spec.limits.memory_max.as_deref().unwrap_or("8G"))? as f64 / (1u64 << 30) as f64;
                let mut argv = self.cfg.job_command.iter().map(|a| a.replace("{memory_gb}", &format!("{gb:.2}")).replace("{name}", name).replace("{cgroup}", &self.cgroup(&spec.unit).to_string_lossy()));
                let mut c = Command::new(argv.next().unwrap());
                c.args(argv).arg(&self.exe).arg("job-start").arg(&started).arg("--");
                c.arg(job.get_program()).args(job.get_args());
                c
            }
            _ => {
                fs::write(&started, "")?;
                job
            }
        };
        c.stdin(Stdio::null()).stdout(logf.try_clone()?).stderr(logf);
        // A group of its own, so that giving up reaches the job command and all it started; and
        // it goes when forge does.
        c.process_group(0);
        unsafe {
            c.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
                Ok(())
            });
        }
        let mut child = c.spawn().with_context(|| format!("run {:?}", c.get_program()))?;
        let asked = std::time::Instant::now();
        let mut ran_from = None;
        let (status, gave_up) = loop {
            if ran_from.is_none() && started.exists() {
                ran_from = Some(std::time::Instant::now());
            }
            if let Some(st) = child.try_wait()? {
                break (st, false);
            }
            // The unit ends itself at its time limit; the extra minute is for one that cannot.
            let late = match ran_from {
                Some(t) => t.elapsed().as_secs() > timeout_secs + 60,
                None => asked.elapsed().as_secs() >= self.cfg.job_wait_secs,
            };
            if late {
                let group = -(child.id() as i32);
                unsafe { libc::kill(group, libc::SIGTERM) };
                let t = std::time::Instant::now();
                while child.try_wait()?.is_none() && t.elapsed().as_secs() < 5 {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                unsafe { libc::kill(group, libc::SIGKILL) };
                break (child.wait()?, true);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let did_start = fs::remove_file(&started).is_ok();
        self.apply_slice_limits();
        if !did_start {
            let log = fs::read_to_string(&spec.log).unwrap_or_default();
            bail!("the job never got its turn after {} s: {}", asked.elapsed().as_secs(), log.lines().last().unwrap_or("job_command did not start it"));
        }
        let code = status.code().unwrap_or(137);
        let ran = ran_from.map(|t| t.elapsed().as_secs()).unwrap_or(0);
        if gave_up || (code != 0 && ran >= timeout_secs) {
            return Ok(124);
        }
        Ok(code)
    }

    pub fn unit_active(&self, unit: &str) -> bool {
        fs::read_to_string(self.cgroup(unit).join("cgroup.procs")).map(|s| !s.trim().is_empty()).unwrap_or(false)
    }

    /// Kill everything in a unit and wait until it is really gone. Callers go on to move or
    /// delete the unit's files, so "still dying" is reported as an error, never ignored.
    pub fn stop_unit(&self, unit: &str) -> Result<()> {
        let cg = self.cgroup(unit);
        if !cg.exists() {
            return Ok(());
        }
        // Kill the whole cgroup atomically first (nothing inside can dodge or delay that),
        // then let systemd retire the unit.
        let _ = fs::write(cg.join("cgroup.kill"), "1");
        let _ = fs::write(cg.join("cgroup.freeze"), "0");
        let _ = Command::new("systemctl").args(["--user", "--quiet", "--no-block", "stop", unit]).output();
        let t0 = std::time::Instant::now();
        while self.unit_active(unit) {
            if t0.elapsed() > std::time::Duration::from_secs(60) {
                bail!("processes of {unit} are still alive a minute after being killed (stuck in the kernel, usually on I/O); try again shortly");
            }
            let _ = fs::write(cg.join("cgroup.kill"), "1");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = Command::new("systemctl").args(["--user", "--quiet", "reset-failed", unit]).output();
        Ok(())
    }

    /// Freeze or thaw a cgroup. Freezing is asynchronous in the kernel: this returns only once
    /// every task is actually stopped, so the caller may treat the unit's files as quiescent.
    pub fn set_frozen(&self, cg: &Path, on: bool) -> Result<()> {
        fs::write(cg.join("cgroup.freeze"), if on { "1" } else { "0" }).with_context(|| format!("write cgroup.freeze in {}", cg.display()))?;
        if !on {
            return Ok(());
        }
        let t0 = std::time::Instant::now();
        loop {
            let ev = fs::read_to_string(cg.join("cgroup.events")).unwrap_or_default();
            if ev.lines().any(|l| l.trim() == "frozen 1") {
                return Ok(());
            }
            if t0.elapsed() > std::time::Duration::from_secs(30) {
                let _ = fs::write(cg.join("cgroup.freeze"), "0");
                bail!("cgroup did not freeze within 30 s");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Move what a unit has in memory to swap, without stopping it. Its own swap limit is lifted
    /// only while this runs, so a workspace without swap still cannot outgrow its memory limit.
    pub fn send_to_swap(&self, unit: &str) -> Result<u64> {
        let cg = self.cgroup(unit);
        let held = || crate::monitor::memory_of(&cg);
        let before = held();
        let limit = fs::read_to_string(cg.join("memory.swap.max"))?;
        fs::write(cg.join("memory.swap.max"), "max")?;
        // Asking for more than there is ends in "try again" once nothing is left: not an error.
        let _ = fs::write(cg.join("memory.reclaim"), format!("{before} swappiness=200")).or_else(|_| fs::write(cg.join("memory.reclaim"), before.to_string()));
        fs::write(cg.join("memory.swap.max"), limit.trim())?;
        Ok(before.saturating_sub(held()))
    }

    /// The cgroup of the slice that holds every unit of this store.
    pub fn slice_cgroup(&self) -> PathBuf {
        self.cgroup("x").parent().unwrap().to_path_buf()
    }
}

// ---- seccomp ----

/// Deny-list filter, as defence in depth behind the namespace and capability boundary.
/// Blocks kernel attack surface agents never need and terminal injection ioctls.
pub fn seccomp_program() -> Result<Vec<u8>> {
    use seccompiler::*;
    let mut rules: std::collections::BTreeMap<i64, Vec<SeccompRule>> = std::collections::BTreeMap::new();
    let deny = [
        libc::SYS_mount, libc::SYS_umount2, libc::SYS_pivot_root, libc::SYS_chroot, libc::SYS_swapon, libc::SYS_swapoff, libc::SYS_reboot,
        libc::SYS_kexec_load, libc::SYS_kexec_file_load, libc::SYS_init_module, libc::SYS_finit_module, libc::SYS_delete_module, libc::SYS_bpf,
        libc::SYS_perf_event_open, libc::SYS_userfaultfd, libc::SYS_keyctl, libc::SYS_add_key, libc::SYS_request_key, libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at, libc::SYS_setns, libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register,
        libc::SYS_fsopen, libc::SYS_fsmount, libc::SYS_fsconfig, libc::SYS_fspick, libc::SYS_move_mount, libc::SYS_open_tree, libc::SYS_mount_setattr,
        libc::SYS_acct, libc::SYS_quotactl, libc::SYS_syslog, libc::SYS_settimeofday, libc::SYS_clock_settime, libc::SYS_clock_adjtime,
        libc::SYS_adjtimex, libc::SYS_vhangup, libc::SYS_iopl, libc::SYS_ioperm, libc::SYS_process_madvise, libc::SYS_pidfd_getfd,
    ];
    for nr in deny {
        rules.insert(nr, vec![]);
    }
    let mut io = vec![];
    for req in [libc::TIOCSTI, libc::TIOCLINUX, libc::TIOCSETD, libc::TIOCCONS] {
        io.push(SeccompRule::new(vec![SeccompCondition::new(1, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, req)?])?);
    }
    rules.insert(libc::SYS_ioctl, io);
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(libc::EPERM as u32), TargetArch::x86_64)?;
    let prog: BpfProgram = filter.try_into()?;
    // Prefix: refuse the x32 ABI (syscall numbers with bit 30), which would dodge a deny list.
    let ins = |code: u16, jt: u8, jf: u8, k: u32| -> [u8; 8] {
        let mut b = [0u8; 8];
        b[0..2].copy_from_slice(&code.to_ne_bytes());
        b[2] = jt;
        b[3] = jf;
        b[4..8].copy_from_slice(&k.to_ne_bytes());
        b
    };
    let mut out = vec![];
    out.extend(ins(0x20, 0, 0, 0)); // LD  syscall nr
    out.extend(ins(0x35, 0, 1, 0x4000_0000)); // JGE x32 base ? next : skip
    out.extend(ins(0x06, 0, 0, 0x0005_0000 | libc::EPERM as u32)); // RET ERRNO(EPERM)
    for f in prog.iter() {
        out.extend(ins(f.code, f.jt, f.jf, f.k));
    }
    Ok(out)
}

/// `forge holder [--sock PATH] -- bwrap ...`: runs inside the systemd unit, outside the sandbox.
/// Puts the control listener on fd 3 and the seccomp program on fd 4, then becomes bwrap. The
/// socket lives in a host directory that is never mounted into the sandbox.
pub fn holder_main(sock: Option<PathBuf>, cmd: Vec<String>) -> Result<()> {
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if let Some(sock) = &sock {
            let _ = fs::remove_file(sock);
            let l = with_short_path(sock, |p| std::os::unix::net::UnixListener::bind(p)).with_context(|| format!("bind {}", sock.display()))?;
            fs::set_permissions(sock, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            let fd = l.as_raw_fd();
            let tmp = libc::fcntl(fd, libc::F_DUPFD, 10);
            libc::dup2(tmp, 3);
            libc::close(tmp);
            std::mem::forget(l);
        } else {
            libc::dup2(null, 3);
        }
        let prog = seccomp_program()?;
        let mfd = libc::memfd_create(c"seccomp".as_ptr(), 0);
        if mfd < 0 {
            bail!("memfd_create failed");
        }
        let mut f = fs::File::from_raw_fd(mfd);
        f.write_all(&prog)?;
        libc::lseek(mfd, 0, libc::SEEK_SET);
        let tmp = libc::fcntl(mfd, libc::F_DUPFD, 10);
        libc::dup2(tmp, 4);
        libc::close(tmp);
        std::mem::forget(f);
    }
    let err = Command::new(&cmd[0]).args(&cmd[1..]).exec();
    Err(err).context("exec bwrap")
}
