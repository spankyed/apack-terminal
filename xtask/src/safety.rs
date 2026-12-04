//! `check-safety`: every `unsafe` the broker's source and tests write says, in a comment just above it, why it
//! holds. An `unsafe fn` may say so in its doc comment's `# Safety` section instead.
//!
//! The scan is by line, so it reads a keyword in code and not in a string or a comment, and it does not mistake
//! `allow_unsafe` (an identifier) for one. A justification is a `// SAFETY: <reason>` comment on the site's line
//! or in the comment block directly above its statement, so a comment cannot cover a site past a statement or
//! block between them, nor two blocks. A scan that found no `unsafe` at all fails, rather than passing over nothing.

use std::path::{Path, PathBuf};

/// The trees and files scanned, relative to the repository root.
pub const ROOTS: [&str; 7] = ["src", "crates", "tests", "benches", "xtask", "fuzz/src", "fuzz/fuzz_targets"];

/// Checks every `unsafe` under [`ROOTS`]: a failure names each site without a justification.
pub fn check(root: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    for tree in ROOTS {
        let path = root.join(tree);
        if path.is_file() {
            files.push(path);
        } else {
            collect(&path, &mut files)?;
        }
    }
    files.sort();
    let mut sites = 0;
    let mut missing = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).map_err(|error| format!("{}: {error}", file.display()))?;
        let lines: Vec<&str> = text.lines().collect();
        let stripped = strip_comments_and_literals(&lines);
        for (index, line) in lines.iter().enumerate() {
            if !contains_word(&stripped[index].code, "unsafe") {
                continue;
            }
            sites += 1;
            if !justified(&stripped, index) {
                let shown = file.strip_prefix(root).unwrap_or(file).display();
                missing.push(format!("{shown}:{}: {}", index + 1, line.trim()));
            }
        }
    }
    if sites == 0 {
        return Err(format!("check-safety found no `unsafe` under {}: nothing was read", ROOTS.join(", ")));
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} unsafe site(s) without a SAFETY comment above them (of {sites}):\n  {}",
        missing.len(),
        missing.join("\n  ")
    ))
}

/// Every `.rs` file under `dir`, recursively. A missing tree is an error: the check does not pass over it.
fn collect(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|error| format!("{}: {error}", dir.display()))?.path();
        if path.is_dir() {
            collect(&path, out)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

/// Whether a line has `unsafe` as code: not inside a string or char literal, not in a comment, and as a whole word.
pub fn is_unsafe_site(line: &str) -> bool {
    let stripped = strip_comments_and_literals(&[line]);
    contains_word(&stripped[0].code, "unsafe")
}

struct StrippedLine<'a> {
    code: String,
    /// Real `//` comment on this line (starting in `State::Code`, never inside a string or `/* ... */`).
    trailing_comment: Option<&'a str>,
    /// `true` iff the line began in `State::Code` and held only whitespace + a real `//` comment.
    is_comment_only: bool,
    /// `true` iff the line began in `State::Code` (not continuing a multiline string or block comment).
    starts_in_code: bool,
    /// Nesting depth of open multi-line `#[...]` / `#![...]` attributes at the start of this line.
    start_attr_depth: usize,
}

/// Code portions of each line with string/raw-string/char literals and `//` or `/* ... */` comments stripped,
/// preserving a space separator for omitted tokens and capturing any real top-level `//` comment.
fn strip_comments_and_literals<'a>(lines: &[&'a str]) -> Vec<StrippedLine<'a>> {
    #[derive(Clone, Copy)]
    enum State {
        Code,
        String,
        RawString(usize),
        BlockComment(usize),
    }

    let mut state = State::Code;
    let mut attr_bracket_depth = 0usize;
    let mut result = Vec::with_capacity(lines.len());
    for line in lines {
        let starts_in_code = matches!(state, State::Code);
        let start_attr_depth = if starts_in_code { attr_bracket_depth } else { 0 };
        let bytes = line.as_bytes();
        let mut out = String::new();
        let mut trailing_comment = None;
        let mut i = 0;
        while i < bytes.len() {
            match state {
                State::Code => {
                    if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        trailing_comment = Some(&line[i..]);
                        break;
                    }
                    if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                        out.push(' ');
                        state = State::BlockComment(1);
                        i += 2;
                        continue;
                    }
                    // Raw string: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
                    // Reject when preceded by an identifier char, non-ASCII UTF-8 ident byte,
                    // lifetime quote `'`, or raw-ident prefix `r#` so `'r"\""` / `r#r"\""` cannot
                    // fake a raw string and swallow a subsequent `unsafe`.
                    let preceded_by_ident_like = i > 0
                        && (bytes[i - 1].is_ascii_alphanumeric()
                            || bytes[i - 1] == b'_'
                            || bytes[i - 1] == b'\''
                            || bytes[i - 1] >= 0x80
                            || (i >= 2 && bytes[i - 2] == b'r' && bytes[i - 1] == b'#'));
                    if (bytes[i] == b'r' || ((bytes[i] == b'b' || bytes[i] == b'c') && bytes.get(i + 1) == Some(&b'r')))
                        && !preceded_by_ident_like
                    {
                        let r_pos = if bytes[i] == b'r' { i } else { i + 1 };
                        let mut hashes = 0;
                        let mut j = r_pos + 1;
                        while j < bytes.len() && bytes[j] == b'#' {
                            hashes += 1;
                            j += 1;
                        }
                        if j < bytes.len() && bytes[j] == b'"' {
                            out.push(' ');
                            state = State::RawString(hashes);
                            i = j + 1;
                            continue;
                        }
                    }
                    if bytes[i] == b'"' {
                        out.push(' ');
                        state = State::String;
                        i += 1;
                        continue;
                    }
                    // Char or byte-char literal (`'x'`, `'"'`, `'\''`, `b'"'`, `'\x1b'`, `'\u{...}'`), not a lifetime (`'a`)
                    if bytes[i] == b'\''
                        && let Some(end) = char_literal_end(bytes, i)
                    {
                        out.push(' ');
                        i = end;
                        continue;
                    }
                    if attr_bracket_depth == 0 && bytes[i] == b'#' {
                        if bytes.get(i + 1) == Some(&b'[') {
                            attr_bracket_depth = 1;
                            out.push_str("#[");
                            i += 2;
                            continue;
                        }
                        if bytes.get(i + 1) == Some(&b'!') && bytes.get(i + 2) == Some(&b'[') {
                            attr_bracket_depth = 1;
                            out.push_str("#![");
                            i += 3;
                            continue;
                        }
                    } else if attr_bracket_depth > 0 {
                        if bytes[i] == b'[' {
                            attr_bracket_depth += 1;
                        } else if bytes[i] == b']' {
                            attr_bracket_depth -= 1;
                        }
                    }
                    let ch = line[i..].chars().next().unwrap();
                    out.push(ch);
                    i += ch.len_utf8();
                }
                State::String => {
                    if bytes[i] == b'\\' {
                        i += 2;
                    } else if bytes[i] == b'"' {
                        state = State::Code;
                        i += 1;
                    } else {
                        i += 1;
                    }
                }
                State::RawString(hashes) => {
                    if bytes[i] == b'"'
                        && i + 1 + hashes <= bytes.len()
                        && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        state = State::Code;
                        i += 1 + hashes;
                    } else {
                        i += 1;
                    }
                }
                State::BlockComment(depth) => {
                    if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                        state = State::BlockComment(depth + 1);
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        state = if depth == 1 { State::Code } else { State::BlockComment(depth - 1) };
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let is_comment_only = starts_in_code && trailing_comment.is_some() && out.trim().is_empty();
        result.push(StrippedLine { code: out, trailing_comment, is_comment_only, starts_in_code, start_attr_depth });
    }
    result
}

/// If `bytes[start]` (`'`) begins a character literal, returns the byte index just after the closing `'`.
fn char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'\\' {
        i += 1;
        if i >= bytes.len() {
            return None;
        }
        i += 1;
        while i < bytes.len() && bytes[i] != b'\'' {
            if bytes[i] == b' ' || bytes[i] == b';' {
                return None;
            }
            i += 1;
        }
        (i < bytes.len() && bytes[i] == b'\'').then_some(i + 1)
    } else {
        let s = std::str::from_utf8(&bytes[i..]).ok()?;
        let ch = s.chars().next()?;
        let next = i + ch.len_utf8();
        (bytes.get(next) == Some(&b'\'')).then_some(next + 1)
    }
}

fn count_word(text: &str, word: &str) -> usize {
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    text.match_indices(word)
        .filter(|&(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + word.len()..].chars().next();
            !before.is_some_and(is_word) && !after.is_some_and(is_word)
        })
        .count()
}

fn contains_word(text: &str, word: &str) -> bool {
    count_word(text, word) > 0
}

/// Whether `code` declares an `unsafe fn` (including `unsafe extern "C" fn`) AND contains no
/// additional `unsafe` block/item on the same line, so `# Safety` docs alone may justify it.
/// Leading `#[...]` / `#![...]` attributes are stripped first so Rust 2024 `#[unsafe(no_mangle)] pub fn`
/// is NOT misclassified as an `unsafe fn`.
fn is_only_unsafe_fn_decl(code: &str) -> bool {
    let Some(code) = strip_leading_attrs(code) else {
        return false;
    };
    if count_word(code, "unsafe") != 1 {
        return false;
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices("unsafe").any(|(at, _)| {
        // Reject `unsafe` appearing inside or after an unstripped attribute fragment (e.g.
        // `)] #[unsafe(no_mangle)] pub fn exported()` following a multi-line attribute).
        if code[..at].contains(['#', '[']) {
            return false;
        }
        let before_ok = !code[..at].chars().next_back().is_some_and(is_word);
        let after_pos = at + "unsafe".len();
        let after_ok = !code[after_pos..].chars().next().is_some_and(is_word);
        if !(before_ok && after_ok) {
            return false;
        }
        let header = code[after_pos..].split(['{', ';', '=']).next().unwrap_or("");
        header.match_indices("fn").any(|(fn_at, _)| {
            let between = header[..fn_at].trim();
            // Only whitespace and optional `extern` (ABI strings are already space-stripped) may
            // sit between `unsafe` and `fn`, blocking `unsafe impl r#fn for ...` and similar.
            if !between.is_empty() && between != "extern" {
                return false;
            }
            let fb = !header[..fn_at].chars().next_back().is_some_and(is_word);
            let after_fn = &header[fn_at + 2..];
            let fa = !after_fn.chars().next().is_some_and(is_word);
            let named = after_fn.trim_start().chars().next().is_some_and(|c| c.is_alphabetic() || c == '_');
            fb && fa && named
        })
    })
}

/// Returns `true` when `<` at `lt_idx` can legitimately open a Rust generic argument list:
/// immediately after turbofish `::` (`transmute::<u32, f32>`) or immediately after a CamelCase
/// type identifier (`Result<u32, Error>`, `My_Type_<u32, Error>`). Rejects lowercase variables
/// (`a<b`), digits (`1<b`), `SCREAMING_CASE` constants (`MAX<b`), and whitespace (`a < b`).
fn precedes_generic_angle(bytes: &[u8], lt_idx: usize) -> bool {
    if lt_idx >= 2 && bytes[lt_idx - 2] == b':' && bytes[lt_idx - 1] == b':' {
        return true;
    }
    let mut start = lt_idx;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    let ident = &bytes[start..lt_idx];
    ident.first().is_some_and(u8::is_ascii_uppercase) && ident.iter().any(u8::is_ascii_lowercase)
}

/// Returns `true` if `s` contains a `,` outside `(...)`, `[...]`, open `#[...]` attributes, and
/// closed `<...>` generic lists (top-level separator such as between `match` arms or struct fields,
/// unlike `let (a, b) = unsafe { ... }`, `f(a, unsafe { ... })`, or
/// `let x: Result<u32, Error> = unsafe { ... }`). Unclosed `<` comparisons (such as
/// `_ if a < b => 1, _ => unsafe { ... }`) never suppress subsequent top-level commas.
fn has_top_level_comma(s: &str, mut attr_depth: usize) -> bool {
    let bytes = s.as_bytes();
    let mut paren_depth = 0usize;
    let mut open_angles: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if attr_depth > 0 {
            match bytes[i] {
                b'[' => attr_depth += 1,
                b']' => attr_depth -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'#' if bytes.get(i + 1) == Some(&b'[') => {
                attr_depth = 1;
                i += 2;
                continue;
            }
            b'#' if bytes.get(i + 1) == Some(&b'!') && bytes.get(i + 2) == Some(&b'[') => {
                attr_depth = 1;
                i += 3;
                continue;
            }
            b'(' | b'[' => paren_depth += 1,
            b')' | b']' => paren_depth = paren_depth.saturating_sub(1),
            b'=' if bytes.get(i + 1) == Some(&b'>') => {
                if paren_depth == 0 {
                    if open_angles.iter().any(|&saw_comma| saw_comma) {
                        return true;
                    }
                    open_angles.clear();
                }
                i += 2;
                continue;
            }
            b'-' if bytes.get(i + 1) == Some(&b'>') => {
                i += 2;
                continue;
            }
            b'<' if matches!(bytes.get(i + 1), Some(b'=' | b'<')) => {
                i += 2;
                continue;
            }
            b'>' if bytes.get(i + 1) == Some(&b'=') => {
                i += 2;
                continue;
            }
            // Right-shift `>>` when fewer than two generic angle brackets are open cannot close a
            // generic argument list (`Audit-10 #13`).
            b'>' if bytes.get(i + 1) == Some(&b'>') && open_angles.len() < 2 => {
                i += 2;
                continue;
            }
            b'<' if paren_depth == 0 && precedes_generic_angle(bytes, i) => {
                open_angles.push(false);
            }
            b'>' if paren_depth == 0
                && !bytes.get(i + 1).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                && !bytes.get(i.wrapping_sub(1)).is_some_and(u8::is_ascii_whitespace) =>
            {
                let _ = open_angles.pop();
            }
            b',' if paren_depth == 0 => {
                if let Some(last) = open_angles.last_mut() {
                    *last = true;
                } else {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    open_angles.into_iter().any(|saw_comma| saw_comma)
}

/// A `// SAFETY: <reason>` comment: the marker first, and something after it.
fn is_safety_comment(comment: &str) -> bool {
    comment
        .trim_start()
        .strip_prefix("//")
        .map(|rest| rest.trim_start_matches('/').trim_start())
        .and_then(|rest| rest.strip_prefix("SAFETY:"))
        .is_some_and(|reason| !reason.trim().is_empty())
}

/// A markdown `# Safety` (or `## Safety`) doc heading.
fn is_safety_heading(doc_text: &str) -> bool {
    let stripped = doc_text.trim_start_matches('#');
    stripped.len() < doc_text.len()
        && stripped
            .trim_start()
            .strip_prefix("Safety")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// Peels zero or more leading balanced `#[...]` / `#![...]` attributes from a stripped code line.
/// Returns `None` if an attribute opens on the line and continues onto a later line without closing
/// (in which case callers treat it as an attribute line unless code/unsafe appears on it).
fn strip_leading_attrs(mut s: &str) -> Option<&str> {
    loop {
        s = s.trim_start();
        let rest = if let Some(after) = s.strip_prefix("#![") {
            after
        } else if let Some(after) = s.strip_prefix("#[") {
            after
        } else {
            return Some(s);
        };
        let mut depth = 1usize;
        let mut closed_at = None;
        for (idx, ch) in rest.char_indices() {
            match ch {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        closed_at = Some(idx + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = closed_at?;
        s = &rest[end..];
    }
}

/// Whether the site at `index` has a justification: a trailing `// SAFETY: <reason>` on its own line, or one in
/// the comment block directly above it (attributes such as `#[allow(unsafe_code)]` may sit between). An
/// `unsafe fn` declaration (with no inner `unsafe` on the same line) may instead have a non-empty `# Safety`
/// section in that block's doc comment. A comment inside a multiline string or block comment, one that only
/// mentions `SAFETY:`, one with nothing after the marker, and one separated from the site by code or an earlier
/// `unsafe` do not count.
fn any_word_pos(text: &str, word: &str, mut pred: impl FnMut(usize) -> bool) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word) && pred(at)
    })
}

fn justified(stripped: &[StrippedLine<'_>], index: usize) -> bool {
    // Reject lines that opened inside a multiline string/block comment, carry multiple `unsafe`
    // sites on one line (e.g. `unsafe { f(unsafe { b() }) }` or `unsafe { a() }; unsafe { b() }`),
    // or have a statement/block boundary (`;` or `}`) before an `unsafe` on line `index` — EVEN
    // when a trailing `// SAFETY:` comment is present (`M8`).
    if !stripped[index].starts_in_code {
        return false;
    }
    if count_word(&stripped[index].code, "unsafe") > 1 {
        return false;
    }
    if any_word_pos(&stripped[index].code, "unsafe", |pos| {
        let before = &stripped[index].code[..pos];
        before.contains([';', '{', '}']) || has_top_level_comma(before, stripped[index].start_attr_depth)
    }) {
        return false;
    }
    if stripped[index].trailing_comment.is_some_and(is_safety_comment) {
        return true;
    }
    let fn_decl = is_only_unsafe_fn_decl(&stripped[index].code);
    let mut saw_doc_body = false;
    for at in (0..index).rev() {
        let entry = &stripped[at];
        if !entry.starts_in_code {
            return false;
        }
        if entry.is_comment_only {
            let comment = entry.trailing_comment.expect("comment-only line carries trailing_comment");
            if is_safety_comment(comment) {
                return true;
            }
            if fn_decl && let Some(doc) = comment.strip_prefix("///").filter(|rest| !rest.starts_with('/')) {
                let doc_text = doc.trim();
                if is_safety_heading(doc_text) {
                    if saw_doc_body {
                        return true;
                    }
                    saw_doc_body = false;
                } else if doc_text.starts_with('#') {
                    saw_doc_body = false;
                } else if !doc_text.is_empty() {
                    saw_doc_body = true;
                }
            }
            continue;
        }
        // Blank lines (and `/* ... */`-only lines, which are not `is_comment_only`) break the
        // adjacency between a `// SAFETY:` / `/// # Safety` comment and the `unsafe` site.
        if entry.code.trim().is_empty() {
            return false;
        }
        // Stop immediately at ANY earlier line mentioning `unsafe` (including Rust 2024
        // `#[unsafe(no_mangle)]`) BEFORE stripping attributes so a later `unsafe` cannot steal
        // the `// SAFETY:` comment justifying an `#[unsafe(...)]` attribute above it.
        if contains_word(&entry.code, "unsafe") {
            return false;
        }
        let remainder = match strip_leading_attrs(&entry.code) {
            Some("") => continue,
            Some(rest) => rest,
            None => {
                // Multi-line attribute opening (`#[cfg(\n`): skip only if no statement/block delimiter appears.
                let trimmed = entry.code.trim_end();
                if !trimmed.contains([';', '{', '}']) {
                    continue;
                }
                return false;
            }
        };
        // A line of the same statement (`let rc =` above a wrapped `unsafe { ... }`) or a
        // continuation line inside an open multi-line `#[...]` attribute is passed over; any
        // statement/block delimiter (`;`, `{`, `}`) or top-level `,` outside attributes separates it.
        let code = remainder.trim_end();
        if code.contains([';', '{', '}']) || has_top_level_comma(code, entry.start_attr_depth) {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_justified(lines: &[&str], index: usize) -> bool {
        let stripped = strip_comments_and_literals(lines);
        justified(&stripped, index)
    }

    #[test]
    fn finds_unsafe_as_code_and_not_in_text_or_identifiers() {
        assert!(is_unsafe_site("    let x = unsafe { f() };"));
        assert!(is_unsafe_site("unsafe impl Send for T {}"));
        assert!(is_unsafe_site("pub unsafe extern \"C\" fn f() {}"));
        assert!(!is_unsafe_site("    let allow_unsafe = true;"));
        assert!(!is_unsafe_site("    // this is not unsafe"));
        assert!(!is_unsafe_site("    named(&[\"pasted\", \"unsafe\"])"));
        // Char literal `'"'` and raw strings must not hide an `unsafe` later on the line
        assert!(is_unsafe_site("    let q = '\"'; unsafe { f() };"));
        assert!(is_unsafe_site("    let s = r#\"\\\"#; unsafe { f() };"));
        assert!(is_unsafe_site("    foo/*comment*/unsafe { f() }"));
        assert!(!is_unsafe_site("    /* unsafe { f() } */ let x = 1;"));
    }

    #[test]
    fn a_comment_above_justifies_a_site_and_nothing_further_away() {
        let justified_site = ["// SAFETY: the handle is live", "let x = unsafe { f() };"];
        assert!(is_justified(&justified_site, 1));

        let trailing = ["let x = unsafe { f() }; // SAFETY: inline justification"];
        assert!(is_justified(&trailing, 0));

        let bare = ["let y = 1;", "let x = unsafe { f() };"];
        assert!(!is_justified(&bare, 1));

        // SAFETY: (including `// SAFETY:`) inside a string literal does not justify the line
        let string_safety = ["let _ = \"SAFETY: fake\"; unsafe { f() };"];
        assert!(!is_justified(&string_safety, 0));
        let string_slash_safety = ["let _ = \"// SAFETY: fake\"; unsafe { f() };"];
        assert!(!is_justified(&string_slash_safety, 0));

        // The comment above the first site does not justify the second
        let shared = ["// SAFETY: the first", "let a = unsafe { f() };", "let b = unsafe { g() };"];
        assert!(is_justified(&shared, 1));
        assert!(!is_justified(&shared, 2));

        // Only a `// SAFETY: <reason>` directly above counts: not one past code, not an empty one, and not
        // a comment that merely mentions the marker
        let past_code = ["// SAFETY: far away", "let y = 1;", "let x = unsafe { f() };"];
        assert!(!is_justified(&past_code, 2));
        let empty = ["// SAFETY:", "let x = unsafe { f() };"];
        assert!(!is_justified(&empty, 1));
        let empty_trailing = ["let x = unsafe { f() }; // SAFETY:   "];
        assert!(!is_justified(&empty_trailing, 0));
        let mention = ["// see the SAFETY: note below", "let x = unsafe { f() };"];
        assert!(!is_justified(&mention, 1));
        let block = [
            "// SAFETY: the handle is live,",
            "// and nothing else holds it.",
            "#[allow(unsafe_code)]",
            "let x = unsafe { f() };",
        ];
        assert!(is_justified(&block, 3));
        // A statement wrapped by rustfmt is one statement; a loop header between is not
        let wrapped = ["// SAFETY: the handle is live", "let rc =", "    unsafe { f() };"];
        assert!(is_justified(&wrapped, 2));
        let past_loop = ["// SAFETY: the handle is live", "for _ in 0..n {", "    let r = unsafe { f() };"];
        assert!(!is_justified(&past_loop, 2));

        // `# Safety` with non-empty body justifies an `unsafe fn` declaration, not an `unsafe {}` block
        // inside a safe fn, not an empty `# Safety` heading, and not an inner `unsafe {}` on the same line.
        let doc = ["/// # Safety", "/// The caller holds the lock.", "pub unsafe fn f() {}"];
        assert!(is_justified(&doc, 2));
        let doc_blank_line = ["/// # Safety", "///", "/// Pointer must be valid.", "pub unsafe fn f() {}"];
        assert!(is_justified(&doc_blank_line, 3));
        let doc_extern = ["/// # Safety", "/// FFI pointer must be non-null.", "pub unsafe extern \"C\" fn f() {}"];
        assert!(is_justified(&doc_extern, 2));
        let empty_doc = ["/// # Safety", "pub unsafe fn f() {}"];
        assert!(!is_justified(&empty_doc, 1));
        let empty_before_other_heading =
            ["/// # Safety", "/// # Panics", "/// Panics on overflow.", "pub unsafe fn f() {}"];
        assert!(!is_justified(&empty_before_other_heading, 3));
        let inner_unsafe_on_unsafe_fn =
            ["/// # Safety", "/// Caller guarantees invariants.", "pub unsafe fn f() { unsafe { g() } }"];
        assert!(!is_justified(&inner_unsafe_on_unsafe_fn, 2));
        let doc_block = ["/// # Safety", "/// Valid.", "fn f() {", "    unsafe { g() }", "}"];
        assert!(!is_justified(&doc_block, 3));
        let single_line_safe_fn = ["/// # Safety", "/// Valid.", "fn f() { unsafe { g() } }"];
        assert!(!is_justified(&single_line_safe_fn, 2));
        let fn_ptr = ["/// # Safety", "/// Valid.", "let f: fn() = unsafe { g() };"];
        assert!(!is_justified(&fn_ptr, 2));
        let unsafe_fn_ptr = ["/// # Safety", "/// Valid.", "let f: unsafe fn() = h;"];
        assert!(!is_justified(&unsafe_fn_ptr, 2));

        // Audit-8 M15 bypasses:
        // 1. `// SAFETY:` inside a multiline raw string literal must NOT justify following `unsafe`.
        let multiline_raw_string =
            ["let _ = r#\"", "// SAFETY: fake inside raw string", "\"#;", "let x = unsafe { f() };"];
        assert!(!is_justified(&multiline_raw_string, 3));
        let multiline_raw_string_no_semi =
            ["let _ = (r#\"", "// SAFETY: fake inside raw string", "\"#,", "unsafe { f() });"];
        assert!(!is_justified(&multiline_raw_string_no_semi, 3));
        // 2. `// SAFETY:` inside a multiline block comment must NOT justify following `unsafe`.
        let multiline_block_comment = ["/*", "// SAFETY: fake inside block comment", "*/", "let x = unsafe { f() };"];
        assert!(!is_justified(&multiline_block_comment, 3));
        // 3. A multi-line expression with two `unsafe` blocks stops the backward walk at the first `unsafe`.
        let chained_unsafe = ["// SAFETY: covers first only", "let x = unsafe { a() }", "    + unsafe { b() };"];
        assert!(is_justified(&chained_unsafe, 1));
        assert!(!is_justified(&chained_unsafe, 2));
        // 4. Attribute-prefixed lines with trailing code must NOT skip `unsafe` or terminator checks.
        let attr_prefixed_unsafe =
            ["// SAFETY: covers first only", "#[allow(unused)] let a = unsafe { f() };", "let b = unsafe { g() };"];
        assert!(is_justified(&attr_prefixed_unsafe, 1));
        assert!(!is_justified(&attr_prefixed_unsafe, 2));
        let attr_prefixed_safe_fn =
            ["// SAFETY: unrelated comment", "#[inline] fn safe_fn() {", "    let x = unsafe { boom() };", "}"];
        assert!(!is_justified(&attr_prefixed_safe_fn, 2));
        // 5. `////` is a regular comment (not a `///` doc comment) and must not satisfy `# Safety`.
        let four_slash_doc = ["/// # Safety", "//// not a doc comment", "pub unsafe fn f() {}"];
        assert!(!is_justified(&four_slash_doc, 2));
        // 6. Blank lines and `/* ... */`-only lines break adjacency for `// SAFETY:` and `/// # Safety`.
        let blank_line_gap = ["// SAFETY: separated by blank line", "", "let x = unsafe { boom() };"];
        assert!(!is_justified(&blank_line_gap, 2));
        let block_comment_gap =
            ["// SAFETY: separated by block comment", "/* unrelated */", "let x = unsafe { boom() };"];
        assert!(!is_justified(&block_comment_gap, 2));
        let doc_blank_gap = ["/// # Safety", "/// Valid.", "", "pub unsafe fn f() {}"];
        assert!(!is_justified(&doc_blank_gap, 3));
        // 7. PR #143 review #8: comma-separated arm, `;` / multiline string end before `unsafe` on
        //    line `index`, and Rust 2024 `#[unsafe(no_mangle)] pub fn` must all be rejected.
        let comma_arm = [
            "match cond {",
            "    // SAFETY: unrelated",
            "    true => safe_call(),",
            "    false => unsafe { boom() },",
            "}",
        ];
        assert!(!is_justified(&comma_arm, 3));
        let multiline_semi_same_line = ["// SAFETY: unrelated", "let _ = \"a", "b\"; unsafe { boom() }"];
        assert!(!is_justified(&multiline_semi_same_line, 2));
        let same_line_semi = ["// SAFETY: covers first only", "safe_stmt(); unsafe { boom() }"];
        assert!(!is_justified(&same_line_semi, 1));
        // Audit-9 M8: second `unsafe` after `;` or `}` on the same line must NOT inherit comment above line.
        let double_unsafe_same_line = ["// SAFETY: covers first only", "unsafe { a() }; unsafe { b() }"];
        assert!(!is_justified(&double_unsafe_same_line, 1));
        let brace_separated_unsafes = ["// SAFETY: covers first only", "if cond { unsafe { a() } } unsafe { b() }"];
        assert!(!is_justified(&brace_separated_unsafes, 1));
        let block_then_unsafe = ["// SAFETY: covers block only", "{ safe() } unsafe { boom() }"];
        assert!(!is_justified(&block_then_unsafe, 1));
        let rust2024_unsafe_attr = ["/// # Safety", "/// Valid.", "#[unsafe(no_mangle)] pub fn exported() {}"];
        assert!(!is_justified(&rust2024_unsafe_attr, 2));
        let attr_above_unsafe_fn = ["/// # Safety", "/// Valid.", "#[inline] pub unsafe fn ok_fn() {}"];
        assert!(is_justified(&attr_above_unsafe_fn, 2));
        // Review #11: four additional bypasses must all be rejected:
        // (4a) trailing `// SAFETY:` on a line with multiple `unsafe` or preceding `;`/`}` or non-code start
        let trailing_double = ["unsafe { a() }; unsafe { b() } // SAFETY: covers b only"];
        assert!(!is_justified(&trailing_double, 0));
        let trailing_multiline_str = ["let _ = \"a", "b\"; unsafe { boom() } // SAFETY: hidden"];
        assert!(!is_justified(&trailing_multiline_str, 1));
        // (4b) nested/multiple `unsafe` on the same line without `;`/`}` between them
        let nested_unsafe = ["// SAFETY: outer only", "let x = unsafe { f(unsafe { boom() }) };"];
        assert!(!is_justified(&nested_unsafe, 1));
        let unsafe_fn_and_block = ["// SAFETY: fn only", "pub unsafe fn f() { unsafe { boom() } }"];
        assert!(!is_justified(&unsafe_fn_and_block, 1));
        // (4c) single-line `#[unsafe(no_mangle)]` must NOT be skipped over to inherit `// SAFETY:` above it
        let unsafe_attr_steal = ["// SAFETY: unique symbol", "#[unsafe(no_mangle)]", "pub unsafe fn boom() {}"];
        assert!(!is_justified(&unsafe_attr_steal, 2));
        // (4d) mid-line `;` or `{` on an intervening line must break adjacency
        let midline_semi = ["// SAFETY: init only", "init(); let _ =", "    unsafe { boom() };"];
        assert!(!is_justified(&midline_semi, 2));
        let midline_brace = ["// SAFETY: unrelated", "if cond { let _ =", "    unsafe { boom() };", "}"];
        assert!(!is_justified(&midline_brace, 2));
        // Round-2 #9 & #10: multi-line attr + `#[unsafe(no_mangle)] pub fn`, `unsafe impl r#fn`,
        // same-line `{` before `unsafe`, and same-line / mid-line top-level `,` must be rejected;
        // parenthesized tuple/arg commas and `unsafe extern "C" fn` remain accepted.
        let multiline_attr_unsafe_no_mangle =
            ["/// # Safety", "/// Valid.", "#[cfg(", "    all()", ")] #[unsafe(no_mangle)] pub fn exported() {}"];
        assert!(!is_justified(&multiline_attr_unsafe_no_mangle, 4));
        let unsafe_impl_raw_fn = ["/// # Safety", "/// Valid.", "unsafe impl r#fn for MyType {}"];
        assert!(!is_justified(&unsafe_impl_raw_fn, 2));
        let extern_unsafe_fn = ["/// # Safety", "/// Valid.", "pub unsafe extern \"C\" fn exported() {}"];
        assert!(is_justified(&extern_unsafe_fn, 2));
        let same_line_open_brace = ["// SAFETY: unrelated", "fn safe_fn() { unsafe { boom() } }"];
        assert!(!is_justified(&same_line_open_brace, 1));
        let same_line_comma_arm = [
            "match cond {",
            "    // SAFETY: covers true arm only",
            "    true => safe(), false => unsafe { boom() },",
            "}",
        ];
        assert!(!is_justified(&same_line_comma_arm, 2));
        let midline_comma_arm = [
            "match cond {",
            "    // SAFETY: covers true arm only",
            "    true => safe(), false =>",
            "        unsafe { boom() },",
            "}",
        ];
        assert!(!is_justified(&midline_comma_arm, 3));
        let paren_tuple_comma = ["// SAFETY: valid", "let (a, b) = unsafe { pair() };"];
        assert!(is_justified(&paren_tuple_comma, 1));
        let paren_arg_comma = ["// SAFETY: valid", "wrap(1, [2, 3],", "    unsafe { call() })"];
        assert!(is_justified(&paren_arg_comma, 2));
        // 9. Round-3 #7: lifetime `'r`/`'br`/`'cr`, raw-ident `r#r`, and non-ASCII ident suffixes
        //    adjacent to a regular string literal must NOT fake a raw string and hide `unsafe`.
        for lifetime_smuggle in [
            r#"m!('r"\"", unsafe { boom() }, "a\"");"#,
            r#"m!('br"\"", unsafe { boom() }, "a\"");"#,
            r#"m!('cr"\"", unsafe { boom() }, "a\"");"#,
            r#"m!(r#r"\"", unsafe { boom() }, "a\"");"#,
            "m!(\u{00e9}r\"\\\"\", unsafe { boom() }, \"a\\\"\");",
        ] {
            let stripped = strip_comments_and_literals(&[lifetime_smuggle]);
            assert!(is_unsafe_site(&stripped[0].code), "prefix must not hide unsafe: {lifetime_smuggle}");
            assert!(!justified(&stripped, 0));
        }
        // 10. Round-3 #15: generic type commas (`Result<u32, Error>`, `transmute::<u32, f32>`) and
        //     multi-line `#[cfg_attr(..., unsafe(...))]` must not false-positive, while unclosed `<`
        //     comparisons and commas AFTER a multi-line attribute closes `]` MUST still reject!
        let generic_type = ["// SAFETY: ptr is valid.", "let x: Result<u32, Error> = unsafe { read(ptr) };"];
        assert!(is_justified(&generic_type, 1));
        let nested_generic_then_comma = [
            "match c {",
            "    // SAFETY: arm 1 only",
            "    true => f::<Vec<Result<u32, Error>>>(), false => unsafe { boom() },",
            "}",
        ];
        assert!(!is_justified(&nested_generic_then_comma, 2));
        let unclosed_lt_same_line =
            ["match x {", "    // SAFETY: arm 1 only", "    true if a < b => 1, false => unsafe { boom() },", "}"];
        assert!(!is_justified(&unclosed_lt_same_line, 2));
        let unclosed_lt_two_lines =
            ["match x {", "    // SAFETY: arm 1 only", "    _ if a < b => 1,", "    _ => unsafe { boom() },", "}"];
        assert!(!is_justified(&unclosed_lt_two_lines, 3));
        let post_attr_close_comma_arm = [
            "match x {",
            "    // SAFETY: arm 1 only",
            "    #[cfg_attr(",
            "        unix,",
            "        allow(dead_code)",
            "    )] true => 1,",
            "    false => unsafe { boom() },",
            "}",
        ];
        assert!(!is_justified(&post_attr_close_comma_arm, 6));
        let post_attr_close_same_line = [
            "    // SAFETY: item 1 only",
            "    #[cfg_attr(",
            "        unix,",
            "        allow(dead_code)",
            "    )] 1, unsafe { boom() }",
        ];
        assert!(!is_justified(&post_attr_close_same_line, 4));
        let turbofish_trailing = ["let y = transmute::<u32, f32>(unsafe { raw() }); // SAFETY: same layout"];
        assert!(is_justified(&turbofish_trailing, 0));
        let multiline_cfg_attr = [
            "// SAFETY: exported symbol name is unique.",
            "#[cfg_attr(",
            "    unix,",
            "    unsafe(no_mangle)",
            ")]",
            "pub fn exported() {}",
        ];
        assert!(is_justified(&multiline_cfg_attr, 3));
        // 11. Audit-10 #13: comparison pairs (`a < b, b > a` and unspaced `a<b, b>a` or `a<b, b > a`)
        //     must NOT masquerade as generic angle brackets and swallow a top-level comma, while
        //     genuine generics (`Result<u32, Error>`, `My_Type_<u32, f32>`, `transmute::<u32, f32>`)
        //     still pass.
        let struct_lit_cmp =
            ["let _ = Pair {", "    // SAFETY: x only", "    x: a < b, y: b > a && unsafe { boom() },", "};"];
        assert!(!is_justified(&struct_lit_cmp, 2));
        let struct_lit_cmp_tight =
            ["let _ = Pair {", "    // SAFETY: x only", "    x: a<b, y: b>a && unsafe { boom() },", "};"];
        assert!(!is_justified(&struct_lit_cmp_tight, 2));
        let array_cmp_mixed =
            ["let _ = [", "    // SAFETY: elem 0 only", "    a<b, b > (0) && unsafe { boom() },", "];"];
        assert!(!is_justified(&array_cmp_mixed, 2));
        let underscore_generic = ["// SAFETY: ptr is valid.", "let x: My_Type_<u32, Error> = unsafe { read(ptr) };"];
        assert!(is_justified(&underscore_generic, 1));
        let leading_lt_comma = ["// SAFETY: first only", "<a, b> && unsafe { boom() }"];
        assert!(!is_justified(&leading_lt_comma, 1));
        let ident_underscore_after_gt = ["// SAFETY: first only", "Foo<b, b>_c && unsafe { boom() }"];
        assert!(!is_justified(&ident_underscore_after_gt, 1));
        for bypass in [
            "x: a<b, y: b> a && unsafe { boom() },",
            "a<b, b>(0) && unsafe { boom() },",
            "a<b, c>>1 && unsafe { boom() },",
            "Foo<b, c>>1 && unsafe { boom() },",
            "Foo<b, b > (0) && unsafe { boom() },",
            "Foo<b, b>a && unsafe { boom() },",
            "MAX<b, b> a && unsafe { boom() },",
            "1<b, b> 0 && unsafe { boom() },",
            ":<a, b> && unsafe { boom() },",
        ] {
            assert!(!is_justified(&["// SAFETY: first only", bypass], 1), "must reject bypass: {bypass}");
        }
        // 8. `ROOTS` includes `benches`.
        assert!(ROOTS.contains(&"benches"));
    }

    #[test]
    fn a_tree_with_no_unsafe_is_refused() {
        let directory = std::env::temp_dir().join(format!("check-safety-empty-{}", std::process::id()));
        for tree in ROOTS {
            let path = directory.join(tree);
            if tree.ends_with(".rs") {
                std::fs::write(&path, "fn main() {}\n").unwrap();
            } else {
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join("lib.rs"), "fn f() {}\n").unwrap();
            }
        }
        let refused = check(&directory);
        std::fs::remove_dir_all(&directory).unwrap();
        assert!(refused.unwrap_err().contains("nothing was read"));
    }
}
