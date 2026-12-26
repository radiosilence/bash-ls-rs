//! Finding every use of the one variable or function a name means.
//!
//! Two parts: the original declaration, searched outwards from the cursor through the subshells
//! and functions that could own the name; then the uses of that declaration, leaving out those of
//! an inner scope that declares the name again.

use std::collections::HashSet;

use tree_sitter::{Node, Point};

use crate::declarations::{self, Kind};
use crate::document::{Document, Span};
use crate::syntax;

/// A name, where the cursor is on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub kind: Kind,
    pub span: Span,
}

/// The variable or function at `point`, if it is one that can be renamed.
pub fn target(document: &Document, point: Point) -> Option<Target> {
    let node = document.node_at(point)?;
    let whole = |kind| Target {
        name: document.source(node).to_owned(),
        kind,
        span: Span::of(node),
    };
    if node.kind() == "variable_name" {
        return Some(whole(Kind::Variable));
    }
    if node.kind() == "word"
        && node
            .parent()
            .is_some_and(|parent| matches!(parent.kind(), "function_definition" | "command_name"))
    {
        return Some(whole(Kind::Function));
    }
    input_at(document, node, point).map(|input| Target {
        name: input.name.clone(),
        kind: Kind::Variable,
        span: input.span,
    })
}

/// The variable `read` or `mapfile` sets at `point`, where `node` is the leaf there.
pub fn input_at<'d>(
    document: &'d Document,
    node: Node,
    point: Point,
) -> Option<&'d crate::inputs::Input> {
    document
        .input(node)
        .or_else(|| document.input(node.parent()?))
        .filter(|input| input.span.touches(point))
}

/// What a search is for, and from where.
pub struct Search<'a> {
    pub name: &'a str,
    pub kind: Kind,
    /// Where the name was used, when the file searched is the one it was used in.
    pub from: Option<Point>,
}

struct Found<'t> {
    declaration: Option<Node<'t>>,
    /// The declaration only counts if nothing further out declares the name.
    provisional: bool,
}

impl Found<'_> {
    fn settled(&self) -> bool {
        self.declaration.is_some() && !self.provisional
    }
}

/// The declaration of a name used at `point` that belongs to a function or a subshell around it,
/// and that function or subshell.
pub fn local_declaration<'t>(
    document: &'t Document,
    search: &Search,
    point: Point,
) -> Option<(Node<'t>, Node<'t>)> {
    let mut boundary = point.row;
    let mut scope = syntax::scope(document.node_at(point)?);
    while let Some(parent) = scope {
        let found = if parent.kind() == "subshell" {
            Some(search_in(document, parent, search, boundary))
        } else if search.kind == Kind::Variable {
            syntax::last_child(parent).map(|body| local_in(document, body, search, point, boundary))
        } else {
            None
        };
        if let Some(declaration) = found
            .filter(Found::settled)
            .and_then(|found| found.declaration)
        {
            return Some((declaration, parent));
        }
        // What this scope declares after its start is its own, so an outer one stops there.
        boundary = parent.start_position().row;
        scope = syntax::scope(parent);
    }
    None
}

/// The first global declaration of the name in the script, up to the row it is used on when the
/// script is the one it is used in.
pub fn global_declaration<'t>(document: &'t Document, search: &Search) -> Option<Node<'t>> {
    let boundary = search.from.map_or(usize::MAX, |from| from.row);
    search_in(document, document.root(), search, boundary).declaration
}

/// The first declaration of the name in `base`, a script or a subshell, up to the row `boundary`.
fn search_in<'t>(
    document: &'t Document,
    base: Node<'t>,
    search: &Search,
    mut boundary: usize,
) -> Found<'t> {
    let mut found = Found {
        declaration: None,
        provisional: false,
    };
    // In `name=$name` the second name is not the one being declared.
    let in_value = |definition: Node, variable: Node| {
        search
            .from
            .is_some_and(|from| in_value(definition, variable, from))
    };
    syntax::walk(base, |node, _| {
        if found.settled()
            || node.start_position().row > boundary
            || (node.kind() == "subshell" && node != base)
        {
            return false;
        }
        if search.kind == Kind::Function {
            if node.kind() != "function_definition" {
                return true;
            }
            let name = node
                .named_child(0)
                .filter(|name| document.source(*name) == search.name);
            if name.is_some() {
                found = Found {
                    declaration: name,
                    provisional: false,
                };
            }
            return name.is_none();
        }
        if node.kind() == "declaration_command" {
            let function = syntax::ancestor(node, &["function_definition"]);
            let local = declarations::declares_locally(node, document)
                && function.is_some_and(|function| {
                    syntax::last_child(function)
                        .is_some_and(|body| body.kind() == "compound_statement")
                        && (base.kind() != "subshell"
                            || base.start_position().row < function.start_position().row)
                });
            for variable in syntax::descendants(node, &["variable_name"], node.start_position()) {
                if document.source(variable) != search.name
                    || syntax::ancestor(variable, &["simple_expansion", "expansion"]).is_some()
                {
                    continue;
                }
                if local {
                    // Everything below is the function's own.
                    boundary = node.start_position().row;
                    break;
                }
                if !in_value(node, variable) {
                    found = Found {
                        declaration: Some(variable),
                        provisional: false,
                    };
                    break;
                }
            }
            return false;
        }
        let sets = matches!(node.kind(), "variable_assignment" | "for_statement");
        if sets || (node.kind() == "command" && document.source(node).contains(":=")) {
            let Some(variable) = syntax::first_variable(node) else {
                return true;
            };
            if document.source(variable) != search.name
                || (node.kind() == "variable_assignment" && in_value(node, variable))
            {
                return true;
            }
            found = Found {
                declaration: Some(variable),
                provisional: base.kind() == "subshell" && node.kind() == "command",
            };
            return false;
        }
        if document
            .input(node)
            .is_some_and(|input| input.name == search.name)
        {
            let start = node.start_position();
            let later = search
                .from
                .is_some_and(|from| start.row == from.row && start.column > from.column);
            if !later {
                found = Found {
                    declaration: Some(node),
                    provisional: false,
                };
            }
            return false;
        }
        true
    });
    found
}

/// The declaration that makes the name local to the function with this `body`.
fn local_in<'t>(
    document: &Document,
    body: Node<'t>,
    search: &Search,
    from: Point,
    boundary: usize,
) -> Found<'t> {
    let mut found = Found {
        declaration: None,
        provisional: false,
    };
    syntax::walk(body, |node, _| {
        if found.settled()
            || node.start_position().row > boundary
            || matches!(node.kind(), "function_definition" | "subshell")
        {
            return false;
        }
        if node.kind() != "declaration_command" {
            return true;
        }
        found.declaration = declarations::locals(node, document)
            .into_iter()
            .find(|name| document.source(*name) == search.name && !in_value(node, *name, from));
        false
    });
    found
}

/// Whether `point` is in the value `definition` gives `variable`.
fn in_value(definition: Node, variable: Node, point: Point) -> bool {
    definition.end_position().row >= point.row && variable.end_position() < point
}

/// The uses of a name in `scope`, or in the whole script, from `start` on.
pub fn uses(
    document: &Document,
    name: &str,
    kind: Kind,
    start: Option<Point>,
    scope: Option<Node>,
) -> Vec<Span> {
    // A function declared in another function is still global; one in a subshell is not.
    let base = scope
        .filter(|scope| kind == Kind::Variable || scope.kind() == "subshell")
        .unwrap_or_else(|| document.root());
    let kinds: &[&str] = match kind {
        Kind::Variable => &["variable_name", "word", "string", "raw_string"],
        Kind::Function => &["function_definition", "command_name"],
    };
    // The rows of inner scopes that declare the name themselves.
    let mut hidden: Vec<Span> = Vec::new();
    let mut spans = Vec::new();
    for node in syntax::descendants(base, kinds, start.unwrap_or_else(|| base.start_position())) {
        let (span, owner, declares) = match kind {
            Kind::Function => {
                let is_definition = node.kind() == "function_definition";
                let named = if is_definition {
                    node.named_child(0)
                } else {
                    Some(node)
                };
                let Some(named) = named.filter(|named| document.source(*named) == name) else {
                    continue;
                };
                (
                    Span::of(named),
                    syntax::ancestor(node, &["subshell"]),
                    is_definition,
                )
            }
            Kind::Variable => {
                let input = document.input(node);
                let written = match input {
                    Some(input) => &input.name,
                    None if node.kind() == "variable_name" => document.source(node),
                    None => continue,
                };
                if written != name {
                    continue;
                }
                let span = document.name_span(node);
                let definition = syntax::ancestor(node, &["variable_assignment"]);
                let defined = definition.and_then(syntax::first_variable);
                let defines = defined.is_some_and(|defined| document.source(defined) == name);
                if defines && defined != Some(node) {
                    // `name=$name`: on the row the name is first declared, the value is another's.
                    if definition.map(|node| node.start_position().row)
                        != start.map(|start| start.row)
                    {
                        spans.push(span);
                    }
                    continue;
                }
                let command = syntax::ancestor(node, &["declaration_command"]);
                let owner = syntax::scope(node);
                let in_subshell = owner.is_some_and(|owner| owner.kind() == "subshell");
                let declared = defines || (definition.is_none() && command.is_some());
                let locally = command
                    .is_some_and(|command| declarations::declares_locally(command, document));
                (
                    span,
                    owner,
                    (declared && (in_subshell || locally)) || (in_subshell && input.is_some()),
                )
            }
        };
        let Some(owner) = owner.filter(|owner| *owner != base) else {
            spans.push(span);
            continue;
        };
        let seen = !hidden.iter().any(|hidden| {
            node.start_position().row > hidden.start.row && node.end_position().row < hidden.end.row
        });
        match (declares, seen) {
            (true, true) => hidden.push(Span::of(owner)),
            (false, true) => spans.push(span),
            (_, false) => {}
        }
    }
    spans
}

pub struct Function<'d> {
    pub name: &'d str,
    pub span: Span,
}

/// The outermost function around `point`.
pub fn function_around(document: &Document, point: Point) -> Option<Function<'_>> {
    let function = syntax::ancestors(document.node_at(point)?)
        .filter(|node| node.kind() == "function_definition")
        .last()?;
    Some(Function {
        name: document.source(function.named_child(0)?),
        span: Span::of(function),
    })
}

/// The commands that may run above a place in a script: those called outside functions up to it,
/// and those that a function among them calls. A script without a place is read to its end.
pub fn called_above<'d>(scripts: &[(&'d Document, Option<Point>)]) -> HashSet<&'d str> {
    let mut called = HashSet::new();
    let mut in_functions = Vec::new();
    for (document, until) in scripts {
        for command in syntax::descendants(document.root(), &["command_name"], Point::default()) {
            let start = command.start_position();
            match function_around(document, start) {
                Some(function) => in_functions.push((function.name, document.source(command))),
                None if until.is_none_or(|until| start < until) => {
                    called.insert(document.source(command));
                }
                None => {}
            }
        }
    }
    loop {
        let before = called.len();
        for (function, command) in &in_functions {
            if called.contains(function) {
                called.insert(command);
            }
        }
        if called.len() == before {
            return called;
        }
    }
}

/// Every use of a word in the script, whatever it means there.
pub fn mentions(document: &Document, word: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    syntax::walk(document.root(), |node, _| {
        let named = match node.kind() {
            _ if document.input(node).is_some() => Some(node),
            "variable_name" | "command_name" => node.named_child(0).or(Some(node)),
            "variable_assignment" | "function_definition" => node.named_child(0),
            _ => None,
        };
        if let Some(named) = named {
            let name = document
                .input(named)
                .map_or_else(|| document.source(named), |input| &input.name);
            let span = document.name_span(named);
            if name == word && spans.last() != Some(&span) && !spans.contains(&span) {
                spans.push(span);
            }
        }
        true
    });
    spans
}

/// Whether a use of a name, as `uses` and `mentions` find them, gives it its value or its body.
pub fn sets(document: &Document, span: Span) -> bool {
    let Some(node) = document.node_at(span.start) else {
        return false;
    };
    if input_at(document, node, span.start).is_some() {
        return true;
    }
    node.parent().is_some_and(|parent| match parent.kind() {
        "function_definition" | "variable_assignment" => {
            parent.child_by_field_name("name") == Some(node)
        }
        "for_statement" => parent.child_by_field_name("variable") == Some(node),
        "declaration_command" => true,
        _ => false,
    })
}
