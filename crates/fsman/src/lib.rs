mod names;
mod output;
mod parser;
mod resolver;

pub use output::{OutputPath, output_paths, root_output_paths};
pub use parser::{Entry, Manifest, ParseError, parse_manifest};
pub use resolver::{
    ResolveError, ResolvedEntry, ResolvedEntryKind, ResolvedRoot, ResolvedTree, resolve_manifest,
    resolve_manifest_roots,
};
