//! Pure conversion from `SbtBuildExport` into an `ImportPlan` (`scpm-workspace.yaml` + `scpm.yaml`s).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use indexmap::IndexMap;

use crate::config::{DepDetails, DepSpec, ModuleFile, OneOrMany, Repository, RepositoryDef, VersionScheme};
use crate::coord::Coord;
use crate::platform::Platform;
use crate::repo::CENTRAL_URL;
use crate::version::{Ver, VersionSpec};
use crate::workspace::{ScalaVersion, source_suffixes, valid_module_name};

use super::plugins::{
    PluginMappingReport, analyze_plugins, collect_custom_setting_warnings, is_publish_plugin, is_scala_js_plugin,
    is_scala_native_plugin, is_semanticdb_plugin,
};
use super::sbt_export::{SbtBuildExport, SbtModuleDep, SbtProjectExport, SbtResolver, SbtVariantSnapshot};
use super::{ImportError, ImportOptions, ImportWarning};

#[derive(Debug, Clone)]
pub struct WorkspacePlan {
    pub modules: Vec<String>,
    pub organization: Option<String>,
    pub toolchain_scala: Option<Ver>,
    pub repositories: Vec<Repository>,
    pub catalog: IndexMap<String, Ver>,
    pub overrides: IndexMap<String, Ver>,
    pub ide_semanticdb: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ModulePlan {
    pub sbt_id: String,
    pub name: String,
    pub dir: String,
    pub is_single_module: bool,
    pub file: ModuleFile,
    pub variant_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub single_module: bool,
    pub workspace: Option<WorkspacePlan>,
    pub modules: Vec<ModulePlan>,
    pub skipped_aggregates: Vec<String>,
    pub plugin_mappings: Vec<PluginMappingReport>,
    pub warnings: Vec<ImportWarning>,
}

/// Converts an evaluated `SbtBuildExport` into an `ImportPlan`.
pub fn plan_import(root: &Path, export: &SbtBuildExport, opts: &ImportOptions) -> Result<ImportPlan, ImportError> {
    let mut warnings = Vec::new();
    let mut skipped_aggregates = Vec::new();
    let mut skipped_projects: HashMap<String, String> = HashMap::new();

    let export_root = if export.root_base.is_empty() { root.to_path_buf() } else { PathBuf::from(&export.root_base) };

    // 1. Classify and filter projects.
    let mut candidates: Vec<(&SbtProjectExport, String)> = Vec::new();
    let mut seen_bases: HashMap<String, String> = HashMap::new();

    for proj in &export.projects {
        for w in &proj.warnings {
            warnings.push(ImportWarning { scope: proj.id.clone(), message: w.clone(), help: None });
        }

        let Some(rel_dir) = relative_dir(&export_root, root, Path::new(&proj.base)) else {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped sbt project `{}` because its base directory `{}` is outside workspace root",
                    proj.id, proj.base
                ),
                help: None,
            });
            skipped_projects.insert(proj.id.clone(), "outside workspace root".to_string());
            continue;
        };

        let has_js = proj.auto_plugins.iter().any(|p| is_scala_js_plugin(p));
        let has_native = proj.auto_plugins.iter().any(|p| is_scala_native_plugin(p));
        if has_js || has_native {
            let platform = if has_js { "Scala.js" } else { "Scala Native" };
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped {platform} project `{}` (non-JVM platforms are planned for Phase 2, #46)",
                    proj.id
                ),
                help: None,
            });
            skipped_projects.insert(proj.id.clone(), format!("{platform} project"));
            continue;
        }

        if is_empty_aggregate(root, &rel_dir, proj) {
            skipped_aggregates.push(proj.id.clone());
            skipped_projects.insert(proj.id.clone(), "empty aggregate project".to_string());
            continue;
        }

        let java_only = !proj.cross_paths && !proj.auto_scala_library;
        if !java_only && !has_any_supported_scala(proj) {
            let declared: Vec<String> = declared_scala_versions(proj);
            let found = if declared.is_empty() { "none".to_string() } else { declared.join(", ") };
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped sbt project `{}`: no supported Scala version (found {found}; scpm supports Scala 2.12, 2.13, and 3)",
                    proj.id
                ),
                help: None,
            });
            skipped_projects.insert(proj.id.clone(), format!("unsupported Scala version: {found}"));
            continue;
        }

        if let Some(first_id) = seen_bases.get(&rel_dir) {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped sbt project `{}` because it shares directory `{rel_dir}` with `{first_id}`",
                    proj.id
                ),
                help: Some("scpm supports one `scpm.yaml` per directory; use `variants:` for cross-builds".into()),
            });
            skipped_projects.insert(proj.id.clone(), format!("shares directory `{rel_dir}` with `{first_id}`"));
            continue;
        }

        seen_bases.insert(rel_dir.clone(), proj.id.clone());
        candidates.push((proj, rel_dir));
    }

    if candidates.is_empty() {
        let msg = if skipped_projects.is_empty() {
            "no importable JVM modules found in the sbt build".to_string()
        } else {
            let mut reasons: Vec<String> =
                skipped_projects.iter().map(|(id, reason)| format!("{id}: {reason}")).collect();
            reasons.sort();
            format!("no importable JVM modules found in the sbt build ({})", reasons.join("; "))
        };
        return Err(ImportError::Usage(msg));
    }

    // 2. Assign unique valid scpm module names.
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    let mut sbt_to_module: HashMap<String, String> = HashMap::new();
    let mut named_candidates: Vec<(&SbtProjectExport, String, String)> = Vec::new();

    for (proj, rel_dir) in candidates {
        let base_name = choose_module_name(proj, &rel_dir, root);
        let mut name = base_name.clone();
        if used_names.contains(&name) {
            let mut idx = 2usize;
            while used_names.contains(&format!("{base_name}-{idx}")) {
                idx += 1;
            }
            name = format!("{base_name}-{idx}");
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!("renamed duplicate module `{base_name}` for sbt project `{}` to `{name}`", proj.id),
                help: None,
            });
        }
        used_names.insert(name.clone());
        sbt_to_module.insert(proj.id.clone(), name.clone());
        named_candidates.push((proj, rel_dir, name));
    }

    // Analyze plugins and custom settings across all projects (including skipped JS/Native/aggregates).
    let all_projects: Vec<&SbtProjectExport> = export.projects.iter().collect();
    let mut display_names = sbt_to_module.clone();
    for proj in &export.projects {
        display_names.entry(proj.id.clone()).or_insert_with(|| proj.id.clone());
    }
    let (plugin_mappings, plugin_warnings) = analyze_plugins(&all_projects, &display_names);
    warnings.extend(plugin_warnings);
    warnings.extend(collect_custom_setting_warnings(export, &display_names));

    let single_module = named_candidates.len() == 1 && named_candidates[0].1 == ".";

    // 3. Convert each project into raw ModuleData (per-variant snapshots normalized).
    struct RawModule<'a> {
        proj: &'a SbtProjectExport,
        rel_dir: String,
        name: String,
        java_only: bool,
        snapshots: Vec<NormalizedSnapshot>,
        main_class: Option<String>,
        jvm_options: Vec<String>,
        env: IndexMap<String, String>,
        organization: Option<String>,
        version: Option<Ver>,
        publish: Option<bool>,
        version_scheme: Option<VersionScheme>,
        semanticdb: bool,
    }

    let mut raw_modules = Vec::with_capacity(named_candidates.len());
    for (proj, rel_dir, name) in &named_candidates {
        let java_only = !proj.cross_paths && !proj.auto_scala_library;
        let mod_dir_abs = root.join(if rel_dir == "." { "" } else { rel_dir });
        let snapshots =
            normalize_snapshots(proj, java_only, root, &mod_dir_abs, &sbt_to_module, &skipped_projects, &mut warnings);

        let jvm_options = merge_compile_test_list(
            name,
            "javaOptions",
            &proj.compile_java_options,
            &proj.test_java_options,
            &mut warnings,
        );
        let env = merge_compile_test_map(name, "envVars", &proj.compile_env_vars, &proj.test_env_vars, &mut warnings);

        if proj.has_unmanaged_jars {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: format!(
                    "unmanaged JARs found in `{}` (`unmanagedBase`) are not automatically imported",
                    relative_display(root, Path::new(&proj.unmanaged_base))
                ),
                help: Some(
                    "publish local JARs to a Maven repo or declare them via `repositories:` + `dependencies:`".into(),
                ),
            });
        }
        if proj.has_source_generators {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: "sbt `sourceGenerators` were detected and are not automatically imported (planned `generators:` in Phase 2, #51)".into(),
                help: Some("run code generation via a `mise` task or check generated sources in until `#51` lands".into()),
            });
        }
        if proj.has_resource_generators {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: "sbt `resourceGenerators` were detected and are not automatically imported".into(),
                help: None,
            });
        }
        if proj.has_credentials {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: "sbt `credentials` settings are not imported into YAML for security".into(),
                help: Some("configure credentials in `~/.config/scpm/config.yaml` or `COURSIER_CREDENTIALS`".into()),
            });
        }

        let version_scheme = parse_version_scheme(name, proj.version_scheme.as_deref(), &mut warnings);
        let has_pub_plugin = proj.auto_plugins.iter().any(|p| is_publish_plugin(p));
        let publish = if !proj.publish_skip
            && proj.publish_artifact
            && (proj.has_publish_to || version_scheme.is_some() || has_pub_plugin)
        {
            Some(true)
        } else {
            None
        };

        let semanticdb = proj.semanticdb_enabled
            || snapshots.iter().any(|s| s.had_semanticdb)
            || (proj.auto_plugins.iter().any(|p| is_semanticdb_plugin(p)) && proj.semanticdb_enabled);

        let version = proj.version.as_deref().and_then(|v| {
            let trimmed = v.trim();
            if trimmed.is_empty() || trimmed == "0.1.0-SNAPSHOT" && !has_pub_plugin && publish.is_none() {
                None
            } else {
                Some(Ver(trimmed.to_string()))
            }
        });

        raw_modules.push(RawModule {
            proj,
            rel_dir: rel_dir.clone(),
            name: name.clone(),
            java_only,
            snapshots,
            main_class: proj.main_class.clone().filter(|s| !s.trim().is_empty()),
            jvm_options,
            env,
            organization: proj.organization.clone().filter(|s| !s.trim().is_empty() && s != "default"),
            version,
            publish,
            version_scheme,
            semanticdb,
        });
    }

    // 4. Determine workspace-level organization, default Scala, repositories, overrides, semanticdb, and catalog.
    let ws_org = if single_module {
        raw_modules[0].organization.clone()
    } else {
        export
            .build_organization
            .clone()
            .filter(|s| !s.trim().is_empty() && s != "default")
            .or_else(|| unanimous_org(&raw_modules.iter().map(|m| m.organization.as_deref()).collect::<Vec<_>>()))
    };

    let default_scala = if single_module {
        None
    } else {
        pick_workspace_scala(
            &raw_modules
                .iter()
                .map(|m| {
                    m.snapshots.iter().filter_map(|s| s.scala.as_ref().map(|sv| sv.full.clone())).collect::<Vec<_>>()
                })
                .collect::<Vec<_>>(),
        )
    };

    let repositories = collect_repositories(export, &mut warnings);
    let overrides = collect_overrides(export, &mut warnings);
    let ide_semanticdb = raw_modules.iter().any(|m| m.semanticdb).then_some(true);

    let mut catalog: IndexMap<String, Ver> = IndexMap::new();
    let mut toolchain_scala: Option<Ver> = None;
    if !single_module && !opts.no_catalog {
        if let Some(ref scala_ver) = default_scala {
            catalog.insert("scala".into(), Ver(scala_ver.clone()));
            toolchain_scala = Some(Ver("catalog".into()));
        }
        // Count distinct modules using each external coordinate across all snapshots, scopes, and compilerPlugins.
        let mut coord_versions: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for m in &raw_modules {
            let mut per_module: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for snap in &m.snapshots {
                for map in [
                    &snap.dependencies,
                    &snap.provided_dependencies,
                    &snap.runtime_dependencies,
                    &snap.test_dependencies,
                    &snap.compiler_plugins,
                ] {
                    for (coord, spec) in map {
                        let v = spec.version().as_str();
                        if !v.starts_with("workspace:") && !v.starts_with("catalog") {
                            per_module.entry(coord.clone()).or_default().insert(v.to_string());
                        }
                    }
                }
            }
            for (coord, vers) in per_module {
                for v in vers {
                    coord_versions.entry(coord.clone()).or_default().push((m.name.clone(), v));
                }
            }
        }
        for (coord, entries) in coord_versions {
            let distinct_modules: BTreeSet<&str> = entries.iter().map(|(m, _)| m.as_str()).collect();
            if distinct_modules.len() < 2 {
                continue;
            }
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for (_, v) in &entries {
                *counts.entry(v.as_str()).or_default() += 1;
            }
            let winner = counts
                .into_iter()
                .max_by(|(va, ca), (vb, cb)| ca.cmp(cb).then_with(|| vb.cmp(va)))
                .map(|(v, _)| v.to_string());
            if let Some(win) = winner {
                let skewed: BTreeSet<String> =
                    entries.iter().filter(|(_, v)| v != &win).map(|(m, v)| format!("{m}={v}")).collect();
                if !skewed.is_empty() {
                    warnings.push(ImportWarning {
                        scope: "catalog".into(),
                        message: format!(
                            "`{coord}` has multiple versions across modules (catalog pinned `{win}`; kept inline in {})",
                            skewed.into_iter().collect::<Vec<_>>().join(", ")
                        ),
                        help: Some("align these versions in `scpm-workspace.yaml` `catalog:` if they should match".into()),
                    });
                }
                catalog.insert(coord, Ver(win));
            }
        }
    } else if !single_module {
        toolchain_scala = default_scala.clone().map(Ver);
    }

    // 5. Build final ModulePlans (diffing cross-built snapshots + rewriting catalog refs).
    let mut modules = Vec::with_capacity(raw_modules.len());
    for mut m in raw_modules {
        if !single_module && !opts.no_catalog {
            for snap in &mut m.snapshots {
                for map in [
                    &mut snap.dependencies,
                    &mut snap.provided_dependencies,
                    &mut snap.runtime_dependencies,
                    &mut snap.test_dependencies,
                    &mut snap.compiler_plugins,
                ] {
                    for (coord, spec) in map.iter_mut() {
                        if let Some(cat_ver) = catalog.get(coord)
                            && spec.version().as_str() == cat_ver.as_str()
                        {
                            set_dep_version(spec, Ver("catalog".into()));
                        }
                    }
                }
            }
        }

        let dir_name = if m.rel_dir == "." {
            root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            Path::new(&m.rel_dir).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        };

        let mut file = build_module_file(&m.snapshots, m.java_only, default_scala.as_deref());
        if m.name != dir_name {
            file.name = Some(m.name.clone());
        }
        if single_module || m.organization.as_deref() != ws_org.as_deref() {
            file.organization = m.organization.clone();
        }
        file.version = m.version;
        file.main_class = m.main_class;
        file.jvm_options = m.jvm_options;
        file.env = m.env;
        file.publish = m.publish;
        file.version_scheme = m.version_scheme;

        let variant_ids: Vec<String> = m
            .snapshots
            .iter()
            .map(|s| match &s.scala {
                Some(sv) => format!("{}@jvm-{}", m.name, sv.binary),
                None => format!("{}@jvm", m.name),
            })
            .collect();

        modules.push(ModulePlan {
            sbt_id: m.proj.id.clone(),
            name: m.name,
            dir: m.rel_dir,
            is_single_module: single_module,
            file,
            variant_ids,
        });
    }

    let workspace = if single_module {
        Some(WorkspacePlan {
            modules: Vec::new(),
            organization: ws_org,
            toolchain_scala: None,
            repositories,
            catalog: IndexMap::new(),
            overrides,
            ide_semanticdb,
        })
    } else {
        let non_root_dirs: Vec<String> = modules.iter().filter(|m| m.dir != ".").map(|m| m.dir.clone()).collect();
        let mod_patterns = compute_modules_patterns(root, &non_root_dirs);
        Some(WorkspacePlan {
            modules: mod_patterns,
            organization: ws_org,
            toolchain_scala,
            repositories,
            catalog,
            overrides,
            ide_semanticdb,
        })
    };

    Ok(ImportPlan { single_module, workspace, modules, skipped_aggregates, plugin_mappings, warnings })
}

fn set_dep_version(spec: &mut DepSpec, v: Ver) {
    match spec {
        DepSpec::Version(old) => *old = v,
        DepSpec::Detailed(d) => d.version = v,
    }
}

#[derive(Debug, Clone)]
struct NormalizedSnapshot {
    scala: Option<ScalaVersion>,
    dependencies: IndexMap<String, DepSpec>,
    provided_dependencies: IndexMap<String, DepSpec>,
    runtime_dependencies: IndexMap<String, DepSpec>,
    test_dependencies: IndexMap<String, DepSpec>,
    compiler_plugins: IndexMap<String, DepSpec>,
    scalac_options: Vec<String>,
    javac_options: Vec<String>,
    release: Option<Ver>,
    sources: Option<Vec<String>>,
    resources: Option<Vec<String>>,
    test_sources: Option<Vec<String>>,
    test_resources: Option<Vec<String>>,
    had_semanticdb: bool,
}

fn declared_scala_versions(proj: &SbtProjectExport) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for v in proj
        .snapshots
        .iter()
        .filter_map(|s| s.scala_version.as_deref())
        .chain(proj.cross_scala_versions.iter().map(String::as_str))
        .chain(proj.scala_version.as_deref())
    {
        if !v.trim().is_empty() && seen.insert(v.to_string()) {
            out.push(v.to_string());
        }
    }
    out
}

fn has_any_supported_scala(proj: &SbtProjectExport) -> bool {
    let declared = declared_scala_versions(proj);
    declared.iter().any(|v| ScalaVersion::parse(v).is_ok())
}

fn is_empty_aggregate(root: &Path, rel_dir: &str, proj: &SbtProjectExport) -> bool {
    if proj.aggregate.is_empty() || proj.main_class.as_ref().is_some_and(|s| !s.trim().is_empty()) {
        return false;
    }
    if !proj.dependencies.is_empty() {
        return false;
    }
    let has_explicit_deps = proj
        .snapshots
        .iter()
        .any(|s| s.library_dependencies.iter().any(|d| !is_auto_scala_dep(d) && !is_internal_sbt_config(d)));
    if has_explicit_deps {
        return false;
    }
    let mod_dir = if rel_dir == "." { root.to_path_buf() } else { root.join(rel_dir) };
    // Check both reported source dirs and standard src/main + src/test under the project dir.
    let mut dirs_to_check: Vec<PathBuf> = vec![
        mod_dir.join("src/main/scala"),
        mod_dir.join("src/main/java"),
        mod_dir.join("src/test/scala"),
        mod_dir.join("src/test/java"),
    ];
    for snap in &proj.snapshots {
        for d in snap.compile_source_dirs.iter().chain(&snap.test_source_dirs) {
            dirs_to_check.push(PathBuf::from(d));
        }
    }
    !dirs_to_check.into_iter().any(|d| dir_has_source_files(&d))
}

fn dir_has_source_files(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if dir_has_source_files(&path) {
                return true;
            }
        } else if path.is_file()
            && let Some(ext) = path.extension().and_then(|e| e.to_str())
            && matches!(ext, "scala" | "java" | "sc")
        {
            return true;
        }
    }
    false
}

fn is_auto_scala_dep(d: &SbtModuleDep) -> bool {
    d.organization == "org.scala-lang"
        && matches!(d.name.as_str(), "scala-library" | "scala3-library")
        && d.configurations.as_deref().is_none_or(|c| c.trim().eq_ignore_ascii_case("compile"))
}

fn is_internal_sbt_config(d: &SbtModuleDep) -> bool {
    matches!(
        d.configurations.as_deref().map(str::trim),
        Some("scala-tool" | "scala-doc-tool" | "zinc-tool" | "scalafix" | "scalafmt" | "scala-tool->default(compile)")
    )
}

fn choose_module_name(proj: &SbtProjectExport, rel_dir: &str, root: &Path) -> String {
    let from_dir = if rel_dir == "." {
        root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "app".into())
    } else {
        Path::new(rel_dir).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| proj.id.clone())
    };
    for raw in [proj.name.as_str(), proj.id.as_str(), from_dir.as_str()] {
        let candidate = sanitize_module_name(raw);
        if valid_module_name(&candidate) {
            return candidate;
        }
    }
    "module".to_string()
}

fn sanitize_module_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 && !prev_sep && !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if ch.is_ascii_lowercase() || ch.is_ascii_digit() || "._-".contains(ch) {
            out.push(ch);
            prev_sep = "-_.".contains(ch);
        } else if !out.is_empty() && !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    out.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string()
}

fn relative_dir(export_root: &Path, actual_root: &Path, target: &Path) -> Option<String> {
    if let Ok(rel) = target.strip_prefix(export_root) {
        return Some(if rel.as_os_str().is_empty() { ".".into() } else { slash_str(rel) });
    }
    if let Ok(rel) = target.strip_prefix(actual_root) {
        return Some(if rel.as_os_str().is_empty() { ".".into() } else { slash_str(rel) });
    }
    None
}

fn relative_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map(slash_str).unwrap_or_else(|_| path.display().to_string())
}

fn slash_str(p: &Path) -> String {
    p.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[allow(clippy::too_many_arguments)]
fn normalize_snapshots(
    proj: &SbtProjectExport,
    java_only: bool,
    root: &Path,
    mod_dir_abs: &Path,
    sbt_to_module: &HashMap<String, String>,
    skipped_projects: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> Vec<NormalizedSnapshot> {
    let raw_snaps: Vec<&SbtVariantSnapshot> =
        if proj.snapshots.is_empty() { Vec::new() } else { proj.snapshots.iter().collect() };

    // Filter out unsupported Scala versions and deduplicate same binary version.
    let mut selected: Vec<(Option<ScalaVersion>, &SbtVariantSnapshot)> = Vec::new();
    if java_only {
        if let Some(first) = raw_snaps.first() {
            selected.push((None, *first));
        }
    } else {
        let mut by_binary: IndexMap<String, Vec<(ScalaVersion, &SbtVariantSnapshot)>> = IndexMap::new();
        for snap in raw_snaps {
            let Some(ver) = snap.scala_version.as_deref() else { continue };
            match ScalaVersion::parse(ver) {
                Ok(sv) => {
                    by_binary.entry(sv.binary.clone()).or_default().push((sv, snap));
                }
                Err(e) => {
                    warnings.push(ImportWarning {
                        scope: proj.id.clone(),
                        message: format!("skipped Scala version `{ver}`: {e}"),
                        help: None,
                    });
                }
            }
        }
        for (bin, mut list) in by_binary {
            if list.len() > 1 {
                let picked_idx = proj
                    .scala_version
                    .as_deref()
                    .and_then(|cur| list.iter().position(|(sv, _)| sv.full == cur))
                    .unwrap_or(list.len() - 1);
                let picked = list.swap_remove(picked_idx);
                let dropped: Vec<String> = list.into_iter().map(|(sv, _)| sv.full).collect();
                warnings.push(ImportWarning {
                    scope: proj.id.clone(),
                    message: format!(
                        "multiple Scala {bin}.x versions ({}) were collapsed to `{}` (scpm allows one version per binary series)",
                        dropped.join(", "),
                        picked.0.full
                    ),
                    help: None,
                });
                selected.push((Some(picked.0), picked.1));
            } else if let Some((sv, snap)) = list.pop() {
                selected.push((Some(sv), snap));
            }
        }
    }

    if selected.is_empty() {
        // Fallback so every surviving module has at least one variant.
        let fallback_scala =
            if java_only { None } else { proj.scala_version.as_deref().and_then(|v| ScalaVersion::parse(v).ok()) };
        let empty = SbtVariantSnapshot::default();
        return vec![convert_one_snapshot(
            proj,
            fallback_scala,
            &empty,
            root,
            mod_dir_abs,
            sbt_to_module,
            skipped_projects,
            warnings,
        )];
    }

    selected
        .into_iter()
        .map(|(sv, snap)| {
            convert_one_snapshot(proj, sv, snap, root, mod_dir_abs, sbt_to_module, skipped_projects, warnings)
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DepScope {
    Compile = 0,
    Provided = 1,
    Runtime = 2,
    Test = 3,
    Plugin = 4,
}

#[allow(clippy::too_many_arguments)]
fn convert_one_snapshot(
    proj: &SbtProjectExport,
    scala: Option<ScalaVersion>,
    snap: &SbtVariantSnapshot,
    root: &Path,
    mod_dir_abs: &Path,
    sbt_to_module: &HashMap<String, String>,
    skipped_projects: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> NormalizedSnapshot {
    let mut dependencies = IndexMap::new();
    let mut provided_dependencies = IndexMap::new();
    let mut runtime_dependencies = IndexMap::new();
    let mut test_dependencies = IndexMap::new();
    let mut compiler_plugins = IndexMap::new();

    // Workspace project dependencies:
    for dep in &proj.dependencies {
        if let Some(target_mod) = sbt_to_module.get(&dep.project) {
            let scopes = parse_project_dep_scopes(&proj.id, &dep.project, dep.configuration.as_deref(), warnings);
            for sc in scopes {
                let target_map = match sc {
                    DepScope::Compile => &mut dependencies,
                    DepScope::Provided => &mut provided_dependencies,
                    DepScope::Runtime => &mut runtime_dependencies,
                    DepScope::Test => &mut test_dependencies,
                    DepScope::Plugin => continue,
                };
                target_map.insert(target_mod.clone(), DepSpec::Version(Ver("workspace:*".into())));
            }
        } else if let Some(reason) = skipped_projects.get(&dep.project) {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!("dropped dependency on skipped project `{}` ({reason})", dep.project),
                help: None,
            });
        } else {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!("dropped dependency on unknown sbt project `{}`", dep.project),
                help: None,
            });
        }
    }

    // Track first declared version per coordinate so conflicting versions across scopes don't fail load.
    let mut seen_coords: HashMap<String, (DepScope, String)> = HashMap::new();
    let mut had_semanticdb = false;

    for dep in &snap.library_dependencies {
        if is_internal_sbt_config(dep) {
            continue;
        }
        if proj.auto_scala_library && is_auto_scala_dep(dep) {
            continue;
        }
        if dep.organization == "org.scalameta" && dep.name == "semanticdb-scalac" {
            had_semanticdb = true;
            continue;
        }

        let Some(scopes) = parse_external_dep_scopes(&proj.id, dep, warnings) else { continue };
        let Some(coord_str) = format_coord(&proj.id, dep, scala.as_ref(), scala.is_some(), warnings) else { continue };
        let rev = dep.revision.trim();
        match VersionSpec::parse(rev) {
            Ok(VersionSpec::Exact { .. }) => {}
            _ => {
                warnings.push(ImportWarning {
                    scope: proj.id.clone(),
                    message: format!(
                        "skipped `{coord_str}` with non-exact version `{rev}` (scpm requires exact versions)"
                    ),
                    help: Some("pin an exact version in `scpm.yaml` or `scpm-workspace.yaml` `catalog:`".into()),
                });
                continue;
            }
        }

        let spec = build_dep_spec(dep, rev);
        for sc in scopes {
            if sc != DepScope::Plugin {
                if let Some((prev_scope, prev_ver)) = seen_coords.get(&coord_str) {
                    if prev_ver != rev {
                        warnings.push(ImportWarning {
                            scope: proj.id.clone(),
                            message: format!(
                                "`{coord_str}` has conflicting versions `{prev_ver}` ({prev_scope:?}) and `{rev}` ({sc:?}); kept `{prev_ver}`"
                            ),
                            help: None,
                        });
                        continue;
                    }
                } else {
                    seen_coords.insert(coord_str.clone(), (sc, rev.to_string()));
                }
            }

            let target_map = match sc {
                DepScope::Compile => &mut dependencies,
                DepScope::Provided => &mut provided_dependencies,
                DepScope::Runtime => &mut runtime_dependencies,
                DepScope::Test => &mut test_dependencies,
                DepScope::Plugin => &mut compiler_plugins,
            };
            target_map.insert(coord_str.clone(), spec.clone());
        }
    }

    // Options and release target lifting.
    if !snap.test_scalac_options.is_empty() && snap.test_scalac_options != snap.scalac_options {
        warnings.push(ImportWarning {
            scope: proj.id.clone(),
            message:
                "`Test / scalacOptions` differs from `Compile / scalacOptions`; scpm applies `scalacOptions` to both"
                    .into(),
            help: None,
        });
    }
    if !snap.test_javac_options.is_empty() && snap.test_javac_options != snap.javac_options {
        warnings.push(ImportWarning {
            scope: proj.id.clone(),
            message: "`Test / javacOptions` differs from `Compile / javacOptions`; scpm applies `javacOptions` to both"
                .into(),
            help: None,
        });
    }

    let (cleaned_scalac, scalac_release, scalac_semdb) = clean_scalac_options(&proj.id, &snap.scalac_options, warnings);
    had_semanticdb |= scalac_semdb;
    let (cleaned_javac, javac_release) = extract_javac_release(&snap.javac_options);

    let (scalac_options, javac_options, release) = match (scalac_release, javac_release) {
        (Some(sr), Some(jr)) if sr != jr => {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "`scalacOptions` release (`{sr}`) differs from `javacOptions` `--release` (`{jr}`); kept raw compiler flags"
                ),
                help: None,
            });
            (strip_semanticdb_flags(&snap.scalac_options), snap.javac_options.clone(), None)
        }
        (Some(r), _) | (_, Some(r)) => (cleaned_scalac, cleaned_javac, Some(Ver(r))),
        (None, None) => (cleaned_scalac, cleaned_javac, None),
    };

    // Source and resource directories.
    let platform = Platform::Jvm;
    let sources = compute_custom_dirs(
        &proj.id,
        "sources",
        root,
        mod_dir_abs,
        &snap.compile_source_dirs,
        &default_source_dirs(mod_dir_abs, "main", platform, scala.as_ref()),
        warnings,
    );
    let resources = compute_custom_dirs(
        &proj.id,
        "resources",
        root,
        mod_dir_abs,
        &snap.compile_resource_dirs,
        &[mod_dir_abs.join("src/main/resources")],
        warnings,
    );
    let test_sources = compute_custom_dirs(
        &proj.id,
        "testSources",
        root,
        mod_dir_abs,
        &snap.test_source_dirs,
        &default_source_dirs(mod_dir_abs, "test", platform, scala.as_ref()),
        warnings,
    );
    let test_resources = compute_custom_dirs(
        &proj.id,
        "testResources",
        root,
        mod_dir_abs,
        &snap.test_resource_dirs,
        &[mod_dir_abs.join("src/test/resources")],
        warnings,
    );

    NormalizedSnapshot {
        scala,
        dependencies,
        provided_dependencies,
        runtime_dependencies,
        test_dependencies,
        compiler_plugins,
        scalac_options,
        javac_options,
        release,
        sources,
        resources,
        test_sources,
        test_resources,
        had_semanticdb,
    }
}

fn parse_project_dep_scopes(
    from_id: &str,
    to_id: &str,
    config: Option<&str>,
    warnings: &mut Vec<ImportWarning>,
) -> Vec<DepScope> {
    let Some(raw) = config.map(str::trim).filter(|s| !s.is_empty()) else {
        return vec![DepScope::Compile];
    };
    let mut scopes = Vec::new();
    let mut has_test_to_test = false;
    for part in raw.split(';') {
        let p = part.trim().to_ascii_lowercase();
        let (lhs, rhs) = p.split_once("->").unwrap_or((&p, "compile"));
        if rhs.contains("test") {
            has_test_to_test = true;
        }
        match lhs.trim() {
            "compile" | "" => scopes.push(DepScope::Compile),
            "provided" => scopes.push(DepScope::Provided),
            "runtime" => scopes.push(DepScope::Runtime),
            "test" => scopes.push(DepScope::Test),
            "it" | "integrationtest" => {
                scopes.push(DepScope::Test);
                warnings.push(ImportWarning {
                    scope: from_id.to_string(),
                    message: format!("mapped `IntegrationTest` project dependency on `{to_id}` to `testDependencies`"),
                    help: None,
                });
            }
            other => {
                warnings.push(ImportWarning {
                    scope: from_id.to_string(),
                    message: format!(
                        "mapped custom project dependency configuration `{other}` on `{to_id}` to `dependencies`"
                    ),
                    help: None,
                });
                scopes.push(DepScope::Compile);
            }
        }
    }
    if has_test_to_test {
        warnings.push(ImportWarning {
            scope: from_id.to_string(),
            message: format!(
                "`{from_id}` depends on `{to_id}` with `test->test`; scpm `workspace:*` dependencies expose main outputs only"
            ),
            help: Some("extract shared test helpers into a regular module and depend on it in `testDependencies`".to_string()),
        });
    }
    scopes.sort();
    scopes.dedup();
    scopes
}

fn parse_external_dep_scopes(
    proj_id: &str,
    dep: &SbtModuleDep,
    warnings: &mut Vec<ImportWarning>,
) -> Option<Vec<DepScope>> {
    let Some(raw) = dep.configurations.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(vec![DepScope::Compile]);
    };
    let mut scopes = Vec::new();
    for part in raw.split([',', ';']) {
        let token = part.trim().to_ascii_lowercase();
        let lhs = token.split("->").next().unwrap_or(&token).trim();
        match lhs {
            "" | "compile" => scopes.push(DepScope::Compile),
            "provided" | "compile-internal" => scopes.push(DepScope::Provided),
            "optional" => {
                scopes.push(DepScope::Provided);
                warnings.push(ImportWarning {
                    scope: proj_id.to_string(),
                    message: format!(
                        "mapped `Optional` dependency `{}:{}` to `providedDependencies`",
                        dep.organization, dep.name
                    ),
                    help: None,
                });
            }
            "runtime" => scopes.push(DepScope::Runtime),
            "test" | "test-internal" => scopes.push(DepScope::Test),
            "it" | "integrationtest" => {
                scopes.push(DepScope::Test);
                warnings.push(ImportWarning {
                    scope: proj_id.to_string(),
                    message: format!(
                        "mapped `IntegrationTest` dependency `{}:{}` to `testDependencies`",
                        dep.organization, dep.name
                    ),
                    help: None,
                });
            }
            "plugin" => scopes.push(DepScope::Plugin),
            other => {
                warnings.push(ImportWarning {
                    scope: proj_id.to_string(),
                    message: format!(
                        "skipped dependency `{}:{}` with unsupported sbt configuration `{other}`",
                        dep.organization, dep.name
                    ),
                    help: None,
                });
            }
        }
    }
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty() { None } else { Some(scopes) }
}

fn format_coord(
    proj_id: &str,
    dep: &SbtModuleDep,
    scala: Option<&ScalaVersion>,
    allow_cross: bool,
    warnings: &mut Vec<ImportWarning>,
) -> Option<String> {
    let org = dep.organization.trim();
    let name = dep.name.trim();
    let cv = dep.cross_version.trim();

    let (sep, final_name) = match cv {
        "java" => (":", name.to_string()),
        "binary" => ("::", name.to_string()),
        "full" => (":::", name.to_string()),
        "patch" => {
            warnings.push(ImportWarning {
                scope: proj_id.to_string(),
                message: format!(
                    "mapped `CrossVersion.patch` on `{org}:{name}` to full cross-version `{org}:::{name}`"
                ),
                help: None,
            });
            (":::", name.to_string())
        }
        "for3Use2_13" => {
            if scala.is_some_and(|s| s.binary == "3") || (scala.is_none() && allow_cross) {
                (":", format!("{name}_2.13"))
            } else {
                ("::", name.to_string())
            }
        }
        "for2_13Use3" => {
            if scala.is_some_and(|s| s.binary == "2.13") || (scala.is_none() && allow_cross) {
                (":", format!("{name}_3"))
            } else {
                ("::", name.to_string())
            }
        }
        other if other.starts_with("constant:") => {
            let suffix = other.strip_prefix("constant:").unwrap_or("");
            if suffix.is_empty() { (":", name.to_string()) } else { (":", format!("{name}{suffix}")) }
        }
        _ => ("::", name.to_string()),
    };

    let candidate = format!("{org}{sep}{final_name}");
    if let Err(e) = Coord::parse(&candidate) {
        warnings.push(ImportWarning {
            scope: proj_id.to_string(),
            message: format!("skipped dependency `{candidate}`: {e}"),
            help: None,
        });
        return None;
    }
    if !allow_cross && sep != ":" {
        warnings.push(ImportWarning {
            scope: proj_id.to_string(),
            message: format!("skipped cross-versioned dependency `{candidate}` in Java-only module (`scala: none`)"),
            help: Some("Java-only modules require an explicit artifact suffix with a single `:`".into()),
        });
        return None;
    }
    Some(candidate)
}

fn build_dep_spec(dep: &SbtModuleDep, rev: &str) -> DepSpec {
    let exclude: Vec<String> = dep
        .exclusions
        .iter()
        .filter(|e| !e.organization.is_empty() && !e.name.is_empty())
        .map(|e| format!("{}:{}", e.organization, e.name))
        .collect();
    let classifier = dep.artifacts.iter().find_map(|a| a.classifier.clone()).filter(|c| !c.is_empty());
    let kind = dep.artifacts.iter().find_map(|a| {
        let k = a.kind.trim();
        if !k.is_empty() && k != "jar" { Some(k.to_string()) } else { None }
    });
    let transitive = (!dep.is_transitive).then_some(false);
    if exclude.is_empty() && classifier.is_none() && kind.is_none() && transitive.is_none() {
        DepSpec::Version(Ver(rev.to_string()))
    } else {
        DepSpec::Detailed(DepDetails {
            version: Ver(rev.to_string()),
            exclude,
            classifier,
            kind,
            transitive,
            natives: None,
        })
    }
}

fn clean_scalac_options(
    proj_id: &str,
    opts: &[String],
    warnings: &mut Vec<ImportWarning>,
) -> (Vec<String>, Option<String>, bool) {
    let mut cleaned = Vec::new();
    let mut release: Option<String> = None;
    let mut semanticdb = false;
    let mut i = 0usize;
    while i < opts.len() {
        let opt = &opts[i];
        if opt == "-Xsemanticdb"
            || opt.starts_with("-P:semanticdb:")
            || opt.starts_with("-Xplugin:") && opt.contains("semanticdb")
        {
            semanticdb = true;
            i += 1;
            continue;
        }
        if let Some(jar) = opt.strip_prefix("-Xplugin:") {
            warnings.push(ImportWarning {
                scope: proj_id.to_string(),
                message: format!("dropped machine-local compiler plugin flag `-Xplugin:{jar}`"),
                help: Some("declare compiler plugins via `compilerPlugins:` in `scpm.yaml`".into()),
            });
            i += 1;
            continue;
        }
        if let Some(val) = opt.strip_prefix("-release:").or_else(|| opt.strip_prefix("-java-output-version:"))
            && let Some(norm) = normalize_release_num(val)
        {
            release = Some(norm);
            i += 1;
            continue;
        }
        if (opt == "-release" || opt == "--release" || opt == "-java-output-version")
            && let Some(next) = opts.get(i + 1)
            && let Some(norm) = normalize_release_num(next)
        {
            release = Some(norm);
            i += 2;
            continue;
        }
        cleaned.push(opt.clone());
        i += 1;
    }
    (cleaned, release, semanticdb)
}

fn strip_semanticdb_flags(opts: &[String]) -> Vec<String> {
    opts.iter()
        .filter(|opt| {
            *opt != "-Xsemanticdb"
                && !opt.starts_with("-P:semanticdb:")
                && !(opt.starts_with("-Xplugin:") && opt.contains("semanticdb"))
        })
        .cloned()
        .collect()
}

fn extract_javac_release(opts: &[String]) -> (Vec<String>, Option<String>) {
    let mut cleaned = Vec::new();
    let mut release = None;
    let mut i = 0usize;
    while i < opts.len() {
        if opts[i] == "--release"
            && let Some(next) = opts.get(i + 1)
            && let Some(norm) = normalize_release_num(next)
        {
            release = Some(norm);
            i += 2;
            continue;
        }
        cleaned.push(opts[i].clone());
        i += 1;
    }
    (cleaned, release)
}

fn normalize_release_num(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(after) = trimmed.strip_prefix("1.")
        && after.parse::<u32>().is_ok()
    {
        return Some(after.to_string());
    }
    if trimmed.parse::<u32>().is_ok() {
        return Some(trimmed.to_string());
    }
    None
}

fn default_source_dirs(
    mod_dir: &Path,
    scope_dir: &str,
    platform: Platform,
    scala: Option<&ScalaVersion>,
) -> Vec<PathBuf> {
    let mut dirs = vec![mod_dir.join(format!("src/{scope_dir}/scala")), mod_dir.join(format!("src/{scope_dir}/java"))];
    for suffix in source_suffixes(platform, scala) {
        let d = mod_dir.join(format!("src/{scope_dir}/scala-{suffix}"));
        if d.is_dir() {
            dirs.push(d);
        }
    }
    dirs
}

fn compute_custom_dirs(
    proj_id: &str,
    field: &str,
    root: &Path,
    mod_dir_abs: &Path,
    actual: &[String],
    defaults: &[PathBuf],
    warnings: &mut Vec<ImportWarning>,
) -> Option<Vec<String>> {
    if actual.is_empty() {
        return None;
    }
    let default_set: BTreeSet<PathBuf> = defaults.iter().map(|p| normalize_lexically(p)).collect();
    let mut extra_present = false;
    let mut resolved = Vec::new();

    for raw in actual {
        let abs = normalize_lexically(Path::new(raw));
        if !abs.starts_with(root) {
            warnings.push(ImportWarning {
                scope: proj_id.to_string(),
                message: format!("dropped `{field}` directory `{raw}` because it is outside the workspace root"),
                help: None,
            });
            continue;
        }
        let is_default = default_set.contains(&abs);
        if !is_default {
            if !abs.exists() {
                // Skip non-existent custom dirs that sbt plugins never populated.
                continue;
            }
            extra_present = true;
        } else if !abs.exists() {
            // Keep default entry only if we end up emitting an explicit list and it exists.
            continue;
        }
        if let Some(rel) = relative_from_module(mod_dir_abs, &abs) {
            resolved.push(rel);
        }
    }

    if !extra_present {
        return None;
    }
    // Deduplicate preserving order.
    let mut seen = BTreeSet::new();
    resolved.retain(|p| seen.insert(p.clone()));
    Some(resolved)
}

fn relative_from_module(from: &Path, to: &Path) -> Option<String> {
    if let Ok(rel) = to.strip_prefix(from) {
        return Some(if rel.as_os_str().is_empty() { ".".into() } else { slash_str(rel) });
    }
    let from_norm = normalize_lexically(from);
    let to_norm = normalize_lexically(to);
    let from_c: Vec<_> = from_norm.components().collect();
    let to_c: Vec<_> = to_norm.components().collect();
    let common = from_c.iter().zip(to_c.iter()).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let mut parts = Vec::new();
    for _ in common..from_c.len() {
        parts.push("..".to_string());
    }
    for c in &to_c[common..] {
        if let Component::Normal(s) = c {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    if parts.is_empty() { Some(".".into()) } else { Some(parts.join("/")) }
}

fn normalize_lexically(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn build_module_file(snapshots: &[NormalizedSnapshot], java_only: bool, ws_default_scala: Option<&str>) -> ModuleFile {
    let mut file = ModuleFile::default();
    if java_only {
        file.scala = Some(OneOrMany::One(Ver("none".into())));
    } else {
        let versions: Vec<String> =
            snapshots.iter().filter_map(|s| s.scala.as_ref().map(|sv| sv.full.clone())).collect();
        if versions.len() == 1 {
            if ws_default_scala != Some(versions[0].as_str()) {
                file.scala = Some(OneOrMany::One(Ver(versions[0].clone())));
            }
        } else if !versions.is_empty() {
            file.scala = Some(OneOrMany::Many(versions.into_iter().map(Ver).collect()));
        }
    }

    if snapshots.len() == 1 {
        let s = &snapshots[0];
        file.dependencies = s.dependencies.clone();
        file.provided_dependencies = s.provided_dependencies.clone();
        file.runtime_dependencies = s.runtime_dependencies.clone();
        file.test_dependencies = s.test_dependencies.clone();
        file.compiler_plugins = s.compiler_plugins.clone();
        file.scalac_options = s.scalac_options.clone();
        file.javac_options = s.javac_options.clone();
        file.release = s.release.clone();
        file.sources = s.sources.clone();
        file.resources = s.resources.clone();
        file.test_sources = s.test_sources.clone();
        file.test_resources = s.test_resources.clone();
        return file;
    }

    // Multi-variant diffing across Scala versions.
    let mut overlays: Vec<(String, ModuleFile)> = snapshots
        .iter()
        .map(|s| {
            let sel = s.scala.as_ref().map(|sv| sv.binary.clone()).unwrap_or_else(|| "jvm".into());
            (sel, ModuleFile::default())
        })
        .collect();

    // Diff dependency maps.
    let dep_maps: Vec<Vec<&IndexMap<String, DepSpec>>> = vec![
        snapshots.iter().map(|s| &s.dependencies).collect(),
        snapshots.iter().map(|s| &s.provided_dependencies).collect(),
        snapshots.iter().map(|s| &s.runtime_dependencies).collect(),
        snapshots.iter().map(|s| &s.test_dependencies).collect(),
        snapshots.iter().map(|s| &s.compiler_plugins).collect(),
    ];
    let out_maps = [
        &mut file.dependencies,
        &mut file.provided_dependencies,
        &mut file.runtime_dependencies,
        &mut file.test_dependencies,
        &mut file.compiler_plugins,
    ];
    for (idx, (snaps_maps, base_out)) in dep_maps.into_iter().zip(out_maps).enumerate() {
        let mut all_keys = Vec::new();
        let mut seen = BTreeSet::new();
        for m in &snaps_maps {
            for k in m.keys() {
                if seen.insert(k.clone()) {
                    all_keys.push(k.clone());
                }
            }
        }
        for key in all_keys {
            let first = snaps_maps[0].get(&key);
            let all_equal = first.is_some() && snaps_maps.iter().all(|m| m.get(&key) == first);
            if all_equal {
                base_out.insert(key, first.unwrap().clone());
            } else {
                for (v_idx, m) in snaps_maps.iter().enumerate() {
                    if let Some(val) = m.get(&key) {
                        let target = match idx {
                            0 => &mut overlays[v_idx].1.dependencies,
                            1 => &mut overlays[v_idx].1.provided_dependencies,
                            2 => &mut overlays[v_idx].1.runtime_dependencies,
                            3 => &mut overlays[v_idx].1.test_dependencies,
                            _ => &mut overlays[v_idx].1.compiler_plugins,
                        };
                        target.insert(key.clone(), val.clone());
                    }
                }
            }
        }
    }

    // Diff scalacOptions & javacOptions keeping multi-token flag pairs together.
    let (base_scalac, per_scalac) =
        diff_option_lists(&snapshots.iter().map(|s| s.scalac_options.as_slice()).collect::<Vec<_>>());
    file.scalac_options = base_scalac;
    for (v_idx, specific) in per_scalac.into_iter().enumerate() {
        overlays[v_idx].1.scalac_options = specific;
    }

    let (base_javac, per_javac) =
        diff_option_lists(&snapshots.iter().map(|s| s.javac_options.as_slice()).collect::<Vec<_>>());
    file.javac_options = base_javac;
    for (v_idx, specific) in per_javac.into_iter().enumerate() {
        overlays[v_idx].1.javac_options = specific;
    }

    // Diff release.
    let first_rel = &snapshots[0].release;
    if snapshots.iter().all(|s| &s.release == first_rel) {
        file.release = first_rel.clone();
    } else {
        for (v_idx, s) in snapshots.iter().enumerate() {
            overlays[v_idx].1.release = s.release.clone();
        }
    }

    // Diff sources/resources.
    diff_opt_vec(&snapshots.iter().map(|s| &s.sources).collect::<Vec<_>>(), &mut file.sources, |v_idx, val| {
        overlays[v_idx].1.sources = val
    });
    diff_opt_vec(&snapshots.iter().map(|s| &s.resources).collect::<Vec<_>>(), &mut file.resources, |v_idx, val| {
        overlays[v_idx].1.resources = val
    });
    diff_opt_vec(
        &snapshots.iter().map(|s| &s.test_sources).collect::<Vec<_>>(),
        &mut file.test_sources,
        |v_idx, val| overlays[v_idx].1.test_sources = val,
    );
    diff_opt_vec(
        &snapshots.iter().map(|s| &s.test_resources).collect::<Vec<_>>(),
        &mut file.test_resources,
        |v_idx, val| overlays[v_idx].1.test_resources = val,
    );

    for (sel, overlay) in overlays {
        if !is_empty_module_overlay(&overlay) {
            file.variants.insert(sel, overlay);
        }
    }

    file
}

fn diff_opt_vec(
    snaps: &[&Option<Vec<String>>],
    base_out: &mut Option<Vec<String>>,
    mut set_overlay: impl FnMut(usize, Option<Vec<String>>),
) {
    let first = snaps[0];
    if snaps.iter().all(|s| *s == first) {
        *base_out = first.clone();
    } else {
        for (i, s) in snaps.iter().enumerate() {
            set_overlay(i, (*s).clone());
        }
    }
}

fn is_empty_module_overlay(m: &ModuleFile) -> bool {
    m.dependencies.is_empty()
        && m.provided_dependencies.is_empty()
        && m.runtime_dependencies.is_empty()
        && m.test_dependencies.is_empty()
        && m.compiler_plugins.is_empty()
        && m.scalac_options.is_empty()
        && m.javac_options.is_empty()
        && m.release.is_none()
        && m.sources.is_none()
        && m.resources.is_none()
        && m.test_sources.is_none()
        && m.test_resources.is_none()
}

/// Groups paired compiler flags (like `["-encoding", "UTF-8"]` or `["-language", "higherKinds"]`)
/// and extracts common option groups shared across all variants into the base list.
pub fn diff_option_lists(lists: &[&[String]]) -> (Vec<String>, Vec<Vec<String>>) {
    let tokenized: Vec<Vec<Vec<String>>> = lists.iter().map(|l| group_option_tokens(l)).collect();
    let mut base_groups: Vec<Vec<String>> = Vec::new();
    let mut seen_in_base: BTreeSet<Vec<String>> = BTreeSet::new();

    if let Some(first) = tokenized.first() {
        for g in first {
            if !seen_in_base.contains(g) && tokenized.iter().all(|other| other.contains(g)) {
                seen_in_base.insert(g.clone());
                base_groups.push(g.clone());
            }
        }
    }

    let base: Vec<String> = base_groups.iter().flat_map(|g| g.iter().cloned()).collect();
    let per_variant = tokenized
        .into_iter()
        .map(|groups| groups.into_iter().filter(|g| !seen_in_base.contains(g)).flat_map(|g| g.into_iter()).collect())
        .collect();
    (base, per_variant)
}

fn group_option_tokens(opts: &[String]) -> Vec<Vec<String>> {
    const TWO_TOKEN_FLAGS: &[&str] = &[
        "-release",
        "--release",
        "-encoding",
        "-source",
        "-target",
        "-language",
        "-java-output-version",
        "-Ybackend-parallelism",
        "-Xmax-inlines",
        "-Xmax-classfile-name",
        "-Xelide-below",
    ];
    let mut groups = Vec::new();
    let mut i = 0usize;
    while i < opts.len() {
        let cur = &opts[i];
        let takes_arg = TWO_TOKEN_FLAGS.contains(&cur.as_str())
            || (cur == "-Xlint" && opts.get(i + 1).is_some_and(|n| !n.starts_with('-')));
        if takes_arg && let Some(next) = opts.get(i + 1) {
            groups.push(vec![cur.clone(), next.clone()]);
            i += 2;
        } else {
            groups.push(vec![cur.clone()]);
            i += 1;
        }
    }
    groups
}

fn merge_compile_test_list(
    proj_name: &str,
    setting: &str,
    compile: &[String],
    test: &[String],
    warnings: &mut Vec<ImportWarning>,
) -> Vec<String> {
    if !compile.is_empty() && !test.is_empty() && compile != test {
        warnings.push(ImportWarning {
            scope: proj_name.to_string(),
            message: format!(
                "`Test / {setting}` differs from `Compile / {setting}`; merged unique options into `jvmOptions`"
            ),
            help: None,
        });
    }
    let mut out = compile.to_vec();
    for item in test {
        if !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

fn merge_compile_test_map(
    proj_name: &str,
    setting: &str,
    compile: &BTreeMap<String, String>,
    test: &BTreeMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> IndexMap<String, String> {
    if !compile.is_empty() && !test.is_empty() && compile != test {
        warnings.push(ImportWarning {
            scope: proj_name.to_string(),
            message: format!("`Test / {setting}` differs from `Compile / {setting}`; merged into `env`"),
            help: None,
        });
    }
    let mut out = IndexMap::new();
    for (k, v) in compile {
        out.insert(k.clone(), v.clone());
    }
    for (k, v) in test {
        out.entry(k.clone()).or_insert_with(|| v.clone());
    }
    out
}

fn parse_version_scheme(
    proj_name: &str,
    raw: Option<&str>,
    warnings: &mut Vec<ImportWarning>,
) -> Option<VersionScheme> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    match raw {
        "early-semver" => Some(VersionScheme::EarlySemver),
        "semver-spec" => Some(VersionScheme::SemverSpec),
        "pvp" => Some(VersionScheme::Pvp),
        "strict" => Some(VersionScheme::Strict),
        "always" => Some(VersionScheme::Always),
        other => {
            warnings.push(ImportWarning {
                scope: proj_name.to_string(),
                message: format!("ignored unrecognized `versionScheme` `{other}`"),
                help: None,
            });
            None
        }
    }
}

fn unanimous_org(orgs: &[Option<&str>]) -> Option<String> {
    let mut uniq: BTreeSet<&str> = BTreeSet::new();
    for o in orgs {
        if let Some(s) = o {
            uniq.insert(*s);
        } else {
            return None;
        }
    }
    if uniq.len() == 1 { uniq.into_iter().next().map(str::to_string) } else { None }
}

fn pick_workspace_scala(module_scalas: &[Vec<String>]) -> Option<String> {
    let mut single_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut all_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for list in module_scalas {
        for v in list {
            *all_counts.entry(v.as_str()).or_default() += 1;
        }
        if list.len() == 1 {
            *single_counts.entry(list[0].as_str()).or_default() += 1;
        }
    }
    let counts = if !single_counts.is_empty() { single_counts } else { all_counts };
    counts.into_iter().max_by(|(va, ca), (vb, cb)| ca.cmp(cb).then_with(|| va.cmp(vb))).map(|(v, _)| v.to_string())
}

fn compute_modules_patterns(root: &Path, non_root_dirs: &[String]) -> Vec<String> {
    if non_root_dirs.is_empty() {
        return Vec::new();
    }
    let mut parents: BTreeSet<String> = BTreeSet::new();
    let mut direct_under_parent = true;
    for dir in non_root_dirs {
        let p = Path::new(dir);
        let parent = p.parent().and_then(|x| x.to_str()).unwrap_or("");
        if parent.is_empty() || parent.contains('/') {
            direct_under_parent = false;
            break;
        }
        parents.insert(parent.to_string());
    }
    if direct_under_parent && parents.len() == 1 {
        let parent = parents.into_iter().next().unwrap();
        let expected: BTreeSet<String> = non_root_dirs.iter().cloned().collect();
        let parent_abs = root.join(&parent);
        let extra_scpm_dir = fs::read_dir(&parent_abs).ok().is_some_and(|entries| {
            entries.flatten().any(|e| {
                let p = e.path();
                if p.is_dir() && p.join("scpm.yaml").is_file() {
                    let rel = format!("{parent}/{}", e.file_name().to_string_lossy());
                    !expected.contains(&rel)
                } else {
                    false
                }
            })
        });
        if !extra_scpm_dir {
            return vec![format!("{parent}/*")];
        }
    }
    let mut sorted: Vec<String> = non_root_dirs.to_vec();
    sorted.sort();
    sorted.dedup();
    sorted
}

fn collect_repositories(export: &SbtBuildExport, warnings: &mut Vec<ImportWarning>) -> Vec<Repository> {
    let mut raw: Vec<&SbtResolver> = export.build_resolvers.iter().collect();
    for p in &export.projects {
        raw.extend(p.resolvers.iter());
    }
    let mut seen_urls = BTreeSet::new();
    let mut seen_ids = BTreeSet::new();
    let mut custom: Vec<RepositoryDef> = Vec::new();
    let mut warned_non_maven = BTreeSet::new();

    for r in raw {
        if r.kind == "maven"
            && let Some(url) = &r.url
        {
            let trimmed = url.trim();
            let lower = trimmed.to_ascii_lowercase();
            if !(lower.starts_with("https://") || lower.starts_with("http://")) {
                if warned_non_maven.insert((r.kind.clone(), r.name.clone())) {
                    warnings.push(ImportWarning {
                        scope: "repositories".into(),
                        message: format!(
                            "skipped Maven resolver `{}` (`{trimmed}`): scpm supports only HTTP/HTTPS repositories",
                            r.name
                        ),
                        help: None,
                    });
                }
                continue;
            }
            let norm = normalize_repo_url(trimmed);
            if is_central_url(&norm) || !seen_urls.insert(norm.clone()) {
                continue;
            }
            let base_id = sanitize_repo_id(&r.name);
            let mut id = base_id.clone();
            let mut idx = 2usize;
            while !seen_ids.insert(id.clone()) || id == "central" {
                id = format!("{base_id}-{idx}");
                idx += 1;
            }
            custom.push(RepositoryDef {
                id,
                url: norm,
                credentials: None,
                allow_insecure_credentials: false,
                exclusive_groups: None,
                also_serves: None,
            });
        } else if r.kind != "maven" && warned_non_maven.insert((r.kind.clone(), r.name.clone())) {
            warnings.push(ImportWarning {
                scope: "repositories".into(),
                message: format!("skipped non-Maven resolver `{}` ({})", r.name, r.kind),
                help: Some(
                    "scpm supports Maven HTTP/HTTPS repositories (`repositories:` in `scpm-workspace.yaml`)".into(),
                ),
            });
        }
    }

    if custom.is_empty() {
        return Vec::new();
    }
    let mut out = vec![Repository::Named("central".into())];
    out.extend(custom.into_iter().map(Repository::Full));
    out
}

fn normalize_repo_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.ends_with('/') { trimmed.to_string() } else { format!("{trimmed}/") }
}

fn is_central_url(norm: &str) -> bool {
    norm == CENTRAL_URL || norm == "https://repo.maven.apache.org/maven2/" || norm == "http://repo1.maven.org/maven2/"
}

fn sanitize_repo_id(name: &str) -> String {
    let s = sanitize_module_name(name);
    if s.is_empty() { "repo".into() } else { s }
}

fn collect_overrides(export: &SbtBuildExport, warnings: &mut Vec<ImportWarning>) -> IndexMap<String, Ver> {
    let mut all: Vec<(&str, &SbtModuleDep)> =
        export.build_dependency_overrides.iter().map(|d| ("workspace", d)).collect();
    for p in &export.projects {
        for d in &p.dependency_overrides {
            all.push((p.id.as_str(), d));
        }
    }
    let mut out: IndexMap<String, Ver> = IndexMap::new();
    for (scope, dep) in all {
        let Some(coord) = format_coord(scope, dep, None, true, warnings) else { continue };
        let rev = dep.revision.trim();
        if !matches!(VersionSpec::parse(rev), Ok(VersionSpec::Exact { .. })) {
            warnings.push(ImportWarning {
                scope: scope.to_string(),
                message: format!("skipped dependencyOverride `{coord}` with non-exact version `{rev}`"),
                help: None,
            });
            continue;
        }
        match out.get(&coord) {
            Some(prev) if prev.as_str() != rev => {
                warnings.push(ImportWarning {
                    scope: scope.to_string(),
                    message: format!(
                        "conflicting `dependencyOverrides` for `{coord}` (`{prev}` vs `{rev}`); kept `{prev}`"
                    ),
                    help: None,
                });
            }
            Some(_) => {}
            None => {
                out.insert(coord, Ver(rev.to_string()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_option_lists_preserving_paired_flags() {
        let a = vec!["-encoding".into(), "UTF-8".into(), "-Xfatal-warnings".into(), "-Wunused:all".into()];
        let b = vec!["-encoding".into(), "UTF-8".into(), "-deprecation".into(), "-Wunused:all".into()];
        let (base, per) = diff_option_lists(&[&a, &b]);
        assert_eq!(base, vec!["-encoding", "UTF-8", "-Wunused:all"]);
        assert_eq!(per[0], vec!["-Xfatal-warnings"]);
        assert_eq!(per[1], vec!["-deprecation"]);
    }

    #[test]
    fn sanitizes_module_names_and_handles_cross_versions() {
        assert_eq!(sanitize_module_name("compileWorker"), "compile-worker");
        assert_eq!(sanitize_module_name("MyApp_2"), "my-app_2");
        let scala3 = ScalaVersion::parse("3.9.0").unwrap();
        let dep = SbtModuleDep {
            organization: "com.lihaoyi".into(),
            name: "ujson".into(),
            revision: "4.0.0".into(),
            cross_version: "for3Use2_13".into(),
            ..Default::default()
        };
        let mut w = Vec::new();
        assert_eq!(format_coord("app", &dep, Some(&scala3), true, &mut w).as_deref(), Some("com.lihaoyi:ujson_2.13"));
        assert!(w.is_empty());
    }

    #[test]
    fn computes_modules_glob_for_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            compute_modules_patterns(tmp.path(), &["modules/core".into(), "modules/app".into()]),
            vec!["modules/*"]
        );
        assert_eq!(compute_modules_patterns(tmp.path(), &["core".into(), "app".into()]), vec!["app", "core"]);
    }
}
