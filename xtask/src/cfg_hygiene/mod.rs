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

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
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

/// An external (non-inline) Windows-only `mod <name>;` declaration whose resolved target file must
/// be listed in `.cargo/windows-only` so Windows mutation CI covers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalWindowsMod {
    /// 1-based line number of the `#[cfg(...)]` / `#[cfg_attr(...)]` attribute or `mod` declaration.
    pub line: usize,
    /// Unraw module identifier name.
    pub name: String,
    /// Candidate repository-relative paths in `rustc` resolution order (`foo.rs`, `foo/mod.rs`, or explicit `#[path]`).
    pub candidates: Vec<PathBuf>,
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
            // `mod <child>;` compiled on Windows must also be allowlisted (and parse errors fail closed).
            let res = scan_source_inner(&rel, &source, true);
            violations.extend(res.violations);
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
    let Some(first) = ext_mod.candidates.first() else {
        return;
    };
    let resolved = ext_mod.candidates.iter().find(|c| root.join(c).is_file()).unwrap_or(first);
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

/// Lexically normalizes `/` and `\` separators as well as `.` and `..` segments without touching the filesystem.
fn normalize_rel_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let is_abs = raw.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|&last| last != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            normal => parts.push(normal),
        }
    }
    if is_abs { format!("/{}", parts.join("/")) } else { parts.join("/") }
}

fn ident_unraw_str(id: &syn::Ident) -> String {
    id.unraw().to_string()
}

fn is_builtin_attr_path(path: &syn::Path, target: &str) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|s| ident_unraw_str(&s.ident)).collect();
    match segs.as_slice() {
        [single] => single == target,
        [root, .., last] if matches!(root.as_str(), "core" | "std") => last == target,
        _ => false,
    }
}

fn is_test_attr_path(path: &syn::Path) -> bool {
    path.segments.last().is_some_and(|s| ident_unraw_str(&s.ident) == "test")
}

// ============================================================================
// Exact Boolean SAT/valuation `cfg(...)` / `cfg_attr(...)` evaluator
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tri {
    False,
    Unknown,
    True,
}

#[derive(Debug, Clone, Copy)]
struct TargetEnv {
    windows: bool,
    unix: bool,
    linux: bool,
    test: bool,
    vendor: &'static str,
    env: &'static str,
    arch: &'static str,
}

/// Concrete Windows production targets (`x86_64`/`aarch64` MSVC + GNU).
const WIN_PROD_PROFILES: [TargetEnv; 3] = [
    TargetEnv { windows: true, unix: false, linux: false, test: false, vendor: "pc", env: "msvc", arch: "x86_64" },
    TargetEnv { windows: true, unix: false, linux: false, test: false, vendor: "pc", env: "msvc", arch: "aarch64" },
    TargetEnv { windows: true, unix: false, linux: false, test: false, vendor: "pc", env: "gnu", arch: "x86_64" },
];

/// Concrete Linux CI production targets (`x86_64` + `aarch64` GNU).
const LINUX_PROD_PROFILES: [TargetEnv; 2] = [
    TargetEnv { windows: false, unix: true, linux: true, test: false, vendor: "unknown", env: "gnu", arch: "x86_64" },
    TargetEnv { windows: false, unix: true, linux: true, test: false, vendor: "unknown", env: "gnu", arch: "aarch64" },
];

/// Concrete Linux CI `cargo-mutants` test targets (`x86_64` + `aarch64` GNU, `cfg(test)`).
const LINUX_TEST_PROFILES: [TargetEnv; 2] = [
    TargetEnv { windows: false, unix: true, linux: true, test: true, vendor: "unknown", env: "gnu", arch: "x86_64" },
    TargetEnv { windows: false, unix: true, linux: true, test: true, vendor: "unknown", env: "gnu", arch: "aarch64" },
];

/// Hard upper bound on distinct unknown atoms in a `#[cfg]` formula (`2^16 = 65_536` truth-table
/// rows max; formulas exceeding this cap fail closed rather than approximating).
const MAX_EXACT_UNKNOWN_ATOMS: usize = 16;

#[derive(Debug, Clone)]
enum CfgPred {
    /// Rust 1.88+ boolean literal `cfg(true)` / `cfg(false)` (distinct from raw `r#true` / `r#false`).
    Bool(bool),
    /// `windows`, `unix`, `test`, `doctest`, `debug_assertions`, or bare/raw ident.
    Ident(String),
    /// `key = "val"` (e.g. `target_os = "windows"`).
    KeyVal(String, String),
    /// `all(...)`
    All(Vec<CfgPred>),
    /// `any(...)`
    Any(Vec<CfgPred>),
    /// `not(...)`
    Not(Box<CfgPred>),
    /// Unrecognized cfg predicate keyed by normalized token representation.
    Unknown(String),
}

impl Parse for CfgPred {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        if input.peek(syn::LitBool) {
            let lit: syn::LitBool = input.parse()?;
            if input.peek(syn::token::Paren) || input.peek(Token![=]) {
                return Err(input.error("unexpected arguments after boolean cfg literal"));
            }
            return Ok(CfgPred::Bool(lit.value));
        }
        let path: syn::Path = input.call(syn::Path::parse_mod_style)?;
        let name = if path.leading_colon.is_none() && path.segments.len() == 1 {
            ident_unraw_str(&path.segments[0].ident)
        } else {
            path.segments.iter().map(|s| ident_unraw_str(&s.ident)).collect::<Vec<_>>().join("::")
        };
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
                    if !content.is_empty() {
                        return Err(content.error("unexpected extra tokens in cfg(not(...))"));
                    }
                    Ok(CfgPred::Not(Box::new(inner)))
                }
                _ => {
                    let inner: TokenStream = content.parse()?;
                    Ok(CfgPred::Unknown(format!("{name}({inner})")))
                }
            }
        } else if input.peek(Token![=]) {
            let _: Token![=] = input.parse()?;
            let lit: syn::LitStr = input.parse()?;
            Ok(CfgPred::KeyVal(name, lit.value()))
        } else {
            Ok(CfgPred::Ident(name))
        }
    }
}

impl CfgPred {
    fn eval_atom(&self, env: TargetEnv) -> Result<bool, String> {
        match self {
            Self::Bool(b) => Ok(*b),
            Self::Ident(name) => match name.as_str() {
                "windows" => Ok(env.windows),
                "unix" => Ok(env.unix),
                "test" => Ok(env.test),
                "target_thread_local" => Ok(true),
                "debug_assertions" => Err("id:debug_assertions".to_owned()),
                // Closed-world for Cargo builds without custom `rustc-cfg` flags: all other
                // bare/raw idents (`r#true`, `r#false`, `doctest`, `miri`, `proc_macro`, `linux`,
                // `macos`, etc.) evaluate to `false`.
                _ => Ok(false),
            },
            Self::KeyVal(key, val) => match key.as_str() {
                "target_os" => Ok(match val.as_str() {
                    "windows" => env.windows,
                    "linux" => env.linux,
                    _ => false,
                }),
                "target_family" => Ok(match val.as_str() {
                    "windows" => env.windows,
                    "unix" => env.unix,
                    _ => false,
                }),
                "target_vendor" => Ok(val == env.vendor),
                "target_env" => Ok(val == env.env),
                "target_abi" => Ok(val.is_empty()),
                "target_arch" => Ok(val == env.arch),
                "target_pointer_width" => Ok(val == "64"),
                "target_endian" => Ok(val == "little"),
                "panic" => Ok(val == "unwind"),
                "target_feature" => Ok(match env.arch {
                    "x86_64" => matches!(val.as_str(), "fxsr" | "sse" | "sse2" | "x87"),
                    "aarch64" => val == "neon",
                    _ => false,
                }),
                "target_has_atomic" | "target_has_atomic_load_store" | "target_has_atomic_equal_alignment" => {
                    Ok(matches!(val.as_str(), "8" | "16" | "32" | "64" | "ptr")
                        || (env.arch == "aarch64" && val == "128"))
                }
                // Only Cargo features are dynamic across CI builds; all other deterministic or
                // non-default target keys (`target_feature = "crt-static"`, unknown `k = "v"`,
                // etc.) evaluate closed-world to `false` on our CI profiles.
                "feature" => Err(format!("kv:feature={val}")),
                _ => Ok(false),
            },
            Self::Unknown(raw) => Err(format!("raw:{raw}")),
            Self::All(_) | Self::Any(_) | Self::Not(_) => unreachable!("compound predicate"),
        }
    }

    fn collect_unknown_atoms(&self, env: TargetEnv, out: &mut BTreeSet<String>) {
        match self {
            Self::All(items) | Self::Any(items) => {
                for p in items {
                    p.collect_unknown_atoms(env, out);
                }
            }
            Self::Not(inner) => inner.collect_unknown_atoms(env, out),
            leaf => {
                if let Err(atom) = leaf.eval_atom(env) {
                    out.insert(atom);
                }
            }
        }
    }

    fn eval_exact(&self, env: TargetEnv, atoms: &[String], mask: usize) -> bool {
        match self {
            Self::All(items) => items.iter().all(|p| p.eval_exact(env, atoms, mask)),
            Self::Any(items) => items.iter().any(|p| p.eval_exact(env, atoms, mask)),
            Self::Not(inner) => !inner.eval_exact(env, atoms, mask),
            leaf => match leaf.eval_atom(env) {
                Ok(b) => b,
                Err(atom) => {
                    let idx = atoms.binary_search(&atom).expect("atom collected");
                    ((mask >> idx) & 1) != 0
                }
            },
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
    fn collect_unknown_atoms(&self, env: TargetEnv, out: &mut BTreeSet<String>) {
        match self {
            Self::Direct(p) => p.collect_unknown_atoms(env, out),
            Self::Implies { cond, nested } => {
                cond.collect_unknown_atoms(env, out);
                nested.collect_unknown_atoms(env, out);
            }
        }
    }

    fn eval_exact(&self, env: TargetEnv, atoms: &[String], mask: usize) -> bool {
        match self {
            Self::Direct(p) => p.eval_exact(env, atoms, mask),
            Self::Implies { cond, nested } => !cond.eval_exact(env, atoms, mask) || nested.eval_exact(env, atoms, mask),
        }
    }
}

fn clauses_exceed_atom_cap(clauses: &[CfgClause]) -> bool {
    let mut atom_set = BTreeSet::new();
    for c in clauses {
        c.collect_unknown_atoms(WIN_PROD_PROFILES[0], &mut atom_set);
        if atom_set.len() > MAX_EXACT_UNKNOWN_ATOMS {
            return true;
        }
    }
    false
}

/// Exact truth-table valuation over `<= MAX_EXACT_UNKNOWN_ATOMS` unknown atoms (returns `None` on cap overflow).
fn eval_clauses_exact(clauses: &[CfgClause], env: TargetEnv) -> Option<Tri> {
    if clauses.is_empty() {
        return Some(Tri::True);
    }
    let mut atom_set = BTreeSet::new();
    for c in clauses {
        c.collect_unknown_atoms(env, &mut atom_set);
        if atom_set.len() > MAX_EXACT_UNKNOWN_ATOMS {
            return None;
        }
    }
    let atoms: Vec<String> = atom_set.into_iter().collect();
    let total = 1usize << atoms.len();
    let mut saw_true = false;
    let mut saw_false = false;
    for mask in 0..total {
        if clauses.iter().all(|c| c.eval_exact(env, &atoms, mask)) {
            saw_true = true;
        } else {
            saw_false = true;
        }
        if saw_true && saw_false {
            return Some(Tri::Unknown);
        }
    }
    Some(if saw_true { Tri::True } else { Tri::False })
}

fn possible_on_win_prod(clauses: &[CfgClause]) -> bool {
    WIN_PROD_PROFILES.iter().any(|&env| eval_clauses_exact(clauses, env).is_none_or(|t| t != Tri::False))
}

fn possible_on_linux_prod(clauses: &[CfgClause]) -> bool {
    LINUX_PROD_PROFILES.iter().any(|&env| eval_clauses_exact(clauses, env).is_some_and(|t| t != Tri::False))
}

fn possible_on_linux_test(clauses: &[CfgClause]) -> bool {
    LINUX_TEST_PROFILES.iter().any(|&env| eval_clauses_exact(clauses, env).is_some_and(|t| t != Tri::False))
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
    let win_prod = possible_on_win_prod(clauses);
    let linux_prod = possible_on_linux_prod(clauses);
    let linux_test = possible_on_linux_test(clauses);

    if !win_prod && !linux_prod {
        return CfgKind::Test;
    }
    if win_prod && !linux_prod && !linux_test {
        return CfgKind::WindowsOnly;
    }
    CfgKind::Other
}

fn wrap_cond_prefix(mut clause: CfgClause, cond_prefix: &[CfgPred]) -> CfgClause {
    for cond in cond_prefix.iter().rev() {
        clause = CfgClause::Implies { cond: cond.clone(), nested: Box::new(clause) };
    }
    clause
}

/// Parses the comma-separated items inside a `cfg_attr(cond, item1, item2, ...)` argument list,
/// extracting nested `cfg(...)`, `test`, `cfg_attr(...)`, and `path = "..."` overrides recursively.
fn parse_cfg_attr_tokens(
    tokens: TokenStream,
    cond_prefix: &mut Vec<CfgPred>,
    clauses_out: &mut Vec<CfgClause>,
    paths_out: &mut Vec<(Vec<CfgPred>, String)>,
) -> syn::Result<()> {
    let parser = |input: ParseStream<'_>| -> syn::Result<()> {
        let cond: CfgPred = input.parse()?;
        let _: Token![,] = input.parse()?;
        cond_prefix.push(cond);
        let mut inner_err: Option<syn::Error> = None;
        while !input.is_empty() {
            let mut item_tts = Vec::new();
            while !input.is_empty() && !input.peek(Token![,]) {
                item_tts.push(input.parse::<TokenTree>()?);
            }
            let _ = input.parse::<Option<Token![,]>>()?;
            if !item_tts.is_empty()
                && let Err(e) =
                    inspect_nested_attr_tokens(item_tts.into_iter().collect(), cond_prefix, clauses_out, paths_out)
            {
                inner_err.get_or_insert(e);
            }
        }
        cond_prefix.pop();
        if let Some(e) = inner_err {
            return Err(e);
        }
        Ok(())
    };
    parser.parse2(tokens)
}

fn inspect_nested_attr_tokens(
    tokens: TokenStream,
    cond_prefix: &mut Vec<CfgPred>,
    clauses_out: &mut Vec<CfgClause>,
    paths_out: &mut Vec<(Vec<CfgPred>, String)>,
) -> syn::Result<()> {
    let parser = |input: ParseStream<'_>| -> syn::Result<()> {
        let path: syn::Path = input.call(syn::Path::parse_mod_style)?;
        if is_builtin_attr_path(&path, "cfg") {
            let content;
            syn::parenthesized!(content in input);
            let pred: CfgPred = content.parse()?;
            let _ = content.parse::<Option<Token![,]>>()?;
            if !content.is_empty() {
                return Err(content.error("unexpected extra tokens in nested cfg(...)"));
            }
            if !input.is_empty() {
                return Err(input.error("unexpected trailing tokens after nested cfg(...)"));
            }
            clauses_out.push(wrap_cond_prefix(CfgClause::Direct(pred), cond_prefix));
        } else if is_builtin_attr_path(&path, "cfg_attr") {
            let content;
            syn::parenthesized!(content in input);
            let inner: TokenStream = content.parse()?;
            if !input.is_empty() {
                return Err(input.error("unexpected trailing tokens after nested cfg_attr(...)"));
            }
            parse_cfg_attr_tokens(inner, cond_prefix, clauses_out, paths_out)?;
        } else if is_builtin_attr_path(&path, "path") {
            let _: Token![=] = input.parse()?;
            let lit: syn::LitStr = input.parse()?;
            if !input.is_empty() {
                return Err(input.error("unexpected trailing tokens after nested path = ..."));
            }
            paths_out.push((cond_prefix.clone(), lit.value()));
        } else if is_test_attr_path(&path) {
            if input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in input);
                let _: TokenStream = content.parse()?;
            }
            if !input.is_empty() {
                return Err(input.error("unexpected trailing tokens after nested test attribute"));
            }
            // `#[cfg_attr(cond, test)]` (including parameterized forms like `tokio::test(...)`)
            // strips the item in `cond` prod builds and skips it in `cargo-mutants` when `cond`
            // holds, while leaving it as production code when `¬cond`!
            clauses_out.push(wrap_cond_prefix(CfgClause::Direct(CfgPred::Ident("false".to_owned())), cond_prefix));
        } else {
            // Consume arbitrary arguments on unrelated nested attributes (`allow(...)`, `inline`, etc.).
            let _: TokenStream = input.parse()?;
        }
        Ok(())
    };
    parser.parse2(tokens)
}

struct ParsedAttrs {
    kind: CfgKind,
    has_test: bool,
    cfg_line: Option<usize>,
    cfg_attrs_seen: usize,
    clauses: Vec<CfgClause>,
    explicit_path: Option<String>,
    cfg_attr_paths: Vec<(usize, Vec<CfgPred>, String)>,
    errors: Vec<(usize, String)>,
}

fn parse_single_cfg_pred(tokens: TokenStream) -> syn::Result<CfgPred> {
    let parser = |input: ParseStream<'_>| -> syn::Result<CfgPred> {
        let pred: CfgPred = input.parse()?;
        let _ = input.parse::<Option<Token![,]>>()?;
        if !input.is_empty() {
            return Err(input.error("unexpected extra tokens in #[cfg(...)]"));
        }
        Ok(pred)
    };
    parser.parse2(tokens)
}

fn parse_attr_group(attrs: &[Attribute], inner_only: bool) -> ParsedAttrs {
    let mut clauses = Vec::new();
    let mut cfg_line = None;
    let mut cfg_attrs_seen = 0usize;
    let mut has_test = false;
    let mut explicit_path = None;
    let mut cfg_attr_paths = Vec::new();
    let mut errors = Vec::new();

    for attr in attrs {
        let is_inner = matches!(attr.style, AttrStyle::Inner(_));
        if is_inner != inner_only {
            continue;
        }
        let line = attr.span().start().line;
        if is_test_attr_path(attr.path()) {
            has_test = true;
            continue;
        }
        if is_builtin_attr_path(attr.path(), "cfg") {
            cfg_attrs_seen += 1;
            cfg_line.get_or_insert(line);
            match &attr.meta {
                syn::Meta::List(ml) => match parse_single_cfg_pred(ml.tokens.clone()) {
                    Ok(pred) => clauses.push(CfgClause::Direct(pred)),
                    Err(err) => errors.push((line, format!("malformed #[cfg(...)] attribute: {err}"))),
                },
                _ => errors.push((line, "malformed #[cfg] attribute: expected parenthesized predicate".to_owned())),
            }
            continue;
        }
        if is_builtin_attr_path(attr.path(), "cfg_attr") {
            match &attr.meta {
                syn::Meta::List(ml) => {
                    let before_clauses = clauses.len();
                    let mut found_paths = Vec::new();
                    match parse_cfg_attr_tokens(ml.tokens.clone(), &mut Vec::new(), &mut clauses, &mut found_paths) {
                        Ok(()) => {
                            if clauses.len() > before_clauses {
                                cfg_attrs_seen += 1;
                                cfg_line.get_or_insert(line);
                            }
                            if !found_paths.is_empty() {
                                cfg_attrs_seen += 1;
                                cfg_attr_paths.extend(found_paths.into_iter().map(|(preds, p)| (line, preds, p)));
                            }
                        }
                        Err(err) => {
                            cfg_attrs_seen += 1;
                            errors.push((line, format!("malformed #[cfg_attr(...)] attribute: {err}")));
                        }
                    }
                }
                _ => {
                    cfg_attrs_seen += 1;
                    errors.push((line, "malformed #[cfg_attr] attribute: expected argument list".to_owned()));
                }
            }
            continue;
        }
        if is_builtin_attr_path(attr.path(), "path") {
            match &attr.meta {
                syn::Meta::NameValue(nv) => {
                    if let Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(s), .. }) = &nv.value {
                        explicit_path = Some(s.value());
                    } else {
                        errors.push((line, "unsupported non-literal #[path = ...] attribute".to_owned()));
                    }
                }
                _ => errors.push((line, "malformed #[path] attribute: expected `#[path = \"...\"]`".to_owned())),
            }
        }
    }

    if clauses_exceed_atom_cap(&clauses) {
        errors.push((
            cfg_line.unwrap_or(1),
            format!("#[cfg] predicate exceeds maximum unknown-atom complexity ({MAX_EXACT_UNKNOWN_ATOMS})"),
        ));
    }

    ParsedAttrs {
        kind: classify_cfg_group(&clauses, has_test),
        has_test,
        cfg_line,
        cfg_attrs_seen,
        clauses,
        explicit_path,
        cfg_attr_paths,
        errors,
    }
}

fn is_test_only_attrs(attrs: &[Attribute]) -> bool {
    parse_attr_group(attrs, false).kind == CfgKind::Test
}

// ============================================================================
// Mutable Windows-only logic inspector (`syn::visit::Visit` over AST + macro tokens)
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

    fn scan_macro_body_tokens(&mut self, tokens: TokenStream) {
        if self.reason.is_some() {
            return;
        }
        // First try parsing comma-separated expressions (`vec![...]`, `assert!(...)`, `format!(...)`).
        if let Ok(exprs) = syn::punctuated::Punctuated::<Expr, Token![,]>::parse_terminated.parse2(tokens.clone()) {
            for e in &exprs {
                self.visit_expr(e);
                if self.reason.is_some() {
                    return;
                }
            }
            return;
        }
        // Next try parsing as block statements.
        if let Ok(stmts) = syn::Block::parse_within.parse2(tokens.clone()) {
            for s in &stmts {
                self.visit_stmt(s);
                if self.reason.is_some() {
                    return;
                }
            }
            return;
        }
        // Fallback token-level scan for custom macro DSLs (`matches!(x, Some(n) if n > 0)`, metavariable bodies).
        self.scan_raw_tokens(tokens);
    }

    fn scan_raw_tokens(&mut self, tokens: TokenStream) {
        let tts: Vec<TokenTree> = tokens.into_iter().collect();
        let mut i = 0usize;
        while i < tts.len() && self.reason.is_none() {
            match &tts[i] {
                TokenTree::Ident(id) => {
                    let s = ident_unraw_str(id);
                    match s.as_str() {
                        "if" => self.flag("conditional `if` branch"),
                        "else" => self.flag("`else` branch"),
                        "match" => self.flag("`match` dispatch"),
                        "for" => self.flag("`for` loop"),
                        "while" => self.flag("`while` loop"),
                        "loop" => self.flag("`loop`"),
                        "fn" => self.flag("nested function"),
                        "impl" => self.flag("nested `impl` block"),
                        "mod" => self.flag("nested module"),
                        "include" if matches!(tts.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!') => {
                            self.flag("`include!` macro");
                        }
                        _ => {}
                    }
                }
                TokenTree::Punct(p) => {
                    let prev = i.checked_sub(1).and_then(|idx| tts.get(idx));
                    let next = tts.get(i + 1);
                    let prev_is_value = match prev {
                        Some(TokenTree::Literal(_) | TokenTree::Group(_)) => true,
                        Some(TokenTree::Ident(id)) => !matches!(
                            ident_unraw_str(id).as_str(),
                            "move" | "async" | "static" | "const" | "let" | "return"
                        ),
                        _ => false,
                    };
                    match p.as_char() {
                        '+' | '*' => self.flag("arithmetic/bitwise operator"),
                        '/' | '%' | '^' => {
                            let is_assign = matches!(next, Some(TokenTree::Punct(np)) if np.as_char() == '=');
                            if is_assign || prev_is_value {
                                self.flag("arithmetic/bitwise operator");
                            }
                        }
                        '-' => {
                            let is_arrow = matches!(next, Some(TokenTree::Punct(np)) if np.as_char() == '>');
                            let is_neg_lit = !prev_is_value && matches!(next, Some(TokenTree::Literal(_)));
                            if !is_arrow && !is_neg_lit {
                                self.flag("subtraction/negation operator `-`");
                            }
                        }
                        '=' if matches!(next, Some(TokenTree::Punct(np)) if np.as_char() == '=') => {
                            self.flag("comparison operator `==`");
                        }
                        '<' => {
                            let is_turbofish = i >= 2
                                && matches!(
                                    (tts.get(i - 2), prev),
                                    (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)))
                                        if a.as_char() == ':' && b.as_char() == ':'
                                );
                            if is_turbofish {
                                // Skip balanced generic arguments `::<Option<Vec<u32>>>` while still
                                // inspecting any `[u8; expr]` or `{ expr }` groups inside them.
                                let mut depth = 1usize;
                                let mut j = i + 1;
                                while j < tts.len() && depth > 0 && self.reason.is_none() {
                                    match &tts[j] {
                                        TokenTree::Punct(tp) if tp.as_char() == '<' => depth += 1,
                                        TokenTree::Punct(tp)
                                            if tp.as_char() == '>'
                                                && !matches!(
                                                    tts.get(j.saturating_sub(1)),
                                                    Some(TokenTree::Punct(pp)) if matches!(pp.as_char(), '-' | '=')
                                                ) =>
                                        {
                                            depth -= 1;
                                        }
                                        TokenTree::Group(g) => self.scan_macro_body_tokens(g.stream()),
                                        _ => {}
                                    }
                                    j += 1;
                                }
                                if depth == 0 {
                                    i = j;
                                    continue;
                                }
                            }
                            self.flag("comparison operator `<`");
                        }
                        '>' if !matches!(prev, Some(TokenTree::Punct(pp)) if matches!(pp.as_char(), '=' | '-')) => {
                            self.flag("comparison operator `>`");
                        }
                        '!' => {
                            if matches!(next, Some(TokenTree::Punct(np)) if np.as_char() == '=') {
                                self.flag("comparison operator `!=`");
                            } else {
                                let is_macro_bang =
                                    matches!(
                                        prev,
                                        Some(TokenTree::Ident(id))
                                            if !matches!(
                                                ident_unraw_str(id).as_str(),
                                                "return"
                                                    | "break"
                                                    | "yield"
                                                    | "else"
                                                    | "in"
                                                    | "if"
                                                    | "while"
                                                    | "match"
                                                    | "let"
                                                    | "const"
                                                    | "static"
                                                    | "where"
                                            )
                                    ) && matches!(next, Some(TokenTree::Group(_) | TokenTree::Ident(_)));
                                let is_inner_attr = matches!(prev, Some(TokenTree::Punct(pp)) if pp.as_char() == '#');
                                let is_never_ret = i >= 2
                                    && matches!(
                                        (tts.get(i - 2), prev),
                                        (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)))
                                            if a.as_char() == '-' && b.as_char() == '>'
                                    );
                                if !is_macro_bang && !is_inner_attr && !is_never_ret {
                                    self.flag("boolean negation `!`");
                                }
                            }
                        }
                        '&' => {
                            let is_and_or_assign =
                                matches!(next, Some(TokenTree::Punct(np)) if matches!(np.as_char(), '&' | '='));
                            if is_and_or_assign || prev_is_value {
                                self.flag("boolean/bitwise `&` operator");
                            }
                        }
                        '|' => {
                            let is_assign = matches!(next, Some(TokenTree::Punct(np)) if np.as_char() == '=');
                            if is_assign || prev_is_value {
                                self.flag("boolean/bitwise `|` operator");
                            }
                        }
                        _ => {}
                    }
                }
                TokenTree::Group(g) => self.scan_macro_body_tokens(g.stream()),
                TokenTree::Literal(_) => {}
            }
            i += 1;
        }
    }

    fn scan_macro_rules_rhs(&mut self, tokens: TokenStream) {
        let tts: Vec<TokenTree> = tokens.into_iter().collect();
        let mut i = 0usize;
        while i + 2 < tts.len() && self.reason.is_none() {
            if let (TokenTree::Punct(eq), TokenTree::Punct(gt), TokenTree::Group(rhs)) =
                (&tts[i], &tts[i + 1], &tts[i + 2])
                && eq.as_char() == '='
                && gt.as_char() == '>'
            {
                self.scan_macro_body_tokens(rhs.stream());
                i += 3;
                continue;
            }
            i += 1;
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
    mac.path.segments.last().is_some_and(|s| ident_unraw_str(&s.ident) == "include")
}

fn is_macro_rules_path(path: &syn::Path) -> bool {
    path.segments.last().is_some_and(|s| ident_unraw_str(&s.ident) == "macro_rules")
}

impl<'ast> Visit<'ast> for MutableLogicFinder {
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.reason.is_some() {
            return;
        }
        if is_include_macro(mac) {
            self.flag("`include!` macro");
        } else if is_macro_rules_path(&mac.path) {
            self.scan_macro_rules_rhs(mac.tokens.clone());
        } else {
            self.scan_macro_body_tokens(mac.tokens.clone());
        }
    }

    fn visit_item(&mut self, item: &'ast Item) {
        if self.reason.is_some() || is_test_only_attrs(item_attrs(item)) {
            return;
        }
        match item {
            Item::Fn(f) => self.flag(format!("nested function `{}`", ident_unraw_str(&f.sig.ident))),
            Item::Impl(_) => self.flag("nested `impl` block"),
            Item::Mod(m) => self.flag(format!("nested module `mod {}`", ident_unraw_str(&m.ident))),
            Item::Trait(t) => {
                self.visit_generics(&t.generics);
                for sb in &t.supertraits {
                    self.visit_type_param_bound(sb);
                }
                for ti in &t.items {
                    if self.reason.is_some() {
                        break;
                    }
                    let ti_attrs = trait_item_attrs(ti);
                    if is_test_only_attrs(ti_attrs) {
                        continue;
                    }
                    if let syn::TraitItem::Fn(f) = ti
                        && f.default.is_some()
                    {
                        self.flag("trait default method body");
                        break;
                    }
                    visit::visit_trait_item(self, ti);
                }
            }
            Item::Const(c) => {
                self.visit_generics(&c.generics);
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
            Item::TraitAlias(ta) => {
                self.visit_generics(&ta.generics);
                for b in &ta.bounds {
                    self.visit_type_param_bound(b);
                }
            }
            Item::ForeignMod(fm) => visit::visit_item_foreign_mod(self, fm),
            Item::Macro(m) => {
                if m.ident.is_some() {
                    self.scan_macro_rules_rhs(m.mac.tokens.clone());
                } else {
                    self.visit_macro(&m.mac);
                }
            }
            _ => {}
        }
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if self.reason.is_some() || is_test_only_attrs(&field.attrs) {
            return;
        }
        visit::visit_field(self, field);
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if self.reason.is_some() || is_test_only_attrs(&variant.attrs) {
            return;
        }
        visit::visit_variant(self, variant);
    }

    fn visit_pat(&mut self, pat: &'ast syn::Pat) {
        if self.reason.is_some() || is_test_only_attrs(pat_attrs(pat)) {
            return;
        }
        visit::visit_pat(self, pat);
    }

    fn visit_field_pat(&mut self, fp: &'ast syn::FieldPat) {
        if self.reason.is_some() || is_test_only_attrs(&fp.attrs) {
            return;
        }
        visit::visit_field_pat(self, fp);
    }

    fn visit_bare_fn_arg(&mut self, arg: &'ast syn::BareFnArg) {
        if self.reason.is_some() || is_test_only_attrs(&arg.attrs) {
            return;
        }
        visit::visit_bare_fn_arg(self, arg);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if self.reason.is_some() {
            return;
        }
        match stmt {
            Stmt::Local(local) => {
                if is_test_only_attrs(&local.attrs) {
                    return;
                }
                self.visit_pat(&local.pat);
                if let Some(init) = &local.init {
                    self.visit_expr(&init.expr);
                    if init.diverge.is_some() {
                        self.flag("`else` branch");
                    }
                }
            }
            Stmt::Item(item) => self.visit_item(item),
            Stmt::Expr(expr, _) => self.visit_expr(expr),
            Stmt::Macro(m) => {
                if !is_test_only_attrs(&m.attrs) {
                    self.visit_macro(&m.mac);
                }
            }
        }
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if self.reason.is_some() || is_test_only_attrs(expr_attrs(expr)) {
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
    /// Directory containing `rel_path` (used for `#[path = "..."]` at `inline_mod_dirs.is_empty()`).
    file_dir: PathBuf,
    /// Default submodule search directory at the root of `rel_path` (`file_dir` for `lib`/`main`/`mod`,
    /// else `file_dir/<stem>`).
    root_mod_dir: PathBuf,
    /// Stack of active inline `mod` `(search_dir, path_selection_clauses)` entries (`None` when
    /// inside an unresolvable metavariable inline module `mod $m { ... }` without explicit `#[path]`).
    inline_mod_dirs: Vec<(Option<PathBuf>, Vec<CfgClause>)>,
    active_clauses: Vec<CfgClause>,
    seen_violations: HashSet<(usize, String)>,
    result: ScanResult,
}

enum RawModShape {
    ExternalConcrete(String),
    ExternalMetavar,
    InlineConcrete(String),
    InlineMetavar,
    NotMod,
}

/// Skips leading visibility / macro-metavariable / repetition prefixes (`pub`, `pub(...)`,
/// `$vis`, `$($vis)?`, `$($vis:vis)*`, etc.) and returns the index of the next token.
fn skip_macro_vis_prefix(tts: &[TokenTree], mut k: usize) -> usize {
    loop {
        if matches!(tts.get(k), Some(TokenTree::Ident(id)) if ident_unraw_str(id) == "pub") {
            k += 1;
            if matches!(tts.get(k), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis) {
                k += 1;
            }
            continue;
        }
        if matches!(tts.get(k), Some(TokenTree::Punct(d)) if d.as_char() == '$') {
            match tts.get(k + 1) {
                Some(TokenTree::Ident(_)) => {
                    k += 2;
                    continue;
                }
                Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
                    k += 2;
                    // Optional repetition separator token followed by `*` / `+` / `?`:
                    if matches!(tts.get(k), Some(TokenTree::Punct(q)) if matches!(q.as_char(), '*' | '+' | '?')) {
                        k += 1;
                    } else if matches!(
                        tts.get(k + 1),
                        Some(TokenTree::Punct(q)) if matches!(q.as_char(), '*' | '+' | '?')
                    ) {
                        k += 2;
                    }
                    continue;
                }
                _ => {}
            }
        }
        break;
    }
    k
}

fn classify_raw_mod_unit(unit: &[TokenTree]) -> RawModShape {
    let mut k = skip_macro_vis_prefix(unit, 0);
    if !matches!(unit.get(k), Some(TokenTree::Ident(id)) if ident_unraw_str(id) == "mod") {
        return RawModShape::NotMod;
    }
    k += 1;
    match (unit.get(k), unit.get(k + 1), unit.get(k + 2)) {
        (Some(TokenTree::Ident(name)), Some(TokenTree::Punct(semi)), _) if semi.as_char() == ';' => {
            RawModShape::ExternalConcrete(ident_unraw_str(name))
        }
        (Some(TokenTree::Ident(name)), Some(TokenTree::Group(g)), _) if g.delimiter() == Delimiter::Brace => {
            RawModShape::InlineConcrete(ident_unraw_str(name))
        }
        (Some(TokenTree::Punct(dollar)), Some(TokenTree::Ident(_)), Some(TokenTree::Punct(semi)))
            if dollar.as_char() == '$' && semi.as_char() == ';' =>
        {
            RawModShape::ExternalMetavar
        }
        (Some(TokenTree::Punct(dollar)), Some(TokenTree::Ident(_)), Some(TokenTree::Group(g)))
            if dollar.as_char() == '$' && g.delimiter() == Delimiter::Brace =>
        {
            RawModShape::InlineMetavar
        }
        _ => RawModShape::NotMod,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitForm {
    /// Always terminated by top-level `;` (`let`, `static`, `type`, `use`, `extern crate`, non-block `const <ident>`).
    SemicolonOnly,
    /// Item with optional generic header `<...>` terminated by `;` or body `{ ... }` at `angle_depth == 0`.
    HeaderItem,
    /// Expression or match arm: stops at `;`, `,`, or `{ ... }` when not followed by a continuation token.
    ExprOrArm,
}

fn classify_unit_form(tts: &[TokenTree], start: usize) -> UnitForm {
    let mut k = skip_macro_vis_prefix(tts, start);
    while k < tts.len() {
        match &tts[k] {
            TokenTree::Ident(id) => match ident_unraw_str(id).as_str() {
                "unsafe" | "async" | "default" | "auto" => k += 1,
                "let" | "static" | "type" | "use" => return UnitForm::SemicolonOnly,
                "extern" => {
                    k += 1;
                    if matches!(tts.get(k), Some(TokenTree::Ident(c)) if ident_unraw_str(c) == "crate") {
                        return UnitForm::SemicolonOnly;
                    }
                    if matches!(tts.get(k), Some(TokenTree::Literal(_))) {
                        k += 1;
                    }
                    if matches!(tts.get(k), Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace) {
                        return UnitForm::HeaderItem;
                    }
                }
                "const" => {
                    // `const { ... }` is an expression block; `const [unsafe] [extern] fn` is a `HeaderItem`;
                    // `const NAME: T = ...;` is `SemicolonOnly`.
                    match tts.get(k + 1) {
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => return UnitForm::ExprOrArm,
                        Some(TokenTree::Ident(next_id))
                            if matches!(ident_unraw_str(next_id).as_str(), "fn" | "unsafe" | "extern") =>
                        {
                            k += 1;
                        }
                        _ => return UnitForm::SemicolonOnly,
                    }
                }
                "fn" | "struct" | "enum" | "union" | "trait" | "impl" | "mod" => {
                    return UnitForm::HeaderItem;
                }
                _ => return UnitForm::ExprOrArm,
            },
            _ => return UnitForm::ExprOrArm,
        }
    }
    UnitForm::ExprOrArm
}

fn is_expr_continuation_token(tt: Option<&TokenTree>, allow_postfix_group: bool) -> bool {
    match tt {
        Some(TokenTree::Punct(p)) => {
            matches!(p.as_char(), '.' | '?' | '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '<' | '>' | '=' | '!')
        }
        Some(TokenTree::Ident(id)) => ident_unraw_str(id) == "as",
        Some(TokenTree::Group(g)) if allow_postfix_group => {
            matches!(g.delimiter(), Delimiter::Bracket | Delimiter::Parenthesis)
        }
        _ => false,
    }
}

fn find_attributed_unit_end(tts: &[TokenTree], start: usize, allow_postfix_group_at_start: bool) -> usize {
    let form = classify_unit_form(tts, start);
    let mut angle_depth = 0usize;
    let mut k = start;
    while k < tts.len() {
        match &tts[k] {
            TokenTree::Punct(p) if p.as_char() == ';' => return k + 1,
            TokenTree::Punct(p) if p.as_char() == ',' && form == UnitForm::ExprOrArm && angle_depth == 0 => {
                return k + 1;
            }
            TokenTree::Punct(p) if form == UnitForm::HeaderItem && p.as_char() == '<' => {
                angle_depth += 1;
                k += 1;
            }
            TokenTree::Punct(p)
                if form == UnitForm::HeaderItem
                    && p.as_char() == '>'
                    && !matches!(
                        k.checked_sub(1).and_then(|idx| tts.get(idx)),
                        Some(TokenTree::Punct(prev)) if matches!(prev.as_char(), '-' | '=')
                    ) =>
            {
                angle_depth = angle_depth.saturating_sub(1);
                k += 1;
            }
            TokenTree::Group(g)
                if g.delimiter() == Delimiter::Brace && form != UnitForm::SemicolonOnly && angle_depth == 0 =>
            {
                if form == UnitForm::HeaderItem {
                    return (k + 1).min(tts.len());
                }
                // `ExprOrArm`: consume `else { ... }` / `else if ... { ... }` chains, and continue
                // scanning if followed by a postfix/binary/cast continuation (`+`, `.`, `?`, `as`, `[...]`, `(...)`).
                while matches!(tts.get(k + 1), Some(TokenTree::Ident(id)) if ident_unraw_str(id) == "else") {
                    k += 2;
                    while k < tts.len() {
                        if matches!(&tts[k], TokenTree::Group(bg) if bg.delimiter() == Delimiter::Brace) {
                            break;
                        }
                        k += 1;
                    }
                }
                let allow_postfix_group = allow_postfix_group_at_start || k > start;
                if is_expr_continuation_token(tts.get(k + 1), allow_postfix_group) {
                    k += 1;
                    continue;
                }
                return (k + 1).min(tts.len());
            }
            _ => k += 1,
        }
    }
    tts.len()
}

impl<'a> HygieneVisitor<'a> {
    fn new(rel_path: &'a str, file_is_windows_only: bool) -> Self {
        let parent_path = Path::new(rel_path);
        let file_dir = parent_path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
        let stem = parent_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let root_mod_dir = if matches!(stem, "lib" | "main" | "mod") { file_dir.clone() } else { file_dir.join(stem) };
        Self {
            rel_path,
            file_is_windows_only,
            file_dir,
            root_mod_dir,
            inline_mod_dirs: Vec::new(),
            active_clauses: Vec::new(),
            seen_violations: HashSet::new(),
            result: ScanResult::default(),
        }
    }

    fn push_raw_violation(&mut self, line: usize, reason: String) {
        if self.seen_violations.insert((line, reason.clone())) {
            self.result.violations.push(Violation { path: self.rel_path.to_owned(), line, reason });
        }
    }

    fn push_violation(&mut self, line: usize, reason: impl Into<String>) {
        if !self.file_is_windows_only {
            self.push_raw_violation(line, reason.into());
        }
    }

    fn report_parse_errors(&mut self, parsed: &ParsedAttrs) {
        for (line, msg) in &parsed.errors {
            // Malformed `#[cfg]` / `#[cfg_attr]` / `#[path]` fails closed even in `.cargo/windows-only`!
            self.push_raw_violation(*line, msg.clone());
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

    fn current_default_mod_dir(&self) -> Option<&Path> {
        match self.inline_mod_dirs.last() {
            None => Some(&self.root_mod_dir),
            Some((dir, _)) => dir.as_deref(),
        }
    }

    fn current_dir_path_clauses(&self) -> &[CfgClause] {
        self.inline_mod_dirs.last().map_or(&[], |(_, c)| c.as_slice())
    }

    /// Per the Rust Reference ("Module source filenames"), an explicit `#[path = "..."]` at the top
    /// level of a file resolves relative to `self.file_dir`, whereas inside an inline `mod` it
    /// resolves relative to the enclosing inline module's directory.
    fn current_explicit_path_base(&self) -> Option<&Path> {
        match self.inline_mod_dirs.last() {
            None => Some(&self.file_dir),
            Some((dir, _)) => dir.as_deref(),
        }
    }

    fn external_mod_candidates(&self, mod_name: &str, explicit_path: Option<&str>) -> Option<Vec<PathBuf>> {
        if let Some(explicit) = explicit_path {
            self.current_explicit_path_base().map(|base| vec![base.join(explicit)])
        } else {
            self.current_default_mod_dir()
                .map(|base| vec![base.join(format!("{mod_name}.rs")), base.join(mod_name).join("mod.rs")])
        }
    }

    fn inline_mod_dir_for(&self, mod_name: Option<&str>, explicit_path: Option<&str>) -> Option<PathBuf> {
        if let Some(explicit) = explicit_path {
            self.current_explicit_path_base().map(|base| base.join(explicit))
        } else {
            let name = mod_name?;
            self.current_default_mod_dir().map(|base| base.join(name))
        }
    }

    fn record_external_mod(&mut self, parsed: &ParsedAttrs, fallback_line: usize, mod_name: &str) {
        let dir_clauses = self.current_dir_path_clauses();
        let mut base_clauses = Vec::with_capacity(self.active_clauses.len() + dir_clauses.len() + parsed.clauses.len());
        base_clauses.extend(self.active_clauses.iter().cloned());
        base_clauses.extend(dir_clauses.iter().cloned());
        base_clauses.extend(parsed.clauses.iter().cloned());
        if !possible_on_win_prod(&base_clauses) {
            return;
        }

        for (line, preds, p) in &parsed.cfg_attr_paths {
            let mut override_clauses = base_clauses.clone();
            override_clauses.extend(preds.iter().cloned().map(CfgClause::Direct));
            let win_prod = possible_on_win_prod(&override_clauses);
            if (self.file_is_windows_only && win_prod)
                || classify_cfg_group(&override_clauses, false) == CfgKind::WindowsOnly
            {
                if let Some(candidates) = self.external_mod_candidates(mod_name, Some(p)) {
                    self.result.external_windows_mods.push(ExternalWindowsMod {
                        line: *line,
                        name: mod_name.to_owned(),
                        candidates,
                    });
                } else {
                    self.push_raw_violation(
                        *line,
                        format!(
                            "Windows-only external module `mod {mod_name};` inside metavariable module cannot be statically verified against .cargo/windows-only"
                        ),
                    );
                }
            }
        }

        let mut default_clauses = base_clauses;
        for (_, preds, _) in &parsed.cfg_attr_paths {
            default_clauses.push(CfgClause::Direct(CfgPred::Not(Box::new(CfgPred::All(preds.clone())))));
        }
        let default_win_prod = possible_on_win_prod(&default_clauses);
        if (self.file_is_windows_only && default_win_prod)
            || classify_cfg_group(&default_clauses, false) == CfgKind::WindowsOnly
        {
            if let Some(candidates) = self.external_mod_candidates(mod_name, parsed.explicit_path.as_deref()) {
                self.result.external_windows_mods.push(ExternalWindowsMod {
                    line: fallback_line,
                    name: mod_name.to_owned(),
                    candidates,
                });
            } else {
                self.push_raw_violation(
                    fallback_line,
                    format!(
                        "Windows-only external module `mod {mod_name};` inside metavariable module cannot be statically verified against .cargo/windows-only"
                    ),
                );
            }
        }
    }

    fn record_metavar_external_mod(&mut self, parsed: &ParsedAttrs, fallback_line: usize) {
        let dir_clauses = self.current_dir_path_clauses();
        let mut base_clauses = Vec::with_capacity(self.active_clauses.len() + dir_clauses.len() + parsed.clauses.len());
        base_clauses.extend(self.active_clauses.iter().cloned());
        base_clauses.extend(dir_clauses.iter().cloned());
        base_clauses.extend(parsed.clauses.iter().cloned());
        if !possible_on_win_prod(&base_clauses) {
            return;
        }

        for (line, preds, p) in &parsed.cfg_attr_paths {
            let mut override_clauses = base_clauses.clone();
            override_clauses.extend(preds.iter().cloned().map(CfgClause::Direct));
            let win_prod = possible_on_win_prod(&override_clauses);
            if (self.file_is_windows_only && win_prod)
                || classify_cfg_group(&override_clauses, false) == CfgKind::WindowsOnly
            {
                if let Some(candidates) = self.external_mod_candidates("$metavar", Some(p)) {
                    self.result.external_windows_mods.push(ExternalWindowsMod {
                        line: *line,
                        name: "$metavar".to_owned(),
                        candidates,
                    });
                } else {
                    self.push_raw_violation(
                        *line,
                        "Windows-only macro external `mod $...;` cannot be statically verified against .cargo/windows-only"
                            .to_owned(),
                    );
                }
            }
        }

        let mut default_clauses = base_clauses;
        for (_, preds, _) in &parsed.cfg_attr_paths {
            default_clauses.push(CfgClause::Direct(CfgPred::Not(Box::new(CfgPred::All(preds.clone())))));
        }
        let default_win_prod = possible_on_win_prod(&default_clauses);
        if (self.file_is_windows_only && default_win_prod)
            || classify_cfg_group(&default_clauses, false) == CfgKind::WindowsOnly
        {
            if let Some(explicit) = parsed.explicit_path.as_deref()
                && let Some(candidates) = self.external_mod_candidates("$metavar", Some(explicit))
            {
                self.result.external_windows_mods.push(ExternalWindowsMod {
                    line: fallback_line,
                    name: "$metavar".to_owned(),
                    candidates,
                });
            } else {
                // Fail closed even in `.cargo/windows-only`: `mod $m;` without an explicit resolvable
                // `#[path]` cannot be statically verified against `.cargo/windows-only`.
                self.push_raw_violation(
                    fallback_line,
                    "Windows-only macro external `mod $...;` cannot be statically verified against .cargo/windows-only"
                        .to_owned(),
                );
            }
        }
    }

    /// Computes all inline-module `(base_dir, path_selection_clauses)` entries reachable on `WIN_PROD`.
    fn reachable_inline_mod_dirs(
        &self,
        parsed: &ParsedAttrs,
        mod_name: Option<&str>,
    ) -> Vec<(Option<PathBuf>, Vec<CfgClause>)> {
        let parent_path_clauses = self.current_dir_path_clauses();
        let mut active_and_item = Vec::with_capacity(self.active_clauses.len() + parsed.clauses.len());
        active_and_item.extend(self.active_clauses.iter().cloned());
        active_and_item.extend(parsed.clauses.iter().cloned());

        let mut dirs = Vec::new();
        for (_, preds, p) in &parsed.cfg_attr_paths {
            let mut path_clauses = parent_path_clauses.to_vec();
            path_clauses.extend(preds.iter().cloned().map(CfgClause::Direct));
            let mut check = active_and_item.clone();
            check.extend(path_clauses.iter().cloned());
            if possible_on_win_prod(&check) {
                dirs.push((self.inline_mod_dir_for(mod_name, Some(p)), path_clauses));
            }
        }
        let mut default_path_clauses = parent_path_clauses.to_vec();
        for (_, preds, _) in &parsed.cfg_attr_paths {
            default_path_clauses.push(CfgClause::Direct(CfgPred::Not(Box::new(CfgPred::All(preds.clone())))));
        }
        let mut default_check = active_and_item;
        default_check.extend(default_path_clauses.iter().cloned());
        if possible_on_win_prod(&default_check) || dirs.is_empty() {
            dirs.push((self.inline_mod_dir_for(mod_name, parsed.explicit_path.as_deref()), default_path_clauses));
        }
        dirs
    }

    /// Checks inner `#![...]` attributes on a file/module/impl/trait/fn/extern/block.
    /// Returns `None` if the container should be skipped (either test-only or flagged Windows-only),
    /// or `Some(clauses)` to inherit into the container's children.
    fn check_inner_attrs(&mut self, attrs: &[Attribute], fallback_line: usize) -> Option<Vec<CfgClause>> {
        let parsed = parse_attr_group(attrs, true);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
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

    /// Scans raw macro body tokens (including `macro_rules!` expansion arms) for nested `#[cfg(...)]`
    /// / `#[cfg_attr(...)]` attributes so macros can never hide Windows-only items or logic.
    fn scan_macro_tokens_for_cfg(&mut self, tokens: TokenStream) {
        if let Ok(file) = syn::parse2::<syn::File>(tokens.clone()) {
            self.visit_file(&file);
            return;
        }
        let tts: Vec<TokenTree> = tokens.into_iter().collect();
        self.scan_token_slice_for_cfg(&tts);
    }

    fn scan_token_slice_for_cfg(&mut self, tts: &[TokenTree]) {
        let entry_saved = self.active_clauses.len();
        let mut i = 0usize;
        while i < tts.len() {
            if let TokenTree::Punct(p) = &tts[i]
                && p.as_char() == '#'
            {
                let mut syn_attrs = Vec::new();
                let mut cursor = i;
                while cursor < tts.len() {
                    if let TokenTree::Punct(hash) = &tts[cursor]
                        && hash.as_char() == '#'
                    {
                        if let Some(TokenTree::Group(bracket)) = tts.get(cursor + 1)
                            && bracket.delimiter() == Delimiter::Bracket
                        {
                            let snippet: TokenStream =
                                [tts[cursor].clone(), tts[cursor + 1].clone()].into_iter().collect();
                            if let Ok(parsed_attrs) = Attribute::parse_outer.parse2(snippet) {
                                syn_attrs.extend(parsed_attrs);
                                cursor += 2;
                                continue;
                            }
                        } else if let (Some(TokenTree::Punct(bang)), Some(TokenTree::Group(bracket))) =
                            (tts.get(cursor + 1), tts.get(cursor + 2))
                            && bang.as_char() == '!'
                            && bracket.delimiter() == Delimiter::Bracket
                        {
                            let snippet: TokenStream =
                                [tts[cursor].clone(), tts[cursor + 1].clone(), tts[cursor + 2].clone()]
                                    .into_iter()
                                    .collect();
                            if let Ok(parsed_attrs) = Attribute::parse_inner.parse2(snippet) {
                                syn_attrs.extend(parsed_attrs);
                                cursor += 3;
                                continue;
                            }
                        }
                    }
                    break;
                }
                if !syn_attrs.is_empty() {
                    let outer = parse_attr_group(&syn_attrs, false);
                    let inner = parse_attr_group(&syn_attrs, true);
                    self.result.cfg_attrs_seen += outer.cfg_attrs_seen + inner.cfg_attrs_seen;
                    self.report_parse_errors(&outer);
                    self.report_parse_errors(&inner);
                    let line = outer.cfg_line.or(inner.cfg_line).unwrap_or_else(|| p.span().start().line);
                    let inner_kind = self.classify_with_active(&inner);
                    if inner_kind == CfgKind::WindowsOnly && !self.file_is_windows_only {
                        self.push_violation(
                            line,
                            "Windows-only inner attribute `#![cfg(...)]` outside .cargo/windows-only",
                        );
                        self.active_clauses.truncate(entry_saved);
                        return;
                    }
                    if inner_kind == CfgKind::Test {
                        self.active_clauses.truncate(entry_saved);
                        return;
                    }
                    self.active_clauses.extend(inner.clauses);

                    let outer_kind = self.classify_with_active(&outer);
                    let item_end = find_attributed_unit_end(tts, cursor, outer_kind != CfgKind::Test);
                    if outer_kind == CfgKind::Test {
                        i = item_end;
                        continue;
                    }

                    let unit_slice = &tts[cursor..item_end];
                    match classify_raw_mod_unit(unit_slice) {
                        RawModShape::ExternalConcrete(mod_name) => {
                            self.record_external_mod(&outer, line, &mod_name);
                            i = item_end;
                            continue;
                        }
                        RawModShape::ExternalMetavar => {
                            self.record_metavar_external_mod(&outer, line);
                            i = item_end;
                            continue;
                        }
                        RawModShape::InlineConcrete(mod_name) => {
                            if outer_kind == CfgKind::WindowsOnly && !self.file_is_windows_only {
                                self.push_violation(
                                    line,
                                    format!("inline Windows-only module `mod {mod_name} {{ ... }}` outside .cargo/windows-only"),
                                );
                                i = item_end;
                                continue;
                            }
                            let outer_saved = self.active_clauses.len();
                            self.active_clauses.extend(outer.clauses.iter().cloned());
                            let dirs = self.reachable_inline_mod_dirs(&outer, Some(&mod_name));
                            for (idx, dir) in dirs.into_iter().enumerate() {
                                self.inline_mod_dirs.push(dir);
                                let before_c = self.result.cfg_attrs_seen;
                                for tt in unit_slice {
                                    if let TokenTree::Group(g) = tt {
                                        self.scan_macro_tokens_for_cfg(g.stream());
                                    }
                                }
                                if idx > 0 {
                                    self.result.cfg_attrs_seen = before_c;
                                }
                                self.inline_mod_dirs.pop();
                            }
                            self.active_clauses.truncate(outer_saved);
                            i = item_end;
                            continue;
                        }
                        RawModShape::InlineMetavar => {
                            if outer_kind == CfgKind::WindowsOnly && !self.file_is_windows_only {
                                self.push_violation(
                                    line,
                                    "inline Windows-only module `mod $... { ... }` outside .cargo/windows-only",
                                );
                                i = item_end;
                                continue;
                            }
                            let outer_saved = self.active_clauses.len();
                            self.active_clauses.extend(outer.clauses.iter().cloned());
                            let dirs = self.reachable_inline_mod_dirs(&outer, None);
                            for (idx, dir) in dirs.into_iter().enumerate() {
                                self.inline_mod_dirs.push(dir);
                                let before_c = self.result.cfg_attrs_seen;
                                for tt in unit_slice {
                                    if let TokenTree::Group(g) = tt {
                                        self.scan_macro_tokens_for_cfg(g.stream());
                                    }
                                }
                                if idx > 0 {
                                    self.result.cfg_attrs_seen = before_c;
                                }
                                self.inline_mod_dirs.pop();
                            }
                            self.active_clauses.truncate(outer_saved);
                            i = item_end;
                            continue;
                        }
                        RawModShape::NotMod => {}
                    }

                    if outer_kind == CfgKind::WindowsOnly && !self.file_is_windows_only {
                        let unit_stream: TokenStream = unit_slice.iter().cloned().collect();
                        let mut finder = MutableLogicFinder::default();
                        finder.scan_macro_body_tokens(unit_stream);
                        if let Some(r) = finder.reason {
                            self.push_violation(
                                line,
                                format!("mutable Windows-only logic ({r}) outside .cargo/windows-only"),
                            );
                        }
                        i = item_end;
                        continue;
                    }

                    let outer_saved = self.active_clauses.len();
                    self.active_clauses.extend(outer.clauses);
                    for tt in unit_slice {
                        if let TokenTree::Group(g) = tt {
                            self.scan_macro_tokens_for_cfg(g.stream());
                        }
                    }
                    self.active_clauses.truncate(outer_saved);
                    i = item_end;
                    continue;
                }
            }
            // Also detect unattributed `mod` / `$vis mod` / `$($vis)? mod` inside macros:
            let maybe_mod_start = matches!(&tts[i], TokenTree::Ident(id) if matches!(ident_unraw_str(id).as_str(), "mod" | "pub"))
                || matches!(&tts[i], TokenTree::Punct(d) if d.as_char() == '$');
            if maybe_mod_start {
                let item_end = find_attributed_unit_end(tts, i, false);
                let unit_slice = &tts[i..item_end];
                let empty_parsed = parse_attr_group(&[], false);
                let line = tts[i].span().start().line;
                match classify_raw_mod_unit(unit_slice) {
                    RawModShape::ExternalConcrete(mod_name) => {
                        self.record_external_mod(&empty_parsed, line, &mod_name);
                        i = item_end;
                        continue;
                    }
                    RawModShape::ExternalMetavar => {
                        self.record_metavar_external_mod(&empty_parsed, line);
                        i = item_end;
                        continue;
                    }
                    RawModShape::InlineConcrete(mod_name) => {
                        if self.classify_with_active(&empty_parsed) == CfgKind::WindowsOnly
                            && !self.file_is_windows_only
                        {
                            self.push_violation(
                                line,
                                format!(
                                    "inline Windows-only module `mod {mod_name} {{ ... }}` outside .cargo/windows-only"
                                ),
                            );
                            i = item_end;
                            continue;
                        }
                        let dirs = self.reachable_inline_mod_dirs(&empty_parsed, Some(&mod_name));
                        for (idx, dir) in dirs.into_iter().enumerate() {
                            self.inline_mod_dirs.push(dir);
                            let before_c = self.result.cfg_attrs_seen;
                            for tt in unit_slice {
                                if let TokenTree::Group(g) = tt {
                                    self.scan_macro_tokens_for_cfg(g.stream());
                                }
                            }
                            if idx > 0 {
                                self.result.cfg_attrs_seen = before_c;
                            }
                            self.inline_mod_dirs.pop();
                        }
                        i = item_end;
                        continue;
                    }
                    RawModShape::InlineMetavar => {
                        if self.classify_with_active(&empty_parsed) == CfgKind::WindowsOnly
                            && !self.file_is_windows_only
                        {
                            self.push_violation(
                                line,
                                "inline Windows-only module `mod $... { ... }` outside .cargo/windows-only",
                            );
                            i = item_end;
                            continue;
                        }
                        let dirs = self.reachable_inline_mod_dirs(&empty_parsed, None);
                        for (idx, dir) in dirs.into_iter().enumerate() {
                            self.inline_mod_dirs.push(dir);
                            let before_c = self.result.cfg_attrs_seen;
                            for tt in unit_slice {
                                if let TokenTree::Group(g) = tt {
                                    self.scan_macro_tokens_for_cfg(g.stream());
                                }
                            }
                            if idx > 0 {
                                self.result.cfg_attrs_seen = before_c;
                            }
                            self.inline_mod_dirs.pop();
                        }
                        i = item_end;
                        continue;
                    }
                    RawModShape::NotMod => {}
                }
            }
            if let TokenTree::Group(g) = &tts[i] {
                self.scan_macro_tokens_for_cfg(g.stream());
            }
            i += 1;
        }
        self.active_clauses.truncate(entry_saved);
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

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_macro_tokens_for_cfg(mac.tokens.clone());
        visit::visit_macro(self, mac);
    }

    fn visit_item(&mut self, item: &'ast Item) {
        let attrs = item_attrs(item);
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        let kind = self.classify_with_active(&parsed);

        match kind {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                match item {
                    Item::Mod(m) if m.content.is_none() => {
                        self.record_external_mod(&parsed, line, &ident_unraw_str(&m.ident));
                    }
                    Item::Mod(m) => {
                        self.push_violation(
                            line,
                            format!(
                                "inline Windows-only module `mod {} {{ ... }}` outside .cargo/windows-only",
                                ident_unraw_str(&m.ident)
                            ),
                        );
                    }
                    Item::Fn(f) => {
                        self.push_violation(
                            line,
                            format!(
                                "Windows-only function `{}` outside .cargo/windows-only",
                                ident_unraw_str(&f.sig.ident)
                            ),
                        );
                    }
                    Item::Impl(_) => {
                        self.push_violation(line, "Windows-only `impl` block outside .cargo/windows-only");
                    }
                    other => {
                        if let Some(reason) = find_mutable_logic_with(|f| f.visit_item(other)) {
                            self.push_violation(line, reason);
                        }
                    }
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }

        if let Item::Mod(m) = item
            && m.content.is_none()
        {
            self.record_external_mod(&parsed, line, &ident_unraw_str(&m.ident));
            return;
        }

        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses.iter().cloned());
        match item {
            Item::Mod(m) => {
                if let Some(inner) = self.check_inner_attrs(&m.attrs, m.span().start().line) {
                    self.active_clauses.extend(inner);
                    let mod_name = ident_unraw_str(&m.ident);
                    let dirs = self.reachable_inline_mod_dirs(&parsed, Some(&mod_name));
                    for (idx, dir) in dirs.into_iter().enumerate() {
                        self.inline_mod_dirs.push(dir);
                        let before_c = self.result.cfg_attrs_seen;
                        visit::visit_item_mod(self, m);
                        if idx > 0 {
                            self.result.cfg_attrs_seen = before_c;
                        }
                        self.inline_mod_dirs.pop();
                    }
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
            Item::ForeignMod(fm) => {
                if let Some(inner) = self.check_inner_attrs(&fm.attrs, fm.span().start().line) {
                    self.active_clauses.extend(inner);
                    visit::visit_item_foreign_mod(self, fm);
                }
            }
            Item::Macro(m) => {
                self.scan_macro_tokens_for_cfg(m.mac.tokens.clone());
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
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                match item {
                    syn::ImplItem::Fn(f) => self.push_violation(
                        line,
                        format!(
                            "Windows-only function `{}` outside .cargo/windows-only",
                            ident_unraw_str(&f.sig.ident)
                        ),
                    ),
                    other => {
                        if let Some(reason) = find_mutable_logic_with(|f| f.visit_impl_item(other)) {
                            self.push_violation(line, reason);
                        }
                    }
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
        let attrs = trait_item_attrs(item);
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                match item {
                    syn::TraitItem::Fn(f) if f.default.is_some() => {
                        self.push_violation(line, "Windows-only trait default method body outside .cargo/windows-only");
                    }
                    other => {
                        if let Some(reason) = find_mutable_logic_with(|f| f.visit_trait_item(other)) {
                            self.push_violation(line, reason);
                        }
                    }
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

    fn visit_foreign_item(&mut self, item: &'ast syn::ForeignItem) {
        let attrs: &[Attribute] = match item {
            syn::ForeignItem::Fn(f) => &f.attrs,
            syn::ForeignItem::Static(s) => &s.attrs,
            syn::ForeignItem::Type(t) => &t.attrs,
            syn::ForeignItem::Macro(m) => &m.attrs,
            _ => &[],
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| item.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_foreign_item(item)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_foreign_item(self, item);
        self.active_clauses.truncate(saved);
    }

    fn visit_generic_param(&mut self, param: &'ast syn::GenericParam) {
        let attrs: &[Attribute] = match param {
            syn::GenericParam::Lifetime(l) => &l.attrs,
            syn::GenericParam::Type(t) => &t.attrs,
            syn::GenericParam::Const(c) => &c.attrs,
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| param.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_generic_param(param)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_generic_param(self, param);
        self.active_clauses.truncate(saved);
    }

    fn visit_fn_arg(&mut self, arg: &'ast syn::FnArg) {
        let attrs: &[Attribute] = match arg {
            syn::FnArg::Receiver(r) => &r.attrs,
            syn::FnArg::Typed(t) => &t.attrs,
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| arg.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_fn_arg(arg)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_fn_arg(self, arg);
        self.active_clauses.truncate(saved);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        let parsed = parse_attr_group(&field.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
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
        let parsed = parse_attr_group(&variant.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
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
                visit::visit_stmt(self, stmt);
                return;
            }
            Stmt::Expr(e, _) => expr_attrs(e),
            Stmt::Macro(m) => &m.attrs,
        };
        let parsed = parse_attr_group(attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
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
        self.report_parse_errors(&parsed);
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
        let parsed = parse_attr_group(&fv.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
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
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| arm.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if arm.guard.is_some() {
                    self.push_violation(
                        line,
                        "mutable Windows-only logic (conditional `if` branch) outside .cargo/windows-only",
                    );
                } else if let Some(reason) = find_mutable_logic_with(|f| {
                    f.visit_pat(&arm.pat);
                    f.visit_expr(&arm.body);
                }) {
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

    fn visit_pat(&mut self, pat: &'ast syn::Pat) {
        let parsed = parse_attr_group(pat_attrs(pat), false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| pat.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_pat(pat)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_pat(self, pat);
        self.active_clauses.truncate(saved);
    }

    fn visit_field_pat(&mut self, fp: &'ast syn::FieldPat) {
        let parsed = parse_attr_group(&fp.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| fp.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_field_pat(fp)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_field_pat(self, fp);
        self.active_clauses.truncate(saved);
    }

    fn visit_bare_fn_arg(&mut self, arg: &'ast syn::BareFnArg) {
        let parsed = parse_attr_group(&arg.attrs, false);
        self.result.cfg_attrs_seen += parsed.cfg_attrs_seen;
        self.report_parse_errors(&parsed);
        let line = parsed.cfg_line.unwrap_or_else(|| arg.span().start().line);
        match self.classify_with_active(&parsed) {
            CfgKind::Test => return,
            CfgKind::WindowsOnly if !self.file_is_windows_only => {
                if let Some(reason) = find_mutable_logic_with(|f| f.visit_bare_fn_arg(arg)) {
                    self.push_violation(line, reason);
                }
                return;
            }
            CfgKind::WindowsOnly | CfgKind::NotCfg | CfgKind::Other => {}
        }
        let saved = self.active_clauses.len();
        self.active_clauses.extend(parsed.clauses);
        visit::visit_bare_fn_arg(self, arg);
        self.active_clauses.truncate(saved);
    }
}

fn pat_attrs(pat: &syn::Pat) -> &[Attribute] {
    match pat {
        syn::Pat::Const(p) => &p.attrs,
        syn::Pat::Ident(p) => &p.attrs,
        syn::Pat::Lit(p) => &p.attrs,
        syn::Pat::Macro(p) => &p.attrs,
        syn::Pat::Or(p) => &p.attrs,
        syn::Pat::Paren(p) => &p.attrs,
        syn::Pat::Path(p) => &p.attrs,
        syn::Pat::Range(p) => &p.attrs,
        syn::Pat::Reference(p) => &p.attrs,
        syn::Pat::Rest(p) => &p.attrs,
        syn::Pat::Slice(p) => &p.attrs,
        syn::Pat::Struct(p) => &p.attrs,
        syn::Pat::Tuple(p) => &p.attrs,
        syn::Pat::TupleStruct(p) => &p.attrs,
        syn::Pat::Type(p) => &p.attrs,
        syn::Pat::Wild(p) => &p.attrs,
        _ => &[],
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

fn trait_item_attrs(item: &syn::TraitItem) -> &[Attribute] {
    match item {
        syn::TraitItem::Const(c) => &c.attrs,
        syn::TraitItem::Fn(f) => &f.attrs,
        syn::TraitItem::Type(t) => &t.attrs,
        syn::TraitItem::Macro(m) => &m.attrs,
        _ => &[],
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
    let mut visitor = HygieneVisitor::new(rel_path, file_is_windows_only);
    visitor.visit_file(&parsed);
    visitor.result
}
