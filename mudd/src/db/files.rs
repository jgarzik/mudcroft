//! The database's files: who may use them, and replacing them whole.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Held by the one process that uses a database: a server, or a tool that
/// changes it. Two servers on one file would each overwrite the other's Raft
/// log; a tool's change would bypass the server's Raft and caches.
///
/// It is a lock on `<database>.lock`, which the system drops when the process
/// ends, however it ends. The file stays and means nothing by itself. (Not a
/// lock on the database itself: SQLite's own locks may conflict with it.)
#[derive(Debug)]
pub struct DatabaseLock(#[expect(dead_code, reason = "held, not used")] File);

impl DatabaseLock {
    /// Take the database for this process
    ///
    /// # Errors
    /// Another process has it, or the lock file cannot be opened.
    pub fn take(database: &Path) -> Result<Self> {
        let path = beside(&resolve(database)?, ".lock");
        let file = open_lock_file(&path).with_context(|| format!("opening {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => bail!(
                "{} is in use by another process (stop mudd first)",
                database.display()
            ),
            Err(TryLockError::Error(e)) if e.kind() == io::ErrorKind::Unsupported => {
                tracing::warn!("no file locks here: see to it that nothing else uses the database");
            }
            Err(TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
        Ok(Self(file))
    }
}

/// Reading is enough to lock: the file may be another user's (a tool that
/// ran as root)
fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut create = OpenOptions::new();
    create.write(true).create(true).truncate(false);
    match create.open(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => File::open(path),
        opened => opened,
    }
}

/// The database's real path, so that every way to name it leads to one lock
pub(crate) fn resolve(database: &Path) -> Result<PathBuf> {
    match database.canonicalize() {
        Ok(path) => return Ok(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // (links in a circle, for one)
        Err(e) => return Err(e).with_context(|| database.display().to_string()),
    }
    let name = database.file_name().context("not a file name")?;
    let parent = match database.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // A link to where the database is to be
    if let Ok(target) = std::fs::read_link(database) {
        return resolve(&parent.join(target));
    }
    let parent = parent
        .canonicalize()
        .with_context(|| format!("no directory {}", parent.display()))?;
    Ok(parent.join(name))
}

/// `path` with something added to its name
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Where a new database is made until it is complete
pub(crate) fn unfinished(database: &Path) -> PathBuf {
    beside(database, ".new")
}

/// Make an empty file that only this user can read, for SQLite to make a
/// database of. (Its journal files get the same permissions.)
pub(crate) fn create_private(path: &Path) -> io::Result<()> {
    let mut create = OpenOptions::new();
    create.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut create, 0o600);
    create.open(path).map(drop)
}

/// See to it that only its owner can read a database that is there already
#[cfg(unix)]
pub(crate) fn make_private(database: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // SQLite keeps its journal beside the real file, not beside a link to it
    let database = database.canonicalize()?;
    for suffix in ["", "-wal", "-shm"] {
        let only_owner = std::fs::Permissions::from_mode(0o600);
        match std::fs::set_permissions(beside(&database, suffix), only_owner) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// There are no such permissions here
#[cfg(not(unix))]
pub(crate) fn make_private(_database: &Path) -> io::Result<()> {
    Ok(())
}

/// Delete a database, if it is there, with what SQLite keeps beside it
pub(crate) fn remove(database: &Path) -> io::Result<()> {
    remove_journal(database)?;
    remove_if_there(database)
}

/// Put a complete, closed database in place, over any that is there
pub(crate) fn put_in_place(complete: &Path, database: &Path) -> io::Result<()> {
    // SQLite would take the old one's journal for the new one's
    remove_journal(database)?;
    std::fs::rename(complete, database)
}

fn remove_journal(database: &Path) -> io::Result<()> {
    remove_if_there(&beside(database, "-wal"))?;
    remove_if_there(&beside(database, "-shm"))
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        done => done,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One holder at a time, by whatever name the database goes
    #[test]
    fn test_one_holder() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("game.db");
        let held = DatabaseLock::take(&database).unwrap();
        std::fs::write(&database, "").unwrap();
        let same = dir.path().join(".").join("game.db");
        let refused = DatabaseLock::take(&same).unwrap_err();
        assert!(refused.to_string().contains("in use"), "{}", refused);
        drop(held);
        DatabaseLock::take(&database).unwrap();
    }

    /// A link leads to where a database will be; one in a circle, nowhere
    #[cfg(unix)]
    #[test]
    fn test_resolve_links() {
        use std::os::unix::fs::symlink;
        let (dir, links) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let to_come = dir.path().canonicalize().unwrap().join("game.db");
        let link = links.path().join("link.db");
        symlink(&to_come, &link).unwrap();
        assert_eq!(resolve(&link).unwrap(), to_come);
        let circle = links.path().join("circle.db");
        symlink(&circle, &circle).unwrap();
        resolve(&circle).unwrap_err();
    }

    /// Also by way of a link, next to which there is no journal
    #[cfg(unix)]
    #[test]
    fn test_make_private() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, links) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let files = ["game.db", "game.db-wal", "game.db-shm"].map(|n| dir.path().join(n));
        for file in &files {
            std::fs::write(file, "").unwrap();
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let link = links.path().join("link.db");
        std::os::unix::fs::symlink(&files[0], &link).unwrap();
        make_private(&link).unwrap();
        for file in &files {
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
    }
}
