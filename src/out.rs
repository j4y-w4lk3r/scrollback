//! Colours for plain terminal output (none when the output goes to a file or a pipe).
use crossterm::style::{Color, Stylize};
use std::io::IsTerminal;

fn tty() -> bool {
    std::io::stdout().is_terminal()
}

pub fn paint(s: &str, color: Color, bold: bool) -> String {
    if !tty() {
        return s.to_string();
    }
    let x = s.with(color);
    if bold {
        x.bold().to_string()
    } else {
        x.to_string()
    }
}

pub fn dim(s: &str) -> String {
    if tty() {
        s.dim().to_string()
    } else {
        s.to_string()
    }
}

pub fn ok(s: &str) -> String {
    paint(s, Color::Green, false)
}

pub fn warn(s: &str) -> String {
    paint(s, Color::Yellow, false)
}

pub fn bad(s: &str) -> String {
    paint(s, Color::Red, false)
}
