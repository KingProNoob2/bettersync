//! One running app per user: the first instance holds a lock file, and a
//! second one asks it to show itself instead of starting.
//!
//! The lock is an OS file lock (`File::try_lock`), so it goes away with the
//! process, even after a crash. The first instance listens on a loopback
//! TCP port, written next to the lock; a second instance connects and sends
//! `show`. Any local process could do that, and all it can do is open the
//! window.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

/// The outcome of [`acquire`].
#[derive(Debug)]
pub enum Acquired {
    /// This is the only instance.
    First(Instance),
    /// Another instance runs; it was asked to show itself.
    Running,
}

/// The first instance's lock. Released when dropped (or the process ends).
#[derive(Debug)]
pub struct Instance {
    _lock: File,
    listener: TcpListener,
}

const LOCK: &str = "instance.lock";
const PORT: &str = "instance.port";

/// Become the instance for `dir` (the app's data directory), or tell the
/// running one to show itself.
pub fn acquire(dir: &Path) -> std::io::Result<Acquired> {
    std::fs::create_dir_all(dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(LOCK))?;
    match lock.try_lock() {
        Ok(()) => {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            let port = listener.local_addr()?.port();
            std::fs::write(dir.join(PORT), port.to_string())?;
            Ok(Acquired::First(Instance {
                _lock: lock,
                listener,
            }))
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            // The running instance may be starting and not listening yet:
            // asking is best effort.
            if let Err(e) = ask_to_show(dir) {
                tracing::warn!("couldn't reach the running instance: {e}");
            }
            Ok(Acquired::Running)
        }
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

fn ask_to_show(dir: &Path) -> std::io::Result<()> {
    let mut text = String::new();
    File::open(dir.join(PORT))?.read_to_string(&mut text)?;
    let port: u16 = text
        .trim()
        .parse()
        .map_err(|_| std::io::Error::other("bad port file"))?;
    let mut s =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))?;
    s.write_all(b"show\n")
}

impl Instance {
    /// Call `on_show` (on a thread of its own) whenever another instance
    /// asks this one to show itself.
    pub fn listen(self, on_show: impl Fn() + Send + 'static) {
        let Self { _lock, listener } = self;
        let spawned = std::thread::Builder::new()
            .name("single-instance".into())
            .spawn(move || {
                let _lock = _lock;
                for stream in listener.incoming().flatten() {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut line = String::new();
                    if BufReader::new(stream).read_line(&mut line).is_ok() && line.trim() == "show"
                    {
                        on_show();
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::error!("single-instance listener: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_second_instance_asks_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let Acquired::First(first) = acquire(dir.path()).unwrap() else {
            panic!("the first instance must get the lock");
        };
        let (tx, rx) = mpsc::channel();
        first.listen(move || {
            let _ = tx.send(());
        });
        assert!(matches!(acquire(dir.path()).unwrap(), Acquired::Running));
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the first instance was asked to show itself");
    }
}
