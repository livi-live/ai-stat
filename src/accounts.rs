//! Which accounts exist: the default one per tool, plus the optional extra ones
//! the user lists in `accounts.conf`.

use crate::paths;
use crate::process::{self, Launch};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The three supported tools. `Copy` because it is just a tag; passing it by
/// value is as cheap as passing a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tool {
    Claude,
    Codex,
    Grok,
}

impl Tool {
    pub const ALL: [Tool; 3] = [Tool::Claude, Tool::Codex, Tool::Grok];

    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            Tool::Claude => "Claude",
            Tool::Codex => "Codex",
            Tool::Grok => "Grok",
        }
    }

    /// Command name, also the spelling used in `accounts.conf`.
    pub fn command(self) -> &'static str {
        match self {
            Tool::Claude => "claude",
            Tool::Codex => "codex",
            Tool::Grok => "grok",
        }
    }

    /// The environment variable that moves the tool's data folder.
    pub fn home_env(self) -> &'static str {
        match self {
            Tool::Claude => "CLAUDE_CONFIG_DIR",
            Tool::Codex => "CODEX_HOME",
            Tool::Grok => "GROK_HOME",
        }
    }

    /// The data folder used when nothing else is configured.
    pub fn builtin_home(self) -> PathBuf {
        paths::home().join(match self {
            Tool::Claude => ".claude",
            Tool::Codex => ".codex",
            Tool::Grok => ".grok",
        })
    }

    /// The data folder for session logs: the environment variable, else built-in.
    /// A relative value is relative to the current folder.
    pub fn env_home(self) -> PathBuf {
        match paths::env_var(self.home_env()) {
            Some(value) => {
                let cwd = std::env::current_dir().unwrap_or_default();
                paths::resolve(&cwd, Path::new(&value))
            }
            None => self.builtin_home(),
        }
    }
}

/// One line of `accounts.conf`.
#[derive(Debug, PartialEq)]
pub struct Extra {
    pub tool: Tool,
    pub label: String,
    pub folder: PathBuf,
}

/// Parse the settings file. Returns the entries and a message per bad line, so
/// one typo does not hide the rest of the file.
///
/// Format: `<tool> <label> <folder>`; the label (and folder) may be quoted, the
/// folder is otherwise the rest of the line, and `#` starts a comment.
pub fn parse(text: &str, home: &Path) -> (Vec<Extra>, Vec<String>) {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    // Windows editors may start the file with a byte order mark.
    for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        match parse_line(line, home) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(why) => errors.push(format!("accounts.conf line {}: {why}", number + 1)),
        }
    }
    (entries, errors)
}

fn parse_line(line: &str, home: &Path) -> Result<Option<Extra>, String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (tool, rest) = token(line)?;
    let tool = Tool::ALL
        .into_iter()
        .find(|t| t.command().eq_ignore_ascii_case(tool))
        .ok_or_else(|| format!("unknown tool \"{tool}\" (use claude, codex or grok)"))?;
    let (label, rest) = token(rest)?;

    let rest = rest.trim();
    let folder = if rest.starts_with(['"', '\'']) {
        let (folder, tail) = token(rest)?;
        let tail = tail.trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return Err("unexpected text after the folder".to_string());
        }
        folder
    } else {
        // An unquoted folder may contain spaces; only " #" starts a comment,
        // because '#' is legal inside a folder name.
        rest.match_indices('#')
            .find(|&(i, _)| rest[..i].ends_with(char::is_whitespace) || i == 0)
            .map_or(rest, |(i, _)| &rest[..i])
            .trim_end()
    };
    if label.is_empty() || folder.is_empty() {
        return Err("expected: <tool> <label> <folder>".to_string());
    }

    // "~" and "~/..." mean the home folder, as in a shell.
    let folder = match folder.strip_prefix('~') {
        Some("") => home.to_path_buf(),
        Some(sub) if sub.starts_with(['/', '\\']) => home.join(&sub[1..]),
        _ => PathBuf::from(folder),
    };
    // A relative folder would change meaning with the current directory.
    if !folder.is_absolute() {
        return Err("the folder must be a full path or start with ~".to_string());
    }
    Ok(Some(Extra {
        tool,
        label: crate::util::printable(label),
        folder,
    }))
}

/// Take one word or quoted string. Returns `(word, remainder)`.
///
/// Both results borrow from `input`, so no text is copied while parsing. The
/// compiler infers that link ("lifetime elision"): written out in full it would
/// be `fn token<'a>(input: &'a str) -> Result<(&'a str, &'a str), String>`.
fn token(input: &str) -> Result<(&str, &str), String> {
    let input = input.trim_start();
    if let Some(quote @ ('"' | '\'')) = input.chars().next() {
        let body = &input[1..];
        let end = body
            .find(quote)
            .ok_or_else(|| "missing closing quote".to_string())?;
        return Ok((&body[..end], &body[end + 1..]));
    }
    let end = input.find(char::is_whitespace).unwrap_or(input.len());
    Ok((&input[..end], &input[end..]))
}

/// Read the settings file. A missing file means no extra accounts.
pub fn load() -> (Vec<Extra>, Vec<String>) {
    let file = paths::accounts_file();
    match std::fs::read_to_string(&file) {
        Ok(text) => parse(&text, &paths::home()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), Vec::new()),
        Err(e) => (
            Vec::new(),
            vec![format!("could not read accounts.conf: {e}")],
        ),
    }
}

/// The folder of the account Omarchy's switcher has selected (Linux). It only
/// applies when the tool's environment variable is not set. `None` when Omarchy
/// has nothing to say (no registry, or main account), `Err` when it has a
/// registry but cannot be asked.
pub fn switched_home(tool: Tool) -> Option<Result<String, ()>> {
    if !cfg!(target_os = "linux") || paths::env_var(tool.home_env()).is_some() {
        return None;
    }
    let state = paths::env_var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home().join(".local").join("state"));
    let registry = state
        .join("omarchy/agents/accounts")
        .join(format!("{}.json", tool.command()));
    if !registry.exists() {
        return None;
    }
    let Some(program) = process::find_program("omarchy-agent-account-home") else {
        return Some(Err(()));
    };
    let launch = Launch {
        program,
        env: Vec::new(),
    };
    let out = process::run(&launch, &[tool.command()], Duration::from_secs(5));
    let home = out.stdout.trim();
    match (out.success, home.is_empty()) {
        (false, _) => Some(Err(())),
        (true, true) => None,
        (true, false) => Some(Ok(home.to_string())),
    }
}

/// Data folders to scan for session logs, without duplicates: the current one,
/// the account-switcher's choice, and every listed folder that exists. The
/// built-in folder stays in when another account is selected, because sessions
/// run before the switch are still there.
pub fn session_homes(tool: Tool, extras: &[Extra], selected: Option<&Path>) -> Vec<PathBuf> {
    let mut homes = vec![tool.env_home()];
    homes.extend(selected.map(Path::to_path_buf));
    homes.extend(
        extras
            .iter()
            .filter(|e| e.tool == tool && e.folder.is_dir())
            .map(|e| e.folder.clone()),
    );
    let mut seen = std::collections::HashSet::new();
    homes.retain(|h| seen.insert(paths::normalize(h)));
    homes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn parses_lines_comments_and_quotes() {
        let text = "\u{feff}# my accounts\n\
                    claude work ~/claude-work   # trailing comment\n\
                    \n\
                    CODEX \"side project\" /data/codex home\n\
                    grok 'x y' \"/data/#1\" # c\n";
        let (entries, errors) = parse(text, Path::new("/home/u"));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            entries,
            vec![
                Extra {
                    tool: Tool::Claude,
                    label: "work".into(),
                    folder: "/home/u/claude-work".into()
                },
                Extra {
                    tool: Tool::Codex,
                    label: "side project".into(),
                    folder: "/data/codex home".into()
                },
                Extra {
                    tool: Tool::Grok,
                    label: "x y".into(),
                    folder: "/data/#1".into()
                },
            ]
        );
    }

    #[test]
    fn session_folders_include_the_selected_account() {
        use crate::sessions::testing::TempDir;
        let dir = TempDir::new("session-homes");
        dir.raw("picked/x", "");
        dir.raw("listed/x", "");
        let picked = dir.path().join("picked");
        let listed = |folder: &str| Extra {
            tool: Tool::Codex,
            label: folder.to_string(),
            folder: dir.path().join(folder),
        };
        let extras = [listed("picked"), listed("listed"), listed("missing")];
        let homes = session_homes(Tool::Codex, &extras, Some(&picked));
        assert_eq!(
            homes,
            [Tool::Codex.env_home(), picked, dir.path().join("listed")]
        );
    }

    #[test]
    fn reports_bad_lines_and_keeps_going() {
        let text = "gemini a /x\ncodex only-label\nclaude \"open /x\ncodex a relative/dir\n";
        let (entries, errors) = parse(text, Path::new("/home/u"));
        assert!(entries.is_empty());
        assert_eq!(errors.len(), 4);
        assert!(errors[0].starts_with("accounts.conf line 1: unknown tool"));
        assert!(errors[2].contains("closing quote"));
    }
}
