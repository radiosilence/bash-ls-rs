//! The protocol: one loop that owns every script and answers from memory.
//!
//! Parsing a script takes well under a millisecond, so it happens in the loop and no answer is
//! ever about an older text. What takes longer (ShellCheck, shfmt, manual pages, looking through
//! the workspace) runs on threads of its own, which reply for themselves or send the loop an event.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender, select, unbounded};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::*;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::commands::Commands;
use crate::completion::{self, Data, Source};
use crate::config::{Config, Layers, LogLevel, SECTION};
use crate::declarations::{self, Kind, Symbol};
use crate::discovery::Pattern;
use crate::document::{Document, Span};
use crate::shellcheck::{self, Finding, Linted, Linter, Reported, Settings};
use crate::words::{self, Manual, Programs};
use crate::workspace::{self, Origin, Workspace};
use crate::{
    assists, checks,
    functions::Functions,
    inputs,
    mise::{self, Task, Tasks},
    navigation, rename, shebang, shfmt, sourcing, structure, syntax, tasks, tokens, values,
};

enum Event {
    Linted(Linted),
    /// A script found in the workspace.
    Found {
        search: usize,
        uri: Url,
        read: Box<workspace::Read>,
    },
    /// Every script a finished search found.
    Searched {
        search: usize,
        found: HashSet<Url>,
        /// Whether there are no others.
        is_all: bool,
    },
}

/// Whether a script is for a shell enough like bash. The others differ too much in what a word turns
/// into and what is local.
fn is_plain_shell(shell: &str) -> bool {
    matches!(shell, "bash" | "sh" | "dash" | "ash" | "busybox")
}

fn title(action: &CodeActionOrCommand) -> &str {
    match action {
        CodeActionOrCommand::CodeAction(action) => &action.title,
        CodeActionOrCommand::Command(command) => &command.title,
    }
}

/// Sets how much is logged, once the configuration says.
pub type SetLevel = Box<dyn Fn(LogLevel)>;

/// The endings of the files the editor is asked to watch.
const WATCHED: [&str; 5] = ["sh", "bash", "inc", "command", "bats"];

pub fn run(connection: Connection, set_level: SetLevel) -> Result<()> {
    let (id, params) = connection.initialize_start()?;
    let params: InitializeParams =
        serde_json::from_value(params).context("reading the initialize request")?;
    let result = InitializeResult {
        capabilities: capabilities(),
        server_info: Some(ServerInfo {
            name: env!("CARGO_PKG_NAME").into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
    };
    connection.initialize_finish(id, serde_json::to_value(result)?)?;

    let (events, happened) = unbounded();
    let mut server = Server::new(&params, connection.sender.clone(), events, set_level);
    server.start(params.initialization_options.unwrap_or_default());
    server.serve(&connection, &happened)
}

fn capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncKind::INCREMENTAL.into()),
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            trigger_characters: Some(["$", "{", "-", "/"].map(str::to_owned).into()),
            ..CompletionOptions::default()
        }),
        hover_provider: Some(true.into()),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(
            CodeActionOptions {
                code_action_kinds: Some(vec![
                    CodeActionKind::QUICKFIX,
                    CodeActionKind::REFACTOR_EXTRACT,
                    CodeActionKind::REFACTOR_INLINE,
                    CodeActionKind::REFACTOR_REWRITE,
                    CodeActionKind::new(shellcheck::FIX_ALL),
                ]),
                ..Default::default()
            }
            .into(),
        ),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        })),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: Some(OneOf::Left(true)),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec![" ".into()]),
            ..SignatureHelpOptions::default()
        }),
        inlay_hint_provider: Some(OneOf::Left(true)),
        folding_range_provider: Some(true.into()),
        selection_range_provider: Some(true.into()),
        call_hierarchy_provider: Some(true.into()),
        document_link_provider: Some(DocumentLinkOptions {
            resolve_provider: None,
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        semantic_tokens_provider: Some(
            SemanticTokensOptions {
                legend: tokens::legend(),
                range: Some(true),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                ..SemanticTokensOptions::default()
            }
            .into(),
        ),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: None,
            file_operations: Some(WorkspaceFileOperationsServerCapabilities {
                will_rename: Some(FileOperationRegistrationOptions {
                    filters: vec![FileOperationFilter {
                        scheme: Some("file".into()),
                        pattern: FileOperationPattern {
                            glob: "**/*".into(),
                            ..FileOperationPattern::default()
                        },
                    }],
                }),
                ..WorkspaceFileOperationsServerCapabilities::default()
            }),
        }),
        ..ServerCapabilities::default()
    }
}

struct Server {
    client: Sender<Message>,
    events: Sender<Event>,
    set_level: SetLevel,
    /// What the client can do.
    pulls_configuration: bool,
    registers_configuration: bool,
    registers_watchers: bool,
    snippets: bool,
    nests_symbols: bool,

    layers: Layers,
    config: Config,
    /// Whether the client's own settings have arrived. Nothing is linted before, since the wrong
    /// program or arguments would report what the right ones do not.
    configured: bool,

    workspace: Workspace,
    /// The version of each script open in the editor.
    open: HashMap<Url, i32>,
    linter: Option<Linter>,
    /// What ShellCheck last said of each open script, and which version of it.
    findings: HashMap<Url, (i32, Vec<Finding>)>,
    /// Whether a look through the workspace has finished, so that every script is known.
    searched: bool,
    /// What was last reported about each open script, whose actions the editor may ask for.
    reported: HashMap<Url, Vec<Reported>>,
    /// The latest search of the workspace. An earlier one stops when it sees it is not.
    search: Arc<AtomicUsize>,
    programs: Arc<Programs>,
    commands: Commands,
    manual: Arc<Manual>,
    /// Requests sent to the client that ask for its settings.
    asked: HashSet<RequestId>,
    requests: i32,
}

impl Server {
    fn new(
        params: &InitializeParams,
        client: Sender<Message>,
        events: Sender<Event>,
        set_level: SetLevel,
    ) -> Self {
        let abilities = &params.capabilities;
        let configuration = abilities.workspace.as_ref();
        let folder = params
            .workspace_folders
            .iter()
            .flatten()
            .next()
            .map(|folder| folder.uri.clone());
        #[expect(deprecated, reason = "older clients send only this")]
        let root = folder.or_else(|| params.root_uri.clone());
        Self {
            client,
            events,
            set_level,
            pulls_configuration: configuration
                .and_then(|able| able.configuration)
                .unwrap_or_default(),
            registers_configuration: configuration
                .and_then(|able| able.did_change_configuration?.dynamic_registration)
                .unwrap_or_default(),
            registers_watchers: configuration
                .and_then(|able| able.did_change_watched_files?.dynamic_registration)
                .unwrap_or_default(),
            nests_symbols: abilities
                .text_document
                .as_ref()
                .and_then(|able| {
                    able.document_symbol
                        .as_ref()?
                        .hierarchical_document_symbol_support
                })
                .unwrap_or_default(),
            snippets: abilities
                .text_document
                .as_ref()
                .and_then(|able| {
                    able.completion
                        .as_ref()?
                        .completion_item
                        .as_ref()?
                        .snippet_support
                })
                .unwrap_or_default(),
            layers: Layers::default(),
            config: Config::default(),
            configured: false,
            workspace: Workspace::new(root.and_then(|root| root.to_file_path().ok())),
            open: HashMap::new(),
            linter: None,
            findings: HashMap::new(),
            searched: false,
            reported: HashMap::new(),
            search: Arc::default(),
            programs: Arc::default(),
            commands: Commands::default(),
            manual: Arc::default(),
            asked: HashSet::new(),
            requests: 0,
        }
    }

    fn start(&mut self, options: Value) {
        // Listing the `PATH` takes tens of milliseconds, so it is done before it is asked for.
        let programs = self.programs.clone();
        std::thread::spawn(move || programs.all().len());

        self.layers = Layers::from_environment(|name| std::env::var(name).ok());
        if let Err(error) = self.layers.with(&Value::Null) {
            tracing::warn!("ignoring the environment's settings: {error:#}");
            self.layers = Layers::default();
        }
        if let Err(error) = self.layers.add(&options) {
            tracing::warn!("ignoring initializationOptions: {error:#}");
        }
        if self.registers_configuration {
            let registration = Registration {
                id: "configuration".into(),
                method: "workspace/didChangeConfiguration".into(),
                register_options: Some(json!({ "section": SECTION })),
            };
            self.request(
                "client/registerCapability",
                json!({ "registrations": [registration] }),
            );
        }
        if self.registers_watchers {
            let registration = Registration {
                id: "scripts".into(),
                method: "workspace/didChangeWatchedFiles".into(),
                register_options: Some(json!({
                    "watchers": [
                        { "globPattern": format!("**/*.{{{}}}", WATCHED.join(",")) },
                        { "globPattern": format!("**/{{{}}}/**", tasks::FOLDERS.join(",")) },
                    ],
                })),
            };
            self.request(
                "client/registerCapability",
                json!({ "registrations": [registration] }),
            );
        }
        if self.pulls_configuration {
            self.ask_for_configuration();
        } else {
            self.configure(&Value::Null);
        }
    }

    fn serve(&mut self, connection: &Connection, happened: &Receiver<Event>) -> Result<()> {
        loop {
            select! {
                recv(connection.receiver) -> message => match message {
                    Ok(Message::Request(request)) => {
                        if connection.handle_shutdown(&request)? {
                            return Ok(());
                        }
                        self.guard(|server| server.answer(request));
                    }
                    Ok(Message::Notification(notification)) => self.guard(|server| server.notice(notification)),
                    Ok(Message::Response(response)) => self.guard(|server| server.receive(response)),
                    // The editor is gone.
                    Err(_) => return Ok(()),
                },
                recv(happened) -> event => {
                    let event = event.expect("the server holds a sender itself");
                    self.guard(|server| server.react(event));
                }
            }
        }
    }

    /// Keeps a mistake in handling one message from ending the server.
    fn guard(&mut self, handle: impl FnOnce(&mut Self)) {
        if catch_unwind(AssertUnwindSafe(|| handle(self))).is_err() {
            tracing::error!("handling a message failed; the panic is above");
        }
    }

    // Settings.

    fn request(&mut self, method: &str, params: Value) -> RequestId {
        self.requests += 1;
        let id = RequestId::from(self.requests);
        let _ = self
            .client
            .send(Request::new(id.clone(), method.into(), params).into());
        id
    }

    fn ask_for_configuration(&mut self) {
        let id = self.request(
            "workspace/configuration",
            json!({ "items": [{ "section": SECTION }] }),
        );
        self.asked.insert(id);
    }

    fn receive(&mut self, response: Response) {
        if !self.asked.remove(&response.id) {
            return;
        }
        let settings = response
            .response_result
            .ok()
            .and_then(|mut settings| settings.get_mut(0).map(Value::take));
        self.configure(&settings.unwrap_or_default());
    }

    fn configure(&mut self, settings: &Value) {
        let config = self.layers.with(settings).unwrap_or_else(|error| {
            tracing::warn!("ignoring the editor's settings: {error:#}");
            if self.configured {
                return self.config.clone();
            }
            self.layers.with(&Value::Null).unwrap_or_default()
        });
        if self.configured && config == self.config {
            return;
        }
        self.configured = true;
        self.config = config;
        (self.set_level)(self.config.log_level);
        self.workspace.share_symbols = self.config.include_all_workspace_symbols;

        let program = &self.config.shellcheck_path.0;
        let settings = (!program.is_empty()).then(|| Settings {
            program: program.clone(),
            arguments: self.config.shellcheck_arguments.0.clone(),
            external_sources: self.config.shellcheck_external_sources,
            root: self.workspace.root().map(Path::to_owned),
        });
        if self.linter.as_ref().map(Linter::settings) != settings.as_ref() {
            let events = self.events.clone();
            self.linter = settings.map(|settings| {
                Linter::new(settings, move |linted| {
                    let _ = events.send(Event::Linted(linted));
                })
            });
        }
        for uri in self.open.keys().cloned().collect::<Vec<_>>() {
            self.check(&uri);
        }
        self.search();
    }

    // Scripts.

    fn notice(&mut self, notification: Notification) {
        let method = notification.method.clone();
        if let Err(error) = self.try_notice(notification) {
            tracing::error!("{method}: {error:#}");
        }
    }

    fn try_notice(&mut self, notification: Notification) -> Result<()> {
        let params = notification.params;
        match notification.method.as_str() {
            "textDocument/didOpen" => {
                let DidOpenTextDocumentParams {
                    text_document: opened,
                } = serde_json::from_value(params)?;
                self.edit(opened.uri, opened.version, Document::new(opened.text));
            }
            "textDocument/didChange" => {
                let DidChangeTextDocumentParams {
                    text_document,
                    content_changes,
                } = serde_json::from_value(params)?;
                let uri = text_document.uri;
                let document = self
                    .workspace
                    .document(&uri)
                    .with_context(|| format!("{uri} is not open"))?;
                let document = document.edited(content_changes);
                self.edit(uri, text_document.version, document);
            }
            "textDocument/didClose" => {
                let DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri },
                } = serde_json::from_value(params)?;
                self.open.remove(&uri);
                self.reported.remove(&uri);
                self.findings.remove(&uri);
                if let Some(linter) = &mut self.linter {
                    linter.cancel(&uri);
                }
                let mut affected = self.beside(&uri);
                self.workspace.close(&uri);
                affected.extend(self.beside(&uri));
                self.recheck(affected);
                self.publish(uri, Vec::new(), None);
            }
            "workspace/didChangeWatchedFiles" => {
                let DidChangeWatchedFilesParams { changes } = serde_json::from_value(params)?;
                let (mut appeared, mut moved) = (false, false);
                let mut stale: HashSet<Url> = HashSet::new();
                // A sourced file can have any name, and the editor watches only some.
                let unwatched: Vec<Url> = (self.workspace.scripts())
                    .filter(|(uri, _)| {
                        !WATCHED
                            .iter()
                            .any(|end| uri.path().ends_with(&format!(".{end}")))
                    })
                    .map(|(uri, _)| uri.clone())
                    .filter(|uri| !self.workspace.is_current(uri))
                    .collect();
                for uri in unwatched {
                    self.workspace.refresh(&uri);
                    stale.insert(uri);
                }
                // One that was missing for a while may be back.
                for uri in self.open.keys() {
                    self.workspace.load_sources(uri);
                }
                for change in changes {
                    stale.insert(change.uri.clone());
                    moved |= change.typ != FileChangeType::CHANGED;
                    if self.workspace.get(&change.uri).is_some() {
                        self.workspace.refresh(&change.uri);
                    } else {
                        // One can be created empty, and say that it is a script later.
                        appeared |= change.typ != FileChangeType::DELETED;
                    }
                }
                if moved {
                    stale.extend(self.workspace.resolve());
                }
                // ShellCheck reads what a script sources too.
                let open: Vec<Url> = (self.open.keys())
                    .filter(|uri| {
                        (self.workspace.visible_from(uri).iter()).any(|uri| stale.contains(uri))
                    })
                    .cloned()
                    .collect();
                if self.configured {
                    for uri in &open {
                        self.check(uri);
                    }
                    if !stale.is_empty() {
                        let others = self.findings.keys().filter(|uri| !open.contains(uri));
                        self.recheck(others.cloned().collect());
                    }
                }
                // Which files count as scripts is for the search to say.
                if appeared && self.configured {
                    self.search();
                }
            }
            "workspace/didChangeConfiguration" => match params
                .get("settings")
                .and_then(|settings| settings.get(SECTION))
            {
                Some(settings) => self.configure(settings),
                // Some clients only say that something changed.
                None if self.pulls_configuration => self.ask_for_configuration(),
                None => {}
            },
            _ => {}
        }
        Ok(())
    }

    fn edit(&mut self, uri: Url, version: i32, document: Document) {
        self.open.insert(uri.clone(), version);
        // The edit can be what parts them.
        let mut affected = self.beside(&uri);
        self.workspace.insert(uri.clone(), document, Origin::Editor);
        self.workspace.load_sources(&uri);
        // The edits these hold are for the text before.
        self.reported.remove(&uri);
        if self.configured {
            self.check(&uri);
        }
        affected.extend(self.beside(&uri));
        self.recheck(affected);
    }

    /// The other open scripts that run with `uri`.
    fn beside(&self, uri: &Url) -> HashSet<Url> {
        (self.findings.keys())
            .filter(|other| *other != uri && self.workspace.related(other).contains(uri))
            .cloned()
            .collect()
    }

    /// Reports again on open scripts without linting them again.
    fn recheck(&mut self, affected: HashSet<Url>) {
        for uri in affected {
            if let Some((version, findings)) = self.findings.remove(&uri) {
                self.report(uri, version, findings);
            }
        }
    }

    /// Lints an open script, or reports what is known without linting.
    fn check(&mut self, uri: &Url) {
        let (Some(&version), Some(document)) = (self.open.get(uri), self.workspace.document(uri))
        else {
            return;
        };
        match &mut self.linter {
            Some(linter) => linter.lint(uri, version, document.text()),
            None => self.report(uri.clone(), version, Vec::new()),
        }
    }

    fn report(&mut self, uri: Url, version: i32, findings: Vec<Finding>) {
        let Some(script) = self
            .workspace
            .get(&uri)
            .filter(|_| self.open.get(&uri) == Some(&version))
        else {
            return;
        };
        let mut reported = shellcheck::actions(&uri, &script.document, &findings);
        let shell = shebang::shell(&uri, script.document.text()).name;
        if self.config.enable_call_diagnostics && is_plain_shell(&shell) {
            reported.extend(checks::find(
                &self.workspace,
                &self.programs,
                &uri,
                shell == "bash",
                self.searched,
            ));
        }
        let mut diagnostics: Vec<Diagnostic> = Vec::new();
        if self.config.enable_source_error_diagnostics && !self.workspace.share_symbols {
            diagnostics.extend(script.sources.iter().filter_map(|source| {
                let reason = source.target.as_ref().err()?;
                Some(Diagnostic {
                    range: script.document.range(source.span),
                    severity: Some(DiagnosticSeverity::INFORMATION),
                    source: Some(env!("CARGO_PKG_NAME").into()),
                    message: format!(
                        "Source command could not be analyzed: {reason}.\n\n\
                         A ShellCheck directive above this line fixes or silences it:\n\
                         # shellcheck source=/my-file.sh # the file it sources\n\
                         # shellcheck source-path=my_folder # the folder to look in\n\
                         # shellcheck source=/dev/null # neither"
                    ),
                    ..Diagnostic::default()
                })
            }));
        }
        diagnostics.extend(reported.iter().map(|reported| reported.diagnostic.clone()));
        self.reported.insert(uri.clone(), reported);
        self.findings.insert(uri.clone(), (version, findings));
        self.publish(uri, diagnostics, Some(version));
    }

    fn publish(&self, uri: Url, diagnostics: Vec<Diagnostic>, version: Option<i32>) {
        let params = PublishDiagnosticsParams {
            uri,
            diagnostics,
            version,
        };
        let _ = self
            .client
            .send(Notification::new("textDocument/publishDiagnostics".into(), params).into());
    }

    /// Looks through the workspace for scripts, in place of any earlier look.
    fn search(&mut self) {
        let search = self.search.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(root) = self.workspace.root().map(Path::to_owned) else {
            return;
        };
        let pattern = match Pattern::new(&self.config) {
            Ok(pattern) => pattern,
            Err(error) => return tracing::warn!("not looking for scripts: {error:#}"),
        };
        let (latest, events) = (self.search.clone(), self.events.clone());
        std::thread::spawn(move || {
            let stopped = || latest.load(Ordering::Relaxed) != search;
            let (files, is_all) = pattern.find(&root, stopped);
            let mut found = HashSet::new();
            for file in files {
                if stopped() {
                    return;
                }
                let modified = workspace::modified(&file);
                let (Ok(text), Ok(uri)) =
                    (std::fs::read_to_string(&file), Url::from_file_path(&file))
                else {
                    continue;
                };
                if !shebang::is_supported(&shebang::shell(&uri, &text).name) {
                    continue;
                }
                found.insert(uri.clone());
                let _ = events.send(Event::Found {
                    search,
                    uri,
                    read: Box::new((Document::new(text), modified)),
                });
            }
            let _ = events.send(Event::Searched {
                search,
                found,
                is_all,
            });
        });
    }

    fn react(&mut self, event: Event) {
        let latest = self.search.load(Ordering::Relaxed);
        match event {
            Event::Linted(linted) => {
                if self
                    .linter
                    .as_ref()
                    .is_some_and(|linter| linter.ran(&linted))
                {
                    self.report(linted.uri, linted.version, linted.findings);
                }
            }
            Event::Found { search, uri, read } if search == latest => {
                self.workspace.insert_found(uri, *read)
            }
            Event::Searched {
                search,
                found,
                is_all,
            } if search == latest => {
                tracing::info!("found {} scripts in the workspace", found.len());
                self.workspace.keep_found(&found);
                // What they source can have any name, and be anywhere.
                for uri in &found {
                    self.workspace.load_sources(uri);
                }
                self.searched = is_all;
                self.recheck(self.findings.keys().cloned().collect());
            }
            Event::Found { .. } | Event::Searched { .. } => {}
        }
    }

    // Requests.

    fn answer(&mut self, request: Request) {
        let id = request.id.clone();
        let reply = Reply {
            client: self.client.clone(),
            id,
        };
        let answered = catch_unwind(AssertUnwindSafe(|| self.try_answer(request, reply.clone())));
        match answered {
            Ok(Ok(())) => {}
            Ok(Err(error)) => reply.fail(ErrorCode::InvalidParams, &error),
            Err(_) => reply.fail(
                ErrorCode::InternalError,
                &anyhow!("the request failed; the log has the panic"),
            ),
        }
    }

    fn try_answer(&mut self, request: Request, reply: Reply) -> Result<()> {
        fn read<P: DeserializeOwned>(request: Request) -> Result<P> {
            Ok(serde_json::from_value(request.params)?)
        }
        match request.method.as_str() {
            "textDocument/completion" => {
                let CompletionParams {
                    text_document_position: at,
                    ..
                } = read(request)?;
                self.complete(&at.text_document.uri, at.position, reply);
            }
            "completionItem/resolve" => self.resolve(read(request)?, reply),
            "textDocument/hover" => {
                let HoverParams {
                    text_document_position_params: at,
                    ..
                } = read(request)?;
                self.hover(&at.text_document.uri, at.position, reply);
            }
            "textDocument/definition" => {
                let GotoDefinitionParams {
                    text_document_position_params: at,
                    ..
                } = read(request)?;
                let uri = &at.text_document.uri;
                if let Some((_, task)) = self.task(uri, at.position) {
                    let file = Url::from_file_path(&task.path).ok();
                    reply.send(file.map(|uri| vec![Location::new(uri, task.range())]));
                } else {
                    reply.send(self.workspace.definition(uri, at.position));
                }
            }
            "textDocument/documentHighlight" => {
                let DocumentHighlightParams {
                    text_document_position_params: at,
                    ..
                } = read(request)?;
                let document = self.workspace.document(&at.text_document.uri);
                let highlights = document.and_then(|document| {
                    let word = workspace::word_at(document, document.point(at.position))?;
                    let point = document.point(at.position);
                    let uri = &at.text_document.uri;
                    let spans = if rename::target(document, point).is_some() {
                        let uses = self.workspace.references(uri, at.position).into_iter();
                        uses.filter(|used| used.uri == *uri)
                            .map(|used| Span {
                                start: document.point(used.range.start),
                                end: document.point(used.range.end),
                            })
                            .collect()
                    } else {
                        rename::mentions(document, &word)
                    };
                    let highlight = |span| DocumentHighlight {
                        range: document.range(span),
                        kind: Some(if rename::sets(document, span) {
                            DocumentHighlightKind::WRITE
                        } else {
                            DocumentHighlightKind::READ
                        }),
                    };
                    Some(spans.into_iter().map(highlight).collect::<Vec<_>>())
                });
                reply.send(highlights.unwrap_or_default());
            }
            "textDocument/references" => {
                let ReferenceParams {
                    text_document_position: at,
                    context,
                    ..
                } = read(request)?;
                let uri = at.text_document.uri;
                let mut uses = self.workspace.references(&uri, at.position);
                uses.retain(|used| {
                    context.include_declaration
                        || self.workspace.document(&used.uri).is_none_or(|document| {
                            !rename::sets(
                                document,
                                Span {
                                    start: document.point(used.range.start),
                                    end: document.point(used.range.end),
                                },
                            )
                        })
                });
                reply.send(uses);
            }
            "textDocument/documentSymbol" => {
                let DocumentSymbolParams {
                    text_document: TextDocumentIdentifier { uri },
                    ..
                } = read(request)?;
                if self.nests_symbols {
                    let tree = self.workspace.document(&uri).map(structure::tree);
                    reply.send(tree.unwrap_or_default());
                    return Ok(());
                }
                let outline = self
                    .workspace
                    .document(&uri)
                    .map(declarations::outline)
                    .unwrap_or_default();
                reply.send(
                    outline
                        .into_iter()
                        .filter_map(|symbol| self.symbol(&uri, symbol))
                        .collect::<Vec<_>>(),
                );
            }
            "workspace/symbol" => {
                let WorkspaceSymbolParams { query, .. } = read(request)?;
                let found = self.workspace.search(&query).into_iter();
                reply.send(
                    found
                        .filter_map(|(uri, symbol)| self.symbol(&uri, symbol))
                        .collect::<Vec<_>>(),
                );
            }
            "textDocument/codeAction" => {
                let CodeActionParams {
                    text_document,
                    context,
                    range,
                    ..
                } = read(request)?;
                let reported = self
                    .reported
                    .get(&text_document.uri)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let asked = context.diagnostics.iter().filter_map(|diagnostic| {
                    let id = diagnostic.data.as_ref()?.get("id")?.as_str()?;
                    reported.iter().find(|reported| reported.id == id)
                });
                let mut actions: Vec<CodeActionOrCommand> =
                    shellcheck::unique(asked.flat_map(|reported| &reported.actions))
                        .into_iter()
                        .collect();
                let uri = &text_document.uri;
                if let Some(document) = self.workspace.document(uri) {
                    let shell = shebang::shell(uri, document.text()).name;
                    if is_plain_shell(&shell) {
                        let is_bash = shell == "bash";
                        // A finding here may offer the same.
                        let point = document.point(range.start);
                        let more = checks::suggestions(
                            &self.workspace,
                            &self.programs,
                            uri,
                            point,
                            is_bash,
                        );
                        for more in more {
                            if !actions.iter().any(|action| title(action) == title(&more)) {
                                actions.push(more);
                            }
                        }
                        actions.extend(assists::assists(&self.workspace, uri, range, is_bash));
                    }
                }
                let fixes = reported.iter().filter(|reported| reported.fix.is_some());
                if context.only.is_some() || fixes.count() > 1 {
                    let document = self.workspace.document(uri);
                    actions.extend(
                        document.and_then(|document| shellcheck::fix_all(uri, document, reported)),
                    );
                }
                if let Some(only) = &context.only {
                    actions.retain(|action| match action {
                        CodeActionOrCommand::CodeAction(CodeAction {
                            kind: Some(kind), ..
                        }) => only.iter().any(|wanted| {
                            kind == wanted
                                || wanted.as_str().is_empty()
                                || kind.as_str().starts_with(&format!("{}.", wanted.as_str()))
                        }),
                        _ => true,
                    });
                }
                reply.send(actions);
            }
            "textDocument/prepareRename" => {
                let at: TextDocumentPositionParams = read(request)?;
                let target = self.rename_target(&at.text_document.uri, at.position);
                reply.send(target.map(|(target, document)| document.range(target.span)));
            }
            "textDocument/rename" => {
                let RenameParams {
                    text_document_position: at,
                    new_name,
                    ..
                } = read(request)?;
                match self.rename(&at.text_document.uri, at.position, &new_name) {
                    Ok(edit) => reply.send(edit),
                    Err(error) => reply.fail(ErrorCode::RequestFailed, &error),
                }
            }
            "textDocument/formatting" => {
                let DocumentFormattingParams {
                    text_document: TextDocumentIdentifier { uri },
                    options,
                    ..
                } = read(request)?;
                self.format(uri, options, None, reply);
            }
            "textDocument/rangeFormatting" => {
                let DocumentRangeFormattingParams {
                    text_document: TextDocumentIdentifier { uri },
                    options,
                    range,
                    ..
                } = read(request)?;
                self.format(uri, options, Some(range), reply);
            }
            "textDocument/signatureHelp" => {
                let SignatureHelpParams {
                    text_document_position_params: at,
                    ..
                } = read(request)?;
                reply.send(navigation::signature_help(
                    &self.workspace,
                    &at.text_document.uri,
                    at.position,
                ));
            }
            "textDocument/inlayHint" => {
                let InlayHintParams {
                    text_document,
                    range,
                    ..
                } = read(request)?;
                reply.send(navigation::hints(
                    &self.workspace,
                    &text_document.uri,
                    range,
                ));
            }
            "textDocument/foldingRange" => {
                let FoldingRangeParams { text_document, .. } = read(request)?;
                let document = self.workspace.document(&text_document.uri);
                reply.send(document.map(structure::folds));
            }
            "textDocument/selectionRange" => {
                let SelectionRangeParams {
                    text_document,
                    positions,
                    ..
                } = read(request)?;
                let document = self.workspace.document(&text_document.uri);
                reply.send(document.map(|document| {
                    let select = |position| structure::selection(document, position);
                    positions.into_iter().map(select).collect::<Vec<_>>()
                }));
            }
            "textDocument/semanticTokens/full" => {
                let SemanticTokensParams { text_document, .. } = read(request)?;
                reply.send(self.tokens(&text_document.uri, None));
            }
            "textDocument/semanticTokens/range" => {
                let SemanticTokensRangeParams {
                    text_document,
                    range,
                    ..
                } = read(request)?;
                reply.send(self.tokens(&text_document.uri, Some(range)));
            }
            "textDocument/documentLink" => {
                let DocumentLinkParams { text_document, .. } = read(request)?;
                let script = self.workspace.get(&text_document.uri);
                reply.send(script.map(|script| {
                    let link = |source: &sourcing::Source| {
                        let argument = sourcing::argument(&script.document, source)?;
                        Some(DocumentLink {
                            range: script.document.range(Span::of(argument)),
                            target: Some(source.target.as_ref().ok()?.clone()),
                            tooltip: None,
                            data: None,
                        })
                    };
                    script.sources.iter().filter_map(link).collect::<Vec<_>>()
                }));
            }
            "textDocument/prepareCallHierarchy" => {
                let CallHierarchyPrepareParams {
                    text_document_position_params: at,
                    ..
                } = read(request)?;
                reply.send(navigation::calls_of(
                    &self.workspace,
                    &at.text_document.uri,
                    at.position,
                ));
            }
            "callHierarchy/incomingCalls" => {
                let CallHierarchyIncomingCallsParams { item, .. } = read(request)?;
                reply.send(navigation::incoming(&self.workspace, &item));
            }
            "callHierarchy/outgoingCalls" => {
                let CallHierarchyOutgoingCallsParams { item, .. } = read(request)?;
                reply.send(navigation::outgoing(&self.workspace, &item));
            }
            "workspace/willRenameFiles" => {
                let RenameFilesParams { files } = read(request)?;
                reply.send(self.move_files(&files));
            }
            method => reply.fail(
                ErrorCode::MethodNotFound,
                &anyhow!("{method} is not supported"),
            ),
        }
        Ok(())
    }

    fn symbol(&self, uri: &Url, symbol: Symbol) -> Option<SymbolInformation> {
        #[expect(deprecated, reason = "the type has no other constructor")]
        Some(SymbolInformation {
            location: self.workspace.location(uri, symbol.span)?,
            name: symbol.name,
            kind: match symbol.kind {
                Kind::Function => SymbolKind::FUNCTION,
                Kind::Variable => SymbolKind::VARIABLE,
            },
            tags: None,
            deprecated: None,
            container_name: symbol.container,
        })
    }

    fn complete(&self, uri: &Url, position: Position, reply: Reply) {
        let document = self.workspace.document(uri);
        let is_bash =
            document.is_some_and(|document| shebang::shell(uri, document.text()).name == "bash");
        let found = completion::complete(
            &self.workspace,
            (&self.programs, &self.commands),
            self.snippets,
            uri,
            position,
            is_bash,
        );
        let answer = |reply: &Reply, items, is_partial| {
            if is_partial {
                reply.send(CompletionList {
                    is_incomplete: true,
                    items,
                });
            } else {
                reply.send(items);
            }
        };
        if found.options.is_none() && found.paths.is_none() {
            return answer(&reply, found.items, found.is_partial);
        }
        reply.later(move |reply| {
            let mut items = found.items;
            let mut is_partial = found.is_partial;
            if let Some(options) = found.options {
                items.extend(options.items());
            }
            if let Some(paths) = found.paths {
                let (files, has_more) = paths.items();
                items.extend(files);
                is_partial |= has_more;
            }
            answer(reply, items, is_partial);
        });
    }

    /// Fills in the documentation of the one item the editor shows it for.
    fn resolve(&self, mut item: CompletionItem, reply: Reply) {
        let source = item
            .data
            .clone()
            .and_then(|data| serde_json::from_value(data).ok());
        if !matches!(
            source,
            Some(Data {
                source: Source::Builtin | Source::Program | Source::Reserved
            })
        ) {
            return reply.send(item);
        }
        let manual = self.manual.clone();
        reply.later(move |reply| {
            if let Some(page) = manual.page(&item.label) {
                item.documentation = Some(Documentation::MarkupContent(completion::manual(&page)));
            }
            reply.send(item);
        });
    }

    /// The mise task that a `mise run` at `position` names.
    fn task(&self, uri: &Url, position: Position) -> Option<(String, Task)> {
        let document = self.workspace.document(uri)?;
        let point = document.point(position);
        let command = syntax::ancestor(document.node_at(point)?, &["command"])?;
        let named = mise::named(command, document)?;
        let is_there = named.start_position() <= point && point <= named.end_position();
        let name = syntax::literal(named, document.text()).filter(|_| is_there)?;
        let task = Tasks::of(&uri.to_file_path().ok()?).named.remove(&name)?;
        Some((name, task))
    }

    fn hover(&self, uri: &Url, position: Position, reply: Reply) {
        let hover = |contents| Hover {
            contents: HoverContents::Markup(contents),
            range: None,
        };
        let nothing = || reply.send(None::<Hover>);
        let Some(document) = self.workspace.document(uri) else {
            return nothing();
        };
        if let Some((name, task)) = self.task(uri, position) {
            let description = task.description.unwrap_or_default();
            let path = completion::relative_to(uri, &task.path);
            let text = format!("Task: **{name}** - *defined in {path}*\n\n{description}");
            return reply.send(hover(completion::markdown(text.trim_end().to_owned())));
        }
        let point = document.point(position);
        let Some(word) = workspace::word_at(document, point).filter(|word| !word.starts_with('#'))
        else {
            return nothing();
        };
        let declared = self.workspace.declarations_of(uri, position, &word);
        let is_command = !workspace::is_variable(document, point)
            && (words::RESERVED.contains(&word.as_str())
                || words::BUILTINS.contains(&word.as_str())
                || (declared.is_empty() && self.programs.runs(&word)));
        if is_command {
            let manual = self.manual.clone();
            return reply.later(move |reply| {
                reply.send(
                    manual
                        .page(&word)
                        .map(|page| hover(completion::manual(&page))),
                )
            });
        }
        let elsewhere =
            |(from, symbol): &(Url, Symbol)| from != uri || symbol.span.start.row != point.row;
        let described = match completion::distinct(declared, uri)
            .iter()
            .filter(|found| elsewhere(found))
            .collect::<Vec<_>>()[..]
        {
            [(from, symbol)] => completion::describe(&self.workspace, uri, from, symbol),
            _ => None,
        };
        let values = values::of(&self.workspace, uri, position);
        let said: Vec<String> = described
            .map(|described| described.value)
            .into_iter()
            .chain(values.map(|values| values::sentence(&values)))
            .collect();
        if said.is_empty() {
            return nothing();
        }
        reply.send(hover(completion::markdown(said.join("\n\n"))));
    }

    fn rename_target(&self, uri: &Url, position: Position) -> Option<(rename::Target, &Document)> {
        let document = self.workspace.document(uri)?;
        let target = rename::target(document, document.point(position))?;
        // mise names a task's arguments after its `#USAGE` lines.
        let renames = target.kind == Kind::Function
            || (is_renamable(&target.name) && !tasks::is_argument(document, &target.name));
        renames.then_some((target, document))
    }

    fn rename(
        &self,
        uri: &Url,
        position: Position,
        new_name: &str,
    ) -> Result<Option<WorkspaceEdit>> {
        let Some((target, _)) = self.rename_target(uri, position) else {
            return Ok(None);
        };
        match target.kind {
            Kind::Variable if !is_renamable(new_name) => {
                bail!("{new_name:?} is not a variable name")
            }
            Kind::Function if new_name.is_empty() || new_name.contains(['$', ' ', '\t', '\n']) => {
                bail!("{new_name:?} is not a function name")
            }
            _ => {}
        }
        let edits = self
            .workspace
            .uses(uri, position, &target)
            .into_iter()
            .map(|(uri, ranges)| {
                let edit = |range| TextEdit::new(range, new_name.to_owned());
                (uri, ranges.into_iter().map(edit).collect::<Vec<_>>())
            });
        Ok(Some(WorkspaceEdit::new(
            edits.filter(|(_, edits)| !edits.is_empty()).collect(),
        )))
    }

    fn tokens(&self, uri: &Url, range: Option<Range>) -> Option<SemanticTokens> {
        let (uri, script) = self.workspace.entry(uri)?;
        let document = &script.document;
        let within = range.map(|range| Span {
            start: document.point(range.start),
            end: document.point(range.end),
        });
        let functions = Functions::of(&self.workspace, uri);
        Some(SemanticTokens {
            result_id: None,
            data: tokens::tokens(document, &functions, &self.programs, within),
        })
    }

    /// The edits that keep every source command finding its script once `files` have moved.
    fn move_files(&self, files: &[FileRename]) -> Option<WorkspaceEdit> {
        let moves: Vec<(PathBuf, PathBuf)> = files
            .iter()
            .filter_map(|file| {
                let path = |uri: &str| Url::parse(uri).ok()?.to_file_path().ok();
                Some((path(&file.old_uri)?, path(&file.new_uri)?))
            })
            .collect();
        let after = |path: &Path| {
            moves
                .iter()
                .find_map(|(old, new)| {
                    let inside = path.strip_prefix(old).ok()?;
                    Some(if inside.as_os_str().is_empty() {
                        new.clone()
                    } else {
                        new.join(inside)
                    })
                })
                .unwrap_or_else(|| path.to_owned())
        };
        let mut edits = HashMap::new();
        for (uri, script) in self.workspace.scripts() {
            let Ok(path) = uri.to_file_path() else {
                continue;
            };
            let new_path = after(&path);
            let (Some(folder), Some(new_folder)) = (path.parent(), new_path.parent()) else {
                continue;
            };
            let moving = sourcing::Move {
                from: folder,
                to: new_folder,
                is_sourced: self.workspace.scripts().any(|(other, script)| {
                    other != uri
                        && (script.sources.iter()).any(|source| source.target.as_ref() == Ok(uri))
                }),
            };
            let changed: Vec<TextEdit> = script
                .sources
                .iter()
                .filter_map(|source| {
                    let target = source.target.as_ref().ok()?.to_file_path().ok()?;
                    let new_target = after(&target);
                    (new_target != target || new_folder != folder).then_some((source, new_target))
                })
                .flat_map(|(source, target)| {
                    let root = self.workspace.root();
                    sourcing::moved(&script.document, source, &moving, root, &target)
                })
                .map(|(span, text)| TextEdit::new(script.document.range(span), text))
                .collect();
            if !changed.is_empty() {
                edits.insert(uri.clone(), changed);
            }
        }
        (!edits.is_empty()).then(|| WorkspaceEdit::new(edits))
    }

    fn format(&self, uri: Url, options: FormattingOptions, range: Option<Range>, reply: Reply) {
        let shfmt = self.config.shfmt.clone();
        let Some(document) = self
            .workspace
            .document(&uri)
            .filter(|_| !shfmt.path.0.is_empty())
        else {
            return reply.send(None::<Vec<TextEdit>>);
        };
        let text = document.text().to_owned();
        reply.later(move |reply| {
            let file = uri.to_file_path().ok();
            match shfmt::format(text.clone(), file.as_deref(), &options, &shfmt) {
                Ok(formatted) => {
                    let edit = |formatted: String| match range {
                        Some(range) => shfmt::edits_within(&text, &formatted, range),
                        None => Vec::from_iter(shfmt::edit(&Document::new(text), &formatted)),
                    };
                    reply.send(formatted.map(edit));
                }
                Err(error) => reply.fail(ErrorCode::RequestFailed, &error.context("shfmt")),
            }
        });
    }
}

/// `_` is set by bash itself after every command.
fn is_renamable(variable: &str) -> bool {
    variable != "_" && inputs::is_name(variable)
}

/// Where the answer to one request goes.
#[derive(Clone)]
struct Reply {
    client: Sender<Message>,
    id: RequestId,
}

impl Reply {
    fn send(&self, result: impl Serialize) {
        let _ = self
            .client
            .send(Response::new_ok(self.id.clone(), result).into());
    }

    fn fail(&self, code: ErrorCode, error: &anyhow::Error) {
        let _ = self
            .client
            .send(Response::new_err(self.id.clone(), code as i32, format!("{error:#}")).into());
    }

    /// Answers from a thread, for what would hold everything else up.
    fn later(self, answer: impl FnOnce(&Self) + Send + 'static) {
        std::thread::spawn(move || {
            if catch_unwind(AssertUnwindSafe(|| answer(&self))).is_err() {
                self.fail(
                    ErrorCode::InternalError,
                    &anyhow!("the request failed; the log has the panic"),
                );
            }
        });
    }
}
