//! What goes beyond bash-language-server: meaning, calls, refactoring and moved files.

use std::process::Command;

use crate::client::{self, Client, uri};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Project {
    folder: TempDir,
    client: Client,
}

impl Project {
    fn new(files: &[(&str, &str)]) -> Self {
        let folder = TempDir::new().unwrap();
        for (name, text) in files {
            let path = folder.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let settings = json!({ "shellcheckPath": "", "backgroundAnalysisMaxFiles": 0 });
        let client = Client::start(client::server(), Some(folder.path()), settings);
        let mut project = Self { folder, client };
        for (name, text) in files {
            let uri = project.uri(name);
            project.client.open(&uri, text);
        }
        project
    }

    fn uri(&self, name: &str) -> String {
        uri(&self.folder.path().join(name))
    }

    fn ask(&mut self, method: &str, name: &str, more: Value) -> Value {
        let mut params = json!({ "textDocument": { "uri": self.uri(name) } });
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        self.client.request(method, params)
    }

    fn at(&mut self, method: &str, name: &str, line: usize, character: usize) -> Value {
        let position = json!({ "line": line, "character": character });
        let mut params = json!({ "position": position });
        if method == "textDocument/references" {
            params["context"] = json!({ "includeDeclaration": true });
        }
        self.ask(method, name, params)
    }
}

pub fn place(range: &Value) -> String {
    let at = |end: &str| format!("{}:{}", range[end]["line"], range[end]["character"]);
    format!("{}-{}", at("start"), at("end"))
}

pub fn places(items: &Value) -> Vec<String> {
    let items = items.as_array().unwrap().iter();
    items.map(|item| place(&item["range"])).collect()
}

pub fn position(text: &str, offset: usize) -> Value {
    let before = &text[..offset];
    json!({
        "line": before.matches('\n').count(),
        "character": before.rsplit('\n').next().unwrap().encode_utf16().count(),
    })
}

pub fn offset(text: &str, position: &Value) -> usize {
    let line = position["line"].as_u64().unwrap() as usize;
    let start: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
    let mut units = position["character"].as_u64().unwrap() as usize;
    let mut at = start;
    for character in text[start..].chars() {
        if units == 0 {
            break;
        }
        units -= character.len_utf16();
        at += character.len_utf8();
    }
    at
}

pub fn apply(text: &str, edits: &Value) -> String {
    let mut edits: Vec<_> = edits
        .as_array()
        .unwrap()
        .iter()
        .map(|edit| {
            let end = |end: &str| offset(text, &edit["range"][end]);
            (end("start"), end("end"), edit["newText"].as_str().unwrap())
        })
        .collect();
    edits.sort();
    let mut text = text.to_owned();
    for (start, end, new) in edits.into_iter().rev() {
        text.replace_range(start..end, new);
    }
    text
}

/// The actions offered where `«` and `»` are, and the script without those marks.
fn offered(marked: &str) -> (String, Vec<Value>) {
    let start = marked.find('«').unwrap();
    let text = marked.replacen('«', "", 1);
    let end = text.find('»').unwrap_or(start);
    let text = text.replacen('»', "", 1);
    let mut project = Project::new(&[("a.sh", &text)]);
    let range = json!({ "start": position(&text, start), "end": position(&text, end) });
    let actions = project.ask(
        "textDocument/codeAction",
        "a.sh",
        json!({ "range": range, "context": { "diagnostics": [] } }),
    );
    (text, actions.as_array().unwrap().clone())
}

fn run(script: &str) -> (Option<i32>, String) {
    let output = Command::new("bash")
        .args([
            "--noprofile",
            "--norc",
            "-c",
            script,
            "script",
            "one",
            "two words",
        ])
        .output()
        .unwrap();
    assert!(output.stderr.is_empty(), "{script}\n{output:?}");
    (
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
    )
}

/// The script after the action whose title starts with `title`, which must do what it did before.
fn after(marked: &str, title: &str) -> String {
    let (text, actions) = offered(marked);
    let action = actions
        .iter()
        .find(|action| action["title"].as_str().unwrap().starts_with(title))
        .unwrap_or_else(|| panic!("{title:?} is not offered in {marked}\n{actions:#?}"));
    let changes = action["edit"]["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 1);
    let changed = apply(&text, changes.values().next().unwrap());
    assert_eq!(run(&text), run(&changed), "{text}\nbecame\n{changed}");
    changed
}

fn is_offered(marked: &str, title: &str) -> bool {
    let (_, actions) = offered(marked);
    actions
        .iter()
        .any(|action| action["title"].as_str().unwrap().starts_with(title))
}

#[test]
fn a_value_is_extracted_into_a_variable() {
    let extract = |marked| after(marked, "Extract into variable");
    assert_eq!(
        extract("echo «\"a b\"» c\n"),
        "value=\"a b\"\necho \"$value\" c\n"
    );
    assert_eq!(
        extract("f() {\n  echo \"it is «$(echo 1  2)»x\"\n}\nf\n"),
        "f() {\n  local value=\"$(echo 1  2)\"\n  echo \"it is ${value}x\"\n}\nf\n"
    );
    assert_eq!(
        extract("echo pre«\"a  b\"»post\n"),
        "value=\"a  b\"\necho pre\"${value}\"post\n"
    );
    // What was split still is.
    assert_eq!(
        extract("x='a  b'\necho «$x»\n"),
        "x='a  b'\nvalue=$x\necho $value\n"
    );
    assert_eq!(
        extract("value=1; echo «two» $value\n"),
        "value=1; value2=two; echo \"$value2\" $value\n"
    );
}

#[test]
fn a_value_that_depends_on_where_it_is_is_not_extracted() {
    for marked in [
        "x=1 && echo «\"$x\"»\n",
        "while [ «\"$x\"» -lt 3 ]; do x=3; done\n",
        "echo «*.sh»\n",
        "echo «\"$@\"»\n",
        "«echo» a\n",
        "case a in «a») ;; esac\n",
        "[[ a =~ «a» ]]\n",
        "local «x»=1\n",
        "cat <<E\n«$x»\nE\n",
        // Expanded after something that changes it, or perhaps not at all.
        "a=1 b=«\"$a/x\"»\n",
        "echo \"${b:-«$(date)»}\"\n",
        "echo $((i++)) «\"$i\"»\n",
        "[[ -n $a && -n «$(date)» ]]\n",
        "if read -r x; [ -n «\"$x\"» ]; then :; fi\n",
        // An assignment has a status of its own.
        "#!/bin/bash\nset -eu\necho «\"$(false)\"»\n",
        "echo «\"$(false)\"»\n",
        "false; echo «\"failed\"» \"$?\"\n",
        "f() {\n  x=«$(false)»\n}\n",
        "f() {\n  echo «\"$(cat a)\"» &\n}\n",
        "die() { echo $?; }\nfalse\ndie «\"no\"»\n",
        // Several arguments.
        "echo «\"${@:1}\"»\n",
        "echo «\"${@}\"»\n",
        // Where quotes or variables mean something else.
        "for i in {1..«3»}; do :; done\n",
        "echo $((«1» + 2))\n",
        "echo \"${x:«1»:2}\"\n",
        "(( x > «3» ))\n",
        "#!/bin/ksh\necho «a»\n",
    ] {
        assert!(!is_offered(marked, "Extract into variable"), "{marked}");
    }
}

#[test]
fn commands_are_extracted_into_a_function() {
    let extract = |marked| after(marked, "Extract into function");
    assert_eq!(
        extract("#!/bin/bash\n# About.\nx=1\n«echo $x\necho b»\necho c\n"),
        "#!/bin/bash\n# About.\nx=1\nextracted() {\n  echo $x\n  echo b\n}\n\nextracted\necho c\n"
    );
    // A function sees what its caller declared, and is given what its caller was.
    assert_eq!(
        extract(
            "# Greets.\ngreet() {\n    local name=$1\n    if true; then\n        «echo \"$name\"\n        echo \"$2\"»\n    fi\n}\ngreet a b\n"
        ),
        "extracted() {\n    echo \"$name\"\n    echo \"$2\"\n}\n\n# Greets.\ngreet() {\n    local name=$1\n    if true; then\n        extracted \"$@\"\n    fi\n}\ngreet a b\n"
    );
    // As a script in a YAML file reaches the server.
    assert_eq!(
        extract("\n    echo a\n    «if true; then\n      echo b\n    fi»\n"),
        "\n    echo a\n    extracted() {\n      if true; then\n        echo b\n      fi\n    }\n\n    extracted\n"
    );
    assert_eq!(
        extract("f() {\n  «for a; do echo \"$a\"; done»\n}\nf 1 2\n"),
        "extracted() {\n  for a; do echo \"$a\"; done\n}\n\nf() {\n  extracted \"$@\"\n}\nf 1 2\n"
    );
    // Text over several lines keeps its layout.
    let changed = extract("if true; then\n  «cat <<E\n  hi\nE»\nfi\n");
    assert!(changed.contains("  hi\nE\n}"), "{changed}");
}

#[test]
fn commands_that_need_their_place_are_not_extracted() {
    for marked in [
        "f() {\n  «return 1»\n}\n",
        "f() {\n  «local x=1»\n  echo $x\n}\n",
        "for i in 1; do\n  «break»\ndone\n",
        "f() {\n  «shift»\n}\n",
        "«echo a\nec»ho b\n",
        "if «true»; then a; fi\n",
        "false\n«echo $?»\n",
        "«false | true»\necho \"${PIPESTATUS[0]}\"\n",
        "«. ./a.sh»\n",
        "#!/bin/bash\nset -e\n«[ -n \"$x\" ] && echo a»\necho b\n",
        "f() {\n  «command shift»\n}\n",
        "f() {\n  «builtin local x=1»\n}\n",
        "while :; do\n  «for i in 1; do break 2; done»\ndone\n",
        "trap 'echo err' ERR\n«false»\n",
        "f() {\n  local x=1\n  «unset x»\n}\n",
    ] {
        assert!(!is_offered(marked, "Extract into function"), "{marked}");
    }
    let looped = "«for i in 1 2; do\n  break\ndone»\n";
    assert!(is_offered(looped, "Extract into function"));
}

#[test]
fn a_variable_set_once_is_inlined() {
    assert_eq!(
        after(
            "f() {\n  local dir=/tmp/a\n  echo \"«$dir/b\" ${dir}c\n}\nf\n",
            "Inline"
        ),
        "f() {\n  echo \"/tmp/a/b\" /tmp/ac\n}\nf\n"
    );
    for marked in [
        "«x=1\nx=2\necho $x\n",
        "«x='a b'\necho $x\n",
        "«x=$(date)\necho $x\n",
        "echo $x\n«x=1\n",
        "if a; then «x=1; fi\necho $x\n",
        "«x=1\necho ${x:-2}\n",
        "export «x=1\necho $x\n",
        "«x=1\n",
        "show() { echo $x; }\n«x=1\necho $x\nshow\n",
        "show() { echo $x; }\nf() {\n  «local x=1\n  echo $x\n  show\n}\n",
        "«x=1\ntrap 'echo $x' EXIT\necho $x\n",
        "«PATH=/bin\necho $PATH\n",
        "false\n«x=5\necho $? $x\n",
        "«x=5 &\necho $x\n",
        "false\n«x=5\n# Note.\necho $? $x\n",
        "if a; then\n  «x=1\nelse\n  echo $x\nfi\n",
        "IFS=,\n«list=a,b\necho $list\n",
        "«n=2\necho $n>a\n",
        "«v=1\necho {$v..3}\n",
        "«v=time\n$v echo\n",
    ] {
        assert!(!is_offered(marked, "Inline"), "{marked}");
    }
}

#[test]
fn an_if_is_inverted() {
    assert_eq!(
        after(
            "if [ a = «b ]; then\n  echo yes\nelse\n  echo no\nfi\n",
            "Invert"
        ),
        "if ! [ a = b ]; then\n  echo no\nelse\n  echo yes\nfi\n"
    );
    assert_eq!(
        after("«if ! false; then echo yes; else echo no; fi\n", "Invert"),
        "if false; then echo no; else echo yes; fi\n"
    );
    assert!(!is_offered(
        "«if a; then b; elif c; then d; else e; fi\n",
        "Invert"
    ));
    assert!(!is_offered("«if a && b; then c; else d; fi\n", "Invert"));
    assert!(!is_offered(
        "f() {\n  «if a; then b; else return; fi\n}\n",
        "Invert"
    ));
    assert!(!is_offered(
        "die() { exit $?; }\n«if a; then b; else die; fi\n",
        "Invert"
    ));
}

#[test]
fn older_ways_of_writing_are_replaced() {
    assert_eq!(
        after("echo `«echo a`\n", "Replace backticks"),
        "echo $(echo a)\n"
    );
    assert_eq!(
        after("[ \"$1\" = «one ] && echo a\n", "Replace `[`"),
        "[[ \"$1\" = one ]] && echo a\n"
    );
    for test in [
        "[ a = «$x ]\n",
        "[ a -a «b ]\n",
        "[ -n «$x ]\n",
        "[ -e «host[s] ]\n",
        "[ \"$x\" -eq «0 ]\n",
        "[ «-n ]\n",
        "[ «\"$@\" ]\n",
    ] {
        assert!(!is_offered(test, "Replace `[`"), "{test}");
    }
    assert_eq!(
        after("echo «`(echo a)`\n", "Replace backticks"),
        "echo $( (echo a))\n"
    );
    assert!(!is_offered(
        "echo «`case a in a) echo q;; esac`\n",
        "Replace backticks"
    ));
    assert!(!is_offered("#!/bin/ksh\nfunction «f { :; }\n", "Write as"));
    assert!(!is_offered(
        "f() {\n  «local x=$(echo \"$x\")\n}\n",
        "Split"
    ));
    assert!(!is_offered(
        "f() {\n  false\n  «local x=$(echo $?)\n}\n",
        "Split"
    ));
    assert!(!is_offered(
        "g() { echo $x; }\nf() {\n  «local x=$(g)\n}\n",
        "Split"
    ));
    assert!(!is_offered("#!/bin/sh\n[ a = «b ]\n", "Replace `[`"));
    assert_eq!(
        after("function «f {\n  echo a\n}\nf\n", "Write as"),
        "f() {\n  echo a\n}\nf\n"
    );
    assert_eq!(
        after("echo \"«$HOME/b\"\n", "Add braces"),
        "echo \"${HOME}/b\"\n"
    );
    assert_eq!(
        after(
            "f() {\n  «local x=$(echo a)\n  echo \"$x\"\n}\nf\n",
            "Split"
        ),
        "f() {\n  local x\n  x=$(echo a)\n  echo \"$x\"\n}\nf\n"
    );
    assert_eq!(
        after("«export x=$(echo a)\necho \"$x\"\n", "Split"),
        "x=$(echo a)\nexport x\necho \"$x\"\n"
    );
}

const LIBRARY: &str = "# Greets someone.\ngreet() {\n  local name=$1 with=${2:-hello}\n  shift 2\n  say \"$with\" \"$name\" \"$@\"\n}\nsay() { echo \"$@\"; }\n";
const MAIN: &str = "source ./lib/a.sh\nmain() {\n  greet you \"$x\" more\n}\nmain\ngreet \n";

fn library() -> Project {
    Project::new(&[("lib/a.sh", LIBRARY), ("main.sh", MAIN)])
}

#[test]
fn a_call_shows_what_it_is_giving() {
    let mut project = library();
    let help = project.at("textDocument/signatureHelp", "main.sh", 5, 6);
    let signature = &help["signatures"][0];
    assert_eq!(signature["label"], "greet name [with] [@…]");
    assert_eq!(signature["parameters"][1]["label"], json!([11, 17]));
    assert_eq!(signature["documentation"]["value"], "Greets someone.");
    assert_eq!(help["activeParameter"], 0);
    let later = project.at("textDocument/signatureHelp", "main.sh", 2, 14);
    assert_eq!(later["activeParameter"], 1);

    let range =
        json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 9, "character": 0 } });
    let hints = project.ask(
        "textDocument/inlayHint",
        "main.sh",
        json!({ "range": range }),
    );
    let labels: Vec<_> = hints
        .as_array()
        .unwrap()
        .iter()
        .map(|hint| (hint["label"].clone(), hint["position"]["character"].clone()))
        .collect();
    assert_eq!(
        labels,
        [(json!("name:"), json!(8)), (json!("with:"), json!(12))]
    );
}

#[test]
fn calls_are_followed_both_ways() {
    let mut project = library();
    let items = project.at("textDocument/prepareCallHierarchy", "main.sh", 2, 3);
    let greet = &items[0];
    assert_eq!(greet["name"], "greet");
    assert_eq!(greet["uri"], project.uri("lib/a.sh"));

    let callers = project
        .client
        .request("callHierarchy/incomingCalls", json!({ "item": greet }));
    let names: Vec<_> = callers
        .as_array()
        .unwrap()
        .iter()
        .map(|call| call["from"]["name"].clone())
        .collect();
    assert_eq!(names, ["main", "main.sh"]);

    let called = project
        .client
        .request("callHierarchy/outgoingCalls", json!({ "item": greet }));
    assert_eq!(called.as_array().unwrap().len(), 1);
    assert_eq!(called[0]["to"]["name"], "say");
}

#[test]
fn references_are_to_one_variable_and_not_to_its_name() {
    let text = "x=1\nf() {\n  local x=2\n  echo $x\n}\necho $x\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let outer = project.at("textDocument/references", "a.sh", 5, 6);
    assert_eq!(places(&outer), ["0:0-0:1", "5:6-5:7"]);
    let inner = project.at("textDocument/documentHighlight", "a.sh", 3, 8);
    assert_eq!(places(&inner), ["2:8-2:9", "3:8-3:9"]);
    assert_eq!(inner[0]["kind"], 3);
    assert_eq!(inner[1]["kind"], 2);
    let uses = project.ask(
        "textDocument/references",
        "a.sh",
        json!({ "position": { "line": 5, "character": 6 }, "context": { "includeDeclaration": false } }),
    );
    assert_eq!(places(&uses), ["5:6-5:7"]);
}

#[test]
fn references_include_what_is_above_the_declaration() {
    let text = "main() {\n  helper\n}\nhelper() { :; }\nhelper\nmain\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let all = ["1:2-1:8", "3:0-3:6", "4:0-4:6"];
    for (line, character) in [(1, 3), (3, 3), (4, 3)] {
        let found = project.at("textDocument/references", "a.sh", line, character);
        assert_eq!(places(&found), all);
    }
    let mut sourcing = Project::new(&[
        ("main.sh", "log() { :; }\n. ./lib.sh\n"),
        ("lib.sh", "log hi\n"),
    ]);
    let found = sourcing.at("textDocument/references", "main.sh", 0, 1);
    assert_eq!(places(&found), ["0:0-0:3", "0:0-0:3"]);
    let items = project.at("textDocument/prepareCallHierarchy", "a.sh", 3, 3);
    let callers = project
        .client
        .request("callHierarchy/incomingCalls", json!({ "item": items[0] }));
    assert_eq!(callers.as_array().unwrap().len(), 2);
}

/// What renaming the name at a place in `main.sh` edits in each script.
fn renamed(scripts: &[(&str, &str)], line: usize, character: usize) -> Vec<Vec<String>> {
    let mut project = Project::new(scripts);
    let edit = project.ask(
        "textDocument/rename",
        "main.sh",
        json!({ "position": { "line": line, "character": character }, "newName": "other" }),
    );
    let edits = scripts.iter().map(|(name, _)| {
        let edits = &edit["changes"][project.uri(name)];
        let mut edits = if edits.is_null() {
            Vec::new()
        } else {
            places(edits)
        };
        edits.sort();
        edits
    });
    edits.collect()
}

#[cfg(unix)]
#[test]
fn a_sourced_device_is_not_read() {
    let edits = renamed(&[("main.sh", ". /dev/stdin\nf() { :; }\nf\n")], 1, 0);
    assert_eq!(edits, [["1:0-1:1", "2:0-2:1"]]);
}

#[test]
fn renaming_a_function_reaches_those_above_that_call_it() {
    let main = "main() {\n  helper\n}\n# main\nhelper() { :; }\nmain\n";
    for (line, character) in [(4, 1), (1, 3)] {
        let edits = renamed(&[("main.sh", main)], line, character);
        assert_eq!(edits, [["1:2-1:8", "4:0-4:6"]]);
    }
}

#[test]
fn renaming_from_a_call_above_the_function_reaches_every_call() {
    let main = "end() { h; }\ntrap end EXIT\nmain() { h; }\nh() { :; }\nmain\n";
    let edits = renamed(&[("main.sh", main)], 2, 9);
    assert_eq!(edits, [["0:8-0:9", "2:9-2:10", "3:0-3:1"]]);
}

#[test]
fn renaming_a_function_leaves_calls_that_may_run_before_it() {
    // `f` runs above the function, which is named after a program, or might.
    for above in [
        "f",
        "time f",
        "eval f",
        "\"f\"",
        "eval \"f; g\"",
        "trap 'f' EXIT",
        "g() { f; }; g",
        "run() { \"$@\"; }; run f",
        "x=$(f)",
        ". ./lib.sh",
        "g() { . ./lib.sh; }; g",
    ] {
        let main = format!("f() {{ ls; }}\n{above}\nls() {{ :; }}\nls\n");
        let edits = renamed(&[("main.sh", &main), ("lib.sh", "f\n")], 2, 0);
        assert_eq!(edits[0], ["2:0-2:2", "3:0-3:2"], "{above}");
    }
    // The function may not be there, or not be the only one.
    for definition in [
        "[ -n \"$x\" ] || ls() { :; }",
        "if x; then ls() { :; }; fi",
        "g() { ls() { :; }; }",
        "ls() { :; }; ls() { x; }",
    ] {
        let main = format!("f() {{ ls; }}\n{definition}\nf\n");
        let edits = renamed(&[("main.sh", &main)], 1, definition.find("ls").unwrap());
        assert!(!edits[0].is_empty(), "{definition}");
        assert!(!edits[0].contains(&"0:6-0:8".into()), "{definition}");
    }
}

#[test]
fn a_new_name_is_new_to_every_script_it_runs_with() {
    let mut project = Project::new(&[
        ("lib.sh", "extracted() { :; }\n"),
        ("main.sh", ". ./lib.sh\necho a\n"),
    ]);
    let range =
        json!({ "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 6 } });
    let actions = project.ask(
        "textDocument/codeAction",
        "main.sh",
        json!({ "range": range, "context": { "diagnostics": [] } }),
    );
    let text = actions.to_string();
    assert!(text.contains("extracted2() {"), "{text}");
}

#[test]
fn commands_are_coloured_by_what_they_run() {
    let text = "f() { :; }\nreadonly R=1\nf \"$1\" $R\nnot-a-command\nread -r é; echo \"é$é\"\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let tokens = project.ask("textDocument/semanticTokens/full", "a.sh", json!({}));
    let numbers: Vec<u64> = tokens["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|number| number.as_u64().unwrap())
        .collect();
    let (mut line, mut character) = (0, 0);
    let mut found = Vec::new();
    for token in numbers.chunks(5) {
        line += token[0];
        character = if token[0] == 0 { character } else { 0 } + token[1];
        found.push((line, character, token[2], token[3], token[4]));
    }
    assert_eq!(
        found[..7],
        [
            (0, 0, 1, 0, 1),
            (0, 6, 1, 0, 4),
            (1, 9, 1, 1, 3),
            (2, 0, 1, 0, 0),
            (2, 4, 1, 2, 0),
            (2, 8, 1, 1, 0),
            (4, 0, 4, 0, 4),
        ],
        "{found:?}"
    );
}

#[test]
fn moving_a_script_changes_what_sources_it() {
    let files = [
        (
            "main.sh",
            ". ./lib/a.sh\n. \"$(dirname \"$0\")/lib/a.sh\"\n. lib/b.sh\n",
        ),
        ("lib/a.sh", "source ../lib/b.sh\n"),
        ("lib/b.sh", ""),
    ];
    let mut project = Project::new(&files);
    let links = project.ask("textDocument/documentLink", "main.sh", json!({}));
    assert_eq!(places(&links)[0], "0:2-0:12");
    assert_eq!(links[0]["target"], project.uri("lib/a.sh"));

    let files = json!([{ "oldUri": project.uri("lib/a.sh"), "newUri": project.uri("tools/c.sh") }]);
    let edit = project
        .client
        .request("workspace/willRenameFiles", json!({ "files": files }));
    let changes = |name: &str| edit["changes"][project.uri(name)].clone();
    assert_eq!(
        apply(
            ". ./lib/a.sh\n. \"$(dirname \"$0\")/lib/a.sh\"\n. lib/b.sh\n",
            &changes("main.sh")
        ),
        ". ./tools/c.sh\n. \"$(dirname \"$0\")/tools/c.sh\"\n. lib/b.sh\n"
    );
    assert!(changes("lib/a.sh").is_null(), "{edit}");

    let files = json!([{ "oldUri": project.uri("lib"), "newUri": project.uri("a b") }]);
    let edit = project
        .client
        .request("workspace/willRenameFiles", json!({ "files": files }));
    let edits = &edit["changes"][project.uri("main.sh")];
    assert_eq!(edits[2]["newText"], "\"a b/b.sh\"");
}

/// What `text`, in the file `name`, becomes when `old` moves to `new`.
fn after_move(files: &[(&str, &str)], name: &str, old: &str, new: &str) -> String {
    let mut project = Project::new(files);
    let moved = json!([{ "oldUri": project.uri(old), "newUri": project.uri(new) }]);
    let edit = project
        .client
        .request("workspace/willRenameFiles", json!({ "files": moved }));
    let text = files.iter().find(|file| file.0 == name).unwrap().1;
    let edits = &edit["changes"][project.uri(name)];
    if edits.is_null() {
        return text.to_owned();
    }
    apply(text, edits)
}

#[test]
fn a_path_is_changed_however_it_is_written() {
    let sources = "here=$(cd \"$(dirname \"$0\")\" && pwd)\n. \"$here\"/lib/a.sh\n. $here/lib/a.sh\n. \"$(dirname \"$0\")\"/lib/a.sh\n# shellcheck source=lib/a.sh\n. \"$X\"\n";
    assert_eq!(
        after_move(
            &[("main.sh", sources), ("lib/a.sh", "")],
            "main.sh",
            "lib/a.sh",
            "tools/c.sh"
        ),
        sources.replace("lib/a.sh", "tools/c.sh")
    );
    // Its own folder moves with a script; what else a variable holds does not.
    assert_eq!(
        after_move(
            &[("main.sh", sources), ("lib/a.sh", "")],
            "main.sh",
            "main.sh",
            "bin/main.sh"
        ),
        sources
            .replace("/lib/a.sh", "/../lib/a.sh")
            .replace("=lib/a.sh", "=../lib/a.sh")
    );
    let root = "ROOT=$(git rev-parse --show-toplevel)\n. \"$ROOT/lib/a.sh\"\n";
    assert_eq!(
        after_move(
            &[("main.sh", root), ("lib/a.sh", "")],
            "main.sh",
            "main.sh",
            "bin/main.sh"
        ),
        root
    );
    let both = "# shellcheck source=lib/a.sh\n. ./lib/a.sh\n";
    assert_eq!(
        after_move(
            &[("main.sh", both), ("lib/a.sh", "")],
            "main.sh",
            "lib/a.sh",
            "tools/c.sh"
        ),
        both.replace("lib/a.sh", "tools/c.sh")
    );
    // In a sourced script `$0` is the one that sources it.
    let sourced = ". \"$(dirname \"$0\")/b.sh\"\n";
    assert_eq!(
        after_move(
            &[("main.sh", ". ./a.sh\n"), ("a.sh", sourced), ("b.sh", "")],
            "a.sh",
            "a.sh",
            "lib/a.sh"
        ),
        sourced
    );
    // A name without a slash would be looked for on the `PATH`.
    assert_eq!(
        after_move(
            &[("main.sh", ". lib/a.sh\n"), ("lib/a.sh", "")],
            "main.sh",
            "lib/a.sh",
            "a.sh"
        ),
        ". ./a.sh\n"
    );
    assert_eq!(
        after_move(
            &[
                ("t/x.bats", "load helper\nload ./helper\n"),
                ("t/helper.bash", "")
            ],
            "t/x.bats",
            "t/helper.bash",
            "t/lib/help.bash"
        ),
        "load lib/help\nload ./lib/help\n"
    );
}

#[test]
fn a_source_is_found_again_once_its_file_has_moved() {
    let mut project = Project::new(&[("main.sh", ". ./tools/c.sh\n"), ("lib/a.sh", "")]);
    let links = project.ask("textDocument/documentLink", "main.sh", json!({}));
    assert!(places(&links).is_empty(), "{links}");
    let path = |name: &str| project.folder.path().join(name);
    std::fs::create_dir(path("tools")).unwrap();
    std::fs::rename(path("lib/a.sh"), path("tools/c.sh")).unwrap();
    let changes = json!([
        { "uri": project.uri("lib/a.sh"), "type": 3 },
        { "uri": project.uri("tools/c.sh"), "type": 1 },
    ]);
    project.client.notify(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": changes }),
    );
    let links = project.ask("textDocument/documentLink", "main.sh", json!({}));
    assert_eq!(links[0]["target"], project.uri("tools/c.sh"));
}

#[test]
fn a_script_changed_elsewhere_is_read_again() {
    let mut project = library();
    let library = project.uri("lib/a.sh");
    project.client.notify(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": library } }),
    );
    std::fs::write(
        project.folder.path().join("lib/a.sh"),
        "\n\ngreet() { :; }\n. ./new.sh\n",
    )
    .unwrap();
    std::fs::write(project.folder.path().join("lib/new.sh"), "more() { :; }\n").unwrap();
    project.client.notify(
        "workspace/didChangeWatchedFiles",
        json!({ "changes": [{ "uri": library, "type": 2 }] }),
    );
    let found = project.at("textDocument/definition", "main.sh", 2, 3);
    assert_eq!(places(&found), ["2:0-2:14"]);
    let symbols = project
        .client
        .request("workspace/symbol", json!({ "query": "more" }));
    assert_eq!(symbols[0]["name"], "more");
}

#[test]
fn a_sourced_file_with_any_name_is_read_when_it_comes_back() {
    let mut project = Project::new(&[("main.sh", ". ./lib\ngreet\n"), ("other.sh", "")]);
    let library = project.folder.path().join("lib");
    let other = project.uri("other.sh");
    for text in [Some("greet() { :; }\n"), None, Some("greet() { :; }\n")] {
        match text {
            Some(text) => std::fs::write(&library, text).unwrap(),
            None => std::fs::remove_file(&library).unwrap(),
        }
        project.client.notify(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": [{ "uri": other, "type": 1 }] }),
        );
        let found = project.at("textDocument/definition", "main.sh", 1, 1);
        let count = found.as_array().map_or(0, Vec::len);
        assert_eq!(count, usize::from(text.is_some()), "{text:?}");
    }
}

#[test]
fn formatting_a_selection_leaves_the_rest() {
    let shfmt = Command::new("shfmt").arg("--version").output();
    if shfmt.is_err() {
        assert!(std::env::var_os("CI").is_none(), "CI has no shfmt");
        return;
    }
    let text = "if a; then\nb\nfi\necho   c\necho   d\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let range =
        json!({ "start": { "line": 3, "character": 0 }, "end": { "line": 3, "character": 4 } });
    let edits = project.ask(
        "textDocument/rangeFormatting",
        "a.sh",
        json!({ "range": range, "options": { "tabSize": 2, "insertSpaces": true } }),
    );
    let changed = apply(text, &edits);
    assert!(
        changed == text || changed == "if a; then\nb\nfi\necho c\necho   d\n",
        "{changed}"
    );
    assert_ne!(changed, text);

    // Joined and split lines make sense only together.
    let text = "if a\nthen\nb; c\nfi\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let range =
        json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 4 } });
    let edits = project.ask(
        "textDocument/rangeFormatting",
        "a.sh",
        json!({ "range": range, "options": { "tabSize": 2, "insertSpaces": true } }),
    );
    assert_eq!(apply(text, &edits), text);

    // A lone carriage return does not end a line.
    let text = "printf 'a\rb'\necho   d\n";
    let mut project = Project::new(&[("a.sh", text)]);
    let range =
        json!({ "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 4 } });
    let edits = project.ask(
        "textDocument/rangeFormatting",
        "a.sh",
        json!({ "range": range, "options": { "tabSize": 2, "insertSpaces": true } }),
    );
    assert_eq!(edits[0]["newText"], "echo d\n");
}

const RELEASE: &str = r#"#!/usr/bin/env bash
#MISE description="Release"
#USAGE arg "<version>" help="patch, minor or major"
#USAGE flag "--dry-run" help="Change nothing"
source "$MISE_PROJECT_ROOT/scripts/common"
source scripts/other
announce "$usage_version"
echo "$usage_"
"#;

#[test]
fn a_mise_task_knows_its_arguments_and_what_it_sources() {
    let mut project = Project::new(&[
        ("site/mise-tasks/release", RELEASE),
        ("site/scripts/common", "announce() { echo \"$1\"; }\n"),
        ("site/scripts/other", "other=1\n"),
    ]);
    let task = "site/mise-tasks/release";

    let hover = project.at("textDocument/hover", task, 6, 14);
    let text = hover["contents"]["value"].as_str().unwrap();
    assert!(
        text.contains("**usage_version** - *defined on line 3*"),
        "{text}"
    );
    assert!(text.contains("help=\"patch, minor or major\""), "{text}");

    let declared = project.at("textDocument/definition", task, 6, 14);
    assert_eq!(place(&declared[0]["range"]), "2:0-2:51");
    for (line, target) in [(4, "site/scripts/common"), (5, "site/scripts/other")] {
        let found = project.at("textDocument/definition", task, line, 10);
        assert_eq!(found[0]["uri"], project.uri(target));
    }

    let completions = project.at("textDocument/completion", task, 7, 13);
    let labels: Vec<_> = (completions.as_array().unwrap().iter())
        .map(|item| item["label"].as_str().unwrap())
        .filter(|label| label.starts_with("usage_"))
        .collect();
    assert_eq!(labels, ["usage_version", "usage_dry_run"]);

    let files = json!({ "files": [{
        "oldUri": project.uri("site/scripts/other"),
        "newUri": project.uri("site/scripts/another"),
    }] });
    let moved = project.client.request("workspace/willRenameFiles", files);
    let edits = &moved["changes"][project.uri(task)];
    assert_eq!(edits[0]["newText"], "scripts/another", "{moved}");

    // Its name comes from the `#USAGE` line, so changing it here alone would break the task.
    let rename = json!({ "position": { "line": 6, "character": 14 }, "newName": "usage_release" });
    assert_eq!(
        project.ask("textDocument/rename", task, rename),
        Value::Null
    );
}

/// Waits until this many functions called `announce` are known.
fn wait_for(client: &mut Client, count: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let found = client.request("workspace/symbol", json!({ "query": "announce" }));
        if found.as_array().map_or(0, Vec::len) == count {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{found}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn a_task_that_was_never_opened_is_searched_with_what_it_sources() {
    let folder = TempDir::new().unwrap();
    for (name, text) in [
        ("lib", "announce() { :; }\n"),
        (
            "mise-tasks/a",
            "#!/usr/bin/env bash\nsource \"$MISE_PROJECT_ROOT/lib\"\nannounce\n",
        ),
    ] {
        let path = folder.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let settings = json!({ "shellcheckPath": "" });
    let mut client = Client::start(client::server(), Some(folder.path()), settings);
    wait_for(&mut client, 1);
}

#[test]
fn what_a_deleted_task_sourced_is_forgotten() {
    let mut project = Project::new(&[]);
    let folder = project.folder.path().to_owned();
    std::fs::create_dir(folder.join("mise-tasks")).unwrap();
    std::fs::write(folder.join("lib"), "announce() { :; }\n").unwrap();
    let task = folder.join("mise-tasks/a");
    std::fs::write(&task, "#!/bin/sh\n. ../lib\n").unwrap();
    let settings = json!({ "shellcheckPath": "" });
    project.client = Client::start(client::server(), Some(&folder), settings);
    wait_for(&mut project.client, 1);
    std::fs::remove_file(&task).unwrap();
    std::fs::write(folder.join("new.sh"), "").unwrap();
    let changes = json!({ "changes": [
        { "uri": uri(&task), "type": 3 },
        { "uri": uri(&folder.join("new.sh")), "type": 1 },
    ] });
    project
        .client
        .notify("workspace/didChangeWatchedFiles", changes);
    wait_for(&mut project.client, 0);
}
