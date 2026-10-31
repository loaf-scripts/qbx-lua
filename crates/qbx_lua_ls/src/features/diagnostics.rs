use std::cell::OnceCell;
use std::path::Path;

use lsp_types::{Diagnostic, DiagnosticSeverity, DiagnosticTag, NumberOrString};
use qbx_lua_analysis::directives::Suppressions;
use qbx_lua_analysis::lint::all_files;
use qbx_lua_analysis::rules::{
    ASSIGN_TYPE_MISMATCH, CAST_LOCAL_TYPE, CAST_TYPE_MISMATCH, CIRCLE_DOC_CLASS, CLOSE_NON_OBJECT, DEPRECATED,
    DISCARD_RETURNS, IMPOSSIBLE_COMPARISON, INCOMPLETE_SIGNATURE_DOC, INJECT_FIELD, INVISIBLE, MISSING_FIELDS,
    MISSING_GLOBAL_DOC, MISSING_LOCAL_EXPORT_DOC, MISSING_PARAMETER, MISSING_RETURN, NEED_CHECK_NIL, NO_UNKNOWN,
    PARAM_TYPE_MISMATCH, REDUNDANT_PARAMETER, REDUNDANT_RETURN_VALUE, RETURN_TYPE_MISMATCH, UNDECLARED_FIELD,
    UNDEFINED_DOC_NAME, UNDEFINED_FIELD,
};
use qbx_lua_analysis::summary::summarize;
use qbx_lua_analysis::{
    check_file, check_manifest, FileConfig, FileInput, Level, ManifestInput, ResourceInput, Severity, Tag,
};
use qbx_lua_syntax::Span;
use serde::{Deserialize, Serialize};

use super::arguments::{mismatched_arguments, native_arg_kind};
use super::assignments::mismatched_assignments;
use super::callback_payloads::{missing_payloads, payloads, redundant_payloads, Payload};
use super::casts::mismatched_casts;
use super::class_cycles::circular_classes;
use super::class_tables::missing_fields;
use super::closes::unclosable_values;
use super::comparisons::{impossible_comparisons, Declared};
use super::deprecated::deprecated_uses;
use super::discards::discarded_returns;
use super::doc_names::{undefined_doc_names, unextended_functions};
use super::injected_fields::injected_fields;
use super::nil_checks::{unchecked_nils, UncheckedNils};
use super::returns::{mismatched_returns, missing_returns, redundant_returns};
use super::retyped_locals::retyped_locals;
use super::sql_functions::passes_query;
use super::strict_classes::undeclared_fields;
use super::undefined_fields::undefined_fields;
use super::unknown_types::{typed_by_declaration, unknown_types, unknown_values};
use super::visibility::invisible_members;
use crate::document::Document;
use crate::index::{FileId, FileOrigin};
use crate::infer::{FileContext, Infer};
use crate::workspace::Workspace;

pub const SOURCE: &str = "qbx-lint";

/// Carried in `Diagnostic.data` so code actions can offer the fix without re-running the linter.
#[derive(Serialize, Deserialize)]
pub struct FixData {
    pub title: String,
    pub edits: Vec<(lsp_types::Range, String)>,
    /// Whether it changes what the code does, so that it is no preferred fix; see `Fix::suggestion`.
    #[serde(default)]
    pub suggestion: bool,
}

/// The diagnostic settings of the editor, which apply where the configuration file leaves them out.
#[derive(Clone, Debug, Default)]
pub struct RuleSettings {
    /// The level of each rule named, by code.
    pub levels: Vec<(String, Level)>,
    /// Whether the rules report what TypeScript's strict mode does beyond lua-language-server.
    pub strict: Option<bool>,
}

impl RuleSettings {
    /// Gives `config`, the configuration of one file, the settings it leaves out.
    pub fn apply(&self, config: &mut FileConfig) {
        for (code, level) in &self.levels {
            config.set_default(code, *level);
        }
        if let Some(strict) = self.strict {
            config.set_strict_default(strict);
        }
    }
}

/// The level that a setting names: `off`, `hint`, `info`, `warning` or `warn`, or `error`.
pub fn parse_level(text: &str) -> Option<Level> {
    Some(match text {
        "off" => Level::Off,
        "hint" => Level::Hint,
        "info" => Level::Info,
        "warning" | "warn" => Level::Warning,
        "error" => Level::Error,
        _ => return None,
    })
}

pub fn is_silenced(ws: &Workspace, path: &Path) -> bool {
    ws.lint_config.is_excluded(path) || ws.lint_config.ignores_diagnostics(path)
}

/// Whether `strict_classes` makes the classes declared in `file` strict. Only the workspace files
/// whose diagnostics are reported follow it, so third-party classes stay loose unless they say
/// otherwise.
pub(super) fn strict_by_default(ws: &Workspace, file: FileId) -> bool {
    ws.index.file(file).is_some_and(|f| {
        f.origin == FileOrigin::Workspace && ws.lint_config.strict_classes_at(&f.path) && !is_silenced(ws, &f.path)
    })
}

/// What the type checks of one file share: one inference, whose cache of the types of locals each
/// check fills for the next, and the `@callback` wrapper calls the file makes.
struct CheckInput<'a> {
    ws: &'a Workspace,
    doc: &'a Document,
    infer: &'a Infer<'a>,
    payloads: OnceCell<Vec<Payload<'a>>>,
    /// The inline comments that suppress rules in the file.
    suppressions: Suppressions,
    /// The `ignore_unused_prefix` of the file, whose names `no-unknown` leaves alone too.
    unused_prefix: String,
}

impl<'a> CheckInput<'a> {
    fn payloads(&self) -> &[Payload<'a>] {
        self.payloads.get_or_init(|| payloads(self.infer, &self.doc.chunk))
    }

    /// Whether an inline comment suppresses `code` where `span` starts.
    fn is_suppressed(&self, code: &str, span: Span) -> bool {
        self.suppressions.is_suppressed(code, self.doc.lines.line_of(span.start))
    }
}

/// Adds to `found`, the linter's findings, those of rules qbx-lint registers but cannot check,
/// because they need the LuaCATS types only the server indexes, and the parts of `missing-parameter`,
/// `redundant-parameter` and `deprecated` that depend on the handler a `@callback` wrapper call
/// reaches or on the `---@deprecated` annotations of other files. Inline
/// suppression comments apply to them as they do to the linter's own. Removes the linter's findings
/// of parameters without `@param` that those types document.
fn type_diagnostics<'a>(
    ws: &'a Workspace,
    doc: &'a Document,
    infer: &'a Infer<'a>,
    config: &FileConfig,
    found: &mut Vec<qbx_lua_analysis::Diagnostic>,
) {
    type Check = fn(&CheckInput) -> Vec<(Span, String)>;
    let checks: [(&'static str, Check); 22] = [
        (UNDEFINED_DOC_NAME, |input| {
            let side = input.ws.index.file(input.doc.file).and_then(|f| f.side);
            let mut out = undefined_doc_names(input.infer, &input.doc.text, &input.doc.chunk, side);
            out.extend(unextended_functions(input.infer, &input.doc.text, &input.doc.chunk));
            out
        }),
        (CIRCLE_DOC_CLASS, |input| circular_classes(input.infer, &input.doc.chunk)),
        (MISSING_FIELDS, |input| missing_fields(input.infer, &input.doc.chunk)),
        (ASSIGN_TYPE_MISMATCH, |input| mismatched_assignments(input.infer, &input.doc.chunk)),
        (PARAM_TYPE_MISMATCH, |input| mismatched_arguments(input.infer, &input.doc.chunk, input.payloads())),
        (UNDECLARED_FIELD, |input| {
            // Without a strict class there is nothing to find, so no assignment needs its type inferred.
            if !input.ws.lint_config.strict_classes_anywhere() && !input.ws.index.has_strict_class() {
                return Vec::new();
            }
            undeclared_fields(input.infer, &input.doc.chunk, |file| strict_by_default(input.ws, file))
        }),
        (INJECT_FIELD, |input| {
            injected_fields(input.infer, &input.doc.chunk, |file| strict_by_default(input.ws, file))
        }),
        (UNDEFINED_FIELD, |input| {
            undefined_fields(input.infer, &input.doc.chunk, |file| strict_by_default(input.ws, file))
        }),
        (INVISIBLE, |input| invisible_members(input.infer, &input.doc.chunk)),
        (RETURN_TYPE_MISMATCH, |input| mismatched_returns(input.infer, &input.doc.chunk)),
        (MISSING_RETURN, |input| missing_returns(input.infer, &input.doc.chunk)),
        (REDUNDANT_RETURN_VALUE, |input| redundant_returns(input.infer, &input.doc.chunk)),
        (DISCARD_RETURNS, |input| discarded_returns(input.infer, &input.doc.chunk)),
        (DEPRECATED, |input| deprecated_uses(input.infer, &input.doc.chunk)),
        (CAST_TYPE_MISMATCH, |input| mismatched_casts(input.infer)),
        (CAST_LOCAL_TYPE, |input| retyped_locals(input.infer, &input.doc.chunk)),
        (CLOSE_NON_OBJECT, |input| unclosable_values(input.infer, &input.doc.chunk)),
        (MISSING_PARAMETER, |input| missing_payloads(input.infer, input.payloads())),
        (REDUNDANT_PARAMETER, |input| redundant_payloads(input.payloads())),
        (NO_UNKNOWN, |input| {
            let prefix = &input.unused_prefix;
            let mut out = unknown_types(input.infer, prefix);
            out.extend(unknown_values(input.infer, &input.doc.chunk, input.payloads(), prefix));
            out
        }),
        (IMPOSSIBLE_COMPARISON, |input| impossible_comparisons(input.infer, &input.doc.chunk)),
        (NEED_CHECK_NIL, |input| {
            let UncheckedNils { reads, arguments } = unchecked_nils(input.infer, &input.doc.chunk);
            // lua-language-server reports a value that may be nil passed for a parameter as a
            // `param-type-mismatch`, so code written for it suppresses that rule there.
            let suppressed = |(span, _): &(Span, String)| input.is_suppressed(PARAM_TYPE_MISMATCH, *span);
            reads.into_iter().chain(arguments.into_iter().filter(|finding| !suppressed(finding))).collect()
        }),
    ];
    let suppressions = Suppressions::parse(&doc.text, &doc.chunk.comments, &doc.lines);
    let unused_prefix = config.ignore_unused_prefix.clone();
    let input = CheckInput { ws, doc, infer, payloads: OnceCell::new(), suppressions, unused_prefix };
    // A parameter typed by what its function is written as, such as the `fun(source: number, ...)`
    // of a callback wrapper, needs no `@param` of its own. The linter only knows the function types
    // that the functions of its resource document.
    let missing_docs = [MISSING_GLOBAL_DOC, MISSING_LOCAL_EXPORT_DOC, INCOMPLETE_SIGNATURE_DOC];
    if missing_docs.iter().any(|code| config.severity(code).is_some()) {
        found.retain(|d| !missing_docs.contains(&d.code) || !typed_by_declaration(infer, d.span));
    }
    for (code, check) in checks {
        let Some(severity) = config.severity(code) else { continue };
        let tag = (code == DEPRECATED).then_some(Tag::Deprecated);
        found.extend(
            check(&input)
                .into_iter()
                .filter(|(span, _)| !input.is_suppressed(code, *span))
                .map(|(span, message)| qbx_lua_analysis::Diagnostic { code, severity, span, message, tag, fix: None }),
        );
    }
}

pub fn diagnostics(
    ws: &Workspace,
    doc: &Document,
    settings: &RuleSettings,
    crossrefs: &qbx_lua_analysis::crossref::CrossRefs,
) -> Vec<Diagnostic> {
    diagnostics_with_support(ws, doc, settings, crossrefs, None)
}

pub(crate) struct DiagnosticSupport<'a> {
    pub locale: Option<&'a qbx_lua_analysis::locale::LocaleFile>,
    pub resource_files: &'a [String],
    pub inventory_complete: bool,
    pub start_order: Option<&'a qbx_lua_analysis::startup::StartOrder>,
    pub start_order_complete: bool,
}

pub(crate) fn diagnostics_with_support(
    ws: &Workspace,
    doc: &Document,
    settings: &RuleSettings,
    crossrefs: &qbx_lua_analysis::crossref::CrossRefs,
    support: Option<&DiagnosticSupport<'_>>,
) -> Vec<Diagnostic> {
    // Escrow-encrypted and binary files can still be opened in the editor; they are not Lua.
    if qbx_lua_analysis::project::is_not_source(doc.text.as_bytes()) || is_silenced(ws, &doc.path) {
        return Vec::new();
    }
    let mut config = ws.lint_config.for_file(&doc.path);
    settings.apply(&mut config);
    if support.is_some_and(|support| !support.inventory_complete) {
        config.set(qbx_lua_analysis::rules::MANIFEST_MISSING_FILE, Level::Off);
    }
    if support.is_some_and(|support| !support.start_order_complete) {
        config.set(qbx_lua_analysis::rules::MANIFEST_MISSING_DEPENDENCY, Level::Off);
        config.set(qbx_lua_analysis::rules::RESOURCE_NOT_FOUND, Level::Off);
    }
    let entry = ws.index.file(doc.file);
    let resource_id = entry.and_then(|f| f.resource);
    let resource = resource_id.and_then(|id| ws.index.resource(id));

    let found = if doc.is_manifest() {
        let Some(resource) = resource.or_else(|| ws.index.resources.iter().find(|r| r.manifest_path == doc.path))
        else {
            return Vec::new();
        };
        let manifest = qbx_lua_analysis::manifest::Manifest::from_chunk(&doc.chunk);
        let files = if support.is_none() { all_files(&resource.root) } else { Vec::new() };
        check_manifest(&ManifestInput {
            source: &doc.text,
            chunk: &doc.chunk,
            manifest: &manifest,
            config: &config,
            resource_files: support.map_or(files.as_slice(), |support| support.resource_files),
            has_lua_scripts: !resource.files.is_empty(),
        })
    } else {
        let summary = summarize(&doc.text, &doc.chunk, &doc.resolution);
        let is_map = resource.is_some_and(|r| {
            r.manifest.is_map_file(&qbx_lua_analysis::project::relative_slash_path(&r.root, &doc.path))
        });
        if is_map {
            config.set(qbx_lua_analysis::rules::UNDEFINED_GLOBAL, Level::Off);
        }
        let env = resource_id.map(|id| ws.file_env(doc.file, id));
        let owned_order = if support.is_none() {
            resource.and_then(|r| qbx_lua_analysis::startup::StartOrder::discover(&r.root))
        } else {
            None
        };
        let start_order = support.and_then(|support| support.start_order).or(owned_order.as_deref());
        let started_before = resource.zip(start_order).map(|(r, order)| order.started_before(&r.name));
        let resource_input = match (resource, &env) {
            (Some(resource), Some(env)) => Some(ResourceInput {
                name: &resource.name,
                env,
                manifest: &resource.manifest,
                started_before: started_before.as_ref(),
                installed: start_order.map(|order| &order.installed),
                fxv2_natives: resource.uses_fxv2_natives(),
            }),
            _ => None,
        };
        let relative_path =
            resource.map(|r| qbx_lua_analysis::project::relative_slash_path(&r.root, &doc.path)).unwrap_or_default();
        let owned_locale = if support.is_none() {
            resource.and_then(|r| qbx_lua_analysis::locale::LocaleFile::load(&r.root))
        } else {
            None
        };
        let strict_classes = |file| strict_by_default(ws, file);
        let ctx = FileContext::new(doc.file, &doc.text, &doc.chunk, &doc.resolution);
        let infer = Infer::new(&ctx, &ws.index).with_strict(config.strict()).with_strict_classes(&strict_classes);
        let declared = Declared::new(&infer);
        let mut found = check_file(&FileInput {
            relative_path: &relative_path,
            source: &doc.text,
            chunk: &doc.chunk,
            resolution: &doc.resolution,
            summary: &summary,
            config: &config,
            side: entry.and_then(|f| f.side),
            resource: resource_input,
            crossrefs: Some(crossrefs),
            locale: support.and_then(|support| support.locale).or(owned_locale.as_ref()),
            value_count: Some(&|call| infer.value_count(call)),
            native_arg: Some(&|arg| native_arg_kind(&infer, &declared, arg)),
            takes_query: Some(&|call| passes_query(&infer, call)),
        });
        type_diagnostics(ws, doc, &infer, &config, &mut found);
        found
    };

    let positions = support.map(|_| super::assistant::InspectionPositions::new(&doc.text));
    found
        .into_iter()
        .take(if support.is_some() { 20_000 } else { usize::MAX })
        .map(|d| {
            let range = |span| positions.as_ref().map_or_else(|| doc.range(span), |positions| positions.range(span));
            let fix = d.fix.as_ref().map(|fix| FixData {
                title: fix.title.clone(),
                edits: fix.edits.iter().map(|e| (range(e.span), e.new_text.clone())).collect(),
                suggestion: fix.suggestion,
            });
            Diagnostic {
                range: range(d.span),
                severity: Some(match d.severity {
                    Severity::Error => DiagnosticSeverity::ERROR,
                    Severity::Warning => DiagnosticSeverity::WARNING,
                    Severity::Info => DiagnosticSeverity::INFORMATION,
                    Severity::Hint => DiagnosticSeverity::HINT,
                }),
                code: Some(NumberOrString::String(d.code.to_string())),
                source: Some(SOURCE.to_string()),
                message: d.message,
                tags: d.tag.map(|tag| {
                    vec![match tag {
                        Tag::Unnecessary => DiagnosticTag::UNNECESSARY,
                        Tag::Deprecated => DiagnosticTag::DEPRECATED,
                    }]
                }),
                data: fix.and_then(|f| serde_json::to_value(f).ok()),
                ..Diagnostic::default()
            }
        })
        .collect()
}
