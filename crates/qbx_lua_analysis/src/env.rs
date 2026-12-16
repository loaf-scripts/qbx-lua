use std::sync::{Arc, OnceLock};

use qbx_fivem_data::{Side, Stub, STUBS};
use qbx_lua_syntax::ast::*;
use qbx_lua_syntax::{parse, Comment, CommentKind, SmolStr};
use qbx_luacats::types::FunType;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::signature::{defined, global_key};

#[derive(Debug)]
pub struct BuiltinGlobal {
    pub side: Side,
    /// Whether it is a Lua standard library, such as `os`, rather than a CfxLua addition.
    pub library: bool,
    /// The fields the stubs define on it, with the side of the stubs that define each: `Shared` for
    /// one that the stubs of both sides define, and `Client` for the `Citizen.GetNative` that only
    /// the client has.
    pub fields: FxHashMap<SmolStr, Side>,
    pub deprecated: bool,
    pub deprecated_fields: FxHashSet<SmolStr>,
}

impl BuiltinGlobal {
    pub fn has_field(&self, field: &str) -> bool {
        self.fields.contains_key(field)
    }

    /// The side that has `field`, when the stubs define it.
    pub fn field_side(&self, field: &str) -> Option<Side> {
        self.fields.get(field).copied()
    }
}

#[derive(Debug, Default)]
pub struct Builtins {
    globals: FxHashMap<SmolStr, BuiltinGlobal>,
    /// The signatures of the functions the stubs define, by dotted path such as `string.rep`, with
    /// the side of the stub of each.
    functions: FxHashMap<SmolStr, Vec<(Side, Arc<FunType>)>>,
}

/// Library tables whose field set is fully known, so reading anything else is a bug.
const CLOSED_TABLES: &[&str] = &["string", "table", "os", "io", "coroutine", "utf8", "json", "Citizen"];

const EXTRA_GLOBALS: &[&str] = &["glm", "_ENV"];

impl Builtins {
    pub fn get(&self, name: &str) -> Option<&BuiltinGlobal> {
        self.globals.get(name)
    }

    pub fn is_defined(&self, name: &str, side: Side) -> bool {
        self.get(name).is_some_and(|g| g.side.is_available_on(side))
    }

    pub fn closed_table(&self, name: &str) -> Option<&BuiltinGlobal> {
        CLOSED_TABLES.contains(&name).then(|| self.get(name)).flatten()
    }

    pub fn names(&self) -> impl Iterator<Item = (&SmolStr, &BuiltinGlobal)> {
        self.globals.iter()
    }

    /// The signatures that the stubs of code on `side` declare for the function at `path`, such as
    /// `string.rep` or `print`.
    pub fn functions(&self, path: &str, side: Option<Side>) -> impl Iterator<Item = &Arc<FunType>> {
        let script_side = side.unwrap_or(Side::Shared);
        let defined = self.functions.get(path).into_iter().flatten();
        defined.filter(move |(stub_side, _)| stub_side.is_available_on(script_side)).map(|(_, fun)| fun)
    }

    fn entry(&mut self, name: &SmolStr, side: Side, library: bool) -> &mut BuiltinGlobal {
        self.globals.entry(name.clone()).or_insert_with(|| BuiltinGlobal {
            side,
            library,
            fields: FxHashMap::default(),
            deprecated: false,
            deprecated_fields: FxHashSet::default(),
        })
    }

    fn load_stub(&mut self, stub: &Stub) {
        let source = stub.source;
        let chunk = parse(source);
        for stmt in &chunk.block.stmts {
            let deprecated = leading_doc_lines(source, &chunk.comments, stmt.span.start)
                .iter()
                .any(|line| line.trim_start().starts_with("@deprecated"));
            match &stmt.kind {
                StmtKind::Function { name, func } => {
                    let member = name.path.first().or(name.method.as_ref());
                    self.define(stub, &name.base.text, member.map(|m| &m.text), deprecated);
                    let fields: Vec<&str> = name.path.iter().chain(&name.method).map(|n| n.text.as_str()).collect();
                    if let Some(path) = global_key(&name.base.text, &fields) {
                        let signature = defined(source, &chunk.comments, stmt.span.start, func, name.method.is_some());
                        self.functions.entry(path).or_default().push((stub.side, signature));
                    }
                }
                StmtKind::Assign { targets, .. } => {
                    for target in targets {
                        match &target.kind {
                            ExprKind::Name(name) => self.define(stub, &name.text, None, deprecated),
                            ExprKind::Field { base, name, .. } => {
                                if let ExprKind::Name(base) = &base.kind {
                                    self.define(stub, &base.text, Some(&name.text), deprecated);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn define(&mut self, stub: &Stub, name: &SmolStr, field: Option<&SmolStr>, deprecated: bool) {
        let global = self.entry(name, stub.side, stub.library);
        match field {
            Some(field) => {
                let side = global.fields.entry(field.clone()).or_insert(stub.side);
                if *side != stub.side {
                    *side = Side::Shared;
                }
                if deprecated {
                    global.deprecated_fields.insert(field.clone());
                }
            }
            None => global.deprecated |= deprecated,
        }
    }
}

pub fn builtins() -> &'static Builtins {
    static BUILTINS: OnceLock<Builtins> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        let mut builtins = Builtins::default();
        for stub in STUBS {
            builtins.load_stub(stub);
        }
        for name in EXTRA_GLOBALS {
            builtins.entry(&SmolStr::new_static(name), Side::Shared, false);
        }
        builtins
    })
}

/// The `---` doc lines directly above `offset`, top to bottom, with the `---` prefix removed. Like
/// LuaLS, other comments on lines of their own are passed over, so a `-- qbx-lint:` directive
/// between the docs and the code keeps them; a blank line or code ends the block.
pub fn leading_doc_lines<'a>(source: &'a str, comments: &[Comment], offset: u32) -> Vec<&'a str> {
    let mut lines = Vec::new();
    let mut cursor = offset;
    let end = comments.partition_point(|c| c.span.end <= offset);
    for comment in comments[..end].iter().rev() {
        // Code in the gap ends the search before its newlines are counted, which would read the
        // whole file between a comment at its top and a function argument far below.
        let gap = &source[comment.span.end as usize..cursor as usize];
        if !gap.trim().is_empty() || gap.bytes().filter(|b| *b == b'\n').count() > 1 {
            break;
        }
        if !source[..comment.span.start as usize].rsplit('\n').next().unwrap_or("").trim().is_empty() {
            break;
        }
        if let Some(doc) = comment.span.text(source).strip_prefix("---") {
            lines.push(doc);
        }
        cursor = comment.span.start;
    }
    lines.reverse();
    lines
}

/// The `---` doc line written after the code that ends at `offset`, on the same line, with the `---`
/// prefix removed: the `@type table` of `local data = value ---@type table`, which
/// lua-language-server reads as the doc comment of that statement.
pub fn trailing_doc_line<'a>(source: &'a str, comments: &[Comment], offset: u32) -> Option<&'a str> {
    let comment = comments.get(comments.partition_point(|c| c.span.start < offset))?;
    let gap = &source[offset as usize..comment.span.start as usize];
    if gap.contains('\n') || !gap.trim_matches(|c: char| c.is_whitespace() || c == ';').is_empty() {
        return None;
    }
    comment.span.text(source).strip_prefix("---")
}

/// Where the doc comment of a function passed to a call is read: the `---` lines right above the
/// argument at `arg_start`, when the function starts a line of its own below them, as
/// lua-language-server binds them, or else those above `anchor`, the call or the statement it is
/// the value of.
pub fn argument_doc_anchor(source: &str, comments: &[Comment], arg_start: u32, anchor: u32) -> u32 {
    if leading_doc_lines(source, comments, arg_start).is_empty() {
        anchor
    } else {
        arg_start
    }
}

/// Runs of adjacent `---` line comments, each one annotation block. Like LuaLS, other comments
/// inside a run are passed over; a blank line or code ends it.
pub fn doc_blocks<'c>(source: &str, comments: &'c [Comment]) -> Vec<Vec<&'c Comment>> {
    let mut blocks: Vec<Vec<&Comment>> = Vec::new();
    let mut block: Vec<&Comment> = Vec::new();
    let mut previous_end: Option<u32> = None;
    for comment in comments {
        let adjacent = previous_end.is_some_and(|end| {
            let gap = &source[end as usize..comment.span.start as usize];
            gap.bytes().filter(|b| *b == b'\n').count() <= 1 && gap.trim().is_empty()
        });
        if !adjacent && !block.is_empty() {
            blocks.push(std::mem::take(&mut block));
        }
        if comment.kind == CommentKind::Line && comment.span.text(source).starts_with("---") {
            block.push(comment);
        }
        previous_end = Some(comment.span.end);
    }
    if !block.is_empty() {
        blocks.push(block);
    }
    blocks
}

/// Whether a `---@meta` line above the first statement marks the file as a definition file.
pub fn is_meta_file(source: &str, chunk: &Chunk) -> bool {
    let first_stmt = chunk.block.stmts.first().map_or(u32::MAX, |stmt| stmt.span.start);
    chunk
        .comments
        .iter()
        .take_while(|comment| comment.span.start < first_stmt)
        .any(|comment| is_meta_comment(comment.span.text(source)))
}

fn is_meta_comment(text: &str) -> bool {
    let doc = text.strip_prefix("---").unwrap_or_default();
    doc.trim_start().strip_prefix("@meta").is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stubs_define_the_runtime() {
        let builtins = builtins();
        for name in [
            "print",
            "pairs",
            "string",
            "Citizen",
            "Wait",
            "CreateThread",
            "exports",
            "json",
            "vector3",
            "vec3",
            "source",
        ] {
            assert!(builtins.is_defined(name, Side::Shared), "{name} should be a shared builtin");
        }
        assert!(builtins.is_defined("TriggerServerEvent", Side::Client));
        assert!(!builtins.is_defined("TriggerServerEvent", Side::Server));
        assert!(builtins.is_defined("TriggerClientEvent", Side::Server));
        assert!(!builtins.is_defined("TriggerClientEvent", Side::Client));
        for name in ["os", "io"] {
            let library = builtins.closed_table(name).unwrap();
            assert_eq!((library.side, library.library), (Side::Server, true), "{name}");
        }
        assert!(builtins.get("string").unwrap().library);
        assert!(!builtins.get("Citizen").unwrap().library);
        assert!(builtins.closed_table("os").unwrap().has_field("nanotime"));
        assert!(builtins.closed_table("string").unwrap().has_field("format"));
        assert!(builtins.closed_table("Citizen").unwrap().has_field("Wait"));
        let citizen = builtins.closed_table("Citizen").unwrap();
        assert_eq!(citizen.field_side("Wait"), Some(Side::Shared));
        assert_eq!(citizen.field_side("GetNative"), Some(Side::Client), "only the client has Citizen.GetNative");
        assert!(builtins.closed_table("math").is_none());
    }

    #[test]
    fn doc_lines_stop_at_blank_lines_and_code() {
        let source =
            "--- unrelated\n\n--- first\n---@deprecated\nfunction f() end\nlocal x = 1 --- trailing\nfunction g() end";
        let chunk = parse(source);
        let f = chunk.block.stmts[0].span.start;
        assert_eq!(leading_doc_lines(source, &chunk.comments, f), [" first", "@deprecated"]);
        let g = chunk.block.stmts[2].span.start;
        assert!(leading_doc_lines(source, &chunk.comments, g).is_empty());
        let x = chunk.block.stmts[1].span.end;
        assert_eq!(trailing_doc_line(source, &chunk.comments, x), Some(" trailing"));
        assert_eq!(trailing_doc_line(source, &chunk.comments, chunk.block.stmts[0].span.end), None);
    }

    #[test]
    fn trailing_doc_lines_follow_their_statement_only() {
        let source = "local a = 1; local b = {} ---@type table\nlocal c = 2 -- note\nlocal d = {\n} ---@type table";
        let chunk = parse(source);
        let end = |index: usize| chunk.block.stmts[index].span.end;
        assert_eq!(trailing_doc_line(source, &chunk.comments, end(0)), None);
        assert_eq!(trailing_doc_line(source, &chunk.comments, end(1)), Some("@type table"));
        assert_eq!(trailing_doc_line(source, &chunk.comments, end(2)), None);
        assert_eq!(trailing_doc_line(source, &chunk.comments, end(3)), Some("@type table"));
    }

    #[test]
    fn doc_lines_pass_over_other_comments_on_their_own_lines() {
        let source = "---@param a number\n-- qbx-lint: disable-next-line lowercase-global\nfunction lower(a) end\n\
            ---@param b number\n-- one\n-- two\nlocal function plain(b) end\n\
            ---@param c number\n--[[ block\ncomment ]]\nlocal function block(c) end\n\
            --- first\n-- note\n---@param d number\nlocal function middle(d) end\n\
            ---@param e number\n-- one\n\nlocal function blank(e) end\n\
            ---@param f number\nlocal x = 1 -- trailing\nlocal function trailing(f) end";
        let chunk = parse(source);
        let docs = |index: usize| leading_doc_lines(source, &chunk.comments, chunk.block.stmts[index].span.start);
        assert_eq!(docs(0), ["@param a number"], "a qbx-lint directive");
        assert_eq!(docs(1), ["@param b number"], "plain comments");
        assert_eq!(docs(2), ["@param c number"], "a block comment");
        assert_eq!(docs(3), [" first", "@param d number"], "a plain comment inside the docs");
        assert!(docs(4).is_empty(), "a blank line after a plain comment");
        assert!(docs(6).is_empty(), "a comment after code");
    }
}
