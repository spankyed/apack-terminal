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

fn check_uses_value(at: &str, rest: &str, found: &mut Vec<String>) {
    let (value, comment) = match rest.split_once(" #") {
        Some((value, comment)) => (value.trim(), comment.trim()),
        None => (rest.trim(), ""),
    };
    let value = value.trim_matches(|c| c == '"' || c == '\'');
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
            if comment.is_empty() {
                found.push(format!("{at}: `{value}` says in no comment which tag the commit is"));
            }
        }
        _ => found.push(format!("{at}: `{value}` is not pinned to a full commit SHA")),
    }
}

fn check_image_ref(at: &str, raw_value: &str, found: &mut Vec<String>) {
    let value = raw_value
        .split_once(" #")
        .map_or(raw_value, |(v, _)| v)
        .trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == ',' || c == '}' || c == ']');
    if value.is_empty() || value.starts_with("${{") || value.starts_with('$') {
        return;
    }
    if !pinned_image(value) {
        found.push(format!("{at}: image `{value}` names no digest"));
    }
}

/// Strips GitHub Actions `${{ ... }}` expression blocks so their braces are never mistaken for
/// YAML flow mappings.
fn strip_gha_expressions(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find("${{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 3..];
        if let Some(end) = after.find("}}") {
            out.push_str("$EXPR");
            rest = &after[end + 2..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

/// Extracts flow-mapping `uses:` / `image:` / `container:` entries on a single YAML line,
/// including flow sequences (`steps: [{ uses: ... }]`) and nested mappings
/// (`services: { db: { image: ... } }`).
fn check_flow_mapping(at: &str, line: &str, found: &mut Vec<String>) {
    let (code_part, trailing_comment) = match line.split_once(" #") {
        Some((code, comment)) => (code, format!(" #{comment}")),
        None => (line, String::new()),
    };
    let clean = strip_gha_expressions(code_part);
    let Some(open) = clean.find('{') else {
        return;
    };
    let rest = &clean[open + 1..];
    for segment in rest.split([',', '{', '}', '[', ']']) {
        let trimmed = segment.trim();
        if let Some(val) = trimmed.strip_prefix("uses:") {
            let combined =
                if trailing_comment.is_empty() { val.to_owned() } else { format!("{val}{trailing_comment}") };
            check_uses_value(at, &combined, found);
        } else if let Some(val) = trimmed.strip_prefix("image:").or_else(|| trimmed.strip_prefix("container:")) {
            let val_trimmed = val.trim();
            if !val_trimmed.is_empty() {
                check_image_ref(at, val_trimmed, found);
            }
        }
    }
}

/// Returns `true` when `line` ends with an unescaped trailing `\` outside comments (i.e. an odd
/// run of backslashes at the end of the non-comment code portion).
fn has_shell_line_continuation(raw_line: &str) -> bool {
    let code = raw_line.split_once(" #").map_or(raw_line, |(c, _)| c).trim_end();
    let bs_count = code.bytes().rev().take_while(|&b| b == b'\\').count();
    bs_count % 2 == 1
}

/// Returns `true` when `next_raw` looks like the start of a new YAML item/key or comment rather
/// than a shell continuation line.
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
    matches!(
        trimmed.split_once(':').map(|(k, _)| k),
        Some("uses" | "image" | "container" | "name" | "run" | "with" | "env" | "id" | "if" | "steps" | "services")
    )
}

/// Returns `true` when `flag` is a `docker run`/`docker pull` flag that consumes NO separate
/// following token (either `--flag=value`, a known boolean flag, or a short flag with an attached
/// value such as `-p8080:80`).
fn docker_flag_takes_no_next_token(flag: &str) -> bool {
    if flag.contains('=') {
        return true;
    }
    if matches!(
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
    ) {
        return true;
    }
    if let Some(short) = flag.strip_prefix('-')
        && !short.starts_with('-')
        && !short.is_empty()
    {
        // Pure short boolean flags (`-i`, `-t`, `-d`, `-P`, `-q`, `-a`, or clusters like `-it`, `-dit`)
        // OR short flags with an attached value (`-p8080:80`, `-m512m`) take no separate next token.
        let all_bool = short.chars().all(|c| matches!(c, 'i' | 't' | 'd' | 'P' | 'q' | 'a'));
        return all_bool || short.len() > 1;
    }
    false
}

/// Every unpinned `uses:` or image in one file's text, as `path:line: why`
pub fn violations(path: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let raw_lines: Vec<&str> = text.lines().collect();

    // Pass 1: inspect YAML structural keys (`uses:`, `image:`, `container:`, and flow mappings) on
    // every raw line independently so a trailing `\` inside a comment or YAML scalar (`C:\build\`)
    // can never swallow a subsequent YAML directive.
    for (idx, &raw) in raw_lines.iter().enumerate() {
        let trimmed = raw.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        let at = format!("{path}:{}", idx + 1);
        let line = match trimmed.strip_prefix('-') {
            Some(after) if after.starts_with(|c: char| c.is_whitespace()) => after.trim_start(),
            _ => trimmed,
        };
        if let Some(rest) = line.strip_prefix("uses:") {
            check_uses_value(&at, rest, &mut found);
            continue;
        }
        if strip_gha_expressions(line.split_once(" #").map_or(line, |(c, _)| c)).contains('{') {
            check_flow_mapping(&at, line, &mut found);
        }
        if let Some(rest) = line.strip_prefix("image:").or_else(|| line.strip_prefix("container:")) {
            let val = rest.trim();
            if !val.is_empty() && !val.starts_with('{') && !val.starts_with('#') {
                check_image_ref(&at, val, &mut found);
            }
        }
    }

    // Pass 2: inspect shell commands (`docker pull`/`docker run`) and registry-prefixed image
    // tokens, joining genuine odd-backslash non-comment shell continuations.
    let mut idx = 0usize;
    while idx < raw_lines.len() {
        let start_line = idx + 1;
        let first = raw_lines[idx].trim_start();
        if first.starts_with('#') {
            idx += 1;
            continue;
        }
        let first_unseq = match first.strip_prefix('-') {
            Some(after) if after.starts_with(|c: char| c.is_whitespace()) => after.trim_start(),
            _ => first,
        };
        if first_unseq.starts_with("uses:")
            || first_unseq.strip_prefix("image:").or_else(|| first_unseq.strip_prefix("container:")).is_some_and(|r| {
                let t = r.trim();
                !t.is_empty() && !t.starts_with('{') && !t.starts_with('#')
            })
        {
            idx += 1;
            continue;
        }
        let mut combined = raw_lines[idx].split_once(" #").map_or(raw_lines[idx], |(c, _)| c).to_owned();
        while has_shell_line_continuation(&combined)
            && idx + 1 < raw_lines.len()
            && !starts_new_yaml_entry(raw_lines[idx + 1])
        {
            let trimmed_len = combined.trim_end().len();
            combined.truncate(trimmed_len - 1);
            combined.push(' ');
            idx += 1;
            let next_code = raw_lines[idx].split_once(" #").map_or(raw_lines[idx], |(c, _)| c).trim_start();
            combined.push_str(next_code);
        }
        idx += 1;
        let at = format!("{path}:{start_line}");
        let tokens: Vec<&str> =
            combined.split(|c: char| c.is_whitespace() || c == '"' || c == '\'').filter(|t| !t.is_empty()).collect();
        let mut checked_indices = std::collections::HashSet::new();
        for (i, &token) in tokens.iter().enumerate() {
            // Inspect `docker pull <image>` and `docker run [flags] <image>` even for unqualified Docker Hub names.
            if token == "docker" && i + 2 < tokens.len() && matches!(tokens[i + 1], "pull" | "run") {
                let mut j = i + 2;
                while j < tokens.len() && tokens[j].starts_with('-') {
                    if tokens[j] == "--" {
                        j += 1;
                        break;
                    }
                    if docker_flag_takes_no_next_token(tokens[j]) {
                        j += 1;
                    } else {
                        j += 2;
                    }
                }
                if let Some(&img) = tokens.get(j) {
                    checked_indices.insert(j);
                    check_image_ref(&at, img, &mut found);
                }
            }
        }
        for (i, &token) in tokens.iter().enumerate() {
            if checked_indices.contains(&i) {
                continue;
            }
            let candidate = token.split_once('=').map_or(token, |(_, rhs)| rhs);
            if REGISTRIES.iter().any(|registry| candidate.starts_with(registry)) && !pinned_image(candidate) {
                found.push(format!("{at}: image `{candidate}` names no digest"));
            }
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

        // Verifier-B regressions: trailing `\` in comment or Windows scalar never swallows next YAML line;
        // arbitrary `docker run` value flags (`--user`, `--entrypoint`, `--mount`, `--cpus`) neither bypass
        // nor false-positive; flow sequences `[{ uses: ... }]` and nested mappings `{ db: { image: ... } }`
        // are caught.
        let comment_bs = "- run: echo ok # trailing \\\n- uses: actions/checkout@v4\n";
        assert_eq!(violations("w.yml", comment_bs).len(), 1);
        let win_scalar_bs = "- name: step\n  with:\n    path: C:\\build\\\n  uses: actions/checkout@v4\n";
        assert_eq!(violations("w.yml", win_scalar_bs).len(), 1);
        let docker_user_bad = "  run: docker run --rm --user $UID ubuntu:24.04\n";
        assert_eq!(violations("w.yml", docker_user_bad).len(), 1);
        let docker_flags_good = format!(
            "  run: docker run --rm -it --user root --entrypoint /bin/sh --mount type=bind,src=.,dst=/a --cpus 2 ubuntu@sha256:{digest}\n"
        );
        assert_eq!(violations("w.yml", &docker_flags_good), Vec::<String>::new());
        let flow_seq_and_nested = "steps: [{ uses: actions/checkout@v4 }]\nservices: { db: { image: postgres:16 } }\n";
        assert_eq!(violations("w.yml", flow_seq_and_nested).len(), 2);
    }
}
