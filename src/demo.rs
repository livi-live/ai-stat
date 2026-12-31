//! `--demo`: every command with made-up data, for trying the tool and for
//! screenshots. No vendor is asked, no log or settings file is read, and
//! nothing is written. What is printed goes through the same code as real data
//! and is marked as sample data by `util::say`.

use crate::cli::{self, Command};
use crate::{limits, prices, reserves, sessions, util};

/// The reserve rules the sample data is shown with.
const RULES: &str = "[reserves.claude]\nweekly = 30\n[reserves.grok]\nweekly = 10\n";

/// The settings files as help names them here: not this computer's paths.
const FILES: [&str; 3] = [
    "~/.config/ai-stat/accounts.conf",
    "~/.config/ai-stat/settings.conf",
    "~/.config/ai-stat/config.toml",
];

/// Run a command on sample data. `None` for `--version`, which shows nothing
/// that could be taken for usage and so is left unmarked.
pub fn run(command: &Command) -> Option<u8> {
    let writes = |what: &str| {
        eprintln!("--demo writes nothing, so {what} is not available with it.");
        2
    };
    if matches!(command, Command::Version) {
        return None;
    }
    util::print_as_sample();
    prices::use_built_in();
    Some(match command {
        Command::Limits(args) => limits::demo(args, &reserves::parse(RULES)),
        Command::Reserves(args) => {
            reserves::show(args, &reserves::parse(RULES), "config.toml (sample)")
        }
        Command::Sessions(args) if args.save.is_some() => writes("--save"),
        Command::Sessions(args) => sessions::demo(args),
        Command::Jobs(args) if args.recount => writes("jobs --recount"),
        Command::Jobs(args) => sessions::demo_jobs(args),
        Command::Job(_) => writes("job start and job stop"),
        // Refused with --dry-run too, which would read your folders.
        Command::Migrate { .. } => writes("migrate"),
        Command::Prices(args) if args.refresh => writes("prices --refresh"),
        Command::Prices(args) => prices::run(args),
        Command::Help => {
            let [accounts, settings, config] = FILES;
            util::say(&cli::help(accounts, settings, config));
            0
        }
        Command::SessionsUsage => {
            util::say(cli::SESSIONS_USAGE);
            0
        }
        Command::Version => return None,
    })
}
