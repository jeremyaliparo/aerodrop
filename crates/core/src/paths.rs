use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

fn is_reserved(component: &str) -> bool {
    let base = component.split('.').next().unwrap_or("");
    let base = base.to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Normalize `rel` with `/`, rejecting anything unsafe on Windows (on every platform).
pub fn sanitize_rel_path(rel: &str) -> Result<String> {
    if rel.is_empty() {
        bail!("empty path");
    }
    if rel
        .chars()
        .any(|c| c.is_control() || "<>:\"|?*".contains(c))
    {
        bail!("invalid character in path: {rel:?}");
    }
    if rel.starts_with(['/', '\\']) {
        bail!("absolute path: {rel:?}");
    }
    let mut parts: Vec<&str> = Vec::new();
    for comp in rel.split(['/', '\\']) {
        if comp.is_empty() {
            continue; // collapse repeated separators
        }
        if comp == "." || comp == ".." {
            bail!("dot component in path: {rel:?}");
        }
        if comp.chars().count() > 255 {
            bail!("component too long: {rel:?}");
        }
        if comp.ends_with('.') || comp.ends_with(' ') {
            bail!("component ends in dot/space: {rel:?}");
        }
        if is_reserved(comp) {
            bail!("reserved name: {rel:?}");
        }
        parts.push(comp);
    }
    if parts.is_empty() {
        bail!("empty path: {rel:?}");
    }
    let normalized = parts.join("/");
    if normalized.encode_utf16().count() > 240 {
        bail!("path too long: {rel:?}");
    }
    Ok(normalized)
}

fn with_suffix(path: &Path, n: u64) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (&name[..], ""),
    };
    // `a (1).txt` -> `a (2).txt` rather than `a (1) (1).txt`
    let base = if stem.ends_with(')') {
        if let Some(open) = stem.rfind(" (") {
            let num = &stem[open + 2..stem.len() - 1];
            if let Ok(cur) = num.parse::<u64>() {
                if cur == n.saturating_sub(1) || n == 1 {
                    // continue numbering from existing suffix
                    let next = if n == 1 { cur + 1 } else { n };
                    return parent.join(format!("{}{} ({}){}", &stem[..open], "", next, ext));
                }
            }
        }
        stem
    } else {
        stem
    };
    parent.join(format!("{} ({}){}", base, n, ext))
}

/// A path under `dest_root` for `rel` that does not exist yet (never overwrites).
/// `rel` is assumed sanitized by the caller.
pub fn unique_path(dest_root: &Path, rel: &str) -> PathBuf {
    let mut candidate = dest_root.to_path_buf();
    for comp in rel.split(['/', '\\']).filter(|c| !c.is_empty()) {
        candidate.push(comp);
    }
    if !candidate.exists() {
        return candidate;
    }
    let mut n = 1u64;
    loop {
        let c = with_suffix(&candidate, n);
        if !c.exists() {
            return c;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn sanitize_allows() {
        assert_eq!(sanitize_rel_path("a/b.txt").unwrap(), "a/b.txt");
        assert_eq!(sanitize_rel_path(r"a\b.txt").unwrap(), "a/b.txt");
        assert_eq!(sanitize_rel_path("a//b///c").unwrap(), "a/b/c");
        assert!(sanitize_rel_path("notes").is_ok());
        assert!(sanitize_rel_path("a b/c d.txt").is_ok());
        assert!(sanitize_rel_path(".hidden").is_ok());
        assert!(sanitize_rel_path("sub/CONx.txt").is_ok());
        assert!(sanitize_rel_path("com10.txt").is_ok());
    }

    #[test]
    fn sanitize_rejects() {
        for bad in [
            "",
            "../evil",
            "a/../b",
            "./a",
            "a/./b",
            "/abs",
            r"\abs",
            r"\\server\share",
            "C:/evil",
            "C:evil",
            "a:b",
            "a<b",
            "a>b",
            "a\"b",
            "a|b",
            "a?b",
            "a*b",
            "CON",
            "con.txt",
            "PRN",
            "AUX",
            "NUL.txt",
            "COM1",
            "lpt9.dat",
            "dir/CON.txt",
            "trailing.",
            "trailing ",
            "dir./x",
            "dir /x",
            "a\0b",
            "a\x01b",
            ".",
            "..",
        ] {
            assert!(sanitize_rel_path(bad).is_err(), "should reject {bad:?}");
        }
        assert!(sanitize_rel_path(&"a".repeat(256)).is_err());
        let long = format!("{}/{}", "a".repeat(100), "b".repeat(150));
        assert!(sanitize_rel_path(&long).is_err(), "total >240 utf16");
    }

    #[test]
    fn unique_collisions() {
        let td = tempfile::tempdir().unwrap();
        let root = td.path();
        fs::write(root.join("a.txt"), b"x").unwrap();
        assert_eq!(unique_path(root, "a.txt"), root.join("a (1).txt"));
        fs::write(root.join("a (1).txt"), b"x").unwrap();
        assert_eq!(unique_path(root, "a.txt"), root.join("a (2).txt"));
        assert_eq!(unique_path(root, "a (1).txt"), root.join("a (2).txt"));
        fs::write(root.join("notes"), b"x").unwrap();
        assert_eq!(unique_path(root, "notes"), root.join("notes (1)"));
        assert_eq!(
            unique_path(root, "new/deep.txt"),
            root.join("new").join("deep.txt")
        );
    }
}
