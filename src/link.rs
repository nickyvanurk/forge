//! Reach a server that runs inside a workspace from the host, whatever the workspace's network.
//!
//! For each connection the host passes the accepted socket to a relay started inside the
//! sandbox, which connects to the server there. Nothing in the sandbox can use this to reach the
//! host: it only ever gets connections that someone on the host opened.
use crate::initproc;
use crate::store::Forge;
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const MAX_OPEN: usize = 256;

/// Serve until the workspace is gone.
pub fn link_main(root: &Path, ws: &str, port: u16, listen: &str) -> Result<()> {
    let f = Forge::open(root)?;
    let id = f.ws(ws)?.id;
    let sock = f.ws_sock(&id);
    let l = TcpListener::bind(listen).with_context(|| format!("listen on {listen}"))?;
    println!("{}", l.local_addr()?);
    std::io::stdout().flush()?;
    l.set_nonblocking(true)?;
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let mut p = libc::pollfd { fd: l.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, 2000) } <= 0 {
            if f.ws(&id).is_err() {
                return Ok(());
            }
            continue;
        }
        let Ok((s, _)) = l.accept() else { continue };
        if open.load(Ordering::SeqCst) >= MAX_OPEN {
            continue; // dropped: the browser tries again
        }
        s.set_nonblocking(false)?;
        let _ = s.set_nodelay(true);
        open.fetch_add(1, Ordering::SeqCst);
        let (sock, open) = (sock.clone(), open.clone());
        std::thread::spawn(move || {
            if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
                let argv = ["/forge/bin/forge".to_string(), "dial".into(), port.to_string()];
                let fd = s.as_raw_fd();
                let _ = initproc::exec(&sock, &argv, &BTreeMap::new(), "/", [fd, fd, null.as_raw_fd()], None, false, false, &|| None);
            }
            // The relay may have been killed: say goodbye for it.
            let _ = s.shutdown(Shutdown::Both);
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

/// Inside the sandbox: join the connection on stdin with the server on `port`.
pub fn dial_main(port: u16) -> Result<()> {
    let near = unsafe { TcpStream::from_raw_fd(0) };
    let any = [("127.0.0.1", port), ("::1", port)];
    let far = any.iter().find_map(|a| std::net::ToSocketAddrs::to_socket_addrs(a).ok()?.find_map(|a| TcpStream::connect_timeout(&a, Duration::from_secs(5)).ok()));
    let Some(far) = far else {
        let _ = near.shutdown(Shutdown::Both);
        return Ok(());
    };
    let _ = far.set_nodelay(true);
    let (n2, f2) = (near.try_clone()?, far.try_clone()?);
    let up = std::thread::spawn(move || copy(n2, f2));
    copy(far, near);
    let _ = up.join();
    Ok(())
}

/// Pass on what `from` says until it stops, then tell `to` so. A broken side ends both.
fn copy(mut from: TcpStream, mut to: TcpStream) {
    let mut buf = [0u8; 65536];
    loop {
        match from.read(&mut buf) {
            Ok(0) => {
                let _ = to.shutdown(Shutdown::Write);
                return;
            }
            Ok(n) if to.write_all(&buf[..n]).is_ok() => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            _ => {
                let _ = from.shutdown(Shutdown::Both);
                let _ = to.shutdown(Shutdown::Both);
                return;
            }
        }
    }
}
