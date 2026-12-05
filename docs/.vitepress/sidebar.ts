import type { DefaultTheme } from 'vitepress'

export const sidebar: DefaultTheme.Sidebar = [
  {
    text: 'Introduction',
    items: [
      { text: 'What is scpm?', link: '/what-is-scpm' },
      { text: 'Getting Started', link: '/getting-started' },
      { text: 'Current Status & Roadmap', link: '/status' },
    ],
  },
  {
    text: 'Core Concepts',
    items: [
      { text: 'Workspaces & Modules', link: '/guide/workspaces' },
      { text: 'Dependencies, Catalogs & BOMs', link: '/guide/dependencies' },
      { text: 'Presets & Variants', link: '/guide/presets-and-variants' },
      { text: 'Lockfile & Multi-System Installs', link: '/guide/lockfile' },
      { text: 'Filtering & Selectors', link: '/guide/filtering' },
    ],
  },
  {
    text: 'Building, Testing & CI',
    items: [
      { text: 'Configuring Java', link: '/guide/java' },
      { text: 'Compiling, Testing & Running', link: '/guide/build-and-test' },
      { text: 'Shared Daemon & AOT Caching', link: '/guide/daemon' },
      { text: 'CI & Reporting', link: '/guide/ci' },
      { text: 'Repositories, Credentials & Proxies', link: '/guide/repositories' },
    ],
  },
  {
    text: 'IDEs & Agents',
    items: [
      { text: 'IDE Overview', link: '/ide/' },
      { text: 'Metals', link: '/ide/metals' },
      { text: 'IntelliJ IDEA', link: '/ide/intellij' },
      { text: 'Build Server Protocol (BSP)', link: '/ide/bsp' },
      { text: 'AI Agents & MCP', link: '/ide/mcp' },
    ],
  },
  {
    text: 'Configuration',
    items: [
      { text: 'Overview & Files', link: '/configuration/' },
      { text: 'scpm-workspace.yaml', link: '/configuration/workspace' },
      { text: 'scpm.yaml', link: '/configuration/module' },
      { text: 'User Config', link: '/configuration/user-config' },
      { text: 'Environment Variables', link: '/configuration/environment-variables' },
    ],
  },
  {
    text: 'CLI Reference',
    collapsed: false,
    items: [
      { text: 'Overview & Exit Codes', link: '/cli/' },
      { text: 'scpm init', link: '/cli/init' },
      { text: 'scpm convert', link: '/cli/convert' },
      { text: 'scpm ls', link: '/cli/ls' },
      { text: 'scpm config', link: '/cli/config' },
      { text: 'scpm graph', link: '/cli/graph' },
      { text: 'scpm install', link: '/cli/install' },
      { text: 'scpm compile', link: '/cli/compile' },
      { text: 'scpm test', link: '/cli/test' },
      { text: 'scpm ci', link: '/cli/ci' },
      { text: 'scpm run', link: '/cli/run' },
      { text: 'scpm daemon', link: '/cli/daemon' },
      { text: 'scpm mcp', link: '/cli/mcp' },
      { text: 'scpm bsp', link: '/cli/bsp' },
      { text: 'scpm why', link: '/cli/why' },
      { text: 'scpm classpath', link: '/cli/classpath' },
      { text: 'scpm schema', link: '/cli/schema' },
      { text: 'scpm ide', link: '/cli/ide' },
      { text: 'scpm idea', link: '/cli/idea' },
      { text: 'scpm doctor', link: '/cli/doctor' },
      { text: 'scpm worktree', link: '/cli/worktree' },
    ],
  },
]
