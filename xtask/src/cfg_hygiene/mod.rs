//! `check-cfg-hygiene`: verifies via `syn`'s full Rust AST that mutable `#[cfg(windows)]` /
//! `#[cfg(not(unix))]` logic lives inside `.cargo/windows-only` files rather than hidden in mixed
//! cross-platform files.
//!
//! **Why this matters for mutation testing:**
//! - Linux mutation shards skip `#[cfg(windows)]` / `#[cfg(not(unix))]` regions (not compiled on Linux).
//! - Windows mutation CI (`.github/workflows/mutants.yml`) only mutates files listed in
//!   `.cargo/windows-only` (because mixed files contain `#[cfg(unix)]` arms that Windows does not compile).
//! - Consequently, any Windows-only function, `impl`, inline `mod`, trait default method, or mutable
//!   branch/operator placed outside `.cargo/windows-only` is a silent blind spot for BOTH mutation gates.
//!
//! Thin wiring (such as `mod foo_windows;`, `use`, struct/enum/union fields & variants, match-arm
//! delegation, or single-call delegation into `*_windows.rs`) is permitted in mixed files; real
//! Windows-only logic must live in `.cargo/windows-only` or be extracted into a cross-platform helper
//! tested everywhere.

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use proc_macro2::TokenStream;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream, Parser};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{AttrStyle, Attribute, Expr, Item, Stmt, Token};

/// Production source trees scanned relative to the repository root.
pub const ROOTS: [&str; 2] = ["src", "crates"];

/// A single `#[cfg(windows)]` / `#[cfg(not(unix))]` hygiene violation outside `.cargo/windows-only`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// Repository-relative file path (normalized with `/`).
    pub path: String,
    /// 1-based line number of the offending `#[cfg(...)]` attribute.
    pub line: usize,
    /// Human-readable reason explaining what was flagged.
    pub reason: String,
}

/// An external (non-inline) `#[cfg(windows)] mod <name>;` declaration whose target file must be
/// listed in `.cargo/windows-only` so Windows mutation CI covers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalWindowsMod {
    /// 1-based line number of the `#[cfg(...)]` / `#[cfg_attr(...)]` attribute or `mod` declaration.
    pub line: usize,
    /// Module identifier name.
    pub name: String,
    /// Optional `#[path = "..."]` or `#[cfg_attr(..., path = "...")]` override attached to the `mod`.
    pub explicit_path: Option<String>,
    /// Enclosing inline `mod <outer> { ... }` scope names.
    pub mod_scope: Vec<String>,
}

/// Summary of scanning one Rust source file.
#[derive(Debug, Default)]
pub struct ScanResult {
    /// Total `#[cfg(...)]` / `#![cfg(...)]` / `#[cfg_attr(...)]` attributes seen in this file.
    pub cfg_attrs_seen: usize,
    /// Violations discovered in this file.
    pub violations: Vec<Violation>,
    /// External Windows-only `mod <name>;` declarations to validate against `.cargo/windows-only`.
    pub external_windows_mods: Vec<ExternalWindowsMod>,
}

/// Checks every production `.rs` file outside `.cargo/windows-only` for mutable Windows-only logic.
pub fn check(root: &Path) -> Result<(), String> {
    let windows_only: HashSet<String> =
        crate::mutants::windows_only_files(root)?.into_iter().map(|p| normalize_rel_path(Path::new(&p))).collect();

    let mut files = Vec::new();
    for tree in ROOTS {
        let dir = root.join(tree);
        collect_prod_rs_files(root, &dir, &mut files)?;
    }
    files.sort();

    let mut scanned_files = 0usize;
    let mut cfg_attrs_seen = 0usize;
    let mut violations = Vec::new();

    for file in &files {
        let rel = normalize_rel_path(file.strip_prefix(root).unwrap_or(file));
        let source = std::fs::read_to_string(file).map_err(|e| format!("{rel}: {e}"))?;
        if windows_only.contains(&rel) {
            // Even inside an allowlisted `.cargo/windows-only` file, any non-test external
            // `mod <child>;` inherits Windows-only compilation and must also be allowlisted.
            let res = scan_source_inner(&rel, &source, true);
            for ext_mod in res.external_windows_mods {
                validate_external_windows_mod(root, &rel, &ext_mod, &windows_only, &mut violations);
            }
            continue;
        }
        let res = scan_source(&rel, &source);
        scanned_files += 1;
        cfg_attrs_seen += res.cfg_attrs_seen;
        violations.extend(res.violations);
        for ext_mod in res.external_windows_mods {
            validate_external_windows_mod(root, &rel, &ext_mod, &windows_only, &mut violations);
        }
    }

    if scanned_files == 0 || cfg_attrs_seen == 0 {
        return Err(format!(
            "check-cfg-hygiene scanned {scanned_files} file(s) and found {cfg_attrs_seen} #[cfg(...)] attribute(s): nothing was read"
        ));
    }

    if violations.is_empty() {
        println!(
            "check-cfg-hygiene: {scanned_files} production files clean ({} allowlisted in .cargo/windows-only)",
            windows_only.len()
        );
        return Ok(());
    }

    let rendered =
        violations.iter().map(|v| format!("  {}:{}: {}", v.path, v.line, v.reason)).collect::<Vec<_>>().join("\n");
    Err(format!(
        "check-cfg-hygiene: found {} mutable #[cfg(windows)] / #[cfg(not(unix))] site(s) outside .cargo/windows-only:\n\
         {rendered}\n\
         Move Windows-only logic into a file listed in .cargo/windows-only (so Windows mutation CI covers it),\n\
         or extract pure logic into a cross-platform helper tested on Linux/macOS/Windows.",
        violations.len()
    ))
}

fn validate_external_windows_mod(
    root: &Path,
    parent_rel: &str,
    ext_mod: &ExternalWindowsMod,
    windows_only: &HashSet<String>,
    violations: &mut Vec<Violation>,
) {
    let parent_path = Path::new(parent_rel);
    let parent_dir = parent_path.parent().unwrap_or_else(|| Path::new(""));
    let parent_stem = parent_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
    let mut base_dir = if matches!(parent_stem, "lib" | "main" | "mod") {
        parent_dir.to_path_buf()
    } else {
        parent_dir.join(parent_stem)
    };
    for seg in &ext_mod.mod_scope {
        base_dir = base_dir.join(seg);
    }

    let candidates: Vec<PathBuf> = if let Some(explicit) = &ext_mod.explicit_path {
        vec![base_dir.join(explicit)]
    } else {
        vec![base_dir.join(format!("{}.rs", ext_mod.name)), base_dir.join(&ext_mod.name).join("mod.rs")]
    };
    let resolved = candidates.iter().find(|c| root.join(c).is_file()).unwrap_or(&candidates[0]);
    let target_rel = normalize_rel_path(resolved);
    if !windows_only.contains(&target_rel) {
        violations.push(Violation {
            path: parent_rel.to_owned(),
            line: ext_mod.line,
            reason: format!(
                "external Windows-only module `mod {};` resolves to `{target_rel}`, which is not listed in .cargo/windows-only",
                ext_mod.name
            ),
        });
    }
}

fn collect_prod_rs_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.exists() {
        return Err(format!("check-cfg-hygiene: expected directory {} does not exist", dir.display()));
    }
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if path.is_dir() {
            if matches!(name, "tests" | "benches" | "target") {
                continue;
            }
            collect_prod_rs_files(root, &path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let rel = normalize_rel_path(path.strip_prefix(root).unwrap_or(&path));
            if is_test_only_filename(name) || rel.contains("/tests/") {
                continue;
            }
            out.push(path);
        }
    }
    Ok(())
}

fn is_test_only_filename(name: &str) -> bool {
    name == "tests.rs" || name.ends_with("_tests.rs")
}

fn normalize_rel_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// ============================================================================
// 3-valued `cfg(...)` / `cfg_attr(...)` evaluator (Kleene logic)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tri {
    False,
    Unknown,
    True,
}

impl Tri {
    fn from_bool(b: bool) -> Self {
        if b { Self::True } else { Self::False }
    }

    fn not(self) -> Self {
        match self {
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
            Self::True => Self::False,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TargetEnv {
    windows: bool,
    unix: bool,
    linux: bool,
    test: bool,
}

const WIN_PROD: TargetEnv = TargetEnv { windows: true, unix: false, linux: false, test: false };
const LINUX_PROD: TargetEnv = TargetEnv { windows: false, unix: true, linux: true, test: false };
const LINUX_TEST: TargetEnv = TargetEnv { windows: false, unix: true, linux: true, test: true };

#[derive(Debug, Clone)]
enum CfgPred {
    /// `windows`, `unix`, `test`, `true`, `false`, or an unknown bare ident.
    Ident(String),
    /// `key = "val"` (e.g. `target_os = "windows"`).
    KeyVal(String, String),
    /// `all(...)`
    All(Vec<CfgPred>),
    /// `any(...)`
    Any(Vec<CfgPred>),
    /// `not(...)`
    Not(Box<CfgPred>),
    /// Unrecognized cfg predicate -> `Tri::Unknown`.
    Unknown,
}

impl Parse for CfgPred {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let ident = syn::Ident::parse_any(input)?;
        let name = ident.to_string();
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            match name.as_str() {
                "all" => {
                    let items = content.parse_terminated(CfgPred::parse, Token![,])?;
                    Ok(CfgPred::All(items.into_iter().collect()))
                }
                "any" => {
                    let items = content.parse_terminated(CfgPred::parse, Token![,])?;
                    Ok(CfgPred::Any(items.into_iter().collect()))
                }
                "not" => {
                    let inner: CfgPred = content.parse()?;
                    let _ = content.parse::<Option<Token![,]>>()?;
                    Ok(CfgPred::Not(Box::new(inner)))
                }
                _ => {
                    let _: TokenStream = content.parse()?;
                    Ok(CfgPred::Unknown)
                }
            }
        } else if input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            if let Ok(lit) = input.parse::<syn::LitStr>() {
                Ok(CfgPred::KeyVal(name, lit.value()))
            } else {
                // Skip non-string value tokens up to next `,` or end.
                while !input.is_empty() && !input.peek(Token![,]) {
                    let _: proc_macro2::TokenTree = input.parse()?;
                }
                Ok(CfgPred::Unknown)
            }
        } else {
            Ok(CfgPred::Ident(name))
        }
    }
}

impl CfgPred {
    fn eval(&self, env: TargetEnv) -> Tri {
        match self {
            Self::Ident(name) => match name.as_str() {
                "windows" => Tri::from_bool(env.windows),
                "unix" => Tri::from_bool(env.unix),
                "test" => Tri::from_bool(env.test),
                "true" => Tri::True,
                "false" => Tri::False,
                _ => Tri::Unknown,
            },
            Self::KeyVal(key, val) => match key.as_str() {
                "target_os" => Tri::from_bool(match val.as_str() {
                    "windows" => env.windows,
                    "linux" => env.linux,
                    _ => false,
                }),
                "target_family" => Tri::from_bool(match val.as_str() {
                    "windows" => env.windows,
                    "unix" => env.unix,
                    _ => false,
                }),
                "target_env" => match val.as_str() {
                    "msvc" => Tri::from_bool(env.windows),
                    "gnu" | "musl" => Tri::Unknown,
                    _ => Tri::False,
                },
                "target_arch" => match val.as_str() {
                    "x86_64" | "aarch64" => Tri::Unknown,
                    _ => Tri::False,
                },
                _ => Tri::Unknown,
            },
            Self::All(items) => items.iter().fold(Tri::True, |acc, p| acc.and(p.eval(env))),
            Self::Any(items) => items.iter().fold(Tri::False, |acc, p| acc.or(p.eval(env))),
            Self::Not(inner) => inner.eval(env).not(),
            Self::Unknown => Tri::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
enum CfgClause {
    /// Direct `#[cfg(P)]`: holds iff `P`.
    Direct(CfgPred),
    /// Conditional `#[cfg_attr(C, nested)]`: holds iff `¬C ∨ nested`.
    Implies { cond: CfgPred, nested: Box<CfgClause> },
}

impl CfgClause {
    fn eval(&self, env: TargetEnv) -> Tri {
        match self {
            Self::Direct(p) => p.eval(env),
            Self::Implies { cond, nested } => cond.eval(env).not().or(nested.eval(env)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CfgKind {
    NotCfg,
    Test,
    WindowsOnly,
    Other,
}

fn classify_cfg_group(clauses: &[CfgClause], has_test_attr: bool) -> CfgKind {
    if has_test_attr {
        return CfgKind::Test;
    }
    if clauses.is_empty() {
        return CfgKind::NotCfg;
    }
    let eval_all = |env| clauses.iter().fold(Tri::True, |acc, c| acc.and(c.eval(env)));
    let win_prod = eval_all(WIN_PROD);
    let linux_prod = eval_all(LINUX_PROD);
    let linux_test = eval_all(LINUX_TEST);

    if win_prod == Tri::False && linux_prod == Tri::False {
        return CfgKind::Test;
    }
    if win_prod != Tri::False && linux_prod == Tri::False && linux_test == Tri::False {
        return CfgKind::WindowsOnly;
    }
    CfgKind::Other
}

/// Parses the comma-separated items inside a `cfg_attr(cond, item1, item2, ...)` argument list,
/// extracting any nested `cfg(...)` clauses and `path = "..."` overrides recursively.
fn parse_cfg_attr_tokens(
    tokens: TokenStream,
    cond_prefix: &mut Vec<CfgPred>,
    clauses_out: &mut Vec<CfgClause>,
    paths_out: &mut Vec<(Vec<CfgPred>, String)>,
) {
    let parser = |input: ParseStream<'_>| -> syn::Result<()> {
        let cond: CfgPred = input.parse()?;
        let _: Token![,] = input.parse()?;
        cond_prefix.push(cond);
        while !input.is_empty() {
            // Collect raw tokens of one nested attribute item up to the next top-level comma.
            let mut item_tts = Vec::new();
            while !input.is_empty() && !input.peek(Token![,]) {
                item_tts.push(input.parse::<proc_macro2::TokenTree>()?);
            }
            let _ = input.parse::<Option<Token![,]>>()?;
            if !item_tts.is_empty() {
                inspect_nested_attr_tokens(item_tts.into_iter().collect(), cond_prefix, clauses_out, paths_out);
            }
        }
        cond_prefix.pop();
        Ok(())
    };
    let _ = parser.parse2(tokens);
}

fn inspect_nested_attr_tokens(
    tokens: TokenStream,
    cond_prefix: &mut Vec<CfgPred>,
    clauses_out: &mut Vec<CfgClause>,
    paths_out: &mut Vec<(Vec<CfgPred>, String)>,
) {
    let parser = |input: ParseStream<'_>| -> syn::Result<()> {
        let ident = syn::Ident::parse_any(input)?;
        let name = ident.to_string();
        if name == "cfg" && input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            let pred: CfgPred = content.parse()?;
            let mut clause = CfgClause::Direct(pred);
            for cond in cond_prefix.iter().rev() {
                clause = CfgClause::Implies { cond: cond.clone(), nested: Box::new(clause) };
            }
            clauses_out.push(clause);
        } else if name == "cfg_attr" && input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            let inner: TokenStream = content.parse()?;
            parse_cfg_attr_tokens(inner, cond_prefix, clauses_out, paths_out);
        } else if name == "path" && input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            if let Ok(lit) = input.parse::<syn::LitStr>() {
                paths_out.push((cond_prefix.clone(), lit.value()));
            }
        }
        Ok(())
    };
    let _ = parser.parse2(tokens);
}

struct ParsedAttrs {
    kind: CfgKind,
    has_test: bool,
    cfg_line: Option<usize>,
    cfg_attrs_seen: usize,
    clauses: Vec<CfgClause>,
    explicit_path: Option<String>,
    cfg_attr_paths: Vec<(usize, Vec<CfgPred>, String)>,
}

fn parse_attr_group(attrs: &[Attribute], inner_only: bool) -> ParsedAttrs {
    let mut clauses = Vec::new();
    let mut cfg_line = None;
    let mut cfg_attrs_seen = 0usize;
    let mut has_test = false;
    let mut explicit_path = None;
    let mut cfg_attr_paths = Vec::new();

    for attr in attrs {
        let is_inner = matches!(attr.style, AttrStyle::Inner(_));
        if is_inner != inner_only {
            continue;
        }
        let line = attr.span().start().line;
        if attr.path().is_ident("test") || attr.path().segments.last().is_some_and(|s| s.ident == "test") {
            has_test = true;
            continue;
        }
        if attr.path().is_ident("cfg") {
            if let Ok(pred) = attr.parse_args::<CfgPred>() {
                clauses.push(CfgClause::Direct(pred));
                cfg_attrs_seen += 1;
                cfg_line.get_or_insert(line);
            }
            continue;
        }
        if attr.path().is_ident("cfg_attr") {
            if let syn::Meta::List(ml) = &attr.meta {
                let before_clauses = clauses.len();
                let mut found_paths = Vec::new();
                parse_cfg_attr_tokens(ml.tokens.clone(), &mut Vec::new(), &mut clauses, &mut found_paths);
                if clauses.len() > before_clauses {
                    cfg_attrs_seen += 1;
                    cfg_line.get_or_insert(line);
                }
                if !found_paths.is_empty() {
                    cfg_attrs_seen += 1;
                    cfg_attr_paths.extend(found_paths.into_iter().map(|(preds, p)| (line, preds, p)));
                }
            }
            continue;
        }
        if attr.path().is_ident("path")
            && let syn::Meta::NameValue(nv) = &attr.meta
            && let Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) = &nv.value
        {
            explicit_path = Some(s.value());
        }
    }

    ParsedAttrs {
        kind: classify_cfg_group(&clauses, has_test),
        has_test,
        cfg_line,
        cfg_attrs_seen,
        clauses,
        explicit_path,
        cfg_attr_paths,
    }
}

// ============================================================================
// Mutable Windows-only logic inspector (`syn::visit::Visit` over `Expr` / `Stmt`)
// ============================================================================

#[derive(Default)]
struct MutableLogicFinder {
    reason: Option<String>,
}

impl MutableLogicFinder {
    fn flag(&mut self, msg: impl Into<String>) {
        if self.reason.is_none() {
            self.reason = Some(msg.into());
        }
    }
}

fn is_let_chain(expr: &Expr) -> bool {
    match expr {
        Expr::Let(_) => true,
        Expr::Binary(b) if matches!(b.op, syn::BinOp::And(_)) => is_let_chain(&b.left) && is_let_chain(&b.right),
        _ => false,
    }
}

fn visit_let_chain_exprs(finder: &mut MutableLogicFinder, expr: &Expr) {
    match expr {
        Expr::Let(l) => finder.visit_expr(&l.expr),
        Expr::Binary(b) if matches!(b.op, syn::BinOp::And(_)) => {
            visit_let_chain_exprs(finder, &b.left);
            visit_let_chain_exprs(finder, &b.right);
        }
        other => finder.visit_expr(other),
    }
}

fn is_include_macro(mac: &syn::Macro) -> bool {
    mac.path.segments.last().is_some_and(|s| s.ident == "include")
}

impl<'ast> Visit<'ast> for MutableLogicFinder {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.reason.is_none() && is_include_macro(mac) {
            self.flag("`include!` macro");
        }
    }

    fn visit_item(&mut self, item: &'ast Item) {
        if self.reason.is_some() {
            return;
        }
        match item {
            Item::Fn(f) => self.flag(format!("nested function `{}`", f.sig.ident)),
            Item::Impl(_) => self.flag("nested `impl` block"),
            Item::Mod(m) => self.flag(format!("nested module `mod {}`", m.ident)),
            Item::Trait(t) => {
                self.visit_generics(&t.generics);
                for ti in &t.items {
                    if self.reason.is_some() {
                        break;
                    }
                    match ti {
                        syn::TraitItem::Fn(f) if f.default.is_some() => self.flag("trait default method body"),
                        syn::TraitItem::Fn(f) => self.visit_signature(&f.sig),
                        syn::TraitItem::Const(c) => {
                            self.visit_type(&c.ty);
                            if let Some((_, expr)) = &c.default {
                                self.visit_expr(expr);
                            }
                        }
                        syn::TraitItem::Type(ty) => {
                            self.visit_generics(&ty.generics);
                            if let Some((_, d)) = &ty.default {
                                self.visit_type(d);
                            }
                        }
                        syn::TraitItem::Macro(m) => self.visit_macro(&m.mac),
                        _ => {}
                    }
                }
            }
            Item::Const(c) => {
                self.visit_type(&c.ty);
                self.visit_expr(&c.expr);
            }
            Item::Static(s) => {
                self.visit_type(&s.ty);
                self.visit_expr(&s.expr);
            }
            Item::Struct(s) => {
                self.visit_generics(&s.generics);
                self.visit_fields(&s.fields);
            }
            Item::Union(u) => {
                self.visit_generics(&u.generics);
                self.visit_fields_named(&u.fields);
            }
            Item::Enum(e) => {
                self.visit_generics(&e.generics);
                for v in &e.variants {
                    self.visit_variant(v);
                }
            }
            Item::Type(t) => {
                self.visit_generics(&t.generics);
                self.visit_type(&t.ty);
            }
            Item::Macro(m) => self.visit_macro(&m.mac),
            _ => {}
        }
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if self.reason.is_some() {
            return;
        }
        match stmt {
            Stmt::Local(local) => {
                self.visit_pat(&local.pat);
                if let Some(init) = &local.init {
                    self.visit_expr(&init.expr);
                    if let Some((_, diverge)) = &init.diverge {
                        self.flag("`else` branch");
                        let _ = diverge;
                    }
                }
            }
            Stmt::Item(item) => self.visit_item(item),
            Stmt::Expr(expr, _) => self.visit_expr(expr),
            Stmt::Macro(m) => self.visit_macro(&m.mac),
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if self.reason.is_some() {
            return;
        }
        match expr {
            Expr::If(e) => {
                if e.else_branch.is_some() {
                    self.flag("`else` branch");
                } else if is_let_chain(&e.cond) {
                    visit_let_chain_exprs(self, &e.cond);
                    self.visit_block(&e.then_branch);
                } else {
                    self.flag("conditional `if` branch");
                }
            }
            Expr::Match(_) => self.flag("`match` dispatch"),
            Expr::ForLoop(_) => self.flag("`for` loop"),
            Expr::While(_) => self.flag("`while` loop"),
            Expr::Loop(_) => self.flag("`loop`"),
            Expr::Binary(b) => {
                let reason = match b.op {
                    syn::BinOp::Sub(_) => "subtraction operator `-`",
                    syn::BinOp::BitOr(_) => "bitwise OR `|`",
                    syn::BinOp::BitAnd(_) => "bitwise AND `&`",
                    syn::BinOp::And(_) | syn::BinOp::Or(_) => "boolean logic operator",
                    syn::BinOp::Lt(_) => "comparison operator `<`",
                    syn::BinOp::Gt(_) => "comparison operator `>`",
                    syn::BinOp::Eq(_) | syn::BinOp::Ne(_) | syn::BinOp::Le(_) | syn::BinOp::Ge(_) => {
                        "comparison operator"
                    }
                    _ => "arithmetic/bitwise operator",
                };
                self.flag(reason);
            }
            Expr::Unary(u) => match u.op {
                syn::UnOp::Not(_) => self.flag("boolean negation `!`"),
                syn::UnOp::Neg(_) if !matches!(&*u.expr, Expr::Lit(_)) => self.flag("unary negation `-`"),
                _ => self.visit_expr(&u.expr),
            },
            Expr::Macro(m) => self.visit_macro(&m.mac),
            // Do not walk into `Closure` parameter/return types or `Cast` target types (`impl Send + 'static + Sync`, `as usize`).
            Expr::Closure(c) => self.visit_expr(&c.body),
            Expr::Cast(c) => self.visit_expr(&c.expr),
            _ => visit::visit_expr(self, expr),
        }
    }
}

fn find_mutable_logic_with(f: impl FnOnce(&mut MutableLogicFinder)) -> Option<String> {
    let mut finder = MutableLogicFinder::default();
    f(&mut finder);
    finder.reason.map(|r| format!("mutable Windows-only logic ({r}) outside .cargo/windows-only"))
}

fn find_mutable_logic_expr(expr: &Expr) -> Option<String> {
    find_mutable_logic_with(|finder| finder.visit_expr(expr))
}

fn find_mutable_logic_stmt(stmt: &Stmt) -> Option<String> {
    find_mutable_logic_with(|finder| finder.visit_stmt(stmt))
}

// ============================================================================
// Top-level AST visitor (`HygieneVisitor`)
// ============================================================================

struct HygieneVisitor<'a> {
    rel_path: &'a str,
    file_is_windows_only: bool,
    mod_scope: Vec<String>,
    active_clauses: Vec<CfgClause>,
    result: ScanResult,
}

impl<'a> HygieneVisitor<'a> {
    fn push_violation(&mut self, line: usize, reason: impl Into<String>) {
        if !self.file_is_windows_only {
            self.result.violations.push(Violation { path: self.rel_path.to_owned(), line, reason: reason.into() });
        }
    }

    fn classify_with_active(&self, parsed: &ParsedAttrs) -> CfgKind {
        if parsed.has_test {
            return CfgKind::Test;
        }
        if self.active_clauses.is_empty() {
            return parsed.kind;
        }
        if parsed.clauses.is_empty() {
            return CfgKind::NotCfg;
        }
        let mut combined = Vec::with_capacity(self.active_clauses.len() + parsed.clauses.len());
        combined.extend(self.active_clauses.iter().cloned());
        combined.extend(parsed.clauses.iter().cloned());
        classify_cfg_group(&combined, false)
    }

    fn record_external_mod(&mut self, parsed: ParsedAttrs, fallback_line: usize, mod_name: &str, always_win: bool) {
        let mut unconditionally_overridden = false;
        for (line, preds, p) in parsed.cfg_attr_paths {
            let preds_win_prod = preds.iter().fold(Tri::True, |acc, pred| acc.and(pred.eval(WIN_PROD)));
            let mut combined = Vec::with_capacity(self.active_clauses.len() + parsed.clauses.len() + preds.len());
            combined.extend(self.active_clauses.iter().cloned());
            combined.extend(parsed.clauses.iter().cloned());
            combined.extend(preds.into_iter().map(CfgClause::Direct));
            let combined_win_prod = combined.iter().fold(Tri::True, |acc, c| acc.and(c.eval(WIN_PROD)));
            if (always_win && combined_win_prod != Tri::False)
                || classify_cfg_group(&combined, false) == CfgKind::WindowsOnly
            {
                self.result.external_windows_mods.push(ExternalWindowsMod {
                    line,
                    name: mod_name.to_owned(),
                    explicit_path: Some(p),
                    mod_scope: self.mod_scope.clone(),
                });
                if preds_win_prod == Tri::True {
                    unconditionally_overridden = true;
                }
            }
        }
        if always_win && !unconditionally_overridden {
            self.result.external_windows_mods.push(ExternalWindowsMod {
                line: fallback_line,
                name: mod_name.to_owned(),
                explicit_path: parsed.explicit_path,
                mod_scope: self.mod_scope.clone(),
            });
        }
    }

    /// Checks inner `#![...]` attributes on a file/module/impl/trait/fn/block.
    /// Returns `None` if the container should be skipped (either test-only or flagged Windows-only),
    /// or `Some(clauses)` to inherit into the container's children.
    fn check_inner_attrs(&mut self, attrs: &[Attribute], fallback_line: usize) -> Option<Vec<CfgClause>> {
        let parsed = parse_attr_group(attrs, true);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        match self.classify_with_active(&parsed) {
            CfgKind::Test => None,
            CfgKind::WindowsOnly => {
                if !self.file_is_windows_only {
                    self.push_violation(
                        parsed.cfg_line.unwrap_or(fallback_line),
                        "Windows-only inner attribute `#![cfg(...)]` outside .cargo/windows-only",
                    );
                    None
                } else {
                    Some(parsed.clauses)
                }
            }
            CfgKind::NotCfg | CfgKind::Other => Some(parsed.clauses),
        }
    }
}

impl<'ast> Visit<'ast> for HygieneVisitor<'_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        let Some(inner) = self.check_inner_attrs(&file.attrs, 1) else {
            return;
        };
        let saved = self.active_clauses.len();
        self.active_clauses.extend(inner);
        visit::visit_file(self, file);
        self.active_clauses.truncate(saved);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = item_attrs(item);
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        let kind = self.classify_with_active(&parsed);

        match kind {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                match item {
                    Item::Mod(m) if m.content.is_none() => {
                        self.record_external_mod(parsed, line, &m.ident.to_string(), true);
                    }
                    Item::Mod(m) => {
                        self.push_violation(
                            line,
                            format!(
                                "inline Windows-only module `mod {} {{ ... }}` outside .cargo/windows-only",
                                m.ident
                            ),
                        );
                    }
                    Item::Fn(f) => {
                        self.push_violation(
                            line,
                            format!("Windows-only function `{}` outside .cargo/windows-only", f.sig.ident),
                        );
                    }
                    Item::Impl(_) => {
                        self.push_violation(line, "Windows-only `impl` block outside .cargo/windows-only");
                    }
                    Item::Trait(t) => {
                        if let Some(reason) = find_mutable_logic_with(|f| f.visit_generics(&t.generics)) {
                            self.push_violation(line, reason);
                            return;
                        }
                        for ti in &t.items {
                            match ti {
                                syn::TraitItem::Fn(f) if f.default.is_some() => {
                                    self.push_violation(
                                        line,
                                        "Windows-only trait default method body outside .cargo/windows-only",
                                    );
                                    break;
                                }
                                syn::TraitItem::Fn(f) => {
                                    if let Some(reason) =
                                        find_mutable_logic_with(|finder| finder.visit_signature(&f.sig))
                                    {
                                        self.push_violation(line, reason);
                                        break;
                                    }
                                }
                                syn::TraitItem::Const(c) => {
                                    if let Some(reason) = find_mutable_logic_with(|finder| {
                                        finder.visit_type(&c.ty);
                                        if let Some((_, expr)) = &c.default {
                                            finder.visit_expr(expr);
                                        }
                                    }) {
                                        self.push_violation(line, reason);
                                        break;
                                    }
                                }
                                syn::TraitItem::Type(ty) => {
                                    if let Some(reason) = find_mutable_logic_with(|finder| {
                                        finder.visit_generics(&ty.generics);
                                        if let Some((_, d)) = &ty.default {
                                            finder.visit_type(d);
                                        }
                                    }) {
                                        self.push_violation(line, reason);
                                        break;
                                    }
                                }
                                syn::TraitItem::Macro(m) if is_include_macro(&m.mac) => {
                                    self.push_violation(
                                        line,
                                        "mutable Windows-only logic (`include!` macro) outside .cargo/windows-only",
                                    );
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                    Item::Const(c) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_type(&c.ty);
                            f.visit_expr(&c.expr);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    Item::Static(s) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_type(&s.ty);
                            f.visit_expr(&s.expr);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    Item::Macro(m) if is_include_macro(&m.mac) => {
                        self.push_violation(
                            line,
                            "mutable Windows-only logic (`include!` macro) outside .cargo/windows-only",
                        );
                    }
                    // Thin Windows-only declarations: `use`, `type`, `struct`, `enum`, `union`,
                    // `extern`, `macro_rules!`, etc. Still inspect const-generic defaults, array
                    // lengths, and enum discriminants for mutable Windows-only logic.
                    Item::Struct(s) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_generics(&s.generics);
                            f.visit_fields(&s.fields);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    Item::Union(u) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_generics(&u.generics);
                            f.visit_fields_named(&u.fields);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    Item::Enum(e) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_generics(&e.generics);
                            for v in &e.variants {
                                f.visit_variant(v);
                            }
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    Item::Type(t) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_generics(&t.generics);
                            f.visit_type(&t.ty);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    _ => {}
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }

        // External `mod` has no body; handle before mutating `active_clauses` (since `parsed` moves).
        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            self.record_external_mod(
                parsed,
                line,
                &m.ident.to_string(),
                self.file_is_windows_only || kind == CfgKind::WindowsOnly,
            );
            return;
        }

        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        match item {
            Item::Mod(m) => {
                if let Some(inner) = self.check_inner_attrs(&m.attrs, m.span().start().line) {
                    self.active_clauses.extend(inner);
                    self.mod_scope.push(m.ident.to_string());
                    visit::visit_item_mod(self, m);
                    self.mod_scope.pop();
                }
            }
            Item::Impl(imp) => {
                if let Some(inner) = self.check_inner_attrs(&imp.attrs, imp.span().start().line) {
                    self.active_clauses.extend(inner);
                    visit::visit_item_impl(self, imp);
                }
            }
            Item::Trait(tr) => {
                if let Some(inner) = self.check_inner_attrs(&tr.attrs, tr.span().start().line) {
                    self.active_clauses.extend(inner);
                    visit::visit_item_trait(self, tr);
                }
            }
            Item::Fn(f) => {
                if let Some(inner) = self.check_inner_attrs(&f.attrs, f.span().start().line) {
                    self.active_clauses.extend(inner);
                    visit::visit_item_fn(self, f);
                }
            }
            _ => visit::visit_item(self, item),
        }
        self.active_clauses.truncate(saved);
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attrs: &[Attribute] = match item {
            syn::ImplItem::Const(c) => &c.attrs,
            syn::ImplItem::Fn(f) => &f.attrs,
            syn::ImplItem::Type(t) => &t.attrs,
            syn::ImplItem::Macro(m) => &m.attrs,
            _ => &[],
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                match item {
                    syn::ImplItem::Fn(f) => self.push_violation(
                        line,
                        format!("Windows-only function `{}` outside .cargo/windows-only", f.sig.ident),
                    ),
                    syn::ImplItem::Const(c) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_type(&c.ty);
                            f.visit_expr(&c.expr);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    syn::ImplItem::Type(t) => {
                        if let Some(reason) = find_mutable_logic_with(|f| {
                            f.visit_generics(&t.generics);
                            f.visit_type(&t.ty);
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    syn::ImplItem::Macro(m) if is_include_macro(&m.mac) => self.push_violation(
                        line,
                        "mutable Windows-only logic (`include!` macro) outside .cargo/windows-only",
                    ),
                    _ => {}
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        if let Some(inner) = self.check_inner_attrs(attrs, item.span().start().line) {
            self.active_clauses.extend(inner);
            visit::visit_impl_item(self, item);
        }
        self.active_clauses.truncate(saved);
    }

    fn visit_trait_item(&mut self, item: &'ast syn::TraitItem) {
        let attrs: &[Attribute] = match item {
            syn::TraitItem::Const(c) => &c.attrs,
            syn::TraitItem::Fn(f) => &f.attrs,
            syn::TraitItem::Type(t) => &t.attrs,
            syn::TraitItem::Macro(m) => &m.attrs,
            _ => &[],
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                match item {
                    syn::TraitItem::Fn(f) if f.default.is_some() => {
                        self.push_violation(line, "Windows-only trait default method body outside .cargo/windows-only")
                    }
                    syn::TraitItem::Fn(f) => {
                        if let Some(reason) = find_mutable_logic_with(|finder| finder.visit_signature(&f.sig)) {
                            self.push_violation(line, reason);
                        }
                    }
                    syn::TraitItem::Const(c) => {
                        if let Some(reason) = find_mutable_logic_with(|finder| {
                            finder.visit_type(&c.ty);
                            if let Some((_, expr)) = &c.default {
                                finder.visit_expr(expr);
                            }
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    syn::TraitItem::Type(t) => {
                        if let Some(reason) = find_mutable_logic_with(|finder| {
                            finder.visit_generics(&t.generics);
                            if let Some((_, d)) = &t.default {
                                finder.visit_type(d);
                            }
                        }) {
                            self.push_violation(line, reason);
                        }
                    }
                    syn::TraitItem::Macro(m) if is_include_macro(&m.mac) => self.push_violation(
                        line,
                        "mutable Windows-only logic (`include!` macro) outside .cargo/windows-only",
                    ),
                    _ => {}
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        if let Some(inner) = self.check_inner_attrs(attrs, item.span().start().line) {
            self.active_clauses.extend(inner);
            visit::visit_trait_item(self, item);
        }
        self.active_clauses.truncate(saved);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        // Genuine `struct` / `union` / struct-enum-variant field declarations are exempt thin wiring,
        // except mutable logic inside array lengths or const-generic arguments of their type.
        let parsed = parse_attr_group(&field.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| field.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_type(&field.ty)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_field(self, field);
        self.active_clauses.truncate(saved);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        // Genuine `enum` variant declarations are exempt thin wiring, EXCEPT discriminant expressions
        // and array/const-generic expressions in fields.
        let parsed = parse_attr_group(&variant.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| variant.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_variant(variant)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_variant(self, variant);
        self.active_clauses.truncate(saved);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        let attrs = match stmt {
            Stmt::Local(l) => &l.attrs,
            Stmt::Item(_) => {
                // Handled directly by `visit_item`.
                visit::visit_stmt(self, stmt);
                return;
            }
            Stmt::Expr(e, _) => expr_attrs(e),
            Stmt::Macro(m) => &m.attrs,
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| stmt.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_stmt(stmt) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        if let Stmt::Expr(e, _) = stmt {
            // Avoid double-counting `e`'s outer attrs in `visit_expr`.
            self.visit_expr_body(e);
        } else {
            visit::visit_stmt(self, stmt);
        }
        self.active_clauses.truncate(saved);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        let attrs = expr_attrs(expr);
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| expr.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_expr(expr) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        self.visit_expr_body(expr);
        self.active_clauses.truncate(saved);
    }

    fn visit_field_value(&mut self, fv: &'ast syn::FieldValue) {
        // Struct-literal field initializer (`Pair { #[cfg(windows)] value: ... }`) is an expression,
        // NEVER a struct field declaration.
        let parsed = parse_attr_group(&fv.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| fv.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_expr(&fv.expr) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_field_value(self, fv);
        self.active_clauses.truncate(saved);
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        let parsed = parse_attr_group(&arm.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        let line = parsed.cfg_line.unwrap_or_else(|| arm.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if arm.guard.is_some() {
                    self.push_violation(
                        line,
                        "mutable Windows-only logic (conditional `if` branch) outside .cargo/windows-only",
                    );
                } else if let Some(reason) = find_mutable_logic_expr(&arm.body) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_arm(self, arm);
        self.active_clauses.truncate(saved);
    }
}

impl HygieneVisitor<'_> {
    fn visit_expr_body(&mut self, expr: &Expr) {
        let attrs = expr_attrs(expr);
        let Some(inner) = self.check_inner_attrs(attrs, expr.span().start().line) else {
            return;
        };
        let saved = self.active_clauses.len();
        self.active_clauses.extend(inner);
        visit::visit_expr(self, expr);
        self.active_clauses.truncate(saved);
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn expr_attrs(expr: &Expr) -> &[Attribute] {
    match expr {
        Expr::Array(e) => &e.attrs,
        Expr::Assign(e) => &e.attrs,
        Expr::Async(e) => &e.attrs,
        Expr::Await(e) => &e.attrs,
        Expr::Binary(e) => &e.attrs,
        Expr::Block(e) => &e.attrs,
        Expr::Break(e) => &e.attrs,
        Expr::Call(e) => &e.attrs,
        Expr::Cast(e) => &e.attrs,
        Expr::Closure(e) => &e.attrs,
        Expr::Const(e) => &e.attrs,
        Expr::Continue(e) => &e.attrs,
        Expr::Field(e) => &e.attrs,
        Expr::ForLoop(e) => &e.attrs,
        Expr::Group(e) => &e.attrs,
        Expr::If(e) => &e.attrs,
        Expr::Index(e) => &e.attrs,
        Expr::Infer(e) => &e.attrs,
        Expr::Let(e) => &e.attrs,
        Expr::Lit(e) => &e.attrs,
        Expr::Loop(e) => &e.attrs,
        Expr::Macro(e) => &e.attrs,
        Expr::Match(e) => &e.attrs,
        Expr::MethodCall(e) => &e.attrs,
        Expr::Paren(e) => &e.attrs,
        Expr::Path(e) => &e.attrs,
        Expr::Range(e) => &e.attrs,
        Expr::RawAddr(e) => &e.attrs,
        Expr::Reference(e) => &e.attrs,
        Expr::Repeat(e) => &e.attrs,
        Expr::Return(e) => &e.attrs,
        Expr::Struct(e) => &e.attrs,
        Expr::Try(e) => &e.attrs,
        Expr::TryBlock(e) => &e.attrs,
        Expr::Tuple(e) => &e.attrs,
        Expr::Unary(e) => &e.attrs,
        Expr::Unsafe(e) => &e.attrs,
        Expr::While(e) => &e.attrs,
        Expr::Yield(e) => &e.attrs,
        _ => &[],
    }
}

/// Scans a single Rust source string for mutable Windows-only `#[cfg(...)]` violations.
pub fn scan_source(rel_path: &str, source: &str) -> ScanResult {
    scan_source_inner(rel_path, source, false)
}

fn scan_source_inner(rel_path: &str, source: &str, file_is_windows_only: bool) -> ScanResult {
    let parsed = match syn::parse_file(source) {
        Ok(file) => file,
        Err(err) => {
            let mut result = ScanResult::default();
            result.violations.push(Violation {
                path: rel_path.to_owned(),
                line: err.span().start().line,
                reason: format!("failed to parse Rust source in check-cfg-hygiene: {err}"),
            });
            return result;
        }
    };
    let mut visitor = HygieneVisitor {
        rel_path,
        file_is_windows_only,
        mod_scope: Vec::new(),
        active_clauses: Vec::new(),
        result: ScanResult::default(),
    };
    visitor.visit_file(&parsed);
    visitor.result
}
