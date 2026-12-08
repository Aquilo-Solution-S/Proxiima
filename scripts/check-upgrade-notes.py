#!/usr/bin/env python3
"""Check candidate Upgrade footers and exercise release-note rendering."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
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


# `Proxiima.Repository.renderUpgrade`.
def validate(releases: list[dict]) -> list[str]:
    failures = []
    for release in releases:
        for commit in release["commits"]:
            if not commit["breaking"]:
                continue
            notes = [item["value"] for item in commit["footers"] if item["token"] == "Upgrade"]
            if not notes:
                failures.append(f'{commit["id"][:7]} {commit["message"]}: breaking commit requires one nonempty Upgrade: footer')
                continue
            written = [line for line in written_message(commit).splitlines() if line.startswith("Upgrade:")]
            if any(not line.removeprefix("Upgrade:").strip() for line in written):
                failures.append(f'{commit["id"][:7]} {commit["message"]}: breaking commit has an empty Upgrade: footer')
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
             "footers": [{"token": "Upgrade", "value": " \n"}]}
    empty_failures = validate([{"commits": [empty]}])
    assert len(empty_failures) == 1
    assert empty_failures[0].endswith(
        "fixture empty: breaking commit has an empty Upgrade: footer")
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
    print("upgrade notes: parser, breaking-only rendering, continuation, missing, empty, empty-squash, two-note and squash footer fixtures passed")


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
