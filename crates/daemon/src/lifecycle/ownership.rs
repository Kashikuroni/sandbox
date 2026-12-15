use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

const INHERITED_LOCK: &str = "SANDBOXD_RESTART_LOCK_FD";
const PROBE_TIMEOUT: Duration = Duration::from_millis(250);

pub(super) struct ProfileLease {
    lock: File,
    socket: PathBuf,
}

impl ProfileLease {
    pub(super) fn acquire(socket: &Path) -> io::Result<Self> {
        let parent = socket.parent().filter(|_| {
            socket.has_root()
                && socket.file_name().is_some()
                && !socket.components().any(|part| part == Component::ParentDir)
        });
        let Some(parent) = parent.filter(|parent| *parent != Path::new("/")) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sandboxd requires a socket path inside a private directory",
            ));
        };
        match DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let directory = fs::symlink_metadata(parent)?;
        if !directory.is_dir() || !owned_with_mode(&directory, 0o700) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "sandboxd socket directory must be owned by this user with mode 0700",
            ));
        }

        let mut lock_name = OsString::from(socket.file_name().expect("checked socket filename"));
        lock_name.push(".lock");
        let lock_path = parent.join(lock_name);
        let lock = match std::env::var_os(INHERITED_LOCK) {
            Some(value) => inherited_lock(&lock_path, &value)?,
            None => {
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(&lock_path)?;
                verify_lock(&lock, &lock_path)?;
                lock_file(&lock)?;
                lock
            }
        };
        Ok(Self {
            lock,
            socket: socket.to_owned(),
        })
    }

    pub(super) async fn bind(&self) -> io::Result<BoundSocket<'_>> {
        match fs::symlink_metadata(&self.socket) {
            Ok(metadata) => self.remove_stale(&metadata).await?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        let listener = UnixListener::bind(&self.socket)?;
        let metadata = fs::symlink_metadata(&self.socket)?;
        let socket = BoundSocket {
            listener,
            lease: self,
            metadata,
        };
        fs::set_permissions(&self.socket, fs::Permissions::from_mode(0o600))?;
        Ok(socket)
    }

    async fn remove_stale(&self, metadata: &Metadata) -> io::Result<()> {
        if !metadata.file_type().is_socket() || metadata.uid() != effective_uid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "sandboxd socket path is occupied by a foreign entry",
            ));
        }
        match timeout(PROBE_TIMEOUT, UnixStream::connect(&self.socket)).await {
            Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
                if remove_socket(&self.socket, metadata)? {
                    return Ok(());
                }
            }
            Ok(Err(error)) => return Err(error),
            _ => {}
        }
        Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "sandboxd socket is live or was replaced during recovery",
        ))
    }

    pub(super) fn restart(&self) -> io::Error {
        match self.exec() {
            Ok(never) => match never {},
            Err(error) => error,
        }
    }

    fn exec(&self) -> io::Result<std::convert::Infallible> {
        let mut command = Command::new(std::env::current_exe()?);
        let fd = self.lock.as_raw_fd();
        command
            .arg("--socket")
            .arg(&self.socket)
            .env(INHERITED_LOCK, fd.to_string());

        // The original open file description must survive exec to retain the lock.
        // SAFETY: fd belongs to self.lock and remains open for both fcntl calls.
        let flags = check_syscall(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
        // SAFETY: fd is valid and F_SETFD takes an integer flag argument.
        check_syscall(unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) })?;
        let error = command.exec();
        // SAFETY: failed exec leaves the same descriptor open in this process.
        check_syscall(unsafe { libc::fcntl(fd, libc::F_SETFD, flags) })?;
        Err(error)
    }
}

pub(super) struct BoundSocket<'a> {
    pub(super) listener: UnixListener,
    lease: &'a ProfileLease,
    metadata: Metadata,
}

impl Drop for BoundSocket<'_> {
    fn drop(&mut self) {
        let _ = remove_socket(&self.lease.socket, &self.metadata);
    }
}

fn inherited_lock(path: &Path, value: &std::ffi::OsStr) -> io::Result<File> {
    let fd = value.to_str().and_then(|value| value.parse::<RawFd>().ok());
    let Some(fd) = fd.filter(|fd| *fd >= 3) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid sandboxd restart lock descriptor",
        ));
    };
    // SAFETY: fcntl validates the supplied descriptor. Only the new descriptor
    // returned by the kernel is adopted by Rust.
    let duplicate = check_syscall(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) })?;
    // SAFETY: F_DUPFD_CLOEXEC returned a new, open, uniquely owned descriptor.
    let lock = unsafe { File::from_raw_fd(duplicate) };
    verify_lock(&lock, path)?;
    lock_file(&lock)?;
    // SAFETY: fd was open when duplicated and the duplicate identifies the
    // expected lockfile. Closing this inherited copy leaves the duplicate locked.
    check_syscall(unsafe { libc::close(fd) })?;
    Ok(lock)
}

fn verify_lock(lock: &File, path: &Path) -> io::Result<()> {
    let file = lock.metadata()?;
    let disk = fs::symlink_metadata(path)?;
    if file.is_file()
        && disk.is_file()
        && file.nlink() == 1
        && owned_with_mode(&file, 0o600)
        && same_inode(&file, &disk)
    {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "sandboxd lock must be a private regular file owned by this user",
    ))
}

fn lock_file(lock: &File) -> io::Result<()> {
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::AddrInUse,
            "a sandboxd process already owns this profile",
        ),
        TryLockError::Error(error) => error,
    })
}

fn remove_socket(path: &Path, expected: &Metadata) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(actual) if actual.file_type().is_socket() && same_inode(&actual, expected) => {
            fs::remove_file(path)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn same_inode(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn owned_with_mode(metadata: &Metadata, mode: u32) -> bool {
    metadata.uid() == effective_uid() && metadata.mode() & 0o7777 == mode
}

fn effective_uid() -> u32 {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}

fn check_syscall(result: i32) -> io::Result<i32> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}
