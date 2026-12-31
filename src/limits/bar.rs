//! The bar at the end of a 5-hour or weekly row, showing what is left.

use crate::util::js_round;
use std::io::IsTerminal;

const CELLS: usize = 10;
pub const WIDTH: usize = CELLS;
/// Below this many columns there is no room for bars.
const NARROW: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Glyphs {
    Dots,
    Ascii,
}

/// The bar for `left` percent, or nothing when that is not known. A bar is only
/// empty at nothing left and only full at everything left.
pub fn draw(glyphs: Glyphs, left: Option<f64>) -> String {
    let Some(left) = left else {
        return String::new();
    };
    // Not rounded first: only exactly 0 is empty and only exactly 100 is full.
    let left = left.clamp(0.0, 100.0);
    let filled = match js_round(left / 10.0) as usize {
        0 if left > 0.0 => 1,
        CELLS if left < 100.0 => CELLS - 1,
        filled => filled,
    };
    let (full, empty) = match glyphs {
        Glyphs::Dots => ("●", "○"),
        Glyphs::Ascii => ("#", "-"),
    };
    format!("{}{}", full.repeat(filled), empty.repeat(CELLS - filled))
}

/// `bar` with a line put between two cells, or at either end, where `share` of
/// the window is still left (0 to 1), to the nearest cell boundary. Filled cells
/// after the line are spare.
pub fn mark(glyphs: Glyphs, bar: &str, share: f64) -> String {
    let line = match glyphs {
        Glyphs::Dots => '│',
        Glyphs::Ascii => '|',
    };
    let before = js_round(share.clamp(0.0, 1.0) * CELLS as f64) as usize;
    let mut marked: Vec<char> = bar.chars().collect();
    marked.insert(before.min(marked.len()), line);
    marked.into_iter().collect()
}

/// What the terminal can show. `env` reads a variable; `unix` says whether the
/// locale variables apply.
fn glyphs_for(env: impl Fn(&str) -> Option<String>, unix: bool) -> Glyphs {
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    if set("TERM").is_some_and(|t| t == "dumb") {
        return Glyphs::Ascii;
    }
    if !unix {
        return Glyphs::Dots;
    }
    // The first of these that is set decides.
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"].into_iter().find_map(set);
    let locale = locale.unwrap_or_default().to_ascii_lowercase();
    if locale.contains("utf-8") || locale.contains("utf8") {
        Glyphs::Dots
    } else {
        Glyphs::Ascii
    }
}

fn var(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// Piped output gets ASCII.
pub fn glyphs() -> Glyphs {
    if !std::io::stdout().is_terminal() {
        return Glyphs::Ascii;
    }
    glyphs_for(var, cfg!(unix))
}

#[cfg(unix)]
fn terminal_width() -> Option<usize> {
    let mut size: libc::winsize = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ only writes one `winsize` to the pointer given.
    let failed = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } != 0;
    (!failed && size.ws_col > 0).then_some(usize::from(size.ws_col))
}

#[cfg(not(unix))]
fn terminal_width() -> Option<usize> {
    None
}

/// The width of the output, if known: `COLUMNS`, else the terminal's.
pub fn columns() -> Option<usize> {
    var("COLUMNS")
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n| n > 0)
        .or_else(terminal_width)
}

/// Whether a table whose longest row is `row` characters with bars should have
/// them on an output `columns` wide.
pub fn fits(columns: Option<usize>, row: usize) -> bool {
    columns.is_none_or(|c| c >= NARROW && c >= row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bar_shows_what_is_left() {
        let ascii = |left| draw(Glyphs::Ascii, Some(left));
        assert_eq!(draw(Glyphs::Dots, Some(72.0)), "●●●●●●●○○○");
        assert_eq!(ascii(0.0), "----------");
        assert_eq!(ascii(1.0), "#---------");
        assert_eq!(ascii(97.0), "#########-");
        assert_eq!(ascii(100.0), "##########");
        assert_eq!(draw(Glyphs::Dots, None), "");
        assert_eq!(draw(Glyphs::Dots, Some(50.0)).chars().count(), WIDTH);
    }

    #[test]
    fn only_exactly_nothing_or_everything_left_is_empty_or_full() {
        let ascii = |left| draw(Glyphs::Ascii, Some(left));
        assert_eq!(ascii(0.4), "#---------");
        assert_eq!(ascii(99.6), "#########-");
        assert_eq!(ascii(-0.4), "----------");
        assert_eq!(ascii(100.4), "##########");
    }

    #[test]
    fn the_marker_goes_in_the_nearest_of_the_eleven_gaps() {
        let marked = |left, share| {
            let bar = draw(Glyphs::Dots, Some(left));
            mark(Glyphs::Dots, &bar, share)
        };
        assert_eq!(marked(69.0, 0.59), "●●●●●●│●○○○");
        assert_eq!(marked(54.0, 0.125), "●│●●●●○○○○○");
        // Before the first cell and after the last one.
        assert_eq!(marked(54.0, 0.0), "│●●●●●○○○○○");
        assert_eq!(marked(54.0, 0.049), "│●●●●●○○○○○");
        assert_eq!(marked(54.0, 0.05), "●│●●●●○○○○○");
        assert_eq!(marked(54.0, 0.949), "●●●●●○○○○│○");
        assert_eq!(marked(54.0, 0.95), "●●●●●○○○○○│");
        assert_eq!(marked(54.0, 1.0), "●●●●●○○○○○│");
        let ascii = draw(Glyphs::Ascii, Some(69.0));
        assert_eq!(mark(Glyphs::Ascii, &ascii, 0.59), "######|#---");
    }

    #[test]
    fn ascii_unless_the_locale_is_utf_8() {
        let with = |vars: &[(&str, &str)], unix| {
            let env = |name: &str| {
                let found = vars.iter().find(|(n, _)| *n == name);
                found.map(|(_, v)| v.to_string())
            };
            glyphs_for(env, unix)
        };
        assert_eq!(with(&[("LANG", "en_US.UTF-8")], true), Glyphs::Dots);
        assert_eq!(with(&[("LC_CTYPE", "C.utf8")], true), Glyphs::Dots);
        assert_eq!(with(&[], true), Glyphs::Ascii);
        let overridden = [("LC_ALL", "C"), ("LANG", "en_US.UTF-8")];
        assert_eq!(with(&overridden, true), Glyphs::Ascii);
        let empty = [("LC_ALL", ""), ("LANG", "en_US.UTF-8")];
        assert_eq!(with(&empty, true), Glyphs::Dots);
        let dumb = [("TERM", "dumb"), ("LANG", "en_US.UTF-8")];
        assert_eq!(with(&dumb, true), Glyphs::Ascii);
        assert_eq!(with(&[], false), Glyphs::Dots);
    }

    #[test]
    fn a_narrow_output_has_no_bars() {
        assert!(fits(None, 80));
        assert!(fits(Some(60), 0) && fits(Some(80), 80));
        assert!(!fits(Some(59), 0) && !fits(Some(70), 71));
    }
}
