//! RAII guard for exclusive advisory file locks (`flock(2)`).
//!
//! On Unix, `flock(2)` locks are associated with the open file description
//! rather than the file descriptor. Closing a `File` on `Drop` therefore does
//! not release the lock if a child process inherited the descriptor across
//! `fork` (before `exec`) or if another handle was created via
//! [`File::try_clone`]. Calling [`File::unlock`] in [`Drop`] explicitly
//! releases the lock on the open file description before the descriptor closes.

use std::fs::{File, TryLockError};
use std::ops::{Deref, DerefMut};

/// Exclusive advisory lock on a [`File`] that explicitly unlocks on [`Drop`].
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    /// Acquires an exclusive advisory lock (`flock(2)`) on `file`.
    pub fn lock(file: File) -> std::io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    /// Tries to acquire an exclusive advisory lock (`flock(2)`) on `file`
    /// without blocking. Returns `Ok(Ok(guard))` when acquired, `Ok(Err(file))`
    /// when already held (`WouldBlock`), or `Err(err)` on I/O error.
    pub fn try_lock(file: File) -> std::io::Result<Result<Self, File>> {
        match file.try_lock() {
            Ok(()) => Ok(Ok(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(Err(file)),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Deref for FileLock {
    type Target = File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for FileLock {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use super::*;

    #[test]
    fn drop_unlocks_while_cloned_fd_remains_open() {
        let path = std::env::temp_dir().join(format!(
            "papers-file-lock-drop-clone-{}.lock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        let guard = FileLock::lock(file).unwrap();

        // Duplicate the fd onto the same open file description (matching a
        // fork-before-exec child or another cloned handle).
        let cloned = guard.try_clone().unwrap();

        // A separate open file description must observe the lock as contended.
        let probe = OpenOptions::new().write(true).open(&path).unwrap();
        let probe = match FileLock::try_lock(probe).unwrap() {
            Ok(_) => panic!("expected flock to be held while FileLock guard is live"),
            Err(file) => file,
        };

        // Dropping the guard must explicitly unlock the open file description
        // even though `cloned` is still open.
        drop(guard);

        let probe_guard = match FileLock::try_lock(probe).unwrap() {
            Ok(guard) => guard,
            Err(_) => {
                panic!("expected flock to be released on Drop even with cloned fd open")
            }
        };

        drop(probe_guard);
        drop(cloned);
        let _ = std::fs::remove_file(&path);
    }
}
