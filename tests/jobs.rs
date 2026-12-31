//! The built program, run against a throw-away home folder. No real CLI is on
//! its `PATH`, and nothing of the real home is read.

use jiff::Timestamp;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let dir = std::env::temp_dir().join(format!("ai-stat-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("project")).unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        Home(dir)
    }

    fn project(&self) -> PathBuf {
        self.0.join("project")
    }

    fn data(&self, file: &str) -> PathBuf {
        self.0.join(".local/share/ai-stat").join(file)
    }

    /// Run in the project folder: (exit code, stdout, stderr).
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        self.run_with(args, &[])
    }

    /// `run`, with more variables set for the program.
    fn run_with(&self, args: &[&str], env: &[(&str, PathBuf)]) -> (i32, String, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ai-stat"));
        command
            .args(args)
            .current_dir(self.project())
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("APPDATA", self.0.join("appdata"))
            .env("PATH", self.0.join("bin"))
            .env("TZ", "UTC")
            .env("COLUMNS", "120");
        for name in [
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "GROK_HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        ] {
            command.env_remove(name);
        }
        command.envs(env.iter().map(|(name, value)| (name, value)));
        let out = command.output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (code, stdout, stderr) = self.run(args);
        assert_eq!(code, 0, "{args:?}: {stderr}");
        stdout
    }

    /// Add one reply, made now, to a Claude log.
    fn reply(&self, log: &str, id: &str, output: u64) {
        let file = self.0.join(".claude/projects/-p").join(log);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let line = json!({"type": "assistant", "cwd": self.project(),
            "timestamp": Timestamp::now().to_string(), "message": {"id": id, "model": "m",
            "usage": {"input_tokens": 10, "output_tokens": output}}});
        let mut handle = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(file)
            .unwrap();
        writeln!(handle, "{line}").unwrap();
    }

    /// Every file under the home folder with its content.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    into.insert(path.clone(), Vec::new());
                    walk(&path, into);
                } else {
                    into.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.0, &mut out);
        out
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reading_commands_write_nothing() {
    let home = Home::new("read-only");
    home.reply("s.jsonl", "a", 5);
    let before = home.files();
    for args in [
        &[][..],
        &["-v"],
        &["--agent"],
        &["--json"],
        &["sessions"],
        &["sessions", "--list"],
        &["sessions", "--agent", "--by", "day"],
        &["jobs"],
        &["jobs", "--agent"],
        &["jobs", "nothing"],
        &["job", "stop"],
    ] {
        home.run(args);
        assert_eq!(home.files(), before, "{args:?}");
    }
    assert!(home.ok(&["sessions"]).contains("TOTAL"));
}

#[test]
fn a_job_counts_its_stretches_and_keeps_old_records() {
    let home = Home::new("stretches");
    std::fs::create_dir_all(home.data("")).unwrap();
    // A record as 0.1.4 saved it.
    let old = json!({"name": "old", "savedAt": "2026-01-02T00:00:00.000Z", "folder": "/x",
        "since": "2026-01-01T00:00:00.000Z", "until": "2026-01-02T00:00:00.000Z", "sessions": 1,
        "summary": [{"tool": "Claude", "model": "m", "sessions": 1, "input": 1, "total": 1}],
        "total": {"input": 1, "output": 0, "cached": 0, "total": 1},
        "sessionIds": [{"tool": "Claude", "id": "z"}]});
    std::fs::write(home.data("jobs.jsonl"), format!("{old}\n")).unwrap();

    let (code, _, error) = home.run(&["job", "stop"]);
    assert_eq!(code, 1);
    assert!(error.contains("stop without a start"), "{error}");

    home.reply("s.jsonl", "before", 1000);
    std::thread::sleep(std::time::Duration::from_millis(20));
    home.ok(&["job", "start", "Fix it", "--allowance", "50"]);
    let log = std::fs::read(home.data("job-log.jsonl")).unwrap();
    let (code, _, error) = home.run(&["job", "start", "Fix it"]);
    assert_eq!(code, 1);
    assert!(error.contains("already running"), "{error}");
    assert_eq!(std::fs::read(home.data("job-log.jsonl")).unwrap(), log);

    home.reply("s.jsonl", "one", 20);
    home.reply("s/subagents/agent-h.jsonl", "helper", 7);
    let running = home.ok(&["jobs", "Fix it"]);
    assert!(running.contains("running · 1 stretch"), "{running}");
    home.ok(&["job", "stop"]);
    let (code, _, error) = home.run(&["job", "stop", "Fix it"]);
    assert_eq!(code, 1);
    assert!(error.contains("not running"), "{error}");

    std::thread::sleep(std::time::Duration::from_millis(20));
    home.reply("s.jsonl", "between", 1000);
    std::thread::sleep(std::time::Duration::from_millis(20));
    home.ok(&["job", "start", "fix it"]);
    home.reply("s.jsonl", "two", 30);
    home.ok(&["job", "stop", "Fix it"]);

    let report = home.ok(&["jobs", "Fix it"]);
    assert!(report.contains("stopped · 2 stretches"), "{report}");
    assert!(report.contains("helper h"), "{report}");
    assert!(
        report
            .trim_end()
            // The logs have no end summary, so the count is a minimum.
            .ends_with("Allowance: used 57* of 50 output tokens, over by 7"),
        "{report}"
    );
    assert!(!report.contains("limit readings"), "{report}");

    let listing = home.ok(&["jobs"]);
    assert!(
        listing.contains("Fix it") && listing.contains("old"),
        "{listing}"
    );
    assert!(home.ok(&["jobs", "old"]).contains("Sessions: Claude z"));
    assert_eq!(
        std::fs::read_to_string(home.data("jobs.jsonl")).unwrap(),
        format!("{old}\n")
    );
    let agent = home.ok(&["jobs", "Fix it", "--agent"]);
    for hidden in ["project", "\"id\"", "folder", "host", "Limits"] {
        assert!(!agent.contains(hidden), "{agent}");
    }

    // Looking at a stopped job reads the logs and writes nothing.
    let modified = || -> Vec<_> {
        std::fs::read_dir(home.data(""))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.path(), entry.metadata().unwrap().modified().unwrap())
            })
            .collect()
    };
    let (files, times) = (home.files(), modified());
    for args in [
        &["jobs", "Fix it"][..],
        &["jobs", "Fix it", "-v"],
        &["jobs", "Fix it", "--json"],
    ] {
        home.ok(args);
        assert_eq!(home.files(), files, "{args:?}");
        assert_eq!(modified(), times, "{args:?}");
    }

    // Saving a report still works beside started jobs.
    home.ok(&["sessions", "--save", "Fix it"]);
    let both: Value = serde_json::from_str(&home.ok(&["jobs", "Fix it", "--json"])).unwrap();
    assert_eq!(both[0]["kind"], "job");
    assert_eq!(both[0]["total"]["output"], 57);
    assert_eq!(both[1]["name"], "Fix it");

    // Agents also get the jobs by tool, billing and model.
    let agent: Value = serde_json::from_str(&home.ok(&["jobs", "--agent"])).unwrap();
    let group = &agent["groups"][0];
    assert_eq!(
        [&group["tool"], &group["billing"], &group["model"]],
        ["Claude", "unknown", "m"]
    );
    let jobs = group["jobs"].as_array().unwrap();
    let got: Vec<_> = jobs
        .iter()
        .map(|j| (j["name"].as_str().unwrap(), j["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(
        got,
        [("Fix it", "started"), ("old", "saved"), ("Fix it", "saved")]
    );
    assert_eq!(jobs[0]["output"], 57);
    assert_eq!(jobs[1]["input"], 1);
    assert_eq!(both[0]["byModel"][0]["billing"], "unknown");
    assert_eq!(both[1]["byModel"][0]["model"], "m");

    // The stop records keep the totals if the logs are cleared.
    std::fs::remove_dir_all(home.0.join(".claude")).unwrap();
    assert!(home
        .ok(&["jobs", "Fix it"])
        .contains("used 57* of 50 output tokens"));
}

#[test]
fn a_job_includes_what_only_the_session_summary_has() {
    let home = Home::new("summary");
    home.ok(&["job", "start", "s"]);
    let begun = Timestamp::now().as_millisecond();
    home.reply("s.jsonl", "a", 5);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let summary = json!({"type": "cost-state", "sessionId": "s", "startTime": begun,
        "totalDuration": Timestamp::now().as_millisecond() - begun,
        "modelUsage": {"m": {"inputTokens": 10, "outputTokens": 45}}});
    let log = home.0.join(".claude/projects/-p/s.jsonl");
    let mut handle = std::fs::OpenOptions::new().append(true).open(log).unwrap();
    writeln!(handle, "{summary}").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    home.ok(&["job", "stop"]);

    let check = || {
        let text = home.ok(&["jobs", "s"]);
        assert!(text.contains("Includes 40 tokens from Claude's session summary"));
        let full: Value = serde_json::from_str(&home.ok(&["jobs", "s", "--json"])).unwrap();
        // A list once a report is also saved under the name.
        let job = full.get(0).unwrap_or(&full);
        assert_eq!(job["total"]["output"], 45, "{full}");
        assert_eq!(job["fromSessionSummary"]["output"], 40);
        let brief: Value = serde_json::from_str(&home.ok(&["jobs", "s", "--agent"])).unwrap();
        assert_eq!(brief["jobs"][0]["fromSessionSummary"], 40);
    };
    check();
    home.ok(&["sessions", "--save", "saved"]);
    assert!(home
        .ok(&["jobs", "saved"])
        .contains("Includes 40 tokens from Claude's session summary"));
    let brief: Value = serde_json::from_str(&home.ok(&["jobs", "saved", "--agent"])).unwrap();
    assert_eq!(brief["jobs"][0]["fromSessionSummary"], 40);
    // The stop record keeps it when the logs are cleared.
    std::fs::remove_dir_all(home.0.join(".claude")).unwrap();
    check();
}

#[test]
fn old_records_are_noticed_and_recounted_only_on_request() {
    let home = Home::new("recount");
    home.reply("s.jsonl", "a", 5);
    std::fs::create_dir_all(home.data("")).unwrap();
    // As 0.1.11 saved it, with more than the folder rule now counts.
    let old = json!({"name": "old", "savedAt": "2026-01-02T00:00:00.000Z",
        "folder": home.project(), "since": "1970-01-01T00:00:00.000Z",
        "until": "2100-01-01T00:00:00.000Z", "sessions": 1, "accounting": 2,
        "summary": [{"tool": "Claude", "model": "m", "sessions": 1, "total": 15}],
        "total": {"input": 0, "output": 0, "cached": 0, "total": 15},
        "sessionIds": [{"tool": "Claude", "id": "s"}]});
    std::fs::write(home.data("jobs.jsonl"), format!("{old}\n")).unwrap();

    let before = home.files();
    for args in [&["jobs"][..], &["jobs", "old"]] {
        let text = home.ok(args);
        assert!(
            text.contains("1 record was counted with older rules"),
            "{text}"
        );
        assert!(text.contains("all time →"), "{text}");
    }
    for args in [&["jobs", "--agent"][..], &["jobs", "old", "--json"]] {
        let text = home.ok(args);
        assert!(text.contains("\"olderRules\""), "{text}");
        assert!(!text.contains("older rules"), "{text}");
    }
    let dry = home.ok(&["jobs", "--recount", "--dry-run"]);
    assert!(dry.contains("Would recount 1 record"), "{dry}");
    assert_eq!(home.files(), before);

    let done = home.ok(&["jobs", "--recount"]);
    assert!(done.contains("Recounted 1 record; 0 kept"), "{done}");
    assert!(done.contains("jobs.jsonl.bak-"), "{done}");
    assert_eq!(home.files().len(), before.len() + 1);
    let text = home.ok(&["jobs", "old"]);
    assert!(!text.contains("older rules"), "{text}");
}

#[test]
fn one_session_with_its_helpers() {
    let home = Home::new("children");
    home.reply("root.jsonl", "a", 5);
    home.reply("root/subagents/agent-kid.jsonl", "b", 7);
    let args = ["sessions", "--id", "root", "--include-children"];
    let text = home.ok(&args);
    assert!(text.contains("helper kid"), "{text}");
    let brief = home.ok(&[&args[..], &["--agent"]].concat());
    let brief: Value = serde_json::from_str(&brief).unwrap();
    assert_eq!(brief["breakdown"][0]["helpers"][0]["output"], 7);
    assert!(brief["breakdown"][0].get("id").is_none());
    assert!(!home.ok(&["sessions", "--id", "root"]).contains("helper"));
}

#[test]
fn reserve_rules_are_read_and_never_written() {
    let home = Home::new("reserves");
    let folder = match cfg!(windows) {
        true => home.0.join("appdata/ai-stat"),
        false => home.0.join(".config/ai-stat"),
    };
    let none = home.run(&["--agent"]);
    assert!(none.1.contains("\"reserves\":\"none\""), "{}", none.1);
    let before = home.files();
    assert_eq!(
        home.ok(&["reserves", "--agent"]).trim(),
        r#"{"schemaVersion":1,"reserves":"none"}"#
    );
    assert!(home.ok(&["reserves"]).starts_with("Reserves: none"));
    assert_eq!(home.files(), before, "no config folder is made");

    std::fs::create_dir_all(&folder).unwrap();
    let config = folder.join("config.toml");
    std::fs::write(&config, "[reserves.claude]\nweekly = 30\n").unwrap();
    let before = home.files();
    let rules: Value = serde_json::from_str(&home.ok(&["reserves", "--agent"])).unwrap();
    assert_eq!(rules["reserves"], "set");
    assert_eq!(
        rules["rules"],
        json!([{"tool": "Claude", "limit": "weekly", "reservePercent": 30}])
    );
    // No CLI is on the path, so the rule matches nothing.
    let (code, limits, _) = home.run(&["--agent"]);
    assert_eq!(code, 3);
    let limits: Value = serde_json::from_str(&limits).unwrap();
    assert_eq!(limits["reservesFingerprint"], rules["reservesFingerprint"]);
    assert_eq!(limits["warnings"][0]["code"], "reserve_unmatched");
    let text = limits["warnings"][0]["text"].as_str().unwrap();
    assert!(text.contains("[reserves.claude] weekly = 30"), "{text}");
    assert_eq!(home.files(), before);

    std::fs::write(&config, "[reserves.claude]\nweekly = most\n").unwrap();
    let (code, _, error) = home.run(&["reserves"]);
    assert_eq!(code, 1);
    assert!(error.contains("config.toml line 2: "), "{error}");
    let (code, brief, _) = home.run(&["reserves", "--agent"]);
    assert_eq!(code, 1);
    assert!(brief.contains("\"reserves\":\"error\""), "{brief}");
    let table = home.ok(&[]);
    assert!(table.contains("config.toml line 2: "), "{table}");
}

/// Put a stand-in CLI on the test's `PATH`.
#[cfg(unix)]
fn stand_in(home: &Home, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let program = home.0.join("bin").join(name);
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn login_hints_come_from_what_each_cli_says() {
    let home = Home::new("logins");
    stand_in(&home, "claude", "#!/bin/sh\necho '{\"loggedIn\":false}'\n");
    // Signed in as far as `login status` goes, but the query is refused.
    let codex = r#"#!/bin/sh
case "$*" in
  "login status") echo 'Logged in using ChatGPT' ;;
  *)
    read x
    echo '{"id":1,"result":{"ok":true}}'
    read x; read x; read x
    echo '{"id":2,"error":{"message":"GET failed: 401 Unauthorized"}}'
    echo '{"id":3,"result":{}}'
    ;;
esac
"#;
    stand_in(&home, "codex", codex);
    // With no login file `grok` is not run, and nothing is claimed about it.
    stand_in(
        &home,
        "grok",
        "#!/bin/sh\necho ran > \"$HOME/called-grok\"\n",
    );
    let out: Value = serde_json::from_str(&home.run(&["--agent", "grok"]).1).unwrap();
    assert!(out.get("hints").is_none(), "{out}");
    assert!(!home.0.join("called-grok").exists());

    // With one, `grok` is asked, and its answer is what earns the hint.
    std::fs::create_dir_all(home.0.join(".grok")).unwrap();
    std::fs::write(home.0.join(".grok/auth.json"), "stand-in").unwrap();
    let grok = "#!/bin/sh\necho 'Error: you are not signed in' >&2\nexit 1\n";
    stand_in(&home, "grok", grok);
    let out: Value = serde_json::from_str(&home.run(&["--agent"]).1).unwrap();
    assert_eq!(
        out["hints"],
        json!([
            {"tool": "Claude", "hint": "claude auth login (or /login inside Claude Code)"},
            {"tool": "Codex", "hint": "codex login"},
            {"tool": "Grok", "hint": "grok login"},
        ])
    );
    let table = home.ok(&["-v"]);
    assert!(
        table.contains("To sign in again to Codex: codex login"),
        "{table}"
    );
    assert!(
        table.contains("To sign in again to Grok: grok login"),
        "{table}"
    );

    // Another kind of failure is not taken for a login problem.
    let other = codex.replace("401 Unauthorized", "503 Unavailable");
    stand_in(&home, "codex", &other);
    let out: Value = serde_json::from_str(&home.run(&["--agent", "codex"]).1).unwrap();
    assert!(out.get("hints").is_none(), "{out}");
}

#[cfg(unix)]
#[test]
fn a_login_hint_is_for_the_account_that_was_asked() {
    let home = Home::new("hint-account");
    stand_in(&home, "codex", "#!/bin/sh\necho 'Not logged in'\n");
    for folder in [".codex", ".codex-work"] {
        std::fs::create_dir_all(home.0.join(folder)).unwrap();
    }
    std::fs::create_dir_all(home.0.join(".config/ai-stat")).unwrap();
    let list = |line: &str| {
        std::fs::write(home.0.join(".config/ai-stat/accounts.conf"), line).unwrap();
    };
    let hints = |env: &[(&str, PathBuf)]| {
        let out = home.run_with(&["--agent", "codex"], env).1;
        let value: Value = serde_json::from_str(&out).unwrap();
        value["hints"]
            .as_array()
            .unwrap_or_else(|| panic!("{out}"))
            .iter()
            .map(|h| h["hint"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    // The variable selects a second account, and the built-in one is listed.
    list("codex main ~/.codex\n");
    let work = [("CODEX_HOME", home.0.join(".codex-work"))];
    assert_eq!(
        hints(&work),
        [
            "CODEX_HOME=~/.codex-work codex login",
            "env -u CODEX_HOME OMARCHY_AGENT_CODEX_HOME= codex login",
        ]
    );

    // No variable: the built-in account, and a second one from the list.
    list("codex work ~/.codex-work\n");
    assert_eq!(
        hints(&[]),
        ["codex login", "CODEX_HOME=~/.codex-work codex login"]
    );

    // Omarchy's switcher selects the second account.
    if cfg!(target_os = "linux") {
        let registry = home.0.join(".local/state/omarchy/agents/accounts");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(registry.join("codex.json"), "{}").unwrap();
        let helper = "#!/bin/sh\necho \"$HOME/.codex-work\"\n";
        stand_in(&home, "omarchy-agent-account-home", helper);
        list("codex main ~/.codex\n");
        assert_eq!(
            hints(&[]),
            [
                "CODEX_HOME=~/.codex-work codex login",
                "env -u CODEX_HOME OMARCHY_AGENT_CODEX_HOME= codex login",
            ]
        );
    }
}

#[cfg(unix)]
#[test]
fn strict_fails_when_a_weekly_limit_is_lacking_however_the_plan_is_named() {
    let home = Home::new("weekly");
    let ask = |limits: &str, account: &str| {
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = login ]; then echo 'Logged in using ChatGPT'; exit 0; fi\n\
             read x\necho '{{\"id\":1,\"result\":{{\"a\":1}}}}'\nread x\nread x\nread x\n\
             echo '{{\"id\":2,\"result\":{limits}}}'\n\
             echo '{{\"id\":3,\"result\":{account}}}'\n"
        );
        stand_in(&home, "codex", &script);
        home.run(&["codex", "--strict"])
    };
    let hours = r#""primary":{"usedPercent":5,"windowDurationMins":300,"resetsAt":4000000000}"#;
    let week = r#""secondary":{"usedPercent":5,"windowDurationMins":10080,"resetsAt":4000000000}"#;
    let cases = [
        // The plan is named with the product before it.
        (
            format!(r#"{{"rateLimits":{{"planType":"ChatGPT plus",{hours}}}}}"#),
            "{}",
        ),
        // The account reply names no plan, so the one in the limits stands.
        (
            format!(r#"{{"planType":"plus","rateLimits":{{{hours}}}}}"#),
            r#"{"account":{}}"#,
        ),
    ];
    for (limits, account) in &cases {
        let (code, out, _) = ask(limits, account);
        assert_eq!(code, 4, "{limits}: {out}");
        let both = limits.replace(hours, &format!("{hours},{week}"));
        let (code, out, _) = ask(&both, account);
        assert_eq!(code, 0, "{both}: {out}");
    }
}

#[cfg(unix)]
#[test]
fn the_time_marker_follows_the_flags_over_the_settings_file() {
    let home = Home::new("marker");
    let reset = Timestamp::now().as_second() + 9000;
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = login ]; then echo 'Logged in using ChatGPT'; exit 0; fi\n\
         read x\necho '{{\"id\":1,\"result\":{{\"a\":1}}}}'\nread x\nread x\nread x\n\
         echo '{{\"id\":2,\"result\":{{\"rateLimits\":{{\"primary\":{{\"usedPercent\":30,\
         \"windowDurationMins\":300,\"resetsAt\":{reset}}}}}}}}}'\n\
         echo '{{\"id\":3,\"result\":{{}}}}'\n"
    );
    stand_in(&home, "codex", &script);
    // Half the window is left.
    let (marked, plain) = ("#####|##---", "#######---");
    let table = |args: &[&str]| home.ok(&[&["codex"], args].concat());
    assert!(table(&[]).contains(marked));
    assert!(table(&["--no-time-marker"]).contains(plain));

    std::fs::create_dir_all(home.0.join(".config/ai-stat")).unwrap();
    std::fs::write(
        home.0.join(".config/ai-stat/settings.conf"),
        "time-marker = off\n",
    )
    .unwrap();
    let off = table(&[]);
    assert!(off.contains(plain) && !off.contains('|'), "{off}");
    assert!(table(&["--time-marker"]).contains(marked));
}

/// Stand-in CLIs that leave a trace, a real-looking log and broken settings are
/// all in place: `--demo` must touch none of them.
#[test]
fn demo_shows_marked_sample_data_and_touches_nothing() {
    let home = Home::new("demo");
    home.reply("s.jsonl", "a", 5);
    for folder in ["appdata/ai-stat", ".config/ai-stat"] {
        let folder = home.0.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        for file in ["accounts.conf", "settings.conf", "config.toml"] {
            std::fs::write(folder.join(file), "not a setting\n").unwrap();
        }
    }
    std::fs::create_dir_all(home.data("")).unwrap();
    for file in ["jobs.jsonl", "job-log.jsonl", "prices.json"] {
        std::fs::write(home.data(file), "not json\n").unwrap();
    }
    #[cfg(unix)]
    for name in ["claude", "codex", "grok", "git"] {
        let script = format!("#!/bin/sh\necho ran > \"$HOME/called-{name}\"\n");
        stand_in(&home, name, &script);
    }
    let before = home.files();

    let text = |args: &[&str]| {
        let out = home.ok(&[&["--demo"], args].concat());
        assert!(out.contains("SAMPLE DATA"), "{args:?}: {out}");
        assert!(!out.contains("not a setting"), "{args:?}: {out}");
        out
    };
    assert!(text(&[]).contains("Usable"));
    // Piped, so the marker is the ASCII one.
    assert!(text(&[]).contains('|'));
    assert!(!text(&["--no-time-marker"]).contains('|'));
    text(&["-v"]);
    assert!(text(&["--oneline"]).starts_with("SAMPLE DATA · Left: Claude Pro"));
    assert!(text(&["--pace"]).contains("spare"));
    text(&["claude", "--strict"]);
    let listed = text(&["sessions", "--list", "--cost", "-v", "--by", "day"]);
    assert_eq!(listed.matches("SAMPLE DATA").count(), 1, "{listed}");
    assert!(text(&["sessions", "--worktrees"]).contains("Worktree"));
    assert!(text(&["sessions", "--id", "x", "--include-children"]).contains("helper"));
    assert!(text(&["jobs"]).contains("Payment retries"));
    assert!(text(&["jobs", "Payment retries", "-v"]).contains("5-hour limit"));
    text(&["jobs", "Search filters"]);
    text(&["jobs", "--compare", "Search filters", "Checkout rounding"]);
    text(&["reserves"]);
    text(&["prices"]);
    let help = text(&["--help"]);
    assert!(help.contains("~/.config/ai-stat/accounts.conf"), "{help}");
    assert!(!help.contains(home.0.to_string_lossy().as_ref()), "{help}");
    text(&["sessions", "--help"]);
    // A usage error still marks the usage text it prints.
    let (code, out, _) = home.run(&["--demo", "sessions", "-x"]);
    assert!(code == 2 && out.starts_with("SAMPLE DATA"), "{out}");
    assert!(!home.ok(&["--demo", "--version"]).contains("SAMPLE"));

    let marked = |args: &[&str]| {
        let out = home.ok(&[args, &["--demo"]].concat());
        let value: Value = serde_json::from_str(&out).unwrap();
        match &value {
            Value::Array(items) => {
                assert!(!items.is_empty() && items.iter().all(|i| i["sample"] == true))
            }
            object => assert_eq!(object["sample"], true, "{args:?}: {out}"),
        }
        value
    };
    for args in [
        &["--agent"][..],
        &["--json"],
        &["sessions", "--agent"],
        &["sessions", "--json", "--cost"],
        &["sessions", "--agent", "--cost"],
        &["jobs", "--agent"],
        &["jobs", "--json"],
        &["jobs", "--json", "--grouped"],
        &["jobs", "Payment retries", "--json"],
        &[
            "jobs",
            "--compare",
            "Search filters",
            "Checkout rounding",
            "--json",
        ],
        &["reserves", "--agent"],
        &["reserves", "--json"],
        &["prices", "--json"],
    ] {
        marked(args);
    }
    assert_eq!(marked(&["--agent"])["accounts"][2]["tool"], "Grok");
    let jobs = marked(&["jobs", "--agent"]);
    assert_eq!(jobs["jobs"].as_array().unwrap().len(), 3);
    assert!(jobs["groups"].as_array().unwrap().len() >= 3, "{jobs}");

    for args in [
        &["job", "start", "x"][..],
        &["job", "stop"],
        &["sessions", "--save", "x"],
        &["jobs", "--recount"],
        &["prices", "--refresh", "--yes"],
        &["migrate"],
        &["migrate", "--dry-run"],
    ] {
        let (code, out, error) = home.run(&[&["--demo"], args].concat());
        assert_eq!((code, out.as_str()), (2, ""), "{args:?}");
        assert!(error.contains("writes nothing"), "{error}");
    }
    assert_eq!(home.files(), before);
}

/// Files under the old name are used as they are until `migrate` copies them.
#[test]
fn old_files_are_read_until_migrate_copies_them() {
    let home = Home::new("migrate");
    home.reply("s.jsonl", "a", 5);
    let config = match cfg!(windows) {
        true => home.0.join("appdata"),
        false => home.0.join(".config"),
    };
    let old_config = config.join("ai-usage");
    let old_data = home.0.join(".local/share/ai-usage");
    std::fs::create_dir_all(&old_config).unwrap();
    std::fs::create_dir_all(&old_data).unwrap();
    std::fs::write(
        old_config.join("config.toml"),
        "[reserves.claude]\nweekly = 30\n",
    )
    .unwrap();
    let record = json!({"name": "earlier", "savedAt": "2026-01-02T00:00:00.000Z", "folder": "/x",
        "since": "2026-01-01T00:00:00.000Z", "until": "2026-01-02T00:00:00.000Z", "sessions": 1,
        "summary": [{"tool": "Claude", "model": "m", "sessions": 1, "input": 1, "total": 1}],
        "total": {"input": 1, "output": 0, "cached": 0, "total": 1},
        "sessionIds": [{"tool": "Claude", "id": "z"}]});
    std::fs::write(old_data.join("jobs.jsonl"), format!("{record}\n")).unwrap();
    let before = home.files();

    // Read, with the notice on standard error only.
    for args in [&["jobs", "--agent"][..], &["reserves", "--json"]] {
        let (code, out, error) = home.run(args);
        assert_eq!(code, 0, "{error}");
        serde_json::from_str::<Value>(&out).unwrap();
        assert!(!out.contains("migrate"), "{out}");
        assert!(error.contains("ai-stat migrate --dry-run"), "{error}");
    }
    assert!(home.ok(&["jobs"]).contains("earlier"));
    assert!(home.ok(&["reserves", "--agent"]).contains("\"set\""));
    for args in [&["--demo", "jobs"][..], &["--demo", "--help"], &["-V"]] {
        assert_eq!(home.run(args).2, "", "{args:?}");
    }

    // Nothing that writes may run yet.
    for args in [
        &["job", "start", "new"][..],
        &["job", "stop"],
        &["sessions", "--save", "new"],
        &["jobs", "--recount"],
        &["prices", "--refresh", "--yes"],
    ] {
        let (code, out, error) = home.run(args);
        assert_eq!((code, out.as_str()), (1, ""), "{args:?}: {error}");
        assert!(error.contains("has not been migrated"), "{error}");
    }

    let (code, out, error) = home.run(&["migrate", "--dry-run"]);
    assert_eq!((code, error.as_str()), (0, ""), "{out}");
    assert!(out.contains("Would copy 2 files."), "{out}");
    assert_eq!(home.files(), before);

    assert!(home.ok(&["migrate"]).contains("Copied 2 files."));
    let after = home.files();
    for (path, content) in &before {
        assert_eq!(after.get(path), Some(content), "{path:?}");
    }
    assert!(home.data("jobs.jsonl").is_file());
    assert!(config.join("ai-stat/config.toml").is_file());

    let (code, out, error) = home.run(&["jobs"]);
    assert_eq!((code, error.as_str()), (0, ""));
    assert!(out.contains("earlier"), "{out}");
    home.ok(&["job", "start", "new"]);
    assert!(home.data("job-log.jsonl").is_file());
    assert!(!old_data.join("job-log.jsonl").exists());
}

/// The limit readings come from a stand-in `claude`, which needs a shell.
#[cfg(unix)]
#[test]
fn limit_readings_are_stored_and_shown_only_on_request() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new("readings");
    let script = r#"#!/bin/sh
case "$*" in
  "auth status --json") echo '{"loggedIn":true}' ;;
  "auth status --text") echo 'Login method: Claude Pro account' ;;
  *)
    read x
    echo '{"type":"control_response","response":{"request_id":"init1","response":{}}}'
    read x
    echo '{"type":"control_response","response":{"request_id":"u1","subtype":"success","response":{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":12.5},"seven_day":{"utilization":40}}}}}'
    ;;
esac
"#;
    let program = home.0.join("bin/claude");
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

    let started = home.ok(&["job", "start", "r"]);
    assert!(!started.contains("12.5"), "{started}");
    home.ok(&["job", "stop"]);
    for args in [&["jobs", "r"][..], &["jobs", "r", "--agent"], &["jobs"]] {
        let text = home.ok(args);
        assert!(!text.contains("12.5"), "{text}");
    }
    let verbose = home.ok(&["jobs", "r", "-v"]);
    assert!(
        verbose.contains("Claude 5-hour limit: used 12.5%"),
        "{verbose}"
    );
    assert!(
        verbose.contains("Claude weekly limit: used 40%"),
        "{verbose}"
    );
    let full: Value = serde_json::from_str(&home.ok(&["jobs", "r", "--json"])).unwrap();
    for when in ["startLimits", "stopLimits"] {
        assert_eq!(full["stretches"][0][when][0]["usedPercent"], 12.5, "{full}");
    }
}
