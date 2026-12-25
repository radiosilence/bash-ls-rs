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
    let mut path = if syntax::is_expansion(first) {
        String::new()
    } else {
        let mut parts = syntax::named_children(first).into_iter();
        let expansion = parts.next().filter(|part| syntax::is_expansion(*part))?;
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
