//! Following `source` to other files.
//!
//! Bash works out a sourced path as it runs. This reads the paths that can be known without running
//! anything: literal ones, ones ShellCheck's directives name, and ones that start with a single
//! expansion and a slash, which is nearly always the script's own directory.

use std::path::{Path, PathBuf};

use lsp_types::Url;
use tree_sitter::Node;

use crate::document::{Document, Span};
use crate::shellcheck::directive::Directives;
use crate::syntax;

pub struct Source {
    /// The whole command.
    pub span: Span,
    pub target: Result<Url, &'static str>,
}

/// The argument of a source command, which says where the script is.
pub fn argument<'d>(document: &'d Document, source: &Source) -> Option<Node<'d>> {
    let span = source.span;
    let node = document
        .root()
        .descendant_for_point_range(span.start, span.end)?;
    std::iter::successors(Some(node), Node::parent)
        .find(|node| node.kind() == "command")?
        .named_child(1)
}

/// The path to write in a source command so that it still finds its script, after the script
/// that has the command moves from one of `folder` to the other and the one it sources goes to
/// `target`. None if it needs no change, or if what it is relative to is not known.
pub fn moved(
    document: &Document,
    source: &Source,
    folder: (&Path, &Path),
    root: Option<&Path>,
    target: &Path,
) -> Option<(Span, String)> {
    let argument = argument(document, source)?;
    let was = source.target.as_ref().ok()?.to_file_path().ok()?;
    let text = document.source(argument);
    let quoted = text.starts_with(['"', '\'']);
    let inside = if quoted { syntax::unquoted(text) } else { text };
    // What comes before the path proper: nothing, or one expansion for a folder.
    let written = match syntax::literal(argument, document.text()) {
        Some(_) => inside,
        None => {
            let (expansion, rest) = split_expansion(inside)?;
            debug_assert!(inside.starts_with(expansion));
            rest
        }
    };
    let prefix = &inside[..inside.len() - written.len()];
    let path = Path::new(written.trim_start_matches('/'));
    let text = if prefix.is_empty() && written.starts_with(['/', '~']) {
        if was == target {
            return None;
        }
        target.to_str()?.to_owned()
    } else {
        // Whichever folder makes the path work now is the one it is relative to.
        let base = if normal(&folder.0.join(path)) == was {
            folder.1
        } else {
            root.filter(|root| normal(&root.join(path)) == was)?
        };
        let relative = crate::completion::relative_path(base, target);
        let relative = match written.strip_prefix("./") {
            Some(_) if !relative.starts_with("..") => format!("./{relative}"),
            _ => relative,
        };
        let slash = if prefix.is_empty() { "" } else { "/" };
        format!("{prefix}{slash}{relative}")
    };
    if text == inside {
        return None;
    }
    let is_plain =
        |character: char| character.is_alphanumeric() || "_./-+@%:,~".contains(character);
    let rest = &text[prefix.len()..];
    let text = if quoted {
        if rest.contains(['"', '\'', '$', '`', '\\']) {
            return None;
        }
        format!(
            "{}{text}{}",
            &document.source(argument)[..1],
            &document.source(argument)[..1]
        )
    } else if rest.chars().all(is_plain) {
        text
    } else if rest.contains(['"', '$', '`', '\\']) {
        return None;
    } else {
        format!("\"{text}\"")
    };
    Some((Span::of(argument), text))
}

/// `$folder/a.sh`, `${folder}/a.sh` or `$(…)/a.sh` as its folder and `/a.sh`.
fn split_expansion(text: &str) -> Option<(&str, &str)> {
    let at = text
        .rfind(['}', ')'])
        .map_or_else(|| text.find('/'), |end| Some(end + 1))?;
    let (expansion, rest) = text.split_at(at);
    (expansion.starts_with('$') && rest.starts_with('/') && !rest.contains('$'))
        .then_some((expansion, rest))
}

pub fn find(document: &Document, uri: &Url, root: Option<&Path>) -> Vec<Source> {
    // Bats' `load` resolves as `source` does and may leave out `.bash`. Elsewhere it is an
    // ordinary name.
    let is_bats = uri.path().ends_with(".bats");
    let file = uri.to_file_path().ok();
    let folders: Vec<&Path> = file
        .as_deref()
        .and_then(Path::parent)
        .into_iter()
        .chain(root)
        .collect();
    let mut sources = Vec::new();
    syntax::walk(document.root(), |node, _| {
        if node.kind() == "command"
            && let Some(path) = sourced_path(node, is_bats, document)
        {
            let target = path
                .and_then(|path| resolve(&path, &folders, is_bats).ok_or("failed to resolve path"));
            sources.push(Source {
                span: Span::of(node),
                target,
            });
        }
        true
    });
    sources
}

/// The path a command sources; none if it is not a source command, or a directive says to ignore it.
fn sourced_path(
    command: Node,
    is_bats: bool,
    document: &Document,
) -> Option<Result<String, &'static str>> {
    let name = command
        .named_child(0)
        .filter(|name| name.kind() == "command_name")?;
    let argument = command.named_child(1)?;
    if !matches!(document.source(name), "source" | ".")
        && !(is_bats && document.source(name) == "load")
    {
        return None;
    }

    // In `source a && source b`, a directive above belongs to the first command of the list.
    let mut first = command;
    while let Some(list) = first
        .parent()
        .filter(|list| list.kind() == "list" && list.named_child(0) == Some(first))
    {
        first = list;
    }
    if let Some(comment) = first.prev_sibling().filter(|node| node.kind() == "comment") {
        let directives = Directives::parse(document.source(comment));
        match directives.source {
            Some(path) if path == "/dev/null" => return None,
            Some(path) => return Some(Ok(path)),
            // "Not following", which whoever disabled it knows about.
            None if directives.disables(1091) => return None,
            None => {}
        }
        if let Some(folder) = directives
            .source_path
            .filter(|folder| folder != "SCRIPTDIR")
            && argument.kind() == "word"
        {
            return Some(Ok(format!("{folder}/{}", document.source(argument))));
        }
    }

    let path =
        syntax::literal(argument, document.text()).or_else(|| after_expansion(argument, document));
    Some(path.ok_or("non-constant source not supported"))
}

/// `"$directory/lib.sh"` as `./lib.sh`: what follows an expansion the path begins with.
fn after_expansion(argument: Node, document: &Document) -> Option<String> {
    let (first, rest) = match argument.kind() {
        "concatenation" => {
            let mut parts = syntax::named_children(argument).into_iter();
            (parts.next()?, parts.collect())
        }
        _ => (argument, Vec::new()),
    };
    // `$(dirname "$0")` and its like as well as a variable that holds the same.
    let is_folder =
        |node: Node| syntax::is_expansion(node) || node.kind() == "command_substitution";
    let mut path = if is_folder(first) {
        String::new()
    } else {
        let mut parts = syntax::named_children(first).into_iter();
        let expansion = parts.next().filter(|part| is_folder(*part))?;
        if first.kind() != "string" || parts.any(|part| part.kind() != "string_content") {
            return None;
        }
        syntax::unquoted(document.source(first))
            .strip_prefix(document.source(expansion))?
            .to_owned()
    };
    for part in rest {
        path.push_str(&syntax::literal(part, document.text())?);
    }
    path.starts_with('/').then(|| format!(".{path}"))
}

fn resolve(path: &str, folders: &[&Path], is_bats: bool) -> Option<Url> {
    let path = untilde(path);
    let candidates = |path: PathBuf| {
        let mut with_extension = path.clone().into_os_string();
        with_extension.push(".bash");
        std::iter::once(path).chain(is_bats.then(|| PathBuf::from(with_extension)))
    };
    let found = if path.is_absolute() {
        candidates(path).find(|path| path.exists())
    } else {
        folders
            .iter()
            .flat_map(|folder| candidates(folder.join(&path)))
            .find(|path| path.exists())
    }?;
    Url::from_file_path(normal(&found)).ok()
}

/// `path` without `.` and `..`, so that one file has one URI.
fn normal(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normal.pop();
            }
            part => normal.push(part),
        }
    }
    normal
}

pub fn untilde(path: &str) -> PathBuf {
    match path
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
    {
        Some(rest) => std::env::home_dir()
            .unwrap_or_default()
            .join(rest.trim_start_matches('/')),
        None => PathBuf::from(path),
    }
}
