use super::*;

#[test]
fn allows_thin_windows_wiring_extern_blocks_typed_closures_and_test_only_cfg() {
    let src = r#"
#[cfg(windows)]
mod win_impl;
#[cfg(windows)]
use crate::win_impl::helper;
#[cfg(windows)]
extern "C" {
    fn win_ffi_decl(x: i32) -> i32;
}
#[cfg(windows)]
trait WinHook {
    fn on_event(&self);
}

pub struct State {
    #[cfg(windows)]
    pub handle: Arc<dyn Fn() + Send + Sync>,
    #[cfg(windows)]
    count: usize,
}

pub enum Pty {
    #[cfg(windows)]
    Windows { bridge: Vec<u8>, eof: bool },
}

#[cfg(any(unix, windows))]
pub fn compiled_on_both(a: usize, b: usize) -> usize {
    a + b
}

pub fn run(state: &mut State, pty: &Pty) -> Option<usize> {
    #[cfg(windows)]
    let _x: Result<usize, String> = helper(state, move || state.count);

    #[cfg(windows)]
    let _cb = |buf: Vec<u8>| handle(buf);

    #[cfg(windows)]
    let _cb2 = || -> Option<()> { win_fn() };

    #[cfg(windows)]
    let _cb3 = |Foo { x }: Foo| handle(x);

    #[cfg(windows)]
    let _cb4 = |buf: [u8; 4]| handle(buf);

    #[cfg(windows)]
    let _arr = Option::<[u8; 4]>::None;

    #[cfg(windows)]
    let _timeout = 1e-5;

    #[cfg(windows)]
    {
        let mut flag = false;
        *(&mut flag) = true;
        if let Pty::Windows { bridge, .. } = pty
            && let Some(first) = bridge.first()
        {
            let _ = format!("{first}");
        }
    }

    #[cfg(not(unix))]
    {
        let _ = (state, pty);
        None
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    fn test_only_helper(a: usize, b: usize) -> bool {
        if a > b { a + b == 10 } else { false }
    }
}

#[cfg(all(test, windows))]
fn another_test_helper(x: bool) -> bool {
    !x
}
"#;
    let res = scan_source("crates/demo/src/lib.rs", src);
    assert!(res.cfg_attrs_seen >= 10);
    assert!(res.violations.is_empty(), "unexpected violations: {:?}", res.violations);
}

#[test]
fn rejects_windows_functions_methods_impls_inline_mods_trait_defaults_and_inner_cfg() {
    let fn_src = "#[cfg(windows)]\npub(crate) fn win_only() -> bool { true }\n";
    let res = scan_source("crates/demo/src/a.rs", fn_src);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("Windows-only function `win_only`"));

    let method_src =
        "impl Foo {\n    #[cfg(all(not(test), windows))]\n    fn hidden_method(&self) -> bool { true }\n}\n";
    let res = scan_source("crates/demo/src/method.rs", method_src);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("Windows-only function `hidden_method`"));

    let not_unix_fn = "#[cfg(not(unix))]\nasync fn fallback() {}\n";
    let res = scan_source("crates/demo/src/b.rs", not_unix_fn);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("Windows-only function `fallback`"));

    let not_any_unix = "#[cfg(not(any(unix, target_os = \"wasi\")))]\npub fn only_non_unix() {}\n";
    let res = scan_source("crates/demo/src/b2.rs", not_any_unix);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("Windows-only function `only_non_unix`"));

    let target_family_win = "#[cfg(target_family = \"windows\")]\nconst fn win_const() -> u32 { 1 }\n";
    let res = scan_source("crates/demo/src/b3.rs", target_family_win);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("Windows-only function `win_const`"));

    let impl_src = "#[cfg(windows)]\nimpl Foo { fn bar(&self) {} }\n";
    let res = scan_source("crates/demo/src/c.rs", impl_src);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("`impl` block"));

    let trait_default = "#[cfg(windows)]\ntrait WinTrait {\n    fn compute(&self, a: usize) -> usize { a + 1 }\n}\n";
    let res = scan_source("crates/demo/src/trait_default.rs", trait_default);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("default method body"));

    let inline_mod = "#[cfg(target_os = \"windows\")]\nmod inner { fn x() {} }\n";
    let res = scan_source("crates/demo/src/d.rs", inline_mod);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("inline Windows-only module `mod inner"));

    let inner_attr = "#![cfg(windows)]\npub fn f() {}\n";
    let res = scan_source("crates/demo/src/e.rs", inner_attr);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("inner attribute"));
}

#[test]
fn inline_cfg_test_and_macro_rules_do_not_hide_subsequent_windows_items() {
    let inline_test_then_win = r#"
mod tests {
    #![cfg(test)]
    #[cfg(windows)]
    fn ok_in_test(a: usize, b: usize) -> usize { a + b }
}

#[cfg(windows)]
pub fn leaked_after_test_mod(x: usize) -> usize { x + 1 }
"#;
    let res = scan_source("crates/demo/src/inline_test.rs", inline_test_then_win);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("leaked_after_test_mod"));

    let macro_then_win = r#"
#[cfg(windows)]
macro_rules! win_noop {
    () => {};
}

#[cfg(windows)]
pub fn leaked_after_macro(x: usize) -> usize { x + 1 }
"#;
    let res = scan_source("crates/demo/src/macro_then_win.rs", macro_then_win);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("leaked_after_macro"));
}

#[test]
fn rejects_mutable_logic_inside_windows_blocks_bitwise_ops_and_match_guards() {
    let cases = [
        ("fn f(x: bool) {\n    #[cfg(windows)]\n    if x { do_it(); }\n}\n", "conditional `if` branch"),
        (
            "fn f(x: Option<u32>) {\n    #[cfg(not(unix))]\n    match x { Some(_) => {}, None => {} }\n}\n",
            "`match` dispatch",
        ),
        ("fn f(a: u32, b: u32) -> bool {\n    #[cfg(windows)]\n    { a == b }\n}\n", "comparison operator"),
        (
            "fn f(a: u32, b: u32) -> u32 {\n    #[cfg(windows)]\n    let n = a + b;\n    n\n}\n",
            "arithmetic/bitwise operator",
        ),
        ("fn f(a: bool, b: bool) -> bool {\n    #[cfg(windows)]\n    { a || b }\n}\n", "boolean logic operator"),
        ("fn f(a: u32, b: u32) -> u32 {\n    #[cfg(windows)]\n    let flags = a | b;\n    flags\n}\n", "bitwise OR"),
        ("fn f(a: u32, m: u32) -> u32 {\n    #[cfg(windows)]\n    let masked = a & m;\n    masked\n}\n", "bitwise AND"),
        (
            "fn f(flag: bool) -> bool {\n    #[cfg(all(windows, not(feature = \"x\")))]\n    { !flag }\n}\n",
            "boolean negation",
        ),
        ("fn f(a: u32, b: u32) -> bool {\n    #[cfg(windows)]\n    { a < b }\n}\n", "comparison operator `<`"),
        ("fn f(x: i32, y: u32) -> u32 {\n    #[cfg(windows)]\n    let n = x as u32 + y;\n    n\n}\n", "arithmetic"),
        ("fn f(x: i32, m: u32) -> u32 {\n    #[cfg(windows)]\n    let n = x as u32 & m;\n    n\n}\n", "bitwise AND"),
        (
            "fn f(x: i32, limit: usize) {\n    #[cfg(windows)]\n    { let _ = x as usize < limit; }\n}\n",
            "comparison operator `<`",
        ),
        ("fn f(n: usize) -> bool {\n    #[cfg(windows)]\n    { MAX_LEN < n }\n}\n", "comparison operator `<`"),
        ("fn f(n: usize) -> bool {\n    #[cfg(windows)]\n    { MAX_LEN > n }\n}\n", "comparison operator `>`"),
        (
            "fn f(x: i32, a: usize) -> bool {\n    #[cfg(windows)]\n    { x as usize < a >> 1 }\n}\n",
            "comparison operator `<`",
        ),
        (
            "fn f(x: i32, a: usize, b: usize) -> (bool, bool) {\n    #[cfg(windows)]\n    { (x as usize < a, b > 0) }\n}\n",
            "comparison operator `<`",
        ),
        ("fn f() {\n    #[cfg(windows)]\n    foo(|Foo { x }| bar(x + 1), |y| y);\n}\n", "arithmetic/bitwise operator"),
        ("fn f() -> u32 {\n    #[cfg(windows)]\n    { 0xfe-1 }\n}\n", "subtraction operator"),
        ("fn f() -> usize {\n    #[cfg(windows)]\n    { 1usize-1 }\n}\n", "subtraction operator"),
        ("fn f() -> isize {\n    #[cfg(windows)]\n    { 1isize+1 }\n}\n", "arithmetic/bitwise operator"),
        (
            "fn f(x: Option<u32>) {\n    match x {\n        #[cfg(windows)]\n        Some(n) if n > 0 => drop(n),\n        _ => {}\n    }\n}\n",
            "conditional `if` branch",
        ),
    ];

    for (src, expected) in cases {
        let res = scan_source("crates/demo/src/mixed.rs", src);
        assert_eq!(res.violations.len(), 1, "expected 1 violation for:\n{src}");
        assert!(res.violations[0].reason.contains(expected), "expected `{expected}` in `{}`", res.violations[0].reason);
    }
}

#[test]
fn check_fails_on_synthetic_violation_and_passes_when_allowlisted() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::create_dir_all(tmp.path().join("crates/demo/src")).unwrap();

    std::fs::write(tmp.path().join("src/main.rs"), "#[cfg(unix)]\nfn main() {}\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/win.rs"), "#![cfg(windows)]\npub fn f(x: bool) -> bool { !x }\n")
        .unwrap();
    std::fs::write(tmp.path().join(".cargo/windows-only"), "crates/demo/src/win.rs\n").unwrap();

    check(tmp.path()).expect("allowlisted windows-only file must pass");

    std::fs::write(
        tmp.path().join("crates/demo/src/mixed.rs"),
        "#[cfg(windows)]\npub fn hidden_win_logic(x: usize) -> usize { x + 1 }\n",
    )
    .unwrap();
    let err = check(tmp.path()).unwrap_err();
    assert!(err.contains("crates/demo/src/mixed.rs:1"), "got: {err}");
    assert!(err.contains("hidden_win_logic"), "got: {err}");
}

#[test]
fn audit8_m16_external_mod_allowlist_any_test_and_for_else_blocks() {
    // 1. `any(...)` is test-only ONLY when every branch is test-only:
    //    `any(all(test, windows), windows)` compiles in Windows production and must be flagged.
    let mixed_any = "#[cfg(any(all(test, windows), windows))]\npub fn sneaky(x: usize) -> usize { x + 1 }\n";
    let res = scan_source("crates/demo/src/lib.rs", mixed_any);
    assert_eq!(res.violations.len(), 1, "got: {:?}", res.violations);
    assert!(res.violations[0].reason.contains("sneaky"));

    let pure_test_any = "#[cfg(any(test, all(test, windows)))]\nfn ok_test(x: usize) -> usize { x + 1 }\n";
    let res = scan_source("crates/demo/src/lib.rs", pure_test_any);
    assert!(res.violations.is_empty(), "all-test any() must be allowed: {:?}", res.violations);

    // Stacked `#[cfg(not(test))]` + `#[cfg(any(test, windows))]` and `any(windows, target_os = "freebsd")`
    // compile in Windows production without compiling on Linux CI, so both must be flagged.
    let stacked_bypass = "#[cfg(not(test))]\n#[cfg(any(test, windows))]\npub fn sneaky1(x: usize) -> usize { x + 1 }\n";
    let res = scan_source("crates/demo/src/lib.rs", stacked_bypass);
    assert_eq!(res.violations.len(), 1, "stacked bypass must be caught: {:?}", res.violations);
    assert!(res.violations[0].reason.contains("sneaky1"));

    let freebsd_any_bypass =
        "#[cfg(any(windows, target_os = \"freebsd\"))]\npub fn sneaky2(x: usize) -> usize { x + 1 }\n";
    let res = scan_source("crates/demo/src/lib.rs", freebsd_any_bypass);
    assert_eq!(res.violations.len(), 1, "any(windows, freebsd) must be caught: {:?}", res.violations);
    assert!(res.violations[0].reason.contains("sneaky2"));

    let stacked_inner_bypass = "#![cfg(not(test))]\n#![cfg(any(test, windows))]\npub fn inner_sneaky() {}\n";
    let res = scan_source("crates/demo/src/lib.rs", stacked_inner_bypass);
    assert_eq!(res.violations.len(), 1, "stacked inner bypass must be caught: {:?}", res.violations);

    // 2. `for` loops and `else` branches inside Windows-gated blocks must be flagged.
    let for_src = "fn f(items: &[u32]) {\n    #[cfg(windows)]\n    for x in items { drop(x); }\n}\n";
    let res = scan_source("crates/demo/src/lib.rs", for_src);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("`for` loop"));

    let else_src = "fn f(opt: Option<u32>) {\n    #[cfg(windows)]\n    if let Some(x) = opt { drop(x); } else { drop(0u32); }\n}\n";
    let res = scan_source("crates/demo/src/lib.rs", else_src);
    assert_eq!(res.violations.len(), 1);
    assert!(res.violations[0].reason.contains("`else` branch"));

    // 3. External `#[cfg(windows)] mod <name>;` whose target file is NOT in `.cargo/windows-only` must fail `check()`.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
    std::fs::create_dir_all(tmp.path().join("src")).unwrap();
    std::fs::create_dir_all(tmp.path().join("crates/demo/src")).unwrap();

    std::fs::write(tmp.path().join("src/main.rs"), "#[cfg(unix)]\nfn main() {}\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/win.rs"), "#![cfg(windows)]\npub fn ok() {}\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/lib.rs"), "#[cfg(windows)]\nmod unallowlisted_win;\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/unallowlisted_win.rs"), "pub fn secret(x: u32) -> u32 { x + 1 }\n")
        .unwrap();
    std::fs::write(tmp.path().join(".cargo/windows-only"), "crates/demo/src/win.rs\n").unwrap();

    let err = check(tmp.path()).unwrap_err();
    assert!(err.contains("unallowlisted_win"), "must reject external mod not in .cargo/windows-only: {err}");

    // Allowlisting the resolved module file makes `check()` pass.
    std::fs::write(
        tmp.path().join(".cargo/windows-only"),
        "crates/demo/src/win.rs\ncrates/demo/src/unallowlisted_win.rs\n",
    )
    .unwrap();
    check(tmp.path()).expect("allowlisted external Windows mod must pass");

    // 4. PR #143 review #5, #6, #7:
    // - `target_env = "msvc"` and `any(windows, target_arch = "wasm32")` must be flagged.
    let msvc_bypass = "#[cfg(target_env = \"msvc\")]\npub fn msvc_only(x: usize) -> usize { x + 1 }\n";
    assert_eq!(scan_source("crates/demo/src/lib.rs", msvc_bypass).violations.len(), 1);
    let wasm_any_bypass =
        "#[cfg(any(windows, target_arch = \"wasm32\"))]\npub fn win_or_wasm(x: usize) -> usize { x + 1 }\n";
    assert_eq!(scan_source("crates/demo/src/lib.rs", wasm_any_bypass).violations.len(), 1);
    // - `#[cfg(windows)] const` / `static` with mutable initializer logic must be flagged (plain constants allowed).
    let const_fn_ptr =
        "#[cfg(windows)]\npub const WIN_OP: fn(usize) -> usize = |x| if x > 10 { x + 1 } else { x * 2 };\n";
    assert_eq!(scan_source("crates/demo/src/lib.rs", const_fn_ptr).violations.len(), 1);
    let plain_const = "#[cfg(windows)]\npub const WIN_PLAIN: usize = 42;\n";
    assert!(scan_source("crates/demo/src/lib.rs", plain_const).violations.is_empty());

    // - `#[cfg_attr(windows, path = "win_secret.rs")] mod platform;` must require allowlisting `win_secret.rs`.
    std::fs::write(
        tmp.path().join("crates/demo/src/lib.rs"),
        "#[cfg_attr(windows, path = \"win_secret.rs\")]\n#[cfg_attr(unix, path = \"unix_impl.rs\")]\nmod platform;\n",
    )
    .unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/win_secret.rs"), "pub fn s(x: u32) -> u32 { x + 1 }\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/unix_impl.rs"), "pub fn s(x: u32) -> u32 { x }\n").unwrap();
    let err = check(tmp.path()).unwrap_err();
    assert!(err.contains("win_secret.rs"), "cfg_attr windows path must require allowlist: {err}");

    // - Un-allowlisted submodule `mod child;` inside an allowlisted `.cargo/windows-only` file must fail `check()`.
    std::fs::write(tmp.path().join("crates/demo/src/lib.rs"), "#[cfg(windows)]\nmod win;\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/win.rs"), "#![cfg(windows)]\nmod child;\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("crates/demo/src/win")).unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/win/child.rs"), "pub fn c(x: u32) -> u32 { x + 1 }\n").unwrap();
    std::fs::write(tmp.path().join(".cargo/windows-only"), "crates/demo/src/win.rs\n").unwrap();
    let err = check(tmp.path()).unwrap_err();
    assert!(err.contains("win/child.rs"), "submodule of allowlisted file must also be allowlisted: {err}");

    // - Inline `mod sub { #[cfg(windows)] mod nested; }` must resolve to `crates/demo/src/sub/nested.rs`.
    std::fs::write(tmp.path().join("crates/demo/src/win.rs"), "#![cfg(windows)]\npub fn ok() {}\n").unwrap();
    std::fs::create_dir_all(tmp.path().join("crates/demo/src/sub")).unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/sub/nested.rs"), "pub fn n(x: u32) -> u32 { x + 1 }\n").unwrap();
    std::fs::write(tmp.path().join("crates/demo/src/lib.rs"), "mod sub {\n    #[cfg(windows)]\n    mod nested;\n}\n")
        .unwrap();
    std::fs::write(tmp.path().join(".cargo/windows-only"), "crates/demo/src/win.rs\n").unwrap();
    let err = check(tmp.path()).unwrap_err();
    assert!(err.contains("sub/nested.rs"), "inline mod scope must resolve sub/nested.rs: {err}");
    std::fs::write(tmp.path().join(".cargo/windows-only"), "crates/demo/src/win.rs\ncrates/demo/src/sub/nested.rs\n")
        .unwrap();
    check(tmp.path()).expect("allowlisted inline-scoped nested Windows mod must pass");
}
