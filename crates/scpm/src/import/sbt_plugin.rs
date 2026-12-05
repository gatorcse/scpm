//! Embedded sbt `AutoPlugin` templates injected temporarily during `scpm import sbt`.
//!
//! We inject a zero-dependency `ScpmImportExportPlugin.scala` file via `--addPluginSbtFile`
//! (both sbt 1.x / Scala 2.12 and sbt 2.x / Scala 3 variants) and invoke `scpmImportExport`,
//! which reads the evaluated `BuildStructure` and writes a JSON snapshot to `SCPM_IMPORT_OUT`.

use std::path::Path;

/// Embedded plugin source for sbt 1.x (Scala 2.12).
pub const SBT1_EXPORT_PLUGIN: &str = r#"package dev.scpm.sbtimport

import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.{Files, Paths}
import sbt._
import sbt.Keys._
import sbt.librarymanagement.{CrossVersion, MavenRepository}

object ScpmImportExportPlugin extends AutoPlugin {
  override def trigger = allRequirements

  override lazy val globalSettings: Seq[Setting[_]] = Seq(
    commands += scpmImportExportCommand
  )

  private val HandledKeyLabels: Set[String] = Set(
    "name",
    "organization",
    "version",
    "scalaVersion",
    "crossScalaVersions",
    "crossPaths",
    "autoScalaLibrary",
    "autoCompilerPlugins",
    "libraryDependencies",
    "dependencyOverrides",
    "excludeDependencies",
    "resolvers",
    "versionScheme",
    "publish",
    "skip",
    "publishArtifact",
    "unmanagedSourceDirectories",
    "unmanagedResourceDirectories",
    "scalacOptions",
    "javacOptions",
    "mainClass",
    "javaOptions",
    "envVars",
    "fork",
    "semanticdbEnabled",
    "aggregate",
    "projectDependencies",
    "baseDirectory",
    "target",
    "thisProject",
    "thisProjectRef",
    "projectID",
    "sbtVersion",
    "publishTo",
    "credentials",
    "sourceGenerators",
    "resourceGenerators",
    "unmanagedBase",
    "unmanagedJars",
    "commands"
  )

  private lazy val scpmImportExportCommand: Command = Command.command("scpmImportExport") { state =>
    val outPath = sys.env
      .get("SCPM_IMPORT_OUT")
      .orElse(sys.props.get("scpm.import.out"))
      .getOrElse(sys.error("SCPM_IMPORT_OUT environment variable is not set"))

    val extracted = Project.extract(state)
    val structure = extracted.structure
    val rootUnit = structure.units(structure.root)
    val rootBase = canonicalPath(new File(structure.root))

    val rootPath = Paths.get(rootBase).normalize()

    val keysByLabel: Map[String, AttributeKey[Any]] =
      structure.settings.map(s => s.key.key.label -> s.key.key.asInstanceOf[AttributeKey[Any]]).toMap

    val ForbiddenTaskDeps: Set[String] = Set(
      "compile",
      "compileIncremental",
      "compileAnalysis",
      "update",
      "updateClassifiers",
      "updateSbtClassifiers",
      "fullClasspath",
      "dependencyClasspath",
      "externalDependencyClasspath",
      "managedClasspath",
      "internalDependencyClasspath",
      "products",
      "exportedProducts",
      "packageBin",
      "package"
    )

    def safeRunTask[T](s: State, task: TaskKey[T], warnings: scala.collection.mutable.ListBuffer[String], desc: String): Option[T] =
      try {
        Some(Project.extract(s).runTask(task, s)._2)
      } catch {
        case e: Throwable =>
          warnings += s"failed to evaluate $desc: ${Option(e.getMessage).getOrElse(e.getClass.getSimpleName)}"
          None
      }

    def dynamicOpt(ref: ProjectRef, label: String): Option[Any] =
      keysByLabel.get(label).flatMap { k =>
        val projScope = Scope(Select(ref), Zero, Zero, Zero)
        val buildScope = Scope(Select(BuildRef(ref.build)), Zero, Zero, Zero)
        structure.data
          .get(projScope, k)
          .orElse(structure.data.get(buildScope, k))
          .orElse(structure.data.get(Scope(This, Zero, Zero, Zero), k))
          .orElse(structure.data.get(Global, k))
      }

    def isUserFile(pos: sbt.internal.util.SourcePosition): Option[(String, Int)] = pos match {
      case fp: sbt.internal.util.FilePosition =>
        val raw = fp.path
        if (raw.contains("Defaults.scala") || raw.contains("scpm-import")) None
        else {
          val f = new File(raw)
          val abs = if (f.isAbsolute) canonicalPath(f) else canonicalPath(new File(rootBase, raw))
          val absPath = Paths.get(abs).normalize()
          if (absPath.startsWith(rootPath)) {
            val rel = if (absPath == rootPath) "." else rootPath.relativize(absPath).toString.replace('\\', '/')
            Some((rel, fp.startLine))
          } else None
        }
      case _ => None
    }

    def scopeMatchesProject(sc: Scope, ref: ProjectRef): Boolean = sc.project match {
      case Select(p: ProjectRef) => p.project == ref.project && p.build == ref.build
      case Select(_: BuildRef) | This | Zero => true
      case _ => false
    }

    def hasUserSetting(ref: ProjectRef, label: String): Boolean =
      structure.settings.exists { s =>
        s.key.key.label == label && isUserFile(s.pos).isDefined && scopeMatchesProject(s.key.scope, ref)
      }

    def unsafeTaskDependency(ref: ProjectRef, configName: String, label: String): Option[String] = {
      val userSettings = structure.settings.filter(s => isUserFile(s.pos).isDefined && scopeMatchesProject(s.key.scope, ref))
      val queue = scala.collection.mutable.Queue.empty[Def.ScopedKey[_]]
      val visited = scala.collection.mutable.HashSet.empty[String]
      userSettings.foreach { s =>
        val cfgMatch = s.key.scope.config.toOption.forall(c => c.name.equalsIgnoreCase(configName))
        if (s.key.key.label == label && cfgMatch) {
          s.dependencies.foreach(queue.enqueue(_))
        }
      }
      var found: Option[String] = None
      while (queue.nonEmpty && found.isEmpty) {
        val dep = queue.dequeue()
        val depLabel = dep.key.label
        if (ForbiddenTaskDeps.contains(depLabel)) {
          found = Some(depLabel)
        } else if (visited.add(depLabel)) {
          userSettings.filter(_.key.key.label == depLabel).foreach(_.dependencies.foreach(queue.enqueue(_)))
        }
      }
      found
    }

    def guardedRunTask[T](
        s: State,
        ref: ProjectRef,
        configName: String,
        label: String,
        task: TaskKey[T],
        warnings: scala.collection.mutable.ListBuffer[String],
        desc: String
    ): Option[T] =
      unsafeTaskDependency(ref, configName, label) match {
        case Some(blocker) =>
          warnings += s"skipped evaluating $desc because a build setting depends on `$blocker` (which would trigger resolution or compilation)"
          None
        case None =>
          safeRunTask(s, task, warnings, desc)
      }

    def formatScope(sc: Scope): String = {
      val proj = sc.project match {
        case Select(p: ProjectRef) => p.project
        case Select(_: BuildRef) | This => "ThisBuild"
        case Zero => "Global"
        case _ => "Project"
      }
      val cfg = sc.config.toOption.map(_.name).getOrElse("")
      val task = sc.task.toOption.map(_.label).getOrElse("")
      Seq(proj, cfg, task).filter(_.nonEmpty).mkString(" / ")
    }

    val buildCustomSettings = collectCustomSettings(structure.settings, None, isUserFile, formatScope)
    val sbtVer = extracted.getOpt(ThisBuild / sbtVersion).getOrElse("")
    val buildOrg = extracted.getOpt(ThisBuild / organization).filter(_.nonEmpty)
    val buildScala = extracted.getOpt(ThisBuild / scalaVersion).filter(_.nonEmpty)
    val buildResolvers = extracted.getOpt(ThisBuild / resolvers).getOrElse(Nil).map(encodeResolver)
    val buildOverrides = extracted.getOpt(ThisBuild / dependencyOverrides).getOrElse(Nil).map(encodeDep)

    val localProjects = structure.units.toSeq.flatMap { case (uri, unit) =>
      if (uri.getScheme == "file") {
        val unitPath = Paths.get(canonicalPath(new File(uri))).normalize()
        if (unitPath.startsWith(rootPath)) {
          unit.defined.values.toSeq.map(p => (uri, p))
        } else Nil
      } else Nil
    }.sortBy { case (uri, p) => (if (uri == structure.root && p.id == rootUnit.root) 0 else 1, p.base.getPath, p.id) }

    val projectJsons = localProjects.map { case (unitUri, proj) =>
      val ref = ProjectRef(unitUri, proj.id)
      val warnings = scala.collection.mutable.ListBuffer.empty[String]
      val base = canonicalPath(proj.base)
      val name = extracted.getOpt(ref / Keys.name).getOrElse(proj.id)
      val isRoot = unitUri == structure.root && proj.id == rootUnit.root
      val aggregate = proj.aggregate.map(_.project)
      val projDeps = proj.dependencies.map { d =>
        JObj(
          "project" -> JStr(d.project.project),
          "configuration" -> d.configuration.map(JStr).getOrElse(JNull)
        )
      }
      val autoPlugins = proj.autoPlugins.map(ap => ap.getClass.getName.stripSuffix("$"))
      val crossPaths = extracted.getOpt(ref / Keys.crossPaths).getOrElse(true)
      val autoScalaLib = extracted.getOpt(ref / Keys.autoScalaLibrary).getOrElse(true)
      val curScala = extracted.getOpt(ref / Keys.scalaVersion).filter(_.nonEmpty)
      val crossScalas = extracted.getOpt(ref / Keys.crossScalaVersions).getOrElse(Nil).filter(_.nonEmpty)
      val org = extracted.getOpt(ref / Keys.organization).filter(_.nonEmpty)
      val ver = extracted.getOpt(ref / Keys.version).filter(_.nonEmpty)
      val verScheme = dynamicOpt(ref, "versionScheme").flatMap {
        case Some(s: String) => Some(s)
        case s: String => Some(s)
        case _ => None
      }
      val pubSkip = safeRunTask(state, ref / Keys.publish / Keys.skip, warnings, s"${proj.id} / publish / skip").getOrElse(false)
      val pubArtifact = extracted.getOpt(ref / Keys.publishArtifact).getOrElse(true)
      val hasPubTo = hasUserSetting(ref, "publishTo")
      val hasCreds = hasUserSetting(ref, "credentials")
      val semdbEnabled = dynamicOpt(ref, "semanticdbEnabled").contains(true)
      val unmBaseFile = extracted.getOpt(ref / Keys.unmanagedBase).getOrElse(new File(proj.base, "lib"))
      val unmBase = canonicalPath(unmBaseFile)
      val hasUnmJars = unmBaseFile.isDirectory && Option(unmBaseFile.listFiles()).exists(_.exists(f => f.isFile && f.getName.endsWith(".jar")))
      val hasSrcGens = hasUserSetting(ref, "sourceGenerators")
      val hasResGens = hasUserSetting(ref, "resourceGenerators")
      val cFork = extracted.getOpt(ref / Compile / Keys.fork).getOrElse(false)
      val tFork = extracted.getOpt(ref / Test / Keys.fork).getOrElse(false)

      val mainCls = if (hasUserSetting(ref, "mainClass")) {
        guardedRunTask(state, ref, "Compile", "mainClass", ref / Compile / Keys.mainClass, warnings, s"${proj.id} / Compile / mainClass").flatten
      } else None

      val compileJavaOpts = guardedRunTask(state, ref, "Compile", "javaOptions", ref / Compile / Keys.javaOptions, warnings, s"${proj.id} / Compile / javaOptions").getOrElse(Nil)
      val testJavaOpts = guardedRunTask(state, ref, "Test", "javaOptions", ref / Test / Keys.javaOptions, warnings, s"${proj.id} / Test / javaOptions").getOrElse(Nil)
      val compileEnv = guardedRunTask(state, ref, "Compile", "envVars", ref / Compile / Keys.envVars, warnings, s"${proj.id} / Compile / envVars").getOrElse(Map.empty)
      val testEnv = guardedRunTask(state, ref, "Test", "envVars", ref / Test / Keys.envVars, warnings, s"${proj.id} / Test / envVars").getOrElse(Map.empty)
      val projResolvers = extracted.getOpt(ref / Keys.resolvers).getOrElse(Nil).map(encodeResolver)
      val projOverrides = extracted.getOpt(ref / Keys.dependencyOverrides).getOrElse(Nil).map(encodeDep)

      val buildInfoPkg = dynamicOpt(ref, "buildInfoPackage").collect { case s: String if s.nonEmpty => s }
      val buildInfoObj = dynamicOpt(ref, "buildInfoObject").collect { case s: String if s.nonEmpty => s }
      val buildInfoKeys = dynamicOpt(ref, "buildInfoKeys").collect {
        case seq: Seq[_] => seq.map(_.toString).toSeq
      }.getOrElse(Nil)
      val assemblyMainCls = structure.settings
        .find(s => s.key.key.label == "mainClass" && s.key.scope.task.toOption.exists(_.label == "assembly"))
        .flatMap(_ => None) // evaluated safely only via task-free hints if present
      val pluginHints = JObj(
        "buildInfoPackage" -> buildInfoPkg.map(JStr).getOrElse(JNull),
        "buildInfoObject" -> buildInfoObj.map(JStr).getOrElse(JNull),
        "buildInfoKeys" -> JArr(buildInfoKeys.map(JStr)),
        "assemblyMainClass" -> assemblyMainCls.map(JStr).getOrElse(JNull)
      )

      val customSettings = collectCustomSettings(structure.settings, Some(ref), isUserFile, formatScope)

      val scalaSnapshots: Seq[Option[String]] =
        if (!crossPaths && !autoScalaLib) Seq(None)
        else {
          val raw = if (crossScalas.nonEmpty) crossScalas else curScala.toSeq
          if (raw.nonEmpty) raw.distinct.map(Some(_)) else Seq(curScala)
        }

      val snapshotJsons = scalaSnapshots.map { svOpt =>
        val snapState = svOpt match {
          case Some(sv) if !curScala.contains(sv) =>
            extracted.appendWithoutSession(Seq(ref / Keys.scalaVersion := sv), state)
          case _ => state
        }
        val snapExt = Project.extract(snapState)
        val deps = snapExt.getOpt(ref / Keys.libraryDependencies).getOrElse(Nil).map(encodeDep)
        val cSrcs = snapExt.getOpt(ref / Compile / Keys.unmanagedSourceDirectories).getOrElse(Nil).map(canonicalPath)
        val cRes = snapExt.getOpt(ref / Compile / Keys.unmanagedResourceDirectories).getOrElse(Nil).map(canonicalPath)
        val tSrcs = snapExt.getOpt(ref / Test / Keys.unmanagedSourceDirectories).getOrElse(Nil).map(canonicalPath)
        val tRes = snapExt.getOpt(ref / Test / Keys.unmanagedResourceDirectories).getOrElse(Nil).map(canonicalPath)

        val noPluginState = snapExt.appendWithoutSession(Seq(ref / Keys.autoCompilerPlugins := false), snapState)
        val cScalac = guardedRunTask(noPluginState, ref, "Compile", "scalacOptions", ref / Compile / Keys.scalacOptions, warnings, s"${proj.id} / Compile / scalacOptions").getOrElse(Nil)
        val tScalac = guardedRunTask(noPluginState, ref, "Test", "scalacOptions", ref / Test / Keys.scalacOptions, warnings, s"${proj.id} / Test / scalacOptions").getOrElse(Nil)
        val cJavac = guardedRunTask(snapState, ref, "Compile", "javacOptions", ref / Compile / Keys.javacOptions, warnings, s"${proj.id} / Compile / javacOptions").getOrElse(Nil)
        val tJavac = guardedRunTask(snapState, ref, "Test", "javacOptions", ref / Test / Keys.javacOptions, warnings, s"${proj.id} / Test / javacOptions").getOrElse(Nil)

        JObj(
          "scalaVersion" -> svOpt.map(JStr).getOrElse(JNull),
          "libraryDependencies" -> JArr(deps),
          "compileSourceDirs" -> JArr(cSrcs.map(JStr)),
          "compileResourceDirs" -> JArr(cRes.map(JStr)),
          "testSourceDirs" -> JArr(tSrcs.map(JStr)),
          "testResourceDirs" -> JArr(tRes.map(JStr)),
          "scalacOptions" -> JArr(cScalac.map(JStr)),
          "testScalacOptions" -> JArr(tScalac.map(JStr)),
          "javacOptions" -> JArr(cJavac.map(JStr)),
          "testJavacOptions" -> JArr(tJavac.map(JStr))
        )
      }

      JObj(
        "id" -> JStr(proj.id),
        "name" -> JStr(name),
        "base" -> JStr(base),
        "isRoot" -> JBool(isRoot),
        "aggregate" -> JArr(aggregate.map(JStr)),
        "dependencies" -> JArr(projDeps),
        "autoPlugins" -> JArr(autoPlugins.map(JStr)),
        "crossPaths" -> JBool(crossPaths),
        "autoScalaLibrary" -> JBool(autoScalaLib),
        "scalaVersion" -> curScala.map(JStr).getOrElse(JNull),
        "crossScalaVersions" -> JArr(crossScalas.map(JStr)),
        "organization" -> org.map(JStr).getOrElse(JNull),
        "version" -> ver.map(JStr).getOrElse(JNull),
        "versionScheme" -> verScheme.map(JStr).getOrElse(JNull),
        "publishSkip" -> JBool(pubSkip),
        "publishArtifact" -> JBool(pubArtifact),
        "hasPublishTo" -> JBool(hasPubTo),
        "hasCredentials" -> JBool(hasCreds),
        "semanticdbEnabled" -> JBool(semdbEnabled),
        "unmanagedBase" -> JStr(unmBase),
        "hasUnmanagedJars" -> JBool(hasUnmJars),
        "hasSourceGenerators" -> JBool(hasSrcGens),
        "hasResourceGenerators" -> JBool(hasResGens),
        "compileFork" -> JBool(cFork),
        "testFork" -> JBool(tFork),
        "mainClass" -> mainCls.map(JStr).getOrElse(JNull),
        "compileJavaOptions" -> JArr(compileJavaOpts.map(JStr)),
        "testJavaOptions" -> JArr(testJavaOpts.map(JStr)),
        "compileEnvVars" -> JObj(compileEnv.toSeq.sortBy(_._1).map { case (k, v) => k -> JStr(v) }: _*),
        "testEnvVars" -> JObj(testEnv.toSeq.sortBy(_._1).map { case (k, v) => k -> JStr(v) }: _*),
        "resolvers" -> JArr(projResolvers),
        "dependencyOverrides" -> JArr(projOverrides),
        "pluginHints" -> pluginHints,
        "customSettings" -> JArr(customSettings),
        "snapshots" -> JArr(snapshotJsons),
        "warnings" -> JArr(warnings.toSeq.map(JStr))
      )
    }

    val payload = JObj(
      "sbtVersion" -> JStr(sbtVer),
      "rootBase" -> JStr(rootBase),
      "rootProjectId" -> JStr(rootUnit.root),
      "buildOrganization" -> buildOrg.map(JStr).getOrElse(JNull),
      "buildScalaVersion" -> buildScala.map(JStr).getOrElse(JNull),
      "buildResolvers" -> JArr(buildResolvers),
      "buildDependencyOverrides" -> JArr(buildOverrides),
      "buildCustomSettings" -> JArr(buildCustomSettings),
      "projects" -> JArr(projectJsons)
    )

    Files.write(Paths.get(outPath), renderJson(payload).getBytes(StandardCharsets.UTF_8))
    state
  }

  private def collectCustomSettings(
      settings: Seq[Def.Setting[_]],
      targetRef: Option[ProjectRef],
      isUserFile: sbt.internal.util.SourcePosition => Option[(String, Int)],
      formatScope: Scope => String
  ): Seq[JVal] = {
    val seen = scala.collection.mutable.LinkedHashSet.empty[(String, String, String, Int, Boolean)]
    settings.foreach { s =>
      val label = s.key.key.label
      val matchesTarget = (targetRef, s.key.scope.project) match {
        case (Some(ref), Select(p: ProjectRef)) => p.project == ref.project && p.build == ref.build
        case (None, Select(_: BuildRef) | This | Zero) => true
        case _ => false
      }
      if (matchesTarget && !HandledKeyLabels.contains(label)) {
        isUserFile(s.pos).foreach { case (file, line) =>
          val isTask = s.init.getClass.getName.contains("Task")
          seen += ((label, formatScope(s.key.scope), file, line, isTask))
        }
      }
    }
    seen.toSeq.map { case (k, sc, f, l, t) =>
      JObj(
        "key" -> JStr(k),
        "scope" -> JStr(sc),
        "file" -> JStr(f),
        "line" -> JNum(l),
        "isTask" -> JBool(t)
      )
    }
  }

  private def canonicalPath(f: File): String =
    try f.getCanonicalPath catch { case _: Throwable => f.getAbsolutePath }

  private def encodeCrossVersion(cv: CrossVersion): String = cv match {
    case CrossVersion.Disabled => "java"
    case _: CrossVersion.Binary => "binary"
    case _: CrossVersion.Full => "full"
    case c: CrossVersion.Constant => s"constant:${c.value}"
    case other =>
      val name = other.getClass.getSimpleName.stripSuffix("$")
      if (name == "For3Use2_13") "for3Use2_13"
      else if (name == "For2_13Use3") "for2_13Use3"
      else if (name == "Patch") "patch"
      else "binary"
  }

  private def encodeDep(m: ModuleID): JVal = JObj(
    "organization" -> JStr(m.organization),
    "name" -> JStr(m.name),
    "revision" -> JStr(m.revision),
    "crossVersion" -> JStr(encodeCrossVersion(m.crossVersion)),
    "configurations" -> m.configurations.map(JStr.apply).getOrElse(JNull),
    "isTransitive" -> JBool(m.isTransitive),
    "exclusions" -> JArr(m.exclusions.map { ex =>
      JObj(
        "organization" -> JStr(ex.organization),
        "name" -> JStr(ex.name)
      )
    }),
    "artifacts" -> JArr(m.explicitArtifacts.map { a =>
      JObj(
        "name" -> JStr(a.name),
        "kind" -> JStr(a.`type`),
        "extension" -> JStr(a.extension),
        "classifier" -> a.classifier.map(JStr.apply).getOrElse(JNull)
      )
    })
  )

  private def encodeResolver(r: Resolver): JVal = r match {
    case m: MavenRepository =>
      JObj(
        "kind" -> JStr("maven"),
        "name" -> JStr(m.name),
        "url" -> JStr(m.root)
      )
    case other =>
      JObj(
        "kind" -> JStr(other.getClass.getSimpleName.stripSuffix("$")),
        "name" -> JStr(other.name),
        "url" -> JNull
      )
  }

  private sealed trait JVal
  private case object JNull extends JVal
  private case class JBool(v: Boolean) extends JVal
  private case class JNum(v: Int) extends JVal
  private case class JStr(v: String) extends JVal
  private case class JArr(v: Seq[JVal]) extends JVal
  private case class JObj(fields: (String, JVal)*) extends JVal

  private def escapeJson(s: String): String = {
    val sb = new java.lang.StringBuilder(s.length + 2)
    sb.append('"')
    var i = 0
    while (i < s.length) {
      s.charAt(i) match {
        case '"'  => sb.append("\\\"")
        case '\\' => sb.append("\\\\")
        case '\b' => sb.append("\\b")
        case '\f' => sb.append("\\f")
        case '\n' => sb.append("\\n")
        case '\r' => sb.append("\\r")
        case '\t' => sb.append("\\t")
        case c if c < ' ' => sb.append(f"\\u${c.toInt}%04x")
        case c    => sb.append(c)
      }
      i += 1
    }
    sb.append('"')
    sb.toString
  }

  private def renderJson(v: JVal): String = v match {
    case JNull => "null"
    case JBool(b) => if (b) "true" else "false"
    case JNum(n) => n.toString
    case JStr(s) => escapeJson(s)
    case JArr(items) => items.map(renderJson).mkString("[", ",", "]")
    case JObj(fields @ _*) =>
      fields.map { case (k, value) => s"${escapeJson(k)}:${renderJson(value)}" }.mkString("{", ",", "}")
  }
}
"#;

/// Embedded plugin source for sbt 2.x (Scala 3).
pub const SBT2_EXPORT_PLUGIN: &str = r#"package dev.scpm.sbtimport

import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.{Files, Paths}
import sbt.*
import sbt.Keys.*
import sbt.librarymanagement.{CrossVersion, MavenRepository}

object ScpmImportExportPlugin extends AutoPlugin:
  override def trigger = allRequirements

  override lazy val globalSettings: Seq[Setting[_]] = Seq(
    commands += scpmImportExportCommand
  )

  private val HandledKeyLabels: Set[String] = Set(
    "name",
    "organization",
    "version",
    "scalaVersion",
    "crossScalaVersions",
    "crossPaths",
    "autoScalaLibrary",
    "autoCompilerPlugins",
    "libraryDependencies",
    "dependencyOverrides",
    "excludeDependencies",
    "resolvers",
    "versionScheme",
    "publish",
    "skip",
    "publishArtifact",
    "unmanagedSourceDirectories",
    "unmanagedResourceDirectories",
    "scalacOptions",
    "javacOptions",
    "mainClass",
    "javaOptions",
    "envVars",
    "fork",
    "semanticdbEnabled",
    "aggregate",
    "projectDependencies",
    "baseDirectory",
    "target",
    "thisProject",
    "thisProjectRef",
    "projectID",
    "sbtVersion",
    "publishTo",
    "credentials",
    "sourceGenerators",
    "resourceGenerators",
    "unmanagedBase",
    "unmanagedJars",
    "commands"
  )

  private lazy val scpmImportExportCommand: Command = Command.command("scpmImportExport") { state =>
    val outPath = sys.env
      .get("SCPM_IMPORT_OUT")
      .orElse(sys.props.get("scpm.import.out"))
      .getOrElse(sys.error("SCPM_IMPORT_OUT environment variable is not set"))

    val extracted = Project.extract(state)
    val structure = extracted.structure
    val rootUnit = structure.units(structure.root)
    val rootBase = canonicalPath(new File(structure.root))

    val rootPath = Paths.get(rootBase).normalize()

    val keysByLabel: Map[String, AttributeKey[Any]] =
      structure.settings.map(s => s.key.key.label -> s.key.key.asInstanceOf[AttributeKey[Any]]).toMap

    val ForbiddenTaskDeps: Set[String] = Set(
      "compile",
      "compileIncremental",
      "compileAnalysis",
      "update",
      "updateClassifiers",
      "updateSbtClassifiers",
      "fullClasspath",
      "dependencyClasspath",
      "externalDependencyClasspath",
      "managedClasspath",
      "internalDependencyClasspath",
      "products",
      "exportedProducts",
      "packageBin",
      "package"
    )

    def safeRunTask[T](s: State, task: TaskKey[T], warnings: scala.collection.mutable.ListBuffer[String], desc: String): Option[T] =
      try Some(Project.extract(s).runTask(task, s)._2)
      catch
        case e: Throwable =>
          warnings += s"failed to evaluate $desc: ${Option(e.getMessage).getOrElse(e.getClass.getSimpleName)}"
          None

    def dynamicOpt(ref: ProjectRef, label: String): Option[Any] =
      keysByLabel.get(label).flatMap { k =>
        val projScope = Scope(Select(ref), Zero, Zero, Zero)
        val buildScope = Scope(Select(BuildRef(ref.build)), Zero, Zero, Zero)
        val thisBuildScope = Scope(This, Zero, Zero, Zero)
        structure.data
          .get(Def.ScopedKey(projScope, k))
          .orElse(structure.data.get(Def.ScopedKey(buildScope, k)))
          .orElse(structure.data.get(Def.ScopedKey(thisBuildScope, k)))
          .orElse(structure.data.get(Def.ScopedKey(Global, k)))
      }

    def isUserFile(pos: sbt.internal.util.SourcePosition): Option[(String, Int)] = pos match
      case fp: sbt.internal.util.FilePosition =>
        val raw = fp.path
        if raw.contains("Defaults.scala") || raw.contains("scpm-import") then None
        else
          val f = new File(raw)
          val abs = if f.isAbsolute then canonicalPath(f) else canonicalPath(new File(rootBase, raw))
          val absPath = Paths.get(abs).normalize()
          if absPath.startsWith(rootPath) then
            val rel = if absPath == rootPath then "." else rootPath.relativize(absPath).toString.replace('\\', '/')
            Some((rel, fp.startLine))
          else None
      case _ => None

    def scopeMatchesProject(sc: Scope, ref: ProjectRef): Boolean = sc.project match
      case Select(p: ProjectRef) => p.project == ref.project && p.build == ref.build
      case Select(_: BuildRef) | This | Zero => true
      case _ => false

    def hasUserSetting(ref: ProjectRef, label: String): Boolean =
      structure.settings.exists { s =>
        s.key.key.label == label && isUserFile(s.pos).isDefined && scopeMatchesProject(s.key.scope, ref)
      }

    def unsafeTaskDependency(ref: ProjectRef, configName: String, label: String): Option[String] =
      val userSettings = structure.settings.filter(s => isUserFile(s.pos).isDefined && scopeMatchesProject(s.key.scope, ref))
      val queue = scala.collection.mutable.Queue.empty[Def.ScopedKey[?]]
      val visited = scala.collection.mutable.HashSet.empty[String]
      userSettings.foreach { s =>
        val cfgMatch = s.key.scope.config.toOption.forall(c => c.name.equalsIgnoreCase(configName))
        if s.key.key.label == label && cfgMatch then
          s.dependencies.foreach(queue.enqueue)
      }
      var found: Option[String] = None
      while queue.nonEmpty && found.isEmpty do
        val dep = queue.dequeue()
        val depLabel = dep.key.label
        if ForbiddenTaskDeps.contains(depLabel) then
          found = Some(depLabel)
        else if visited.add(depLabel) then
          userSettings.filter(_.key.key.label == depLabel).foreach(_.dependencies.foreach(queue.enqueue))
      found

    def guardedRunTask[T](
        s: State,
        ref: ProjectRef,
        configName: String,
        label: String,
        task: TaskKey[T],
        warnings: scala.collection.mutable.ListBuffer[String],
        desc: String
    ): Option[T] =
      unsafeTaskDependency(ref, configName, label) match
        case Some(blocker) =>
          warnings += s"skipped evaluating $desc because a build setting depends on `$blocker` (which would trigger resolution or compilation)"
          None
        case None =>
          safeRunTask(s, task, warnings, desc)

    def formatScope(sc: Scope): String =
      val proj = sc.project match
        case Select(p: ProjectRef) => p.project
        case Select(_: BuildRef) | This => "ThisBuild"
        case Zero => "Global"
        case _ => "Project"
      val cfg = sc.config.toOption.map(_.name).getOrElse("")
      val task = sc.task.toOption.map(_.label).getOrElse("")
      Seq(proj, cfg, task).filter(_.nonEmpty).mkString(" / ")

    val buildCustomSettings = collectCustomSettings(structure.settings, None, isUserFile, formatScope)
    val sbtVer = extracted.getOpt(ThisBuild / sbtVersion).getOrElse("")
    val buildOrg = extracted.getOpt(ThisBuild / organization).filter(_.nonEmpty)
    val buildScala = extracted.getOpt(ThisBuild / scalaVersion).filter(_.nonEmpty)
    val buildResolvers = extracted.getOpt(ThisBuild / resolvers).getOrElse(Nil).map(encodeResolver)
    val buildOverrides = extracted.getOpt(ThisBuild / dependencyOverrides).getOrElse(Nil).map(encodeDep)

    val localProjects = structure.units.toSeq.flatMap { (uri, unit) =>
      if uri.getScheme == "file" then
        val unitPath = Paths.get(canonicalPath(new File(uri))).normalize()
        if unitPath.startsWith(rootPath) then unit.defined.values.toSeq.map(p => (uri, p))
        else Nil
      else Nil
    }.sortBy { (uri, p) => (if uri == structure.root && p.id == rootUnit.root then 0 else 1, p.base.getPath, p.id) }

    val projectJsons = localProjects.map { (unitUri, proj) =>
      val ref = ProjectRef(unitUri, proj.id)
      val warnings = scala.collection.mutable.ListBuffer.empty[String]
      val base = canonicalPath(proj.base)
      val name = extracted.getOpt(ref / Keys.name).getOrElse(proj.id)
      val isRoot = unitUri == structure.root && proj.id == rootUnit.root
      val aggregate = proj.aggregate.map(_.project)
      val projDeps = proj.dependencies.map { d =>
        JObj(
          "project" -> JStr(d.project.project),
          "configuration" -> d.configuration.map(JStr.apply).getOrElse(JNull)
        )
      }
      val autoPlugins = proj.autoPlugins.map(ap => ap.getClass.getName.stripSuffix("$"))
      val crossPaths = extracted.getOpt(ref / Keys.crossPaths).getOrElse(true)
      val autoScalaLib = extracted.getOpt(ref / Keys.autoScalaLibrary).getOrElse(true)
      val curScala = extracted.getOpt(ref / Keys.scalaVersion).filter(_.nonEmpty)
      val crossScalas = extracted.getOpt(ref / Keys.crossScalaVersions).getOrElse(Nil).filter(_.nonEmpty)
      val org = extracted.getOpt(ref / Keys.organization).filter(_.nonEmpty)
      val ver = extracted.getOpt(ref / Keys.version).filter(_.nonEmpty)
      val verScheme = dynamicOpt(ref, "versionScheme").flatMap {
        case Some(s: String) => Some(s)
        case s: String => Some(s)
        case _ => None
      }
      val pubSkip = safeRunTask(state, ref / Keys.publish / Keys.skip, warnings, s"${proj.id} / publish / skip").getOrElse(false)
      val pubArtifact = extracted.getOpt(ref / Keys.publishArtifact).getOrElse(true)
      val hasPubTo = hasUserSetting(ref, "publishTo")
      val hasCreds = hasUserSetting(ref, "credentials")
      val semdbEnabled = dynamicOpt(ref, "semanticdbEnabled").contains(true)
      val unmBaseFile = extracted.getOpt(ref / Keys.unmanagedBase).getOrElse(new File(proj.base, "lib"))
      val unmBase = canonicalPath(unmBaseFile)
      val hasUnmJars = unmBaseFile.isDirectory && Option(unmBaseFile.listFiles()).exists(_.exists(f => f.isFile && f.getName.endsWith(".jar")))
      val hasSrcGens = hasUserSetting(ref, "sourceGenerators")
      val hasResGens = hasUserSetting(ref, "resourceGenerators")
      val cFork = extracted.getOpt(ref / Compile / Keys.fork).getOrElse(false)
      val tFork = extracted.getOpt(ref / Test / Keys.fork).getOrElse(false)

      val mainCls =
        if hasUserSetting(ref, "mainClass") then
          guardedRunTask(state, ref, "Compile", "mainClass", ref / Compile / Keys.mainClass, warnings, s"${proj.id} / Compile / mainClass").flatten
        else None

      val compileJavaOpts = guardedRunTask(state, ref, "Compile", "javaOptions", ref / Compile / Keys.javaOptions, warnings, s"${proj.id} / Compile / javaOptions").getOrElse(Nil)
      val testJavaOpts = guardedRunTask(state, ref, "Test", "javaOptions", ref / Test / Keys.javaOptions, warnings, s"${proj.id} / Test / javaOptions").getOrElse(Nil)
      val compileEnv = guardedRunTask(state, ref, "Compile", "envVars", ref / Compile / Keys.envVars, warnings, s"${proj.id} / Compile / envVars").getOrElse(Map.empty)
      val testEnv = guardedRunTask(state, ref, "Test", "envVars", ref / Test / Keys.envVars, warnings, s"${proj.id} / Test / envVars").getOrElse(Map.empty)
      val projResolvers = extracted.getOpt(ref / Keys.resolvers).getOrElse(Nil).map(encodeResolver)
      val projOverrides = extracted.getOpt(ref / Keys.dependencyOverrides).getOrElse(Nil).map(encodeDep)

      val buildInfoPkg = dynamicOpt(ref, "buildInfoPackage").collect { case s: String if s.nonEmpty => s }
      val buildInfoObj = dynamicOpt(ref, "buildInfoObject").collect { case s: String if s.nonEmpty => s }
      val buildInfoKeys = dynamicOpt(ref, "buildInfoKeys").collect {
        case seq: Seq[?] => seq.map(_.toString).toSeq
      }.getOrElse(Nil)
      val pluginHints = JObj(
        "buildInfoPackage" -> buildInfoPkg.map(JStr.apply).getOrElse(JNull),
        "buildInfoObject" -> buildInfoObj.map(JStr.apply).getOrElse(JNull),
        "buildInfoKeys" -> JArr(buildInfoKeys.map(JStr.apply)),
        "assemblyMainClass" -> JNull
      )

      val customSettings = collectCustomSettings(structure.settings, Some(ref), isUserFile, formatScope)

      val scalaSnapshots: Seq[Option[String]] =
        if !crossPaths && !autoScalaLib then Seq(None)
        else
          val raw = if crossScalas.nonEmpty then crossScalas else curScala.toSeq
          if raw.nonEmpty then raw.distinct.map(Some(_)) else Seq(curScala)

      val snapshotJsons = scalaSnapshots.map { svOpt =>
        val snapState = svOpt match
          case Some(sv) if !curScala.contains(sv) =>
            extracted.appendWithoutSession(Seq(ref / Keys.scalaVersion := sv), state)
          case _ => state
        val snapExt = Project.extract(snapState)
        val deps = snapExt.getOpt(ref / Keys.libraryDependencies).getOrElse(Nil).map(encodeDep)
        val cSrcs = snapExt.getOpt(ref / Compile / Keys.unmanagedSourceDirectories).getOrElse(Nil).map(canonicalPath)
        val cRes = snapExt.getOpt(ref / Compile / Keys.unmanagedResourceDirectories).getOrElse(Nil).map(canonicalPath)
        val tSrcs = snapExt.getOpt(ref / Test / Keys.unmanagedSourceDirectories).getOrElse(Nil).map(canonicalPath)
        val tRes = snapExt.getOpt(ref / Test / Keys.unmanagedResourceDirectories).getOrElse(Nil).map(canonicalPath)

        val noPluginState = snapExt.appendWithoutSession(Seq(ref / Keys.autoCompilerPlugins := false), snapState)
        val cScalac = guardedRunTask(noPluginState, ref, "Compile", "scalacOptions", ref / Compile / Keys.scalacOptions, warnings, s"${proj.id} / Compile / scalacOptions").getOrElse(Nil)
        val tScalac = guardedRunTask(noPluginState, ref, "Test", "scalacOptions", ref / Test / Keys.scalacOptions, warnings, s"${proj.id} / Test / scalacOptions").getOrElse(Nil)
        val cJavac = guardedRunTask(snapState, ref, "Compile", "javacOptions", ref / Compile / Keys.javacOptions, warnings, s"${proj.id} / Compile / javacOptions").getOrElse(Nil)
        val tJavac = guardedRunTask(snapState, ref, "Test", "javacOptions", ref / Test / Keys.javacOptions, warnings, s"${proj.id} / Test / javacOptions").getOrElse(Nil)

        JObj(
          "scalaVersion" -> svOpt.map(JStr.apply).getOrElse(JNull),
          "libraryDependencies" -> JArr(deps),
          "compileSourceDirs" -> JArr(cSrcs.map(JStr.apply)),
          "compileResourceDirs" -> JArr(cRes.map(JStr.apply)),
          "testSourceDirs" -> JArr(tSrcs.map(JStr.apply)),
          "testResourceDirs" -> JArr(tRes.map(JStr.apply)),
          "scalacOptions" -> JArr(cScalac.map(JStr.apply)),
          "testScalacOptions" -> JArr(tScalac.map(JStr.apply)),
          "javacOptions" -> JArr(cJavac.map(JStr.apply)),
          "testJavacOptions" -> JArr(tJavac.map(JStr.apply))
        )
      }

      JObj(
        "id" -> JStr(proj.id),
        "name" -> JStr(name),
        "base" -> JStr(base),
        "isRoot" -> JBool(isRoot),
        "aggregate" -> JArr(aggregate.map(JStr.apply)),
        "dependencies" -> JArr(projDeps),
        "autoPlugins" -> JArr(autoPlugins.map(JStr.apply)),
        "crossPaths" -> JBool(crossPaths),
        "autoScalaLibrary" -> JBool(autoScalaLib),
        "scalaVersion" -> curScala.map(JStr.apply).getOrElse(JNull),
        "crossScalaVersions" -> JArr(crossScalas.map(JStr.apply)),
        "organization" -> org.map(JStr.apply).getOrElse(JNull),
        "version" -> ver.map(JStr.apply).getOrElse(JNull),
        "versionScheme" -> verScheme.map(JStr.apply).getOrElse(JNull),
        "publishSkip" -> JBool(pubSkip),
        "publishArtifact" -> JBool(pubArtifact),
        "hasPublishTo" -> JBool(hasPubTo),
        "hasCredentials" -> JBool(hasCreds),
        "semanticdbEnabled" -> JBool(semdbEnabled),
        "unmanagedBase" -> JStr(unmBase),
        "hasUnmanagedJars" -> JBool(hasUnmJars),
        "hasSourceGenerators" -> JBool(hasSrcGens),
        "hasResourceGenerators" -> JBool(hasResGens),
        "compileFork" -> JBool(cFork),
        "testFork" -> JBool(tFork),
        "mainClass" -> mainCls.map(JStr.apply).getOrElse(JNull),
        "compileJavaOptions" -> JArr(compileJavaOpts.map(JStr.apply)),
        "testJavaOptions" -> JArr(testJavaOpts.map(JStr.apply)),
        "compileEnvVars" -> JObj(compileEnv.toSeq.sortBy(_._1).map { (k, v) => k -> JStr(v) }*),
        "testEnvVars" -> JObj(testEnv.toSeq.sortBy(_._1).map { (k, v) => k -> JStr(v) }*),
        "resolvers" -> JArr(projResolvers),
        "dependencyOverrides" -> JArr(projOverrides),
        "pluginHints" -> pluginHints,
        "customSettings" -> JArr(customSettings),
        "snapshots" -> JArr(snapshotJsons),
        "warnings" -> JArr(warnings.toSeq.map(JStr.apply))
      )
    }

    val payload = JObj(
      "sbtVersion" -> JStr(sbtVer),
      "rootBase" -> JStr(rootBase),
      "rootProjectId" -> JStr(rootUnit.root),
      "buildOrganization" -> buildOrg.map(JStr.apply).getOrElse(JNull),
      "buildScalaVersion" -> buildScala.map(JStr.apply).getOrElse(JNull),
      "buildResolvers" -> JArr(buildResolvers),
      "buildDependencyOverrides" -> JArr(buildOverrides),
      "buildCustomSettings" -> JArr(buildCustomSettings),
      "projects" -> JArr(projectJsons)
    )

    Files.write(Paths.get(outPath), renderJson(payload).getBytes(StandardCharsets.UTF_8))
    state
  }

  private def collectCustomSettings(
      settings: Seq[Def.Setting[?]],
      targetRef: Option[ProjectRef],
      isUserFile: sbt.internal.util.SourcePosition => Option[(String, Int)],
      formatScope: Scope => String
  ): Seq[JVal] =
    val seen = scala.collection.mutable.LinkedHashSet.empty[(String, String, String, Int, Boolean)]
    settings.foreach { s =>
      val label = s.key.key.label
      val matchesTarget = (targetRef, s.key.scope.project) match
        case (Some(ref), Select(p: ProjectRef)) => p.project == ref.project && p.build == ref.build
        case (None, Select(_: BuildRef) | This | Zero) => true
        case _ => false
      if matchesTarget && !HandledKeyLabels.contains(label) then
        isUserFile(s.pos).foreach { (file, line) =>
          val isTask = s.init.getClass.getName.contains("Task")
          seen += ((label, formatScope(s.key.scope), file, line, isTask))
        }
    }
    seen.toSeq.map { (k, sc, f, l, t) =>
      JObj(
        "key" -> JStr(k),
        "scope" -> JStr(sc),
        "file" -> JStr(f),
        "line" -> JNum(l),
        "isTask" -> JBool(t)
      )
    }

  private def canonicalPath(f: File): String =
    try f.getCanonicalPath catch case _: Throwable => f.getAbsolutePath

  private def encodeCrossVersion(cv: CrossVersion): String = cv match
    case CrossVersion.Disabled => "java"
    case _: CrossVersion.Binary => "binary"
    case _: CrossVersion.Full => "full"
    case c: CrossVersion.Constant => s"constant:${c.value}"
    case other =>
      val name = other.getClass.getSimpleName.stripSuffix("$")
      if name == "For3Use2_13" then "for3Use2_13"
      else if name == "For2_13Use3" then "for2_13Use3"
      else if name == "Patch" then "patch"
      else "binary"

  private def encodeDep(m: ModuleID): JVal = JObj(
    "organization" -> JStr(m.organization),
    "name" -> JStr(m.name),
    "revision" -> JStr(m.revision),
    "crossVersion" -> JStr(encodeCrossVersion(m.crossVersion)),
    "configurations" -> m.configurations.map(JStr.apply).getOrElse(JNull),
    "isTransitive" -> JBool(m.isTransitive),
    "exclusions" -> JArr(m.exclusions.map { ex =>
      JObj(
        "organization" -> JStr(ex.organization),
        "name" -> JStr(ex.name)
      )
    }),
    "artifacts" -> JArr(m.explicitArtifacts.map { a =>
      JObj(
        "name" -> JStr(a.name),
        "kind" -> JStr(a.`type`),
        "extension" -> JStr(a.extension),
        "classifier" -> a.classifier.map(JStr.apply).getOrElse(JNull)
      )
    })
  )

  private def encodeResolver(r: Resolver): JVal = r match
    case m: MavenRepository =>
      JObj(
        "kind" -> JStr("maven"),
        "name" -> JStr(m.name),
        "url" -> JStr(m.root)
      )
    case other =>
      JObj(
        "kind" -> JStr(other.getClass.getSimpleName.stripSuffix("$")),
        "name" -> JStr(other.name),
        "url" -> JNull
      )

  private sealed trait JVal
  private case object JNull extends JVal
  private case class JBool(v: Boolean) extends JVal
  private case class JNum(v: Int) extends JVal
  private case class JStr(v: String) extends JVal
  private case class JArr(v: Seq[JVal]) extends JVal
  private case class JObj(fields: (String, JVal)*) extends JVal

  private def escapeJson(s: String): String =
    val sb = new java.lang.StringBuilder(s.length + 2)
    sb.append('"')
    var i = 0
    while i < s.length do
      s.charAt(i) match
        case '"'  => sb.append("\\\"")
        case '\\' => sb.append("\\\\")
        case '\b' => sb.append("\\b")
        case '\f' => sb.append("\\f")
        case '\n' => sb.append("\\n")
        case '\r' => sb.append("\\r")
        case '\t' => sb.append("\\t")
        case c if c < ' ' => sb.append(f"\\u${c.toInt}%04x")
        case c    => sb.append(c)
      i += 1
    sb.append('"')
    sb.toString

  private def renderJson(v: JVal): String = v match
    case JNull => "null"
    case JBool(b) => if b then "true" else "false"
    case JNum(n) => n.toString
    case JStr(s) => escapeJson(s)
    case JArr(items) => items.map(renderJson).mkString("[", ",", "]")
    case JObj(fields*) =>
      fields.map { (k, value) => s"${escapeJson(k)}:${renderJson(value)}" }.mkString("{", ",", "}")
"#;

/// Generates the temporary `.sbt` file passed to `--addPluginSbtFile` so sbt compiles our
/// embedded plugin source into the meta-build (`project/`).
pub fn add_plugin_sbt_content(plugin_src_dir: &Path) -> String {
    let path = plugin_src_dir.to_string_lossy().replace('\\', "/").replace('"', "\\\"");
    format!("Compile / unmanagedSourceDirectories += new java.io.File(\"{path}\")\n")
}
