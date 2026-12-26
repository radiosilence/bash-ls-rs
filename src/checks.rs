//! Problems that take the whole project to see: a call that gives a function too little or too much,
//! and a command that nothing defines. Each says nothing unless it is sure, since a script can
//! build names and arguments as it runs.

use std::collections::{BTreeSet, HashMap, HashSet};

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Diagnostic, DiagnosticSeverity,
    NumberOrString, TextEdit, Url, WorkspaceEdit,
};
use tree_sitter::{Node, Point};

use crate::completion::relative;
use crate::declarations::{Kind, Symbol};
use crate::document::{Document, Span};
use crate::functions::{self, Function, Functions};
use crate::mise::{self, Tasks};
use crate::shebang;
use crate::shellcheck::{self, Reported};
use crate::syntax;
use crate::words::{self, Programs};
use crate::workspace::{Script, Workspace};

const SOURCE: &str = env!("CARGO_PKG_NAME");

/// Files whose reader defines commands of its own.
const HOSTED: [&str; 3] = [".envrc", "PKGBUILD", "APKBUILD"];

/// The builtins worth offering for a misspelling. The names of the rest are too close to those of
/// programs that a machine may lack.
const MISSPELT: [&str; 11] = [
    "break", "continue", "declare", "echo", "export", "local", "printf", "readonly", "return",
    "source", "unset",
];

type Edits = Vec<(Span, String)>;

struct Problem {
    span: Span,
    code: &'static str,
    severity: DiagnosticSeverity,
    message: String,
    fixes: Vec<(String, Edits)>,
}

/// What is wrong with the calls in a script. `searched` says whether every script is known yet.
pub fn find(
    workspace: &Workspace,
    programs: &Programs,
    uri: &Url,
    is_bash: bool,
    searched: bool,
) -> Vec<Reported> {
    let Some((uri, script)) = workspace.entry(uri) else {
        return Vec::new();
    };
    let document = &script.document;
    let calls = calls(document);
    let functions = Functions::of(workspace, uri);
    let aliases = aliases(workspace, uri);
    let mut problems = Vec::new();
    if searched && is_settled(workspace, uri) {
        problems.extend(arguments(
            workspace, &functions, &aliases, uri, document, &calls,
        ));
        problems.extend(unknown(
            workspace, programs, &functions, &aliases, uri, script, &calls, is_bash,
        ));
    }
    problems.extend(tasks(uri, document, &calls));
    let silenced = Silenced::of(document);
    problems
        .into_iter()
        .filter(|problem| !silenced.covers(document, problem))
        .map(|problem| report(uri, document, problem))
        .collect()
}

/// Every command with a name that is written out.
fn calls(document: &Document) -> Vec<(Node<'_>, Node<'_>)> {
    let mut found = Vec::new();
    syntax::walk(document.root(), |node, _| {
        if node.kind() == "command"
            && let Some(name) = functions::command_name(node)
        {
            found.push((node, name));
        }
        true
    });
    found
}

fn report(uri: &Url, document: &Document, problem: Problem) -> Reported {
    let range = document.range(problem.span);
    let id = format!(
        "{SOURCE}|{}|{}:{}",
        problem.code, range.start.line, range.start.character
    );
    let diagnostic = Diagnostic {
        range,
        severity: Some(problem.severity),
        code: Some(NumberOrString::String(problem.code.into())),
        source: Some(SOURCE.into()),
        message: problem.message,
        data: Some(serde_json::json!({ "id": id })),
        ..Diagnostic::default()
    };
    let mut fixes = problem.fixes;
    if let Some(command) = shellcheck::command_at(document, range.start) {
        let Point { row, .. } = command.start_position();
        let line = document.line(row).unwrap_or_default();
        let at = Point { row, column: 0 };
        fixes.push((
            format!("Ignore {} here", problem.code),
            vec![(
                Span { start: at, end: at },
                format!("{}# {SOURCE} disable={}\n", indent(line), problem.code),
            )],
        ));
    }
    let actions = fixes
        .into_iter()
        .map(|(title, edits)| action(uri, document, title, edits, Some(&diagnostic)))
        .collect();
    Reported {
        id,
        diagnostic,
        actions,
        fix: None,
    }
}

fn action(
    uri: &Url,
    document: &Document,
    title: String,
    edits: Edits,
    diagnostic: Option<&Diagnostic>,
) -> CodeActionOrCommand {
    let edits = edits
        .into_iter()
        .map(|(span, text)| TextEdit::new(document.range(span), text))
        .collect();
    CodeActionOrCommand::CodeAction(CodeAction {
        title,
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: diagnostic.map(|diagnostic| vec![diagnostic.clone()]),
        edit: Some(WorkspaceEdit::new(HashMap::from([(uri.clone(), edits)]))),
        ..CodeAction::default()
    })
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// The checks that `# bash-ls-rs disable=…` turns off: for the whole script above its first command,
/// or else for the line below.
struct Silenced {
    everywhere: HashSet<String>,
}

impl Silenced {
    fn codes(line: &str) -> impl Iterator<Item = &str> {
        line.trim_start()
            .strip_prefix('#')
            .and_then(|line| line.trim_start().strip_prefix(SOURCE))
            .and_then(|line| line.trim_start().strip_prefix("disable="))
            .and_then(|codes| codes.split_whitespace().next())
            .into_iter()
            .flat_map(|codes| codes.split(','))
    }

    fn of(document: &Document) -> Self {
        let first = syntax::named_children(document.root())
            .into_iter()
            .find(|node| node.kind() != "comment");
        let first = first.map_or(document.end().row, |node| node.start_position().row);
        // One that touches the first command is about that command.
        let end = (0..first)
            .rev()
            .find(|row| {
                document
                    .line(*row)
                    .is_none_or(|line| line.trim().is_empty())
            })
            .unwrap_or_default();
        let lines = (0..end).filter_map(|row| document.line(row));
        Self {
            everywhere: lines.flat_map(Self::codes).map(str::to_owned).collect(),
        }
    }

    fn covers(&self, document: &Document, problem: &Problem) -> bool {
        let start = document.position(problem.span.start);
        let row = shellcheck::command_at(document, start)
            .map_or(problem.span.start.row, |command| {
                command.start_position().row
            });
        self.everywhere.contains(problem.code)
            || (0..row)
                .rev()
                .map_while(|row| {
                    document
                        .line(row)
                        .filter(|line| line.trim_start().starts_with('#'))
                })
                .any(|line| Self::codes(line).any(|code| code == problem.code))
    }
}

// Arguments.

/// How many arguments a function can be given.
struct Arity {
    /// The names of those it fails without, by their number.
    needed: Vec<(usize, String)>,
    most: Option<usize>,
}

fn arguments(
    workspace: &Workspace,
    functions: &Functions,
    aliases: &HashSet<String>,
    uri: &Url,
    document: &Document,
    calls: &[(Node, Node)],
) -> Vec<Problem> {
    let defined = definitions(workspace, uri);
    let sourced = workspace.reachable(uri);
    let mut known: HashMap<&str, Option<(Function, Arity)>> = HashMap::new();
    let mut problems = Vec::new();
    for &(command, name) in calls {
        let called = document.source(name);
        let found = known.entry(called).or_insert_with(|| {
            let function = functions
                .only(called)
                .filter(|_| !aliases.contains(called) && defined.get(called) == Some(&1))
                // Defined on some condition, it may be a program that runs.
                .filter(|function| {
                    function
                        .node
                        .parent()
                        .is_some_and(|parent| parent.kind() == "program")
                })
                .filter(|function| function.uri == uri || sourced.contains(function.uri))?;
            Some((function, arity(&function)?))
        });
        let Some((function, arity)) = found else {
            continue;
        };
        // Above its definition, and in no function, a call runs something else.
        if function.uri == uri
            && function.node.start_position() > command.start_position()
            && syntax::ancestor(command, &["function_definition"]).is_none()
        {
            continue;
        }
        let Some(given) = count(command, document) else {
            continue;
        };
        let missing: Vec<String> = arity
            .needed
            .iter()
            .filter(|(number, _)| *number > given)
            .map(|(_, name)| format!("`{name}`"))
            .collect();
        if !missing.is_empty() {
            problems.push(Problem {
                span: Span::of(command),
                code: "missing-argument",
                severity: DiagnosticSeverity::WARNING,
                message: format!("`{called}` fails without {}.", listed(&missing)),
                fixes: Vec::new(),
            });
        } else if let Some(most) = arity.most.filter(|most| given > *most) {
            let arguments = functions::arguments(command);
            let (Some(first), Some(last)) = (arguments.get(most), arguments.last()) else {
                continue;
            };
            let extra = Span {
                start: first.start_position(),
                end: last.end_position(),
            };
            let before = most
                .checked_sub(1)
                .and_then(|last| arguments.get(last))
                .unwrap_or(&name);
            let cut = Span {
                start: before.end_position(),
                end: extra.end,
            };
            let takes = match most {
                0 => "no arguments".to_owned(),
                1 => "one argument".to_owned(),
                most => format!("{most} arguments"),
            };
            // A redirect between them would go too.
            let cuts_only_these = arguments[most..]
                .windows(2)
                .all(|pair| pair[0].next_named_sibling() == Some(pair[1]))
                && before.end_position().row == extra.end.row;
            problems.push(Problem {
                span: extra,
                code: "extra-argument",
                severity: DiagnosticSeverity::INFORMATION,
                message: format!("`{called}` takes {takes}, and ignores this."),
                fixes: if cuts_only_these {
                    vec![("Remove what is ignored".into(), vec![(cut, String::new())])]
                } else {
                    Vec::new()
                },
            });
        }
    }
    problems
}

/// `a`, `a and b`, `a, b and c`.
fn listed(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}

/// How many times each function is written in the scripts that can run with this one.
pub fn definitions(workspace: &Workspace, uri: &Url) -> HashMap<String, usize> {
    let mut found = HashMap::new();
    for document in workspace
        .related(uri)
        .iter()
        .filter_map(|uri| workspace.document(uri))
    {
        for name in functions_in(document) {
            *found.entry(name).or_default() += 1;
        }
    }
    found
}

/// None if the function may look at its arguments in a way that says nothing about how many it wants.
fn arity(function: &Function) -> Option<Arity> {
    let document = function.document;
    let body = function.node.child_by_field_name("body")?;
    let text = document.source(body);
    let is_redirected = syntax::named_children(function.node)
        .iter()
        .any(|part| part.kind().ends_with("redirect"));
    if function.node.has_error()
        || is_redirected
        || ["$#", "${#}", "${!", "BASH_ARG"]
            .iter()
            .any(|sign| text.contains(sign))
    {
        return None;
    }
    let mut is_known = true;
    // An argument can be left out like any other thing that may be empty, unless it is asked for
    // with `${1:?}`.
    let mut asked_for: HashSet<usize> = HashSet::new();
    let mut may_have_left = false;
    syntax::walk(body, |node, _| {
        match node.kind() {
            "command" => match functions::command_name(node).map(|name| document.source(name)) {
                // After these, `$1` is some other one.
                Some("eval" | "source" | "." | "getopts" | "shift") => is_known = false,
                Some("set") => {
                    is_known &= functions::arguments(node).iter().all(|argument| {
                        let said = document.source(*argument);
                        said.starts_with(['-', '+']) && said != "--" && said != "-"
                    });
                }
                Some("return" | "exit" | "exec") => may_have_left = true,
                _ => {}
            },
            "expansion" if !may_have_left && always_runs(node, body) => {
                let said = document.source(node).trim_start_matches("${");
                if let Some((number, rest)) = said.split_once('?')
                    && let Ok(number) = number.trim_end_matches(':').parse()
                    && !rest.is_empty()
                {
                    asked_for.insert(number);
                }
            }
            _ => {}
        }
        true
    });
    if !is_known {
        return None;
    }
    let parameters = function.parameters();
    let needed = parameters
        .iter()
        .zip(1..)
        .filter(|(_, number)| asked_for.contains(number))
        .map(|(parameter, number)| {
            let name = if parameter.is_named() {
                parameter.name.clone()
            } else {
                format!("${number}")
            };
            (number, name)
        })
        .collect();
    let takes_rest = parameters.iter().any(|parameter| parameter.rest);
    Some(Arity {
        needed,
        most: (!takes_rest).then(|| parameters.len().max(highest(text))),
    })
}

/// Whether something in a function runs, in its own shell, whenever the function does.
fn always_runs(node: Node, body: Node) -> bool {
    let mut at = node;
    while at != body {
        let Some(parent) = at.parent() else {
            return false;
        };
        let runs = match parent.kind() {
            "list" => parent.named_child(0) == Some(at),
            "compound_statement"
            | "redirected_statement"
            | "command"
            | "command_name"
            | "declaration_command"
            | "variable_assignment"
            | "string"
            | "concatenation" => true,
            _ => false,
        };
        // With `&` it runs in a shell of its own.
        let is_behind = at.next_sibling().is_some_and(|next| next.kind() == "&");
        if !runs || is_behind {
            return false;
        }
        at = parent;
    }
    body.kind() == "compound_statement"
}

/// The highest `$1` or `${1` that `text` has, wherever it is.
fn highest(text: &str) -> usize {
    text.split('$')
        .skip(1)
        .filter_map(|rest| match rest.strip_prefix('{') {
            Some(rest) => rest
                .split(|character: char| !character.is_ascii_digit())
                .next()?
                .parse()
                .ok(),
            None => rest.get(..1)?.parse().ok(),
        })
        .max()
        .unwrap_or_default()
}

/// How many arguments a command gives, unless that is only known as it runs.
fn count(command: Node, document: &Document) -> Option<usize> {
    // The grammar takes the arguments that follow a redirect for more of the redirect.
    let holds_arguments = |redirect: &Node| match redirect.kind() {
        "file_redirect" => {
            let mut cursor = redirect.walk();
            redirect
                .children_by_field_name("destination", &mut cursor)
                .count()
                > 1
        }
        "heredoc_redirect" => syntax::named_children(*redirect).iter().any(|part| {
            !matches!(
                part.kind(),
                "heredoc_start" | "heredoc_body" | "heredoc_end"
            )
        }),
        _ => false,
    };
    let redirected = command
        .parent()
        .filter(|parent| parent.kind() == "redirected_statement");
    let around = redirected.into_iter().flat_map(syntax::named_children);
    if around
        .chain(syntax::named_children(command))
        .any(|child| holds_arguments(&child))
    {
        return None;
    }
    let arguments = functions::arguments(command);
    arguments
        .iter()
        .all(|argument| is_one(*argument, document))
        .then_some(arguments.len())
        .filter(|_| !command.has_error())
}

/// Whether an argument is one argument, whatever is in it.
fn is_one(argument: Node, document: &Document) -> bool {
    match argument.kind() {
        "string" => !functions::is_many(argument, document),
        "raw_string"
        | "ansi_c_string"
        | "translated_string"
        | "number"
        | "arithmetic_expansion"
        | "process_substitution" => true,
        "word" => !functions::is_many(argument, document),
        "concatenation" => {
            !functions::is_many(argument, document)
                && syntax::named_children(argument)
                    .into_iter()
                    .all(|part| is_one(part, document))
        }
        _ => false,
    }
}

// Commands.

fn functions_in(document: &Document) -> impl Iterator<Item = String> + '_ {
    (document.outline().iter())
        .filter(|symbol| symbol.kind == Kind::Function)
        .map(|symbol| symbol.name.clone())
}

/// The names `alias` gives, in every script that can run with this one.
fn aliases(workspace: &Workspace, uri: &Url) -> HashSet<String> {
    let mut found = HashSet::new();
    for uri in workspace.related(uri) {
        let Some(document) = workspace.document(&uri) else {
            continue;
        };
        if !document.commands().contains("alias") {
            continue;
        }
        for (command, name) in calls(document) {
            if document.source(name) == "alias" {
                found.extend(functions::arguments(command).iter().filter_map(|argument| {
                    let text = document.source(*argument).trim_start_matches(['"', '\'']);
                    text.split_once('=').map(|(name, _)| name.to_owned())
                }));
            }
        }
    }
    found
}

/// Whether what a script and those it runs with define is all there to be read.
pub fn is_settled(workspace: &Workspace, uri: &Url) -> bool {
    workspace
        .related(uri)
        .iter()
        .all(|uri| workspace.get(uri).is_some_and(is_plain))
}

/// Whether what a script can call is all in the scripts that are known.
fn is_plain(script: &Script) -> bool {
    let document = &script.document;
    let builds_names = ["eval", "enable"]
        .iter()
        .any(|name| document.commands().contains(*name));
    // One whose directive says to ignore it is not among the sources.
    !builds_names
        && !document.text().contains("unset -f")
        && document.sourcing() == script.sources.len()
        && script.sources.iter().all(|source| source.target.is_ok())
}

/// The commands a script asks about, as in `command -v name`, so it knows they may be missing.
fn asked_about(document: &Document, calls: &[(Node, Node)]) -> HashSet<String> {
    calls
        .iter()
        .filter(|(_, name)| {
            matches!(
                document.source(*name),
                "command" | "type" | "which" | "hash" | "declare" | "typeset"
            )
        })
        .flat_map(|(command, _)| functions::arguments(*command))
        .filter_map(|argument| syntax::literal(argument, document.text()))
        .collect()
}

pub fn is_hosted(uri: &Url) -> bool {
    let name = uri.path().rsplit('/').next().unwrap_or_default();
    HOSTED.contains(&name) || name.ends_with(".bats")
}

#[expect(
    clippy::too_many_arguments,
    reason = "each is worked out once for all the checks"
)]
fn unknown(
    workspace: &Workspace,
    programs: &Programs,
    functions: &Functions,
    aliases: &HashSet<String>,
    uri: &Url,
    script: &Script,
    calls: &[(Node, Node)],
    is_bash: bool,
) -> Vec<Problem> {
    let document = &script.document;
    if is_hosted(uri) {
        return Vec::new();
    }
    let candidates: Vec<_> = calls
        .iter()
        .filter(|(_, name)| {
            let name = document.source(*name);
            is_ordinary(name)
                && !words::BUILTINS.contains(&name)
                && !words::RESERVED.contains(&name)
                && !programs.runs(name)
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut defined: BTreeSet<String> = functions.names().map(str::to_owned).collect();
    for other in workspace.related(uri) {
        let Some(other) = workspace.document(&other) else {
            return Vec::new();
        };
        // It can run what is not on the `PATH` here.
        if other.text().contains("PATH=") {
            return Vec::new();
        }
        defined.extend(functions_in(other));
    }
    let asked = asked_about(document, calls);
    // A script can be run together with others by one that builds their paths.
    let is_elsewhere = |name: &str| {
        workspace.scripts().any(|(_, script)| {
            script.document.text().contains(name)
                && functions_in(&script.document).any(|function| function == name)
        })
    };
    let mut meant: HashMap<&str, Option<&str>> = HashMap::new();
    let mut problems = Vec::new();
    for &&(command, name) in &candidates {
        let called = document.source(name);
        if defined.contains(called) || aliases.contains(called) || asked.contains(called) {
            continue;
        }
        let meant = meant.entry(called).or_insert_with(|| {
            // `gprintf` is a program, so a builtin has to begin alike.
            let builtins = MISSPELT.into_iter().filter(|name| name[..1] == called[..1]);
            let functions = defined.iter().map(String::as_str);
            // `apt_get` is no doubt named after `apt-get`, which is only missing here.
            let alike = |name: &str| name.replace(['-', '.', ':'], "_");
            closest(called, functions.chain(builtins))
                .filter(|meant| alike(meant) != alike(called))
                .filter(|_| !is_elsewhere(called))
        });
        let Some(meant) = *meant else {
            continue;
        };
        // A function named for the program it wraps does not mean itself.
        let wraps = syntax::ancestor(command, &["function_definition"])
            .and_then(|function| function.child_by_field_name("name"))
            .is_some_and(|name| document.source(name) == meant);
        if wraps {
            continue;
        }
        let mut fixes = vec![(
            format!("Change to `{meant}`"),
            vec![(Span::of(name), meant.to_owned())],
        )];
        fixes.extend(definition(document, command, called, is_bash));
        problems.push(Problem {
            span: Span::of(name),
            code: "unknown-command",
            severity: DiagnosticSeverity::WARNING,
            message: format!("Nothing here is called `{called}`. Did you mean `{meant}`?"),
            fixes,
        });
    }
    problems
}

fn is_ordinary(name: &str) -> bool {
    name.len() >= 3
        && name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-.:".contains(character))
}

/// The scripts to source for a function `wanted` accepts, with its name: those that only define
/// things, which makes them safe to source, and that `uri` does not run with already.
pub fn libraries<'w>(
    workspace: &'w Workspace,
    uri: &Url,
    is_bash: bool,
    wanted: impl Fn(&str) -> bool,
) -> Vec<(&'w Url, &'w Symbol)> {
    if !uri.to_file_path().is_ok_and(|path| path.is_file()) {
        return Vec::new();
    }
    let mut related = None;
    let mut found = Vec::new();
    for (other, script) in workspace.scripts() {
        let mut symbols = script
            .document
            .exports()
            .iter()
            .filter(|symbol| symbol.kind == Kind::Function && wanted(&symbol.name))
            .peekable();
        if symbols.peek().is_some()
            && !is_hosted(other)
            && !related
                .get_or_insert_with(|| workspace.related(uri))
                .contains(other)
            && is_library(&script.document)
            && suits(other, &script.document, is_bash)
        {
            found.extend(symbols.map(|symbol| (other, symbol)));
        }
    }
    found
}

/// Whether bash, or else sh, can source a script, going by the shell the script names.
fn suits(uri: &Url, document: &Document, is_bash: bool) -> bool {
    let shell = shebang::shell(uri, document.text());
    !shell.stated
        || matches!(shell.name.as_str(), "sh" | "dash" | "ash" | "busybox")
        || is_bash && shell.name == "bash"
}

fn is_library(document: &Document) -> bool {
    if document.root().has_error() {
        return false;
    }
    let mut only_defines = true;
    syntax::walk(document.root(), |node, _| {
        if node.kind() == "command" {
            only_defines &= functions::command_name(node).is_some_and(|name| {
                matches!(
                    document.source(name),
                    "source" | "." | "set" | "shopt" | "return" | ":" | "true" | "complete"
                )
            });
        }
        only_defines && !matches!(node.kind(), "function_definition" | "command_substitution")
    });
    only_defines
}

/// The tasks a script runs that mise has not got, where one it has is meant.
fn tasks(uri: &Url, document: &Document, calls: &[(Node, Node)]) -> Vec<Problem> {
    let named: Vec<Node> = calls
        .iter()
        .filter_map(|(command, _)| mise::named(*command, document))
        .collect();
    // What it changes to can have tasks of its own.
    let moves = calls
        .iter()
        .any(|(_, name)| matches!(document.source(*name), "cd" | "pushd"));
    let (false, false, Ok(path)) = (named.is_empty(), moves, uri.to_file_path()) else {
        return Vec::new();
    };
    let tasks = Tasks::of(&path);
    if !tasks.complete {
        return Vec::new();
    }
    let mut problems = Vec::new();
    for task in named {
        let Some(name) = syntax::literal(task, document.text()) else {
            continue;
        };
        if tasks.named.contains_key(&name) {
            continue;
        }
        if let Some(meant) = closest(&name, tasks.named.keys().map(String::as_str)) {
            problems.push(Problem {
                span: Span::of(task),
                code: "unknown-task",
                severity: DiagnosticSeverity::WARNING,
                message: format!("mise has no task `{name}` here. Did you mean `{meant}`?"),
                fixes: vec![(
                    format!("Change to `{meant}`"),
                    vec![(Span::of(task), meant.to_owned())],
                )],
            });
        }
    }
    problems
}

/// The name nearest to a misspelt one; none if two are as near, or none is near enough.
fn closest<'n>(name: &str, names: impl Iterator<Item = &'n str>) -> Option<&'n str> {
    let allowed = match name.chars().count() {
        0..4 => return None,
        4..8 => 1,
        _ => 2,
    };
    let mut near: Vec<(usize, &str)> = names
        .filter(|other| {
            // `docker` is no misspelling of a function called `dockerx`.
            let extends = other.starts_with(name) || name.starts_with(other);
            other.len() >= 4 && !extends && other.len().abs_diff(name.len()) <= allowed
        })
        .map(|other| (distance(name, other), other))
        .filter(|(distance, _)| *distance <= allowed)
        .collect();
    near.sort_unstable();
    near.dedup();
    match near[..] {
        [(first, _), (second, _), ..] if first == second => None,
        [(_, nearest), ..] => Some(nearest),
        [] => None,
    }
}

/// How many letters to add, drop, change or swap with their neighbour.
fn distance(from: &str, to: &str) -> usize {
    let (from, to): (Vec<char>, Vec<char>) = (from.chars().collect(), to.chars().collect());
    let mut rows = vec![(0..=to.len()).collect::<Vec<usize>>()];
    for i in 1..=from.len() {
        let mut row = vec![i];
        for j in 1..=to.len() {
            let changed = rows[i - 1][j - 1] + usize::from(from[i - 1] != to[j - 1]);
            let mut least = changed.min(rows[i - 1][j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && from[i - 1] == to[j - 2] && from[i - 2] == to[j - 1] {
                least = least.min(rows[i - 2][j - 2] + 1);
            }
            row.push(least);
        }
        rows.push(row);
    }
    rows[from.len()][to.len()]
}

// Fixes.

/// The edit that makes a script source `target` before `point`. It goes after the last script it
/// sources there, or else below its header.
pub fn source_line(
    place: &Place,
    uri: &Url,
    target: &Url,
    is_bash: bool,
) -> Option<(Span, String)> {
    let path = relative(uri, target);
    let is_plain = |character: char| character.is_alphanumeric() || "_./-+@%:,".contains(character);
    if !path.chars().all(is_plain) {
        return None;
    }
    let line = if is_bash {
        format!("source \"$(dirname \"${{BASH_SOURCE[0]}}\")/{path}\"")
    } else {
        format!(". \"$(dirname \"$0\")/{path}\"")
    };
    let Place { at, before, after } = place;
    Some((*at, format!("{before}{line}{after}")))
}

/// Where a line that sources something goes, and what sets it apart there.
pub struct Place {
    at: Span,
    before: &'static str,
    after: &'static str,
}

/// Where to source what the command at `point` needs.
pub fn place(document: &Document, point: Point) -> Option<Place> {
    let top = syntax::named_children(document.root());
    // The functions that change folder, themselves or by calling another that does.
    let mut movers: HashSet<&str> = HashSet::from(["cd", "pushd", "popd"]);
    loop {
        let known = movers.len();
        for function in top
            .iter()
            .filter(|node| node.kind() == "function_definition")
        {
            if let (Some(name), Some(body)) = (
                function.child_by_field_name("name"),
                function.child_by_field_name("body"),
            ) && changes_folder(body, document, &movers)
            {
                movers.insert(document.source(name));
            }
        }
        if movers.len() == known {
            break;
        }
    }
    let before: Vec<Node> = top
        .iter()
        .copied()
        .take_while(|node| node.end_position().row < point.row)
        // The path may be relative to the folder the script starts in.
        .take_while(|node| !changes_folder(*node, document, &movers))
        .collect();
    let runs = |node: &Node, names: &[&str]| {
        node.kind() == "command"
            && functions::command_name(*node)
                .is_some_and(|name| names.contains(&document.source(name)))
    };
    let beside = before
        .iter()
        .rfind(|node| runs(node, &["source", "."]))
        .map(|node| node.end_position().row);
    if let Some(row) = beside {
        return Some(Place {
            at: end_of(document, row),
            before: "\n",
            after: "",
        });
    }
    let row = before
        .iter()
        .take_while(|node| node.kind() == "comment" || runs(node, &["set", "shopt"]))
        .filter(|node| node.kind() != "comment")
        .last()
        .map(|node| node.end_position().row)
        .or_else(|| {
            // The comment at the top, unless it is about the first command.
            let row = (0..point.row)
                .take_while(|row| {
                    document
                        .line(*row)
                        .is_some_and(|line| line.starts_with('#'))
                })
                .last()?;
            let ends = document
                .line(row + 1)
                .is_none_or(|line| line.trim().is_empty());
            if ends {
                Some(row)
            } else {
                let header = document.line(0)?.starts_with("#!").then_some(0);
                last_directive(document, 0..row + 1).or(header)
            }
        })?;
    let is_spaced = document
        .line(row + 1)
        .is_none_or(|line| line.trim().is_empty());
    let after = if is_spaced { "" } else { "\n" };
    Some(Place {
        at: end_of(document, row),
        before: "\n\n",
        after,
    })
}

/// The last row of `rows` that tells ShellCheck something. Above the first command that goes for the
/// whole script, unless something is put above it.
fn last_directive(document: &Document, rows: std::ops::Range<usize>) -> Option<usize> {
    rows.rev().find(|row| {
        document.line(*row).is_some_and(|line| {
            line.trim_start()
                .strip_prefix('#')
                .is_some_and(|line| line.trim_start().starts_with("shellcheck "))
        })
    })
}

fn changes_folder(statement: Node, document: &Document, movers: &HashSet<&str>) -> bool {
    let mut changes = false;
    syntax::walk(statement, |node, _| {
        changes |= node.kind() == "command"
            && functions::command_name(node)
                .is_some_and(|name| movers.contains(document.source(name)));
        // In these it is only for a while, or for later.
        !changes
            && !matches!(
                node.kind(),
                "command_substitution"
                    | "process_substitution"
                    | "subshell"
                    | "function_definition"
            )
    });
    changes
}

fn end_of(document: &Document, row: usize) -> Span {
    let at = Point {
        row,
        column: document.line(row).map_or(0, str::len),
    };
    Span { start: at, end: at }
}

/// What would make the command at `point` run something, if nothing has that name: sourcing a script
/// that defines it, or else writing it.
pub fn suggestions(
    workspace: &Workspace,
    programs: &Programs,
    uri: &Url,
    point: Point,
    is_bash: bool,
) -> Vec<CodeActionOrCommand> {
    let Some((uri, script)) = workspace.entry(uri) else {
        return Vec::new();
    };
    let document = &script.document;
    let command = document.node_at(point).and_then(|name| {
        let named = name
            .parent()
            .filter(|parent| parent.kind() == "command_name")?;
        Some((named.parent()?, name))
    });
    let Some((command, name)) = command else {
        return Vec::new();
    };
    let called = document.source(name);
    let is_taken = words::BUILTINS.contains(&called)
        || words::RESERVED.contains(&called)
        || programs.runs(called)
        || Functions::of(workspace, uri).has(called)
        || aliases(workspace, uri).contains(called);
    if is_taken || !is_ordinary(called) {
        return Vec::new();
    }
    let place = place(document, command.start_position());
    let holders = libraries(workspace, uri, is_bash, |name| name == called).into_iter();
    let mut fixes: Vec<(String, Edits)> = holders
        .filter_map(|(holder, _)| {
            let edit = source_line(place.as_ref()?, uri, holder, is_bash)?;
            Some((format!("Source {}", relative(uri, holder)), vec![edit]))
        })
        .collect();
    if fixes.is_empty() {
        fixes.extend(definition(document, command, called, is_bash));
    }
    fixes
        .into_iter()
        .map(|(title, edits)| action(uri, document, title, edits, None))
        .collect()
}

/// A function called `name`, above the statement that calls it, with a parameter for each argument.
fn definition(
    document: &Document,
    command: Node,
    name: &str,
    is_bash: bool,
) -> Option<(String, Edits)> {
    let top = syntax::ancestors(command)
        .take_while(|node| node.kind() != "program")
        .last()
        .unwrap_or(command);
    if top.has_error() || (!is_bash && name.contains(['-', '.', ':'])) {
        return None;
    }
    let Point { row, column } = top.start_position();
    let line = document.line(row)?;
    let margin = &line[..column];
    if !margin.trim().is_empty() {
        return None;
    }
    // The comment above a statement stays with it.
    let row = (0..row)
        .rev()
        .take_while(|row| {
            document.line(*row).is_some_and(|line| {
                line.trim_start().starts_with('#') && !line.trim_start().starts_with("#!")
            })
        })
        .last()
        .map_or(row, |first| {
            let is_header = first == 0
                || document
                    .line(first - 1)
                    .is_some_and(|line| line.starts_with("#!"));
            let directive = last_directive(document, first..row).filter(|_| is_header);
            directive.map_or(first, |row| row + 1)
        });
    let step = if document.text().contains("\n\t") {
        "\t"
    } else {
        "  "
    };
    let mut body = String::new();
    let mut names: Vec<String> = Vec::new();
    for (argument, number) in functions::arguments(command).into_iter().zip(1..10) {
        if !is_one(argument, document) && !syntax::is_expansion(argument) {
            break;
        }
        let said = document
            .source(argument)
            .trim_matches(|character| "\"${}".contains(character));
        let is_name = said.starts_with(|first: char| first.is_ascii_lowercase())
            && said
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
            && document.source(argument).contains('$')
            && !names.iter().any(|name| name == said);
        let parameter = if is_name {
            said.to_owned()
        } else {
            format!("arg{number}")
        };
        let local = if is_bash { "local " } else { "" };
        body.push_str(&format!("{margin}{step}{local}{parameter}=${number}\n"));
        names.push(parameter);
    }
    let at = Point { row, column: 0 };
    Some((
        format!("Create function `{name}`"),
        vec![(
            Span { start: at, end: at },
            format!(
                "{margin}{name}() {{\n{body}{margin}{step}echo \"{name} is not written yet\" >&2\n\
                 {margin}{step}return 1\n{margin}}}\n\n"
            ),
        )],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_misspelling_has_a_nearest_name() {
        let names = [
            "announce",
            "deploy",
            "dockerx",
            "build_app",
            "build_api",
            "echo",
        ];
        for (name, meant) in [
            ("anounce", Some("announce")),
            ("announec", Some("announce")),
            ("delpoy", Some("deploy")),
            ("ehco", Some("echo")),
            ("docker", None),
            ("build_ap", None),
            ("build_apx", None),
            ("release", None),
            ("ech", None),
        ] {
            assert_eq!(closest(name, names.into_iter()), meant, "{name}");
        }
    }
}
