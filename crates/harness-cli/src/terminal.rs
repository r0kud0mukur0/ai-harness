//! Styling is optional; redirected output and NO_COLOR always stay plain.

use std::{fmt, io::IsTerminal, sync::atomic::{AtomicU8, Ordering}};

/// `--color`: 0 auto (terminals only, NO_COLOR respected), 1 always, 2 never.
static MODE: AtomicU8 = AtomicU8::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorWhen {
    Auto,
    Always,
    Never,
}

pub fn set_color(when: ColorWhen) {
    MODE.store(match when { ColorWhen::Auto => 0, ColorWhen::Always => 1, ColorWhen::Never => 2 }, Ordering::Relaxed);
}

/// Whether styling is on for this process.
pub fn color_on() -> bool {
    match MODE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => color_enabled(
            std::io::stdout().is_terminal(),
            std::io::stderr().is_terminal(),
            std::env::var_os("NO_COLOR").is_some(),
            std::env::var("TERM").is_ok_and(|term| term == "dumb"),
        ),
    }
}

pub struct Style(&'static str);

pub const DIM: Style = Style("\x1b[2m");
pub const BOLD: Style = Style("\x1b[1m");
pub const YELLOW: Style = Style("\x1b[33m");
pub const GREEN: Style = Style("\x1b[32m");
pub const RED: Style = Style("\x1b[31m");
pub const CYAN: Style = Style("\x1b[36m");
pub const RESET: Style = Style("\x1b[0m");

fn color_enabled(stdout_tty: bool, stderr_tty: bool, no_color: bool, dumb_terminal: bool) -> bool {
    stdout_tty && stderr_tty && !no_color && !dumb_terminal
}

impl fmt::Display for Style {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if color_on() {
            f.write_str(self.0)
        } else {
            Ok(())
        }
    }
}

/// End an assistant line on its own stream, leaving status output on stderr.
pub fn finish_reply(output: &mut impl std::io::Write, mid_line: &mut bool) {
    if *mid_line {
        let _ = writeln!(output);
        *mid_line = false;
    }
}

/// Tool/model strings are data, never terminal escape instructions.
pub fn visible(text: &str) -> String {
    text.chars().flat_map(|c| {
        if c.is_control() && c != '\n' && c != '\t' { format!("\\u{{{:04x}}}", c as u32).chars().collect::<Vec<_>>() }
        else { vec![c] }
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_requires_both_terminals_and_no_opt_out() {
        assert!(color_enabled(true, true, false, false));
        for (stdout, stderr) in [(false, false), (false, true), (true, false)] {
            assert!(!color_enabled(stdout, stderr, false, false));
        }
        assert!(!color_enabled(true, true, true, false));
        assert!(!color_enabled(true, true, false, true));
    }

    #[test]
    fn completed_replies_keep_unicode_and_long_lines_without_duplicate_newlines() {
        let reply = format!("مرحباً {}", "code_without_wrapping".repeat(20));
        let mut output = reply.as_bytes().to_vec();
        let mut mid_line = true;
        finish_reply(&mut output, &mut mid_line);
        finish_reply(&mut output, &mut mid_line);
        assert_eq!(String::from_utf8(output).unwrap(), format!("{reply}\n"));
        assert!(!mid_line);
    }
}
