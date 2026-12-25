//! Following calls: what is being called, who calls it, and what each argument is for.

use std::collections::HashMap;

use indexmap::IndexMap;
use lsp_types::*;
use tree_sitter::Node;

use crate::completion;
use crate::document::{Document, Span};
use crate::functions::{self, Function, Functions};
use crate::rename;
use crate::syntax;
use crate::workspace::{self, Workspace};

pub fn signature_help(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<SignatureHelp> {
    let document = workspace.document(uri)?;
    let point = document.point(position);
    let (call, argument) = functions::call_at(document, point)?;
    let name = document.source(functions::command_name(call)?);
    let function = Functions::of(workspace, workspace.entry(uri)?.0).called(name, point)?;
    let parameters = function.parameters();
    if parameters.is_empty() {
        return None;
    }
    let (label, places) = functions::signature(name, &parameters);
    // Every argument past the last belongs to it, if it takes the rest.
    let last = parameters.len() - 1;
    let active = if parameters[last].rest {
        argument.min(last)
    } else {
        argument
    };
    Some(SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation: workspace::comment_above(
                function.document,
                function.node.start_position().row,
            )
            .map(|comment| Documentation::MarkupContent(completion::markdown(comment))),
            parameters: Some(
                places
                    .into_iter()
                    .map(|place| ParameterInformation {
                        label: ParameterLabel::LabelOffsets(place),
                        documentation: None,
                    })
                    .collect(),
            ),
            active_parameter: u32::try_from(active).ok(),
        }],
        active_signature: Some(0),
        active_parameter: u32::try_from(active).ok(),
    })
}

/// The name of the parameter each argument is for, where the argument does not say it already.
pub fn hints(workspace: &Workspace, uri: &Url, range: Range) -> Vec<InlayHint> {
    let Some((uri, script)) = workspace.entry(uri) else {
        return Vec::new();
    };
    let document = &script.document;
    let (from, to) = (document.point(range.start), document.point(range.end));
    let functions = Functions::of(workspace, uri);
    let mut known = HashMap::new();
    let mut hints = Vec::new();
    syntax::walk(document.root(), |node, _| {
        if node.end_position() < from || node.start_position() > to {
            return false;
        }
        let Some(name) = functions::command_name(node).filter(|_| node.kind() == "command") else {
            return true;
        };
        let Some(function) = functions.called(document.source(name), node.start_position()) else {
            return true;
        };
        let parameters = known
            .entry((function.uri, function.node.id()))
            .or_insert_with(|| function.parameters());
        for (argument, parameter) in functions::arguments(node).into_iter().zip(&*parameters) {
            if functions::is_many(argument, document) {
                break;
            }
            let says = document
                .source(argument)
                .trim_matches(|character| "\"'${}".contains(character))
                .eq_ignore_ascii_case(&parameter.name);
            if parameter.is_named() && parameter.name != "@" && !says {
                hints.push(InlayHint {
                    position: document.position(argument.start_position()),
                    label: InlayHintLabel::String(format!(
                        "{}{}:",
                        parameter.name,
                        if parameter.rest { "…" } else { "" }
                    )),
                    kind: Some(InlayHintKind::PARAMETER),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: Some(true),
                    data: None,
                });
            }
        }
        true
    });
    hints
}

/// The function named at `position`, where it is declared or called.
fn function_at<'w>(
    workspace: &'w Workspace,
    uri: &Url,
    position: Position,
) -> Option<Function<'w>> {
    let (uri, script) = workspace.entry(uri)?;
    let document = &script.document;
    let point = document.point(position);
    let node = document.node_at(point)?;
    let parent = node.parent()?;
    match parent.kind() {
        "function_definition" if parent.child_by_field_name("name") == Some(node) => {
            Some(Function {
                uri,
                document,
                node: parent,
            })
        }
        "command_name" => Functions::of(workspace, uri).called(document.source(node), point),
        _ => None,
    }
}

pub fn calls_of(
    workspace: &Workspace,
    uri: &Url,
    position: Position,
) -> Option<Vec<CallHierarchyItem>> {
    Some(vec![item(&function_at(workspace, uri, position)?)?])
}

fn item(function: &Function) -> Option<CallHierarchyItem> {
    let document = function.document;
    let parameters = functions::signature("", &function.parameters()).0;
    Some(CallHierarchyItem {
        name: function.name().to_owned(),
        kind: SymbolKind::FUNCTION,
        tags: None,
        detail: Some(parameters.trim().to_owned()).filter(|detail| !detail.is_empty()),
        uri: function.uri.clone(),
        range: document.range(Span::of(function.node)),
        selection_range: document.range(Span::of(function.name_node()?)),
        data: None,
    })
}

/// A script, as what makes the calls that are in none of its functions.
fn whole(uri: &Url, document: &Document) -> CallHierarchyItem {
    let name = uri
        .path_segments()
        .and_then(|mut parts| parts.next_back())
        .unwrap_or_default();
    CallHierarchyItem {
        name: name.to_owned(),
        kind: SymbolKind::FILE,
        tags: None,
        detail: None,
        uri: uri.clone(),
        range: document.range(Span::of(document.root())),
        selection_range: Range::default(),
        data: None,
    }
}

pub fn incoming(workspace: &Workspace, of: &CallHierarchyItem) -> Vec<CallHierarchyIncomingCall> {
    if of.kind == SymbolKind::FILE {
        return Vec::new();
    }
    let mut calls: IndexMap<(Url, usize), CallHierarchyIncomingCall> = IndexMap::new();
    for Location { uri, range } in workspace.references(&of.uri, of.selection_range.start) {
        let Some((uri, script)) = workspace.entry(&uri) else {
            continue;
        };
        let document = &script.document;
        let span = Span {
            start: document.point(range.start),
            end: document.point(range.end),
        };
        if rename::sets(document, span) {
            continue;
        }
        let caller = document
            .node_at(span.start)
            .and_then(|node| syntax::ancestor(node, &["function_definition"]))
            .map(|node| Function {
                uri,
                document,
                node,
            });
        let from = caller.as_ref().and_then(item);
        calls
            .entry((
                uri.clone(),
                caller.map_or(0, |caller| caller.node.start_byte() + 1),
            ))
            .or_insert_with(|| CallHierarchyIncomingCall {
                from: from.unwrap_or_else(|| whole(uri, document)),
                from_ranges: Vec::new(),
            })
            .from_ranges
            .push(range);
    }
    calls.into_values().collect()
}

pub fn outgoing(workspace: &Workspace, of: &CallHierarchyItem) -> Vec<CallHierarchyOutgoingCall> {
    let Some((uri, script)) = workspace.entry(&of.uri) else {
        return Vec::new();
    };
    let document = &script.document;
    let within: Option<Node> = if of.kind == SymbolKind::FILE {
        Some(document.root())
    } else {
        function_at(workspace, uri, of.selection_range.start).map(|function| function.node)
    };
    let Some(within) = within else {
        return Vec::new();
    };
    let functions = Functions::of(workspace, uri);
    let mut calls: IndexMap<(Url, usize), CallHierarchyOutgoingCall> = IndexMap::new();
    syntax::walk(within, |node, _| {
        if node.kind() == "function_definition" && node != within {
            return false;
        }
        if node.kind() == "command"
            && let Some(name) = functions::command_name(node)
            && let Some(called) = functions.called(document.source(name), node.start_position())
            && let Some(to) = item(&called)
        {
            calls
                .entry((called.uri.clone(), called.node.start_byte()))
                .or_insert_with(|| CallHierarchyOutgoingCall {
                    to,
                    from_ranges: Vec::new(),
                })
                .from_ranges
                .push(document.range(Span::of(name)));
        }
        true
    });
    calls.into_values().collect()
}
