//! The tasks `mise run` can run from a script: those kept as files, and those in `mise.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lsp_types::{Position, Range};
use tree_sitter::Node;

use crate::document::Document;
use crate::functions;
use crate::syntax;
use crate::tasks::{self, FOLDERS};

/// The files mise reads in a project, and in each folder above it.
const CONFIGS: [&str; 14] = [
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    ".mise.local.toml",
    "mise/config.toml",
    ".mise/config.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
    "mise/config.local.toml",
    ".mise/config.local.toml",
    ".config/mise/config.local.toml",
    ".config/mise.local.toml",
    ".config/mise/mise.toml",
    ".config/mise/mise.local.toml",
];

/// The flags of `mise run` that take no value.
const BARE_FLAGS: [&str; 18] = [
    "-f",
    "--force",
    "-q",
    "--quiet",
    "-S",
    "--silent",
    "-n",
    "--dry-run",
    "-r",
    "--raw",
    "-v",
    "--verbose",
    "-y",
    "--yes",
    "--no-cache",
    "--no-timings",
    "--skip-deps",
    "--no-deps",
];

pub struct Task {
    pub path: PathBuf,
    /// Where it begins in that file.
    row: u32,
    pub description: Option<String>,
    /// What its usage says, a line each.
    usage: Vec<String>,
}

impl Task {
    pub fn range(&self) -> Range {
        let at = Position::new(self.row, 0);
        Range::new(at, at)
    }

    /// The flags it takes, as `--dry-run`, with what says so.
    pub fn flags(&self) -> Vec<(String, &str)> {
        let mut found = Vec::new();
        for said in &self.usage {
            if let Some(rest) = said.strip_prefix("flag ") {
                let rest = rest.trim_start().trim_start_matches('"');
                let written = rest.split('"').next().unwrap_or_default();
                let named = written
                    .split_whitespace()
                    .find(|word| word.starts_with("--") && word.len() > 2);
                if let Some(flag) = named.and_then(|word| word.split(['=', '[', '<']).next()) {
                    found.push((flag.to_owned(), said.as_str()));
                }
            }
        }
        found
    }
}

#[derive(Default)]
pub struct Tasks {
    /// By name, and by alias.
    pub named: BTreeMap<String, Task>,
    /// Whether these are all there are. More can come from an environment's own file, another
    /// repository or a template.
    pub complete: bool,
}

impl Tasks {
    /// Those a script can run, the nearest first where two share a name.
    pub fn of(script: &Path) -> Self {
        let mut tasks = Self {
            complete: true,
            ..Self::default()
        };
        for folder in script.ancestors().skip(1) {
            tasks.read(folder);
        }
        if let Some(home) = std::env::home_dir() {
            let global = home.join(".config/mise");
            tasks.read_folder(&global.join("tasks"), &global.join("tasks"));
            tasks.read_config(&global.join("config.toml"));
            tasks.read_config(&global.join("config.local.toml"));
            tasks.read_more(&global.join("conf.d"));
        }
        tasks
    }

    fn read(&mut self, folder: &Path) {
        for config in CONFIGS {
            self.read_config(&folder.join(config));
        }
        // Which environment's settings count is not known here.
        for (within, begins) in [
            ("", "mise."),
            ("", ".mise."),
            ("mise", "config."),
            (".mise", "config."),
            (".config", "mise."),
            (".config/mise", "config."),
            (".config/mise", "mise."),
        ] {
            let entries = std::fs::read_dir(folder.join(within));
            for entry in entries.into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_read = CONFIGS
                    .iter()
                    .any(|config| Path::new(within).join(&name) == Path::new(config));
                if name.starts_with(begins) && name.ends_with(".toml") && !is_read {
                    self.complete = false;
                }
            }
        }
        for more in ["mise/conf.d", ".mise/conf.d", ".config/mise/conf.d"] {
            self.read_more(&folder.join(more));
        }
        for tasks in FOLDERS {
            let tasks = folder.join(tasks);
            self.read_folder(&tasks, &tasks);
        }
    }

    fn read_more(&mut self, folder: &Path) {
        for config in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = config.path();
            if path.extension().is_some_and(|ending| ending == "toml") {
                self.read_config(&path);
            }
        }
    }

    fn add(&mut self, name: String, task: Task) {
        self.named.entry(name).or_insert(task);
    }

    fn read_folder(&mut self, root: &Path, folder: &Path) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            if path.is_dir() {
                // Deeper than anyone nests tasks, a link goes round.
                if path.components().count() < root.components().count() + 8 {
                    self.read_folder(root, &path);
                }
                continue;
            }
            if !is_executable(&path) {
                continue;
            }
            let Some(name) = name(root, &path) else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&path) else {
                // A program can be a task too.
                self.complete = false;
                continue;
            };
            let said = |marker: &str| {
                text.lines()
                    .filter_map(|line| tasks::marked(line, marker))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            let settings = said("MISE");
            let setting = |name: &str| {
                settings.iter().find_map(|line| {
                    let (key, value) = line.split_once('=')?;
                    (key.trim() == name).then(|| value.trim())
                })
            };
            // Other languages have other comments.
            self.complete &= !text.lines().any(|line| {
                ["//", "--", ";", "%"]
                    .iter()
                    .filter_map(|comment| line.trim_start().strip_prefix(comment))
                    .any(|said| {
                        said.trim_start()
                            .trim_start_matches('[')
                            .starts_with("MISE")
                    })
            });
            for alias in ["alias", "aliases"]
                .into_iter()
                .filter_map(setting)
                .flat_map(|names| names.split(','))
            {
                let alias = alias.trim_matches(|character| "[]\"' ".contains(character));
                self.add(alias.to_owned(), self::task(&path, None, Vec::new()));
            }
            let description = setting("description").map(|text| text.trim_matches('"').to_owned());
            self.add(name, self::task(&path, description, said("USAGE")));
        }
    }

    fn read_config(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(config) = text.parse::<toml::Table>() else {
            self.complete = false;
            return;
        };
        // Any of these can bring tasks from elsewhere.
        if ["task_config", "task_templates", "monorepo_root", "plugins"]
            .iter()
            .any(|key| config.contains_key(*key))
        {
            self.complete = false;
        }
        let Some(tasks) = config.get("tasks").and_then(toml::Value::as_table) else {
            return;
        };
        for (name, says) in tasks {
            let field = |field: &str| says.get(field);
            let string = |name| field(name).and_then(toml::Value::as_str).map(str::to_owned);
            let row = row(&text, name);
            let aliases = match field("alias") {
                Some(toml::Value::String(alias)) => vec![alias.clone()],
                Some(toml::Value::Array(aliases)) => (aliases.iter())
                    .filter_map(|alias| alias.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            };
            let usage = string("usage").unwrap_or_default();
            let usage = usage.lines().map(|line| line.trim().to_owned()).collect();
            let description = string("description");
            for alias in aliases {
                let task = task(path, description.clone(), Vec::new());
                self.add(alias, Task { row, ..task });
            }
            let task = task(path, description, usage);
            self.add(name.clone(), Task { row, ..task });
        }
    }
}

fn task(path: &Path, description: Option<String>, usage: Vec<String>) -> Task {
    Task {
        path: path.to_owned(),
        row: 0,
        description,
        usage,
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    true
}

/// `web:dev` for `web/dev.sh`, and `web` for `web/_default`.
fn name(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?.with_extension("");
    let mut parts: Vec<&str> = relative
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<_>>()?;
    if parts.last() == Some(&"_default") {
        parts.pop();
    }
    (!parts.is_empty()).then(|| parts.join(":"))
}

/// The line of a `mise.toml` that begins a task.
fn row(text: &str, name: &str) -> u32 {
    let quoted = format!("\"{name}\"");
    let begins = |line: &str| {
        let line = line.trim_start();
        [name, &quoted].iter().any(|name| {
            let table = line
                .strip_prefix("[tasks.")
                .and_then(|rest| rest.strip_prefix(name));
            let key = line
                .strip_prefix("tasks.")
                .unwrap_or(line)
                .strip_prefix(name);
            table.is_some_and(|rest| rest.starts_with(']'))
                || key.is_some_and(|rest| rest.trim_start().starts_with(['=', '.']))
        })
    };
    // A tool can have a task's name, above `[tasks]`.
    let table = text.lines().position(|line| line.trim() == "[tasks]");
    let header = text
        .lines()
        .position(|line| line.trim_start().starts_with('[') && begins(line));
    let row = header.or_else(|| {
        let skipped = table.unwrap_or_default();
        text.lines()
            .skip(skipped)
            .position(begins)
            .map(|row| row + skipped)
    });
    row.and_then(|row| row.try_into().ok()).unwrap_or_default()
}

/// The argument that names the task a command runs.
pub fn named<'t>(command: Node<'t>, document: &Document) -> Option<Node<'t>> {
    if document.source(functions::command_name(command)?) != "mise" {
        return None;
    }
    let arguments = functions::arguments(command);
    let (runs, rest) = arguments.split_first()?;
    if !matches!(document.source(*runs), "run" | "r") {
        return None;
    }
    let task = *rest
        .iter()
        .find(|argument| !BARE_FLAGS.contains(&document.source(**argument)))?;
    let name = syntax::literal(task, document.text())?;
    // `//` names a task of another project.
    let is_name = !name.starts_with(['-', '/', ':']) && !name.contains(['*', '?', '{', '[']);
    is_name.then_some(task)
}

/// What a `mise run` that ends at the cursor wants next.
#[derive(Debug, PartialEq)]
pub enum Wanted<'l> {
    /// The rest of a task's name.
    Task(&'l str),
    /// The rest of a flag of this task.
    Flag { task: &'l str, typed: &'l str },
}

pub fn wanted(line: &str) -> Option<Wanted<'_>> {
    let command = line.rsplit([';', '|', '&', '(', '`']).next()?.trim_start();
    let typed = command
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or_default();
    let mut words = command[..command.len() - typed.len()]
        .split_whitespace()
        .skip_while(|word| {
            matches!(
                *word,
                "if" | "then" | "do" | "else" | "!" | "exec" | "while"
            )
        });
    if words.next()? != "mise" || !matches!(words.next()?, "run" | "r") {
        return None;
    }
    match words.find(|word| !BARE_FLAGS.contains(word)) {
        None if typed.starts_with('-') => None,
        None => Some(Wanted::Task(typed)),
        Some(task) if typed.starts_with('-') && !task.starts_with('-') => {
            Some(Wanted::Flag { task, typed })
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_is_named_after_its_path() {
        for (path, expected) in [
            ("build.sh", "build"),
            ("a.b.sh", "a.b"),
            ("web/dev", "web:dev"),
            ("web/_default", "web"),
        ] {
            let root = Path::new("/p/mise-tasks");
            assert_eq!(name(root, &root.join(path)).as_deref(), Some(expected));
        }
    }

    #[test]
    fn what_a_line_wants_depends_on_what_it_has() {
        for (line, expected) in [
            ("mise run ", Some(Wanted::Task(""))),
            ("  x=1; mise run web:d", Some(Wanted::Task("web:d"))),
            ("if mise r -q bu", Some(Wanted::Task("bu"))),
            (
                "mise run release --dr",
                Some(Wanted::Flag {
                    task: "release",
                    typed: "--dr",
                }),
            ),
            ("mise run release 1", None),
            ("mise run -C site bu", None),
            ("mise install no", None),
            ("mise run", None),
        ] {
            assert_eq!(wanted(line), expected, "{line}");
        }
    }

    #[test]
    fn a_task_in_a_configuration_begins_where_it_is_named() {
        let text = "[tools]\nlint = '1'\n[tasks]\nlint = 'x'\n'c' = 1\n\"a:b\" = 'y'\n[tasks.web]\nrun = 'z'\n[tasks.\"x:y\"]\n";
        for (name, expected) in [("lint", 3), ("a:b", 5), ("web", 6), ("x:y", 8)] {
            assert_eq!(row(text, name), expected, "{name}");
        }
    }
}
