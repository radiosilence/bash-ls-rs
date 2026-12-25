//! What bash itself knows: its reserved words, its builtins, the programs on the `PATH`, and what
//! `help` and `man` say about them.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::process::{self, Finished};
use crate::sourcing;

pub const RESERVED: [&str; 21] = [
    "!", "[[", "]]", "{", "}", "case", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

/// `compgen -b`.
pub const BUILTINS: [&str; 59] = [
    ".", ":", "[", "alias", "bg", "bind", "break", "builtin", "caller", "cd", "command", "compgen",
    "compopt", "complete", "continue", "declare", "dirs", "disown", "echo", "enable", "eval",
    "exec", "exit", "export", "false", "fc", "fg", "getopts", "hash", "help", "history", "jobs",
    "kill", "let", "local", "logout", "popd", "printf", "pushd", "pwd", "read", "readonly",
    "return", "set", "shift", "shopt", "source", "suspend", "test", "times", "trap", "true",
    "type", "typeset", "ulimit", "umask", "unalias", "unset", "wait",
];

/// A page that has not come back by then is not worth showing.
const LIMIT: Duration = Duration::from_secs(10);

/// The programs on the `PATH`, read once.
#[derive(Default)]
pub struct Programs(OnceLock<HashSet<String>>);

impl Programs {
    pub fn all(&self) -> &HashSet<String> {
        self.0.get_or_init(|| {
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::env::split_paths(&path)
                .filter_map(|folder| std::fs::read_dir(sourcing::untilde(folder.to_str()?)).ok())
                .flatten()
                .flatten()
                .filter(|entry| is_program(&entry.path()))
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
    }

    /// Whether `word` runs a program, by its name or its whole path.
    pub fn runs(&self, word: &str) -> bool {
        if word.starts_with('/') {
            is_program(Path::new(word))
        } else {
            self.all().contains(word)
        }
    }
}

fn is_program(path: &Path) -> bool {
    path.metadata().is_ok_and(|metadata| {
        #[cfg(unix)]
        let executable =
            std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
        #[cfg(not(unix))]
        let executable = true;
        metadata.is_file() && executable
    })
}

/// What `help` or `man` says about a word, remembered since a manual page takes a while to set.
#[derive(Default)]
pub struct Manual(Mutex<HashMap<String, Option<String>>>);

impl Manual {
    /// Blocks while the page is made.
    pub fn page(&self, word: &str) -> Option<String> {
        if let Some(page) = self
            .0
            .lock()
            .expect("no holder of this lock can panic")
            .get(word)
        {
            return page.clone();
        }
        let page = page(word);
        self.0
            .lock()
            .expect("no holder of this lock can panic")
            .insert(word.to_owned(), page.clone());
        page
    }
}

fn page(word: &str) -> Option<String> {
    // `help` has nothing about these beyond the command they belong to, and `man` has bash's whole manual.
    if matches!(word, "else" | "fi" | "then" | "esac" | "elif" | "done")
        || word.contains(char::is_whitespace)
    {
        return None;
    }
    let mut help = Command::new("bash");
    help.args([
        "--noprofile",
        "--norc",
        "-c",
        "help -- \"$1\"",
        "help",
        word,
    ]);
    let name = word.rsplit('/').next().filter(|name| !name.is_empty())?;
    let mut man = Command::new("man");
    man.args(["-P", "cat", "--", name]);
    // A path names a program, never a builtin.
    let help = (!word.starts_with('/'))
        .then(|| output(help))
        .flatten()
        .map(|page| page.trim().to_owned());
    help.filter(|page| !page.is_empty())
        .or_else(|| Some(body(output(man)?.trim()).to_owned()))
        .filter(|page| !page.is_empty())
}

fn output(command: Command) -> Option<String> {
    match process::run(command, String::new(), LIMIT, None) {
        Ok(Finished::Exited {
            success: true,
            stdout,
            ..
        }) => Some(plain(&stdout)),
        _ => None,
    }
}

/// A manual page without the header above `NAME` and the footer.
fn body(page: &str) -> &str {
    let start = page.find("NAME").unwrap_or(0);
    let end = page
        .rfind('\n')
        .filter(|end| *end > start)
        .unwrap_or(page.len());
    &page[start..end]
}

/// `text` without the backspaces a terminal shows as bold and underlined, or escape sequences.
fn plain(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(character) = characters.next() {
        match character {
            '\u{8}' => {
                plain.pop();
            }
            '\u{1b}' => {
                characters.by_ref().find(char::is_ascii_alphabetic);
            }
            _ => plain.push(character),
        }
    }
    plain
}

/// What bash-completion offers for `word`, an option of `command`.
pub fn options(command: &str, word: &str) -> Vec<String> {
    // bash-completion may run the command, so it gets a plain name and nothing a script could
    // use to run something else.
    let is_plain = command.starts_with(|first: char| first.is_ascii_alphanumeric() || first == '_')
        && command
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.+-".contains(character));
    if !is_plain {
        return Vec::new();
    }
    let mut bash = Command::new("bash");
    bash.args([
        "--noprofile",
        "--norc",
        "-c",
        include_str!("options.sh"),
        "options",
        command,
        word,
    ]);
    let Some(options) = output(bash) else {
        return Vec::new();
    };
    options
        .lines()
        .map(str::trim)
        .filter(|option| !option.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_formatting_is_removed() {
        assert_eq!(
            plain("N\u{8}NA\u{8}A \u{1b}[1mb\u{1b}[0m _\u{8}x"),
            "NA b x"
        );
    }

    #[test]
    fn a_page_is_what_is_between_its_header_and_footer() {
        assert_eq!(body("LS(1)  LS(1)\n\nNAME\n  ls\nBSD  May"), "NAME\n  ls");
        assert_eq!(body("no sections"), "no sections");
    }

    #[cfg(unix)]
    #[test]
    fn a_builtin_has_help_and_a_word_cannot_inject_a_command() {
        assert!(page("cd").is_some_and(|page| page.starts_with("cd: cd ")));
        assert_eq!(page("$(kill${IFS}$$)"), None);
        assert_eq!(options("ls;id", "-"), Vec::<String>::new());
    }
}
