use serde_json::{Value, json};

#[neon::export(task)]
fn validate(source: String) -> bool {
    fsman::parse_manifest(&source).is_ok()
}

#[neon::export(task)]
fn resolve(
    source: String,
    root: String,
    recursive_depth: Option<f64>,
    short: bool,
    flat: bool,
    allow_drives: bool,
) -> Result<String, String> {
    let recursive_depth = match recursive_depth {
        Some(depth)
            if depth.is_finite()
                && depth >= 0.0
                && depth.fract() == 0.0
                && depth <= usize::MAX as f64 =>
        {
            Some(depth as usize)
        }
        Some(_) => return Err("depth must be a non-negative integer".into()),
        None => None,
    };
    let manifest = fsman::parse_manifest(&source).map_err(|error| error.to_string())?;
    let roots = fsman::resolve_manifest_roots(&manifest, &root, recursive_depth, allow_drives)
        .map_err(|error| error.to_string())?;
    let value = if flat {
        fsman::root_output_paths(&roots, short)
            .iter()
            .map(formatted_output_path)
            .collect()
    } else {
        let mut trees = roots.iter().map(|root| root_json(root, short));
        if allow_drives {
            trees.collect()
        } else {
            trees
                .next()
                .expect("resolution without drives always produces one root")
        }
    };

    serde_json::to_string(&value).map_err(|error| error.to_string())
}

fn root_json(root: &fsman::ResolvedRoot, short: bool) -> Value {
    let tree = &root.tree;
    let children = if short {
        root.output_paths(true)
            .iter()
            .filter(|entry| entry.path != tree.root)
            .map(|entry| {
                json!({
                    "path": entry.path.to_string_lossy(),
                    "type": kind_name(entry.kind),
                    "children": [],
                })
            })
            .collect::<Vec<_>>()
    } else {
        tree.entries.iter().map(entry_json).collect()
    };
    json!({
        "path": tree.root.to_string_lossy(),
        "type": "directory",
        "children": children,
    })
}

fn formatted_output_path(entry: &fsman::OutputPath) -> String {
    let mut path = entry.path.display().to_string();
    if entry.kind == fsman::ResolvedEntryKind::Directory
        && !path.ends_with(std::path::MAIN_SEPARATOR)
    {
        path.push(std::path::MAIN_SEPARATOR);
    }
    path
}

fn entry_json(entry: &fsman::ResolvedEntry) -> Value {
    json!({
        "path": entry.path.to_string_lossy(),
        "type": kind_name(entry.kind),
        "children": entry.children.iter().map(entry_json).collect::<Vec<_>>(),
    })
}

fn kind_name(kind: fsman::ResolvedEntryKind) -> &'static str {
    match kind {
        fsman::ResolvedEntryKind::File => "file",
        fsman::ResolvedEntryKind::Directory => "directory",
        fsman::ResolvedEntryKind::Symlink => "symlink",
        fsman::ResolvedEntryKind::Other => "other",
    }
}

#[neon::main]
fn main(mut context: neon::context::ModuleContext) -> neon::result::NeonResult<()> {
    neon::registered().export(&mut context)?;
    Ok(())
}
