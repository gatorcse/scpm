//! Running sbt to export the evaluated build graph, and loading/parsing the exported JSON.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::ImportError;
use super::sbt_plugin::{SBT1_EXPORT_PLUGIN, SBT2_EXPORT_PLUGIN, add_plugin_sbt_content};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtBuildExport {
    pub sbt_version: String,
    pub root_base: String,
    pub root_project_id: String,
    pub build_organization: Option<String>,
    pub build_scala_version: Option<String>,
    pub build_resolvers: Vec<SbtResolver>,
    pub build_dependency_overrides: Vec<SbtModuleDep>,
    pub build_custom_settings: Vec<SbtCustomSetting>,
    pub projects: Vec<SbtProjectExport>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtProjectExport {
    pub id: String,
    pub name: String,
    pub base: String,
    pub is_root: bool,
    pub aggregate: Vec<String>,
    pub dependencies: Vec<SbtProjectDep>,
    pub auto_plugins: Vec<String>,
    pub cross_paths: bool,
    pub auto_scala_library: bool,
    pub scala_version: Option<String>,
    pub cross_scala_versions: Vec<String>,
    pub organization: Option<String>,
    pub version: Option<String>,
    pub version_scheme: Option<String>,
    pub publish_skip: bool,
    pub publish_artifact: bool,
    pub has_publish_to: bool,
    pub has_credentials: bool,
    pub semanticdb_enabled: bool,
    pub unmanaged_base: String,
    pub has_unmanaged_jars: bool,
    pub has_source_generators: bool,
    pub has_resource_generators: bool,
    pub compile_fork: bool,
    pub test_fork: bool,
    pub main_class: Option<String>,
    pub compile_java_options: Vec<String>,
    pub test_java_options: Vec<String>,
    pub compile_env_vars: BTreeMap<String, String>,
    pub test_env_vars: BTreeMap<String, String>,
    pub resolvers: Vec<SbtResolver>,
    pub dependency_overrides: Vec<SbtModuleDep>,
    pub plugin_hints: SbtPluginHints,
    pub custom_settings: Vec<SbtCustomSetting>,
    pub snapshots: Vec<SbtVariantSnapshot>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtVariantSnapshot {
    pub scala_version: Option<String>,
    pub library_dependencies: Vec<SbtModuleDep>,
    pub compile_source_dirs: Vec<String>,
    pub compile_resource_dirs: Vec<String>,
    pub test_source_dirs: Vec<String>,
    pub test_resource_dirs: Vec<String>,
    pub scalac_options: Vec<String>,
    pub test_scalac_options: Vec<String>,
    pub javac_options: Vec<String>,
    pub test_javac_options: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtModuleDep {
    pub organization: String,
    pub name: String,
    pub revision: String,
    pub cross_version: String,
    pub configurations: Option<String>,
    pub is_transitive: bool,
    pub exclusions: Vec<SbtExclusion>,
    pub artifacts: Vec<SbtArtifact>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtExclusion {
    pub organization: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtArtifact {
    pub name: String,
    pub kind: String,
    pub extension: String,
    pub classifier: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtProjectDep {
    pub project: String,
    pub configuration: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtResolver {
    pub kind: String,
    pub name: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtCustomSetting {
    pub key: String,
    pub scope: String,
    pub file: String,
    pub line: u32,
    pub is_task: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SbtPluginHints {
    pub build_info_package: Option<String>,
    pub build_info_object: Option<String>,
    pub build_info_keys: Vec<String>,
    pub assembly_main_class: Option<String>,
}

/// Verifies `dir` looks like an sbt build directory.
pub fn verify_sbt_project(dir: &Path) -> Result<(), ImportError> {
    if !dir.is_dir() {
        return Err(ImportError::Usage(format!("{} is not a directory", dir.display())));
    }
    let has_build_sbt = dir.join("build.sbt").is_file() || has_ext_file(dir, "sbt");
    let project_dir = dir.join("project");
    let has_build_props = project_dir.join("build.properties").is_file();
    let has_project_scala =
        project_dir.is_dir() && (has_ext_file(&project_dir, "scala") || has_ext_file(&project_dir, "sbt"));
    if has_build_sbt || has_build_props || has_project_scala {
        Ok(())
    } else {
        Err(ImportError::Usage(format!(
            "{} does not look like an sbt project (no `build.sbt`, `*.sbt`, or `project/build.properties` found)",
            dir.display()
        )))
    }
}

fn has_ext_file(dir: &Path, ext: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    entries.flatten().any(|e| e.path().is_file() && e.path().extension().and_then(|s| s.to_str()) == Some(ext))
}

/// Parses `project/build.properties` for `sbt.version=<major>.<minor>...`, falling back to
/// `sbt --script-version`.
pub fn detect_sbt_major(dir: &Path, sbt_bin: &Path) -> Result<u32, ImportError> {
    let props = dir.join("project").join("build.properties");
    if let Ok(content) = fs::read_to_string(&props) {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.is_empty() {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == "sbt.version"
                && let Some(major) = parse_leading_major(v.trim())
            {
                return Ok(major);
            }
        }
    }
    let out = Command::new(sbt_bin).arg("--script-version").current_dir(dir).output();
    if let Ok(out) = out
        && out.status.success()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        if let Some(major) = parse_leading_major(stdout.trim()) {
            return Ok(major);
        }
    }
    Ok(1)
}

fn parse_leading_major(ver: &str) -> Option<u32> {
    ver.split('.').next()?.trim().parse::<u32>().ok()
}

/// Loads a pre-exported JSON snapshot (`--from-export`).
pub fn load_export_file(path: &Path) -> Result<SbtBuildExport, ImportError> {
    let raw = fs::read_to_string(path).map_err(|e| ImportError::Io(format!("cannot read {}: {e}", path.display())))?;
    serde_json::from_str(&raw)
        .map_err(|e| ImportError::Usage(format!("invalid sbt export JSON in {}: {e}", path.display())))
}

/// Resolves an explicit path containing a directory separator against the process's initial
/// working directory so changing the child process's `current_dir` doesn't break `--sbt ./sbt`.
fn resolve_executable(bin: Option<&Path>) -> Result<PathBuf, ImportError> {
    let Some(p) = bin else {
        return Ok(PathBuf::from("sbt"));
    };
    let s = p.as_os_str().to_string_lossy();
    if p.is_relative() && (s.contains('/') || s.contains('\\')) {
        let cwd = std::env::current_dir()
            .map_err(|e| ImportError::Io(format!("cannot determine current working directory: {e}")))?;
        Ok(cwd.join(p))
    } else {
        Ok(p.to_path_buf())
    }
}

/// Runs `sbt` once with our temporarily injected AutoPlugin to dump the evaluated build graph.
pub fn run_sbt_export(dir: &Path, sbt_bin: Option<&Path>) -> Result<(SbtBuildExport, String), ImportError> {
    verify_sbt_project(dir)?;
    let sbt = resolve_executable(sbt_bin)?;
    let major = detect_sbt_major(dir, &sbt)?;

    let temp = tempfile::tempdir().map_err(|e| ImportError::Io(format!("cannot create temporary directory: {e}")))?;
    let plugin_src_dir = temp.path().join("src");
    fs::create_dir_all(&plugin_src_dir)
        .map_err(|e| ImportError::Io(format!("cannot create {}: {e}", plugin_src_dir.display())))?;
    let plugin_src = if major >= 2 { SBT2_EXPORT_PLUGIN } else { SBT1_EXPORT_PLUGIN };
    fs::write(plugin_src_dir.join("ScpmImportExportPlugin.scala"), plugin_src)
        .map_err(|e| ImportError::Io(format!("cannot write temporary sbt plugin: {e}")))?;

    let plugin_sbt = temp.path().join("scpm-import.sbt");
    fs::write(&plugin_sbt, add_plugin_sbt_content(&plugin_src_dir))
        .map_err(|e| ImportError::Io(format!("cannot write temporary sbt file: {e}")))?;

    let out_path = temp.path().join("sbt-export.json");

    let mut cmd = Command::new(&sbt);
    cmd.current_dir(dir);
    if major >= 2 {
        cmd.arg("--server");
    }
    cmd.arg("-batch")
        .arg("-Dsbt.supershell=false")
        .arg("-Dsbt.color=never")
        .arg(format!("--addPluginSbtFile={}", plugin_sbt.display()))
        .arg("scpmImportExport")
        .env_remove("SBT_NATIVE_CLIENT")
        .env("SCPM_IMPORT_OUT", &out_path);

    if let Ok(java_home) = std::env::var("SCPM_JAVA_HOME")
        && !java_home.trim().is_empty()
    {
        cmd.env("JAVA_HOME", java_home);
    }

    let output = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ImportError::Sbt(format!(
                "cannot run `{}`: executable not found\n  \
                 help: install sbt or pass `--sbt <PATH>` (or use `--from-export <FILE>`)",
                sbt.display()
            ))
        } else {
            ImportError::Sbt(format!("failed to run `{}`: {e}", sbt.display()))
        }
    })?;

    if !output.status.success() {
        let excerpt = format_sbt_failure(&output.stdout, &output.stderr);
        return Err(ImportError::Sbt(format!("`sbt scpmImportExport` exited with {}\n{excerpt}", output.status)));
    }

    let raw = fs::read_to_string(&out_path).map_err(|e| {
        let excerpt = format_sbt_failure(&output.stdout, &output.stderr);
        ImportError::Sbt(format!("sbt finished without producing {}: {e}\n{excerpt}", out_path.display()))
    })?;

    let parsed: SbtBuildExport =
        serde_json::from_str(&raw).map_err(|e| ImportError::Sbt(format!("failed to parse sbt export JSON: {e}")))?;
    Ok((parsed, raw))
}

fn format_sbt_failure(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout);
    let err = String::from_utf8_lossy(stderr);
    let combined: Vec<&str> = err.lines().chain(out.lines()).filter(|l| !l.trim().is_empty()).collect();
    let error_lines: Vec<&str> =
        combined.iter().copied().filter(|l| l.contains("[error]") || l.contains("error:")).take(25).collect();
    if !error_lines.is_empty() {
        return error_lines.join("\n");
    }
    let tail_start = combined.len().saturating_sub(25);
    combined[tail_start..].join("\n")
}
