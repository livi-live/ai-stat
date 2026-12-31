//! ai-stat: on-demand checker of AI plan limits (Claude Code, Codex, Grok) and
//! an after-the-fact report of the tokens agent sessions used.
//!
//! Safety rules: never send a prompt to a CLI, never start or resume a session,
//! never read or print credentials, never prompt the user, nothing runs in the
//! background.
//!
//! Start reading at `main`, then `limits/` or `sessions/`.

mod accounts;
mod agent;
mod cli;
mod demo;
mod files;
mod json;
mod limits;
mod logs;
mod migrate;
mod paths;
mod prices;
mod process;
mod reserves;
mod sessions;
mod settings;
mod time;
mod util;

use std::process::ExitCode;

fn main() -> ExitCode {
    // `args_os` cannot panic on arguments that are not valid Unicode.
    let mut args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Goes with any command, so it is taken out before the rest is read.
    let given = args.len();
    args.retain(|a| a != "--demo");
    let sample = args.len() < given;

    process::prepare_console();

    let parsed = cli::parse(&args);
    // `--demo` comes first, as it must not look at this computer's folders.
    if sample {
        if let Some(code) = parsed.as_ref().ok().and_then(demo::run) {
            return ExitCode::from(code);
        }
    } else if let Some(code) = parsed.as_ref().ok().and_then(migrate::before) {
        return ExitCode::from(code);
    }
    let code = match parsed {
        Ok(cli::Command::Help) => {
            let file = paths::tilde(&paths::accounts_file().to_string_lossy());
            let settings = paths::tilde(&paths::settings_file().to_string_lossy());
            let config = paths::tilde(&paths::config_file().to_string_lossy());
            util::say(&cli::help(&file, &settings, &config));
            0
        }
        Ok(cli::Command::Version) => {
            util::say(concat!("ai-stat ", env!("CARGO_PKG_VERSION")));
            0
        }
        Ok(cli::Command::SessionsUsage) => {
            util::say(cli::SESSIONS_USAGE);
            0
        }
        Ok(cli::Command::Migrate { dry_run }) => migrate::run(dry_run),
        Ok(cli::Command::Prices(args)) => prices::run(&args),
        Ok(cli::Command::Reserves(args)) => reserves::run(&args),
        Ok(cli::Command::Limits(args)) => limits::run(&args),
        Ok(cli::Command::Sessions(args)) => sessions::run(&args),
        Ok(cli::Command::Jobs(args)) => sessions::jobs(&args),
        Ok(cli::Command::Job(action)) => sessions::job(&action),
        Err(e) => {
            eprintln!("{}", e.message);
            if e.show_sessions_usage {
                if sample {
                    util::print_as_sample();
                }
                util::say(cli::SESSIONS_USAGE);
            }
            2
        }
    };
    ExitCode::from(code)
}
