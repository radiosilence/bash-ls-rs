//! What a function takes, read from how its body uses `$1`, `$2` and the rest, and the calls that
//! give it.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

use lsp_types::Url;
use tree_sitter::{Node, Point};

use crate::declarations::{self, Kind};
use crate::document::{Document, Span};
use crate::syntax;
use crate::workspace::Workspace;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Parameter {
    /// The variable it is put in, or its number if it is used without being named.
    pub name: String,
    pub optional: bool,
    /// Whether it stands for every argument from here on.
    pub rest: bool,
}

impl Parameter {
    pub fn is_named(&self) -> bool {
        !self.name.starts_with(|first: char| first.is_ascii_digit())
    }

    fn label(&self) -> String {
        match (self.rest, self.optional) {
            (true, _) => format!("[{}…]", self.name),
            (false, true) => format!("[{}]", self.name),
            (false, false) => self.name.clone(),
        }
    }
}

/// How a function is called, and where each parameter is in that, in UTF-16 units.
pub fn signature(name: &str, parameters: &[Parameter]) -> (String, Vec<[u32; 2]>) {
    let units = |text: &str| u32::try_from(text.encode_utf16().count()).unwrap_or(u32::MAX);
    let mut label = name.to_owned();
    let mut places = Vec::new();
    for parameter in parameters {
        label.push(' ');
        let start = units(&label);
        let _ = write!(label, "{}", parameter.label());
        places.push([start, units(&label)]);
    }
    (label, places)
}

/// The parameters of a function. A `shift` moves the numbers that follow it along; one that may
/// not run leaves everything after it unknown.
pub fn parameters(function: Node, document: &Document) -> Vec<Parameter> {
    let Some(body) = function.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut numbered: BTreeMap<usize, Parameter> = BTreeMap::new();
    let mut rest = None;
    let mut shifted = 0;
    for statement in syntax::named_children(body) {
        if let Some(by) = shift(statement, document) {
            let Some(by) = by else { break };
            shifted += by;
            continue;
        }
        let mut moves = false;
        syntax::walk(statement, |node, _| {
            if node.kind() == "command" {
                moves |= match command_name(node).map(|name| document.source(name)) {
                    Some("shift" | "getopts") => true,
                    Some("set") => arguments(node)
                        .iter()
                        .any(|argument| document.source(*argument) == "--"),
                    _ => false,
                };
            }
            node.kind() != "function_definition"
        });
        if moves {
            // Options are read one at a time in a loop, so no argument has a fixed place.
            rest.get_or_insert_with(|| all("@"));
            break;
        }

        let assignments = match statement.kind() {
            "declaration_command" => syntax::named_children(statement),
            _ => vec![statement],
        };
        for assignment in assignments {
            let (Some(name), Some(value)) = (
                assignment.child_by_field_name("name"),
                assignment.child_by_field_name("value"),
            ) else {
                continue;
            };
            let name = document.source(name);
            if let Some((number, optional)) = positional(value, document) {
                numbered
                    .entry(number + shifted)
                    .and_modify(|known| {
                        if !known.is_named() {
                            known.name = name.to_owned();
                        }
                    })
                    .or_insert_with(|| Parameter {
                        name: name.to_owned(),
                        optional,
                        rest: false,
                    });
            } else if rest.is_none()
                && matches!(
                    document.source(value).trim_matches(['(', ')', '"', ' ']),
                    "$@" | "$*" | "${@}" | "${*}"
                )
            {
                rest = Some(all(name));
            }
        }
        syntax::walk(statement, |node, _| {
            match node.kind() {
                "variable_name" => {
                    if let Some(number) = number(document.source(node)) {
                        numbered
                            .entry(number + shifted)
                            .or_insert_with(|| Parameter {
                                name: (number + shifted).to_string(),
                                optional: false,
                                rest: false,
                            });
                    }
                }
                "special_variable_name" if matches!(document.source(node), "@" | "*") => {
                    rest.get_or_insert_with(|| all("@"));
                }
                "for_statement" if is_over_arguments(node) => {
                    rest.get_or_insert_with(|| all("@"));
                }
                _ => {}
            }
            node.kind() != "function_definition"
        });
    }
    let count = numbered.keys().last().copied().unwrap_or_default();
    // A number this high is a mistake, or not a parameter.
    if count > 32 {
        return rest.into_iter().collect();
    }
    (1..=count)
        .map(|number| {
            numbered.remove(&number).unwrap_or_else(|| Parameter {
                name: number.to_string(),
                optional: false,
                rest: false,
            })
        })
        .chain(rest)
        .collect()
}

/// `for a; do`, which goes through `"$@"` without saying so.
pub fn is_over_arguments(node: Node) -> bool {
    node.kind() == "for_statement"
        && !syntax::children(node)
            .iter()
            .any(|word| word.kind() == "in")
}

fn all(name: &str) -> Parameter {
    Parameter {
        name: name.to_owned(),
        optional: true,
        rest: true,
    }
}

fn number(name: &str) -> Option<usize> {
    name.parse().ok().filter(|number| *number > 0)
}

/// How far a `shift` moves, if `statement` is one; none inside if that is worked out as it runs.
fn shift(statement: Node, document: &Document) -> Option<Option<usize>> {
    let name = command_name(statement).filter(|_| statement.kind() == "command")?;
    if document.source(name) != "shift" {
        return None;
    }
    Some(match arguments(statement).first() {
        None => Some(1),
        Some(by) => document.source(*by).parse().ok(),
    })
}

/// The number of the argument a value is, and whether it has a default.
fn positional(value: Node, document: &Document) -> Option<(usize, bool)> {
    let expansion = match (value.kind(), &syntax::named_children(value)[..]) {
        ("string", [only]) if document.source(value).len() == only.byte_range().len() + 2 => *only,
        _ => value,
    };
    if !syntax::is_expansion(expansion) || document.source(expansion).starts_with("${#") {
        return None;
    }
    let children = syntax::children(expansion);
    let at = children
        .iter()
        .position(|child| child.kind() == "variable_name")?;
    let optional = children
        .get(at + 1)
        .is_some_and(|operator| matches!(operator.kind(), ":-" | "-" | ":=" | "=" | ":+" | "+"));
    Some((number(document.source(children[at]))?, optional))
}

/// The name of a command, if it is written out.
pub fn command_name(command: Node) -> Option<Node> {
    let name = command.child_by_field_name("name")?.named_child(0)?;
    (name.kind() == "word").then_some(name)
}

pub fn arguments(command: Node) -> Vec<Node> {
    command
        .children_by_field_name("argument", &mut command.walk())
        .collect()
}

/// Whether an argument can turn into some other number of arguments, which leaves the places of
/// those after it unknown.
pub fn is_many(argument: Node, document: &Document) -> bool {
    let text = document.source(argument);
    let mut every = false;
    syntax::walk(argument, |node, _| {
        // `${@:2}` and `${!prefix@}`; `${#@}` is one number.
        every |= node.kind() == "expansion"
            && !document.source(node).starts_with("${#")
            && syntax::children(node)
                .iter()
                .any(|part| matches!(document.source(*part), "@" | "*"));
        true
    });
    every
        || text.contains("$@")
        || text.contains("$*")
        || text.contains("[@]")
        || text.contains("[*]")
        || argument.kind() == "command_substitution"
        || (matches!(
            argument.kind(),
            "word" | "concatenation" | "extglob_pattern"
        ) && text.contains(['*', '?', '{']))
}

/// The functions a script can call, found once for a request that looks at many calls.
pub struct Functions<'w> {
    workspace: &'w Workspace,
    uri: &'w Url,
    /// Those of the script itself first, in the order they are declared.
    found: HashMap<String, Vec<(Url, Span)>>,
}

/// One function: the script it is in, and its definition.
#[derive(Clone, Copy)]
pub struct Function<'w> {
    pub uri: &'w Url,
    pub document: &'w Document,
    pub node: Node<'w>,
}

impl<'w> Function<'w> {
    /// The function whose definition covers `span`.
    pub fn at(workspace: &'w Workspace, uri: &Url, span: Span) -> Option<Self> {
        let (uri, script) = workspace.entry(uri)?;
        let document = &script.document;
        let node = document
            .root()
            .descendant_for_point_range(span.start, span.end)?;
        let node = std::iter::successors(Some(node), Node::parent)
            .find(|node| node.kind() == "function_definition")?;
        Some(Self {
            uri,
            document,
            node,
        })
    }

    pub fn name(&self) -> &'w str {
        self.name_node()
            .map_or("", |name| self.document.source(name))
    }

    pub fn name_node(&self) -> Option<Node<'w>> {
        self.node.child_by_field_name("name")
    }

    pub fn parameters(&self) -> Vec<Parameter> {
        parameters(self.node, self.document)
    }
}

impl<'w> Functions<'w> {
    pub fn of(workspace: &'w Workspace, uri: &'w Url) -> Self {
        let mut found: HashMap<String, Vec<(Url, Span)>> = HashMap::new();
        for script in workspace.visible_from(uri) {
            let Some(document) = workspace.document(&script) else {
                continue;
            };
            let symbols = if script == *uri {
                declarations::outline(document)
            } else {
                document.exports().to_vec()
            };
            for symbol in symbols {
                if symbol.kind == Kind::Function {
                    found
                        .entry(symbol.name)
                        .or_default()
                        .push((script.clone(), symbol.span));
                }
            }
        }
        Self {
            workspace,
            uri,
            found,
        }
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.found.keys().map(String::as_str)
    }

    pub fn has(&self, name: &str) -> bool {
        self.found.contains_key(name)
    }

    /// The function called `name`, if there is just one.
    pub fn only(&self, name: &str) -> Option<Function<'w>> {
        match &self.found.get(name)?[..] {
            [(uri, span)] => Function::at(self.workspace, uri, *span),
            _ => None,
        }
    }

    /// The function a call at `point` runs: the last one declared before it, or else the first
    /// after it, which a call from another function can reach.
    pub fn called(&self, name: &str, point: Point) -> Option<Function<'w>> {
        let found = self.found.get(name)?;
        let own = |(uri, _): &&(Url, Span)| uri == self.uri;
        let (uri, span) = found
            .iter()
            .filter(own)
            .rfind(|(_, span)| span.start <= point)
            .or_else(|| found.first())?;
        Function::at(self.workspace, uri, *span)
    }
}

/// The call the cursor is giving arguments to, and which one it is on.
pub fn call_at(document: &Document, point: Point) -> Option<(Node<'_>, usize)> {
    let mut found = None;
    syntax::walk(document.root(), |node, _| {
        if node.start_position() > point || node.end_position().row + 1 < point.row {
            return false;
        }
        if node.kind() == "command"
            && let Some(name) = command_name(node)
            && name.end_position() < point
            && (point <= node.end_position() || only_spaces(document, node.end_position(), point))
        {
            found = Some(node);
        }
        true
    });
    let command = found?;
    let before = arguments(command)
        .iter()
        .filter(|argument| argument.end_position() < point)
        .count();
    Some((command, before))
}

fn only_spaces(document: &Document, from: Point, to: Point) -> bool {
    let line = document.line(to.row).unwrap_or_default();
    let is_blank = |text: Option<&str>| text.is_some_and(|text| text.trim().is_empty());
    if from.row == to.row {
        return is_blank(line.get(from.column..to.column));
    }
    from.row + 1 == to.row
        && document
            .line(from.row)
            .and_then(|line| line.get(from.column..))
            .is_some_and(|end| end.trim() == "\\")
        && is_blank(line.get(..to.column))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(text: &str) -> String {
        let document = Document::new(text.into());
        let function =
            syntax::descendants(document.root(), &["function_definition"], Point::new(0, 0))[0];
        signature("f", &parameters(function, &document)).0
    }

    #[test]
    fn a_parameter_is_named_after_the_variable_it_is_put_in() {
        assert_eq!(
            labels("f() {\n  local from=\"$1\" to=${2:-here}\n  cp \"$from\" \"$to\"\n}"),
            "f from [to]"
        );
        assert_eq!(
            labels("f() { host=${1:?needed}; echo \"$3\"; }"),
            "f host 2 3"
        );
    }

    #[test]
    fn a_shift_moves_the_numbers_after_it() {
        assert_eq!(
            labels("f() {\n  local a=$1\n  shift\n  local b=$1\n  shift\n  local more=(\"$@\")\n}"),
            "f a b [more…]"
        );
    }

    #[test]
    fn a_loop_over_options_gives_no_argument_a_place() {
        assert_eq!(
            labels(
                "f() {\n  while [ $# -gt 0 ]; do\n    case $1 in -v) v=1 ;; esac\n    shift\n  done\n}"
            ),
            "f [@…]"
        );
    }

    #[test]
    fn what_is_not_the_functions_own_argument_is_left_out() {
        assert_eq!(labels("f() { g() { echo $4; }; awk '{ print $3 }'; }"), "f");
        assert_eq!(labels("f() { local n=${#1}; }"), "f 1");
    }

    #[test]
    fn a_call_is_found_from_the_space_after_it() {
        let document = Document::new("f a \nf a b\ng $(f x )\n".into());
        let at = |row, column| {
            call_at(&document, Point::new(row, column))
                .map(|(call, argument)| (document.source(call), argument))
        };
        assert_eq!(at(0, 4), Some(("f a", 1)));
        assert_eq!(at(1, 5), Some(("f a b", 1)));
        assert_eq!(at(1, 1), None);
        assert_eq!(at(2, 8), Some(("f x", 1)));
    }
}
