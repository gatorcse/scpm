//! Integration tests for `scpm import sbt` (fixture-based and live sbt E2E).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use serde_json::Value;

use scpm::import::sbt_export::{
    SbtArtifact, SbtBuildExport, SbtCustomSetting, SbtExclusion, SbtModuleDep, SbtPluginHints, SbtProjectDep,
    SbtProjectExport, SbtResolver, SbtVariantSnapshot,
};

use crate::{support, test_cache};

fn scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    let config = test_cache::empty_user_config();
    cmd.arg("-C").arg(dir).env("SCPM_CONFIG", config);
    cmd
}

fn write_export(dir: &Path, export: &SbtBuildExport) -> PathBuf {
    let p = dir.join("sbt-export.json");
    fs::write(&p, serde_json::to_string_pretty(export).unwrap()).unwrap();
    p
}

fn base_dep(org: &str, name: &str, rev: &str, cross: &str) -> SbtModuleDep {
    SbtModuleDep {
        organization: org.into(),
        name: name.into(),
        revision: rev.into(),
        cross_version: cross.into(),
        configurations: None,
        is_transitive: true,
        exclusions: Vec::new(),
        artifacts: Vec::new(),
    }
}

#[test]
fn single_module_import_from_export_loads_with_scpm_config() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("src/main/scala")).unwrap();
    fs::write(root.join("src/main/scala/Main.scala"), "object Main extends App\n").unwrap();

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "myApp".into(),
        projects: vec![SbtProjectExport {
            id: "myApp".into(),
            name: "my-app".into(),
            base: root.display().to_string(),
            is_root: true,
            cross_paths: true,
            auto_scala_library: true,
            scala_version: Some("3.9.0".into()),
            cross_scala_versions: vec!["3.9.0".into()],
            organization: Some("com.acme".into()),
            main_class: Some("com.acme.Main".into()),
            publish_artifact: true,
            snapshots: vec![SbtVariantSnapshot {
                scala_version: Some("3.9.0".into()),
                library_dependencies: vec![
                    base_dep("org.scala-lang", "scala3-library", "3.9.0", "binary"),
                    base_dep("org.typelevel", "cats-core", "2.13.0", "binary"),
                    SbtModuleDep {
                        configurations: Some("test".into()),
                        ..base_dep("org.scalameta", "munit", "1.2.1", "binary")
                    },
                ],
                scalac_options: vec!["-deprecation".into(), "-Xfatal-warnings".into()],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };

    let export_path = write_export(&root, &export);
    scpm(&root).args(["import", "sbt", "--from-export"]).arg(&export_path).assert().success();

    assert!(root.join("scpm.yaml").is_file());
    assert!(!root.join("scpm-workspace.yaml").exists());
    assert!(root.join(".gitignore").is_file());
    assert!(fs::read_to_string(root.join(".gitignore")).unwrap().contains(".scpm/"));

    let out = scpm(&root).args(["--json", "config"]).assert().success().get_output().stdout.clone();
    let cfg: Value = serde_json::from_slice(&out).unwrap();
    let variants = cfg.as_array().unwrap();
    assert_eq!(variants.len(), 1);
    assert_eq!(variants[0]["id"], "my-app@jvm-3");
    assert_eq!(variants[0]["mainClass"], "com.acme.Main");
    assert_eq!(variants[0]["organization"], "com.acme");
    assert_eq!(variants[0]["scalacOptions"], serde_json::json!(["-deprecation", "-Xfatal-warnings"]));
}

#[test]
fn multi_module_import_hoists_catalog_repos_overrides_and_workspace_deps() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("modules/core/src/main/scala")).unwrap();
    fs::create_dir_all(root.join("modules/app/src/main/scala")).unwrap();
    fs::write(root.join("modules/core/src/main/scala/Core.scala"), "object Core\n").unwrap();
    fs::write(root.join("modules/app/src/main/scala/App.scala"), "object App\n").unwrap();

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "root".into(),
        build_organization: Some("com.acme".into()),
        build_resolvers: vec![
            SbtResolver {
                kind: "maven".into(),
                name: "Sonatype Snapshots".into(),
                url: Some("https://s01.oss.sonatype.org/content/repositories/snapshots".into()),
            },
            SbtResolver { kind: "URLRepository".into(), name: "legacy-ivy".into(), url: None },
        ],
        build_dependency_overrides: vec![base_dep("com.google.guava", "guava", "33.3.1-jre", "java")],
        projects: vec![
            SbtProjectExport {
                id: "root".into(),
                name: "root".into(),
                base: root.display().to_string(),
                is_root: true,
                aggregate: vec!["core".into(), "app".into()],
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("3.9.0".into()),
                ..Default::default()
            },
            SbtProjectExport {
                id: "core".into(),
                name: "core".into(),
                base: root.join("modules/core").display().to_string(),
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("3.9.0".into()),
                organization: Some("com.acme".into()),
                snapshots: vec![SbtVariantSnapshot {
                    scala_version: Some("3.9.0".into()),
                    library_dependencies: vec![
                        base_dep("org.typelevel", "cats-core", "2.13.0", "binary"),
                        SbtModuleDep {
                            configurations: Some("test".into()),
                            ..base_dep("org.scalameta", "munit", "1.2.1", "binary")
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
            SbtProjectExport {
                id: "app".into(),
                name: "app".into(),
                base: root.join("modules/app").display().to_string(),
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("3.9.0".into()),
                organization: Some("com.acme".into()),
                dependencies: vec![SbtProjectDep {
                    project: "core".into(),
                    configuration: Some("compile->compile".into()),
                }],
                snapshots: vec![SbtVariantSnapshot {
                    scala_version: Some("3.9.0".into()),
                    library_dependencies: vec![
                        base_dep("org.typelevel", "cats-core", "2.13.0", "binary"),
                        SbtModuleDep {
                            configurations: Some("test".into()),
                            ..base_dep("org.scalameta", "munit", "1.2.1", "binary")
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let export_path = write_export(&root, &export);
    let out = scpm(&root)
        .args(["--json", "import", "sbt", "--from-export"])
        .arg(&export_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(report["kind"], "workspace");
    assert_eq!(report["skippedAggregates"], serde_json::json!(["root"]));
    assert!(
        report["warnings"].as_array().unwrap().iter().any(|w| w["message"].as_str().unwrap().contains("legacy-ivy"))
    );

    let ws_yaml = fs::read_to_string(root.join("scpm-workspace.yaml")).unwrap();
    assert!(ws_yaml.contains("- modules/*"));
    assert!(ws_yaml.contains("org.typelevel::cats-core: 2.13.0"));
    assert!(ws_yaml.contains("org.scalameta::munit: 1.2.1"));
    assert!(ws_yaml.contains("com.google.guava:guava: 33.3.1-jre"));
    assert!(ws_yaml.contains("https://s01.oss.sonatype.org/content/repositories/snapshots/"));

    let app_yaml = fs::read_to_string(root.join("modules/app/scpm.yaml")).unwrap();
    assert!(app_yaml.contains("core: workspace:*"));
    assert!(app_yaml.contains("org.typelevel::cats-core: catalog"));

    let cfg_out = scpm(&root).args(["--json", "config"]).assert().success().get_output().stdout.clone();
    let cfg: Value = serde_json::from_slice(&cfg_out).unwrap();
    assert_eq!(cfg.as_array().unwrap().len(), 2);
}

#[test]
fn cross_scala_import_diffs_variants_and_quotes_selectors() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("src/main/scala")).unwrap();
    fs::write(root.join("src/main/scala/Lib.scala"), "object Lib\n").unwrap();

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "lib".into(),
        projects: vec![SbtProjectExport {
            id: "lib".into(),
            name: "lib".into(),
            base: root.display().to_string(),
            is_root: true,
            cross_paths: true,
            auto_scala_library: true,
            scala_version: Some("2.13.18".into()),
            cross_scala_versions: vec!["2.13.18".into(), "3.9.0".into()],
            snapshots: vec![
                SbtVariantSnapshot {
                    scala_version: Some("2.13.18".into()),
                    library_dependencies: vec![
                        base_dep("org.typelevel", "cats-core", "2.13.0", "binary"),
                        SbtModuleDep {
                            configurations: Some("plugin->default(compile)".into()),
                            ..base_dep("org.typelevel", "kind-projector", "0.13.3", "full")
                        },
                    ],
                    scalac_options: vec!["-encoding".into(), "UTF-8".into(), "-Xsource:3".into()],
                    ..Default::default()
                },
                SbtVariantSnapshot {
                    scala_version: Some("3.9.0".into()),
                    library_dependencies: vec![
                        base_dep("org.typelevel", "cats-core", "2.13.0", "binary"),
                        base_dep("com.lihaoyi", "ujson", "4.0.0", "for3Use2_13"),
                    ],
                    scalac_options: vec!["-encoding".into(), "UTF-8".into(), "-Wunused:all".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
        ..Default::default()
    };

    let export_path = write_export(&root, &export);
    scpm(&root).args(["import", "sbt", "--from-export"]).arg(&export_path).assert().success();

    let yaml = fs::read_to_string(root.join("scpm.yaml")).unwrap();
    assert!(yaml.contains("'2.13':"));
    assert!(yaml.contains("'3':"));
    assert!(yaml.contains("org.typelevel:::kind-projector: 0.13.3"));
    assert!(yaml.contains("com.lihaoyi:ujson_2.13: 4.0.0"));

    let cfg_out = scpm(&root).args(["--json", "config"]).assert().success().get_output().stdout.clone();
    let cfg: Value = serde_json::from_slice(&cfg_out).unwrap();
    let variants = cfg.as_array().unwrap();
    assert_eq!(variants.len(), 2);
    assert_eq!(variants[0]["id"], "lib@jvm-2.13");
    assert_eq!(variants[0]["compilerPlugins"].as_array().unwrap().len(), 1);
    assert_eq!(variants[0]["scalacOptions"], serde_json::json!(["-encoding", "UTF-8", "-Xsource:3"]));
    assert_eq!(variants[1]["id"], "lib@jvm-3");
    assert!(variants[1].get("compilerPlugins").is_none());
    assert_eq!(variants[1]["scalacOptions"], serde_json::json!(["-encoding", "UTF-8", "-Wunused:all"]));
}

#[test]
fn java_only_release_and_semanticdb_lifting() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("src/main/java")).unwrap();
    fs::write(root.join("src/main/java/Util.java"), "public class Util {}\n").unwrap();

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "jutil".into(),
        projects: vec![SbtProjectExport {
            id: "jutil".into(),
            name: "jutil".into(),
            base: root.display().to_string(),
            is_root: true,
            cross_paths: false,
            auto_scala_library: false,
            semanticdb_enabled: true,
            auto_plugins: vec!["sbt.plugins.JvmPlugin$".into(), "sbt.plugins.SemanticdbPlugin$".into()],
            snapshots: vec![SbtVariantSnapshot {
                scala_version: None,
                library_dependencies: vec![SbtModuleDep {
                    exclusions: vec![SbtExclusion { organization: "commons-logging".into(), name: "*".into() }],
                    artifacts: vec![SbtArtifact {
                        name: "guava".into(),
                        kind: "jar".into(),
                        extension: "jar".into(),
                        classifier: Some("linux-x86_64".into()),
                    }],
                    is_transitive: false,
                    ..base_dep("com.google.guava", "guava", "33.3.1-jre", "java")
                }],
                javac_options: vec!["--release".into(), "17".into(), "-Xlint:all".into()],
                scalac_options: vec!["-Xsemanticdb".into()],
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };

    let export_path = write_export(&root, &export);
    scpm(&root).args(["import", "sbt", "--from-export"]).arg(&export_path).assert().success();

    let yaml = fs::read_to_string(root.join("scpm.yaml")).unwrap();
    assert!(yaml.contains("scala: none"));
    assert!(yaml.contains("release: 17"));
    assert!(yaml.contains("semanticdb: true"));
    assert!(!yaml.contains("-Xsemanticdb"));
    assert!(yaml.contains("transitive: false"));
    assert!(yaml.contains("classifier: linux-x86_64"));

    let cfg_out = scpm(&root).args(["--json", "config"]).assert().success().get_output().stdout.clone();
    let cfg: Value = serde_json::from_slice(&cfg_out).unwrap();
    let v = &cfg.as_array().unwrap()[0];
    assert_eq!(v["id"], "jutil@jvm");
    assert_eq!(v["release"], "17");
    assert_eq!(v["javacOptions"], serde_json::json!(["-Xlint:all"]));
}

#[test]
fn plugin_mappings_and_unsupported_warnings() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("jvm/src/main/scala")).unwrap();
    fs::write(root.join("jvm/src/main/scala/A.scala"), "object A\n").unwrap();

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "root".into(),
        projects: vec![
            SbtProjectExport {
                id: "jvmMod".into(),
                name: "jvm-mod".into(),
                base: root.join("jvm").display().to_string(),
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("3.9.0".into()),
                has_unmanaged_jars: true,
                unmanaged_base: root.join("jvm/lib").display().to_string(),
                has_source_generators: true,
                auto_plugins: vec![
                    "io.github.davidgregory084.TpolecatPlugin$".into(),
                    "org.scalafmt.sbt.ScalafmtPlugin$".into(),
                    "scalafix.sbt.ScalafixPlugin$".into(),
                    "sbtbuildinfo.BuildInfoPlugin$".into(),
                    "sbtassembly.AssemblyPlugin$".into(),
                    "com.typesafe.sbt.packager.archetypes.JavaAppPackaging$".into(),
                    "com.geirsson.CiReleasePlugin$".into(),
                    "com.typesafe.tools.mima.plugin.MimaPlugin$".into(),
                    "com.example.CustomPlugin$".into(),
                ],
                version_scheme: Some("early-semver".into()),
                plugin_hints: SbtPluginHints {
                    build_info_package: Some("com.acme".into()),
                    build_info_object: Some("BuildInfo".into()),
                    build_info_keys: vec!["name".into(), "version".into()],
                    assembly_main_class: Some("com.acme.Main".into()),
                },
                custom_settings: vec![SbtCustomSetting {
                    key: "dockerImage".into(),
                    scope: "jvmMod".into(),
                    file: "build.sbt".into(),
                    line: 42,
                    is_task: true,
                }],
                dependencies: vec![SbtProjectDep { project: "jsMod".into(), configuration: Some("test->test".into()) }],
                snapshots: vec![SbtVariantSnapshot {
                    scala_version: Some("3.9.0".into()),
                    library_dependencies: vec![
                        base_dep("com.example", "ranged", "[1.0,2.0)", "java"),
                        SbtModuleDep {
                            configurations: Some("it".into()),
                            ..base_dep("org.scalameta", "munit", "1.2.1", "binary")
                        },
                    ],
                    scalac_options: vec!["-deprecation".into()],
                    test_scalac_options: vec!["-deprecation".into(), "-nowarn".into()],
                    ..Default::default()
                }],
                ..Default::default()
            },
            SbtProjectExport {
                id: "jsMod".into(),
                name: "js-mod".into(),
                base: root.join("js").display().to_string(),
                auto_plugins: vec![
                    "org.scalajs.sbtplugin.ScalaJSPlugin$".into(),
                    "scalajsbundler.ScalaJSBundlerPlugin$".into(),
                ],
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let export_path = write_export(&root, &export);
    let out = scpm(&root)
        .args(["--json", "import", "sbt", "--from-export"])
        .arg(&export_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    let warnings_text = serde_json::to_string(&report["warnings"]).unwrap();
    for expected in [
        "sbt-scalafmt",
        "sbt-scalafix",
        "sbt-buildinfo",
        "package=com.acme",
        "sbt-assembly",
        "sbt-native-packager",
        "scalajs-bundler",
        "ScalaJSPlugin",
        "CiReleasePlugin",
        "sbt-mima",
        "CustomPlugin",
        "dockerImage",
        "sourceGenerators",
        "unmanaged JARs",
        "non-exact version",
        "IntegrationTest",
        "Test / scalacOptions",
    ] {
        assert!(warnings_text.contains(expected), "missing warning for `{expected}` in {warnings_text}");
    }
}

#[test]
fn cli_ergonomics_dry_run_force_no_catalog_and_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("src/main/scala")).unwrap();
    fs::write(root.join("src/main/scala/Main.scala"), "object Main\n").unwrap();

    // Directory without build.sbt fails with exit 2.
    scpm(&root).args(["import", "sbt"]).assert().code(2);
    // -F/--filter rejected with exit 2.
    scpm(&root).args(["-F", "app", "import", "sbt"]).assert().code(2);

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "app".into(),
        projects: vec![SbtProjectExport {
            id: "app".into(),
            name: "app".into(),
            base: root.display().to_string(),
            is_root: true,
            cross_paths: true,
            auto_scala_library: true,
            scala_version: Some("3.9.0".into()),
            snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let export_path = write_export(&root, &export);

    // --dry-run leaves directory untouched.
    let dry = scpm(&root)
        .args(["--json", "import", "sbt", "--dry-run", "--from-export"])
        .arg(&export_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let dry_val: Value = serde_json::from_slice(&dry).unwrap();
    assert_eq!(dry_val["dryRun"], true);
    assert_eq!(dry_val["created"], serde_json::json!(["scpm.yaml", ".gitignore"]));
    assert!(!root.join("scpm.yaml").exists());
    assert!(!root.join(".gitignore").exists());

    // Existing scpm.yaml refuses without --force (exit 2), then overwrites with --force.
    fs::write(root.join("scpm.yaml"), "name: old\nscala: 3.9.0\n").unwrap();
    scpm(&root).args(["import", "sbt", "--from-export"]).arg(&export_path).assert().code(2);
    assert_eq!(fs::read_to_string(root.join("scpm.yaml")).unwrap(), "name: old\nscala: 3.9.0\n");

    scpm(&root)
        .args(["import", "sbt", "--force", "--no-catalog", "--from-export"])
        .arg(&export_path)
        .assert()
        .success();
    let written = fs::read_to_string(root.join("scpm.yaml")).unwrap();
    assert!(written.contains("Generated by `scpm import sbt`"));
}

#[test]
fn live_sbt_e2e_import() {
    let sbt_ok = StdCommand::new("sbt").arg("--script-version").output().is_ok_and(|o| o.status.success());
    let java_ok = scpm::worker::java().is_ok();
    if !(sbt_ok && java_ok) {
        support::skip("needs `sbt` on PATH and a JDK for live sbt E2E test");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("project")).unwrap();
    fs::create_dir_all(root.join("core/src/main/scala")).unwrap();
    fs::create_dir_all(root.join("java-util/src/main/java")).unwrap();
    fs::create_dir_all(root.join("app/src/main/scala")).unwrap();

    fs::write(root.join("project/build.properties"), "sbt.version=2.0.11\n").unwrap();
    fs::write(
        root.join("build.sbt"),
        r#"ThisBuild / organization := "com.example"
ThisBuild / scalaVersion := "3.9.0"

val customCheck = taskKey[Unit]("Custom sbt check task")

lazy val root = (project in file("."))
  .aggregate(core, javaUtil, app)

lazy val core = (project in file("core"))
  .settings(
    crossScalaVersions := Seq("2.13.18", "3.9.0"),
    scalacOptions ++= Seq("-encoding", "UTF-8", "-deprecation"),
    scalacOptions ++= (if (scalaBinaryVersion.value == "2.13") Seq("-Xsource:3") else Seq("-Wunused:all")),
    Test / scalacOptions ++= {
      val _ = (Test / fullClasspath).value
      Seq("-nowarn")
    },
    libraryDependencies += "org.typelevel" %% "cats-core" % "2.13.0",
    libraryDependencies += "org.scalameta" %% "munit" % "1.2.1" % Test,
    customCheck := { println("custom") }
  )

lazy val javaUtil = (project in file("java-util"))
  .settings(
    name := "java-util",
    crossPaths := false,
    autoScalaLibrary := false,
    Compile / javacOptions ++= Seq("--release", "17", "-Xlint:all")
  )

lazy val app = (project in file("app"))
  .dependsOn(core, javaUtil)
  .settings(
    Compile / mainClass := Some("com.example.Main"),
    libraryDependencies += "org.typelevel" %% "cats-core" % "2.13.0"
  )
"#,
    )
    .unwrap();

    fs::write(root.join("core/src/main/scala/Core.scala"), "package com.example\nobject Core { val v = 1 }\n").unwrap();
    fs::write(root.join("java-util/src/main/java/Helper.java"), "package com.example;\npublic class Helper {}\n")
        .unwrap();
    fs::write(
        root.join("app/src/main/scala/Main.scala"),
        "package com.example\n@main def Main(): Unit = println(Core.v)\n",
    )
    .unwrap();

    let exported_json = root.join("captured-export.json");
    let output = scpm(&root)
        .args(["--json", "import", "sbt", "--write-export"])
        .arg(&exported_json)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    assert!(exported_json.is_file());
    assert!(root.join("scpm-workspace.yaml").is_file());
    assert!(root.join("core/scpm.yaml").is_file());
    assert!(root.join("java-util/scpm.yaml").is_file());
    assert!(root.join("app/scpm.yaml").is_file());

    let report: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(report["kind"], "workspace");
    assert_eq!(report["skippedAggregates"], serde_json::json!(["root"]));
    assert!(
        report["warnings"].as_array().unwrap().iter().any(|w| w["message"].as_str().unwrap().contains("customCheck"))
    );
    assert!(
        report["warnings"].as_array().unwrap().iter().any(|w| w["message"].as_str().unwrap().contains("fullClasspath"))
    );

    let cfg_out = scpm(&root).args(["--json", "config"]).assert().success().get_output().stdout.clone();
    let variants: Vec<Value> = serde_json::from_slice(&cfg_out).unwrap();
    let ids: Vec<&str> = variants.iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"core@jvm-2.13"), "ids={ids:?}");
    assert!(ids.contains(&"core@jvm-3"), "ids={ids:?}");
    assert!(ids.contains(&"java-util@jvm"), "ids={ids:?}");
    assert!(ids.contains(&"app@jvm-3"), "ids={ids:?}");

    let jutil = variants.iter().find(|v| v["id"] == "java-util@jvm").unwrap();
    assert_eq!(jutil["release"], "17");
    let app = variants.iter().find(|v| v["id"] == "app@jvm-3").unwrap();
    assert_eq!(app["mainClass"], "com.example.Main");
    let ws_deps: Vec<&str> =
        app["workspaceDependencies"].as_array().unwrap().iter().map(|d| d["module"].as_str().unwrap()).collect();
    assert!(ws_deps.contains(&"core"));
    assert!(ws_deps.contains(&"java-util"));
}

#[test]
fn skips_out_of_root_unsupported_scala_file_repos_and_encodes_cross_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("good/src/main/scala")).unwrap();
    fs::write(root.join("good/src/main/scala/Good.scala"), "object Good\n").unwrap();

    let export = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "root".into(),
        build_resolvers: vec![SbtResolver {
            kind: "maven".into(),
            name: "local-dir".into(),
            url: Some("file:///tmp/local-m2".into()),
        }],
        build_dependency_overrides: vec![base_dep("com.lihaoyi", "ujson", "4.0.0", "for3Use2_13")],
        projects: vec![
            SbtProjectExport {
                id: "good".into(),
                name: "good".into(),
                base: root.join("good").display().to_string(),
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("3.9.0".into()),
                custom_settings: vec![SbtCustomSetting {
                    key: "mySetting".into(),
                    scope: "good".into(),
                    file: "build.sbt".into(),
                    line: 10,
                    is_task: false,
                }],
                snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
                ..Default::default()
            },
            SbtProjectExport {
                id: "legacy211".into(),
                name: "legacy211".into(),
                base: root.join("legacy211").display().to_string(),
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("2.11.12".into()),
                snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.11.12".into()), ..Default::default() }],
                ..Default::default()
            },
            SbtProjectExport {
                id: "../outside".into(),
                name: "outside".into(),
                base: "/tmp/somewhere-else".into(),
                cross_paths: true,
                auto_scala_library: true,
                scala_version: Some("3.9.0".into()),
                snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let export_path = write_export(&root, &export);
    let out = scpm(&root)
        .args(["--json", "import", "sbt", "--from-export"])
        .arg(&export_path)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(report["modules"].as_array().unwrap().len(), 1);
    assert_eq!(report["modules"][0]["name"], "good");

    let ws_yaml = fs::read_to_string(root.join("scpm-workspace.yaml")).unwrap();
    assert!(!ws_yaml.contains("file:///tmp/local-m2"));
    assert!(ws_yaml.contains("com.lihaoyi:ujson_2.13: 4.0.0"));

    let warnings = serde_json::to_string(&report["warnings"]).unwrap();
    assert!(warnings.contains("outside workspace root"));
    assert!(warnings.contains("no supported Scala version"));
    assert!(warnings.contains("HTTP/HTTPS"));
    assert!(warnings.contains("port the custom setting to `scpm.yaml`"));

    // A build whose sole project has only unsupported Scala 2.11.12 fails clearly with the skip reason.
    let only_211 = SbtBuildExport {
        sbt_version: "1.10.7".into(),
        root_base: root.display().to_string(),
        root_project_id: "legacy".into(),
        projects: vec![SbtProjectExport {
            id: "legacy".into(),
            name: "legacy".into(),
            base: root.display().to_string(),
            cross_paths: true,
            auto_scala_library: true,
            scala_version: Some("2.11.12".into()),
            snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.11.12".into()), ..Default::default() }],
            ..Default::default()
        }],
        ..Default::default()
    };
    let only_211_path = root.join("only-211.json");
    fs::write(&only_211_path, serde_json::to_string(&only_211).unwrap()).unwrap();
    let fail_out = scpm(&root)
        .args(["--json", "import", "sbt", "--from-export"])
        .arg(&only_211_path)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let fail_val: Value = serde_json::from_slice(&fail_out).unwrap();
    let msg = fail_val["error"]["message"].as_str().unwrap();
    assert!(msg.contains("legacy: unsupported Scala version: 2.11.12"), "unexpected error: {msg}");
}
