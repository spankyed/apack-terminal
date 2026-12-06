//! `check-workflows`: fails on a workflow step whose code is not pinned to the bytes it runs.
//!
//! A `uses:` naming a tag or a branch runs whatever that ref points at when the job starts, which its
//! owner (or whoever takes over the repository) can move. So every action is named by a full commit SHA,
//! with the tag it was resolved from in a trailing comment for whoever updates it, and every container
//! image by its digest. A local action (`./...`) is this repository's own code and needs neither.

use std::path::Path;

/// The directories whose YAML is a workflow or an action
const DIRS: [&str; 2] = [".github/workflows", ".github/actions"];

/// Registries whose images a step can pull by name
const REGISTRIES: [&str; 4] = ["quay.io/", "ghcr.io/", "docker.io/", "mcr.microsoft.com/"];

fn is_sha(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `image` names a digest (`...@sha256:<64 hex>`)
fn pinned_image(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(_, digest)| is_sha(digest, 64))
}

/// In YAML 1.2, `'`/`"` only begin a quoted scalar at scalar start (not mid-word like `don't`).
fn is_yaml_quote_start(bytes: &[u8], i: usize) -> bool {
    i == 0 || bytes[i - 1].is_ascii_whitespace() || matches!(bytes[i - 1], b':' | b',' | b'{' | b'[' | b'-')
}

/// Quote-aware YAML comment splitter: splits `line` at the first `#` outside YAML `'...'` (with
/// `''` escape) and `"..."` (with `\"` escape) strings that sits at index 0 or after whitespace.
/// Returns `(code, comment)` where `comment` is the trimmed text *after* `#`.
fn split_yaml_comment(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' if is_yaml_quote_start(bytes, i) => in_double = true,
            b'\'' if is_yaml_quote_start(bytes, i) => in_single = true,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                return (&line[..i], line[i + 1..].trim());
            }
            _ => {}
        }
        i += 1;
    }
    (line, "")
}

/// Shell-aware comment splitter: tracks `'...'`, `"..."` (with `\"`), and unquoted `\` escapes
/// (such as `echo don\'t # \`) before splitting at a `#` preceded by whitespace or start-of-line.
fn split_shell_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\\' => {
                i += 2;
                continue;
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

/// Strips GitHub Actions `${{ ... }}` expression blocks so their braces are never mistaken for
/// YAML flow mappings. Respects YAML string boundaries so `"${{"` inside one scalar can never
/// swallow subsequent flow entries up to a later `}}` closing nested flow mappings.
fn strip_gha_expressions(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"${{") {
            let search_start = i + 3;
            let mut j = search_start;
            let mut matched_end = None;
            while j < bytes.len() {
                if bytes[j..].starts_with(b"}}") {
                    matched_end = Some(j + 2);
                    break;
                }
                if in_double {
                    if bytes[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b'"' {
                        break;
                    }
                } else if in_single {
                    if bytes[j] == b'\'' {
                        if bytes.get(j + 1) == Some(&b'\'') {
                            j += 2;
                            continue;
                        }
                        break;
                    }
                } else if matches!(bytes[j], b',' | b'}' | b']') {
                    break;
                }
                j += 1;
            }
            out.push_str("$EXPR");
            i = matched_end.unwrap_or(search_start);
            continue;
        }
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                out.push('\\');
                i += 1;
                if let Some(next_ch) = line[i..].chars().next() {
                    out.push(next_ch);
                    i += next_ch.len_utf8();
                }
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            let ch = line[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    out.push_str("''");
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            let ch = line[i..].chars().next().expect("valid utf8");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' && is_yaml_quote_start(bytes, i) {
            in_double = true;
        } else if b == b'\'' && is_yaml_quote_start(bytes, i) {
            in_single = true;
        }
        let ch = line[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Splits `s` on any delimiter in `delims` outside YAML `'...'` and `"..."` quoted scalars.
fn split_unquoted<'a>(s: &'a str, delims: &[u8]) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' if is_yaml_quote_start(bytes, i) => in_double = true,
            b'\'' if is_yaml_quote_start(bytes, i) => in_single = true,
            _ if delims.contains(&b) => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&s[start..]);
    parts
}

/// Updates YAML flow nesting depth (`{`/`[` vs `}`/`]`) outside YAML quoted scalars and returns
/// whether any flow opener/closer appeared on `clean_code`.
fn update_flow_depth(clean_code: &str, depth: &mut usize) -> bool {
    let bytes = clean_code.as_bytes();
    let mut saw_flow = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' if is_yaml_quote_start(bytes, i) => in_double = true,
            b'\'' if is_yaml_quote_start(bytes, i) => in_single = true,
            b'{' | b'[' => {
                *depth = depth.saturating_add(1);
                saw_flow = true;
            }
            b'}' | b']' => {
                *depth = depth.saturating_sub(1);
                saw_flow = true;
            }
            _ => {}
        }
        i += 1;
    }
    saw_flow
}

fn check_uses_parts(at: &str, raw_value: &str, comment: &str, found: &mut Vec<String>) {
    let value = raw_value.trim().trim_matches(|c| c == '"' || c == '\'');
    if value.starts_with("./") {
        return;
    }
    if let Some(image) = value.strip_prefix("docker://") {
        if !pinned_image(image) {
            found.push(format!("{at}: `{value}` names no digest"));
        }
        return;
    }
    match value.rsplit_once('@') {
        Some((_, reference)) if is_sha(reference, 40) => {
            if comment.trim().is_empty() {
                found.push(format!("{at}: `{value}` says in no comment which tag the commit is"));
            }
        }
        _ => found.push(format!("{at}: `{value}` is not pinned to a full commit SHA")),
    }
}

fn check_image_ref(at: &str, raw_value: &str, found: &mut Vec<String>) {
    let (code, _) = split_yaml_comment(raw_value);
    let value = code.trim().trim_matches(|c| c == '"' || c == '\'' || c == ',' || c == '}' || c == ']');
    if value.is_empty() || value.starts_with("${{") || value.starts_with('$') {
        return;
    }
    if !pinned_image(value) {
        found.push(format!("{at}: image `{value}` names no digest"));
    }
}

/// Extracts flow-mapping `uses:` / `image:` / `container:` entries on a YAML line (including
/// flow sequences `steps: [{ uses: ... }]`, nested mappings `services: { db: { image: ... } }`,
/// and continuation lines of multi-line flow mappings).
fn check_flow_entries(at: &str, clean_code: &str, comment: &str, found: &mut Vec<String>) {
    for segment in split_unquoted(clean_code, b",{}[]") {
        let trimmed = segment.trim();
        if let Some(val) = trimmed.strip_prefix("uses:") {
            check_uses_parts(at, val, comment, found);
        } else if let Some(val) = trimmed.strip_prefix("image:").or_else(|| trimmed.strip_prefix("container:")) {
            let val_trimmed = val.trim();
            if !val_trimmed.is_empty() {
                check_image_ref(at, val_trimmed, found);
            }
        }
    }
}

/// Returns `true` when `yaml_code` (already comment-stripped) opens a YAML block scalar (`|`, `>`,
/// `|-`, `|+`, `>-`, `>+`, `|2`, etc.) as the value of a mapping key (e.g. `run: |`).
fn opens_block_scalar(yaml_code: &str) -> bool {
    let trimmed = yaml_code.trim_end();
    let Some((_, rhs)) = trimmed.split_once(':') else {
        return false;
    };
    let indicator = rhs.trim();
    if indicator.is_empty() {
        return false;
    }
    let mut chars = indicator.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '|' && first != '>' {
        return false;
    }
    chars.all(|c| c == '-' || c == '+' || c.is_ascii_digit())
}

/// Strips a leading YAML sequence item marker (`- ` / `-\t`) from a trimmed line.
fn strip_yaml_seq_dash(trimmed: &str) -> &str {
    match trimmed.strip_prefix('-') {
        Some(after) if after.starts_with(|c: char| c.is_whitespace()) => after.trim_start(),
        _ => trimmed,
    }
}

/// Returns `true` when `code` (already shell-comment-stripped) ends with an unescaped trailing
/// shell line continuation `\` (odd run of backslashes).
fn has_shell_line_continuation(code: &str) -> bool {
    let trimmed = code.trim_end();
    let bs_count = trimmed.bytes().rev().take_while(|&b| b == b'\\').count();
    bs_count % 2 == 1
}

/// Returns `true` when `next_raw` starts a new YAML entry/comment rather than a shell
/// continuation line (requires `:` to be followed by whitespace or EOL so values like `name:ci`
/// are never mistaken for YAML mapping keys).
fn starts_new_yaml_entry(next_raw: &str) -> bool {
    let trimmed = next_raw.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return true;
    }
    if let Some(after) = trimmed.strip_prefix('-')
        && after.starts_with(|c: char| c.is_whitespace())
    {
        return true;
    }
    if let Some((key, rest)) = trimmed.split_once(':')
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        && matches!(
            key,
            "uses" | "image" | "container" | "name" | "run" | "with" | "env" | "id" | "if" | "steps" | "services"
        )
    {
        return true;
    }
    false
}

/// Tokenizes a POSIX shell snippet into simple commands split on unquoted shell operators
/// (`;`, `&&`, `||`, `|`, `(`, `)`, `&`, `\n`), preserving quoted strings as single words.
fn tokenize_shell_commands(input: &str) -> Vec<Vec<String>> {
    let mut cmds: Vec<Vec<String>> = Vec::new();
    let mut cur_cmd: Vec<String> = Vec::new();
    let mut cur_word = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();

    let flush_word = |cur_cmd: &mut Vec<String>, cur_word: &mut String, in_word: &mut bool| {
        if *in_word {
            cur_cmd.push(std::mem::take(cur_word));
            *in_word = false;
        }
    };
    let flush_cmd = |cmds: &mut Vec<Vec<String>>, cur_cmd: &mut Vec<String>| {
        if !cur_cmd.is_empty() {
            cmds.push(std::mem::take(cur_cmd));
        }
    };

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur_word.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    cur_word.push(next);
                }
            } else if ch == '"' {
                in_double = false;
            } else {
                cur_word.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                in_word = true;
            }
            '"' => {
                in_double = true;
                in_word = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur_word.push(next);
                    in_word = true;
                }
            }
            c if c.is_whitespace() => {
                flush_word(&mut cur_cmd, &mut cur_word, &mut in_word);
                if c == '\n' {
                    flush_cmd(&mut cmds, &mut cur_cmd);
                }
            }
            ';' | '|' | '&' | '(' | ')' => {
                flush_word(&mut cur_cmd, &mut cur_word, &mut in_word);
                if (ch == '|' || ch == '&') && chars.peek() == Some(&ch) {
                    let _ = chars.next();
                }
                flush_cmd(&mut cmds, &mut cur_cmd);
            }
            '#' if !in_word => break,
            _ => {
                cur_word.push(ch);
                in_word = true;
            }
        }
    }
    flush_word(&mut cur_cmd, &mut cur_word, &mut in_word);
    flush_cmd(&mut cmds, &mut cur_cmd);
    cmds
}

/// Returns `true` when `flag` is a `docker run`/`docker pull` flag that consumes NO separate
/// following token, following `spf13/pflag` rules for `--flag=val`, long booleans, and short-flag
/// clusters (e.g. `-it` takes 0, `-p80:80` takes 0, `-iv`/`-dp`/`-iu`/`-itw` take 1).
fn docker_subcmd_flag_takes_no_next_token(flag: &str) -> bool {
    if flag.contains('=') {
        return true;
    }
    if flag.starts_with("--") {
        return matches!(
            flag,
            "--rm"
                | "--interactive"
                | "--tty"
                | "--detach"
                | "--init"
                | "--privileged"
                | "--read-only"
                | "--publish-all"
                | "--quiet"
                | "--all-tags"
                | "--disable-content-trust"
                | "--sig-proxy"
                | "--oom-kill-disable"
                | "--no-healthcheck"
        );
    }
    if let Some(short) = flag.strip_prefix('-')
        && !short.is_empty()
    {
        let chars: Vec<char> = short.chars().collect();
        for (idx, &c) in chars.iter().enumerate() {
            if !matches!(c, 'i' | 't' | 'd' | 'P' | 'q' | 'a') {
                // First value-taking short flag in the cluster: if it is the last char
                // (e.g. `-e`, `-iv`, `-dp`, `-itw`), the value is in the NEXT token; otherwise
                // the remaining chars in this same token are its attached value (`-p80:80`).
                return idx + 1 < chars.len();
            }
        }
        return true;
    }
    false
}

/// Returns `true` when a global `docker` flag (before `run`/`pull`) takes a separate next token.
fn docker_global_flag_takes_next_token(flag: &str) -> bool {
    if flag.contains('=') {
        return false;
    }
    matches!(
        flag,
        "-H" | "--host"
            | "-c"
            | "--context"
            | "--config"
            | "-l"
            | "--log-level"
            | "--tlscacert"
            | "--tlscert"
            | "--tlskey"
    )
}

fn is_shell_env_assignment(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(lhs, _)| !lhs.is_empty() && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

fn check_shell_command(at: &str, words: &[String], found: &mut Vec<String>) {
    let mut checked_indices = std::collections::HashSet::new();
    // Skip leading shell keywords, wrappers (`sudo`, `env`, `exec`, `nohup`, `time`, `command`),
    // and `KEY=VAL` assignments before inspecting the invoked executable.
    let mut cmd_idx = 0usize;
    while cmd_idx < words.len() {
        let w = words[cmd_idx].as_str();
        if is_shell_env_assignment(w)
            || matches!(
                w,
                "if" | "then"
                    | "else"
                    | "elif"
                    | "do"
                    | "while"
                    | "until"
                    | "!"
                    | "{"
                    | "time"
                    | "command"
                    | "exec"
                    | "nohup"
            )
        {
            cmd_idx += 1;
        } else if w == "sudo" {
            cmd_idx += 1;
            while cmd_idx < words.len() && words[cmd_idx].starts_with('-') {
                let f = words[cmd_idx].as_str();
                if f == "--" {
                    cmd_idx += 1;
                    break;
                }
                if matches!(f, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-T" | "-U" | "--user" | "--group") {
                    cmd_idx += 2;
                } else {
                    cmd_idx += 1;
                }
            }
        } else if w == "env" {
            cmd_idx += 1;
            while cmd_idx < words.len() && words[cmd_idx].starts_with('-') {
                let f = words[cmd_idx].as_str();
                if f == "--" {
                    cmd_idx += 1;
                    break;
                }
                if matches!(f, "-u" | "-C" | "-S" | "--unset" | "--chdir") {
                    cmd_idx += 2;
                } else {
                    cmd_idx += 1;
                }
            }
        } else {
            break;
        }
    }
    if let Some(cmd_word) = words.get(cmd_idx)
        && (cmd_word == "docker" || cmd_word.ends_with("/docker"))
    {
        let mut j = cmd_idx + 1;
        while j < words.len() && words[j].starts_with('-') {
            if words[j] == "--" {
                j += 1;
                break;
            }
            if docker_global_flag_takes_next_token(&words[j]) {
                j += 2;
            } else {
                j += 1;
            }
        }
        let sub_start = match (words.get(j).map(String::as_str), words.get(j + 1).map(String::as_str)) {
            (Some("pull" | "run"), _) => Some(j + 1),
            (Some("container"), Some("run")) | (Some("image"), Some("pull")) => Some(j + 2),
            _ => None,
        };
        if let Some(mut k) = sub_start {
            while k < words.len() && words[k].starts_with('-') {
                if words[k] == "--" {
                    k += 1;
                    break;
                }
                if docker_subcmd_flag_takes_no_next_token(&words[k]) {
                    k += 1;
                } else {
                    k += 2;
                }
            }
            if let Some(img) = words.get(k) {
                checked_indices.insert(k);
                check_image_ref(at, img, found);
            }
        }
    }
    for (i, token) in words.iter().enumerate() {
        if checked_indices.contains(&i) {
            continue;
        }
        let candidate = token.split_once('=').map_or(token.as_str(), |(_, rhs)| rhs);
        if REGISTRIES.iter().any(|registry| candidate.starts_with(registry)) && !pinned_image(candidate) {
            found.push(format!("{at}: image `{candidate}` names no digest"));
        }
    }
}

/// Every unpinned `uses:` or image in one file's text, as `path:line: why`
pub fn violations(path: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let raw_lines: Vec<&str> = text.lines().collect();

    // Pass 1: quote-aware, block-scalar-aware, multi-line-flow-aware YAML directive check.
    let mut block_scalar_indent: Option<usize> = None;
    let mut flow_depth = 0usize;
    let mut is_block_line = vec![false; raw_lines.len()];
    for (idx, &raw) in raw_lines.iter().enumerate() {
        let trimmed = raw.trim_start();
        let indent = raw.len() - trimmed.len();
        if let Some(base_indent) = block_scalar_indent {
            if trimmed.is_empty() || indent > base_indent {
                is_block_line[idx] = true;
                continue;
            }
            block_scalar_indent = None;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let at = format!("{path}:{}", idx + 1);
        let (code, comment) = split_yaml_comment(trimmed);
        let line = strip_yaml_seq_dash(code.trim_start());
        let key_indent = indent + (trimmed.len() - strip_yaml_seq_dash(trimmed).len());

        if flow_depth == 0 && opens_block_scalar(line) {
            block_scalar_indent = Some(key_indent);
            continue;
        }
        if flow_depth == 0
            && let Some(rest) = line.strip_prefix("uses:")
        {
            check_uses_parts(&at, rest, comment, &mut found);
            continue;
        }
        if flow_depth == 0 && line.starts_with("run:") {
            // Single-line shell commands (`run: jq '{image: .tag}'`) are checked in Pass 2 only.
            continue;
        }
        let clean = strip_gha_expressions(line);
        let in_flow_before = flow_depth > 0;
        let saw_flow = update_flow_depth(&clean, &mut flow_depth);
        if in_flow_before || saw_flow {
            check_flow_entries(&at, &clean, comment, &mut found);
        }
        if !in_flow_before && let Some(rest) = line.strip_prefix("image:").or_else(|| line.strip_prefix("container:")) {
            let val = rest.trim();
            if !val.is_empty() && !val.starts_with('{') {
                check_image_ref(&at, val, &mut found);
            }
        }
    }

    // Pass 2: shell commands (`docker run`/`pull` + registry-prefixed tokens) with shell-aware
    // odd-backslash line continuations and POSIX word tokenization.
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        let start_line = idx + 1;
        let raw = raw_lines[idx];
        let trimmed = raw.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        let shell_part = if is_block_line[idx] {
            split_shell_comment(trimmed)
        } else {
            let (code, _) = split_yaml_comment(trimmed);
            let unseq = strip_yaml_seq_dash(code.trim_start());
            if unseq.starts_with("uses:")
                || unseq.strip_prefix("image:").or_else(|| unseq.strip_prefix("container:")).is_some_and(|r| {
                    let t = r.trim();
                    !t.is_empty() && !t.starts_with('{')
                })
                || opens_block_scalar(unseq)
            {
                idx += 1;
                continue;
            }
            if let Some(after_run) = unseq.strip_prefix("run:") {
                split_shell_comment(after_run.trim_start())
            } else {
                split_shell_comment(code)
            }
        };
        let mut combined = shell_part.to_owned();
        while has_shell_line_continuation(&combined)
            && idx + 1 < raw_lines.len()
            && (is_block_line[idx + 1] || !starts_new_yaml_entry(raw_lines[idx + 1]))
        {
            let trimmed_len = combined.trim_end().len();
            combined.truncate(trimmed_len - 1);
            combined.push(' ');
            idx += 1;
            combined.push_str(split_shell_comment(raw_lines[idx].trim_start()));
        }
        idx += 1;
        let at = format!("{path}:{start_line}");
        for words in tokenize_shell_commands(&combined) {
            check_shell_command(&at, &words, &mut found);
        }
    }
    found
}

fn yaml_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        if path.is_dir() {
            yaml_files(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "yml" || ext == "yaml") {
            out.push(path);
        }
    }
    Ok(())
}

/// Fails naming every unpinned action and image in the repository's workflows and actions.
pub fn check(root: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    for dir in DIRS {
        yaml_files(&root.join(dir), &mut files)?;
    }
    files.sort();
    if files.is_empty() {
        return Err("check-workflows: found no workflow to check".to_owned());
    }
    let mut found = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let shown = file.strip_prefix(root).unwrap_or(file).display().to_string();
        found.extend(violations(&shown, &text));
    }
    if found.is_empty() {
        println!("check-workflows: {} files, every action and image pinned", files.len());
        Ok(())
    } else {
        Err(format!(
            "check-workflows: {} unpinned (resolve a tag with `gh api repos/<owner>/<repo>/commits/<tag> -q .sha`):\n  {}",
            found.len(),
            found.join("\n  ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::violations;

    const SHA: &str = "11d5960a326750d5838078e36cf38b85af677262";

    #[test]
    fn a_full_sha_with_its_tag_and_a_local_action_pass() {
        let text = format!(
            "steps:\n  - uses: actions/checkout@{SHA} # v4\n    uses: ./.github/actions/x\n  - uses: \"o/r/sub@{SHA}\" # v1\n"
        );
        assert_eq!(violations("w.yml", &text), Vec::<String>::new());
    }

    #[test]
    fn a_tag_a_branch_a_short_sha_or_a_missing_tag_comment_fails() {
        let text = format!(
            "- uses: actions/checkout@v4\n- uses: dtolnay/rust-toolchain@nightly\n- uses: o/r@11d5960\n- uses: o/r@{SHA}\n- uses: o/r\n"
        );
        let found = violations("w.yml", &text);
        assert_eq!(found.len(), 5, "{found:#?}");
        assert!(found[0].starts_with("w.yml:1:"));
        assert!(found[3].contains("no comment"));
    }

    #[test]
    fn images_need_a_digest() {
        let digest = "a".repeat(64);
        let good =
            format!("- uses: docker://alpine@sha256:{digest}\n  run: docker run quay.io/pypa/x:1@sha256:{digest} sh\n");
        assert_eq!(violations("w.yml", &good), Vec::<String>::new());
        let bad = "- uses: docker://alpine:3\n  run: docker run --rm quay.io/pypa/manylinux_2_28_x86_64 bash\n";
        assert_eq!(violations("w.yml", bad).len(), 2);
        assert_eq!(violations("w.yml", "# uses: actions/checkout@v4 in a comment\n").len(), 0);

        // Audit-12: multi-space `-   uses:`, flow mappings, unqualified Docker Hub images, and `VAR=registry/...`.
        let tricky = "\
-   uses: actions/checkout@v4
- { name: step, uses: actions/setup-node@v4 }
container: ubuntu:22.04
  image: alpine:3.19
  run: docker pull postgres:16
  run: docker run --rm -e FOO=1 node:22 node -v
  run: IMG=ghcr.io/org/tool:latest echo hi
";
        let v = violations("w.yml", tricky);
        assert_eq!(v.len(), 7, "all 7 unpinned forms must be caught: {v:#?}");

        // Backslash-newline shell continuation for `docker run`.
        let cont_good = format!("  run: |\n    docker run --rm -e FOO \\\n      ubuntu@sha256:{digest} sh\n");
        assert_eq!(violations("w.yml", &cont_good), Vec::<String>::new());
        let cont_bad = "  run: |\n    docker run --rm -e FOO \\\n      ubuntu:24.04 sh\n";
        assert_eq!(violations("w.yml", cont_bad).len(), 1);

        // Quote-aware comments, multi-line flow mappings, unclosed `${{`, `run:` false positives,
        // `spf13/pflag` short-flag clusters, quoted env values, subcommands/global flags, and `;`.
        assert_eq!(violations("w.yml", "- run: echo ok # trailing \\\n- uses: actions/checkout@v4\n").len(), 1);
        assert_eq!(
            violations("w.yml", "- name: step\n  with:\n    path: C:\\build\\\n  uses: actions/checkout@v4\n").len(),
            1
        );
        assert_eq!(violations("w.yml", "- { name: \"step #1\", uses: actions/checkout@v4 }\n").len(), 1);
        assert_eq!(
            violations("w.yml", &format!("- {{ uses: actions/checkout@{SHA}, name: \"step #1\" }}\n")).len(),
            1,
            "quoted `#1` must not spoof a missing tag comment"
        );
        assert_eq!(violations("w.yml", "  run: echo \"build #1\" && docker run ubuntu:24.04\n").len(), 1);
        assert_eq!(
            violations("w.yml", "steps: [{ uses: actions/checkout@v4 }]\nservices: { db: { image: postgres:16 } }\n")
                .len(),
            2
        );
        assert_eq!(
            violations("w.yml", "steps:\n  - { name: a,\n      id: b, uses: actions/checkout@v4 }\n").len(),
            1,
            "multi-line flow mapping must be caught"
        );
        assert_eq!(violations("w.yml", "- { name: \"${{\", uses: actions/checkout@v4 }\n").len(), 1);
        assert_eq!(
            violations("w.yml", "- { name: \"foo\\é\", uses: actions/checkout@v4 }\n").len(),
            1,
            "backslash before multi-byte UTF-8 inside double quotes must not panic"
        );
        assert_eq!(
            violations("w.yml", "services: { a: { x: \"${{\", image: postgres:16 }}\n").len(),
            1,
            "quoted unclosed `${{` must not pair with closing nested flow `}}`"
        );
        assert_eq!(
            violations("w.yml", "- { name: don't, uses: actions/checkout@v4 }\n").len(),
            1,
            "mid-word apostrophe in plain YAML scalar must not open a single-quoted string"
        );
        assert_eq!(
            violations("w.yml", "steps:\n  - if: >-\n      true\n    uses: actions/checkout@v4\n").len(),
            1,
            "sequence-item block scalar must use key indent, not `-` indent"
        );
        assert_eq!(
            violations("w.yml", "steps:\n  - {\n      run: echo hi, uses: actions/checkout@v4 }\n").len(),
            1,
            "flow-mode `run:` line must not bypass `check_flow_entries`"
        );
        assert_eq!(
            violations("w.yml", "steps: [\n  {\n    uses: ./local }, { uses: actions/checkout@v4 }\n]\n").len(),
            1,
            "flow-mode `uses: ./local` must not bypass sibling flow entries on the same line"
        );
        assert_eq!(
            violations(
                "w.yml",
                &format!("steps:\n  - {{\n      uses: actions/checkout@{SHA}, # v4\n      name: checkout\n    }}\n")
            ),
            Vec::<String>::new(),
            "pinned multi-line flow `uses:` with trailing comma must pass"
        );
        assert_eq!(
            violations("w.yml", "  run: jq '{image: .tag}'\n  run: |\n    node -e 'console.log({ image: \"ok\" })'\n"),
            Vec::<String>::new(),
            "shell `run:` scripts containing `{{ image: ... }}` must not false-positive"
        );
        for bad_docker in [
            "  run: docker run --rm --user $UID ubuntu:24.04\n",
            "  run: docker run -iv $PWD:/work ubuntu:24.04\n",
            "  run: docker run --rm -e \"FOO=a $B\" ubuntu:24.04\n",
            "  run: docker container run ubuntu:24.04\n",
            "  run: docker image pull ubuntu:24.04\n",
            "  run: docker --context foo run ubuntu:24.04\n",
            "  run: docker -c myctx run ubuntu:24.04\n",
            "  run: /usr/bin/docker run ubuntu:24.04\n",
            "  run: (docker run ubuntu:24.04)\n",
            "  run: echo ok;docker pull ubuntu:24.04\n",
            "  run: sudo docker run ubuntu:24.04\n",
            "  run: if docker run ubuntu:24.04; then echo ok; fi\n",
            "  run: if true; then docker run ubuntu:24.04; fi\n",
            "  run: ! docker run ubuntu:24.04\n",
            "  run: { docker run ubuntu:24.04; }\n",
            "  run: exec docker run ubuntu:24.04\n",
            "  run: env FOO=1 docker run ubuntu:24.04\n",
            "  run: |\n    docker run --rm --label \\\n      name:ci \\\n      ubuntu:24.04\n",
        ] {
            assert_eq!(violations("w.yml", bad_docker).len(), 1, "must catch unpinned docker cmd: {bad_docker}");
        }
        for good_docker in [
            format!(
                "  run: docker run --rm -it --user root --entrypoint /bin/sh --mount type=bind,src=.,dst=/a --cpus 2 ubuntu@sha256:{digest}\n"
            ),
            format!("  run: docker run -dp 80:80 ubuntu@sha256:{digest}\n"),
            format!("  run: docker run --rm -e \"RUSTFLAGS=-C target-cpu=native\" ubuntu@sha256:{digest}\n"),
            format!("  run: docker pull ubuntu@sha256:{digest}; echo done\n"),
            format!("  run: IMG=ghcr.io/org/x@sha256:{digest}; echo $IMG\n"),
        ] {
            assert_eq!(
                violations("w.yml", &good_docker),
                Vec::<String>::new(),
                "must accept pinned docker cmd: {good_docker}"
            );
        }
    }
}
