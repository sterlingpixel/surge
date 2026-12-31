//! Safe handling of peer-supplied file names.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn clean_component(c: &str) -> Option<String> {
    if c.is_empty() || c == "." || c == ".." {
        return None;
    }
    let mut s: String = c
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();
    // Windows forbids trailing dots/spaces.
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() {
        return None;
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        s.insert(0, '_');
    }
    // Keep within common 255-byte component limits, on a char boundary.
    if s.len() > 200 {
        let mut cut = 200;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    Some(s)
}

/// Turn a peer-supplied relative path into a safe relative [`PathBuf`].
/// Strips traversal, roots, drive letters and illegal characters.
/// Returns `None` if nothing usable remains.
pub fn sanitize_rel_path(p: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in p.split(['/', '\\']) {
        if let Some(c) = clean_component(comp) {
            out.push(c);
        }
    }
    if out.as_os_str().is_empty() { None } else { Some(out) }
}

/// Pick `name`, or `name (1).ext`, `name (2).ext`… so that it neither exists in
/// `dir` nor is in `taken`.
pub fn unique_name(dir: &Path, name: &str, taken: &HashSet<String>) -> String {
    let free = |n: &str| {
        !taken.contains(n)
            && !dir.join(n).exists()
            && !dir.join(format!("{n}.surge-part")).exists()
    };
    if free(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 1.. {
        let cand = format!("{stem} ({n}){ext}");
        if free(&cand) {
            return cand;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_names() {
        assert_eq!(sanitize_rel_path("../../etc/passwd").unwrap(), PathBuf::from("etc/passwd"));
        assert_eq!(sanitize_rel_path("/abs/x.txt").unwrap(), PathBuf::from("abs/x.txt"));
        assert_eq!(sanitize_rel_path("C:\\win\\a.txt").unwrap(), PathBuf::from("C_/win/a.txt"));
        assert_eq!(sanitize_rel_path("a/./b/../c").unwrap(), PathBuf::from("a/b/c"));
        assert_eq!(sanitize_rel_path("CON.txt").unwrap(), PathBuf::from("_CON.txt"));
        assert_eq!(sanitize_rel_path("bad\u{0}name?.txt").unwrap(), PathBuf::from("bad_name_.txt"));
        assert!(sanitize_rel_path("").is_none());
        assert!(sanitize_rel_path("../..").is_none());
        assert!(sanitize_rel_path("...").is_none());
    }

    #[test]
    fn unique_avoids_existing() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), b"x").unwrap();
        let mut taken = HashSet::new();
        assert_eq!(unique_name(d.path(), "a.txt", &taken), "a (1).txt");
        taken.insert("a (1).txt".to_string());
        assert_eq!(unique_name(d.path(), "a.txt", &taken), "a (2).txt");
        assert_eq!(unique_name(d.path(), "b", &taken), "b");
    }
}
