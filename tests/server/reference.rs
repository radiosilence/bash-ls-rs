//! Checks the server's answers against bash-language-server's, at every word of every script that
//! bash-language-server's own tests use.
//!
//! `tests/reference/` holds its answers. To record them again, build bash-language-server and run
//! `mise run reference:record <path to its server/out/cli.js>`.
//!
//! References and highlights are not compared: bash-language-server finds every use of a name, and
//! this server those of the one variable or function it is. `analysis.rs` covers them.
//!
//! Where this server means to differ, `DIFFERENCES` says where and why. An entry that no longer
//! differs fails too, so the list cannot go stale.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::client::{self, Client, uri};
use serde_json::{Map, Value, json};

const LATER: &str = "the function above the declaration calls it";

/// Answers that are not bash-language-server's on purpose: the recordings it is in, the script,
/// the method, the place, and the reason.
const DIFFERENCES: &[(&[&str], &str, &str, &str, &str)] = &[
    (
        &["scripts"],
        "forward-definitions-1e08d1769911.sh",
        "textDocument/rename",
        "3:9",
        LATER,
    ),
    (
        &["fixtures", "fixtures-sharing"],
        "renaming.sh",
        "textDocument/rename",
        "137:0",
        LATER,
    ),
];

const METHODS: [&str; 5] = [
    "textDocument/hover",
    "textDocument/definition",
    "textDocument/prepareRename",
    "textDocument/rename",
    "textDocument/completion",
];

fn folder(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join(name)
}

fn files(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path))
        } else {
            found.push(path)
        }
    }
    found.sort();
    found
}

/// A server that sees no programs, so that its answers do not depend on the machine.
fn start(root: &Path, settings: Value) -> Client {
    let mut server = client::server();
    server.env("PATH", "/var/empty");
    let mut all = json!({ "shellcheckPath": "", "backgroundAnalysisMaxFiles": 0 });
    all.as_object_mut()
        .unwrap()
        .extend(settings.as_object().unwrap().clone());
    Client::start(server, Some(root), all)
}

/// The start of every word and run of punctuation, and the end of every line.
fn places(text: &str) -> Vec<(usize, usize)> {
    let mut places = Vec::new();
    for (row, line) in text.lines().enumerate() {
        let mut previous = ' ';
        let mut column = 0;
        for character in line.chars() {
            let kind = |character: char| {
                (
                    character.is_alphanumeric() || character == '_',
                    character.is_whitespace(),
                )
            };
            if kind(character) != kind(previous)
                || (!character.is_alphanumeric() && character != previous)
            {
                places.push((row, column));
            }
            previous = character;
            column += character.len_utf16();
        }
        places.push((row, column));
    }
    places
}

/// One script's answers: for each method, each answer with the places that give it. Places that
/// give nothing are left out.
type Answers = BTreeMap<String, BTreeMap<String, Vec<String>>>;

fn ask(client: &mut Client, script: &Path, text: &str) -> Answers {
    let mut answers = Answers::new();
    let mut add = |method: &str, place: String, answer: Value| {
        if !matches!(&answer, Value::Null) && answer != json!([]) && answer != json!({}) {
            answers
                .entry(method.into())
                .or_default()
                .entry(answer.to_string())
                .or_default()
                .push(place);
        }
    };
    let document = json!({ "uri": uri(script) });
    let outline = client.request(
        "textDocument/documentSymbol",
        json!({ "textDocument": document }),
    );
    add(
        "textDocument/documentSymbol",
        String::new(),
        normal(outline),
    );
    for (line, character) in places(text) {
        let mut renames = false;
        for method in METHODS {
            // An editor asks this first, and goes no further if there is nothing to rename.
            if method == "textDocument/rename" && !renames {
                continue;
            }
            let mut params = json!({
                "textDocument": document,
                "position": { "line": line, "character": character },
            });
            if method == "textDocument/rename" {
                params["newName"] = "renamed".into();
            }
            let mut answer = client.request(method, params);
            if method == "textDocument/hover" {
                without_values(&mut answer);
            }
            renames |= method == "textDocument/prepareRename" && !answer.is_null();
            add(method, format!("{line}:{character}"), normal(answer));
        }
    }
    answers
}

/// Takes out what this server alone adds to a hover: the values a variable is given.
fn without_values(answer: &mut Value) {
    let Some(said) = answer["contents"]["value"].as_str() else {
        return;
    };
    let others: Vec<&str> = said
        .split("\n\n")
        .filter(|part| !part.starts_with("Set to "))
        .collect();
    if others.is_empty() {
        *answer = Value::Null;
    } else {
        answer["contents"]["value"] = others.join("\n\n").into();
    }
}

/// An answer without what depends on the machine or means nothing: where the repository is, the
/// order of places, and how each server labels its own items.
fn normal(answer: Value) -> Value {
    match answer {
        Value::Array(items) => {
            // Only this server offers values and functions that are not sourced yet, out of order.
            let items = items
                .into_iter()
                .filter(|item| item.get("sortText").is_none());
            let items = items.filter(|item| {
                // Reserved words and builtins are compared once, by name, in a test of their own.
                item.get("label").is_none()
                    || matches!(item["kind"].as_i64(), Some(6))
                    || declared(item)
            });
            let mut items: Vec<Value> = items.map(normal).collect();
            items.sort_by_key(Value::to_string);
            items.dedup();
            Value::Array(items)
        }
        Value::Object(fields) => {
            if let (Some(start), Some(end), 2) =
                (fields.get("start"), fields.get("end"), fields.len())
            {
                let place = |place: &Value| format!("{}:{}", place["line"], place["character"]);
                return format!("{}-{}", place(start), place(end)).into();
            }
            // Edits to a script that has none say nothing.
            let says_nothing = |value: &Value| value.is_null() || *value == json!([]);
            let fields = fields
                .into_iter()
                .filter(|(key, value)| key != "data" && !says_nothing(value));
            Value::Object(
                fields
                    .map(|(key, value)| (relative(&key), normal(value)))
                    .collect::<Map<_, _>>(),
            )
        }
        Value::String(text) => relative(&text).into(),
        other => other,
    }
}

/// Whether a function completion is one a script declares, going by the type each server gives it.
fn declared(item: &Value) -> bool {
    item["data"]["type"] == 3 || item["data"]["source"] == "symbol"
}

fn relative(text: &str) -> String {
    text.replace(&uri(&folder("")), "")
}

/// When every script sees every other, a name several of them declare is described by whichever
/// was read first, which says nothing about either server.
fn without_places(answers: BTreeMap<String, Answers>) -> BTreeMap<String, Answers> {
    let strip = |answer: String| {
        let mut kept = String::new();
        for part in answer.split("*defined in ") {
            kept.push_str(if kept.is_empty() {
                part
            } else {
                part.split_once('"').map_or(part, |(_, rest)| rest)
            });
            kept.push('"');
        }
        kept
    };
    let methods = |methods: Answers| {
        let methods = methods.into_iter().map(|(method, answers)| {
            let mut stripped: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (answer, places) in answers {
                stripped.entry(strip(answer)).or_default().extend(places);
            }
            (method, stripped)
        });
        methods.collect()
    };
    answers
        .into_iter()
        .map(|(script, answers)| (script, methods(answers)))
        .collect()
}

fn check(name: &str, answers: &BTreeMap<String, Answers>) {
    let path = folder("reference").join(name).with_extension("json");
    if std::env::var_os("BASH_LS_RS_RECORD").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(answers).unwrap() + "\n").unwrap();
        return;
    }
    let reference: BTreeMap<String, Answers> =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let (mut reference, answers) = (by_place(&reference), by_place(answers));
    reference.retain(|(_, method, _), _| {
        !matches!(
            *method,
            "textDocument/references" | "textDocument/documentHighlight"
        )
    });
    let mut expected: BTreeSet<_> = DIFFERENCES
        .iter()
        .filter(|(recordings, ..)| recordings.contains(&name))
        .collect();
    let mut wrong = Vec::new();
    let places: BTreeSet<_> = reference.keys().chain(answers.keys()).collect();
    for place in places {
        let (theirs, ours) = (reference.get(place), answers.get(place));
        let (script, method, at) = place;
        if theirs == ours
            || *method == "textDocument/completion"
                && is_meant(ours, theirs, inside_word(name, script, at).as_deref())
        {
            continue;
        }
        if let Some(known) = DIFFERENCES.iter().find(|known| {
            known.0.contains(&name) && (known.1, known.2, known.3) == (script, method, at)
        }) {
            expected.remove(known);
            continue;
        }
        let show = |answer: Option<&&str>| answer.map_or("nothing", |answer| *answer).to_owned();
        wrong.push(format!(
            "{script}:{at} {method}\n  theirs: {}\n  ours:   {}",
            show(theirs),
            show(ours)
        ));
    }
    let count = wrong.len();
    wrong.truncate(
        std::env::var("SHOW")
            .ok()
            .and_then(|show| show.parse().ok())
            .unwrap_or(10),
    );
    assert!(
        wrong.is_empty(),
        "{count} answers differ from bash-language-server's:\n{}",
        wrong.join("\n")
    );
    assert!(
        expected.is_empty(),
        "these no longer differ, so DIFFERENCES should not list them: {expected:#?}"
    );
}

/// Whether the completions differ only as they are meant to. bash-language-server offers the same
/// anywhere, and this server only what fits: no function after `$`, and no variable in a comment.
/// Inside a word, it offers only that word, and this server all that begin as it does up to there.
fn is_meant(ours: Option<&&str>, theirs: Option<&&str>, inside: Option<&str>) -> bool {
    // Taken apart as text, as `without_places` leaves something that is not quite JSON.
    let items = |answer: Option<&&str>| -> Vec<String> {
        let ends = ['[', ']', '"', '{', '}'];
        let items = answer.map_or("", |answer| answer).split("},{");
        let items = items.map(|item| item.trim_matches(ends).to_owned());
        items.filter(|item| !item.is_empty()).collect()
    };
    let theirs = items(theirs);
    items(ours).iter().all(|item| {
        let label = item.split("\"label\":\"").nth(1).unwrap_or_default();
        theirs.contains(item) || inside.is_some_and(|before| label.starts_with(before))
    })
}

/// What is before the cursor of the word it is inside of.
fn inside_word(name: &str, script: &str, at: &str) -> Option<String> {
    let kind = if name == "scripts" {
        "scripts"
    } else {
        "fixtures"
    };
    let text = std::fs::read_to_string(folder(kind).join(script)).unwrap();
    let (line, character) = at.split_once(':')?;
    let line: Vec<u16> = text
        .lines()
        .nth(line.parse().ok()?)?
        .encode_utf16()
        .collect();
    let (before, after) = line.split_at_checked(character.parse().ok()?)?;
    let (before, after) = (
        String::from_utf16_lossy(before),
        String::from_utf16_lossy(after),
    );
    let in_name = |character: char| character.is_alphanumeric() || character == '_';
    let typed = &before[before.trim_end_matches(in_name).len()..];
    (!typed.is_empty() && after.starts_with(in_name)).then(|| typed.to_owned())
}

type Place<'a> = (&'a str, &'a str, &'a str);

fn by_place(answers: &BTreeMap<String, Answers>) -> BTreeMap<Place<'_>, &str> {
    let mut places = BTreeMap::new();
    for (script, methods) in answers {
        for (method, answers) in methods {
            for (answer, at) in answers {
                places.extend(at.iter().map(|at| {
                    (
                        (script.as_str(), method.as_str(), at.as_str()),
                        answer.as_str(),
                    )
                }));
            }
        }
    }
    places
}

/// Asks about every script, several at once, each worker with servers of its own.
fn ask_all(
    scripts: &[(String, PathBuf, String)],
    connect: impl Fn(&Path, &str) -> Client + Sync,
) -> BTreeMap<String, Answers> {
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(2, |cores| (cores.get() / 2).max(1));
    std::thread::scope(|scope| {
        let work = || {
            let next = || scripts.get(next.fetch_add(1, Ordering::Relaxed));
            std::iter::from_fn(next)
                .map(|(name, path, text)| (name.clone(), ask(&mut connect(path, text), path, text)))
                .collect::<Vec<_>>()
        };
        let running: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
        running
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    })
}

fn scripts(root: &Path) -> Vec<(String, PathBuf, String)> {
    let files = files(root).into_iter();
    let scripts = files.filter(|path| {
        path.is_file() && !path.ends_with(".editorconfig") && !path.ends_with("README.md")
    });
    let mut scripts: Vec<_> = scripts
        .map(|path| {
            (
                path.strip_prefix(root).unwrap().display().to_string(),
                path.clone(),
                std::fs::read_to_string(path).unwrap(),
            )
        })
        .collect();
    // The longest first, so that none is left to run on its own at the end.
    scripts.sort_by_key(|(_, _, text)| std::cmp::Reverse(text.len()));
    scripts
}

/// Scripts that source each other, all open at once.
fn check_fixtures(name: &str, settings: Value) {
    let root = folder("fixtures");
    let scripts = scripts(&root);
    let answers = ask_all(&scripts, |_, _| {
        let mut client = start(&root, settings.clone());
        for (_, path, text) in &scripts {
            client.open(&uri(path), text);
        }
        // They have been read once there is something, or nothing, to report about them.
        for (_, path, _) in &scripts {
            client.diagnostics(&uri(path), 1);
        }
        client
    });
    let sharing = settings["includeAllWorkspaceSymbols"] == true;
    check(
        name,
        &if sharing {
            without_places(answers)
        } else {
            answers
        },
    );
}

#[test]
fn scripts_that_source_each_other_answer_alike() {
    check_fixtures("fixtures", json!({}));
}

#[test]
fn scripts_that_share_every_symbol_answer_alike() {
    check_fixtures(
        "fixtures-sharing",
        json!({ "includeAllWorkspaceSymbols": true }),
    );
}

#[test]
fn single_scripts_answer_alike() {
    let root = folder("scripts");
    let answers = ask_all(&scripts(&root), |path, text| {
        let mut client = start(&root, json!({}));
        client.open(&uri(path), text);
        client.diagnostics(&uri(path), 1);
        client
    });
    check("scripts", &answers);
}

/// Every finding in every script, and every action offered for it. This needs the ShellCheck the
/// reference was recorded with, which `mise.toml` pins, since each version words things its own way.
#[test]
fn findings_and_fixes_are_alike() {
    let version = std::process::Command::new("shellcheck")
        .arg("--version")
        .output();
    let version = version
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    if !version.contains("version: 0.11.0") {
        assert!(
            std::env::var_os("CI").is_none(),
            "shellcheck 0.11.0 is not on the PATH"
        );
        return eprintln!("skipped: shellcheck 0.11.0 is not on the PATH");
    }
    let mut all: Vec<(String, PathBuf, String)> = scripts(&folder("scripts"));
    all.extend(scripts(&folder("fixtures")));
    let next = AtomicUsize::new(0);
    let answers = std::thread::scope(|scope| {
        let work = || {
            let settings = json!({ "backgroundAnalysisMaxFiles": 0 });
            let mut client = Client::start(client::server(), Some(&folder("")), settings);
            let mut answers = Vec::new();
            while let Some((name, path, text)) = all.get(next.fetch_add(1, Ordering::Relaxed)) {
                client.open(&uri(path), text);
                let mut found = Answers::new();
                for diagnostic in client.diagnostics(&uri(path), 1) {
                    let place = normal(diagnostic["range"].clone());
                    let actions = client.request(
                        "textDocument/codeAction",
                        json!({
                            "textDocument": { "uri": uri(path) },
                            "range": diagnostic["range"],
                            "context": { "diagnostics": [diagnostic], "only": ["quickfix"] },
                        }),
                    );
                    let mut add = |what: &str, answer: Value| {
                        let places = found
                            .entry(what.into())
                            .or_default()
                            .entry(answer.to_string())
                            .or_default();
                        places.push(format!(
                            "{} {}",
                            place.as_str().unwrap(),
                            diagnostic["code"].as_str().unwrap()
                        ));
                    };
                    for action in actions.as_array().unwrap() {
                        let title = action["title"].as_str().unwrap();
                        // Only this server offers these.
                        if ["Remove `", "Create function", "Source "]
                            .iter()
                            .any(|ours| title.starts_with(ours))
                        {
                            continue;
                        }
                        let mut edit = action["edit"].to_string();
                        // Above the first command rather than above the empty line before it,
                        // where the script may be in a YAML file.
                        if title.ends_with("for the entire file")
                            && text.starts_with("\n ")
                            && let Some((before, rest)) = edit.split_once("\"newText\":\"")
                        {
                            edit = format!("{before}\"newText\":\"{}", rest.trim_start())
                                .replace("\"line\":1", "\"line\":0");
                        }
                        add(title, normal(serde_json::from_str(&edit).unwrap()));
                    }
                    let mut finding = diagnostic.clone();
                    // bash-language-server fades an unused variable, but no unused function.
                    if finding["code"] != "SC2034" {
                        finding.as_object_mut().unwrap().remove("tags");
                    }
                    add("finding", normal(finding));
                }
                answers.push((name.clone(), found));
            }
            answers
        };
        let running: Vec<_> = (0..4).map(|_| scope.spawn(work)).collect();
        running
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    check("shellcheck", &answers);
}
