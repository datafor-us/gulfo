//! A server's directory for temporary files.

use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PREFIX: &str = "gulfo-server-";
/// A file in it that its server holds locked while it runs.
const LOCK: &str = "lock";

/// The directory, made when it's first needed and removed when this is dropped.
pub struct Scratch {
    parent: PathBuf,
    made: Mutex<Option<(PathBuf, File)>>,
}

impl Scratch {
    /// One in `parent`, or in the system's directory for temporary files.
    pub fn new(parent: Option<&Path>) -> Scratch {
        Scratch { parent: parent.map_or_else(std::env::temp_dir, Path::to_path_buf), made: Mutex::new(None) }
    }

    /// Its path, once it's there.
    pub fn path(&self) -> io::Result<PathBuf> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((p, _)) = &*made
            && p.is_dir()
        {
            return Ok(p.clone());
        }
        std::fs::create_dir_all(&self.parent)?;
        remove_abandoned(&self.parent);
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = self.parent.join(format!("{PREFIX}{}-{now:x}-{n}", std::process::id()));
        #[cfg_attr(not(unix), expect(unused_mut))]
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&path)?;
        let lock = File::create(path.join(LOCK))?;
        // some file systems have no locks: nobody will take the directory for abandoned there
        let _ = lock.try_lock();
        *made = Some((path.clone(), lock));
        Ok(path)
    }

    pub fn remove(&self) {
        if let Some((p, lock)) = self.made.lock().unwrap_or_else(|e| e.into_inner()).take() {
            drop(lock);
            let _ = std::fs::remove_dir_all(p);
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Remove the directories in `parent` of servers that were killed before they could.
fn remove_abandoned(parent: &Path) {
    for e in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        let (path, name) = (e.path(), e.file_name());
        // (`file_type` doesn't follow links)
        if !name.to_string_lossy().starts_with(PREFIX) || !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let lock = path.join(LOCK);
        // one being made may not be locked yet
        let old = |m: std::fs::Metadata| m.modified().ok()?.elapsed().ok().map(|t| t > Duration::from_secs(60));
        if std::fs::symlink_metadata(&lock).ok().filter(|m| m.is_file()).and_then(old) != Some(true) {
            continue;
        }
        let Ok(f) = File::options().write(true).open(&lock) else { continue };
        match f.try_lock() {
            Ok(()) => {
                drop(f);
                let _ = std::fs::remove_dir_all(&path);
            }
            Err(TryLockError::WouldBlock | TryLockError::Error(_)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_up() {
        let parent = std::env::temp_dir().join(format!("gulfo-scratch-test-{}", std::process::id()));
        let a = Scratch::new(Some(&parent));
        let p = a.path().unwrap();
        assert_eq!(a.path().unwrap(), p);
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&p).unwrap().permissions()) & 0o777, 0o700);
        // made again if someone removes it
        std::fs::remove_dir_all(&p).unwrap();
        let p = a.path().unwrap();
        assert!(p.is_dir());

        // an old one is removed, unless its server still runs; what isn't a server's stays
        let ago = SystemTime::now() - Duration::from_secs(300);
        let dir = |name: &str, locked: bool| {
            let d = parent.join(name);
            std::fs::create_dir_all(&d).unwrap();
            if locked {
                File::create(d.join(LOCK)).unwrap().set_modified(ago).unwrap();
            }
            d
        };
        let (dead, other, unmarked) = (dir("gulfo-server-1-1-0", true), dir("other", true), dir("gulfo-server-2-1-0", false));
        File::options().write(true).open(p.join(LOCK)).unwrap().set_modified(ago).unwrap();
        let b = Scratch::new(Some(&parent));
        b.path().unwrap();
        assert!(!dead.exists() && p.exists() && other.exists() && unmarked.exists());
        drop(a);
        assert!(!p.exists());
        drop(b);
        std::fs::remove_dir_all(&parent).unwrap();
    }
}
