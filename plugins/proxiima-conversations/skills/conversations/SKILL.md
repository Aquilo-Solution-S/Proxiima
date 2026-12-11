---
name: conversations
description: Set up, change or stop sending the user's agent conversations to Proxiima. Use when the user asks to store, send or stop sending their conversations, to leave a project or a kind of message out, or asks what is being sent.
---

# Conversations

`conversations.py`, in the folder of this file, sends what the user typed and
what agents answered to the user's Proxiima server: one Fact per turn
(`core/utterance-v1`) in the user's own space. Run it as
`python3 <folder of this file>/conversations.py <command>`. Its first lines
say what it reads, what it sends, what it keeps on this machine and every
kind of rule. Read them before you answer a question about it.

## Set up

1. **Sign in.** Run `connect <address>` with the server's MCP address: the one
   this app was given for Proxiima, which its MCP settings show. Give the user
   the page and the code it prints, as printed. When they say they allowed
   it, run `connect` without an address. If it answers "Not allowed yet", ask
   them and run it again.
2. **Show what there is.** Run `scan --since <a day about a week back>`. Tell
   the user in two or three lines how many turns it found per app, what it
   replaced as a credential and what it left out. Nothing is sent yet.
3. **Ask how long turns are kept.** Say first what the choice means: the
   server erases conversation turns older than the number, also ones it
   already holds and ones another app sent to the same space, and every turn
   it keeps is one of the memories the server may limit. Then ask: for
   example 30 days, 90 days, or for good? Run `keep <days>` or `keep forever`
   only after they chose. If it answers "Not set yet", the server waits for
   the user's own yes on its pages; `keep` without a number says what holds.
   A server whose host runs no retention keeps every turn, whatever the
   number.
4. **Ask one question:** only what is said from now on, or also what is there
   since some day? For the second, run `send --since <that day> --seconds 90`.
   It goes on where it stopped, so run the same command again until it says
   "Everything written since that day is sent." If it says another send is
   running, wait a moment and run it again. A day further back than the days
   kept is sent and then erased again.
5. **Turn it on:** `on`. From then a send starts by itself whenever a turn
   ends in an app that has this plugin, and takes along what other agent apps
   on this machine wrote meanwhile.
6. Run `status` and tell the user in one line where it stands.

## Change what is sent

The user's rules are in `settings.json` in the state folder,
`~/.proxiima-conversations` unless `PROXIIMA_CONVERSATIONS_HOME` names
another. The first lines of `conversations.py` show each kind with an
example. What users ask for most:

- leave a project out: a rule with `project`, a regular expression on the
  folder, and `"store": "no"`;
- leave a kind of message out, or store it as an agent's and not the user's:
  a rule with `text`;
- replace a format of their own, such as a customer number: `redact`.

After an edit run `scan --since <today>`. It refuses a file it cannot read
and says why, and its line "rules and blocks applied" shows whether the rule
matched. A rule acts on what is sent from then on. It changes nothing the
server already holds.

## How long turns stay

`keep` says for how many days the server keeps turns. `keep <days>` and
`keep forever` change it, as in the set-up. A note the `learn` skill made
from turns stays when its turns are erased, but its sources can then no
longer be read: run `learn` before turns grow older than the days kept.

## Stop

- `off` stops the sends; one that is running ends first. What the stream had
  not sent by then, and what is said while it is off, stays unsent when it is
  turned on again. `send --since <day>` sends it if the user wants it.
- `disconnect` forgets the sign-in on this machine.

What was sent stays on the server until the user removes it there.

## When nothing arrives

Run `status`. It says whether this machine is signed in, whether the stream
is on, and what the last send in the background did. `send` sends now what
the stream has not sent yet and shows what happened. A turn the server did
not take is sent again by the next run, and the reason is in that output.
"The sign-in is no longer valid" or "ran out" means `connect` again. "May keep no more
memories" or "may hold no more memories" means the server takes no memory there, a turn or any
other, until some are gone or the server gives more room. Fewer days in `keep` make room at the
next run of the server's retention, where its host runs one. "Names no stored turn (held)"
means the server holds the write until the user allows it on its pages; the stream waits at
that turn. In Codex, a plugin's hooks run only after the user trusted them in `/hooks`.
