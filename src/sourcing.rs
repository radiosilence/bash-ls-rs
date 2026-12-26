//! Following `source` to other files.
//!
//! Bash works out a sourced path as it runs. This reads the paths that can be known without running
//! anything: literal ones, ones ShellCheck's directives name, and ones that start with a single
//! expansion and a slash, which is nearly always the script's own directory.

use std::path::{Path, PathBuf};

use lsp_types::Url;
use tree_sitter::Node;

use crate::document::{Document, Span};
use crate::functions;
use crate::shellcheck::directive::Directives;
use crate::{syntax, tasks};

pub struct Source {
    /// The whole command.
    pub span: Span,
    pub target: Result<Url, &'static str>,
    /// Where a `source=` directive names the script, if one does.
    directive: Place,
}

/// Where a directive has a path, in bytes.
type Place = Option<std::ops::Range<usize>>;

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

/// How a script moves: the folder it leaves, the one it goes to, and whether another sources it,
/// which makes `$0` that other one.
pub struct Move<'p> {
    pub from: &'p Path,
    pub to: &'p Path,
    pub is_sourced: bool,
}

/// The edits to a source command, and to a directive above it, that keep them finding their
/// script once it is at `target`. A path is left out if it needs no change, or if what it is
/// relative to is not known.
pub fn moved(
    document: &Document,
    source: &Source,
    script: &Move,
    root: Option<&Path>,
    target: &Path,
) -> Vec<(Span, String)> {
    let directive = source.directive.clone().map(|bytes| Written {
        bytes,
        folder: Folder::None,
        in_quotes: false,
        in_comment: true,
    });
    directive
        .into_iter()
        .chain(written(document, source, script.is_sourced))
        .filter_map(|written| rewritten(document, source, written, script, root, target))
        .collect()
}

fn rewritten(
    document: &Document,
    source: &Source,
    written: Written,
    script: &Move,
    root: Option<&Path>,
    target: &Path,
) -> Option<(Span, String)> {
    let was = source.target.as_ref().ok()?.to_file_path().ok()?;
    let path = &document.text()[written.bytes.clone()];
    let argument = argument(document, source)?;
    let is_load = functions::command_name(argument.parent()?)
        .is_some_and(|name| document.source(name) == "load");
    // Bats' `load` adds `.bash` itself.
    let shortened = |path: &Path| {
        path.to_str()
            .and_then(|path| path.strip_suffix(".bash"))
            .map(PathBuf::from)
    };
    let (is_short, new) = match shortened(&was) {
        Some(_) if is_load && !path.ends_with(".bash") => {
            (true, shortened(target).unwrap_or_else(|| target.to_owned()))
        }
        _ => (false, target.to_owned()),
    };
    let finds = |base: &Path, path: &str| {
        let found = normal(&base.join(untilde(path)));
        found == was || (is_short && shortened(&was).as_ref() == Some(&found))
    };
    let new = if written.folder == Folder::None && path.starts_with(['/', '~']) {
        // Below a directive, a path may be of something else.
        if was == target || !finds(Path::new(""), path) {
            return None;
        }
        new.to_str()?.to_owned()
    } else {
        let path = path.trim_start_matches('/');
        let in_folder = finds(script.from, path);
        let project = |folder: &'_ Path| tasks::project(&folder.join("_")).map(Path::to_owned);
        let in_project = project(script.from).filter(|project| finds(project, path));
        let in_root = root.filter(|root| finds(root, path));
        // Whichever folder makes the path work now is the one it is relative to.
        let base = match written.folder {
            Folder::None | Folder::Own if in_folder => script.to.to_owned(),
            Folder::Own => return None,
            Folder::None if in_project.is_some() => project(script.to)?,
            Folder::None => in_root?.to_owned(),
        };
        let relative = crate::completion::relative_path(&base, &new);
        match written.folder {
            // Bash looks for a name without a slash on the `PATH`.
            Folder::None if !is_load && !written.in_comment && !relative.contains('/') => {
                format!("./{relative}")
            }
            Folder::None if path.starts_with("./") && !relative.starts_with("..") => {
                format!("./{relative}")
            }
            Folder::None => relative,
            Folder::Own => format!("/{relative}"),
        }
    };
    if new == path {
        return None;
    }
    let is_plain =
        |character: char| character.is_alphanumeric() || "_./-+@%:,~".contains(character);
    let text = if new.chars().all(is_plain) {
        new
    } else if written.in_comment || new.contains(['"', '\'', '$', '`', '\\']) {
        return None;
    } else if written.in_quotes {
        new
    } else {
        format!("\"{new}\"")
    };
    let bytes = written.bytes;
    Some((
        Span {
            start: document.point_at(bytes.start),
            end: document.point_at(bytes.end),
        },
        text,
    ))
}

/// The part of a script that is the path of what it sources.
struct Written {
    bytes: std::ops::Range<usize>,
    folder: Folder,
    in_quotes: bool,
    in_comment: bool,
}

/// What comes before a path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Folder {
    None,
    /// An expansion that is the folder of the script it is in.
    Own,
}

fn written(document: &Document, source: &Source, is_sourced: bool) -> Option<Written> {
    let argument = argument(document, source)?;
    let whole = argument.byte_range();
    let first = if argument.kind() == "concatenation" {
        argument.named_child(0)?
    } else {
        argument
    };
    if syntax::literal(argument, document.text()).is_some() {
        let in_quotes = matches!(argument.kind(), "string" | "raw_string");
        // Quotes in the middle leave no one place to write to.
        if !in_quotes && document.source(argument).contains(['"', '\'']) {
            return None;
        }
        let inset = usize::from(in_quotes);
        return Some(Written {
            bytes: whole.start + inset..whole.end - inset,
            folder: Folder::None,
            in_quotes,
            in_comment: false,
        });
    }
    let expansion = if first.kind() == "string" {
        first.named_child(0)?
    } else {
        first
    };
    // Any other folder is not known, so neither is what the path would become.
    if !is_own_folder(expansion, document, is_sourced) {
        return None;
    }
    let (bytes, in_quotes) = if argument.kind() == "string" {
        (expansion.end_byte()..whole.end - 1, true)
    } else {
        // `"$folder"/a.sh`: only where the quotes hold no more than the folder.
        let quote = usize::from(first.kind() == "string");
        if first.end_byte() != expansion.end_byte() + quote {
            return None;
        }
        (first.end_byte()..whole.end, false)
    };
    let path = &document.text()[bytes.clone()];
    (path.starts_with('/') && !path.contains(['"', '\'', '$', '`', '\\'])).then_some(Written {
        bytes,
        folder: Folder::Own,
        in_quotes,
        in_comment: false,
    })
}

/// Whether `text` is one of the ways to write the folder of the script it is in, such as
/// `$(cd "$(dirname "$0")" && pwd)`. Anything else may be some other folder.
fn is_folder_of_script(text: &str, is_sourced: bool) -> bool {
    let mut text = text.replace(['"', '\''], "");
    for noise in [
        "2>&1",
        "1> /dev/null",
        "1>/dev/null",
        "&> /dev/null",
        "&>/dev/null",
        "> /dev/null",
        ">/dev/null",
        " --",
        "CDPATH= ",
        " -P",
    ] {
        text = text.replace(noise, "");
    }
    let mut text = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace("$( ", "$(")
        .replace(" )", ")");
    // Where a script is sourced, `BASH_SOURCE` is set, so what stands in for it does not count.
    let mut scripts = vec![
        "${BASH_SOURCE[0]:-$0}",
        "${BASH_SOURCE:-$0}",
        "${BASH_SOURCE[0]}",
        "${BASH_SOURCE}",
        "$BASH_SOURCE",
    ];
    if !is_sourced {
        scripts.extend(["${0}", "$0"]);
    }
    for script in scripts {
        text = text.replace(script, "FILE");
        let start = script.trim_start_matches(['$', '{']).trim_end_matches('}');
        text = text.replace(&format!("${{{start}%/*}}"), "FOLDER");
    }
    for (from, to) in [
        ("$(readlink -f FILE)", "FILE"),
        ("$(realpath FILE)", "FILE"),
        ("$(dirname FILE)", "FOLDER"),
        ("`dirname FILE`", "FOLDER"),
        ("$(cd FOLDER && pwd)", "FOLDER"),
        ("$(cd FOLDER; pwd)", "FOLDER"),
        ("$(cd FOLDER || exit; pwd)", "FOLDER"),
    ] {
        text = text.replace(from, to);
    }
    text == "FOLDER"
}

/// Whether an expansion is worked out from where its script is, or is a variable only ever set to
/// that.
fn is_own_folder(expansion: Node, document: &Document, is_sourced: bool) -> bool {
    let says_so = |text: &str| is_folder_of_script(text, is_sourced);
    if says_so(document.source(expansion)) {
        return true;
    }
    let Some(name) = syntax::first_variable(expansion).filter(|_| syntax::is_expansion(expansion))
    else {
        return false;
    };
    let name = document.source(name);
    let mut values = Vec::new();
    syntax::walk(document.root(), |node, _| {
        if node.kind() == "variable_assignment"
            && let Some(set) = node.child_by_field_name("name")
            && document.source(set) == name
        {
            values.push(node.child_by_field_name("value"));
        }
        true
    });
    !values.is_empty()
        && values
            .iter()
            .all(|value| value.is_some_and(|value| says_so(document.source(value))))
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
        .chain(file.as_deref().and_then(tasks::project))
        .chain(root)
        .collect();
    let mut sources = Vec::new();
    syntax::walk(document.root(), |node, _| {
        if node.kind() == "command"
            && let Some((path, directive)) = sourced_path(node, is_bats, document)
        {
            let target = path
                .and_then(|path| resolve(&path, &folders, is_bats).ok_or("failed to resolve path"));
            sources.push(Source {
                span: Span::of(node),
                target,
                directive,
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
) -> Option<(Result<String, &'static str>, Place)> {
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
            Some(path) => {
                let place = document
                    .source(comment)
                    .find(&format!("source={path}"))
                    .map(|at| comment.start_byte() + at + "source=".len());
                let place = place.map(|start| start..start + path.len());
                return Some((Ok(path), place));
            }
            // "Not following", which whoever disabled it knows about.
            None if directives.disables(1091) => return None,
            None => {}
        }
        if let Some(folder) = directives
            .source_path
            .filter(|folder| folder != "SCRIPTDIR")
            && argument.kind() == "word"
        {
            let path = format!("{folder}/{}", document.source(argument));
            return Some((Ok(path), None));
        }
    }

    let path =
        syntax::literal(argument, document.text()).or_else(|| after_expansion(argument, document));
    Some((path.ok_or("non-constant source not supported"), None))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scripts_own_folder_is_told_from_others() {
        for own in [
            r#"$(dirname "$0")"#,
            "${0%/*}",
            r#"$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"#,
            r#"$(cd -- "$(dirname -- "${BASH_SOURCE[0]:-$0}")" >/dev/null 2>&1 && pwd -P)"#,
            r#"$(dirname "$(readlink -f "$0")")"#,
            r#"$( cd -- "$( dirname -- "${BASH_SOURCE[0]}" )" &> /dev/null && pwd )"#,
            r#"$(cd "$(dirname "$0")" || exit; pwd)"#,
            "$(cd `dirname $0` && pwd)",
        ] {
            assert!(is_folder_of_script(own, false), "{own}");
        }
        for other in [
            r#"$(dirname "$(dirname "$0")")"#,
            r#"$(cd "$(dirname "$0")/.." && pwd)"#,
            r#"$(cd "$(dirname "$0")" && pwd)/lib"#,
            "$(brew --prefix)",
        ] {
            assert!(!is_folder_of_script(other, false), "{other}");
        }
        assert!(!is_folder_of_script("${0%/*}", true));
        assert!(is_folder_of_script("${BASH_SOURCE[0]%/*}", true));
        assert!(is_folder_of_script(
            "$(dirname ${BASH_SOURCE[0]:-$0})",
            true
        ));
    }
}
