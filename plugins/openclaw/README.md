# NeuroStrata OpenClaw Plugin

Adds the project's Golden Rules to every OpenClaw prompt.

## What it does

The plugin registers one `before_prompt_build` hook. On each prompt it finds
the project from the agent's workspace (`ctx.workspaceDir`, else the current
folder), walks up to the nearest `.NeuroStrata` folder, and returns the whole
Golden Rules block as `appendSystemContext`. Outside a NeuroStrata project it
adds nothing.

## Installation

NeuroStrata installs it for you when it sets up a project where OpenClaw is
detected. It writes `openclaw.plugin.json`, `package.json` and `index.js` to
`extensions/neurostrata/` in OpenClaw's state folder: `$OPENCLAW_STATE_DIR`
if set, else `~/.openclaw`. OpenClaw finds plugins there on its own; the
installer does not change `openclaw.json`.

To install by hand, build (`npm run build`) and copy those three files, with
`dist/index.js` renamed to `index.js`, into the same folder.

## Configuration

None. The namespace comes from the project, as for the other harnesses.
