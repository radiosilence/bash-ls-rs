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

use crate::completion::{self, Data, Source};
use crate::config::{Config, Layers, LogLevel, SECTION};
use crate::declarations::{self, Kind, Symbol};
use crate::discovery::Pattern;
use crate::document::Document;
use crate::shellcheck::{self, Finding, Linted, Linter, Reported, Settings};
use crate::words::{self, Manual, Programs};
use crate::workspace::{self, Origin, Workspace};
use crate::{inputs, rename, shebang, shfmt};

enum Event {
    Linted(Linted),
    /// A script found in the workspace.
    Found {
        search: usize,
        uri: Url,
        document: Box<Document>,
    },
    /// Every script a finished search found.
    Searched {
        search: usize,
        found: HashSet<Url>,
    },
}

/// Sets how much is logged, once the configuration says.
pub type SetLevel = Box<dyn Fn(LogLevel)>;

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
            trigger_characters: Some(["$", "{", "-"].map(str::to_owned).into()),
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
                code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
                ..Default::default()
            }
            .into(),
        ),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        })),
        document_formatting_provider: Some(OneOf::Left(true)),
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
    snippets: bool,

    layers: Layers,
    config: Config,
    /// Whether the client's own settings have arrived. Nothing is linted before, since the wrong
    /// program or arguments would report what the right ones do not.
    configured: bool,

    workspace: Workspace,
    /// The version of each script open in the editor.
    open: HashMap<Url, i32>,
    linter: Option<Linter>,
    /// What was last reported about each open script, whose actions the editor may ask for.
    reported: HashMap<Url, Vec<Reported>>,
    /// The latest search of the workspace. An earlier one stops when it sees it is not.
    search: Arc<AtomicUsize>,
    programs: Arc<Programs>,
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
            reported: HashMap::new(),
            search: Arc::default(),
            programs: Arc::default(),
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
                if let Some(linter) = &mut self.linter {
                    linter.cancel(&uri);
                }
                self.workspace.close(&uri);
                self.publish(uri, Vec::new(), None);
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
        self.workspace.insert(uri.clone(), document, Origin::Editor);
        self.workspace.load_sources(&uri);
        // The edits these hold are for the text before.
        self.reported.remove(&uri);
        if self.configured {
            self.check(&uri);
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
            None => self.report(uri.clone(), version, &[]),
        }
    }

    fn report(&mut self, uri: Url, version: i32, findings: &[Finding]) {
        let Some(script) = self
            .workspace
            .get(&uri)
            .filter(|_| self.open.get(&uri) == Some(&version))
        else {
            return;
        };
        let reported = shellcheck::actions(&uri, &script.document, findings);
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
            let files: Vec<PathBuf> = pattern.find(&root, stopped);
            let mut found = HashSet::new();
            for file in files {
                if stopped() {
                    return;
                }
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
                    document: Box::new(Document::new(text)),
                });
            }
            let _ = events.send(Event::Searched { search, found });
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
                    self.report(linted.uri, linted.version, &linted.findings);
                }
            }
            Event::Found {
                search,
                uri,
                document,
            } if search == latest => self.workspace.insert_found(uri, *document),
            Event::Searched { search, found } if search == latest => {
                tracing::info!("found {} scripts in the workspace", found.len());
                self.workspace.keep_found(&found);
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
                reply.send(
                    self.workspace
                        .definition(&at.text_document.uri, at.position),
                );
            }
            "textDocument/documentHighlight" => {
                let DocumentHighlightParams {
                    text_document_position_params: at,
                    ..
                } = read(request)?;
                let document = self.workspace.document(&at.text_document.uri);
                let highlights = document.and_then(|document| {
                    let word = workspace::word_at(document, document.point(at.position))?;
                    let highlight = |span| DocumentHighlight {
                        range: document.range(span),
                        kind: None,
                    };
                    Some(
                        rename::mentions(document, &word)
                            .into_iter()
                            .map(highlight)
                            .collect::<Vec<_>>(),
                    )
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
                let word = self
                    .workspace
                    .document(&uri)
                    .and_then(|document| workspace::word_at(document, document.point(at.position)));
                let mut mentions = word
                    .map(|word| self.workspace.mentions(&word))
                    .unwrap_or_default();
                mentions.retain(|mention| {
                    let Range { start, end } = mention.range;
                    context.include_declaration
                        || mention.uri != uri
                        || !(start <= at.position && at.position <= end)
                });
                reply.send(mentions);
            }
            "textDocument/documentSymbol" => {
                let DocumentSymbolParams {
                    text_document: TextDocumentIdentifier { uri },
                    ..
                } = read(request)?;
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
                reply.send(shellcheck::unique(
                    asked.flat_map(|reported| &reported.actions),
                ));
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
                self.format(uri, options, reply);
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
        let found = completion::complete(
            &self.workspace,
            &self.programs,
            self.snippets,
            uri,
            position,
        );
        let mut items = found.items;
        match found.options {
            None => reply.send(items),
            Some(options) => reply.later(move |reply| {
                items.extend(options.items());
                reply.send(items);
            }),
        }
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

    fn hover(&self, uri: &Url, position: Position, reply: Reply) {
        let hover = |contents| Hover {
            contents: HoverContents::Markup(contents),
            range: None,
        };
        let nothing = || reply.send(None::<Hover>);
        let Some(document) = self.workspace.document(uri) else {
            return nothing();
        };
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
        match completion::distinct(declared, uri)
            .iter()
            .filter(|found| elsewhere(found))
            .collect::<Vec<_>>()[..]
        {
            [(from, symbol)] => {
                reply.send(completion::describe(&self.workspace, uri, from, symbol).map(hover))
            }
            _ => nothing(),
        }
    }

    fn rename_target(&self, uri: &Url, position: Position) -> Option<(rename::Target, &Document)> {
        let document = self.workspace.document(uri)?;
        let target = rename::target(document, document.point(position))?;
        let renames = target.kind == Kind::Function || is_renamable(&target.name);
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

    fn format(&self, uri: Url, options: FormattingOptions, reply: Reply) {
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
                    let edit = |formatted: String| {
                        Vec::from_iter(shfmt::edit(&Document::new(text), &formatted))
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
