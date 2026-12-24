#!/usr/bin/env python3
"""Sends what was said in local agent sessions to a Proxiima server as utterance Facts.

It reads the session files Claude Code, Codex and Grok keep and takes what the person typed and
what the agent answered: no tool input or output, no thinking, nothing an agent said on its way
to a tool call. It replaces credentials by their kind and writes each turn once: through
`core_record_utterance_batch`, as many to a call as the server's listing says one takes, or
through `core_record_utterance` where it lists no batch call. An answer that shows up again in
another conversation is stored once and pointed to from there. A turn's key is the app's own
id for it, so the server stores no turn twice: the places this keeps are a saving, not what
makes it correct. Each turn is one memory of the person's space. `keep` sets the server's retention for the conversation turns of
that space, whoever sent them, and for no other schema. A turn ages from when it was said, or
from when it was sent where an app's file gives no time, as Grok's does not.

    conversations.py connect ADDRESS       start a sign-in at the server's MCP address
    conversations.py connect               finish it, once the person allowed it on the server's page
    conversations.py scan [--since DAY]    count what the session files hold, send nothing
    conversations.py on | off              from now on, send what is said when a turn ends; or stop
    conversations.py send                  send now what the stream has not sent yet
    conversations.py send --since DAY      send what was written since a day; run again to go on
                                           (`--seconds N` or `--limit N` ends a run early)
    conversations.py keep                  say for how many days the server keeps turns
    conversations.py keep DAYS | forever   ask it to keep them that long
    conversations.py status                signed in or not, on or off, the last background send
    conversations.py disconnect            forget the sign-in on this machine

Python 3.9 or newer on macOS or Linux, standard library only. It runs no other program, follows
no redirect, and calls no address but the server's and the sign-in addresses that server names.
State is kept in $PROXIIMA_CONVERSATIONS_HOME (default ~/.proxiima-conversations): the sign-in
(`credentials.json`, readable by its owner alone), how far the stream read each session file
(`offsets.json`), how far a send since a day got (`history.json`), the answers the server holds
(`answers.json`), whether the stream is on (`stream.json`), and `last-send.log`.

`settings.json` there holds the person's own rules, none by default. A rule names turns by
regular expressions on their text or their project folder and says how they are stored: as
the person's (`user`), as an agent's (`agent`), or not at all (`no`). The first rule that
matches a turn decides. `cut` names text a host puts around what was said, which is taken
out before the rules look. `redact` adds formats to replace. `blocks` describes JSON a host puts
into a prompt and how it reads as plain text. `sources` says where session files are, in
place of each app's usual place:

    {"rules": [{"name": "relayed", "speaker": "user", "text": "^\\[Host: agent ", "store": "agent"},
               {"project": "/clients/acme/", "store": "no"}],
     "cut": [{"name": "host instructions", "pattern": "(?s)^<instructions>.*?</instructions>\\s*"}],
     "redact": [{"kind": "customer-number", "pattern": "\\bK-[0-9]{8}\\b"}],
     "blocks": [{"name": "comments", "find": "(?s)<comments>(\\[.*\\])</comments>", "item": "note",
                 "lines": ["On \\"{passage}\\": {comment}", "Quoted: \\"{passage}\\""], "strip": "\\[note-\\d+\\] ?"}],
     "sources": [{"reader": "claude-code", "files": "~/.claude/projects/*/*.jsonl"}]}
"""

from __future__ import annotations

import abc
import argparse
import collections
import dataclasses
import enum
import fcntl
import glob
import hashlib
import http.client
import json
import os
import re
import string
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Iterator

DEVICE_GRANT = "urn:ietf:params:oauth:grant-type:device_code"
TURNS = "core/utterance-v1"  # the schema `core_record_utterance` writes
FULL = {"holder_cap_memories": "this person may keep no more memories on the server",
        "space_cap_memories": "this space may hold no more memories"}  # the server's words for it
PROTOCOL = "2025-06-18"


class Refused(Exception):
    """Why a command cannot go on, in words for the person."""


class Skip(enum.Enum):
    """Why a line of a session file is no turn."""

    NOT_A_TURN = "another kind of record"
    INJECTED = "written by the harness, not typed"
    TOOL = "a tool's result"
    NO_TEXT = "no text in it"
    SIDECHAIN = "a subagent's line"
    SYNTHETIC = "an error the app wrote in the agent's place"
    NARRATION = "what the agent said on its way to a tool call"
    RULE = "left out by a rule of the settings"
    MALFORMED = "not the shape this reads"


@dataclasses.dataclass(frozen=True)
class Turn:
    """One thing a person or an agent wrote, as its vendor's file holds it."""

    key: str  # the vendor's own id for it, unique across that vendor's sessions
    conversation: str
    speaker: str  # "user" or "agent"
    text: str
    at: str | None  # RFC 3339, when it was written
    project: str | None  # the folder the session ran in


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


class Reader(abc.ABC):
    """How one agent app's session files are read; one reader reads one file. A new agent is a
    new subclass: the settings can name it as a source from then on, and with `files` its
    usual place is read without any setting."""

    name: str  # how the settings name the app, and how its turns' keys begin
    files: str | None = None  # where the app usually keeps its session files
    known: dict[str, type[Reader]] = {}

    def __init_subclass__(cls, **more) -> None:
        super().__init_subclass__(**more)
        Reader.known[cls.name] = cls

    def __init__(self, path: str) -> None:
        self.path = path

    @abc.abstractmethod
    def turn(self, line: dict, at: int) -> Turn | Skip:
        """The line that starts at byte `at` of the file, as a turn or as why it is none."""


class ClaudeCode(Reader):
    """A Claude Code session file."""

    name, files = "claude-code", "~/.claude/projects/*/*.jsonl"

    def turn(self, line: dict, at: int) -> Turn | Skip:
        kind = line.get("type")
        if kind not in ("user", "assistant"):
            return Skip.NOT_A_TURN
        if line.get("isSidechain"):
            return Skip.SIDECHAIN
        message, session, event = line.get("message"), _str(line.get("sessionId")), _str(line.get("uuid"))
        if not isinstance(message, dict) or session is None or event is None:
            return Skip.MALFORMED
        content = message.get("content")
        if kind == "user":
            injected = (line.get("isMeta") or line.get("isCompactSummary")
                        or line.get("isVisibleInTranscriptOnly") or line.get("origin") is not None
                        or line.get("promptSource") == "system")
            if injected:
                return Skip.INJECTED
            if isinstance(content, str):
                text = content
            elif isinstance(content, list):
                if any(isinstance(b, dict) and b.get("type") == "tool_result" for b in content):
                    return Skip.TOOL
                text = _texts(content, ("text",))
            else:
                return Skip.MALFORMED
        else:
            if message.get("model") == "<synthetic>" or line.get("isApiErrorMessage"):
                return Skip.SYNTHETIC
            if not isinstance(content, list):
                return Skip.MALFORMED
            text = _texts(content, ("text",))
            if text.strip() and message.get("stop_reason") == "tool_use":
                return Skip.NARRATION
        text = text.strip()
        if not text:
            return Skip.NO_TEXT
        return Turn(key=f"claude-code/{event}", conversation=f"claude-code/{session}",
                    speaker="user" if kind == "user" else "agent", text=text,
                    at=_str(line.get("timestamp")), project=_str(line.get("cwd")))


class Codex(Reader):
    """A Codex rollout file. Its first line says which folder the session ran in, so a read
    that starts further down looks there once."""

    name, files = "codex", "~/.codex/sessions/*/*/*/*.jsonl"

    def __init__(self, path: str) -> None:
        super().__init__(path)
        self.project: str | None = None
        self._looked = False

    def _folder(self) -> str | None:
        if self.project is None and not self._looked:
            self._looked = True
            try:
                with open(self.path, "rb") as file:
                    first = json.loads(file.readline())
            except (OSError, ValueError):
                return None
            payload = first.get("payload") if isinstance(first, dict) else None
            if isinstance(payload, dict) and first.get("type") == "session_meta":
                self.project = _str(payload.get("cwd"))
        return self.project

    def turn(self, line: dict, at: int) -> Turn | Skip:
        payload = line.get("payload")
        if line.get("type") == "session_meta" and isinstance(payload, dict):
            self.project = _str(payload.get("cwd")) or self.project
        if line.get("type") != "event_msg" or not isinstance(payload, dict):
            return Skip.NOT_A_TURN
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
        if speaker == "agent" and item.get("phase") == "commentary":
            return Skip.NARRATION
        return Turn(key=f"codex/{thread}/{event}", conversation=f"codex/{thread}", speaker=speaker,
                    text=text, at=_str(line.get("timestamp")), project=self._folder())


class Grok(Reader):
    """A Grok session's `chat_history.jsonl`. Its lines carry no id and no time, so a turn is
    keyed by where its line starts in the file, and the session and folder come from the path."""

    name, files = "grok", "~/.grok/sessions/*/*/chat_history.jsonl"
    _QUERY = re.compile(r"\s*<user_query>\s*(.*?)\s*</user_query>\s*", re.S)

    def __init__(self, path: str) -> None:
        super().__init__(path)
        session = os.path.dirname(os.path.abspath(path))
        self.session = os.path.basename(session)
        self.project = urllib.parse.unquote(os.path.basename(os.path.dirname(session))) or None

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
        return Turn(key=f"grok/{self.session}/{at}", conversation=f"grok/{self.session}",
                    speaker="user" if kind == "user" else "agent", text=text, at=None, project=self.project)


class TurnFile(Reader):
    """A turn file, the form another app's export is converted to:
    `{"conversation": ..., "id": ..., "speaker": "user"|"agent", "text": ..., "at": ...}`."""

    name = "turns"

    def turn(self, line: dict, at: int) -> Turn | Skip:
        conversation, event, speaker, text = (line.get(k) for k in ("conversation", "id", "speaker", "text"))
        if _str(conversation) is None or _str(event) is None or speaker not in ("user", "agent") or not isinstance(text, str):
            return Skip.MALFORMED
        if not text.strip():
            return Skip.NO_TEXT
        return Turn(key=f"file/{conversation}/{event}", conversation=conversation, speaker=speaker,
                    text=text.strip(), at=_str(line.get("at")), project=None)


def usual_places() -> tuple[tuple[str, str], ...]:
    """Each reader that has a usual place for its files, with that place."""
    return tuple((name, reader.files) for name, reader in Reader.known.items() if reader.files)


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
                and (self.project is None or (turn.project is not None and self.project.search(turn.project) is not None)))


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
class Settings:
    rules: tuple[Rule, ...] = ()
    cut: tuple[Format, ...] = ()
    redact: tuple[Format, ...] = ()
    blocks: tuple[Block, ...] = ()
    sources: tuple[tuple[str, str], ...] = ()  # (reader, files); none named: each reader's usual place


class SettingsError(Exception):
    """Why the settings cannot be used."""


def _pattern(value: object, where: str) -> re.Pattern:
    if not isinstance(value, str) or not value:
        raise SettingsError(f"{where} must be a regular expression")
    try:
        return re.compile(value)
    except re.error as error:
        raise SettingsError(f"{where} is not a regular expression: {error}") from None


def read_settings(raw: object) -> Settings:
    """The settings file as rules, or the reason it cannot be used."""
    if not isinstance(raw, dict) or set(raw) - {"rules", "cut", "redact", "blocks", "sources"}:
        raise SettingsError("the file holds rules, cut, redact, blocks and sources, nothing else")
    rules, cuts, formats, described, places = (raw.get(key, []) for key in ("rules", "cut", "redact", "blocks", "sources"))
    if not all(isinstance(value, list) for value in (rules, cuts, formats, described, places)):
        raise SettingsError("rules, cut, redact, blocks and sources are lists")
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
        project = _pattern(entry["project"], f"{where}: project") if "project" in entry else None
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
    sources: list[tuple[str, str]] = []
    for number, entry in enumerate(places, start=1):
        where = f"source {number}"
        if not isinstance(entry, dict) or set(entry) != {"reader", "files"} or not _str(entry["files"]):
            raise SettingsError(f"{where} holds a reader and files")
        if entry["reader"] not in Reader.known:
            raise SettingsError(f"{where}: reader is one of {', '.join(sorted(Reader.known))}")
        sources.append((entry["reader"], entry["files"]))
    return Settings(tuple(read), tuple(cut), tuple(kinds), tuple(blocks), tuple(sources))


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


def settings_at(path: Path) -> Settings:
    """The settings in `path`; none when there is no such file. A file that cannot be read as
    settings is refused, never taken for an empty one."""
    if not path.exists():
        return Settings()
    try:
        return read_settings(json.loads(path.read_text()))
    except (OSError, ValueError) as error:
        raise SettingsError(f"cannot be read: {error}") from None


def seat(turn: Turn, settings: Settings = Settings(), applied: collections.Counter | None = None) -> Turn | Skip:
    """The turn as the person's settings store it: whose words it is and how its blocks read,
    or that it is left out."""
    text = turn.text
    for wrapper in settings.cut:
        text, taken = wrapper.pattern.subn("", text)
        if taken and applied is not None:
            applied[wrapper.kind] += 1
    if not text.strip():
        return Skip.NO_TEXT
    turn = dataclasses.replace(turn, text=text.strip())
    for rule in settings.rules:
        if rule.matches(turn):
            if applied is not None:
                applied[rule.name] += 1
            if rule.store is Store.NO:
                return Skip.RULE
            turn = dataclasses.replace(turn, speaker=rule.store.value)
            break
    text = plain(turn.text, settings.blocks, applied)
    return dataclasses.replace(turn, text=text) if text else Skip.NO_TEXT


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


def redact(text: str, more: tuple[Format, ...] = ()) -> tuple[str, collections.Counter]:
    """`text` with each credential, and each format the settings add, replaced by its kind, and
    how many of each kind."""
    found: collections.Counter = collections.Counter()
    for kind, pattern in ((known.kind, known.pattern) for known in CREDENTIALS + more):
        def replace(match: re.Match, kind: str = kind) -> str:
            found[kind] += 1
            if match.groups():  # only the value after `token=` goes
                start, end = match.span(1)
                whole = match.group(0)
                return whole[: start - match.start()] + f"[redacted:{kind}]" + whole[end - match.start():]
            return f"[redacted:{kind}]"
        text = pattern.sub(replace, text)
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
    where it was said, so the store holds it once."""

    shortest = 200  # an answer shorter than this is not looked for elsewhere
    head = 64  # its first characters, which find it
    kept = 20_000  # how many answers are remembered between runs

    def __init__(self, path: Path | None) -> None:
        self.path = path
        self.seen: dict[str, tuple[int, str, str]] = {}  # head -> (length, sha256, conversation)
        for entry in (load(path).get("answers") or []) if path else []:
            if isinstance(entry, list) and len(entry) == 4:
                self.seen[entry[0]] = (entry[1], entry[2], entry[3])

    def without_copies(self, turn: Turn) -> tuple[Turn, int]:
        """`turn` with each answer of another conversation replaced by a pointer, and how many."""
        text, kept, start, at, copies = turn.text, [], 0, 0, 0
        while at + self.head <= len(text):
            known = self.seen.get(text[at : at + self.head])
            if known and known[2] != turn.conversation:
                length, digest, conversation = known
                if hashlib.sha256(text[at : at + length].encode()).hexdigest() == digest:
                    kept.append(text[start:at] + f"[copy of an answer in {conversation}]")
                    start = at = at + length
                    copies += 1
                    continue
            at += 1
        return (dataclasses.replace(turn, text="".join(kept) + text[start:]) if copies else turn), copies

    def head_of(self, turn: Turn) -> str | None:
        """The characters that find `turn` elsewhere, or None where it is not looked for."""
        return turn.text[: self.head] if turn.speaker == "agent" and len(turn.text) >= self.shortest else None

    def remember(self, turn: Turn) -> None:
        """Keeps an agent's answer, as it was before its own copies were replaced, to be found
        elsewhere. A send calls it once the server holds the turn: a pointer must not name a
        turn that was never stored. A scan calls it for every answer, to count as a send whose
        every turn is taken."""
        head = self.head_of(turn)
        if head is not None:
            self.seen[head] = (len(turn.text), hashlib.sha256(turn.text.encode()).hexdigest(), turn.conversation)

    def save(self) -> None:
        if self.path:
            newest = list(self.seen.items())[-self.kept :]
            save(self.path, {"answers": [[head, *known] for head, known in newest]})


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


def encodable(turn: Turn) -> Turn:
    """`turn` with each lone surrogate, half a pair JSON can carry and UTF-8 cannot, replaced
    by U+FFFD, so that every later step can encode it."""
    def whole(value: object) -> object:
        return value.encode("utf-16", "surrogatepass").decode("utf-16", "replace") if isinstance(value, str) else value
    return Turn(*(whole(getattr(turn, field.name)) for field in dataclasses.fields(Turn)))


def turns_of(reader: Reader, offset: int, skipped: collections.Counter, settings: Settings = Settings(),
             applied: collections.Counter | None = None) -> Iterator[tuple[Turn | None, int]]:
    """The turns of a reader's file from `offset`, each with the offset after its line. A line
    that is no turn yields `None`, so the caller can still move past it."""
    for raw, after in complete_lines(reader.path, offset):
        try:
            line = json.loads(raw)
        except ValueError:
            line = None
        if not isinstance(line, dict):
            skipped[Skip.MALFORMED] += 1
            yield None, after
            continue
        turn = reader.turn(line, after - len(raw))
        turn = turn if isinstance(turn, Skip) else seat(encodable(turn), settings, applied)
        if isinstance(turn, Skip):
            skipped[turn] += 1
            yield None, after
        else:
            yield turn, after


def session_files(since: float, sources: tuple[tuple[str, str], ...], files: list[str] | None = None) -> Iterator[Reader]:
    """A reader for each session file changed since `since`, oldest change first. Turn files
    named on the command line are read in place of the apps' files."""
    for name, pattern in ([(TurnFile.name, path) for path in files] if files else sources):
        changed = []
        for path in glob.glob(os.path.expanduser(pattern)):
            try:
                changed.append((os.path.getmtime(path), path))
            except FileNotFoundError:  # an app removed it since it was listed
                continue
        for moment, path in sorted(changed):
            if files or moment >= since:
                yield Reader.known[name](path)


def is_since(turn: Turn, since_text: str | None) -> bool:
    # RFC 3339 times in UTC compare as text; a turn without a time is kept.
    return since_text is None or turn.at is None or turn.at >= since_text



# ---- the server -------------------------------------------------------------------------------

class Outcome(enum.Enum):
    WRITTEN = "written"
    REPLAYED = "already there"
    CONFLICT = "already there with other content"
    REFUSED = "refused"


class TryLater(Exception):
    """A call got no answer to go by; what it was for stays undone and is tried again."""


class Declined(Exception):
    """The server refused what a call asked for, in its words; asking again changes nothing."""


class Conflict(Declined):
    """It holds the call's key with other content."""


class TooLarge(Declined):
    """It refused the call's body as too large (HTTP 413)."""


class LimitReached(Exception):
    """`--limit` writes were sent, or `--seconds` have passed."""


def _words(value: object) -> str:
    return re.sub(r"[^a-z0-9_ ]", "", value.lower())[:60].strip() if isinstance(value, str) else ""


def _later(said: str) -> TryLater:
    """Why the server took nothing now. Its word for a store that is full is put in plain words."""
    for code, plain in FULL.items():
        if code in said.lower():
            return TryLater(f"{plain} ({code})")
    return TryLater(_words(said))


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
    """What one turn's result says: written or already there. A stored turn has a handle. A
    result without one, such as a write the server holds until its person allows it, stored
    nothing and is tried later."""
    if not isinstance(answer, dict) or not isinstance(answer.get("handle"), str):
        status = _words(answer.get("status")) if isinstance(answer, dict) else ""
        raise TryLater(f"an answer that names no stored turn ({status or 'no handle'})")
    return Outcome.REPLAYED if answer.get("idempotent_replay") else Outcome.WRITTEN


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


class Server:
    """One MCP session with the server, as the client the person allowed. It is opened by the
    first call that needs it, so a run with nothing to send calls nothing."""

    def __init__(self) -> None:
        self.path = state_dir() / "credentials.json"
        self.credentials = load(self.path)
        if not self.credentials.get("access_token"):
            raise Refused("not signed in: run `connect ADDRESS` first")
        self.session: str | None = None
        self.space: str | None = None  # the person's own space when None
        self.calls = 0
        self._bounds: Bounds | None = None

    def refresh(self) -> None:
        """Renews the token. An issuer need not say how long a token lasts nor give a way to
        renew it; then the server's refusal is the first sign, and the person signs in again."""
        c = self.credentials
        if not c.get("refresh_token"):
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
                print("The server lists core_record_utterance_batch, but its listing does not say how many turns and"
                      " bytes one call takes: this run sends one turn a call.")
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

def settings_here() -> Settings:
    try:
        return settings_at(state_dir() / "settings.json")
    except SettingsError as error:
        raise Refused(f"settings.json: {error}") from None


def only_sender() -> int | None:
    """The lock that makes this the one process that sends, or None while another holds it. It
    ends with the process, so none is left behind."""
    path = state_dir() / "send.lock"
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    handle = os.open(path, os.O_WRONLY | os.O_CREAT, 0o600)
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(handle)
        return None
    return handle


def stamp(moment: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(moment))


class Places:
    """How far each session file was read, kept between runs. The stream has one such record.
    A send since a day has its own, so that it goes on where it stopped when run again and
    leaves the stream's alone; a send since another day starts a new one."""

    every = 50  # writes between two saves, so a run that is cut off repeats few

    def __init__(self, since: float | None) -> None:
        self.path = state_dir() / ("offsets.json" if since is None else "history.json")
        self.since = since
        kept = load(self.path)
        if since is not None:
            kept = kept.get("read") if kept.get("since") == since and isinstance(kept.get("read"), dict) else {}
        self.read: dict = kept

    def save(self) -> None:
        save(self.path, self.read if self.since is None else {"since": self.since, "read": self.read})


@dataclasses.dataclass
class _Line:
    """A line of a session file whose writes are not all answered yet."""

    path: str
    after: int  # the file's place once the line is done
    turn: Turn | None  # the answer it holds, remembered once the server holds every write of it
    waiting: int
    held: bool = True


class Outbox:
    """Sends a run's writes: as many in one call as the server's batch takes, by its count and
    its bytes, or one a call where it lists no batch. A line counts as read, and its answer as
    held, once every write of it and of the lines before it is answered, so a run that stops
    sends the rest again."""

    def __init__(self, server: Server, places: Places, answers: Answers, limit: int | None,
                 until: float | None, rate: float) -> None:
        self.server, self.places, self.answers = server, places, answers
        self.limit, self.until, self.rate = limit, until, rate
        self.lines: collections.deque[_Line] = collections.deque()
        self.writes: list[Write] = []
        self.size = self.sent = self.calls = self.saved = 0
        self.outcomes: collections.Counter = collections.Counter()
        self.reasons: collections.Counter = collections.Counter()

    def _room(self) -> tuple[int, int | None]:
        """How many writes one call takes, and how many of their bytes, the space's taken out."""
        batch = self.server.bounds.batch
        if batch is None:
            return 1, None
        return batch.items, batch.bytes - len((self.server.space or "").encode())

    def add(self, path: str, after: int, turn: Turn | None, writes: list[Write]) -> None:
        """A line read up to `after`, and its writes; none for a line that is no turn to send."""
        self.lines.append(_Line(path, after, turn, len(writes)))
        for write in writes:
            if (self.limit is not None and self.sent + len(self.writes) >= self.limit) or (
                    self.until is not None and time.monotonic() >= self.until):
                self.flush()
                raise LimitReached
            items, most = self._room()
            size = write.size()
            if self.writes and most is not None and self.size + size > most:
                self.flush()
            self.writes.append(write)
            self.size += size
            if len(self.writes) >= items or (most is not None and self.size >= most):
                self.flush()
        self._settle()

    def before(self, turn: Turn) -> None:
        """Sends what waits where `turn` holds the start of an answer that waits, so that the
        answer is held, and `turn` points to it, as when each write is a call of its own."""
        heads = (self.answers.head_of(line.turn) for line in self.lines if line.turn is not None)
        if any(head is not None and head in turn.text for head in heads):
            self.flush()

    def flush(self) -> None:
        """Sends what waits, if anything does."""
        if self.writes:
            answered = self.server.write(self.writes)
            self.calls += 1
            self.sent += len(self.writes)
            waiting = iter(self.lines)
            line = next(waiting)
            for outcome, reason in answered:
                while not line.waiting:
                    line = next(waiting)
                line.waiting -= 1
                line.held = line.held and outcome is not Outcome.REFUSED
                self.outcomes[outcome] += 1
                if reason:
                    self.reasons[reason] += 1
            self.writes, self.size = [], 0
            time.sleep(1.0 / self.rate)
        self._settle()
        if self.sent - self.saved >= Places.every:
            self.save()

    def _settle(self) -> None:
        while self.lines and not self.lines[0].waiting:
            line = self.lines.popleft()
            if line.turn is not None and line.held:
                self.answers.remember(line.turn)
            self.places.read[line.path] = line.after

    def save(self) -> None:
        self.places.save()
        self.answers.save()
        self.saved = self.sent


def run(since: float | None, server: Server | None, limit: int | None, rate: float, files: list[str] | None = None,
        seconds: float | None = None) -> int:
    """Reads what the session files hold and, with a server, sends it.

    Without a server it only counts: every file, or those changed since `since`. With one and
    `since`, it sends what was written since that day. With one alone it is the stream: it goes
    on from each file's place, and of a file it has no place for it sends only what was written
    after the stream was turned on."""
    settings = settings_here()
    places = Places(since) if server else None
    began = load(state_dir() / "stream.json").get("since") if server and since is None and not files else None
    answers = Answers(state_dir() / "answers.json" if server else None)
    until = time.monotonic() + seconds if seconds is not None else None
    outbox = Outbox(server, places, answers, limit, until, rate) if server else None
    applied: collections.Counter = collections.Counter()
    skipped: collections.Counter = collections.Counter()
    turns: collections.Counter = collections.Counter()
    redacted: collections.Counter = collections.Counter()
    conversations, projects, characters, stopped, later, copies = set(), set(), 0, None, False, 0
    try:
        for reader in session_files(since or 0.0, settings.sources or usual_places(), files):
            provider, path = reader.name, reader.path
            try:
                size, changed = os.path.getsize(path), os.path.getmtime(path)
            except FileNotFoundError:  # an app removed it since it was listed
                continue
            read = places.read.get(path) if places else 0
            fresh = read is None  # the stream meets this file for the first time
            if fresh and began is not None and changed < began:
                places.read[path] = size  # nothing was written to it since the stream was turned on
                continue
            start = 0 if fresh or size < read else read
            if start == size:
                continue
            first = stamp(began) if fresh and began is not None else stamp(since) if since is not None else None
            for turn, after in turns_of(reader, start, skipped, settings, applied):
                if turn is None or not is_since(turn, first):
                    if outbox:
                        outbox.add(path, after, None, [])
                    continue
                text, found = redact(turn.text, settings.redact)
                turn = dataclasses.replace(turn, text=text)
                if outbox:
                    outbox.before(turn)
                shown, copied = answers.without_copies(turn)
                copies += copied
                redacted.update(found)
                turns[(provider, turn.speaker)] += 1
                conversations.add(turn.conversation)
                projects.add(turn.project)
                characters += len(shown.text)
                if outbox:
                    outbox.add(path, after, turn, parts(shown, server.bounds))
                else:
                    answers.remember(turn)
        if outbox:
            outbox.flush()
    except LimitReached:
        stopped = f"its limit after {outbox.sent} writes; run again to go on"
    except TryLater as why:
        stopped, later = f"a turn the server did not take ({why}); it is sent again by the next run", True
    if outbox:
        outbox.save()
    print(f"conversations {len(conversations)}  projects {len(projects)}  turns {sum(turns.values())}  "
          f"characters {characters}")
    for (provider, speaker), count in sorted(turns.items()):
        print(f"  {provider:12} {speaker:5} {count}")
    print("redacted:", dict(redacted) or "nothing")
    print("answers stored once and pointed to:", copies)
    print("rules and blocks applied:", dict(applied) or "none")
    print("lines that are no turn:", {skip.name.lower(): count for skip, count in skipped.most_common()})
    if outbox:
        print("sent:", {outcome.value: count for outcome, count in outbox.outcomes.items()},
              f"in {outbox.calls} calls", dict(outbox.reasons) or "")
    if stopped:
        print("stopped at", stopped)
    elif server and since is not None:
        print("Everything written since that day is sent.")
    return 75 if later else 0


def _onto(path: object, flags: int, *streams: int) -> None:
    """Makes each of the process's `streams` the file at `path`, kept for its owner alone."""
    opened = os.open(path, flags, 0o600)
    try:
        for stream in streams:
            os.dup2(opened, stream)
    finally:
        os.close(opened)


def send(since: float | None, limit: int | None, rate: float, files: list[str] | None, space: str | None,
         background: bool, seconds: float | None = None) -> int:
    """Sends: what was written since a day, the turn files named, or, with neither, what the
    stream has not sent yet. In the background, as an app's hook starts it, it leaves its caller
    at once, says nothing and writes what it did to `last-send.log`."""
    streams = since is None and not files
    on = bool(load(state_dir() / "stream.json").get("on"))
    if background:
        if not streams or not on or not load(state_dir() / "credentials.json").get("access_token"):
            return 0
        if os.fork():
            return 0
        os.setsid()
        _onto(os.devnull, os.O_RDWR, 0, 1, 2)
    elif streams and not on:
        raise Refused("the stream is off: `on` sends what is said from now on, `send --since DAY` what is there")
    sender = only_sender()
    if sender is None:
        print("Another send is running.")
        return 0
    try:
        if background:
            _onto(state_dir() / "last-send.log", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 1, 2)
            print(stamp(time.time()) + "Z")
        server = Server()
        server.space = space
        return run(since, server, limit, rate, files, seconds)
    finally:
        os.close(sender)


def turn_on() -> int:
    """Turns the stream on from now: each session file the apps hold is marked as read to its
    end, so what was said before or while it was off, and what the stream had not sent when it
    was turned off, stays unsent."""
    if not load(state_dir() / "credentials.json").get("access_token"):
        raise Refused("not signed in: run `connect ADDRESS` first")
    stream = load(state_dir() / "stream.json")
    if stream.get("on"):
        print(f"Already on since {stamp(stream['since'])}Z.")
        return 0
    settings = settings_here()
    sender = only_sender()
    if sender is None:
        raise Refused("a send is running: try again in a moment")
    try:
        places = Places(None)
        for reader in session_files(0.0, settings.sources or usual_places()):
            try:
                places.read[reader.path] = os.path.getsize(reader.path)
            except FileNotFoundError:  # an app removed it since it was listed
                continue
        places.save()
        save(state_dir() / "stream.json", {"on": True, "since": time.time()})
    finally:
        os.close(sender)
    print("On. What is said from now on is sent when a turn ends. What was said before stays unsent;"
          " `send --since DAY` sends it.")
    return 0


def turn_off() -> int:
    save(state_dir() / "stream.json", {"on": False})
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


def keep(asked: Keep | None, space: str | None) -> int:
    """Says how long the server keeps turns, or asks it to keep them as long as `asked`."""
    if asked is None and space:
        raise Refused("`--space` goes with a number of days or `forever`; `keep` alone lists every space")
    server = Server()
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


def status() -> int:
    """Says where this stands, without calling the server."""
    credentials, stream = load(state_dir() / "credentials.json"), load(state_dir() / "stream.json")
    print("server:", f"{credentials.get('mcp')} (signed in)" if credentials.get("access_token") else "not signed in")
    print("stream:", f"on since {stamp(stream['since'])}Z" if stream.get("on") else "off")
    try:
        settings = settings_at(state_dir() / "settings.json")
        print("settings:", ", ".join(f"{len(getattr(settings, field.name))} {field.name}" for field in dataclasses.fields(settings)))
    except SettingsError as error:
        print("settings: settings.json", error)
    try:
        print("last background send:", (state_dir() / "last-send.log").read_text().strip() or "nothing written")
    except OSError:
        print("last background send: none yet")
    return 0


def day(text: str) -> float:
    try:
        return time.mktime(time.strptime(text, "%Y-%m-%d"))
    except ValueError:
        raise argparse.ArgumentTypeError(f"{text!r} is no day (YYYY-MM-DD)") from None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("scan", "send"):
        command = commands.add_parser(name)
        command.add_argument("--since", type=day, help="what was written since this day (YYYY-MM-DD)")
        command.add_argument("--file", action="append", help="a turn file to read in place of the apps' session files")
        if name == "send":
            command.add_argument("--limit", type=int, help="stop after this many writes")
            command.add_argument("--seconds", type=float, help="stop after about this many seconds")
            command.add_argument("--rate", type=float, default=5.0, help="calls a second (default 5)")
            command.add_argument("--space", help="the space to write into (default: the person's own)")
            command.add_argument("--background", action="store_true", help="as an app's hook starts it")
    command = commands.add_parser("connect")
    command.add_argument("address", nargs="?", help="the server's MCP address, as the agent app has it")
    command.add_argument("--wait", type=int, default=100, help="seconds to wait for the person (default 100)")
    command = commands.add_parser("keep")
    command.add_argument("asked", nargs="?", type=keep_of, metavar="DAYS|forever", help="omit to see what holds")
    command.add_argument("--space", help="the space to set it for (default: the person's own)")
    for name in ("disconnect", "on", "off", "status"):
        commands.add_parser(name)
    args = parser.parse_args()
    try:
        if args.command == "connect":
            if args.address:
                connect(args.address)
                return 0
            return finish(args.wait)
        if args.command == "scan":
            return run(args.since, None, None, 1.0, args.file)
        if args.command == "keep":
            return keep(args.asked, args.space)
        if args.command == "send":
            return send(args.since, args.limit, args.rate, args.file, args.space, args.background, args.seconds)
        return {"disconnect": disconnect, "on": turn_on, "off": turn_off, "status": status}[args.command]()
    except Refused as refused:
        print(refused, file=sys.stderr)
        return 1
    except TryLater as later:
        print(f"a call got no answer ({later}); run again to go on", file=sys.stderr)
        return 75


if __name__ == "__main__":
    sys.exit(main())
