//! Walking tree-sitter's bash tree.
//!
//! Every walk uses a cursor rather than recursion, so a deeply nested script cannot overflow the
//! stack, and carries the enclosing function along: `Node::parent` searches down from the root,
//! which makes asking it of every node quadratic in a long script.

use tree_sitter::{Language, Node, Parser, Point, Tree};

pub fn language() -> Language {
    tree_sitter_bash::LANGUAGE.into()
}

/// `old` is the tree of the text before it was edited, told of each edit, which saves reading again
/// what did not change.
pub fn parse(text: &str, old: Option<&Tree>) -> Tree {
    let mut parser = Parser::new();
    parser
        .set_language(&language())
        .expect("the grammar's ABI is one this tree-sitter reads");
    parser
        .parse(text, old)
        .expect("a parser with a language and no cancellation returns a tree")
}

/// Visits `root` and its descendants in document order, with the function each is inside of.
/// Returning false skips a node's children.
pub fn walk<'t>(root: Node<'t>, mut visit: impl FnMut(Node<'t>, Option<Node<'t>>) -> bool) {
    let mut cursor = root.walk();
    let mut functions: Vec<Node<'t>> = Vec::new();
    loop {
        let node = cursor.node();
        let descend = visit(node, functions.last().copied());
        if descend && cursor.goto_first_child() {
            if node.kind() == "function_definition" {
                functions.push(node);
            }
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
            if functions.last() == Some(&cursor.node()) {
                functions.pop();
            }
        }
    }
}

/// `node` and its descendants of any of `kinds` that end after `from`.
pub fn descendants<'t>(node: Node<'t>, kinds: &[&str], from: Point) -> Vec<Node<'t>> {
    let mut found = Vec::new();
    walk(node, |node, _| {
        if node.end_position() <= from {
            return false;
        }
        if kinds.contains(&node.kind()) {
            found.push(node);
        }
        true
    });
    found
}

/// The first variable name in `node`: for an assignment or a loop, the one it sets.
pub fn first_variable(node: Node) -> Option<Node> {
    let mut found = None;
    walk(node, |node, _| {
        if found.is_none() && node.kind() == "variable_name" {
            found = Some(node);
        }
        found.is_none()
    });
    found
}

pub fn ancestors(node: Node) -> impl Iterator<Item = Node> {
    std::iter::successors(node.parent(), Node::parent)
}

pub fn ancestor<'t>(node: Node<'t>, kinds: &[&str]) -> Option<Node<'t>> {
    ancestors(node).find(|node| kinds.contains(&node.kind()))
}

pub fn children(node: Node) -> Vec<Node> {
    node.children(&mut node.walk()).collect()
}

pub fn named_children(node: Node) -> Vec<Node> {
    node.named_children(&mut node.walk()).collect()
}

pub fn last_child(node: Node) -> Option<Node> {
    node.child(node.child_count().checked_sub(1)?)
}

pub fn text<'s>(node: Node, source: &'s str) -> &'s str {
    &source[node.byte_range()]
}

pub fn is_expansion(node: Node) -> bool {
    matches!(node.kind(), "expansion" | "simple_expansion")
}

/// What a word, a quoted string or several run together say, if nothing in them is expanded.
pub fn literal(node: Node, source: &str) -> Option<String> {
    match node.kind() {
        "concatenation" => named_children(node)
            .into_iter()
            .map(|child| literal(child, source))
            .collect(),
        "word" => Some(text(node, source).to_owned()),
        "string" | "raw_string" => match named_children(node)[..] {
            [] => Some(unquoted(text(node, source)).to_owned()),
            [content] if content.kind() == "string_content" => {
                Some(text(content, source).to_owned())
            }
            _ => None,
        },
        _ => None,
    }
}

/// `text` without its first and last characters, which are its quotes.
pub fn unquoted(text: &str) -> &str {
    let mut characters = text.chars();
    characters.next();
    characters.next_back();
    characters.as_str()
}

/// The subshell or function a name in `node` can be local to. A function whose body is a subshell
/// is scoped by the subshell.
pub fn scope(node: Node) -> Option<Node> {
    ancestors(node).find(|node| {
        node.kind() == "subshell"
            || (node.kind() == "function_definition"
                && last_child(*node).is_some_and(|body| body.kind() == "compound_statement"))
    })
}
