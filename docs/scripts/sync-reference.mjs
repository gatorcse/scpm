#!/usr/bin/env node
/**
 * Synchronizes (or verifies with --check / --check-schemas) generated reference
 * sections in docs/ against ../schema/*.json and the compiled scpm binary's --help output.
 */
import fs from 'node:fs'
import path from 'node:path'
import { execFileSync } from 'node:child_process'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const DOCS_DIR = path.resolve(__dirname, '..')
const REPO_ROOT = path.resolve(DOCS_DIR, '..')
const SCHEMA_DIR = path.join(REPO_ROOT, 'schema')

const args = new Set(process.argv.slice(2))
const CHECK = args.has('--check') || args.has('--check-schemas')
const SCHEMAS_ONLY = args.has('--schemas-only') || args.has('--check-schemas')

/** Keys accepted by the JSON schema but currently rejected at load time. */
const PLANNED_KEYS = {
  workspace: {
    scpm: { type: 'warning', label: 'Planned (Phase 3)' },
    tasks: { type: 'danger', label: 'Superseded (#51)' },
    pipelines: { type: 'danger', label: 'Superseded (#51)' },
    pipelineBase: { type: 'danger', label: 'Superseded (#51)' },
    versioning: { type: 'warning', label: 'Planned (Phase 4)' },
    'policy.minimumReleaseAge': { type: 'warning', label: 'Planned (Phase 3)' },
    'policy.minimumReleaseAgeExclude': { type: 'warning', label: 'Planned (Phase 3)' },
    'policy.securityBypass': { type: 'warning', label: 'Planned (Phase 3)' },
    'policy.versionConflicts': { type: 'warning', label: 'Planned (Phase 3)' },
  },
  module: {
    generatedSources: { type: 'danger', label: 'Superseded (#51)' },
    tasks: { type: 'danger', label: 'Superseded (#51)' },
    publish: { type: 'warning', label: 'Planned (Phase 4)' },
    versionScheme: { type: 'warning', label: 'Planned (Phase 3 / 4)' },
  },
  userConfig: {},
}

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, 'utf8'))
}

function escapeMdCell(text) {
  const flat = String(text ?? '').replace(/\r?\n+/g, ' ').replace(/\|/g, '\\|').trim()
  // Escape < and > outside inline code spans so VitePress doesn't treat <tag> as Vue HTML.
  return flat
    .split(/(`[^`]*`)/g)
    .map((part, i) => (i % 2 === 1 ? part : part.replace(/</g, '&lt;').replace(/>/g, '&gt;')))
    .join('')
}

function formatSchemaType(prop, defs) {
  if (!prop) return 'any'
  if (prop.$ref) {
    const refName = prop.$ref.replace('#/$defs/', '')
    if (refName === 'Ver') return 'string | integer'
    if (refName === 'OneOrMany') return 'Ver | Ver[]'
    if (refName === 'DepSpec') return 'Ver | DepDetails'
    if (refName === 'Platform') return '`jvm` | `js` | `native`'
    if (refName === 'VersionScheme') return '`early-semver` | `semver-spec` | `pvp` | `strict` | `always`'
    if (refName === 'Repository') return '`central` | RepositoryDef'
    if (refName === 'Credentials') return 'string | { user, password }'
    return refName
  }
  if (Array.isArray(prop.type)) {
    const nonNull = prop.type.filter((t) => t !== 'null')
    if (nonNull.length === 1 && nonNull[0] === 'array' && prop.items) {
      const itemType = formatSchemaType(prop.items, defs)
      return itemType.includes('|') ? `(${itemType})[]` : `${itemType}[]`
    }
    return nonNull.join(' | ')
  }
  if (prop.type === 'array' && prop.items) {
    const itemType = formatSchemaType(prop.items, defs)
    return itemType.includes('|') ? `(${itemType})[]` : `${itemType}[]`
  }
  if (prop.type === 'object') {
    if (prop.additionalProperties && typeof prop.additionalProperties === 'object') {
      return `map&lt;string, ${formatSchemaType(prop.additionalProperties, defs)}&gt;`
    }
    return 'object'
  }
  if (Array.isArray(prop.anyOf)) {
    const nonNull = prop.anyOf.filter((s) => s.type !== 'null')
    return nonNull.map((s) => formatSchemaType(s, defs)).join(' | ')
  }
  if (Array.isArray(prop.oneOf)) {
    return prop.oneOf.map((s) => s.title || formatSchemaType(s, defs)).join(' | ')
  }
  if (Array.isArray(prop.enum)) {
    return prop.enum.map((v) => `\`${v}\``).join(' | ')
  }
  return prop.type || 'any'
}

function formatDefault(prop, requiredSet) {
  if (requiredSet?.has(prop._name)) return 'required'
  if (prop.default !== undefined) {
    return `\`${JSON.stringify(prop.default)}\``
  }
  return '—'
}

function renderPropertiesTable(props, defs, requiredList = [], plannedMap = {}, prefix = '') {
  const requiredSet = new Set(requiredList)
  const lines = [
    '| Key | Type | Default | Description |',
    '|---|---|---|---|',
  ]
  for (const [key, rawProp] of Object.entries(props || {})) {
    const prop = { ...rawProp, _name: key }
    const fullKey = prefix ? `${prefix}.${key}` : key
    const typeStr = formatSchemaType(prop, defs).replace(/\|/g, '\\|')
    const defaultStr = formatDefault(prop, requiredSet).replace(/\|/g, '\\|')
    const status = plannedMap[fullKey]
    const badge = status ? `<Badge type="${status.type}" text="${status.label}" /> ` : ''
    const desc = escapeMdCell(prop.description || '')
    lines.push(`| \`${key}\` | ${typeStr} | ${defaultStr} | ${badge}${desc || '—'} |`)
  }
  return lines.join('\n')
}

function renderSchemaSections() {
  const ws = readJson(path.join(SCHEMA_DIR, 'workspace.json'))
  const mod = readJson(path.join(SCHEMA_DIR, 'module.json'))
  const single = readJson(path.join(SCHEMA_DIR, 'single-module.json'))
  const user = readJson(path.join(SCHEMA_DIR, 'user-config.json'))

  const wsTop = renderPropertiesTable(ws.properties, ws.$defs, ws.required, PLANNED_KEYS.workspace)
  const wsLock = renderPropertiesTable(ws.$defs.LockSettings.properties, ws.$defs, ws.$defs.LockSettings.required)
  const wsToolchain = renderPropertiesTable(ws.$defs.Toolchain.properties, ws.$defs, ws.$defs.Toolchain.required)
  const wsRepo = renderPropertiesTable(ws.$defs.RepositoryDef.properties, ws.$defs, ws.$defs.RepositoryDef.required)
  const wsIde = renderPropertiesTable(ws.$defs.WorkspaceIde.properties, ws.$defs, ws.$defs.WorkspaceIde.required)
  const wsPolicy = renderPropertiesTable(ws.$defs.Policy.properties, ws.$defs, ws.$defs.Policy.required, PLANNED_KEYS.workspace, 'policy')
  const wsVersioning = renderPropertiesTable(ws.$defs.Versioning.properties, ws.$defs, ws.$defs.Versioning.required)

  const modTop = renderPropertiesTable(mod.properties, mod.$defs, mod.required, PLANNED_KEYS.module)
  const modDep = renderPropertiesTable(mod.$defs.DepDetails.properties, mod.$defs, mod.$defs.DepDetails.required)
  const modIde = renderPropertiesTable(mod.$defs.ModuleIde.properties, mod.$defs, mod.$defs.ModuleIde.required)
  const modTask = renderPropertiesTable(mod.$defs.TaskDef.properties, mod.$defs, mod.$defs.TaskDef.required)

  const singleOnlyKeys = Object.keys(single.properties).filter(
    (k) => !(k in mod.properties) && !(k in ws.properties)
  )
  const singleIde = renderPropertiesTable(
    single.$defs.SingleModuleIde.properties,
    single.$defs,
    single.$defs.SingleModuleIde.required
  )

  const userTop = renderPropertiesTable(user.properties, user.$defs, user.required, PLANNED_KEYS.userConfig)
  const userCred = renderPropertiesTable(user.$defs.CredentialEntry.properties, user.$defs, user.$defs.CredentialEntry.required)
  const userMirror = renderPropertiesTable(user.$defs.MirrorEntry.properties, user.$defs, user.$defs.MirrorEntry.required)
  const userProxy = renderPropertiesTable(user.$defs.ProxyEntry.properties, user.$defs, user.$defs.ProxyEntry.required)

  return {
    'configuration/workspace.md': {
      'SCHEMA:workspace-top': wsTop,
      'SCHEMA:workspace-toolchain': wsToolchain,
      'SCHEMA:workspace-lock': wsLock,
      'SCHEMA:workspace-repository': wsRepo,
      'SCHEMA:workspace-ide': wsIde,
      'SCHEMA:workspace-policy': wsPolicy,
      'SCHEMA:workspace-versioning': wsVersioning,
    },
    'configuration/module.md': {
      'SCHEMA:module-top': modTop,
      'SCHEMA:module-dep-details': modDep,
      'SCHEMA:module-ide': modIde,
      'SCHEMA:module-task': modTask,
      'SCHEMA:single-module-ide': singleIde + (singleOnlyKeys.length ? `\n\nExtra single-module keys: ${singleOnlyKeys.map((k) => `\`${k}\``).join(', ')}` : ''),
    },
    'configuration/user-config.md': {
      'SCHEMA:user-top': userTop,
      'SCHEMA:user-credential': userCred,
      'SCHEMA:user-mirror': userMirror,
      'SCHEMA:user-proxy': userProxy,
    },
  }
}

function findScpmBinary() {
  const candidates = [
    process.env.SCPM_BIN ? path.resolve(process.env.SCPM_BIN) : null,
    path.join(REPO_ROOT, 'target/debug/scpm'),
    path.join(REPO_ROOT, 'target/release/scpm'),
  ].filter(Boolean)
  for (const bin of candidates) {
    if (fs.existsSync(bin)) return bin
  }
  return null
}

function runScpmHelp(bin, cmdArgs) {
  return execFileSync(bin, [...cmdArgs, '--help'], {
    cwd: REPO_ROOT,
    encoding: 'utf8',
    env: { ...process.env, NO_COLOR: '1' },
  }).trimEnd()
}

function parseRootSubcommands(helpText) {
  const lines = helpText.split('\n')
  const rows = []
  let inCommands = false
  let current = null
  for (const line of lines) {
    if (/^Commands:\s*$/.test(line)) {
      inCommands = true
      continue
    }
    if (inCommands && (/^Options:\s*$/.test(line) || /^Arguments:\s*$/.test(line))) {
      break
    }
    if (!inCommands) continue
    const m = line.match(/^\s{2}([a-z][a-z0-9-]*)\s{2,}(.+)$/)
    if (m) {
      if (current) rows.push(current)
      current = { name: m[1], desc: m[2].trim() }
    } else if (current && /^\s{4,}\S/.test(line)) {
      current.desc += ' ' + line.trim()
    }
  }
  if (current) rows.push(current)
  return rows.filter((r) => r.name !== 'help')
}

const CLI_PAGES = [
  { file: 'cli/init.md', marker: 'CLI:init', calls: [['init']] },
  { file: 'cli/convert.md', marker: 'CLI:convert', calls: [['convert'], ['convert', 'workspace']] },
  { file: 'cli/ls.md', marker: 'CLI:ls', calls: [['ls']] },
  { file: 'cli/config.md', marker: 'CLI:config', calls: [['config'], ['config', 'explain']] },
  { file: 'cli/graph.md', marker: 'CLI:graph', calls: [['graph']] },
  { file: 'cli/install.md', marker: 'CLI:install', calls: [['install']] },
  { file: 'cli/compile.md', marker: 'CLI:compile', calls: [['compile']] },
  { file: 'cli/test.md', marker: 'CLI:test', calls: [['test']] },
  { file: 'cli/ci.md', marker: 'CLI:ci', calls: [['ci']] },
  { file: 'cli/run.md', marker: 'CLI:run', calls: [['run']] },
  { file: 'cli/daemon.md', marker: 'CLI:daemon', calls: [['daemon'], ['daemon', 'ls'], ['daemon', 'top'], ['daemon', 'stop'], ['daemon', 'logs']] },
  { file: 'cli/mcp.md', marker: 'CLI:mcp', calls: [['mcp']] },
  { file: 'cli/bsp.md', marker: 'CLI:bsp', calls: [['bsp']] },
  { file: 'cli/why.md', marker: 'CLI:why', calls: [['why']] },
  { file: 'cli/classpath.md', marker: 'CLI:classpath', calls: [['classpath']] },
  { file: 'cli/schema.md', marker: 'CLI:schema', calls: [['schema']] },
  { file: 'cli/ide.md', marker: 'CLI:ide', calls: [['ide'], ['ide', 'metals'], ['ide', 'idea'], ['ide', 'launch']] },
  { file: 'cli/idea.md', marker: 'CLI:idea', calls: [['idea']] },
  { file: 'cli/doctor.md', marker: 'CLI:doctor', calls: [['doctor']] },
  { file: 'cli/worktree.md', marker: 'CLI:worktree', calls: [['worktree'], ['worktree', 'add'], ['worktree', 'prune']] },
]

function renderCliSections(bin) {
  const rootHelp = runScpmHelp(bin, [])
  const subcommands = parseRootSubcommands(rootHelp)
  const indexTable = [
    '| Command | Summary |',
    '|---|---|',
    ...subcommands.map((c) => `| [\`scpm ${c.name}\`](/cli/${c.name}) | ${escapeMdCell(c.desc)} |`),
  ].join('\n')

  const updates = {
    'cli/index.md': {
      'CLI:root-help': '```text\n' + rootHelp + '\n```',
      'CLI:command-table': indexTable,
    },
  }

  for (const page of CLI_PAGES) {
    const blocks = page.calls.map((cmdArgs) => {
      const heading = page.calls.length > 1 ? `### \`scpm ${cmdArgs.join(' ')} --help\`\n\n` : ''
      const out = runScpmHelp(bin, cmdArgs)
      return `${heading}\`\`\`text\n${out}\n\`\`\``
    })
    updates[page.file] = {
      [page.marker]: blocks.join('\n\n'),
    }
  }

  return updates
}

function applyMarkers(filePath, markerMap) {
  let content = fs.readFileSync(filePath, 'utf8')
  let changed = false
  for (const [name, replacement] of Object.entries(markerMap)) {
    const begin = `<!-- BEGIN:${name} -->`
    const end = `<!-- END:${name} -->`
    const startIdx = content.indexOf(begin)
    const endIdx = content.indexOf(end)
    if (startIdx === -1 || endIdx === -1 || endIdx < startIdx) {
      throw new Error(`Missing or malformed markers ${begin} .. ${end} in ${filePath}`)
    }
    const before = content.slice(0, startIdx + begin.length)
    const after = content.slice(endIdx)
    const next = `${before}\n${replacement}\n${after}`
    if (next !== content) {
      content = next
      changed = true
    }
  }
  return { content, changed }
}

function main() {
  const updatesByFile = renderSchemaSections()

  if (!SCHEMAS_ONLY) {
    const bin = findScpmBinary()
    if (!bin) {
      console.error('error: scpm binary not found (checked SCPM_BIN, target/debug/scpm, target/release/scpm). Build with `cargo build -p scpm` or run with --schemas-only / --check-schemas.')
      process.exit(2)
    }
    const cliUpdates = renderCliSections(bin)
    Object.assign(updatesByFile, cliUpdates)
  }

  const outOfDate = []
  for (const [relFile, markerMap] of Object.entries(updatesByFile)) {
    const absFile = path.join(DOCS_DIR, relFile)
    const { content, changed } = applyMarkers(absFile, markerMap)
    if (changed) {
      if (CHECK) {
        outOfDate.push(relFile)
      } else {
        fs.writeFileSync(absFile, content, 'utf8')
        console.log(`updated ${relFile}`)
      }
    }
  }

  if (CHECK && outOfDate.length > 0) {
    console.error('Documentation reference sections are out of date:\n' + outOfDate.map((f) => `  - ${f}`).join('\n'))
    console.error('Run `node docs/scripts/sync-reference.mjs` (or `aube run docs:gen` inside docs/) to update them.')
    process.exit(1)
  }
}

main()
