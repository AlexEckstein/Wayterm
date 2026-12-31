//! The application id and the data-directory paths (doc 01, doc 09).

use std::ffi::OsString;
use std::fs::{DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const APP_ID: &str = "com.alex-eckstein.wayterm";

/// `$XDG_DATA_HOME/wayterm` (default `~/.local/share/wayterm`).
pub fn data_dir() -> PathBuf {
    data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

/// [`data_dir`] from the two variables. An empty or relative
/// `XDG_DATA_HOME` counts as unset, as the XDG Base Directory Specification
/// says: it would put the sessions under whatever directory Wayterm was
/// started in.
fn data_dir_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> PathBuf {
    xdg_data_home
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| home.map(|home| PathBuf::from(home).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("wayterm")
}

/// `$XDG_DATA_HOME/wayterm/wayterm.sqlite3`, in a directory made, and
/// kept, private to its owner.
pub fn default_db_path() -> PathBuf {
    let dir = data_dir();
    // Best effort: opening the store reports an unusable path.
    let _ = private_dir(&dir);
    dir.join("wayterm.sqlite3")
}

/// Create `dir` if it is missing and set it to mode 0700, one made by an
/// earlier version included: the store in it names hosts and users, and
/// its macros can hold typed passwords (doc 09 §Database).
fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    std::fs::set_permissions(dir, Permissions::from_mode(0o700))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_relative_xdg_data_home_counts_as_unset() {
        let dir = |xdg: Option<&str>, home: Option<&str>| {
            data_dir_from(xdg.map(Into::into), home.map(Into::into))
        };
        let home = Some("/home/u");
        assert_eq!(dir(Some("/data"), home), Path::new("/data/wayterm"));
        for unset in [None, Some(""), Some("share"), Some("./share")] {
            assert_eq!(
                dir(unset, home),
                Path::new("/home/u/.local/share/wayterm"),
                "{unset:?}"
            );
        }
        assert_eq!(dir(Some(""), None), Path::new("./wayterm"));
    }

    #[test]
    fn the_data_directory_is_private_new_or_not() {
        let mode = |dir: &Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        let home = tempfile::tempdir().unwrap();

        let fresh = home.path().join("share/wayterm");
        private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);

        let older = home.path().join("older");
        std::fs::create_dir(&older).unwrap();
        std::fs::set_permissions(&older, Permissions::from_mode(0o755)).unwrap();
        private_dir(&older).unwrap();
        assert_eq!(mode(&older), 0o700);
    }
}
