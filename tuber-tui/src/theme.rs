//! Whether the terminal is light or dark, which decides the band behind the
//! selected row, and keeping that answer current as the theme changes.
//!
//! The terminal itself is the authority, but it can only be asked once, before
//! the event loop starts. The answer comes back on the terminal's input, and
//! once crossterm is reading that input it would take the reply for keypresses:
//! `ESC ] 11 ; rgb:...` arrives as Alt-`]` followed by the letters of the
//! colour. The terminal's own change notification (DEC mode 2031) is worse:
//! crossterm has no parser for `ESC [ ? 997 ; 1 n` and keeps buffering it,
//! swallowing every keypress after it.
//!
//! So for live changes it watches the system appearance instead. A terminal
//! that has a `light:`/`dark:` theme pair follows that, so tracking the OS
//! tracks the terminal. This is done only when the terminal's own answer agrees
//! with the OS at startup. A dark terminal on a light desktop has a fixed theme
//! of its own, and following the OS would put a pale band on it.

use std::time::Duration;
use terminal_colorsaurus::{QueryOptions, ThemeMode};

/// How often the system appearance is checked. macOS switches at sunset, not
/// mid-keystroke, so this only has to be quick enough that a switch is not
/// noticed before tuber-tui catches up.
pub const APPEARANCE_POLL: Duration = Duration::from_secs(2);

/// The terminal's background, as far as the band behind the selected row is
/// concerned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Background {
    /// Also what is assumed when nothing answers: the band is built so that it
    /// can be read on a light terminal too, just not as well.
    #[default]
    Dark,
    Light,
}

/// The terminal's own answer, or `None` when it does not give one.
///
/// Call this before crossterm starts reading input; see the module docs. It
/// waits a second at most, and terminals that do not support the query are
/// usually detected long before that.
pub fn ask_terminal() -> Option<Background> {
    match terminal_colorsaurus::theme_mode(QueryOptions::default()) {
        Ok(ThemeMode::Dark) => Some(Background::Dark),
        Ok(ThemeMode::Light) => Some(Background::Light),
        Err(_) => None,
    }
}

/// The system appearance, or `None` where there is none to read.
///
/// macOS only, through `defaults`. A fresh process always reads the current
/// value, whereas a long-running process asking the preferences API in-process
/// can be handed a cached one.
pub async fn os_appearance() -> Option<Background> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = tokio::process::Command::new("defaults")
        .args(["read", "-g", "AppleInterfaceStyle"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    Some(appearance_from(out.status.success(), &out.stdout))
}

/// What `defaults read -g AppleInterfaceStyle` means. The key is set only while
/// the appearance is dark. In light mode it is absent, which `defaults` reports
/// as a failure rather than as an empty value.
fn appearance_from(success: bool, stdout: &[u8]) -> Background {
    match success && stdout.trim_ascii() == b"Dark" {
        true => Background::Dark,
        false => Background::Light,
    }
}

/// The background to start with, and whether to follow the OS from here on.
///
/// The terminal's answer wins when there is one. The OS is followed when it
/// agrees with the terminal, which says the terminal tracks it. It is also
/// followed when the terminal did not answer, since then the OS is the best
/// guess there is.
pub fn starting_point(terminal: Option<Background>, os: Option<Background>) -> (Background, bool) {
    let follow_os = match (terminal, os) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(terminal), Some(os)) => terminal == os,
    };
    (terminal.or(os).unwrap_or_default(), follow_os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Background::{Dark, Light};

    #[test]
    fn the_key_is_only_there_in_dark_mode() {
        assert_eq!(appearance_from(true, b"Dark\n"), Dark);
        // Light mode: the key does not exist and `defaults` exits 1.
        assert_eq!(appearance_from(false, b""), Light);
    }

    #[test]
    fn the_terminal_wins_and_the_os_is_followed_only_when_they_agree() {
        // A theme pair that follows the OS: both say the same, so follow.
        assert_eq!(starting_point(Some(Light), Some(Light)), (Light, true));
        assert_eq!(starting_point(Some(Dark), Some(Dark)), (Dark, true));
        // A terminal with a fixed theme of its own: believe it, and never
        // follow the OS onto a band that does not suit it.
        assert_eq!(starting_point(Some(Dark), Some(Light)), (Dark, false));
        assert_eq!(starting_point(Some(Light), Some(Dark)), (Light, false));
        // No answer from the terminal: the OS is the only guide.
        assert_eq!(starting_point(None, Some(Light)), (Light, true));
        // Off macOS: what the terminal said, and nothing to follow.
        assert_eq!(starting_point(Some(Light), None), (Light, false));
        assert_eq!(starting_point(None, None), (Dark, false));
    }
}
