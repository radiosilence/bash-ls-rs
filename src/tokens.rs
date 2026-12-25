//! Colours that need more than the grammar: which commands are functions, which are builtins, and
//! where a variable is set.

use std::collections::HashMap;

use lsp_types::{SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokensLegend};
use tree_sitter::Point;

use crate::document::{Document, Span};
use crate::functions::{self, Functions};
use crate::syntax;
use crate::words::{self, Programs};

const FUNCTION: u32 = 0;
const VARIABLE: u32 = 1;
const PARAMETER: u32 = 2;

const DECLARATION: u32 = 1;
const READONLY: u32 = 2;
const DEFAULT_LIBRARY: u32 = 4;

pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::FUNCTION,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PARAMETER,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
            SemanticTokenModifier::DEFAULT_LIBRARY,
        ],
    }
}

/// The tokens between two points. A command that is not known to run anything gets none, so that
/// a mistyped one stands out.
pub fn tokens(
    document: &Document,
    functions: &Functions,
    programs: &Programs,
    within: Option<Span>,
) -> Vec<SemanticToken> {
    let mut found: Vec<(Span, u32, u32)> = Vec::new();
    // The names being declared, by the id of the node, with what else is known of them.
    let mut declared: HashMap<usize, u32> = HashMap::new();
    let outside = |start: Point, end: Point| {
        within.is_some_and(|within| end < within.start || start > within.end)
    };
    syntax::walk(document.root(), |node, _| {
        if outside(node.start_position(), node.end_position()) {
            return false;
        }
        if document.input(node).is_some() {
            found.push((document.name_span(node), VARIABLE, DECLARATION));
            return false;
        }
        match node.kind() {
            "function_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    found.push((Span::of(name), FUNCTION, DECLARATION));
                }
            }
            "command" => {
                if let Some(name) = functions::command_name(node) {
                    let word = document.source(name);
                    if functions.has(word) {
                        found.push((Span::of(name), FUNCTION, 0));
                    } else if words::BUILTINS.contains(&word) {
                        found.push((Span::of(name), FUNCTION, DEFAULT_LIBRARY));
                    } else if programs.runs(word) {
                        found.push((Span::of(name), FUNCTION, 0));
                    }
                }
            }
            "declaration_command" => {
                let children = syntax::children(node);
                let readonly = children.iter().enumerate().any(|(at, child)| {
                    let text = document.source(*child);
                    (at == 0 && text == "readonly") || (text.starts_with('-') && text.contains('r'))
                });
                let modifiers = DECLARATION | if readonly { READONLY } else { 0 };
                for child in children {
                    let name = child.child_by_field_name("name").unwrap_or(child);
                    declared.insert(name.id(), modifiers);
                }
            }
            "variable_assignment" => {
                if let Some(name) = node.child_by_field_name("name") {
                    declared.entry(name.id()).or_insert(DECLARATION);
                }
            }
            "for_statement" => {
                if let Some(name) = node.child_by_field_name("variable") {
                    declared.insert(name.id(), DECLARATION);
                }
            }
            "variable_name" => {
                let is_number = document
                    .source(node)
                    .chars()
                    .all(|character| character.is_ascii_digit());
                let modifiers = declared.get(&node.id()).copied().unwrap_or_default();
                let kind = if is_number { PARAMETER } else { VARIABLE };
                found.push((Span::of(node), kind, modifiers));
            }
            "special_variable_name" => {
                found.push((Span::of(node), VARIABLE, DEFAULT_LIBRARY));
            }
            _ => {}
        }
        true
    });
    found.retain(|(span, ..)| {
        span.start.row == span.end.row && span.start < span.end && !outside(span.start, span.end)
    });
    found.sort_by_key(|(span, ..)| span.start);
    encode(document, &found)
}

fn encode(document: &Document, found: &[(Span, u32, u32)]) -> Vec<SemanticToken> {
    let mut tokens = Vec::new();
    let (mut line, mut character) = (0, 0);
    for (span, token_type, modifiers) in found {
        let range = document.range(*span);
        let delta_line = range.start.line - line;
        if delta_line > 0 {
            character = 0;
        }
        tokens.push(SemanticToken {
            delta_line,
            delta_start: range.start.character - character,
            length: range.end.character - range.start.character,
            token_type: *token_type,
            token_modifiers_bitset: *modifiers,
        });
        (line, character) = (range.start.line, range.start.character);
    }
    tokens
}
