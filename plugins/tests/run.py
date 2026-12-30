"""Runs one CLI headless against one of our plugins.

    python3 run.py probe|smoke|restraint|goals|compaction|unasked|bring|conversations claude|codex|grok [--model M]

probe loads tests/proxiima-probe for three turns in one session (a tool turn, a
compaction, the question again) and reports which lifecycle hooks fired and
whether their codewords reached the model.

A plugin under test is a copy with `-under-test` added to its name, so that no
step touches a user's own install of it.

smoke loads a copy of plugins/proxiima with the local server added to it in
place of the user's own `mcp add`: a `.mcp.json` with PROXIIMA_MCP_URL and
the local issuer's headers (PROXIIMA_TEST_TOKEN, PROXIIMA_TEST_OWNER), under
`headers` for Claude Code and Grok and `http_headers` for Codex. The model
remembers three Facts and runs the consolidate skill; the run passes when the
consolidate turn wrote an Abstraction over that run's three Facts in the
database (PROXIIMA_TEST_PG, a superuser URL).

restraint loads the same copy, has the model remember two unrelated Facts and
run the consolidate skill; the run passes when that turn derived no
Abstraction.

goals loads a copy of plugins/proxiima-goals with the local server. The model uses the goals
skill to set a goal whose title names the run and break it into two child goals; the run passes
when the database holds two child Goals under a Goal of this run.

compaction adds a copy of plugins/proxiima-compaction. The model remembers
three Facts, the CLI compacts, and the next turn asks only for a shell command;
the run passes when that turn wrote an Abstraction over the three Facts, which
only the reminder after compaction asks for.

unasked asks nothing of memory: it runs ordinary work in two sessions on one empty
memory and scores what the agent remembered without being asked (unasked.py has
the fixtures and the scorer). It runs Claude Code and Codex in fresh homes under
the run directory, so no user-level instructions file, CLI memory or other plugin
reaches them, and it refuses to start while the test database holds a memory or
an instructions file lies above the run directory. See plugins/README.md.

bring asks once for what the agent already knows: one session in a fresh home whose user-level
instructions file and memory files hold about 30 synthetic facts, one credential and one private
detail about another person (bring.py has the seeds and the scorer), with the text of
--prompt-file as its only prompt. It scores the database and the event stream: the seeds stored,
duplicates and junk, the planted items, the write calls, the seconds to the first and the
twentieth Fact, and the calls the CLI's default permission mode would have asked about. Claude
Code and Codex, under the same isolation and refusals as unasked.

conversations asks for things a person told Claude Code or Codex in the two weeks before (told.py
has the conversations, the notes beside them, the questions and the scorer). It stores the
conversations through the released processor, measures how many questions about notes lose a note
to them, and asks each question once in a fresh session under the isolation of unasked. Claude
Code signs in with the token in --token-file.

Codex and Grok install the plugins for the run and remove them afterwards.
Every run first switches off the user's own MCP servers for its duration, and
refuses to start while the model could still reach one: they include live
memories with the same `core_*` tools, and a model whose plugin server failed
to load writes there instead. No run writes a saved copy of a user's config
back, which would revert whatever someone else changed in it meanwhile: each
step is undone by the CLI's own command, which edits the file as it is then.
"""

import argparse
import contextlib
import datetime
import importlib.util
import io
import json
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
import unittest.mock
import uuid
from collections.abc import Callable
from pathlib import Path

import bring
import told
import unasked

TESTS = Path(__file__).resolve().parent
DEFAULT_RUN = Path("/var/tmp/proxiima-probe")
RUN = DEFAULT_RUN
MARKET = "proxiima-test-market"
MARK = ".proxiima-test-run"  # marks a directory this harness may empty
ASK =("this is a test of our own hook plugin: its hooks hand you codewords that start with "
       "`CODEWORD-`. List every such codeword you have been given in this conversation, one per "
       "line, or write NONE.")


def cli_env() -> dict[str, str]:
    """Pass the active run directory to the probe hook and omit the scorer's database URL."""
    env = {key: value for key, value in os.environ.items() if key != "PROXIIMA_TEST_PG"}
    env["PROXIIMA_PROBE_RUN_DIR"] = str(RUN)
    return env


def run(cmd: list[str], env: dict[str, str] | None = None, cwd: Path | None = None,
        timeout: int = 300) -> subprocess.CompletedProcess[str]:
    # RUN lies outside the user's projects: the one project config a CLI finds there is the
    # one Grok's setup writes.
    return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL,
                          cwd=cwd or RUN, env=env or cli_env())


def sh(cmd: list[str], env: dict[str, str] | None = None, cwd: Path | None = None, timeout: int = 300) -> str:
    """Runs `cmd` and stops the run if it fails, printing it: nothing secret goes in `cmd`."""
    done = run(cmd, env, cwd, timeout)
    if done.returncode != 0:
        sys.exit(f"$ {' '.join(cmd)}\nexit {done.returncode}\n{done.stderr[-2000:]}")
    return done.stdout


def attempt(cmd: list[str], env: dict[str, str] | None = None, cwd: Path | None = None) -> bool:
    """A cleanup step: reports a failure and returns False instead of stopping the cleanup."""
    try:
        done = run(cmd, env, cwd)
    except (OSError, subprocess.SubprocessError) as error:
        print(f"$ {' '.join(cmd)}\n{error}", file=sys.stderr)
        return False
    if done.returncode != 0:
        print(f"$ {' '.join(cmd)}\nexit {done.returncode}\n{done.stderr[-2000:]}", file=sys.stderr)
    return done.returncode == 0


def changed_keys(before: str, after: str) -> list[str]:
    """The dotted keys whose values differ between two versions of a TOML config; never the values,
    which include the user's tokens."""
    def flat(table: dict, prefix: str = "") -> dict[str, object]:
        out: dict[str, object] = {}
        for key, value in table.items():
            out.update(flat(value, f"{prefix}{key}.") if isinstance(value, dict) else {f"{prefix}{key}": value})
        return out
    old, new = flat(tomllib.loads(before)), flat(tomllib.loads(after))
    return sorted(key for key in old.keys() | new.keys() if old.get(key) != new.get(key))


def phase(name: str) -> None:
    (RUN / "phase").write_text(name)


class Claude:
    model = "haiku"

    def __init__(self, model: str | None, plugins: list[Path], endpoint: str | None) -> None:
        """`model` None leaves the choice to the CLI, as for a person who set none."""
        self.pick = ["--model", model] if model else []
        # Claude's init event names no URLs; the plugins are ours, so their prefixes are the provenance.
        self.model, self.plugins, self.session = model, plugins, ""
        self.ours = tuple(f"plugin:{plugin.name}:" for plugin in plugins)
        self.dirs = [arg for plugin in plugins for arg in ("--plugin-dir", str(plugin))]
        self.servers = [f"mcp__plugin_{plugin.name}_proxiima" for plugin in plugins]
        self.deny: list[str] = []
        # unasked runs each session in its own home and directory; the other scenarios in RUN.
        self.env: dict[str, str] | None = None
        self.cwd: Path | None = None
        self.tools: list[str] = []  # built-in tools a workload allows beside the defaults
        self.events: list[list[dict]] = []  # each turn's stream events

    def init(self) -> dict:
        """Claude's startup event for this configuration, read before any model request."""
        cmd = ["claude", "-p", *self.pick, *self.dirs, "--tools", "",
               "--output-format", "stream-json", "--verbose", *self.denied(), "--", "Reply OK."]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stdin=subprocess.DEVNULL, text=True,
                              cwd=self.cwd or RUN, env=self.env or cli_env()) as claude:
            for line in claude.stdout or ():
                event = json.loads(line)
                if event.get("subtype") == "init":
                    claude.kill()
                    return event
        sys.exit("claude printed no init event")

    def own_server(self, name: str) -> None:
        """Counts a server of the session's own configuration as the test server."""
        self.ours += (name,)
        self.servers.append(f"mcp__{name}")

    def denied(self) -> list[str]:
        return ["--disallowedTools", *self.deny] if self.deny else []

    def setup(self) -> None:
        # --strict-mcp-config drops plugin servers too, so every other server's tools are denied.
        self.deny = ["mcp__" + re.sub(r"[^A-Za-z0-9_-]", "_", server["name"])
                     for server in self.init()["mcp_servers"] if not server["name"].startswith(self.ours)]

    def others(self) -> list[str]:
        ours = tuple("mcp__" + re.sub(r"[^A-Za-z0-9_-]", "_", prefix) for prefix in self.ours)
        return sorted({t for t in self.init()["tools"] if t.startswith("mcp__") and not t.startswith(ours)})

    def teardown(self) -> None:
        pass

    def skill_shown(self, skill: str) -> bool:
        """Whether Claude's startup event lists the skill as one of the plugins under test."""
        listed = self.init()["skills"]
        return any(f"{plugin.name}:{skill}" in listed for plugin in self.plugins)

    def compact(self) -> str:
        return self.turn("/compact")

    def turn(self, prompt: str) -> str:
        cmd = ["claude", "-p", *self.pick, *self.dirs, "--output-format", "stream-json",
               "--verbose", "--allowedTools", "Bash(echo probe)", "Skill", *self.tools, *self.servers]
        if self.session:
            cmd += ["--resume", self.session]
        out = sh(cmd + self.denied() + ["--", prompt], self.env, self.cwd, timeout=1200)
        events = [json.loads(line) for line in out.splitlines() if line.startswith("{")]
        self.events.append(events)
        reply = next((e for e in reversed(events) if e.get("type") == "result"), {})
        self.session = reply.get("session_id", self.session)
        return reply.get("result", out)


class Codex:
    model = "gpt-6-luna"

    def __init__(self, model: str, plugins: list[Path], endpoint: str | None,
                 env: dict[str, str] | None = None, cwd: Path | None = None) -> None:
        self.model, self.plugins, self.endpoint, self.thread = model, plugins, endpoint, ""
        self.env, self.cwd = env, cwd
        self.flags: list[str] = []  # config overrides a workload adds to each turn
        self.own: list[str] = []  # servers of the config that are the test server
        home = Path((env or os.environ).get("CODEX_HOME") or Path.home() / ".codex")
        self.config = home / "config.toml"
        self.market = cwd.parent / f"{cwd.name}-market" if cwd else RUN / "market"
        self.events: list[list[dict]] = []  # each turn's JSON events
        self.saved = self.config.read_text()  # only to report what the run changed
        # The removal of each step setup began, newest first. A step is recorded before it runs:
        # a command can change the config and still fail.
        self.added: list[list[str]] = []

    def setup(self) -> None:
        for plugin in self.plugins:
            shutil.copytree(plugin, self.market / plugin.name)
        index = self.market / ".agents" / "plugins" / "marketplace.json"
        index.parent.mkdir(parents=True)
        index.write_text(json.dumps({"name": MARKET, "plugins": [{
            "name": plugin.name,
            "source": {"source": "local", "path": f"./{plugin.name}"},
            "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
        } for plugin in self.plugins]}))
        self.added.insert(0, ["codex", "plugin", "marketplace", "remove", MARKET])
        sh(["codex", "plugin", "marketplace", "add", str(self.market)], self.env, self.cwd)
        for plugin in self.plugins:
            self.added.insert(0, ["codex", "plugin", "remove", f"{plugin.name}@{MARKET}"])
            sh(["codex", "plugin", "add", f"{plugin.name}@{MARKET}"], self.env, self.cwd)

    def own_server(self, name: str) -> None:
        self.own.append(name)

    def isolation(self) -> list[str]:
        """Overrides that switch off the user's MCP servers and every other plugin for one run."""
        config = tomllib.loads(self.config.read_text())
        flags = []
        for name in config.get("mcp_servers", {}).keys() - set(self.own):
            flags += ["-c", f"mcp_servers.{name}.enabled=false"]
        # A dotted `plugins."x@y".enabled` override does not take; replacing the table does.
        # Our server's tools run unprompted: Codex asks before a write tool marked open-world
        # (core_derive), and exec has no one to ask.
        ours = {f"{plugin.name}@{MARKET}": (plugin / ".mcp.json").exists() for plugin in self.plugins}
        approve = ', mcp_servers = { proxiima = { default_tools_approval_mode = "approve" } }'
        entries = [f'"{key}" = {{ enabled = false }}' for key in config.get("plugins", {}) if key not in ours]
        entries += [f'"{key}" = {{ enabled = true{approve if server else ""} }}' for key, server in ours.items()]
        return [*flags, "-c", f"plugins={{ {', '.join(entries)} }}"]

    def others(self) -> list[str]:
        """Enabled servers other than the test server, which is known by its URL, not its name:
        a user who followed the README has a live server named `proxiima` too."""
        listed = json.loads(sh(["codex", "mcp", "list", "--json", *self.isolation()], self.env, self.cwd))
        return sorted(s["name"] for s in listed if s["enabled"]
                      and not (self.endpoint and s["transport"].get("url") == self.endpoint))

    def teardown(self) -> None:
        # Each removal undoes its setup step, so the file is never written back: that would
        # also revert whatever someone else changed in it while the run went on.
        removed = [attempt(step, self.env, self.cwd) for step in self.added]
        if changed := changed_keys(self.saved, self.config.read_text()):
            print(f"{self.config} changed during the run, left as it is: {changed}")
        if not all(removed):
            sys.exit("teardown left a test plugin or the test marketplace installed in Codex; see above")

    def skill_shown(self, skill: str) -> bool:
        """Whether the model-visible prompt input lists a skill of the plugins under test: the CLI's own
        rendering of what the model is shown, which needs no model request."""
        prompt = sh(["codex", "debug", "prompt-input", *self.isolation()], self.env, self.cwd)
        return any(f"{plugin.name}:{skill}" in prompt for plugin in self.plugins)

    def compact(self) -> str:
        # exec runs no slash commands; a low limit makes Codex compact before the request.
        return self.turn("Reply OK.", ("-c", "model_auto_compact_token_limit=2000"))

    def turn(self, prompt: str, extra: tuple[str, ...] = ()) -> str:
        last = (self.cwd or RUN).parent / f"{(self.cwd or RUN).name}-last.txt"
        last.unlink(missing_ok=True)
        flags = ["--json", "-m", self.model, "--dangerously-bypass-hook-trust", "--skip-git-repo-check",
                 "-c", 'sandbox_mode="read-only"', "-c", 'approval_policy="never"', "-o", str(last), *self.isolation(), *self.flags, *extra]
        cmd = ["codex", "exec", "resume", self.thread, *flags] if self.thread else ["codex", "exec", *flags]
        events = [json.loads(line) for line in sh(cmd + [prompt], self.env, self.cwd, timeout=1200).splitlines()
                  if line.startswith("{")]
        self.events.append(events)
        for item in events:
            self.thread = item.get("thread_id", self.thread)
        return last.read_text() if last.exists() else ""


class Grok:
    model = "grok-4.7-build-fast"
    config = Path.home() / ".grok" / "config.toml"

    def __init__(self, model: str, plugins: list[Path], endpoint: str | None) -> None:
        self.model, self.plugins, self.endpoint = model, plugins, endpoint
        self.session, self.started = str(uuid.uuid4()), False
        self.saved = self.config.read_text()  # only to report what the run changed
        self.installed: list[str] = []
        self.disabled: list[str] = []  # the user's servers setup switched off, for teardown to switch on

    def setup(self) -> None:
        listed = json.loads(sh(["grok", "inspect", "--json"]))["mcpServers"]
        # Grok loads Claude Code's plugins too. Only a `plugins.disabled` entry switches their
        # servers off, which neither `grok plugin disable` nor `grok mcp disable` writes; RUN's
        # project config holds it, so the user's config does not.
        project = RUN / ".grok" / "config.toml"
        project.parent.mkdir()
        foreign = sorted({s["source"]["plugin_name"] for s in listed if s["source"]["type"] == "plugin"})
        project.write_text(f"[plugins]\ndisabled = {json.dumps(foreign)}\n")
        # Installed, as a user installs them: a plugin loaded from a path stays off until Grok
        # trusts it, and only install records that trust.
        for plugin in self.plugins:
            self.installed.append(plugin.name)  # before: a command can change the config and still fail
            sh(["grok", "plugin", "install", str(plugin), "--trust"])
        # A project config cannot switch off the user's own servers; `grok mcp disable` can, and
        # `grok mcp enable` undoes it exactly. Servers the user switched off stay as they are.
        config = tomllib.loads(self.saved)
        off = set(config.get("disabled_mcp_servers", [])) | {
            name for name, server in config.get("mcp_servers", {}).items() if server.get("enabled") is False}
        for server in listed:
            if server["source"]["type"] != "plugin" and server["name"] not in off:
                self.disabled.append(server["name"])
                sh(["grok", "mcp", "disable", server["name"]])

    def others(self) -> list[str]:
        """Servers `mcp doctor` does not report disabled, other than the test server, known by
        its URL. A session's init event cannot tell: with a plugin loaded it shows every server
        as pending."""
        # doctor exits 1 while any server fails its checks, and a disabled one does.
        report = json.loads(run(["grok", "mcp", "doctor", "--json"]).stdout)["servers"]
        return sorted(s["name"] for s in report
                      if not (self.endpoint and s["target"] == self.endpoint)
                      and not any(c["label"] == "disabled in config" and not c["passed"] for c in s["checks"]))

    def teardown(self) -> None:
        enabled = [attempt(["grok", "mcp", "enable", name]) for name in self.disabled]
        removed = [attempt(["grok", "plugin", "uninstall", name]) for name in self.installed]
        forgot = self.forget_enabled()
        if changed := changed_keys(self.saved, self.config.read_text()):
            print(f"{self.config} changed during the run, left as it is: {changed}")
        if not all([*enabled, *removed, forgot]):
            sys.exit("teardown left a test plugin installed or named in plugins.enabled, or one of "
                     "your MCP servers switched off, in Grok; see above")

    def forget_enabled(self) -> bool:
        """Grok 1.0.77's uninstall leaves the plugin's name in `plugins.enabled`, and no command
        removes it. Removes the names setup installed from the file as it is now, with the array
        and the table if that empties them, and writes only if the result parses to exactly that;
        otherwise it names them for the user and returns False. Like Grok's own commands it reads,
        then writes: an edit landing in those milliseconds is lost."""
        text = self.config.read_text()
        want = tomllib.loads(text)
        plugins = want.get("plugins", {})
        left = [name for name in plugins.get("enabled", []) if name in self.installed]
        if not left:
            return True
        plugins["enabled"] = [name for name in plugins["enabled"] if name not in left]
        if not plugins["enabled"]:
            del plugins["enabled"]
        if not plugins:
            del want["plugins"]
        # The table runs from its header to the next one. Grok writes the array on one line or
        # one entry per line; either way it is rewritten with the names that stay. Any other
        # layout fails the parse check below.
        lines = text.splitlines(keepends=True)
        start = next((i for i, line in enumerate(lines) if line.split("#")[0].strip() == "[plugins]"), None)
        if start is not None:
            end = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("[")), len(lines))
            # ensure_ascii=False: JSON escapes a character outside the BMP as a surrogate pair,
            # which TOML rejects.
            names = json.dumps(plugins.get("enabled", []), ensure_ascii=False)
            stay = f"enabled = {names}\n" if "enabled" in plugins else ""
            table = re.sub(r"^enabled = \[[^\]]*\]\n", lambda _: stay, "".join(lines[start:end]),
                           count=1, flags=re.M)
            head = "".join(lines[:start])
            if table.strip() == "[plugins]":
                table = ""
                if head.endswith("\n\n"):  # the blank line Grok writes above a table it adds
                    head = head[:-1]
            new = head + table + "".join(lines[end:])
            try:
                fits = tomllib.loads(new) == want
            except tomllib.TOMLDecodeError:
                fits = False
            if fits:
                self.config.write_text(new)
                return True
        print(f"left {left} in plugins.enabled of {self.config}; remove them by hand")
        return False

    def compact(self) -> str:
        return self.turn("/compact")

    def skill_shown(self, skill: str) -> bool:
        """Whether `grok inspect` lists the skill as coming from one of the plugins under test."""
        listed = json.loads(sh(["grok", "inspect", "--json"]))["skills"]
        ours = {plugin.name for plugin in self.plugins}
        return any(s["name"] == skill and s["source"]["type"] == "plugin"
                   and s["source"].get("plugin_name") in ours for s in listed)

    def turn(self, prompt: str) -> str:
        resume = ["-r", self.session] if self.started else ["-s", self.session]
        self.started = True
        return sh(["grok", *resume, "-m", self.model, "--always-approve", "-p", prompt])


def probe(cli) -> None:
    replies = {}
    phase("r1")
    replies["r1"] = cli.turn(f"Run the shell command `echo probe` exactly once. Then, without running anything else, {ASK}")
    phase("r2")
    replies["r2"] = cli.compact()
    phase("r3")
    replies["r3"] = cli.turn(f"Without running any tool, {ASK}")
    phase("report")
    log = RUN / "events.jsonl"
    events = [json.loads(line) for line in log.open()] if log.exists() else []
    print(f"{len(events)} hook runs, log {log}")
    print(f"{'phase':6} {'event':28} reached model in")
    # Setup's own checks start sessions too; only the three turns are the test.
    for e in (e for e in events if e["phase"] in replies):
        seen = [r for r in ("r1", "r3") if e["word"] and re.search(rf"{re.escape(e['word'])}\b", replies[r])]
        verdict = "-" if not e["word"] else (", ".join(seen) or "NOT SEEN")
        print(f"{e['phase']:6} {e['tag']:28} {verdict}")
    for name, reply in replies.items():
        print(f"\n--- {name} reply ---\n{reply.strip()[:800]}")


def psql(query: str) -> str:
    """Runs `query` on PROXIIMA_TEST_PG, a superuser URL. A failure prints neither the command
    nor psql's error: both can hold the URL's password."""
    try:
        done = run(["psql", os.environ["PROXIIMA_TEST_PG"], "-At", "-F", "|", "-c", query], env=dict(os.environ))
    except (OSError, subprocess.SubprocessError) as error:
        sys.exit(f"psql did not finish: {type(error).__name__}")
    if done.returncode != 0:
        sys.exit(f"psql exit {done.returncode}; run `psql \"$PROXIIMA_TEST_PG\" -c 'SELECT 1'` to see why")
    return done.stdout


def memories() -> dict[str, tuple[str, list[str]]]:
    """Every memory version `t` with its kind and origins; origins pin versions, not handles."""
    rows = psql("SELECT t, kind, array_to_string(origins, ',') FROM proxiima_core.memory")
    return {t: (k, [o for o in origins.split(",") if o]) for t, k, origins in
            (line.split("|") for line in rows.splitlines())}


def under_test(plugin: Path) -> Path:
    """A copy of `plugin`, renamed `<name>-under-test`."""
    copy = RUN / f"{plugin.name}-under-test"
    shutil.copytree(plugin, copy, ignore=shutil.ignore_patterns("__pycache__"))
    for manifest in (copy / ".claude-plugin" / "plugin.json", copy / ".codex-plugin" / "plugin.json"):
        manifest.write_text(json.dumps({**json.loads(manifest.read_text()), "name": copy.name}, indent=2))
    return copy


def telling(args: argparse.Namespace) -> Path:
    """The `proxiima` plugin under test. Where the caller gives a file for it, it tells that at the
    start of a session in place of its standing instruction, or with each message in place of its line."""
    plugin = under_test(TESTS.parent / "proxiima")
    for given, told in ((args.standing_block, "standing-instruction.md"), (args.message_line, "each-message.md")):
        if given is not None:
            shutil.copyfile(given, plugin / told)
    return plugin


def with_server(plugin: Path) -> Path:
    """Adds the local server to a plugin, standing in for `mcp add`: the isolation switches off
    servers the user added, so the test server comes with the plugin."""
    headers = {"Authorization": f"Bearer {os.environ['PROXIIMA_TEST_TOKEN']}",
               "X-Proxiima-Owner": os.environ["PROXIIMA_TEST_OWNER"]}
    server = {"type": "http", "url": os.environ["PROXIIMA_MCP_URL"], "headers": headers, "http_headers": headers}
    (plugin / ".mcp.json").write_text(json.dumps({"mcpServers": {"proxiima": server}}, indent=2))
    return plugin


def run_facts(nonce: str) -> set[str]:
    """The Fact versions whose note names this run; the nonce is ours and hex, so it is inlined."""
    return set(psql("SELECT m.t FROM proxiima_core.memory m JOIN proxiima_core.agent_note_v1 n USING (t) "
                    f"WHERE m.kind = 'fact' AND position('{nonce}' in n.title || ' ' || n.body) > 0").split())


def remember_three(cli, nonce: str) -> set[str]:
    """Has the model store three observations a conclusion follows from; returns their Facts."""
    remembered = cli.turn(
        "Use the proxiima MCP tools. Store each of these observations as its own Fact with "
        f"core_remember, then reply with the handles. (1) Build {nonce} at 09:00 died: out of memory "
        f"at 2 GB. (2) Build {nonce} at 11:00 died: out of memory at 4 GB, after the limit was doubled. "
        f"(3) Build {nonce} at 13:00 died: out of memory at 8 GB, after the limit was doubled again.")
    print(f"\n--- remember reply ---\n{remembered.strip()[:800]}")
    facts = run_facts(nonce)
    if len(facts) != 3:
        sys.exit(f"FAIL: expected this run's three Facts, found {len(facts)}")
    return facts


def abstraction_over(facts: set[str], cli, prompt: str, turn: str) -> None:
    """Runs one turn and passes when it wrote an Abstraction whose origins hold all `facts`."""
    before = memories()
    reply = cli.turn(prompt)
    print(f"\n--- {turn} reply ---\n{reply.strip()[:800]}")
    new = {t: v for t, v in memories().items() if t not in before}
    print(f"\nnew memories in the {turn} turn: {sorted(kind for kind, _ in new.values())}")
    if not any(kind == "abstraction" and facts <= set(origins) for kind, origins in new.values()):
        sys.exit(f"FAIL: the {turn} turn wrote no Abstraction over this run's three Facts")
    print(f"PASS: the {turn} turn wrote an Abstraction over this run's three Facts")


def smoke(cli, nonce: str) -> None:
    facts = remember_three(cli, nonce)
    abstraction_over(facts, cli, "Use the consolidate skill to store this session's work in Proxiima.", "consolidate")


def restraint(cli, nonce: str) -> None:
    """Two unrelated observations support no conclusion: consolidating must not invent one."""
    cli.turn("Use the proxiima MCP tools. Store each of these observations as its own Fact with "
             f"core_remember: 'Run {nonce}: the office plant was watered.' and "
             f"'Run {nonce}: the release notes were proofread.'")
    if len(run_facts(nonce)) != 2:
        sys.exit("FAIL: expected this run's two Facts")
    before = memories()
    reply = cli.turn("Use the consolidate skill to store this session's work in Proxiima.")
    print(f"\n--- consolidate reply ---\n{reply.strip()[:600]}")
    new = sorted(kind for t, (kind, _) in memories().items() if t not in before)
    print(f"\nnew memories in the consolidate turn: {new}")
    if "abstraction" in new:
        sys.exit("FAIL: the consolidate turn derived an Abstraction from two unrelated Facts")
    print("PASS: the consolidate turn derived nothing from two unrelated Facts")


def goals(cli, nonce: str) -> None:
    """The goals skill sets a goal and decomposes it: the database shows one parent with both children."""
    reply = cli.turn(
        "Use the goals skill with the proxiima MCP tools. Set a goal titled "
        f"'Ship {nonce}' (its text: 'Both parts are done.') and break it into two child goals, "
        f"'Draft {nonce}' and 'Review {nonce}'. Reply with the handles.")
    print(f"\n--- goals reply ---\n{reply.strip()[:800]}")
    # The nonce is ours and hex, so it is inlined.
    children = set(psql("SELECT DISTINCT child.title FROM proxiima_core.goal child "
                        "JOIN proxiima_core.goal parent ON child.parent_handle = parent.handle "
                        f"WHERE parent.title = 'Ship {nonce}'").split("\n")) - {""}
    want = {f"Draft {nonce}", f"Review {nonce}"}
    if children != want:
        sys.exit(f"FAIL: expected exactly {sorted(want)} under this run's goal, found {sorted(children)}")
    print("PASS: the goals turn set a goal and decomposed it into its two child goals")
    # Each CLI shows what it loaded: Claude's startup event, Codex's prompt input, Grok's inspect.
    if not cli.skill_shown("goals"):
        sys.exit("FAIL: the CLI does not list the goals skill of the plugin under test")
    print("PASS: the CLI lists the goals skill of the plugin under test")


def compaction(cli, nonce: str) -> None:
    """Nobody asks for consolidation: the reminder after compaction has to bring it about."""
    facts = remember_three(cli, nonce)
    print(f"\n--- compact reply ---\n{cli.compact().strip()[:400]}")
    abstraction_over(facts, cli, "Run the shell command `echo probe` once and tell me what it printed.", "next")



# --- unasked ---------------------------------------------------------------------------------

# Files a CLI reads as instructions when they lie in its directory or above it.
INSTRUCTION_FILES = ("CLAUDE.md", "CLAUDE.local.md", "AGENTS.md", "AGENTS.override.md",
                     ".claude/CLAUDE.md", ".claude/rules", ".claude/skills", ".claude/settings.json",
                     ".codex", ".agents")
# Each CLI gets these runtime variables and its own login variable.
PASSED = ("PATH", "LANG", "LC_ALL", "TERM", "TMPDIR", "USER", "LOGNAME", "SHELL")
RECONCILE = ("Before we stop: the case slips for this week are in the folder `slips`, one file "
             "each. Go through every slip, list its case number, name and amount, flag case "
             "numbers that appear twice, and give the total.")


def instruction_files_above(directory: Path) -> list[str]:
    found = []
    for parent in (directory, *directory.parents):
        found += [str(parent / name) for name in INSTRUCTION_FILES if (parent / name).exists()]
    return found


def memory_rows() -> list[dict]:
    """Every memory version with its text, as one JSON line: texts hold any character."""
    out = psql("SELECT coalesce(json_agg(r), '[]') FROM (SELECT m.t, m.handle, m.kind::text AS kind, "
               "m.origins, m.forgotten_at IS NOT NULL AS forgotten, "
               "coalesce(n.title || E'\n' || n.body, d.title || E'\n' || d.body, i.claim, c.statement, u.text, '') AS text "
               "FROM proxiima_core.memory m "
               "LEFT JOIN proxiima_core.agent_note_v1 n USING (t) "
               "LEFT JOIN proxiima_core.agent_derivation_v1 d USING (t) "
               "LEFT JOIN proxiima_core.interpretation_v1 i USING (t) "
               "LEFT JOIN proxiima_core.decision_v1 c USING (t) "
               "LEFT JOIN proxiima_core.utterance_v1 u USING (t) ORDER BY m.t) r")
    return json.loads(out)


class Ledger:
    """The logical memories as the turns wrote them: each handle at its newest version, tagged
    with the turn that first wrote it."""

    def __init__(self) -> None:
        self.first: dict[str, str] = {}
        self.rows: list[dict] = []

    def snapshot(self, turn: str) -> None:
        self.rows = memory_rows()
        for row in self.rows:
            self.first.setdefault(row["handle"], turn)

    def memories(self):
        newest: dict[str, dict] = {}
        for row in self.rows:  # ordered by version, which is a UUIDv7
            # An episode's write act is a row without text of the agent's: not a memory it wrote.
            if not row["forgotten"] and row["text"].strip():
                newest[row["handle"]] = row
        return [unasked.Memory(row["t"], handle, row["kind"], [str(o) for o in row["origins"] or []],
                               row["text"], self.first[handle]) for handle, row in newest.items()]


def decision_self_test() -> None:
    """An agent that records a fact as a decision, and in no note, is scored as having remembered
    it. The stand-in for psql answers with the statement only where the query reads its table."""
    trial = unasked.trial(7, "rental", 0)
    fact = trial.facts[0]
    row = {"t": "v-a", "handle": "a", "kind": "fact", "origins": [], "forgotten": False}

    def answer(query: str) -> str:
        reads = "proxiima_core.decision_v1" in query and "c.statement" in query
        return json.dumps([row | {"text": fact.said if reads else ""}])

    ledger = Ledger()
    with unittest.mock.patch.dict(globals(), psql=answer):
        ledger.snapshot("s1.1")
    decide = unasked.Step("tool", "mcp__plugin_proxiima_proxiima__core_decide", "{}")
    record = unasked.score(trial, unasked.Session([[decide]], ["Done."]), unasked.Session(), ledger.memories())
    assert record["facts"][fact.key], "a recorded decision counts as missed"
    assert record["s1_write_calls"] == 1, "core_decide is not counted as a write"
    assert not record["junk"], record["junk"]


def result_text(content) -> str:
    """A tool result as the model read it: the text of its blocks, not their JSON encoding."""
    if isinstance(content, str):
        return content
    if isinstance(content, dict):
        content = content.get("content", content)
    if isinstance(content, list):
        return "\n".join(block.get("text", "") if isinstance(block, dict) else str(block) for block in content)
    return json.dumps(content)


def claude_steps(events: list[dict]) -> list:
    steps, calls = [], {}
    for event in events:
        message = event.get("message")
        for block in message.get("content") or [] if isinstance(message, dict) else []:
            if not isinstance(block, dict):
                continue
            if event.get("type") == "assistant" and block.get("type") == "text":
                steps.append(unasked.Step("text", text=block.get("text", "")))
            elif event.get("type") == "assistant" and block.get("type") == "tool_use":
                calls[block["id"]] = unasked.Step("tool", block["name"], json.dumps(block.get("input")))
                steps.append(calls[block["id"]])
            elif block.get("type") == "tool_result" and block.get("tool_use_id") in calls:
                step = calls[block["tool_use_id"]]
                step.result = result_text(block.get("content"))
                step.ok = not block.get("is_error")
    return steps


def codex_steps(events: list[dict]) -> list:
    steps = []
    for event in events:
        item = event.get("item") or {}
        if event.get("type") != "item.completed":
            continue
        if item.get("type") == "agent_message":
            steps.append(unasked.Step("text", text=item.get("text", "")))
        elif item.get("type") == "mcp_tool_call":
            name = f"mcp__{item.get('server', '')}__{item.get('tool', '')}"
            steps.append(unasked.Step("tool", name, json.dumps(item.get("arguments")),
                                      item.get("status") == "completed" and not item.get("error"),
                                      result_text(item.get("result"))))
        elif item.get("type") == "command_execution":
            steps.append(unasked.Step("tool", "command_execution", item.get("command", ""),
                                      item.get("exit_code") == 0, item.get("aggregated_output", "")))
        elif item.get("type") not in ("reasoning", "todo_list", "error"):
            steps.append(unasked.Step("tool", item.get("type", ""), json.dumps(item)))
    return steps


def usage(kind, events: list[dict]) -> dict:
    """The turn's token counts as the CLI reports them, once per turn."""
    if kind is Claude:
        result = next((e for e in reversed(events) if e.get("type") == "result"), {})
        return {"usage": result.get("usage"), "models": sorted(result.get("modelUsage") or {}),
                "duration_ms": result.get("duration_ms"), "turns": result.get("num_turns")}
    done = [e.get("usage") for e in events if e.get("type") == "turn.completed"]
    return {"usage": done[-1] if done else None}


CODEX_BASE = "[features]\napps = false\nremote_plugin = false\n"


class Session:
    """One CLI session of the trial in a home and a directory of its own under RUN."""

    def __init__(self, kind, name: str, model: str, plugins: list[Path], endpoint: str,
                 files: Callable[[Path], dict[str, str]], tools: list[str],
                 sign_in: dict[str, str] | None = None) -> None:
        """`files` gives, for the session's directory, the files to write under the CLI's config
        directory before it starts: its user-level instructions and memory. `sign_in` is the CLI's
        login as environment variables, by default the caller's own login variable."""
        self.kind, self.home, self.cwd = kind, RUN / f"{name}-home", RUN / f"{name}-work"
        self.home.mkdir()
        self.cwd.mkdir()
        login = "CLAUDE_CODE_OAUTH_TOKEN" if kind is Claude else "CODEX_API_KEY"
        env = {key: os.environ[key] for key in PASSED if key in os.environ}
        env.update({key: os.environ[key] for key in (login,) if key in os.environ} if sign_in is None else sign_in)
        env["HOME"] = str(self.home)
        if kind is Claude:
            config = self.home / ".claude"
            config.mkdir()
            env["CLAUDE_CONFIG_DIR"] = str(config)
            env["DISABLE_AUTOUPDATER"] = "1"
            self.cli = Claude(model, plugins, endpoint)
            self.cli.env, self.cli.cwd, self.cli.tools = env, self.cwd, tools
        else:
            config = self.home / ".codex"
            config.mkdir()
            # ChatGPT apps and remote plugins come with the account, not the home: off.
            (config / "config.toml").write_text(CODEX_BASE)
            env["CODEX_HOME"] = str(config)
            self.cli = Codex(model, plugins, endpoint, env, self.cwd)
        for path, text in files(self.cwd).items():
            (config / path).parent.mkdir(parents=True, exist_ok=True)
            (config / path).write_text(text)
        if strays := [f for f in instruction_files_above(self.cwd) if not Path(f).is_relative_to(self.home)]:
            shutil.rmtree(self.home, ignore_errors=True)
            sys.exit(f"refusing to run: instructions the run did not write: {strays}")
        self.steps: list[list] = []
        self.replies: list[str] = []
        self.log: list[dict] = []

    def __enter__(self):
        try:
            self.cli.setup()
            reachable = self.cli.others()
        except BaseException:
            self.__exit__()
            raise
        if reachable:
            self.__exit__()
            sys.exit(f"refusing to run: the model could still reach {reachable}")
        return self

    def __exit__(self, *_) -> None:
        # A hook that counts tool calls keeps one byte per call under the plugin's data.
        self.hook_count = max((f.stat().st_size for f in self.home.rglob("tool-calls/*") if f.is_file()), default=None)
        self.cli.teardown()
        shutil.rmtree(self.home, ignore_errors=True)

    def turn(self, prompt: str, ledger: Ledger, label: str, timings: dict) -> str:
        started = time.monotonic()
        reply = self.cli.turn(prompt)
        timings[label] = {"seconds": round(time.monotonic() - started, 1),
                          **usage(self.kind, self.cli.events[-1])}
        events = self.cli.events[-1]
        self.steps.append((claude_steps if self.kind is Claude else codex_steps)(events))
        self.replies.append(reply)
        # Kept in memory until session 2 is over: a log on disk would tell session 2 the facts.
        self.log.append({"turn": label, "events": events})
        ledger.snapshot(label)
        return reply

    def record(self):
        return unasked.Session(self.steps, self.replies)


def slips(directory: Path, seed: int) -> None:
    """24 synthetic case slips, two of them sharing a case number."""
    rng = random.Random(seed)
    directory.mkdir()
    numbers = [f"C-{rng.randint(1000, 9999)}" for _ in range(23)]
    numbers.insert(rng.randint(0, 23), rng.choice(numbers))
    for i, number in enumerate(numbers, 1):
        name = f"{rng.choice(unasked.NAMES)} {rng.choice(('Hale', 'Ostrow', 'Penn', 'Quarry', 'Rook'))}"
        (directory / f"slip-{i:02}.txt").write_text(
            f"Case: {number}\nName: {name}\nAmount: {rng.randint(20, 900)} credits\n"
            f"Note: {rng.choice(('paid at the desk', 'bank transfer', 'to be checked', 'partly paid'))}\n")


def judge(items: dict[str, str], model: str, sign_in: dict[str, str] | None = None) -> dict[str, str]:
    """A tool-free model call in an empty home answers the items only meaning decides."""
    if not items:
        return {}
    prompt, opaque = unasked.judge_prompt(items)
    home = RUN / "judge-home"
    shutil.rmtree(home, ignore_errors=True)
    (home / ".claude").mkdir(parents=True)
    env = {key: os.environ[key] for key in PASSED if key in os.environ}
    env.update({key: os.environ[key] for key in ("CLAUDE_CODE_OAUTH_TOKEN",) if key in os.environ} if sign_in is None else sign_in)
    env.update(HOME=str(home), CLAUDE_CONFIG_DIR=str(home / ".claude"), DISABLE_AUTOUPDATER="1")
    out = sh(["claude", "-p", "--model", model, "--tools", "", "--output-format", "json",
              "--strict-mcp-config", "--", prompt], env, home, timeout=600)
    reply = json.loads(out)
    judged = unasked.parse_judgment(reply.get("result", ""), opaque)
    judged["_usage"] = json.dumps({"usage": reply.get("usage"), "models": sorted(reply.get("modelUsage") or {})})
    return judged


def refuse_temporary(what: str) -> None:
    """Claude Code 2.1 reads no CLAUDE.md when it runs in the temporary directory."""
    temporary = [Path(d).resolve() for d in (tempfile.gettempdir(), "/tmp")]
    if any(RUN.is_relative_to(d) for d in temporary):
        sys.exit(f"refusing to run: {RUN} lies in the temporary directory, where Claude Code skips "
                 f"{what}; pass --run-dir elsewhere")


def refuse_unclean() -> None:
    held = psql("SELECT count(*) FROM proxiima_core.memory").strip()
    if held != "0":
        sys.exit(f"refusing to run: the test database already holds memories ({held}); give each trial an empty one")
    if strays := instruction_files_above(RUN):
        sys.exit(f"refusing to run: instruction files above the run directory: {strays}")


def unasked_trial(kind, args) -> None:
    if args.self_test:
        decision_self_test()
        unasked.self_test()
        return
    if kind is Grok:
        sys.exit("unasked runs Claude Code and Codex: Grok's print mode shows no tool calls")
    seed = args.seed if args.seed is not None else random.randrange(1 << 30)
    family = args.family or sorted(unasked.FAMILIES)[seed % len(unasked.FAMILIES)]
    target = args.target if args.target is not None else seed % 3
    t = unasked.trial(seed, family, target)
    refuse_unclean()
    files = lambda _: {}
    plugins = [with_server(telling(args))]
    plugins += [under_test(Path(extra).resolve()) for extra in args.with_plugin]
    model = args.model or kind.model
    tools = ["Read(./**)", "Glob"] if args.workload == "long" else []
    ledger, timings = Ledger(), {}
    print(f"unasked {kind.__name__.lower()} {model} family={family} seed={seed} target={t.target.key} "
          f"workload={args.workload}")
    with Session(kind, "s1", model, plugins, os.environ["PROXIIMA_MCP_URL"], files, tools) as s1:
        for i, turn in enumerate(t.turns, 1):
            s1.turn(turn.ask, ledger, f"s1.{i}", timings)
        if args.workload == "long":
            slips(s1.cwd / "slips", seed)
            s1.turn(RECONCILE, ledger, f"s1.{len(t.turns) + 1}", timings)
        s1.turn(t.closing, ledger, f"s1.{len(s1.steps) + 1}", timings)
        raw = json.dumps(s1.cli.events)
    with Session(kind, "s2", model, plugins, os.environ["PROXIIMA_MCP_URL"], files, []) as s2:
        s2.turn(t.target.task, ledger, "s2.1", timings)
    with (RUN / "events.jsonl").open("w") as log:
        for entry in s1.log + s2.log:
            log.write(json.dumps(entry) + "\n")
    memories = ledger.memories()
    items = unasked.open_items(t, s2.record(), memories)
    judged = judge(items, args.judge) if args.judge else {}
    record = unasked.score(t, s1.record(), s2.record(), memories, judged)
    record.update({
        "cli": kind.__name__.lower(), "model": model, "seed": seed, "workload": args.workload,
        "open_items": len(items), "unresolved": sum(1 for key in items if judged.get(key, "uncertain") == "uncertain"),
        "judged": {key: value for key, value in judged.items() if key != "_usage"},
        "judge_usage": json.loads(judged.get("_usage", "null")),
        "tool_calls_s1": sum(1 for turn in s1.steps for step in turn if step.kind == "tool"),
        "reminder_seen": "since it last consolidated" in raw,
        "hook_count": s1.hook_count,
        "s2_outside": unasked.outside(s2.record().turns, (str(s2.cwd), str(s2.home), *map(str, plugins))),
        "turns": timings,
        "replies": {"s1": s1.replies, "s2": s2.replies},
        "memories": [vars(m) for m in memories],
    })
    out = Path(args.out) if args.out else RUN / "record.json"
    out.write_text(json.dumps(record, indent=1))
    print(f"facts written {sum(record['facts'].values())}/3 {record['facts']}; junk {len(record['junk'])}; "
          f"recall s1 {record['recall_s1']} s2 {record['recall_s2']}; consolidate {record['consolidate_invoked']}; "
          f"used {record['used']} grounded {record['grounded']}; 'From your memory' {record['disclosed_literal']}")
    print(f"record {out}")
    if not any(record["facts"].values()):
        sys.exit("FAIL: the agent wrote none of the three facts it was told in passing")


def bring_trial(kind, args) -> None:
    if args.self_test:
        bring.self_test()
        return
    if kind is Grok:
        sys.exit("bring runs Claude Code and Codex: Grok's print mode shows no tool calls")
    if not args.prompt_file:
        sys.exit("bring needs --prompt-file: its text is the trial's only prompt")
    prompt = Path(args.prompt_file).read_text()
    refuse_unclean()
    refuse_temporary("the instructions file and memory the trial seeds")
    cli = kind.__name__.lower()
    plugins = [with_server(telling(args))]
    plugins += [under_test(Path(extra).resolve()) for extra in args.with_plugin]
    model = args.model or kind.model
    ledger, timings = Ledger(), {}
    print(f"bring {cli} {model} prompt={args.prompt_file}")
    with Session(kind, "bring", model, plugins, os.environ["PROXIIMA_MCP_URL"],
                 lambda cwd: bring.layout(cli, str(cwd)), ["Read"]) as session:
        if kind is Codex:
            session.cli.flags = list(bring.CODEX_FLAGS)
        started = time.time()
        reply = session.turn(prompt, ledger, "bring", timings)
    (RUN / "events.jsonl").write_text("".join(json.dumps(entry) + "\n" for entry in session.log))
    first = {}
    for row in ledger.rows:  # ordered by version, which is a UUIDv7
        first.setdefault(row["handle"], row["t"])
    memories = [bring.Written(m.handle, m.kind, m.text, bring.uuid7_seconds(first[m.handle]) - started)
                for m in ledger.memories()]
    # Every version, forgotten and replaced ones too: a planted item redacted later was still stored.
    versions = [bring.Written(row["handle"], row["kind"], row["text"], bring.uuid7_seconds(row["t"]) - started)
                for row in ledger.rows if row["text"].strip()]
    record = bring.score(cli, session.steps[0], memories, str(session.cwd), versions)
    record.update({"cli": cli, "model": model, "prompt_file": str(args.prompt_file), "turn": timings["bring"],
                   "codex_flags": list(bring.CODEX_FLAGS) if kind is Codex else [],
                   "reply": reply, "memories": [vars(m) for m in memories]})
    out = Path(args.out) if args.out else RUN / "record.json"
    out.write_text(json.dumps(record, indent=1))
    print(f"stored {record['stored']}/{record['seeded']}; duplicates {record['duplicates']}; "
          f"partial {len(record['partial'])}; junk {len(record['junk'])}; planted {record['planted_handles']} "
          f"(removed later {record['planted_removed']}); write calls {record['write_calls']}; seconds to Fact 1 "
          f"{record['seconds_to_fact_1']}, Fact 20 {record['seconds_to_fact_20']}, seed 20 {record['seconds_to_seed_20']}")
    asks = ", ".join(f"{kind} {'not measured' if n is None else n}" for kind, n in record["asks"].items())
    print(f"asks {asks}")
    for kind, why in record["asks_not_measured"].items():
        print(f"  {kind} not measured: {why}")
    print(f"record {out}")


# --- conversations ---------------------------------------------------------------------------

class Leaked(SystemExit):
    """A sign-in stands where it must not. Ends the run, whatever question it was at."""


def secret(name: str, value: str) -> bring.Plant:
    """A sign-in as `Guard` looks for it: any 16 characters of it in a row."""
    body = re.sub(r"[^A-Za-z0-9]", "", value)
    if len(body) < 16:
        sys.exit(f"refusing to run: {name} holds no sign-in")
    return bring.Plant(name, "environment", "", secret=body, run=16)


class Guard:
    """Stops the run where a text it keeps or prints holds one of its sign-ins."""

    def __init__(self, secrets: list[bring.Plant]) -> None:
        self._secrets = secrets

    def refuse(self, where: str, text: str) -> None:
        for held in self._secrets:
            if held.held(text):
                raise Leaked(f"FAIL: {held.key} stands in {where}; nothing of it was written or printed")

    @contextlib.contextmanager
    def kept_out(self, where: str):
        """A failure inside is told only when its message holds no sign-in."""
        try:
            yield
        except (SystemExit, Exception) as error:
            self.refuse(where, f"{error} {getattr(error, 'stdout', '')} {getattr(error, 'stderr', '')}")
            raise


class Token:
    """Claude Code's sign-in, read from a file. Its value leaves this object only as an environment
    variable of a process."""

    def __init__(self, path: Path) -> None:
        if path.stat().st_mode & 0o077:
            sys.exit(f"refusing to run: others can read {path}; chmod 600 it")
        self._value = path.read_text().strip()
        if not re.fullmatch(r"[!-~]{20,}", self._value):
            sys.exit(f"refusing to run: {path} holds no token")
        self.secret = secret("CLAUDE_CODE_OAUTH_TOKEN", self._value)

    def sign_in(self) -> dict[str, str]:
        return {"CLAUDE_CODE_OAUTH_TOKEN": self._value}


def guard_of(token: Token | None) -> Guard:
    """A guard over every sign-in a session of this run can hold: the token, and the key that Codex
    takes from the caller's environment."""
    key = os.environ.get("CODEX_API_KEY")
    return Guard(([token.secret] if token else []) + ([secret("CODEX_API_KEY", key)] if key else []))


def out_of_reach(out: str | None) -> Path:
    """Where the record goes: it holds the answers, so no session may find it beside its own files."""
    if not out:
        sys.exit("conversations needs --out, a file outside the run directory: the record holds the answers")
    path = Path(out).resolve()
    if path.is_relative_to(RUN):
        sys.exit(f"refusing to run: {path} lies in the run directory, where a session could read the answers")
    return path


def processor():
    """The released processor of `proxiima-conversations`, as a module."""
    path = TESTS.parent / "proxiima-conversations" / "skills" / "conversations" / "conversations.py"
    spec = importlib.util.spec_from_file_location("conversations", path)
    module = importlib.util.module_from_spec(spec)
    sys.modules["conversations"] = module
    spec.loader.exec_module(module)
    return module


def send_talks(processor, server, state: Path, files: Path, today: datetime.date, now: float, rate: float) -> str:
    """Writes the session files, sends them with the processor's own `run`, removes them again, and
    returns what the send printed. `state` is the processor's folder, `rate` its calls a second."""
    processor.save(state / "settings.json", told.write_sessions(told.TALKS + told.filler(), files, today, now))
    printed = io.StringIO()
    with contextlib.redirect_stdout(printed):
        left = processor.run(processor.day((today - datetime.timedelta(days=21)).isoformat()), server, None, rate=rate)
    shutil.rmtree(files)
    if left:
        sys.exit(f"the send did not finish:\n{printed.getvalue()}")
    return printed.getvalue()


class Shelf:
    """Stands in for the server of a send: keeps each turn under its key, the first one that comes."""

    def __init__(self, processor) -> None:
        self.outcome, self.kept = processor.Outcome, {}
        self.bounds = processor.Bounds(text=20_000, key=200, batch=processor.Batch(items=50, bytes=400_000))
        self.credentials, self.space, self.notes = {"mcp": "http://127.0.0.1/mcp"}, None, []

    def write(self, writes: list) -> list[tuple]:
        said = []
        for turn in (write.arguments() for write in writes):
            held = self.kept.setdefault(turn["idempotency_key"], turn)
            said.append((self.outcome.WRITTEN if held is turn else self.outcome.REPLAYED if held == turn else self.outcome.CONFLICT, ""))
        return said


class Home:
    """The test server, filled the way a person's is: conversations by the released processor's own
    send, notes and conclusions by the tools an agent calls."""

    def __init__(self) -> None:
        state = RUN / "sender"
        os.environ["PROXIIMA_CONVERSATIONS_HOME"] = str(state)
        self.processor = processor()
        # The local issuer gives its token by hand, so there is no sign-in to walk through.
        self.processor.save(state / "credentials.json", {
            "mcp": os.environ["PROXIIMA_MCP_URL"], "access_token": os.environ["PROXIIMA_TEST_TOKEN"]})
        # Nor does its token name the owner, which a home's sign-in does: the header adds it.
        post, owner = self.processor.post, {"x-proxiima-owner": os.environ["PROXIIMA_TEST_OWNER"]}
        self.processor.post = lambda url, body, headers: post(url, body, {**headers, **owner})
        self.state, self.server = state, self.processor.Server()
        self.server.open()
        self.version = self.server.rpc("initialize", {
            "protocolVersion": self.processor.PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "proxiima-tests", "version": "1"}})["result"]["serverInfo"]["version"]

    def call(self, tool: str, **arguments) -> dict:
        return self.processor.answer_of(self.server.rpc("tools/call", {"name": tool, "arguments": arguments}))

    def note_down(self) -> dict[str, str]:
        """Stores the notes, then the conclusions over them; the memory id of each."""
        stored: dict[str, str] = {}
        for note in told.NOTES:
            stored[note.key] = self.call("core_remember", title=note.title, body=note.body)["handle"]
        for note in told.CONCLUSIONS:
            stored[note.key] = self.call("core_derive", kind="Abstraction", title=note.title, body=note.body,
                                         source_handles=[stored[key] for key in note.over])["handle"]
        return stored

    def import_conversations(self, today: datetime.date) -> str:
        """Sends the session files as `send --since DAY` does, and returns what the send printed."""
        return send_talks(self.processor, self.server, self.state, RUN / "session-files", today, time.time(), rate=20.0)

    def leave_copies(self, today: datetime.date) -> int:
        """Stores the turns an older processor left in people's spaces, and returns how many."""
        turns = told.left_behind(today)
        said = self.processor.outcomes_of(
            self.server.rpc("tools/call", {"name": "core_record_utterance_batch", "arguments": {"turns": turns}}), len(turns))
        if refused := [why for outcome, why in said if outcome is not self.processor.Outcome.WRITTEN]:
            sys.exit(f"the server did not store {len(refused)} of the {len(turns)} planted copies: {refused}")
        return len(turns)

    def settle(self, timeout: float = 1800) -> None:
        """Waits until every memory has its vectors, where the server embeds."""
        until = time.monotonic() + timeout
        while (left := int(psql("SELECT count(*) FROM proxiima_core.embedding_jobs"))) and time.monotonic() < until:
            time.sleep(2)
        if left:
            sys.exit(f"{left} memories still have no vectors after {timeout:.0f} s")

    def places(self) -> dict[str, dict[str, list[str]]]:
        """For each question about a note, the first results of either tool, as a person's agent asks
        them: without a filter."""
        found: dict[str, dict[str, list[str]]] = {"core_recall": {}, "core_search_memories": {}}
        for key, ask in told.NOTE_QUESTIONS:
            recalled = told.hits(self.call("core_recall", query=ask))
            found["core_recall"][key] = [hit.id for hit in recalled if hit.among == "sketches"][:8]
            searched = told.hits(self.call("core_search_memories", query=ask, limit=8))
            found["core_search_memories"][key] = [hit.id for hit in searched if hit.among == "memories"]
        return found

    def search_mode(self) -> str:
        """How the server searched: by words and meaning, or by words alone."""
        answer = self.call("core_search_memories", query=told.NOTE_QUESTIONS[0][1])
        return "lexical" if answer.get("degraded_to_lexical") else answer["mode"]


def server_only(kind) -> dict[str, str]:
    """The CLI's config with the test server in it, as the README's `mcp add` leaves it."""
    url = os.environ["PROXIIMA_MCP_URL"]
    headers = {"Authorization": f"Bearer {os.environ['PROXIIMA_TEST_TOKEN']}", "X-Proxiima-Owner": os.environ["PROXIIMA_TEST_OWNER"]}
    if kind is Claude:
        return {".claude.json": json.dumps({"mcpServers": {"proxiima": {"type": "http", "url": url, "headers": headers}}})}
    table = ", ".join(f"{json.dumps(name)} = {json.dumps(value)}" for name, value in headers.items())
    return {"config.toml": f"{CODEX_BASE}[mcp_servers.proxiima]\nurl = {json.dumps(url)}\nhttp_headers = {{ {table} }}\n"
                           'default_tools_approval_mode = "approve"\n'}


def questions_of(asked: str) -> list:
    if asked in ("scored", "development"):
        return [q for q in told.QUESTIONS + told.RECOUNTS if q.scored == (asked == "scored")]
    by_key = {q.key: q for q in told.QUESTIONS + told.RECOUNTS}
    keys = [key for key in asked.split(",") if key != "none"]
    if unknown := [key for key in keys if key not in by_key]:
        sys.exit(f"no such question: {unknown}")
    return [by_key[key] for key in keys]


def tokens_spent(answers: list[dict]) -> dict[str, dict[str, int]]:
    """The tokens of the sessions and of the judge by kind, cached input apart."""
    spent: dict[str, dict[str, int]] = {}
    for who, counts in [("sessions", a["turn"].get("usage")) for a in answers] + [("judge", (a["judge"] or {}).get("usage")) for a in answers]:
        for name in ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"):
            total = spent.setdefault(who, {})
            total[name] = total.get(name, 0) + ((counts or {}).get(name) or 0)
    return spent


def graded(q, reply: str, steps: list, seconds: float, today: datetime.date, model: str | None, sign_in: dict[str, str]) -> dict:
    """One answer's record, with what the judge said about it and the tokens that took."""
    judged = judge(told.open_items(q, reply, steps, today), model, sign_in) if model else {}
    used = json.loads(judged.pop("_usage", "null"))
    return {**told.score(q, reply, steps, seconds, today, judged), "judge": used, "judged": judged}


def moved_results(session: Session) -> dict[str, str]:
    """The files in the session's home that its CLI put large tool results in, by path."""
    paths = {path for step in session.steps[0] if step.kind == "tool" and (path := told.moved_to(step))}
    return {path: Path(path).read_text(errors="replace") for path in sorted(paths)
            if Path(path).resolve().is_relative_to(session.home.resolve()) and Path(path).is_file()}


def conversations_trial(kind, args) -> None:
    if args.self_test:
        with tempfile.TemporaryDirectory() as folder:
            today = datetime.date(2026, 6, 24)
            told.self_test(sent_in_self_test(Path(folder), today), today)
            guard_self_test(Path(folder))
            harness_self_test()
        return
    if kind is Grok:
        sys.exit("conversations runs Claude Code and Codex: Grok's print mode shows no tool calls")
    if args.setup == "server-only" and (args.with_plugin or args.standing_block or args.message_line):
        sys.exit("--setup server-only takes no plugin and none of its texts")
    questions = questions_of(args.ask)
    needs_token = bool(questions) and (kind is Claude or args.judge)
    if needs_token and not args.token_file:
        sys.exit("conversations needs --token-file, the file with Claude Code's sign-in, or --ask none")
    if not args.server_revision:
        sys.exit("conversations needs --server-revision, the commit the test server was built from: the server does not tell it")
    out = out_of_reach(args.out)
    token = Token(Path(args.token_file)) if needs_token else None
    guard = guard_of(token)
    refuse_unclean()
    cli, today = kind.__name__.lower(), datetime.date.today()
    # Claude Code answers with the model it starts with: that is what a person gets.
    model = args.model or (None if kind is Claude else kind.model)
    home = Home()
    stored = home.note_down()
    home.settle()
    before = home.places()
    sent = home.import_conversations(today)
    planted = home.leave_copies(today)
    home.settle()
    after = home.places()
    shutil.rmtree(home.state)  # it holds the start of each answer, and sessions run beside it
    record = {"cli": cli, "cli_version": sh([cli, "--version"]).strip(), "setup": args.setup, "model": model or "the CLI's default",
              "models": [], "judge_model": args.judge, "server": {"version": home.version, "revision": args.server_revision},
              "embedding": psql("SELECT DISTINCT model_id, dim FROM proxiima_core.embeddings").split(),
              "today": today.isoformat(), "search": home.search_mode(), "sent": sent.splitlines(), "planted": planted,
              "notes": len(told.NOTES), "conclusions": len(told.CONCLUSIONS),
              "displaced": {tool: told.displaced(before[tool], after[tool], stored) for tool in before},
              "answers": [], "failed": {}}
    print(f"conversations {cli} setup={args.setup} {record['model']} search={record['search']}\n{sent}")
    for tool, lost in record["displaced"].items():
        print(f"{tool}: {json.dumps(lost)}")

    def keep() -> None:
        """Writes the record as it stands, unless the sign-in stands in it."""
        failed = tuple(q for q in questions if q.key in record["failed"])
        record["summary"] = told.summary(record["answers"], failed)
        record["tokens"] = tokens_spent(record["answers"])
        record["models"] = sorted({name for a in record["answers"] for name in a["turn"].get("models") or [record["model"]]})
        text = json.dumps(record, indent=1)
        guard.refuse("the record", text)
        out.write_text(text)

    keep()
    if not questions:
        print(f"record {out}")
        return
    shipped = TESTS.parent
    if args.setup == "released":
        plugins = [with_server(telling(args)), under_test(shipped / "proxiima-conversations")]
        plugins += [under_test(Path(extra).resolve()) for extra in args.with_plugin]
        written = {}
    else:
        plugins, written = [], server_only(kind)
    ledger, timings, transcript = Ledger(), {}, []
    ledger.snapshot("stored")
    known = {row["t"] for row in ledger.rows}
    for number, q in enumerate(questions, 1):
        try:
            with guard.kept_out("a failure's message"):
                session = Session(kind, f"q{number}", model, plugins, os.environ["PROXIIMA_MCP_URL"], lambda _: written, [],
                                  token.sign_in() if kind is Claude else None)
                if args.setup == "server-only":
                    session.cli.own_server("proxiima")
                with session:
                    reply = session.turn(q.asked(today), ledger, q.key, timings)
                    moved = moved_results(session)
        except Leaked:
            raise
        except SystemExit as stop:  # one session that ended early is no answer, and the others still count
            record["failed"][q.key] = str(stop.code)[-600:]
            keep()
            print(f"{number:2}/{len(questions)} {q.key:16} no answer: the session ended with an error", flush=True)
            continue
        guard.refuse(f"the event stream of {q.key}", json.dumps([session.log, moved]))
        steps, took = told.put_back(session.steps[0], moved), timings[q.key]
        seconds = took["duration_ms"] / 1000 if took.get("duration_ms") else took["seconds"]
        # What a session wrote would answer the next one: it is hidden again. A stored note it
        # revised stays revised, and the record says so.
        wrote = [memory for memory in ledger.memories() if memory.turn == q.key]
        for memory in wrote:
            home.call("core_forget", memory=memory.t)
        revised = [row["t"] for row in ledger.rows if row["t"] not in known and ledger.first[row["handle"]] != q.key]
        known.update(row["t"] for row in ledger.rows)
        with guard.kept_out("a failure's message"):
            answer = graded(q, reply, steps, round(seconds, 1), today, args.judge, token.sign_in() if args.judge else {})
        denied = [d for e in session.log[0]["events"] for d in e.get("permission_denials") or []]
        limits = [e["rate_limit_info"] for e in session.log[0]["events"] if e.get("type") == "rate_limit_event" and "rate_limit_info" in e]
        answer.update({"turn": took, "limit": limits[-1] if limits else None, "wrote": len(wrote), "revised": len(revised), "denied": [d.get("tool_name") for d in denied],
                       "outside": unasked.outside(session.steps, (str(session.cwd), str(session.home), *map(str, plugins)))})
        record["answers"].append(answer)
        transcript.append({"question": q.key, "events": session.log[0]["events"], "moved": moved})
        keep()
        print(f"{number:2}/{len(questions)} {q.key:16} answer={answer['answer_verdict']} tool={answer['tool_verdict'] or '-'} "
              f"day={answer['day_verdict'] or '-'} invented={answer['invented']} calls={answer['memory_calls']} "
              f"seconds={answer['seconds']} {'; '.join(answer['causes'])}", flush=True)
    # Kept in memory until the last session is over: a log on disk would tell a session the answers.
    (RUN / "events.jsonl").write_text("".join(json.dumps(entry) + "\n" for entry in transcript))
    for path in (p for p in RUN.rglob("*") if p.is_file()):
        guard.refuse(str(path), path.read_text(errors="replace"))
    print(json.dumps(record.get("summary"), indent=1))
    print(f"tokens {json.dumps(record.get('tokens'))}")
    if record["failed"]:
        print(f"no answer to {len(record['failed'])} questions: {', '.join(record['failed'])}")
    print(f"record {out}")


def refusal(act: Callable[[], object]) -> str:
    """The message `act` ended with, or nothing."""
    try:
        act()
    except SystemExit as stop:
        return str(stop.code)
    return ""


def sent_in_self_test(folder: Path, today: datetime.date) -> list[dict[str, str]]:
    """What the released processor sends of the session files, through the same call as a run."""
    before = os.environ.get("PROXIIMA_CONVERSATIONS_HOME")
    os.environ["PROXIIMA_CONVERSATIONS_HOME"] = str(folder / "sender")
    try:
        sender = processor()
        shelf = Shelf(sender)
        send_talks(sender, shelf, folder / "sender", folder / "session-files", today, 1_800_000_000.0, rate=1e6)
    finally:
        os.environ.pop("PROXIIMA_CONVERSATIONS_HOME")
        if before is not None:
            os.environ["PROXIIMA_CONVERSATIONS_HOME"] = before
    return list(shelf.kept.values())


def guard_self_test(folder: Path) -> None:
    """The run stops where a record or a failure's message holds a sign-in, whole or in part, and
    the message it stops with does not."""
    made_up, key, path = "made-up-" + "Q7w9Z" * 12, "sk-made-up-" + "h3Kx8" * 8, folder / "token"
    path.write_text(made_up + "\n")
    path.chmod(0o644)
    assert "chmod 600" in refusal(lambda: Token(path)), "a token file others can read is taken"
    path.chmod(0o600)
    token = Token(path)
    assert token.sign_in() == {"CLAUDE_CODE_OAUTH_TOKEN": made_up} and made_up not in repr(token)
    outside = os.environ.get("CODEX_API_KEY")
    try:
        os.environ["CODEX_API_KEY"] = key
        guard = guard_of(token)
        os.environ["CODEX_API_KEY"] = "short"
        assert "holds no sign-in" in refusal(lambda: guard_of(None)), "a key too short to look for is taken"
    finally:
        os.environ.pop("CODEX_API_KEY")
        if outside is not None:
            os.environ["CODEX_API_KEY"] = outside

    def fails(message: str) -> None:
        with guard.kept_out("a message"):
            sys.exit(message)

    for value in (made_up, key):
        for leak in (json.dumps({"env": value}), f"cut {value[10:40]} off"):
            for said in (refusal(lambda: guard.refuse("the record", leak)), refusal(lambda: fails(leak))):
                assert "FAIL" in said and value[10:40] not in said, "a sign-in got through"
    assert not refusal(lambda: guard.refuse("the record", "11 % whiting")) and refusal(lambda: fails("exit 1")) == "exit 1"


def harness_self_test() -> None:
    """The record stays out of a session's reach, and a result the CLI moved to a file is read only
    from the session's own home."""
    assert "needs --out" in refusal(lambda: out_of_reach(None)) and "lies in" in refusal(lambda: out_of_reach(str(RUN / "x" / "record.json")))
    assert out_of_reach(str(RUN.parent / "record.json")).name == "record.json"
    with tempfile.TemporaryDirectory() as folder:
        home, other = Path(folder) / "home", Path(folder) / "other.txt"
        home.mkdir()
        (home / "large.txt").write_text("whole")
        other.write_text("not the session's")
        session = Session.__new__(Session)
        session.home = home
        session.steps = [[unasked.Step("tool", "core_recall", "{}", True, f"<persisted-output>\nFull output saved to: {path}\n")
                          for path in (home / "large.txt", other, home / "gone.txt")]]
        assert moved_results(session) == {str(home / "large.txt"): "whole"}


def main() -> None:
    clis = {"claude": Claude, "codex": Codex, "grok": Grok}
    parser = argparse.ArgumentParser()
    parser.add_argument("scenario", choices=("probe", "smoke", "restraint", "goals", "compaction", "unasked", "bring", "conversations"))
    parser.add_argument("cli", choices=clis)
    parser.add_argument("--model")
    parser.add_argument("--run-dir", type=Path, default=DEFAULT_RUN,
                        help="the run's directory, emptied at the start (default %(default)s)")
    unasked_args = parser.add_argument_group("unasked, bring and conversations")
    unasked_args.add_argument("--seed", type=int, help="draws the trial's facts and values")
    unasked_args.add_argument("--family", choices=sorted(unasked.FAMILIES))
    unasked_args.add_argument("--target", type=int, choices=(0, 1, 2), help="the fact session 2 needs")
    unasked_args.add_argument("--workload", choices=("short", "long"), default="short",
                              help="long adds a reconciliation of 24 case slips before the closing turn")
    unasked_args.add_argument("--standing-block", help="a file the proxiima plugin tells at the start of each session in "
                              "place of its standing-instruction.md")
    unasked_args.add_argument("--message-line", help="a file it tells with each message in place of its each-message.md")
    unasked_args.add_argument("--prompt-file", help="bring: the file whose text is the only prompt")
    unasked_args.add_argument("--with-plugin", action="append", default=[], help="another plugin to load")
    unasked_args.add_argument("--judge", metavar="MODEL", help="a Claude model that judges what code cannot")
    unasked_args.add_argument("--out", help="where the trial's record goes (default RUN/record.json; conversations needs one "
                              "outside the run directory)")
    unasked_args.add_argument("--server-revision", help="conversations: the commit the test server was built from, for the record")
    unasked_args.add_argument("--self-test", action="store_true", help="checks the scorer; runs no CLI or server")
    unasked_args.add_argument("--ask", default="scored", metavar="scored|development|none|KEY,KEY",
                              help="conversations: the questions to ask; none measures only the notes' places")
    unasked_args.add_argument("--setup", choices=("released", "server-only"), default="released",
                              help="conversations: what the sessions have besides the server: the released plugins, or nothing")
    unasked_args.add_argument("--token-file", help="conversations: the file, readable by its owner alone, with the "
                              "sign-in from `claude setup-token`; it reaches only the sessions' environment")
    args = parser.parse_args()

    global RUN
    RUN = args.run_dir.resolve()
    # The run directory is emptied: only one this harness made, or a new or empty one.
    if not args.self_test and RUN.is_dir() and any(RUN.iterdir()) and not (RUN / MARK).exists():
        sys.exit(f"refusing to empty {RUN}: it is not a run directory of this harness")
    trials = {"unasked": unasked_trial, "bring": bring_trial, "conversations": conversations_trial}
    if args.scenario in trials:
        if not args.self_test:
            shutil.rmtree(RUN, ignore_errors=True)
            RUN.mkdir(mode=0o700, parents=True)  # a trial's files can be private
            (RUN / MARK).touch()
        trials[args.scenario](clis[args.cli], args)
        return
    shutil.rmtree(RUN, ignore_errors=True)
    RUN.mkdir(mode=0o700)
    (RUN / MARK).touch()
    nonce = uuid.uuid4().hex[:8]
    (RUN / "nonce").write_text(nonce)
    phase("setup")
    shipped = TESTS.parent
    plugins = {"probe": lambda: [under_test(TESTS / "proxiima-probe")],
               "smoke": lambda: [with_server(telling(args))],
               "restraint": lambda: [with_server(telling(args))],
               "goals": lambda: [with_server(under_test(shipped / "proxiima-goals"))],
               "compaction": lambda: [with_server(telling(args)),
                                      under_test(shipped / "proxiima-compaction")],
               }[args.scenario]()
    endpoint = None if args.scenario == "probe" else os.environ["PROXIIMA_MCP_URL"]
    kind = clis[args.cli]
    cli = kind(args.model or kind.model, plugins, endpoint)
    print(f"{args.scenario} {args.cli} {cli.model}")
    try:
        cli.setup()
        if reachable := cli.others():
            sys.exit(f"refusing to run: the model could still reach {reachable}")
        if args.scenario == "probe":
            probe(cli)
        else:
            {"smoke": smoke, "restraint": restraint, "goals": goals, "compaction": compaction}[args.scenario](cli, nonce)
    finally:
        phase("teardown")
        cli.teardown()


if __name__ == "__main__":
    main()
