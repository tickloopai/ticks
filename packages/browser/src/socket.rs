//! The local sockets between the native hosts and the Ticks, in a directory both sides derive from the
//! user alone. Each browser's native host serves the first of the numbered sockets that is free, and
//! each session's Tick connects to all of them. Chrome started from the desktop and Tickloop started
//! from a shell see different environments, so no environment variable takes part. Who may connect is
//! decided by `tick_relay`, which the sockets share with the one to the browsers on other computers.

use std::{
    io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

use tick_relay::{
    REMOTE_BROWSERS_SOCKET, ServedSocket,
    peer::{self, Entry},
    remote_browsers_directory,
};
use tickloop_platform::{
    directories::{named_for_this_user, temporary_of_this_user},
    lock::{LockFile, try_share_lock_open_file},
    private_files::verify_private_directory,
    sockets::verify_own_socket,
};
use tokio::net::UnixStream;

/// The numbers of the sockets in a directory: how many browsers can serve at once.
pub const SLOTS: RangeInclusive<usize> = 1..=8;

const DIRECTORY_NAME: &str = "tick-browser";

/// The name of the socket numbered `slot`.
pub fn socket_name(slot: usize) -> String {
    numbered("sock", slot)
}

/// The name of the file the host serving the socket numbered `slot` holds locked: whoever holds it
/// owns the socket.
fn lock_name(slot: usize) -> String {
    numbered("lock", slot)
}

fn numbered(extension: &str, slot: usize) -> String {
    if slot == 1 {
        format!("tick.{extension}")
    } else {
        format!("tick-{slot}.{extension}")
    }
}

/// Where the socket lives unless a test names another directory: `tick-browser-<uid>` in the user's
/// own temporary directory.
pub fn default_directory() -> io::Result<PathBuf> {
    Ok(temporary_of_this_user()?.join(named_for_this_user(DIRECTORY_NAME)))
}

/// Where Tickloop's Daemon serves the browsers on other computers: that of the config root this
/// program uses, as each has an account of its own. None without a config root.
pub fn remote_directory() -> Option<PathBuf> {
    remote_browsers_directory(&tick_packages::default_config_root()?).ok()
}

/// The runtime directory can change across logins. Keep the program entry locked while the
/// address is unchanged, including while the Daemon checks the peer after connect returns.
pub async fn connect_remote(client: &mut Option<Client>) -> Result<UnixStream, Unreachable> {
    let directory = remote_directory().ok_or(Unreachable::Absent)?;
    let socket = match client {
        Some(socket) if socket.directory == directory => socket,
        _ => client.insert(Client::new(directory)),
    };
    socket.connect_to(REMOTE_BROWSERS_SOCKET).await
}

/// Serves the first free socket in `directory`, creating the directory private to the user. Refused
/// with `AddrInUse` while other hosts hold all the locks there; a socket left by a host that died
/// is replaced.
pub fn listen(directory: &Path) -> io::Result<ServedSocket> {
    for slot in SLOTS {
        if let Some(served) = ServedSocket::open(directory, &socket_name(slot), &lock_name(slot))? {
            return Ok(served);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AddrInUse,
        "eight browsers are serving Tickloop already; close one of them to use this one",
    ))
}

/// Whether a native host serves a socket in `directory`, told by the locks without connecting, so
/// the host sees nothing of the question.
pub fn is_served(directory: &Path) -> bool {
    let mut slots = SLOTS;
    slots.any(|slot| {
        LockFile::open_existing_unless_link(&directory.join(lock_name(slot)))
            // A shared lock taken and let go at once; it fails only while a host holds the lock.
            .and_then(|lock| try_share_lock_open_file(lock.file()))
            .is_ok_and(|is_free| !is_free)
    })
}

/// Why a Tick has no connection to a socket.
#[derive(Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// Nothing serves it.
    Absent,
    /// A program serves it, and the Tick does not use it for the reason given.
    Refused(String),
}

/// What the user does about a host this program does not know: in practice the one of an earlier
/// version, which its browser keeps running.
const UNKNOWN_HOST: &str = "the browser still runs the connection program of an earlier tick-browser, which this Tick cannot check. Reload the Tickloop extension in chrome://extensions or restart the browser, once; the extension is installed and needs nothing else";

/// A Tick's side of the sockets in a directory.
pub struct Client {
    directory: PathBuf,
    program: Option<Entry>,
}

impl Client {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            program: None,
        }
    }

    /// Connects to the native host serving the socket numbered `slot`.
    pub async fn connect(&mut self, slot: usize) -> Result<UnixStream, Unreachable> {
        self.connect_to(&socket_name(slot)).await
    }

    /// Connects to the socket `name`, in the user's private directory, and checks which program
    /// serves it before anything is sent or read. A missing directory is not made.
    async fn connect_to(&mut self, name: &str) -> Result<UnixStream, Unreachable> {
        let path = self.directory.join(name);
        if verify_private_directory(&self.directory, "the directory of the local sockets").is_err()
            || verify_own_socket(&path).is_err()
        {
            return Err(Unreachable::Absent);
        }
        let unchecked = |error: io::Error| {
            Unreachable::Refused(format!(
                "cannot check the program serving {}: {error}",
                path.display()
            ))
        };
        match &mut self.program {
            Some(program) => program.keep().map_err(unchecked)?,
            None => self.program = Some(Entry::register(&self.directory).map_err(unchecked)?),
        }
        let stream = UnixStream::connect(&path)
            .await
            .map_err(|_| Unreachable::Absent)?;
        if peer::is_known(&self.directory, &stream).map_err(unchecked)? {
            Ok(stream)
        } else {
            Err(Unreachable::Refused(UNKNOWN_HOST.to_owned()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Connects to the socket numbered `slot` in `directory` as a new Tick does.
    async fn connect(directory: &Path, slot: usize) -> Result<UnixStream, Unreachable> {
        Client::new(directory.to_owned()).connect(slot).await
    }

    #[tokio::test]
    async fn each_host_serves_the_first_free_socket_private_to_the_user() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("socket");
        assert!(!is_served(&directory));
        let mut hosts: Vec<_> = SLOTS.map(|_| listen(&directory).unwrap()).collect();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        for (slot, host) in SLOTS.zip(&hosts) {
            assert_eq!(mode(host.path()), 0o600);
            let name = match slot {
                1 => "tick.sock".to_owned(),
                _ => format!("tick-{slot}.sock"),
            };
            assert_eq!(host.path(), directory.join(name));
            let connected = connect(&directory, slot).await.unwrap();
            drop((connected, host.accept().await.unwrap()));
        }
        // All are taken.
        let error = listen(&directory).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);

        // A host that stops leaves its socket to the next one, and the others keep theirs.
        let third = hosts.remove(2);
        let path = third.path().to_owned();
        drop(third);
        assert!(!path.exists());
        assert_eq!(
            connect(&directory, 3).await.unwrap_err(),
            Unreachable::Absent
        );
        assert!(is_served(&directory));
        hosts.push(listen(&directory).unwrap());
        assert_eq!(hosts.last().unwrap().path(), path);
        drop(hosts);
        assert!(!is_served(&directory));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hosts_started_at_once_each_serve_a_socket_of_their_own() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("socket");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let opened: Vec<_> = (0..8)
            .map(|_| {
                let (directory, barrier) = (directory.clone(), barrier.clone());
                tokio::task::spawn_blocking(move || {
                    barrier.wait();
                    listen(&directory)
                })
            })
            .collect();
        let mut serving = Vec::new();
        for opened in opened {
            serving.push(opened.await.unwrap().unwrap());
        }
        let mut paths: Vec<_> = serving.iter().map(|host| host.path().to_owned()).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 8);
    }

    #[tokio::test]
    async fn a_directory_others_can_enter_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("shared");
        let host = listen(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            listen(&directory).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            connect(&directory, 1).await.unwrap_err(),
            Unreachable::Absent
        );
        drop(host);
        let link = root.path().join("link");
        std::os::unix::fs::symlink(root.path(), &link).unwrap();
        assert!(listen(&link).is_err());
    }

    #[test]
    fn the_default_directory_belongs_to_this_user() {
        let directory = default_directory().unwrap();
        assert!(directory.is_absolute());
        assert_eq!(
            directory.file_name().unwrap().to_str().unwrap(),
            format!("tick-browser-{}", unsafe { libc::getuid() })
        );
        // A Unix socket path has room for about a hundred bytes.
        assert!(directory.join(socket_name(8)).as_os_str().len() < 100);
    }
}
