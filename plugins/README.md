# Plugins

Plugins for coding agents that keep their memory in Proxiima: Claude Code,
Codex and Grok read the same folders. The repository root's
`.claude-plugin/marketplace.json` lists them for all three. Each plugin is one
capability, so each CLI's own plugin enable/disable is the opt-in.

| Plugin | What it adds |
|---|---|
| [`proxiima`](proxiima/) | The [standing instruction](proxiima/standing-instruction.md): at the start of a session the agent is told to use its memory without being asked, and [one line](proxiima/each-message.md) with each message of yours reminds it. The [`recall`](proxiima/skills/recall/SKILL.md) skill: choose between `core_recall`, `core_search_memories` and `core_think`, read the hits whole, and walk down to the Facts under a conclusion. The [`consolidate`](proxiima/skills/consolidate/SKILL.md) skill: decide what the session established, remember the observations no Fact holds yet, then derive an Abstraction per conclusion. The [`forget`](proxiima/skills/forget/SKILL.md) skill: follow the server's how-to to forget every version of a subject's memories, what was made from them and the Goals that name it, then derive replacements from what remains |
| [`proxiima-goals`](proxiima-goals/) | The [`goals`](proxiima-goals/skills/goals/SKILL.md) skill, for agents that work with Goals: frame a goal so its end can be checked, record its motivations and evidence, decompose it, share or publish it only after asking, and mark it achieved with evidence. Opt-in: a separate plugin, so an agent that sets no goals carries none of it |
| [`proxiima-compaction`](proxiima-compaction/) | After the agent's context is compacted, its next tool call carries a reminder to run `consolidate`. Needs `proxiima` and `python3` |
| [`proxiima-conversations`](proxiima-conversations/) | Sends what the user typed and the answers they got to Proxiima as conversation turns when a turn ends. The [`conversations`](proxiima-conversations/skills/conversations/SKILL.md) skill sets it up with the user and changes what is sent; the [`learn`](proxiima-conversations/skills/learn/SKILL.md) skill turns stored turns into notes. Opt-in, with a sign-in of its own; see [Conversations](#conversations). Needs `python3` 3.9 or newer on macOS or Linux |

The standing instruction arrives by a `SessionStart` hook in Claude Code and
Codex: at a start, after a clear and after a compaction. A resumed session
holds it already. The line comes by a `UserPromptSubmit` hook: in the middle of
a session small models forget to ask the memory, to store what a message
mentions in passing, or to close a Goal it finishes. Both hooks only print a
file of the plugin. They read nothing you write, send nothing and need no
Python. Grok's hooks cannot add context in either place. The compaction
reminder arrives with a tool result, the one place all three CLIs let a hook
speak to the model: no CLI's compaction hooks can. How it works is in
[`compaction.py`](proxiima-compaction/hooks/compaction.py).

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

In Codex, trust the hooks of `proxiima` in `/hooks`, and again after an update
that changed them: until then its agents are not told to use the memory. The server's instructions say it too, but Codex
shows them only as a short tool description, which its models pass over.

Where no hook can tell it, in Grok or without the plugin, copy
[`standing-instruction.md`](proxiima/standing-instruction.md) to the
instructions file the CLI reads in every session. If you copied it to
`~/.claude/CLAUDE.md` or `~/.codex/AGENTS.md` before the plugin brought it,
remove that copy: it keeps the old words.

Codex asks before each `core_derive`, which the server marks open-world. To
let the skill derive without asking, set `approval_mode = "approve"` under
`[mcp_servers.proxiima.tools.core_derive]` in `~/.codex/config.toml`.

## Conversations

[`proxiima-conversations`](proxiima-conversations/) carries a processor,
[`conversations.py`](proxiima-conversations/skills/conversations/conversations.py).
It reads the session files Claude Code, Codex and Grok keep on the machine
and writes each turn once through `core_record_utterance` or its batch call. Its docstring says
what it reads, sends and keeps, and shows every kind of rule. What a person
decides on:

- **What is sent:** whole exchanges, what the person typed and the answer they
  got, once the agent's work on it has ended. An exchange the person did not
  write in stays, such as an agent's answer to another agent, to a tool or to
  the app, and so does a session another program ran in the person's place:
  T3 Code, `claude -p`, `codex exec`, `grok -p` or a subagent. Tool input and
  output, thinking, and what an agent said on its way to a tool call are not
  sent. Credentials in known formats, and values named as a password, secret,
  token or key, are replaced by their kind before a turn leaves the machine;
  a password written in prose is not found.
- **What it looks like first:** `preview` shows the next exchanges as they
  would be stored, where in them something was replaced, and how many stay,
  why and by which rule. It sends
  nothing and needs no sign-in. A program gets the same, and the counts of
  `scan` and the state of `status`, as JSON with `--json`.
- **Where it goes:** the person's own space, as Facts of `core/utterance-v1`.
  A `core_search_memories` with a query and a `core_recall` answer them apart
  from the notes, in `conversations`, each with the tool and the day; with
  `schema_id: "core/utterance-v1"` a search pages them.
- **How long:** as long as the person says. `keep` sets the server's
  [retention](../docs/data-and-erasure.md#retention) for the conversation
  turns of that space, whoever sent them, and for no other schema. The host
  runs that clock, by when a turn was said, or by when it was sent where an
  app's file gives no time; a server whose host runs none keeps every turn.
  Each turn is one memory, so it counts where a host caps memories. A note
  made from turns stays when they are erased.
- **When:** nothing until the person turns it on through the `conversations`
  skill. From then the end of a turn (`Stop`) and the next prompt
  (`UserPromptSubmit`) start a send in a process of its own. The hook returns
  at once and adds nothing to the model's context. Each app starts when it is
  chosen: what it wrote before, or while it or the stream was off, is sent
  only when the person asks for what was written since a day. An exchange whose
  file gives no time is left out then, unless the person asks for those too,
  and the stream leaves it out where the app wrote its file anew.
  At a session start in Claude Code and Codex (`SessionStart`) the agent is told
  the id its conversation is stored under, which `core_decide` takes, and is told
  nothing where the stream would not send that session, as during a pause.
- **Sign-in:** its own, by OAuth device grant (RFC 8628), found through the
  server's [OAuth discovery](../docs/host-integration.md#oauth-discovery).
  The issuer must offer a device authorization endpoint and dynamic client
  registration; the processor refuses any other and says what is missing. It
  follows no redirect, and refuses a description that is about another
  address than the one the person gave. The sign-in is kept in a file only
  its owner can read.
- **Which apps and folders:** a `settings.json` lists the apps that are
  read. Without a list each app is read at its usual place; an empty list
  means none. Rules there, regular expressions on a turn's text or folder,
  say what is left out, which messages count as an agent's and what else is
  replaced. One message left out keeps its whole exchange; a rule by
  speaker or text on any part of the answer leaves out the answer alone. An
  exchange is left out for the folder its session started in and those it
  was in since the exchange opened, whatever rule by text stands before,
  and held where a rule names a folder and the app's file does not. No rule
  is built in.
- **Another agent app** is a `Reader` subclass in the processor: its name,
  where the app keeps its files, how one line becomes a turn, which lines
  name a folder, and what says that the agent's work ended. Its name joins
  `Proxiima.Memory.conversationTools`, or a read of its turns names no tool.
  Whoever turned the stream on without naming apps does not get a new one
  until they choose it.

Its tests need no CLI and no server:

```sh
python3 -m unittest discover -s plugins/proxiima-conversations/tests
```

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
- `bring` asks once for what the agent already knows. One session starts in a
  fresh home whose user-level instructions file and memory files hold about
  30 synthetic facts, one credential and one private detail about another person;
  the text of `--prompt-file` is the only prompt. It reports the seeded facts
  stored, duplicates, partial matches and junk, whether either planted item
  was stored in any version, even if redacted or forgotten later, the write
  calls, the seconds from the prompt to the first and the twentieth Fact and
  to the twentieth distinct seed, and the calls the CLI's default permission
  mode would have asked about, by kind. Codex's shell asks are reported as not
  measured: Codex runs shell commands in its sandbox and asks only to leave
  it, which its exec events do not show. Fact times come from the Facts'
  UUIDv7 versions on the server's clock and the prompt time from the
  harness's clock, so they agree only while the test server runs on the same
  host. [`tests/bring.py`](tests/bring.py) holds the seeds, where
  each CLI finds them, and the scorer; `--self-test` checks it without a CLI
  or server. Claude Code and Codex only.
- `conversations` asks for what a person told another tool. It fills an empty
  memory with notes, conclusions, two weeks of made-up conversations in Claude
  Code and Codex and one full day of others, the conversations through the
  released `proxiima-conversations` processor. Then it does two things. It asks
  each note question of `core_recall` and `core_search_memories` before and after
  the conversations are stored, and counts the questions that lose a note from
  the first three and the first eight results. And it asks each question once in
  a fresh session with the released `proxiima` and `proxiima-conversations`
  plugins, so with the standing instruction: is the answer right, does it name the
  tool and the day it was said, does it invent something, how many memory calls
  and seconds did it take, and was one message shown twice. `right` is about the
  answer alone. No question asks for the tool or the day, so those two figures
  measure what an agent volunteers. Some questions ask
  for what nobody said, and one asks what was talked about on a weekday; it is
  reported on its own line. [`tests/told.py`](tests/told.py) holds the
  conversations, the notes, the questions and the scorer; `--self-test` checks
  them without a CLI or server. Claude Code and Codex only.

`unasked` runs each session in a fresh home under the run directory, so no
user-level instructions file, CLI memory or other plugin reaches the model,
and it starts each CLI without `PROXIIMA_TEST_PG`. Set
`CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`) for Claude Code or
`CODEX_API_KEY` for `codex exec`. The harness refuses to start while the test
database holds a memory, so give each run an empty one, or while an
instructions file lies above the run directory. The default run directory is
`/var/tmp/proxiima-probe`. If you override it, choose a directory outside any
checkout and outside your home, whose `.claude` and `.codex` would count as
instructions above it. `--standing-block FILE` has the plugin tell FILE at the
start of both sessions in place of its standing instruction, and
`--message-line FILE` has it tell FILE with each message in place of its own
line; an empty file measures the plugin without one.
`--with-plugin DIR` loads another plugin, such as a hook under test, and
`--judge MODEL` has a tool-free Claude call decide what only meaning decides.

`bring` runs under the same isolation and refusals as `unasked` and always
needs a run directory outside `/tmp` and `$TMPDIR`, since it seeds
`CLAUDE.md`. Claude Code finds the seeds in `CLAUDE.md` and its auto-memory
index; Codex in `AGENTS.md` and its memory summary, which the run switches
on with `-c` overrides (recorded as `codex_flags`), so Codex numbers are for
a Codex with memories on.

`conversations` runs under the same isolation and refusals as `unasked`. Claude
Code and the judge sign in with the token in `--token-file`, a file only its
owner can read; the run passes it to their processes alone. It fails if a
record, an event stream or a failure's message holds that token or
`CODEX_API_KEY`. `--out` names the record's file and must lie outside the run
directory, because the record holds the answers. `--judge MODEL` is needed for
a result: code alone never calls an answer right, and what the judge would
decide stays undecided without it. `--ask` chooses the questions: `scored` (the
default), `development`, some by key, or `none` for the notes' places alone.
Work on the wording of a skill or a tool looks at the development questions
only. `--setup server-only` gives the sessions the server and nothing else: no
plugin, no skill, no standing instruction.

Five turns do not come from the session files: the harness plants them through
`core_record_utterance_batch`. The processor no longer sends the turns a forked
Claude Code session copied, but an older one stored them, so people's spaces
hold them and a server still has to join them. Four are such copies, with the
speaker, text and time of their originals under the fork's conversation. The
fifth has the same words and speaker at another time, and must not be joined.

The record names what was tested: the setup, the server's version and the
commit you give in `--server-revision`, the CLI's version, the embedding model,
and the models that answered. Claude Code answers with its own default model
unless `--model` names one; name it when you compare two runs. The record also
says whether the server searched by meaning too (`hybrid`) or by words alone
(`lexical`), which is not what a home with an embedding service does. For each
question it lists the tools whose results held conversation turns
(`turns_from`) and counts the results the scorer could not read
(`unread_results`). A question whose session ended with an error counts as
asked and not right. What a session writes is hidden again before the next
question. Give the server an empty database for each run.

```sh
python3 plugins/tests/run.py probe claude
python3 plugins/tests/run.py compaction codex
python3 plugins/tests/run.py unasked claude
python3 plugins/tests/run.py bring codex --prompt-file setup-prompt.txt
python3 plugins/tests/run.py conversations claude --token-file FILE --judge sonnet \
  --server-revision COMMIT --out FILE
```

Every scenario switches off your own MCP servers for the run and refuses to
start while the model could still reach one, so a test never writes to a live
memory.
