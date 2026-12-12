//! What a models folder holds, read from the file system only — and what a node has
//! installed across all of its model places, for a peer on the local network to copy
//! from instead of downloading.
use crate::plan::{self, Precision};
use serde::Serialize;
use serde_json::{Value, json};
use std::{fs, path::{Path, PathBuf}};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Inspection {
    pub path: String,
    pub exists: bool,
    /// Installed language-model precisions, as folders `lm`, `lm-int8`, ...
    pub precisions: Vec<Precision>,
    pub dit: bool,
    pub decoder: bool,
    pub drafter: bool,
    /// Enough to make a song: a language model, the DiT and the audio decoder.
    pub complete: bool,
    /// For a wanted precision: what would be loaded, and why when it is something else.
    pub loads: Option<Precision>,
    pub note: Option<String>,
}

pub fn inspect(folder: &Path, wanted: Option<Precision>) -> Inspection {
    let has = |name: &str| folder.join(name).join("config.json").is_file();
    let precisions: Vec<Precision> = Precision::ALL
        .into_iter()
        .filter(|precision| has(precision.directory()))
        .collect();
    let decoder = has("decoder");
    let dit = has("dit");
    let (loads, note) = match wanted {
        Some(wanted) => {
            let (_, loads, note) = plan::resolve_target(folder, wanted);
            (loads, note)
        }
        None => (None, None),
    };
    Inspection {
        path: folder.to_string_lossy().into_owned(),
        exists: folder.is_dir(),
        complete: !precisions.is_empty() && dit && decoder,
        precisions,
        dit,
        decoder,
        drafter: has("drafter"),
        loads,
        note,
    }
}

/// The places a node keeps models: the Hugging Face cache, the app's models folder
/// and any extra folders settings name (SheetSage2 & co).
pub struct Roots {
    pub hf: Option<PathBuf>,
    pub models: Option<PathBuf>,
    pub extra: Vec<PathBuf>,
}

/// The Hugging Face hub cache: `$HF_HOME/hub` when the environment names it, else the
/// default cache folder. None when neither exists.
pub fn hf_hub_root() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HF_HOME") {
        let hub = PathBuf::from(home).join("hub");
        if hub.is_dir() {
            return Some(hub);
        }
    }
    let hub = crate::address::home().join(".cache/huggingface/hub");
    hub.is_dir().then_some(hub)
}

#[derive(Serialize)]
struct FileRow {
    path: String,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

#[derive(Serialize)]
struct Item {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    bytes: u64,
    files: Vec<FileRow>,
}

#[derive(Serialize)]
struct Root {
    kind: &'static str,
    path: String,
    bytes: u64,
    items: Vec<Item>,
}

/// What this node has installed, as one document a peer can show and select from:
/// every Hugging Face repository revision with a snapshot, the models-folder
/// components, and the extra settings-named folders. Listing only — copying files
/// between nodes is a separate, user-initiated step.
pub fn catalog(roots: &Roots) -> Value {
    let mut listed = Vec::new();
    if let Some(root) = roots.hf.as_deref().and_then(hf_root_json) {
        listed.push(root);
    }
    if let Some(root) = roots
        .models
        .as_deref()
        .and_then(|dir| folder_root_json("models", dir))
    {
        listed.push(root);
    }
    for dir in &roots.extra {
        if let Some(root) = folder_root_json("dir", dir) {
            listed.push(root);
        }
    }
    let bytes: u64 = listed.iter().map(|root| root.bytes).sum();
    json!({"roots": listed, "bytes": bytes})
}

fn hf_root_json(hub: &Path) -> Option<Root> {
    let mut items = Vec::new();
    for entry in fs::read_dir(hub).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(repo) = name.strip_prefix("models--") else {
            continue;
        };
        // A repository without snapshots is a stub (refs only) — not installed, skipped.
        let Ok(revisions) = fs::read_dir(entry.path().join("snapshots")) else {
            continue;
        };
        for revision in revisions.flatten() {
            let files = walk_files(&revision.path());
            if files.is_empty() {
                continue;
            }
            let bytes: u64 = files.iter().map(|file| file.size).sum();
            items.push(Item {
                name: repo_display(repo),
                revision: Some(revision.file_name().to_string_lossy().into_owned()),
                bytes,
                files,
            });
        }
    }
    if items.is_empty() {
        return None;
    }
    items.sort_by(|a, b| (&a.name, &a.revision).cmp(&(&b.name, &b.revision)));
    let bytes: u64 = items.iter().map(|item| item.bytes).sum();
    Some(Root {
        kind: "hf",
        path: hub.to_string_lossy().into_owned(),
        bytes,
        items,
    })
}

/// `models--ACE-Step--Ace-Step1.5` reads as `ACE-Step/Ace-Step1.5`; a name without
/// the org separator is shown as it stands.
fn repo_display(stripped: &str) -> String {
    match stripped.split_once("--") {
        Some((org, repo)) => format!("{org}/{repo}"),
        None => stripped.to_string(),
    }
}

fn folder_root_json(kind: &'static str, dir: &Path) -> Option<Root> {
    let mut items = Vec::new();
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let files = if metadata.is_dir() {
            walk_files(&path)
        } else {
            vec![FileRow {
                path: name.clone(),
                size: metadata.len(),
                sha256: None,
            }]
        };
        if files.is_empty() {
            continue;
        }
        let bytes: u64 = files.iter().map(|file| file.size).sum();
        items.push(Item {
            name,
            revision: None,
            bytes,
            files,
        });
    }
    if items.is_empty() {
        return None;
    }
    items.sort_by(|a, b| a.name.cmp(&b.name));
    let bytes: u64 = items.iter().map(|item| item.bytes).sum();
    Some(Root {
        kind,
        path: dir.to_string_lossy().into_owned(),
        bytes,
        items,
    })
}

/// Every file under `dir`, with its path relative to `dir`. Metadata follows links, so
/// a Hugging Face snapshot reports the size of the blob it points at.
fn walk_files(dir: &Path) -> Vec<FileRow> {
    let mut rows = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(path);
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            rows.push(FileRow {
                path: relative,
                size: metadata.len(),
                sha256: blob_hash(&path),
            });
        }
    }
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    rows
}

/// The Hugging Face cache names blobs by their sha256, so a snapshot file that links
/// to one carries its hash for free. A plain file has none.
fn blob_hash(path: &Path) -> Option<String> {
    let target = fs::read_link(path).ok()?;
    let name = target.file_name()?.to_string_lossy().into_owned();
    (name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit())).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_complete_with_a_language_model_the_dit_and_the_decoder() {
        let root = std::env::temp_dir().join(format!("acemusic-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let install = |name: &str| {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(root.join(name).join("config.json"), "{}").unwrap();
        };
        assert!(!inspect(&root, None).exists);
        install("lm-int8");
        install("dit");
        let partial = inspect(&root, Some(Precision::Int8));
        assert!(partial.exists && !partial.complete && !partial.decoder);
        assert_eq!(partial.precisions, vec![Precision::Int8]);
        install("decoder");
        let complete = inspect(&root, Some(Precision::Bf16));
        assert!(complete.complete);
        // BF16 was wanted and only INT8 is installed: the substitution is reported.
        assert_eq!(complete.loads, Some(Precision::Int8));
        assert!(complete.note.unwrap().contains("loading int8 instead"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("acemusic-catalog-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[cfg(unix)]
    #[test]
    fn the_hf_root_lists_repository_revisions_with_their_free_hashes() {
        let root = temp_root("hf");
        let repo = root.join("models--m-a-p--SheetSage2");
        fs::create_dir_all(repo.join("refs")).unwrap();
        fs::create_dir_all(repo.join("blobs")).unwrap();
        fs::create_dir_all(repo.join("snapshots").join("rev1")).unwrap();
        let hash = "a".repeat(64);
        fs::write(repo.join("blobs").join(&hash), b"hello").unwrap();
        std::os::unix::fs::symlink(
            repo.join("blobs").join(&hash),
            repo.join("snapshots").join("rev1").join("model.safetensors"),
        )
        .unwrap();
        fs::write(repo.join("snapshots").join("rev1").join("notes.txt"), b"hi").unwrap();
        // A stub repository (refs only, no snapshots) is not installed and is skipped.
        fs::create_dir_all(root.join("models--x--stub").join("refs")).unwrap();

        let listed = catalog(&Roots {
            hf: Some(root.clone()),
            models: None,
            extra: vec![],
        });
        let roots = listed["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["kind"], "hf");
        let items = roots[0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "m-a-p/SheetSage2");
        assert_eq!(items[0]["revision"], "rev1");
        let files = items[0]["files"].as_array().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], "model.safetensors");
        assert_eq!(files[0]["size"], 5);
        assert_eq!(files[0]["sha256"], hash);
        assert_eq!(files[1]["path"], "notes.txt");
        assert!(files[1].get("sha256").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_models_folder_lists_its_components() {
        let root = temp_root("models");
        fs::create_dir_all(root.join("lm")).unwrap();
        fs::write(root.join("lm").join("config.json"), "{}").unwrap();
        fs::write(root.join("dit.bin"), b"12345").unwrap();

        let listed = catalog(&Roots {
            hf: None,
            models: Some(root.clone()),
            extra: vec![],
        });
        assert_eq!(listed["roots"][0]["kind"], "models");
        let items = listed["roots"][0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        // Sorted by name: the loose file before the component folder.
        assert_eq!(items[0]["name"], "dit.bin");
        assert_eq!(items[0]["files"][0]["path"], "dit.bin");
        assert_eq!(items[1]["name"], "lm");
        assert_eq!(items[1]["files"][0]["path"], "config.json");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extra_folders_are_listed_and_absent_roots_are_omitted() {
        let root = temp_root("extra");
        fs::create_dir_all(root.join("SheetSage2")).unwrap();
        fs::write(root.join("SheetSage2").join("model.bin"), b"abc").unwrap();

        let listed = catalog(&Roots {
            hf: None,
            models: Some(temp_root("absent")),
            extra: vec![root.clone()],
        });
        let roots = listed["roots"].as_array().unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0]["kind"], "dir");
        assert_eq!(roots[0]["items"][0]["name"], "SheetSage2");
        assert_eq!(listed["bytes"], 3);

        let empty = catalog(&Roots {
            hf: None,
            models: None,
            extra: vec![],
        });
        assert_eq!(empty["roots"].as_array().unwrap().len(), 0);
        assert_eq!(empty["bytes"], 0);
        let _ = fs::remove_dir_all(&root);
    }
}
