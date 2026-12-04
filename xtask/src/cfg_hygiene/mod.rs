//! `check-cfg-hygiene`: verifies that mutable `#[cfg(windows)]` / `#[cfg(not(unix))]` logic
//! lives inside `.cargo/windows-only` files rather than hidden in mixed cross-platform files.
//!
//! **Why this matters for mutation testing:**
//! - Linux mutation shards skip `#[cfg(windows)]` / `#[cfg(not(unix))]` regions (not compiled on Linux).
//! - Windows mutation CI (`.github/workflows/mutants.yml`) only mutates files listed in
//!   `.cargo/windows-only` (because mixed files contain `#[cfg(unix)]` arms that Windows does not compile).
//! - Consequently, any Windows-only function, `impl`, inline `mod`, trait default method, or mutable
//!   branch/operator placed outside `.cargo/windows-only` is a silent blind spot for BOTH mutation gates.
//!
//! Thin wiring (such as `mod foo_windows;`, `use`, struct/enum fields, match-arm delegation, or
//! single-call delegation into `*_windows.rs`) is permitted in mixed files; real Windows-only logic
//! must live in `.cargo/windows-only` or be extracted into a cross-platform helper tested everywhere.

mod inspect;
mod lexer;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use inspect::{external_mod_name, inspect_windows_construct, skip_attached_construct};
use lexer::{Tok, TokKind, tokenize};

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
    /// Total `#[cfg(...)]` / `#![cfg(...)]` attributes seen in this file.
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
         Move Windows-only logic into a file listed in .cargo/windows-only (or extract a cross-platform helper).",
        violations.len()
    ))
}

fn normalize_rel_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            _ => {}
        }
    }
    if parts.is_empty() { path.to_string_lossy().replace('\\', "/") } else { parts.join("/") }
}

fn resolve_external_mod_candidates(
    parent_rel: &str,
    mod_scope: &[String],
    name: &str,
    explicit_path: Option<&str>,
) -> Vec<String> {
    let parent_path = Path::new(parent_rel);
    let parent_dir = parent_path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = parent_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let base_dir = if matches!(file_name, "lib.rs" | "main.rs" | "mod.rs") {
        parent_dir.to_path_buf()
    } else {
        let stem = parent_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        parent_dir.join(stem)
    };
    if let Some(p) = explicit_path {
        let mut dir = if mod_scope.is_empty() { parent_dir.to_path_buf() } else { base_dir };
        for s in mod_scope {
            dir.push(s);
        }
        return vec![normalize_rel_path(&dir.join(p))];
    }
    let mut dir = base_dir;
    for s in mod_scope {
        dir.push(s);
    }
    vec![normalize_rel_path(&dir.join(format!("{name}.rs"))), normalize_rel_path(&dir.join(name).join("mod.rs"))]
}

fn validate_external_windows_mod(
    root: &Path,
    parent_rel: &str,
    ext_mod: &ExternalWindowsMod,
    windows_only: &HashSet<String>,
    violations: &mut Vec<Violation>,
) {
    let candidates = resolve_external_mod_candidates(
        parent_rel,
        &ext_mod.mod_scope,
        &ext_mod.name,
        ext_mod.explicit_path.as_deref(),
    );
    let existing: Vec<&String> = candidates.iter().filter(|rel| root.join(rel).is_file()).collect();
    if existing.is_empty() {
        if !candidates.iter().any(|c| windows_only.contains(c)) {
            violations.push(Violation {
                path: parent_rel.to_owned(),
                line: ext_mod.line,
                reason: format!(
                    "external Windows-only module `mod {};` target ({}) is not listed in .cargo/windows-only",
                    ext_mod.name,
                    candidates.join(" or ")
                ),
            });
        }
        return;
    }
    for rel in existing {
        if !windows_only.contains(rel) {
            violations.push(Violation {
                path: parent_rel.to_owned(),
                line: ext_mod.line,
                reason: format!(
                    "external Windows-only module `mod {};` resolves to `{rel}`, which is not listed in .cargo/windows-only",
                    ext_mod.name
                ),
            });
        }
    }
}

fn is_skipped_path(rel: &str) -> bool {
    if rel.starts_with("crates/apack-sim/") {
        return true;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.last().is_some_and(|&name| name == "tests.rs" || name.ends_with("_tests.rs")) {
        return true;
    }
    parts.iter().any(|&comp| comp == "tests" || comp == "benches")
}

fn collect_prod_rs_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let rel = normalize_rel_path(path.strip_prefix(root).unwrap_or(&path));
        if is_skipped_path(&rel) {
            continue;
        }
        if path.is_dir() {
            collect_prod_rs_files(root, &path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Attribute & cfg(...) predicate analysis
// ---------------------------------------------------------------------------

struct ParsedAttr<'a> {
    is_inner: bool,
    line: usize,
    inner: &'a [Tok],
    next_idx: usize,
}

fn parse_attr(tokens: &[Tok], idx: usize) -> Option<ParsedAttr<'_>> {
    if !tokens.get(idx)?.is_punct("#") {
        return None;
    }
    let line = tokens[idx].line;
    let (is_inner, bracket_idx) =
        if tokens.get(idx + 1).is_some_and(|t| t.is_punct("!")) { (true, idx + 2) } else { (false, idx + 1) };
    if !tokens.get(bracket_idx).is_some_and(|t| t.is_punct("[")) {
        return None;
    }
    let close_idx = find_matching_delim(tokens, bracket_idx, "[", "]")?;
    Some(ParsedAttr { is_inner, line, inner: &tokens[bracket_idx + 1..close_idx], next_idx: close_idx + 1 })
}

fn find_matching_delim(tokens: &[Tok], open_idx: usize, open: &str, close: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(open_idx) {
        if tok.is_punct(open) {
            depth += 1;
        } else if tok.is_punct(close) {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tri {
    True,
    False,
    Unknown,
}

impl Tri {
    fn from_bool(b: bool) -> Self {
        if b { Self::True } else { Self::False }
    }

    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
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
const WIN_TEST: TargetEnv = TargetEnv { windows: true, unix: false, linux: false, test: true };
const LINUX_PROD: TargetEnv = TargetEnv { windows: false, unix: true, linux: true, test: false };
const LINUX_TEST: TargetEnv = TargetEnv { windows: false, unix: true, linux: true, test: true };

#[derive(Debug, Clone)]
enum CfgClause<'a> {
    Direct(&'a [Tok]),
    Implies { cond: &'a [Tok], inner: Box<CfgClause<'a>> },
}

fn extract_cfg_pred(inner: &[Tok]) -> Option<&[Tok]> {
    if inner.len() >= 3
        && inner[0].is_ident("cfg")
        && inner[1].is_punct("(")
        && let Some(close) = find_matching_delim(inner, 1, "(", ")")
    {
        Some(&inner[2..close])
    } else {
        None
    }
}

/// Extracts all effective `cfg(...)` clauses from `inner`, including conditional `cfg(...)`
/// nested arbitrarily deep inside `cfg_attr(P, ...)` (`Audit-10 #4`).
fn extract_cfg_clauses<'a>(inner: &'a [Tok], out: &mut Vec<CfgClause<'a>>) -> bool {
    if let Some(pred) = extract_cfg_pred(inner) {
        out.push(CfgClause::Direct(pred));
        return true;
    }
    let Some(args) = unwrap_call(inner, "cfg_attr") else {
        return false;
    };
    let parts = split_top_level_commas(args);
    if parts.len() < 2 {
        return false;
    }
    let cond = parts[0];
    let mut found = false;
    for nested in &parts[1..] {
        let mut sub = Vec::new();
        if extract_cfg_clauses(nested, &mut sub) {
            found = true;
            for clause in sub {
                out.push(CfgClause::Implies { cond, inner: Box::new(clause) });
            }
        }
    }
    found
}

fn eval_clause(clause: &CfgClause<'_>, env: TargetEnv) -> Tri {
    match clause {
        CfgClause::Direct(pred) => eval_pred(pred, env),
        CfgClause::Implies { cond, inner } => eval_pred(cond, env).not().or(eval_clause(inner, env)),
    }
}

fn is_test_attr(inner: &[Tok]) -> bool {
    inner.len() == 1 && inner[0].is_ident("test")
}

fn split_top_level_commas(tokens: &[Tok]) -> Vec<&[Tok]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.is_punct("(") || tok.is_punct("[") || tok.is_punct("{") {
            depth += 1;
        } else if tok.is_punct(")") || tok.is_punct("]") || tok.is_punct("}") {
            depth = depth.saturating_sub(1);
        } else if depth == 0 && tok.is_punct(",") {
            parts.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    if start < tokens.len() {
        parts.push(&tokens[start..]);
    }
    parts
}

fn unwrap_call<'a>(tokens: &'a [Tok], name: &str) -> Option<&'a [Tok]> {
    if tokens.len() >= 3
        && tokens[0].is_ident(name)
        && tokens[1].is_punct("(")
        && find_matching_delim(tokens, 1, "(", ")") == Some(tokens.len() - 1)
    {
        Some(&tokens[2..tokens.len() - 1])
    } else {
        None
    }
}

fn eval_pred(pred: &[Tok], env: TargetEnv) -> Tri {
    if pred.len() == 1 {
        if pred[0].is_ident("windows") {
            return Tri::from_bool(env.windows);
        }
        if pred[0].is_ident("unix") {
            return Tri::from_bool(env.unix);
        }
        if pred[0].is_ident("test") {
            return Tri::from_bool(env.test);
        }
        return Tri::Unknown;
    }
    if pred.len() == 3
        && pred[1].is_punct("=")
        && let TokKind::StringLit(val) = &pred[2].kind
    {
        if pred[0].is_ident("target_os") {
            return Tri::from_bool(match val.as_str() {
                "windows" => env.windows,
                "linux" => env.linux,
                _ => false,
            });
        }
        if pred[0].is_ident("target_family") {
            return Tri::from_bool(match val.as_str() {
                "windows" => env.windows,
                "unix" => env.unix,
                _ => false,
            });
        }
        if pred[0].is_ident("target_env") {
            return Tri::from_bool(match val.as_str() {
                "msvc" => env.windows,
                "gnu" => env.linux,
                _ => false,
            });
        }
        if pred[0].is_ident("target_arch") {
            return Tri::from_bool(val == "x86_64");
        }
        if pred[0].is_ident("target_pointer_width") {
            return Tri::from_bool(val == "64");
        }
        if pred[0].is_ident("target_endian") {
            return Tri::from_bool(val == "little");
        }
        return Tri::Unknown;
    }
    if let Some(inner) = unwrap_call(pred, "not") {
        return eval_pred(inner, env).not();
    }
    if let Some(args) = unwrap_call(pred, "all") {
        return split_top_level_commas(args).into_iter().fold(Tri::True, |acc, p| acc.and(eval_pred(p, env)));
    }
    if let Some(args) = unwrap_call(pred, "any") {
        return split_top_level_commas(args).into_iter().fold(Tri::False, |acc, p| acc.or(eval_pred(p, env)));
    }
    Tri::Unknown
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CfgKind {
    NotCfg,
    Test,
    WindowsOnly,
    Other,
}

/// Classifies the conjunction of all `#[cfg(...)]` / `#[cfg_attr(..., cfg(...))]` clauses (and
/// optional `#[test]`) on a single item, block, or module using 3-valued logic across
/// Windows/Linux production & test targets.
fn classify_cfg_group(clauses: &[CfgClause<'_>], has_test_attr: bool) -> CfgKind {
    if has_test_attr {
        return CfgKind::Test;
    }
    if clauses.is_empty() {
        return CfgKind::NotCfg;
    }
    let eval_all = |env: TargetEnv| clauses.iter().fold(Tri::True, |acc, c| acc.and(eval_clause(c, env)));
    let win_prod = eval_all(WIN_PROD);
    let linux_prod = eval_all(LINUX_PROD);
    let win_test = eval_all(WIN_TEST);
    let linux_test = eval_all(LINUX_TEST);

    // Compiles ONLY when `cfg(test)` is active (never in Windows or Linux production).
    if win_prod == Tri::False && linux_prod == Tri::False && (win_test != Tri::False || linux_test != Tri::False) {
        return CfgKind::Test;
    }
    // Can compile in Windows production, while NEVER compiling in Linux production or Linux tests
    // (so Linux mutation testing never mutates it).
    if win_prod != Tri::False && linux_prod == Tri::False && linux_test == Tri::False {
        return CfgKind::WindowsOnly;
    }
    CfgKind::Other
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeDefKind {
    StructOrUnion,
    Enum,
}

/// Advances from inside an enclosing `{ ... }` block to just past its closing `}`.
fn skip_to_enclosing_brace_end(tokens: &[Tok], start: usize) -> usize {
    let mut depth = 1usize;
    let mut i = start;
    while i < tokens.len() {
        if tokens[i].is_punct("{") {
            depth += 1;
        } else if tokens[i].is_punct("}") {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    tokens.len()
}

/// Scans a single Rust source file for mutable `#[cfg(windows)]` / `#[cfg(not(unix))]` sites.
pub fn scan_source(rel_path: &str, source: &str) -> ScanResult {
    scan_source_inner(rel_path, source, false)
}

fn scan_source_inner(rel_path: &str, source: &str, file_is_windows_only: bool) -> ScanResult {
    let tokens = tokenize(source);
    let mut result = ScanResult::default();
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut mod_scope: Vec<(String, usize)> = Vec::new();
    let mut type_def_depths: Vec<(TypeDefKind, usize)> = Vec::new();
    let mut pending_type_def: Option<TypeDefKind> = None;
    let scope_names = |scope: &[(String, usize)]| -> Vec<String> { scope.iter().map(|(n, _)| n.clone()).collect() };

    while i < tokens.len() {
        if tokens[i].is_punct("{") {
            let in_enum_now = type_def_depths.last().is_some_and(|(k, d)| *k == TypeDefKind::Enum && *d == brace_depth);
            brace_depth += 1;
            if let Some(kind) = pending_type_def.take() {
                type_def_depths.push((kind, brace_depth));
            } else if in_enum_now {
                // Struct-like enum variant body (`enum E { Win { #[cfg(windows)] field: T } }`).
                type_def_depths.push((TypeDefKind::StructOrUnion, brace_depth));
            }
            i += 1;
            continue;
        }
        if tokens[i].is_punct("}") {
            brace_depth = brace_depth.saturating_sub(1);
            pending_type_def = None;
            while mod_scope.last().is_some_and(|(_, d)| *d > brace_depth) {
                mod_scope.pop();
            }
            while type_def_depths.last().is_some_and(|(_, d)| *d > brace_depth) {
                type_def_depths.pop();
            }
            i += 1;
            continue;
        }
        if tokens[i].is_punct(";") {
            pending_type_def = None;
            i += 1;
            continue;
        }
        let is_member_access = i > 0 && (tokens[i - 1].is_punct(".") || tokens[i - 1].is_punct("::"));
        let next_is_type_ident =
            matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokKind::Ident(name)) if name != "as");
        if next_is_type_ident && !is_member_access {
            if tokens[i].is_ident("struct")
                || (tokens[i].is_ident("union")
                    && (i == 0
                        || tokens[i - 1].is_punct("{")
                        || tokens[i - 1].is_punct("}")
                        || tokens[i - 1].is_punct(";")
                        || tokens[i - 1].is_punct("]")
                        || tokens[i - 1].is_punct(")")
                        || tokens[i - 1].is_ident("pub")))
            {
                pending_type_def = Some(TypeDefKind::StructOrUnion);
                i += 1;
                continue;
            }
            if tokens[i].is_ident("enum") {
                pending_type_def = Some(TypeDefKind::Enum);
                i += 1;
                continue;
            }
        }

        // Track inline `mod <name> { ... }` scopes for resolving nested external `mod` targets.
        if tokens[i].is_ident("mod")
            && let Some(TokKind::Ident(mod_name)) = tokens.get(i + 1).map(|t| &t.kind)
        {
            if tokens.get(i + 2).is_some_and(|t| t.is_punct("{")) {
                mod_scope.push((mod_name.clone(), brace_depth + 1));
                brace_depth += 1;
                pending_type_def = None;
                i += 3;
                continue;
            }
            if file_is_windows_only && tokens.get(i + 2).is_some_and(|t| t.is_punct(";")) {
                result.external_windows_mods.push(ExternalWindowsMod {
                    line: tokens[i].line,
                    name: mod_name.clone(),
                    explicit_path: None,
                    mod_scope: scope_names(&mod_scope),
                });
                i += 3;
                continue;
            }
        }

        let Some(attr) = parse_attr(&tokens, i) else {
            i += 1;
            continue;
        };

        if attr.is_inner {
            // Collect consecutive stacked inner `#![...]` attributes so conjunctions like
            // `#![cfg(not(test))] #![cfg(any(test, windows))]` or `#![cfg_attr(not(windows), cfg(any()))]`
            // are evaluated together.
            let mut inner_clauses = Vec::new();
            let mut first_cfg_line = None;
            let mut has_test = is_test_attr(attr.inner);
            if extract_cfg_clauses(attr.inner, &mut inner_clauses) {
                result.cfg_attrs_seen += 1;
                first_cfg_line = Some(attr.line);
            }
            let mut cursor = attr.next_idx;
            while let Some(next_attr) = parse_attr(&tokens, cursor) {
                if !next_attr.is_inner {
                    break;
                }
                if is_test_attr(next_attr.inner) {
                    has_test = true;
                }
                if extract_cfg_clauses(next_attr.inner, &mut inner_clauses) {
                    result.cfg_attrs_seen += 1;
                    first_cfg_line.get_or_insert(next_attr.line);
                }
                cursor = next_attr.next_idx;
            }
            match classify_cfg_group(&inner_clauses, has_test) {
                CfgKind::Test => {
                    if brace_depth == 0 {
                        return result;
                    }
                    i = skip_to_enclosing_brace_end(&tokens, cursor);
                    brace_depth -= 1;
                    pending_type_def = None;
                    while mod_scope.last().is_some_and(|(_, d)| *d > brace_depth) {
                        mod_scope.pop();
                    }
                    while type_def_depths.last().is_some_and(|(_, d)| *d > brace_depth) {
                        type_def_depths.pop();
                    }
                    continue;
                }
                CfgKind::WindowsOnly if !file_is_windows_only => {
                    result.violations.push(Violation {
                        path: rel_path.to_owned(),
                        line: first_cfg_line.unwrap_or(attr.line),
                        reason: "Windows-only inner attribute `#![cfg(...)]` outside .cargo/windows-only".to_owned(),
                    });
                    if brace_depth == 0 {
                        return result;
                    }
                    i = skip_to_enclosing_brace_end(&tokens, cursor);
                    brace_depth -= 1;
                    pending_type_def = None;
                    while mod_scope.last().is_some_and(|(_, d)| *d > brace_depth) {
                        mod_scope.pop();
                    }
                    while type_def_depths.last().is_some_and(|(_, d)| *d > brace_depth) {
                        type_def_depths.pop();
                    }
                    continue;
                }
                CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {
                    i = cursor;
                    continue;
                }
            }
        }

        // Collect consecutive stacked outer attributes starting at `i` and evaluate their
        // `#[cfg(...)]` / `#[cfg_attr(..., cfg(...))]` conjunction together so split predicates
        // cannot evade detection.
        let mut outer_clauses = Vec::new();
        let mut first_cfg_line = None;
        let mut has_test = is_test_attr(attr.inner);
        let mut cfg_attr_paths: Vec<(usize, Vec<&[Tok]>, String)> = Vec::new();
        if extract_cfg_clauses(attr.inner, &mut outer_clauses) {
            result.cfg_attrs_seen += 1;
            first_cfg_line = Some(attr.line);
        }
        let mut found_paths = Vec::new();
        extract_cfg_attr_paths(attr.inner, &mut Vec::new(), &mut found_paths);
        if !found_paths.is_empty() {
            result.cfg_attrs_seen += 1;
            cfg_attr_paths.extend(found_paths.into_iter().map(|(preds, p)| (attr.line, preds, p)));
        }
        let mut explicit_path = parse_path_attr(attr.inner);
        let mut cursor = attr.next_idx;

        while let Some(next_attr) = parse_attr(&tokens, cursor) {
            if next_attr.is_inner {
                break;
            }
            if is_test_attr(next_attr.inner) {
                has_test = true;
            }
            if extract_cfg_clauses(next_attr.inner, &mut outer_clauses) {
                result.cfg_attrs_seen += 1;
                first_cfg_line.get_or_insert(next_attr.line);
            }
            let mut next_paths = Vec::new();
            extract_cfg_attr_paths(next_attr.inner, &mut Vec::new(), &mut next_paths);
            if !next_paths.is_empty() {
                result.cfg_attrs_seen += 1;
                cfg_attr_paths.extend(next_paths.into_iter().map(|(preds, p)| (next_attr.line, preds, p)));
            }
            if let Some(p) = parse_path_attr(next_attr.inner) {
                explicit_path = Some(p);
            }
            cursor = next_attr.next_idx;
        }

        let in_struct_def =
            type_def_depths.last().is_some_and(|(k, d)| *k == TypeDefKind::StructOrUnion && *d == brace_depth);
        let in_enum_def = type_def_depths.last().is_some_and(|(k, d)| *k == TypeDefKind::Enum && *d == brace_depth);
        let group_kind = classify_cfg_group(&outer_clauses, has_test);
        match group_kind {
            CfgKind::Test => {
                i = skip_attached_construct(&tokens, cursor);
                continue;
            }
            CfgKind::WindowsOnly => {
                let cfg_line = first_cfg_line.unwrap_or(attr.line);
                let end = skip_attached_construct(&tokens, cursor);
                let slice = &tokens[cursor..end];
                if let Some(mod_name) = external_mod_name(slice) {
                    record_windows_external_mod(
                        &mut result.external_windows_mods,
                        cfg_line,
                        mod_name,
                        explicit_path,
                        cfg_attr_paths,
                        &outer_clauses,
                        true,
                        &mod_scope,
                    );
                } else if !file_is_windows_only
                    && let Some(reason) = inspect_windows_construct(slice, in_struct_def, in_enum_def)
                {
                    result.violations.push(Violation { path: rel_path.to_owned(), line: cfg_line, reason });
                }
                i = end;
            }
            CfgKind::NotCfg | CfgKind::Other => {
                let end = skip_attached_construct(&tokens, cursor);
                let slice = &tokens[cursor..end];
                if let Some(mod_name) = external_mod_name(slice) {
                    record_windows_external_mod(
                        &mut result.external_windows_mods,
                        first_cfg_line.unwrap_or(attr.line),
                        mod_name,
                        explicit_path,
                        cfg_attr_paths,
                        &outer_clauses,
                        file_is_windows_only,
                        &mod_scope,
                    );
                    i = end;
                } else {
                    i = cursor;
                }
            }
        }
    }

    result
}

#[allow(clippy::too_many_arguments)]
fn record_windows_external_mod(
    out: &mut Vec<ExternalWindowsMod>,
    fallback_line: usize,
    mod_name: &str,
    explicit_path: Option<String>,
    cfg_attr_paths: Vec<(usize, Vec<&[Tok]>, String)>,
    outer_clauses: &[CfgClause<'_>],
    always_windows_only: bool,
    mod_scope: &[(String, usize)],
) {
    let scope_vec = || mod_scope.iter().map(|(n, _)| n.clone()).collect();
    let mut unconditionally_overridden = false;
    for (line, preds, p) in cfg_attr_paths {
        let preds_win_prod = preds.iter().fold(Tri::True, |acc, pred| acc.and(eval_pred(pred, WIN_PROD)));
        let mut combined = outer_clauses.to_vec();
        combined.extend(preds.into_iter().map(CfgClause::Direct));
        let combined_win_prod = combined.iter().fold(Tri::True, |acc, c| acc.and(eval_clause(c, WIN_PROD)));
        if (always_windows_only && combined_win_prod != Tri::False)
            || classify_cfg_group(&combined, false) == CfgKind::WindowsOnly
        {
            out.push(ExternalWindowsMod {
                line,
                name: mod_name.to_owned(),
                explicit_path: Some(p),
                mod_scope: scope_vec(),
            });
            if preds_win_prod == Tri::True {
                unconditionally_overridden = true;
            }
        }
    }
    if always_windows_only && !unconditionally_overridden {
        out.push(ExternalWindowsMod {
            line: fallback_line,
            name: mod_name.to_owned(),
            explicit_path,
            mod_scope: scope_vec(),
        });
    }
}

fn extract_cfg_attr_paths<'a>(inner: &'a [Tok], prefix: &mut Vec<&'a [Tok]>, out: &mut Vec<(Vec<&'a [Tok]>, String)>) {
    let Some(args) = unwrap_call(inner, "cfg_attr") else {
        return;
    };
    let parts = split_top_level_commas(args);
    if parts.len() < 2 {
        return;
    }
    prefix.push(parts[0]);
    for nested in &parts[1..] {
        if let Some(path) = parse_path_attr(nested) {
            out.push((prefix.clone(), path));
        } else {
            extract_cfg_attr_paths(nested, prefix, out);
        }
    }
    prefix.pop();
}

fn parse_path_attr(inner: &[Tok]) -> Option<String> {
    if inner.len() == 3
        && inner[0].is_ident("path")
        && inner[1].is_punct("=")
        && let TokKind::StringLit(s) = &inner[2].kind
    {
        return Some(s.clone());
    }
    None
}
