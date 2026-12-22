//! The one log of the main process. Each line goes to stderr, escaped and capped.
//!
//! Helper log lines are hostile input (boundary B1). `HelperLog` caps the count of lines for each helper,
//! and `escape` caps the length of each line and escapes control characters.

use std::io::Write;

/// The maximum length of one escaped line in bytes, the cut marker included.
pub const LINE_MAX: usize = 1024;
/// The maximum length of an escaped helper name in bytes.
pub const SOURCE_MAX: usize = 64;
/// The maximum count of lines that one helper process can log.
pub const HELPER_LINES_MAX: u32 = 1000;
/// Ends a line that `escape` cut.
pub const CUT_MARK: &str = "[cut]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

/// Writes one line to stderr. `module` is a fixed name from the code. `text` gets `escape`.
pub fn log(level: Level, module: &str, text: &str) {
    write_line(level, module, &escape(text.as_bytes(), LINE_MAX));
}

fn write_line(level: Level, module: &str, escaped: &str) {
    let line = format!("{level:?} {module}: {escaped}\n");
    if cfg!(test) {
        // The test harness captures only the print macros.
        eprint!("{line}");
    } else {
        // A log write that fails has no other place to report to. `eprint!` panics on a failed write.
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }
}

/// Makes one safe line from untrusted bytes. The result has no control character, no bidirectional
/// format character and no invalid UTF-8, and is at most `max` bytes long. A cut line ends with
/// `CUT_MARK` and never splits an escape.
pub fn escape(raw: &[u8], max: usize) -> String {
    let mut out = String::new();
    // The end of the longest prefix of whole pieces that leaves room for the cut mark.
    let mut fits_mark = 0;
    let pieces = raw.utf8_chunks().flat_map(|chunk| {
        let valid = chunk.valid().chars().map(|c| {
            if vernicia_proto::is_format_char(c) {
                c.escape_unicode().to_string()
            } else if c == '\\' {
                "\\\\".to_owned()
            } else {
                c.to_string()
            }
        });
        let invalid = chunk.invalid().iter().map(|b| format!("\\x{b:02x}"));
        valid.chain(invalid)
    });
    for piece in pieces {
        if out.len() + CUT_MARK.len() <= max {
            fits_mark = out.len();
        }
        if out.len() + piece.len() > max {
            out.truncate(fits_mark);
            if out.len() + CUT_MARK.len() <= max {
                out.push_str(CUT_MARK);
            }
            return out;
        }
        out.push_str(&piece);
    }
    out
}

/// Accepts the log lines of one helper process.
#[derive(Debug)]
pub struct HelperLog {
    source: String,
    lines: u32,
}

impl HelperLog {
    /// `source` names the helper in each line, for example `helper-3`. It gets `escape` with
    /// `SOURCE_MAX`.
    pub fn new(source: &str) -> Self {
        Self {
            source: escape(source.as_bytes(), SOURCE_MAX),
            lines: 0,
        }
    }

    /// Logs one raw line of the helper. Returns the text that went to the log, or `None` when the line
    /// count is above `HELPER_LINES_MAX`.
    pub fn accept(&mut self, raw: &[u8]) -> Option<String> {
        if self.lines >= HELPER_LINES_MAX {
            if self.lines == HELPER_LINES_MAX {
                self.lines += 1;
                let text = format!(
                    "{}: line limit reached, the next lines are dropped",
                    self.source
                );
                write_line(Level::Warn, "helper", &text);
            }
            return None;
        }
        self.lines += 1;
        let text = format!("{}: {}", self.source, escape(raw, LINE_MAX));
        write_line(Level::Info, "helper", &text);
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(escape(b"decode ok 12 ms", LINE_MAX), "decode ok 12 ms");
    }

    #[test]
    fn control_characters_are_escaped() {
        let out = escape(b"a\nb\rc\x1b[31md\x7f\0", LINE_MAX);
        assert_eq!(out, "a\\u{a}b\\u{d}c\\u{1b}[31md\\u{7f}\\u{0}");
        assert!(!out.chars().any(char::is_control));
    }

    #[test]
    fn c1_and_bidi_characters_are_escaped() {
        let out = escape("x\u{85}y\u{202e}z\u{2066}".as_bytes(), LINE_MAX);
        assert_eq!(out, "x\\u{85}y\\u{202e}z\\u{2066}");
    }

    #[test]
    fn format_and_separator_characters_are_escaped() {
        let chars = [
            '\u{ad}',
            '\u{61c}',
            '\u{180e}',
            '\u{200b}',
            '\u{200f}',
            '\u{2028}',
            '\u{2029}',
            '\u{202e}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{206f}',
            '\u{feff}',
            '\u{fff9}',
            '\u{fffb}',
            '\u{e0000}',
            '\u{e0041}',
            '\u{e007f}',
        ];
        for c in chars {
            let out = escape(format!("a{c}b").as_bytes(), LINE_MAX);
            assert_eq!(out, format!("a{}b", c.escape_unicode()), "{:x}", c as u32);
        }
    }

    #[test]
    fn printable_neighbours_are_not_escaped() {
        let text = "\u{ac}\u{ae}\u{2027}\u{2030}\u{fffc}\u{e0080}台灣";
        assert_eq!(escape(text.as_bytes(), LINE_MAX), text);
    }

    #[test]
    fn helper_source_is_escaped_and_capped() {
        let source = format!("h\n{}", "s".repeat(200));
        let mut h = HelperLog::new(&source);
        let out = h.accept(b"x").expect("line");
        let (name, rest) = out.split_once(": ").expect("separator");
        assert!(name.starts_with("h\\u{a}s"), "{name}");
        assert!(name.len() <= SOURCE_MAX, "{}", name.len());
        assert_eq!(rest, "x");
    }

    #[test]
    fn backslash_is_escaped() {
        assert_eq!(escape(b"a\\u{a}", LINE_MAX), "a\\\\u{a}");
    }

    #[test]
    fn invalid_utf8_is_escaped_as_bytes() {
        assert_eq!(escape(b"a\xff\xfeb", LINE_MAX), "a\\xff\\xfeb");
    }

    #[test]
    fn long_line_is_cut_to_the_cap() {
        let raw = vec![b'a'; 10_000];
        let out = escape(&raw, 100);
        assert_eq!(out.len(), 100);
        assert!(out.ends_with(CUT_MARK));
    }

    #[test]
    fn line_at_the_cap_is_not_cut() {
        let raw = vec![b'a'; 100];
        assert_eq!(escape(&raw, 100), "a".repeat(100));
    }

    #[test]
    fn cut_never_splits_an_escape() {
        let raw = vec![0x1b_u8; 100];
        let out = escape(&raw, 50);
        assert!(out.len() <= 50);
        let body = out.strip_suffix(CUT_MARK).expect("cut mark");
        assert_eq!(body.len() % "\\u{1b}".len(), 0);
        assert!(body.split("\\u{1b}").all(str::is_empty));
    }

    #[test]
    fn helper_line_is_escaped_and_named() {
        let mut h = HelperLog::new("helper-1");
        assert_eq!(
            h.accept(b"bad\nline").as_deref(),
            Some("helper-1: bad\\u{a}line")
        );
    }

    #[test]
    fn helper_line_count_is_capped() {
        let mut h = HelperLog::new("helper-1");
        for _ in 0..HELPER_LINES_MAX {
            assert!(h.accept(b"x").is_some());
        }
        assert_eq!(h.accept(b"x"), None);
        assert_eq!(h.accept(b"x"), None);
    }

    #[test]
    fn helper_line_length_is_capped() {
        let mut h = HelperLog::new("helper-1");
        let out = h.accept(&vec![b'a'; 100_000]).expect("line");
        assert!(out.len() <= "helper-1: ".len() + LINE_MAX);
        assert!(out.ends_with(CUT_MARK));
    }
}
