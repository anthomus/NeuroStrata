# @neurostrata/claude-plugin

NeuroStrata Claude Code CLI plugin. Provides Seamless Lifecycle + Guard validation,
file-touch memory prefetch, subagent prompt injection, and Zero-Action Start
enforcement inside Claude Code hook events.

## Install

```
npm install @neurostrata/claude-plugin
```

## MCP configuration

Add the NeuroStrata daemon to your Claude Code MCP config
(`~/.config/claude/mcp.json` or project-level `.mcp.json`):

```json
{
  "mcpServers": {
    "neurostrata": {
      "command": "node",
      "args": ["node_modules/@neurostrata/claude-plugin/dist/index.js"],
      "env": {
        "NEUROSTRATA_ENDPOINT": "http://127.0.0.1:34343/mcp",
        "NEUROSTRATA_TOKEN": "<daemon bearer token>",
        "NEUROSTRATA_NAMESPACE": "NeuroStrata"
      }
    }
  }
}
```

## Hook configuration (`.claude/settings.json`)

`neurostrata-mcp hooks install` (or `neurostrata_get_snapshot`) writes these
entries; registering them by hand looks like this (the installer adds the
session events too):

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Read|Write|Edit|MultiEdit|NotebookEdit|Bash",
        "hooks": [
          {
            "type": "command",
            "command": "node \"/path/to/project/.NeuroStrata/plugins/claude/cli-hook.mjs\""
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Read|Write|Edit|MultiEdit|NotebookEdit|Bash",
        "hooks": [
          {
            "type": "command",
            "command": "node \"/path/to/project/.NeuroStrata/plugins/claude/cli-hook.mjs\""
          }
        ]
      }
    ],
    "SubagentStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "node \"/path/to/project/.NeuroStrata/plugins/claude/cli-hook.mjs\""
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "node \"/path/to/project/.NeuroStrata/plugins/claude/cli-hook.mjs\""
          }
        ]
      }
    ]
  }
}
```

When invoked as a command hook, Claude Code passes the hook event as JSON on
stdin. The plugin reads it, processes it, and returns JSON on stdout with
`hookSpecificOutput`.

## Behavior by hook event

### PreToolUse

- **Agent / Task / subagent** tool calls are not matched by the installed
  hook: a subagent gets its context from `SubagentStart` (below). Called
  directly, the handler injects the subagent context header into
  `tool_input.prompt`, or denies the launch when it cannot.
- **Read** tool calls — runs `prefetchMemoriesForFile` on the touched file
  (fail-soft, never blocks the tool).
- **Write / Edit / MultiEdit / Bash** — runs `neurostrata_guard_validate`
  when `strictMode` is true. On rejection returns
  `{ permissionDecision: "deny", permissionDecisionReason }`; otherwise
  increments the mutation counter and allows.

### SubagentStart

Answers with `additionalContext`: the session's task block (or the Golden
Rules alone when the session holds no task). The hook cannot stop the
subagent, so when the context cannot be loaded it says so instead.

### Stop / SubagentStop

Returns `{ permissionDecision: "allow" }` — a no-op acknowledge.

## Build

```
cd plugins/claude
npm install
npm run build   # tsc → dist/index.js + dist/index.d.ts
```

## Defaults

- Endpoint: `http://127.0.0.1:34343/mcp`
- Token file: `~/.config/neurostrata/daemon.token`
- Namespace: `NeuroStrata`
- strictMode: `true`
- Request timeout: 5000 ms
