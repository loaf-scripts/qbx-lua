pub mod arguments;
pub mod assignments;
pub mod assistant;
pub mod callback_payloads;
pub mod casts;
pub mod class_cycles;
pub mod class_tables;
pub mod closes;
pub mod code_action;
pub mod comparisons;
pub mod completion;
pub mod definition;
pub mod deprecated;
pub mod diagnostics;
pub mod discards;
pub mod doc_names;
pub mod event_call;
pub mod expected;
pub mod folding;
pub mod hover;
pub mod injected_fields;
pub mod inlay;
pub mod member_refs;
mod native_argument;
pub mod nil_checks;
pub mod nui_resource;
pub mod on_type;
pub mod reference;
pub mod references;
pub mod resource_assets;
pub mod resource_details;
pub mod returns;
pub mod retyped_locals;
pub mod semantic_tokens;
pub mod signature;
pub mod sql_functions;
pub mod strict_classes;
pub mod symbols;
pub mod undefined_fields;
pub mod unknown_types;
pub mod visibility;
pub mod workspace_health;

use crate::document::Document;
use crate::infer::{FileContext, Infer};
use crate::workspace::Workspace;

/// Runs `f` with an inference of `doc` that reads types as its diagnostics check them, with `strict`
/// where the file has it, for the features that show types: hover, signature help, completion,
/// inlay hints and the declarations of a value's type.
pub fn with_infer<R>(ws: &Workspace, doc: &Document, f: impl FnOnce(&Infer) -> R) -> R {
    let strict_classes = |file| diagnostics::strict_by_default(ws, file);
    let ctx = FileContext::new(doc.file, &doc.text, &doc.chunk, &doc.resolution);
    let infer = Infer::new(&ctx, &ws.index).with_strict(ws.strict_for(&doc.path)).with_strict_classes(&strict_classes);
    f(&infer)
}

/// Runs `f` with an inference of `doc` that reads types without `strict`, for the features that find
/// code: definitions and references reach a field that code sets through a local after its
/// constructor, which a table has only without `strict`.
pub fn with_default_infer<R>(ws: &Workspace, doc: &Document, f: impl FnOnce(&Infer) -> R) -> R {
    let ctx = FileContext::new(doc.file, &doc.text, &doc.chunk, &doc.resolution);
    f(&Infer::new(&ctx, &ws.index))
}

pub fn markdown(value: String) -> lsp_types::MarkupContent {
    lsp_types::MarkupContent { kind: lsp_types::MarkupKind::Markdown, value }
}

pub fn lua_block(code: &str) -> String {
    format!("```lua\n{code}\n```")
}
