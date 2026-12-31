//! Display preferences in `settings.conf`, beside `accounts.conf`.
//!
//! One `name = value` per line; `#` starts a comment. There are three settings:
//! `reset-format = hours` (the default) or `human`, `bars = on` (the default) or
//! `off`, and `time-marker = on` (the default) or `off`.

use crate::paths;

#[derive(Debug, Default, PartialEq)]
pub struct Settings {
    /// Show resets as `6d 21h` or `12m`.
    pub human_resets: bool,
    /// `bars = off`: no progress bars in the table.
    pub no_bars: bool,
    /// `time-marker = off`: bars without the line for the time left.
    pub no_time_marker: bool,
}

/// A bad line is reported and skipped.
pub fn parse(text: &str, errors: &mut Vec<String>) -> Settings {
    let mut settings = Settings::default();
    // Windows editors may start the file with a byte order mark.
    for (number, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let pair = line.split_once('=').map(|(k, v)| (k.trim(), v.trim()));
        match pair {
            Some(("reset-format", "human")) => settings.human_resets = true,
            Some(("reset-format", "hours")) => settings.human_resets = false,
            Some(("bars", "on")) => settings.no_bars = false,
            Some(("bars", "off")) => settings.no_bars = true,
            Some(("time-marker", "on")) => settings.no_time_marker = false,
            Some(("time-marker", "off")) => settings.no_time_marker = true,
            _ => errors.push(format!(
                "settings.conf line {}: expected reset-format = hours or human, bars = on or off, \
                 or time-marker = on or off",
                number + 1
            )),
        }
    }
    settings
}

/// A missing file means the defaults.
pub fn load(errors: &mut Vec<String>) -> Settings {
    match std::fs::read_to_string(paths::settings_file()) {
        Ok(text) => parse(&text, errors),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                errors.push(format!("could not read settings.conf: {e}"));
            }
            Settings::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_reset_format() {
        let mut errors = Vec::new();
        assert!(!parse("", &mut errors).human_resets);
        let text = "\u{feff}# mine\nreset-format = human # days\n";
        assert!(parse(text, &mut errors).human_resets);
        assert!(!parse("reset-format=hours", &mut errors).human_resets);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!parse("reset-format = weeks\nnonsense", &mut errors).human_resets);
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn reads_whether_to_draw_bars() {
        let mut errors = Vec::new();
        assert!(!parse("", &mut errors).no_bars, "on by default");
        assert!(parse("bars = off # plain", &mut errors).no_bars);
        assert!(!parse("bars=off\nbars=on", &mut errors).no_bars);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!parse("bars = no", &mut errors).no_bars);
        assert_eq!(
            errors,
            [
                "settings.conf line 1: expected reset-format = hours or human, bars = on or off, \
              or time-marker = on or off"
            ]
        );
    }

    #[test]
    fn reads_whether_to_mark_the_time_left() {
        let mut errors = Vec::new();
        assert!(!parse("", &mut errors).no_time_marker, "on by default");
        let off = parse("time-marker = off # plain", &mut errors);
        assert!(off.no_time_marker && !off.no_bars);
        assert!(!parse("time-marker=off\ntime-marker=on", &mut errors).no_time_marker);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!parse("time-marker = no", &mut errors).no_time_marker);
        assert_eq!(errors.len(), 1);
    }
}
