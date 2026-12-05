//! Common sbt plugin mappings and unsupported custom setting/task diagnostics.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::ImportWarning;
use super::sbt_export::{SbtBuildExport, SbtCustomSetting, SbtProjectExport};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PluginMappingKind {
    Mapped,
    Mise,
    Planned,
    Manual,
    Unrecognized,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginMappingReport {
    pub plugin: String,
    pub display_name: String,
    pub kind: PluginMappingKind,
    pub projects: Vec<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

/// Whether `fqcn` is an internal/built-in sbt plugin (`sbt.plugins.*` or `sbt.*Plugin`).
pub fn is_builtin_sbt_plugin(fqcn: &str) -> bool {
    let norm = fqcn.trim_end_matches('$');
    norm.starts_with("sbt.plugins.")
        || matches!(
            norm,
            "sbt.ScriptedPlugin" | "sbt.nio.FileStamper" | "sbt.JUnitXmlReportPlugin" | "sbt.DependencyTreePlugin"
        )
}

pub fn is_scala_js_plugin(fqcn: &str) -> bool {
    let norm = fqcn.trim_end_matches('$');
    norm == "org.scalajs.sbtplugin.ScalaJSPlugin"
        || norm == "org.scalajs.sbtplugin.ScalaJSJUnitPlugin"
        || norm.starts_with("scalajsbundler.")
}

pub fn is_scala_native_plugin(fqcn: &str) -> bool {
    let norm = fqcn.trim_end_matches('$');
    norm == "scala.scalanative.sbtplugin.ScalaNativePlugin"
        || norm == "scala.scalanative.sbtplugin.ScalaNativeJUnitPlugin"
}

pub fn is_publish_plugin(fqcn: &str) -> bool {
    let norm = fqcn.trim_end_matches('$');
    matches!(
        norm,
        "sbtdynver.DynVerPlugin"
            | "com.geirsson.CiReleasePlugin"
            | "xerial.sbt.Sonatype"
            | "com.jsuereth.sbtpgp.SbtPgp"
            | "org.typelevel.sbt.TypelevelCiReleasePlugin"
            | "org.typelevel.sbt.TypelevelSonatypeCiReleasePlugin"
            | "org.typelevel.sbt.TypelevelVersioningPlugin"
    )
}

pub fn is_semanticdb_plugin(fqcn: &str) -> bool {
    fqcn.trim_end_matches('$') == "sbt.plugins.SemanticdbPlugin"
}

struct PluginSpec<'a> {
    display_name: &'a str,
    kind: PluginMappingKind,
    summary: &'static str,
    help: Option<&'static str>,
    warn: bool,
}

fn lookup_plugin(fqcn: &str) -> Option<PluginSpec<'_>> {
    let norm = fqcn.trim_end_matches('$');
    match norm {
        // Built-in sbt plugins with explicit user-visible mappings when noteworthy:
        "sbt.plugins.SemanticdbPlugin" => Some(PluginSpec {
            display_name: "SemanticdbPlugin",
            kind: PluginMappingKind::Mapped,
            summary: "mapped to `ide.semanticdb: true` when enabled",
            help: None,
            warn: false,
        }),
        "sbt.plugins.JUnitXmlReportPlugin" => Some(PluginSpec {
            display_name: "JUnitXmlReportPlugin",
            kind: PluginMappingKind::Mapped,
            summary: "scpm writes JUnit XML reports in `.scpm/out/<variant>/test-reports` by default",
            help: None,
            warn: false,
        }),
        "sbt.plugins.DependencyTreePlugin" => Some(PluginSpec {
            display_name: "DependencyTreePlugin",
            kind: PluginMappingKind::Mapped,
            summary: "replaced by `scpm graph` and `scpm why`",
            help: None,
            warn: false,
        }),

        // Directly mapped compiler/IDE/CI plugins:
        "io.github.davidgregory084.TpolecatPlugin"
        | "org.typelevel.sbt.tpolecat.TpolecatPlugin"
        | "io.github.sbt.tpolecat.TpolecatPlugin"
        | "org.typelevel.sbt.TypelevelSettingsPlugin"
        | "org.typelevel.sbt.TypelevelPlugin"
        | "org.typelevel.sbt.TypelevelKernelPlugin" => Some(PluginSpec {
            display_name: short_name(norm),
            kind: PluginMappingKind::Mapped,
            summary: "evaluated `scalacOptions` were imported directly per variant",
            help: None,
            warn: false,
        }),
        "wartremover.WartRemover" | "org.wartremover.WartRemover" => Some(PluginSpec {
            display_name: "sbt-wartremover",
            kind: PluginMappingKind::Mapped,
            summary: "compiler plugin and `-P:wartremover:` options were imported directly",
            help: None,
            warn: false,
        }),
        "bloop.integrations.sbt.BloopPlugin" => Some(PluginSpec {
            display_name: "sbt-bloop",
            kind: PluginMappingKind::Mapped,
            summary: "replaced by `scpm ide metals`, `scpm idea`, and `scpm bsp --setup`",
            help: None,
            warn: false,
        }),
        "scala.meta.metals.MetalsPlugin" => Some(PluginSpec {
            display_name: "sbt-metals",
            kind: PluginMappingKind::Mapped,
            summary: "replaced by `scpm ide metals` (Metals v2) and `scpm bsp --setup` (Metals v1)",
            help: None,
            warn: false,
        }),
        "org.typelevel.sbt.gha.GenerativePlugin" | "sbtghactions.GenerativePlugin" => Some(PluginSpec {
            display_name: "sbt-github-actions",
            kind: PluginMappingKind::Mapped,
            summary: "use `scpm ci` with `mise` in `.github/workflows/`",
            help: Some("replace generated sbt steps with `jdx/mise-action` + `scpm ci`"),
            warn: true,
        }),
        "com.timushev.sbt.updates.UpdatesPlugin" => Some(PluginSpec {
            display_name: "sbt-updates",
            kind: PluginMappingKind::Planned,
            summary: "covered by planned `scpm outdated` / `scpm update` (Phase 2, #44)",
            help: None,
            warn: true,
        }),
        "net.vonbuchholtz.sbt.dependencycheck.DependencyCheckPlugin" => Some(PluginSpec {
            display_name: "sbt-dependency-check",
            kind: PluginMappingKind::Planned,
            summary: "covered by planned `scpm audit` (Phase 3, #53)",
            help: None,
            warn: true,
        }),

        // Formatters & linters delegated to mise:
        "org.scalafmt.sbt.ScalafmtPlugin" | "org.typelevel.sbt.TypelevelScalafmtPlugin" => Some(PluginSpec {
            display_name: "sbt-scalafmt",
            kind: PluginMappingKind::Mise,
            summary: "run `scalafmt` directly via `mise` instead of sbt",
            help: Some("add `scalafmt` to `mise.toml` (scpm delegates formatting to mise + standalone scalafmt)"),
            warn: true,
        }),
        "scalafix.sbt.ScalafixPlugin" | "org.typelevel.sbt.TypelevelScalafixPlugin" => Some(PluginSpec {
            display_name: "sbt-scalafix",
            kind: PluginMappingKind::Mise,
            summary: "run `scalafix` via `mise` using `ide.semanticdb: true` and `scpm classpath`",
            help: Some(
                "enable `ide.semanticdb: true` in `scpm-workspace.yaml` and invoke standalone `scalafix` via `mise`",
            ),
            warn: true,
        }),

        // Code generators:
        "sbtbuildinfo.BuildInfoPlugin" => Some(PluginSpec {
            display_name: "sbt-buildinfo",
            kind: PluginMappingKind::Planned,
            summary: "generated `BuildInfo` code is not generated by `scpm` yet (planned `generators:` in Phase 2, #51)",
            help: Some(
                "until `generators:` ships, generate `BuildInfo.scala` via a `mise` task or check in a static version object",
            ),
            warn: true,
        }),
        "sbtprotoc.ProtocPlugin" => Some(PluginSpec {
            display_name: "sbt-protoc / ScalaPB",
            kind: PluginMappingKind::Planned,
            summary: "protobuf/ScalaPB codegen is not generated by `scpm` yet (planned `generators:` in Phase 2, #51)",
            help: Some("run `scalapbc` via a `mise` pre-build task or wait for `generators:` (#51)"),
            warn: true,
        }),
        "smithy4s.codegen.Smithy4sCodegenPlugin" => Some(PluginSpec {
            display_name: "smithy4s",
            kind: PluginMappingKind::Planned,
            summary: "Smithy4s codegen is not generated by `scpm` yet (planned `generators:` in Phase 2, #51)",
            help: Some("run `smithy4s-codegen-cli` via a `mise` task or wait for `generators:` (#51)"),
            warn: true,
        }),
        "play.twirl.sbt.SbtTwirl" => Some(PluginSpec {
            display_name: "sbt-twirl",
            kind: PluginMappingKind::Planned,
            summary: "Twirl template compilation is not generated by `scpm` yet (planned `generators:` in Phase 2, #51)",
            help: Some("compile `.scala.html` templates via a `mise` step or wait for `generators:` (#51)"),
            warn: true,
        }),

        // Packaging & distribution:
        "sbtassembly.AssemblyPlugin" => Some(PluginSpec {
            display_name: "sbt-assembly",
            kind: PluginMappingKind::Manual,
            summary: "fat-jar assembly is not built into `scpm`",
            help: Some(
                "build an assembly jar via `coursier bootstrap --assembly` or a `mise` task consuming `scpm classpath --kind runtime`",
            ),
            warn: true,
        }),
        p if p.starts_with("com.typesafe.sbt.packager.") || p.starts_with("com.github.sbt.packager.") => {
            Some(PluginSpec {
                display_name: "sbt-native-packager",
                kind: PluginMappingKind::Manual,
                summary: "Docker/native packaging is not built into `scpm`",
                help: Some(
                    "package outputs with a `Dockerfile` / `mise` task consuming `scpm compile` and `scpm classpath --kind runtime`",
                ),
                warn: true,
            })
        }

        // Cross-platform JS / Native:
        "org.scalajs.sbtplugin.ScalaJSPlugin" | "org.scalajs.sbtplugin.ScalaJSJUnitPlugin" => Some(PluginSpec {
            display_name: "ScalaJSPlugin",
            kind: PluginMappingKind::Planned,
            summary: "`platforms: [js]` is planned for Phase 2 (#46)",
            help: Some("only JVM modules were imported; Scala.js targets require Phase 2 (#46)"),
            warn: true,
        }),
        p if p.starts_with("scalajsbundler.") => Some(PluginSpec {
            display_name: "scalajs-bundler",
            kind: PluginMappingKind::Planned,
            summary: "Scala.js npm bundling is not supported (`platforms: [js]` is planned for Phase 2, #46)",
            help: Some("manage npm dependencies via `package.json` + `mise` once `platforms: [js]` (#46) lands"),
            warn: true,
        }),
        "scala.scalanative.sbtplugin.ScalaNativePlugin" | "scala.scalanative.sbtplugin.ScalaNativeJUnitPlugin" => {
            Some(PluginSpec {
                display_name: "ScalaNativePlugin",
                kind: PluginMappingKind::Planned,
                summary: "`platforms: [native]` is planned for Phase 2 (#46)",
                help: Some("only JVM modules were imported; Scala Native targets require Phase 2 (#46)"),
                warn: true,
            })
        }
        "sbtcrossproject.CrossPlugin" | "org.portablescala.sbtplatformdeps.PlatformDepsPlugin" => Some(PluginSpec {
            display_name: "sbt-crossproject",
            kind: PluginMappingKind::Planned,
            summary: "cross-platform JS/Native targets are skipped until Phase 2 (#46); JVM targets were imported",
            help: None,
            warn: false,
        }),

        // Publishing, versioning & binary compatibility:
        "com.geirsson.CiReleasePlugin"
        | "org.typelevel.sbt.TypelevelCiReleasePlugin"
        | "org.typelevel.sbt.TypelevelSonatypeCiReleasePlugin"
        | "xerial.sbt.Sonatype"
        | "com.jsuereth.sbtpgp.SbtPgp" => Some(PluginSpec {
            display_name: short_name(norm),
            kind: PluginMappingKind::Planned,
            summary: "publishing (`scpm publish -r`) is planned for Phase 4 (#54); `publish` and `versionScheme` were preserved",
            help: Some("keep using sbt or Central tooling for publishing until Phase 4 (`#54`)"),
            warn: true,
        }),
        "sbtdynver.DynVerPlugin"
        | "com.typesafe.sbt.SbtGit"
        | "com.github.sbt.git.GitVersioning"
        | "org.typelevel.sbt.TypelevelVersioningPlugin" => Some(PluginSpec {
            display_name: short_name(norm),
            kind: PluginMappingKind::Planned,
            summary: "dynamic git versioning is mapped to explicit `version:` (managed releases via `scpm version` arrive in Phase 4, #54)",
            help: None,
            warn: true,
        }),
        "com.typesafe.tools.mima.plugin.MimaPlugin" | "org.typelevel.sbt.TypelevelMimaPlugin" => Some(PluginSpec {
            display_name: "sbt-mima",
            kind: PluginMappingKind::Planned,
            summary: "MiMa compatibility checks (`scpm change check`) are planned for Phase 4 (#54); `versionScheme` was preserved",
            help: None,
            warn: true,
        }),

        // Misc common sbt plugins:
        "scoverage.ScoverageSbtPlugin" => Some(PluginSpec {
            display_name: "sbt-scoverage",
            kind: PluginMappingKind::Manual,
            summary: "code coverage instrumentation is not built into `scpm`",
            help: Some("pass `-coverage-out:` (Scala 3) / scalac coverage options if needed outside `scpm`"),
            warn: true,
        }),
        "pl.project13.scala.sbt.JmhPlugin" => Some(PluginSpec {
            display_name: "sbt-jmh",
            kind: PluginMappingKind::Manual,
            summary: "JMH benchmark codegen is not built into `scpm`",
            help: Some(
                "run JMH benchmarks via a `mise` task or keep a dedicated benchmark build until `generators:` (#51)",
            ),
            warn: true,
        }),
        "spray.revolver.RevolverPlugin" => Some(PluginSpec {
            display_name: "sbt-revolver",
            kind: PluginMappingKind::Manual,
            summary: "use `scpm run` (or `watchexec` via `mise` + `scpm run`)",
            help: None,
            warn: true,
        }),
        "mdoc.MdocPlugin"
        | "laika.sbt.LaikaPlugin"
        | "com.typesafe.sbt.site.SitePlugin"
        | "com.github.sbt.site.SitePlugin" => Some(PluginSpec {
            display_name: short_name(norm),
            kind: PluginMappingKind::Manual,
            summary: "documentation site generation is not handled by `scpm`",
            help: Some("run `mdoc` / `laika` via `mise` consuming `scpm classpath`"),
            warn: true,
        }),
        "com.eed3si9n.jarjarabrams.JarJarPlugin" => Some(PluginSpec {
            display_name: "sbt-jarjar-abrams",
            kind: PluginMappingKind::Manual,
            summary: "JAR shading/relocation is not built into `scpm`",
            help: Some("perform shading in a post-compile `mise` packaging step"),
            warn: true,
        }),
        "com.github.sbt.jni.JniPlugin" | "ch.jodersky.sbt.jni.JniPlugin" => Some(PluginSpec {
            display_name: "sbt-jni",
            kind: PluginMappingKind::Manual,
            summary: "native C/C++ JNI compilation is not built into `scpm`",
            help: Some("compile native libraries via `mise` / `cmake` into resources"),
            warn: true,
        }),

        _ => None,
    }
}

fn short_name(fqcn: &str) -> &str {
    fqcn.rsplit('.').next().unwrap_or(fqcn)
}

/// Evaluates all enabled plugins across projects (including skipped JS/Native projects so their
/// plugins are reported cleanly), returning plugin mapping reports and actionable warnings.
pub fn analyze_plugins(
    projects: &[&SbtProjectExport],
    project_display_names: &std::collections::HashMap<String, String>,
) -> (Vec<PluginMappingReport>, Vec<ImportWarning>) {
    let mut by_plugin: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut hints_by_plugin: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for proj in projects {
        let label = project_display_names.get(&proj.id).cloned().unwrap_or_else(|| proj.id.clone());
        for raw_plugin in &proj.auto_plugins {
            let norm = raw_plugin.trim_end_matches('$').to_string();
            // Skip plain built-ins unless they have an explicit noteworthy mapping.
            if is_builtin_sbt_plugin(&norm) && lookup_plugin(&norm).is_none() {
                continue;
            }
            by_plugin.entry(norm.clone()).or_default().insert(label.clone());

            if norm == "sbtbuildinfo.BuildInfoPlugin" {
                let mut parts = Vec::new();
                if let Some(pkg) = &proj.plugin_hints.build_info_package {
                    parts.push(format!("package={pkg}"));
                }
                if let Some(obj) = &proj.plugin_hints.build_info_object {
                    parts.push(format!("object={obj}"));
                }
                if !proj.plugin_hints.build_info_keys.is_empty() {
                    parts.push(format!("keys=[{}]", proj.plugin_hints.build_info_keys.join(", ")));
                }
                if !parts.is_empty() {
                    hints_by_plugin.entry(norm).or_default().push(format!("{label}: {}", parts.join(", ")));
                }
            } else if norm == "sbtassembly.AssemblyPlugin"
                && let Some(mc) = &proj.plugin_hints.assembly_main_class
            {
                hints_by_plugin.entry(norm).or_default().push(format!("{label}: mainClass={mc}"));
            }
        }
    }

    let mut reports = Vec::new();
    let mut warnings = Vec::new();

    for (fqcn, proj_set) in by_plugin {
        let proj_list: Vec<String> = proj_set.into_iter().collect();
        let extra = hints_by_plugin.get(&fqcn).map(|h| format!(" ({})", h.join("; "))).unwrap_or_default();

        if let Some(spec) = lookup_plugin(&fqcn) {
            let display_name = spec.display_name.to_string();
            let summary = format!("{}{extra}", spec.summary);
            let help = spec.help.map(str::to_string);
            let kind = spec.kind;
            if spec.warn {
                warnings.push(ImportWarning {
                    scope: proj_list.join(", "),
                    message: format!("sbt plugin `{display_name}` ({fqcn}): {summary}"),
                    help: help.clone(),
                });
            }
            reports.push(PluginMappingReport { plugin: fqcn, display_name, kind, projects: proj_list, summary, help });
        } else {
            let display = short_name(&fqcn).to_string();
            let summary = format!("unrecognized third-party sbt AutoPlugin `{fqcn}` has no automatic mapping");
            let help = Some(
                "review any settings/tasks it contributes in `build.sbt` and port them to `scpm.yaml` or `mise`"
                    .to_string(),
            );
            warnings.push(ImportWarning { scope: proj_list.join(", "), message: summary.clone(), help: help.clone() });
            reports.push(PluginMappingReport {
                plugin: fqcn,
                display_name: display,
                kind: PluginMappingKind::Unrecognized,
                projects: proj_list,
                summary,
                help,
            });
        }
    }

    (reports, warnings)
}

/// Emits grouped warnings for user-authored custom sbt settings and tasks that `scpm` does not
/// translate automatically.
pub fn collect_custom_setting_warnings(
    export: &SbtBuildExport,
    project_display_names: &std::collections::HashMap<String, String>,
) -> Vec<ImportWarning> {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct GroupKey {
        key: String,
        is_task: bool,
    }
    struct GroupVal {
        locations: BTreeSet<String>,
        projects: BTreeSet<String>,
    }

    let mut groups: BTreeMap<GroupKey, GroupVal> = BTreeMap::new();
    let mut push = |scope_label: &str, cs: &SbtCustomSetting| {
        // Ignore internal sbt-buildinfo / scalafmt / etc. keys if the plugin itself already warns,
        // or keep them? Keep unknown custom settings; suppress pure noise like `ThisBuild / resolvers`
        // (already in HandledKeyLabels).
        let entry = groups
            .entry(GroupKey { key: cs.key.clone(), is_task: cs.is_task })
            .or_insert_with(|| GroupVal { locations: BTreeSet::new(), projects: BTreeSet::new() });
        entry.locations.insert(format!("{}:{}", cs.file, cs.line));
        entry.projects.insert(scope_label.to_string());
    };

    for cs in &export.build_custom_settings {
        push("workspace", cs);
    }
    for proj in &export.projects {
        let label = project_display_names.get(&proj.id).cloned().unwrap_or_else(|| proj.id.clone());
        for cs in &proj.custom_settings {
            push(&label, cs);
        }
    }

    groups
        .into_iter()
        .map(|(k, v)| {
            let kind = if k.is_task { "task" } else { "setting" };
            let locs: Vec<String> = v.locations.into_iter().collect();
            let projs: Vec<String> = v.projects.into_iter().collect();
            ImportWarning {
                scope: projs.join(", "),
                message: format!("unsupported custom sbt {kind} `{}` ({}) was not imported", k.key, locs.join(", ")),
                help: Some(
                    if k.is_task {
                        "move custom build tasks to `mise.toml` or inspect how it affects compilation"
                    } else {
                        "port the custom setting to `scpm.yaml` or inspect how it affects compilation"
                    }
                    .to_string(),
                ),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::sbt_export::SbtPluginHints;

    #[test]
    fn classifies_known_and_unknown_plugins() {
        let proj = SbtProjectExport {
            id: "core".into(),
            auto_plugins: vec![
                "sbt.plugins.JvmPlugin$".into(),
                "org.scalafmt.sbt.ScalafmtPlugin$".into(),
                "sbtbuildinfo.BuildInfoPlugin$".into(),
                "com.example.CustomCompanyPlugin$".into(),
            ],
            plugin_hints: SbtPluginHints {
                build_info_package: Some("com.acme".into()),
                build_info_object: Some("BuildInfo".into()),
                build_info_keys: vec!["name".into(), "version".into()],
                assembly_main_class: None,
            },
            ..Default::default()
        };
        let names = [("core".to_string(), "core".to_string())].into_iter().collect();
        let (reports, warnings) = analyze_plugins(&[&proj], &names);
        assert_eq!(reports.len(), 3, "plain JvmPlugin should be skipped");
        assert!(reports.iter().any(|r| r.display_name == "sbt-scalafmt" && r.kind == PluginMappingKind::Mise));
        assert!(reports.iter().any(|r| r.display_name == "sbt-buildinfo" && r.summary.contains("package=com.acme")));
        assert!(
            reports
                .iter()
                .any(|r| r.plugin == "com.example.CustomCompanyPlugin" && r.kind == PluginMappingKind::Unrecognized)
        );
        assert_eq!(warnings.len(), 3);
    }
}
