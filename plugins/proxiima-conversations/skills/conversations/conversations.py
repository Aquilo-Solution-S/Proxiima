#!/usr/bin/env python3
"""Sends what was said in local agent sessions to a Proxiima server as utterance Facts.

It reads the session files Claude Code, Codex and Grok keep and sends whole exchanges. An exchange
is what a person wrote to an agent and the answer they got. It opens with the first message after
the exchange before it, whoever wrote that message, and closes when the agent's work on it ends,
with an answer or without one. It is sent only when its person wrote in it and nothing they chose
holds it back. Then their messages and the answer go, and nothing else in it: what other agents,
tools or the app wrote stays, and so does what the agent said before the switch was on. An answer
is never sent without its question.

No tool input or output is read, no thinking, nothing an agent said on its way to a tool call and
no command of the app itself, such as `/cost` or `!ls`; a command with words of the person's own,
such as `/review the parser`, is theirs. What an agent asks through a tool and the reply to it are
tool input and output, so they stay out too. Of an exchange the agent is still at work on nothing
is sent. A later message joins it, also one typed while the agent works, and it goes once the file
says that the work ended:

    Claude Code   an answer is a text with the stop reason `end_turn` or `stop_sequence`, with every line
                  of that message. The work ended without one where the app writes `turn_duration`, a
                  line with `isApiErrorMessage`, or in the person's place one with `interruptedMessageId`.
                  A file that does not say who typed a line has `[Request interrupted by user]` there.
    Codex         an answer is all of a turn that is an `AgentMessage` of the phase `final_answer`. The work
                  ended without one at `turn_aborted` or `task_complete`, which says so also of a turn
                  that failed.
    Grok          an answer is what the agent wrote without calling a tool. The file has no mark for work
                  that ended without one, so the next message joins.
    turn files    each line of an agent is an answer.

Where a file does not show whose message it is or where an answer ends, less is sent. A text without
such a mark is no answer, and an answer that follows no message this reads belongs to nobody's
question. So where an app names no phase or stop reason, the person's messages go alone or wait.
Where a text of Claude Code was cut off (`max_tokens`, `model_context_window_exceeded`, `refusal`),
the app has the agent go on by itself, up to three times. The parts before are then no part of
the answer, and where it gives up it writes a line with `isApiErrorMessage`. A line in the person's
place is theirs where its `origin` is `human` or it has none.

A session that another program wrote in the person's place sends nothing, whatever the rules say.
Its file says so in a field: in Claude Code `"entrypoint"` is `t3-code` (T3 Code sends its own
exchanges) or `sdk-cli` (`claude -p`), in the first line of a Codex file `"originator"` is `T3
Code`, `"source"` is `exec` or names a `subagent`, and for Grok `summary.json` beside the session
has the `"session_kind"` `headless` (`grok -p`). Whoever runs `claude -p`, `codex exec` or `grok
-p` by hand loses those prompts too. A file without the field, or with another value, counts as the
person's, as do `sdk-ts` and `sdk-py`, since editors use them for what a person types. A Codex file
also says of each turn what started it, `"turn_trigger"` in its `task_started`. `user` is a person
at the terminal. Codex starts a turn for `goal` and `daemon_recovery` without a message, so what
stands there in the person's place was typed on the way, and such a turn goes by the session, as
one that does not say what started it. Any other value is a program: `exec` for `codex exec
resume`, `realtime` for a voice call, or `queue`, which `codex queue` writes for a script too. It
also ends what the turn before left open.

Credentials are replaced by their kind, and each turn is written once: through
`core_record_utterance_batch`, as many to a call as the server's listing says one takes, or through
`core_record_utterance` where it lists no batch call. An answer goes in a call after its
question's. Where the server refuses the question, holds it with other content, or answers that
it was erased (`{"erased": true}`), the answer stays and the exchange is done. An exchange goes as a whole: where a run ended within one, the next sends all of it again,
and only the server says what it holds. So a preview may show a question that is already there. An
answer that shows up again in another conversation is stored once and pointed to from there. A
turn's key is the app's own id for it, so the server stores no turn twice: the places this keeps
are a saving, not what makes it correct.

Each turn is one memory of the person's space. `keep` sets the server's retention for the
conversation turns of that space, whoever sent them, and for no other schema. A turn ages from
when it was said, or from when it was sent where an app's file gives no time, as Grok's does not.

At a session start Claude Code and Codex run `session`, which tells the agent the id its
conversation is stored under, the `Turn.conversation` of the turns to come. It says nothing where
the stream would not send them: signed out, off, during a pause, a tool or folder not chosen, or a
session another program writes in. It sends and calls nothing.

    conversations.py connect ADDRESS       start a sign-in at the server's MCP address
    conversations.py connect               finish it, once the person allowed it on the server's page
    conversations.py scan [--since DAY]    count what the session files hold, send nothing
    conversations.py preview [--since DAY] show the next exchanges as they would be sent, send nothing;
                                           `--limit N` of them (default 20)
    conversations.py on                    from now on, send what is said when a turn ends; run it
                                           again after a change of the tools, so that it counts at once
    conversations.py off                   stop
    conversations.py send                  send now what the stream has not sent yet
    conversations.py send --since DAY      send what was written since a day, newest file first
                                           across all tools (turns inside a file keep their order);
                                           run again to go on (`--seconds N`, or `--limit N` writes
                                           the server did not hold yet, ends a run early)
    conversations.py keep                  say for how many days the server keeps turns
    conversations.py keep DAYS | forever   ask it to keep them that long
    conversations.py status                signed in or not, on or off, the tools, the settings, the
                                           last background send
    conversations.py session               what an app's hook runs at a session start: from the hook's
                                           input on stdin, the agent's conversation id on stdout
    conversations.py disconnect            forget the sign-in on this machine

With `--since`, `scan`, `preview` and `send` leave out exchanges whose file gives no time, and say
how many; `--include-undated` takes them. `--tool NAME`, given once or more, reads only those tools.
`send` takes chosen tools alone; `scan` and `preview` also show what one that is not chosen holds.
`send`, `on` and `keep` also accept `--server ADDRESS --token-fd FD` so a caller can pass a bearer
token over an inherited file descriptor without writing `credentials.json`. A token handed over
says that a program runs it, so they then refuse, before any request, unless a `settings.json`
stands that says what its person chose: there a missing file does not mean the usual places.

Python 3.9 or newer on macOS or Linux, standard library only. It runs no other program, follows
no redirect, and calls no address but the server's and the sign-in addresses that server names.
State is kept in $PROXIIMA_CONVERSATIONS_HOME (default ~/.proxiima-conversations): the sign-in
(`credentials.json`, readable by its owner alone), how far the stream read each session file
(`offsets.json`), how far a send since a day got (`history.json`) and one of turn files
(`files.json`), the answers the server holds (`answers.json`), whether the stream is on and since
when for each tool (`stream.json`), what the last background send did (`last-send.json`), and why
the last session start could not tell its agent the id, where it could not (`session-start.json`).

One message of the person from before the start, or without a time that shows it, keeps its whole
exchange here. The stream takes a turn as new by its own time, and one without a time by its place:
past what was read of its file, or in a file that was not there before and changed since the start
of its tool, so a Grok session copied in from elsewhere with a new file time counts as new. Where
an app wrote a file anew, or `offsets.json` is gone, turns go by their time alone, and those
without one, or with one that was still to come when the file was looked at, stay and count as
"undated". Where the clock was set back behind the start of a tool, the stream stops and says so
until the clock has passed the start, or it is turned off and on again. The record of a send since
a day, or of turn files, holds for exactly that send: with other settings, another sign-in or
another space it starts over.

Where Claude Code copied turns from another session, as a fork of it, they are that session's: they
are counted as "forked" and not sent, also where the app has deleted that session's file. A new
answer to a question that is only a copy stays.

`settings.json` there holds what the person chose. Every part may be missing.

`sources` names the tools and where their session files are. Without it each app is read at its
usual place; an empty list means no tool, so nothing is read. A tool added while the stream is
on starts at the next send, or at once with `on`: what it wrote before stays unsent, as does
what it wrote while it was not chosen. A stream turned on without `sources` keeps the apps that
had a usual place then, whatever a later version of this file reads.

`rules` name turns by regular expressions on their text or their project folder and say how they
are stored: as the person's (`user`), as an agent's (`agent`), or not at all (`no`). The first
rule that matches a turn says how it is stored. A folder is asked about on its own: of the rules
that match the turn and name a `project`, the first says whether it may go, whatever rule by
text or speaker stands before. So a folder left out stays here, and an exception to it, such as
`/clients/acme/public`, stands before it: one rule with `"speaker": "user", "store": "user"` and
one with `agent` for both, since `store` says whose words a turn is.

A `no` rule that matches a message in the person's place keeps the whole exchange here, and so does
one that names a `project` and matches the answer. Any other `no` rule on the answer leaves out the
answer alone, all of it also where only a part matches: `{"speaker": "agent", "store": "no"}` sends
only the person's own words. A message stored as an agent's (`"store": "agent"`) is not the
person's: it does not go, and does not make the exchange theirs. No rule looks at what the app
marks as its own, such as a task's notice.

A `no` rule looks at every folder the session was in, the one it started in and each from where the
exchange opened to its end, and `/clients/acme/` names the folder itself and all in it. Any other
rule looks at the folder the turn was written in, so with an exception for `/clients/acme/public`
an answer written there goes even if its session passed `/clients/acme/private` on the way. Write a
folder as `scan --json` shows it, since upper and lower case and links count; `~` at the start of a
path is the home folder. Where a file does not say the folder, `unknown_folders` decides: `send`,
or `hold`, which keeps the exchange here. If it is missing, such exchanges are held as soon as a
rule names a `project`.

`cut` names text a host puts around what was said, which is taken out before the rules look.
`redact` adds formats to replace. `blocks` describes JSON a host puts into a prompt and how it
reads as plain text. `pauses` names time intervals (`{"from": TIME, "to": TIME}`, with `to`
omitted for an ongoing pause) during which nothing said is sent, also not later: a question's time
decides for the question, an answer to a question said during a pause stays too, and an answer
written during a pause stays while a question written before the pause leaves alone. This holds for
the conversation as this file sends it: an agent may still record a decision with the sentences it
rests on, during a pause and in a folder a rule leaves out.

    {"sources": [{"reader": "claude-code", "files": "~/.claude/projects/*/*.jsonl"}],
     "rules": [{"project": "/clients/acme/", "store": "no"},
               {"name": "relayed", "speaker": "user", "text": "^\\[Host: agent ", "store": "agent"}],
     "unknown_folders": "hold",
     "cut": [{"name": "host instructions", "pattern": "(?s)^<instructions>.*?</instructions>\\s*"}],
     "redact": [{"kind": "customer-number", "pattern": "\\bK-[0-9]{8}\\b"}],
     "blocks": [{"name": "comments", "find": "(?s)<comments>(\\[.*\\])</comments>", "item": "note",
                 "lines": ["On \\"{passage}\\": {comment}", "Quoted: \\"{passage}\\""], "strip": "\\[note-\\d+\\] ?"}]}

To choose the other way round, only these folders and no other, one rule leaves out every folder
that is none of them:

    {"project": "^(?!/work/app(/|$)|/work/notes(/|$))", "store": "no"}

`scan`, `preview` and `status` take `--json` and then print one JSON object and nothing else.
`send --json` prints JSON lines: one after each server call with `"done": false`, `"calls"`,
`"stored"`, `"written"`, `"replayed"`, `"erased"`, `"conflict"` and `"refused"`, and a final line
with `"done": true`, `"busy"`, `"all_sent"`, `"still_at_work"`, those same counts and the `LAST`
summary fields. Every final line carries the same keys; when another send holds the lock, `"busy"`
is `true` and `"all_sent"` is `false`. `"all_sent"` speaks of finished exchanges; `"still_at_work"`
counts exchanges the agent has not finished yet. A refusal is `{"error": WHY}` with exit code 1.
Times are RFC 3339 in UTC, `null` stands for none, and a folder is `null` where the app's file does
not say it.

    scan     {"since": TIME, "tools": [TOOL], FOUND}
      TOOL     {"tool", "chosen", "read": whether its files were opened, "places": [where it looks],
               "files": how many are there}. It lists every tool with a usual place or named in the
               settings, and opens files of those that are chosen, or of those `--tool` names.
      FOUND    "conversations", "characters": how many leave, "exchanges": [{"tool", "folder", "count",
               "turns": how many leave in them}], LEFT, "replaced": {KIND: COUNT}, "copies": answers
               pointed to, "applied": {the name of a rule, cut or block: COUNT}, "not_turns": {why a
               line is no turn: COUNT}
      LEFT     "left_out": [{"tool", "folder", "reason", "rule": its name or null, "count"}], the exchanges
               that stay, each once, and "answers_left_out": [{"tool", "folder", "rule", "count"}], the
               answers a rule leaves out of an exchange that goes
      reason   the first of these that holds: "earlier" (before the day, or before the tool was started),
               "begun_earlier" (a message of the person is, and another is not),
               "paused" (written during a pause in the settings),
               "program" (another program wrote in the person's place), "not_person" (the person did not
               write in it), "still_at_work" (for all the file says), "rule" (by speaker or text),
               "undated" (no time that shows it), "folder" (a rule by folder), "held" (unknown folder).
               So the number beside a folder that is left out is what would go without that rule
      folder   of the person's first message in the exchange, or the one that keeps it here
    preview  {"since": TIME, "stream": {"on", "since"}, "tools": [{"tool", "chosen"}], "exchanges":
               [{"tool", "conversation", "folder", "turns": [TURN]}], "more": how many exchanges would
               follow, LEFT, "notes": [what the send would say first]}
      TURN     {"speaker", "at", "folder", "text", "replaced": [{"kind", "start", "end"}]}: the text as it
               would be stored, before the server's bound on one text splits it, and where in it,
               counted in characters (Unicode code points) from 0, a replacement stands. An answer
               pointed to is one of the kind "copy".
    status   {"server": ADDRESS, "signed_in", "stream": {"on", "since", "stopped": why it sends nothing
               although it is on, or null}, "tools": [{"tool", "files", "since": when the stream
               started it}] that are chosen, "settings": the settings in effect in the form above, or
               {"error": WHY}, "last_send": LAST or null, "session_start": {"at", "failure"} where the
               last session start broke off, or null}
      LAST     {"at", "ended": null while it runs or where it was killed, "sent": {OUTCOME: COUNT},
               "waiting": turns it had read that the server had not taken when it ended, null where
               it broke off, "failure": in plain words, or null}, and where it did not break off
               FOUND, "calls", "refusals": {the server's words: COUNT}, "notes" and "stopped". One
               of an earlier version has no FOUND, or its report as "text".
"""

from __future__ import annotations

import abc
import argparse
import collections
import contextlib
import dataclasses
import datetime
import enum
import fcntl
import functools
import glob
import hashlib
import http.client
import itertools
import json
import os
import re
import string
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path, PurePath
from typing import Callable, Iterable, Iterator, NamedTuple, NoReturn

DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"
TURNS = "core/utterance-v1"  # the schema `core_record_utterance` writes
CONVERSATION = re.compile(r"[a-z-]+/[A-Za-z0-9_-]{1,128}")  # a `Turn.conversation` that `session` tells an agent
FULL = {"holder_cap_memories": "this person may keep no more memories on the server",
        "space_cap_memories": "this space may hold no more memories"}  # the server's words for it
PROTOCOL = "2025-06-18"


class Refused(Exception):
    """Why a command cannot go on, in words for the person."""


class Skip(enum.Enum):
    """Why a line of a session file holds no turn to send."""

    NOT_A_TURN = "another kind of record"
    INJECTED = "written by the harness, not typed"
    TOOL = "a tool's result"
    COMMAND = "a command of the app itself"
    OUTPUT = "what a command of the app itself put out"
    NO_TEXT = "no text in it"
    SIDECHAIN = "a subagent's line"
    SYNTHETIC = "a line the app wrote in the agent's place"
    NARRATION = "what the agent said without a word that its answer ends there, as on its way to a tool call"
    ENDED = "the app's word that the agent stopped, failed or was done"
    MALFORMED = "not the shape this reads"
    FORKED = "copied from another session, in whose file its original stands"


class Held(enum.Enum):
    """Why an exchange stays on this machine, or what holds a turn of it back: the reasons of
    `Proxiima.Conversations.Exchange` and `Proxiima.Conversations.Verdict`, in the order they are
    told. What a choice of folders changes comes last, so the number beside a folder that is left
    out is what would go without that rule."""

    NOT_CHOSEN = "toolNotChosen"
    NOT_STARTED = "toolNotStarted"
    EARLIER = "earlier"
    BEGUN_EARLIER = "begunEarlier"  # told in place of `earlier` where the person wrote in it since the start too
    PAUSED = "paused"
    PROGRAM = "anotherProgramWrote"
    NOT_PERSON = "personDidNotWrite"
    STILL_AT_WORK = "stillAtWork"
    RULE = "excludedByText"
    UNDATED = "undated"
    FOLDER = "excludedByFolder"
    HELD = "folderUnknown"


class Goes(enum.Enum):
    """What leaves of an exchange that nothing holds back: `Proxiima.Conversations.Exchange`."""

    WHOLE = "leaves"
    WITHOUT_ANSWER = "leavesWithoutAnswer"


class Tool(enum.Enum):
    """How a command stands to an agent app: `Proxiima.Conversations.Tool`."""

    NOT_CHOSEN = "notChosen"
    NOT_STARTED = "notStarted"
    READY = "ready"


class Moment(enum.Enum):
    """When a turn was written, against the start asked for and any pauses: `Proxiima.Conversations.Moment`."""

    SINCE = "since"
    EARLIER = "earlier"
    PAUSED = "paused"
    UNKNOWN = "unknown"


class Excluded(enum.Enum):
    """What the `no` rules say of a turn: `Proxiima.Conversations.Excluded`."""

    BY_NO_RULE = "byNoRule"
    BY_TEXT = "byText"
    BY_FOLDER = "byFolder"


class UnknownFolders(enum.Enum):
    """What becomes of a turn whose folder is unknown: `Proxiima.Conversations.UnknownFolders`."""

    SEND = "send"
    HOLD = "hold"


class Writer(enum.Enum):
    """Who wrote the messages of an exchange: `Proxiima.Conversations.Writer`."""

    PERSON = "person"
    PROGRAM = "program"
    OTHER = "other"


class Ending(enum.Enum):
    """How the agent's work on an exchange stands: `Proxiima.Conversations.Ending`."""

    AT_WORK = "atWork"
    ANSWERED = "answered"
    WITHOUT_ANSWER = "withoutAnswer"


def stays(tool: Tool, moment: Moment = Moment.SINCE, excluded: Excluded = Excluded.BY_NO_RULE, folder_known: bool = True,
          unknown: UnknownFolders = UnknownFolders.SEND, take_undated: bool = True) -> Held | None:
    """What holds a turn back by itself, or None: `Proxiima.Conversations.turnStays`. What is not
    given is taken as what lets a turn leave, so asked with the tool alone it says whether that
    tool's files are read."""
    if tool is Tool.NOT_CHOSEN:
        return Held.NOT_CHOSEN
    if tool is Tool.NOT_STARTED:
        return Held.NOT_STARTED
    if moment is Moment.EARLIER:
        return Held.EARLIER
    if moment is Moment.PAUSED:
        return Held.PAUSED
    if excluded is Excluded.BY_TEXT:
        return Held.RULE
    if moment is Moment.UNKNOWN and not take_undated:
        return Held.UNDATED
    if excluded is Excluded.BY_FOLDER:
        return Held.FOLDER
    if not folder_known and unknown is UnknownFolders.HOLD:
        return Held.HELD
    return None


def held_together(verdicts: Iterable[Held | None]) -> Held | None:
    """What holds some turns of one exchange back together: `Proxiima.Conversations.heldTogether`,
    from the first to the last."""
    found = set(verdicts)
    return next((held for held in Held if held in found), None)


def answer_together(verdicts: Iterable[Held | None]) -> Held | None:
    """What holds the parts of one answer back together: `Proxiima.Conversations.answerTogether`."""
    found = set(verdicts)
    return held_together(found - {Held.EARLIER, Held.PAUSED, Held.RULE}) or held_together(found)


def exchange_stays(writer: Writer, ending: Ending, messages: Held | None, answer: Held | None) -> Held | Goes:
    """What becomes of an exchange: `Proxiima.Conversations.exchangeStays`,
    `Proxiima.Conversations.a_paused_question_keeps_its_answer` and
    `Proxiima.Conversations.a_paused_answer_stays_while_its_question_leaves`. `messages` is what
    holds its messages back together and `answer` what holds its answer back."""
    if messages in (Held.NOT_CHOSEN, Held.NOT_STARTED, Held.EARLIER, Held.PAUSED):
        return messages
    if writer is not Writer.PERSON:
        return Held.PROGRAM if writer is Writer.PROGRAM else Held.NOT_PERSON
    if ending is Ending.AT_WORK:
        return Held.STILL_AT_WORK
    if ending is Ending.WITHOUT_ANSWER or answer in (Held.RULE, Held.EARLIER, Held.PAUSED):
        return messages or Goes.WITHOUT_ANSWER
    return held_together((messages, answer)) or Goes.WHOLE


class FirstTurn(enum.Enum):
    """Which of two turns goes first in a send since a day: `Proxiima.Conversations.FirstTurn`."""

    FIRST = "first"
    SECOND = "second"
    BY_PATH = "byPath"


def send_order(same_file: bool, first_earlier: bool, first_mtime: int, second_mtime: int) -> FirstTurn:
    """Which of two turns goes first in a send since a day: `Proxiima.Conversations.sendOrder`,
    `Proxiima.Conversations.each_turn_is_posted_once_and_the_newest_file_goes_first`. Inside one
    file the earlier turn goes first; between two files the one that changed last goes first across
    all tools, with path breaking ties."""
    if same_file:
        return FirstTurn.FIRST if first_earlier else FirstTurn.SECOND
    if first_mtime != second_mtime:
        return FirstTurn.FIRST if first_mtime > second_mtime else FirstTurn.SECOND
    return FirstTurn.BY_PATH


class SendAction(enum.Enum):
    """Whether a send step posts a turn or passes it: `Proxiima.Conversations.SendAction`."""

    POST = "post"
    PASS = "pass"


def send_once(posted: bool, same_record: bool) -> SendAction:
    """Whether a turn is posted on a send step: `Proxiima.Conversations.sendOnce` and
    `Proxiima.Conversations.not_two_sends_with_separate_records`."""
    return SendAction.PASS if posted and same_record else SendAction.POST


@dataclasses.dataclass(frozen=True)
class Turn:
    """One thing a person or an agent wrote, as its vendor's file holds it."""

    key: str  # the vendor's own id for it, unique across that vendor's sessions
    conversation: str
    speaker: str  # "user" or "agent"
    text: str
    at: str | None  # RFC 3339, when it was written
    project: str | None  # the folder it was written in
    folders: tuple[str, ...] = ()  # each folder a `no` rule looks at, as `Reader.exchanges` gives them
    message: str | None = None  # what the lines of one answer have in common, where the app writes it as several


class Said(NamedTuple):
    """A turn, and where its line starts and ends in its file."""

    turn: Turn
    start: int
    after: int


@dataclasses.dataclass
class Exchange:
    """What a person wrote to an agent and the answer they got, as a file holds it. It opens with
    the first message after the exchange before it, whoever wrote that message, and closes when
    the agent's work on it ends, with an answer or without one."""

    opened: int  # where the line starts that opened it
    at: str | None  # when that line was written
    folder: str | None  # the folder the session was in then
    folders: tuple[str, ...] = ()  # the one the session started in, and each it was in from then to the end of the exchange
    messages: list[Said] = dataclasses.field(default_factory=list)  # what may be the person's: not what the app marks as its own
    answer: list[Said] = dataclasses.field(default_factory=list)
    ending: Ending = Ending.AT_WORK
    answered_by: str | None = None  # the agent's message that ended it, whose other lines belong to the answer too
    program: bool = False  # another program wrote in the person's place
    own: bool = False  # a line in it is this session's, not copied from another
    after: int = 0  # where the line ends that ended it
    tail: bytes = b""  # the last bytes before that


def _texts(blocks: list, kinds: tuple[str, ...]) -> str:
    return "\n\n".join(
        b["text"] for b in blocks
        if isinstance(b, dict) and b.get("type") in kinds and isinstance(b.get("text"), str)
    )


def _str(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


@dataclasses.dataclass(frozen=True)
class Format:
    """One format to replace: its kind, and the pattern that finds it. Where the pattern has a
    group, only the group is the value that goes."""

    kind: str
    pattern: re.Pattern


class Part(enum.Enum):
    """What a line is to an exchange."""

    MESSAGE = "it stands in the user's place, whoever wrote it"
    ANSWER = "it is an agent's answer, or a part of one"
    END = "it says that the agent's work ended"


def part_of(turn: Turn | Skip) -> Part | None:
    if isinstance(turn, Turn):
        return Part.MESSAGE if turn.speaker == "user" else Part.ANSWER
    return {Skip.INJECTED: Part.MESSAGE, Skip.TOOL: Part.MESSAGE, Skip.ENDED: Part.END}.get(turn)


class Reader(abc.ABC):
    """How one agent app's session files are read; one reader reads one file. A new agent is a
    new subclass: the settings can name it as a source from then on. With `files`, it is also
    read where the settings name no sources, by each stream that is turned on from then on."""

    name: str  # how the settings name the app, and how its turns' keys begin
    files: str | None = None  # where the app usually keeps its session files
    tells: tuple[bytes, ...] = ()  # where lines name folders: one of these is in each such line and each that is a `Part`
    several = False  # whether a file holds several conversations, whose lines may alternate
    anew = False  # whether an answer to what was said since the one before may have the same `Turn.message`
    known: dict[str, type[Reader]] = {}

    def __init_subclass__(cls, **more) -> None:
        super().__init_subclass__(**more)
        Reader.known[cls.name] = cls

    def __init__(self, path: str) -> None:
        self.path = path
        self.after = 0  # where the last line read ends
        self.tail = b""  # the last bytes before that
        self.began: str | None = None  # the folder the session started in
        self.passed: list[str] = []  # each folder since the exchange opened, the present one last
        self.program = False  # whether another program writes in the person's place, as the session says in a field
        self.answered_by: str | None = None  # the agent's message that ended the exchange before

    @abc.abstractmethod
    def turn(self, line: dict, at: int) -> Turn | Skip:
        """The line that starts at byte `at` of the file, as a turn or as why it is none."""

    @classmethod
    def conversation_of(cls, session: str) -> str:
        """The `Turn.conversation` of the turns of the session the app calls `session`."""
        return f"{cls.name}/{session}"

    def at_start(self, session: str) -> str | None:
        """Reads the file as a session starts that the app's hook calls `session`: sets `began` and
        `program` to what holds for the turns to come, and gives their `Turn.conversation`. None for
        an app whose hook can tell its agent nothing at a start."""
        return None

    def folder(self, line: dict) -> str | None:
        """The folder the session is in from this line on, where the line names one."""
        return None

    def time(self, line: dict) -> str | None:
        """When the line was written, where it says so."""
        return _str(line.get("timestamp"))

    def is_copy(self, line: dict) -> bool:
        """Whether the app copied `line` from the file of another session. Its folder counts, and
        so does its place in an exchange, but the turn is the other session's."""
        return False

    def is_command(self, turn: Turn) -> bool:
        """Whether `turn` is a command. It is the app's own where its output comes next."""
        return False

    def note(self, line: dict) -> None:
        """Keeps what the line says of its session."""
        folder = self.folder(line)
        if folder:
            self.began = self.began or folder
            self.passed = [passed for passed in self.passed if passed != folder] + [folder]

    def exchanges(self, offset: int, skipped: collections.Counter) -> Iterator[Exchange]:
        """The exchanges of the file in the order they end, from the one that `offset`, the end of
        a line, lies in or after, and last those the agent is still at work on. An answer with no
        message before it is one in which the person did not write."""
        self.after = self.resume(offset)
        self.tail = tail_of(self.path, self.after) or b""
        opened: dict[str | None, Exchange] = {}
        typed: Said | None = None  # the line in the user's place just before, where it is a turn

        def ended(of: str | None) -> Exchange:
            exchange = opened.pop(of)
            for turns in (exchange.messages, exchange.answer):
                turns[:] = [said._replace(turn=dataclasses.replace(said.turn, folders=tuple(filter(None, dict.fromkeys((*exchange.folders, said.turn.project))))))
                            for said in turns]
            self.answered_by = exchange.answered_by
            return exchange

        def here() -> tuple[str, ...]:
            return tuple(filter(None, (self.began, *self.passed)))

        for raw, after in complete_lines(self.path, self.after):
            start, self.after = self.after, after
            self.tail = (self.tail + raw[-Place.TAIL :])[-Place.TAIL :]
            line = line_of(raw) or {}
            self.note(line)
            turn = self.turn(line, start) if line else Skip.MALFORMED
            copied, part, of = self.is_copy(line), part_of(turn), turn.conversation if self.several and isinstance(turn, Turn) else None
            if start >= offset and (copied or isinstance(turn, Skip)):
                skipped[Skip.FORKED if isinstance(turn, Turn) else turn] += 1
            exchange = opened.get(of)
            if turn is Skip.OUTPUT and typed and self.is_command(typed.turn) and exchange and typed in exchange.messages:
                exchange.messages.remove(typed)
                if exchange.opened == typed.start:
                    del opened[of]
            if turn in (Skip.COMMAND, Skip.OUTPUT):
                typed = None
            if part is Part.END and exchange:
                if exchange.ending is Ending.AT_WORK:
                    exchange.ending, exchange.after, exchange.tail = Ending.WITHOUT_ANSWER, after, self.tail
                    exchange.folders = here()
                yield ended(of)
            if part not in (Part.MESSAGE, Part.ANSWER):
                continue
            if part is Part.ANSWER and turn.message and turn.message == self.answered_by and not self.anew:
                continue  # a late line of the answer before, which is no answer to what was said since
            if exchange and exchange.ending is Ending.ANSWERED and (part is Part.MESSAGE or turn.message != exchange.answered_by):
                yield ended(of)
                exchange = None
            if exchange is None:
                self.passed = self.passed[-1:]
                exchange = opened[of] = Exchange(start, self.time(line), self.passed[-1] if self.passed else None)
            exchange.own = exchange.own or not copied
            exchange.folders = here()
            said = Said(encodable(turn), start, after) if isinstance(turn, Turn) and not copied else None
            if part is Part.MESSAGE:
                exchange.program = exchange.program or self.program
                typed = None if self.program else said
                if typed:
                    exchange.messages.append(typed)
            else:
                exchange.ending, exchange.after, exchange.tail = Ending.ANSWERED, after, self.tail
                exchange.answered_by = turn.message
                if said:
                    exchange.answer.append(said)
                if turn.message is None:  # nothing after it can be a part of it
                    yield ended(of)
        for of in sorted(opened, key=lambda of: opened[of].ending is Ending.AT_WORK):
            yield ended(of)

    def resume(self, offset: int) -> int:
        """Puts a new reader where a read of the whole file stands at the opening of the exchange
        that `offset` lies in, and gives where that is. From a place after an answer it is the
        exchange of that answer, since more lines of it may follow."""
        start = self._opening(offset)
        if self.tells:
            for raw, after in complete_lines(self.path, 0):
                if after > start or self.began:
                    break
                self.note(self._telling(raw))
            named = (self.folder(self._telling(raw)) for raw, _ in lines_before(self.path, start))
            self.passed = list(itertools.islice(filter(None, named), 1))
        return start

    def _opening(self, offset: int) -> int:
        """Where the line ends that ended the exchange before the one `offset` lies in or after."""
        after, answered_by, within = offset, None, False
        for raw, start in lines_before(self.path, offset):
            turn = self.turn(self._telling(raw), start)
            part = part_of(turn)
            if part is Part.MESSAGE:
                within = True
            elif part is Part.END or (part is Part.ANSWER and (within or turn.message is None or turn.message != (answered_by or turn.message))):
                self.answered_by = turn.message if part is Part.ANSWER else None
                return start + len(raw) + 1 if within or answered_by else offset
            elif part is Part.ANSWER:
                answered_by = turn.message
        return 0

    def _telling(self, raw: bytes) -> dict:
        """The line, or an empty one where its bytes show that it says nothing `resume` looks for."""
        return (line_of(raw) or {}) if not self.tells or any(mark in raw for mark in self.tells) else {}


class ClaudeCode(Reader):
    """A Claude Code session file."""

    name, files = "claude-code", "~/.claude/projects/*/*.jsonl"
    tells = (b'"cwd"', b'"user"', b'"assistant"', b'"queued_command"', b'"turn_duration"')
    # `entrypoint` stands on each line: T3 Code's own sessions, and `claude -p`. The other values of
    # the Agent SDK count as a person's, since editors use them for what a person types.
    _PROGRAMS = ("t3-code", "sdk-cli")
    _OUTPUT = re.compile(r"\s*<local-command-std")  # what `/cost` put out; the line before is its call
    _COMMAND = re.compile(r"\s*<(?:command-|local-command-|bash-)")  # how the app writes `/cost` or `!ls` down
    _WORDS = re.compile(r"\s*<command-.*<command-args>\s*(?!</command-args>)\S", re.S)  # a command with words of the person's own
    _STOPPED = re.compile(r"\s*\[Request interrupted by user(?: for tool use)?\]\s*")  # the app writes it in the person's place

    def folder(self, line: dict) -> str | None:
        return _str(line.get("cwd"))

    def note(self, line: dict) -> None:
        super().note(line)
        self.program = line.get("entrypoint") in self._PROGRAMS

    def at_start(self, session: str) -> str | None:
        readable = None  # whether a line could be read; the file of a new session is not there yet
        for raw, _ in complete_lines(self.path, 0):
            line = line_of(raw)
            readable = bool(readable) or line is not None
            self.note(line or {})
            if self.began:
                break
        if readable is False:
            raise Refused("no line of the session file can be read")
        # The process that runs the hook writes the lines to come, and this is their `entrypoint`.
        self.program = os.environ.get("CLAUDE_CODE_ENTRYPOINT") in self._PROGRAMS
        return self.conversation_of(session)

    def is_command(self, turn: Turn) -> bool:
        return self._COMMAND.match(turn.text) is not None

    def is_copy(self, line: dict) -> bool:
        # A fork names the line's original so, and gives its last copy the time of the fork.
        return line.get("forkedFrom") is not None

    def turn(self, line: dict, at: int) -> Turn | Skip:
        kind, queued = line.get("type"), line.get("attachment")
        if kind == "attachment" and isinstance(queued, dict) and queued.get("type") == "queued_command":
            # What came while the agent worked, and was given to it on the way. It reads as a line in the user's place.
            kind, line = "user", {**line, "message": {"content": queued.get("prompt")}, "origin": queued.get("origin"),
                                  "promptSource": "queued" if queued.get("commandMode") == "prompt" else "system"}
        done = kind == "system" and line.get("subtype") == "turn_duration"
        if kind not in ("user", "assistant") and not done:
            return Skip.NOT_A_TURN
        if line.get("isSidechain"):
            return Skip.SIDECHAIN
        if done:
            return Skip.ENDED
        message, session, event = line.get("message"), _str(line.get("sessionId")), _str(line.get("uuid"))
        if not isinstance(message, dict) or session is None or event is None:
            return Skip.MALFORMED
        content = message.get("content")
        if kind == "user":
            blocks = content if isinstance(content, list) else [{"type": "text", "text": content}]
            text = _texts(blocks, ("text",))
            origin, source = line.get("origin"), line.get("promptSource")
            if line.get("interruptedMessageId") is not None or (origin is None and source is None and any(
                    isinstance(b, dict) and self._STOPPED.fullmatch(_texts([b], ("text",))) for b in blocks)):
                return Skip.ENDED
            if self._OUTPUT.match(text):
                return Skip.OUTPUT
            if self._COMMAND.match(text) and not self._WORDS.match(text):
                return Skip.COMMAND
            injected = (line.get("isMeta") or line.get("isCompactSummary")
                        or line.get("isVisibleInTranscriptOnly") or source == "system"
                        or (origin is not None and not (isinstance(origin, dict) and origin.get("kind") == "human")))
            if injected:
                return Skip.INJECTED
            if any(isinstance(b, dict) and b.get("type") == "tool_result" for b in blocks):
                return Skip.TOOL
            if not isinstance(content, (str, list)):
                return Skip.MALFORMED
        else:
            if line.get("isApiErrorMessage"):
                return Skip.ENDED
            if message.get("model") == "<synthetic>":
                return Skip.SYNTHETIC
            if not isinstance(content, list):
                return Skip.MALFORMED
            text = _texts(content, ("text",))
            if text.strip() and message.get("stop_reason") not in ("end_turn", "stop_sequence"):
                return Skip.NARRATION
        text = text.strip()
        if not text:
            return Skip.NO_TEXT
        return Turn(key=f"claude-code/{event}", conversation=self.conversation_of(session),
                    speaker="user" if kind == "user" else "agent", text=text, at=self.time(line), project=self.folder(line),
                    message=_str(message.get("id")) if kind == "assistant" else None)


class Codex(Reader):
    """A Codex rollout file. Its first line names the folder the session started in, and a
    `turn_context` before each prompt the folder of that turn. All it says as a final answer in one
    turn is one answer, but for what the person says in between."""

    name, files, anew = "codex", "~/.codex/sessions/*/*/*/*.jsonl", True
    tells = (b'"session_meta"', b'"turn_context"', b'"UserMessage"', b'"AgentMessage"', b'"turn_aborted"', b'"task_complete"', b'"turn_complete"',
             b'"task_started"', b'"turn_started"')

    def __init__(self, path: str) -> None:
        super().__init__(path)
        self.meta: dict | None = None  # what the first `session_meta` holds; a copy of the parent session's may follow
        self.by_program = False  # what it says of the session as a whole

    def folder(self, line: dict) -> str | None:
        payload = line.get("payload")
        return _str(payload.get("cwd")) if line.get("type") in ("session_meta", "turn_context") and isinstance(payload, dict) else None

    def note(self, line: dict) -> None:
        super().note(line)
        if self.meta is None and line.get("type") == "session_meta" and isinstance(line.get("payload"), dict):
            self.meta = line["payload"]
            source = self.meta.get("source")  # an object that names the subagent, in a subagent's own session
            self.by_program = self.meta.get("originator") == "T3 Code" or source == "exec" or (isinstance(source, dict) and "subagent" in source)
            self.program = self.by_program
        elif self._program_starts(line) is not None:
            self.program = self.by_program or self._program_starts(line)

    @staticmethod
    def _program_starts(line: dict) -> bool | None:
        """Whether a program started the turn that begins with `line`; None where none begins."""
        payload = line.get("payload")
        if line.get("type") != "event_msg" or not isinstance(payload, dict) or payload.get("type") not in ("task_started", "turn_started"):
            return None
        turn = payload.get("turn_attribution")
        return (turn.get("turn_trigger") if isinstance(turn, dict) else None) not in (None, "user", "goal", "daemon_recovery")

    def at_start(self, session: str) -> str | None:
        # The hook's `session_id` names the tree a thread belongs to. The turns carry the thread's
        # own id, which the first line holds.
        for raw, _ in itertools.islice(complete_lines(self.path, 0), 1):
            self.note(line_of(raw) or {})
        thread = _str(self.meta.get("id")) if self.meta else None
        if thread is None:
            raise Refused("the session file does not begin with its `session_meta`")
        for raw, _ in lines_before(self.path, os.path.getsize(self.path)):
            line = self._telling(raw)
            if self._program_starts(line) is not None:  # the turn that is starting, or the last one
                self.note(line)
                break
        return self.conversation_of(thread)

    def resume(self, offset: int) -> int:
        start = super().resume(offset)
        for raw, at in lines_before(self.path, start):  # to the start of the turn that goes on there, if one does
            line = self._telling(raw)
            if self._program_starts(line) is not None:
                self.note(line)
                break
            if self.turn(line, at) is Skip.ENDED:
                break
        return start

    def turn(self, line: dict, at: int) -> Turn | Skip:
        payload = line.get("payload")
        if line.get("type") != "event_msg" or not isinstance(payload, dict):
            return Skip.NOT_A_TURN
        if payload.get("type") in ("turn_aborted", "task_complete", "turn_complete") or self._program_starts(line):
            return Skip.ENDED
        if payload.get("type") != "item_completed":
            return Skip.NOT_A_TURN
        item = payload.get("item")
        if not isinstance(item, dict):
            return Skip.MALFORMED
        speaker = {"UserMessage": "user", "AgentMessage": "agent"}.get(item.get("type"))
        if speaker is None:
            return Skip.NOT_A_TURN
        thread, event, content = _str(payload.get("thread_id")), _str(item.get("id")), item.get("content")
        if thread is None or event is None or not isinstance(content, list):
            return Skip.MALFORMED
        text = _texts(content, ("text", "Text")).strip()
        if not text:
            return Skip.NO_TEXT
        if speaker == "agent" and item.get("phase") != "final_answer":
            return Skip.NARRATION
        return Turn(key=f"codex/{thread}/{event}", conversation=self.conversation_of(thread), speaker=speaker,
                    text=text, at=self.time(line), project=self.passed[-1] if self.passed else None,
                    message=_str(payload.get("turn_id")) if speaker == "agent" else None)


class Grok(Reader):
    """A Grok session's `chat_history.jsonl`. Its lines carry no id and no time, so a turn is
    keyed by where its line starts in the file, and the session and folder come from the path."""

    name, files = "grok", "~/.grok/sessions/*/*/chat_history.jsonl"
    _QUERY = re.compile(r"\s*<user_query>\s*(.*?)\s*</user_query>\s*", re.S)

    def __init__(self, path: str) -> None:
        super().__init__(path)
        session = os.path.dirname(os.path.abspath(path))
        self.session = os.path.basename(session)
        self.project = self._folder_of(os.path.dirname(session))
        self.passed = [self.project] if self.project else []

    def exchanges(self, offset: int, skipped: collections.Counter) -> Iterator[Exchange]:
        # Only the file beside the lines tells a run of `grok -p`. The app writes that before it
        # writes the first line, and puts each new version in the place of the one before whole.
        self.program = load(Path(self.path).with_name("summary.json")).get("session_kind") == "headless"
        return super().exchanges(offset, skipped)

    @staticmethod
    def _folder_of(group: str) -> str | None:
        """The folder whose sessions `group` holds. Grok names a group by the folder's path,
        URL-encoded; a path too long for that stands in the group's `.cwd` file."""
        named = urllib.parse.unquote(os.path.basename(group))
        if not os.path.isabs(named):
            try:
                named = Path(group, ".cwd").read_text(encoding="utf-8").rstrip("\r\n")
            except (OSError, ValueError):
                return None
        return named if os.path.isabs(named) else None

    def turn(self, line: dict, at: int) -> Turn | Skip:
        kind, content = line.get("type"), line.get("content")
        if kind == "tool_result":
            return Skip.TOOL
        if kind == "user":
            typed = isinstance(line.get("prompt_index"), int) and "synthetic_reason" not in line
            if not typed:
                return Skip.INJECTED
            if not isinstance(content, list):
                return Skip.MALFORMED
            text = _texts(content, ("text",))
            wrapped = self._QUERY.fullmatch(text)
            text = wrapped.group(1) if wrapped else text
        elif kind == "assistant":
            if not isinstance(content, str):
                return Skip.MALFORMED
            if content.strip() and line.get("tool_calls"):
                return Skip.NARRATION
            text = content
        else:
            return Skip.NOT_A_TURN
        text = text.strip()
        if not text:
            return Skip.NO_TEXT
        return Turn(key=f"grok/{self.session}/{at}", conversation=self.conversation_of(self.session),
                    speaker="user" if kind == "user" else "agent", text=text, at=None, project=self.project)


class TurnFile(Reader):
    """A turn file, the form another app's export is converted to:
    `{"conversation": ..., "id": ..., "speaker": "user"|"agent", "text": ..., "at": ...}`, and
    `"project": FOLDER` where the app knows the folder. Each line speaks for its own turn alone."""

    name, several = "turns", True

    def time(self, line: dict) -> str | None:
        return _str(line.get("at"))

    def resume(self, offset: int) -> int:
        return 0  # an exchange may have opened anywhere before, among the lines of other conversations

    def turn(self, line: dict, at: int) -> Turn | Skip:
        conversation, event, speaker, text = (line.get(k) for k in ("conversation", "id", "speaker", "text"))
        if (_str(conversation) is None or _str(event) is None or speaker not in ("user", "agent")
                or not isinstance(text, str) or not isinstance(line.get("project"), (str, type(None)))):
            return Skip.MALFORMED
        if not text.strip():
            return Skip.NO_TEXT
        return Turn(key=f"file/{conversation}/{event}", conversation=conversation, speaker=speaker,
                    text=text.strip(), at=self.time(line), project=_str(line.get("project")))


class Source(NamedTuple):
    """An agent app and where its session files are."""

    reader: str
    files: str

    @property
    def place(self) -> Source:
        """The same source with `~` written out, which tells whether two are the same."""
        return Source(self.reader, os.path.expanduser(self.files))


def usual_places() -> tuple[Source, ...]:
    """Each reader that has a usual place for its files, with that place."""
    return tuple(Source(name, reader.files) for name, reader in Reader.known.items() if reader.files)


class Store(enum.Enum):
    """What a rule makes of the turns it matches."""

    USER = "user"
    AGENT = "agent"
    NO = "no"


@dataclasses.dataclass(frozen=True)
class Rule:
    """One rule of the settings: the turns it names, and how they are stored."""

    name: str
    speaker: str | None  # only turns the session file gives this speaker
    text: re.Pattern | None
    project: re.Pattern | None
    store: Store

    def matches(self, turn: Turn) -> bool:
        return ((self.speaker is None or self.speaker == turn.speaker)
                and (self.text is None or self.text.search(turn.text) is not None)
                and (self.project is None or self.folder(turn) is not None))

    def folder(self, turn: Turn) -> str | None:
        """The folder of `turn` that `project` matches."""
        return next((form.rstrip("/") or "/" for form in self._folders(turn) if self.project.search(form)), None)

    def _folders(self, turn: Turn) -> list[str]:
        """The folders `project` looks at. A `no` rule looks at every folder of the turn, and at
        each with a slash after it, so that a rule for what is in a folder holds for the folder
        too. Any other rule looks at the turn's own folder as it is: matching more, it could
        store what a later rule leaves out."""
        if self.store is Store.NO:
            return [form for folder in filter(None, (turn.project, *turn.folders)) for form in (folder, folder + "/")]
        return [turn.project] if turn.project is not None else []


@dataclasses.dataclass(frozen=True)
class Block:
    """JSON a host puts into a prompt, and how it reads as plain text."""

    name: str
    find: re.Pattern  # its first group is the JSON: a list of entries, or one entry
    item: str | None  # the member of an entry that holds its values; the entry itself when None
    lines: tuple[tuple[str, frozenset], ...]  # templates with the names each needs, tried in order
    strip: re.Pattern | None  # markers elsewhere in the text that only point at the block

    def written(self, raw: str) -> list[str] | None:
        """One line per entry, or None when the JSON is of another shape."""
        try:
            entries = json.loads(raw)
        except ValueError:
            return None
        lines = []
        for entry in entries if isinstance(entries, list) else [entries]:
            values = entry.get(self.item) if self.item and isinstance(entry, dict) else entry
            if not isinstance(values, dict):
                return None
            texts = {name: value for name, value in values.items() if isinstance(value, str)}
            template = next((template for template, names in self.lines if names <= texts.keys()), None)
            if template is None:
                return None
            lines.append(template.format_map(texts))
        return lines


@dataclasses.dataclass(frozen=True)
class Pause:
    """A time interval in the settings during which nothing said is sent, also not later."""

    start: str
    end: str | None
    start_ms: int
    end_ms: int | None

    def overlaps(self, low_ms: int | None, high_ms: int | None) -> bool:
        """Whether any instant in the half-open span `[low_ms, high_ms)` falls inside `[start_ms, end_ms)`.
        `None` means unbounded on that side."""
        if self.end_ms is not None and self.end_ms <= self.start_ms:
            return False
        if high_ms is not None and high_ms <= self.start_ms:
            return False
        if self.end_ms is not None and low_ms is not None and low_ms >= self.end_ms:
            return False
        return True


@dataclasses.dataclass(frozen=True)
class Settings:
    rules: tuple[Rule, ...] = ()
    cut: tuple[Format, ...] = ()
    redact: tuple[Format, ...] = ()
    blocks: tuple[Block, ...] = ()
    sources: tuple[Source, ...] | None = None  # None where the file names none; `Stream.chosen` says what that means
    unknown_folders: UnknownFolders | None = None  # None where the file does not say
    pauses: tuple[Pause, ...] = ()

    @property
    def unknown(self) -> UnknownFolders:
        """What becomes of a turn whose folder is unknown. Unless the person says so, it is held
        once a rule names a folder, since nothing shows that the rule does not mean it."""
        if self.unknown_folders is not None:
            return self.unknown_folders
        return UnknownFolders.HOLD if any(rule.project for rule in self.rules) else UnknownFolders.SEND


class SettingsError(Exception):
    """Why the settings cannot be used."""


def _pattern(value: object, where: str) -> re.Pattern:
    if not isinstance(value, str) or not value:
        raise SettingsError(f"{where} must be a regular expression")
    try:
        return re.compile(value)
    except re.error as error:
        raise SettingsError(f"{where} is not a regular expression: {error}") from None


def _folder_pattern(value: object, where: str) -> re.Pattern:
    """A pattern on folders. `~` where a path begins in it is the home folder, as in `sources`.
    One that stands elsewhere, but within a name, would match no folder, so it is refused."""
    def home(match: re.Match) -> str:
        found = match.group(0)
        if match.lastgroup == "other":
            raise SettingsError(f"{where}: write `~/` at the start of the pattern for the home folder, or `\\~` for the character `~`")
        if found.startswith("\\"):
            return found
        if os.path.expanduser(found) == found:
            raise SettingsError(f"{where}: there is no home folder {found}")
        return re.escape(os.path.expanduser(found))
    _pattern(value, where)  # refused as the person wrote it
    return _pattern(re.sub(r"(?s)(?<![^\^(|!:=])~[\w.-]*(?=[/$)|]|\Z)|(?P<other>\\.~|(?<![\w.-])~)|\\.", home, value), where)


def read_settings(raw: object) -> Settings:
    """The settings file as rules, or the reason it cannot be used."""
    if not isinstance(raw, dict) or set(raw) - {"rules", "cut", "redact", "blocks", "sources", "unknown_folders", "pauses"}:
        raise SettingsError("the file holds rules, cut, redact, blocks, sources, unknown_folders and pauses, nothing else")
    rules, cuts, formats, described, places = (raw.get(key, []) for key in ("rules", "cut", "redact", "blocks", "sources"))
    if not all(isinstance(value, list) for value in (rules, cuts, formats, described, places)):
        raise SettingsError("rules, cut, redact, blocks and sources are lists")
    raw_pauses = raw.get("pauses", [])
    if not isinstance(raw_pauses, list):
        raise SettingsError("pauses is a list")
    try:
        unknown = UnknownFolders(raw["unknown_folders"]) if "unknown_folders" in raw else None
    except ValueError:
        raise SettingsError("unknown_folders is send or hold") from None
    cut: list[Format] = []
    for number, entry in enumerate(cuts, start=1):
        where = f"cut {number}"
        if not isinstance(entry, dict) or set(entry) != {"name", "pattern"} or not _str(entry["name"]):
            raise SettingsError(f"{where} holds a name and a pattern")
        cut.append(Format(entry["name"], _pattern(entry["pattern"], f"{where}: pattern")))
    read: list[Rule] = []
    for number, entry in enumerate(rules, start=1):
        where = f"rule {number}"
        if not isinstance(entry, dict) or set(entry) - {"name", "speaker", "text", "project", "store"}:
            raise SettingsError(f"{where} may hold name, speaker, text, project and store")
        if not set(entry) & {"speaker", "text", "project"}:
            raise SettingsError(f"{where} names no turns: give speaker, text or project")
        if entry.get("speaker", "user") not in ("user", "agent"):
            raise SettingsError(f"{where}: speaker is user or agent")
        try:
            store = Store(entry.get("store"))
        except ValueError:
            raise SettingsError(f"{where}: store is user, agent or no") from None
        text = _pattern(entry["text"], f"{where}: text") if "text" in entry else None
        project = _folder_pattern(entry["project"], f"{where}: project") if "project" in entry else None
        name = entry.get("name", entry.get("text") or entry.get("project") or entry.get("speaker"))
        if not isinstance(name, str):
            raise SettingsError(f"{where}: name is text")
        read.append(Rule(name=name, speaker=entry.get("speaker"), store=store, text=text, project=project))
    kinds: list[Format] = []
    for number, entry in enumerate(formats, start=1):
        where = f"redact {number}"
        if not isinstance(entry, dict) or set(entry) != {"kind", "pattern"} or not _str(entry["kind"]):
            raise SettingsError(f"{where} holds a kind and a pattern")
        kinds.append(Format(entry["kind"], _pattern(entry["pattern"], f"{where}: pattern")))
    blocks: list[Block] = []
    for number, entry in enumerate(described, start=1):
        where = f"block {number}"
        if not isinstance(entry, dict) or set(entry) - {"name", "find", "item", "lines", "strip"} or not {"find", "lines"} <= set(entry):
            raise SettingsError(f"{where} holds find and lines, and may hold name, item and strip")
        find = _pattern(entry["find"], f"{where}: find")
        if find.groups < 1:
            raise SettingsError(f"{where}: find needs a group around the JSON")
        templates = entry["lines"]
        if not isinstance(templates, list) or not templates or not all(isinstance(line, str) for line in templates):
            raise SettingsError(f"{where}: lines is a list of templates")
        lines = []
        for template in templates:
            try:
                fields = list(string.Formatter().parse(template))
            except ValueError as error:
                raise SettingsError(f"{where}: a line is no template: {error}") from None
            if any(name is not None and (not name.isidentifier() or spec or conversion) for _, name, spec, conversion in fields):
                raise SettingsError(f"{where}: a line names values as {{name}}, nothing more")
            lines.append((template, frozenset(name for _, name, _, _ in fields if name)))
        item, name = entry.get("item"), entry.get("name", entry["find"])
        if not isinstance(name, str) or not isinstance(item, (str, type(None))):
            raise SettingsError(f"{where}: name and item are text")
        blocks.append(Block(name=name, find=find, item=item, lines=tuple(lines),
                            strip=_pattern(entry["strip"], f"{where}: strip") if "strip" in entry else None))
    sources: list[Source] = []
    for number, entry in enumerate(places, start=1):
        where = f"source {number}"
        if not isinstance(entry, dict) or set(entry) != {"reader", "files"} or not _str(entry["files"]):
            raise SettingsError(f"{where} holds a reader and files")
        if not isinstance(entry["reader"], str) or entry["reader"] not in Reader.known:
            raise SettingsError(f"{where}: reader is one of {', '.join(sorted(Reader.known))}")
        sources.append(Source(entry["reader"], entry["files"]))
    pauses: list[Pause] = []
    for number, entry in enumerate(raw_pauses, start=1):
        where = f"pause {number}"
        if not isinstance(entry, dict) or set(entry) - {"from", "to"} or "from" not in entry:
            raise SettingsError(f"{where} holds from and may hold to")
        start, end = entry["from"], entry.get("to")
        start_s = seconds_of(start) if isinstance(start, str) else None
        if start_s is None:
            raise SettingsError(f"{where}: from must be an RFC 3339 time")
        start_ms = round(start_s * 1000)
        end_ms: int | None = None
        if end is not None:
            end_s = seconds_of(end) if isinstance(end, str) else None
            if end_s is None:
                raise SettingsError(f"{where}: to must be an RFC 3339 time")
            end_ms = round(end_s * 1000)
            if end_ms < start_ms:
                raise SettingsError(f"{where}: to cannot be before from")
        pauses.append(Pause(start, end, start_ms, end_ms))
    return Settings(tuple(read), tuple(cut), tuple(kinds), tuple(blocks),
                    tuple(sources) if "sources" in raw else None, unknown, tuple(pauses))


def plain(text: str, blocks: tuple[Block, ...], applied: collections.Counter | None = None) -> str:
    """`text` with each block the settings describe written out as lines. A block of another
    shape is left whole, so nothing that was said is lost."""
    for block in blocks:
        match = block.find.search(text)
        lines = block.written(match.group(1)) if match else None
        if lines is None:
            continue
        text = text[: match.start()] + "\n\n".join(lines) + text[match.end() :]
        if block.strip:
            text = block.strip.sub("", text)
        text = re.sub(r"[ \t]+\n", "\n", text).strip()
        if applied is not None:
            applied[block.name] += 1
    return text


def written_at(path: Path) -> Settings | None:
    """The settings written in `path`; None when there is no such file. A file that cannot be read
    as settings is refused, never taken for an empty one, and so is a link that leads nowhere."""
    try:
        return read_settings(json.loads(path.read_text()))
    except FileNotFoundError as error:
        if not path.is_symlink():
            return None
        raise SettingsError(f"cannot be read: {error}") from None
    except (OSError, ValueError) as error:
        raise SettingsError(f"cannot be read: {error}") from None


def settings_at(path: Path) -> Settings:
    """The settings in effect for `path`: none when there is no such file."""
    return written_at(path) or Settings()


class LeftOut(NamedTuple):
    """A turn a `no` rule leaves out, and whose words it is but for that rule."""

    rule: Rule  # the one by speaker or text, where both leave it out: the turn would stay without the other too
    by_folder: Rule | None  # the one that names a folder
    speaker: str


def seat(turn: Turn, settings: Settings = Settings(), applied: collections.Counter | None = None) -> Turn | LeftOut | None:
    """The turn as the person's settings store it: whose words it is and how its blocks read, the
    `no` rule that leaves it out, or None where no text is left. The first rule that matches it
    decides, but for its folder: there the first that matches and names one does, so a rule by
    text does not send what a folder keeps here."""
    text = turn.text
    for wrapper in settings.cut:
        text, taken = wrapper.pattern.subn("", text)
        if taken and applied is not None:
            applied[wrapper.kind] += 1
    if not text.strip():
        return None
    turn = dataclasses.replace(turn, text=text.strip())
    matching = [rule for rule in settings.rules if rule.matches(turn)]
    of_folder = next((rule for rule in matching if rule.project), None)
    deciding = next((rule for rule in matching if not (rule.project and rule.store is Store.NO)), None)
    speaker = deciding.store.value if deciding and deciding.store is not Store.NO else turn.speaker
    by_folder = of_folder if of_folder and of_folder.store is Store.NO else None
    if by_folder and not (deciding and deciding.store is Store.NO):
        deciding = by_folder
    if deciding:
        if applied is not None:
            applied[deciding.name] += 1
        if deciding.store is Store.NO:
            return LeftOut(deciding, by_folder, speaker)
    text = plain(turn.text, settings.blocks, applied)
    return dataclasses.replace(turn, text=text, speaker=speaker) if text else None


# Credential formats, each replaced by `[redacted:<kind>]`. A password written in prose is not
# found: this knows formats, not meanings.
_NAMED = r"(?i)(?:password|passwd|passphrase|secret|token|api[_-]?key|access[_-]?key)[\"']?\s*[:=]\s*"
# A bare value ends at its first `=` or `:`, so a line of `key=key=key=` costs one look per key.
_BARE = r"[A-Za-z0-9!#$%*+./@^_~-]"
CREDENTIALS = tuple(Format(kind, pattern) for kind, pattern in (
    ("private-key", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY[A-Z ]*-----.*?(?:-----END [A-Z ]*PRIVATE KEY[A-Z ]*-----|\Z)", re.S)),
    ("aws-key", re.compile(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b")),
    ("github-token", re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{40,})")),
    ("api-key", re.compile(r"\bsk-[A-Za-z0-9_-]{20,}")),
    ("slack-token", re.compile(r"\bxox[abprs]-[A-Za-z0-9-]{10,}")),
    ("google-key", re.compile(r"\bAIza[0-9A-Za-z_-]{35}")),
    ("jwt", re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}")),
    ("bearer", re.compile(r"(?i)(?<=\bbearer )[A-Za-z0-9._~+/-]{20,}=*")),
    ("basic-auth", re.compile(r"(?i)authorization[\"']?\s*[:=]\s*[\"']?basic\s+([A-Za-z0-9+/]{8,}={0,2})")),
    ("url-password", re.compile(r"(?<=://)[^/\s:@]+:[^@\s/]{3,}(?=@)")),
    # What a quoted value holds is the value, whatever its characters.
    ("assigned-secret", re.compile(_NAMED + r"\"([^\"\n]{6,})\"")),
    ("assigned-secret", re.compile(_NAMED + r"'([^'\n]{6,})'")),
    ("assigned-secret", re.compile(_NAMED + r"((?=" + _BARE + r"*[0-9])(?=" + _BARE + r"*[A-Za-z])" + _BARE + r"{6,}={0,2})")),
))


@dataclasses.dataclass(frozen=True)
class Mark:
    """Where a replacement stands in a text, and of what kind it is. It never holds what was there."""

    kind: str
    start: int
    end: int


def put(text: str, changes: list[tuple[int, int, str, str]], marks: list[Mark]) -> str:
    """`text` with each change put in, given as start, end, new text and kind and in their order.
    `marks` is brought along: moved with the text, without those inside what went, and with one
    for each change."""
    pieces, moved, waiting, at, shift = [], [], collections.deque(marks), 0, 0
    keep = lambda mark: moved.append(Mark(mark.kind, mark.start + shift, mark.end + shift))
    for start, end, new, kind in changes:
        while waiting and waiting[0].end <= start:
            keep(waiting.popleft())
        while waiting and waiting[0].start < end:
            waiting.popleft()
        pieces += [text[at:start], new]
        moved.append(Mark(kind, start + shift, start + shift + len(new)))
        shift += len(new) - (end - start)
        at = end
    for mark in waiting:
        keep(mark)
    marks[:] = moved
    return "".join(pieces) + text[at:]


def redact(text: str, more: tuple[Format, ...] = (), marks: list[Mark] | None = None) -> tuple[str, collections.Counter]:
    """`text` with each credential, and each format the settings add, replaced by its kind, and
    how many of each kind. `marks` gets where they stand."""
    found: collections.Counter = collections.Counter()
    marks = [] if marks is None else marks
    for known in CREDENTIALS + more:
        changes = []
        for match in known.pattern.finditer(text):
            # Of `token=...` only the value goes, which is the pattern's group.
            start, end = match.span(1) if match.groups() and match.start(1) >= 0 else match.span()
            changes.append((start, end, f"[redacted:{known.kind}]", known.kind))
        if changes:
            found[known.kind] += len(changes)
            text = put(text, changes, marks)
    return text, found


@dataclasses.dataclass(frozen=True)
class Batch:
    """What one `core_record_utterance_batch` call takes, as the server's listing says: how many
    turns, and how many UTF-8 bytes all their string values and the space hold together."""

    items: int
    bytes: int


@dataclasses.dataclass(frozen=True)
class Bounds:
    """What the server takes at most, as its tool list says: the characters of one text and of
    one idempotency key, None where the schema names no bound; and what one batch call takes,
    None where the server lists no batch call or does not say its limits."""

    text: int | None
    key: int | None
    batch: Batch | None = None


def _properties(tool: object) -> dict:
    schema = tool.get("inputSchema") if isinstance(tool, dict) else None
    fields = schema.get("properties") if isinstance(schema, dict) else None
    return fields if isinstance(fields, dict) else {}


def _field(fields: dict, name: str) -> dict:
    field = fields.get(name)
    return field if isinstance(field, dict) else {}


def bounds_of(tools: list) -> Bounds:
    """The bounds in a server's tool list, or the reason this server cannot take conversations.
    The batch call's byte limit is the `x-proxiima-max-bytes` keyword of its turns."""
    named = {t["name"]: t for t in tools if isinstance(t, dict) and isinstance(t.get("name"), str)}
    if "core_record_utterance" not in named:
        raise Refused("this server offers no core_record_utterance, so it cannot take conversations")
    single = _properties(named["core_record_utterance"])
    turns = _field(_properties(named.get("core_record_utterance_batch")), "turns")
    items, most = _positive(turns.get("maxItems")), _positive(turns.get("x-proxiima-max-bytes"))
    return Bounds(text=_positive(_field(single, "text").get("maxLength")),
                  key=_positive(_field(single, "idempotency_key").get("maxLength")),
                  batch=Batch(items, most) if items and most else None)


@dataclasses.dataclass(frozen=True)
class Write:
    """One stored utterance: a turn, or one piece of a turn longer than the server takes."""

    key: str
    turn: Turn
    text: str

    def arguments(self) -> dict:
        """What the server is given for it, alone or as one item of a batch."""
        arguments = {"speaker": self.turn.speaker, "conversation_id": self.turn.conversation,
                     "text": self.text, "idempotency_key": self.key}
        if self.turn.at:
            arguments["observed_at"] = self.turn.at
        return arguments

    def size(self) -> int:
        """Its share of a batch's byte limit: the UTF-8 bytes of the values it is given."""
        return sum(len(value.encode()) for value in self.arguments().values())


def parts(turn: Turn, bounds: Bounds) -> list[Write]:
    """Each write a turn takes: one, or one per text the server takes."""
    most = bounds.text or len(turn.text)
    pieces = [turn.text[i : i + most] for i in range(0, len(turn.text), most)]
    keyed = []
    for number, piece in enumerate(pieces, start=1):
        key = f"transcript/{turn.key}" + (f"/{number}" if len(pieces) > 1 else "")
        if bounds.key is not None and len(key) > bounds.key:
            key = "transcript/sha256/" + hashlib.sha256(key.encode()).hexdigest()
        keyed.append(Write(key, turn, piece))
    return keyed


class Answers:
    """The agents' answers the server holds. The same answer inside a turn of another
    conversation (a host relaying it, a person pasting it) is replaced there by a pointer to
    where it was said, so the store holds it once. Each remembered answer carries the sequence
    number at which it was learned, and each stored turn long enough to contain a copy carries
    the sequence number at which it was prepared, so sending a turn again reproduces its first
    text even when a newer conversation was sent before the older answer it quoted."""

    shortest = 200  # an answer shorter than this is not looked for elsewhere
    head = 64  # its first characters, which find it
    kept = 20_000  # how many answers are remembered between runs

    def __init__(self, path: Path | None, held_at: dict | None = None) -> None:
        self.path, self.held_at = path, held_at  # `destination`: another server or space holds none of them
        self.seq = 0
        self.seen: dict[str, tuple[int, str, str, int]] = {}  # head -> (length, sha256, conversation, seq)
        self.sent: dict[str, int] = {}  # turn key -> seq at which the turn was prepared when stored
        kept = load(path) if path else {}
        if kept.get("held_at") == held_at:
            if _whole(kept.get("seq")):
                self.seq = kept["seq"]
            for entry in kept.get("answers") or []:
                if (isinstance(entry, list) and len(entry) == 5 and isinstance(entry[0], str) and _whole(entry[1])
                        and isinstance(entry[2], str) and isinstance(entry[3], str) and _whole(entry[4])):
                    self.seen[entry[0]] = (entry[1], entry[2], entry[3], entry[4])
                    self.seq = max(self.seq, entry[4])
                elif (isinstance(entry, list) and len(entry) == 4 and isinstance(entry[0], str) and _whole(entry[1])
                        and isinstance(entry[2], str) and isinstance(entry[3], str)):
                    # One-time conversion of a pre-sequence entry: seq 0 means known before everything of this version.
                    self.seen[entry[0]] = (entry[1], entry[2], entry[3], 0)
            if isinstance(kept.get("sent"), dict):
                for key, at_seq in kept["sent"].items():
                    if isinstance(key, str) and _whole(at_seq):
                        self.sent[key] = at_seq

    def without_copies(self, turn: Turn, marks: list[Mark] | None = None) -> tuple[Turn, int]:
        """`turn` with each answer of another conversation replaced by a pointer, and how many.
        `marks`, the replacements in the turn, gets where the pointers stand. If `turn` was
        already stored, only answers known when it was first prepared apply, so a resend carries
        its first text."""
        text, copies, at = turn.text, [], 0
        cutoff = self.sent.get(turn.key)
        while at + self.head <= len(text):
            known = self.seen.get(text[at : at + self.head])
            if known and known[2] != turn.conversation and (cutoff is None or known[3] <= cutoff):
                length, digest, conversation, _ = known
                if hashlib.sha256(text[at : at + length].encode()).hexdigest() == digest:
                    copies.append((at, at + length, f"[copy of an answer in {conversation}]", "copy"))
                    at += length
                    continue
            at += 1
        if copies:
            turn = dataclasses.replace(turn, text=put(text, copies, [] if marks is None else marks))
        return turn, len(copies)

    def head_of(self, turn: Turn) -> str | None:
        """The characters that find `turn` elsewhere, or None where it is not looked for."""
        return turn.text[: self.head] if turn.speaker == "agent" and len(turn.text) >= self.shortest else None

    def record_sent(self, turn: Turn, at_seq: int) -> None:
        """Records the sequence at which a stored turn was prepared so resends keep its first text."""
        if len(turn.text) >= self.shortest:
            self.sent.setdefault(turn.key, at_seq)

    def remember(self, turn: Turn) -> None:
        """Keeps an agent's answer, as it was before its own copies were replaced, to be found
        elsewhere. A send calls it once the server holds the turn: a pointer must not name a
        turn that was never stored. An answer already known keeps its first conversation so
        resends never change which conversation a pointer names."""
        head = self.head_of(turn)
        if head is not None and head not in self.seen:
            self.seq += 1
            self.seen[head] = (len(turn.text), hashlib.sha256(turn.text.encode()).hexdigest(), turn.conversation, self.seq)

    def forget(self, turn: Turn) -> None:
        """Removes every known answer of `turn.conversation` when the home answers `erased`, so
        later quotes go whole instead of pointing to an erased conversation."""
        self.sent.pop(turn.key, None)
        for head in [head for head, known in self.seen.items() if known[2] == turn.conversation]:
            del self.seen[head]

    def save(self) -> None:
        if self.path:
            newest = list(self.seen.items())[-self.kept :]
            sent = dict(list(self.sent.items())[-(self.kept * 4) :])
            save(self.path, {"held_at": self.held_at, "seq": self.seq,
                             "answers": [[head, *known] for head, known in newest], "sent": sent})


def complete_lines(path: str, offset: int) -> Iterator[tuple[bytes, int]]:
    """Each complete line of `path` from `offset`, with the offset after it. A last line still
    being written has no newline yet and waits for the next run."""
    try:
        file = open(path, "rb")
    except FileNotFoundError:  # an app removed it since it was listed
        return
    with file:
        file.seek(offset)
        for raw in file:
            if not raw.endswith(b"\n"):
                return
            offset += len(raw)
            yield raw, offset


def lines_before(path: str, end: int, block: int = 1 << 20) -> Iterator[tuple[bytes, int]]:
    """Each line of `path` before `end`, which is the end of a line, without its newline and with
    where it starts, the last one first."""
    try:
        file = open(path, "rb")
    except FileNotFoundError:  # an app removed it since it was listed
        return
    with file:
        begun = b""  # the end of a line whose start is further up
        while end:
            size = min(block, end)
            end -= size
            file.seek(end)
            begun, *whole = (file.read(size) + begun).split(b"\n")
            starts = itertools.accumulate((len(raw) + 1 for raw in whole), initial=end + len(begun) + 1)
            yield from reversed([(raw, start) for raw, start in zip(whole, starts) if raw])
        if begun:
            yield begun, 0


def line_of(raw: bytes) -> dict | None:
    """The line as the object it holds, or None where it holds none."""
    try:
        line = json.loads(raw)
    except ValueError:
        return None
    return line if isinstance(line, dict) else None


def line_end(path: str, offset: int) -> int:
    """`offset`, or the end of the line it lies in: turning the stream on marks a file by its
    size, which an app may have reached in the middle of a line."""
    try:
        with open(path, "rb") as file:
            file.seek(max(offset - 1, 0))
            return offset - 1 + len(file.readline()) if offset else 0
    except FileNotFoundError:  # an app removed it since it was listed
        return offset


def tail_of(path: str, end: int) -> bytes | None:
    """The last bytes of `path` before `end`; None where the file does not reach that far."""
    begin = max(end - Place.TAIL, 0)
    try:
        with open(path, "rb") as file:
            file.seek(begin)
            tail = file.read(end - begin)
    except FileNotFoundError:  # an app removed it since it was listed
        return None
    return tail if len(tail) == end - begin else None


def look_at(path: str) -> tuple[int, int] | None:
    """The size of `path` and when it last changed, in nanoseconds; None where it is gone."""
    try:
        seen = os.stat(path)
    except FileNotFoundError:  # an app removed it since it was listed
        return None
    return seen.st_size, seen.st_mtime_ns


AT_REST = 1.0  # seconds without a change after which a file counts as written


class Place(NamedTuple):
    """How far a file was read, and what shows which of its turns are new. All before `end` was
    there when the file was looked at, which was at `seen`, so a later time in it shows nothing.
    While `mark` still fits what stands before `end`, all after it was written since. Where it does
    not, an app wrote the file anew, and no place in it says when a turn was written. All before
    `read` is dealt with: it was sent or it stays, but for the exchanges that ended later, which
    are read again from their opening and go as a whole. So no place stands within one."""

    TAIL = 4096  # how many bytes before `end` the mark is made of

    read: int
    end: int
    mark: str
    seen: float
    open: int = 0  # how far the file was read, where that found an exchange the agent was still at work on

    @staticmethod
    def mark_of(tail: bytes) -> str:
        return hashlib.sha256(tail).hexdigest()[:32]

    @staticmethod
    def new() -> Place:
        """The place in a file that is new as a whole."""
        return Place(0, 0, Place.mark_of(b""), 0.0)

    @staticmethod
    def at(path: str, end: int, read: int, seen: float) -> Place:
        """The place at `read` with all before `end` there already at `seen`."""
        tail = tail_of(path, end)
        return NOWHERE if tail is None else Place(read, end, Place.mark_of(tail), seen)

    @staticmethod
    def kept(value: object) -> Place:
        """The place a record holds, or `NOWHERE`."""
        if (isinstance(value, list) and len(value) == 4 and _whole(value[0]) and _whole(value[1]) and value[0] <= value[1]
                and isinstance(value[2], str) and _number(value[3])):
            return Place(*value)
        return NOWHERE

    def record(self) -> list:
        """The place as a record holds it, but for `open`."""
        return list(self[:4])

    def fits(self, path: str) -> bool:
        tail = tail_of(path, self.end)
        return tail is not None and self.mark == Place.mark_of(tail)

    def past(self, after: int, tail: bytes) -> Place:
        """The place after a line that ends at `after`, with the bytes read up to there."""
        if after < self.end:
            return self._replace(read=after, open=0)
        return Place(after, after, Place.mark_of(tail), time.time())


NOWHERE = Place(0, 0, "", 0.0)  # fits no file


def _whole(value: object) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def encodable(turn: Turn) -> Turn:
    """`turn` with each lone surrogate, half a pair JSON can carry and UTF-8 cannot, replaced
    by U+FFFD, so that every later step can encode it."""
    def whole(value: object) -> object:
        if isinstance(value, tuple):
            return tuple(map(whole, value))
        return value.encode("utf-16", "surrogatepass").decode("utf-16", "replace") if isinstance(value, str) else value
    return Turn(*(whole(getattr(turn, field.name)) for field in dataclasses.fields(Turn)))


def files_of(source: Source, since: float = 0.0) -> list[str]:
    """The files of `source` changed since `since`, oldest change first. It opens none."""
    changed = []
    for path in glob.glob(os.path.expanduser(source.files)):
        try:
            changed.append((os.path.getmtime(path), path))
        except FileNotFoundError:  # an app removed it since it was listed
            continue
    return [path for moment, path in sorted(changed) if moment >= since]


def session_files(since: float, sources: tuple[Source, ...]) -> Iterator[Reader]:
    """A reader for each session file changed since `since`, a source at a time."""
    for source in sources:
        for path in files_of(source, since):
            yield Reader.known[source.reader](path)


_TIME = re.compile(r"(\d{4}-\d\d-\d\d)[Tt ](\d\d:\d\d:\d\d)(?:\.(\d{1,3})\d*)?([Zz]|[+-]\d\d:\d\d)", re.ASCII)


def time_span(at: str | None) -> tuple[int, int] | None:
    """Half-open millisecond span `[low_ms, high_ms)` represented by an RFC 3339 time: width follows
    from the fractional digits present (none = 1000 ms, one = 100 ms, two = 10 ms, three or more =
    the 1 ms it lies in). None when missing or malformed."""
    parts = _TIME.fullmatch(at or "")
    if parts is None:
        return None
    day_of, clock, fraction, zone = parts.groups()
    try:
        base_ms = round(datetime.datetime.fromisoformat(
            f"{day_of}T{clock}{'+00:00' if zone in 'Zz' else zone}").timestamp()) * 1000
    except (ValueError, OverflowError):
        return None
    digits = fraction or ""
    ms = base_ms + int(digits.ljust(3, "0"))
    return ms, ms + 10 ** (3 - len(digits))


def seconds_of(at: str | None) -> float | None:
    """An RFC 3339 time in seconds since 1970, down to the millisecond; None for one that is missing
    or no such time."""
    span = time_span(at)
    return None if span is None else span[0] / 1000


def ordered_files(paths: Iterable[str]) -> list[str]:
    """`paths` ordered for a send since a day by `send_order` (`Proxiima.Conversations.sendOrder`):
    newest file first across all tools, with path breaking ties."""
    stamped = []
    for path in paths:
        try:
            stamped.append((os.stat(path).st_mtime_ns, path))
        except FileNotFoundError:  # an app removed it since it was listed
            continue

    def compare(one: tuple[int, str], other: tuple[int, str]) -> int:
        decision = send_order(False, True, one[0], other[0])
        if decision is FirstTurn.FIRST:
            return -1
        if decision is FirstTurn.SECOND:
            return 1
        return -1 if one[1] < other[1] else (1 if one[1] > other[1] else 0)

    stamped.sort(key=functools.cmp_to_key(compare))
    return [path for _, path in stamped]


def moment_of(at: str | None, start: float | None, placed: bool, seen: float | None = None,
              pauses: tuple[Pause, ...] = (), low_ms: int | None = None, high_ms: int | None = None) -> Moment:
    """When a line that gives the time `at` was written, against `start` and `pauses`. One without
    a time counts by its place in the file where that shows it was written after `start`
    (`placed`). So does one that was there when the file was looked at, at `seen`, and gives a
    later time: the clock was ahead then. A doubtful message (undated, malformed, clock-ahead, or a
    whole-second time overlapping a pause) stays as `Moment.PAUSED` whenever a pause may cover it."""
    span = time_span(at)
    written = seconds_of(at)
    untrusted = span is None or written is None or (seen is not None and round(written * 1000) > int(seen * 1000))
    if start is None:
        if pauses:
            lo, hi = (low_ms, high_ms) if untrusted else span
            if any(pause.overlaps(lo, hi) for pause in pauses):
                return Moment.PAUSED
        return Moment.SINCE
    if untrusted:
        if pauses:
            upper = high_ms
            if seen is not None:
                seen_hi = int(seen * 1000) + 1
                upper = seen_hi if upper is None else min(upper, seen_hi)
            if any(pause.overlaps(low_ms, upper) for pause in pauses):
                return Moment.PAUSED
        return Moment.SINCE if placed else Moment.UNKNOWN
    unit = 1000 if written % 1 else 1  # a time in whole seconds may be any within its second
    if round(written * unit) < int(start * unit):
        return Moment.EARLIER
    if pauses and any(pause.overlaps(span[0], span[1]) for pause in pauses):
        return Moment.PAUSED
    return Moment.SINCE


# ---- the server -------------------------------------------------------------------------------

class Outcome(enum.Enum):
    WRITTEN = "written"
    REPLAYED = "already there"
    ERASED = "erased"
    CONFLICT = "already there with other content"
    REFUSED = "refused"


class TryLater(Exception):
    """A call got no answer to go by; what it was for stays undone and is tried again."""


class Full(TryLater):
    """A home's plan has no room for a turn, which goes once there is. Its words are all a run says of it."""


class Declined(Exception):
    """The server refused what a call asked for, in its words; asking again changes nothing."""


class Conflict(Declined):
    """It holds the call's key with other content."""


class TooLarge(Declined):
    """It refused the call's body as too large (HTTP 413)."""


class LimitReached(Exception):
    """`--limit` writes were sent, or `--seconds` have passed."""


class SettingsChanged(Exception):
    """`settings.json` changed during a run; nothing more is sent until the next run."""


def _words(value: object) -> str:
    return re.sub(r"[^a-z0-9_ ]", "", value.lower())[:60].strip() if isinstance(value, str) else ""


def _later(said: str) -> TryLater:
    """Why the server took nothing now. Its word for a store that is full is put in plain words."""
    for code, plain in FULL.items():
        if code in said.lower():
            return TryLater(f"{plain} ({code})")
    return TryLater(_words(said))


def _full_plan(data: dict) -> Full | None:
    """A home's refusal of a write past a plan's memories, read from `error.data`: the `code`
    `planMemories` with the `plan`'s name and its number of `memories`, or `planSpace`, a full
    team space, with the number alone. None for anything else. The words end in the `FULL` word of
    the store's cap that was met, which is how a caller of this file knows a full store."""
    code, memories, plan = data.get("code"), data.get("memories"), data.get("plan")
    if not _whole(memories):
        return None
    most = f"{memories:,} {'memory' if memories == 1 else 'memories'}"
    if code == "planMemories":
        named = isinstance(plan, str) and plan != "" and plan.isprintable()
        holder = f"the {plan} plan" if named else "a plan the server does not name"
        holds, word = f"{holder} holds no more than {most}", "holder_cap_memories"
    elif code == "planSpace":
        holds = f"a team space holds no more than {most}, under a plan the server does not name"
        word = "space_cap_memories"
    else:
        return None
    here = "this Mac" if sys.platform == "darwin" else "this machine"
    return Full(f"a full plan: {holds}, so new conversations wait on {here} ({word})")


# Where a result marked `isError` holds what `error.data` holds on a JSON-RPC error.
ERROR_META = "dev.proxiima/error"
# How a result marked `isError` begins when it refuses what was asked.
REFUSED = re.compile(r"(malformed|invalid[ _]input|invalid_params|InvalidArgument|NotFound|memory \S+ not found)\b",
                     re.IGNORECASE)


def answer_of(reply: dict) -> dict:
    """What a tool call answered. A server refuses in one of two shapes. A reply that is an error
    names its kind in `error.data.code` or by the JSON-RPC code, of which invalid params is the
    refusal of what was asked. A result marked `isError` names its kind in `_meta` or begins
    with it, of which those in `REFUSED` are. Every other answer that is none is `TryLater`, since it is not about what
    was asked: the store is busy or down, the sign-in may not do it, the person's space is full."""
    if "error" in reply:
        error = reply["error"] if isinstance(reply["error"], dict) else {}
        data = error.get("data") if isinstance(error.get("data"), dict) else {}
        if data.get("code") == "idempotency_conflict":
            raise Conflict(_words(error.get("message")))
        if error.get("code") == -32602:
            raise Declined(_words(error.get("message")))
        full = _full_plan(data)
        if full:
            raise full
        if _words(data.get("code")):
            raise _later(data["code"])
        raise TryLater(f"error {_words(str(error.get('code')))}: {_words(error.get('message'))}")
    result = reply.get("result")
    if not isinstance(result, dict):
        raise TryLater("a reply without a result")
    text = "".join(block["text"] for block in result.get("content") or []
                   if isinstance(block, dict) and isinstance(block.get("text"), str))
    if result.get("isError"):
        meta = result.get("_meta") if isinstance(result.get("_meta"), dict) else {}
        data = meta.get(ERROR_META) if isinstance(meta.get(ERROR_META), dict) else {}
        word = re.match(r"[A-Za-z_]*", text).group(0).lower()
        if data.get("code") == "idempotency_conflict" or word == "conflict" or "idempotency_conflict" in text:
            raise Conflict(_words(text))
        if REFUSED.match(text):
            raise Declined(_words(text))
        raise _later(text) if _words(text) else TryLater("a refusal without a reason")
    answer = result.get("structuredContent")
    if not isinstance(answer, dict):
        try:
            answer = json.loads(text)
        except ValueError:
            answer = None
    if not isinstance(answer, dict):
        raise TryLater("an answer that is no object")
    return answer


def stored(answer: object) -> Outcome:
    """What one turn's result says: written, already there, or erased. A stored turn has a
    non-empty handle and no `erased` key. A turn the person deleted at the home is answered
    `{"erased": true}` with no handle. Any other result with `erased` or without a non-empty
    handle stored nothing and is tried later."""
    if isinstance(answer, dict):
        if "erased" in answer:
            if answer.get("erased") is True and "handle" not in answer:
                return Outcome.ERASED
            raise TryLater("an answer with `erased` must be `{\"erased\": true}` without a handle")
        if _str(answer.get("handle")):
            return Outcome.REPLAYED if answer.get("idempotent_replay") else Outcome.WRITTEN
    status = _words(answer.get("status")) if isinstance(answer, dict) else ""
    raise TryLater(f"an answer that names no stored turn ({status or 'no handle'})")


def outcome_of(reply: dict) -> tuple[Outcome, str]:
    """What the reply to a `core_record_utterance` call says of its turn: stored, or refused for
    what the turn is."""
    try:
        answer = answer_of(reply)
    except Conflict:
        return Outcome.CONFLICT, ""
    except Declined as why:
        return Outcome.REFUSED, str(why)
    return stored(answer), ""


def outcomes_of(reply: dict, count: int) -> list[tuple[Outcome, str]]:
    """What the reply to a `core_record_utterance_batch` call of `count` turns says of each, in
    their order. A refusal is the whole batch's (`Declined`): the server rolled it back."""
    results = answer_of(reply).get("results")
    if not isinstance(results, list) or len(results) != count:
        raise TryLater("an answer that names no result for each turn")
    return [(stored(result), "") for result in results]


def state_dir() -> Path:
    return Path(os.environ.get("PROXIIMA_CONVERSATIONS_HOME", "~/.proxiima-conversations")).expanduser()


def save(path: Path, value: dict) -> None:
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    scratch = path.with_suffix(".new")
    with open(scratch, "w", opener=lambda name, flags: os.open(name, flags, 0o600)) as file:
        json.dump(value, file)
    os.replace(scratch, path)


def load(path: Path) -> dict:
    try:
        value = json.loads(path.read_text())
    except (OSError, ValueError):
        return {}
    return value if isinstance(value, dict) else {}


def address(value: object) -> str:
    """An address this calls or shows: https, or http on this machine. A sign-in goes nowhere else."""
    parsed = urllib.parse.urlsplit(value) if isinstance(value, str) and re.fullmatch(r"[!-~]+", value) else None
    here = parsed is not None and parsed.hostname in ("localhost", "127.0.0.1", "::1")
    if parsed is None or not parsed.hostname or not (parsed.scheme == "https" or (parsed.scheme == "http" and here)):
        raise Refused(f"not an address this calls: {value!r} (https, or http on this machine)")
    return value


class _Stay(urllib.request.HTTPRedirectHandler):
    """Follows no redirect: what is sent goes to the address that was checked and to no other."""

    def redirect_request(self, *args, **more):
        return None


def _open(request: object, timeout: int):
    # Built at the call and not when this file loads: on macOS a look at the proxy settings
    # starts threads, and the background send forks before its first call.
    return urllib.request.build_opener(_Stay).open(request, timeout=timeout)


def post(url: str, body: bytes, headers: dict) -> tuple[int, dict, bytes]:
    request = urllib.request.Request(url, data=body, headers=headers, method="POST")
    try:
        try:
            with _open(request, timeout=60) as response:
                return response.status, dict(response.headers.items()), response.read()
        except urllib.error.HTTPError as error:  # a redirect too, since none is followed
            with error:
                return error.code, dict(error.headers.items()), error.read()
    except (OSError, http.client.HTTPException) as error:
        raise TryLater(type(error).__name__) from None


def form(url: str, fields: dict) -> tuple[int, dict]:
    status, _, body = post(url, urllib.parse.urlencode(fields).encode(),
                           {"content-type": "application/x-www-form-urlencoded", "accept": "application/json"})
    try:
        answer = json.loads(body)
    except ValueError:
        answer = {}
    return status, answer if isinstance(answer, dict) else {}


def document(url: str) -> object:
    """The JSON document at `url`, or None where there is none."""
    try:
        with _open(address(url), timeout=30) as response:
            return json.load(response)
    except (OSError, ValueError, http.client.HTTPException):
        return None


def _same(one: object, other: str) -> bool:
    return isinstance(one, str) and one.rstrip("/") == other.rstrip("/")


def _code(value: object) -> str:
    """An OAuth error code as an issuer gives it; anything else an issuer wrote is not repeated."""
    return value if isinstance(value, str) and re.fullmatch(r"[a-z_]{1,40}", value) else "no reason given"


def pointer_of(status: int, headers: dict) -> str:
    """Where a server's answer to a call without a sign-in says its sign-in is described
    (RFC 9728), or the reason this cannot sign in to it."""
    challenge = next((value for name, value in headers.items() if name.lower() == "www-authenticate"), "")
    named = re.search(r'resource_metadata="([^"]+)"', challenge)
    if status != 401 or named is None:
        raise Refused(f"this server does not say where to sign in (it answered {status} to a call without a sign-in)")
    return address(named.group(1))


@dataclasses.dataclass(frozen=True)
class Resource:
    """What a server's resource document says: its own name, who signs in for it, and the
    scopes a client asks for."""

    name: str
    issuer: str
    scopes: tuple[str, ...]


def resource_of(found: object, mcp: str) -> Resource:
    """The resource document of the server at `mcp`. One that is about another address is
    refused: a token asked for it would be sent to `mcp` (RFC 9728, section 3.3)."""
    name = _str(found.get("resource")) if isinstance(found, dict) else None
    issuers = found.get("authorization_servers") if isinstance(found, dict) else None
    issuer = _str(issuers[0]) if isinstance(issuers, list) and issuers else None
    if name is None or issuer is None:
        raise Refused("this server's sign-in description names no resource or no authorization server")
    if not _same(name, mcp):
        raise Refused(f"this server's sign-in description is about another address ({name!r})")
    scopes = found.get("scopes_supported")
    scopes = tuple(s for s in scopes if isinstance(s, str) and re.fullmatch(r"[!#-\[\]-~]+", s)) if isinstance(scopes, list) else ()
    return Resource(name, address(issuer), scopes)


def descriptions_of(issuer: str) -> tuple[str, str]:
    """Where an issuer describes itself, in the order to ask: its OAuth document (RFC 8414), then
    its OpenID Connect one."""
    parsed = urllib.parse.urlsplit(issuer)
    root, path = f"{parsed.scheme}://{parsed.netloc}", parsed.path.rstrip("/")
    return (f"{root}/.well-known/oauth-authorization-server{path}", f"{root}{path}/.well-known/openid-configuration")


@dataclasses.dataclass(frozen=True)
class SignIn:
    """Where an issuer registers a client, starts a device sign-in and gives out tokens."""

    registration: str
    device: str
    token: str


def sign_in_of(meta: object, issuer: str) -> SignIn:
    """The sign-in addresses in the document of `issuer`, or the reason this cannot sign in there."""
    if isinstance(meta, dict) and not _same(meta.get("issuer"), issuer):
        raise Refused("this server's issuer describes another issuer than the one the server names")
    names = ("registration_endpoint", "device_authorization_endpoint", "token_endpoint")
    found = [_str(meta.get(name)) if isinstance(meta, dict) else None for name in names]
    if None in found:
        raise Refused("this server offers no device sign-in for a new client (its issuer names no "
                      + ", ".join(name for name, value in zip(names, found) if value is None) + ")")
    return SignIn(*(address(value) for value in found))


def _positive(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) and value > 0 else None


def connect(mcp: str) -> None:
    """Starts a sign-in by device grant (RFC 8628) and says where the person allows it."""
    status, headers, _ = post(address(mcp), b"{}", {"content-type": "application/json"})
    resource = resource_of(document(pointer_of(status, headers)), mcp)
    described = next((found for found in map(document, descriptions_of(resource.issuer)) if found is not None), None)
    sign_in = sign_in_of(described, resource.issuer)
    status, _, body = post(sign_in.registration, json.dumps({
        "client_name": "Proxiima conversations", "redirect_uris": [],
        "grant_types": [DEVICE_GRANT, "refresh_token"], "token_endpoint_auth_method": "none",
    }).encode(), {"content-type": "application/json"})
    try:
        client = _str(json.loads(body).get("client_id")) if status in (200, 201) else None
    except (ValueError, AttributeError):
        client = None
    if client is None:
        raise Refused(f"the issuer refused to register this client ({status})")
    asked = {"client_id": client, "resource": resource.name}
    if resource.scopes:
        asked["scope"] = " ".join(resource.scopes)
    status, grant = form(sign_in.device, asked)
    code, device, page = (_str(grant.get(name)) for name in ("user_code", "device_code", "verification_uri"))
    if status != 200 or device is None or page is None or code is None or not re.fullmatch(r"[A-Za-z0-9-]{4,40}", code):
        raise Refused(f"the issuer refused the device sign-in ({status}: {_code(grant.get('error'))})")
    page = address(_str(grant.get("verification_uri_complete")) or page)
    save(state_dir() / "pending.json", {
        "mcp": mcp, "token_endpoint": sign_in.token, "client_id": client, "device_code": device,
        "interval": _positive(grant.get("interval")) or 5})
    print(f"Open {page} and enter the code {code}.")
    print("When that is done, run `connect` again without an address.")


def finish(wait: int) -> int:
    """Asks whether the person allowed the sign-in `connect` started, for at most `wait` seconds.
    The issuer says when the code ran out; until then the started sign-in is kept."""
    path = state_dir() / "pending.json"
    pending = load(path)
    if not pending.get("device_code"):
        raise Refused("no sign-in was started: run `connect ADDRESS` first")
    until = time.monotonic() + wait
    while True:
        status, token = form(pending["token_endpoint"], {
            "grant_type": DEVICE_GRANT, "device_code": pending["device_code"], "client_id": pending["client_id"]})
        if status == 200 and _str(token.get("access_token")):
            lasts = _positive(token.get("expires_in"))
            save(state_dir() / "credentials.json", {
                "mcp": pending["mcp"], "token_endpoint": pending["token_endpoint"], "client_id": pending["client_id"],
                "access_token": token["access_token"], "refresh_token": _str(token.get("refresh_token")),
                "expires_at": time.time() + lasts if lasts else None})
            path.unlink()
            print("Signed in.")
            return 0
        error = token.get("error")
        if error == "slow_down":
            pending["interval"] += 5
            save(path, pending)
        elif error != "authorization_pending":
            if status >= 500 or not isinstance(error, str):
                raise TryLater(f"http {status}")
            path.unlink()
            raise Refused(f"the sign-in ended ({_code(error)}): run `connect ADDRESS` again")
        if time.monotonic() + pending["interval"] > until:
            print("Not allowed yet. Open the page, enter the code, then run `connect` again.")
            return 75
        time.sleep(pending["interval"])


def saved_credentials() -> dict:
    """The sign-in saved on disk in `credentials.json`, or an empty dict."""
    return load(state_dir() / "credentials.json")


def read_token_fd(fd: int) -> str:
    """Reads a bearer token from an inherited file descriptor and closes it. Never includes any
    bytes of the token in an error message, and refuses stdout/stderr before closing anything."""
    if fd in (1, 2):
        raise Refused("`--token-fd` cannot be 1 (stdout) or 2 (stderr)")
    chunks: list[bytes] = []
    total = 0
    limit = 65536
    try:
        while True:
            chunk = os.read(fd, 4096)
            if not chunk:
                break
            total += len(chunk)
            if total > limit:
                raise Refused("the token from the file descriptor is too long")
            chunks.append(chunk)
    except OSError:
        raise Refused("could not read the token from the file descriptor") from None
    finally:
        with contextlib.suppress(OSError):
            os.close(fd)
    try:
        token = b"".join(chunks).decode("utf-8").rstrip("\r\n")
    except UnicodeDecodeError:
        raise Refused("the token from the file descriptor is not valid UTF-8") from None
    if not re.fullmatch(r"[!-~]+", token):
        raise Refused("the token from the file descriptor is empty or invalid")
    return token


def credentials_from_fd(server: str, fd: int) -> dict:
    """Builds in-memory credentials from `--server` and `--token-fd` without writing to disk."""
    if fd in (1, 2):
        raise Refused("`--token-fd` cannot be 1 (stdout) or 2 (stderr)")
    try:
        mcp = address(server)
    except BaseException:
        with contextlib.suppress(OSError):
            os.close(fd)
        raise
    return {"mcp": mcp, "access_token": read_token_fd(fd)}


class Server:
    """One MCP session with the server, as the client the person allowed. It is opened by the
    first call that needs it, so a run with nothing to send calls nothing."""

    def __init__(self, credentials: dict | None = None) -> None:
        if credentials is not None:
            self.path: Path | None = None
            self.credentials = dict(credentials)
        else:
            self.path = state_dir() / "credentials.json"
            self.credentials = load(self.path)
        if not self.credentials.get("access_token"):
            raise Refused("not signed in: run `connect ADDRESS` first")
        self.session: str | None = None
        self.space: str | None = None  # the person's own space when None
        self.calls = 0
        self._bounds: Bounds | None = None
        self.before_write: Callable[[], None] | None = None  # checked directly before every turn-carrying HTTP request
        self.notes: list[str] = []  # what a person should know about this server

    def refresh(self) -> None:
        """Renews the token. An issuer need not say how long a token lasts nor give a way to
        renew it; then the server's refusal is the first sign, and the person signs in again."""
        c = self.credentials
        if self.path is None or not c.get("refresh_token"):
            raise Refused("the sign-in ran out and cannot be renewed: run `connect ADDRESS` again")
        status, token = form(c["token_endpoint"], {
            "grant_type": "refresh_token", "refresh_token": c["refresh_token"], "client_id": c["client_id"]})
        if status >= 500:
            raise TryLater(f"http {status}")
        if status != 200 or not _str(token.get("access_token")):
            raise Refused(f"the sign-in is no longer valid ({_code(token.get('error'))}): run `connect ADDRESS` again")
        kept = load(self.path)
        if (kept.get("mcp"), kept.get("client_id")) != (c["mcp"], c["client_id"]):
            raise Refused("the sign-in on this machine changed while this was running")
        lasts = _positive(token.get("expires_in"))
        c.update(access_token=token["access_token"], expires_at=time.time() + lasts if lasts else None)
        if _str(token.get("refresh_token")):
            c["refresh_token"] = token["refresh_token"]
        save(self.path, c)

    def open(self) -> None:
        self.rpc("initialize", {"protocolVersion": PROTOCOL, "capabilities": {},
                                "clientInfo": {"name": "proxiima-conversations", "version": "1"}})
        self.rpc("notifications/initialized", None, notify=True)

    def rpc(self, method: str, params: dict | None, notify: bool = False) -> dict:
        """One call and its reply. Any answer but a reply (a status that is no success, a
        redirect, a body that is none) is `TryLater`: what the call was for stays undone."""
        expires = self.credentials.get("expires_at")
        if expires is not None and expires < time.time() + 60:
            self.refresh()
        for attempt in (1, 2):
            self.calls += 1
            message = {"jsonrpc": "2.0", "method": method}
            if params is not None:
                message["params"] = params
            if not notify:
                message["id"] = self.calls
            headers = {"content-type": "application/json", "accept": "application/json, text/event-stream",
                       "authorization": "Bearer " + self.credentials["access_token"], "mcp-protocol-version": PROTOCOL}
            if self.session:
                headers["mcp-session-id"] = self.session
            if (self.before_write is not None and method == "tools/call" and isinstance(params, dict)
                    and params.get("name") in ("core_record_utterance", "core_record_utterance_batch")):
                self.before_write()
            status, answered, body = post(self.credentials["mcp"], json.dumps(message).encode(), headers)
            if status == 401 and attempt == 1:
                self.refresh()
                continue
            if status == 404 and self.session and attempt == 1:  # the server ended the session
                self.session = None
                self.open()
                continue
            break
        if status == 413:
            raise TooLarge("too large for the server (http 413)")
        if not 200 <= status < 300:
            raise TryLater(f"http {status}")
        for name, value in answered.items():
            if name.lower() == "mcp-session-id":
                self.session = value
        if notify:
            return {}
        kind = next((v for k, v in answered.items() if k.lower() == "content-type"), "")
        if kind.startswith("text/event-stream"):
            for event in body.decode("utf-8", "replace").split("\n\n"):
                data = "\n".join(l[5:].lstrip() for l in event.splitlines() if l.startswith("data:"))
                try:
                    reply = json.loads(data)
                except ValueError:
                    continue
                if isinstance(reply, dict) and reply.get("id") == message["id"]:
                    return reply
            raise TryLater("no reply in the stream")
        try:
            reply = json.loads(body)
        except ValueError:
            raise TryLater("no JSON reply") from None
        if not isinstance(reply, dict):
            raise TryLater("no JSON reply")
        return reply

    @property
    def bounds(self) -> Bounds:
        """What the server takes at most, read from its tool list when the session opens."""
        if self._bounds is None:
            self.open()
            tools, cursor = [], None
            while True:
                listed = self.rpc("tools/list", {"cursor": cursor} if cursor else {}).get("result")
                listed = listed if isinstance(listed, dict) else {}
                tools += listed.get("tools") or []
                cursor = listed.get("nextCursor")
                if not cursor:
                    break
            self._bounds = bounds_of(tools)
            if self._bounds.batch is None and any(isinstance(t, dict) and t.get("name") == "core_record_utterance_batch"
                                                  for t in tools):
                self.notes.append("The server lists core_record_utterance_batch, but its listing does not say how many turns"
                                  " and bytes one call takes: this run sends one turn a call.")
        return self._bounds

    def write(self, writes: list[Write]) -> list[tuple[Outcome, str]]:
        """Stores `writes` and says what became of each: several in one batch call, one alone.
        A batch is atomic, so where the server refuses it, for what a turn is or for the size
        of the call, each half goes again under the same keys, down to the write it refuses."""
        spaced = {"space": self.space} if self.space else {}
        if len(writes) == 1:
            try:
                reply = self.rpc("tools/call", {"name": "core_record_utterance",
                                                "arguments": {**writes[0].arguments(), **spaced}})
            except TooLarge as why:
                return [(Outcome.REFUSED, str(why))]
            return [outcome_of(reply)]
        turns = {"turns": [write.arguments() for write in writes], **spaced}
        try:
            return outcomes_of(self.rpc("tools/call", {"name": "core_record_utterance_batch", "arguments": turns}),
                               len(writes))
        except Declined:
            half = len(writes) // 2
            return self.write(writes[:half]) + self.write(writes[half:])

    def kept(self) -> list[tuple[str, int]]:
        """The retention this sign-in reads for turns: each space that has one, and its days. An
        answer that is no list of rows says nothing about it, so it is `TryLater`."""
        self.open()
        rows = answer_of(self.rpc("tools/call", {"name": "core_retention", "arguments": {}})).get("retention")
        if not isinstance(rows, list) or not all(
                isinstance(row, dict) and isinstance(row.get("schema_id"), str) and isinstance(row.get("space"), str)
                and _positive(row.get("keep_days")) for row in rows):
            raise TryLater("an answer that names no retention")
        return [(row["space"], row["keep_days"]) for row in rows if row["schema_id"] == TURNS]

    def keep(self, days: int | None) -> dict:
        """Asks the server to keep turns `days` days, or for good. Its answer says whether it did."""
        self.open()
        arguments = {"schema_id": TURNS}
        if days is not None:
            arguments["keep_days"] = days
        if self.space:
            arguments["space"] = self.space
        return answer_of(self.rpc("tools/call", {"name": "core_set_retention", "arguments": arguments}))


# ---- commands ---------------------------------------------------------------------------------

def written_here() -> Settings | None:
    try:
        return written_at(state_dir() / "settings.json")
    except SettingsError as error:
        raise Refused(f"settings.json: {error}") from None


def settings_here() -> Settings:
    return written_here() or Settings()


def _lock(name: str, wait: bool) -> int | None:
    """The lock `name` in the state folder, or None while another process holds it and this one
    does not wait. It ends with the process, so none is left behind."""
    path = state_dir() / name
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    handle = os.open(path, os.O_WRONLY | os.O_CREAT, 0o600)
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
    except BlockingIOError:
        os.close(handle)
        return None
    return handle


def only_sender() -> int | None:
    """The lock that makes this the one process that sends, or None while another holds it."""
    return _lock("send.lock", wait=False)


@contextlib.contextmanager
def changing_the_stream() -> Iterator[None]:
    """Held from reading `stream.json` to writing it, so that a send that records the start of a
    tool does not turn a stream on again that was turned off meanwhile."""
    handle = _lock("stream.lock", wait=True)
    try:
        yield
    finally:
        os.close(handle)


def stamp(moment: float | None) -> str | None:
    """A moment as text, in UTC; None for none."""
    return None if moment is None else time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(moment))


class Places:
    """How far each session file was read, kept between runs. The stream has one such record. A
    send since a day and a send of turn files have one each, so that they go on where they stopped
    and leave the stream's alone. Theirs hold for exactly the send they were `made_for`: they
    passed over what that one kept here, so any other starts over. The server stores no turn
    twice."""

    every = 50  # writes between two saves, so a run that is cut off repeats few

    def __init__(self, name: str = "offsets.json", made_for: dict | None = None) -> None:
        self.path, self.made_for = state_dir() / name, made_for
        self.read: dict[str, Place] = {}
        self.stayed: dict[str, dict[str, int]] = {}  # how many exchanges stayed here, by file and why
        self.notes: list[str] = []
        kept = load(self.path)
        read, made, still = kept.get("read"), kept.get("made_for"), kept.get("open")
        if isinstance(made, dict) and "pauses" not in made:
            # One-time conversion of a pre-pauses history record: missing `pauses` means no pauses.
            made = {**made, "pauses": []}
        if made_for is None:
            read = read if isinstance(read, dict) else None
        else:
            same_record = made == made_for and isinstance(read, dict) and _counts(kept.get("stayed"))
            if send_once(posted=True, same_record=same_record) is SendAction.POST:
                read, earlier = None, made if isinstance(made, dict) else kept
                if self.path.exists() and earlier.get("since", made_for["since"]) == made_for["since"]:
                    self.notes.append("This send starts over: the record of the one before cannot be read, or was made with other"
                                      " settings, by another version, for another sign-in or for another space. The server stores no turn twice.")
            else:
                self.stayed = kept["stayed"]
        self.changed = read is None or not isinstance(still, dict)
        self.lost = made_for is None and read is None
        self.read = {path: Place.kept(value) for path, value in (read or {}).items()}
        if isinstance(still, dict):
            self.read.update({path: self.read[path]._replace(open=size) for path, size in still.items() if path in self.read and _whole(size)})
        elif made_for is None:
            # A version that sent turn by turn left `seen` as it was when it read on past `end`.
            now = time.time()
            self.read = {path: place._replace(seen=now) if place.seen and place.read == place.end else place for path, place in self.read.items()}

    def _shown(self, path: str, start: float | None) -> Place | None:
        """The place in `path` after which all is new; None where nothing shows one. In a send of
        its own a file written anew is read anew. In the stream none is shown in such a file, nor
        in one without a place that is older than the start of its tool."""
        place = self.read.get(path)
        if place is not None and place.fits(path):
            return place
        if self.made_for is not None:
            if self.stayed.pop(path, None) is not None:
                self.changed = True
            return Place.new()
        with contextlib.suppress(FileNotFoundError):  # an app removed it since it was listed
            if place is None and os.path.getmtime(path) >= int(start):  # a file's clock can lag a little
                return Place.new()
        return None

    def settle(self, starts: dict[str, float]) -> set[str]:
        """Mark files with no usable place together. Skip settled files on the second pass,
        but check the mark again before reading a file that may have changed during the wait."""
        mark, settled = {}, set()
        for path, start in starts.items():
            place = self._shown(path, start)
            if place is None:
                mark[path] = 0
            elif path in self.read and not self._has_more(path, place):
                settled.add(path)
        self.mark(mark, time.time())
        return settled

    def _has_more(self, path: str, place: Place) -> bool:
        seen = look_at(path)
        return seen is not None and (seen[0] not in (place.read, place.open) or bool(self.made_for is not None and place.open))

    def in_file(self, path: str, start: float | None) -> Place | None:
        """Where to read `path` on; None where it holds no more, or where an app is writing it
        anew, so that this run leaves it to the next. One that holds only exchanges the agent is
        still at work on has no more for the stream; a send of its own counts them once more."""
        place = self._shown(path, start)
        if place is None:
            return None
        self.pass_to(path, place)
        return place if self._has_more(path, place) else None

    def mark(self, files: dict[str, int | None], now: float) -> None:
        """Keeps that all each file held at `now` was there already: it is passed over, or, with a
        `read` of 0, its turns go by their own time. So do those of a file that changed between
        `now` and this look at it. It is one step, so it holds for the runs after one that is cut
        off. A file that changed just now may be half of what an app is writing. If it still
        changes after a wait, which is one for all, it gets no place, and the next run has its
        turns go by their own time."""
        first = {path: seen for path, seen in ((path, look_at(path)) for path in files) if seen}
        looked = time.time()
        for path, (size, changed) in first.items():
            read = 0 if changed / 1e9 >= now else files[path]
            self.pass_to(path, Place.at(path, size, size if read is None else read, looked))
        moving = [path for path, seen in first.items() if now - seen[1] / 1e9 <= AT_REST]
        if moving:
            time.sleep(AT_REST)
            for path in moving:
                if look_at(path) != first[path]:
                    self.pass_to(path, NOWHERE)

    def pass_to(self, path: str, place: Place, stayed: str | None = None) -> None:
        """Counts what stands before `place` as dealt with, and an exchange that ends there as one
        that stays here for the reason `stayed`."""
        if self.read.get(path) != place or stayed:
            self.changed = True
            self.read[path] = place
        if stayed:
            of_file = self.stayed.setdefault(path, {})
            of_file[stayed] = of_file.get(stayed, 0) + 1

    def save(self) -> None:
        # `open` tells the record from one of the version before, which sent turn by turn and passes over the word.
        read = {path: place.record() for path, place in self.read.items()}
        still = {path: place.open for path, place in self.read.items() if place.open}
        save(self.path, {"read": read, "open": still, **({} if self.made_for is None else {"made_for": self.made_for, "stayed": self.stayed})})
        self.changed = False


def _counts(value: object) -> bool:
    return isinstance(value, dict) and all(isinstance(of_file, dict) and all(map(_whole, of_file.values())) for of_file in value.values())


@dataclasses.dataclass(frozen=True)
class Stream:
    """Whether what is said is sent as it is said, and since when for each tool."""

    before_records = ("claude-code", "codex", "grok")  # what a missing `sources` meant when no stream kept `usual`

    on: bool
    since: float | None
    usual: tuple[str, ...]  # the tools a missing `sources` stands for, so that one a later version reads waits to be chosen
    started: tuple[tuple[Source, float], ...] | None  # None in a file of a version that kept none

    @staticmethod
    def begin(now: float | None) -> Stream:
        """A stream turned on at `now` that has started no tool yet; one that is off for None."""
        return Stream(now is not None, now, tuple(name for name, _ in usual_places()), ())

    @staticmethod
    def here() -> Stream:
        """The stream as `stream.json` holds it. One that does not say since when it is on is off."""
        kept = load(state_dir() / "stream.json")
        since, usual, tools = kept.get("since"), kept.get("usual", Stream.before_records), kept.get("tools")
        if kept.get("on") is not True or not _number(since):
            return Stream.begin(None)
        started = tuple((Source(tool["reader"], tool["files"]), tool["since"]) for tool in (tools if isinstance(tools, list) else [])
                        if isinstance(tool, dict) and _str(tool.get("reader")) and _str(tool.get("files")) and _number(tool.get("since")))
        return Stream(True, since, tuple(usual) if isinstance(usual, (list, tuple)) else (), started if "tools" in kept else None)

    def save(self) -> None:
        save(state_dir() / "stream.json", {"on": False} if not self.on else {
            "on": True, "since": self.since, "usual": self.usual,
            "tools": [{"reader": source.reader, "files": source.files, "since": since} for source, since in self.started or ()]})

    def chosen(self, settings: Settings) -> tuple[Source, ...]:
        """The tools the person chose: those `sources` names, none where it is an empty list.
        Where the settings name none, each usual place this stream was turned on with."""
        named = settings.sources
        if named is None:
            named = tuple(source for source in usual_places() if source.reader in self.usual)
        return tuple({source.place: source for source in named}.values())

    def ahead(self, now: float) -> str | None:
        """Why the stream cannot go on where the clock was set back behind a start: what is
        written now would count as written before it."""
        latest = max((since for _, since in self.started or ()), default=0.0)
        if int(latest) <= now:
            return None
        return (f"the stream was started at {stamp(latest)}, which this machine's clock has not reached ({stamp(now)}): run `off`"
                " and then `on`. `send --since DAY` sends what was written meanwhile")

    def start_of(self, source: Source) -> float | None:
        """When the stream started `source`; None where it has not."""
        return next((since for started, since in self.started or () if started.place == source.place), None)

    def taken_up(self, settings: Settings, places: Places, now: float) -> Stream:
        """The stream with exactly the chosen tools started at `now`. What the files of a tool it
        starts held then counts in `places` as read, but for a file that a tool it goes on with covers,
        since its place is known. Where the places are lost, the files of the tools it goes on
        with go by the time of each turn. The notes of `places` say both."""
        chosen = self.chosen(settings)
        added = tuple(source for source in chosen if self.start_of(source) is None)
        covered = {path: self.start_of(source) for source in chosen if source not in added for path in files_of(source)}
        marked = dict.fromkeys({path for source in added for path in files_of(source)} - covered.keys())
        if places.lost and covered:
            places.notes.append("The record of how far your session files were read is gone. What says when it was written goes by that"
                                " time. What does not stays here: `send --since DAY --include-undated` sends it.")
            for path, start in covered.items():
                with contextlib.suppress(FileNotFoundError):  # an app removed it since it was listed
                    marked[path] = None if os.path.getmtime(path) < int(start) else 0
        places.mark(marked, now)
        if self.started is None and added:
            places.notes.append("The version of this program that ran before did not keep when each tool was chosen, so each starts now."
                                " What was written since its last send stays unsent too. To send it, name the day of that send: an earlier"
                                " day also sends what was said before the stream was on, or while it was off.")
        for source in added:
            places.notes.append(f"What {source.reader} writes to {source.files} is sent from now on. What it wrote before stays unsent;"
                                " `send --since DAY` sends it.")
        started = tuple((source, now if source in added else self.start_of(source)) for source in chosen)
        return dataclasses.replace(self, started=started)


def _number(value: object) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def take_up(settings: Settings, places: Places, now: float, begin: bool = False) -> Stream:
    """The stream after it started each chosen tool it had not at `now`, and dropped each it no longer
    has: one that is chosen again later starts again. One that is off is turned on with `begin`, and
    is otherwise left as it is."""
    with changing_the_stream():
        before = stream = Stream.here()
        if stream.on or begin:
            stream = (stream if stream.on else Stream.begin(now)).taken_up(settings, places, now)
            if stream != before or places.lost:
                places.save()  # first, so that a tool counts as started only with its files marked
                stream.save()
    return stream


def settings_value(settings: Settings) -> dict:
    """The settings in effect, in the form of the file, with what a missing entry means."""
    given = lambda **entry: {name: value for name, value in entry.items() if value is not None}
    pattern = lambda found: found.pattern if found else None
    return {
        "sources": None if settings.sources is None else [source._asdict() for source in settings.sources],
        "rules": [given(name=rule.name, speaker=rule.speaker, text=pattern(rule.text), project=pattern(rule.project), store=rule.store.value)
                  for rule in settings.rules],
        "unknown_folders": settings.unknown.value,
        "cut": [{"name": cut.kind, "pattern": cut.pattern.pattern} for cut in settings.cut],
        "redact": [{"kind": added.kind, "pattern": added.pattern.pattern} for added in settings.redact],
        "blocks": [given(name=block.name, find=block.find.pattern, item=block.item, lines=[line for line, _ in block.lines],
                         strip=pattern(block.strip)) for block in settings.blocks],
        "pauses": [given(**{"from": pause.start, "to": pause.end}) for pause in settings.pauses]}


def destination(sign_in: dict, space: str | None) -> dict:
    """Where a send goes to. What the server holds is known for this server, sign-in and space alone."""
    return {"server": sign_in.get("mcp"), "client": sign_in.get("client_id"), "space": space}


def places_of_send(since: float | None, files: list[str] | None, settings: Settings, stream: Stream, take_undated: bool,
                   sign_in: dict, space: str | None) -> Places:
    """The record of a send that is not the stream's. It is made for all that says which turns go
    and where to: the settings with the tools they come to and their places, the day, whether
    turns without a time go, the sign-in and the space."""
    chosen = tuple(source.place for source in stream.chosen(settings))
    return Places("files.json" if files else "history.json", {
        **settings_value(dataclasses.replace(settings, sources=chosen)), "since": since, "undated": take_undated,
        "exchanges": True,  # a version that sent turn by turn made its record without this word
        **destination(sign_in, space)})


@dataclasses.dataclass(frozen=True)
class Reading:
    """One source as a command reads it."""

    source: Source
    tool: Tool
    start: float | None  # only what was written since then; None for all of it


def readings(settings: Settings, stream: Stream, since: float | None, asked: tuple[str, ...] = (),
             chosen_only: bool = True) -> tuple[Reading, ...]:
    """What a command reads since a day, or from the start of each file for None: each chosen
    tool, or of those only the ones `asked` names. A command that sends nothing may be asked for
    a tool that is not chosen, and reads it at its usual place."""
    chosen, others = stream.chosen(settings), []
    for name in asked:
        if any(source.reader == name for source in chosen):
            continue
        if chosen_only:
            raise Refused(f"{name} is not one of the chosen tools ({', '.join(sorted({s.reader for s in chosen})) or 'none'})")
        places = [source for source in usual_places() if source.reader == name]
        if not places:
            raise Refused(f"{name} is not chosen and has no usual place: name one of {', '.join(source.reader for source in usual_places())}")
        others += places
    return tuple(Reading(source, Tool.READY if not asked or source.reader in asked else Tool.NOT_CHOSEN, since)
                 for source in (*chosen, *others))


def of_stream(stream: Stream, read: tuple[Reading, ...]) -> tuple[Reading, ...]:
    """The same as the stream reads them: each it has started, since it was started."""
    starts = [stream.start_of(reading.source) if stream.on else None for reading in read]
    return tuple(reading if reading.tool is Tool.NOT_CHOSEN else
                 Reading(reading.source, Tool.NOT_STARTED if start is None else Tool.READY, start)
                 for reading, start in zip(read, starts))


def tools_found(settings: Settings, stream: Stream, read: tuple[Reading, ...]) -> list[dict]:
    """Each tool with a usual place or named by the settings or the command: whether it is
    chosen, where it looks, how many files are there, and whether the command reads them."""
    chosen = stream.chosen(settings)
    sources = dict.fromkeys((*chosen, *(reading.source for reading in read)))
    sources.update(dict.fromkeys(place for place in usual_places() if place.reader not in {source.reader for source in sources}))
    return [{"tool": name, "chosen": any(source.reader == name for source in chosen),
             "read": any(reading.source.reader == name and reading.tool is Tool.READY for reading in read),
             "places": [source.files for source in sources if source.reader == name],
             "files": len({path for source in sources if source.reader == name for path in files_of(source)})}
            for name in dict.fromkeys(source.reader for source in sources)]


@dataclasses.dataclass(frozen=True)
class Ready:
    """A turn that leaves, as it is stored but for the copies in it."""

    turn: Turn
    redacted: collections.Counter
    marks: tuple[Mark, ...]  # where the replacements stand in its text


@dataclasses.dataclass(frozen=True)
class Judged:
    """What becomes of an exchange."""

    tool: str
    conversation: str | None
    folder: str | None  # of the person's first message, or the one that holds the exchange back
    held: Held | None = None  # why it stays
    rule: str | None = None  # the rule that keeps it here, or, where the exchange goes, its answer
    answer_left_out: bool = False
    messages: tuple[Ready, ...] = ()  # the person's that leave
    answer: tuple[Ready, ...] = ()  # its lines that leave


class Tally:
    """What a read of session files found."""

    def __init__(self) -> None:
        self.not_turns: collections.Counter = collections.Counter()  # by `Skip`
        self.left: collections.Counter = collections.Counter()  # exchanges that stay, by tool, folder, `Held` and rule
        self.answers: collections.Counter = collections.Counter()  # answers left out of an exchange that goes, by tool, folder and rule
        self.open: collections.Counter = collections.Counter()  # those of `left` that no place has passed yet, by `Held`
        self.applied: collections.Counter = collections.Counter()  # by the name of the rule, block or cut
        self.exchanges: collections.Counter = collections.Counter()  # by tool and folder
        self.turns: collections.Counter = collections.Counter()  # by tool and folder
        self.redacted: collections.Counter = collections.Counter()  # by kind
        self.conversations: set[str] = set()
        self.characters = self.copies = 0

    def count(self, judged: Judged) -> None:
        """Counts an exchange, once."""
        if judged.held:
            self.left[(judged.tool, judged.folder, judged.held, judged.rule)] += 1
        elif judged.messages or judged.answer:
            self.exchanges[(judged.tool, judged.folder)] += 1
            self.turns[(judged.tool, judged.folder)] += len(judged.messages + judged.answer)
        if judged.answer_left_out:
            self.answers[(judged.tool, judged.folder, judged.rule)] += 1

    def take(self, ready: Ready, answers: Answers) -> tuple[Turn, list[Mark]]:
        """Counts a turn that leaves, and gives it as it is sent: with a pointer for each answer
        the server holds, and with where its replacements stand."""
        marks = list(ready.marks)
        shown, copies = answers.without_copies(ready.turn, marks)
        self.copies += copies
        self.redacted.update(ready.redacted)
        self.conversations.add(ready.turn.conversation)
        self.characters += len(shown.text)
        return shown, marks

    def left_out(self) -> dict:
        """What stays, as data."""
        return {"left_out": [{"tool": tool, "folder": folder, "reason": held.name.lower(), "rule": rule, "count": count}
                             for (tool, folder, held, rule), count in self.left.items()],
                "answers_left_out": [{"tool": tool, "folder": folder, "rule": rule, "count": count}
                                     for (tool, folder, rule), count in self.answers.items()]}

    def value(self) -> dict:
        """What was found, as data; `found_lines` writes it out."""
        return {
            "conversations": len(self.conversations), "characters": self.characters,
            "exchanges": [{"tool": tool, "folder": folder, "count": count, "turns": self.turns[(tool, folder)]}
                          for (tool, folder), count in self.exchanges.items()], **self.left_out(),
            "replaced": dict(self.redacted), "copies": self.copies, "applied": dict(self.applied),
            "not_turns": {skip.name.lower(): count for skip, count in self.not_turns.items()}}


WHY = {"earlier": "written before the day asked for, or before their tool was started. `send --since DAY` takes them with an earlier day",
       "begun_earlier": "the person began them before the day asked for, or before their tool was started, and wrote in them since."
                        " `send --since DAY` takes them with an earlier day",
       "paused": "written during a pause in the settings, or without a time that puts it outside one",
       "program": "their file says that another program wrote them in the person's place, or started their turn",
       "not_person": "the person did not write in them",
       "still_at_work": "the agent is still at work on them, for all their file says. They go once it says that the work ended",
       "rule": "a `no` rule by speaker or text leaves a message in them out",
       "undated": "nothing shows that they were written since then. `send --since DAY --include-undated` takes them",
       "folder": "a `no` rule leaves out a folder they were in",
       "held": 'their file does not say their folder. `"unknown_folders": "send"` in the settings sends such exchanges',
       "refused": "the server does not take a turn in them as it is",
       "conflict": "the server holds a turn in them with other content, and keeps that",
       "erased": "they were deleted on the server and are not stored again"}


def counted(count: int, what: str) -> str:
    return f"{count} {what}{'' if count == 1 else 's'}"


def by_rule(rows: list[dict]) -> str:
    """How many each rule holds, where one does."""
    rules: collections.Counter = collections.Counter()
    for row in rows:
        if row["rule"] is not None:
            rules[row["rule"]] += row["count"]
    return "".join(f"\n  by the rule {rule}: {count}" for rule, count in rules.most_common())


def left_lines(found: dict) -> list[str]:
    """`Tally.left_out` as a person reads it."""
    rows = {reason: [row for row in found["left_out"] if row["reason"] == reason] for reason in WHY}
    lines = [f"{counted(sum(row['count'] for row in held), 'exchange')} stayed: {WHY[reason]}.{by_rule(held)}" for reason, held in rows.items() if held]
    answers = found["answers_left_out"]
    if answers:
        lines.append(f"{counted(sum(row['count'] for row in answers), 'answer')} stayed, and the question went: a `no` rule by speaker or text"
                     f" leaves the answer out.{by_rule(answers)}")
    return lines


def found_lines(found: dict) -> list[str]:
    """`Tally.value` as a person reads it."""
    going = found["exchanges"]
    tools = {tool: [row for row in going if row["tool"] == tool] for tool in sorted({row["tool"] for row in going})}
    told = lambda rows: f"{counted(sum(row['count'] for row in rows), 'exchange')}, {counted(sum(row['turns'] for row in rows), 'turn')}"
    return [f"conversations {found['conversations']}  projects {len({row['folder'] for row in going})}  characters {found['characters']}  {told(going)}",
            *(f"  {tool:12} {told(rows)}" for tool, rows in tools.items()),
            f"redacted: {found['replaced'] or 'nothing'}",
            f"answers stored once and pointed to: {found['copies']}",
            f"rules and blocks applied: {found['applied'] or 'none'}",
            f"lines that are no turn: {dict(collections.Counter(found['not_turns']).most_common())}", *left_lines(found)]


def judge(exchange: Exchange, reading: Reading, settings: Settings, take_undated: bool, moment: Callable[[int, str | None], Moment],
          applied: collections.Counter) -> tuple[Held | Goes, list[tuple[Said, Turn]], Rule | None, str | None]:
    """What becomes of `exchange`, by `exchange_stays`: with the turns that leave where it does, as
    the settings store them, the `no` rule that keeps it or its answer here, and its folder."""
    def verdict(said: Said, seated: Turn | LeftOut | None, when: Moment) -> Held | None:
        excluded = Excluded.BY_NO_RULE if not isinstance(seated, LeftOut) else Excluded.BY_FOLDER if seated.rule.project else Excluded.BY_TEXT
        return stays(reading.tool, when, excluded, said.turn.project is not None, settings.unknown, take_undated)

    def whole(seated: Turn | LeftOut | None) -> Turn | LeftOut | None:
        # Of an answer a rule by text leaves out that alone, one by folder the exchange: so the folder decides.
        return seated._replace(rule=seated.by_folder) if isinstance(seated, LeftOut) and seated.by_folder else seated

    written = [moment(said.start, said.turn.at) for said in exchange.messages]
    if (written and all(when is Moment.EARLIER for when in written)) or (not written and moment(exchange.opened, exchange.at) is Moment.EARLIER):
        return Held.EARLIER, [], None, exchange.messages[0].turn.project if written else exchange.folder  # known before any text is looked at
    found: collections.Counter = collections.Counter()
    seated = [(said, seat(said.turn, settings, found)) for said in exchange.messages]
    persons = [turn is not None and turn.speaker == "user" for _, turn in seated]
    messages = [(said, turn, verdict(said, turn, when if person else Moment.SINCE))
                for (said, turn), when, person in zip(seated, written, persons)]
    writer = Writer.PERSON if any(persons) else Writer.PROGRAM if exchange.program else Writer.OTHER
    answer = [(said, turn, verdict(said, turn, moment(said.start, said.turn.at)))
              for said, turn in ((said, whole(seat(said.turn, settings, found))) for said in exchange.answer) if turn is not None]
    becomes = exchange_stays(writer, exchange.ending, held_together(held for _, _, held in messages),
                             answer_together(held for _, _, held in answer) if answer else Held.RULE)
    if becomes is not Held.EARLIER:
        applied.update(found)
    elif any(person and when is not Moment.EARLIER for when, person in zip(written, persons)):
        becomes = Held.BEGUN_EARLIER
    rule, folder = None, next((said.turn.project for said, person in zip(exchange.messages, persons) if person), exchange.folder)
    if becomes in (Held.RULE, Held.FOLDER):
        said, rule = next((said, turn.rule) for said, turn, held in messages + answer if held is becomes)
        folder = rule.folder(said.turn) if becomes is Held.FOLDER else folder
    elif becomes is Held.HELD:
        folder = None
    elif isinstance(becomes, Goes):
        rule = next((turn.rule for _, turn, held in answer if held is Held.RULE), None)
    going = [] if isinstance(becomes, Held) else [(said, turn) for (said, turn, _), person in zip(messages, persons) if person]
    return becomes, going + ([(said, turn) for said, turn, _ in answer] if becomes is Goes.WHOLE else []), rule, folder


def leaving(read: tuple[Reading, ...], settings: Settings, tally: Tally, places: Places | None = None,
            streams: bool = False, take_undated: bool = False) -> Iterator[tuple[str, Place | None, Judged | None]]:
    """Every exchange the sources hold past their places, as its file, the place after it and what
    becomes of it. There is no place after one the agent is still at work on, so the run after the
    file grew finds it again. The place at the end of what was read comes last, with None. `tally`
    counts the lines and the exchanges. A file two sources name is read once, for the earlier start."""
    files: dict[str, tuple[Reader, Reading]] = {}
    for reading in read:
        if stays(reading.tool) is None:
            for reader in session_files(0.0 if streams else reading.start or 0.0, (reading.source,)):
                known = files.get(reader.path)
                if known is None or (reading.start or 0.0) < (known[1].start or 0.0):
                    files[reader.path] = (reader, reading)
    if places and streams:
        for path in places.settle({path: reading.start for path, (_, reading) in files.items()}):
            del files[path]
    order = files.keys() if streams else ordered_files(files.keys())
    for path in order:
        reader, reading = files[path]
        begun = places.in_file(path, reading.start) if places else Place.new()
        if begun is None:
            continue
        seen_file = look_at(path)
        file_high_ms = (seen_file[1] // 1_000_000 + 1) if seen_file is not None else None
        place, dealt = begun, line_end(path, begun.read)

        def moment(at: int, written: str | None) -> Moment:
            # In the stream, what stands past the end the file had was written after its tool started.
            there = streams and at < begun.end and begun.seen > 0
            placed = streams and not there
            low_ms = int(begun.seen * 1000) if (placed and begun.seen > 0) else None
            return moment_of(written, reading.start, placed=placed,
                             seen=begun.seen if there else None, pauses=settings.pauses,
                             low_ms=low_ms, high_ms=file_high_ms)

        still_open = False
        for exchange in reader.exchanges(dealt, tally.not_turns):
            if streams and not place.fits(path):  # it is being written anew: what was just read may be old
                break
            at_work = exchange.ending is Ending.AT_WORK
            if at_work:
                still_open = True
            elif send_once(posted=exchange.after <= dealt, same_record=True) is SendAction.PASS:
                continue
            if not exchange.own:
                continue
            becomes, turns, rule, folder = judge(exchange, reading, settings, take_undated, moment, tally.applied)
            ready: dict[str, list[Ready]] = {"user": [], "agent": []}  # by whose place each stands in
            for said, turn in turns:
                marks: list[Mark] = []
                text, found = redact(turn.text, settings.redact, marks)
                ready[said.turn.speaker].append(Ready(dataclasses.replace(turn, text=text), found, tuple(marks)))
            held = becomes if isinstance(becomes, Held) else None
            judged = Judged(reader.name, next((said.turn.conversation for said in exchange.messages), None), folder, held, rule.name if rule else None,
                            rule is not None and held is None, tuple(ready["user"]), tuple(ready["agent"]))
            tally.count(judged)
            if at_work and held is not Held.EARLIER:
                tally.open[held] += 1
            if not at_work:
                place = place.past(exchange.after, exchange.tail)
            yield path, None if at_work else place, judged
        else:
            if places and reader.after > place.read and place.fits(path):
                if not still_open:
                    place = place.past(reader.after, reader.tail)
                yield path, place._replace(open=reader.after if still_open else 0), None


@dataclasses.dataclass(eq=False)
class _Sent:
    """An exchange on its way to the server."""

    held: Held | None = None  # why it stays, where nothing of it is sent
    unanswered: int = 0  # writes of its messages the server has not answered yet
    answer: list[tuple[_Line, Write]] = dataclasses.field(default_factory=list)  # goes once the server holds the messages
    declined: Outcome | None = None  # what the server said of a turn it does not hold as it was sent; the rest then stays


@dataclasses.dataclass(eq=False)
class _Line:
    """A turn whose writes are not all answered yet, or, without a turn, the end of its exchange."""

    exchange: _Sent
    turn: Turn | None = None
    waiting: int = 0
    declined: bool = False
    prepared_seq: int = 0  # `Answers.seq` when this turn was prepared, so resends carry its first text
    path: str = ""  # with `place`, how far the file is read once the exchange is done
    place: Place | None = None


def empty_counts() -> dict:
    return {"stored": 0, "written": 0, "replayed": 0, "erased": 0, "conflict": 0, "refused": 0}


def send_json_final(counts: dict, sent: dict, *, all_sent: bool, still_at_work: int, busy: bool = False) -> dict:
    """Final JSON line of `send --json`. Every final line, including a busy one, carries the same keys."""
    return {"done": True, "busy": busy, "all_sent": all_sent, "still_at_work": still_at_work, **counts, **sent}


class Outbox:
    """Sends a run's writes: as many in one call as the server's batch takes, by its count and
    its bytes, or one a call where it lists no batch. An answer goes in a later call than its
    question, once the server holds that; where the server does not take the question, the rest of
    the exchange stays. An exchange counts as dealt with once every write of it and of what stands
    before it is answered. So a run that stops within one sends all of it again the next time, and
    the server, which stores no turn twice, says anew whether it holds the question."""

    def __init__(self, server: Server, places: Places, answers: Answers, limit: int | None,
                 until: float | None, rate: float,
                 on_progress: Callable[[dict], None] | None = None) -> None:
        self.server, self.places, self.answers = server, places, answers
        self.limit, self.until, self.rate = limit, until, rate
        self.on_progress = on_progress
        self.lines: collections.deque[_Line] = collections.deque()
        self.writes: list[tuple[_Line, Write]] = []
        self.free: collections.deque[_Sent] = collections.deque()  # their questions are held, so their answers may go
        self.size = self.sent = self.new = self.calls = self.saved = 0  # `new` of those sent the server did not hold before
        self.outcomes: collections.Counter = collections.Counter()
        self.reasons: collections.Counter = collections.Counter()

    def counts(self) -> dict:
        """Per-outcome turn counts, naming stored and erased apart."""
        written, replayed = self.outcomes[Outcome.WRITTEN], self.outcomes[Outcome.REPLAYED]
        return {
            "stored": written + replayed,
            "written": written,
            "replayed": replayed,
            "erased": self.outcomes[Outcome.ERASED],
            "conflict": self.outcomes[Outcome.CONFLICT],
            "refused": self.outcomes[Outcome.REFUSED],
        }

    def _room(self) -> tuple[int, int | None]:
        """How many writes one call takes, and how many of their bytes, the space's taken out."""
        batch = self.server.bounds.batch
        if batch is None:
            return 1, None
        return batch.items, batch.bytes - len((self.server.space or "").encode())

    def _spent(self, more: int = 0) -> bool:
        return (self.limit is not None and self.new + len(self.writes) + more >= self.limit) or (
            self.until is not None and time.monotonic() >= self.until)

    def admit(self, turns: tuple[Ready, ...]) -> None:
        """Makes room for an exchange with these turns. The limit counts the answers still to go,
        so that it does not leave many questions behind without theirs."""
        if self._spent(sum(len(exchange.answer) for exchange in {line.exchange for line in self.lines})):
            self.flush()
            if self._spent():  # the server may have held what went
                raise LimitReached
        undated = {ready.turn.conversation for ready in turns if ready.turn.at is None}
        if any(line.turn and line.turn.conversation in undated for line in self.lines):  # the server keeps these in the order they come
            self.flush()

    def add(self, path: str, place: Place | None, held: Held | None = None,
            messages: Iterable[tuple[Ready, list[Write], int]] = (),
            answer: Iterable[tuple[Ready, list[Write], int]] = ()) -> None:
        """An exchange that ends at `place`: why it stays, or what goes of it, each turn with its writes."""
        exchange = _Sent(held)

        def lines(turns: Iterable[tuple[Ready, list[Write], int]]) -> list[tuple[_Line, Write]]:
            made = [(_Line(exchange, ready.turn, len(writes), prepared_seq=at_seq), writes)
                    for ready, writes, at_seq in turns]
            self.lines.extend(line for line, _ in made)
            return [(line, write) for line, writes in made for write in writes]

        asked, exchange.answer = lines(messages), lines(answer)
        self.lines.append(_Line(exchange, path=path, place=place))
        exchange.unanswered = len(asked)
        if not asked:
            self.free.append(exchange)
        self._put(asked)
        self._free()
        self._settle()

    def _put(self, writes: list[tuple[_Line, Write]]) -> None:
        for line, write in writes:
            items, most = self._room()
            size = write.size()
            if self.writes and most is not None and self.size + size > most:
                self._post()
            if self._spent():
                self._post()
                if self._spent():
                    raise LimitReached
            if line.exchange.declined:
                return
            self.writes.append((line, write))
            self.size += size
            if len(self.writes) >= items or (most is not None and self.size >= most):
                self._post()

    def _free(self) -> None:
        """Puts in line the answers whose questions the server holds."""
        while self.free:
            exchange = self.free.popleft()
            answer, exchange.answer = exchange.answer, []
            self._put(answer)

    def before(self, turn: Turn) -> None:
        """Sends what waits where `turn` holds the start of an answer that waits, so that the
        answer is held, and `turn` points to it, as when each write is a call of its own."""
        heads = (self.answers.head_of(line.turn) for line in self.lines if line.turn is not None)
        if any(head is not None and head in turn.text for head in heads):
            self.flush()

    def flush(self) -> None:
        """Sends what waits, and then the answers that waited for that."""
        self._free()
        while self.writes:
            self._post()
            self._free()
        self._settle()

    def _post(self) -> None:
        """One call with the writes in line."""
        posted = False
        if self.writes:
            answered = self.server.write([write for _, write in self.writes])
            self.calls += 1
            self.sent += len(self.writes)
            for (line, _), (outcome, reason) in zip(self.writes, answered):
                line.waiting -= 1
                self.new += outcome not in (Outcome.REPLAYED, Outcome.ERASED, Outcome.CONFLICT)
                exchange = line.exchange
                if outcome in (Outcome.ERASED, Outcome.CONFLICT, Outcome.REFUSED):
                    exchange.declined, line.declined = outcome, True
                    if outcome is Outcome.ERASED and line.turn is not None:
                        self.answers.forget(line.turn)
                if exchange.unanswered:
                    exchange.unanswered -= 1
                    if not exchange.unanswered:
                        self.free.append(exchange)
                self.outcomes[outcome] += 1
                if reason:
                    self.reasons[reason] += 1
            self.writes, self.size = [], 0
            time.sleep(1.0 / self.rate)
            posted = True
        self._settle()
        if posted and self.on_progress is not None:
            self.on_progress({"done": False, "calls": self.calls, **self.counts()})
        if self.sent - self.saved >= Places.every:
            self.save()

    def _settle(self) -> None:
        """Passes what is answered, in order, and at once all of an exchange the server declined."""
        while self.lines and (self.lines[0].exchange.declined or not self.lines[0].waiting):
            line = self.lines.popleft()
            stayed = None if line.turn else line.exchange.declined or line.exchange.held
            if line.turn and not line.waiting and not line.declined:
                self.answers.record_sent(line.turn, line.prepared_seq)
                self.answers.remember(line.turn)
            if line.place is not None:
                self.places.pass_to(line.path, line.place, None if stayed in (None, Held.EARLIER) else stayed.name.lower())

    def save(self) -> None:
        if self.sent == self.saved and not self.places.changed:
            return
        self.answers.save()
        self.places.save()  # last, so that a line counts as passed only with all that is told of it kept
        self.saved = self.sent


def tell(value: dict, as_json: bool, lines: Callable[[dict], list[str]]) -> int:
    """Prints what a command found: as one JSON object, or written out for a person."""
    print(json.dumps(value) if as_json else "\n".join(lines(value)))
    return 0


def named_files(files: list[str], since: float | None) -> tuple[Reading, ...]:
    """The turn files a command names, read in place of the chosen tools' files."""
    return tuple(Reading(Source(TurnFile.name, path), Tool.READY, since) for path in files)


def scan(since: float | None, files: list[str] | None = None, tools: tuple[str, ...] = (), take_undated: bool = False,
         as_json: bool = False) -> int:
    """Counts what the session files hold, all of it or since `since`, and sends nothing."""
    settings, stream, answers, tally = settings_here(), Stream.here(), Answers(None), Tally()
    read = named_files(files, since) if files else readings(settings, stream, since, tools, chosen_only=False)
    for _, _, judged in leaving(read, settings, tally, take_undated=take_undated):
        for ready in judged.messages + judged.answer if judged else ():
            tally.take(ready, answers)
            answers.remember(ready.turn)
    return tell({"since": stamp(since), "tools": tools_found(settings, stream, read), **tally.value()}, as_json, scan_lines)


def scan_lines(value: dict) -> list[str]:
    return found_lines(value) + ["tools:"] + [
        f"  {tool['tool']:12} {'chosen' if tool['chosen'] else 'not chosen'}, {'read' if tool['read'] else 'not read'}, "
        f"{tool['files']} files in {', '.join(tool['places'])}" for tool in value["tools"]]


def preview(since: float | None, limit: int = 20, tools: tuple[str, ...] = (), take_undated: bool = False,
            as_json: bool = False) -> int:
    """Shows the exchanges `send` would send next, or with `since` those `send --since` would, as it
    would send them if the server took each. It reads as a send does and writes nothing."""
    settings, stream = settings_here(), Stream.here()
    sign_in = saved_credentials()
    answers, tally = Answers(state_dir() / "answers.json", destination(sign_in, None)), Tally()
    read = readings(settings, stream, since, tools, chosen_only=False)
    asked = [{"tool": name, "chosen": any(source.reader == name for source in stream.chosen(settings))}
             for name in dict.fromkeys(reading.source.reader for reading in read if reading.tool is Tool.READY)]
    if since is None:
        places, now = Places(), time.time()
        ahead = stream.ahead(now)
        if ahead:
            raise Refused(ahead)
        read = of_stream(stream.taken_up(settings, places, now) if stream.on else stream, read)
    else:
        places = places_of_send(since, None, settings, stream, take_undated, sign_in, None)
    shown, more = [], 0
    for _, _, judged in leaving(read, settings, tally, places, since is None, take_undated):
        turns = []
        for ready in judged.messages + judged.answer if judged else ():
            turn, marks = tally.take(ready, answers)
            answers.remember(ready.turn)
            turns.append({"speaker": turn.speaker, "at": turn.at, "folder": turn.project, "text": turn.text,
                          "replaced": [dataclasses.asdict(mark) for mark in marks]})
        if turns and len(shown) < limit:
            shown.append({"tool": judged.tool, "conversation": judged.conversation, "folder": judged.folder, "turns": turns})
        elif turns:
            more += 1
    return tell({"since": stamp(since), "stream": {"on": stream.on, "since": stamp(stream.since)}, "tools": asked, "exchanges": shown,
                 "more": more, **tally.left_out(), "notes": places.notes}, as_json, preview_lines)


def preview_lines(value: dict) -> list[str]:
    if value["since"] is None and not value["stream"]["on"]:
        return ["The stream is off, so nothing is sent. `preview --since DAY` shows what `send --since DAY` would send."]
    lines = value["notes"] + [f"{tool['tool']} is not chosen: a send leaves it out until `sources` in the settings names it."
             for tool in value["tools"] if not tool["chosen"]]
    for exchange in value["exchanges"]:
        lines.append(f"=== {exchange['tool']}, {exchange['folder'] or 'unknown folder'}, {exchange['conversation']}")
        for turn in exchange["turns"]:
            lines += [f"--- {turn['speaker']}, {turn['at'] or 'no time'}, {turn['folder'] or 'unknown folder'}", turn["text"]]
            lines += [f"    replaced: {mark['kind']} at {mark['start']} to {mark['end']}" for mark in turn["replaced"]]
    return lines + [f"{counted(len(value['exchanges']), 'exchange')} shown, {value['more']} more would go.", *left_lines(value)]


def run(since: float | None, server: Server, limit: int | None, rate: float, files: list[str] | None = None,
        seconds: float | None = None, tools: tuple[str, ...] = (), take_undated: bool = False,
        record: dict | None = None, as_json: bool = False, written_settings: Settings | None = None) -> int:
    """Sends what the session files hold: with `since`, what was written since that day; with
    `files`, what those hold; with neither it is the stream, which goes on from each file's
    place. `record` gets what it did. `written_settings` is `settings.json` where the caller has
    read it already. The run holds for that one reading: it ends once the file says otherwise, or
    is gone."""
    written_settings = written_here() if written_settings is None else written_settings
    settings = written_settings or Settings()
    streams = since is None and not files
    stream = Stream.here()
    if streams:
        places, now = Places(), time.time()
        ahead = stream.ahead(now)
        if ahead:
            raise Refused(ahead)
        stream = take_up(settings, places, now)
    else:
        places = places_of_send(since, files, settings, stream, take_undated, server.credentials, server.space)
    read = named_files(files, since) if files else readings(settings, stream, since, tools)
    if streams:
        read = of_stream(stream, read)
    answers, tally = Answers(state_dir() / "answers.json", destination(server.credentials, server.space)), Tally()
    progress = (lambda event: print(json.dumps(event), flush=True)) if as_json else None
    outbox = Outbox(server, places, answers, limit, time.monotonic() + seconds if seconds is not None else None,
                    rate, on_progress=progress)
    stopped = failure = None

    def check_settings() -> None:
        if written_here() != written_settings:
            raise SettingsChanged

    def written(ready: Ready) -> tuple[Ready, list[Write], int]:
        outbox.before(ready.turn)
        at_seq = answers.seq
        return ready, parts(tally.take(ready, answers)[0], server.bounds), at_seq

    previous_check = getattr(server, "before_write", None)
    server.before_write = check_settings
    try:
        for path, place, judged in leaving(read, settings, tally, places, streams, take_undated):
            if judged is None or not (judged.messages or judged.answer):
                outbox.add(path, place, judged.held if judged else None)
                continue
            outbox.admit(judged.messages + judged.answer)
            outbox.add(path, place, None, *(
                [written(ready) for ready in turns] for turns in (judged.messages, judged.answer)))
        outbox.flush()
    except LimitReached:
        stopped = f"its limit after {counted(outbox.new, 'write')}; run again to go on"
    except SettingsChanged:
        stopped = "a change in settings.json; run again to go on with the new settings"
    except Full as why:
        failure = str(why)
    except TryLater as why:
        failure = f"a turn the server did not take ({why}); it is sent again by the next run"
    finally:
        server.before_write = previous_check
        outbox.save()
    finished = not streams and not stopped and not failure
    sent = {**tally.value(), "sent": {outcome.value: count for outcome, count in outbox.outcomes.items()},
            "calls": outbox.calls, "refusals": dict(outbox.reasons), "waiting": sum(1 for line in outbox.lines if line.waiting),
            "notes": places.notes + server.notes, "stopped": stopped, "failure": failure}
    if record is not None:
        record.update(sent)
    if as_json:
        print(json.dumps(send_json_final(outbox.counts(), sent,
                                         all_sent=finished,
                                         still_at_work=tally.open[Held.STILL_AT_WORK])), flush=True)
    else:
        lines = sent_lines(sent)
        if finished:
            lines += all_sent(places, read, tools, tally.open)
        print("\n".join(lines))
    return 75 if failure else 0


def all_sent(places: Places, read: tuple[Reading, ...], tools: tuple[str, ...], still_open: collections.Counter) -> list[str]:
    """The word that a send of its own is done, with the exchanges of its files that did not go,
    whichever of its runs passed them, and with those of `still_open`, which no run has passed."""
    stayed = collections.Counter({held.name.lower(): count for held, count in still_open.items()})
    for path in {path for reading in read if reading.tool is Tool.READY for path in files_of(reading.source)}:
        stayed.update(places.stayed.get(path, {}))
    what = f"{' and '.join(dict.fromkeys(tools))} wrote" if tools else "written"
    what = "Everything in the turn files" if places.made_for["since"] is None else f"Everything {what} since that day"
    if not stayed:
        return [f"{what} is sent."]
    why = ", ".join(f"{count} {reason}" for reason, count in sorted(stayed.items()))
    return [f"{what} is sent, but for {counted(sum(stayed.values()), 'exchange')} that stayed here ({why}).",
            *(f"  {reason}: {WHY[reason]}." for reason in sorted(stayed))]


def sent_lines(sent: dict) -> list[str]:
    """What `run` did, as a person reads it."""
    lines = sent["notes"] + found_lines(sent) + [f"sent: {sent['sent']} in {sent['calls']} calls {sent['refusals'] or ''}".rstrip()]
    if sent["stopped"] or sent["failure"]:
        lines.append(f"stopped at {sent['stopped'] or sent['failure']}")
    return lines


def sends_unasked() -> bool:
    """Whether an app's hook sends what is said: the stream is on and this machine is signed in."""
    return Stream.here().on and bool(saved_credentials().get("access_token"))


def send(since: float | None, limit: int | None, rate: float, files: list[str] | None, space: str | None,
         background: bool, seconds: float | None = None, tools: tuple[str, ...] = (), take_undated: bool = False,
         as_json: bool = False, credentials: dict | None = None, written_settings: Settings | None = None) -> int:
    """Sends: what was written since a day, the turn files named, or, with neither, what the
    stream has not sent yet. In the background, as an app's hook starts it, it leaves its caller
    at once, says nothing and keeps what it did in `last-send.json`."""
    streams = since is None and not files
    on = Stream.here().on
    if background:
        if not streams or not sends_unasked():
            return 0
        if os.fork():
            return 0
        os.setsid()
        with open(os.devnull, "r+b") as nowhere:
            for stream in (0, 1, 2):
                os.dup2(nowhere.fileno(), stream)
    elif streams and not on:
        raise Refused("the stream is off: `on` sends what is said from now on, `send --since DAY` what is there")
    sender = only_sender()
    if sender is None:
        if as_json:
            empty_sent = {**Tally().value(), "sent": {}, "calls": 0, "refusals": {}, "waiting": 0,
                          "notes": [], "stopped": None, "failure": None}
            print(json.dumps(send_json_final(empty_counts(), empty_sent, all_sent=False, still_at_work=0, busy=True)), flush=True)
        else:
            print("Another send is running.")
        return 0
    try:
        with recorded() if background else contextlib.nullcontext() as record:
            server = Server(credentials=credentials)
            server.space = space
            return run(since, server, limit, rate, files, seconds, tools, take_undated, record, as_json=as_json,
                       written_settings=written_settings)
    finally:
        os.close(sender)


@contextlib.contextmanager
def recorded() -> Iterator[dict]:
    """The record of a background send, which nobody watches. It is kept from the start, so a
    send that was killed shows as one without an end, and any other says why it broke off."""
    record = {"at": stamp(time.time()), "ended": None, "sent": {}, "waiting": None, "failure": None}
    path = state_dir() / "last-send.json"
    save(path, record)
    (state_dir() / "last-send.log").unlink(missing_ok=True)  # an earlier version's record of the send before
    try:
        yield record
    except Refused as why:
        record["failure"] = str(why)
        raise
    except BaseException as error:
        record["failure"] = error_words(error)
        raise
    finally:
        record["ended"] = stamp(time.time())
        save(path, record)


def error_words(error: BaseException) -> str:
    """An error nobody expected, as a record keeps it: its kind, where it was raised and its words."""
    at = error.__traceback__
    while at.tb_next:
        at = at.tb_next
    where = f"line {at.tb_lineno} of {os.path.basename(at.tb_frame.f_code.co_filename)}"
    return f"an error in the processor ({type(error).__name__} at {where}): {error}"


def folder_goes(settings: Settings, began: str | None, folder: str | None) -> bool:
    """Whether what a person says in `folder` to a session that started in `began`, and the answer,
    go by what the settings say of folders and speakers. A rule by text says nothing before there
    is a text."""
    without_text = Settings(rules=tuple(rule for rule in settings.rules if rule.text is None))
    said = Turn(key="", conversation="", speaker="user", text="?", at=None, project=folder, folders=tuple(filter(None, (began, folder))))
    message, answer = (seat(dataclasses.replace(said, speaker=speaker), without_text) for speaker in ("user", "agent"))
    if isinstance(message, LeftOut) or message.speaker != "user" or (isinstance(answer, LeftOut) and answer.by_folder):
        return False
    return stays(Tool.READY, folder_known=folder is not None, unknown=settings.unknown) is None


def conversation_line(hook: object) -> str | None:
    """What the agent is told at a start of the session `hook` describes, or None where the stream
    would not send its turns."""
    stream, now = Stream.here(), time.time()
    if not sends_unasked() or stream.ahead(now):
        return None
    settings = settings_here()
    if not isinstance(hook, dict) or _str(hook.get("session_id")) is None:
        raise Refused("the hook's input names no session")
    path = _str(hook.get("transcript_path"))  # none in a session the app keeps no file of
    if path is None or stays(Tool.READY, moment_of(stamp(now), None, placed=True, pauses=settings.pauses)):
        return None
    for source in stream.chosen(settings):
        files = os.path.expanduser(source.files)
        if os.path.isabs(files) and PurePath(path).match(files):
            break
    else:
        return None
    reader = Reader.known[source.reader](path)
    conversation = reader.at_start(hook["session_id"])
    if conversation is None or reader.program or not folder_goes(settings, reader.began, _str(hook.get("cwd"))):
        return None
    if not CONVERSATION.fullmatch(conversation):  # it goes into the agent's context
        raise Refused("the session's id is not one")
    return f"Proxiima conversation_id: {conversation}. This is the id this conversation is stored under, where it is stored."


def session_start() -> int:
    """`session`, as an app's hook runs it: it prints the agent's line or nothing, and never fails
    the start. Why it could not is kept in `session-start.json`."""
    trace = state_dir() / "session-start.json"
    try:
        line = conversation_line(json.load(sys.stdin))
        trace.unlink(missing_ok=True)
        if line:
            print(line)
    except Exception as error:
        with contextlib.suppress(OSError):
            save(trace, {"at": stamp(time.time()), "failure": str(error) if isinstance(error, Refused) else error_words(error)})
    return 0


def last_send() -> dict | None:
    """The record of the last background send; None before the first. An earlier version kept
    what it printed in `last-send.log`, which is given as `text`."""
    kept = load(state_dir() / "last-send.json")
    if "turns" in kept:  # of a version that counted turns: what it sent holds, its counts are of another shape
        kept = {name: kept.get(name) for name in ("at", "ended", "sent", "waiting", "failure")}
    log = state_dir() / "last-send.log"
    if kept or not log.exists():
        return kept or None
    at, _, text = log.read_text(errors="replace").partition("\n")
    return {"at": at, "ended": stamp(os.path.getmtime(log)), "sent": {}, "waiting": None, "failure": None, "text": text.strip()}


def last_send_lines(record: dict) -> list[str]:
    if "text" in record:
        return [record["at"], record["text"]]
    if "exchanges" in record:
        return [record["at"], *sent_lines(record)]
    if record["ended"] is None:
        return [record["at"], "It is still running, or was stopped before it could say why."]
    return [record["at"], *([f"sent: {record['sent']}"] if record["sent"] else []), *([f"stopped at {record['failure']}"] if record["failure"] else [])]


def turn_on(credentials: dict | None = None, written_settings: Settings | None = None) -> int:
    """Turns the stream on from now, or, where it is on, makes a change of the chosen tools count
    from now. Each session file of a tool it starts is marked as read to its end, so what was
    said before, or while the tool or the stream was off, stays unsent."""
    signed_in = bool((credentials if credentials is not None else saved_credentials()).get("access_token"))
    settings = settings_here() if written_settings is None else written_settings
    signed_out = Refused("not signed in: run `connect ADDRESS` first")
    if not signed_in and not Stream.here().on:
        raise signed_out
    sender = only_sender()
    if sender is None:
        raise Refused("a send is running: try again in a moment")
    now, places = time.time(), Places()
    try:
        before = Stream.here()
        stream = take_up(settings, places, now, begin=True)
    finally:
        os.close(sender)
    if before.on:
        print(f"Already on since {stamp(before.since)}.", *places.notes, sep="\n")
        for source in (source for source, _ in before.started or () if stream.start_of(source) is None):
            print(f"What {source.reader} writes to {source.files} is no longer sent.")
    else:
        print("On. What is said from now on is sent when a turn ends. What was said before stays unsent;"
              " `send --since DAY` sends it.")
    if not stream.started:
        print("No tool is chosen: `sources` in the settings is an empty list, so nothing is read or sent.")
    if not signed_in:  # what was chosen counts from now all the same
        raise signed_out
    if stream.ahead(now):
        raise Refused(stream.ahead(now))
    return 0


def turn_off() -> int:
    with changing_the_stream():
        Stream.begin(None).save()
    print("Off. Nothing is sent until it is turned on again. What was sent stays on the server.")
    return 0


def disconnect() -> int:
    for name in ("credentials.json", "pending.json"):
        (state_dir() / name).unlink(missing_ok=True)
    print("Signed out here. The server keeps the sign-in it gave until it is removed there.")
    return 0


@dataclasses.dataclass(frozen=True)
class Keep:
    """How long turns are kept: a number of days, or for good when there is none."""
    days: int | None


def keep_of(text: str) -> Keep:
    if text == "forever":
        return Keep(None)
    if text.isascii() and text.isdigit() and int(text) > 0:
        return Keep(int(text))
    raise argparse.ArgumentTypeError(f"{text!r} is neither a number of days nor `forever`")


def keep(asked: Keep | None, space: str | None, credentials: dict | None = None) -> int:
    """Says how long the server keeps turns, or asks it to keep them as long as `asked`."""
    if asked is None and space:
        raise Refused("`--space` goes with a number of days or `forever`; `keep` alone lists every space")
    server = Server(credentials=credentials)
    server.space = space
    try:
        if asked is None:
            rows = server.kept()
            for where, days in rows:
                print(f"The server's retention for turns in space {where} is {days} days.")
            if not rows:
                print("This sign-in reads no retention for turns. Where none is set, turns are kept for good.")
            return 0
        answer = server.keep(asked.days)
    except Declined as why:
        raise Refused(f"the server refused that ({why})") from None
    except TryLater as why:
        raise Refused(f"the server did not take that ({why})") from None
    if answer.get("ok") is not True:
        print(f"Not set yet: the server answered `{_words(answer.get('status')) or 'without saying it did'}`. A server"
              " that asks its person to allow this shows the question on its own pages; `keep` says what holds.")
        return 0
    if asked.days is None:
        print("The server's retention for turns is removed: they are kept for good.")
    else:
        print(f"The server's retention for turns is now {asked.days} days. It covers every conversation turn of that"
              " space, whoever sent it. The server's host erases older turns at its next run, those it already holds"
              " too; a host that runs no retention keeps them. Notes made from turns stay, without their sources.")
    return 0


def status(as_json: bool = False) -> int:
    """Says where this stands, without calling the server."""
    credentials, stream = saved_credentials(), Stream.here()
    signed_in = bool(credentials.get("access_token"))
    try:
        settings = settings_at(state_dir() / "settings.json")
        chosen, effect = stream.chosen(settings), settings_value(settings)
    except SettingsError as error:
        chosen, effect = tuple(source for source, _ in stream.started or ()), {"error": f"settings.json: {error}"}
    return tell({
        "server": credentials.get("mcp") if signed_in else None, "signed_in": signed_in,
        "stream": {"on": stream.on, "since": stamp(stream.since), "stopped": stream.ahead(time.time())},
        "tools": [{"tool": source.reader, "files": source.files, "since": stamp(stream.start_of(source) if stream.on else None)}
                  for source in chosen],
        "settings": effect, "last_send": last_send(), "session_start": load(state_dir() / "session-start.json") or None}, as_json, status_lines)


def status_lines(value: dict) -> list[str]:
    stream, settings, last = value["stream"], value["settings"], value["last_send"]
    counted = ", ".join(f"{len(settings.get(name) or ())} {name}" for name in ("rules", "cut", "redact", "blocks"))
    sources = "the usual sources" if settings.get("sources") is None else f"{len(settings['sources'])} sources"
    return [f"server: {value['server']} (signed in)" if value["signed_in"] else "server: not signed in",
            f"stream: on since {stream['since']}" if stream["on"] else "stream: off",
            *([f"  nothing is sent: {stream['stopped']}"] if stream["stopped"] else []),
            *(f"  {tool['tool']:12} {tool['files']} {'since ' + tool['since'] if tool['since'] else 'not started'}" for tool in value["tools"]),
            f"settings: {settings['error']}" if "error" in settings else f"settings: {counted}, {sources}; unknown folders: {settings['unknown_folders']}",
            "last background send: " + ("\n".join(last_send_lines(last)) if last else "none yet"),
            *([f"the last session start told its agent no conversation id ({value['session_start']['at']}): "
               f"{value['session_start']['failure']}"] if value["session_start"] else [])]


def day(text: str) -> float:
    try:
        return time.mktime(time.strptime(text, "%Y-%m-%d"))
    except ValueError:
        raise argparse.ArgumentTypeError(f"{text!r} is no day (YYYY-MM-DD)") from None


def count(text: str) -> int:
    if text.isascii() and text.isdigit():
        return int(text)
    raise argparse.ArgumentTypeError(f"{text!r} is no whole number")


class Parser(argparse.ArgumentParser):
    """Refuses a call it cannot read as any other refusal where the caller asked for JSON."""

    def error(self, message: str) -> NoReturn:
        if "--json" in sys.argv:
            raise Refused(message)
        super().error(message)


def arguments() -> argparse.Namespace:
    """The command line, or why it cannot be read."""
    parser = Parser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("scan", "preview", "send"):
        command = commands.add_parser(name)
        command.add_argument("--since", type=day, help="what was written since this day (YYYY-MM-DD)")
        command.add_argument("--tool", action="append", default=[], help="only this tool; may be given again")
        command.add_argument("--include-undated", action="store_true", help="with --since, also what an app's file gives no time for")
        if name != "preview":
            command.add_argument("--file", action="append", help="a turn file to read in place of the apps' session files")
        command.add_argument(
            "--json", action="store_true",
            help=("JSON lines: progress per call, then a final line with identical keys (done, busy, all_sent for finished exchanges, "
                  "still_at_work, stored/erased counts, summary; busy has all_sent=false)")
            if name == "send" else "one JSON object, as the first lines of this file describe")
        if name == "preview":
            command.add_argument("--limit", type=count, default=20, help="show this many exchanges (default 20)")
        if name == "send":
            command.add_argument("--limit", type=int, help="stop after this many writes the server did not hold yet")
            command.add_argument("--seconds", type=float, help="stop after about this many seconds")
            command.add_argument("--rate", type=float, default=5.0, help="calls a second (default 5)")
            command.add_argument("--space", help="the space to write into (default: the person's own)")
            command.add_argument("--background", action="store_true", help="as an app's hook starts it")
            command.add_argument("--server", help="the server's MCP address, paired with --token-fd")
            command.add_argument("--token-fd", type=count, help="file descriptor carrying the bearer token; writes no credentials file; needs a settings.json")
    command = commands.add_parser("connect")
    command.add_argument("address", nargs="?", help="the server's MCP address, as the agent app has it")
    command.add_argument("--wait", type=int, default=100, help="seconds to wait for the person (default 100)")
    command = commands.add_parser("keep")
    command.add_argument("asked", nargs="?", type=keep_of, metavar="DAYS|forever", help="omit to see what holds")
    command.add_argument("--space", help="the space to set it for (default: the person's own)")
    command.add_argument("--server", help="the server's MCP address, paired with --token-fd")
    command.add_argument("--token-fd", type=count, help="file descriptor carrying the bearer token; writes no credentials file; needs a settings.json")
    on_cmd = commands.add_parser("on")
    on_cmd.add_argument("--server", help="the server's MCP address, paired with --token-fd")
    on_cmd.add_argument("--token-fd", type=count, help="file descriptor carrying the bearer token; writes no credentials file; needs a settings.json")
    for name in ("disconnect", "off", "session"):
        commands.add_parser(name)
    commands.add_parser("status").add_argument("--json", action="store_true", help="one JSON object")
    args = parser.parse_args()
    if getattr(args, "server", None) is not None or getattr(args, "token_fd", None) is not None:
        if args.server is None or args.token_fd is None:
            raise Refused("`--server` and `--token-fd` must be given together")
        if args.token_fd in (1, 2):
            raise Refused("`--token-fd` cannot be 1 (stdout) or 2 (stderr)")
    if args.command in ("scan", "preview", "send"):
        args.tool = tuple(args.tool)
        if args.tool and getattr(args, "file", None):
            raise Refused("`--tool` names an app and `--file` a turn file: give one of the two")
        if args.since is None and args.tool and args.command == "send":
            raise Refused("`--tool` goes with `--since DAY`: the stream sends what every chosen tool wrote")
        if args.since is None and args.include_undated:
            raise Refused("`--include-undated` goes with `--since DAY`: without a day nothing is left out for its time")
        if args.command == "send" and args.background and args.token_fd is not None:
            raise Refused("`--token-fd` does not go with `--background`")
        if args.command == "send" and args.background and args.json:
            raise Refused("`--json` does not go with `--background`")
    return args


def main() -> int:
    try:
        args = arguments()
        credentials = (credentials_from_fd(args.server, args.token_fd)
                       if getattr(args, "token_fd", None) is not None else None)
        written_settings = None
        if credentials is not None:  # a program's run: what this check read is what the command uses
            written_settings = written_here()
            if written_settings is None:
                raise Refused("settings.json: there is none, and `--token-fd` needs one that says what the person chose")
        if args.command == "connect":
            if args.address:
                connect(args.address)
                return 0
            return finish(args.wait)
        if args.command == "scan":
            return scan(args.since, args.file, args.tool, args.include_undated, args.json)
        if args.command == "preview":
            return preview(args.since, args.limit, args.tool, args.include_undated, args.json)
        if args.command == "status":
            return status(args.json)
        if args.command == "keep":
            return keep(args.asked, args.space, credentials=credentials)
        if args.command == "session":
            return session_start()
        if args.command == "send":
            return send(args.since, args.limit, args.rate, args.file, args.space, args.background, args.seconds,
                        args.tool, args.include_undated, as_json=args.json, credentials=credentials,
                        written_settings=written_settings)
        if args.command == "on":
            return turn_on(credentials=credentials, written_settings=written_settings)
        return {"disconnect": disconnect, "off": turn_off}[args.command]()
    except Refused as refused:
        if "--json" in sys.argv:
            print(json.dumps({"error": str(refused)}))
        else:
            print(refused, file=sys.stderr)
        return 1
    except TryLater as later:
        if "--json" in sys.argv:
            print(json.dumps({"error": f"a call got no answer ({later}); run again to go on"}))
        else:
            print(f"a call got no answer ({later}); run again to go on", file=sys.stderr)
        return 75


if __name__ == "__main__":
    sys.exit(main())
