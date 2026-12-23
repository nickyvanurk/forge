//! Small shared helpers: ids, time, subprocesses, file locks, durable writes, tree walking.
use anyhow::{anyhow, bail, Context, Result};
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Test hook: when FORGE_FAILPOINT names this point, die on the spot as a crash would.
pub fn failpoint(name: &str) {
    if std::env::var("FORGE_FAILPOINT").ok().as_deref() == Some(name) {
        eprintln!("forge: failpoint {name}");
        unsafe { libc::_exit(99) };
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// 12 hex chars from the kernel RNG. Short on purpose: ids end up in overlay mount options.
pub fn new_id() -> String {
    let mut b = [0u8; 6];
    let mut f = File::open("/dev/urandom").expect("open /dev/urandom");
    f.read_exact(&mut b).expect("read /dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !s.starts_with('.')
        && !s.starts_with('-')
}

pub fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Run to completion, capture output, fail with stderr on non-zero exit.
pub fn run(cmd: &mut Command) -> Result<Output> {
    let out = cmd.stdin(Stdio::null()).output().with_context(|| format!("spawn {:?}", cmd.get_program()))?;
    if !out.status.success() {
        bail!(
            "{:?} {:?} failed ({}): {}",
            cmd.get_program(),
            cmd.get_args().collect::<Vec<_>>(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out)
}

pub fn run_out(cmd: &mut Command) -> Result<String> {
    Ok(String::from_utf8_lossy(&run(cmd)?.stdout).trim().to_string())
}

/// Host-side git that ignores the user's and the system's configuration, never prompts and
/// never runs hooks from a repository it reads.
pub fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    c.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "forge")
        .env("GIT_AUTHOR_EMAIL", "forge@localhost")
        .env("GIT_COMMITTER_NAME", "forge")
        .env("GIT_COMMITTER_EMAIL", "forge@localhost")
        .args(["-c", "core.hooksPath=/dev/null", "-c", "gc.auto=0", "-c", "protocol.ext.allow=never"]);
    c
}

/// Flush the whole filesystem holding `path`, so data written by a sandboxed job is durable
/// before the database says it exists.
pub fn syncfs(path: &Path) -> Result<()> {
    let f = File::open(path)?;
    if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("syncfs");
    }
    Ok(())
}

/// Recreate `src` under `dst` with hard links for files. Used to hand immutable artifacts to a
/// workspace through a read-only mount without copying them.
pub fn link_tree(src: &Path, dst: &Path) -> Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            link_tree(&e.path(), &dst.join(e.file_name()))?;
        }
    } else if md.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
    } else if md.is_file() {
        fs::hard_link(src, dst)?;
    }
    Ok(())
}

pub fn fsync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all().with_context(|| format!("fsync {}", dir.display()))
}

/// Write-to-temp, fsync, rename, fsync parent: readers see the old or the new file, never a torn one.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or_else(|| anyhow!("no parent for {}", path.display()))?;
    let tmp = dir.join(format!(".tmp-{}", new_id()));
    {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    fsync_dir(dir)
}

/// Advisory file lock, released when dropped or when the holder dies.
pub struct Flock(#[allow(dead_code)] File);

impl Flock {
    fn open(path: &Path) -> Result<File> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).with_context(|| format!("open lock {}", path.display()))
    }
    /// Wait for the lock, but never forever: a forge command must always come back. The bound
    /// is far longer than any operation legitimately holds a lock.
    pub fn exclusive(path: &Path) -> Result<Flock> {
        Self::exclusive_within(path, std::time::Duration::from_secs(4 * 3600))
    }

    pub fn exclusive_within(path: &Path, max: std::time::Duration) -> Result<Flock> {
        let f = Self::open(path)?;
        let t0 = std::time::Instant::now();
        let mut nap = 1u64;
        loop {
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Flock(f));
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EWOULDBLOCK) && e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e).context("flock");
            }
            if t0.elapsed() > max {
                bail!("{} is still held by another forge operation after {} s", path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), max.as_secs());
            }
            std::thread::sleep(std::time::Duration::from_millis(nap));
            nap = (nap * 2).min(50);
        }
    }
    pub fn try_exclusive(path: &Path) -> Result<Option<Flock>> {
        let f = Self::open(path)?;
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(Flock(f)));
        }
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(None)
        } else {
            Err(e).context("flock")
        }
    }
}

fn cpath(p: &Path) -> Result<CString> {
    Ok(CString::new(p.as_os_str().as_bytes())?)
}

const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// Remove a tree that hostile code may have filled with unreadable directories or nested
/// thousands of levels deep. Never follows symlinks, never recurses (so depth cannot overflow
/// the stack) and holds one directory descriptor at a time (so depth cannot exhaust them).
/// Only call on paths nothing else can still write to (stopped workspace, trash).
pub fn remove_tree(path: &Path) -> Result<()> {
    let md = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if !md.is_dir() {
        return fs::remove_file(path).with_context(|| format!("unlink {}", path.display()));
    }
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    let c = cpath(path)?;
    let oserr = |what: &str| anyhow!("{what} under {}: {}", path.display(), std::io::Error::last_os_error());
    unsafe {
        let mut fd = libc::open(c.as_ptr(), DIR_FLAGS);
        if fd < 0 {
            return Err(oserr("open"));
        }
        let mut depth = 0u64;
        loop {
            // Empty the directory `fd` of everything but non-empty subdirectories; step into
            // the first of those. When nothing is left, step back up and remove it from there.
            let dup = libc::dup(fd);
            let dir = libc::fdopendir(dup);
            if dir.is_null() {
                libc::close(dup);
                libc::close(fd);
                return Err(oserr("read directory"));
            }
            libc::rewinddir(dir);
            let mut descend: Option<CString> = None;
            loop {
                let e = libc::readdir(dir);
                if e.is_null() {
                    break;
                }
                let name = std::ffi::CStr::from_ptr((*e).d_name.as_ptr());
                let nb = name.to_bytes();
                if nb == b"." || nb == b".." {
                    continue;
                }
                let mut st: libc::stat = std::mem::zeroed();
                if libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                    continue;
                }
                if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                    if libc::unlinkat(fd, name.as_ptr(), libc::AT_REMOVEDIR) == 0 {
                        continue;
                    }
                    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if errno != libc::ENOTEMPTY && errno != libc::EEXIST {
                        libc::closedir(dir);
                        libc::close(fd);
                        return Err(oserr("rmdir"));
                    }
                    descend = Some(name.to_owned());
                    break;
                } else if libc::unlinkat(fd, name.as_ptr(), 0) != 0 {
                    libc::closedir(dir);
                    libc::close(fd);
                    return Err(oserr("unlink"));
                }
            }
            libc::closedir(dir);
            match descend {
                Some(name) => {
                    libc::fchmodat(fd, name.as_ptr(), 0o700, 0);
                    let child = libc::openat(fd, name.as_ptr(), DIR_FLAGS);
                    if child < 0 {
                        libc::close(fd);
                        return Err(oserr("open directory"));
                    }
                    libc::close(fd);
                    fd = child;
                    depth += 1;
                }
                None if depth == 0 => break,
                None => {
                    let up = libc::openat(fd, c"..".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
                    libc::close(fd);
                    if up < 0 {
                        return Err(oserr("open parent"));
                    }
                    fd = up;
                    depth -= 1;
                }
            }
        }
        libc::close(fd);
    }
    fs::remove_dir(path).with_context(|| format!("remove {}", path.display()))
}

/// Inode count reported for a tree too deep to measure; far above any quota.
pub const DU_TOO_DEEP: u64 = 1 << 60;
const DU_MAX_DEPTH: u32 = 256;

/// Disk usage of a tree: (allocated bytes, inode count). Walks by directory descriptor with
/// O_NOFOLLOW, so code that swaps a directory for a symlink while it is being measured cannot
/// send the walk into the host's files. A tree nested deeper than 256 levels reports
/// `DU_TOO_DEEP` inodes instead of being followed.
pub fn du(path: &Path) -> (u64, u64) {
    unsafe fn walk(fd: i32, depth: u32, tot: &mut (u64, u64)) {
        let dir = libc::fdopendir(fd);
        if dir.is_null() {
            libc::close(fd);
            return;
        }
        loop {
            let e = libc::readdir(dir);
            if e.is_null() {
                break;
            }
            let name = std::ffi::CStr::from_ptr((*e).d_name.as_ptr());
            let nb = name.to_bytes();
            if nb == b"." || nb == b".." {
                continue;
            }
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstatat(fd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                continue;
            }
            tot.0 += st.st_blocks as u64 * 512;
            tot.1 += 1;
            if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
                if depth >= DU_MAX_DEPTH {
                    tot.1 = tot.1.max(DU_TOO_DEEP);
                    continue;
                }
                let child = libc::openat(fd, name.as_ptr(), DIR_FLAGS);
                if child >= 0 {
                    walk(child, depth + 1, tot);
                }
            }
        }
        libc::closedir(dir);
    }
    let Ok(md) = fs::symlink_metadata(path) else { return (0, 0) };
    let mut tot = (md.blocks() * 512, 1u64);
    if md.is_dir() {
        if let Ok(c) = cpath(path) {
            let fd = unsafe { libc::open(c.as_ptr(), DIR_FLAGS) };
            if fd >= 0 {
                unsafe { walk(fd, 0, &mut tot) };
            }
        }
    }
    tot
}

/// True when the filesystem holding `path` is below the reserve (bytes) or nearly out of inodes.
pub fn fs_low(path: &Path, reserve: u64) -> Result<(bool, u64)> {
    let c = cpath(path)?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error()).context("statvfs");
    }
    let free = s.f_bavail * s.f_frsize;
    let inodes_low = s.f_files > 0 && s.f_favail < (s.f_files / 100).min(200_000);
    Ok((free < reserve || inodes_low, free))
}

pub fn fs_free(path: &Path) -> Result<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error()).context("statvfs");
    }
    Ok((s.f_bavail * s.f_frsize, s.f_favail))
}

pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('K') | Some('k') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') | Some('m') => (&s[..s.len() - 1], 1 << 20),
        Some('G') | Some('g') => (&s[..s.len() - 1], 1 << 30),
        Some('T') | Some('t') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    let n: f64 = num.trim().parse().with_context(|| format!("bad size {s:?}"))?;
    if n < 0.0 {
        bail!("negative size {s:?}");
    }
    Ok((n * mult as f64) as u64)
}

pub fn human(b: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{b}B") } else { format!("{v:.1}{}", U[i]) }
}

fn lgetxattrs(path: &Path) -> Vec<(CString, Vec<u8>)> {
    let Ok(c) = cpath(path) else { return vec![] };
    let need = unsafe { libc::llistxattr(c.as_ptr(), std::ptr::null_mut(), 0) };
    if need <= 0 {
        return vec![];
    }
    let mut names = vec![0u8; need as usize + 256];
    let n = unsafe { libc::llistxattr(c.as_ptr(), names.as_mut_ptr() as *mut libc::c_char, names.len()) };
    if n <= 0 {
        return vec![];
    }
    let mut out = vec![];
    for name in names[..n as usize].split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let Ok(cn) = CString::new(name) else { continue };
        let need = unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), std::ptr::null_mut(), 0) };
        if need < 0 {
            continue;
        }
        let mut val = vec![0u8; need as usize + 64];
        let m = unsafe { libc::lgetxattr(c.as_ptr(), cn.as_ptr(), val.as_mut_ptr() as *mut libc::c_void, val.len()) };
        if m >= 0 {
            val.truncate(m as usize);
            out.push((cn, val));
        }
    }
    out
}

/// Copy one regular file, holes included as holes: a workspace full of huge sparse files
/// must not turn into that many real bytes on the host when it is checkpointed. Refuses
/// anything that is not a regular file once opened (no symlink is ever followed).
fn copy_file_sparse(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let s = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(src)?;
    let md = s.metadata()?;
    if !md.is_file() {
        bail!("not a regular file");
    }
    let d = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
    d.set_len(md.len())?;
    let (sfd, dfd) = (s.as_raw_fd(), d.as_raw_fd());
    let mut off: i64 = 0;
    let mut buf: Vec<u8> = vec![];
    loop {
        let data = unsafe { libc::lseek(sfd, off, libc::SEEK_DATA) };
        if data < 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::ENXIO) {
                break; // no data past `off`
            }
            return Err(e).context("seek data");
        }
        let hole = unsafe { libc::lseek(sfd, data, libc::SEEK_HOLE) };
        if hole < 0 {
            return Err(std::io::Error::last_os_error()).context("seek hole");
        }
        let (mut i, mut o) = (data, data);
        while i < hole {
            let n = unsafe { libc::copy_file_range(sfd, &mut i, dfd, &mut o, (hole - i) as usize, 0) };
            if n > 0 {
                continue;
            }
            if n == 0 {
                break; // source shrank underneath us
            }
            // Fall back to read/write for filesystems without copy_file_range.
            if buf.is_empty() {
                buf = vec![0u8; 1 << 20];
            }
            let want = ((hole - i) as usize).min(buf.len());
            let r = unsafe { libc::pread(sfd, buf.as_mut_ptr() as *mut _, want, i) };
            if r < 0 {
                return Err(std::io::Error::last_os_error()).context("read");
            }
            if r == 0 {
                break;
            }
            let mut done = 0isize;
            while done < r {
                let w = unsafe { libc::pwrite(dfd, buf.as_ptr().add(done as usize) as *const _, (r - done) as usize, o + done as i64) };
                if w <= 0 {
                    return Err(std::io::Error::last_os_error()).context("write");
                }
                done += w;
            }
            i += r as i64;
            o += r as i64;
        }
        if hole <= off {
            break;
        }
        off = hole;
    }
    Ok(())
}

/// Copy an overlay upper directory faithfully: files, directories, symlinks, fifos, whiteouts
/// (char 0:0, which any user may create since Linux 5.8), modes, mtimes and `user.*` xattrs
/// (which carry overlayfs opaque markers). The source must be quiescent (workspace frozen).
pub fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let md = fs::symlink_metadata(src).with_context(|| format!("stat {}", src.display()))?;
    let ft = md.file_type();
    let cdst = CString::new(dst.as_os_str().as_bytes())?;
    if ft.is_dir() {
        fs::create_dir(dst).with_context(|| format!("mkdir {}", dst.display()))?;
        for e in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
    } else if ft.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
    } else if ft.is_file() {
        copy_file_sparse(src, dst).with_context(|| format!("copy {}", src.display()))?;
    } else if ft.is_char_device() && md.rdev() == 0 {
        if unsafe { libc::mknod(cdst.as_ptr(), libc::S_IFCHR, 0) } != 0 {
            return Err(std::io::Error::last_os_error()).context("mknod whiteout");
        }
    } else if ft.is_fifo() {
        if unsafe { libc::mkfifo(cdst.as_ptr(), md.mode() & 0o7777) } != 0 {
            return Err(std::io::Error::last_os_error()).context("mkfifo");
        }
    } else {
        return Ok(()); // sockets and foreign device nodes carry no state worth keeping
    }
    for (name, val) in lgetxattrs(src) {
        if name.as_bytes().starts_with(b"user.") {
            unsafe { libc::lsetxattr(cdst.as_ptr(), name.as_ptr(), val.as_ptr() as *const libc::c_void, val.len(), 0) };
        }
    }
    if !ft.is_symlink() {
        fs::set_permissions(dst, fs::Permissions::from_mode(md.mode() & 0o7777))?;
    }
    let times = [
        libc::timespec { tv_sec: md.atime(), tv_nsec: md.atime_nsec() },
        libc::timespec { tv_sec: md.mtime(), tv_nsec: md.mtime_nsec() },
    ];
    unsafe { libc::utimensat(libc::AT_FDCWD, cdst.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) };
    Ok(())
}

/// Join `rel` under `base`, refusing absolute paths, `..`, and any symlink on the way.
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    let mut p = base.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(c) => {
                p.push(c);
                if let Ok(md) = fs::symlink_metadata(&p) {
                    if md.file_type().is_symlink() {
                        bail!("{} is a symlink", p.display());
                    }
                }
            }
            std::path::Component::CurDir => {}
            _ => bail!("unsafe path {rel:?}"),
        }
    }
    Ok(p)
}

/// Calls `f` with a short name for `path`. A unix socket address holds at most 107 bytes, which a
/// store in a deep directory exceeds, so the socket is reached through its open parent directory.
pub fn with_short_path<T>(path: &Path, f: impl FnOnce(&Path) -> std::io::Result<T>) -> std::io::Result<T> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { return f(path) };
    let dir = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY).open(dir)?;
    f(&Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string()).join(name))
}
