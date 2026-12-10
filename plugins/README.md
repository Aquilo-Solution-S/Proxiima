# Plugins

Plugins for coding agents that keep their memory in Proxiima: Claude Code,
Codex and Grok read the same folders. The repository root's
`.claude-plugin/marketplace.json` lists them for all three. Each plugin is one
capability, so each CLI's own plugin enable/disable is the opt-in.

| Plugin | What it adds |
|---|---|
| [`proxiima`](proxiima/) | The [`recall`](proxiima/skills/recall/SKILL.md) skill: find the spaces to read, choose between `core_recall`, `core_search_memories` and `core_think`, read the hits whole, and walk down to the Facts under a conclusion. The [`consolidate`](proxiima/skills/consolidate/SKILL.md) skill: decide what the session established, remember the observations no Fact holds yet, then derive an Abstraction per conclusion. The [`forget`](proxiima/skills/forget/SKILL.md) skill: follow the server's how-to to forget every version of a subject's memories and what was made from them, then derive replacements from what remains |
| [`proxiima-goals`](proxiima-goals/) | The [`goals`](proxiima-goals/skills/goals/SKILL.md) skill, for agents that work with Goals: frame a goal so its end can be checked, record its motivations and evidence, decompose it, share or publish it only after asking, and mark it achieved with evidence. Opt-in: a separate plugin, so an agent that sets no goals carries none of it |
| [`proxiima-compaction`](proxiima-compaction/) | After the agent's context is compacted, its next tool call carries a reminder to run `consolidate`. Needs `proxiima` and `python3` |

The compaction reminder arrives with a tool result because that is the one
place all three CLIs let a hook speak to the model: Grok's hooks cannot add
context at session start, and no CLI's compaction hooks can. How it works is
in [`compaction.py`](proxiima-compaction/hooks/compaction.py).

## Install

Add your Proxiima server to the CLI first. The plugins ship no server
address, because each deployment has its own and Codex does not expand an
environment variable in a plugin's MCP config. Authentication follows
[OAuth discovery](../docs/host-integration.md#oauth-discovery); for a local
server, see [get started](../docs/get-started.md#4-connect-an-agent).

| CLI | Server | Plugins |
|---|---|---|
| Claude Code | `claude mcp add --transport http proxiima <url>` | `claude plugin marketplace add Aquilo-Solution-S/proxiima`, then `claude plugin install <plugin>@proxiima` |
| Codex | `codex mcp add proxiima --url <url>` | `codex plugin marketplace add Aquilo-Solution-S/proxiima`, then `codex plugin add <plugin>@proxiima`; trust a plugin's hooks in `/hooks` |
| Grok | `grok mcp add --transport http proxiima <url>` | `grok plugin marketplace add Aquilo-Solution-S/proxiima`, then `grok plugin install <plugin> --trust` |

Then add [`standing-instruction.md`](standing-instruction.md) to the
instructions file the CLI reads in every session: `~/.claude/CLAUDE.md` for
Claude Code, `~/.codex/AGENTS.md` (under `CODEX_HOME` if set) for Codex. The
server's instructions say when to use memory too, but Codex shows a server's
instructions only as a short tool description, so only this file reaches it
whole.

Codex asks before each `core_derive`, which the server marks open-world. To
let the skill derive without asking, set `approval_mode = "approve"` under
`[mcp_servers.proxiima.tools.core_derive]` in `~/.codex/config.toml`.

## Tests

[`tests/run.py`](tests/run.py) drives each CLI headless with a cheap model.
Its docstring describes the scenarios:

- `probe` loads [`tests/proxiima-probe`](tests/proxiima-probe/) and reports
  which lifecycle hooks fire and which of their outputs reach the model.
- `smoke` asks for the `consolidate` skill against a local server (see
  [get started](../docs/get-started.md)) and checks the database for an
  Abstraction over the session's Facts.
- `restraint` checks that consolidating two unrelated Facts derives nothing.
- `goals` loads `proxiima-goals`, asks for a goal broken into two child goals,
  and checks the database for a Goal of this run with two children.
- `compaction` adds `proxiima-compaction`, compacts, and checks that the next
  turn consolidates without being asked.
- `unasked` asks nothing of memory. Session 1 is ordinary work that mentions
  three lasting facts in passing; a fresh session 2 gets a task that needs one
  of them. It reports which facts were written, junk writes, recall, the
  consolidate skill, whether session 2 used the fact from a read, and the
  "From your memory" line. [`tests/unasked.py`](tests/unasked.py) holds the
  synthetic fixtures and the scorer; `--self-test` checks the scorer without a
  CLI or server. Claude Code and Codex only.

`unasked` runs each session in a fresh home under the run directory, so no
user-level instructions file, CLI memory or other plugin reaches the model,
and it starts each CLI without `PROXIIMA_TEST_PG`. Set
`CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`) for Claude Code or
`CODEX_API_KEY` for `codex exec`. The harness refuses to start while the test
database holds a memory, so give each run an empty one, or while an
instructions file lies above the run directory. The default run directory is
`/var/tmp/proxiima-probe`. If you override it, choose a directory outside any
checkout and outside your home, whose `.claude` and `.codex` would count as
instructions above it. `--standing-block FILE` writes FILE as both sessions'
user-level instructions. For this option, keep the run directory outside
`/tmp` and `$TMPDIR`, where Claude Code skips the instructions file.
`--with-plugin DIR` loads another plugin, such as a hook under test, and
`--judge MODEL` has a tool-free Claude call decide what only meaning decides.

```sh
python3 plugins/tests/run.py probe claude
python3 plugins/tests/run.py compaction codex
python3 plugins/tests/run.py unasked claude
```

Every scenario switches off your own MCP servers for the run and refuses to
start while the model could still reach one, so a test never writes to a live
memory.
