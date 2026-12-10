//! Path rules for the workspace API.
//!
//! The HTTP API never accepts a host path. Callers name files with relative
//! paths that are resolved against a fresh per-run directory. Absolute paths,
//! drive prefixes, UNC paths, `..`, alternate data streams and Windows device
//! names are rejected before touching the filesystem.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// A path string suitable for JavaScript or a `file://` URL, without a Windows
/// verbatim prefix. `\\?\C:\...` becomes `C:\...`; `\\?\UNC\server\share`
/// becomes `\\server\share`.
pub fn plain_path_string(path: &Path) -> String {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\")
            .unwrap_or(text.as_ref())
            .to_owned()
    }
}

/// Strip a verbatim prefix from a real path. The target is unchanged apart
/// from the prefix; this keeps Node's `createRequire` and `file://` URLs valid.
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// A rejected caller path.
#[derive(Debug, thiserror::Error)]
pub enum PathError {
    #[error("path must not be empty")]
    Empty,
    #[error("path must be relative: {0:?}")]
    Absolute(String),
    #[error("path must not contain `..`: {0:?}")]
    Parent(String),
    #[error("path must not contain a colon (drive or stream): {0:?}")]
    Colon(String),
    #[error("path must not contain a backslash; use `/` separators: {0:?}")]
    Backslash(String),
    #[error("path component is not portable: {0:?}")]
    Component(String),
    #[error("path is too long")]
    TooLong,
    #[error("path escapes the run directory: {0:?}")]
    Escape(String),
    #[error("path is a symbolic link: {0:?}")]
    Symlink(String),
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
}

/// Validate a caller-supplied relative path and return it as a `PathBuf`.
pub fn relative_path(raw: &str) -> Result<PathBuf, PathError> {
    if raw.is_empty() {
        return Err(PathError::Empty);
    }
    if raw.len() > 1024 {
        return Err(PathError::TooLong);
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(PathError::Absolute(raw.to_owned()));
    }
    if raw.contains('\\') {
        return Err(PathError::Backslash(raw.to_owned()));
    }
    if raw.contains(':') {
        return Err(PathError::Colon(raw.to_owned()));
    }
    if raw.chars().any(|ch| ch.is_control()) {
        return Err(PathError::Component(raw.to_owned()));
    }
    // A trailing slash is harmless for a directory target; strip exactly one.
    let raw = raw.strip_suffix('/').unwrap_or(raw);
    if raw.is_empty() {
        return Err(PathError::Empty);
    }
    let mut out = PathBuf::new();
    let mut components = 0_usize;
    for part in raw.split('/') {
        if part.is_empty() {
            return Err(PathError::Component(format!(
                "{raw:?} has an empty component"
            )));
        }
        if part == "." || part == ".." {
            return Err(PathError::Parent(raw.to_owned()));
        }
        if part.len() > 255 {
            return Err(PathError::TooLong);
        }
        if part.ends_with('.') || part.ends_with(' ') {
            return Err(PathError::Component(format!(
                "{part:?} ends with a dot or space"
            )));
        }
        if part
            .chars()
            .any(|ch| matches!(ch, '*' | '?' | '<' | '>' | '|' | '"'))
        {
            return Err(PathError::Component(format!(
                "{part:?} contains a character that is not portable"
            )));
        }
        if is_windows_device(part) {
            return Err(PathError::Component(format!(
                "{part:?} is a Windows device name"
            )));
        }
        components += 1;
        out.push(part);
    }
    if components == 0 || components > 256 {
        return Err(PathError::TooLong);
    }
    Ok(out)
}

fn is_windows_device(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part);
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit())
}

/// Render a relative path with `/` separators, if every component is UTF-8.
pub fn display_relative(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Write `bytes` to `root/relative`, creating parents one component at a time.
///
/// Each existing component is checked with `symlink_metadata`, so a symlink
/// planted in the workspace cannot redirect the write outside `root`.
pub fn create_file_within(
    root: &Path,
    relative: &Path,
    bytes: &[u8],
) -> Result<PathBuf, PathError> {
    let mut current = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        let Component::Normal(part) = *component else {
            return Err(PathError::Component(relative.display().to_string()));
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(PathError::Symlink(current.display().to_string()));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(PathError::Io {
                    path: current.display().to_string(),
                    source: io::Error::new(io::ErrorKind::NotADirectory, "not a directory"),
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| PathError::Io {
                    path: current.display().to_string(),
                    source,
                })?;
            }
            Err(source) => {
                return Err(PathError::Io {
                    path: current.display().to_string(),
                    source,
                });
            }
        }
    }
    let target = root.join(relative);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        return Err(PathError::Symlink(target.display().to_string()));
    }
    fs::write(&target, bytes).map_err(|source| PathError::Io {
        path: target.display().to_string(),
        source,
    })?;
    Ok(target)
}

/// Files collected from one workspace run.
#[derive(Debug, Default)]
pub struct Collected {
    pub files: Vec<(String, Vec<u8>)>,
    pub missing: Vec<String>,
    pub skipped: Vec<String>,
}

/// Read declared outputs from `root`.
///
/// Symlinks are never followed. `max_file` and `max_total` bound what is read
/// into memory; files over either limit are reported in `skipped`.
pub fn collect_outputs(
    root: &Path,
    outputs: &[String],
    max_file: u64,
    max_total: u64,
) -> io::Result<Collected> {
    let mut collected = Collected::default();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut total = 0_u64;
    for raw in outputs {
        let relative = relative_path(raw)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        let target = root.join(&relative);
        if has_symlink_ancestor(root, &relative)? {
            collected.skipped.push(raw.clone());
            continue;
        }
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                collected.missing.push(raw.clone());
                continue;
            }
            Err(err) => return Err(err),
        };
        if meta.file_type().is_symlink() {
            collected.skipped.push(raw.clone());
            continue;
        }
        if meta.is_file() {
            add_file(
                root,
                &target,
                max_file,
                max_total,
                &mut total,
                &mut seen,
                &mut collected,
            )?;
            continue;
        }
        if !meta.is_dir() {
            collected.skipped.push(raw.clone());
            continue;
        }
        for entry in walkdir::WalkDir::new(&target)
            .follow_links(false)
            .sort_by_file_name()
        {
            let entry = entry.map_err(io::Error::other)?;
            let file_type = entry.file_type();
            if file_type.is_symlink() {
                collected
                    .skipped
                    .push(describe(root, entry.path()).unwrap_or_else(|| raw.clone()));
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            add_file(
                root,
                entry.path(),
                max_file,
                max_total,
                &mut total,
                &mut seen,
                &mut collected,
            )?;
        }
    }
    Ok(collected)
}

fn describe(root: &Path, path: &Path) -> Option<String> {
    display_relative(path.strip_prefix(root).ok()?)
}

/// Whether any parent component of `relative` under `root` is a symlink.
/// `symlink_metadata` follows intermediate components, so a declared output
/// such as `link/secret` could otherwise escape the workspace.
fn has_symlink_ancestor(root: &Path, relative: &Path) -> io::Result<bool> {
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        let Component::Normal(part) = *component else {
            return Ok(true);
        };
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Ok(true),
            Ok(meta) if !meta.is_dir() => return Ok(true),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
    }
    Ok(false)
}

fn add_file(
    root: &Path,
    path: &Path,
    max_file: u64,
    max_total: u64,
    total: &mut u64,
    seen: &mut HashSet<PathBuf>,
    collected: &mut Collected,
) -> io::Result<()> {
    let relative = match path.strip_prefix(root) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => return Ok(()),
    };
    if has_symlink_ancestor(root, &relative)? {
        collected
            .skipped
            .push(describe(root, path).unwrap_or_else(|| relative.to_string_lossy().into_owned()));
        return Ok(());
    }
    if !seen.insert(relative.clone()) {
        return Ok(());
    }
    let display =
        describe(root, path).unwrap_or_else(|| relative.to_string_lossy().replace('\\', "/"));
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        collected.skipped.push(display);
        return Ok(());
    }
    let size = meta.len();
    if size > max_file || total.saturating_add(size) > max_total {
        collected.skipped.push(display);
        return Ok(());
    }
    let bytes = fs::read(path)?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size > max_file || total.saturating_add(size) > max_total {
        collected.skipped.push(display);
        return Ok(());
    }
    *total += size;
    collected.files.push((display, bytes));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_relative_paths() {
        assert_eq!(
            relative_path("out/shot.png").ok(),
            Some(PathBuf::from("out/shot.png"))
        );
        assert_eq!(relative_path("out/").ok(), Some(PathBuf::from("out")));
        assert!(relative_path("./x").is_err());
        assert!(relative_path("a/./b").is_err());
    }

    #[test]
    fn rejects_traversal_and_host_paths() {
        for bad in [
            "",
            "/etc/passwd",
            "\\windows\\system32",
            "C:/Windows",
            "c:stream",
            "\\\\server\\share\\x",
            "../x",
            "a/../../b",
            "a//b",
            "a\\b",
            "CON",
            "com1.txt",
            "trailing.",
            "trailing ",
            "bad*name",
        ] {
            assert!(relative_path(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn writes_inside_the_workspace_and_rejects_symlink_parents()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let target = create_file_within(root, Path::new("a/b/c.txt"), b"hi")?;
        assert_eq!(fs::read(target)?, b"hi");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/", root.join("escape"))?;
            let err = create_file_within(root, Path::new("escape/x.txt"), b"no");
            assert!(matches!(err, Err(PathError::Symlink(_))), "{err:?}");
        }
        Ok(())
    }

    #[test]
    fn collects_only_declared_outputs_and_skips_links() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("out/nested"))?;
        fs::write(root.join("out/a.txt"), b"a")?;
        fs::write(root.join("out/nested/b.txt"), b"b")?;
        fs::write(root.join("secret.txt"), b"s")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", root.join("out/link"))?;

        let collected = collect_outputs(root, &["out".to_owned()], 100, 100)?;
        let mut names: Vec<&str> = collected
            .files
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, vec!["out/a.txt", "out/nested/b.txt"]);
        assert!(!names.contains(&"secret.txt"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_outputs_through_a_symlinked_directory() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        std::os::unix::fs::symlink("/etc", root.join("link"))?;
        let collected = collect_outputs(root, &["link/passwd".to_owned()], 100, 100)?;
        assert!(collected.files.is_empty());
        assert_eq!(collected.skipped, vec!["link/passwd"]);
        Ok(())
    }

    #[test]
    fn reports_missing_outputs() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let collected = collect_outputs(temp.path(), &["nope.txt".to_owned()], 10, 10)?;
        assert_eq!(collected.missing, vec!["nope.txt"]);
        Ok(())
    }
}
