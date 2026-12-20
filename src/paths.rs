//! Where postblox keeps its files.

use std::ffi::OsStr;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// The place of a file is not known.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("this user has no home directory; set {0}")]
pub struct NoHome(&'static str);

/// Socket of the daemon: `POSTBLOX_SOCKET`, else `postblox/postblox.sock` in
/// the runtime directory of the user, else beside the database.
///
/// # Errors
///
/// Returns [`NoHome`] when there is no place for it.
pub fn socket() -> Result<PathBuf, NoHome> {
    place("POSTBLOX_SOCKET", "postblox.sock", || {
        dirs::runtime_dir().or_else(dirs::data_local_dir)
    })
}

/// Database: `POSTBLOX_DB`, else `postblox/postblox.db` in the data
/// directory.
///
/// # Errors
///
/// Returns [`NoHome`] when there is no place for it.
pub fn database() -> Result<PathBuf, NoHome> {
    place("POSTBLOX_DB", "postblox.db", dirs::data_local_dir)
}

/// Configuration: `POSTBLOX_CONFIG`, else `postblox/postblox.toml` in the
/// configuration directory.
///
/// # Errors
///
/// Returns [`NoHome`] when there is no place for it.
pub fn config() -> Result<PathBuf, NoHome> {
    place("POSTBLOX_CONFIG", "postblox.toml", dirs::config_dir)
}

/// Encrypted secrets, when the configuration names no other file.
pub fn secrets(database: &Path) -> PathBuf {
    database.with_file_name("secrets.bin")
}

/// Log of a daemon that a client started.
pub fn log(database: &Path) -> PathBuf {
    database.with_file_name("postbloxd.log")
}

/// Create the directory of a file, for this user only. A directory that exists
/// keeps its permissions.
///
/// # Errors
///
/// Returns the error of the system.
pub fn create_parent(file: &Path) -> std::io::Result<()> {
    let directory = file.parent().unwrap_or(Path::new(""));
    if directory.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
}

/// Held by the one daemon that uses a database.
pub fn lock(database: &Path) -> PathBuf {
    database.with_file_name("postbloxd.lock")
}

fn place(
    variable: &'static str,
    name: &str,
    directory: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, NoHome> {
    resolve(
        std::env::var_os(variable).as_deref(),
        directory,
        name,
        variable,
    )
}

fn resolve(
    chosen: Option<&OsStr>,
    directory: impl FnOnce() -> Option<PathBuf>,
    name: &str,
    variable: &'static str,
) -> Result<PathBuf, NoHome> {
    match chosen.filter(|path| !path.is_empty()) {
        Some(path) => Ok(path.into()),
        None => Ok(directory()
            .ok_or(NoHome(variable))?
            .join("postblox")
            .join(name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_prefers_the_variable_and_ignores_an_empty_one() {
        let resolve = |chosen: Option<&str>, directory: Option<&str>| {
            let directory = directory.map(PathBuf::from);
            resolve(chosen.map(OsStr::new), || directory, "file", "X")
        };
        let path = |text: &str| Ok(PathBuf::from(text));
        assert_eq!(resolve(Some("/a"), Some("/home")), path("/a"));
        assert_eq!(
            resolve(Some(""), Some("/home")),
            path("/home/postblox/file")
        );
        assert_eq!(resolve(None, Some("/home")), path("/home/postblox/file"));
        assert_eq!(resolve(None, None), Err(NoHome("X")));
    }

    #[test]
    fn test_create_parent_makes_private_directories_and_accepts_existing_ones() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("a/b/file");
        create_parent(&file).unwrap();
        create_parent(&file).unwrap();
        create_parent(Path::new("file")).unwrap();
        for directory in ["a", "a/b"] {
            let metadata = home.path().join(directory).metadata().unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        }
    }

    #[test]
    fn test_secrets_and_log_are_beside_the_database() {
        let database = Path::new("/data/x.db");
        assert_eq!(secrets(database), Path::new("/data/secrets.bin"));
        assert_eq!(log(database), Path::new("/data/postbloxd.log"));
        assert_eq!(lock(database), Path::new("/data/postbloxd.lock"));
    }
}
