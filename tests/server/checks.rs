//! What the server says about calls itself, and the fixes it offers.

use crate::analysis::{apply, position};
use crate::client::{self, Client, uri};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Project {
    folder: TempDir,
    client: Client,
}

impl Project {
    /// Only the first file is opened; the rest are there to be found.
    fn new(files: &[(&str, &str)]) -> Self {
        let folder = TempDir::new().unwrap();
        for (name, text) in files {
            let path = folder.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut server = client::server();
        // Nothing on the `PATH`, whatever the machine has.
        server.env("PATH", "/var/empty");
        let settings = json!({ "shellcheckPath": "" });
        let client = Client::start(server, Some(folder.path()), settings);
        let mut project = Self { folder, client };
        let (name, text) = files[0];
        let uri = project.uri(name);
        project.client.open(&uri, text);
        project
    }

    fn uri(&self, name: &str) -> String {
        uri(&self.folder.path().join(name))
    }

    /// The findings once the project is searched, which reports a second time.
    fn findings(&mut self, name: &str) -> Vec<Value> {
        let uri = self.uri(name);
        self.client.diagnostics(&uri, 1);
        self.client.diagnostics(&uri, 1)
    }

    fn fixes(&mut self, name: &str, finding: &Value) -> Vec<Value> {
        let asked = Vec::from_iter(finding.get("message").map(|_| finding));
        let params = json!({
            "textDocument": { "uri": self.uri(name) },
            "range": finding["range"],
            "context": { "diagnostics": asked, "only": ["quickfix"] },
        });
        let actions = self.client.request("textDocument/codeAction", params);
        actions.as_array().unwrap().clone()
    }

    fn fixed(&mut self, name: &str, text: &str, finding: &Value, title: &str) -> String {
        let fixes = self.fixes(name, finding);
        let fix = fixes.iter().find(|fix| fix["title"] == title);
        let fix = fix.unwrap_or_else(|| panic!("no {title:?} in {fixes:#?}"));
        apply(text, &fix["edit"]["changes"][self.uri(name)])
    }
}

/// The findings on one script, as `code: message`.
fn said(text: &str) -> Vec<String> {
    let findings = Project::new(&[("a.sh", text)]).findings("a.sh");
    findings
        .iter()
        .map(|finding| {
            format!(
                "{}: {}",
                finding["code"].as_str().unwrap(),
                finding["message"].as_str().unwrap()
            )
        })
        .collect()
}

#[test]
fn a_call_with_too_few_or_too_many_arguments_is_reported() {
    let script = |call: &str| {
        format!(
            "#!/bin/bash\ngreet() {{\n  local name=${{1:?}}\n  local greeting=${{2:?}}\n  echo \"$greeting $name\"\n}}\n{call}\n"
        )
    };
    for (call, message) in [
        (
            "greet",
            Some("missing-argument: `greet` fails without `name` and `greeting`."),
        ),
        (
            "greet \"$x\"",
            Some("missing-argument: `greet` fails without `greeting`."),
        ),
        ("greet a b", None),
        ("greet a b >/dev/null", None),
        // The grammar puts what follows a redirect in the redirect.
        ("greet >&2 a b", None),
        ("greet a <<EOF b\nEOF", None),
        // Any of these may define it again.
        ("eval \"$x\"\ngreet", None),
        ("source \"$x\"\ngreet", None),
        ("if x; then greet() { :; }; fi\ngreet", None),
        (
            "greet a b c",
            Some("extra-argument: `greet` takes 2 arguments, and ignores this."),
        ),
        // Any of these can be any number of arguments.
        ("greet $x", None),
        ("greet \"$@\"", None),
        ("greet \"${x[@]}\"", None),
        ("greet *.txt", None),
        ("greet {a,b}", None),
        ("greet $(cat x)", None),
        ("alias greet=echo\ngreet", None),
    ] {
        assert_eq!(said(&script(call)), Vec::from_iter(message), "{call}");
    }
}

#[test]
fn an_argument_can_be_left_out_unless_the_function_asks_for_it() {
    for body in [
        "local a=$1 b=${2:-x}; echo \"$a$b\"",
        "local a=$1 b=$2; cp \"$a\" \"$b\"",
        "if x; then echo \"${2:?}\"; fi",
        "x && echo \"${2:?}\"",
        "x && return; echo \"${2:?}\"",
        "(echo \"${2:?}\")",
        "echo \"${2:?}\" &",
        "[ $# -lt 2 ] && return; echo \"${2:?}\"",
        "set $1; echo \"${2:?}\"",
        "shift; echo \"${2:?}\"",
        "eval \"$1\"; echo \"${2:?}\"",
    ] {
        let script = format!("#!/bin/bash\nf() {{ {body}; }}\nf one\n");
        assert_eq!(said(&script), [""; 0], "{body}");
    }
    for ignored in [
        // Only the redirect uses it.
        "f() { cat; } <<<\"$1\"\nf one",
        "f() { set $1; echo \"$2\"; }\nf one two three",
        // The program may be there.
        "if ! command -v f; then f() { echo \"$1\"; }; fi\nf one two",
        "command -v f || f() { echo \"$1\"; }\nf one two",
    ] {
        assert_eq!(
            said(&format!("#!/bin/bash\n{ignored}\n")),
            [""; 0],
            "{ignored}"
        );
    }
    let buried = "#!/bin/bash\nf() { local a=$1 b=$HOME/x/$2; echo \"$a$b\"; }\nf one two\n";
    assert_eq!(said(buried), [""; 0]);
    let needs = "#!/bin/bash\nf() { local a=$1 b=${2:?}; echo \"$a$b\"; }\nf one\n";
    assert_eq!(said(needs), ["missing-argument: `f` fails without `b`."]);
}

#[test]
fn a_misspelt_command_is_reported_with_what_was_meant() {
    let text = "#!/bin/bash\nannounce() { echo hi; }\nanounce\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let findings = project.findings("a.sh");
    assert_eq!(
        findings[0]["message"],
        "Nothing here is called `anounce`. Did you mean `announce`?"
    );
    assert_eq!(
        project.fixed("a.sh", text, &findings[0], "Change to `announce`"),
        "#!/bin/bash\nannounce() { echo hi; }\nannounce\n"
    );
    let ignored = project.fixed("a.sh", text, &findings[0], "Ignore unknown-command here");
    assert_eq!(said(&ignored), [""; 0]);

    for quiet in [
        // Some program this machine lacks.
        "apt-get update",
        "command -v anounce && anounce",
        "eval \"$x\"\nanounce",
        "source \"$x\"\nanounce",
        "# shellcheck source=/dev/null\nsource /etc/x\nanounce",
        "alias anounce=announce\nanounce",
        "export PATH=\"$PWD/bin:$PATH\"\nanounce",
        "gprintf x",
        "apt_get() { apt-get -y; }\napt_get",
        "notify_send() { :; }\nnotify_end() { :; }\nnotify-send hi",
        "announced() { anounced; }\nannounced",
        "\"$x\"",
    ] {
        let text = format!("#!/bin/bash\nannounce() {{ echo hi; }}\n{quiet}\n");
        assert_eq!(said(&text), [""; 0], "{quiet}");
    }
}

const LIBRARY: &str = "# Says it aloud.\nannounce() {\n  local what=$1\n  echo \"$what\"\n}\n";

#[test]
fn a_function_another_script_has_can_be_sourced() {
    let text = "#!/usr/bin/env bash\nset -euo pipefail\n\nannounce hello\n";
    let mut project = Project::new(&[
        ("bin/a", text),
        ("lib/log.sh", LIBRARY),
        // Sourcing this would run it.
        ("lib/main.sh", "announce() { :; }\ndeploy\n"),
    ]);
    // Whatever runs it may define it, so nothing is reported.
    assert_eq!(project.findings("bin/a"), [Value::Null; 0]);
    let at = position(text, text.find("announce").unwrap() + 2);
    let finding = json!({ "range": { "start": at, "end": at } });
    let sourced = "#!/usr/bin/env bash\nset -euo pipefail\n\n\
                   source \"$(dirname \"${BASH_SOURCE[0]}\")/../lib/log.sh\"\n\nannounce hello\n";
    let title = "Source ../lib/log.sh";
    assert_eq!(project.fixed("bin/a", text, &finding, title), sourced);
}

#[test]
fn completing_a_function_of_another_script_sources_it() {
    let text = "#!/bin/sh\n# Tells everyone.\n\n. ./other.sh\nanno\n";
    let mut project = Project::new(&[("a.sh", text), ("log.sh", LIBRARY), ("other.sh", "x=1\n")]);
    project.findings("a.sh");
    let params = json!({
        "textDocument": { "uri": project.uri("a.sh") },
        "position": position(text, text.len() - 1),
    });
    let items = project.client.request("textDocument/completion", params);
    let items = items.as_array().unwrap();
    let item = items.iter().find(|item| item["label"] == "announce");
    let item = item.unwrap_or_else(|| panic!("{items:?}"));
    assert_eq!(item["detail"], "source log.sh");
    assert_eq!(
        apply(text, &item["additionalTextEdits"]),
        "#!/bin/sh\n# Tells everyone.\n\n. ./other.sh\n. \"$(dirname \"$0\")/log.sh\"\nanno\n"
    );
}

#[test]
fn a_function_can_be_written_from_its_call() {
    let text = "#!/bin/bash\n\n# Out it goes.\nif true; then\n  publish \"$version\" now\nfi\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let at = position(text, text.find("publish").unwrap() + 2);
    let finding = json!({ "range": { "start": at, "end": at } });
    let written = project.fixed("a.sh", text, &finding, "Create function `publish`");
    assert_eq!(
        written,
        "#!/bin/bash\n\npublish() {\n  local version=$1\n  local arg2=$2\n  \
         echo \"publish is not written yet\" >&2\n  return 1\n}\n\n\
         # Out it goes.\nif true; then\n  publish \"$version\" now\nfi\n"
    );
}

#[test]
fn an_argument_too_many_can_be_removed() {
    let text = "#!/bin/bash\nf() { echo \"$1\"; }\nf one two three >x\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let findings = project.findings("a.sh");
    assert_eq!(
        project.fixed("a.sh", text, &findings[0], "Remove what is ignored"),
        "#!/bin/bash\nf() { echo \"$1\"; }\nf one >x\n"
    );
}

#[test]
fn a_change_to_a_library_is_seen_where_it_is_used() {
    let text = "#!/bin/bash\n. ./log.sh\nannounce hello\n";
    let mut project = Project::new(&[("a.sh", text), ("log.sh", LIBRARY)]);
    assert_eq!(project.findings("a.sh"), [Value::Null; 0]);
    let library = project.uri("log.sh");
    project.client.open(&library, LIBRARY);
    let text = LIBRARY
        .replace("what=$1\n", "what=$1 where=${2:?}\n")
        .replace("\"$what\"", "\"$what$where\"");
    project.client.change(&library, json!([{ "text": text }]));
    let uri = project.uri("a.sh");
    let told = std::iter::repeat_with(|| project.client.diagnostics(&uri, 1))
        .find(|findings| !findings.is_empty())
        .unwrap();
    assert_eq!(told[0]["message"], "`announce` fails without `where`.");

    // Closed without saving, it is as it was.
    let document = json!({ "textDocument": { "uri": library } });
    project.client.notify("textDocument/didClose", document);
    while !project.client.diagnostics(&uri, 1).is_empty() {}
}

#[test]
fn everything_can_be_fixed_at_once() {
    let Ok(shellcheck) = std::process::Command::new("shellcheck")
        .arg("--version")
        .output()
    else {
        return;
    };
    assert!(shellcheck.status.success());
    let folder = TempDir::new().unwrap();
    let uri = uri(&folder.path().join("a.sh"));
    let mut client = Client::start(client::server(), Some(folder.path()), json!({}));
    // ShellCheck misplaces its fixes for backticks in backticks. Of two that touch, one is left
    // for the next time.
    let text = "#!/bin/sh\nread -r a b\necho $a\nrm $b\nrm `echo \\`ls $a\\``\necho \"`ls $a`\"\n";
    client.open(&uri, text);
    while client.diagnostics(&uri, 1).len() < 2 {}
    let params = json!({
        "textDocument": { "uri": uri },
        "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 6, "character": 0 } },
        "context": { "diagnostics": [], "only": ["source.fixAll"] },
    });
    let actions = client.request("textDocument/codeAction", params);
    assert_eq!(actions.as_array().unwrap().len(), 1, "{actions:#}");
    assert_eq!(
        apply(text, &actions[0]["edit"]["changes"][&uri]),
        "#!/bin/sh\nread -r a b\necho \"$a\"\nrm \"$b\"\nrm `echo \\`ls $a\\``\necho \"$(ls $a)\"\n"
    );
}

#[test]
fn a_variable_says_what_it_is_set_to() {
    let text = "#!/bin/bash\n\
        deploy() {\n  local env=$1\n  case \"$env\" in\n    \n  esac\n}\n\
        deploy staging\ndeploy \"prod\"\n\
        mode=fast\nmode='slow'\necho \"$mode\"\nread -r answer\nanswer=x\necho \"$answer\"\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let uri = project.uri("a.sh");
    let mut hover = |marked: &str| {
        let at = position(text, text.find(marked).unwrap() + 3);
        let params = json!({ "textDocument": { "uri": uri }, "position": at });
        let answer = project.client.request("textDocument/hover", params);
        answer["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    assert!(hover("\"$env").ends_with("Set to `` staging `` or `` prod ``."));
    assert!(hover("\"$mode").ends_with("Set to `` fast `` or `` slow ``."));
    assert!(!hover("\"$answer").contains("Set to"));

    let at = position(text, text.find("    \n").unwrap() + 4);
    let params = json!({ "textDocument": { "uri": uri }, "position": at });
    let items = project.client.request("textDocument/completion", params);
    let first: Vec<_> = items.as_array().unwrap()[..2]
        .iter()
        .map(|item| &item["label"])
        .collect();
    assert_eq!(first, ["staging", "prod"]);
}

#[test]
fn mise_tasks_are_known_by_name() {
    let text =
        "#!/usr/bin/env bash\nmise run relase\nmise run lint\nmise run release --dr\nmise run \n";
    let mut project = Project::new(&[
        ("mise-tasks/all", text),
        (
            "mise-tasks/release",
            "#!/usr/bin/env bash\n#MISE description=\"Ships it\"\n#USAGE flag \"-n --dry-run\"\ncd \"$MISE_PROJECT_ROOT\"\n",
        ),
        (
            "mise.toml",
            "[tools]\n\n[tasks.lint]\nrun = 'x'\ndescription = 'Checks it'\n",
        ),
    ]);
    for task in ["mise-tasks/all", "mise-tasks/release"] {
        use std::os::unix::fs::PermissionsExt;
        let path = project.folder.path().join(task);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let uri = project.uri("mise-tasks/all");
    let version = project.client.change(&uri, json!([{ "text": text }]));
    let findings = project.client.diagnostics(&uri, version);
    assert_eq!(findings.len(), 1, "{findings:#?}");
    assert_eq!(
        findings[0]["message"],
        "mise has no task `relase` here. Did you mean `release`?"
    );
    let mut ask = |method: &str, at: usize| {
        let params = json!({ "textDocument": { "uri": uri }, "position": position(text, at) });
        project.client.request(method, params)
    };
    let lint = text.find("lint").unwrap() + 1;
    let place = ask("textDocument/definition", lint);
    assert!(place[0]["uri"].as_str().unwrap().ends_with("mise.toml"));
    assert_eq!(place[0]["range"]["start"]["line"], 2);
    let said = ask("textDocument/hover", lint);
    assert!(
        said["contents"]["value"]
            .as_str()
            .unwrap()
            .ends_with("Checks it")
    );
    let labels = |items: Value| -> Vec<String> {
        let items = items.as_array().unwrap().iter();
        items
            .map(|item| item["label"].as_str().unwrap().to_owned())
            .collect()
    };
    let flags = ask("textDocument/completion", text.find("--dr").unwrap() + 4);
    assert_eq!(labels(flags), ["--dry-run"]);
    let tasks = labels(ask("textDocument/completion", text.len() - 1));
    for task in ["all", "lint", "release"] {
        assert!(tasks.iter().any(|name| name == task), "{tasks:?}");
    }
}

#[test]
fn a_program_is_not_started_where_the_shell_will_do() {
    let shell = "#!/bin/bash\n";
    for (from, title, to) in [
        ("x=$(cat \"$d/a\")", "Read with `$(<…)`", "x=$(<\"$d/a\")"),
        ("x=$(basename \"$0\")", "Use `${0##*/}`", "x=${0##*/}"),
        (
            "for i in $(seq 3); do :; done",
            "Use a range",
            "for i in {1..3}; do :; done",
        ),
        ("x=$(cat -n a)", "", ""),
        ("x=$(cat a b)", "", ""),
        ("x=$(cat a <b)", "", ""),
        ("x=$(cat *.txt)", "", ""),
        ("cat() { :; }; x=$(cat a)", "", ""),
        ("for i in $(seq 3 1); do :; done", "", ""),
        ("for i in $(seq \"$n\"); do :; done", "", ""),
        // `sort -u` drops lines that only sort alike.
        ("ls | sort | uniq", "", ""),
        ("x=$(cat \"$d\"/*.conf)", "", ""),
        ("x=$(cat \"$@\")", "", ""),
        // `-` is standard input.
        ("x=$(cat \"$file\")", "", ""),
        ("x=$(cat \"${1:--}\")", "", ""),
        ("x=$(cat \"-\")", "", ""),
        ("x=$(cat '-')", "", ""),
    ] {
        let text = format!("{shell}{from}\n");
        let mut project = Project::new(&[("a.sh", &text)]);
        let program = ["$(cat", "$(basename", "$(seq", "sort"];
        let at = program.iter().find_map(|name| text.rfind(name)).unwrap() + 2;
        let at = position(&text, at);
        let uri = project.uri("a.sh");
        let params = json!({
            "textDocument": { "uri": uri },
            "range": { "start": at, "end": at },
            "context": { "diagnostics": [], "only": ["refactor.rewrite"] },
        });
        let actions = project.client.request("textDocument/codeAction", params);
        let actions = actions.as_array().unwrap();
        if title.is_empty() {
            assert!(actions.is_empty(), "{from}: {actions:#?}");
            continue;
        }
        let action = actions.iter().find(|action| action["title"] == title);
        let action = action.unwrap_or_else(|| panic!("{from}: {actions:#?}"));
        assert_eq!(
            apply(&text, &action["edit"]["changes"][&uri]),
            format!("{shell}{to}\n")
        );
    }
}

#[test]
fn what_sets_a_variable_unseen_leaves_its_values_unsaid() {
    for sets in [
        "while getopts ab mode; do :; done",
        "printf -v mode %s hi",
        "let mode=2",
        "declare \"mode=$x\"",
        "declare -n other=mode",
        "eval \"$x\"",
        ". \"$x\"",
        "f() { local mode; g; }; g() { mode=slow; }",
        "f() { local mode; g; }; g() { local copy=$mode; mode=slow; }",
    ] {
        let text = format!("#!/bin/bash\nmode=fast\n{sets}\necho \"$mode\"\n");
        let mut project = Project::new(&[("a.sh", &text)]);
        let params = json!({
            "textDocument": { "uri": project.uri("a.sh") },
            "position": position(&text, text.rfind("mode").unwrap() + 1),
        });
        let answer = project.client.request("textDocument/hover", params);
        assert!(!answer.to_string().contains("Set to"), "{sets}: {answer}");
    }
}

#[test]
fn a_value_that_is_not_one_word_is_quoted() {
    let text = "#!/bin/bash\ns='in progress'\ncase \"$s\" in\n  \nesac\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let params = json!({
        "textDocument": { "uri": project.uri("a.sh") },
        "position": position(text, text.find("  \nesac").unwrap() + 2),
    });
    let items = project.client.request("textDocument/completion", params);
    assert_eq!(items[0]["textEdit"]["newText"], "\"in progress\"");
}

#[test]
fn what_goes_above_a_command_goes_below_what_shellcheck_is_told() {
    let text = "#!/bin/bash\n# shellcheck disable=SC2086\nannounce hello\npublish\n";
    let mut project = Project::new(&[
        ("a.sh", text),
        ("log.sh", LIBRARY),
        ("other.bash", "#!/bin/bash\npublish() { [[ $1 ]]; }\n"),
    ]);
    project.findings("a.sh");
    let at = position(text, text.find("announce").unwrap() + 2);
    let finding = json!({ "range": { "start": at, "end": at } });
    let sourced = project.fixed("a.sh", text, &finding, "Source log.sh");
    assert!(
        sourced.starts_with("#!/bin/bash\n# shellcheck disable=SC2086\n\nsource "),
        "{sourced}"
    );

    // sh cannot run what is written for bash.
    let text = text.replace("/bash", "/sh");
    let uri = project.uri("a.sh");
    project.client.change(&uri, json!([{ "text": text }]));
    let at = position(&text, text.find("publish").unwrap() + 2);
    let finding = json!({ "range": { "start": at, "end": at } });
    let fixes = project.fixes("a.sh", &finding);
    assert_eq!(fixes.len(), 1);
    assert_eq!(fixes[0]["title"], "Create function `publish`");
}

#[test]
fn a_function_run_by_another_has_arguments_unseen() {
    for runs in [
        "retry go slow",
        "\"$@\"",
        "trap 'go slow' EXIT",
        "PROMPT_COMMAND='go slow'",
        "export -f go",
        "bash <<X\ngo slow\nX",
    ] {
        let text =
            format!("#!/bin/bash\ngo() {{ local mode=$1; echo \"$mode\"; }}\ngo fast\n{runs}\n");
        let mut project = Project::new(&[("a.sh", &text)]);
        let params = json!({
            "textDocument": { "uri": project.uri("a.sh") },
            "position": position(&text, text.rfind("mode").unwrap() + 1),
        });
        let answer = project.client.request("textDocument/hover", params);
        assert!(!answer.to_string().contains("Set to"), "{runs}: {answer}");
    }
}

#[test]
fn help_that_mentions_choices_lists_none() {
    let text = "#!/usr/bin/env bash\n#USAGE arg \"<env>\" help=\"The choices\" default=\"dev\"\n\
                #USAGE arg \"<to>\" help=\"The choices\" { choices \"a\" \"b\" }\n\
                echo \"$usage_env\" \"$usage_to\"\n";
    let mut project = Project::new(&[("mise-tasks/a", text)]);
    let uri = project.uri("mise-tasks/a");
    let mut hover = |name: &str| {
        let at = position(text, text.rfind(name).unwrap() + 1);
        let params = json!({ "textDocument": { "uri": uri }, "position": at });
        project
            .client
            .request("textDocument/hover", params)
            .to_string()
    };
    assert!(!hover("usage_env").contains("Set to"));
    assert!(hover("usage_to").contains("Set to `` a `` or `` b ``."));
}

#[test]
fn a_source_line_goes_above_a_change_of_folder() {
    let text = "#!/bin/bash\nset -e\ncd \"$(dirname \"$0\")\"\nsource ./env.sh\nannounce hello\n";
    let mut project = Project::new(&[("a.sh", text), ("env.sh", "x=1\n"), ("log.sh", LIBRARY)]);
    project.findings("a.sh");
    let at = position(text, text.find("announce").unwrap() + 2);
    let finding = json!({ "range": { "start": at, "end": at } });
    let sourced = project.fixed("a.sh", text, &finding, "Source log.sh");
    assert!(
        sourced.starts_with("#!/bin/bash\nset -e\n\nsource "),
        "{sourced}"
    );

    // This changes none for what comes after it.
    let text = "#!/bin/bash\nhere=$(cd \"$(dirname \"$0\")\" && pwd)\n. ./env.sh\nannounce hello\n";
    let uri = project.uri("a.sh");
    project.client.change(&uri, json!([{ "text": text }]));
    let at = position(text, text.find("announce").unwrap() + 2);
    let finding = json!({ "range": { "start": at, "end": at } });
    let sourced = project.fixed("a.sh", text, &finding, "Source log.sh");
    assert!(sourced.contains(". ./env.sh\nsource "), "{sourced}");

    // Nor does a function, until it is called.
    let text = "#!/bin/bash\nset -e\nenter() { cd /srv; }\ngo() { enter; }\ngo\n. ./env.sh\nannounce hello\n";
    for (text, before) in [
        (text.to_owned(), "set -e\n\nsource "),
        (text.replace("\ngo\n", "\n"), ". ./env.sh\nsource "),
    ] {
        project.client.change(&uri, json!([{ "text": text }]));
        let at = position(&text, text.find("announce").unwrap() + 2);
        let finding = json!({ "range": { "start": at, "end": at } });
        let sourced = project.fixed("a.sh", &text, &finding, "Source log.sh");
        assert!(sourced.contains(before), "{sourced}");
    }
}

#[test]
fn scripts_that_part_are_reported_on_again() {
    let library = "#!/bin/bash\nanounce\n";
    let main = "#!/bin/bash\nannounce() { :; }\n. ./lib.sh\n";
    let mut project = Project::new(&[("lib.sh", library), ("main.sh", main)]);
    assert_eq!(project.findings("lib.sh").len(), 1);
    let (lib_uri, main_uri) = (project.uri("lib.sh"), project.uri("main.sh"));
    project.client.open(&main_uri, main);
    let text = main.replace(". ./lib.sh\n", "");
    project.client.change(&main_uri, json!([{ "text": text }]));
    while !project.client.diagnostics(&lib_uri, 1).is_empty() {}

    // Sourced again, by a file that is changed elsewhere.
    let document = json!({ "textDocument": { "uri": main_uri } });
    project.client.notify("textDocument/didClose", document);
    while project.client.diagnostics(&lib_uri, 1).is_empty() {}
    std::fs::write(
        project.folder.path().join("main.sh"),
        main.replace("announce", "anounce"),
    )
    .unwrap();
    let changes = json!({ "changes": [{ "uri": main_uri, "type": 2 }] });
    project
        .client
        .notify("workspace/didChangeWatchedFiles", changes);
    while !project.client.diagnostics(&lib_uri, 1).is_empty() {}
}

#[test]
fn a_search_that_stops_early_leaves_calls_alone() {
    let folder = TempDir::new().unwrap();
    let text = "#!/bin/bash\nannounce() { :; }\nanounce\n";
    let uri = uri(&folder.path().join("a.sh"));
    let settings = json!({ "shellcheckPath": "", "backgroundAnalysisMaxFiles": 0 });
    let mut client = Client::start(client::server(), Some(folder.path()), settings);
    client.open(&uri, text);
    client.diagnostics(&uri, 1);
    assert_eq!(client.diagnostics(&uri, 1), [Value::Null; 0]);
}

#[test]
fn a_local_variable_that_a_sourced_function_sets_has_values_unsaid() {
    let text = "#!/bin/bash\n. ./b.sh\nf() { local mode=fast; g; echo \"$mode\"; }\n";
    let mut project = Project::new(&[("a.sh", text), ("b.sh", "g() { mode=slow; }\n")]);
    let params = json!({
        "textDocument": { "uri": project.uri("a.sh") },
        "position": position(text, text.rfind("mode").unwrap() + 1),
    });
    let answer = project.client.request("textDocument/hover", params);
    assert!(!answer.to_string().contains("Set to"), "{answer}");
}
