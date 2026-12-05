//! `scpm import sbt`: import an existing sbt project into `scpm-workspace.yaml` and per-module
//! `scpm.yaml` files.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::config::{MODULE_FILE, ModuleFile, WORKSPACE_FILE, WorkspaceFile};
use crate::diag::Diagnostics;
use crate::graph::Graph;
use crate::journal::{WriteError, Writer};
use crate::workspace;

pub mod convert;
pub mod plugins;
pub mod render;
pub mod sbt_export;
pub mod sbt_plugin;

pub use plugins::{PluginMappingKind, PluginMappingReport};

#[derive(Debug, Default)]
pub struct ImportOptions {
    /// Overwrite existing `scpm-workspace.yaml` and `scpm.yaml` files.
    pub force: bool,
    /// Preview the import and warnings without writing any files.
    pub dry_run: bool,
    /// Inline every dependency version instead of generating a workspace `catalog:`.
    pub no_catalog: bool,
    /// Explicit path to `sbt` executable (default: `sbt` on PATH).
    pub sbt: Option<PathBuf>,
    /// Read a previously captured sbt export JSON instead of running sbt.
    pub from_export: Option<PathBuf>,
    /// Save the raw sbt export JSON to this path.
    pub write_export: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportWarning {
    pub scope: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedModuleReport {
    pub name: String,
    pub dir: String,
    pub variants: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// `"single-module"` or `"workspace"`.
    pub kind: &'static str,
    #[serde(serialize_with = "crate::diag::ser_path")]
    pub root: PathBuf,
    pub sbt_version: String,
    pub dry_run: bool,
    pub modules: Vec<ImportedModuleReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_aggregates: Vec<String>,
    pub created: Vec<String>,
    pub updated: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_mappings: Vec<PluginMappingReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ImportWarning>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Io(String),
    #[error("{0}")]
    Sbt(String),
    #[error("the generated configuration does not load as a workspace, so all file changes were rolled back")]
    Invalid(Diagnostics),
}

impl From<WriteError> for ImportError {
    fn from(e: WriteError) -> Self {
        ImportError::Io(e.0)
    }
}

/// Imports an sbt project at `dir` according to `opts`.
pub fn import_sbt(dir: &Path, opts: &ImportOptions) -> Result<ImportReport, ImportError> {
    if dir.is_file() {
        return Err(ImportError::Usage(format!("{} is a file, not a directory", dir.display())));
    }
    let root = dir.canonicalize().map_err(|e| ImportError::Usage(format!("cannot access {}: {e}", dir.display())))?;

    let (export, raw_json) = match &opts.from_export {
        Some(path) => {
            let parsed = sbt_export::load_export_file(path)?;
            let raw = if opts.write_export.is_some() {
                fs::read_to_string(path).map_err(|e| ImportError::Io(format!("cannot read {}: {e}", path.display())))?
            } else {
                String::new()
            };
            (parsed, raw)
        }
        None => sbt_export::run_sbt_export(&root, opts.sbt.as_deref())?,
    };

    if let Some(out_path) = &opts.write_export {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| ImportError::Io(format!("cannot create {}: {e}", parent.display())))?;
        }
        fs::write(out_path, raw_json.as_bytes())
            .map_err(|e| ImportError::Io(format!("cannot write {}: {e}", out_path.display())))?;
    }

    let plan = convert::plan_import(&root, &export, opts)?;

    // Build list of (relative_path, rendered_content) in deterministic order.
    let mut files: Vec<(String, String)> = Vec::new();
    if plan.single_module {
        let ws = plan.workspace.as_ref().expect("single-module has workspace plan");
        let m = &plan.modules[0];
        let yaml = render::render_single_module_yaml(&m.file, ws);
        files.push((MODULE_FILE.to_string(), yaml));
    } else {
        let ws = plan.workspace.as_ref().expect("workspace has workspace plan");
        files.push((WORKSPACE_FILE.to_string(), render::render_workspace_yaml(ws)));
        for m in &plan.modules {
            let rel_file = if m.dir == "." {
                MODULE_FILE.to_string()
            } else {
                let p = Path::new(&m.dir);
                if p.is_absolute() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
                    return Err(ImportError::Usage(format!(
                        "module `{}` has invalid relative directory `{}`",
                        m.name, m.dir
                    )));
                }
                format!("{}/{MODULE_FILE}", m.dir)
            };
            files.push((rel_file, render::render_module_yaml(&m.file)));
        }
    }

    if !opts.dry_run && !opts.force {
        let existing: Vec<&str> =
            files.iter().filter(|(rel, _)| root.join(rel).exists()).map(|(rel, _)| rel.as_str()).collect();
        if !existing.is_empty() {
            return Err(ImportError::Usage(format!(
                "refusing to overwrite existing scpm files: {}\n  help: pass `--force` to replace them (or `--dry-run` to preview)",
                existing.join(", ")
            )));
        }
    }

    let kind = if plan.single_module { "single-module" } else { "workspace" };
    let modules_report: Vec<ImportedModuleReport> = plan
        .modules
        .iter()
        .map(|m| ImportedModuleReport { name: m.name.clone(), dir: m.dir.clone(), variants: m.variant_ids.clone() })
        .collect();

    let gitignore = plan_gitignore(&root)?;
    if opts.dry_run {
        validate_dry_run(&files, plan.single_module)?;
        let mut created = Vec::new();
        let mut updated = Vec::new();
        for (rel, _) in &files {
            if root.join(rel).exists() {
                updated.push(rel.clone());
            } else {
                created.push(rel.clone());
            }
        }
        match gitignore {
            GitignoreAction::Create => created.push(".gitignore".into()),
            GitignoreAction::Append(_) => updated.push(".gitignore".into()),
            GitignoreAction::Noop => {}
        }
        return Ok(ImportReport {
            kind,
            root,
            sbt_version: export.sbt_version,
            dry_run: true,
            modules: modules_report,
            skipped_aggregates: plan.skipped_aggregates,
            created,
            updated,
            plugin_mappings: plan.plugin_mappings,
            warnings: plan.warnings,
        });
    }

    let mut w = Writer::default();
    let write_res = (|| -> Result<(), ImportError> {
        for (rel, content) in &files {
            let target = root.join(rel);
            if opts.force {
                w.write_or_replace(&target, content)?;
            } else {
                w.write(&target, content)?;
            }
        }
        apply_gitignore(&root, gitignore, &mut w)?;

        let ws = workspace::load(&root).map_err(ImportError::Invalid)?;
        Graph::build(&ws).map_err(ImportError::Invalid)?;
        Ok(())
    })();

    if let Err(e) = write_res {
        w.undo();
        return Err(e);
    }

    let created = w.created_files().iter().map(|p| rel_path(&root, p)).collect();
    let updated = w.updated_files().iter().map(|p| rel_path(&root, p)).collect();

    Ok(ImportReport {
        kind,
        root,
        sbt_version: export.sbt_version,
        dry_run: false,
        modules: modules_report,
        skipped_aggregates: plan.skipped_aggregates,
        created,
        updated,
        plugin_mappings: plan.plugin_mappings,
        warnings: plan.warnings,
    })
}

fn validate_dry_run(files: &[(String, String)], single_module: bool) -> Result<(), ImportError> {
    for (idx, (rel, yaml)) in files.iter().enumerate() {
        if single_module {
            let val: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml)
                .map_err(|e| ImportError::Io(format!("generated invalid YAML for {rel}: {e}")))?;
            if !val.is_mapping() {
                return Err(ImportError::Io(format!("generated non-mapping YAML for {rel}")));
            }
        } else if idx == 0 {
            let _: WorkspaceFile = serde_yaml_ng::from_str(yaml)
                .map_err(|e| ImportError::Io(format!("generated invalid workspace YAML for {rel}: {e}")))?;
        } else {
            let _: ModuleFile = serde_yaml_ng::from_str(yaml)
                .map_err(|e| ImportError::Io(format!("generated invalid module YAML for {rel}: {e}")))?;
        }
    }
    Ok(())
}

enum GitignoreAction {
    Create,
    Append(Vec<u8>),
    Noop,
}

fn plan_gitignore(root: &Path) -> Result<GitignoreAction, ImportError> {
    let path = root.join(".gitignore");
    match fs::read(&path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let ignored = text.lines().map(str::trim).any(|l| matches!(l, ".scpm" | ".scpm/" | "/.scpm" | "/.scpm/"));
            if ignored { Ok(GitignoreAction::Noop) } else { Ok(GitignoreAction::Append(bytes)) }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(GitignoreAction::Create),
        Err(e) => Err(ImportError::Io(format!("cannot read {}: {e}", path.display()))),
    }
}

fn apply_gitignore(root: &Path, action: GitignoreAction, w: &mut Writer) -> Result<(), ImportError> {
    let path = root.join(".gitignore");
    match action {
        GitignoreAction::Create => Ok(w.write(&path, ".scpm/\n")?),
        GitignoreAction::Append(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
            Ok(w.append(&path, &bytes, format!("{sep}.scpm/\n").as_bytes())?)
        }
        GitignoreAction::Noop => Ok(()),
    }
}

fn rel_path(root: &Path, p: &Path) -> String {
    let s = p.strip_prefix(root).unwrap_or(p).to_string_lossy().into_owned();
    if cfg!(windows) { s.replace('\\', "/") } else { s }
}
