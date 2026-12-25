//! The variables `read`, `mapfile` and `readarray` set.
//!
//! These are ordinary arguments to the grammar, so they are found by reading each command's options
//! as the builtin would. Only names written out in full count: nothing is guessed about `REPLY`,
//! an expansion, or a word that joins a name to something else.

use std::collections::HashMap;

use tree_sitter::{Node, Point};

use crate::document::{Document, Span};
use crate::syntax;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Input {
    pub name: String,
    /// The name alone, without quotes or the option it is attached to.
    pub span: Span,
}

/// Every such variable in the script, by the id of the argument that names it.
pub fn collect(document: &Document) -> HashMap<usize, Input> {
    let mut inputs = HashMap::new();
    syntax::walk(document.root(), |node, _| {
        if node.kind() == "command" {
            inputs.extend(of_command(node, document));
        }
        true
    });
    inputs
}

fn of_command(command: Node, document: &Document) -> Vec<(usize, Input)> {
    let builtin = command
        .child_by_field_name("name")
        .map(|name| document.source(name));
    let is_read = match builtin {
        Some("read") => true,
        Some("readarray" | "mapfile") => false,
        _ => return Vec::new(),
    };
    // A pipeline's stage or a background job is a process of its own, so nothing outside it sees
    // what it reads.
    let in_background = |node: Node| node.next_sibling().is_some_and(|next| next.kind() == "&");
    if in_background(command)
        || syntax::ancestors(command).any(|node| {
            matches!(
                node.kind(),
                "pipeline" | "command_substitution" | "process_substitution"
            ) || in_background(node)
        })
    {
        return Vec::new();
    }

    let (flags, with_values) = if is_read {
        ("ersE", "adinNptu")
    } else {
        ("t", "dnOscuC")
    };
    let arguments: Vec<Node> = command
        .children_by_field_name("argument", &mut command.walk())
        .collect();
    let mut found = Vec::new();
    // `read -a name` ignores the names after it. `Some(None)` is an array named by an expansion.
    let mut array: Option<Option<(usize, Input)>> = None;
    let mut options = true;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        if options {
            // An expansion might be an option, which changes what every later word means.
            let Some(value) = syntax::literal(argument, document.text()) else {
                return Vec::new();
            };
            if value == "--" {
                options = false;
                continue;
            }
            if value.len() > 1 && value.starts_with('-') {
                for (at, option) in value.char_indices().skip(1) {
                    if flags.contains(option) {
                        continue;
                    }
                    if !with_values.contains(option) {
                        return Vec::new();
                    }
                    let after = at + option.len_utf8();
                    let attached = after < value.len();
                    let operand = if attached {
                        Some(argument)
                    } else {
                        arguments.next()
                    };
                    let Some(operand) = operand.filter(|operand| {
                        operand.kind() == "number"
                            || syntax::literal(*operand, document.text()).is_some()
                    }) else {
                        return Vec::new();
                    };
                    if option == 'a' && is_read {
                        array = Some(destination(
                            operand,
                            if attached { after } else { 0 },
                            document,
                        ));
                    }
                    break;
                }
                continue;
            }
            options = false;
        }
        if array.is_some() {
            continue;
        }
        let Some(input) = destination(argument, 0, document) else {
            break;
        };
        found.push(input);
        if !is_read {
            break;
        }
    }
    match array {
        Some(array) => array.into_iter().collect(),
        None => found,
    }
}

/// The name in `node` from byte `skip` of what it says, if it is one token an edit can replace.
fn destination(node: Node, skip: usize, document: &Document) -> Option<(usize, Input)> {
    let written = document.source(node);
    let (value, quote) = match node.kind() {
        "word" => (written, 0),
        "string" | "raw_string" => (syntax::unquoted(written), 1),
        _ => return None,
    };
    if syntax::literal(node, document.text())? != value {
        return None;
    }
    let name = value.get(skip..).filter(|name| is_name(name))?;
    let start = node.start_position();
    let start = Point {
        row: start.row,
        column: start.column + quote + skip,
    };
    let end = Point {
        row: start.row,
        column: start.column + name.len(),
    };
    Some((
        node.id(),
        Input {
            name: name.to_owned(),
            span: Span { start, end },
        },
    ))
}

/// Whether bash accepts `name` as a variable's.
pub fn is_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}
