//! What a script's layout says without knowing what its names mean: what folds, what a selection
//! grows to, and the outline as a tree.

use lsp_types::{
    DocumentSymbol, FoldingRange, FoldingRangeKind, Position, SelectionRange, SymbolKind,
};
use tree_sitter::Node;

use crate::declarations::{self, Kind, Symbol};
use crate::document::{Document, Span};
use crate::functions;
use crate::syntax;

/// Each part of a script that can be folded, with its last line left showing if that is only what
/// closes it.
pub fn folds(document: &Document) -> Vec<FoldingRange> {
    let mut folds: Vec<(usize, usize, Option<FoldingRangeKind>)> = Vec::new();
    let mut comments: Option<(usize, usize)> = None;
    let mut regions = Vec::new();
    syntax::walk(document.root(), |node, _| {
        let (start, end) = (node.start_position().row, node.end_position().row);
        match node.kind() {
            "comment" => {
                let text = document.source(node).trim_start_matches('#').trim_start();
                if text.starts_with("region") {
                    regions.push(start);
                } else if text.starts_with("endregion")
                    && let Some(from) = regions.pop()
                {
                    folds.push((from, start, Some(FoldingRangeKind::Region)));
                }
                let alone = document
                    .line(start)
                    .is_some_and(|line| line.trim_start().starts_with('#'));
                comments = match comments {
                    Some((from, to)) if alone && to + 1 == start => Some((from, start)),
                    earlier => {
                        folds.extend(comment(earlier));
                        alone.then_some((start, start))
                    }
                };
            }
            // Up to the next branch, so that each folds by itself.
            "if_statement" => {
                let next = syntax::named_children(node)
                    .into_iter()
                    .find(|child| matches!(child.kind(), "elif_clause" | "else_clause"));
                let end = next.map_or(end, |next| next.start_position().row);
                folds.push((start, end.saturating_sub(1), None));
            }
            "elif_clause" | "else_clause" | "case_item" => {
                // These end where what follows starts, or on their own last line.
                let end = if node.end_position().column == 0 {
                    end.saturating_sub(1)
                } else {
                    end
                };
                folds.push((start, end, None));
            }
            "compound_statement"
            | "do_group"
            | "case_statement"
            | "subshell"
            | "array"
            | "command_substitution"
            | "string"
            | "raw_string"
            | "heredoc_redirect" => {
                folds.push((start, end.saturating_sub(1), None));
            }
            _ => {}
        }
        true
    });
    folds.extend(comment(comments));
    folds.retain(|(start, end, _)| end > start);
    // An editor shows one fold for a line; the outermost is the first here.
    folds.sort_by_key(|(start, end, _)| (*start, std::cmp::Reverse(*end)));
    folds.dedup_by_key(|(start, ..)| *start);
    let line = |row: usize| u32::try_from(row).unwrap_or(u32::MAX);
    folds
        .into_iter()
        .map(|(start, end, kind)| FoldingRange {
            start_line: line(start),
            end_line: line(end),
            kind,
            ..FoldingRange::default()
        })
        .collect()
}

fn comment(rows: Option<(usize, usize)>) -> Option<(usize, usize, Option<FoldingRangeKind>)> {
    rows.map(|(start, end)| (start, end, Some(FoldingRangeKind::Comment)))
}

/// The pieces of syntax around a position, from the smallest out.
pub fn selection(document: &Document, position: Position) -> SelectionRange {
    let point = document.point(position);
    let mut ranges = Vec::new();
    for node in std::iter::successors(document.node_at(point), Node::parent) {
        let range = document.range(Span::of(node));
        if ranges.last() != Some(&range) {
            ranges.push(range);
        }
    }
    let outwards = ranges.into_iter().rev().fold(None, |parent, range| {
        Some(SelectionRange {
            range,
            parent: parent.map(Box::new),
        })
    });
    outwards.unwrap_or(SelectionRange {
        range: lsp_types::Range::new(position, position),
        parent: None,
    })
}

/// The outline, with what a function declares inside it.
pub fn tree(document: &Document) -> Vec<DocumentSymbol> {
    let mut symbols = declarations::outline(document).into_iter().peekable();
    let mut tree = Vec::new();
    while let Some(symbol) = symbols.next() {
        tree.push(branch(document, symbol, &mut symbols));
    }
    tree
}

fn branch(
    document: &Document,
    symbol: Symbol,
    symbols: &mut std::iter::Peekable<impl Iterator<Item = Symbol>>,
) -> DocumentSymbol {
    let mut children = Vec::new();
    while let Some(inner) = symbols.next_if(|next| next.span.end <= symbol.span.end) {
        children.push(branch(document, inner, symbols));
    }
    let node = document
        .root()
        .descendant_for_point_range(symbol.span.start, symbol.span.end);
    let name = node
        .and_then(|node| node.child_by_field_name("name"))
        .map_or(symbol.span, Span::of);
    let detail = node
        .filter(|node| node.kind() == "function_definition")
        .map(|node| functions::signature("", &functions::parameters(node, document)).0)
        .map(|detail| detail.trim().to_owned())
        .filter(|detail| !detail.is_empty());
    #[expect(deprecated, reason = "the type has no other constructor")]
    DocumentSymbol {
        name: symbol.name,
        detail,
        kind: match symbol.kind {
            Kind::Function => SymbolKind::FUNCTION,
            Kind::Variable => SymbolKind::VARIABLE,
        },
        tags: None,
        deprecated: None,
        range: document.range(symbol.span),
        selection_range: document.range(name),
        children: (!children.is_empty()).then_some(children),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folded(text: &str) -> Vec<(u32, u32)> {
        folds(&Document::new(text.into()))
            .iter()
            .map(|fold| (fold.start_line, fold.end_line))
            .collect()
    }

    #[test]
    fn each_branch_folds_by_itself() {
        assert_eq!(
            folded("if a; then\n  b\nelif c; then\n  d\nelse\n  e\nfi\n"),
            [(0, 1), (2, 3), (4, 5)]
        );
    }

    #[test]
    fn functions_loops_comments_and_heredocs_fold() {
        assert_eq!(
            folded("# a\n# b\nf() {\n  for i in 1; do\n    x\n  done\n}\ncat <<E\nhi\nE\n"),
            [(0, 1), (2, 5), (3, 4), (7, 8)]
        );
    }

    #[test]
    fn a_selection_grows_from_the_word_to_the_script() {
        let document = Document::new("f() {\n  echo \"a $b\"\n}\n".into());
        let mut at = Some(Box::new(selection(&document, Position::new(1, 11))));
        let mut texts = Vec::new();
        while let Some(range) = at {
            let span = Span {
                start: document.point(range.range.start),
                end: document.point(range.range.end),
            };
            texts.push(span.end.column.abs_diff(span.start.column));
            at = range.parent;
        }
        assert!(texts.len() >= 5, "{texts:?}");
        assert_eq!(texts[0], 1);
    }

    #[test]
    fn the_outline_nests() {
        let document = Document::new("a=1\nf() {\n  local x=$1\n}\nb=2\n".into());
        let tree = tree(&document);
        let names: Vec<_> = tree.iter().map(|symbol| symbol.name.as_str()).collect();
        assert_eq!(names, ["a", "f", "b"]);
        assert_eq!(tree[1].detail.as_deref(), Some("x"));
        assert_eq!(tree[1].children.as_ref().unwrap()[0].name, "x");
    }
}
