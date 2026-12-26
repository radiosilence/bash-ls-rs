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
}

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
            let command = self.read(name)?;
            let mut path = vec![&*command];
            let mut given = 0;
            let mut waiting: &[Argument] = &[];
            let mut only_arguments = false;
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
                        waiting = flag(&path, word).map_or(&[], |flag| &flag.arguments);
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
            return Some(match here.argument(given) {
                Some(argument) => argument.wanted(typed, found),
                None => Next::Words {
                    words: found,
                    files: Files::None,
                },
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
        words.extend(
            choices
                .filter(|choice| choice.starts_with(typed))
                .map(|choice| (choice.clone(), String::new())),
        );
        Next::Words {
            words,
            files: self.files,
        }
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
    }

    #[test]
    fn files_and_commands_are_told_apart() {
        assert_eq!(wanted("cat a").unwrap(), (vec![], Files::Any));
        assert_eq!(wanted("cat a b").unwrap(), (vec![], Files::Any));
        for line in ["sudo gi", "env gi", "env A=1 gi", "xargs gi"] {
            assert_eq!(wanted(line).unwrap().0, ["a command"], "{line}");
        }
        assert_eq!(wanted("no-such-command a"), None);
    }
}
