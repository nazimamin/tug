//! Where the config file and the state folder are.

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::Error;

/// The variable that names the file itself, which tests and a second copy
/// of Tug on one machine use to keep apart.
const TUG_CONFIG: &str = "TUG_CONFIG";
/// The folder for every program's settings, by the XDG base directory
/// specification.
const XDG_CONFIG_HOME: &str = "XDG_CONFIG_HOME";
/// The variable that names the state folder itself, for the same reasons as
/// `TUG_CONFIG`.
const TUG_STATE_DIR: &str = "TUG_STATE_DIR";
/// The folder for every program's state, by the XDG base directory
/// specification.
const XDG_STATE_HOME: &str = "XDG_STATE_HOME";
const HOME: &str = "HOME";
/// Where the settings folder is below `HOME` when `XDG_CONFIG_HOME` gives
/// none, as the XDG specification says.
const CONFIG_IN_HOME: [&str; 1] = [".config"];
/// Where the state folder is below `HOME` when `XDG_STATE_HOME` gives none,
/// as the XDG specification says.
const STATE_IN_HOME: [&str; 2] = [".local", "state"];
/// Where the file sits below the settings folder.
const FILE: [&str; 2] = ["tug", "config.toml"];
/// Where Tug's state sits below the state folder of every program.
const STATE: [&str; 1] = ["tug"];

/// Resolves the config file path from `TUG_CONFIG`, `XDG_CONFIG_HOME`, and
/// `HOME`.
///
/// Uses `TUG_CONFIG` first, then `<XDG_CONFIG_HOME>/tug/config.toml` when
/// `XDG_CONFIG_HOME` is absolute, then `<HOME>/.config/tug/config.toml`.
/// Empty values count as unset, and relative XDG paths are ignored per the XDG
/// Base Directory specification.
///
/// # Errors
///
/// Returns [`Error::NoPath`] when none of the three values produces a path.
pub fn config_path(
    tug_config: Option<&OsStr>,
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, Error> {
    resolve_from_vars(tug_config, xdg_config_home, home, &CONFIG_IN_HOME, &FILE)
        .ok_or(Error::NoPath)
}

/// Resolves the config file path from the current process environment and
/// makes it [`absolute`] against the current working directory.
///
/// # Errors
///
/// Returns [`Error::NoPath`] when `TUG_CONFIG`, `XDG_CONFIG_HOME`, and `HOME`
/// are all unset or unusable.
pub fn config_path_from_env() -> Result<PathBuf, Error> {
    let tug_config = env::var_os(TUG_CONFIG);
    let xdg_config_home = env::var_os(XDG_CONFIG_HOME);
    let home = env::var_os(HOME);
    let path = config_path(
        tug_config.as_deref(),
        xdg_config_home.as_deref(),
        home.as_deref(),
    )?;
    Ok(resolve_against_cwd(path))
}

/// Resolves the state directory path from `TUG_STATE_DIR`, `XDG_STATE_HOME`,
/// and `HOME`.
///
/// Uses `TUG_STATE_DIR` first, then `<XDG_STATE_HOME>/tug` when
/// `XDG_STATE_HOME` is absolute, then `<HOME>/.local/state/tug`. Empty values
/// count as unset, and relative XDG paths are ignored. This folder holds the
/// state database, credentials file, certificates, and control API socket.
///
/// # Errors
///
/// Returns [`Error::NoStateDir`] when none of the three values produces a path.
pub fn state_dir(
    tug_state_dir: Option<&OsStr>,
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, Error> {
    resolve_from_vars(tug_state_dir, xdg_state_home, home, &STATE_IN_HOME, &STATE)
        .ok_or(Error::NoStateDir)
}

/// Resolves the state directory path from the current process environment and
/// makes it [`absolute`] against the current working directory.
///
/// # Errors
///
/// Returns [`Error::NoStateDir`] when `TUG_STATE_DIR`, `XDG_STATE_HOME`, and
/// `HOME` are all unset or unusable.
pub fn state_dir_from_env() -> Result<PathBuf, Error> {
    let tug_state_dir = env::var_os(TUG_STATE_DIR);
    let xdg_state_home = env::var_os(XDG_STATE_HOME);
    let home = env::var_os(HOME);
    let path = state_dir(
        tug_state_dir.as_deref(),
        xdg_state_home.as_deref(),
        home.as_deref(),
    )?;
    Ok(resolve_against_cwd(path))
}

/// Resolves a relative `path` against `current`, returning absolute paths
/// unchanged.
///
/// Callers resolve relative `TUG_CONFIG` and `TUG_STATE_DIR` values at startup
/// so later working-directory changes do not shift file or socket paths. `..`
/// segments and symbolic links are left to the operating system.
#[must_use]
pub fn absolute(path: PathBuf, current: &Path) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        current.join(path)
    }
}

fn resolve_against_cwd(path: PathBuf) -> PathBuf {
    match env::current_dir() {
        Ok(current) => absolute(path, &current),
        Err(_) => path,
    }
}

/// Resolves `own`, falling back to `below` inside an absolute `xdg` directory,
/// or `below` inside `in_home` under `home`. Empty values count as unset.
fn resolve_from_vars(
    own: Option<&OsStr>,
    xdg: Option<&OsStr>,
    home: Option<&OsStr>,
    in_home: &[&str],
    below: &[&str],
) -> Option<PathBuf> {
    let set = |value: Option<&OsStr>| value.filter(|value| !value.is_empty()).map(PathBuf::from);
    if let Some(path) = set(own) {
        return Some(path);
    }
    let join =
        |folder: PathBuf, parts: &[&str]| parts.iter().fold(folder, |path, part| path.join(part));
    let folder = set(xdg)
        .filter(|folder| folder.is_absolute())
        .or_else(|| set(home).map(|home| join(home, in_home)))?;
    Some(join(folder, below))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(value: &str) -> Option<&OsStr> {
        Some(OsStr::new(value))
    }

    /// A relative `TUG_CONFIG` or `TUG_STATE_DIR` is resolved against the
    /// process's startup directory so later working-directory changes do not
    /// shift config or socket paths.
    #[test]
    fn a_relative_path_is_made_absolute_against_the_current_folder() {
        let current = Path::new("/home/me/work");
        let relative = config_path(os("tug.toml"), None, os("/home/me")).unwrap();
        assert_eq!(
            absolute(relative, current),
            Path::new("/home/me/work/tug.toml")
        );
        let relative = state_dir(os("../state"), None, os("/home/me")).unwrap();
        assert_eq!(
            absolute(relative, current),
            Path::new("/home/me/work/../state")
        );
        let kept = config_path(os("/srv/tug.toml"), None, None).unwrap();
        assert_eq!(absolute(kept, current), Path::new("/srv/tug.toml"));
    }

    #[test]
    fn tug_config_names_the_file_itself() {
        let path = config_path(os("/srv/tug.toml"), os("/xdg"), os("/home/me")).unwrap();
        assert_eq!(path, Path::new("/srv/tug.toml"));
    }

    #[test]
    fn xdg_config_home_comes_next_and_home_last() {
        let xdg = config_path(None, os("/xdg"), os("/home/me")).unwrap();
        assert_eq!(xdg, Path::new("/xdg/tug/config.toml"));
        let home = config_path(None, None, os("/home/me")).unwrap();
        assert_eq!(home, Path::new("/home/me/.config/tug/config.toml"));
    }

    #[test]
    fn an_empty_value_counts_as_unset_and_a_relative_xdg_folder_is_ignored() {
        let path = config_path(os(""), os(""), os("/home/me")).unwrap();
        assert_eq!(path, Path::new("/home/me/.config/tug/config.toml"));
        let path = config_path(None, os("relative/xdg"), os("/home/me")).unwrap();
        assert_eq!(path, Path::new("/home/me/.config/tug/config.toml"));
    }

    #[test]
    fn with_none_of_the_three_there_is_no_path() {
        let error = config_path(None, os("relative"), os("")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "no path names the config file: TUG_CONFIG, XDG_CONFIG_HOME and HOME are all unset"
        );
    }

    #[test]
    fn tug_state_dir_names_the_folder_itself() {
        let path = state_dir(os("/srv/tug-state"), os("/xdg"), os("/home/me")).unwrap();
        assert_eq!(path, Path::new("/srv/tug-state"));
    }

    #[test]
    fn xdg_state_home_comes_next_and_home_last() {
        let xdg = state_dir(None, os("/xdg"), os("/home/me")).unwrap();
        assert_eq!(xdg, Path::new("/xdg/tug"));
        let home = state_dir(None, None, os("/home/me")).unwrap();
        assert_eq!(home, Path::new("/home/me/.local/state/tug"));
    }

    #[test]
    fn an_empty_state_value_counts_as_unset_and_a_relative_xdg_state_folder_is_ignored() {
        let path = state_dir(os(""), os(""), os("/home/me")).unwrap();
        assert_eq!(path, Path::new("/home/me/.local/state/tug"));
        let path = state_dir(None, os("relative/xdg"), os("/home/me")).unwrap();
        assert_eq!(path, Path::new("/home/me/.local/state/tug"));
    }

    #[test]
    fn with_none_of_the_three_there_is_no_state_folder() {
        let error = state_dir(None, os("relative"), os("")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "no path names the state folder: TUG_STATE_DIR, XDG_STATE_HOME and HOME are all \
             unset"
        );
    }
}
