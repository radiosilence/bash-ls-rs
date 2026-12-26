//! Every script the server knows, and questions that cross from one to another.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use lsp_types::{Location, Position, Range, Url};
use tree_sitter::Point;

use crate::declarations::{self, Kind, Symbol};
use crate::document::{Document, Span};
use crate::rename::{self, Search, Target};
use crate::sourcing::{self, Source};

/// Why a script is known, which decides what may replace or drop it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Open in the editor, whose text wins over the disk's.
    Editor,
    /// Read because a known script sources it.
    Sourced,
    /// Found by looking through the workspace.
    Found,
}

pub struct Script {
    pub document: Document,
    pub sources: Vec<Source>,
    pub origin: Origin,
}

impl Script {
    fn sourced(&self) -> impl Iterator<Item = &Url> {
        self.sources
            .iter()
            .filter_map(|source| source.target.as_ref().ok())
    }
}

pub struct Workspace {
    root: Option<PathBuf>,
    /// Whether every script sees every other's declarations, sourced or not.
    pub share_symbols: bool,
    scripts: IndexMap<Url, Script>,
}

impl Workspace {
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            share_symbols: false,
            scripts: IndexMap::new(),
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// A script with the workspace's own copy of its address.
    pub fn entry(&self, uri: &Url) -> Option<(&Url, &Script)> {
        self.scripts.get_key_value(uri)
    }

    pub fn scripts(&self) -> impl Iterator<Item = (&Url, &Script)> {
        self.scripts.iter()
    }

    pub fn get(&self, uri: &Url) -> Option<&Script> {
        self.scripts.get(uri)
    }

    pub fn document(&self, uri: &Url) -> Option<&Document> {
        self.scripts.get(uri).map(|script| &script.document)
    }

    pub fn insert(&mut self, uri: Url, document: Document, origin: Origin) {
        let sources = sourcing::find(&document, &uri, self.root.as_deref());
        self.scripts.insert(
            uri,
            Script {
                document,
                sources,
                origin,
            },
        );
    }

    /// Adds a script found on disk, unless something better placed to know it already has.
    pub fn insert_found(&mut self, uri: Url, document: Document) {
        if self
            .get(&uri)
            .is_none_or(|script| script.origin == Origin::Found)
        {
            self.insert(uri, document, Origin::Found);
        }
    }

    /// Reads a script again after something else changed its file. One open in the editor stays as
    /// it is there.
    pub fn refresh(&mut self, uri: &Url) {
        let Some(origin) = self.get(uri).map(|script| script.origin) else {
            return;
        };
        if origin == Origin::Editor {
            return;
        }
        match read(uri) {
            Some(document) => {
                self.insert(uri.clone(), document, origin);
                self.load_sources(uri);
            }
            None => {
                self.scripts.shift_remove(uri);
            }
        }
    }

    /// Looks again for what each script sources, after files came or went. Returns the scripts for
    /// which that changed.
    pub fn resolve(&mut self) -> Vec<Url> {
        let mut changed = Vec::new();
        for (uri, script) in &mut self.scripts {
            let sources = sourcing::find(&script.document, uri, self.root.as_deref());
            let same = sources
                .iter()
                .map(|source| &source.target)
                .eq(script.sources.iter().map(|source| &source.target));
            if !same {
                script.sources = sources;
                changed.push(uri.clone());
            }
        }
        for uri in &changed {
            self.load_sources(uri);
        }
        changed
    }

    /// Goes back to the file on disk once the editor closes it.
    pub fn close(&mut self, uri: &Url) {
        match read(uri) {
            Some(document) => self.insert(uri.clone(), document, Origin::Sourced),
            None => {
                self.scripts.shift_remove(uri);
            }
        }
    }

    /// Drops the scripts an earlier look through the workspace found and the latest did not.
    pub fn keep_found(&mut self, found: &HashSet<Url>) {
        let mut keep = found.clone();
        for (uri, script) in &self.scripts {
            if script.origin != Origin::Found {
                keep.extend(self.reachable(uri));
            }
        }
        self.scripts
            .retain(|uri, script| script.origin != Origin::Found || keep.contains(uri));
    }

    /// Reads whatever `uri` sources, directly or not, that is not known yet.
    pub fn load_sources(&mut self, uri: &Url) {
        let mut unreadable = HashSet::new();
        loop {
            let missing: Vec<Url> = self
                .reachable(uri)
                .into_iter()
                .filter(|uri| !self.scripts.contains_key(uri) && !unreadable.contains(uri))
                .collect();
            if missing.is_empty() {
                return;
            }
            for uri in missing {
                match read(&uri) {
                    Some(document) => self.insert(uri, document, Origin::Sourced),
                    None => {
                        tracing::warn!("cannot read {uri}, which a script sources");
                        unreadable.insert(uri);
                    }
                }
            }
        }
    }

    /// What `uri` sources, directly or not, in the order it is reached.
    fn reachable(&self, uri: &Url) -> Vec<Url> {
        fn follow(workspace: &Workspace, uri: &Url, seen: &mut indexmap::IndexSet<Url>) {
            for sourced in workspace
                .scripts
                .get(uri)
                .into_iter()
                .flat_map(Script::sourced)
            {
                if seen.insert(sourced.clone()) {
                    follow(workspace, sourced, seen);
                }
            }
        }
        let mut seen = indexmap::IndexSet::new();
        follow(self, uri, &mut seen);
        seen.into_iter().collect()
    }

    /// The scripts whose declarations `uri` sees, itself first.
    pub fn visible_from(&self, uri: &Url) -> Vec<Url> {
        let mut uris: indexmap::IndexSet<Url> = [uri.clone()].into();
        uris.extend(self.reachable(uri));
        if self.share_symbols {
            uris.extend(self.scripts.keys().cloned());
        }
        uris.into_iter().collect()
    }

    /// Every declaration visible at `position`, those of other scripts included.
    pub fn declarations(&self, uri: &Url, position: Position) -> Vec<(Url, Symbol)> {
        let mut found = Vec::new();
        for script in self.visible_from(uri) {
            let Some(document) = self.document(&script) else {
                continue;
            };
            let symbols = if script == *uri {
                declarations::visible(document, document.point(position))
            } else {
                document.exports().to_vec()
            };
            found.extend(symbols.into_iter().map(|symbol| (script.clone(), symbol)));
        }
        found
    }

    /// What `word`, at `position`, was declared as.
    pub fn declarations_of(&self, uri: &Url, position: Position, word: &str) -> Vec<(Url, Symbol)> {
        let mut declarations = self.declarations(uri, position);
        declarations.retain(|(_, symbol)| symbol.name == word);
        declarations
    }

    /// Where to go from `position`: the file a source command names, or a declaration.
    pub fn definition(&self, uri: &Url, position: Position) -> Vec<Location> {
        let Some(script) = self.get(uri) else {
            return Vec::new();
        };
        let point = script.document.point(position);
        let Some(word) = word_at(&script.document, point) else {
            return Vec::new();
        };
        let sourced = script
            .sources
            .iter()
            .find(|source| source.span.touches(point));
        if let Some(Ok(target)) = sourced.map(|source| &source.target) {
            return vec![Location::new(target.clone(), Range::default())];
        }
        self.declarations_of(uri, position, &word)
            .into_iter()
            .filter_map(|(uri, symbol)| self.location(&uri, symbol.span))
            .collect()
    }

    pub fn location(&self, uri: &Url, span: Span) -> Option<Location> {
        Some(Location::new(uri.clone(), self.document(uri)?.range(span)))
    }

    /// Every use of `word` in every known script.
    pub fn mentions(&self, word: &str) -> Vec<Location> {
        self.scripts
            .iter()
            .flat_map(|(uri, script)| {
                rename::mentions(&script.document, word)
                    .into_iter()
                    .map(|span| Location::new(uri.clone(), script.document.range(span)))
            })
            .collect()
    }

    /// Declarations whose name has the letters of `query` in order.
    pub fn search(&self, query: &str) -> Vec<(Url, Symbol)> {
        self.scripts
            .iter()
            .flat_map(|(uri, script)| {
                script
                    .document
                    .exports()
                    .iter()
                    .map(move |symbol| (uri, symbol))
            })
            .filter(|(_, symbol)| {
                let mut letters = symbol.name.chars();
                query
                    .chars()
                    .all(|wanted| letters.any(|letter| letter == wanted))
            })
            .map(|(uri, symbol)| (uri.clone(), symbol.clone()))
            .collect()
    }

    /// Every place to edit to rename the target at `position`, by script. A name that nothing
    /// declares is only that script's.
    pub fn uses(&self, uri: &Url, position: Position, target: &Target) -> Vec<(Url, Vec<Range>)> {
        self.declared_uses(uri, position, target, false)
            .or_else(|| {
                let document = self.document(uri)?;
                let spans = rename::uses(document, &target.name, target.kind, None, None);
                let ranges = spans.into_iter().map(|span| document.range(span)).collect();
                Some(vec![(uri.clone(), ranges)])
            })
            .unwrap_or_default()
    }

    /// Every use of what the name at `position` means there: of its declaration, if it has one, or
    /// else of the name in any script.
    pub fn references(&self, uri: &Url, position: Position) -> Vec<Location> {
        let Some(document) = self.document(uri) else {
            return Vec::new();
        };
        let point = document.point(position);
        let declared = rename::target(document, point)
            .and_then(|target| self.declared_uses(uri, position, &target, true));
        match declared {
            Some(uses) => uses
                .into_iter()
                .flat_map(|(uri, ranges)| {
                    ranges
                        .into_iter()
                        .map(move |range| Location::new(uri.clone(), range))
                })
                .collect(),
            None => word_at(document, point)
                .map(|word| self.mentions(&word))
                .unwrap_or_default(),
        }
    }

    /// The uses of the declaration the target at `position` has; none if nothing declares it.
    /// With `above`, a global's include those written above it, which a function can hold and run
    /// later. Renaming leaves them, as bash-language-server does.
    fn declared_uses(
        &self,
        uri: &Url,
        position: Position,
        target: &Target,
        above: bool,
    ) -> Option<Vec<(Url, Vec<Range>)>> {
        let document = self.document(uri)?;
        let point = document.point(position);
        let in_script = |uri: &Url, start: Option<Point>, scope| {
            let document = self.document(uri)?;
            let spans = rename::uses(document, &target.name, target.kind, start, scope);
            Some((
                uri.clone(),
                spans.into_iter().map(|span| document.range(span)).collect(),
            ))
        };
        let search = Search {
            name: &target.name,
            kind: target.kind,
            from: Some(point),
        };
        if let Some((declaration, scope)) = rename::local_declaration(document, &search, point) {
            let start = document.name_span(declaration).start;
            return Some(
                in_script(uri, Some(start), Some(scope))
                    .into_iter()
                    .collect(),
            );
        }

        // A sourced script runs before what follows it, so the declaration furthest up the chain
        // of sources is the original.
        let find = |below: bool| {
            self.declaration_order(uri).into_iter().find_map(|script| {
                let document = self.document(&script)?;
                let search = Search {
                    from: (script == *uri && !below).then_some(point),
                    ..search
                };
                let declaration = rename::global_declaration(document, &search)?;
                Some((script, document.name_span(declaration).start))
            })
        };
        let found = find(false).or_else(|| above.then(|| find(true)).flatten());
        if !above {
            // From a use above the declaration, only if renaming the declaration reaches it.
            let (declaring, start) = found.or_else(|| find(true))?;
            let later = self.used_later(&declaring, start, target);
            let at = |(script, ranges): &(Url, Vec<Range>)| {
                script == uri && ranges.contains(&document.range(target.span))
            };
            if find(false).is_none() && !later.iter().any(at) {
                return None;
            }
            let own = in_script(&declaring, Some(start), None);
            let linked = self.linked_to(&declaring);
            let linked = linked.iter().filter_map(|uri| in_script(uri, None, None));
            let mut uses: indexmap::IndexMap<Url, Vec<Range>> =
                own.into_iter().chain(linked).collect();
            for (script, ranges) in later {
                uses.entry(script).or_default().extend(ranges);
            }
            return Some(uses.into_iter().collect());
        }
        let (declaring, _) = found?;
        // What the declaring script sources sees the name too, unless it has its own.
        let sourced = self.reachable(&declaring).into_iter().filter(|uri| {
            let search = Search {
                from: None,
                ..search
            };
            *uri != declaring
                && self
                    .document(uri)
                    .is_some_and(|document| rename::global_declaration(document, &search).is_none())
        });
        let others: indexmap::IndexSet<Url> = self
            .linked_to(&declaring)
            .into_iter()
            .chain(sourced)
            .collect();
        Some(
            std::iter::once(in_script(&declaring, None, None))
                .chain(others.iter().map(|uri| in_script(uri, None, None)))
                .flatten()
                .collect(),
        )
    }

    /// The uses of a global that bash-language-server does not rename with it, where they can only
    /// mean that one: those in functions above its declaration that nothing above it calls, and
    /// those in scripts sourced by the one that declares it.
    fn used_later(&self, declaring: &Url, start: Point, target: &Target) -> Vec<(Url, Vec<Range>)> {
        let Some((script, document)) = self.get(declaring).zip(self.document(declaring)) else {
            return Vec::new();
        };
        let reached = |sources: &mut dyn Iterator<Item = &Source>| -> HashSet<Url> {
            sources
                .filter_map(|source| source.target.as_ref().ok())
                .flat_map(|target| std::iter::once(target.clone()).chain(self.reachable(target)))
                .collect()
        };
        let (above, below): (Vec<_>, Vec<_>) = script
            .sources
            .iter()
            .partition(|source| source.span.start < start);
        let above = reached(&mut above.into_iter());
        let below = reached(&mut below.into_iter());
        let mut before: Vec<_> = above
            .iter()
            .filter_map(|uri| Some((self.document(uri)?, None)))
            .collect();
        before.push((document, Some(start)));
        let early = rename::called_above(&before);

        let declares = |uri: &Url| {
            let search = Search {
                name: &target.name,
                kind: target.kind,
                from: None,
            };
            self.document(uri)
                .is_some_and(|document| rename::global_declaration(document, &search).is_some())
        };
        let linked = self.linked_to(declaring);
        // A script that others source too, one of which declares the name, uses theirs as well.
        let shared = |uri: &Url| {
            self.linked_to(uri)
                .iter()
                .any(|other| other != declaring && !linked.contains(other) && declares(other))
        };
        let sourced = above.union(&below).filter(|uri| {
            *uri != declaring && !linked.contains(uri) && !declares(uri) && !shared(uri)
        });
        std::iter::once(declaring)
            .chain(sourced)
            .filter_map(|uri| {
                let document = self.document(uri)?;
                let own = uri == declaring;
                let ranges: Vec<Range> =
                    rename::uses(document, &target.name, target.kind, None, None)
                        .into_iter()
                        .filter(|span| {
                            let later = rename::function_around(document, span.start).is_some_and(
                                |function| {
                                    !early.contains(function.name)
                                        && !(own
                                            && function.span.start <= start
                                            && start <= function.span.end)
                                },
                            );
                            if own {
                                span.start < start && later
                            } else {
                                later || !above.contains(uri)
                            }
                        })
                        .map(|span| document.range(span))
                        .collect();
                (!ranges.is_empty()).then(|| (uri.clone(), ranges))
            })
            .collect()
    }

    /// The scripts whose declarations `uri` sees, those sourced deepest first and itself last.
    fn declaration_order(&self, uri: &Url) -> Vec<Url> {
        let mut order: indexmap::IndexSet<Url> = self.reachable(uri).into_iter().collect();
        let mut at = 0;
        while let Some(script) = order.get_index(at).cloned() {
            for deeper in self.reachable(&script) {
                // One already passed over is part of a cycle, whose order says nothing.
                if order.get_index_of(&deeper).is_some_and(|later| later > at) {
                    order.shift_remove(&deeper);
                    order.insert(deeper);
                }
            }
            at += 1;
        }
        order.shift_remove(uri);
        let mut order: indexmap::IndexSet<Url> = order.into_iter().rev().collect();
        order.insert(uri.clone());
        if self.share_symbols {
            order.extend(self.scripts.keys().cloned());
        }
        order.into_iter().collect()
    }

    /// The scripts that can run in one process with `uri`, itself first.
    pub fn related(&self, uri: &Url) -> Vec<Url> {
        let mut related: indexmap::IndexSet<Url> = self.visible_from(uri).into_iter().collect();
        for script in self.linked_to(uri) {
            related.extend(self.visible_from(&script));
        }
        related.into_iter().collect()
    }

    /// The other scripts that see what `uri` declares.
    fn linked_to(&self, uri: &Url) -> Vec<Url> {
        self.scripts
            .keys()
            .filter(|other| {
                *other != uri && (self.share_symbols || self.reachable(other).contains(uri))
            })
            .cloned()
            .collect()
    }
}

/// The word at `point`: a name `read` sets, or the text of the smallest piece of syntax there.
pub fn word_at(document: &Document, point: Point) -> Option<String> {
    let node = document.node_at(point)?;
    if let Some(input) = rename::input_at(document, node, point) {
        return Some(input.name.clone());
    }
    let word = document.source(node).trim();
    (node.child_count() == 0 && !word.is_empty()).then(|| word.to_owned())
}

/// The name of the command around `point`.
pub fn command_at(document: &Document, point: Point) -> Option<String> {
    let node = document.node_at(point)?;
    let command = std::iter::successors(Some(node), tree_sitter::Node::parent)
        .find(|node| node.kind() == "command")?;
    let name = command
        .named_child(0)
        .filter(|name| name.kind() == "command_name")?;
    Some(document.source(name).trim().to_owned())
}

pub fn is_variable(document: &Document, point: Point) -> bool {
    rename::target(document, point).is_some_and(|target| target.kind == Kind::Variable)
}

fn read(uri: &Url) -> Option<Document> {
    let text = std::fs::read(uri.to_file_path().ok()?).ok()?;
    Some(Document::new(String::from_utf8_lossy(&text).into_owned()))
}

/// The comment lines directly above `row`, without their `#`s.
pub fn comment_above(document: &Document, row: usize) -> Option<String> {
    let mut lines: Vec<&str> = (0..row)
        .rev()
        .map_while(|row| document.line(row)?.trim_start().strip_prefix('#'))
        .map(|line| {
            line.strip_prefix(char::is_whitespace)
                .unwrap_or(line)
                .trim_end()
        })
        .collect();
    lines.reverse();
    (!lines.is_empty()).then(|| lines.join("\n"))
}
