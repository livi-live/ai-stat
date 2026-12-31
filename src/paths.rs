//! Where things live on each operating system, and small path helpers.

use std::env;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// The user's home folder (`HOME`, or `USERPROFILE` on Windows).
pub fn home() -> PathBuf {
    env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// An environment variable, treating "set but empty" as unset.
pub fn env_var(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|v| !v.is_empty())
}

fn env_or(name: &str, fallback: impl FnOnce() -> PathBuf) -> PathBuf {
    env_var(name).map(PathBuf::from).unwrap_or_else(fallback)
}

/// The name this program had before. Its folders are read until `ai-stat
/// migrate` has copied them, and are never written.
pub const OLD_NAME: &str = "ai-usage";

/// One of our folders, and the one under the old name beside it.
pub struct Folders {
    pub new: PathBuf,
    pub old: PathBuf,
}

impl Folders {
    fn under(base: PathBuf) -> Folders {
        Folders {
            new: base.join("ai-stat"),
            old: base.join(OLD_NAME),
        }
    }

    /// The old folder has files and there is no new one yet.
    pub fn pending(&self) -> bool {
        let absent = |e: std::io::Error| e.kind() == std::io::ErrorKind::NotFound;
        self.new.symlink_metadata().is_err_and(absent)
            && std::fs::read_dir(&self.old)
                .is_ok_and(|entries| entries.flatten().any(|e| e.path().is_file()))
    }

    /// Where to look for files.
    fn in_use(self) -> PathBuf {
        if self.pending() {
            self.old
        } else {
            self.new
        }
    }
}

/// Saved jobs and prices.
pub fn data_folders() -> Folders {
    Folders::under(home().join(".local").join("share"))
}

fn data_dir() -> PathBuf {
    data_folders().in_use()
}

/// The saved-jobs ledger. Same place as the Node version, so jobs are shared.
pub fn ledger_file() -> PathBuf {
    data_dir().join("jobs.jsonl")
}

/// What `job start` and `job stop` append to. A file of its own, so that the
/// saved reports stay as older versions expect them.
pub fn job_log_file() -> PathBuf {
    data_dir().join("job-log.jsonl")
}

/// Prices saved by `prices --refresh`, over the built-in ones.
pub fn prices_file() -> PathBuf {
    data_dir().join("prices.json")
}

/// Where the hand-written settings files live.
pub fn config_folders() -> Folders {
    Folders::under(if cfg!(windows) {
        env_or("APPDATA", || home().join("AppData").join("Roaming"))
    } else {
        env_or("XDG_CONFIG_HOME", || home().join(".config"))
    })
}

fn config_dir() -> PathBuf {
    config_folders().in_use()
}

/// The extra-accounts file.
pub fn accounts_file() -> PathBuf {
    config_dir().join("accounts.conf")
}

/// Display preferences.
pub fn settings_file() -> PathBuf {
    config_dir().join("settings.conf")
}

/// Reserve rules.
pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

/// Show paths under the home folder as `~/...`.
pub fn tilde(path: &str) -> String {
    let home = home().to_string_lossy().into_owned();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// Make `path` absolute (relative to `base`) and resolve `.` and `..` by text
/// alone, like Node's `path.resolve`. The path does not need to exist.
pub fn resolve(base: &Path, path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            Component::CurDir => {}
            // `pop` does nothing at the root, so "/.." stays "/".
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// A comparable form of a path: absolute, symlinks followed when it exists, and
/// lower-cased on Windows, whose file system ignores case.
pub fn normalize(path: &Path) -> String {
    let cwd = env::current_dir().unwrap_or_default();
    let resolved = resolve(&cwd, path);
    let real = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    let mut s = real.to_string_lossy().into_owned();
    if cfg!(windows) {
        // `canonicalize` returns the \\?\ "verbatim" form on Windows.
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            s = format!(r"\\{rest}");
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            s = rest.to_string();
        }
        s = s.to_lowercase();
    }
    let trimmed = s.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        s
    } else {
        trimmed.to_string()
    }
}

/// Is `cwd` the folder `folder` or inside it? Both must be `normalize`d.
pub fn is_within(cwd: &str, folder: &str) -> bool {
    if cwd.is_empty() || folder.is_empty() {
        return false;
    }
    let sep = std::path::MAIN_SEPARATOR;
    cwd == folder
        || cwd
            .strip_prefix(folder)
            .is_some_and(|rest| folder.ends_with(sep) || rest.starts_with(sep))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_dots() {
        let base = Path::new("/a/b");
        assert_eq!(resolve(base, Path::new("../c/./d/")), Path::new("/a/c/d"));
        assert_eq!(resolve(base, Path::new("/../x")), Path::new("/x"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_ignore_case_and_separator_style() {
        let folder = normalize(Path::new(r"C:\No-Such-Folder\Proj\"));
        assert_eq!(folder, r"c:\no-such-folder\proj");
        for inside in [
            "c:/no-such-folder/PROJ",
            r"C:\no-such-folder\proj\sub",
            r"C:\No-Such-Folder\other\..\Proj",
        ] {
            assert!(
                is_within(&normalize(Path::new(inside)), &folder),
                "{inside}"
            );
        }
        for outside in [r"C:\no-such-folder\projx", r"D:\no-such-folder\proj"] {
            assert!(
                !is_within(&normalize(Path::new(outside)), &folder),
                "{outside}"
            );
        }
        // An existing folder loses the `\\?\` prefix `canonicalize` adds.
        assert!(!normalize(&std::env::temp_dir()).starts_with(r"\\?\"));
    }

    #[cfg(unix)]
    #[test]
    fn within_respects_folder_boundaries() {
        assert!(is_within("/a/b", "/a/b"));
        assert!(is_within("/a/b/c", "/a/b"));
        assert!(is_within("/a", "/"));
        assert!(!is_within("/a/bc", "/a/b"));
        assert!(!is_within("/a", "/a/b"));
        assert!(!is_within("", "/a"));
    }
}
