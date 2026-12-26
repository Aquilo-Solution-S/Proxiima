---
name: conversations
description: Set up, change or stop sending the user's agent conversations to Proxiima. Use when the user asks to store, send or stop sending their conversations, to leave a project or a kind of message out, or asks what is being sent.
---

# Conversations

`conversations.py`, in the folder of this file, sends the user's exchanges with
agents to their Proxiima server: what they typed and the answer they got, one
Fact per turn (`core/utterance-v1`) in the user's own space. An answer never
goes without its question, and an exchange the user did not write in stays.
Run it as
`python3 <folder of this file>/conversations.py <command>`. Its first lines
say what it reads, what it sends, what it keeps on this machine, every kind
of rule and what `--json` answers. Read them before you answer a question
about it.

## Set up

1. **Sign in.** Run `connect <address>` with the server's MCP address: the one
   this app was given for Proxiima, which its MCP settings show. Give the user
   the page and the code it prints, as printed. When they say they allowed
   it, run `connect` without an address. If it answers "Not allowed yet", ask
   them and run it again.
2. **Ask which apps and folders.** Run `scan --since <a day about a week
   back> --json`. Tell the user in a few lines which apps it found, and for
   each the folders with their number of exchanges, also those that stay and
   why: most of what stays is usually what other agents, tools and programs
   wrote. Then ask which apps to read,
   and which folders to leave out, or whether only some may be sent. Write
   the answer to `settings.json` as
   [Change what is sent](#change-what-is-sent) says, `sources` always, so
   that the choice stands in the file.
3. **Show what would be sent.** Run `preview --since <the same day>
   --limit 5` and show the user those exchanges, how many more there are,
   what was replaced and what was left out. Nothing is sent yet. Change the
   settings and run it again until the user agrees.
4. **Ask how long turns are kept.** Say first what the choice means: the
   server erases conversation turns older than the number, also ones it
   already holds and ones another app sent to the same space, and every turn
   it keeps is one of the memories the server may limit. Then ask: for
   example 30 days, 90 days, or for good? Run `keep <days>` or `keep forever`
   only after they chose. If it answers "Not set yet", the server waits for
   the user's own yes on its pages; `keep` without a number says what holds.
   A server whose host runs no retention keeps every turn, whatever the
   number.
5. **Ask one question:** only what is said from now on, or also what is there
   since some day? For the second, run `send --since <that day> --seconds 90`.
   It goes on where it stopped, so run the same command again until it says
   "Everything written since that day is sent". It adds how many exchanges
   stayed here and why, which you tell the user. If it says another send is
   running, wait a moment and run it again. If it left out exchanges without a
   time (Grok writes none), ask before you add `--include-undated`: they can
   be older than that day. A day further back than the days kept is sent and
   then erased again.
6. **Turn it on:** `on`. From then a send starts by itself whenever a turn
   ends in an app that has this plugin, and takes along what other agent apps
   on this machine wrote meanwhile.
7. Run `status` and tell the user in one line where it stands.

## Change what is sent

The user's rules are in `settings.json` in the state folder,
`~/.proxiima-conversations` unless `PROXIIMA_CONVERSATIONS_HOME` names
another. The first lines of `conversations.py` show each kind with an
example. What users ask for most:

- choose which apps are read: `sources` lists them, and an empty list means
  none. Run `on` again after such a change while the stream is on: it says
  what starts and what ends, and the change counts from then. What an app
  wrote before it was added stays unsent;
- leave a folder out: a rule with `project`, a regular expression on the
  folder as `scan --json` shows it, and `"store": "no"`. No rule by text or
  speaker sends what it leaves out, wherever that one stands. An exchange also
  stays when its session started in that folder or was in it before the
  exchange ended. For a folder in it that may go, put two rules with its
  `project` before it, one for each speaker, as the first lines of
  `conversations.py` say;
- send these folders and no other: one rule, shown there too;
- decide about exchanges whose folder the app's file does not say:
  `unknown_folders`. They are held as soon as a rule names a folder;
- leave out every exchange with a kind of message in it (`"store": "no"`), or
  say that such a message is an agent's and not the user's (`"store":
  "agent"`): a rule with `text`;
- send only their own words, without the answers: the rule
  `{"speaker": "agent", "store": "no"}`;
- replace a format of their own, such as a customer number: `redact`.

After an edit run `scan --since <today>`. It refuses a file it cannot read
and says why, its line "rules and blocks applied" shows whether the rule
matched, and it says how many exchanges stayed, why and by which rule.
`preview` shows the exchanges that would go next, and `preview --since
<today>` those of today. A rule
acts on what is sent from then on, and changes nothing the server already
holds. What stayed here under the settings before goes with
`send --since <day>`, which starts over when the settings, the sign-in or
the space changed; the server stores no turn twice. It sends all that was
written since that day, also what was said before the stream was on or while
it was off, so name no earlier day than the user wants.

## How long turns stay

`keep` says for how many days the server keeps turns. `keep <days>` and
`keep forever` change it, as in the set-up. A note the `learn` skill made
from turns stays when its turns are erased, but its sources can then no
longer be read: run `learn` before turns grow older than the days kept.

## Stop

- `off` stops the sends; one that is running ends first. What the stream had
  not sent by then, and what is said while it is off, stays unsent when it is
  turned on again. `send --since <day>` sends it if the user wants it, and
  `--tool <name>` with it only what that app wrote.
- To stop one app only, take it out of `sources` and run `on` again. Chosen
  again later, it starts from then.
- `disconnect` forgets the sign-in on this machine.

What was sent stays on the server until the user removes it there.

## When nothing arrives

Run `status`. It says whether this machine is signed in, whether the stream
is on, since when for each app, and what the last send in the background
did. "Nothing is sent" there means that this machine's clock was set back
behind the start: run `off` and `on`, and `send --since <day>` for what was
said meanwhile. An exchange that is "still at work" goes once the app's file
says that the agent's work ended. "The person did not write in them" and
"another program wrote them in the person's place, or started their turn" name
what no setting sends: answers to other agents, tools and notices, sessions of
T3 Code, `claude -p`, `codex exec`, `grok -p` and subagents, and turns that
`codex exec resume` or `codex queue` started in a session of the user's own.
"Undated" exchanges stay because nothing shows when they were written, as when
an app wrote its file anew; ask before you send them with
`send --since <day> --include-undated`. `preview` shows what would go next. It
shows whole exchanges, so a question the server already holds may be in it.
`send` sends now what the stream has not sent yet and shows what happened. A
turn the server did not take is sent again by the next run, and the reason is
in that output.
"The sign-in is no longer valid" or "ran out" means `connect` again. "May keep no more
memories" or "may hold no more memories" means the server takes no memory there, a turn or any
other, until some are gone or the server gives more room. Fewer days in `keep` make room at the
next run of the server's retention, where its host runs one. "A full plan" is the same
where the server has plans: the line says how many memories it holds and the plan's name, where
the server gives one, and what waits goes with a later run once there is room. "Names no stored turn (held)"
means the server holds the write until the user allows it on its pages; the stream waits at
that turn. In Codex, a plugin's hooks run only after the user trusted them in `/hooks`.
