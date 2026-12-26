//! What well-known commands take: their subcommands, options and arguments, from the descriptions
//! made for Fig. `tools/commands.mjs` packs them, and says how the file is laid out.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::LazyLock;

use serde::Deserialize;

static PACKED: &[u8] = include_bytes!("commands.bin");

/// Where each command is in the file.
static INDEX: LazyLock<HashMap<String, &[u8]>> = LazyLock::new(|| {
    let end = PACKED.iter().position(|byte| *byte == b'\n').unwrap_or(0);
    let names: Vec<(String, usize)> = serde_json::from_slice(&PACKED[..end])
        .expect("a test reads every command this binary holds");
    let mut rest = PACKED.get(end + 1..).unwrap_or_default();
    let mut index = HashMap::new();
    for (name, length) in names {
        let (command, others) = rest.split_at(length);
        index.insert(name, command);
        rest = others;
    }
    index
});

#[derive(Debug, Deserialize)]
struct Command {
    names: Vec<String>,
    said: String,
    subcommands: Vec<Command>,
    flags: Vec<Flag>,
    arguments: Vec<Argument>,
}

#[derive(Debug, Deserialize)]
struct Flag {
    names: Vec<String>,
    said: String,
    arguments: Vec<Argument>,
    /// 1 if the subcommands take it too.
    inherited: u8,
}

#[derive(Debug, Deserialize)]
struct Argument {
    files: Files,
    choices: Vec<String>,
    optional: u8,
    repeats: u8,
    is_command: u8,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
pub enum Files {
    #[default]
    #[serde(rename = "")]
    None,
    #[serde(rename = "f")]
    Any,
    #[serde(rename = "d")]
    Folders,
    /// The description does not say, so a file is only a guess.
    #[serde(skip)]
    Perhaps,
}

/// Commands whose arguments are only folders. For others, as `git add`, the descriptions say so
/// where a file would do.
const FOLDERS: [&str; 4] = ["cd", "mkdir", "pushd", "rmdir"];

/// Commands that run another and are not described as such: how many arguments come before it, and
/// which options have a value.
const RUNS: [(&str, usize, &[&str]); 13] = [
    ("caffeinate", 0, &["-t", "-w"]),
    ("chronic", 0, &[]),
    ("doas", 0, &["-C", "-u"]),
    ("ionice", 0, &["-c", "-n", "-p"]),
    ("nice", 0, &["-n", "--adjustment"]),
    ("nohup", 0, &[]),
    ("setsid", 0, &[]),
    ("stdbuf", 0, &["-e", "-i", "-o"]),
    ("strace", 0, &["-E", "-P", "-e", "-o", "-p", "-s", "-u"]),
    ("time", 0, &["-f", "-o"]),
    ("timeout", 1, &["-k", "-s", "--kill-after", "--signal"]),
    ("watch", 0, &["-n", "--interval"]),
    (
        "xargs",
        0,
        &[
            "-E",
            "-I",
            "-J",
            "-L",
            "-P",
            "-R",
            "-S",
            "-a",
            "-d",
            "-n",
            "-s",
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-chars",
            "--max-procs",
        ],
    ),
];

/// Commands whose first argument is as likely a file as one of their subcommands.
const EITHER: [&str; 6] = ["bun", "croc", "glow", "kitty", "sed", "tsx"];

/// What `find` looks for, which its description leaves out.
const FIND: [(&str, &str); 25] = [
    ("-name", "Files whose name matches a pattern"),
    (
        "-iname",
        "Files whose name matches a pattern in either case",
    ),
    ("-path", "Files whose path matches a pattern"),
    (
        "-ipath",
        "Files whose path matches a pattern in either case",
    ),
    ("-regex", "Files whose path matches a regular expression"),
    ("-type", "Files of a kind, such as f or d"),
    ("-size", "Files of a size"),
    ("-empty", "Empty files and folders"),
    ("-mtime", "Files changed so many days ago"),
    ("-mmin", "Files changed so many minutes ago"),
    ("-newer", "Files changed after another"),
    ("-perm", "Files with these permissions"),
    ("-user", "Files that belong to a user"),
    ("-group", "Files that belong to a group"),
    ("-maxdepth", "Go no deeper than this"),
    ("-mindepth", "Leave out what is less deep than this"),
    ("-not", "Files that do not match what follows"),
    ("-prune", "Do not go into this folder"),
    ("-print", "Write the path of each"),
    (
        "-print0",
        "Write the path of each, ended by a null character",
    ),
    ("-delete", "Delete each"),
    ("-exec", "Run a command on each"),
    ("-execdir", "Run a command on each, from its folder"),
    ("-ok", "Run a command on each, asking first"),
    ("-ls", "Describe each"),
];

/// Commands that are told the names of others.
const NAMES: [&str; 3] = ["type", "whereis", "which"];

/// What can come next in a command.
#[derive(Debug, PartialEq)]
pub enum Next {
    /// Another command, as after `sudo`.
    Command,
    Words {
        /// Each with what it does.
        words: Vec<(String, String)>,
        files: Files,
    },
}

/// The commands that have been unpacked.
#[derive(Default)]
pub struct Commands(RefCell<HashMap<String, Rc<Command>>>);

impl Commands {
    fn read(&self, name: &str) -> Option<Rc<Command>> {
        let packed = INDEX.get(name)?;
        if let Some(command) = self.0.borrow().get(name) {
            return Some(command.clone());
        }
        let text = miniz_oxide::inflate::decompress_to_vec(packed).ok()?;
        let command = Rc::new(serde_json::from_slice::<Command>(&text).ok()?);
        (self.0.borrow_mut()).insert(name.to_owned(), command.clone());
        Some(command)
    }

    /// What can be typed after `words`, where `typed` is so far; `None` if the command is not
    /// known.
    pub fn wanted(&self, words: &[String], typed: &str) -> Option<Next> {
        let mut words = words;
        'command: loop {
            let Some((name, rest)) = words.split_first() else {
                return Some(Next::Command);
            };
            let name = name.rsplit('/').next()?;
            if name == "find"
                && let Some(at) = (rest.iter())
                    .rposition(|word| ["-exec", "-execdir", "-ok", "-okdir"].contains(&&**word))
                && !rest[at..].iter().any(|word| word == ";")
            {
                words = &rest[at + 1..];
                continue;
            }
            let runs = RUNS.iter().find(|(runs, ..)| *runs == name);
            if let Some((_, before, valued)) = runs {
                let mut before = *before;
                let mut has_value = false;
                for (at, word) in rest.iter().enumerate() {
                    if std::mem::take(&mut has_value) {
                    } else if word.starts_with('-') {
                        has_value = takes_next(valued, word);
                    } else if before > 0 {
                        before -= 1;
                    } else {
                        words = &rest[at..];
                        continue 'command;
                    }
                }
                if has_value || before > 0 {
                    return Some(Next::nothing());
                }
            }
            if (runs.is_some() || NAMES.contains(&name)) && !typed.starts_with('-') {
                return Some(Next::Command);
            }
            let command = self.read(name)?;
            let mut path = vec![&*command];
            let mut given = 0;
            let mut waiting: &[Argument] = &[];
            let mut only_arguments = false;
            // Whether every option so far is described.
            let mut is_known = true;
            for (at, word) in rest.iter().enumerate() {
                if let [next, others @ ..] = waiting {
                    waiting = others;
                    if next.optional == 0 || !word.starts_with('-') {
                        continue;
                    }
                    waiting = &[];
                }
                if !only_arguments && word == "--" {
                    only_arguments = true;
                    continue;
                }
                if !only_arguments && word.len() > 1 && word.starts_with('-') {
                    // `--name=value` brings its own.
                    if !word.contains('=') {
                        let known = flag(&path, word).or_else(|| bundled(&path, word));
                        waiting = known.map_or(&[], |flag| &flag.arguments);
                        is_known &= known.is_some();
                    }
                    continue;
                }
                let here = path[path.len() - 1];
                if given == 0
                    && let Some(subcommand) =
                        (here.subcommands.iter()).find(|child| child.names.contains(word))
                {
                    path.push(subcommand);
                    continue;
                }
                let sets = name == "env" && word.contains('=');
                if !sets && here.takes_command(given, name) {
                    words = &rest[at..];
                    continue 'command;
                }
                given += 1;
            }
            let here = path[path.len() - 1];
            if let Some((name, value)) = typed.split_once('=')
                && name.starts_with('-')
            {
                let argument = flag(&path, name).and_then(|flag| flag.arguments.first());
                return Some(
                    argument
                        .map_or_else(Next::nothing, |argument| argument.wanted(value, Vec::new())),
                );
            }
            if let Some(argument) = waiting.first()
                && (argument.optional == 0 || !typed.starts_with('-'))
            {
                return Some(argument.wanted(typed, Vec::new()));
            }
            if typed.starts_with('-') && !only_arguments {
                let mut found = Vec::new();
                if name == "find" {
                    let tests = FIND.iter().filter(|(test, _)| test.starts_with(typed));
                    found.extend(tests.map(|(test, said)| ((*test).into(), (*said).into())));
                }
                for (depth, command) in path.iter().rev().enumerate() {
                    let flags = command.flags.iter();
                    for flag in flags.filter(|flag| depth == 0 || flag.inherited == 1) {
                        let names = flag.names.iter().filter(|name| name.starts_with(typed));
                        found.extend(names.map(|name| (name.clone(), flag.said.clone())));
                    }
                }
                return Some(Next::Words {
                    words: found,
                    files: Files::None,
                });
            }
            if here.takes_command(given, name) {
                return Some(Next::Command);
            }
            let mut found = Vec::new();
            if given == 0 {
                for child in &here.subcommands {
                    let names = child.names.iter().filter(|name| name.starts_with(typed));
                    found.extend(names.map(|name| (name.clone(), child.said.clone())));
                }
            }
            let is_subcommand =
                given == 0 && is_known && !here.subcommands.is_empty() && !EITHER.contains(&name);
            let next = match here.argument(given) {
                Some(argument) => argument.wanted(typed, found),
                None => Next::Words {
                    words: found,
                    files: Files::Perhaps,
                },
            };
            return Some(match next {
                Next::Words { words, files } => Next::Words {
                    files: match files {
                        Files::Perhaps if is_subcommand => Files::None,
                        Files::Folders if !FOLDERS.contains(&name) => Files::Any,
                        _ if FOLDERS.contains(&name) => Files::Folders,
                        _ => files,
                    },
                    words,
                },
                Next::Command => next,
            });
        }
    }
}

impl Next {
    fn nothing() -> Self {
        Self::Words {
            words: Vec::new(),
            files: Files::None,
        }
    }
}

impl Command {
    fn argument(&self, at: usize) -> Option<&Argument> {
        let last = self.arguments.last().filter(|last| last.repeats == 1);
        self.arguments.get(at).or(last)
    }

    fn takes_command(&self, at: usize, name: &str) -> bool {
        // `env` runs whatever follows the variables it sets, of which there may be none.
        name == "env" || (self.argument(at)).is_some_and(|argument| argument.is_command == 1)
    }
}

impl Argument {
    fn wanted(&self, typed: &str, mut words: Vec<(String, String)>) -> Next {
        let choices = self.choices.iter();
        let choices: Vec<_> = choices.filter(|choice| choice.starts_with(typed)).collect();
        let files = match self.files {
            Files::None if choices.is_empty() => Files::Perhaps,
            files => files,
        };
        let choices = choices.into_iter();
        words.extend(choices.map(|choice| (choice.clone(), String::new())));
        Next::Words { words, files }
    }
}

/// The option `name` is, of the innermost command that has it.
fn flag<'c>(path: &[&'c Command], name: &str) -> Option<&'c Flag> {
    path.iter().rev().enumerate().find_map(|(depth, command)| {
        (command.flags.iter())
            .filter(|flag| depth == 0 || flag.inherited == 1)
            .find(|flag| flag.names.iter().any(|known| known == name))
    })
}

/// Of options written as one, as in `-xf`, the last, unless one before it has the rest as its value.
fn bundled<'c>(path: &[&'c Command], word: &str) -> Option<&'c Flag> {
    let letters = word
        .strip_prefix('-')
        .filter(|rest| !rest.starts_with('-'))?;
    let mut letters = letters.chars().peekable();
    while let Some(letter) = letters.next() {
        let known = flag(path, &format!("-{letter}"));
        let is_last = letters.peek().is_none();
        if is_last || known.is_some_and(|flag| !flag.arguments.is_empty()) {
            return known.filter(|_| is_last);
        }
    }
    None
}

/// Whether the word after `word` is the value of an option, where `valued` are those that have one.
fn takes_next(valued: &[&str], word: &str) -> bool {
    if valued.contains(&word) || word.starts_with("--") {
        return valued.contains(&word);
    }
    let is_valued = |letter: char| valued.contains(&&*format!("-{letter}"));
    word.find(is_valued)
        .is_some_and(|at| word[at..].chars().nth(1).is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(line: &str) -> Option<(Vec<String>, Files)> {
        let (words, typed) = line.rsplit_once(' ').unwrap();
        let words: Vec<String> = words.split(' ').map(str::to_owned).collect();
        match Commands::default().wanted(&words, typed)? {
            Next::Command => Some((vec!["a command".into()], Files::None)),
            Next::Words { words, files } => {
                Some((words.into_iter().map(|(word, _)| word).collect(), files))
            }
        }
    }

    #[test]
    fn every_command_can_be_read() {
        assert!(INDEX.len() > 600);
        let commands = Commands::default();
        for name in INDEX.keys() {
            assert!(commands.read(name).is_some(), "{name}");
        }
    }

    #[test]
    fn subcommands_options_and_their_values_are_found() {
        let has = |line: &str, word: &str| wanted(line).unwrap().0.iter().any(|w| w == word);
        assert!(has("git ch", "checkout") && has("git ch", "cherry-pick"));
        assert!(!has("git ch", "commit"));
        assert!(has("git commit --am", "--amend"));
        // After a global option that takes a value.
        assert!(has("git -C folder ch", "checkout"));
        assert!(has("sudo git ch", "checkout"));
        assert!(has("/usr/bin/git ch", "checkout"));
        assert!(has("docker compose u", "up"));
        assert!(has("git archive --format t", "tar"));
        assert!(has("git archive --format=t", "tar"));
        assert!(!has("git commit -- --am", "--amend"));
        assert!(has("git commit -am message --am", "--amend"));
        assert!(has("find . -na", "-name"));
    }

    #[test]
    fn files_and_commands_are_told_apart() {
        assert_eq!(wanted("cat a").unwrap(), (vec![], Files::Any));
        assert_eq!(wanted("cat a b").unwrap(), (vec![], Files::Any));
        for line in [
            "git rm a",
            "git diff -- a",
            "python3 a",
            "touch a",
            "tar -xf a",
            "sed -i s/a/b/ a",
            "bun a",
        ] {
            let files = wanted(line).unwrap().1;
            assert!(matches!(files, Files::Any | Files::Perhaps), "{line}");
        }
        assert_eq!(wanted("git add a").unwrap().1, Files::Any);
        assert_eq!(wanted("cd a").unwrap().1, Files::Folders);
        assert_eq!(wanted("git li").unwrap().1, Files::None);
        assert_eq!(wanted("timeout a").unwrap(), (vec![], Files::None));
        for line in [
            "sudo gi",
            "env gi",
            "env A=1 gi",
            "xargs gi",
            "nohup gi",
            "timeout -s KILL 5 gi",
            "nice -n 5 gi",
            "sudo nice gi",
            "find . -exec gi",
            "which gi",
            "xargs -d , gi",
            "xargs -dn gi",
            "xargs -0n 1 gi",
            "xargs --replace gi",
            "sudo -Eu root gi",
            "xargs -d, gi",
            "xargs --max-args 1 gi",
        ] {
            assert_eq!(wanted(line).unwrap().0, ["a command"], "{line}");
        }
        assert_eq!(wanted("no-such-command a"), None);
    }
}
