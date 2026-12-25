//! Quick fixes: ShellCheck's own, and directives that turn a rule off.

use std::collections::HashMap;

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Position, Range, TextEdit, Url, WorkspaceEdit,
};
use tree_sitter::{Node, Point};

use super::directive::{self, Extended};
use super::{Finding, Reported};
use crate::document::Document;
use crate::syntax;

/// Every finding with the actions that answer it.
pub fn actions(uri: &Url, document: &Document, findings: &[Finding]) -> Vec<Reported> {
    let top: Vec<Node> = syntax::named_children(document.root());
    let header: Vec<Node> = top
        .iter()
        .copied()
        .take_while(|node| node.kind() == "comment")
        .collect();
    let first_command = top.get(header.len()).copied();

    findings
        .iter()
        .map(|finding| {
            let (id, diagnostic) = finding.diagnostic(document);
            let action = |title: String, edits| {
                CodeActionOrCommand::CodeAction(CodeAction {
                    title,
                    kind: Some(CodeActionKind::QUICKFIX),
                    diagnostics: Some(vec![diagnostic.clone()]),
                    edit: Some(WorkspaceEdit::new(HashMap::from([(uri.clone(), edits)]))),
                    ..CodeAction::default()
                })
            };
            let code = finding.code;
            let mut actions = Vec::new();
            if let Some(edits) = fix(finding, document) {
                actions.push(action(format!("Apply fix for SC{code}"), edits));
            }
            // Above the first command a directive covers the whole file, so it is not offered as
            // covering that command alone.
            if let Some(command) = command_at(document, diagnostic.range.start)
                .filter(|node| Some(*node) != first_command)
            {
                let mut comments: Vec<Node> =
                    std::iter::successors(command.prev_named_sibling(), Node::prev_named_sibling)
                        .take_while(|node| node.kind() == "comment")
                        .collect();
                comments.reverse();
                let row = command.start_position().row;
                let line = document.line(row).unwrap_or_default();
                let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
                if let Some(edit) = disable(document, code, &comments, row, indent) {
                    actions.push(action(
                        format!("Disable ShellCheck rule SC{code} for this command"),
                        vec![edit],
                    ));
                }
            }
            let (row, indent) = top_of(document);
            if let Some(edit) = disable(document, code, &header, row, indent) {
                actions.push(action(
                    format!("Disable ShellCheck rule SC{code} for the entire file"),
                    vec![edit],
                ));
            }
            Reported {
                id,
                diagnostic,
                actions,
            }
        })
        .collect()
}

/// The row a comment about the whole script goes on, and its indentation. A script inside another
/// file can start on the line after its opening quote or `|`, and be indented as a whole.
fn top_of(document: &Document) -> (usize, &str) {
    let first = (0..=document.end().row).find(|row| {
        document
            .line(*row)
            .is_some_and(|line| !line.trim().is_empty())
    });
    let line = first.and_then(|row| document.line(row)).unwrap_or_default();
    let indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
    let row = first.filter(|_| !indent.is_empty()).unwrap_or_default();
    let is_shebang = document
        .line(row)
        .is_some_and(|line| line.trim_start().starts_with("#!"));
    (row + usize::from(is_shebang), indent)
}

/// ShellCheck's own fix. Its replacements all refer to the script as it is, which is what the
/// protocol asks of edits too, except that edits may not overlap.
fn fix(finding: &Finding, document: &Document) -> Option<Vec<TextEdit>> {
    let replacements = &finding.fix.as_ref()?.replacements;
    let edits: Vec<TextEdit> = replacements
        .iter()
        .rev()
        .map(|edit| TextEdit::new(edit.at.range(document), edit.replacement.clone()))
        .collect();
    let mut ranges: Vec<Range> = edits.iter().map(|edit| edit.range).collect();
    ranges.sort_by_key(|range| (range.start, range.end));
    let apart = ranges.windows(2).all(|pair| pair[0].end <= pair[1].start);
    (apart && !edits.is_empty()).then_some(edits)
}

/// Turns a rule off in one of `comments`, or on a line of its own above `row`; none if it is off.
fn disable(
    document: &Document,
    code: u32,
    comments: &[Node],
    row: usize,
    indent: &str,
) -> Option<TextEdit> {
    for comment in comments {
        let Point { row, column } = comment.start_position();
        let line = document.line(row)?;
        if !line[..column].trim_matches([' ', '\t']).is_empty() {
            continue;
        }
        match directive::disable(line, code) {
            Extended::NoList => {}
            Extended::Covered => return None,
            Extended::Line(extended) => {
                let end = document.position(Point {
                    row,
                    column: line.len(),
                });
                return Some(TextEdit::new(
                    Range::new(Position::new(end.line, 0), end),
                    extended,
                ));
            }
        }
    }
    let newline = if document.text().contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let end = document.end();
    // A script that is only its `#!` line may not end it.
    let (at, before) = if row <= end.row {
        (Point { row, column: 0 }, "")
    } else {
        (end, newline)
    };
    let at = document.position(at);
    Some(TextEdit::new(
        Range::new(at, at),
        format!("{before}{indent}# shellcheck disable=SC{code}{newline}"),
    ))
}

/// The innermost command around `position` that starts a line, so a comment can go above it.
fn command_at(document: &Document, position: Position) -> Option<Node<'_>> {
    const COMMANDS: [&str; 17] = [
        "command",
        "declaration_command",
        "unset_command",
        "variable_assignment",
        "test_command",
        "negated_command",
        "pipeline",
        "list",
        "redirected_statement",
        "compound_statement",
        "subshell",
        "if_statement",
        "while_statement",
        "for_statement",
        "c_style_for_statement",
        "case_statement",
        "function_definition",
    ];
    // What holds whole commands. Anything else is part of one, where a comment would break it.
    const CONTAINERS: [&str; 11] = [
        "program",
        "compound_statement",
        "subshell",
        "if_statement",
        "elif_clause",
        "else_clause",
        "while_statement",
        "do_group",
        "case_item",
        "command_substitution",
        "process_substitution",
    ];
    let node = document.node_at(document.point(position))?;
    std::iter::successors(Some(node), Node::parent).find(|node| {
        let Point { row, column } = node.start_position();
        COMMANDS.contains(&node.kind())
            && !node.has_error()
            && node
                .parent()
                .is_some_and(|parent| CONTAINERS.contains(&parent.kind()))
            && document
                .line(row)
                .is_some_and(|line| line[..column].trim_matches([' ', '\t']).is_empty())
    })
}

/// The actions for the findings an editor asks about, each once.
pub fn unique<'a>(
    actions: impl Iterator<Item = &'a CodeActionOrCommand>,
) -> Vec<CodeActionOrCommand> {
    let mut unique: Vec<CodeActionOrCommand> = Vec::new();
    let edit = |action: &CodeActionOrCommand| match action {
        CodeActionOrCommand::CodeAction(action) => {
            Some((action.title.clone(), action.edit.clone()))
        }
        CodeActionOrCommand::Command(_) => None,
    };
    for action in actions {
        if !unique.iter().any(|seen| edit(seen) == edit(action)) {
            unique.push(action.clone());
        }
    }
    unique
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn finding(replacements: &[(u32, u32, &str)]) -> Finding {
        let at = |start: u32, end: u32| json!({ "line": 1, "endLine": 1, "column": start, "endColumn": end });
        let replacements: Vec<Value> = replacements
            .iter()
            .map(|(start, end, text)| {
                let mut replacement = at(*start, *end);
                replacement["replacement"] = (*text).into();
                replacement
            })
            .collect();
        let mut finding = at(1, 2);
        finding["level"] = "info".into();
        finding["code"] = 1.into();
        finding["message"] = "".into();
        finding["fix"] = json!({ "replacements": replacements });
        serde_json::from_value(finding).unwrap()
    }

    /// An editor refuses edits that overlap, and which it would apply first is not defined.
    #[test]
    fn a_fix_whose_edits_overlap_is_not_offered() {
        let document = Document::new("echo $name\n".into());
        let edits =
            |replacements: &[_]| fix(&finding(replacements), &document).map(|edits| edits.len());
        assert_eq!(edits(&[(6, 6, "\""), (11, 11, "\"")]), Some(2));
        assert_eq!(edits(&[(6, 9, "a"), (9, 11, "b")]), Some(2));
        assert_eq!(edits(&[(6, 9, "a"), (8, 11, "b")]), None);
        assert_eq!(edits(&[(8, 11, "b"), (6, 9, "a")]), None);
        assert_eq!(edits(&[]), None);
    }
}
