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

/// Every unpinned `uses:` or image in one file's text, as `path:line: why`
pub fn violations(path: &str, text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let at = format!("{path}:{}", index + 1);
        let line = raw.trim_start();
        if line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("- ").unwrap_or(line);
        if let Some(rest) = line.strip_prefix("uses:") {
            let (value, comment) = match rest.split_once(" #") {
                Some((value, comment)) => (value.trim(), comment.trim()),
                None => (rest.trim(), ""),
            };
            let value = value.trim_matches(|c| c == '"' || c == '\'');
            if value.starts_with("./") {
                continue;
            }
            if let Some(image) = value.strip_prefix("docker://") {
                if !pinned_image(image) {
                    found.push(format!("{at}: `{value}` names no digest"));
                }
                continue;
            }
            match value.rsplit_once('@') {
                Some((_, reference)) if is_sha(reference, 40) => {
                    if comment.is_empty() {
                        found.push(format!("{at}: `{value}` says in no comment which tag the commit is"));
                    }
                }
                _ => found.push(format!("{at}: `{value}` is not pinned to a full commit SHA")),
            }
            continue;
        }
        for token in line.split(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
            if REGISTRIES.iter().any(|registry| token.starts_with(registry)) && !pinned_image(token) {
                found.push(format!("{at}: image `{token}` names no digest"));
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
    }
}
