use std::{
    collections::BTreeMap,
    error::Error,
    ffi::{OsStr, OsString},
    fmt, fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use ignore::WalkBuilder;

use crate::{
    Entry, Manifest, OutputPath,
    names::{on_disk_path, same_name},
    output_paths,
};

/// The result of resolving a manifest against a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTree {
    /// The directory against which the manifest was resolved.
    pub root: PathBuf,
    /// The selected filesystem entries below [`Self::root`].
    pub entries: Vec<ResolvedEntry>,
}

/// A selected filesystem entry and any selected children below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEntry {
    /// The full path to this entry.
    pub path: PathBuf,
    /// The kind of filesystem entry that was found.
    pub kind: ResolvedEntryKind,
    /// Selected children. This is empty for files and unexpanded directories.
    pub children: Vec<ResolvedEntry>,
}

/// The kind of a resolved filesystem entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

/// One root of a manifest resolved with [`resolve_manifest_roots`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoot {
    /// The entries selected below this root.
    pub tree: ResolvedTree,
    directives: Manifest,
    recursive_depth: Option<usize>,
}

impl ResolvedRoot {
    /// Select output paths from this root. See [`output_paths`].
    pub fn output_paths(&self, short: bool) -> Vec<OutputPath> {
        output_paths(&self.tree, &self.directives, self.recursive_depth, short)
    }
}

struct PendingEntry {
    path: PathBuf,
    kind: ResolvedEntryKind,
    children: PendingEntries,
}

type PendingEntries = BTreeMap<OsString, PendingEntry>;

impl PendingEntry {
    fn into_resolved(self) -> ResolvedEntry {
        ResolvedEntry {
            path: self.path,
            kind: self.kind,
            children: self
                .children
                .into_values()
                .map(Self::into_resolved)
                .collect(),
        }
    }
}

/// An error encountered while resolving a manifest against the filesystem.
#[derive(Debug)]
pub enum ResolveError {
    InvalidManifestPath {
        path: String,
    },
    /// A drive block was used on a system without drive letters.
    UnsupportedDrive {
        path: String,
    },
    ReadDirectory {
        path: PathBuf,
        source: io::Error,
    },
    ReadMetadata {
        path: PathBuf,
        source: io::Error,
    },
    WalkDirectory {
        path: PathBuf,
        source: ignore::Error,
    },
}

impl fmt::Display for ResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidManifestPath { path } if drive_root(path).is_some() => write!(
                formatter,
                "drive {path:?} is only allowed as a top-level block, and only when drives are enabled"
            ),
            Self::UnsupportedDrive { path } => {
                write!(formatter, "drive {path:?} can only be resolved on Windows")
            }
            Self::InvalidManifestPath { path } => write!(
                formatter,
                "manifest path {path:?} must be relative and must not contain `..`"
            ),
            Self::ReadDirectory { path, source } => {
                write!(
                    formatter,
                    "could not read directory {}: {source}",
                    path.display()
                )
            }
            Self::ReadMetadata { path, source } => {
                write!(formatter, "could not inspect {}: {source}", path.display())
            }
            Self::WalkDirectory { path, source } => {
                write!(formatter, "could not walk {}: {source}", path.display())
            }
        }
    }
}

impl Error for ResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidManifestPath { .. } | Self::UnsupportedDrive { .. } => None,
            Self::ReadDirectory { source, .. } | Self::ReadMetadata { source, .. } => Some(source),
            Self::WalkDirectory { source, .. } => Some(source),
        }
    }
}

/// Resolve a parsed manifest against `root`.
///
/// Literal paths that do not exist are omitted. `recursive_depth` limits how
/// many levels each `**` or `***` directive traverses; `None` permits
/// unlimited traversal. `**` respects Git ignore rules, while `***` includes
/// ignored paths. Symbolic links are selected but are never followed.
pub fn resolve_manifest(
    manifest: &Manifest,
    root: impl AsRef<Path>,
    recursive_depth: Option<usize>,
) -> Result<ResolvedTree, ResolveError> {
    let root = root.as_ref().to_path_buf();
    let entries = resolve_entries(&root, &manifest.entries, recursive_depth)?;

    Ok(ResolvedTree {
        root,
        entries: entries
            .into_values()
            .map(PendingEntry::into_resolved)
            .collect(),
    })
}

/// Resolve a parsed manifest against `root` and, optionally, Windows drives.
///
/// With `allow_drives`, top-level blocks named after a drive root, such as
/// `C:/` or `D:\`, are resolved against that drive. Each drive becomes its own
/// root, in order of first appearance; blocks naming the same drive are merged.
/// Drives that do not exist are omitted, like any other missing path. The
/// remaining directives are resolved against `root`, which comes first and is
/// omitted when the manifest contains only drive blocks.
///
/// Without `allow_drives`, the result is the single root that
/// [`resolve_manifest`] produces.
pub fn resolve_manifest_roots(
    manifest: &Manifest,
    root: impl AsRef<Path>,
    recursive_depth: Option<usize>,
    allow_drives: bool,
) -> Result<Vec<ResolvedRoot>, ResolveError> {
    let mut relative = Vec::new();
    let mut drives: Vec<(PathBuf, Vec<&[Entry]>)> = Vec::new();
    for directive in &manifest.entries {
        if allow_drives
            && let Entry::Descend { path, entries } = directive
            && let Some(drive) = drive_root(path)
        {
            if !cfg!(windows) {
                return Err(ResolveError::UnsupportedDrive { path: path.clone() });
            }
            match drives.iter_mut().find(|(existing, _)| *existing == drive) {
                Some((_, blocks)) => blocks.push(entries),
                None => drives.push((drive, vec![entries])),
            }
        } else {
            relative.push(directive.clone());
        }
    }

    let mut roots = Vec::new();
    if drives.is_empty() || !relative.is_empty() {
        let directives = Manifest { entries: relative };
        roots.push(ResolvedRoot {
            tree: resolve_manifest(&directives, root, recursive_depth)?,
            directives,
            recursive_depth,
        });
    }
    for (drive, blocks) in drives {
        if entry_kind_if_present(&drive)?.is_none() {
            continue;
        }
        // Blocks are resolved separately so that the exclusions of one do not
        // apply to another.
        let mut resolved = BTreeMap::new();
        for entries in &blocks {
            merge_entries(
                &mut resolved,
                resolve_entries(&drive, entries, recursive_depth)?,
            );
        }
        roots.push(ResolvedRoot {
            tree: ResolvedTree {
                root: drive,
                entries: resolved
                    .into_values()
                    .map(PendingEntry::into_resolved)
                    .collect(),
            },
            // The empty path keeps each block's directives relative to the drive.
            directives: Manifest {
                entries: blocks
                    .into_iter()
                    .map(|entries| Entry::Descend {
                        path: String::new(),
                        entries: entries.to_vec(),
                    })
                    .collect(),
            },
            recursive_depth,
        });
    }

    Ok(roots)
}

/// Return the normalized root for a path that names exactly one drive.
///
/// A bare `C:` is not accepted: Windows resolves it against the current
/// directory of that drive.
fn drive_root(path: &str) -> Option<PathBuf> {
    match path.as_bytes() {
        [letter, b':', b'/' | b'\\'] if letter.is_ascii_alphabetic() => Some(PathBuf::from(
            format!("{}:\\", char::from(letter.to_ascii_uppercase())),
        )),
        _ => None,
    }
}

fn resolve_entries(
    directory: &Path,
    directives: &[Entry],
    recursive_depth: Option<usize>,
) -> Result<PendingEntries, ResolveError> {
    let exclusions = directives
        .iter()
        .filter_map(|entry| match entry {
            Entry::Exclude { path } => Some(validate_relative_path(path)),
            _ => None,
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut resolved = BTreeMap::new();

    for directive in directives {
        match directive {
            Entry::Include { path } => {
                let relative = on_disk_path(directory, &validate_relative_path(path)?);
                if !is_excluded(&relative, &exclusions) {
                    insert_literal(&mut resolved, directory, &relative, None)?;
                }
            }
            Entry::Exclude { .. } => {}
            Entry::IncludeChildren => {
                for (name, entry) in read_children(directory)? {
                    let relative = Path::new(&name);
                    if !is_excluded(relative, &exclusions) {
                        merge_entry(&mut resolved, name, entry);
                    }
                }
            }
            Entry::IncludeRecursive => {
                if recursive_depth != Some(0) {
                    for (name, entry) in
                        resolve_recursive_git_aware(directory, recursive_depth, &exclusions)?
                    {
                        merge_entry(&mut resolved, name, entry);
                    }
                }
            }
            Entry::IncludeRecursiveAll => {
                if recursive_depth != Some(0) {
                    for (name, entry) in resolve_recursive(
                        directory,
                        Path::new(""),
                        1,
                        recursive_depth,
                        &exclusions,
                    )? {
                        merge_entry(&mut resolved, name, entry);
                    }
                }
            }
            Entry::Descend { path, entries } => {
                let relative = on_disk_path(directory, &validate_relative_path(path)?);
                if is_excluded(&relative, &exclusions) {
                    continue;
                }

                let full_path = directory.join(&relative);
                let Some(kind) = entry_kind_if_present(&full_path)? else {
                    continue;
                };
                if kind != ResolvedEntryKind::Directory {
                    continue;
                }

                let children = resolve_entries(&full_path, entries, recursive_depth)?;
                insert_literal(&mut resolved, directory, &relative, Some(children))?;
            }
        }
    }

    Ok(resolved)
}

fn resolve_recursive_git_aware(
    directory: &Path,
    max_depth: Option<usize>,
    exclusions: &[PathBuf],
) -> Result<PendingEntries, ResolveError> {
    // The repository root must be located independently of the nearest
    // `.gitignore`: a subdirectory with its own `.gitignore` is still inside
    // the repository, so global and `info/exclude` rules continue to apply.
    if let Some(repository_root) = find_git_repository_root(directory) {
        return resolve_recursive_with_git_ignores(
            directory,
            Some(&repository_root),
            Path::new(""),
            max_depth,
            exclusions,
        );
    }
    if has_git_ignore_ancestor(directory) {
        return resolve_recursive_with_git_ignores(
            directory,
            None,
            Path::new(""),
            max_depth,
            exclusions,
        );
    }

    resolve_recursive_outside_git_repository(directory, Path::new(""), 1, max_depth, exclusions)
}

fn resolve_recursive_outside_git_repository(
    directory: &Path,
    relative_directory: &Path,
    level: usize,
    max_depth: Option<usize>,
    exclusions: &[PathBuf],
) -> Result<PendingEntries, ResolveError> {
    let mut resolved = BTreeMap::new();

    for (name, mut entry) in read_children(directory)? {
        let relative = relative_directory.join(&name);
        if is_excluded(&relative, exclusions) {
            continue;
        }

        if entry.kind == ResolvedEntryKind::Directory && max_depth.is_none_or(|depth| level < depth)
        {
            let remaining_depth = max_depth.map(|depth| depth - level);
            entry.children = if is_git_repository_root(&entry.path) {
                resolve_recursive_with_git_ignores(
                    &entry.path,
                    Some(&entry.path),
                    &relative,
                    remaining_depth,
                    exclusions,
                )?
            } else if has_git_ignore_file(&entry.path) {
                resolve_recursive_with_git_ignores(
                    &entry.path,
                    None,
                    &relative,
                    remaining_depth,
                    exclusions,
                )?
            } else {
                resolve_recursive_outside_git_repository(
                    &entry.path,
                    &relative,
                    level + 1,
                    max_depth,
                    exclusions,
                )?
            };
        }
        resolved.insert(name, entry);
    }

    Ok(resolved)
}

/// Walk `directory` while honoring Git ignore rules.
///
/// With a `repository_root`, `.gitignore`, `.git/info/exclude`, and global
/// ignore rules all apply. Without one, only `.gitignore` files apply, and any
/// nested repository is resolved separately so it receives full repository
/// rules instead of inheriting the outer directory's `.gitignore` files.
fn resolve_recursive_with_git_ignores(
    directory: &Path,
    repository_root: Option<&Path>,
    relative_prefix: &Path,
    max_depth: Option<usize>,
    exclusions: &[PathBuf],
) -> Result<PendingEntries, ResolveError> {
    let is_repository = repository_root.is_some();
    let filter_root = directory.to_path_buf();
    let filter_prefix = relative_prefix.to_path_buf();
    let filter_exclusions = exclusions.to_vec();
    let nested_repositories = Arc::new(Mutex::new(Vec::new()));
    let filter_nested_repositories = Arc::clone(&nested_repositories);
    let mut walker = WalkBuilder::new(directory);
    walker
        .standard_filters(false)
        .parents(true)
        .git_ignore(true)
        .git_global(is_repository)
        .git_exclude(is_repository)
        .require_git(is_repository)
        .follow_links(false)
        .max_depth(max_depth)
        .current_dir(repository_root.unwrap_or(directory))
        .sort_by_file_name(OsStr::cmp)
        .filter_entry(move |entry| {
            let relative = entry
                .path()
                .strip_prefix(&filter_root)
                .unwrap_or(entry.path());
            if relative.as_os_str().is_empty() {
                return true;
            }
            if entry.file_name() == OsStr::new(".git") {
                return false;
            }
            if !filter_exclusions.is_empty()
                && is_excluded(&filter_prefix.join(relative), &filter_exclusions)
            {
                return false;
            }
            if !is_repository
                && entry
                    .file_type()
                    .is_some_and(|file_type| file_type.is_dir())
                && is_git_repository_root(entry.path())
            {
                filter_nested_repositories
                    .lock()
                    .expect("the nested repository list is never poisoned")
                    .push((relative.to_path_buf(), entry.depth()));
                return false;
            }
            true
        });

    let mut resolved = BTreeMap::new();
    for result in walker.build() {
        let entry = result.map_err(|source| ResolveError::WalkDirectory {
            path: directory.to_path_buf(),
            source,
        })?;
        if let Some(source) = entry.error() {
            return Err(ResolveError::WalkDirectory {
                path: entry.path().to_path_buf(),
                source: source.clone(),
            });
        }
        let relative = entry
            .path()
            .strip_prefix(directory)
            .expect("walked entries are always below the recursive root");
        if relative.as_os_str().is_empty() {
            continue;
        }
        let kind = kind_from_file_type(
            entry
                .file_type()
                .expect("walked filesystem entries always have a file type"),
        );
        insert_walked_entry(
            &mut resolved,
            relative,
            entry.path().to_path_buf(),
            kind,
            BTreeMap::new(),
        );
    }

    let nested_repositories = std::mem::take(
        &mut *nested_repositories
            .lock()
            .expect("the nested repository list is never poisoned"),
    );
    for (relative, depth) in nested_repositories {
        let path = directory.join(&relative);
        let remaining_depth = max_depth.map(|max_depth| max_depth - depth);
        let children = if remaining_depth == Some(0) {
            BTreeMap::new()
        } else {
            resolve_recursive_with_git_ignores(
                &path,
                Some(&path),
                &relative_prefix.join(&relative),
                remaining_depth,
                exclusions,
            )?
        };
        insert_walked_entry(
            &mut resolved,
            &relative,
            path,
            ResolvedEntryKind::Directory,
            children,
        );
    }

    Ok(resolved)
}

fn find_git_repository_root(directory: &Path) -> Option<PathBuf> {
    directory
        .ancestors()
        .find(|ancestor| is_git_repository_root(ancestor))
        .map(Path::to_path_buf)
}

fn has_git_ignore_ancestor(directory: &Path) -> bool {
    directory.ancestors().any(has_git_ignore_file)
}

fn has_git_ignore_file(directory: &Path) -> bool {
    directory.join(".gitignore").is_file()
}

fn is_git_repository_root(directory: &Path) -> bool {
    directory.join(".git").exists()
}

fn resolve_recursive(
    directory: &Path,
    relative_directory: &Path,
    level: usize,
    max_depth: Option<usize>,
    exclusions: &[PathBuf],
) -> Result<PendingEntries, ResolveError> {
    let mut resolved = BTreeMap::new();

    for (name, mut entry) in read_children(directory)? {
        let relative = relative_directory.join(&name);
        if is_excluded(&relative, exclusions) {
            continue;
        }

        if entry.kind == ResolvedEntryKind::Directory && max_depth.is_none_or(|depth| level < depth)
        {
            entry.children =
                resolve_recursive(&entry.path, &relative, level + 1, max_depth, exclusions)?;
        }
        resolved.insert(name, entry);
    }

    Ok(resolved)
}

fn read_children(directory: &Path) -> Result<PendingEntries, ResolveError> {
    let children = fs::read_dir(directory).map_err(|source| ResolveError::ReadDirectory {
        path: directory.to_path_buf(),
        source,
    })?;
    let mut resolved = BTreeMap::new();

    for child in children {
        let child = child.map_err(|source| ResolveError::ReadDirectory {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = child.path();
        let file_type = child
            .file_type()
            .map_err(|source| ResolveError::ReadMetadata {
                path: path.clone(),
                source,
            })?;
        let kind = kind_from_file_type(file_type);
        let name = child.file_name();
        resolved.insert(
            name,
            PendingEntry {
                path,
                kind,
                children: BTreeMap::new(),
            },
        );
    }

    Ok(resolved)
}

fn insert_literal(
    entries: &mut PendingEntries,
    directory: &Path,
    relative: &Path,
    final_children: Option<PendingEntries>,
) -> Result<(), ResolveError> {
    let components = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            Component::CurDir => None,
            _ => unreachable!("manifest paths are validated before insertion"),
        })
        .collect::<Vec<_>>();
    insert_literal_components(entries, directory, &components, final_children)
}

fn insert_literal_components(
    entries: &mut PendingEntries,
    directory: &Path,
    components: &[OsString],
    final_children: Option<PendingEntries>,
) -> Result<(), ResolveError> {
    let Some((name, remaining)) = components.split_first() else {
        return Ok(());
    };
    let path = directory.join(name);
    let Some(kind) = entry_kind_if_present(&path)? else {
        return Ok(());
    };
    let entry = entries.entry(name.clone()).or_insert_with(|| PendingEntry {
        path: path.clone(),
        kind,
        children: BTreeMap::new(),
    });

    if remaining.is_empty() {
        if let Some(children) = final_children {
            merge_entries(&mut entry.children, children);
        }
        return Ok(());
    }
    if kind != ResolvedEntryKind::Directory {
        return Ok(());
    }

    insert_literal_components(&mut entry.children, &path, remaining, final_children)
}

fn insert_walked_entry(
    entries: &mut PendingEntries,
    relative: &Path,
    path: PathBuf,
    kind: ResolvedEntryKind,
    children_of_entry: PendingEntries,
) {
    let components = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            Component::CurDir => None,
            _ => unreachable!("walked entries are below the recursive root"),
        })
        .collect::<Vec<_>>();
    let Some((name, parents)) = components.split_last() else {
        return;
    };
    let mut children = entries;
    for parent in parents {
        children = &mut children
            .get_mut(*parent)
            .expect("directory walkers visit parents before their children")
            .children;
    }
    children.insert(
        (*name).to_os_string(),
        PendingEntry {
            path,
            kind,
            children: children_of_entry,
        },
    );
}

fn merge_entry(entries: &mut PendingEntries, name: OsString, entry: PendingEntry) {
    match entries.get_mut(&name) {
        Some(existing) => merge_entries(&mut existing.children, entry.children),
        None => {
            entries.insert(name, entry);
        }
    }
}

fn merge_entries(existing: &mut PendingEntries, additional: PendingEntries) {
    for (name, entry) in additional {
        merge_entry(existing, name, entry);
    }
}

fn entry_kind_if_present(path: &Path) -> Result<Option<ResolvedEntryKind>, ResolveError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(kind_from_file_type(metadata.file_type()))),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ResolveError::ReadMetadata {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn kind_from_file_type(file_type: fs::FileType) -> ResolvedEntryKind {
    if file_type.is_file() {
        ResolvedEntryKind::File
    } else if file_type.is_dir() {
        ResolvedEntryKind::Directory
    } else if file_type.is_symlink() {
        ResolvedEntryKind::Symlink
    } else {
        ResolvedEntryKind::Other
    }
}

fn validate_relative_path(path: &str) -> Result<PathBuf, ResolveError> {
    let mut normalized = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ResolveError::InvalidManifestPath {
                    path: path.to_owned(),
                });
            }
        }
    }

    (!normalized.as_os_str().is_empty())
        .then_some(normalized)
        .ok_or_else(|| ResolveError::InvalidManifestPath {
            path: path.to_owned(),
        })
}

fn is_excluded(path: &Path, exclusions: &[PathBuf]) -> bool {
    exclusions.iter().any(|excluded| {
        let mut components = path.components();
        excluded.components().all(|expected| {
            components
                .next()
                .is_some_and(|actual| same_name(actual.as_os_str(), expected.as_os_str()))
        })
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::parse_manifest;

    static NEXT_TEMP_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let unique = NEXT_TEMP_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("fsman-resolver-{}-{unique}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn create_file(&self, relative: &str) {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, "test").unwrap();
        }

        fn create_directory(&self, relative: &str) {
            fs::create_dir_all(self.0.join(relative)).unwrap();
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn relative_paths(tree: &ResolvedTree) -> Vec<PathBuf> {
        fn collect(root: &Path, entries: &[ResolvedEntry], paths: &mut Vec<PathBuf>) {
            for entry in entries {
                paths.push(entry.path.strip_prefix(root).unwrap().to_path_buf());
                collect(root, &entry.children, paths);
            }
        }

        let mut paths = Vec::new();
        collect(&tree.root, &tree.entries, &mut paths);
        paths
    }

    #[test]
    fn resolves_literals_children_and_exclusions() {
        let directory = TestDirectory::new();
        directory.create_file("literal.txt");
        directory.create_file("folder/keep.txt");
        directory.create_file("folder/skip.txt");
        let manifest =
            parse_manifest("literal.txt\nmissing.txt\nfolder {\n  *\n  !skip.txt\n}\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();

        assert_eq!(
            relative_paths(&tree),
            ["folder", "folder/keep.txt", "literal.txt"]
                .map(PathBuf::from)
                .to_vec()
        );
    }

    #[test]
    fn exclusions_match_case_like_the_platform() {
        let directory = TestDirectory::new();
        directory.create_directory(".git");
        directory.create_file("Folder/Cache/file.txt");
        directory.create_file("Folder/Cached.txt");
        directory.create_file("Folder/\u{c9}t\u{e9}.txt");

        for directive in ["*", "**", "***", "Cache\nCached.txt\n\u{c9}t\u{e9}.txt"] {
            let manifest = parse_manifest(&format!(
                "Folder {{\n{directive}\n!cache\n!\u{e9}T\u{c9}.TXT\n}}\n"
            ))
            .unwrap();
            let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();
            let paths = relative_paths(&tree);

            assert!(paths.contains(&PathBuf::from("Folder/Cached.txt")));
            for name in ["Folder/Cache", "Folder/\u{c9}t\u{e9}.txt"] {
                assert_eq!(
                    paths.contains(&PathBuf::from(name)),
                    !cfg!(windows),
                    "{name} with {directive:?}"
                );
            }
        }

        let manifest = parse_manifest("***\n!folder/CACHE\n").unwrap();
        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();
        assert_eq!(
            relative_paths(&tree).contains(&PathBuf::from("Folder/Cache/file.txt")),
            !cfg!(windows)
        );
    }

    #[cfg(windows)]
    #[test]
    fn includes_use_the_on_disk_spelling() {
        let directory = TestDirectory::new();
        directory.create_file("Folder/Nested/File.txt");

        for source in [
            "folder/NESTED/file.TXT\n",
            "folder {\n  nested {\n    *\n  }\n}\n***\n",
            "FOLDER/nested\nfolder {\n  **\n}\n*\n",
        ] {
            let tree =
                resolve_manifest(&parse_manifest(source).unwrap(), &directory.0, None).unwrap();
            let names = relative_paths(&tree)
                .iter()
                .map(|path| path.to_str().unwrap().replace('\\', "/"))
                .collect::<Vec<_>>();

            assert_eq!(
                names,
                ["Folder", "Folder/Nested", "Folder/Nested/File.txt"],
                "{source:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn short_output_ignores_the_case_of_manifest_paths() {
        let directory = TestDirectory::new();
        directory.create_file("Folder/Nested/one/file.txt");
        let manifest = parse_manifest("folder {\n  nested {\n    ***\n  }\n}\n").unwrap();

        for (depth, expected) in [(None, "Folder/Nested"), (Some(2), "Folder/Nested/one")] {
            let tree = resolve_manifest(&manifest, &directory.0, depth).unwrap();
            let paths = output_paths(&tree, &manifest, depth, true);

            assert_eq!(paths.len(), 1);
            assert_eq!(paths[0].path, directory.0.join(expected));
        }
    }

    #[test]
    fn limits_each_recursive_directive_to_the_requested_depth() {
        let directory = TestDirectory::new();
        directory.create_file("one/two/three/file.txt");
        let manifest = parse_manifest("***\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, Some(2)).unwrap();

        assert_eq!(
            relative_paths(&tree),
            ["one", "one/two"].map(PathBuf::from).to_vec()
        );
    }

    #[test]
    fn unlimited_recursion_visits_all_descendants() {
        let directory = TestDirectory::new();
        directory.create_file("one/two/three/file.txt");
        let manifest = parse_manifest("***\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();

        assert_eq!(
            relative_paths(&tree),
            ["one", "one/two", "one/two/three", "one/two/three/file.txt"]
                .map(PathBuf::from)
                .to_vec()
        );
    }

    #[test]
    fn overlapping_directives_merge_without_duplicates_or_lost_children() {
        let directory = TestDirectory::new();
        directory.create_file("folder/deep/file.txt");
        directory.create_file("folder/shallow.txt");
        let manifest = parse_manifest("folder/deep/file.txt\n***\nfolder {\n  *\n}\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();

        assert_eq!(
            relative_paths(&tree),
            [
                "folder",
                "folder/deep",
                "folder/deep/file.txt",
                "folder/shallow.txt",
            ]
            .map(PathBuf::from)
            .to_vec()
        );
    }

    #[test]
    fn git_aware_recursion_applies_gitignore_with_or_without_repository_metadata() {
        let directory = TestDirectory::new();
        directory.create_file("outside/.gitignore");
        fs::write(
            directory.0.join("outside/.gitignore"),
            "ignored.txt\nnode_modules\n",
        )
        .unwrap();
        directory.create_file("outside/ignored.txt");
        directory.create_file("outside/node_modules/package/index.js");
        directory.create_directory("repo/.git");
        directory.create_file("repo/.gitignore");
        fs::write(directory.0.join("repo/.gitignore"), "ignored.txt\n").unwrap();
        directory.create_file("repo/ignored.txt");
        directory.create_file("repo/keep.txt");
        let manifest = parse_manifest("**\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();

        assert_eq!(
            relative_paths(&tree),
            [
                "outside",
                "outside/.gitignore",
                "repo",
                "repo/.gitignore",
                "repo/keep.txt",
            ]
            .map(PathBuf::from)
            .to_vec()
        );
    }

    #[test]
    fn git_aware_recursion_in_subdirectory_with_gitignore_keeps_repository_ignores() {
        let directory = TestDirectory::new();
        directory.create_file(".git/info/exclude");
        fs::write(directory.0.join(".git/info/exclude"), "excluded.txt\n").unwrap();
        directory.create_file("sub/.gitignore");
        fs::write(directory.0.join("sub/.gitignore"), "ignored.txt\n").unwrap();
        directory.create_file("sub/excluded.txt");
        directory.create_file("sub/ignored.txt");
        directory.create_file("sub/keep.txt");

        let nested = resolve_manifest(
            &parse_manifest("sub {\n  **\n}\n").unwrap(),
            &directory.0,
            None,
        )
        .unwrap();
        assert_eq!(
            relative_paths(&nested),
            ["sub", "sub/.gitignore", "sub/keep.txt"]
                .map(PathBuf::from)
                .to_vec()
        );

        let rooted = resolve_manifest(
            &parse_manifest("**\n").unwrap(),
            directory.0.join("sub"),
            None,
        )
        .unwrap();
        assert_eq!(
            relative_paths(&rooted),
            [".gitignore", "keep.txt"].map(PathBuf::from).to_vec()
        );
    }

    #[test]
    fn git_aware_recursion_outside_repository_applies_nested_repository_ignores() {
        let directory = TestDirectory::new();
        directory.create_file("outside/.gitignore");
        fs::write(directory.0.join("outside/.gitignore"), "outer-only.txt\n").unwrap();
        directory.create_file("outside/repo/.git/info/exclude");
        fs::write(
            directory.0.join("outside/repo/.git/info/exclude"),
            "excluded.txt\n",
        )
        .unwrap();
        directory.create_file("outside/repo/excluded.txt");
        directory.create_file("outside/repo/keep.txt");
        directory.create_file("outside/repo/outer-only.txt");
        let manifest = parse_manifest("**\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();

        assert_eq!(
            relative_paths(&tree),
            [
                "outside",
                "outside/.gitignore",
                "outside/repo",
                "outside/repo/keep.txt",
                "outside/repo/outer-only.txt",
            ]
            .map(PathBuf::from)
            .to_vec()
        );

        let limited = resolve_manifest(&manifest, &directory.0, Some(2)).unwrap();

        assert_eq!(
            relative_paths(&limited),
            ["outside", "outside/.gitignore", "outside/repo"]
                .map(PathBuf::from)
                .to_vec()
        );
    }

    #[test]
    fn unfiltered_recursion_keeps_git_ignored_paths() {
        let directory = TestDirectory::new();
        directory.create_directory("repo/.git");
        directory.create_file("repo/.gitignore");
        fs::write(directory.0.join("repo/.gitignore"), "ignored.txt\n").unwrap();
        directory.create_file("repo/ignored.txt");
        let manifest = parse_manifest("***\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();
        let paths = relative_paths(&tree);

        assert!(paths.contains(&PathBuf::from("repo/.git")));
        assert!(paths.contains(&PathBuf::from("repo/ignored.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn git_aware_recursion_selects_symlinks_without_following_them() {
        let directory = TestDirectory::new();
        directory.create_directory(".git");
        directory.create_file("target/nested.txt");
        std::os::unix::fs::symlink("target", directory.0.join("link")).unwrap();
        let manifest = parse_manifest("**\n").unwrap();

        let tree = resolve_manifest(&manifest, &directory.0, None).unwrap();
        let link = tree
            .entries
            .iter()
            .find(|entry| entry.path.ends_with("link"))
            .unwrap();

        assert_eq!(link.kind, ResolvedEntryKind::Symlink);
        assert!(link.children.is_empty());
        assert!(!relative_paths(&tree).contains(&PathBuf::from("link/nested.txt")));
    }

    /// Split a temporary directory into its drive and a `/`-separated path.
    #[cfg(windows)]
    fn split_drive(path: &Path) -> (String, String) {
        let path = path.to_str().unwrap().replace('\\', "/");
        (path[..3].to_owned(), path[3..].to_owned())
    }

    #[cfg(windows)]
    #[test]
    fn resolves_drive_blocks_as_separate_roots() {
        let directory = TestDirectory::new();
        directory.create_file("local.txt");
        directory.create_file("folder/keep.txt");
        directory.create_file("folder/skip.txt");
        let (drive, path) = split_drive(&directory.0);
        let manifest = parse_manifest(&format!(
            "{drive} {{\n  {path}/folder {{\n    *\n    !skip.txt\n  }}\n}}\nlocal.txt\n"
        ))
        .unwrap();

        let roots = resolve_manifest_roots(&manifest, &directory.0, None, true).unwrap();

        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0].tree.root, directory.0);
        assert_eq!(roots[1].tree.root, PathBuf::from(&drive));
        assert_eq!(
            crate::root_output_paths(&roots, false)
                .into_iter()
                .map(|entry| entry.path)
                .collect::<Vec<_>>(),
            [
                directory.0.join("local.txt"),
                directory.0.join("folder").join("keep.txt")
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn merges_blocks_for_one_drive_without_sharing_exclusions() {
        let directory = TestDirectory::new();
        directory.create_file("one.txt");
        directory.create_file("two.txt");
        let (drive, path) = split_drive(&directory.0);
        let top = path.split('/').next().unwrap();
        let lowercase = drive.to_lowercase().replace('/', "\\");
        let manifest = parse_manifest(&format!(
            "{drive} {{\n  {path}/one.txt\n}}\n{lowercase} {{\n  {path}/two.txt\n  !{top}/missing\n  !{path}/one.txt\n}}\n"
        ))
        .unwrap();

        let roots = resolve_manifest_roots(&manifest, &directory.0, None, true).unwrap();

        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].output_paths(true).len(), 2);
        assert_eq!(roots[0].output_paths(false).len(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn short_output_collapses_recursive_selections_on_a_drive() {
        let directory = TestDirectory::new();
        directory.create_file("folder/nested/file.txt");
        let (drive, path) = split_drive(&directory.0);
        let manifest = parse_manifest(&format!(
            "{drive} {{\n  {path}/folder {{\n    ***\n  }}\n}}\n"
        ))
        .unwrap();

        let roots = resolve_manifest_roots(&manifest, &directory.0, None, true).unwrap();
        let paths = roots[0].output_paths(true);

        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].path, directory.0.join("folder"));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_drives_unless_enabled_at_the_top_level() {
        for (source, allow_drives) in [
            ("C:/ {\n  *\n}\n", false),
            ("C: {\n  *\n}\n", true),
            ("C:/\n", true),
            ("C:/Windows {\n  *\n}\n", true),
            ("!C:/\n", true),
        ] {
            let manifest = parse_manifest(source).unwrap();
            assert!(
                matches!(
                    resolve_manifest_roots(&manifest, ".", None, allow_drives),
                    Err(ResolveError::InvalidManifestPath { .. })
                ),
                "{source:?} should be rejected"
            );
        }

        let directory = TestDirectory::new();
        directory.create_directory("folder");
        let manifest = parse_manifest("folder {\n  C:/ {\n    *\n  }\n}\n").unwrap();
        assert!(matches!(
            resolve_manifest_roots(&manifest, &directory.0, None, true),
            Err(ResolveError::InvalidManifestPath { .. })
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn drive_blocks_are_unsupported_without_drive_letters() {
        let manifest = parse_manifest("C:/ {\n  *\n}\n").unwrap();

        assert!(matches!(
            resolve_manifest_roots(&manifest, ".", None, true),
            Err(ResolveError::UnsupportedDrive { .. })
        ));
    }

    #[test]
    fn rejects_paths_that_escape_the_resolution_root() {
        let manifest = parse_manifest("../secret\n").unwrap();

        assert!(matches!(
            resolve_manifest(&manifest, ".", None),
            Err(ResolveError::InvalidManifestPath { .. })
        ));
    }
}
