//! Which program is at the other end of the local socket. Each `tick-browser` that serves or connects
//! keeps an entry in the socket directory: an empty file named by the device and inode of its
//! executable, locked for as long as it runs. A peer is known when its executable has such an entry.
//! The identity is read from the running process, so it holds after an update moved and deleted the
//! file the process was started from.

use std::{
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use tokio::net::UnixStream;

use crate::socket::{Identity, file_identity, identity, is_private, touch, try_lock, uid};

const ENTRY_PREFIX: &str = "program-";

/// A running program's executable, by its device and inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Executable {
    device: u64,
    inode: u64,
}

impl Executable {
    fn entry_name(self) -> String {
        format!("{ENTRY_PREFIX}{}-{}", self.device, self.inode)
    }
}

/// This program's entry in a socket directory, held for as long as the program runs.
pub struct Entry {
    path: PathBuf,
    identity: Identity,
    /// Held open, and so locked.
    _file: File,
}

impl Entry {
    /// Enters this program in `directory`, which must be the user's private one, and removes the
    /// entries no running program holds.
    pub fn register(directory: &Path) -> io::Result<Self> {
        let folder = open_private(directory)?;
        let name = executable_of(std::process::id())?.entry_name();
        for entry in std::fs::read_dir(directory)? {
            let other = entry?.file_name();
            if other != name.as_str() && other.as_bytes().starts_with(ENTRY_PREFIX.as_bytes()) {
                is_held(&directory.join(other))?;
            }
        }
        let path = directory.join(&name);
        loop {
            let file = create_in(&folder, &name)?;
            // Waits only while another program looks whether the entry is held.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let held = file_identity(&file)?;
            // Otherwise that program removed it before it was locked.
            if identity(&path).ok() == Some(held) {
                return Ok(Self {
                    path,
                    identity: held,
                    _file: file,
                });
            }
        }
    }

    /// Keeps the entry from the system's cleaning of old temporary files, and enters the program
    /// again when it is gone anyway.
    pub fn keep(&mut self) -> io::Result<()> {
        if identity(&self.path).ok() == Some(self.identity) {
            return touch(&self.path);
        }
        let directory = self.path.parent().expect("an entry has a directory");
        *self = Self::register(directory)?;
        Ok(())
    }
}

/// Whether the program at the other end of `stream` is this user's and has an entry in `directory`.
pub fn is_known(directory: &Path, stream: &UnixStream) -> io::Result<bool> {
    if stream.peer_cred()?.uid() != uid() {
        return Ok(false);
    }
    let executable = executable_of_peer(stream)?;
    open_private(directory)?;
    is_held(&directory.join(executable.entry_name()))
}

/// Whether a running program holds the entry at `path`. One that none holds is removed: its
/// program ended, and once that file is deleted too another one can get its inode.
fn is_held(path: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if !try_lock(&file, libc::LOCK_EX)? {
        return Ok(true);
    }
    if identity(path).ok() == Some(file_identity(&file)?) {
        std::fs::remove_file(path)?;
    }
    Ok(false)
}

/// Opens `directory` without following a link, and checks that it is the user's private one.
fn open_private(directory: &Path) -> io::Result<File> {
    let folder = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(directory)?;
    if is_private(&folder.metadata()?) {
        Ok(folder)
    } else {
        Err(io::Error::from(io::ErrorKind::PermissionDenied))
    }
}

/// Opens the empty file `name` in the directory `folder`, creating it when there is none, without
/// following a link. Programs that start at once do this together, and on macOS `openat` with
/// `O_CREAT` alone fails with `ENOENT` for those that lose the race to create the file. So it is
/// created with `O_EXCL`, which says so when another program was first, and then opened.
fn create_in(folder: &File, name: &str) -> io::Result<File> {
    let name = CString::new(name)?;
    loop {
        match open_in(folder, &name, libc::O_CREAT | libc::O_EXCL) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            created => return created,
        }
        match open_in(folder, &name, 0) {
            // Removed since, by a program that found nobody holding it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            opened => return opened,
        }
    }
}

fn open_in(folder: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let mode: libc::c_uint = 0o600;
    let descriptor = unsafe {
        libc::openat(
            folder.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
            mode,
        )
    };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(descriptor) })
}

/// Reads the socket option `option` of `stream` into a `T`, for which any bytes must be valid.
unsafe fn socket_option<T>(
    stream: &UnixStream,
    level: libc::c_int,
    option: libc::c_int,
) -> io::Result<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut length = size_of::<T>() as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            level,
            option,
            value.as_mut_ptr().cast(),
            &raw mut length,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize != size_of::<T>() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(unsafe { value.assume_init() })
}

/// The executable of `stream`'s peer. The audit token names one run of one process, so finding the
/// same token afterwards says that no other process took the peer's id in between.
#[cfg(target_os = "macos")]
fn executable_of_peer(stream: &UnixStream) -> io::Result<Executable> {
    /// Where an `audit_token_t` holds the process id.
    const PID: usize = 5;
    let token = || unsafe {
        socket_option::<[libc::c_uint; 8]>(stream, libc::SOL_LOCAL, libc::LOCAL_PEERTOKEN)
    };
    let peer = token()?;
    let executable = executable_of(peer[PID])?;
    if token()? != peer {
        return Err(io::Error::other("the program that connected went away"));
    }
    Ok(executable)
}

/// The executable of the process `pid`, as the file mapped first in its memory: unlike its path, it
/// is still told once the file is deleted.
#[cfg(target_os = "macos")]
fn executable_of(pid: u32) -> io::Result<Executable> {
    /// `PROC_PIDREGIONPATHINFO` and its `proc_regionwithpathinfo` in `<sys/proc_info.h>`, which
    /// libc does not declare.
    const REGION_PATH_INFO: libc::c_int = 8;
    #[repr(C)]
    struct RegionWithPath {
        region: [u64; 12],
        file: libc::vnode_info_path,
    }
    let pid = libc::c_int::try_from(pid).map_err(io::Error::other)?;
    let mut info = std::mem::MaybeUninit::<RegionWithPath>::zeroed();
    let size = size_of::<RegionWithPath>() as libc::c_int;
    let read =
        unsafe { libc::proc_pidinfo(pid, REGION_PATH_INFO, 0, info.as_mut_ptr().cast(), size) };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    let file = unsafe { info.assume_init() }.file.vip_vi.vi_stat;
    if file.vst_ino == 0 {
        return Err(io::Error::other("the system names no executable for it"));
    }
    Ok(Executable {
        device: u64::from(file.vst_dev),
        inode: file.vst_ino,
    })
}

/// The executable of `stream`'s peer. On a kernel that gives a descriptor of the peer's process,
/// that process still running afterwards says that no other one took its id in between.
#[cfg(not(target_os = "macos"))]
fn executable_of_peer(stream: &UnixStream) -> io::Result<Executable> {
    use std::os::fd::OwnedFd;

    let pid = stream
        .peer_cred()?
        .pid()
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(|| io::Error::other("the system names no process for it"))?;
    let process =
        match unsafe { socket_option::<libc::c_int>(stream, libc::SOL_SOCKET, libc::SO_PEERPIDFD) }
        {
            Ok(descriptor) => Some(unsafe { OwnedFd::from_raw_fd(descriptor) }),
            // A kernel before 6.5 has no such option.
            Err(error) if error.raw_os_error() == Some(libc::ENOPROTOOPT) => None,
            Err(error) => return Err(error),
        };
    let executable = executable_of(pid)?;
    if let Some(process) = process {
        let mut ended = libc::pollfd {
            fd: process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut ended, 1, 0) } != 0 {
            return Err(io::Error::other("the program that connected went away"));
        }
    }
    Ok(executable)
}

/// The executable of the process `pid`, which the link in `/proc` still leads to once the file is
/// deleted.
#[cfg(not(target_os = "macos"))]
fn executable_of(pid: u32) -> io::Result<Executable> {
    use std::os::unix::fs::MetadataExt;

    let file = std::fs::metadata(format!("/proc/{pid}/exe"))?;
    Ok(Executable {
        device: file.dev(),
        inode: file.ino(),
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    use super::*;

    fn private_directory() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("s");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        (root, directory)
    }

    fn entries(directory: &Path) -> Vec<String> {
        std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn a_running_program_is_told_by_its_executables_inode() {
        let file = std::fs::metadata(std::env::current_exe().unwrap()).unwrap();
        let own = executable_of(std::process::id()).unwrap();
        assert_eq!(own.inode, file.ino());
    }

    #[tokio::test]
    async fn a_peer_is_known_while_a_program_holds_its_entry() {
        let (_root, directory) = private_directory();
        // Both ends are this process.
        let (stream, _peer) = UnixStream::pair().unwrap();
        assert!(!is_known(&directory, &stream).unwrap());

        let entry = Entry::register(&directory).unwrap();
        let name = executable_of(std::process::id()).unwrap().entry_name();
        assert_eq!(entries(&directory), std::slice::from_ref(&name));
        let mode = std::fs::metadata(directory.join(&name)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(is_known(&directory, &stream).unwrap());
        // Looking leaves an entry that is held.
        assert_eq!(entries(&directory), [name]);
        drop(entry);
    }

    #[test]
    fn an_entry_no_program_holds_is_no_proof_and_goes() {
        let (_root, directory) = private_directory();
        // Left by a program that ended; its inode may be another file's by now.
        let left = directory.join("program-1-2");
        std::fs::write(&left, "").unwrap();
        assert!(!is_held(&left).unwrap());
        assert!(!left.exists());

        std::fs::write(&left, "").unwrap();
        let other = directory.join("tick.lock");
        std::fs::write(&other, "").unwrap();
        let _entry = Entry::register(&directory).unwrap();
        assert!(!left.exists());
        assert!(other.exists());
    }

    #[test]
    fn programs_that_start_at_once_all_enter() {
        const PROGRAMS: usize = 8;
        for _ in 0..50 {
            let (_root, directory) = private_directory();
            let barrier = std::sync::Barrier::new(PROGRAMS);
            let entered = std::thread::scope(|scope| {
                let programs: Vec<_> = (0..PROGRAMS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            Entry::register(&directory)
                        })
                    })
                    .collect();
                programs
                    .into_iter()
                    .map(|program| program.join().unwrap())
                    .collect::<io::Result<Vec<_>>>()
            })
            .unwrap();
            assert_eq!(entered.len(), PROGRAMS);
            assert_eq!(entries(&directory).len(), 1);
        }
    }

    #[test]
    fn an_entry_that_was_cleaned_away_is_made_again() {
        let (_root, directory) = private_directory();
        let mut entry = Entry::register(&directory).unwrap();
        std::fs::remove_file(&entry.path).unwrap();
        entry.keep().unwrap();
        assert!(entry.path.exists());
        assert!(is_held(&entry.path).unwrap());
    }

    #[test]
    fn nothing_is_written_through_a_link_or_where_others_can_enter() {
        let (root, directory) = private_directory();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&directory, &link).unwrap();
        assert!(Entry::register(&link).is_err());
        assert!(entries(&directory).is_empty());

        let elsewhere = root.path().join("elsewhere");
        let name = executable_of(std::process::id()).unwrap().entry_name();
        std::os::unix::fs::symlink(&elsewhere, directory.join(&name)).unwrap();
        assert!(Entry::register(&directory).is_err());
        assert!(!elsewhere.exists());
        std::fs::remove_file(directory.join(&name)).unwrap();

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Entry::register(&directory).is_err());
        assert!(entries(&directory).is_empty());
    }
}
