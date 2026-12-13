#!/usr/bin/env python3
"""Check candidate Upgrade footers and exercise release-note rendering.

`--keep-upgrade-paragraphs` is the commit preprocessor cliff.toml runs: it
reads a commit message on stdin and writes it back with every Upgrade
paragraph kept whole.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
CONFIG = ROOT / "cliff.toml"


def git_env(repo: Path) -> dict[str, str]:
    """The environment for a git call in `repo`.

    Inside a git hook GIT_DIR and its siblings locate the caller's
    repository, so a call in any other repository drops every variable git
    itself names as repository-local.
    """
    env = os.environ.copy()
    if repo != ROOT:
        local = subprocess.run(["git", "rev-parse", "--local-env-vars"],
                               text=True, capture_output=True, check=True).stdout.split()
        for name in local:
            env.pop(name, None)
    return env


def cliff(*arguments: str, candidate: bool = False, config: Path = CONFIG, repo: Path = ROOT) -> str:
    env = git_env(repo)
    if candidate:
        env["GIT_CLIFF__GIT__PROTECT_BREAKING_COMMITS"] = "true"
        env["GIT_CLIFF__GIT__FILTER_COMMITS"] = "false"
    return subprocess.run(
        ["git", "cliff", "--offline", "--config", str(config), *arguments],
        cwd=repo, env=env, text=True, capture_output=True, check=True,
    ).stdout


def written_message(commit: dict) -> str:
    # Cliff's context carries the message it parsed, after the preprocessors.
    # A footer value is not that text: an empty `Upgrade:` takes the next line
    # as its continuation.
    raw = commit.get("raw_message")
    if raw:
        return raw
    shown = subprocess.run(
        ["git", "show", "-s", "--format=%B", commit["id"]],
        cwd=ROOT, text=True, capture_output=True, check=True,
    )
    return keep_upgrade_paragraphs(shown.stdout)


def starts_trailer(line: str) -> bool:
    # Any line that starts `word:` (not `word::`) or `word #` reads as a
    # trailer, so in prose such a line also ends an Upgrade paragraph. Treat
    # scheme:// as a URI, including host-defined schemes. Resolve ambiguous
    # //host values in favor of Upgrade and Reviewed-on trailers.
    if re.match(r"[A-Za-z][A-Za-z0-9+.-]*://", line):
        return line.lower().startswith(("upgrade:", "reviewed-on:"))
    return re.match(r"(?:[\w-]+|BREAKING CHANGE)(?::(?!:)| #)", line) is not None


def keep_upgrade_paragraphs(message: str) -> str:
    # git-cliff's footer parser starts a new footer at any `word:` line, so an
    # unindented `Type::Variant` would cut the note. An Upgrade paragraph runs
    # to the next blank line or trailer; indenting its other lines keeps them.
    lines, inside = [], False
    for line in message.split("\n"):
        if not line.strip():
            inside = False
        elif starts_trailer(line):
            inside = re.match(r"Upgrade(?::(?!:)| #)", line) is not None
        elif inside and not line[0].isspace():
            line = "  " + line
        lines.append(line)
    return "\n".join(lines)


def upgrade_error(commit: dict) -> str | None:
    footers = commit["footers"]
    if not any(item["token"] == "Upgrade" for item in footers):
        return "breaking commit requires one nonempty Upgrade: footer"

    message = written_message(commit)
    # A blank line starts an independent paragraph. A literal Upgrade:
    # immediately after a heading can instead be that heading's value.
    standalone = {m.end() for m in re.finditer(r"\n[^\S\n]*\n(?=Upgrade(?::(?!:)| #))", message)}
    # Match the complete parsed block from the end so quotations in a
    # squash cannot stand in for a different footer.
    end = len(message)
    for item in reversed(footers):
        header = re.escape(item["token"] + item["separator"])
        value = item["value"].strip()
        pattern = re.compile(rf"^{header}(\s*){re.escape(value)}\s*\Z", re.MULTILINE)
        written = pattern.search(message, 0, end)
        if not written:
            return "cannot match the parsed footers to the written message"
        end = written.start()
        if item["token"] != "Upgrade":
            continue
        standalone.discard(end)
        if not value or "\n" in written.group(1):
            return "breaking commit has an empty Upgrade: footer"
    if standalone:
        start = min(standalone)
        line = message[start:].partition("\n")[0]
        number = message.count("\n", 0, start) + 1
        return (f"Upgrade: footer missing at line {number} ({line!r}). "
                "Check for an empty heading before the note.")
    return None


def breaking(message: str) -> bool:
    # What the conventional parser reads as breaking: a `type(scope)!:`
    # subject or a BREAKING CHANGE footer. A footer line quoted mid-body also
    # counts here; that commit is refused only if git-cliff dropped it.
    return (re.match(r"[^\s(:!]+(?:\([^()\n]*\))?!:", message) is not None
            or re.search(r"^BREAKING[ -]CHANGE(?::| #)", message, re.MULTILINE) is not None)


def squash_message(commit_range: str, title: str, repo: Path = ROOT) -> list[str]:
    """The squash GitHub writes for the range under a PR title, if it writes one.

    One commit squashes to its own message, already in the range. More than
    one: the PR title, then each commit message as a `* ` bullet.
    """
    def git(*arguments: str) -> str:
        return subprocess.run(["git", *arguments, commit_range, "--"], cwd=repo, env=git_env(repo),
                              text=True, capture_output=True, check=True).stdout
    if int(git("rev-list", "--count")) < 2:
        return []
    return [(f"{title}\n\n" + git("log", "--reverse", "--format=* %B")).rstrip("\n")]


def squash_breaking(message: str, config: Path = CONFIG, repo: Path = ROOT) -> bool:
    """Whether the release parser reads this squash as breaking.

    A `!` title or a `BREAKING CHANGE:` footer in a bullet makes it so; a `!`
    inside a bullet does not, and an unconventional title drops it.
    """
    context = json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", message,
                               candidate=True, config=config, repo=repo))
    return any(commit["breaking"] for release in context for commit in release["commits"])


def range_failures(commit_range: str, squashes: list[str], config: Path = CONFIG,
                   repo: Path = ROOT) -> list[str]:
    """Check every breaking commit in the range and every modelled squash.

    git-cliff skips a commit whose preprocessor fails, warns, and exits 0, so
    each breaking commit `git log` lists must also be in the context.
    The candidate settings keep every breaking commit a parser would skip.
    A range with a breaking commit needs a breaking squash, since a squash
    under a title without `!` would drop the break from the release note.
    """
    arguments = ["--context"]
    for message in squashes:
        arguments += ["--with-commit", message]
    context = json.loads(cliff(*arguments, "--", commit_range, candidate=True, config=config, repo=repo))
    failures = validate(context)
    listed = [commit for release in context for commit in release["commits"]]
    ids = {commit["id"] for commit in listed}
    log = subprocess.run(
        ["git", "log", "-z", "--format=%H%n%B", commit_range, "--"],
        cwd=repo, env=git_env(repo), text=True, capture_output=True, check=True,
    ).stdout
    missing = ("breaking commit dropped from git-cliff's context "
               "(unconventional subject, or a commit preprocessor failed)")
    for entry in filter(None, log.split("\0")):
        sha, _, message = entry.partition("\n")
        if breaking(message) and sha not in ids:
            failures.append(f"{sha[:7]} {message.partition(chr(10))[0]}: {missing}")
    # A --with-commit message enters the context without an id.
    injected = sum(commit["id"] == "" for commit in listed)
    for message in [message for message in squashes if breaking(message)][injected:]:
        failures.append(f"--with-commit {message.partition(chr(10))[0]}: {missing}")
    # `Proxiima.Repository.squashAccepted` and `Proxiima.Repository.breaking_range_requires_breaking_squash`.
    if any(commit["id"] and commit["breaking"] for commit in listed):
        for message in squashes:
            if not squash_breaking(message, config=config, repo=repo):
                failures.append(f"squash {message.partition(chr(10))[0]}: a breaking commit in the range "
                                "loses its break in this squash; mark the PR title breaking with `!`")
    return failures


# `Proxiima.Repository.renderUpgrade` and `Proxiima.Repository.breaking_upgrade_requires_complete_notes`.
def validate(releases: list[dict]) -> list[str]:
    failures = []
    for release in releases:
        for commit in release["commits"]:
            if not commit["breaking"]:
                continue
            if error := upgrade_error(commit):
                failures.append(f'{commit["id"][:7] or "--with-commit"} {commit["message"]}: {error}')
    return failures


def self_test() -> None:
    # Custom messages enter the real parser and Tera template without changing
    # Git history. Unique markers distinguish fixture text from repository notes.
    messages = [
        "feat(core)!: fixture break\n\nUpgrade: upgrade-fixture-retire-resource.\n continuation-line-kept.",
        "feat(core): fixture addition\n\nUpgrade: upgrade-fixture-nonbreaking-hidden.",
        "fix(core): fixture fix",
        "feat(core)!: fixture two notes\n\n"
        "Upgrade: upgrade-fixture-two-first.\n"
        "Upgrade: upgrade-fixture-two-second.",
        # GitHub's squash: a blank line between bullet bodies, each body's
        # trailers before that blank line, then the dash tail.
        "feat(core)!: fixture squash\n\n"
        "* feat(core)!: fixture first note\n\n"
        "The first bullet body.\n\n"
        "Upgrade: upgrade-fixture-squash-first.\n\n"
        "Co-Authored-By: Author <author@example.com>\n\n"
        "* fix(core)!: fixture second note\n\n"
        "The second bullet body.\n\n"
        "Upgrade: upgrade-fixture-squash-second.\n\n"
        "Co-Authored-By: Author <author@example.com>\n\n"
        "---------\n\n"
        "Co-authored-by: Author <author@example.com>\n",
    ]
    args = ["--unreleased"]
    for message in messages:
        args += ["--with-commit", message]
    rendered = cliff(*args)
    assert rendered.count("upgrade-fixture-retire-resource.") == 1, rendered
    assert "continuation-line-kept." in rendered, rendered
    assert "upgrade-fixture-nonbreaking-hidden." not in rendered, rendered
    assert rendered.count("upgrade-fixture-two-first.") == 1, rendered
    assert rendered.count("upgrade-fixture-two-second.") == 1, rendered
    assert rendered.count("upgrade-fixture-squash-first.") == 1, rendered
    assert rendered.count("upgrade-fixture-squash-second.") == 1, rendered
    assert "### Upgrade" in rendered, rendered
    squash = messages[-1]
    squash_rendered = cliff("HEAD..HEAD", "--with-commit", squash)
    upgrade = squash_rendered.split("### Upgrade", 1)[1].split("[unreleased]", 1)[0]
    assert upgrade == (
        "\n\n- upgrade-fixture-squash-first.\n\n"
        "- upgrade-fixture-squash-second.\n\n\n"
    ), upgrade
    assert "* " not in upgrade, upgrade
    assert "---" not in upgrade, upgrade
    parsed = json.loads(cliff(*args, "--context"))
    fixtures = [{"commits": [commit for release in parsed for commit in release["commits"]
                              if commit["message"].startswith("fixture")]}]
    assert not validate(fixtures)
    # A Rust path or URI at the start of a line reads as a footer token to
    # git-cliff; the preprocessor keeps it in the note, and a trailer ends it.
    first = "feat(core)!: fixture cut\n\nUpgrade: Update the client.\n"
    for header, continuation in [
        ("Upgrade:", "`Type::Variant` literal and rebuild."),
        ("Upgrade #123:", "Upgrade::Record literal."),
        ("Upgrade://host/share", "`Type::Variant` literal."),
        ("Upgrade:", "https://example.org/guide"),
        ("Upgrade:", "proxiima://memory/{id}?version=head"),
        ("Upgrade:", "x-host://catalog?limit=10"),
    ]:
        for indent in ["", "  "]:
            kept = (first + header + " Change every\n" + indent + continuation
                    + "\nCo-authored-by: Author <author@example.com>")
            assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", kept)))
            upgrade = cliff("HEAD..HEAD", "--with-commit", kept).split("### Upgrade", 1)[1]
            assert continuation in upgrade and "author@example.com" not in upgrade, upgrade
    # d727428d: an unindented multi-line paragraph, a blank line, trailers.
    paragraph = ("Upgrade: a host that matches `Rejection::Old` (or\n"
                 "`KeyError::Gone` on a resolver it composes) now receives\n"
                 "`Rejection::New`; answer it as a retry.")
    squashed = ("fix(auth-oidc)!: fixture unindented paragraph\n\nThe body.\n\n" + paragraph
                + "\n\nTesla-Valve: the class is typed.\nTesla-Valve: the match is exhaustive.\n\n"
                "Co-Authored-By: Author <author@example.com>\n")
    assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", squashed)))
    upgrade = cliff("HEAD..HEAD", "--with-commit", squashed).split("### Upgrade", 1)[1]
    note = paragraph.removeprefix("Upgrade: ").replace("\n", "\n  ")
    assert f"\n- {note}\n" in upgrade and "Tesla-Valve" not in upgrade, upgrade
    compact = ("feat(core)!: fixture compact\n\nThe old CLI printed:\nUpgrade: disabled\n\n"
               "Upgrade: Adjust settings.\nRefs:123\nUpgrade:Rebuild clients.\nReviewed-on://review.example.org/123")
    assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", compact)))
    # The Example footer consumes the next line, which quotes the first
    # note. It must not supply a different note.
    example = ("feat(core)!: fixture example\n\n* feat(core)!: change layout\n\n"
               "Upgrade: Rebuild\n{continuation}\nRefs:123\n\n* fix(cli): show sample\n\n"
               "Example:\nUpgrade: {quoted}\n\nUpgrade: Restart.")
    for continuation, quoted in [("`Type::Variant` literals.\n", "Rebuild"), ("", "Disable")]:
        kept = example.format(continuation=continuation, quoted=quoted)
        assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", kept)))
        assert continuation.strip() in cliff("HEAD..HEAD", "--with-commit", kept).split("### Upgrade", 1)[1]
    # Across a blank line, an Upgrade paragraph must be parsed as its own
    # note, even when the previous footer consumes the paragraph as a value.
    for note in ["Upgrade: Replace\n`Type::Variant` fields.", "Upgrade:", "Upgrade #123"]:
        swallowed = f"feat(core)!: combined\n\nMigration:\n\n{note}\n\nUpgrade: Rebuild."
        failures = validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", swallowed)))
        assert len(failures) == 1 and "line 5" in failures[0] and note.splitlines()[0] in failures[0], failures
    # A later squash bullet can be part of the parsed value even though
    # a blank line already ended the written Upgrade paragraph.
    later = ("feat(core)!: fixture later bullet\n\nUpgrade: Rebuild.\n\n"
             "* docs(cli): explain types\n\nDocument the\n`Type::Variant` literal.")
    assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", later)))
    missing = json.loads(cliff("--unreleased", "--context", "--with-commit", "feat(core)!: fixture missing"))
    bad = [commit for release in missing for commit in release["commits"]
           if commit["message"] == "fixture missing"]
    assert len(validate([{"commits": bad}])) == 1
    assert bad and validate([{"commits": bad}])[0].endswith(
        "fixture missing: breaking commit requires one nonempty Upgrade: footer")
    # A blank value is not a note. The conventional parser rejects a message
    # that ends on a bare `Upgrade:`, so this fixture carries the written line.
    empty = {"id": "0000000", "message": "fixture empty", "breaking": True,
             "raw_message": "feat(core)!: fixture empty\n\nUpgrade:\n",
             "footers": [{"token": "Upgrade", "separator": ":", "value": " \n"}]}
    empty_failures = validate([{"commits": [empty]}])
    assert len(empty_failures) == 1
    assert empty_failures[0].endswith(
        "fixture empty: breaking commit has an empty Upgrade: footer")
    unmatched_footer = dict(empty, raw_message="feat(core)!: no written footer")
    assert upgrade_error(unmatched_footer) == "cannot match the parsed footers to the written message"
    # Two empty `Upgrade:` lines in a squash. Cliff takes the next subject and
    # the dash line as the footer values; the written lines are still empty.
    probe = (
        "feat(core)!: fixture empty squash\n\n"
        "* feat(core)!: fixture first empty\n\n"
        "Upgrade:\n\n"
        "* fix(core)!: fixture second empty\n\n"
        "Upgrade:\n\n"
        "---------\n\n"
        "Co-authored-by: Author <author@example.com>\n"
    )
    probed = json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", probe))
    bad = [commit for release in probed for commit in release["commits"]]
    assert len(bad) == 1 and bad[0]["message"] == "fixture empty squash"
    parsed_notes = [item["value"] for item in bad[0]["footers"] if item["token"] == "Upgrade"]
    assert parsed_notes == ["* fix(core)!: fixture second empty", "---------"], parsed_notes
    probe_failures = validate([{"commits": bad}])
    assert len(probe_failures) == 1, probe_failures
    assert probe_failures[0].endswith(
        "fixture empty squash: breaking commit has an empty Upgrade: footer")
    hidden = json.loads(cliff("--unreleased", "--context", "--with-commit",
                              "chore(ci)!: fixture hidden breaking", candidate=True))
    bad = [commit for release in hidden for commit in release["commits"]
           if commit["message"] == "fixture hidden breaking"]
    assert len(validate([{"commits": bad}])) == 1
    # GitHub renders release notes as GFM, which drops `<word>` placeholders as
    # raw HTML. Outside code spans `<` is escaped; inside them it stays literal.
    placeholder = cliff("--unreleased", "--with-commit",
                        'feat(core)!: fixture placeholder\n\nUpgrade: write "<crate-name>/<short>",'
                        " keep `Vec<u8>` and `-> user`; a <tag> and 2 > 1.")
    assert '- write "&lt;crate-name>/&lt;short>", keep `Vec<u8>` and `-> user`; a &lt;tag> and 2 > 1.\n' \
        in placeholder, placeholder
    unmatched = cliff("--unreleased", "--with-commit",
                      "feat(core)!: fixture unmatched\n\nUpgrade: run `a <b> and <c>.")
    assert "- run `a &lt;b> and &lt;c>.\n" in unmatched, unmatched
    # git-cliff skips a commit whose preprocessor fails and still exits 0.
    planted = CONFIG.read_text().replace(
        "replace_command = 'python3 ", "replace_command = 'exit 3; python3 ", 1)
    assert "exit 3" in planted
    note = "feat(core)!: fixture preprocessor\n\nUpgrade: Rebuild."
    planted_names = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"]
    saved = {name: os.environ.get(name) for name in planted_names}
    with tempfile.TemporaryDirectory() as directory:
        # A repository of its own holds a breaking commit in the range, so the
        # check needs no history in this checkout. The preprocessor runs the
        # script from the repository's top level.
        repo = Path(directory) / "fixture"
        caller = Path(directory) / "caller"
        failing = Path(directory) / "failing.toml"
        failing.write_text(planted)
        (repo / "scripts").mkdir(parents=True)
        shutil.copy(Path(__file__), repo / "scripts" / "check-upgrade-notes.py")
        identity = ["-c", "user.name=Fixture", "-c", "user.email=fixture@example.com",
                    "-c", "commit.gpgsign=false"]

        def head(path: Path) -> str:
            return subprocess.run(["git", "-C", str(path), "rev-parse", "HEAD"], env=git_env(path),
                                  check=True, capture_output=True, text=True).stdout.strip()

        def commit(path: Path, message: str, env: dict[str, str] | None = None) -> None:
            subprocess.run(["git", *identity, "commit", "-q", "--allow-empty", "--no-verify", "-m", message],
                           cwd=path, env=env or git_env(path), check=True)

        for path in [caller, repo]:
            subprocess.run(["git", "init", "-q", str(path)], env=git_env(path), check=True)
        commit(caller, "docs(core): caller base")
        # Inside a git hook the caller's repository is exported. The planted
        # control shows the export redirects an unscrubbed call in the fixture.
        os.environ.update(GIT_DIR=str(caller / ".git"), GIT_WORK_TREE=str(caller),
                          GIT_INDEX_FILE=str(caller / ".git" / "index"))
        try:
            before = head(caller)
            commit(repo, "docs(core): planted control", env=os.environ.copy())
            assert head(caller) != before, "the planted GIT_DIR did not reach git"
            before = head(caller)

            for message in ["docs(core): fixture base", note]:
                commit(repo, message)
            sha = head(repo)[:7]
            dropped = range_failures("HEAD~1..HEAD", [], config=failing, repo=repo)
            assert dropped == [f"{sha} feat(core)!: fixture preprocessor: breaking commit dropped from "
                               "git-cliff's context (unconventional subject, or a commit preprocessor failed)"], dropped
            assert not range_failures("HEAD~1..HEAD", [], repo=repo)
            squashed = range_failures("HEAD..HEAD", [note], config=failing, repo=repo)
            assert len(squashed) == 1 and squashed[0].startswith("--with-commit feat(core)!: fixture preprocessor: breaking commit dropped"), squashed
            assert not range_failures("HEAD..HEAD", [note], repo=repo)
            # One commit squashes to its own message, already in the range.
            assert squash_message("HEAD~1..HEAD", "feat(core): rework (#1)", repo=repo) == []

            # #876: a breaking commit squashed under a title without `!`
            # loses its break; the squash must stay breaking.
            for message in ["feat(core): a", "fix(core)!: b\n\nUpgrade: Rebuild."]:
                commit(repo, message)
            squash = squash_message("HEAD~2..HEAD", "feat(core): rework (#1)", repo=repo)
            assert squash == ["feat(core): rework (#1)\n\n* feat(core): a\n\n* fix(core)!: b\n\nUpgrade: Rebuild."], squash
            refused = range_failures("HEAD~2..HEAD", squash, repo=repo)
            assert refused == ["squash feat(core): rework (#1): a breaking commit in the range loses its break "
                               "in this squash; mark the PR title breaking with `!`"], refused
            for title in ["Rework (#1)", "feat(core): rework (#1)"]:
                assert len(range_failures("HEAD~2..HEAD", squash_message("HEAD~2..HEAD", title, repo=repo),
                                          repo=repo)) == 1
            assert not range_failures("HEAD~2..HEAD", squash_message("HEAD~2..HEAD", "feat(core)!: rework (#1)",
                                                                     repo=repo), repo=repo)
            # A BREAKING CHANGE footer in a bullet keeps the break in the squash.
            commit(repo, "fix(core)!: c\n\nBREAKING CHANGE: c changed.\nUpgrade: Restart.")
            assert not range_failures("HEAD~3..HEAD", squash_message("HEAD~3..HEAD", "feat(core): rework (#1)",
                                                                     repo=repo), repo=repo)
            # A range without a breaking commit takes any title.
            assert not range_failures("HEAD~3..HEAD~2", ["Rework (#1)\n\n* feat(core): a"], repo=repo)
            assert head(caller) == before, "a fixture call moved the caller's HEAD"
        finally:
            for name, value in saved.items():
                if value is None:
                    os.environ.pop(name, None)
                else:
                    os.environ[name] = value
    assert breaking("feat(core)!: x") and breaking("fix: x\n\nBREAKING CHANGE: y")
    assert not breaking("feat(core): x\n\n* feat(core)!: squashed bullet")
    print("upgrade notes: failing preprocessor, parser, breaking-only rendering, continuation, unindented paragraph, missing, empty, empty-squash, two-note, squash footer, squash title and exported GIT_DIR fixtures passed")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true")
    mode.add_argument("--range", dest="commit_range", metavar="BASE..TIP")
    mode.add_argument("--keep-upgrade-paragraphs", action="store_true")
    parser.add_argument("--squash-title", metavar="TITLE",
                        help="with --range: also check the squash GitHub writes under this PR title")
    args = parser.parse_args()
    if args.squash_title is not None and not args.commit_range:
        parser.error("--squash-title requires --range")
    try:
        if args.keep_upgrade_paragraphs:
            sys.stdout.write(keep_upgrade_paragraphs(sys.stdin.read()))
        elif args.self_test:
            self_test()
        else:
            squashes = [] if args.squash_title is None else squash_message(args.commit_range, args.squash_title)
            failures = range_failures(args.commit_range, squashes)
            if failures:
                print("\n".join(failures), file=sys.stderr)
                return 1
        return 0
    except (OSError, subprocess.CalledProcessError, ValueError) as error:
        print(f"upgrade notes check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
