//! Planning for files received from the RDP client. File names are attacker
//! controlled, so every path component is validated before touching the disk.

use ironrdp_cliprdr::pdu::{ClipboardFileAttributes, FileDescriptor};
use std::path::{Path, PathBuf};

pub const MAX_FILES: usize = 10_000;

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_total_bytes: u64,
    pub max_files: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_total_bytes: 1024 * 1024 * 1024, max_files: MAX_FILES }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Entry {
    Dir { path: PathBuf },
    File { index: usize, path: PathBuf, size: u64 },
}

#[derive(Debug)]
pub struct Plan {
    pub entries: Vec<Entry>,
    /// Top-level paths (what Explorer pastes).
    pub top_level: Vec<PathBuf>,
    pub skipped: Vec<String>,
    pub total_bytes: u64,
}

fn is_device_name(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or("");
    const N: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
        "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    N.iter().any(|n| stem.eq_ignore_ascii_case(n))
}

/// Validate one path component. Rejects traversal, separators, drive specs,
/// reserved characters/devices, control characters and trailing dot/space.
pub fn sanitize_component(c: &str) -> Option<&str> {
    if c.is_empty() || c == "." || c == ".." || c.len() > 255 {
        return None;
    }
    if c.chars().any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')) {
        return None;
    }
    if c.ends_with('.') || c.ends_with(' ') || is_device_name(c) {
        return None;
    }
    Some(c)
}

fn safe_join(root: &Path, relative: Option<&str>, name: &str) -> Option<PathBuf> {
    let mut p = root.to_path_buf();
    if let Some(rel) = relative {
        for comp in rel.split('\\').filter(|c| !c.is_empty()) {
            p.push(sanitize_component(comp)?);
        }
    }
    // `name` may itself carry directories on some clients.
    for comp in name.split('\\') {
        p.push(sanitize_component(comp)?);
    }
    Some(p)
}

pub fn plan(files: &[FileDescriptor], root: &Path, limits: &Limits) -> Result<Plan, String> {
    if files.len() > limits.max_files {
        return Err(format!("{} files exceeds the limit of {}", files.len(), limits.max_files));
    }
    let mut total = 0u64;
    let mut entries = Vec::new();
    let mut top = Vec::<PathBuf>::new();
    let mut skipped = Vec::new();
    for (index, d) in files.iter().enumerate() {
        let Some(path) = safe_join(root, d.relative_path.as_deref(), &d.name) else {
            skipped.push(d.name.clone());
            continue;
        };
        // The first component under root identifies the paste item.
        if let Some(first) = path.strip_prefix(root).ok().and_then(|r| r.components().next()) {
            let t = root.join(first);
            if !top.contains(&t) {
                top.push(t);
            }
        }
        let is_dir = d.attributes.is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
        if is_dir {
            entries.push(Entry::Dir { path });
        } else {
            let size = d.file_size.unwrap_or(0);
            total = total.saturating_add(size);
            if total > limits.max_total_bytes {
                return Err(format!(
                    "transfer of {} MiB exceeds the limit of {} MiB",
                    total / (1 << 20),
                    limits.max_total_bytes / (1 << 20)
                ));
            }
            entries.push(Entry::File { index, path, size });
        }
    }
    Ok(Plan { entries, top_level: top, skipped, total_bytes: total })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str, rel: Option<&str>, size: u64) -> FileDescriptor {
        let mut d = FileDescriptor::new(name).with_file_size(size);
        if let Some(r) = rel {
            d = d.with_relative_path(r);
        }
        d
    }

    #[test]
    fn rejects_traversal_and_bad_names() {
        for bad in ["..", ".", "", "a/b", "a\\b", "C:", "x*y", "con", "NUL.txt", "trail.", "sp ", "bell\u{7}"] {
            assert!(sanitize_component(bad).is_none(), "{bad:?}");
        }
        for good in ["report.pdf", "my file (1).txt", "データ.txt", ".gitignore"] {
            assert!(sanitize_component(good).is_some(), "{good:?}");
        }
    }

    #[test]
    fn plan_confines_to_root() {
        let root = Path::new("/dl/x");
        let files = vec![
            f("a.txt", None, 10),
            f("evil.txt", Some("..\\..\\windows"), 5),
            f("..\\boot.ini", None, 5),
            f("ok.txt", Some("sub\\deep"), 7),
        ];
        let p = plan(&files, root, &Limits::default()).unwrap();
        assert_eq!(p.skipped.len(), 2);
        assert_eq!(p.entries.len(), 2);
        assert_eq!(p.total_bytes, 17);
        for e in &p.entries {
            if let Entry::File { path, .. } = e {
                assert!(path.starts_with(root));
            }
        }
        assert_eq!(p.top_level, vec![root.join("a.txt"), root.join("sub")]);
    }

    #[test]
    fn enforces_limits() {
        let root = Path::new("/dl");
        let big = vec![f("a", None, 600), f("b", None, 600)];
        let lim = Limits { max_total_bytes: 1000, max_files: 5 };
        assert!(plan(&big, root, &lim).is_err());
        let many: Vec<_> = (0..6).map(|i| f(&format!("f{i}"), None, 1)).collect();
        assert!(plan(&many, root, &lim).is_err());
    }
}
