//! An editor small enough for a test: it starts a language server and talks to it over a pipe.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

/// Long enough for a busy machine; a server that is working answers in milliseconds.
const PATIENCE: Duration = Duration::from_secs(30);

pub struct Client {
    server: Child,
    input: ChildStdin,
    messages: Receiver<Value>,
    notices: VecDeque<Value>,
    settings: Value,
    requests: i64,
    versions: HashMap<String, i64>,
}

/// The server under test: this crate's, or the one `BASH_LS_RS_SERVER` names.
pub fn server() -> Command {
    let command = std::env::var("BASH_LS_RS_SERVER")
        .unwrap_or_else(|_| concat!(env!("CARGO_BIN_EXE_bash-ls-rs"), " start").into());
    let mut words = command.split(' ');
    let mut command = Command::new(words.next().expect("splitting gives at least one word"));
    command.args(words);
    command
}

impl Client {
    /// Starts a server on `root`, with `settings` as the editor's own.
    pub fn start(mut command: Command, root: Option<&Path>, settings: Value) -> Self {
        let mut server = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");
        let input = server.stdin.take().expect("it is piped");
        let output = server.stdout.take().expect("it is piped");
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            while let Some(message) = read(&mut output) {
                if sender.send(message).is_err() {
                    return;
                }
            }
        });
        let mut client = Self {
            server,
            input,
            messages,
            notices: VecDeque::new(),
            settings,
            requests: 0,
            versions: HashMap::new(),
        };
        let root = root.map(uri);
        client.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": root,
                "capabilities": { "workspace": { "configuration": true } },
            }),
        );
        client.notify("initialized", json!({}));
        client
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let mut result = self
            .try_request(method, params)
            .unwrap_or_else(|error| panic!("{method} failed: {error}"));
        // Completions are a list, or an object that says there are more.
        if result.get("isIncomplete").is_some() {
            return result["items"].take();
        }
        result
    }

    /// The result, or the error the server gave instead.
    pub fn try_request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        self.requests += 1;
        let id = self.requests;
        self.send(json!({ "id": id, "method": method, "params": params }));
        loop {
            let message = self
                .receive()
                .unwrap_or_else(|| panic!("no answer to {method} {params}"));
            if message.get("method").is_none() && message["id"] == id {
                return match message.get("error") {
                    Some(error) => Err(error.clone()),
                    None => Ok(message["result"].clone()),
                };
            }
            self.notices.push_back(message);
        }
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "method": method, "params": params }));
    }

    pub fn open(&mut self, uri: &str, text: &str) {
        self.versions.insert(uri.into(), 1);
        let document =
            json!({ "uri": uri, "languageId": "shellscript", "version": 1, "text": text });
        self.notify("textDocument/didOpen", json!({ "textDocument": document }));
    }

    /// Changes an open document. `changes` are the protocol's own.
    pub fn change(&mut self, uri: &str, changes: Value) -> i64 {
        let version = self.versions.get_mut(uri).expect("the document is open");
        *version += 1;
        let version = *version;
        let document = json!({ "uri": uri, "version": version });
        self.notify(
            "textDocument/didChange",
            json!({ "textDocument": document, "contentChanges": changes }),
        );
        version
    }

    /// The next diagnostics for this version of a document.
    pub fn diagnostics(&mut self, uri: &str, version: i64) -> Vec<Value> {
        loop {
            let wanted = |message: &Value| {
                let params = &message["params"];
                message["method"] == "textDocument/publishDiagnostics"
                    && params["uri"] == uri
                    && params["version"] == version
            };
            if let Some(at) = self.notices.iter().position(wanted) {
                let message = self.notices.remove(at).expect("it was just found");
                return message["params"]["diagnostics"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
            }
            let message = self
                .receive()
                .unwrap_or_else(|| panic!("no diagnostics for version {version} of {uri}"));
            self.notices.push_back(message);
        }
    }

    /// The next message, after answering the server if it asked for settings.
    fn receive(&mut self) -> Option<Value> {
        loop {
            let message = self.messages.recv_timeout(PATIENCE).ok()?;
            let (Some(id), Some(method)) = (message.get("id"), message["method"].as_str()) else {
                return Some(message);
            };
            let result = if method == "workspace/configuration" {
                json!([self.settings])
            } else {
                Value::Null
            };
            self.send(json!({ "id": id, "result": result }));
        }
    }

    fn send(&mut self, mut message: Value) {
        message["jsonrpc"] = "2.0".into();
        let message = message.to_string();
        write!(
            self.input,
            "Content-Length: {}\r\n\r\n{message}",
            message.len()
        )
        .expect("the server is running");
        self.input.flush().expect("the server is running");
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

fn read(output: &mut impl BufRead) -> Option<Value> {
    let mut length = 0;
    loop {
        let mut header = String::new();
        if output.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length: ") {
            length = value.parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    output.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

pub fn uri(path: &Path) -> String {
    format!("file://{}", path.display())
}
