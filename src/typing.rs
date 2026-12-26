//! Where in a command something is being typed.
//!
//! The tree cannot be asked: a command that is half typed is often broken syntax. So this reads the
//! line up to the cursor, and asks the tree only what the line begins inside of.

use tree_sitter::Point;

use crate::document::Document;
use crate::syntax;

/// What is being typed, and the byte of the line it starts at.
#[derive(Debug, PartialEq)]
pub struct Typing {
    pub start: usize,
    pub place: Place,
}

#[derive(Debug, PartialEq)]
pub enum Place {
    /// The name of a command.
    Command,
    /// A variable's name, after `$` or `${`.
    Variable,
    /// A variable's name in arithmetic, which needs no `$`.
    Arithmetic,
    /// A word given to the command that `words` are so far.
    Argument { words: Vec<String>, quoted: bool },
    /// A file to read or write, an item of an array, or what a variable is set to.
    Value { quoted: bool },
}

/// Words that a command can follow.
const LEADING: [&str; 11] = [
    "!", "{", "if", "then", "elif", "else", "while", "until", "do", "time", "coproc",
];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Commands,
    Backticks,
    Arithmetic,
    Array,
    Braces,
}

struct Frame {
    kind: Kind,
    /// Where it begins.
    from: usize,
    words: Vec<String>,
    /// Where the word being read starts.
    word: Option<usize>,
    quote: Option<char>,
    /// Whether the next word is a file, after `>`.
    redirects: bool,
}

impl Frame {
    fn new(kind: Kind, from: usize) -> Self {
        Self {
            kind,
            from,
            words: Vec::new(),
            word: None,
            quote: None,
            redirects: false,
        }
    }

    fn end_word(&mut self, line: &str, at: usize) {
        let Some(start) = self.word.take() else {
            return;
        };
        let word = &line[start..at];
        if std::mem::take(&mut self.redirects) {
            return;
        }
        let leads = self.words.is_empty() && (LEADING.contains(&word) || assigned(word).is_some());
        if !leads {
            self.words.push(word.replace(['"', '\'', '\\'], ""));
        }
    }
}

/// Where the value begins in `name=value`, or in `name+=value` and `name[1]=value`.
fn assigned(word: &str) -> Option<usize> {
    let equals = word.find('=')?;
    let name = word[..equals].trim_end_matches('+');
    let name = name.split('[').next()?;
    is_name(name).then_some(equals + 1)
}

fn is_name(text: &str) -> bool {
    !text.starts_with(|first: char| first.is_ascii_digit())
        && !text.is_empty()
        && text.chars().all(in_name)
}

fn in_name(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

/// What is being typed at `point`; `None` where nothing can be suggested, as in a comment.
pub fn at(document: &Document, point: Point) -> Option<Typing> {
    // A line that ends in `\` goes on in the next.
    let mut first = point.row;
    while first > 0 && document.line(first - 1)?.ends_with('\\') {
        first -= 1;
    }
    let mut line = String::new();
    for row in first..point.row {
        line.push_str(document.line(row)?.strip_suffix('\\')?);
        line.push(' ');
    }
    let before = line.len();
    line.push_str(document.line(point.row)?.get(..point.column)?);

    let begins = document.node_at(Point {
        row: first,
        column: 0,
    });
    let around = begins.and_then(|node| {
        std::iter::once(node)
            .chain(syntax::ancestors(node))
            .filter(|node| {
                // The text of a here-document begins on a line of its own.
                node.start_position().row < first || node.kind() == "heredoc_body"
            })
            .map(|node| node.kind())
            .find(|kind| {
                matches!(
                    *kind,
                    "string" | "raw_string" | "heredoc_body" | "command_substitution" | "array"
                )
            })
    });
    let typing = read(&line, around)?;
    Some(Typing {
        start: typing.start.checked_sub(before)?,
        ..typing
    })
}

fn read(line: &str, around: Option<&str>) -> Option<Typing> {
    let is_text = around == Some("heredoc_body");
    let mut frames = vec![Frame::new(
        if around == Some("array") {
            Kind::Array
        } else {
            Kind::Commands
        },
        0,
    )];
    if let Some(quote) = match around {
        Some("string" | "heredoc_body") => Some('"'),
        Some("raw_string") => Some('\''),
        _ => None,
    } {
        let frame = &mut frames[0];
        // Some command came before it.
        frame.words.push(String::new());
        frame.word = Some(0);
        frame.quote = Some(quote);
    }
    let mut characters = line.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        let depth = frames.len();
        let frame = frames.last_mut()?;
        let rest = &line[at + character.len_utf8()..];
        if frame.quote == Some('\'') {
            if character == '\'' {
                frame.quote = None;
            }
            continue;
        }
        if character == '\\' {
            frame.word.get_or_insert(at);
            characters.next();
            continue;
        }
        if character == '$' {
            frame.word.get_or_insert(at);
            let opens = [
                ("((", Kind::Arithmetic),
                ("(", Kind::Commands),
                ("{", Kind::Braces),
            ];
            if let Some((opening, kind)) = opens.iter().find(|(open, _)| rest.starts_with(open)) {
                characters.nth(opening.len() - 1);
                frames.push(Frame::new(*kind, at + 1 + opening.len()));
            }
            continue;
        }
        if character == '`' {
            if frame.kind == Kind::Backticks {
                frames.pop();
            } else {
                frame.word.get_or_insert(at);
                frames.push(Frame::new(Kind::Backticks, at + 1));
            }
            continue;
        }
        if character == '"' && !(is_text && depth == 1) {
            frame.word.get_or_insert(at);
            frame.quote = if frame.quote.is_some() {
                None
            } else {
                Some('"')
            };
            continue;
        }
        if frame.quote.is_some() {
            continue;
        }
        match frame.kind {
            Kind::Braces => {
                if character == '}' {
                    frames.pop();
                }
                continue;
            }
            Kind::Arithmetic => {
                if character == ')' && rest.starts_with(')') {
                    characters.next();
                    frames.pop();
                }
                continue;
            }
            Kind::Commands | Kind::Backticks | Kind::Array => {}
        }
        match character {
            '\'' => {
                frame.word.get_or_insert(at);
                frame.quote = Some('\'');
            }
            ' ' | '\t' => frame.end_word(line, at),
            '#' if frame.word.is_none() => return None,
            // `2>&1` and `&>file` end no command.
            '&' if rest.starts_with('>') || line[..at].ends_with('>') => {}
            ';' | '&' | '|' => {
                frame.word = None;
                frame.words.clear();
                frame.redirects = false;
            }
            '(' if frame
                .word
                .is_some_and(|start| line[start..at].ends_with('=')) =>
            {
                frames.push(Frame::new(Kind::Array, at + 1));
            }
            '(' if rest.starts_with('(') => {
                characters.next();
                frames.push(Frame::new(Kind::Arithmetic, at + 2));
            }
            '(' => {
                // A subshell, `<(` or the parentheses of a function.
                frame.word = None;
                frames.push(Frame::new(Kind::Commands, at + 1));
            }
            ')' if depth > 1 => {
                frames.pop();
            }
            // After a pattern of a `case`.
            ')' => {
                frame.word = None;
                frame.words.clear();
            }
            '<' | '>' => {
                if frame.word.is_some_and(|start| {
                    line[start..at].chars().all(|digit| digit.is_ascii_digit())
                }) {
                    frame.word = None;
                }
                frame.end_word(line, at);
                frame.redirects = true;
            }
            _ => {
                frame.word.get_or_insert(at);
            }
        }
    }

    let frame = frames.pop()?;
    let end = line.len();
    let name = line.trim_end_matches(in_name).len();
    match frame.kind {
        Kind::Braces => {
            let inside = &line[frame.from..];
            let start = frame.from + inside.len() - inside.trim_start_matches(['#', '!']).len();
            return line[start..].chars().all(in_name).then_some(Typing {
                start,
                place: Place::Variable,
            });
        }
        Kind::Arithmetic => {
            let is_variable = line[..name].ends_with('$');
            return Some(Typing {
                start: name,
                place: if is_variable {
                    Place::Variable
                } else {
                    Place::Arithmetic
                },
            });
        }
        Kind::Commands | Kind::Backticks | Kind::Array => {}
    }
    let mut start = frame.word.unwrap_or(end);
    let is_raw = frame.quote == Some('\'');
    if !is_raw && name > start && line[..name].ends_with('$') && !line[..name].ends_with("\\$") {
        return Some(Typing {
            start: name,
            place: Place::Variable,
        });
    }
    if is_text {
        return None;
    }
    let is_command = frame.words.is_empty() && frame.kind != Kind::Array && !frame.redirects;
    let value = is_command.then(|| assigned(&line[start..])).flatten();
    start += value.unwrap_or(0);
    let quoted = frame.quote.is_some();
    if quoted && line[start..].starts_with(['"', '\'']) {
        start += 1;
    }
    let typed = &line[start..];
    // What is quoted and has a space is most often said rather than a name.
    if quoted && typed.contains(' ') {
        return None;
    }
    let place = if value.is_some() || frame.redirects || frame.kind == Kind::Array {
        Place::Value { quoted }
    } else if is_command {
        Place::Command
    } else {
        Place::Argument {
            words: frame.words,
            quoted,
        }
    };
    Some(Typing { start, place })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The place, and what is typed there, at `▮` or the end of a script.
    fn typed(text: &str) -> Option<(Place, String)> {
        let cursor = text.find('▮').unwrap_or(text.len());
        let document = Document::new(text.replace('▮', ""));
        let point = document.point_at(cursor);
        let typing = at(&document, point)?;
        let line = document.line(point.row)?;
        Some((typing.place, line[typing.start..point.column].to_owned()))
    }

    fn argument(words: &[&str]) -> Place {
        Place::Argument {
            words: words.iter().map(|word| (*word).to_owned()).collect(),
            quoted: false,
        }
    }

    #[test]
    fn a_command_is_told_from_what_it_is_given() {
        for before in [
            "",
            "if ",
            "if ! ",
            "a && ",
            "a | ",
            "a; ",
            "( ",
            "A=1 ",
            "x=$(",
            "echo \"$(",
            "echo `",
            "f() { ",
            "diff <(",
            "case $a in\n  b) ",
            "echo a # b\n",
            "a 2>&1 | ",
        ] {
            let found = typed(&format!("{before}gi"));
            assert_eq!(found, Some((Place::Command, "gi".into())), "{before}");
        }
        for (line, words) in [
            ("git ch", vec!["git"]),
            ("a; git -C \"b c\" ch", vec!["git", "-C", "b c"]),
            ("git $(a b) ch", vec!["git", "$(a b)"]),
            ("git >out ch", vec!["git"]),
            ("git \\\n  ch", vec!["git"]),
            ("A=1 git ch", vec!["git"]),
            ("x=$(git ch", vec!["git"]),
        ] {
            assert_eq!(typed(line), Some((argument(&words), "ch".into())), "{line}");
        }
    }

    #[test]
    fn variables_are_wanted_only_after_a_dollar_or_in_arithmetic() {
        for line in [
            "echo $na",
            "echo \"$na",
            "echo ${na",
            "echo ${#na",
            "\"a $na",
            "cat <<E\n$na▮\nE\n",
        ] {
            assert_eq!(typed(line), Some((Place::Variable, "na".into())), "{line}");
        }
        for line in ["((na", "echo $((1 + na"] {
            assert_eq!(
                typed(line),
                Some((Place::Arithmetic, "na".into())),
                "{line}"
            );
        }
        let raw = Place::Argument {
            words: vec!["echo".into()],
            quoted: true,
        };
        assert_eq!(typed("echo '$na"), Some((raw, "$na".into())));
    }

    #[test]
    fn files_and_values() {
        let value = Place::Value { quoted: false };
        for line in ["a > ou", "a=ou", "a=(b ou", "a=(\n  ou"] {
            assert_eq!(
                typed(line).map(|(place, _)| place),
                Some(Place::Value { quoted: false }),
                "{line}"
            );
        }
        assert_eq!(typed("a >ou"), Some((value, "ou".into())));
    }

    #[test]
    fn nothing_is_wanted_in_prose() {
        for line in [
            "# gi",
            "a # gi",
            "echo \"hello wor",
            "cat <<E\ngi▮\nE\n",
            "echo ${a:-gi",
            "echo \"a\nb gi▮\"",
        ] {
            assert_eq!(typed(line), None, "{line}");
        }
    }
}
