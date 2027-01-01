//! The local sockets between the native hosts and the Ticks: Unix domain sockets that only the user
//! can reach, in a directory both sides derive from the user alone. Each browser's native host serves
//! the first of the numbered sockets that is free, and each session's Tick connects to all of them.
//! Chrome started from the desktop and Tickloop started from a shell see different environments, so
//! no environment variable takes part.

use std::{
    ffi::CString,
    fs::{File, OpenOptions},
    io,
    ops::RangeInclusive,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
};

use tokio::net::{UnixListener, UnixStream};

use crate::peer::{self, Entry};

/// The numbers of the sockets in a directory: how many browsers can serve at once.
pub const SLOTS: RangeInclusive<usize> = 1..=8;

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

pub(crate) fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// Where the socket lives unless a test names another directory: `tick-browser-<uid>` in the user's
/// own temporary directory.
pub fn default_directory() -> io::Result<PathBuf> {
    Ok(base()?.join(format!("tick-browser-{}", uid())))
}

/// The user's temporary directory as the system names it for every process of the user.
#[cfg(target_os = "macos")]
fn base() -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buffer = vec![0u8; libc::PATH_MAX as usize];
    let length = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if length == 0 || length > buffer.len() {
        return Err(io::Error::other(
            "the system names no temporary directory for this user",
        ));
    }
    // The length counts the terminating NUL.
    buffer.truncate(length - 1);
    Ok(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

/// The user's runtime directory when the system made one for the user, and `/tmp` otherwise.
#[cfg(not(target_os = "macos"))]
fn base() -> io::Result<PathBuf> {
    let runtime = PathBuf::from(format!("/run/user/{}", uid()));
    Ok(match std::fs::symlink_metadata(&runtime) {
        Ok(metadata) if is_private(&metadata) => runtime,
        _ => PathBuf::from("/tmp"),
    })
}

/// A directory of the user's that no one else can enter.
pub(crate) fn is_private(metadata: &std::fs::Metadata) -> bool {
    metadata.is_dir() && metadata.uid() == uid() && metadata.mode() & 0o077 == 0
}

/// Checks that `directory` is the user's own, private directory, as a symbolic link is not.
fn check_private(directory: &Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(directory)?;
    if is_private(&metadata) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be a directory of this user's that others cannot enter",
                directory.display()
            ),
        ))
    }
}

/// A file's device and inode, which tell it apart from another one put at its path.
pub(crate) type Identity = (u64, u64);

pub(crate) fn identity(path: &Path) -> io::Result<Identity> {
    let metadata = std::fs::symlink_metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(crate) fn file_identity(file: &File) -> io::Result<Identity> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

/// The socket a native host serves while it holds the lock beside it. Only the socket this host bound
/// is removed when it stops serving, never one that took its place.
pub struct Listening {
    pub listener: UnixListener,
    path: PathBuf,
    socket: Identity,
    lock_path: PathBuf,
    lock: Identity,
    /// Held open, and so locked, until the host stops serving; the lock file itself stays.
    _lock: File,
    program: Entry,
}

impl Listening {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keeps the socket where the Ticks look for it. The system removes temporary files nobody has
    /// used for days, so the directory, this program's entry, the lock and the socket are touched; a
    /// socket that is gone or replaced anyway is bound again, while this host's lock is still the
    /// one in the directory. True when the socket was bound again.
    pub fn refresh(&mut self) -> io::Result<bool> {
        let directory = self.path.parent().expect("the socket has a directory");
        touch(directory)?;
        self.program.keep()?;
        if identity(&self.lock_path).ok() != Some(self.lock) {
            return Err(io::Error::other(format!(
                "{} was removed while this host held it",
                self.lock_path.display()
            )));
        }
        touch(&self.lock_path)?;
        if identity(&self.path).ok() == Some(self.socket) {
            touch(&self.path)?;
            return Ok(false);
        }
        let (listener, socket) = bind(&self.path)?;
        self.listener = listener;
        self.socket = socket;
        Ok(true)
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        if identity(&self.path).ok() == Some(self.socket) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Sets `path`'s times to now, without following a symbolic link.
pub(crate) fn touch(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let result = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
            std::ptr::null(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Binds the socket at `path`, replacing what is there; only the holder of the lock does this.
fn bind(path: &Path) -> io::Result<(UnixListener, Identity)> {
    match std::fs::remove_file(path) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, identity(path)?))
}

/// Takes `file`'s lock with `operation` without waiting: false when another holder keeps it out.
pub(crate) fn try_lock(file: &File, operation: libc::c_int) -> io::Result<bool> {
    if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(error)
    }
}

/// Serves the first free socket in `directory`, creating the directory private to the user. Refused
/// with `AddrInUse` while other hosts hold all the locks there; a socket left by a host that died
/// is replaced.
pub fn listen(directory: &Path) -> io::Result<Listening> {
    match std::fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    check_private(directory)?;
    let program = Entry::register(directory)?;
    for slot in SLOTS {
        let lock_path = directory.join(lock_name(slot));
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)?;
        if !try_lock(&lock_file, libc::LOCK_EX)? {
            continue;
        }
        let path = directory.join(socket_name(slot));
        let (listener, socket) = bind(&path)?;
        return Ok(Listening {
            listener,
            path,
            socket,
            lock: identity(&lock_path)?,
            lock_path,
            _lock: lock_file,
            program,
        });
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
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join(lock_name(slot)))
            // A shared lock taken and let go at once; it fails only while a host holds the lock.
            .is_ok_and(|file| matches!(try_lock(&file, libc::LOCK_SH), Ok(false)))
    })
}

/// Why a Tick has no connection to a socket.
#[derive(Debug, PartialEq, Eq)]
pub enum Unreachable {
    /// No host serves it.
    Absent,
    /// A host serves it, and the Tick does not use it for the reason given.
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

    /// Connects to the native host serving the socket numbered `slot`, in the user's private
    /// directory, and checks which program it is before anything is sent or read.
    pub async fn connect(&mut self, slot: usize) -> Result<UnixStream, Unreachable> {
        let path = self.directory.join(socket_name(slot));
        if check_private(&self.directory).is_err() || identity(&path).is_err() {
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
    use super::*;

    /// Connects to the socket numbered `slot` in `directory` as a new Tick does.
    async fn connect(directory: &Path, slot: usize) -> Result<UnixStream, Unreachable> {
        Client::new(directory.to_owned()).connect(slot).await
    }

    fn private_directory(path: &Path) {
        std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }

    #[tokio::test]
    async fn each_host_serves_the_first_free_socket_private_to_the_user() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("socket");
        assert!(!is_served(&directory));
        let mut hosts: Vec<_> = SLOTS.map(|_| listen(&directory).unwrap()).collect();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(&directory), 0o700);
        for (slot, host) in SLOTS.zip(&hosts) {
            assert_eq!(mode(host.path()), 0o600);
            let name = match slot {
                1 => "tick.sock".to_owned(),
                _ => format!("tick-{slot}.sock"),
            };
            assert_eq!(host.path(), directory.join(name));
            let connected = connect(&directory, slot).await.unwrap();
            drop((connected, host.listener.accept().await.unwrap()));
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

    #[tokio::test]
    async fn a_socket_left_by_a_host_that_died_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("socket");
        private_directory(&directory);
        // A socket nothing serves any more, as a killed host leaves it.
        drop(std::os::unix::net::UnixListener::bind(directory.join(socket_name(1))).unwrap());
        assert_eq!(
            connect(&directory, 1).await.unwrap_err(),
            Unreachable::Absent
        );
        let listening = listen(&directory).unwrap();
        assert!(connect(&directory, 1).await.is_ok());
        drop(listening);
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
    async fn a_socket_removed_under_a_host_is_bound_again_and_never_lets_a_second_host_in() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("socket");
        let mut first = listen(&directory).unwrap();
        std::fs::remove_file(first.path()).unwrap();
        // Another host started now still finds the lock held, and takes the next.
        let second = listen(&directory).unwrap();
        assert_eq!(second.path(), directory.join(socket_name(2)));
        assert!(connect(&directory, 1).await.is_err());
        assert!(first.refresh().unwrap());
        let connected = connect(&directory, 1).await.unwrap();
        drop((connected, first.listener.accept().await.unwrap()));
        assert!(!first.refresh().unwrap());

        // Whatever took the socket's place is not removed when the host stops serving.
        std::fs::remove_file(first.path()).unwrap();
        let other = std::os::unix::net::UnixListener::bind(first.path()).unwrap();
        let path = first.path().to_owned();
        drop(first);
        assert!(path.exists());
        drop(other);
    }

    #[tokio::test]
    async fn a_directory_others_can_enter_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("shared");
        private_directory(&directory);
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
            format!("tick-browser-{}", uid())
        );
        // A Unix socket path has room for about a hundred bytes.
        assert!(directory.join(socket_name(8)).as_os_str().len() < 100);
    }
}
