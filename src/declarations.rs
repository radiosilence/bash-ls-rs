//! What a script declares, and which declaration a name at some point means.
//!
//! Bash decides scope as it runs, so this reads the script lexically instead: a name means its
//! latest declaration before the cursor, looking outwards through the blocks around it.

use std::collections::{HashMap, HashSet};

use indexmap::IndexMap;
use tree_sitter::{Node, Point};

use crate::document::{Document, Span};
use crate::syntax;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Function,
    Variable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    pub span: Span,
    /// The function it is declared in.
    pub container: Option<String>,
}

impl Symbol {
    fn variable(name: &str, span: Span) -> Self {
        Self {
            name: name.to_owned(),
            kind: Kind::Variable,
            span,
            container: None,
        }
    }
}

/// What a script that sources this one gets: the last declaration of each name. What an `if` or a
/// function declares is left out, since whether either runs is not known.
pub fn exports(document: &Document) -> Vec<Symbol> {
    let mut exports = IndexMap::new();
    syntax::walk(document.root(), |node, function| {
        if document.input(node).is_some() && syntax::ancestor(node, &["subshell"]).is_some() {
            return false;
        }
        if let Some(symbol) = declared_by(node, function, document) {
            exports.insert(symbol.name.clone(), symbol);
        }
        !matches!(node.kind(), "if_statement" | "function_definition")
    });
    exports.into_values().collect()
}

/// The outline: every function, and the first declaration of each variable in each function.
pub fn outline(document: &Document) -> Vec<Symbol> {
    let mut seen = HashSet::new();
    let mut symbols = Vec::new();
    syntax::walk(document.root(), |node, function| {
        if let Some(symbol) = declared_by(node, function, document)
            && (symbol.kind == Kind::Function
                || seen.insert((function.map(|function| function.id()), symbol.name.clone())))
        {
            symbols.push(symbol);
        }
        true
    });
    symbols
}

/// The declaration each name has at `point`.
pub fn visible(document: &Document, point: Point) -> Vec<Symbol> {
    let node = document.node_at(point);
    // A function's body may call a function declared further down, since it runs later.
    let calls_later = node.is_some_and(|node| {
        node.kind() == "word"
            && node
                .parent()
                .is_some_and(|parent| parent.kind() == "command_name")
            && syntax::ancestor(node, &["function_definition"]).is_some()
    });
    let mut visible = Vec::new();
    for symbols in in_scope(document, node).into_values() {
        let mut closest: Option<Symbol> = None;
        let mut following: Option<Symbol> = None;
        for symbol in symbols {
            let start = symbol.span.start;
            let ahead = start.row > point.row || (symbol.kind == Kind::Variable && start > point);
            if !ahead {
                if closest
                    .as_ref()
                    .is_none_or(|closest| start.row > closest.span.start.row)
                {
                    closest = Some(symbol);
                }
            } else if calls_later
                && symbol.kind == Kind::Function
                && symbol.container.is_none()
                && following
                    .as_ref()
                    .is_none_or(|following| start.row < following.span.start.row)
            {
                following = Some(symbol);
            }
        }
        visible.extend(closest.or(following));
    }
    visible
}

fn in_scope(document: &Document, node: Option<Node>) -> IndexMap<String, Vec<Symbol>> {
    let mut found: IndexMap<String, Vec<Symbol>> = IndexMap::new();
    let mut add = |symbol: Symbol| found.entry(symbol.name.clone()).or_default().push(symbol);
    for block in std::iter::successors(node, Node::parent) {
        for child in syntax::children(block) {
            for argument in syntax::children(child) {
                if let Some(input) = document.input(argument) {
                    add(Symbol::variable(&input.name, input.span));
                }
            }
            match child.kind() {
                "declaration_command" => {
                    let locals = locals(child, document);
                    if locals.is_empty() {
                        let assignment = syntax::children(child)
                            .into_iter()
                            .find(|child| child.kind() == "variable_assignment");
                        if let Some(symbol) = assignment
                            .and_then(|node| definition(node, function_of(node), document))
                        {
                            add(symbol);
                        }
                    }
                    for local in locals {
                        let assignment = local
                            .parent()
                            .filter(|parent| parent.kind() == "variable_assignment");
                        add(assignment
                            .and_then(|node| definition(node, function_of(node), document))
                            .unwrap_or_else(|| {
                                Symbol::variable(document.source(local), Span::of(local))
                            }));
                    }
                }
                "for_statement" => {
                    if let Some(variable) =
                        child.child(1).filter(|node| node.kind() == "variable_name")
                    {
                        add(Symbol::variable(
                            document.source(variable),
                            Span::of(variable),
                        ));
                    }
                }
                "variable_assignment" | "function_definition" => {
                    if let Some(symbol) = definition(child, function_of(child), document) {
                        add(symbol);
                    }
                }
                _ => {
                    if let Some(symbol) = declared_by(child, None, document) {
                        add(symbol);
                    }
                }
            }
        }
    }
    for (name, symbols) in globals(document) {
        found.entry(name).or_insert(symbols);
    }
    found
}

/// Variables set without being declared, which are global wherever they are set.
fn globals(document: &Document) -> IndexMap<String, Vec<Symbol>> {
    let mut globals: IndexMap<String, Vec<Symbol>> = IndexMap::new();
    let mut declared = HashSet::new();
    let mut locals_of: HashMap<usize, HashMap<String, usize>> = HashMap::new();
    syntax::walk(document.root(), |node, function| {
        if node.kind() == "declaration_command" {
            declared.extend(syntax::children(node).iter().map(Node::id));
        }
        let input = document.input(node).is_some();
        if !input && (node.kind() != "variable_assignment" || declared.contains(&node.id())) {
            return true;
        }
        const PROCESSES: [&str; 4] = [
            "subshell",
            "command_substitution",
            "process_substitution",
            "pipeline",
        ];
        if input && syntax::ancestor(node, &PROCESSES).is_some() {
            return false;
        }
        let Some(symbol) = declared_by(node, function, document) else {
            return true;
        };
        if let Some(body) = function.and_then(syntax::last_child) {
            let locals = locals_of
                .entry(body.id())
                .or_insert_with(|| unconditional_locals(body, document));
            if locals
                .get(&symbol.name)
                .is_some_and(|from| *from <= node.start_byte())
            {
                return false;
            }
        }
        globals.entry(symbol.name.clone()).or_default().push(symbol);
        true
    });
    globals
}

/// What `node` itself declares, inside `function`.
fn declared_by(node: Node, function: Option<Node>, document: &Document) -> Option<Symbol> {
    if let Some(input) = document.input(node) {
        return Some(Symbol::variable(&input.name, input.span));
    }
    match node.kind() {
        "variable_assignment" | "function_definition" => definition(node, function, document),
        // `: "${NAME:=default}"` sets a variable that has no value yet.
        "command" if document.source(node).starts_with(": ") => {
            fn step<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
                syntax::named_children(node)
                    .into_iter()
                    .find(|child| child.kind() == kind)
            }
            let string = step(node, "string")?;
            let expansion = step(string, "expansion")?;
            let variable = step(expansion, "variable_name")?;
            Some(Symbol::variable(
                document.source(variable),
                Span::of(variable),
            ))
        }
        _ => None,
    }
}

fn definition(node: Node, function: Option<Node>, document: &Document) -> Option<Symbol> {
    let name = |node: Node| {
        node.named_child(0)
            .map(|name| document.source(name).to_owned())
    };
    Some(Symbol {
        name: name(node)?,
        kind: if node.kind() == "function_definition" {
            Kind::Function
        } else {
            Kind::Variable
        },
        span: Span::of(node),
        container: function.and_then(name),
    })
}

fn function_of(node: Node) -> Option<Node> {
    syntax::ancestor(node, &["function_definition"])
}

/// The names a `local`, `declare` or `typeset` in a function makes local to it.
pub fn locals<'t>(command: Node<'t>, document: &Document) -> Vec<Node<'t>> {
    if command.kind() != "declaration_command"
        || !declares_locally(command, document)
        || function_of(command).is_none()
    {
        return Vec::new();
    }
    let mut locals = Vec::new();
    let mut options = true;
    for argument in syntax::named_children(command) {
        let mut name = match argument.kind() {
            "variable_name" => Some(argument),
            _ => argument.child_by_field_name("name"),
        };
        if let Some(subscript) = name.filter(|name| name.kind() == "subscript") {
            name = subscript.child_by_field_name("name");
        }
        if options {
            let option = syntax::literal(argument, document.text());
            match option.as_deref() {
                Some("--") => {
                    options = false;
                    continue;
                }
                Some(option) if option.len() > 1 && option.starts_with(['-', '+']) => {
                    // `-g` declares a global, and `-f` and `-p` declare nothing.
                    let known = option[1..]
                        .chars()
                        .all(|option| "aAgiIlnrtux".contains(option));
                    if !known || (option.starts_with('-') && option.contains('g')) {
                        return Vec::new();
                    }
                    continue;
                }
                // A word that is expanded could be `-g`.
                _ if name.is_none() => return Vec::new(),
                _ => options = false,
            }
        }
        locals.extend(name.filter(|name| name.kind() == "variable_name"));
    }
    locals
}

/// Whether a declaration command is one that makes a function's variables local.
pub fn declares_locally(command: Node, document: &Document) -> bool {
    command
        .child(0)
        .is_some_and(|builtin| matches!(document.source(builtin), "local" | "declare" | "typeset"))
}

/// The locals a function's body declares whatever path it takes, and the byte each starts from.
fn unconditional_locals(body: Node, document: &Document) -> HashMap<String, usize> {
    let mut found = HashMap::new();
    for statement in syntax::named_children(body) {
        if statement
            .next_sibling()
            .is_some_and(|next| next.kind() == "&")
        {
            continue;
        }
        for local in locals(statement, document) {
            found
                .entry(document.source(local).to_owned())
                .or_insert(statement.end_byte());
        }
    }
    found
}
