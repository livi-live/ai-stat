//! `install.sh`, and the README's manual Linux install commands, run against a
//! throw-away home folder with a stand-in `curl`. Nothing of the real home is
//! read or written, and nothing is downloaded.

#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const SKILL: &str = include_str!("../skill/ai-stat/SKILL.md");
const REFERENCE: &str = include_str!("../skill/ai-stat/REFERENCE.md");
const PROGRAM: &str = "#!/bin/sh\necho new\n";
const OLD_SKILL: &str = "---\nname: ai-stat\n---\nold: ai-stat --agent\n";

const CURL: &str = r#"#!/bin/bash
flags= out= url= remote=
# Only as the first argument does -q keep .curlrc out.
if [ "$1" = -q ]; then flags=q; shift; fi
while [ $# -gt 0 ]; do
  case "$1" in
    -fsSL) flags+=f ;;
    --proto) [ "$2" = '=https' ] && flags+=p; shift ;;
    --tlsv1.2) flags+=t ;;
    -o) out=$2; shift ;;
    -O) remote=yes ;;
    *) url=$1 ;;
  esac
  shift
done
[ -z "$remote" ] || out=${url##*/}
base=https://github.com/livi-live/ai-stat/releases/latest/download/
if [ "$flags" != qfpt ] || [ "${url#"$base"}" = "$url" ]; then
  echo "curl stand-in: refused $flags $url" >&2
  exit 2
fi
cp "$ASSETS/${url#"$base"}" "$out" 2>/dev/null || exit 22
"#;

struct Setup(PathBuf);

impl Setup {
    fn new(name: &str) -> Setup {
        let dir =
            std::env::temp_dir().join(format!("ai-stat-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for folder in ["assets", "stub", "tmp", "home"] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        fs::write(dir.join("install.sh"), include_str!("../install.sh")).unwrap();
        let setup = Setup(dir);
        for arch in ["x86_64", "aarch64"] {
            setup.asset(&format!("ai-stat-linux-{arch}"), PROGRAM);
        }
        setup.asset("ai-stat-skill.md", SKILL);
        setup.asset("ai-stat-skill-reference.md", REFERENCE);
        // Copies the asset the address names to the `-o` file. Refuses other
        // addresses, and a download that is not held to HTTPS with TLS 1.2.
        setup.stub("curl", CURL);
        // The installer must never run these.
        for name in ["sudo", "gh"] {
            let script = "#!/bin/sh\n: > \"$ASSETS/../refused-ran\"\nexit 1\n";
            setup.stub(name, script);
        }
        setup
    }

    fn asset(&self, name: &str, content: &str) {
        let assets = self.0.join("assets");
        fs::write(assets.join(name), content).unwrap();
        let sum = Command::new("sha256sum")
            .arg(name)
            .current_dir(&assets)
            .output()
            .unwrap();
        fs::write(assets.join(format!("{name}.sha256")), sum.stdout).unwrap();
    }

    fn home(&self, path: &str) -> PathBuf {
        self.0.join("home").join(path)
    }

    fn write(&self, path: &str, content: &str) {
        let file = self.home(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.home(path)).unwrap()
    }

    fn mkdir(&self, path: &str) {
        fs::create_dir_all(self.home(path)).unwrap();
    }

    /// An earlier install: the program and one skill copy.
    fn installed(&self) {
        self.write(".local/bin/ai-stat", "old program");
        self.write(".agents/skills/ai-stat/SKILL.md", OLD_SKILL);
        self.write(".agents/skills/ai-stat/REFERENCE.md", "old reference");
    }

    /// A stand-in for `name`, ahead of the real one on the installer's `PATH`.
    fn stub(&self, name: &str, script: &str) {
        let file = self.0.join("stub").join(name);
        fs::write(&file, script).unwrap();
        chmod(&file, 0o755);
    }

    /// Run the README's manual Linux commands: whether they succeeded.
    fn run_manual(&self) -> bool {
        let readme = include_str!("../README.md");
        let script = readme.split("\n### Linux\n").nth(1).unwrap();
        let script = script.split("\n```sh\n").nth(1).unwrap();
        let script = script.split("\n```\n").next().unwrap();
        fs::write(self.0.join("manual.sh"), format!("{script}\n")).unwrap();
        // A shell without `set -e`, as when the lines are pasted.
        let status = Command::new("bash")
            .arg(self.0.join("manual.sh"))
            .current_dir(self.0.join("tmp"))
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("TMPDIR", self.0.join("tmp"))
            .env("ASSETS", self.0.join("assets"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("stub").display()),
            )
            .output()
            .unwrap()
            .status;
        assert_eq!(
            fs::read_dir(self.0.join("tmp")).unwrap().count(),
            0,
            "downloads left behind"
        );
        status.success()
    }

    /// Run the installer: (succeeded, stdout and stderr).
    fn run(&self) -> (bool, String) {
        let out = Command::new("sh")
            .arg(self.0.join("install.sh"))
            .env_clear()
            .env("HOME", self.0.join("home"))
            .env("TMPDIR", self.0.join("tmp"))
            .env("ASSETS", self.0.join("assets"))
            .env("COLUMNS", "120")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("stub").display()),
            )
            .output()
            .unwrap();
        assert!(!self.0.join("refused-ran").exists(), "sudo or gh was run");
        assert_eq!(
            fs::read_dir(self.0.join("tmp")).unwrap().count(),
            0,
            "downloads left behind"
        );
        let text = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    /// Everything under the home folder: content (or link target) and inode.
    fn snapshot(&self) -> BTreeMap<PathBuf, (String, u64)> {
        fn walk(dir: &Path, into: &mut BTreeMap<PathBuf, (String, u64)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                let content = if meta.is_symlink() {
                    format!("-> {}", fs::read_link(&path).unwrap().display())
                } else if meta.is_dir() {
                    walk(&path, into);
                    "folder".to_string()
                } else {
                    fs::read_to_string(&path).unwrap()
                };
                into.insert(path, (content, meta.ino()));
            }
        }
        let mut all = BTreeMap::new();
        walk(&self.0.join("home"), &mut all);
        all
    }

    fn assert_new(&self) {
        assert_eq!(self.read(".local/bin/ai-stat"), PROGRAM);
        assert_eq!(self.read(".agents/skills/ai-stat/SKILL.md"), SKILL);
        assert_eq!(self.read(".agents/skills/ai-stat/REFERENCE.md"), REFERENCE);
        let leftover = self
            .snapshot()
            .into_keys()
            .find(|path| path.to_string_lossy().contains(".ai-stat-old."));
        assert_eq!(leftover, None);
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        // Some tests take write access away.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.0)
            .status();
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Permissions do not stop root, so the refusals cannot be simulated then.
fn is_root() -> bool {
    fs::metadata("/proc/self").is_ok_and(|meta| meta.uid() == 0)
}

#[test]
fn fresh_and_repeat_install() {
    let setup = Setup::new("fresh");
    for tool in [".claude", ".codex", ".grok"] {
        setup.mkdir(tool);
    }
    for _ in 0..2 {
        let (ok, text) = setup.run();
        assert!(ok, "{text}");
        assert!(text.contains("Claude: skill installed"), "{text}");
        setup.assert_new();
        let link = fs::read_link(setup.home(".claude/skills/ai-stat")).unwrap();
        assert_eq!(link, setup.home(".agents/skills/ai-stat"));
        let mode = fs::metadata(setup.home(".local/bin/ai-stat")).unwrap();
        assert_eq!(mode.mode() & 0o777, 0o755);
    }
}

#[test]
fn a_read_only_program_is_replaced() {
    let setup = Setup::new("readonly");
    setup.installed();
    chmod(&setup.home(".local/bin/ai-stat"), 0o555);
    let (ok, text) = setup.run();
    assert!(ok, "{text}");
    setup.assert_new();
}

#[test]
fn a_read_only_program_folder_changes_nothing() {
    if is_root() {
        return;
    }
    let setup = Setup::new("readonly-folder");
    setup.installed();
    chmod(&setup.home(".local/bin"), 0o555);
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("chmod u+w "), "{text}");
    assert!(text.contains("nothing is left changed"), "{text}");
    assert!(!text.contains("installed"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_late_failure_puts_the_old_files_back() {
    if is_root() {
        return;
    }
    let setup = Setup::new("rollback");
    setup.installed();
    setup.mkdir(".claude");
    // The last tool has an older copy that cannot be replaced.
    setup.write(".grok/skills/ai-stat/SKILL.md", OLD_SKILL);
    chmod(&setup.home(".grok/skills/ai-stat"), 0o555);
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("nothing is left changed"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_failed_fresh_install_removes_only_what_it_added() {
    if is_root() {
        return;
    }
    let setup = Setup::new("fresh-rollback");
    setup.write(".claude/keep", "mine");
    setup.mkdir(".codex/skills");
    chmod(&setup.home(".codex/skills"), 0o555);
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("nothing is left changed"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_folder_in_the_way_stops_the_install() {
    let setup = Setup::new("folder");
    setup.installed();
    fs::remove_file(setup.home(".agents/skills/ai-stat/REFERENCE.md")).unwrap();
    setup.write(".agents/skills/ai-stat/REFERENCE.md/mine", "mine");
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("It is a folder"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_bad_checksum_changes_nothing() {
    let setup = Setup::new("checksum");
    setup.installed();
    fs::write(setup.0.join("assets/ai-stat-skill.md"), "tampered").unwrap();
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_checksum_file_naming_another_path_changes_nothing() {
    let setup = Setup::new("checksum-path");
    setup.installed();
    fs::write(setup.0.join("assets/ai-stat-skill.md"), "tampered").unwrap();
    // True of /dev/null, so `sha256sum -c` alone would be satisfied.
    let empty = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    fs::write(
        setup.0.join("assets/ai-stat-skill.md.sha256"),
        format!("{empty}  /dev/null\n"),
    )
    .unwrap();
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("Unexpected contents in"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn the_manual_commands_stop_at_a_mismatch() {
    let setup = Setup::new("manual");
    setup.installed();
    let program = setup.0.join("assets/ai-stat-linux-x86_64");
    fs::write(&program, "tampered").unwrap();
    assert!(!setup.run_manual());
    assert_eq!(setup.read(".local/bin/ai-stat"), "old program");

    setup.asset("ai-stat-linux-x86_64", PROGRAM);
    assert!(setup.run_manual());
    assert_eq!(setup.read(".local/bin/ai-stat"), PROGRAM);
}

#[test]
fn a_failed_download_changes_nothing() {
    let setup = Setup::new("download");
    setup.installed();
    // The last file of all, so the others have arrived.
    fs::remove_file(setup.0.join("assets/ai-stat-skill-reference.md.sha256")).unwrap();
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("nothing is left changed"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_program_made_by_someone_else_meanwhile_is_kept() {
    for earlier in [false, true] {
        let setup = Setup::new(if earlier { "intruder-old" } else { "intruder" });
        if earlier {
            setup.installed();
        }
        let target = setup.home(".local/bin/ai-stat");
        // Writes the program just before the installer moves its own there.
        setup.stub(
            "mv",
            &format!(
                "#!/bin/sh\nfor last; do :; done\n\
                 [ \"$last\" = '{0}' ] && [ ! -e '{0}' ] && printf theirs > '{0}'\n\
                 exec /usr/bin/mv \"$@\"\n",
                target.display()
            ),
        );
        let (ok, text) = setup.run();
        assert!(!ok, "{text}");
        assert_eq!(setup.read(".local/bin/ai-stat"), "theirs", "{text}");
        assert_eq!(text.contains("The previous file is "), earlier, "{text}");
        let kept = setup
            .snapshot()
            .into_values()
            .any(|(content, _)| content == "old program");
        assert_eq!(kept, earlier);
    }
}

#[test]
fn a_spare_skill_copy_that_cannot_be_written_stops_the_install() {
    let setup = Setup::new("spare");
    setup.installed();
    fs::remove_file(setup.home(".agents/skills/ai-stat/REFERENCE.md")).unwrap();
    setup.write("mine.md", OLD_SKILL);
    fs::remove_file(setup.home(".agents/skills/ai-stat/SKILL.md")).unwrap();
    symlink(
        setup.home("mine.md"),
        setup.home(".agents/skills/ai-stat/SKILL.md"),
    )
    .unwrap();
    // The second of the two spare files fails.
    setup.stub(
        "cp",
        "#!/bin/sh\ncase \"$2\" in *skill-release*/REFERENCE.md) exit 1 ;; esac\n\
         exec /usr/bin/cp \"$@\"\n",
    );
    let before = setup.snapshot();
    let (ok, text) = setup.run();
    assert!(!ok, "{text}");
    assert!(text.contains("Could not write the release's"), "{text}");
    assert_eq!(setup.snapshot(), before);
}

#[test]
fn a_linked_skill_copy_is_left_alone() {
    let setup = Setup::new("linked");
    setup.write("checkout/SKILL.md", OLD_SKILL);
    setup.write("checkout/REFERENCE.md", "my reference");
    setup.mkdir(".agents/skills");
    setup.mkdir(".claude");
    symlink(setup.home("checkout"), setup.home(".agents/skills/ai-stat")).unwrap();
    let (ok, text) = setup.run();
    assert!(ok, "{text}");
    assert!(text.contains("kept your linked copy"), "{text}");
    assert_eq!(setup.read("checkout/SKILL.md"), OLD_SKILL);
    assert_eq!(setup.read("checkout/REFERENCE.md"), "my reference");
    assert_eq!(setup.read(".claude/skills/ai-stat/SKILL.md"), OLD_SKILL);
}

#[test]
fn the_installer_works_when_piped_to_sh() {
    let setup = Setup::new("piped");
    setup.mkdir(".claude");
    // As with `curl ... | sh`: the script arrives on standard input.
    let script = fs::File::open(setup.0.join("install.sh")).unwrap();
    let out = Command::new("sh")
        .stdin(script)
        .env_clear()
        .env("HOME", setup.0.join("home"))
        .env("TMPDIR", setup.0.join("tmp"))
        .env("ASSETS", setup.0.join("assets"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", setup.0.join("stub").display()),
        )
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(out.status.success(), "{text}");
    assert!(text.contains("Claude: skill installed"), "{text}");
    setup.assert_new();
}

#[test]
fn the_readme_one_liners_name_the_release_scripts() {
    let readme = include_str!("../README.md");
    let section = readme.split("## Recommended install\n").nth(1).unwrap();
    let section = section.split("\n## ").next().unwrap();
    assert!(
        section.contains(
            "curl -fsSL https://github.com/livi-live/ai-stat/releases/latest/download/install.sh | sh"
        ),
        "{section}"
    );
    assert!(
        section.contains(
            "irm https://github.com/livi-live/ai-stat/releases/latest/download/install.ps1 | iex"
        ),
        "{section}"
    );
    // The long installer text is no longer pasted into the README.
    assert!(
        !readme.contains("\n```bash\n"),
        "README still has a bash block"
    );
    assert!(
        Path::new("install.sh").is_file()
            || Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("install.sh")
                .is_file()
    );
    assert!(Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("install.ps1")
        .is_file());
    let ps1 = include_str!("../install.ps1");
    assert!(
        ps1.starts_with("& {"),
        "install.ps1 should be a script block so iex can run it"
    );
}
