//! What can be typed at a position.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Documentation, InsertTextFormat,
    MarkupContent, MarkupKind, Position, Range, TextEdit, Url,
};
use serde::{Deserialize, Serialize};
use tree_sitter::Point;

use crate::checks;
use crate::commands::{Commands, Files, Next};
use crate::declarations::{Kind, Symbol};
use crate::document::Document;
use crate::mise::{self, Tasks, Wanted};
use crate::sourcing;
use crate::tasks;
use crate::typing::{self, Place, Typing};
use crate::values;
use crate::words::{self, Programs};
use crate::workspace::{self, Workspace};

/// What an item is, sent with it so that its documentation can be looked up if it is asked for.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Builtin,
    Program,
    Reserved,
    Symbol,
    Snippet,
    Option,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Data {
    pub source: Source,
}

/// Builtins that are given the names of variables.
const TAKES_NAMES: [&str; 11] = [
    "declare",
    "export",
    "getopts",
    "let",
    "local",
    "mapfile",
    "read",
    "readarray",
    "readonly",
    "typeset",
    "unset",
];

/// Variables that bash or whatever starts it sets.
const VARIABLES: [&str; 28] = [
    "BASHPID",
    "BASH_REMATCH",
    "BASH_SOURCE",
    "BASH_VERSION",
    "EDITOR",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "EUID",
    "FUNCNAME",
    "HOME",
    "HOSTNAME",
    "IFS",
    "LANG",
    "LINENO",
    "OLDPWD",
    "OSTYPE",
    "PATH",
    "PIPESTATUS",
    "PPID",
    "PWD",
    "RANDOM",
    "REPLY",
    "SECONDS",
    "SHELL",
    "TERM",
    "TMPDIR",
    "UID",
    "USER",
];

/// More files than this are not worth showing: the editor asks again once more is typed.
const MOST_FILES: usize = 1000;

/// An option being typed, whose completions take a program to find.
pub struct Options {
    pub command: String,
    pub word: String,
    range: Range,
}

/// A path being typed, whose completions are on a disk that can be slow.
pub struct Paths {
    folders: Vec<PathBuf>,
    begins: String,
    quoted: bool,
    only: Files,
    range: Range,
}

#[derive(Default)]
pub struct Completions {
    pub items: Vec<CompletionItem>,
    pub options: Option<Options>,
    pub paths: Option<Paths>,
    /// Whether there is more to offer once more is typed.
    pub is_partial: bool,
}

fn item(label: &str, kind: CompletionItemKind, source: Source) -> CompletionItem {
    CompletionItem {
        label: label.to_owned(),
        kind: Some(kind),
        data: serde_json::to_value(Data { source }).ok(),
        ..CompletionItem::default()
    }
}

pub fn complete(
    workspace: &Workspace,
    (programs, commands): (&Programs, &Commands),
    snippets: bool,
    uri: &Url,
    position: Position,
    is_bash: bool,
) -> Completions {
    let Some(document) = workspace.document(uri) else {
        return Completions::default();
    };
    if let Some(items) = tasks_wanted(uri, document, position) {
        return Completions {
            items,
            ..Completions::default()
        };
    }
    let point = document.point(position);
    let Some(Typing { start, place }) = typing::at(document, point) else {
        return Completions::default();
    };
    let line = document.line(point.row).unwrap_or_default();
    let typed = line.get(start..point.column).unwrap_or_default();
    let rest = line.get(point.column..).unwrap_or_default();
    if typed.is_empty() && rest.starts_with(|next: char| !" )}\"'`;".contains(next)) {
        return Completions::default();
    }
    // `{` asks for completions because of `${`.
    if typed == "{" {
        return Completions::default();
    }

    let mut items = compared(workspace, uri, document, position);
    let declared = |kinds: &[Kind], after: Option<&str>| {
        let mut declarations = workspace.declarations(uri, position);
        declarations
            .retain(|(_, symbol)| kinds.contains(&symbol.kind) && symbol.name.starts_with(typed));
        let declarations = distinct(declarations, uri).into_iter();
        let items = declarations.map(|(from, symbol)| CompletionItem {
            documentation: (from != *uri)
                .then(|| describe(workspace, uri, &from, &symbol))
                .flatten()
                .map(Documentation::MarkupContent),
            sort_text: after.map(|after| format!("{after}{}", symbol.name)),
            ..item(
                &symbol.name,
                match symbol.kind {
                    Kind::Function => CompletionItemKind::FUNCTION,
                    Kind::Variable => CompletionItemKind::VARIABLE,
                },
                Source::Symbol,
            )
        });
        items.collect::<Vec<_>>()
    };
    // bash-language-server offers nothing here, which the order these are given tells the tests.
    let unasked = (typed.is_empty() && place != Place::Variable).then_some("");
    let ready = |items| Completions {
        items,
        ..Completions::default()
    };
    let paths = |typed, quoted, only| paths(workspace, uri, document, (point, typed), quoted, only);
    let (words, quoted) = match place {
        Place::Variable | Place::Arithmetic => {
            items.extend(declared(&[Kind::Variable], unasked));
            let known: HashSet<String> = items.iter().map(|item| item.label.clone()).collect();
            let set = VARIABLES
                .iter()
                .filter(|name| name.starts_with(typed) && !known.contains(**name));
            items.extend(set.map(|name| CompletionItem {
                sort_text: Some(format!("~{name}")),
                ..item(name, CompletionItemKind::CONSTANT, Source::Option)
            }));
            return ready(items);
        }
        Place::Value { quoted } => {
            return Completions {
                paths: paths(typed, quoted, Files::Any),
                ..ready(items)
            };
        }
        Place::Command { quoted } => (Vec::new(), quoted),
        Place::Argument { words, quoted } => (words, quoted),
    };
    // A function of the script's own goes before a program of the same name.
    let is_own = words.first().is_some_and(|name| {
        let declarations = workspace.declarations(uri, position);
        (declarations.iter())
            .any(|(_, symbol)| symbol.kind == Kind::Function && symbol.name == *name)
    });
    let wanted = if is_own {
        None
    } else {
        commands.wanted(&words, typed)
    };
    if wanted == Some(Next::Command) {
        // Its patterns look like commands.
        if !items.is_empty() {
            return ready(items);
        }
        if typed.contains('/') {
            return Completions {
                paths: paths(typed, quoted, Files::Any),
                ..ready(items)
            };
        }
        // Setting a variable begins with its name.
        let kinds = [Kind::Function, Kind::Variable];
        let kinds = &kinds[..if typed.is_empty() { 1 } else { 2 }];
        items.extend(declared(kinds, unasked));
        if !typed.is_empty() {
            let before = Point {
                column: point.column - 1,
                ..point
            };
            let known: HashSet<String> = items.iter().map(|item| item.label.clone()).collect();
            let others = unsourced(workspace, uri, before, typed, is_bash);
            items.extend((others.into_iter()).filter(|item| !known.contains(&item.label)));
        }
        items.extend(shell_words(programs, snippets, typed));
        return Completions {
            is_partial: typed.is_empty(),
            ..ready(items)
        };
    }

    let name = words.first().map(String::as_str).unwrap_or_default();
    let names_variable = match name {
        "for" | "select" => words.len() == 1,
        "printf" | "test" | "[" | "[[" => words.last().is_some_and(|word| word == "-v"),
        _ => TAKES_NAMES.contains(&name),
    };
    if ["case", "for", "select"].contains(&name) && words.len() == 2 {
        if "in".starts_with(typed) {
            items.push(CompletionItem {
                sort_text: Some("in".into()),
                ..item("in", CompletionItemKind::KEYWORD, Source::Reserved)
            });
        }
        return ready(items);
    }
    if names_variable && !is_own && !typed.starts_with('-') {
        // bash-language-server knows no variable here either.
        let after = ["for", "let", "select"].contains(&name).then_some("");
        items.extend(declared(&[Kind::Variable], unasked.or(after)));
        return ready(items);
    }
    let range = |typed: &str| {
        let start = Point {
            column: point.column - typed.len(),
            ..point
        };
        Range::new(document.position(start), position)
    };
    // The value of `--name=value` is a word of its own.
    let value = typed
        .split_once('=')
        .filter(|_| typed.starts_with('-'))
        .map_or(typed, |(_, value)| value);
    let mut only = Files::Any;
    if let Some(Next::Words { words, files }) = wanted {
        only = files;
        let known: HashSet<String> = items.iter().map(|item| item.label.clone()).collect();
        let words = words.into_iter().filter(|(word, _)| !known.contains(word));
        items.extend(words.map(|(word, said)| CompletionItem {
            detail: (!said.is_empty()).then_some(said),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                range(value),
                word.clone(),
            ))),
            ..item(&word, CompletionItemKind::CONSTANT, Source::Option)
        }));
    }
    if typed.starts_with('-') && value.len() == typed.len() {
        let options = items.is_empty().then(|| Options {
            command: name.to_owned(),
            word: typed.to_owned(),
            range: range(typed),
        });
        return Completions {
            options,
            ..ready(items)
        };
    }
    if only == Files::Perhaps && value.is_empty() {
        only = Files::None;
    }
    if only == Files::None && value.contains('/') {
        only = Files::Any;
    }
    if !typed.is_empty() {
        items.extend(declared(&[Kind::Function], Some("~")));
    }
    Completions {
        paths: paths(value, quoted, only),
        ..ready(items)
    }
}

/// What the shell itself knows and the programs there are, after what the scripts declare.
fn shell_words(programs: &Programs, snippets: bool, typed: &str) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let mut offer = |word: &str, kind, source, rank| {
        items.push(CompletionItem {
            sort_text: Some(format!("~{rank}{word}")),
            ..item(word, kind, source)
        });
    };
    let is_wanted = |word: &&str| word.starts_with(typed);
    // A snippet that begins with one says more.
    let begins_snippet =
        |word: &&str| snippets && SNIPPETS.iter().any(|snippet| snippet.label == **word);
    let reserved = words::RESERVED.iter().copied().filter(is_wanted);
    for word in reserved.filter(|word| !begins_snippet(word)) {
        offer(word, CompletionItemKind::KEYWORD, Source::Reserved, 1);
    }
    for word in words::BUILTINS.iter().copied().filter(is_wanted) {
        offer(word, CompletionItemKind::FUNCTION, Source::Builtin, 1);
    }
    // There are thousands, which says nothing until something is typed.
    if !typed.is_empty() {
        for word in programs.all().iter().map(String::as_str) {
            if is_wanted(&word) && !words::BUILTINS.contains(&word) {
                offer(word, CompletionItemKind::FUNCTION, Source::Program, 3);
            }
        }
    }
    if snippets {
        let wanted = SNIPPETS
            .iter()
            .filter(|snippet| is_wanted(&snippet.label.as_str()));
        items.extend(wanted.map(|snippet| CompletionItem {
            sort_text: Some(format!("~2{}", snippet.label)),
            ..snippet.item()
        }));
    }
    items
}

/// Where the files are that `typed` begins the path of. A script is most often run from its own
/// folder or from the top of its project, so a path is looked for from both.
fn paths(
    workspace: &Workspace,
    uri: &Url,
    document: &Document,
    (point, typed): (Point, &str),
    quoted: bool,
    only: Files,
) -> Option<Paths> {
    if only == Files::None
        || typed.starts_with('-')
        || typed.contains(['$', '`', '\\', '"', '\'', '*'])
    {
        return None;
    }
    let begins = typed.rsplit('/').next().unwrap_or_default();
    let folder = &typed[..typed.len() - begins.len()];
    if quoted && folder.starts_with('~') {
        return None;
    }
    let script = uri.to_file_path().ok();
    let own = script.as_deref().and_then(Path::parent);
    let mut roots: Vec<&Path> = own.into_iter().chain(workspace.root()).collect();
    if folder.starts_with(['/', '~']) {
        roots = vec![Path::new("/")];
    }
    roots.dedup();
    let start = Point {
        column: point.column - begins.len(),
        ..point
    };
    Some(Paths {
        folders: (roots.iter())
            .map(|root| root.join(sourcing::untilde(folder)))
            .collect(),
        begins: begins.to_owned(),
        quoted,
        only,
        range: Range::new(document.position(start), document.position(point)),
    })
}

impl Paths {
    /// The files, and whether there are more. Reads the disk.
    pub fn items(&self) -> (Vec<CompletionItem>, bool) {
        let begins = &self.begins;
        let mut found = BTreeMap::new();
        let mut is_partial = false;
        for folder in &self.folders {
            let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
            for entry in entries {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if !name.starts_with(begins)
                    || (name.starts_with('.') && !begins.starts_with('.'))
                    || name.contains(char::is_control)
                {
                    continue;
                }
                if found.len() == MOST_FILES {
                    is_partial = true;
                    break;
                }
                let is_folder = match entry.file_type() {
                    // Followed, as a link to a folder is one.
                    Ok(kind) if kind.is_symlink() => entry.path().is_dir(),
                    kind => kind.is_ok_and(|kind| kind.is_dir()),
                };
                if is_folder || self.only != Files::Folders {
                    found.entry(name).or_insert(is_folder);
                }
            }
        }
        let items = found.into_iter().filter_map(|(name, is_folder)| {
            let is_plain =
                |character: char| character.is_alphanumeric() || "_-./:@%+,".contains(character);
            let text = if self.quoted {
                (!name.contains(['$', '`', '\\', '"', '\''])).then(|| name.clone())?
            } else {
                name.chars()
                    .flat_map(|character| {
                        (!is_plain(character))
                            .then_some('\\')
                            .into_iter()
                            .chain([character])
                    })
                    .collect()
            };
            let kind = if is_folder {
                CompletionItemKind::FOLDER
            } else {
                CompletionItemKind::FILE
            };
            Some(CompletionItem {
                sort_text: Some(format!("}}{name}")),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(self.range, text))),
                ..item(&name, kind, Source::Option)
            })
        });
        (items.collect(), is_partial)
    }
}

/// The values of the variable that what is typed is compared to.
fn compared(
    workspace: &Workspace,
    uri: &Url,
    document: &Document,
    position: Position,
) -> Vec<CompletionItem> {
    let point = document.point(position);
    let Some((variable, start)) = values::compared(document, point) else {
        return Vec::new();
    };
    let typed = document
        .line(point.row)
        .and_then(|line| line.get(start.column..point.column))
        .unwrap_or_default();
    let is_quoted = document
        .line(point.row)
        .and_then(|line| line.get(..start.column))
        .is_some_and(|line| line.ends_with(['"', '\'']));
    let range = Range::new(document.position(start), position);
    values::of(workspace, uri, variable)
        .into_iter()
        .flatten()
        .filter(|value| !value.is_empty() && value.starts_with(typed))
        .filter_map(|value| {
            let is_word = |character: char| {
                character.is_ascii_alphanumeric() || "_-./:@%+,".contains(character)
            };
            let text = if value.chars().all(is_word) {
                value.clone()
            } else if value.contains(['"', '\'', '$', '`', '\\', '\n']) {
                return None;
            } else if is_quoted {
                value.clone()
            } else {
                format!("\"{value}\"")
            };
            Some(CompletionItem {
                sort_text: Some(format!("!{value}")),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, text))),
                ..item(&value, CompletionItemKind::ENUM_MEMBER, Source::Symbol)
            })
        })
        .collect()
}

/// The names of mise's tasks after `mise run`, or the flags of the one that is named.
fn tasks_wanted(uri: &Url, document: &Document, position: Position) -> Option<Vec<CompletionItem>> {
    let point = document.point(position);
    let line = document.line(point.row)?.get(..point.column)?;
    let wanted = mise::wanted(line)?;
    let tasks = Tasks::of(&uri.to_file_path().ok()?).named;
    let (Wanted::Task(typed) | Wanted::Flag { typed, .. }) = wanted;
    let start = Point {
        row: point.row,
        column: point.column - typed.len(),
    };
    let range = Range::new(document.position(start), position);
    let offer = |name: &str, detail: Option<&str>| CompletionItem {
        detail: detail.map(str::to_owned),
        text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
            range,
            name.to_owned(),
        ))),
        ..item(name, CompletionItemKind::FUNCTION, Source::Symbol)
    };
    let found: Vec<CompletionItem> = match wanted {
        Wanted::Task(typed) => tasks
            .iter()
            .filter(|(name, _)| name.starts_with(typed))
            .map(|(name, task)| offer(name, task.description.as_deref()))
            .collect(),
        Wanted::Flag { task, typed } => (tasks.get(task)?.flags().iter())
            .filter(|(flag, _)| flag.starts_with(typed))
            .map(|(flag, said)| offer(flag, Some(said)))
            .collect(),
    };
    (!found.is_empty()).then_some(found)
}

/// The functions of scripts that `uri` does not source yet, each with the line that would.
fn unsourced(
    workspace: &Workspace,
    uri: &Url,
    point: Point,
    word: &str,
    is_bash: bool,
) -> Vec<CompletionItem> {
    let Some((uri, script)) = workspace.entry(uri) else {
        return Vec::new();
    };
    let document = &script.document;
    let is_command = document
        .node_at(point)
        .and_then(|node| node.parent())
        .is_some_and(|parent| parent.kind() == "command_name");
    if !is_command || checks::is_hosted(uri) {
        return Vec::new();
    }
    let Some(place) = checks::place(document, point) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (library, symbol) in
        checks::libraries(workspace, uri, is_bash, |name| name.starts_with(word))
    {
        if let Some((span, line)) = checks::source_line(&place, uri, library, is_bash) {
            found.push(CompletionItem {
                detail: Some(format!("source {}", relative(uri, library))),
                documentation: describe(workspace, uri, library, symbol)
                    .map(Documentation::MarkupContent),
                // After what the script can call already.
                sort_text: Some(format!("~0{}", symbol.name)),
                additional_text_edits: Some(vec![TextEdit::new(document.range(span), line)]),
                ..item(&symbol.name, CompletionItemKind::FUNCTION, Source::Symbol)
            });
        }
    }
    found
}

impl Options {
    /// Blocks while bash-completion works it out.
    pub fn items(&self) -> Vec<CompletionItem> {
        words::options(&self.command, &self.word)
            .into_iter()
            .map(|option| CompletionItem {
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                    self.range,
                    option.clone(),
                ))),
                ..item(&option, CompletionItemKind::CONSTANT, Source::Option)
            })
            .collect()
    }
}

/// One declaration of each name and kind, preferring those of `uri`.
pub fn distinct(mut declarations: Vec<(Url, Symbol)>, uri: &Url) -> Vec<(Url, Symbol)> {
    declarations.sort_by_key(|(from, _)| from != uri);
    let mut seen = HashSet::new();
    declarations.retain(|(_, symbol)| seen.insert((symbol.name.clone(), symbol.kind)));
    declarations
}

/// Where a symbol is declared, and the comment above it.
pub fn describe(
    workspace: &Workspace,
    uri: &Url,
    from: &Url,
    symbol: &Symbol,
) -> Option<MarkupContent> {
    let document = workspace.document(from)?;
    let kind = match symbol.kind {
        Kind::Function => "Function",
        Kind::Variable => "Variable",
    };
    let row = symbol.span.start.row;
    let place = if from == uri {
        format!("on line {}", row + 1)
    } else {
        format!("in {}", relative(uri, from))
    };
    let argument = document.line(row).and_then(tasks::usage);
    let comment = argument
        .map(str::to_owned)
        .or_else(|| workspace::comment_above(document, row))
        .map(|comment| format!("\n\n```txt\n{comment}\n```"))
        .unwrap_or_default();
    Some(markdown(format!(
        "{kind}: **{}** - *defined {place}*{comment}",
        symbol.name
    )))
}

pub fn markdown(value: String) -> MarkupContent {
    MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    }
}

pub fn manual(page: &str) -> MarkupContent {
    markdown(format!("``` man\n{page}\n```"))
}

/// The path to `to` from the folder `from` is in.
pub fn relative(from: &Url, to: &Url) -> String {
    match to.to_file_path() {
        Ok(path) if from.to_file_path().is_ok() => relative_to(from, &path),
        _ => to.to_string(),
    }
}

pub fn relative_to(from: &Url, to: &Path) -> String {
    let from = from.to_file_path().unwrap_or_default();
    relative_path(from.parent().unwrap_or(Path::new("/")), to)
}

pub fn relative_path(folder: &Path, to: &Path) -> String {
    let shared = folder
        .components()
        .zip(to.components())
        .take_while(|(from, to)| from == to)
        .count();
    let up = folder
        .components()
        .skip(shared)
        .map(|_| Path::new("..").as_os_str());
    let down = to.components().skip(shared).map(|part| part.as_os_str());
    up.chain(down)
        .collect::<std::path::PathBuf>()
        .display()
        .to_string()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Snippet {
    label: String,
    documentation: String,
    insert_text: String,
}

static SNIPPETS: LazyLock<Vec<Snippet>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("snippets.json"))
        .expect("a test reads the snippets this binary holds")
});

impl Snippet {
    fn item(&self) -> CompletionItem {
        let documentation = format!(
            "{}\n\n```bash\n{}\n```",
            self.documentation, self.insert_text
        );
        CompletionItem {
            documentation: Some(Documentation::MarkupContent(markdown(documentation))),
            insert_text: Some(self.insert_text.clone()),
            insert_text_format: Some(InsertTextFormat::SNIPPET),
            ..item(&self.label, CompletionItemKind::SNIPPET, Source::Snippet)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_snippets_can_be_read() {
        assert!(SNIPPETS.iter().any(|snippet| snippet.label == "if"));
    }

    #[test]
    fn a_relative_path_climbs_out_of_the_folder() {
        let url = |path: &str| Url::from_file_path(path).unwrap();
        assert_eq!(relative(&url("/a/b/x.sh"), &url("/a/b/y z.sh")), "y z.sh");
        assert_eq!(
            relative(&url("/a/b/c/x.sh"), &url("/a/d/y.sh")),
            "../../d/y.sh"
        );
    }
}
