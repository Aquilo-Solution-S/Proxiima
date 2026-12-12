#!/usr/bin/env python3
"""Check candidate Upgrade footers and exercise release-note rendering."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def cliff(*arguments: str, candidate: bool = False) -> str:
    env = os.environ.copy()
    if candidate:
        env["GIT_CLIFF__GIT__PROTECT_BREAKING_COMMITS"] = "true"
        env["GIT_CLIFF__GIT__FILTER_COMMITS"] = "false"
    return subprocess.run(
        ["git", "cliff", "--offline", "--config", str(ROOT / "cliff.toml"), *arguments],
        cwd=ROOT, env=env, text=True, capture_output=True, check=True,
    ).stdout


def written_message(commit: dict) -> str:
    # Cliff's context carries the message it parsed. A footer value is not that
    # text: an empty `Upgrade:` takes the next line as its continuation.
    raw = commit.get("raw_message")
    if raw:
        return raw
    shown = subprocess.run(
        ["git", "show", "-s", "--format=%B", commit["id"]],
        cwd=ROOT, text=True, capture_output=True, check=True,
    )
    return shown.stdout


def starts_trailer(line: str) -> bool:
    # Treat scheme:// as a URI, including host-defined schemes. Resolve
    # ambiguous //host values in favor of Upgrade and Reviewed-on trailers.
    if re.match(r"[A-Za-z][A-Za-z0-9+.-]*://", line):
        return line.lower().startswith(("upgrade:", "reviewed-on:"))
    return re.match(r"(?:[\w-]+|BREAKING CHANGE)(?::(?!:)| #)", line) is not None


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
        pattern = re.compile(rf"^{header}(\s*){re.escape(value)}(\s*)\Z", re.MULTILINE)
        written = pattern.search(message, 0, end)
        if not written:
            return "cannot match the parsed footers to the written message"
        following, end = end, written.start()
        if item["token"] != "Upgrade":
            continue
        standalone.discard(end)
        before, after = written.groups()
        if not value or "\n" in before:
            return "breaking commit has an empty Upgrade: footer"
        # A blank line ends the written paragraph even when git-cliff
        # includes later paragraphs in the same parsed value.
        if after.count("\n") != 1 or re.search(r"\n\s*\n", value):
            continue
        line = message[following:].partition("\n")[0]
        if line and not starts_trailer(line):
            number = message.count("\n", 0, following) + 1
            return (f"Upgrade: footer cut at line {number} ({line!r}). "
                    "Indent the continuation so git-cliff keeps it.")
    if standalone:
        start = min(standalone)
        line = message[start:].partition("\n")[0]
        number = message.count("\n", 0, start) + 1
        return (f"Upgrade: footer missing at line {number} ({line!r}). "
                "Check for an empty heading before the note.")
    return None


# `Proxiima.Repository.renderUpgrade` and `Proxiima.Repository.breaking_upgrade_requires_complete_notes`.
def validate(releases: list[dict]) -> list[str]:
    failures = []
    for release in releases:
        for commit in release["commits"]:
            if not commit["breaking"]:
                continue
            if error := upgrade_error(commit):
                failures.append(f'{commit["id"][:7]} {commit["message"]}: {error}')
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
    # A Rust path at the start of a line can become a separate footer.
    first = "feat(core)!: fixture cut\n\nUpgrade: Update the client.\n"
    for header, continuation in [
        ("Upgrade:", "`Type::Variant` literal and rebuild."),
        ("Upgrade #123:", "Upgrade::Record literal."),
        ("Upgrade://host/share", "`Type::Variant` literal."),
        ("Upgrade:", "https://example.org/guide"),
        ("Upgrade:", "proxiima://memory/{id}?version=head"),
        ("Upgrade:", "x-host://catalog?limit=10"),
    ]:
        prefix = first + header + " Change every\n"
        cut = json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", prefix + continuation))
        failures = validate(cut)
        assert len(failures) == 1 and "line 5" in failures[0] and continuation in failures[0], failures
        kept = prefix + "  " + continuation + "\nCo-authored-by: Author <author@example.com>"
        assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", kept)))
        assert continuation in cliff("HEAD..HEAD", "--with-commit", kept)
    compact = ("feat(core)!: fixture compact\n\nThe old CLI printed:\nUpgrade: disabled\n\n"
               "Upgrade: Adjust settings.\nRefs:123\nUpgrade:Rebuild clients.\nReviewed-on://review.example.org/123")
    assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", compact)))
    # The Example footer consumes the next line, which quotes the first
    # note. It must neither hide a cut nor supply a different note.
    example = ("feat(core)!: fixture example\n\n* feat(core)!: change layout\n\n"
               "Upgrade: Rebuild\n{continuation}\nRefs:123\n\n* fix(cli): show sample\n\n"
               "Example:\nUpgrade: {quoted}\n\nUpgrade: Restart.")
    cut = example.format(continuation="`Type::Variant` literals.\n", quoted="Rebuild")
    failures = validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", cut)))
    assert len(failures) == 1 and "line 6" in failures[0] and "`Type::Variant`" in failures[0], failures
    kept = example.format(continuation="", quoted="Disable")
    assert not validate(json.loads(cliff("--context", "HEAD..HEAD", "--with-commit", kept)))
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
    print("upgrade notes: parser, breaking-only rendering, continuation, truncation, missing, empty, empty-squash, two-note and squash footer fixtures passed")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true")
    mode.add_argument("--range", dest="commit_range", metavar="BASE..TIP")
    args = parser.parse_args()
    try:
        if args.self_test:
            self_test()
        else:
            failures = validate(json.loads(cliff("--context", "--", args.commit_range, candidate=True)))
            if failures:
                print("\n".join(failures), file=sys.stderr)
                return 1
        return 0
    except (OSError, subprocess.CalledProcessError, ValueError) as error:
        print(f"upgrade notes check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
