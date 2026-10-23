use std::error::Error;
use std::path::PathBuf;

use crossbeam_channel::RecvTimeoutError;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::notification::{self as notif, Notification as _};
use lsp_types::request::{self as req, Request as _};
use lsp_types::*;
use qbx_lua_analysis::project::is_manifest_file;
use qbx_lua_analysis::Level;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::check;
use crate::document::Document;
use crate::features::diagnostics::RuleSettings;
use crate::features::{
    code_action, completion, definition, diagnostics, folding, hover, inlay, on_type, reference, references,
    semantic_tokens, signature, symbols,
};
use crate::index::{normalize_path, Changes, FileOrigin};
use crate::workspace::{uri_to_path, Workspace, MAX_INDEX_PASSES};

pub type Documents = FxHashMap<Url, Document>;

/// Opening the file shows everything; the workspace overview only needs to say "look here".
const MAX_PROBLEMS_PER_CLOSED_FILE: usize = 100;

/// How long the server waits for the first message after `initialized` before it reports the files
/// nobody has open.
const FIRST_MESSAGE_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

type AnyResult<T> = Result<T, Box<dyn Error + Sync + Send>>;

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct DiagnosticSettings {
    pub enable: Option<bool>,
    pub workspace: Option<bool>,
    pub rules: FxHashMap<String, String>,
    /// Whether the rules report what TypeScript's strict mode does beyond lua-language-server.
    pub strict: Option<bool>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct ToggleSettings {
    pub enable: Option<bool>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct HoverSettings {
    /// The level of hovers whose request asks for none.
    pub verbosity: Option<i64>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub library: Vec<String>,
    pub diagnostics: DiagnosticSettings,
    pub inlay_hints: ToggleSettings,
    pub semantic_tokens: ToggleSettings,
    pub hover: HoverSettings,
}

impl Settings {
    fn rule_settings(&self) -> RuleSettings {
        RuleSettings { levels: self.rule_levels(), strict: self.diagnostics.strict }
    }

    fn rule_levels(&self) -> Vec<(String, Level)> {
        self.diagnostics
            .rules
            .iter()
            .filter(|(code, _)| qbx_lua_analysis::rules::find(code).is_some())
            .filter_map(|(code, level)| Some((code.clone(), diagnostics::parse_level(level)?)))
            .collect()
    }
}

pub struct Server {
    connection: Connection,
    ws: Workspace,
    docs: Documents,
    settings: Settings,
    snippet_support: bool,
    /// The client runs `editor.action.triggerSuggest` when a completion item asks for it.
    trigger_suggest: bool,
    watched_files_registration: bool,
    dirty: FxHashSet<Url>,
    diagnostics_pending: bool,
    /// Closed files that currently have diagnostics published, so they can be cleared again.
    workspace_reported: FxHashSet<Url>,
    workspace_stale: bool,
    /// Resources to re-lint after a save or close, which is much cheaper than the whole workspace.
    stale_resources: FxHashSet<Option<crate::index::ResourceId>>,
    /// Closed files to re-lint besides those of `stale_resources`.
    stale_files: FxHashSet<crate::index::FileId>,
    /// A lint of the closed files that stopped to answer a message, carried on once none is waiting.
    workspace_pass: Option<WorkspacePass>,
    /// What open documents declare differently than when the files that read it were indexed.
    /// Those files follow once a document is saved or closed, or a file changes on disk, rather than
    /// on every edit.
    pending: Changes,
    /// A document was saved or closed, or a file changed on disk, since the readers of `pending` were
    /// last indexed.
    sync_readers: bool,
    next_request_id: i32,
}

struct WorkspacePass {
    everything: bool,
    scope: FxHashSet<Option<crate::index::ResourceId>>,
    /// The files left to check, the next one last.
    targets: Vec<check::Target>,
    checked: FxHashSet<Url>,
    locale_usage: FxHashMap<crate::index::ResourceId, Vec<qbx_lua_analysis::locale::LocaleUsage>>,
}

impl WorkspacePass {
    fn in_scope(&self, resource: Option<crate::index::ResourceId>) -> bool {
        self.everything || self.scope.contains(&resource)
    }
}

pub fn capabilities() -> ServerCapabilities {
    ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
            open_close: Some(true),
            change: Some(TextDocumentSyncKind::INCREMENTAL),
            save: Some(TextDocumentSyncSaveOptions::Supported(true)),
            ..TextDocumentSyncOptions::default()
        })),
        completion_provider: Some(CompletionOptions {
            resolve_provider: Some(true),
            trigger_characters: Some(vec![
                ".".into(),
                ":".into(),
                "'".into(),
                "\"".into(),
                "@".into(),
                "{".into(),
                "(".into(),
                ",".into(),
                " ".into(),
            ]),
            ..CompletionOptions::default()
        }),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        signature_help_provider: Some(SignatureHelpOptions {
            trigger_characters: Some(vec!["(".into(), ",".into()]),
            retrigger_characters: None,
            work_done_progress_options: WorkDoneProgressOptions::default(),
        }),
        definition_provider: Some(OneOf::Left(true)),
        type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
        implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        workspace_symbol_provider: Some(OneOf::Left(true)),
        rename_provider: Some(OneOf::Right(RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: WorkDoneProgressOptions::default(),
        })),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_on_type_formatting_provider: Some(DocumentOnTypeFormattingOptions {
            first_trigger_character: "\n".into(),
            more_trigger_character: None,
        }),
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                legend: semantic_tokens::legend(),
                full: Some(SemanticTokensFullOptions::Bool(true)),
                range: Some(false),
                work_done_progress_options: WorkDoneProgressOptions::default(),
            },
        )),
        ..ServerCapabilities::default()
    }
}

pub fn run() -> AnyResult<()> {
    let (connection, io_threads) = Connection::stdio();
    run_connection(connection)?;
    io_threads.join()?;
    Ok(())
}

pub fn run_connection(connection: Connection) -> AnyResult<()> {
    let (id, params) = connection.initialize_start()?;
    let params: InitializeParams = serde_json::from_value(params)?;
    let result = json!({
        "capabilities": capabilities(),
        "serverInfo": { "name": "qbx-lua-ls", "version": env!("CARGO_PKG_VERSION") },
    });
    connection.initialize_finish(id, result)?;

    let mut server = Server::new(buffered(connection), params);
    server.start();
    server.main_loop()
}

/// `lsp_server` hands over each message through a channel without capacity, which always looks
/// empty, so the server could never tell that a message is waiting while it lints the workspace.
fn buffered(connection: Connection) -> Connection {
    let (sender, receiver) = crossbeam_channel::unbounded();
    let incoming = connection.receiver;
    std::thread::spawn(move || {
        for message in incoming {
            if sender.send(message).is_err() {
                break;
            }
        }
    });
    Connection { sender: connection.sender, receiver }
}

#[allow(deprecated)]
fn workspace_roots(params: &InitializeParams) -> Vec<PathBuf> {
    let folders = params.workspace_folders.iter().flatten().filter_map(|f| uri_to_path(&f.uri));
    let mut roots: Vec<PathBuf> = folders.collect();
    if roots.is_empty() {
        roots.extend(params.root_uri.as_ref().and_then(uri_to_path));
    }
    roots
}

fn is_lua_ls_config(path: &std::path::Path) -> bool {
    path.file_name().is_some_and(|name| qbx_lua_analysis::lua_ls_config::FILE_NAMES.iter().any(|n| name == *n))
}

impl Server {
    pub fn new(connection: Connection, params: InitializeParams) -> Self {
        let settings: Settings =
            params.initialization_options.clone().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
        let mut ws = Workspace::default();
        ws.roots = workspace_roots(&params);
        ws.library = settings.library.iter().map(PathBuf::from).collect();
        ws.strict_setting = settings.diagnostics.strict;
        let snippet_support = params
            .capabilities
            .text_document
            .as_ref()
            .and_then(|text| text.completion.as_ref())
            .and_then(|completion| completion.completion_item.as_ref())
            .and_then(|item| item.snippet_support)
            .unwrap_or(false);
        // Clients list the commands they run themselves under `experimental.commands.commands`, as
        // rust-analyzer's clients do.
        let trigger_suggest = params
            .capabilities
            .experimental
            .as_ref()
            .and_then(|experimental| experimental.get("commands")?.get("commands")?.as_array())
            .is_some_and(|commands| commands.iter().any(|command| command == "editor.action.triggerSuggest"));
        let watched_files_registration = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.did_change_watched_files.as_ref())
            .and_then(|watched| watched.dynamic_registration)
            .unwrap_or(false);
        Self {
            connection,
            ws,
            docs: Documents::default(),
            settings,
            snippet_support,
            trigger_suggest,
            watched_files_registration,
            dirty: FxHashSet::default(),
            diagnostics_pending: false,
            workspace_reported: FxHashSet::default(),
            workspace_stale: true,
            stale_resources: FxHashSet::default(),
            stale_files: FxHashSet::default(),
            workspace_pass: None,
            pending: Changes::default(),
            sync_readers: false,
            next_request_id: 0,
        }
    }

    fn start(&mut self) {
        self.ws.load_stubs();
        let stats = self.ws.scan();
        self.log(format!(
            "indexed {} files in {} resources in {} ms ({} natives available)",
            stats.files,
            stats.resources,
            stats.millis,
            qbx_fivem_data::native_count()
        ));
        self.log_config_notes();
        self.register_watchers();
    }

    fn log(&self, message: String) {
        self.notify::<notif::LogMessage>(LogMessageParams { typ: MessageType::INFO, message });
    }

    fn log_config_notes(&self) {
        for note in self.ws.lint_config.notes().into_iter().chain(self.ws.lint_config.errors()) {
            self.log(note);
        }
    }

    fn notify<N: notif::Notification>(&self, params: N::Params) {
        let _ = self.connection.sender.send(Message::Notification(Notification::new(N::METHOD.to_string(), params)));
    }

    fn register_watchers(&mut self) {
        if !self.watched_files_registration {
            return;
        }
        let config_files = qbx_lua_analysis::config::CONFIG_FILE_NAMES
            .iter()
            .chain(qbx_lua_analysis::lua_ls_config::FILE_NAMES)
            .map(|name| format!("**/{name}"));
        let watchers = ["**/*.lua", "**/locales/*.json", "**/*.cfg"]
            .iter()
            .map(|glob| glob.to_string())
            .chain(config_files)
            .map(|glob| FileSystemWatcher { glob_pattern: GlobPattern::String(glob), kind: None })
            .collect();
        let registration = Registration {
            id: "qbx-watch-lua".into(),
            method: notif::DidChangeWatchedFiles::METHOD.into(),
            register_options: serde_json::to_value(DidChangeWatchedFilesRegistrationOptions { watchers }).ok(),
        };
        self.next_request_id += 1;
        let request = Request::new(
            RequestId::from(self.next_request_id),
            req::RegisterCapability::METHOD.to_string(),
            RegistrationParams { registrations: vec![registration] },
        );
        let _ = self.connection.sender.send(Message::Request(request));
    }

    fn main_loop(&mut self) -> AnyResult<()> {
        // A client may send nothing after `initialized`, as one that registers no file watchers has
        // no request of the server to answer, so the files nobody has open are reported once nothing
        // arrives for a moment. A client that sends requests right away has them answered first, as
        // that pass takes seconds in a large workspace.
        let mut first = match self.connection.receiver.recv_timeout(FIRST_MESSAGE_WAIT) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => {
                self.publish_if_idle();
                None
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        while let Some(message) = first.take().or_else(|| self.connection.receiver.recv().ok()) {
            match message {
                Message::Request(request) => {
                    if self.connection.handle_shutdown(&request)? {
                        return Ok(());
                    }
                    let id = request.id.clone();
                    let response = self.isolated(|server| {
                        server.flush_index();
                        server.handle_request(request)
                    });
                    let response = response.unwrap_or_else(|| {
                        Response::new_err(id, ErrorCode::InternalError as i32, "internal error".to_string())
                    });
                    self.connection.sender.send(Message::Response(response))?;
                }
                Message::Notification(notification) => {
                    self.isolated(|server| server.handle_notification(notification));
                }
                Message::Response(_) => {}
            }
            self.publish_if_idle();
        }
        Ok(())
    }

    /// Publishes the diagnostics that changed once no message is waiting.
    fn publish_if_idle(&mut self) {
        if self.connection.receiver.is_empty() {
            self.isolated(Self::publish_dirty);
            self.isolated(Self::publish_workspace);
        }
    }

    /// A bug in one request must not take the editor's language server down with it.
    fn isolated<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> Option<T> {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self)));
        if outcome.is_err() {
            self.dirty.clear();
            self.diagnostics_pending = false;
            self.log("recovered from an internal error; please report it with the file that triggered it".to_string());
        }
        outcome.ok()
    }

    /// Open documents are reparsed on every edit but only reindexed once something needs the index.
    /// The files that read what they declare follow once one of them is saved or closed, or a file
    /// changes on disk.
    fn flush_index(&mut self) {
        self.index_dirty();
        for _ in 0..MAX_INDEX_PASSES {
            if !std::mem::take(&mut self.sync_readers) || self.pending.is_empty() {
                break;
            }
            let stale = self.ws.index.readers_of(&std::mem::take(&mut self.pending), &FxHashSet::default());
            let refreshed = self.ws.refresh_readers(stale, &self.open_files(), MAX_INDEX_PASSES);
            let reached = refreshed.reached;
            self.diagnostics_pending |= !reached.is_empty();
            // The readers are checked again, and so are the resources of those that now declare
            // something differently, whose other files may read it.
            self.stale_files.extend(reached.iter().copied());
            let changed = refreshed.changed.iter().filter_map(|id| self.ws.index.file(*id));
            self.stale_resources.extend(changed.map(|file| file.resource));
            // Open documents among the readers are indexed from their text, and what that changes is
            // passed on in turn.
            let open = self
                .docs
                .iter()
                .filter(|(_, doc)| self.ws.index.file_id(&doc.path).is_some_and(|id| reached.contains(&id)));
            let readers: Vec<Url> = open.map(|(uri, _)| uri.clone()).collect();
            self.sync_readers = !readers.is_empty();
            self.dirty.extend(readers);
            self.index_dirty();
        }
    }

    /// The files of the open documents.
    fn open_files(&self) -> FxHashSet<crate::index::FileId> {
        self.docs.values().filter_map(|doc| self.ws.index.file_id(&doc.path)).collect()
    }

    /// Indexes the documents edited since the index last held them.
    fn index_dirty(&mut self) {
        self.diagnostics_pending |= !self.dirty.is_empty();
        let mut relink = false;
        // The same order whatever the paths hash to. Calls to a `---@callback` wrapper are only
        // recognized once the wrapper is indexed.
        let mut dirty: Vec<Url> = std::mem::take(&mut self.dirty).into_iter().collect();
        dirty.sort();
        dirty.sort_by_key(|uri| !self.docs.get(uri).is_some_and(|doc| doc.text.contains("@callback")));
        // The documents in the order they were indexed, with whether that changed what they declare.
        let mut indexed = Vec::new();
        for uri in dirty {
            if let Some(doc) = self.docs.get_mut(&uri) {
                // A full scan reallocates file IDs, including the reserved slots for manifests.
                doc.file = self.ws.index.allocate(&doc.path);
                let is_source = !qbx_lua_analysis::project::is_not_source(doc.text.as_bytes());
                if !doc.is_manifest() && is_source && !self.ws.lint_config.is_excluded(&doc.path) {
                    relink |= self.ws.index.file(doc.file).is_none();
                    let changed = self.index_document(&uri);
                    indexed.push((uri, changed));
                }
            }
        }
        if relink {
            self.ws.link_imports();
        }
        // Each document was indexed against the others as the index held them, so those before the
        // last one whose declarations changed may have missed one of them, like the `Players`
        // that types `self` in `function Players:rename()`. Indexed again, they move to the end, and
        // what they change in turn may be what the others missed.
        for _ in 1..MAX_INDEX_PASSES {
            let stale = indexed.iter().rposition(|(_, changed)| *changed).unwrap_or(0);
            if stale == 0 {
                break;
            }
            indexed.rotate_left(stale);
            let count = indexed.len();
            for (uri, changed) in &mut indexed[count - stale..] {
                *changed = self.index_document(uri);
            }
        }
    }

    /// Indexes an open document, telling whether that changed what it declares.
    fn index_document(&mut self, uri: &Url) -> bool {
        let Some(doc) = self.docs.get_mut(uri) else { return false };
        let mut changes = Changes::default();
        doc.file = self.ws.index_document(&doc.path, &doc.text, &doc.chunk, &doc.resolution, &mut changes);
        let changed = !changes.is_empty();
        for (file, reads) in changes {
            self.pending.entry(file).or_default().extend(reads);
        }
        changed
    }

    fn publish_dirty(&mut self) {
        self.flush_index();
        if !std::mem::take(&mut self.diagnostics_pending) {
            return;
        }
        let crossrefs = self.ws.crossrefs();
        let uris: Vec<Url> = self.docs.keys().cloned().collect();
        for uri in uris {
            self.publish(&uri, &crossrefs);
        }
    }

    /// Lints the files nobody has open, so the Problems panel covers the whole workspace. Each file
    /// is parsed, checked and dropped again; only the diagnostics leave this function. A message that
    /// arrives meanwhile is answered first: the pass stops after the file it is on and goes on later.
    fn publish_workspace(&mut self) {
        if self.workspace_stale {
            self.workspace_pass = None;
        }
        let Some(mut pass) = self.workspace_pass.take().or_else(|| self.start_workspace_pass()) else { return };
        let rule_settings = self.settings.rule_settings();
        let crossrefs = self.ws.crossrefs();
        // A client spells the URI of a file in its own way, as VS Code does with `file:///c%3A/...`,
        // so the documents it has open are found by path. Reporting an open file here as well would
        // replace what it shows with this list, which has no hints.
        let open: FxHashMap<PathBuf, Url> =
            self.docs.iter().map(|(uri, doc)| (normalize_path(&doc.path), uri.clone())).collect();
        while let Some(target) = pass.targets.pop() {
            pass.checked.insert(target.uri.clone());
            if let Some(doc) = open.get(&normalize_path(&target.path)).and_then(|uri| self.docs.get(uri)) {
                if let Some(resource) = target.resource {
                    let usage = qbx_lua_analysis::locale::locale_usage(&doc.chunk);
                    pass.locale_usage.entry(resource).or_default().push(usage);
                }
                self.workspace_reported.remove(&target.uri);
            } else if let Ok(text) = qbx_lua_analysis::project::read_source(&target.path) {
                let (mut found, usage) =
                    check::file_diagnostics(&mut self.ws, &target, text, &rule_settings, &crossrefs);
                if let Some(resource) = target.resource {
                    pass.locale_usage.entry(resource).or_default().push(usage);
                }
                found.retain(|d| d.severity != Some(DiagnosticSeverity::HINT));
                found.sort_by_key(|d| d.severity.map_or(4, |s| if s == DiagnosticSeverity::ERROR { 0 } else { 1 }));
                found.truncate(MAX_PROBLEMS_PER_CLOSED_FILE);
                self.report_closed(target.uri, found);
            }
            if !self.connection.receiver.is_empty() {
                self.workspace_pass = Some(pass);
                return;
            }
        }
        // The keys a resource uses are only all known when each of its files was checked.
        let usages = std::mem::take(&mut pass.locale_usage);
        let usages: Vec<_> = usages.into_iter().filter(|(resource, _)| pass.in_scope(Some(*resource))).collect();
        for (resource, usages) in usages {
            let Some((uri, found)) = check::unused_locale_keys(&self.ws, resource, usages, &rule_settings) else {
                continue;
            };
            pass.checked.insert(uri.clone());
            self.report_closed(uri, found);
        }
        if pass.everything {
            let gone: Vec<Url> =
                self.workspace_reported.iter().filter(|uri| !pass.checked.contains(*uri)).cloned().collect();
            for uri in gone {
                self.workspace_reported.remove(&uri);
                let is_open = uri_to_path(&uri).is_some_and(|path| open.contains_key(&normalize_path(&path)));
                if !is_open {
                    self.notify::<notif::PublishDiagnostics>(PublishDiagnosticsParams {
                        uri,
                        diagnostics: Vec::new(),
                        version: None,
                    });
                }
            }
        }
    }

    fn start_workspace_pass(&mut self) -> Option<WorkspacePass> {
        let everything = std::mem::take(&mut self.workspace_stale);
        let scope = std::mem::take(&mut self.stale_resources);
        let stale_files = std::mem::take(&mut self.stale_files);
        if !everything && scope.is_empty() && stale_files.is_empty() {
            return None;
        }
        let mut pass = WorkspacePass {
            everything,
            scope,
            targets: Vec::new(),
            checked: FxHashSet::default(),
            locale_usage: FxHashMap::default(),
        };
        let settings = &self.settings.diagnostics;
        if settings.enable.unwrap_or(true) && settings.workspace.unwrap_or(true) {
            pass.targets = check::targets(
                &self.ws,
                |id, file| pass.in_scope(file.resource) || stale_files.contains(&id),
                |id| pass.in_scope(Some(id)),
            );
            pass.targets.reverse();
        }
        Some(pass)
    }

    /// Shows what a closed file reports, or clears what it showed before.
    fn report_closed(&mut self, uri: Url, found: Vec<Diagnostic>) {
        if found.is_empty() {
            if !self.workspace_reported.remove(&uri) {
                return;
            }
        } else {
            self.workspace_reported.insert(uri.clone());
        }
        self.notify::<notif::PublishDiagnostics>(PublishDiagnosticsParams { uri, diagnostics: found, version: None });
    }

    fn mark_resource_stale(&mut self, uri: &Url) {
        let Some(path) = uri_to_path(uri) else { return };
        let resource = match self.ws.index.file_id(&path).and_then(|id| self.ws.index.file(id)) {
            Some(file) => file.resource,
            None => self.ws.index.resources.iter().position(|r| r.manifest_path == path).map(|id| id as u32),
        };
        self.stale_resources.insert(resource);
    }

    /// The resource `path` belongs to: that of its indexed file, or else the innermost resource
    /// folder it is in.
    fn resource_at(&self, path: &std::path::Path) -> Option<crate::index::ResourceId> {
        if let Some(file) = self.ws.index.file_id(path).and_then(|id| self.ws.index.file(id)) {
            return file.resource;
        }
        let resources = self.ws.index.resources.iter().enumerate();
        let containing = resources.filter(|(_, resource)| path.starts_with(&resource.root));
        containing.max_by_key(|(_, resource)| resource.root.components().count()).map(|(id, _)| id as u32)
    }

    fn publish(&self, uri: &Url, crossrefs: &qbx_lua_analysis::crossref::CrossRefs) {
        let Some(doc) = self.docs.get(uri) else { return };
        let diagnostics = if self.settings.diagnostics.enable.unwrap_or(true) {
            diagnostics::diagnostics(&self.ws, doc, &self.settings.rule_settings(), crossrefs)
        } else {
            Vec::new()
        };
        self.notify::<notif::PublishDiagnostics>(PublishDiagnosticsParams {
            uri: uri.clone(),
            diagnostics,
            version: Some(doc.version),
        });
    }

    fn handle_notification(&mut self, notification: Notification) {
        let Notification { method, params } = notification;
        match method.as_str() {
            notif::DidOpenTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<DidOpenTextDocumentParams>(params) else { return };
                let item = params.text_document;
                let Some(path) = uri_to_path(&item.uri) else { return };
                // The open document is reported under the client's spelling of its URI from here on,
                // so what the files nobody has open reported under another, as the index spells it,
                // is cleared: the workspace pass leaves an open file alone.
                let opened = normalize_path(&path);
                let spelled_otherwise: Vec<Url> = self
                    .workspace_reported
                    .iter()
                    .filter(|uri| **uri != item.uri && uri_to_path(uri).is_some_and(|p| normalize_path(&p) == opened))
                    .cloned()
                    .collect();
                for uri in spelled_otherwise {
                    self.workspace_reported.remove(&uri);
                    let cleared = PublishDiagnosticsParams { uri, diagnostics: Vec::new(), version: None };
                    self.notify::<notif::PublishDiagnostics>(cleared);
                }
                let mut doc = Document::new(item.uri.clone(), path, item.version, item.text);
                if doc.is_manifest() {
                    self.ws.side_and_resource(&doc.path);
                    doc.file = self.ws.index.allocate(&doc.path);
                }
                self.dirty.insert(item.uri.clone());
                self.docs.insert(item.uri, doc);
            }
            notif::DidChangeTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<DidChangeTextDocumentParams>(params) else { return };
                let uri = params.text_document.uri;
                if let Some(doc) = self.docs.get_mut(&uri) {
                    doc.apply_changes(params.text_document.version, params.content_changes);
                    self.dirty.insert(uri);
                }
            }
            notif::DidSaveTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<DidSaveTextDocumentParams>(params) else { return };
                let uri = params.text_document.uri;
                if let Some(path) = uri_to_path(&uri).filter(|p| is_manifest_file(p)) {
                    self.ws.reload_manifest(&path);
                }
                self.mark_resource_stale(&uri);
                self.dirty.insert(uri);
                self.sync_readers = true;
            }
            notif::DidCloseTextDocument::METHOD => {
                let Ok(params) = serde_json::from_value::<DidCloseTextDocumentParams>(params) else { return };
                let uri = params.text_document.uri;
                if let Some(doc) = self.docs.remove(&uri) {
                    if !doc.is_manifest() {
                        // What the document declared without saving is gone again for its readers too.
                        self.ws.index_path_tracked(&doc.path, FileOrigin::Workspace, &mut self.pending);
                        self.sync_readers = true;
                    }
                }
                self.dirty.remove(&uri);
                self.mark_resource_stale(&uri);
                // From here on the file is reported with the files nobody has open, under the URI
                // the index has for it. When the client spelled it differently, what the open
                // document showed is cleared under the client's spelling.
                let file = uri_to_path(&uri).and_then(|path| self.ws.index.file_id(&path));
                match file.and_then(|id| self.ws.index.file(id)).map(|file| file.uri.clone()) {
                    Some(indexed) if indexed != uri => {
                        let cleared = PublishDiagnosticsParams { uri, diagnostics: Vec::new(), version: None };
                        self.notify::<notif::PublishDiagnostics>(cleared);
                        self.workspace_reported.insert(indexed);
                    }
                    _ => {
                        self.workspace_reported.insert(uri);
                    }
                }
            }
            notif::DidChangeWatchedFiles::METHOD => {
                let Ok(params) = serde_json::from_value::<DidChangeWatchedFilesParams>(params) else { return };
                self.watched_files_changed(params.changes);
            }
            notif::DidChangeConfiguration::METHOD => {
                let Ok(params) = serde_json::from_value::<DidChangeConfigurationParams>(params) else { return };
                let section = params.settings.get("qbxLua").cloned().unwrap_or(params.settings);
                if let Ok(settings) = serde_json::from_value::<Settings>(section) {
                    self.ws.strict_setting = settings.diagnostics.strict;
                    self.settings = settings;
                    self.workspace_stale = true;
                    self.dirty.extend(self.docs.keys().cloned());
                }
            }
            _ => {}
        }
    }

    fn watched_files_changed(&mut self, changes: Vec<FileEvent>) {
        // Saving an open document also writes it to disk, which the client reports here as well. The
        // save already marked what it changes as stale, so the write changes nothing more, except for
        // a manifest, which may change what every resource imports.
        let open: FxHashSet<PathBuf> = self.docs.values().map(|doc| normalize_path(&doc.path)).collect();
        let saved_open_script = |change: &FileEvent| {
            change.typ == FileChangeType::CHANGED
                && uri_to_path(&change.uri)
                    .is_some_and(|path| !is_manifest_file(&path) && open.contains(&normalize_path(&path)))
        };
        let changes: Vec<FileEvent> = changes.into_iter().filter(|change| !saved_open_script(change)).collect();
        if changes.is_empty() {
            return;
        }
        // Manifests, the configured imports and new files that a glob import names change which
        // files each resource imports.
        let mut relink = false;
        let mut config_changed = false;
        // Server configs change the convars every file may read, so everything is checked again.
        let mut everything = false;
        // The resources the changed files belong to, whose other files and locale keys may follow.
        let mut resources: FxHashSet<Option<crate::index::ResourceId>> = FxHashSet::default();
        // The files that read what a changed file declares follow it, whatever order the changes came
        // in. The readers of what a deleted file declared can only be found while it is indexed.
        let deleted: Changes = changes
            .iter()
            .filter(|change| change.typ == FileChangeType::DELETED)
            .filter_map(|change| self.ws.index.file_id(&uri_to_path(&change.uri)?))
            .filter_map(|id| Some((id, self.ws.index.changes(Some(self.ws.index.file(id)?), None))))
            .collect();
        let mut stale = self.ws.index.readers_of(&deleted, &FxHashSet::default());
        let mut changed = Changes::default();
        for change in changes {
            let Some(path) = uri_to_path(&change.uri) else { continue };
            if path.extension().is_some_and(|e| e == "cfg") {
                qbx_lua_analysis::startup::clear_cache();
                everything = true;
            } else if path.extension().is_some_and(|e| e == "toml") || is_lua_ls_config(&path) {
                config_changed = true;
            } else if is_manifest_file(&path) {
                // A manifest appearing or vanishing changes which resources count as installed.
                qbx_lua_analysis::startup::clear_cache();
                self.ws.reload_manifest(&path);
                relink = true;
            } else if change.typ == FileChangeType::DELETED {
                resources.insert(self.resource_at(&path));
                let indexed = self.ws.index.file_id(&path).and_then(|id| self.ws.index.file(id)).map(|f| f.uri.clone());
                self.ws.index.remove_file(&path);
                // Nothing checks a file that is gone again, so what it showed is cleared here, under
                // the index's spelling of its URI as well as the client's.
                for uri in indexed.into_iter().chain([change.uri]) {
                    if self.workspace_reported.remove(&uri) {
                        let cleared = PublishDiagnosticsParams { uri, diagnostics: Vec::new(), version: None };
                        self.notify::<notif::PublishDiagnostics>(cleared);
                    }
                }
            } else if path.extension().is_some_and(|e| e == "lua") {
                if !self.docs.contains_key(&change.uri) {
                    self.ws.index_path_tracked(&path, FileOrigin::Workspace, &mut changed);
                }
                relink |= change.typ == FileChangeType::CREATED;
                resources.insert(self.resource_at(&path));
            } else {
                // A locale file changes which keys the scripts of its resource may use.
                resources.insert(self.resource_at(&path));
            }
        }
        if config_changed {
            if let Some(root) = self.ws.roots.first() {
                self.ws.lint_config = qbx_lua_analysis::Config::discover(root);
            }
            self.ws.resync_sides();
            self.log_config_notes();
        }
        if relink || config_changed {
            self.ws.link_imports();
        }
        stale.extend(self.ws.index.readers_of(&changed, &FxHashSet::default()));
        let refreshed = self.ws.refresh_readers(stale, &self.open_files(), MAX_INDEX_PASSES);
        if everything || relink || config_changed {
            self.workspace_stale = true;
        } else {
            // Only the resources of the changed files, the readers of what they declare and the
            // resources of those that now declare something differently are checked again, as after
            // a save: checking the whole workspace takes seconds in a large one.
            let changed = refreshed.changed.iter().filter_map(|id| self.ws.index.file(*id));
            resources.extend(changed.map(|file| file.resource));
            self.stale_resources.extend(resources);
            self.stale_files.extend(refreshed.reached);
        }
        self.dirty.extend(self.docs.keys().cloned());
        self.sync_readers = true;
    }

    fn handle_request(&mut self, request: Request) -> Response {
        let id = request.id.clone();
        match self.dispatch(request) {
            Ok(value) => Response { id, result: Some(value), error: None },
            Err(message) => Response::new_err(id, ErrorCode::InvalidParams as i32, message),
        }
    }

    fn doc(&self, uri: &Url) -> Result<&Document, String> {
        self.docs.get(uri).ok_or_else(|| format!("document is not open: {uri}"))
    }

    fn dispatch(&mut self, request: Request) -> Result<Value, String> {
        fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
            serde_json::from_value(value).map_err(|e| e.to_string())
        }
        fn reply<T: serde::Serialize>(value: T) -> Result<Value, String> {
            serde_json::to_value(value).map_err(|e| e.to_string())
        }

        let Request { method, params: raw, .. } = request;
        match method.as_str() {
            req::Completion::METHOD => {
                let p: CompletionParams = params(raw)?;
                let doc = self.doc(&p.text_document_position.text_document.uri)?;
                let position = p.text_document_position.position;
                let trigger = p.context.as_ref().and_then(|context| context.trigger_character.as_deref());
                reply(completion::completion(
                    &self.ws,
                    doc,
                    position,
                    self.snippet_support,
                    self.trigger_suggest,
                    trigger,
                ))
            }
            req::ResolveCompletionItem::METHOD => reply(completion::resolve(params(raw)?)),
            req::HoverRequest::METHOD => {
                let p: hover::LevelHoverParams = params(raw)?;
                let doc = self.doc(&p.params.text_document_position_params.text_document.uri)?;
                let level = p.level.or(self.settings.hover.verbosity).unwrap_or(1);
                let level = level.clamp(0, hover::MAX_LEVEL.into()) as u32;
                reply(hover::hover(&self.ws, doc, p.params.text_document_position_params.position, level))
            }
            req::SignatureHelpRequest::METHOD => {
                let p: SignatureHelpParams = params(raw)?;
                let doc = self.doc(&p.text_document_position_params.text_document.uri)?;
                reply(signature::signature_help(&self.ws, doc, p.text_document_position_params.position))
            }
            req::GotoDefinition::METHOD => {
                let p: GotoDefinitionParams = params(raw)?;
                let doc = self.doc(&p.text_document_position_params.text_document.uri)?;
                reply(definition::definition(&self.ws, doc, p.text_document_position_params.position))
            }
            req::GotoTypeDefinition::METHOD => {
                let p: GotoDefinitionParams = params(raw)?;
                let doc = self.doc(&p.text_document_position_params.text_document.uri)?;
                reply(definition::type_definition(&self.ws, doc, p.text_document_position_params.position))
            }
            req::GotoImplementation::METHOD => {
                let p: GotoDefinitionParams = params(raw)?;
                let doc = self.doc(&p.text_document_position_params.text_document.uri)?;
                reply(definition::implementation(&self.ws, doc, p.text_document_position_params.position))
            }
            req::References::METHOD => {
                let p: ReferenceParams = params(raw)?;
                let doc = self.doc(&p.text_document_position.text_document.uri)?;
                reply(references::references(
                    &self.ws,
                    &self.docs,
                    doc,
                    p.text_document_position.position,
                    p.context.include_declaration,
                ))
            }
            req::DocumentHighlightRequest::METHOD => {
                let p: DocumentHighlightParams = params(raw)?;
                let doc = self.doc(&p.text_document_position_params.text_document.uri)?;
                reply(references::highlights(&self.ws, doc, p.text_document_position_params.position))
            }
            req::PrepareRenameRequest::METHOD => {
                let p: TextDocumentPositionParams = params(raw)?;
                reply(references::prepare_rename(&self.ws, self.doc(&p.text_document.uri)?, p.position))
            }
            req::Rename::METHOD => {
                let p: RenameParams = params(raw)?;
                let doc = self.doc(&p.text_document_position.text_document.uri)?;
                reply(references::rename(&self.ws, &self.docs, doc, p.text_document_position.position, &p.new_name))
            }
            req::DocumentSymbolRequest::METHOD => {
                let p: DocumentSymbolParams = params(raw)?;
                reply(DocumentSymbolResponse::Nested(symbols::document_symbols(self.doc(&p.text_document.uri)?)))
            }
            req::WorkspaceSymbolRequest::METHOD => {
                let p: WorkspaceSymbolParams = params(raw)?;
                reply(symbols::workspace_symbols(&self.ws, &p.query))
            }
            req::CodeActionRequest::METHOD => {
                let p: CodeActionParams = params(raw)?;
                reply(code_action::code_actions(self.doc(&p.text_document.uri)?, &p.context.diagnostics))
            }
            req::FoldingRangeRequest::METHOD => {
                let p: FoldingRangeParams = params(raw)?;
                reply(folding::folding_ranges(self.doc(&p.text_document.uri)?))
            }
            req::InlayHintRequest::METHOD => {
                let p: InlayHintParams = params(raw)?;
                if self.settings.inlay_hints.enable == Some(false) {
                    return reply(Vec::<InlayHint>::new());
                }
                reply(inlay::inlay_hints(&self.ws, self.doc(&p.text_document.uri)?, p.range))
            }
            req::SemanticTokensFullRequest::METHOD => {
                let p: SemanticTokensParams = params(raw)?;
                if self.settings.semantic_tokens.enable == Some(false) {
                    return reply(SemanticTokens::default());
                }
                reply(semantic_tokens::semantic_tokens(&self.ws, self.doc(&p.text_document.uri)?))
            }
            req::OnTypeFormatting::METHOD => {
                let p: DocumentOnTypeFormattingParams = params(raw)?;
                let doc = self.doc(&p.text_document_position.text_document.uri)?;
                reply(on_type::on_type_formatting(doc, p.text_document_position.position, &p.ch))
            }
            req::Formatting::METHOD => {
                let p: DocumentFormattingParams = params(raw)?;
                let doc = self.doc(&p.text_document.uri)?;
                // Without a qbxlint.toml the editor's own indentation settings decide.
                let options = self.ws.lint_config.format_for(&doc.path).unwrap_or_else(|| qbx_lua_fmt::FormatOptions {
                    indent_width: p.options.tab_size.max(1) as usize,
                    use_tabs: !p.options.insert_spaces,
                    ..qbx_lua_fmt::FormatOptions::default()
                });
                match qbx_lua_fmt::format(&doc.text, &options) {
                    Ok(text) if text == doc.text => reply(Vec::<TextEdit>::new()),
                    Ok(text) => {
                        let whole = Range::new(Position::new(0, 0), doc.position(doc.text.len() as u32));
                        reply(vec![TextEdit::new(whole, text)])
                    }
                    Err(error) => {
                        self.notify::<notif::ShowMessage>(ShowMessageParams {
                            typ: MessageType::WARNING,
                            message: format!("Qbox Lua could not format this file: {error}"),
                        });
                        Ok(Value::Null)
                    }
                }
            }
            "qbx/status" => Ok(json!({
                "files": self.ws.index.file_count(),
                "resources": self.ws.index.resources.len(),
                "openDocuments": self.docs.len(),
                "natives": qbx_fivem_data::native_count(),
            })),
            "qbx/rules" => {
                let rules: Vec<Value> = qbx_lua_analysis::rules::RULES
                    .iter()
                    .map(|rule| {
                        json!({
                            "code": rule.code,
                            "category": rule.category.label(),
                            "default": rule.default.map_or("off", qbx_lua_analysis::Severity::label),
                            "fixable": rule.fixable,
                            "summary": rule.summary,
                        })
                    })
                    .collect();
                Ok(json!(rules))
            }
            "qbx/sqlFunctions" => {
                Ok(json!({ "functions": crate::features::sql_functions::sql_functions(&self.ws.index) }))
            }
            "qbx/referenceSearch" => {
                if !raw.is_null() && !raw.is_object() {
                    return Err("reference search parameters must be an object or null".into());
                }
                let p = if raw.is_null() { reference::SearchParams::default() } else { params(raw)? };
                reply(reference::search(p)?)
            }
            "qbx/referenceDetail" => {
                if !raw.is_object() {
                    return Err("reference detail parameters must be an object".into());
                }
                reply(reference::detail(params(raw)?)?)
            }
            "qbx/resourceDetails" => {
                if !raw.is_object() {
                    return Err("resource details parameters must be an object containing a file URI".into());
                }
                reply(crate::features::resource_details::details(&self.ws.index, params(raw)?)?)
            }
            "qbx/workspaceHealth" => {
                if !raw.is_null() && !raw.as_object().is_some_and(|object| object.is_empty()) {
                    return Err("workspace health parameters must be null or an empty object".into());
                }
                reply(crate::features::workspace_health::health(&self.ws.index))
            }
            "qbx/nuiResource" => {
                if !raw.is_object() {
                    return Err("NUI resource parameters must be an object containing a file URI".into());
                }
                reply(crate::features::nui_resource::resource(&self.ws.index, params(raw)?)?)
            }
            "qbx/resourceAssets" => {
                if !raw.is_object() {
                    return Err("resource asset parameters must be an object containing a file URI".into());
                }
                reply(crate::features::resource_assets::resource(&self.ws.index, &self.docs, params(raw)?)?)
            }
            "qbx/resources" => {
                if !raw.is_object() {
                    return Err("resource listing parameters must be an object".into());
                }
                reply(crate::features::assistant::resources(&self.ws, params(raw)?)?)
            }
            "qbx/diagnostics" => {
                if !raw.is_object() {
                    return Err("diagnostic snapshot parameters must be an object".into());
                }
                reply(crate::features::assistant::diagnostic_snapshot(
                    &self.ws,
                    &self.docs,
                    params(raw)?,
                    self.settings.diagnostics.enable.unwrap_or(true),
                    &self.settings.rule_settings(),
                )?)
            }
            "qbx/symbolReferences" => {
                if !raw.is_object() {
                    return Err("symbol reference parameters must be an object".into());
                }
                reply(crate::features::assistant::symbol_references(&self.ws, &self.docs, params(raw)?)?)
            }
            "qbx/reindex" => {
                qbx_lua_analysis::startup::clear_cache();
                let stats = self.ws.scan();
                // File IDs start over, and the scan indexed every file against the others.
                self.pending.clear();
                self.log_config_notes();
                self.dirty.extend(self.docs.keys().cloned());
                // Restore unsaved text before any request or closed-file diagnostic can see the
                // rebuilt index. A second pass settles types shared between open documents.
                self.flush_index();
                self.ws.link_imports();
                self.dirty.extend(self.docs.keys().cloned());
                self.flush_index();
                self.stale_resources.clear();
                self.stale_files.clear();
                self.workspace_pass = None;
                self.workspace_stale = true;
                Ok(json!({ "files": stats.files, "resources": stats.resources, "millis": stats.millis as u64 }))
            }
            "qbx/fileInfo" => {
                let p: TextDocumentIdentifier = params(raw)?;
                let path = uri_to_path(&p.uri).ok_or("not a file uri")?;
                let entry = self.ws.index.file_id(&path).and_then(|id| self.ws.index.file(id));
                let resource = entry.and_then(|f| f.resource).and_then(|id| self.ws.index.resource(id));
                let side = match (entry.and_then(|f| f.side), resource, is_manifest_file(&path)) {
                    (_, _, true) => "manifest",
                    (Some(side), _, _) => side.label(),
                    (None, Some(_), _) => "module",
                    (None, None, _) => "standalone",
                };
                Ok(json!({ "side": side, "resource": resource.map(|r| r.name.to_string()) }))
            }
            "qbx/snippets" => {
                let doc =
                    serde_json::from_value::<TextDocumentIdentifier>(raw).ok().and_then(|p| self.docs.get(&p.uri));
                let snippets: Vec<Value> = completion::all_snippets(&self.ws, doc)
                    .into_iter()
                    .map(|s| {
                        let preview = completion::snippet_preview(&s.body);
                        json!({ "label": s.label, "description": s.description, "body": s.body, "preview": preview })
                    })
                    .collect();
                Ok(json!(snippets))
            }
            "qbx/quote" => {
                let doc =
                    serde_json::from_value::<TextDocumentIdentifier>(raw).ok().and_then(|p| self.docs.get(&p.uri));
                Ok(json!(completion::quote_of(&self.ws, doc).to_string()))
            }
            other => Err(format!("unsupported request: {other}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_index_edits_once_and_idle_time_still_publishes_them() {
        let (connection, client) = Connection::memory();
        let mut server = Server::new(connection, InitializeParams::default());
        let uri = Url::from_file_path(std::env::temp_dir().join("qbx-lua-ls-dirty.lua")).unwrap();
        let text_document = TextDocumentItem::new(uri, "lua".into(), 1, "Value = 1".into());
        server.handle_notification(Notification::new(
            notif::DidOpenTextDocument::METHOD.into(),
            DidOpenTextDocumentParams { text_document },
        ));
        server.flush_index();
        assert!(server.dirty.is_empty());
        server.publish_dirty();
        let published = client
            .receiver
            .try_iter()
            .filter(|m| matches!(m, Message::Notification(n) if n.method == notif::PublishDiagnostics::METHOD))
            .count();
        assert_eq!(published, 1);
    }

    #[test]
    fn completion_triggers_on_a_space_and_not_on_an_equals_sign() {
        let triggers = capabilities().completion_provider.and_then(|c| c.trigger_characters).unwrap_or_default();
        assert!(triggers.iter().any(|c| c == " "), "{triggers:?}");
        assert!(!triggers.iter().any(|c| c == "="), "Enter after a typed `=` makes a new line: {triggers:?}");
    }
}
