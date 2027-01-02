use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

fn is_reserved(component: &str) -> bool {
    let base = component
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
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
        if comp.len() > 255 {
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

fn bump_path(path: &Path) -> PathBuf {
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
    if stem.ends_with(')') {
        if let Some(open) = stem.rfind(" (") {
            let num = &stem[open + 2..stem.len() - 1];
            if let Ok(cur) = num.parse::<u64>() {
                return parent.join(format!("{} ({}){}", &stem[..open], cur + 1, ext));
            }
        }
    }
    parent.join(format!("{stem} (1){ext}"))
}

/// A path under `dest_root` for `rel` that does not exist yet (never overwrites).
/// `rel` is assumed sanitized by the caller.
pub fn unique_path(dest_root: &Path, rel: &str) -> PathBuf {
    let mut candidate = dest_root.to_path_buf();
    for comp in rel.split(['/', '\\']).filter(|c| !c.is_empty()) {
        candidate.push(comp);
    }
    while std::fs::symlink_metadata(&candidate).is_ok() {
        candidate = bump_path(&candidate);
    }
    candidate
}

/// Return available free bytes on the filesystem containing `path` (walking up
/// to the nearest existing ancestor when `path` does not yet exist).
pub fn available_disk_space(path: &Path) -> Option<u64> {
    let mut cur = path;
    while !cur.exists() {
        cur = cur.parent()?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let mut wide: Vec<u16> = cur.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut free_avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_avail,
                &mut total,
                &mut total_free,
            )
        };
        if ok != 0 {
            Some(free_avail)
        } else {
            None
        }
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let c_path = CString::new(cur.as_os_str().as_bytes()).ok()?;
        let mut st = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), st.as_mut_ptr()) };
        if rc != 0 {
            return None;
        }
        let st = unsafe { st.assume_init() };
        let unit = if st.f_frsize > 0 {
            st.f_frsize as u64
        } else {
            st.f_bsize as u64
        };
        Some((st.f_bavail as u64).saturating_mul(unit))
    }
    #[cfg(not(any(windows, unix)))]
    {
        None
    }
}

/// Returns `true` when `rel_path` ends in an executable, installer, library, or
/// script extension that warrants a pre-flight caution badge in the offer UI.
pub fn is_executable_or_script(rel_path: &str) -> bool {
    let leaf = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let Some((_, ext)) = leaf.rsplit_once('.') else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "exe"
            | "msi"
            | "msp"
            | "bat"
            | "cmd"
            | "ps1"
            | "psm1"
            | "vbs"
            | "vbe"
            | "js"
            | "jse"
            | "wsf"
            | "wsh"
            | "scr"
            | "com"
            | "pif"
            | "reg"
            | "lnk"
            | "hta"
            | "sh"
            | "bash"
            | "zsh"
            | "appimage"
            | "run"
            | "apk"
            | "jar"
            | "dll"
            | "so"
            | "dylib"
    )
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
            "CON .txt",
            "NUL  .dat",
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
        assert!(sanitize_rel_path(&"é".repeat(130)).is_err(), "UTF-8 >255 bytes");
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
        fs::write(root.join("a (2).txt"), b"x").unwrap();
        assert_eq!(unique_path(root, "a (1).txt"), root.join("a (3).txt"));
        fs::write(root.join("notes"), b"x").unwrap();
        assert_eq!(unique_path(root, "notes"), root.join("notes (1)"));
        assert_eq!(
            unique_path(root, "new/deep.txt"),
            root.join("new").join("deep.txt")
        );
    }

    #[test]
    fn disk_space_and_executable_detection() {
        let td = tempfile::tempdir().unwrap();
        let free = available_disk_space(td.path());
        assert!(free.is_some_and(|b| b > 0), "expected positive free bytes");
        let nested = td.path().join("does").join("not").join("exist");
        assert!(available_disk_space(&nested).is_some_and(|b| b > 0));

        assert!(is_executable_or_script("setup.EXE"));
        assert!(is_executable_or_script("folder/install.sh"));
        assert!(is_executable_or_script("app-release.apk"));
        assert!(is_executable_or_script("payload.ps1"));
        assert!(is_executable_or_script("libfoo.so"));
        assert!(!is_executable_or_script("photo.jpg"));
        assert!(!is_executable_or_script("README.md"));
        assert!(!is_executable_or_script("noextension"));
        assert!(!is_executable_or_script("movie.mp4"));
    }
}
