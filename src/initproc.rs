//! The in-sandbox init process and the host-side client that talks to it.
//!
//! init runs as the first forge process inside a workspace sandbox. It accepts exec requests
//! on a listening socket inherited from the host (fd 3), spawns the command with the stdio
//! file descriptors the client passed, reaps zombies and reports exit status. It holds no
//! privilege: everything it can do, the agent's own processes can do too, so the host treats
//! every byte it sends as untrusted.
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Serialize, Deserialize, Default)]
pub struct Req {
    pub op: String,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub sig: i32,
    /// Make stdin the controlling terminal of the command (it is a pty made for this exec).
    #[serde(default)]
    pub tty: bool,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Resp {
    #[serde(default)]
    pub started: i32,
    #[serde(default)]
    pub exit: Option<i32>,
    #[serde(default)]
    pub live: Option<u32>,
    #[serde(default)]
    pub error: Option<String>,
}

const MAX_FRAME: usize = 8 << 20;

fn send_frame(s: &UnixStream, body: &[u8], fds: &[RawFd]) -> Result<()> {
    let mut buf = (body.len() as u32).to_le_bytes().to_vec();
    buf.extend_from_slice(body);
    let mut sent = 0usize;
    if !fds.is_empty() {
        unsafe {
            let mut iov = libc::iovec { iov_base: buf.as_ptr() as *mut _, iov_len: buf.len() };
            let space = libc::CMSG_SPACE((fds.len() * 4) as u32) as usize;
            let mut cbuf = vec![0u8; space];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr() as *mut _;
            msg.msg_controllen = space as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN((fds.len() * 4) as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(c), fds.len() * 4);
            let n = libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL);
            if n < 0 {
                return Err(std::io::Error::last_os_error()).context("sendmsg");
            }
            sent = n as usize;
        }
    }
    let mut w = s;
    w.write_all(&buf[sent..]).context("send frame")?;
    Ok(())
}

/// Returns None on clean EOF.
fn recv_frame(s: &UnixStream) -> Result<Option<(Vec<u8>, Vec<RawFd>)>> {
    let mut head = [0u8; 4];
    let mut fds = vec![];
    let n = unsafe {
        let mut iov = libc::iovec { iov_base: head.as_mut_ptr() as *mut _, iov_len: 4 };
        let mut cbuf = [0u8; 128];
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr() as *mut _;
        msg.msg_controllen = cbuf.len() as _;
        let n = libc::recvmsg(s.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n < 0 {
            return Err(std::io::Error::last_os_error()).context("recvmsg");
        }
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let cnt = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                for i in 0..cnt {
                    let mut fd: RawFd = 0;
                    std::ptr::copy_nonoverlapping(libc::CMSG_DATA(c).add(i * 4), &mut fd as *mut _ as *mut u8, 4);
                    fds.push(fd);
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        n as usize
    };
    let close_all = |fds: &Vec<RawFd>| fds.iter().for_each(|f| unsafe { libc::close(*f); });
    if n == 0 {
        close_all(&fds);
        return Ok(None);
    }
    let mut r = s;
    if n < 4 {
        if let Err(e) = r.read_exact(&mut head[n..]) {
            close_all(&fds);
            return Err(e.into());
        }
    }
    let len = u32::from_le_bytes(head) as usize;
    if len > MAX_FRAME {
        close_all(&fds);
        bail!("frame too large");
    }
    let mut body = vec![0u8; len];
    if let Err(e) = r.read_exact(&mut body) {
        close_all(&fds);
        return Err(e.into());
    }
    Ok(Some((body, fds)))
}

// ------------------------------------------------------------------ init (inside the sandbox)

struct Conn {
    s: UnixStream,
    pid: i32,
}

fn find_exe(arg0: &str, path: &str) -> Option<CString> {
    if arg0.contains('/') {
        return CString::new(arg0).ok();
    }
    for d in path.split(':').filter(|d| !d.is_empty()) {
        let cand = format!("{d}/{arg0}");
        let c = CString::new(cand).ok()?;
        if unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0 {
            return Some(c);
        }
    }
    None
}

fn spawn(req: &Req, fds: &[RawFd]) -> Result<i32> {
    if req.argv.is_empty() || fds.len() != 3 {
        bail!("exec needs argv and three file descriptors");
    }
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.extend(req.env.clone());
    let path = env.get("PATH").cloned().unwrap_or_else(|| "/usr/bin:/bin".into());
    let exe = find_exe(&req.argv[0], &path).ok_or_else(|| anyhow!("{}: command not found", req.argv[0]))?;
    let argv: Vec<CString> = req.argv.iter().map(|a| CString::new(a.as_str())).collect::<Result<_, _>>()?;
    let envv: Vec<CString> = env.iter().map(|(k, v)| CString::new(format!("{k}={v}"))).collect::<Result<_, _>>()?;
    let cwd = CString::new(if req.cwd.is_empty() { "/workspace" } else { req.cwd.as_str() })?;
    let mut argp: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
    argp.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = envv.iter().map(|c| c.as_ptr()).collect();
    envp.push(std::ptr::null());
    unsafe {
        let pid = libc::fork();
        if pid < 0 {
            return Err(std::io::Error::last_os_error()).context("fork");
        }
        if pid == 0 {
            // Child: async-signal-safe calls only.
            libc::setsid();
            // Move the passed fds clear of 0..2 before placing them.
            let a = libc::fcntl(fds[0], libc::F_DUPFD, 10);
            let b = libc::fcntl(fds[1], libc::F_DUPFD, 10);
            let c = libc::fcntl(fds[2], libc::F_DUPFD, 10);
            libc::dup2(a, 0);
            libc::dup2(b, 1);
            libc::dup2(c, 2);
            libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32);
            if req.tty {
                libc::ioctl(0, libc::TIOCSCTTY, 0);
            }
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            if libc::chdir(cwd.as_ptr()) != 0 {
                let m = b"forge: cannot enter working directory\n";
                libc::write(2, m.as_ptr() as *const _, m.len());
                libc::_exit(126);
            }
            libc::execve(exe.as_ptr(), argp.as_ptr(), envp.as_ptr());
            let m = b"forge: exec failed\n";
            libc::write(2, m.as_ptr() as *const _, m.len());
            libc::_exit(127);
        }
        Ok(pid)
    }
}

fn live_processes() -> u32 {
    let me = std::process::id();
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            if let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) {
                if pid != 1 && pid != me {
                    n += 1;
                }
            }
        }
    }
    n
}

fn reply(s: &UnixStream, r: &Resp) {
    let _ = send_frame(s, &serde_json::to_vec(r).unwrap_or_default(), &[]);
}

pub fn init_main(listen_fd: RawFd) -> Result<()> {
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let listener = unsafe { UnixListener::from_raw_fd(listen_fd) };
    listener.set_nonblocking(true)?;
    let sfd = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::signalfd(-1, &set, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK)
    };
    if sfd < 0 {
        bail!("signalfd failed");
    }
    let mut conns: Vec<Conn> = vec![];
    loop {
        let mut pfds = vec![
            libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: sfd, events: libc::POLLIN, revents: 0 },
        ];
        for c in &conns {
            pfds.push(libc::pollfd { fd: c.s.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, 1000) };
        if rc < 0 {
            continue;
        }
        // Reap. Also done on every tick so nothing depends on a single signal delivery.
        unsafe {
            let mut buf = [0u8; 512];
            while libc::read(sfd, buf.as_mut_ptr() as *mut _, buf.len()) > 0 {}
            loop {
                let mut status = 0;
                let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
                if pid <= 0 {
                    break;
                }
                let code = if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) };
                if let Some(i) = conns.iter().position(|c| c.pid == pid) {
                    let c = conns.remove(i);
                    reply(&c.s, &Resp { exit: Some(code), ..Default::default() });
                }
            }
        }
        // Client traffic on established connections: signals, or hang-up.
        let mut dead = vec![];
        for p in pfds.iter().skip(2) {
            if p.revents == 0 {
                continue;
            }
            let Some(c) = conns.iter().find(|c| c.s.as_raw_fd() == p.fd) else { continue };
            match recv_frame(&c.s) {
                Ok(Some((body, fds))) => {
                    fds.iter().for_each(|f| unsafe { libc::close(*f); });
                    if let Ok(r) = serde_json::from_slice::<Req>(&body) {
                        if r.op == "signal" && r.sig > 0 && r.sig < 65 {
                            unsafe { libc::kill(-c.pid, r.sig) };
                        }
                    }
                }
                _ => {
                    unsafe { libc::kill(-c.pid, libc::SIGKILL) };
                    dead.push(p.fd);
                }
            }
        }
        conns.retain(|c| !dead.contains(&c.s.as_raw_fd()));
        if pfds[0].revents != 0 {
            while let Ok((s, _)) = listener.accept() {
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
                if let Ok(Some((body, fds))) = recv_frame(&s) {
                    let req: Req = serde_json::from_slice(&body).unwrap_or_default();
                    match req.op.as_str() {
                        "status" => reply(&s, &Resp { live: Some(live_processes()), ..Default::default() }),
                        "exec" => match spawn(&req, &fds) {
                            Ok(pid) => {
                                reply(&s, &Resp { started: pid, ..Default::default() });
                                let _ = s.set_read_timeout(None);
                                conns.push(Conn { s, pid });
                            }
                            Err(e) => reply(&s, &Resp { error: Some(format!("{e:#}")), ..Default::default() }),
                        },
                        _ => reply(&s, &Resp { error: Some("bad request".into()), ..Default::default() }),
                    }
                    fds.iter().for_each(|f| unsafe { libc::close(*f); });
                }
            }
        }
    }
}

// ------------------------------------------------------------------ client (on the host)

static SIG_PIPE_W: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = SIG_PIPE_W.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let b = [sig as u8];
        unsafe { libc::write(fd, b.as_ptr() as *const _, 1) };
    }
}

fn read_resp(s: &UnixStream) -> Result<Resp> {
    let (body, fds) = recv_frame(s)?.ok_or_else(|| anyhow!("sandbox closed the connection (workspace stopped or killed)"))?;
    fds.iter().for_each(|f| unsafe { libc::close(*f); });
    serde_json::from_slice(&body).context("malformed reply from sandbox")
}

pub fn status(sock: &Path) -> Result<u32> {
    let s = crate::util::with_short_path(sock, |p| UnixStream::connect(p))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    send_frame(&s, &serde_json::to_vec(&Req { op: "status".into(), ..Default::default() })?, &[])?;
    read_resp(&s)?.live.ok_or_else(|| anyhow!("no status in reply"))
}

/// Run a command in the sandbox with the given stdio. `forward_signals` relays SIGINT/SIGTERM/
/// SIGHUP of this process to the command. Returns the exit code (124 on timeout).
/// `blocked` is asked about once a second while waiting; if it returns a reason, the wait ends
/// with that error (the command is killed as soon as its workspace runs again).
#[allow(clippy::too_many_arguments)]
pub fn exec(sock: &Path, argv: &[String], env: &BTreeMap<String, String>, cwd: &str, fds: [RawFd; 3], timeout: Option<Duration>, forward_signals: bool, tty: bool, blocked: &dyn Fn() -> Option<String>) -> Result<i32> {
    let s = crate::util::with_short_path(sock, |p| UnixStream::connect(p)).with_context(|| format!("connect {}", sock.display()))?;
    let req = Req { op: "exec".into(), argv: argv.to_vec(), env: env.clone(), cwd: cwd.into(), sig: 0, tty };
    send_frame(&s, &serde_json::to_vec(&req)?, &fds)?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    let r = read_resp(&s)?;
    if let Some(e) = r.error {
        bail!("{e}");
    }
    s.set_read_timeout(None)?;
    let mut sigfd = -1;
    if forward_signals {
        let mut p = [0i32; 2];
        unsafe {
            libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK);
            SIG_PIPE_W.store(p[1], std::sync::atomic::Ordering::Relaxed);
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as usize);
            }
        }
        sigfd = p[0];
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    let send_sig = |sig: i32| {
        let _ = send_frame(&s, &serde_json::to_vec(&Req { op: "signal".into(), sig, ..Default::default() }).unwrap_or_default(), &[]);
    };
    loop {
        let mut pfds = [libc::pollfd { fd: s.as_raw_fd(), events: libc::POLLIN, revents: 0 }, libc::pollfd { fd: sigfd, events: libc::POLLIN, revents: 0 }];
        let wait = match deadline {
            Some(d) => d.saturating_duration_since(Instant::now()).as_millis().min(1000) as i32,
            None => 1000,
        };
        unsafe { libc::poll(pfds.as_mut_ptr(), 2, wait) };
        if pfds[1].revents != 0 {
            let mut b = [0u8; 16];
            let n = unsafe { libc::read(sigfd, b.as_mut_ptr() as *mut _, b.len()) };
            for sig in b.iter().take(n.max(0) as usize) {
                send_sig(*sig as i32);
            }
        }
        if pfds[0].revents != 0 {
            let r = read_resp(&s)?;
            if let Some(code) = r.exit {
                return Ok(code);
            }
        }
        if let Some(d) = deadline {
            if Instant::now() >= d {
                send_sig(libc::SIGKILL);
                return Ok(124);
            }
        }
        if pfds[0].revents == 0 && pfds[1].revents == 0 {
            if let Some(why) = blocked() {
                bail!("{why}");
            }
        }
    }
}

fn pipe() -> Result<(RawFd, RawFd)> {
    let mut p = [0i32; 2];
    if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("pipe");
    }
    Ok((p[0], p[1]))
}

/// A relay thread: `done` fires at end of file; `waiting` is true while it has nothing to copy.
struct Pump {
    done: std::sync::mpsc::Receiver<()>,
    waiting: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Pump {
    /// Wait until everything written so far has been passed on: either end of file, or the
    /// relay has had nothing to read for `quiet`. A process that keeps the pipe open without
    /// writing (left in the background, or frozen) therefore cannot hold the caller up.
    fn drain(&self, quiet: Duration) {
        let mut idle_since: Option<Instant> = None;
        loop {
            if self.done.recv_timeout(Duration::from_millis(10)).is_ok() {
                return;
            }
            if self.waiting.load(std::sync::atomic::Ordering::Relaxed) {
                let t = *idle_since.get_or_insert_with(Instant::now);
                if t.elapsed() >= quiet {
                    return;
                }
            } else {
                idle_since = None;
            }
        }
    }
}

/// Copy `from` to `to` until end of file.
fn pump(from: RawFd, to: RawFd, close_to: bool) -> Pump {
    let (tx, done) = std::sync::mpsc::channel();
    let waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let w2 = waiting.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 65536];
        'outer: loop {
            w2.store(true, std::sync::atomic::Ordering::Relaxed);
            let n = unsafe { libc::read(from, buf.as_mut_ptr() as *mut _, buf.len()) };
            w2.store(false, std::sync::atomic::Ordering::Relaxed);
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if n <= 0 {
                break;
            }
            let mut off = 0isize;
            while off < n {
                let w = unsafe { libc::write(to, buf.as_ptr().add(off as usize) as *const _, (n - off) as usize) };
                if w < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                if w <= 0 {
                    break 'outer;
                }
                off += w;
            }
        }
        if close_to {
            unsafe { libc::close(to) };
        }
        let _ = tx.send(());
    });
    Pump { done, waiting }
}

/// Must this descriptor be relayed rather than handed over? Terminals, pipes and sockets
/// belong to whoever is waiting on the other end; a process that outlives the command (or is
/// frozen) and still holds one would keep that reader waiting, or keep reading a terminal.
/// Regular files and /dev/null are safe to pass as they are.
fn needs_relay(fd: RawFd) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    let kind = st.st_mode & libc::S_IFMT;
    kind == libc::S_IFIFO || kind == libc::S_IFSOCK || unsafe { libc::isatty(fd) } == 1
}

/// Restores the operator's terminal settings when dropped.
struct RawTerminal(libc::termios);
impl Drop for RawTerminal {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSADRAIN, &self.0) };
    }
}

/// Run a command for an operator, with this process's stdio.
///
/// The operator's terminal is never handed to the sandbox. A terminal file descriptor would
/// let any process that outlives the command keep reading what the operator types afterwards
/// (passwords included) and keep writing to their screen. So for each of stdin/stdout/stderr
/// that is a terminal, the sandbox gets a pipe — or, with `tty`, a pseudo-terminal created for
/// this one command — and this process relays. The same goes for a pipe or socket on stdout
/// or stderr: whoever reads it must see end of file when forge returns, whatever is still
/// running or frozen inside. Regular files, and a pipe on stdin, are passed as they are.
pub fn exec_from_terminal(sock: &Path, argv: &[String], env: &BTreeMap<String, String>, cwd: &str, timeout: Option<Duration>, tty: bool, blocked: &dyn Fn() -> Option<String>) -> Result<i32> {
    let is_tty = |fd: RawFd| unsafe { libc::isatty(fd) } == 1;
    if tty {
        if !is_tty(0) {
            bail!("--tty needs a terminal on stdin");
        }
        let (mut master, mut slave) = (0, 0);
        let saved = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            libc::tcgetattr(0, &mut t);
            let mut ws: libc::winsize = std::mem::zeroed();
            libc::ioctl(0, libc::TIOCGWINSZ, &mut ws);
            if libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), &t, &ws) != 0 {
                return Err(std::io::Error::last_os_error()).context("openpty");
            }
            libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
            let mut raw = t;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(0, libc::TCSADRAIN, &raw);
            RawTerminal(t)
        };
        let _input = pump(0, master, false);
        let output = pump(master, 1, false);
        // Follow window size changes.
        std::thread::spawn(move || {
            let mut last = (0u16, 0u16);
            loop {
                unsafe {
                    let mut ws: libc::winsize = std::mem::zeroed();
                    if libc::ioctl(0, libc::TIOCGWINSZ, &mut ws) == 0 && (ws.ws_row, ws.ws_col) != last {
                        last = (ws.ws_row, ws.ws_col);
                        libc::ioctl(master, libc::TIOCSWINSZ, &ws);
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        let mut env = env.clone();
        if let Ok(term) = std::env::var("TERM") {
            env.entry("TERM".into()).or_insert(term);
        }
        let res = exec(sock, argv, &env, cwd, [slave, slave, slave], timeout, false, true, blocked);
        unsafe { libc::close(slave) };
        output.drain(Duration::from_millis(200));
        drop(saved);
        return res;
    }
    let mut fds = [0, 1, 2];
    let mut ours = vec![]; // ends handed to the sandbox, closed here once it has them
    let mut outputs = vec![];
    if is_tty(0) {
        let (r, w) = pipe()?;
        fds[0] = r;
        ours.push(r);
        let _ = pump(0, w, true);
    }
    for fd in [1, 2] {
        if needs_relay(fd) {
            let (r, w) = pipe()?;
            fds[fd as usize] = w;
            ours.push(w);
            outputs.push(pump(r, fd, false));
        }
    }
    let res = exec(sock, argv, env, cwd, fds, timeout, true, false, blocked);
    ours.iter().for_each(|f| unsafe { libc::close(*f); });
    // Pass on everything the command wrote, but do not wait for a process it left behind.
    for o in &outputs {
        o.drain(Duration::from_millis(200));
    }
    res
}

/// Run a command and capture its output (bounded), for forge's own plumbing inside a workspace.
pub fn exec_capture(sock: &Path, argv: &[&str], timeout: Duration) -> Result<(i32, String, String)> {
    let mk = || -> Result<(std::fs::File, std::fs::File)> {
        let mut p = [0i32; 2];
        if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            bail!("pipe failed");
        }
        Ok(unsafe { (std::fs::File::from_raw_fd(p[0]), std::fs::File::from_raw_fd(p[1])) })
    };
    let (or, ow) = mk()?;
    let (er, ew) = mk()?;
    let null = std::fs::File::open("/dev/null")?;
    // Readers report over a channel so a process that keeps the pipe open cannot hang the host.
    let slurp = |mut f: std::fs::File| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut v = vec![];
            let _ = (&mut f).take(4 << 20).read_to_end(&mut v);
            let _ = tx.send(String::from_utf8_lossy(&v).to_string());
        });
        rx
    };
    let (to, te) = (slurp(or), slurp(er));
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let code = exec(sock, &argv, &BTreeMap::new(), "/workspace", [null.as_raw_fd(), ow.as_raw_fd(), ew.as_raw_fd()], Some(timeout), false, false, &|| None);
    drop(ow);
    drop(ew);
    let wait = Duration::from_secs(3);
    let (o, e) = (to.recv_timeout(wait).unwrap_or_default(), te.recv_timeout(wait).unwrap_or_default());
    Ok((code?, o, e))
}
