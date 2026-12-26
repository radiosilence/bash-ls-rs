//! What happens as scripts are opened, changed and closed, with a ShellCheck that does as it is told.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::client::{self, Client, uri};
use serde_json::{Value, json};
use tempfile::TempDir;

/// A ShellCheck that reports one finding whose message is the script, after sleeping if it says
/// `slow`, and writes down each run.
const CHECKER: &str = r#"#!/bin/sh
text=$(cat)
echo "$text" >> "$0.runs"
case "$text" in *slow*) sleep 30 ;; esac
case "$text" in *broken*) echo 'not json'; exit 2 ;; esac
echo '{"comments":[{"file":"-","line":1,"endLine":1,"column":1,"endColumn":2,"level":"info","code":1000,"message":"'"$text"'","fix":null}]}'
"#;

struct Workspace {
    folder: TempDir,
}

impl Workspace {
    fn new() -> Self {
        let workspace = Self {
            folder: TempDir::new().unwrap(),
        };
        let checker = workspace.checker();
        std::fs::create_dir_all(checker.parent().unwrap()).unwrap();
        std::fs::write(&checker, CHECKER).unwrap();
        std::fs::set_permissions(&checker, std::fs::Permissions::from_mode(0o755)).unwrap();
        workspace
    }

    fn root(&self) -> PathBuf {
        self.folder.path().join("project")
    }

    fn checker(&self) -> PathBuf {
        self.folder.path().join("bin/checker")
    }

    fn runs(&self) -> String {
        std::fs::read_to_string(self.checker().with_extension("runs")).unwrap_or_default()
    }

    fn write(&self, name: &str, text: &str) -> String {
        let path = self.root().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        uri(&path)
    }

    fn client(&self, settings: Value) -> Client {
        let mut all = json!({ "shellcheckPath": self.checker() });
        all.as_object_mut()
            .unwrap()
            .extend(settings.as_object().unwrap().clone());
        Client::start(client::server(), Some(&self.root()), all)
    }
}

fn messages(diagnostics: &[Value]) -> Vec<&str> {
    diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic["message"].as_str())
        .collect()
}

fn whole(text: &str) -> Value {
    json!([{ "text": text }])
}

#[test]
fn a_change_stops_the_run_it_replaces_and_only_the_latest_text_is_reported() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({}));
    let started = Instant::now();
    client.open(&uri, "slow one");
    client.change(&uri, whole("slow two"));
    let version = client.change(&uri, whole("three"));
    assert_eq!(messages(&client.diagnostics(&uri, version)), ["three"]);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the replaced runs were waited for"
    );
}

#[test]
fn every_script_open_before_the_settings_arrive_is_linted() {
    let workspace = Workspace::new();
    let mut client = workspace.client(json!({}));
    let scripts: Vec<String> = (0..8)
        .map(|n| workspace.write(&format!("{n}.sh"), ""))
        .collect();
    for (n, uri) in scripts.iter().enumerate() {
        client.open(uri, &format!("script {n}"));
    }
    for (n, uri) in scripts.iter().enumerate() {
        assert_eq!(
            messages(&client.diagnostics(uri, 1)),
            [format!("script {n}")]
        );
    }
}

#[test]
fn a_failed_run_does_not_end_linting() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({}));
    client.open(&uri, "broken");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !workspace.runs().contains("broken") {
        assert!(Instant::now() < deadline, "the script was never linted");
        // The client answers the server's own questions only while it waits for an answer.
        client.request("workspace/symbol", json!({ "query": "none" }));
        std::thread::sleep(Duration::from_millis(10));
    }
    let version = client.change(&uri, whole("mended"));
    assert_eq!(messages(&client.diagnostics(&uri, version)), ["mended"]);
}

#[test]
fn a_missing_shellcheck_reports_nothing_and_keeps_the_rest_working() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "/no/such/shellcheck" }));
    client.open(&uri, "name=1\necho $name\n");
    assert_eq!(client.diagnostics(&uri, 1), Vec::<Value>::new());
    let at = json!({ "textDocument": { "uri": uri }, "position": { "line": 1, "character": 7 } });
    assert_eq!(
        client.request("textDocument/definition", at)[0]["range"]["start"]["line"],
        0
    );
}

#[test]
fn turning_linting_off_clears_what_it_reported() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({}));
    client.open(&uri, "text");
    assert_eq!(client.diagnostics(&uri, 1).len(), 1);
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "bashIde": { "shellcheckPath": "" } } }),
    );
    assert_eq!(client.diagnostics(&uri, 1), Vec::<Value>::new());
}

#[test]
fn edits_to_part_of_a_script_move_what_it_declares() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&uri, "é=1; name=1\necho $name\n");
    let at = |line: u32, character: u32| json!({ "line": line, "character": character });
    client.change(
        &uri,
        json!([
            { "range": { "start": at(0, 0), "end": at(0, 5) }, "text": "# 😀\n" },
            { "range": { "start": at(1, 0), "end": at(1, 4) }, "text": "title" },
            { "range": { "start": at(2, 6), "end": at(2, 10) }, "text": "title" },
        ]),
    );
    let edit = client.request(
        "textDocument/rename",
        json!({ "textDocument": { "uri": uri }, "position": at(2, 8), "newName": "x" }),
    );
    let mut starts: Vec<String> = edit["changes"][&uri]
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| {
            format!(
                "{}:{}",
                edit["range"]["start"]["line"], edit["range"]["start"]["character"]
            )
        })
        .collect();
    starts.sort();
    assert_eq!(starts, ["1:0", "2:6"]);
}

#[test]
fn an_action_is_never_offered_for_the_text_before_a_change() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({}));
    client.open(&uri, "one");
    let diagnostics = client.diagnostics(&uri, 1);
    let actions = |client: &mut Client| {
        let range = diagnostics[0]["range"].clone();
        let params = json!({ "textDocument": { "uri": uri }, "range": range, "context": { "diagnostics": diagnostics } });
        client
            .request("textDocument/codeAction", params)
            .as_array()
            .unwrap()
            .iter()
            // The rest are about what is there now.
            .filter(|action| action["diagnostics"].is_array())
            .count()
    };
    assert_eq!(actions(&mut client), 1);
    client.change(&uri, whole("slow"));
    assert_eq!(actions(&mut client), 0);
}

/// Asks until the answer is `wanted`, for what a search of the workspace finds in its own time.
fn eventually(client: &mut Client, query: &str, wanted: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let found = client.request("workspace/symbol", json!({ "query": query }));
        let mut names: Vec<&str> = found
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|found| found["name"].as_str())
            .collect();
        names.sort_unstable();
        if names == wanted {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "found {names:?} rather than {wanted:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn unopened_scripts_are_known_and_the_editors_text_wins_over_the_disks() {
    let workspace = Workspace::new();
    workspace.write("lib/found.sh", "found_one=1\n");
    workspace.write("lib/other.py.sh", "#!/usr/bin/python3\nfound_python=1\n");
    let open = workspace.write("open.sh", "found_on_disk=1\n");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&open, "found_in_editor=1\n");
    eventually(&mut client, "found_", &["found_in_editor", "found_one"]);
    client.notify(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": open } }),
    );
    eventually(&mut client, "found_", &["found_on_disk", "found_one"]);
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "bashIde": { "shellcheckPath": "", "backgroundAnalysisIgnore": ["lib/**"] } } }),
    );
    eventually(&mut client, "found_", &["found_on_disk"]);
}

#[test]
fn scripts_that_source_each_other_in_a_circle_can_be_renamed_in() {
    let workspace = Workspace::new();
    let a = workspace.write("a.sh", "source ./b.sh\nshared=1\n");
    let b = workspace.write("b.sh", "source ./a.sh\necho $shared\n");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&b, "source ./a.sh\necho $shared\n");
    let params = json!({ "textDocument": { "uri": b }, "position": { "line": 1, "character": 7 }, "newName": "x" });
    let edit = client.request("textDocument/rename", params);
    assert_eq!(
        edit["changes"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        [&a, &b]
    );
}

#[test]
fn completion_in_a_gap_is_offered_only_where_a_new_word_would_stand_alone() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&uri, "cat  a\ncat \n");
    let mut offered = |line: u32, character: u32| {
        let at = json!({ "line": line, "character": character });
        let params = json!({ "textDocument": { "uri": uri }, "position": at });
        !client
            .request("textDocument/completion", params)
            .as_array()
            .unwrap()
            .is_empty()
    };
    // After `cat ` and before another space, against the start of `a`, and at the end of a line.
    assert_eq!(
        [offered(0, 4), offered(0, 5), offered(1, 4)],
        [true, false, true]
    );
}

/// What is offered at `▮` in each script, best first.
fn offered(files: &[&str], scripts: &[&str]) -> Vec<Vec<String>> {
    let workspace = Workspace::new();
    for file in files {
        workspace.write(file, "");
    }
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&uri, "");
    let mut offer = |script: &str| {
        let before = script.split('▮').next().unwrap();
        client.change(&uri, whole(&script.replace('▮', "")));
        let line = before.lines().count() - 1;
        let character = before.lines().last().unwrap().encode_utf16().count();
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
        });
        let items = client.request("textDocument/completion", params);
        let mut items = items.as_array().unwrap().clone();
        let name = |item: &serde_json::Value, key: &str| item[key].as_str().map(str::to_owned);
        items.sort_by_key(|item| name(item, "sortText").or(name(item, "label")));
        items
            .iter()
            .filter_map(|item| name(item, "label"))
            .collect()
    };
    scripts.iter().map(|script| offer(script)).collect()
}

#[test]
fn what_is_offered_is_what_fits_where_it_is_typed() {
    let files = ["config/prod.toml", "config/old/x", "read me.txt", "lib.sh"];
    let offers = |script: &str| offered(&files, &[script]).remove(0);
    let known = "name=1\ngreet() { :; }\n";
    let after = |line: &str| offers(&format!("{known}{line}▮\n"));
    for (line, expected) in [
        ("git ch", vec!["checkout", "cherry-pick"]),
        ("git commit --am", vec!["--amend"]),
        ("sudo git commit --am", vec!["--amend"]),
        ("echo \"$na", vec!["name"]),
        ("echo ${na", vec!["name"]),
        ("unset na", vec!["name"]),
        ("cat ./config/", vec!["old", "prod.toml"]),
        ("cd config/", vec!["old"]),
        ("cat <config/p", vec!["prod.toml"]),
        ("x=config/p", vec!["prod.toml"]),
        ("cat re", vec!["read me.txt"]),
        ("git rm li", vec!["lib.sh"]),
        ("git add li", vec!["lib.sh"]),
        ("python3 li", vec!["lib.sh"]),
        ("local x=li", vec!["lib.sh"]),
        ("echo \"${1:-$na", vec!["name"]),
        ("let na", vec!["name"]),
        ("[[ -v na", vec!["name"]),
        ("for na", vec!["name"]),
        ("case $name i", vec!["in"]),
        ("foo() {", vec![]),
        ("trap gre", vec!["greet"]),
        ("echo \"hello gre", vec![]),
        ("# gre", vec![]),
    ] {
        assert_eq!(after(line), expected, "{line}");
    }
    // The project's own come before the shell's and the system's.
    assert_eq!(after("gre").first().map(String::as_str), Some("greet"));
    assert!(!after("echo gr").contains(&"grep".into()));
    assert!(after("nohup gre").contains(&"grep".into()));
    // A function is not the program it is named after.
    assert_eq!(offers("git() { :; }\ngit che▮\n"), Vec::<String>::new());
}

#[test]
fn what_is_left_out_until_more_is_typed_is_said_to_be() {
    let workspace = Workspace::new();
    for number in 0..1100 {
        workspace.write(&format!("many/file{number}"), "");
    }
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&uri, "sudo \ncat many/\ncat many/file109\n\"./ma\n");
    let mut ask = |line: u32, character: u32| {
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
        });
        client
            .try_request("textDocument/completion", params)
            .unwrap()
    };
    assert_eq!(ask(0, 5)["isIncomplete"], true);
    assert_eq!(ask(1, 9)["isIncomplete"], true);
    assert_eq!(ask(2, 16).as_array().unwrap().len(), 11);
    assert_eq!(ask(3, 5)[0]["label"], "many");
}

#[test]
fn a_name_bash_would_refuse_is_refused() {
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&uri, "name=1\nrun() { :; }\n");
    let mut rename = |line: u32, name: &str| {
        let params = json!({ "textDocument": { "uri": uri }, "position": { "line": line, "character": 1 }, "newName": name });
        client.try_request("textDocument/rename", params).is_ok()
    };
    for name in ["_", "2", "1abc", "ab%c", ""] {
        assert!(!rename(0, name), "a variable was renamed to {name:?}");
    }
    for name in ["$", "new$name", "a b", ""] {
        assert!(!rename(1, name), "a function was renamed to {name:?}");
    }
    assert!(rename(0, "name_2") && rename(1, "run-it"));
}

#[test]
fn a_script_is_formatted_by_editing_only_what_changes() {
    if std::process::Command::new("shfmt")
        .arg("--version")
        .output()
        .is_err()
    {
        assert!(std::env::var_os("CI").is_none(), "shfmt is not on the PATH");
        return eprintln!("skipped: shfmt is not on the PATH");
    }
    let workspace = Workspace::new();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    let mut format = |text: &str, version: i64| {
        if version == 1 {
            client.open(&uri, text)
        } else {
            client.change(&uri, whole(text));
        }
        let options = json!({ "tabSize": 2, "insertSpaces": true });
        client.try_request(
            "textDocument/formatting",
            json!({ "textDocument": { "uri": uri }, "options": options }),
        )
    };
    let edits = format("echo a\nif true; then\necho   b\nfi\n", 1).unwrap();
    assert_eq!(edits[0]["newText"], "  echo b\n");
    assert_eq!(edits.as_array().unwrap().len(), 1);
    assert_eq!(
        edits[0]["range"],
        json!({ "start": { "line": 2, "character": 0 }, "end": { "line": 3, "character": 0 } })
    );
    assert!(
        format("if then", 2).is_err(),
        "a script shfmt cannot read was formatted"
    );
}

/// Typing in a long script, with what an editor asks after each key. The budget is what still feels
/// immediate, with room for a debug build on a slow machine.
#[test]
fn typing_in_a_long_script_keeps_up_with_the_screen() {
    let workspace = Workspace::new();
    let install = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/install.sh"),
    )
    .unwrap();
    let text: String = install
        .lines()
        .cycle()
        .take(2000)
        .map(|line| format!("{line}\n"))
        .collect();
    let uri = workspace.write("a.sh", "");
    let mut client = workspace.client(json!({ "shellcheckPath": "" }));
    client.open(&uri, &text);
    client.request(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": uri } }),
    );
    let mut times: Vec<Duration> = (0..40)
        .map(|_| {
            let start = Instant::now();
            let at = json!({ "line": 1000, "character": 0 });
            client.change(
                &uri,
                json!([{ "range": { "start": at, "end": at }, "text": "n" }]),
            );
            let at = json!({ "line": 1000, "character": 1 });
            for method in ["textDocument/completion", "textDocument/documentHighlight"] {
                client.request(
                    method,
                    json!({ "textDocument": { "uri": uri }, "position": at }),
                );
            }
            start.elapsed()
        })
        .collect();
    times.sort();
    assert!(
        times[20] < Duration::from_millis(200),
        "a key took {:?}",
        times[20]
    );
}
