//! Ports (spec 4): where files come from. The core does no I/O: a program supplies a [`DocumentSource`]; knobly
//! ships [`memory_source`] and, in [`crate::files`], a source over the file system.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, RwLock};

/// What a source is told when it resolves a spec: the resolved path of the file that names it (empty for the root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadContext {
    parent_path: String,
}

impl LoadContext {
    /// A context from the parent's resolved path.
    pub fn new(parent_path: impl Into<String>) -> Self {
        LoadContext {
            parent_path: parent_path.into(),
        }
    }
    /// The resolved path of the file whose line names the spec; empty for the root file.
    pub fn parent_path(&self) -> &str {
        &self.parent_path
    }
}

/// A failure of a source or an extension that is not one of knobly's errors: its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortError(pub String);

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PortError {}

impl From<String> for PortError {
    fn from(s: String) -> Self {
        PortError(s)
    }
}

impl From<&str> for PortError {
    fn from(s: &str) -> Self {
        PortError(s.to_string())
    }
}

/// Where files come from (spec 4.1): `resolve` turns a spec (the root path, or an include's path or glob) into
/// resolved paths, `read` reads one.
pub trait DocumentSource: Send + Sync {
    /// The resolved paths a spec names, seen from the file that names it: none when nothing matches. A glob's paths
    /// in any order (knobly sorts them).
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError>;
    /// One resolved path's text.
    fn read(&self, resolved_path: &str) -> Result<String, PortError>;
}

/// The files of a memory source or writer: path to text, shared and read live.
pub type Files = Arc<RwLock<BTreeMap<String, String>>>;

/// A source over files in memory, by path (spec 4.3): a spec resolves against its parent's directory, `..` and `.`
/// collapsed; a glob (`*`, `?`) matches the files of one directory. Reads the map live.
pub fn memory_source(files: Files) -> Arc<dyn DocumentSource> {
    Arc::new(MemorySource { files })
}

struct MemorySource {
    files: Files,
}

impl DocumentSource for MemorySource {
    fn resolve(&self, spec: &str, context: &LoadContext) -> Result<Vec<String>, PortError> {
        let path = join(context.parent_path(), spec);
        let files = self.files.read().unwrap_or_else(|e| e.into_inner());
        if !has_glob(&path) {
            return Ok(if files.contains_key(&path) {
                vec![path]
            } else {
                Vec::new()
            });
        }
        let directory = directory_of(&path);
        let pattern = &path[directory.len()..];
        Ok(files
            .keys()
            .filter(|key| {
                directory_of(key) == directory && glob_match(pattern, &key[directory.len()..])
            })
            .cloned()
            .collect())
    }

    fn read(&self, resolved_path: &str) -> Result<String, PortError> {
        self.files
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(resolved_path)
            .cloned()
            .ok_or_else(|| PortError(format!("no such file: {resolved_path}")))
    }
}

/// The directory part of a path, with its trailing '/'; empty when it has none.
pub(crate) fn directory_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..=i],
        None => "",
    }
}

/// A path with `.` and empty segments dropped and `..` collapsed where it can be.
pub(crate) fn normalize(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        if segment == ".." && out.last().is_some_and(|s| *s != "..") {
            out.pop();
        } else if !segment.is_empty() && segment != "." {
            out.push(segment);
        }
    }
    let lead = if path.starts_with('/') { "/" } else { "" };
    format!("{lead}{}", out.join("/"))
}

/// A spec seen from its parent: an absolute spec as it is, else beside the parent, normalized.
pub(crate) fn join(parent_path: &str, spec: &str) -> String {
    if spec.starts_with('/') {
        return normalize(spec);
    }
    normalize(&format!("{}{}", directory_of(parent_path), spec))
}

/// Whether a spec is a glob: it holds `*` or `?`.
pub(crate) fn has_glob(spec: &str) -> bool {
    spec.contains(['*', '?'])
}

/// Whether a name matches a glob of `*` (any run of characters) and `?` (one character).
pub(crate) fn glob_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<usize> = None;
    let mut resume = 0;
    while ni < n.len() {
        if pi < p.len() && p[pi] == '*' {
            pi += 1;
            star = Some(pi);
            resume = ni;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if let Some(s) = star {
            pi = s;
            resume += 1;
            ni = resume;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
