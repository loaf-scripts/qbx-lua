use qbx_fivem_data::Side;
use qbx_lua_syntax::ast::*;
use qbx_lua_syntax::visit::{self, Visitor};
use qbx_lua_syntax::{SmolStr, Span};
use rustc_hash::FxHashSet;

use super::{FileInput, Sink};
use crate::rules;
use crate::scope::{LocalId, Resolution, Resolved};

/// Calls whose arguments decide money, items, permissions, commands or code.
const SENSITIVE_METHODS: &[&str] = &[
    "AddMoney",
    "RemoveMoney",
    "SetMoney",
    "AddItem",
    "RemoveItem",
    "SetJob",
    "SetGang",
    "SetMetaData",
    "SetPlayerData",
    "addAccountMoney",
    "removeAccountMoney",
    "setAccountMoney",
    "addInventoryItem",
    "removeInventoryItem",
    "setJob",
];
const SENSITIVE_FUNCTIONS: &[&str] = &[
    "ExecuteCommand",
    "load",
    "loadstring",
    "os.execute",
    "io.open",
    "os.remove",
    "SaveResourceFile",
    "GiveWeaponToPed",
];
const VALIDATORS: &[&str] =
    &["assert", "type", "tonumber", "tostring", "math.type", "math.floor", "math.abs", "lib.assert"];
const PLAYER_ID_NAMES: &[&str] = &["source", "src", "playerSource", "playerSrc"];
/// Statements that change the schema. They take no `?` placeholders: what is built into them is
/// names and definitions of tables, columns and indexes, which no parameter can stand for.
const SCHEMA_STATEMENTS: &[&str] = &["ALTER", "CREATE", "DROP", "TRUNCATE", "RENAME"];

pub(super) fn check(input: &FileInput, sink: &mut Sink) {
    if input.side == Some(Side::Client) {
        return;
    }
    let mut net_events: FxHashSet<SmolStr> = FxHashSet::default();
    let mut checker = Security { input, sink, net_events: &mut net_events };
    checker.visit_block(&input.chunk.block);
}

struct Security<'a, 'b> {
    input: &'a FileInput<'a>,
    sink: &'a mut Sink<'b>,
    /// Events registered with `RegisterNetEvent('name')` and handled by a later `AddEventHandler`.
    net_events: &'a mut FxHashSet<SmolStr>,
}

impl Security<'_, '_> {
    fn sql(&mut self, path: &str, args: &[Expr]) {
        if !super::sql::is_database_call(path) {
            return;
        }
        let Some(query) = args.first() else { return };
        if changes_schema(query) {
            return;
        }
        // A parameter table next to the query means values are bound; what is concatenated then is
        // structure (a WHERE clause, a column list), which placeholders cannot express.
        let parameters = args.get(1).filter(|arg| !matches!(arg.kind, ExprKind::Function(_)));
        let built = match &query.unparen().kind {
            ExprKind::Binary { op: BinOp::Concat, .. } => parameters.is_none() && has_dynamic_part(query),
            ExprKind::MethodCall { base, method, args, .. } if method.text == "format" && !args.is_empty() => {
                base.unparen().as_string().is_some_and(|text| {
                    let fills = string_fills(text);
                    !fills.iter().all(|value| args.get(*value).is_some_and(|fill| self.is_fixed(fill, parameters)))
                })
            }
            _ => false,
        };
        if built {
            self.sink.report(
                rules::SQL_CONCATENATION,
                query.span,
                "this query is assembled from values; pass them as parameters with ? placeholders to rule out SQL injection",
            );
        }
    }

    /// Whether `fill`, what a `%s` of a query inserts, can hold no value that reaches the database as
    /// SQL: fixed text, the placeholders for the `parameters` of the query, or a list of fixed text.
    fn is_fixed(&self, fill: &Expr, parameters: Option<&Expr>) -> bool {
        !has_dynamic_part(fill)
            || parameters.is_some_and(|parameters| sized_by(fill, parameters))
            || self.joins_fixed_text(fill)
    }

    /// Whether `expr` is a `table.concat` of a local that only ever holds fixed text, as `fields` of
    /// `fields[#fields + 1] = "label = ?"`. Any other use of the local may store something else.
    fn joins_fixed_text(&self, expr: &Expr) -> bool {
        let ExprKind::Call { callee, args, .. } = &expr.unparen().kind else { return false };
        let [list, separator @ ..] = &args[..] else { return false };
        if callee.dotted_path().as_deref() != Some("table.concat") || separator.iter().any(has_dynamic_part) {
            return false;
        }
        let Some(id) = self.local_of(list) else { return false };
        let mut uses =
            ListUses { resolution: self.input.resolution, list: id, fixed: false, known: FxHashSet::default() };
        uses.visit_block(&self.input.chunk.block);
        uses.fixed && self.input.resolution.local(id).refs.iter().all(|r| uses.known.contains(&r.span))
    }

    fn local_of(&self, expr: &Expr) -> Option<LocalId> {
        let ExprKind::Name(name) = &expr.unparen().kind else { return None };
        match self.input.resolution.resolve_at(name.span.start)? {
            Resolved::Local(id) => Some(id),
            Resolved::Global(_) => None,
        }
    }

    fn net_handler(&mut self, func: &FuncBody) {
        // Modules without a known side may well be client code, where none of this applies.
        let is_server =
            self.input.side == Some(Side::Server) || (self.input.side.is_none() && self.input.resource.is_none());
        if !is_server {
            return;
        }
        let resolution = self.input.resolution;
        let params: Vec<(LocalId, &Name)> = func
            .params
            .iter()
            .filter_map(|p| match resolution.resolve_at(p.span.start)? {
                Resolved::Local(id) => Some((id, p)),
                Resolved::Global(_) => None,
            })
            .collect();
        if let Some((_, first)) = params.first().filter(|(_, p)| PLAYER_ID_NAMES.contains(&p.text.as_str())) {
            self.sink.report(
                rules::CLIENT_SUPPLIED_SOURCE,
                first.span,
                format!("'{}' is sent by the client and can be any player's id; use the global 'source' of the event instead", first.text),
            );
        }
        if params.is_empty() {
            return;
        }
        let mut scan = HandlerScan { guards: Vec::new(), sinks: Vec::new() };
        scan.visit_block(&func.body);
        for (id, name) in params {
            let local = resolution.local(id);
            let validated = local.refs.iter().any(|r| scan.guards.iter().any(|g| g.contains_span(r.span)));
            if validated {
                continue;
            }
            for (sink_name, arg_span) in
                scan.sinks.iter().filter(|(_, span)| local.refs.iter().any(|r| r.span == *span))
            {
                self.sink.report(
                    rules::UNVALIDATED_EVENT_ARGUMENT,
                    *arg_span,
                    format!("'{}' comes straight from the client and reaches {sink_name} without being checked anywhere in this handler", name.text),
                );
            }
        }
    }
}

/// Whether the query `query` builds starts with a statement that changes the schema, as
/// `('ALTER TABLE `%s` %s'):format(name, clauses)` does.
fn changes_schema(query: &Expr) -> bool {
    let mut start = query.unparen();
    loop {
        match &start.kind {
            ExprKind::Binary { op: BinOp::Concat, lhs, .. } => start = lhs.unparen(),
            ExprKind::MethodCall { base, method, .. } if method.text == "format" => start = base.unparen(),
            _ => break,
        }
    }
    let Some(text) = start.as_string() else { return false };
    let keyword = text.trim_start().split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or_default();
    SCHEMA_STATEMENTS.iter().any(|statement| keyword.eq_ignore_ascii_case(statement))
}

fn has_dynamic_part(expr: &Expr) -> bool {
    match &expr.unparen().kind {
        ExprKind::Binary { op: BinOp::Concat, lhs, rhs, .. } => has_dynamic_part(lhs) || has_dynamic_part(rhs),
        ExprKind::Unary { op: UnOp::Neg, expr } => !matches!(expr.unparen().kind, ExprKind::Number(_)),
        ExprKind::String(_) | ExprKind::Number(_) => false,
        _ => true,
    }
}

/// The values that the `%s` of the format string `text` insert, as their positions among those
/// `format` is given. One written as `` `%s` `` inserts an identifier, and takes no placeholder.
fn string_fills(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let (mut fills, mut value, mut at) = (Vec::new(), 0, 0);
    while let Some(start) = bytes[at..].iter().position(|byte| *byte == b'%').map(|offset| at + offset) {
        let mut end = start + 1;
        while bytes.get(end).is_some_and(|byte| b"-+ #0123456789.".contains(byte)) {
            end += 1;
        }
        let Some(kind) = bytes.get(end) else { break };
        if *kind != b'%' {
            let quoted = start > 0 && bytes[start - 1] == b'`' && bytes.get(end + 1) == Some(&b'`');
            if *kind == b's' && !quoted {
                fills.push(value);
            }
            value += 1;
        }
        at = end + 1;
    }
    fills
}

/// Whether `expr` is a call that only depends on how many `parameters` a query binds, as
/// `GetPlaceholders(#ids)`, `("?,"):rep(#ids):sub(1, -2)` or `string.rep("?", #ids, ", ")` for
/// `ids`: a list of placeholders, whatever the list holds.
fn sized_by(expr: &Expr, parameters: &Expr) -> bool {
    let is_length = |arg: &Expr| match &arg.unparen().kind {
        ExprKind::Unary { op: UnOp::Len, expr } => {
            expr.unparen().dotted_path().is_some_and(|path| parameters.unparen().dotted_path() == Some(path))
        }
        _ => false,
    };
    let is_fixed = |arg: &Expr| !has_dynamic_part(arg) || is_length(arg);
    match &expr.unparen().kind {
        ExprKind::Call { args, .. } => args.iter().all(is_fixed) && args.iter().any(is_length),
        ExprKind::MethodCall { base, args, .. } => {
            args.iter().all(is_fixed)
                && (sized_by(base, parameters) || (!has_dynamic_part(base) && args.iter().any(is_length)))
        }
        _ => false,
    }
}

/// Finds out how a file uses the local `list`, of which only a `table.concat` of it was seen so far.
struct ListUses<'a> {
    resolution: &'a Resolution,
    list: LocalId,
    /// Whether the local is declared with a table of fixed text.
    fixed: bool,
    /// The references to the local that store fixed text in it or leave what it holds alone.
    known: FxHashSet<Span>,
}

impl ListUses<'_> {
    /// Notes `expr` when it names the list.
    fn note(&mut self, expr: &Expr) {
        let ExprKind::Name(name) = &expr.unparen().kind else { return };
        if self.is_list(name) {
            self.known.insert(name.span);
        }
    }

    fn is_list(&self, name: &Name) -> bool {
        matches!(self.resolution.resolve_at(name.span.start), Some(Resolved::Local(id)) if id == self.list)
    }
}

impl<'ast> Visitor<'ast> for ListUses<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::Local { names, exprs, .. } => {
                if let Some(local) = names.iter().position(|name| self.is_list(&name.name)) {
                    self.fixed = exprs.get(local).is_some_and(|value| match &value.unparen().kind {
                        ExprKind::Table(fields) => fields.iter().all(|field| match field {
                            TableField::Positional(value) => !has_dynamic_part(value),
                            _ => false,
                        }),
                        _ => false,
                    });
                }
            }
            StmtKind::Assign { targets, exprs } => {
                if let ([target], [value]) = (&targets[..], &exprs[..]) {
                    if let ExprKind::Index { base, .. } = &target.unparen().kind {
                        if !has_dynamic_part(value) {
                            self.note(base);
                        }
                    }
                }
            }
            _ => {}
        }
        visit::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            ExprKind::Unary { op: UnOp::Len, expr } => self.note(expr),
            ExprKind::Call { callee, args, .. } => {
                let path = callee.dotted_path();
                let stores_fixed_text = path.as_deref() == Some("table.insert")
                    && args.last().is_some_and(|value| !has_dynamic_part(value));
                if path.as_deref() == Some("table.concat") || stores_fixed_text {
                    args.first().into_iter().for_each(|list| self.note(list));
                }
            }
            _ => {}
        }
        visit::walk_expr(self, expr);
    }
}

impl<'ast> Visitor<'ast> for Security<'_, '_> {
    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let ExprKind::Call { callee, args, .. } = &expr.kind {
            if let Some(path) = callee.dotted_path() {
                self.sql(&path, args);
                let name = args.first().and_then(Expr::as_string);
                let handler = args.iter().skip(1).find_map(|arg| match &arg.kind {
                    ExprKind::Function(func) => Some(func),
                    _ => None,
                });
                match (path.as_str(), name, handler) {
                    ("RegisterNetEvent" | "RegisterServerEvent", Some(name), None) => {
                        self.net_events.insert(name.clone());
                    }
                    ("RegisterNetEvent" | "RegisterServerEvent", _, Some(func)) => self.net_handler(func),
                    ("AddEventHandler", Some(name), Some(func)) if self.net_events.contains(name) => {
                        self.net_handler(func)
                    }
                    _ => {}
                }
            }
        }
        if let ExprKind::MethodCall { base, .. } = &expr.kind {
            if let Some(path) = base.dotted_path() {
                if let ExprKind::MethodCall { args, .. } = &expr.kind {
                    self.sql(&path, args);
                }
            }
        }
        visit::walk_expr(self, expr);
    }
}

struct HandlerScan {
    guards: Vec<Span>,
    sinks: Vec<(String, Span)>,
}

impl HandlerScan {
    fn sink_args(&mut self, label: String, args: &[Expr]) {
        for arg in args {
            if let ExprKind::Name(name) = &arg.unparen().kind {
                self.sinks.push((label.clone(), name.span));
            }
        }
    }
}

impl<'ast> Visitor<'ast> for HandlerScan {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::If { branches, .. } => self.guards.extend(branches.iter().map(|b| b.cond.span)),
            StmtKind::While { cond, .. } | StmtKind::Repeat { cond, .. } => self.guards.push(cond.span),
            _ => {}
        }
        visit::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            ExprKind::Call { callee, args, .. } => {
                if let Some(path) = callee.dotted_path() {
                    let last = path.rsplit('.').next().unwrap_or(&path);
                    if VALIDATORS.contains(&path.as_str()) {
                        self.guards.push(expr.span);
                    } else if SENSITIVE_FUNCTIONS.contains(&path.as_str()) || SENSITIVE_METHODS.contains(&last) {
                        self.sink_args(path.clone(), args);
                    }
                }
            }
            ExprKind::MethodCall { method, args, .. } if SENSITIVE_METHODS.contains(&method.text.as_str()) => {
                self.sink_args(method.text.to_string(), args);
            }
            ExprKind::Binary { op: BinOp::And | BinOp::Or, lhs, .. } => self.guards.push(lhs.span),
            _ => {}
        }
        visit::walk_expr(self, expr);
    }
}
