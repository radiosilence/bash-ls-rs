//! What can be typed at a position.

use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionTextEdit, Documentation, InsertTextFormat,
    MarkupContent, MarkupKind, Position, Range, TextEdit, Url,
};
use serde::{Deserialize, Serialize};
use tree_sitter::Point;

use crate::checks;
use crate::declarations::{Kind, Symbol};
use crate::document::Document;
use crate::mise::{self, Tasks, Wanted};
use crate::tasks;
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

/// An option being typed, whose completions take a program to find.
pub struct Options {
    pub command: String,
    pub word: String,
    range: Range,
}

pub struct Completions {
    pub items: Vec<CompletionItem>,
    pub options: Option<Options>,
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
    programs: &Programs,
    snippets: bool,
    uri: &Url,
    position: Position,
    is_bash: bool,
) -> Completions {
    let nothing = Completions {
        items: Vec::new(),
        options: None,
    };
    let Some(document) = workspace.document(uri) else {
        return nothing;
    };
    if let Some(items) = tasks_wanted(uri, document, position) {
        return Completions {
            items,
            options: None,
        };
    }
    // The word being typed ends before the cursor.
    let before = document.point(Position::new(
        position.line,
        position.character.saturating_sub(1),
    ));
    let point = document.point(position);
    let word = workspace::word_at(document, before);
    match word.as_deref() {
        // `{` asks for completions because of `${`.
        Some(word) if word.starts_with('#') || word == "{" => return nothing,
        None => {
            let rest = document
                .line(point.row)
                .and_then(|line| line.get(point.column..))
                .unwrap_or_default();
            if !rest.is_empty() && !rest.starts_with(' ') {
                return nothing;
            }
        }
        Some(_) => {}
    }

    let expands = matches!(word.as_deref(), Some("$" | "${"));
    let mut items = compared(workspace, uri, document, position);
    if let Some(word) = &word {
        let mut declarations = workspace.declarations(uri, position);
        declarations.retain(|(_, symbol)| {
            if expands {
                symbol.kind == Kind::Variable
            } else {
                symbol.name.starts_with(word.as_str())
            }
        });
        items.extend(
            distinct(declarations, uri)
                .into_iter()
                .map(|(from, symbol)| {
                    let kind = match symbol.kind {
                        Kind::Function => CompletionItemKind::FUNCTION,
                        Kind::Variable => CompletionItemKind::VARIABLE,
                    };
                    CompletionItem {
                        documentation: (from != *uri)
                            .then(|| describe(workspace, uri, &from, &symbol))
                            .flatten()
                            .map(Documentation::MarkupContent),
                        ..item(&symbol.name, kind, Source::Symbol)
                    }
                }),
        );
    }
    if expands {
        return Completions {
            items,
            options: None,
        };
    }
    if let Some(word) = word.as_deref().filter(|word| !word.is_empty()) {
        let known: HashSet<String> = items.iter().map(|item| item.label.clone()).collect();
        let others = unsourced(workspace, uri, before, word, is_bash);
        items.extend(
            others
                .into_iter()
                .filter(|item| !known.contains(&item.label)),
        );
    }

    let wanted = |label: &&str| word.as_deref().is_none_or(|word| label.starts_with(word));
    let keywords = words::RESERVED.iter().copied().filter(wanted);
    items.extend(keywords.map(|word| item(word, CompletionItemKind::KEYWORD, Source::Reserved)));
    let builtins = words::BUILTINS.iter().copied().filter(wanted);
    items.extend(builtins.map(|word| item(word, CompletionItemKind::FUNCTION, Source::Builtin)));
    let programs = programs
        .all()
        .iter()
        .map(String::as_str)
        .filter(wanted)
        .filter(|word| !words::BUILTINS.contains(word));
    items.extend(programs.map(|word| item(word, CompletionItemKind::FUNCTION, Source::Program)));
    if snippets {
        items.extend(
            SNIPPETS
                .iter()
                .filter(|snippet| wanted(&snippet.label.as_str()))
                .map(Snippet::item),
        );
    }
    let options = word.filter(|word| word.starts_with('-')).and_then(|word| {
        let start = document.node_at(before)?.start_position();
        let command = workspace::command_at(document, before)?;
        Some(Options {
            command,
            word,
            range: Range::new(document.position(start), position),
        })
    });
    Completions { items, options }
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
                sort_text: Some(format!("~{}", symbol.name)),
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
