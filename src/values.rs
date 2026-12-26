//! What a variable can hold, where that can be told from the scripts: from everything that sets
//! it, from the arguments its function is called with, or from the choices of a mise task.

use std::collections::HashMap;

use lsp_types::{Position, Url};
use tree_sitter::{Node, Point};

use crate::checks;
use crate::document::Document;
use crate::functions;
use crate::syntax;
use crate::tasks;
use crate::workspace::{self, Workspace};

/// More than this says less than nothing.
const MOST: usize = 12;

/// Every value the variable at `position` is given, in the order they are written; none if any of
/// them is only known as the script runs.
pub fn of(workspace: &Workspace, uri: &Url, position: Position) -> Option<Vec<String>> {
    let document = workspace.document(uri)?;
    let point = document.point(position);
    if !workspace::is_variable(document, point) {
        return None;
    }
    let word = workspace::word_at(document, point)?;
    if let Some(choices) = tasks::choices(document, &word) {
        return Some(choices);
    }
    if !checks::is_settled(workspace, uri) {
        return None;
    }
    let mut values = Vec::new();
    for used in workspace.references(uri, position) {
        let document = workspace.document(&used.uri)?;
        let name = document.node_at(document.point(used.range.start))?;
        match written(name, document) {
            Write::No => {}
            Write::Unknown => return None,
            Write::Value(value) => match syntax::literal(value, document.text()) {
                Some(text) if is_plain(value, document) => values.push(text),
                _ => values.extend(argument(workspace, &used.uri, document, value)?),
            },
            Write::Each(items) => {
                for item in items {
                    let text = syntax::literal(item, document.text())?;
                    if !is_plain(item, document) {
                        return None;
                    }
                    values.push(text);
                }
            }
        }
    }
    let mut distinct: Vec<String> = Vec::new();
    for value in values {
        if !distinct.contains(&value) {
            distinct.push(value);
        }
    }
    if !(1..=MOST).contains(&distinct.len()) {
        return None;
    }
    // Last, as these read every script it runs with from end to end.
    let related = workspace.related(uri);
    let mut documents = related.iter().filter_map(|uri| workspace.document(uri));
    let (mut declares, mut shares) = (false, false);
    let sets = documents.any(|document| {
        let (declared, shared) = in_functions(document, &word);
        declares |= declared;
        shares |= shared;
        sets_by_name(document, &word)
    });
    // One that a function shares may be the local one of whatever calls it, and set there.
    (!sets && !(declares && shares)).then_some(distinct)
}

/// Whether a command that takes the names of variables is given this one, so sets it unseen.
fn sets_by_name(document: &Document, name: &str) -> bool {
    let has_name = |text: &str| {
        text.split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .any(|word| word == name)
    };
    let mut sets = false;
    syntax::walk(document.root(), |node, _| {
        sets |= match node.kind() {
            "command" => functions::command_name(node).is_some_and(|called| {
                let source = document.source(node);
                match document.source(called) {
                    "getopts" | "let" | "read" | "mapfile" | "readarray" | "wait" | "select" => {
                        has_name(source)
                    }
                    "printf" => source.contains("-v") && has_name(source),
                    _ => false,
                }
            }),
            // `declare -n other=name`, or `declare "name=$value"`.
            "declaration_command" => syntax::named_children(node).into_iter().any(|part| {
                let source = document.source(part);
                match part.kind() {
                    "variable_assignment" | "variable_name" => false,
                    "word" => {
                        source.starts_with('-')
                            && source.contains('n')
                            && has_name(document.source(node))
                    }
                    _ => has_name(source) || source.contains('$'),
                }
            }),
            _ => false,
        };
        !sets
    });
    sets
}

/// Whether some function declares a variable its own, and whether some function uses it without.
fn in_functions(document: &Document, name: &str) -> (bool, bool) {
    let mut found: HashMap<usize, bool> = HashMap::new();
    syntax::walk(document.root(), |node, function| {
        if let Some(function) = function
            && node.kind() == "variable_name"
            && document.source(node) == name
        {
            let declaration = node.parent().and_then(|parent| match parent.kind() {
                "variable_assignment" if parent.child_by_field_name("name") == Some(node) => {
                    parent.parent()
                }
                _ => Some(parent),
            });
            let is_declared = declaration.is_some_and(|at| {
                at.kind() == "declaration_command"
                    && ["local", "declare", "typeset"]
                        .iter()
                        .any(|word| document.source(at).starts_with(word))
            });
            *found.entry(function.id()).or_default() |= is_declared;
        }
        true
    });
    let declares = found.values().any(|declared| *declared);
    (declares, found.values().any(|declared| !declared))
}

/// Whether something may run a function other than by its name, as `retry name`, `"$@"` or
/// `PROMPT_COMMAND=name` does.
fn is_passed_on(document: &Document, name: &str) -> bool {
    let times = |text: &str| {
        text.split(|character: char| !(character.is_alphanumeric() || "_-.:".contains(character)))
            .filter(|word| *word == name)
            .count()
    };
    let mut plain = 0;
    let mut builds = false;
    syntax::walk(document.root(), |node, _| {
        match node.kind() {
            "command_name" if document.source(node) == name => plain += 1,
            "command_name" => builds |= document.source(node).contains(['$', '`']),
            "function_definition" => {
                let named = node.child_by_field_name("name");
                plain += usize::from(named.is_some_and(|named| document.source(named) == name));
            }
            "comment" => plain += times(document.source(node)),
            _ => {}
        }
        !builds
    });
    builds || times(document.text()) > plain
}

enum Write<'t> {
    No,
    Value(Node<'t>),
    Each(Vec<Node<'t>>),
    Unknown,
}

/// What a use of a variable sets it to.
fn written<'t>(name: Node<'t>, document: &Document) -> Write<'t> {
    let Some(parent) = name.parent() else {
        return Write::Unknown;
    };
    match parent.kind() {
        "simple_expansion" => Write::No,
        "expansion" => {
            let sets = document.source(parent).contains('=');
            if sets { Write::Unknown } else { Write::No }
        }
        "variable_assignment" if parent.child_by_field_name("name") == Some(name) => {
            // `x+=1` adds to what it was.
            let adds = document
                .source(parent)
                .get(document.source(name).len()..)
                .is_none_or(|rest| !rest.starts_with('='));
            // `x=1 command` sets it for that command alone.
            let is_passed = parent
                .parent()
                .is_some_and(|parent| parent.kind() == "command");
            match parent.child_by_field_name("value") {
                _ if is_passed => Write::No,
                Some(value) if !adds => Write::Value(value),
                _ => Write::Unknown,
            }
        }
        "for_statement" if parent.child_by_field_name("variable") == Some(name) => {
            let mut cursor = parent.walk();
            let items: Vec<Node> = parent
                .children_by_field_name("value", &mut cursor)
                .collect();
            if items.is_empty() {
                Write::Unknown
            } else {
                Write::Each(items)
            }
        }
        // `local x` and `export x` leave it as it is, or empty.
        "declaration_command" => Write::No,
        _ => Write::Unknown,
    }
}

/// Whether a word is what it says, with nothing for the shell to match or work out.
fn is_plain(node: Node, document: &Document) -> bool {
    let text = document.source(node);
    matches!(node.kind(), "string" | "raw_string")
        || !text.contains(['*', '?', '[', '{', '\\', '~', '`'])
}

/// What the calls of a function give for `$1` and its like.
fn argument(
    workspace: &Workspace,
    uri: &Url,
    document: &Document,
    value: Node,
) -> Option<Vec<String>> {
    let text = document.source(value).trim_matches('"');
    let number: usize = text.strip_prefix('$')?.parse().ok()?;
    let function = syntax::ancestor(value, &["function_definition"])?;
    let name = function.child_by_field_name("name")?;
    let mut shifts = false;
    syntax::walk(function, |node, _| {
        shifts |= node.kind() == "command"
            && functions::command_name(node).is_some_and(|name| {
                matches!(
                    document.source(name),
                    "shift" | "set" | "eval" | "source" | "."
                )
            });
        true
    });
    if shifts || number == 0 {
        return None;
    }
    let mut values: Vec<String> = Vec::new();
    let related = workspace.related(uri);
    let mut documents = related.iter().filter_map(|uri| workspace.document(uri));
    if checks::definitions(workspace, uri).get(document.source(name)) != Some(&1)
        || documents.any(|other| is_passed_on(other, document.source(name)))
    {
        return None;
    }
    for called in workspace.references(uri, document.position(name.start_position())) {
        let document = workspace.document(&called.uri)?;
        let node = document.node_at(document.point(called.range.start))?;
        if node.parent() == Some(function) && called.uri == *uri {
            continue;
        }
        let command = syntax::ancestor(node, &["command"])
            .filter(|command| functions::command_name(*command) == Some(node))?;
        let arguments = functions::arguments(command);
        let before = arguments.get(..number)?;
        if before
            .iter()
            .any(|argument| functions::is_many(*argument, document))
        {
            return None;
        }
        let argument = *before.last()?;
        let value =
            syntax::literal(argument, document.text()).filter(|_| is_plain(argument, document))?;
        if !values.contains(&value) {
            values.push(value);
        }
        if values.len() > MOST {
            return None;
        }
    }
    (!values.is_empty()).then_some(values)
}

/// `Set to `a` or `b`.`
pub fn sentence(values: &[String]) -> String {
    let shown: Vec<String> = values
        .iter()
        .map(|value| match value.as_str() {
            "" => "nothing".into(),
            value => format!("`` {value} ``"),
        })
        .collect();
    let listed = match &shown[..] {
        [most @ .., last] if !most.is_empty() => format!("{} or {last}", most.join(", ")),
        _ => shown.concat(),
    };
    format!("Set to {listed}.")
}

/// The variable that what is typed before `point` is compared to, as a `case` pattern or beside
/// `=` in a test, with where what is typed begins.
pub fn compared(document: &Document, point: Point) -> Option<(Position, Point)> {
    let line = document.line(point.row)?.get(..point.column)?;
    let is_typed =
        |character: char| character.is_ascii_alphanumeric() || "_-./".contains(character);
    let start = line.trim_end_matches(is_typed).len();
    let from = Point {
        row: point.row,
        column: start,
    };
    let before = line[..start].trim_end_matches(['"', '\'']);
    let quoted = before.len() < start;
    let before = before.trim_end();
    if let Some(left) = ["==", "!=", "="]
        .iter()
        .find_map(|operator| before.strip_suffix(operator))
        && left.ends_with(char::is_whitespace)
        && (left.contains("[ ") || left.contains("test "))
    {
        let left = left.trim_end();
        let column = left.rfind('$')?;
        let is_variable = is_lone(&left[column..]);
        return is_variable.then(|| (inside(document, point.row, column, left), from));
    }
    // A pattern is alone on its line so far, but for others and a bracket.
    let others = before.trim_start().trim_start_matches('(');
    if quoted && !others.is_empty() && !others.ends_with('|')
        || others.contains([')', ';', '$', ' ']) && !others.ends_with('|')
        || !others.is_empty() && !others.ends_with('|')
    {
        return None;
    }
    let mut depth = 0;
    let mut nearest = true;
    for row in (0..point.row).rev() {
        let line = document.line(row)?;
        let said = line.trim();
        if said.is_empty() || said.starts_with('#') {
            continue;
        }
        let opens = said
            .strip_prefix("case ")
            .filter(|rest| rest.ends_with(" in"));
        if nearest && opens.is_none() && !said.ends_with(";;") && !said.ends_with(";&") {
            return None;
        }
        nearest = false;
        if said.starts_with("esac") {
            depth += 1;
        } else if let Some(rest) = opens {
            if depth > 0 {
                depth -= 1;
                continue;
            }
            let value = rest.strip_suffix(" in")?.trim_matches(['"', ' ']);
            let column = line.find(value).filter(|_| value.starts_with('$'))?;
            return is_lone(value).then(|| (inside(document, row, column, line), from));
        }
    }
    None
}

/// Whether `text` is one variable and no more: `$x`, `${x}`, or either before a quote.
fn is_lone(text: &str) -> bool {
    let name = text.trim_end_matches('"').trim_start_matches('$');
    let name = name
        .strip_prefix('{')
        .map_or(name, |name| name.trim_end_matches('}'));
    !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// The name of the variable whose `$` is at `column`.
fn inside(document: &Document, row: usize, column: usize, line: &str) -> Position {
    let brace = usize::from(line[column + 1..].starts_with('{'));
    document.position(Point {
        row,
        column: column + 1 + brace,
    })
}
