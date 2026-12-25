//! Changes to a script that keep what it does: extracting, inlining and rewriting.
//!
//! Bash makes much depend on when a word is expanded and in which process, so each of these is
//! offered only where the change is known to be safe, and otherwise not at all.

use std::collections::HashMap;

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Range, TextEdit, Url, WorkspaceEdit,
};
use tree_sitter::{Node, Point};

use crate::declarations::Kind;
use crate::document::{Document, Span};
use crate::functions;
use crate::rename;
use crate::syntax;
use crate::workspace::Workspace;

struct Assist {
    title: String,
    kind: CodeActionKind,
    edits: Vec<(Span, String)>,
}

/// What can be done at `range`: a cursor if it is empty, or else a selection.
pub fn assists(
    workspace: &Workspace,
    uri: &Url,
    range: Range,
    is_bash: bool,
) -> Vec<CodeActionOrCommand> {
    let Some(document) = workspace.document(uri) else {
        return Vec::new();
    };
    let selection = trimmed(
        document,
        Span {
            start: document.point(range.start),
            end: document.point(range.end),
        },
    );
    let mut found = Vec::new();
    if let Some(selection) = selection {
        found.extend(extract_variable(document, selection));
        found.extend(extract_function(document, selection));
    }
    let point = document.point(range.start);
    found.extend(inline(workspace, uri, document, point));
    if let Some(node) = document.node_at(point) {
        found.extend(rewrites(document, node, is_bash));
    }
    found
        .into_iter()
        .map(|assist| {
            let edits = assist
                .edits
                .into_iter()
                .map(|(span, text)| TextEdit::new(document.range(span), text))
                .collect();
            CodeActionOrCommand::CodeAction(CodeAction {
                title: assist.title,
                kind: Some(assist.kind),
                edit: Some(WorkspaceEdit::new(HashMap::from([(uri.clone(), edits)]))),
                ..CodeAction::default()
            })
        })
        .collect()
}

/// A selection without the spaces at its ends; none if that leaves nothing.
fn trimmed(document: &Document, span: Span) -> Option<Span> {
    let (start, end) = (document.offset(span.start), document.offset(span.end));
    let text = document.text().get(start..end)?;
    let from = start + (text.len() - text.trim_start().len());
    let to = from + text.trim().len();
    (from < to).then(|| Span {
        start: document.point_at(from),
        end: document.point_at(to),
    })
}

/// The kinds of node whose children are commands run in turn.
const BODIES: [&str; 9] = [
    "program",
    "compound_statement",
    "do_group",
    "subshell",
    "command_substitution",
    "if_statement",
    "elif_clause",
    "else_clause",
    "case_item",
];

/// Whether `node`, a child of `parent`, is one of the commands `parent` runs in turn, rather than
/// its condition or its pattern.
fn is_statement(node: Node, parent: Node) -> bool {
    const STATEMENTS: [&str; 19] = [
        "command",
        "comment",
        "declaration_command",
        "unset_command",
        "test_command",
        "negated_command",
        "variable_assignment",
        "variable_assignments",
        "redirected_statement",
        "list",
        "pipeline",
        "subshell",
        "compound_statement",
        "function_definition",
        "if_statement",
        "case_statement",
        "for_statement",
        "c_style_for_statement",
        "while_statement",
    ];
    // `((…))` is a compound statement too, with an expression inside.
    let is_arithmetic = parent.child(0).is_some_and(|open| open.kind() == "((");
    if is_arithmetic || !STATEMENTS.contains(&node.kind()) {
        return false;
    }
    let after = match parent.kind() {
        "if_statement" | "elif_clause" => "then",
        "case_item" => ")",
        kind => return BODIES.contains(&kind),
    };
    std::iter::successors(node.prev_sibling(), Node::prev_sibling)
        .any(|before| before.kind() == after)
        && !matches!(node.kind(), "elif_clause" | "else_clause")
}

/// The command in a body that `node` is part of, and whether everything in `node` is expanded
/// exactly once, before anything else of that command has run.
fn statement(node: Node) -> Option<(Node, bool)> {
    let mut at = node;
    let mut first = true;
    loop {
        let parent = at.parent()?;
        if is_statement(at, parent) {
            return Some((at, first));
        }
        match parent.kind() {
            "case_item" | "function_definition" | "heredoc_redirect" => return None,
            "list" | "pipeline" => first &= parent.named_child(0) == Some(at),
            "while_statement" | "c_style_for_statement" | "elif_clause" => first = false,
            _ => {}
        }
        at = parent;
    }
}

fn extract_variable(document: &Document, selection: Span) -> Option<Assist> {
    let node = document
        .root()
        .named_descendant_for_point_range(selection.start, selection.end)
        .filter(|node| Span::of(*node) == selection)?;
    // Of a chain of nodes over the same text, the outermost says what the text is for.
    let node = syntax::ancestors(node)
        .take_while(|parent| Span::of(*parent) == selection)
        .last()
        .filter(|parent| parent.kind() != "command_name")
        .unwrap_or(node);
    let parent = node.parent()?;
    let text = document.source(node);
    let expands = !syntax::descendants(
        node,
        &[
            "simple_expansion",
            "expansion",
            "command_substitution",
            "arithmetic_expansion",
            "process_substitution",
        ],
        node.start_position(),
    )
    .is_empty();
    let is_bare = match node.kind() {
        // Assigning these skips the splitting an argument has, so the use must still be split.
        "simple_expansion" | "expansion" | "command_substitution" => true,
        "string" | "raw_string" | "number" => false,
        "word" if text.chars().all(is_plain) => false,
        _ => return None,
    };
    let in_string = parent.kind() == "string";
    if matches!(
        parent.kind(),
        "command_name" | "function_definition" | "case_item" | "heredoc_body" | "heredoc_redirect"
    ) || text.contains("$@")
        || text.contains("$*")
        || text.contains("[@]")
        || (parent.kind() == "binary_expression"
            && parent
                .child_by_field_name("operator")
                .is_some_and(|operator| document.source(operator) == "=~"))
        || (parent.kind() == "variable_assignment"
            && parent.child_by_field_name("value") != Some(node))
        || parent.kind() == "declaration_command"
        // What a script sources is only known while it is written there.
        || (parent.kind() == "command"
            && functions::command_name(parent)
                .is_some_and(|name| matches!(document.source(name), "source" | "." | "load")))
    {
        return None;
    }
    let (statement, first) = statement(node)?;
    if expands && !first {
        return None;
    }
    let name = fresh(document, "value");
    let value = if in_string {
        format!("\"{text}\"")
    } else {
        text.to_owned()
    };
    let joined = || {
        document.text()[node.end_byte()..]
            .starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_')
    };
    let replacement = if parent.kind() == "concatenation" || (in_string && joined()) {
        format!("${{{name}}}")
    } else if in_string || is_bare {
        format!("${name}")
    } else {
        format!("\"${name}\"")
    };
    let local = if in_function(statement) { "local " } else { "" };
    let start = statement.start_position();
    let before = &document.line(start.row)?[..start.column];
    let separator = if before.trim().is_empty() {
        format!("\n{before}")
    } else {
        "; ".to_owned()
    };
    Some(Assist {
        title: "Extract into variable".into(),
        kind: CodeActionKind::REFACTOR_EXTRACT,
        edits: vec![
            (
                Span { start, end: start },
                format!("{local}{name}={value}{separator}"),
            ),
            (selection, replacement),
        ],
    })
}

/// Whether `local` works at `node`.
fn in_function(node: Node) -> bool {
    syntax::ancestor(node, &["function_definition"]).is_some()
}

/// Characters that mean nothing to bash in any word, quoted or not.
fn is_plain(character: char) -> bool {
    character.is_alphanumeric() || "_./:@%+,-".contains(character)
}

/// `name`, or the first of `name2`, `name3` and so on that the script does not use.
fn fresh(document: &Document, name: &str) -> String {
    let used = |name: &str| {
        document
            .text()
            .split(|character: char| !character.is_alphanumeric() && character != '_')
            .any(|word| word == name)
    };
    if !used(name) {
        return name.to_owned();
    }
    (2..)
        .map(|number| format!("{name}{number}"))
        .find(|name| !used(name))
        .expect("a script uses finitely many names")
}

fn extract_function(document: &Document, selection: Span) -> Option<Assist> {
    let node = document
        .root()
        .named_descendant_for_point_range(selection.start, selection.end)?;
    // Either one command or a run of them in one body.
    let whole = std::iter::successors(Some(node), Node::parent)
        .take_while(|node| Span::of(*node) == selection)
        .find(|node| {
            node.parent()
                .is_some_and(|parent| is_statement(*node, parent))
        });
    let parent = match whole {
        Some(node) => node.parent()?,
        None => node,
    };
    let chosen: Vec<Node> = syntax::named_children(parent)
        .into_iter()
        .filter(|child| {
            child.start_position() >= selection.start && child.end_position() <= selection.end
        })
        .collect();
    let (first, last) = (chosen.first()?, chosen.last()?);
    let ends = document.offset(selection.end);
    if first.start_position() != selection.start
        || !matches!(document.text().get(last.end_byte()..ends)?.trim(), "" | ";")
        || !chosen.iter().all(|child| is_statement(*child, parent))
        || chosen.iter().all(|child| child.kind() == "comment")
        || matches!(&chosen[..], [only] if only.kind() == "function_definition")
        // A call before the function's own definition would find nothing.
        || parent.has_error()
    {
        return None;
    }

    let mut takes_arguments = false;
    let mut keeps_layout = false;
    let mut safe = true;
    for child in &chosen {
        syntax::walk(*child, |node, _| {
            let text = document.source(node);
            match node.kind() {
                "function_definition" => return false,
                // These would belong to the new function.
                "declaration_command" if crate::declarations::declares_locally(node, document) => {
                    safe = false
                }
                "command" => {
                    match functions::command_name(node).map(|name| document.source(name)) {
                        Some("return" | "shift" | "set" | "getopts" | "local" | "caller") => {
                            safe = false
                        }
                        Some("break" | "continue") => {
                            safe &= syntax::ancestor(
                                node,
                                &["for_statement", "while_statement", "c_style_for_statement"],
                            )
                            .is_some_and(|lines| lines.start_position() >= selection.start);
                        }
                        _ => {}
                    }
                }
                "variable_name" if text != "0" && text.parse::<usize>().is_ok() => {
                    takes_arguments = true
                }
                "variable_name" if matches!(text, "FUNCNAME" | "BASH_LINENO" | "BASH_SOURCE") => {
                    safe = false
                }
                "special_variable_name" if matches!(text, "@" | "*" | "#") => {
                    takes_arguments = true
                }
                // The status of what ran before, which calling a function keeps only for its first command.
                "special_variable_name" if text == "?" => safe = false,
                "string" | "raw_string" | "ansi_c_string" | "heredoc_redirect" => {
                    keeps_layout |= node.start_position().row != node.end_position().row;
                }
                _ => {}
            }
            true
        });
    }
    if !safe {
        return None;
    }

    let mut outermost = *first;
    while let Some(parent) = outermost
        .parent()
        .filter(|parent| parent.kind() != "program")
    {
        outermost = parent;
    }
    let mut row = outermost.start_position().row;
    // A script inside another file can be indented as a whole.
    let margin = document
        .line(row)?
        .get(..outermost.start_position().column)
        .filter(|margin| margin.trim().is_empty())?;
    // A function's comment stays with it.
    if outermost.kind() == "function_definition" {
        while row > 0
            && document.line(row - 1)?.trim_start().starts_with('#')
            && !document.line(row - 1)?.trim_start().starts_with("#!")
        {
            row -= 1;
        }
    }

    let start = first.start_position();
    let unit = indent_unit(document, margin);
    let indent = &document.line(start.row)?[..start.column];
    let indent = if indent.trim().is_empty() { indent } else { "" };
    let text = document.text()[first.start_byte()..ends].trim_end();
    let body = if keeps_layout {
        format!("{margin}{unit}{text}")
    } else {
        text.lines()
            .enumerate()
            .map(|(at, line)| {
                let line = if at == 0 {
                    line
                } else {
                    line.strip_prefix(indent).unwrap_or(line)
                };
                if line.is_empty() {
                    String::new()
                } else {
                    format!("{margin}{unit}{line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let name = fresh(document, "extracted");
    let arguments = if takes_arguments { " \"$@\"" } else { "" };
    let tail = if document.text()[..ends].ends_with(';') {
        ";"
    } else {
        ""
    };
    let above = Point { row, column: 0 };
    Some(Assist {
        title: "Extract into function".into(),
        kind: CodeActionKind::REFACTOR_EXTRACT,
        edits: vec![
            (
                Span {
                    start: above,
                    end: above,
                },
                format!("{margin}{name}() {{\n{body}\n{margin}}}\n\n"),
            ),
            (selection, format!("{name}{arguments}{tail}")),
        ],
    })
}

/// What the script indents by: how far its first indented line is from `margin`, where its
/// outermost commands start.
fn indent_unit(document: &Document, margin: &str) -> String {
    document
        .text()
        .lines()
        .find_map(|line| {
            let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
            let is_code = !line.trim().is_empty() && !line.trim_start().starts_with('#');
            let indent = indent.strip_prefix(margin)?;
            match indent.chars().next().filter(|_| is_code)? {
                '\t' => Some("\t".to_owned()),
                _ => Some(indent.to_owned()),
            }
        })
        .unwrap_or_else(|| "  ".to_owned())
}

/// Puts a variable's value where it is used, if it is set once, to something that is never
/// expanded, before all of its uses.
fn inline(workspace: &Workspace, uri: &Url, document: &Document, point: Point) -> Option<Assist> {
    // On the `$` of `$name` too.
    let point = match document.node_at(point)? {
        node if syntax::is_expansion(node.parent()?) => {
            syntax::first_variable(node.parent()?)?.start_position()
        }
        _ => point,
    };
    let target = rename::target(document, point).filter(|target| target.kind == Kind::Variable)?;
    let uses = workspace.uses(uri, document.position(point), &target);
    let [(script, uses)] = &uses[..] else {
        return None;
    };
    if script != uri {
        return None;
    }
    let mut assignment = None;
    let mut replaced = Vec::new();
    for range in uses {
        let node = document.node_at(document.point(range.start))?;
        if node.kind() != "variable_name" {
            return None;
        }
        let parent = node.parent()?;
        match parent.kind() {
            "variable_assignment" if parent.child_by_field_name("name") == Some(node) => {
                if assignment.replace(parent).is_some() {
                    return None;
                }
            }
            "simple_expansion" => replaced.push(parent),
            // Only `${name}`; any more changes the value.
            "expansion" if parent.named_child_count() == 1 && parent.child_count() == 3 => {
                replaced.push(parent)
            }
            _ => return None,
        }
    }
    let assignment = assignment?;
    let value = syntax::literal(assignment.child_by_field_name("value")?, document.text())
        .or_else(|| {
            let value = assignment.child_by_field_name("value")?;
            (value.kind() == "number").then(|| document.source(value).to_owned())
        })
        .filter(|value| !value.is_empty() && value.chars().all(is_plain))?;
    if !document.source(assignment).contains('=') || document.source(assignment).contains("+=") {
        return None;
    }
    let command = assignment.parent()?;
    let whole = if command.kind() == "declaration_command" {
        if command.child_count() != 2 || document.source(command.child(0)?) != "local" {
            return None;
        }
        command
    } else {
        assignment
    };
    let body = whole
        .parent()
        .filter(|parent| is_statement(whole, *parent))?;
    let follows = |node: &Node| {
        node.start_byte() >= whole.end_byte()
            && syntax::ancestors(*node).any(|around| around == body)
    };
    if replaced.is_empty() || !replaced.iter().all(follows) {
        return None;
    }
    let mut edits = vec![(statement_line(document, whole), String::new())];
    edits.extend(
        replaced
            .into_iter()
            .map(|node| (Span::of(node), value.clone())),
    );
    Some(Assist {
        title: format!("Inline `{}`", target.name),
        kind: CodeActionKind::REFACTOR_INLINE,
        edits,
    })
}

/// What to take away to remove a command: its line if it is alone there, or else it and what
/// separates it from the next.
fn statement_line(document: &Document, node: Node) -> Span {
    let span = Span::of(node);
    let line = document.line(span.end.row).unwrap_or_default();
    let before = document
        .line(span.start.row)
        .and_then(|line| line.get(..span.start.column))
        .unwrap_or_default();
    let rest = line.get(span.end.column..).unwrap_or_default();
    let after = rest
        .trim_start()
        .strip_prefix(';')
        .unwrap_or(rest)
        .trim_start();
    if before.trim().is_empty() && after.is_empty() {
        let next = Point {
            row: span.end.row + 1,
            column: 0,
        };
        return Span {
            start: Point {
                row: span.start.row,
                column: 0,
            },
            end: if document.line(next.row).is_some() {
                next
            } else {
                document.end()
            },
        };
    }
    Span {
        start: span.start,
        end: Point {
            row: span.end.row,
            column: line.len() - after.len(),
        },
    }
}

fn rewrites(document: &Document, node: Node, is_bash: bool) -> Vec<Assist> {
    let rewrite = |title: &str, edits| Assist {
        title: title.into(),
        kind: CodeActionKind::REFACTOR_REWRITE,
        edits,
    };
    let mut found = Vec::new();
    let mut inside_body = false;
    for node in std::iter::successors(Some(node), Node::parent) {
        // Of what surrounds the cursor, only the command it is in is meant.
        if inside_body {
            break;
        }
        let text = document.source(node);
        match node.kind() {
            "command_substitution"
                if text.starts_with('`')
                    && text.len() > 2
                    && !text.contains('\\')
                    // The grammar can pair backticks wrongly, which shows as one pair in another.
                    && !text[1..text.len() - 1].contains('`')
                    && !syntax::ancestors(node).any(|around| {
                        around.kind() == "command_substitution"
                            && document.source(around).starts_with('`')
                    }) =>
            {
                found.push(rewrite(
                    "Replace backticks with `$(…)`",
                    vec![(Span::of(node), format!("$({})", &text[1..text.len() - 1]))],
                ));
            }
            "simple_expansion" => {
                let name = text.strip_prefix('$').filter(|name| {
                    // `$1b` is `${1}b`, which the grammar does not say.
                    !name.starts_with(|first: char| first.is_ascii_digit()) || name.len() == 1
                });
                if let Some(name) = name.filter(|name| {
                    name.chars()
                        .all(|character| character.is_alphanumeric() || character == '_')
                }) {
                    found.push(rewrite(
                        "Add braces",
                        vec![(Span::of(node), format!("${{{name}}}"))],
                    ));
                }
            }
            "test_command" if is_bash && text.starts_with("[ ") => {
                if let Some(assist) = double_brackets(document, node) {
                    found.push(assist);
                }
            }
            "declaration_command" => found.extend(split_declaration(document, node)),
            "if_statement" => found.extend(invert(document, node)),
            "function_definition" => {
                if let (Some(name), Some(body)) = (
                    node.child_by_field_name("name"),
                    node.child_by_field_name("body"),
                ) && text.starts_with("function ")
                    && body.kind() == "compound_statement"
                {
                    found.push(rewrite(
                        "Write as `name() {`",
                        vec![(
                            Span {
                                start: node.start_position(),
                                end: body.start_position(),
                            },
                            format!("{}() ", document.source(name)),
                        )],
                    ));
                }
            }
            _ => {}
        }
        inside_body = node.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                "do_group" | "compound_statement" | "program" | "subshell" | "command_substitution"
            ) && parent.kind() != "command_substitution"
        });
    }
    found
}

/// `[ … ]` as `[[ … ]]`, unless something in it means one thing in the first and another in the
/// second.
fn double_brackets(document: &Document, node: Node) -> Option<Assist> {
    let text = document.source(node);
    let inner = text.strip_prefix('[')?.strip_suffix(']')?;
    let is_other = |word: &str| matches!(word, "-a" | "-o" | "<" | ">" | "(" | ")");
    if inner.contains('\\') || inner.split_whitespace().any(is_other) {
        return None;
    }
    // Unquoted, the right of `=` is a pattern in `[[`.
    let mut patterns = false;
    syntax::walk(node, |node, _| {
        if node.kind() == "binary_expression"
            && let Some(right) = syntax::last_child(node)
        {
            patterns |= !matches!(right.kind(), "string" | "raw_string" | "number")
                && !document.source(right).chars().all(is_plain);
        }
        true
    });
    (!patterns).then(|| Assist {
        title: "Replace `[` with `[[`".into(),
        kind: CodeActionKind::REFACTOR_REWRITE,
        edits: vec![(Span::of(node), format!("[[{inner}]]"))],
    })
}

/// `local a=$(b)` as two commands, so that the status of `b` is not lost.
fn split_declaration(document: &Document, node: Node) -> Option<Assist> {
    let builtin = document.source(node.child(0)?);
    let assignment = node.child(1).filter(|_| node.child_count() == 2)?;
    let (name, value) = (
        assignment.child_by_field_name("name")?,
        assignment.child_by_field_name("value")?,
    );
    let runs =
        !syntax::descendants(value, &["command_substitution"], value.start_position()).is_empty();
    if assignment.kind() != "variable_assignment" || name.kind() != "variable_name" || !runs {
        return None;
    }
    is_statement(node, node.parent()?).then_some(())?;
    let (name, assignment) = (document.source(name), document.source(assignment));
    let start = node.start_position();
    let before = &document.line(start.row)?[..start.column];
    let separator = if before.trim().is_empty() {
        format!("\n{before}")
    } else {
        "; ".into()
    };
    let text = match builtin {
        "local" => format!("local {name}{separator}{assignment}"),
        "export" | "readonly" => format!("{assignment}{separator}{builtin} {name}"),
        _ => return None,
    };
    Some(Assist {
        title: format!("Split `{builtin}` from the assignment"),
        kind: CodeActionKind::REFACTOR_REWRITE,
        edits: vec![(Span::of(node), text)],
    })
}

/// Swaps the two branches of an `if` with a single `else`.
fn invert(document: &Document, node: Node) -> Option<Assist> {
    let children = syntax::children(node);
    let place = |kind: &str| children.iter().position(|child| child.kind() == kind);
    let (then, other) = (place("then")?, place("else_clause")?);
    if place("elif_clause").is_some() || node.has_error() {
        return None;
    }
    let condition = match &children[1..then] {
        [only] => *only,
        [only, end] if end.kind() == ";" => *only,
        _ => return None,
    };
    // A list or a pipeline would need grouping, and `$?` in a branch would change.
    let source = document.source(condition);
    let negated = match condition.kind() {
        "negated_command" => source.strip_prefix('!')?.trim_start().to_owned(),
        "command" | "test_command" => format!("! {source}"),
        _ => return None,
    };
    if document.source(node).contains("$?") {
        return None;
    }
    let other = children[other];
    let keyword = other.child(0)?;
    let end = children.last().filter(|end| end.kind() == "fi")?;
    let first = Span {
        start: children[then].end_position(),
        end: other.start_position(),
    };
    let second = Span {
        start: keyword.end_position(),
        end: end.start_position(),
    };
    let text = |span: Span| {
        document.text()[document.offset(span.start)..document.offset(span.end)].to_owned()
    };
    let (yes, no) = (text(first), text(second));
    Some(Assist {
        title: "Invert `if`".into(),
        kind: CodeActionKind::REFACTOR_REWRITE,
        edits: vec![(Span::of(condition), negated), (first, no), (second, yes)],
    })
}
