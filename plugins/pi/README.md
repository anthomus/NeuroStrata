# `@neurostrata/pi-plugin`

Thin Pi coding agent extension over `@neurostrata/plugin-core`.

Installs `.NeuroStrata/plugins/pi/` (`dist/index.js` + `pi-extension.mjs`) and
wires `.pi/extensions/neurostrata.js`, subscribing to `session_start`,
`before_agent_start`, `tool_call` (returning `{ block: true, reason }` and
mutating `event.input` in place), `tool_result`, and `session_shutdown`.

Pi builds its system prompt anew for each run, so `before_agent_start` returns
it with every Golden Rule each time. A rule corrected during a run arrives with
the next prompt. The working set and the handoff note come in the same reply, as
its `message`: Pi reads no text from the replies of `session_start`.

A file's memories come with the tool's result: `tool_result` adds a text part
of their own, `[NeuroStrata File Context — <path>]`, after a plain-text result
that is not an error, and leaves any other result as it was. `tool_call` looks
no memories up, since Pi shows the model nothing from it.
