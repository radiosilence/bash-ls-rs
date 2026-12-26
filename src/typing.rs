//! Where in a command something is being typed.
//!
//! The tree cannot be asked: a command that is half typed is often broken syntax. So this reads the
//! text up to the cursor, from the line that begins the string or substitution the cursor's line
//! begins inside of, which is all the tree is asked.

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
    Command { quoted: bool },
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

/// Builtins whose arguments can be assignments.
const DECLARES: [&str; 5] = ["declare", "export", "local", "readonly", "typeset"];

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
    /// `$` for `$'…'`, in which a backslash escapes.
    quote: Option<char>,
    /// Whether the next word is what `<<<` gives.
    is_said: bool,
    /// How many `case`s, or parentheses of arithmetic, are open.
    open: usize,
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
            open: 0,
            is_said: false,
            redirects: false,
        }
    }

    fn end_word(&mut self, line: &str, at: usize) {
        let Some(start) = self.word.take() else {
            return;
        };
        let word = &line[start..at];
        let is_said = std::mem::take(&mut self.is_said);
        if std::mem::take(&mut self.redirects) || is_said {
            return;
        }
        let is_first = self.words.is_empty();
        if is_first && word == "case" {
            self.open += 1;
        } else if is_first && word == "esac" {
            self.open = self.open.saturating_sub(1);
        }
        if word == "{" && self.words.first().is_some_and(|first| first == "function") {
            self.words.clear();
            return;
        }
        // `-p` is what `time` takes.
        let leads = LEADING.contains(&word) || word == "-p" || assigned(word).is_some();
        if !(is_first && leads) {
            self.words.push(word.replace(['"', '\'', '\\', '\n'], ""));
        }
    }

    /// Whether `((` at `at` would be arithmetic: as a command, or after `for`.
    fn begins_arithmetic(&self, line: &str, at: usize) -> bool {
        let word = self.word.map(|start| &line[start..at]);
        let is_loop = |word: &str| word == "for" || word == "select";
        match &self.words[..] {
            [] => word.is_none_or(|word| LEADING.contains(&word) || is_loop(word)),
            [only] => word.is_none() && is_loop(only),
            _ => false,
        }
    }

    /// Begins another command.
    fn end_command(&mut self) {
        self.word = None;
        self.words.clear();
        self.redirects = false;
        self.is_said = false;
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
    let mut first = point.row;
    let mut is_text = false;
    loop {
        // A here-document's node begins at the first of it that is not blank.
        let (row, line) = (first..)
            .map_while(|row| Some((row, document.line(row)?)))
            .find(|(_, line)| !line.trim().is_empty())
            .unwrap_or((first, ""));
        let start = Point {
            row,
            column: line.len() - line.trim_start().len(),
        };
        let begins = document.node_at(start);
        let around = begins
            .into_iter()
            .flat_map(|node| std::iter::once(node).chain(syntax::ancestors(node)));
        let mut from = first;
        for node in around {
            match node.kind() {
                // The last lines of a here-document are not in its body if they are blank.
                kind if kind == "heredoc_body" || kind == "heredoc_end" && row > first => {
                    let begins = node.parent().map(syntax::children).unwrap_or_default();
                    let is_raw = (begins.iter())
                        .filter(|part| part.kind() == "heredoc_start")
                        .any(|part| document.source(*part).starts_with(['\'', '"', '\\']));
                    if is_raw {
                        return None;
                    }
                    is_text = true;
                    break;
                }
                "string"
                | "raw_string"
                | "ansi_c_string"
                | "command_substitution"
                | "process_substitution"
                | "array" => from = from.min(node.start_position().row),
                _ => {}
            }
        }
        if !is_text && from > 0 && is_continued(document, from - 1) {
            from -= 1;
        }
        if from == first {
            break;
        }
        first = from;
    }
    let mut text = String::new();
    for row in first..point.row {
        text.push_str(document.line(row)?);
        text.push('\n');
    }
    let before = text.len();
    text.push_str(document.line(point.row)?.get(..point.column)?);
    let typing = read(&text, is_text)?;
    Some(Typing {
        start: typing.start.checked_sub(before)?,
        ..typing
    })
}

/// Whether a line ends in a `\` that joins the next to it.
fn is_continued(document: &Document, row: usize) -> bool {
    let line = document.line(row).unwrap_or_default();
    let slashes = line.len() - line.trim_end_matches('\\').len();
    let is_comment = || {
        let last = Point {
            row,
            column: line.len() - 1,
        };
        document
            .node_at(last)
            .is_some_and(|node| node.kind() == "comment")
    };
    slashes % 2 == 1 && !is_comment()
}

fn read(line: &str, is_text: bool) -> Option<Typing> {
    let mut frames = vec![Frame::new(Kind::Commands, 0)];
    if is_text {
        frames[0].quote = Some('"');
    }
    // The words that end the here-documents that begin on this line.
    let mut documents: Vec<&str> = Vec::new();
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
            if characters.next().is_some_and(|(_, next)| next != '\n') {
                frame.word.get_or_insert(at);
            }
            continue;
        }
        if frame.quote == Some('$') {
            if character == '\'' {
                frame.quote = None;
            }
            continue;
        }
        if character == '$' {
            frame.word.get_or_insert(at);
            if frame.quote.is_none() && rest.starts_with('\'') {
                characters.next();
                frame.quote = Some('$');
                continue;
            }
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
                match character {
                    '(' => frame.open += 1,
                    ')' if frame.open > 0 => frame.open -= 1,
                    ')' if rest.starts_with(')') => {
                        characters.next();
                        frames.pop();
                    }
                    _ => {}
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
            ' ' | '\t' | '\r' => frame.end_word(line, at),
            '\n' => {
                frame.end_word(line, at);
                if frame.kind != Kind::Array {
                    frame.end_command();
                }
                for end in documents.drain(..) {
                    loop {
                        let start = characters.peek()?.0;
                        let said = line[start..].split('\n').next()?;
                        // Without the line's end, the cursor is in the here-document.
                        line.get(start + said.len()..)
                            .filter(|rest| !rest.is_empty())?;
                        characters.nth(said.chars().count());
                        if said.trim_start_matches('\t') == end {
                            break;
                        }
                    }
                }
            }
            '#' if frame.word.is_none() => loop {
                match characters.peek() {
                    None => return None,
                    Some((_, '\n')) => break,
                    Some(_) => {
                        characters.next();
                    }
                }
            },
            // `2>&1`, `&>file` and `>|file` end no command.
            '|' if line[..at].ends_with('>') && !line[..at].ends_with("\\>") => {}
            '&' if rest.starts_with('>') || line[..at].ends_with('>') => {}
            ';' | '&' | '|' => {
                frame.end_word(line, at);
                frame.end_command();
            }
            '(' if frame
                .word
                .is_some_and(|start| line[start..at].ends_with('=')) =>
            {
                frames.push(Frame::new(Kind::Array, at + 1));
            }
            // `((` in a pattern only groups.
            '(' if rest.starts_with('(') && frame.begins_arithmetic(line, at) => {
                frame.end_word(line, at);
                characters.next();
                frames.push(Frame::new(Kind::Arithmetic, at + 2));
            }
            // The body of the function follows.
            '(' if rest.starts_with(')') => {
                characters.next();
                frame.end_command();
            }
            // `(a)` can be a pattern of a `case`.
            '(' if frame.open > 0
                && frame.word.is_none()
                && frame.words.last().is_none_or(|last| last == "in") => {}
            '(' => {
                if std::mem::take(&mut frame.redirects) {
                    // `<(` is a word of the command it is in.
                    frame.words.push(String::new());
                }
                frame.word = None;
                frames.push(Frame::new(Kind::Commands, at + 1));
            }
            ')' => {
                frame.end_word(line, at);
                if depth > 1 && (frame.kind == Kind::Array || frame.open == 0) {
                    frames.pop();
                } else {
                    // After a pattern of a `case`.
                    frame.end_command();
                }
            }
            '<' if rest.starts_with("<<") => {
                frame.end_word(line, at);
                characters.nth(1);
                frame.is_said = true;
            }
            '<' if rest.starts_with('<') => {
                frame.end_word(line, at);
                let after = rest[1..].trim_start_matches('-').trim_start_matches(' ');
                let length = after
                    .find(|character: char| " \t\n;|&()<>".contains(character))
                    .unwrap_or(after.len());
                documents.push(after[..length].trim_matches(['"', '\'', '\\']));
                let past = line.len() - after.len() + length;
                if past == line.len() {
                    return None;
                }
                while characters.next_if(|(next, _)| *next < past).is_some() {}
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
    let is_raw = matches!(frame.quote, Some('\'' | '$'));
    let expands = !is_raw && line[..name].ends_with('$') && !line[..name].ends_with("\\$");
    let variable = |place| Some(Typing { start: name, place });
    match frame.kind {
        Kind::Braces => {
            let inside = &line[frame.from..];
            let named = inside.trim_start_matches(['#', '!']);
            if named.chars().all(in_name) {
                return Some(Typing {
                    start: end - named.len(),
                    place: Place::Variable,
                });
            }
            if expands && name > frame.from {
                return variable(Place::Variable);
            }
            // An index, or where `${x:from:length}` begins.
            let is_number = inside.rfind('[') > inside.rfind(']')
                || inside.split_once(':').is_some_and(|(before, after)| {
                    before.chars().all(in_name) && !after.starts_with(['-', '=', '+', '?'])
                });
            return is_number.then_some(Typing {
                start: name,
                place: Place::Arithmetic,
            });
        }
        Kind::Arithmetic => {
            return variable(if expands {
                Place::Variable
            } else {
                Place::Arithmetic
            });
        }
        Kind::Commands | Kind::Backticks | Kind::Array => {}
    }
    let mut start = frame.word.unwrap_or(end);
    if expands && name > start {
        return variable(Place::Variable);
    }
    if is_text && frames.is_empty() {
        return None;
    }
    if frame.is_said {
        return None;
    }
    let is_command = frame.words.is_empty() && frame.kind != Kind::Array && !frame.redirects;
    let declares = (frame.words.first()).is_some_and(|name| DECLARES.contains(&name.as_str()));
    let value = (is_command || declares)
        .then(|| assigned(&line[start..]))
        .flatten();
    start += value.unwrap_or(0);
    let quoted = frame.quote.is_some();
    if quoted && line[start..].starts_with(['"', '\'']) {
        start += 1;
    }
    let typed = &line[start..];
    // What is quoted and has a space is most often said rather than a name.
    if quoted && typed.contains([' ', '\n']) {
        return None;
    }
    let place = if value.is_some() || frame.redirects || frame.kind == Kind::Array {
        Place::Value { quoted }
    } else if is_command {
        Place::Command { quoted }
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
            "function f { ",
            "function f() { ",
            "f () { ",
            "case $a in (b) ",
            "x=$(case $a in b) ",
            "time -p ",
            "echo \\>| ",
            "for((i=0;i<2;i++)); do ",
            "if((a)); then ",
            "x=\"$(case $a in b) c;; esac)\"; ",
            "[[ $a =~ ^((a|b)c)$ ]] && ",
            "a <<< \"$(b)\"; ",
            "x=$(\n  a <<< \"$b\"\n  ",
            "printf $'it\\'s' | ",
            "# a \\\n",
            "echo \\\\\n",
            "x=\"$(\n  a\n)\" || ",
            "x=(\n  a\n); ",
            "x=$(cat <<E\nit's\nE\n) && ",
        ] {
            let found = typed(&format!("{before}gi"));
            assert_eq!(
                found,
                Some((Place::Command { quoted: false }, "gi".into())),
                "{before}"
            );
        }
        for (line, words) in [
            ("git ch", vec!["git"]),
            ("a; git -C \"b c\" ch", vec!["git", "-C", "b c"]),
            ("git $(a b) ch", vec!["git", "$(a b)"]),
            ("git >out ch", vec!["git"]),
            ("git \\\n  ch", vec!["git"]),
            ("A=1 git ch", vec!["git"]),
            ("x=$(git ch", vec!["git"]),
            ("git -m \"a\nb\" ch", vec!["git", "-m", "ab"]),
            ("diff <(a b) ch", vec!["diff", ""]),
        ] {
            assert_eq!(typed(line), Some((argument(&words), "ch".into())), "{line}");
        }
    }

    #[test]
    fn a_here_document_can_run_commands() {
        let place = |text| typed(text).map(|(place, _)| place);
        let command = Some(Place::Command { quoted: false });
        assert_eq!(place("cat <<E\n$(gi▮)\nE\n"), command);
        assert_eq!(
            place("cat <<E\na: $(git ch▮)\nE\n"),
            Some(argument(&["git"]))
        );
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
            "cat <<E\n${1:-$na▮}\nE\n",
            "echo \"${1:-$na",
            "echo ${x#$na",
            "echo ${a[$na",
            "cat <<< $na",
            "cat <<< \"$na",
            "cat <<E\n\n  it's $na▮\nE\n",
        ] {
            assert_eq!(typed(line), Some((Place::Variable, "na".into())), "{line}");
        }
        for line in [
            "((na",
            "for((na",
            "for ((na",
            "if((a>na",
            "while((na",
            "echo $((1 + na",
            "echo $(( (a + (b * c)) + na",
            "echo ${a[na",
            "echo ${x:na",
        ] {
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
        for line in ["a > ou", "a=ou", "a=(b ou", "a=(\n  ou", "local a=ou"] {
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
            "cat <<'E'\n$na▮\nE\n",
            "cat <<'E'\n  $na▮\nE\n",
            "cat <<E\n  gi▮\nE\n",
            "cat <<E\n\n  a gi▮\nE\n",
            "f() {\n  cat <<E\n  a gi▮\nE\n}\n",
            "cat <<gi",
            "cat <<E\na\n▮\nE\n",
            "cat <<E\n  \n▮\n\nE\n",
            "cat <<'gi'",
            "cat <<-",
            "cat <<< gi",
            "echo ${a:-gi",
            "echo \"a\nb gi▮\"",
        ] {
            assert_eq!(typed(line), None, "{line}");
        }
    }
}
