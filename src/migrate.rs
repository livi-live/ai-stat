//! `ai-stat migrate`: copies the files kept under the old name, `ai-usage`, to
//! the `ai-stat` folders. Only this command does that. The old files are never
//! changed or removed, and a file `ai-stat` already has is never overwritten.
//! Until the copy, `paths` reads the old folders.

use crate::cli::Command;
use crate::files;
use crate::paths::{self, Folders};
use crate::util::{self, printable};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const HOW: &str = "`ai-stat migrate` (`ai-stat migrate --dry-run` to preview)";

/// Commands that add to or change the saved jobs or prices.
fn writes_data(command: &Command) -> bool {
    match command {
        Command::Job(_) => true,
        Command::Sessions(args) => args.save.is_some(),
        Command::Jobs(args) => args.recount && !args.dry_run,
        Command::Prices(args) => args.refresh,
        _ => false,
    }
}

/// Called before a command that is not under `--demo`. Says on standard error
/// that old files are in use. `Some` is the exit code of a command that must not
/// run yet: writing now would start an `ai-stat` folder that hides the old one.
pub fn before(command: &Command) -> Option<u8> {
    if matches!(command, Command::Migrate { .. } | Command::Version) {
        return None;
    }
    let data = paths::data_folders().pending();
    if data && writes_data(command) {
        eprintln!(
            "ai-stat: your ai-usage data has not been migrated, so nothing was done. \
             First run {HOW}."
        );
        return Some(1);
    }
    if data || paths::config_folders().pending() {
        eprintln!("ai-stat: still reading your ai-usage files. To copy them over, run {HOW}.");
    }
    None
}

/// Run `ai-stat migrate`. Returns the exit code.
pub fn run(dry_run: bool) -> u8 {
    let (text, code) = migrate(&[paths::config_folders(), paths::data_folders()], dry_run);
    util::say(&text);
    code
}

fn shown(path: &Path) -> String {
    printable(&paths::tilde(&path.to_string_lossy()))
}

/// What became of the files, over both folders.
#[derive(Default)]
struct Report {
    lines: Vec<String>,
    copied: usize,
    /// Different in the two folders, so left as `ai-stat` has it.
    conflicts: usize,
    /// Already the same in both.
    same: usize,
    failed: bool,
}

/// The report and the exit code.
fn migrate(folders: &[Folders], dry_run: bool) -> (String, u8) {
    let mut report = Report::default();
    for pair in folders {
        if let Err(e) = copy_folder(pair, dry_run, &mut report) {
            report.failed = true;
            report.lines.push(format!(
                "Could not copy {} to {}: {e}",
                shown(&pair.old),
                shown(&pair.new)
            ));
        }
    }
    let Report {
        mut lines,
        copied,
        conflicts,
        same,
        failed,
    } = report;
    let files = |n: usize| format!("{n} file{}", if n == 1 { "" } else { "s" });
    if copied > 0 && dry_run {
        lines.push(format!("Would copy {}.", files(copied)));
    } else if copied > 0 {
        lines.push(format!("Copied {}.", files(copied)));
        lines.push(
            "The ai-usage files were not changed. They are your backup until you delete them."
                .to_string(),
        );
    } else if !failed && conflicts == 0 {
        lines.push(if same > 0 {
            "Nothing to migrate: ai-stat already has these files.".to_string()
        } else {
            "Nothing to migrate: no ai-usage files were found.".to_string()
        });
    }
    if conflicts > 0 {
        lines.push(format!(
            "Not copied: {}, where ai-stat already has its own. Nothing is overwritten.",
            files(conflicts)
        ));
    }
    if dry_run {
        lines.push("Dry run: nothing was written.".to_string());
    }
    let code = u8::from(failed || (conflicts > 0 && !dry_run));
    (lines.join("\n"), code)
}

/// The regular files directly in `folder`, and anything else in it. Links are
/// among the latter: what they point to is never copied.
fn contents(folder: &Path) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e),
    };
    let mut paths = Vec::new();
    for entry in entries {
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths
        .into_iter()
        .partition(|p| fs::symlink_metadata(p).is_ok_and(|m| files::is_plain(&m))))
}

fn copy_folder(pair: &Folders, dry_run: bool, report: &mut Report) -> io::Result<()> {
    let (files, others) = contents(&pair.old)?;
    // One folder under both names, through a link: nothing to copy.
    let real = |p: &Path| fs::canonicalize(p).ok();
    if real(&pair.new).is_some_and(|new| Some(new) == real(&pair.old)) {
        report.same += files.len();
        return Ok(());
    }
    for other in others {
        report.lines.push(format!(
            "Not copied, as it is a link or not a regular file: {}",
            shown(&other)
        ));
    }
    if files.is_empty() {
        return Ok(());
    }
    let fresh = match fs::symlink_metadata(&pair.new) {
        Ok(_) if pair.new.is_dir() => false,
        Ok(_) => return Err(io::Error::other("the destination is not a folder")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => return Err(e),
    };
    let mut wanted = Vec::new();
    for from in files {
        let to = pair.new.join(from.file_name().unwrap_or_default());
        if fs::symlink_metadata(&to).is_err() {
            wanted.push((from, to));
        } else if files::read(&to).ok() == Some(files::read(&from)?) {
            report.same += 1;
        } else {
            report.conflicts += 1;
            report.lines.push(format!("Kept as it is: {}", shown(&to)));
        }
    }
    if !dry_run {
        if fresh {
            copy_all_or_nothing(pair, &wanted)?;
        } else {
            for (from, to) in &wanted {
                copy_file(from, to)?;
            }
        }
    }
    let verb = if dry_run { "Would copy" } else { "Copied" };
    for (from, to) in &wanted {
        report
            .lines
            .push(format!("{verb} {} -> {}", shown(from), shown(to)));
    }
    report.copied += wanted.len();
    Ok(())
}

/// Make the new folder complete or not at all, so that a failure part of the way
/// leaves the old one still in use.
fn copy_all_or_nothing(pair: &Folders, files: &[(PathBuf, PathBuf)]) -> io::Result<()> {
    let name = pair.new.file_name().unwrap_or_default().to_string_lossy();
    let staged = pair
        .new
        .with_file_name(format!("{name}.migrating-{}", std::process::id()));
    if let Some(parent) = staged.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(&staged)?;
    let done = files
        .iter()
        .try_for_each(|(from, to)| {
            copy_file(from, &staged.join(to.file_name().unwrap_or_default()))
        })
        .and_then(|()| fs::set_permissions(&staged, fs::metadata(&pair.old)?.permissions()))
        .and_then(|()| fs::rename(&staged, &pair.new));
    if done.is_err() {
        let _ = fs::remove_dir_all(&staged);
    }
    done
}

/// Create `to` with the content and permissions of `from`. Never replaces a file.
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = files::open(from, fs::OpenOptions::new().read(true))?;
    let permissions = source.metadata()?.permissions();
    let mut content = Vec::new();
    source.read_to_end(&mut content)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let done = file
        .set_permissions(permissions)
        .and_then(|()| file.write_all(&content))
        .and_then(|()| file.sync_all());
    if done.is_err() {
        drop(file);
        let _ = fs::remove_file(to);
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;

    fn folders(dir: &TempDir) -> Folders {
        Folders {
            new: dir.path().join("ai-stat"),
            old: dir.path().join("ai-usage"),
        }
    }

    fn read(dir: &TempDir, file: &str) -> String {
        fs::read_to_string(dir.path().join(file)).unwrap()
    }

    fn names(dir: &TempDir) -> Vec<String> {
        let entries = fs::read_dir(dir.path()).unwrap();
        let mut names: Vec<String> = entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_dry_run_writes_nothing_and_a_copy_keeps_the_old_files() {
        let dir = TempDir::new("migrate");
        assert!(!folders(&dir).pending());
        dir.raw("ai-usage/jobs.jsonl", "jobs\n");
        dir.raw("ai-usage/jobs.jsonl.bak-1", "backup\n");
        assert!(folders(&dir).pending());

        let (text, code) = migrate(&[folders(&dir)], true);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Would copy 2 files."), "{text}");
        assert!(text.ends_with("Dry run: nothing was written."), "{text}");
        assert_eq!(names(&dir), ["ai-usage"]);

        let (text, code) = migrate(&[folders(&dir)], false);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("Copied 2 files."), "{text}");
        assert_eq!(names(&dir), ["ai-stat", "ai-usage"]);
        for folder in ["ai-stat", "ai-usage"] {
            assert_eq!(read(&dir, &format!("{folder}/jobs.jsonl")), "jobs\n");
            assert_eq!(
                read(&dir, &format!("{folder}/jobs.jsonl.bak-1")),
                "backup\n"
            );
        }
        assert!(!folders(&dir).pending());

        let (text, code) = migrate(&[folders(&dir)], false);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("already has these files"), "{text}");
    }

    #[test]
    fn a_file_ai_stat_already_has_is_not_overwritten() {
        let dir = TempDir::new("migrate-conflict");
        dir.raw("ai-usage/accounts.conf", "old\n");
        dir.raw("ai-usage/settings.conf", "bars = off\n");
        dir.raw("ai-stat/accounts.conf", "mine\n");
        let (text, code) = migrate(&[folders(&dir)], false);
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Kept as it is: "), "{text}");
        assert_eq!(read(&dir, "ai-stat/accounts.conf"), "mine\n");
        assert_eq!(read(&dir, "ai-stat/settings.conf"), "bars = off\n");
        assert_eq!(read(&dir, "ai-usage/accounts.conf"), "old\n");
    }

    #[test]
    fn nothing_old_means_nothing_is_made() {
        let dir = TempDir::new("migrate-none");
        let (text, code) = migrate(&[folders(&dir)], false);
        assert_eq!(code, 0, "{text}");
        assert!(text.contains("no ai-usage files were found"), "{text}");
        assert!(names(&dir).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_never_copied_or_followed() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new("migrate-links");
        dir.raw("elsewhere", "secret\n");
        dir.raw("ai-usage/jobs.jsonl", "jobs\n");
        dir.raw("ai-usage/settings.conf", "secret\n");
        let outside = dir.path().join("elsewhere");
        symlink(&outside, dir.path().join("ai-usage/accounts.conf")).unwrap();
        // A link where a copy would go is not taken to be the same file.
        fs::create_dir(dir.path().join("ai-stat")).unwrap();
        symlink(&outside, dir.path().join("ai-stat/settings.conf")).unwrap();

        let (text, code) = migrate(&[folders(&dir)], false);
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Not copied, as it is a link"), "{text}");
        assert!(text.contains("Kept as it is: "), "{text}");
        assert_eq!(read(&dir, "ai-stat/jobs.jsonl"), "jobs\n");
        assert!(fs::symlink_metadata(dir.path().join("ai-stat/accounts.conf")).is_err());
        assert_eq!(read(&dir, "elsewhere"), "secret\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_copy_leaves_no_new_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("migrate-failed");
        dir.raw("ai-usage/a", "a\n");
        dir.raw("ai-usage/b", "b\n");
        let locked = dir.path().join("ai-usage/b");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it regardless, so the failure cannot be simulated then.
        if fs::read(&locked).is_ok() {
            return;
        }
        let (text, code) = migrate(&[folders(&dir)], false);
        assert_eq!(code, 1, "{text}");
        assert!(text.contains("Could not copy"), "{text}");
        assert_eq!(names(&dir), ["ai-usage"]);
        assert!(folders(&dir).pending());
    }
}
