//! One script: its text, its tree, and what the tree declares.
//!
//! Everything inside works in tree-sitter's points, whose columns are bytes. The protocol counts
//! UTF-16 code units, so a position is converted as it enters a document and as it leaves.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use lsp_types::{Position, Range, TextDocumentContentChangeEvent};
use tree_sitter::{InputEdit, Node, Point, Tree};

use crate::declarations::{self, Symbol};
use crate::functions;
use crate::inputs::{self, Input};
use crate::syntax;

/// A range in a document's own coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: Point,
    pub end: Point,
}

impl Span {
    pub fn of(node: Node) -> Self {
        Self {
            start: node.start_position(),
            end: node.end_position(),
        }
    }

    /// Whether `point` is inside or at either edge, as an editor's cursor counts.
    pub fn touches(self, point: Point) -> bool {
        self.start <= point && point <= self.end
    }
}

pub struct Document {
    text: String,
    /// The byte each line starts at.
    lines: Vec<usize>,
    tree: Tree,
    /// The names `read` and `mapfile` set, by the id of the argument node that names them.
    inputs: HashMap<usize, Input>,
    /// What a script that sources this one gets: the last declaration of each name.
    exports: Vec<Symbol>,
    outline: OnceCell<Vec<Symbol>>,
    commands: OnceCell<HashSet<String>>,
    sourcing: OnceCell<usize>,
}

impl Document {
    pub fn new(text: String) -> Self {
        Self::parsed(text, None)
    }

    fn parsed(text: String, old: Option<&Tree>) -> Self {
        let tree = syntax::parse(&text, old);
        let mut document = Self {
            lines: line_starts(&text),
            text,
            tree,
            inputs: HashMap::new(),
            exports: Vec::new(),
            outline: OnceCell::new(),
            commands: OnceCell::new(),
            sourcing: OnceCell::new(),
        };
        document.inputs = inputs::collect(&document);
        document.exports = declarations::exports(&document);
        document
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }

    pub fn exports(&self) -> &[Symbol] {
        &self.exports
    }

    /// Everything it declares, as `declarations::outline` finds it.
    pub fn outline(&self) -> &[Symbol] {
        self.outline.get_or_init(|| declarations::outline(self))
    }

    /// The name of every command it runs.
    pub fn commands(&self) -> &HashSet<String> {
        self.commands.get_or_init(|| {
            let mut names = HashSet::new();
            let mut sourcing = 0;
            syntax::walk(self.root(), |node, _| {
                if node.kind() == "command"
                    && let Some(name) = functions::command_name(node)
                {
                    let name = self.source(name);
                    sourcing += usize::from(matches!(name, "source" | "."));
                    if !names.contains(name) {
                        names.insert(name.to_owned());
                    }
                }
                true
            });
            let _ = self.sourcing.set(sourcing);
            names
        })
    }

    /// How many times it sources something.
    pub fn sourcing(&self) -> usize {
        self.commands();
        self.sourcing.get().copied().unwrap_or_default()
    }

    pub fn source(&self, node: Node) -> &str {
        syntax::text(node, &self.text)
    }

    /// The variable that `node`, an argument of `read` or `mapfile`, sets.
    pub fn input(&self, node: Node) -> Option<&Input> {
        self.inputs.get(&node.id())
    }

    /// The part of `node` that is the name: all of it, except for a quoted argument of `read`.
    pub fn name_span(&self, node: Node) -> Span {
        self.input(node)
            .map_or_else(|| Span::of(node), |input| input.span)
    }

    pub fn node_at(&self, point: Point) -> Option<Node<'_>> {
        self.root().descendant_for_point_range(point, point)
    }

    /// A line without its terminator.
    pub fn line(&self, row: usize) -> Option<&str> {
        let start = *self.lines.get(row)?;
        let end = self.lines.get(row + 1).copied().unwrap_or(self.text.len());
        Some(self.text[start..end].trim_end_matches(['\n', '\r']))
    }

    pub fn point(&self, position: Position) -> Point {
        let row = position.line as usize;
        let Some(line) = self.line(row) else {
            let row = self.lines.len() - 1;
            return Point {
                row,
                column: self.text.len() - self.lines[row],
            };
        };
        let mut units = position.character as usize;
        let column = line
            .char_indices()
            .find(|(_, character)| {
                let past = units == 0 || units < character.len_utf16();
                units = units.saturating_sub(character.len_utf16());
                past
            })
            .map_or(line.len(), |(column, _)| column);
        Point { row, column }
    }

    pub fn position(&self, point: Point) -> Position {
        let line = self
            .lines
            .get(point.row)
            .map_or("", |start| &self.text[*start..]);
        let line = line.get(..point.column).unwrap_or(line);
        Position::new(cast(point.row), cast(line.encode_utf16().count()))
    }

    pub fn range(&self, span: Span) -> Range {
        Range::new(self.position(span.start), self.position(span.end))
    }

    pub fn end(&self) -> Point {
        let row = self.lines.len() - 1;
        Point {
            row,
            column: self.text.len() - self.lines[row],
        }
    }

    /// The byte a point is at.
    pub fn offset(&self, point: Point) -> usize {
        let line = self.lines.get(point.row).copied();
        line.map_or(self.text.len(), |line| line + point.column)
            .min(self.text.len())
    }

    pub fn point_at(&self, offset: usize) -> Point {
        let row = self.lines.partition_point(|line| *line <= offset) - 1;
        Point {
            row,
            column: offset - self.lines[row],
        }
    }

    /// The document after an editor's changes, which apply one after the other.
    pub fn edited(&self, changes: Vec<TextDocumentContentChangeEvent>) -> Self {
        let mut text = Text {
            text: self.text.clone(),
            lines: self.lines.clone(),
        };
        let mut tree = Some(self.tree.clone());
        for change in changes {
            match change.range {
                Some(range) => {
                    let edit = text.replace(range, &change.text);
                    if let Some(tree) = &mut tree {
                        tree.edit(&edit);
                    }
                }
                None => {
                    tree = None;
                    text = Text {
                        lines: line_starts(&change.text),
                        text: change.text,
                    }
                }
            }
        }
        Self::parsed(text.text, tree.as_ref())
    }
}

/// The text between two changes of one notification, when there is no tree for it.
struct Text {
    text: String,
    lines: Vec<usize>,
}

impl Text {
    fn replace(&mut self, range: Range, with: &str) -> InputEdit {
        let start = self.offset(range.start);
        let end = self.offset(range.end).max(start);
        let (start_position, old_end_position) = (self.point(start), self.point(end));
        self.text.replace_range(start..end, with);
        self.lines = line_starts(&self.text);
        let new_end = start + with.len();
        InputEdit {
            start_byte: start,
            old_end_byte: end,
            new_end_byte: new_end,
            start_position,
            old_end_position,
            new_end_position: self.point(new_end),
        }
    }

    fn point(&self, offset: usize) -> Point {
        let row = self.lines.partition_point(|line| *line <= offset) - 1;
        Point {
            row,
            column: offset - self.lines[row],
        }
    }

    fn offset(&self, position: Position) -> usize {
        let Some(&start) = self.lines.get(position.line as usize) else {
            return self.text.len();
        };
        let mut units = position.character as usize;
        for (offset, character) in self.text[start..].char_indices() {
            if units == 0 || character == '\n' {
                return start + offset;
            }
            units = units.saturating_sub(character.len_utf16());
        }
        self.text.len()
    }
}

fn line_starts(text: &str) -> Vec<usize> {
    std::iter::once(0)
        .chain(text.match_indices('\n').map(|(at, _)| at + 1))
        .collect()
}

/// The protocol's integers are 32 bits; no script has four billion lines or columns.
fn cast(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_count_utf16_and_points_count_bytes() {
        let document = Document::new("a\né😀$x\n".into());
        let position = Position::new(1, 3);
        let point = document.point(position);
        assert_eq!(point, Point { row: 1, column: 6 });
        assert_eq!(document.position(point), position);
    }

    #[test]
    fn a_position_past_the_end_of_a_line_is_its_end() {
        let document = Document::new("ab\ncd".into());
        assert_eq!(
            document.point(Position::new(0, 9)),
            Point { row: 0, column: 2 }
        );
        assert_eq!(
            document.point(Position::new(7, 0)),
            Point { row: 1, column: 2 }
        );
    }

    #[test]
    fn edits_apply_in_order() {
        let change = |range, text: &str| TextDocumentContentChangeEvent {
            range,
            range_length: None,
            text: text.into(),
        };
        let at = |l1, c1, l2, c2| Some(Range::new(Position::new(l1, c1), Position::new(l2, c2)));
        let document = Document::new("echo é\necho b\n".into());
        let edited = document.edited(vec![
            change(at(0, 5, 0, 6), "one\ntwo"),
            change(at(1, 0, 2, 4), "x"),
        ]);
        assert_eq!(edited.text(), "echo one\nx b\n");
    }

    /// Deletes, types and pastes in a real script, one edit upon another, and compares each tree
    /// with that of the same text read afresh.
    #[test]
    fn an_edited_script_has_the_tree_it_would_have_if_read_afresh() {
        let pieces = [
            "n",
            " ",
            "\n",
            "\"",
            "'",
            "$(",
            ")",
            "{",
            "}",
            "if x; then\n",
            "fi\n",
            "é😀",
            "<<EOF\na $b\nEOF\n",
            "EOF",
            "#",
            "f() { :; }\n",
            "case $a in\n",
            ";;",
            "`",
            "\\",
            "((",
        ];
        let script = include_str!("../tests/fixtures/install.sh");
        let mut seed = 7_u64;
        let mut random = |below: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap() % below
        };
        let (mut different, mut valid) = (Vec::new(), 0);
        for _ in 0..60 {
            let mut document = Document::new(script.into());
            for _ in 0..5 {
                let mut start = random(document.text().len() + 1);
                let mut end = (start + random(12) * random(2)).min(document.text().len());
                while !document.text().is_char_boundary(start) {
                    start -= 1;
                }
                while !document.text().is_char_boundary(end) {
                    end += 1;
                }
                let span = Span {
                    start: document.point_at(start),
                    end: document.point_at(end),
                };
                let text = pieces[random(pieces.len())];
                document = document.edited(vec![TextDocumentContentChangeEvent {
                    range: Some(document.range(span)),
                    range_length: None,
                    text: text.into(),
                }]);
                let afresh = Document::new(document.text().into());
                let (edited, afresh) = (document.root(), afresh.root());
                // Where the syntax is broken, what the grammar makes of it is a guess either way.
                if edited.has_error() != afresh.has_error()
                    || !afresh.has_error() && edited.to_sexp() != afresh.to_sexp()
                {
                    different.push(text);
                }
                valid += usize::from(!afresh.has_error());
            }
        }
        assert_eq!(different, Vec::<&str>::new());
        assert!(valid > 50, "only {valid} of the scripts were valid");
    }
}
