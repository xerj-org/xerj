//! `XERJ_TRACE_STAGES=1`: the wall time of each stage of a plain-string
//! `xerj_search` (and of `xerj search` / `xerj prefetch` around it), one
//! line per stage on stderr:
//!
//! ```text
//! xerj-trace     +9 ms    371 ms  http  POST /ax-*/_search q=bool took=366 bytes=51234
//! ```
//!
//! `+N` is when the stage started, counted from the first traced event of
//! the process (the CLI's argument parsing), and the second number is how
//! long it took. Legs that run beside each other overlap on that clock, so
//! the critical path is read from the start and end times, not by adding
//! durations. HTTP stages carry the node's own `took` when the answer has
//! one, so client wait and engine time can be told apart.
//!
//! Off (the default) a span costs one atomic load and prints nothing; the
//! reply is the same either way.

use std::fmt::Display;
use std::sync::OnceLock;
use std::time::Instant;

static ORIGIN: OnceLock<Instant> = OnceLock::new();
static ON: OnceLock<bool> = OnceLock::new();

/// Is stage tracing on (`XERJ_TRACE_STAGES` set, not `0`)?
pub(crate) fn on() -> bool {
    *ON.get_or_init(|| {
        std::env::var("XERJ_TRACE_STAGES")
            .ok()
            .is_some_and(|v| !v.trim().is_empty() && v.trim() != "0")
    })
}

/// The process clock's zero: the first call fixes it.
pub(crate) fn origin() -> Instant {
    *ORIGIN.get_or_init(Instant::now)
}

/// One timed stage; printed when dropped (or [`Span::end`]ed).
pub(crate) struct Span {
    name: &'static str,
    at: Instant,
    note: String,
    done: bool,
}

impl Span {
    /// Add `key=value` (or free text) to the stage's line.
    pub(crate) fn note(&mut self, text: impl Display) {
        if on() {
            if !self.note.is_empty() {
                self.note.push(' ');
            }
            self.note.push_str(&text.to_string());
        }
    }

    /// Print the stage now.
    pub(crate) fn end(mut self) {
        self.emit();
    }

    fn emit(&mut self) {
        if self.done || !on() {
            return;
        }
        self.done = true;
        let start = self.at.saturating_duration_since(origin()).as_millis();
        let took = self.at.elapsed().as_millis();
        eprintln!(
            "xerj-trace {:>+7} ms {:>6} ms  {}  {}",
            start as i64, took, self.name, self.note
        );
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.emit();
    }
}

/// Start a stage named `name`.
pub(crate) fn span(name: &'static str) -> Span {
    if on() {
        origin();
    }
    Span {
        name,
        at: Instant::now(),
        note: String::new(),
        done: false,
    }
}

/// The node's `took` (ms) in a JSON answer, for a stage note.
pub(crate) fn took_of(text: &str) -> String {
    if !on() {
        return String::new();
    }
    took_in(text)
        .map(|n| format!("took={n}"))
        .unwrap_or_default()
}

/// The digits after the first `"took":` in the first 256 bytes of `text`
/// (a search answer puts it first; no full parse). The cut backs off to a
/// character boundary: a non-ASCII title in those bytes must not panic.
fn took_in(text: &str) -> Option<String> {
    let mut end = text.len().min(256);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = &text[..end];
    let i = head.find("\"took\":")?;
    Some(
        head[i + 7..]
            .chars()
            .skip_while(|c| c.is_whitespace())
            .take_while(|c| c.is_ascii_digit())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn took_is_read_from_a_head_cut_on_a_char_boundary() {
        // Byte 256 falls inside a two-byte character.
        let text = format!("{{\"took\": 12,\"x\":\"{}\"}}", "é".repeat(200));
        assert!(!text.is_char_boundary(256));
        assert_eq!(took_in(&text).as_deref(), Some("12"));
        assert_eq!(took_in("{\"hits\":{}}"), None);
    }
}
