#!/usr/bin/env python3
"""Architecture guardrails.

These checks intentionally scan source text rather than relying on compile-time
reachability. A stale public vocabulary or bypass surface should be removed, not
left around behind an adapter.
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Finding:
    path: Path
    line: int
    rule: str
    text: str

    def render(self) -> str:
        rel = self.path.relative_to(ROOT)
        return f"{rel}:{self.line}: {self.rule}: {self.text.strip()}"


# Core reads choose a view by forgotten-row visibility, with direct reads for locks and policy or view definitions.
# Released migrations are immutable.
MEMORY_READ = re.compile(
    r"\b(DELETE\s+)?(?:FROM|JOIN|USING)\s+(?:[\w.]+(?:\s+\w+)?\s*,\s*)*(proxiima_core\.memory)(?![\w.])",
    re.IGNORECASE,
)
ROW_LOCK = re.compile(r"\bFOR\s+(?:NO\s+KEY\s+UPDATE|UPDATE|KEY\s+SHARE|SHARE)\b", re.IGNORECASE)
# The rest of a statement: to the next `;` in SQL, to the closing quote of the
# string literal in Rust.
STATEMENT_REST = {".sql": re.compile(r"[^;]*"), ".rs": re.compile(r'(?:[^"\\]|\\[\s\S])*')}
TEST_CFG = r"\[\s*cfg\s*\(\s*test\s*\)\s*\]"
TEST_ATTRIBUTE = re.compile(r"#!?" + TEST_CFG)
RUST_TOKEN = re.compile(
    rf"(?P<file>^\s*#!{TEST_CFG})"
    rf"|(?P<module>^[ \t]*#{TEST_CFG}\s+(?:#\[[^\n]*\]\s+)*"
    r"(?:pub(?:\([^\n]*\))?\s+)?mod\s+\w+\s*\{)"
    r'|r(?P<hashes>\#*)"(?s:.*?)"(?P=hashes)|"(?:[^"\\]|\\[\s\S])*"'
    r"|'(?:[^'\\\n]|\\.)'|//[^\n]*|(?P<comment>/\*)|(?P<brace>[{}])",
    re.MULTILINE,
)
BLOCK_COMMENT_TOKEN = re.compile(r"/\*|\*/")
MEMORY_READ_FILES = (
    "crates/storage-pg/definitions/functions.sql",
    "crates/storage-pg/definitions/triggers.sql",
    "crates/storage-pg/definitions/vector.sql",
)
MEMORY_READ_RUST_ROOTS = ("crates/*/src", "apps", "tools", "spiices")


def mask_test_modules(text: str) -> str:
    # The production SQL scan excludes test files and inline test modules.
    if not TEST_ATTRIBUTE.search(text):
        return text
    kept: list[str] = []
    start = offset = depth = 0
    module_depth = None
    module_start = 0
    while token := RUST_TOKEN.search(text, offset):
        offset = token.end()
        if token["file"] and depth == 0:
            return ""
        elif token["comment"]:
            nesting = 1
            while nesting and (part := BLOCK_COMMENT_TOKEN.search(text, offset)):
                offset = part.end()
                nesting += 1 if part.group() == "/*" else -1
            if nesting:
                break
        elif token["module"]:
            if module_depth is None:
                module_start = token.start()
                module_depth = depth
            depth += 1
        elif token["brace"]:
            depth += 1 if token["brace"] == "{" else -1
            if depth == module_depth:
                kept.append(text[start:module_start])
                kept.append(re.sub(r"[^\n]", " ", text[module_start:offset]))
                start = offset
                module_depth = None
    return "".join((*kept, text[start:]))


def bare_memory_reads(text: str, suffix: str) -> list[int]:
    """Lines of reads of the bare table. A read that locks its rows is allowed:
    the serving role cannot lock rows through a SELECT-only view."""
    if suffix == ".rs":
        text = mask_test_modules(text)
    comment = "//" if suffix == ".rs" else "--"
    lines = text.splitlines()
    hits: list[int] = []
    for read in MEMORY_READ.finditer(text):
        line_no = text.count("\n", 0, read.start(2)) + 1
        if read.group(1) or lines[line_no - 1].lstrip().startswith(comment):
            continue
        rest = STATEMENT_REST[suffix].match(text, read.end())
        if rest is None or not ROW_LOCK.search(rest.group()):
            hits.append(line_no)
    return hits


def memory_read_files() -> list[Path]:
    files = [ROOT / rel for rel in MEMORY_READ_FILES]
    for pattern in MEMORY_READ_RUST_ROOTS:
        for root in ROOT.glob(pattern):
            files.extend(
                path
                for path in root.rglob("*.rs")
                if not {"target", "tests"} & set(path.relative_to(ROOT).parts)
                and path.stem != "tests"
                and not path.stem.endswith("_tests")
            )
    return sorted(set(files))


def check_memory_reads(findings: list[Finding]) -> None:
    for path in memory_read_files():
        text = path.read_text(encoding="utf-8")
        lines = text.splitlines()
        for line_no in bare_memory_reads(text, path.suffix):
            findings.append(
                Finding(
                    path,
                    line_no,
                    "core SQL reads proxiima_core.memory; name proxiima_core.live_memory or proxiima_core.memory_including_forgotten",
                    lines[line_no - 1],
                )
            )


# #488: the owner read policy shows forgotten memories only when the
# transaction-local GUC below is on. One module sets it (PgLifecycleScope);
# a second writer would be a way around the policy nobody reviewed.
LIFECYCLE_GUC_WRITE = re.compile(
    r"set_config\(\s*'app\.proxiima_lifecycle'|\bSET\s+(?:LOCAL\s+)?(?:SESSION\s+)?app\.proxiima_lifecycle\b",
    re.IGNORECASE,
)
LIFECYCLE_GUC_MODULE = "crates/storage-pg/src/lifecycle_scope.rs"
LIFECYCLE_GUC_ROOTS = ("crates", "apps", "tools", "spiices")


def lifecycle_guc_writers(files: dict[str, str]) -> list[tuple[str, int]]:
    """Every place outside the lifecycle module that sets the lifecycle GUC."""
    writers: list[tuple[str, int]] = []
    for rel, text in sorted(files.items()):
        if rel == LIFECYCLE_GUC_MODULE:
            continue
        for index, line in enumerate(text.splitlines(), start=1):
            if LIFECYCLE_GUC_WRITE.search(line):
                writers.append((rel, index))
    return writers


def check_lifecycle_guc(findings: list[Finding]) -> None:
    files: dict[str, str] = {}
    for root in LIFECYCLE_GUC_ROOTS:
        base = ROOT / root
        if not base.is_dir():
            continue
        for path in base.rglob("*"):
            if path.suffix not in {".rs", ".sql"} or "target" in path.parts or not path.is_file():
                continue
            files[path.relative_to(ROOT).as_posix()] = path.read_text(encoding="utf-8")
    module = files.get(LIFECYCLE_GUC_MODULE, "")
    if not LIFECYCLE_GUC_WRITE.search(module):
        findings.append(Finding(ROOT / LIFECYCLE_GUC_MODULE, 1, "lifecycle scope", "the lifecycle module no longer sets app.proxiima_lifecycle"))
    for rel, line_no in lifecycle_guc_writers(files):
        line = files[rel].splitlines()[line_no - 1]
        findings.append(Finding(ROOT / rel, line_no, "app.proxiima_lifecycle set outside PgLifecycleScope", line))


# A text scan and not a lint: no attribute lifts it, and it sees every spelling
# of the constructor (call, function value, struct literal, import).
SQL_ESCAPE_NAMES = re.compile(r"\b(?:AssertSqlSafe|QueryBuilder)\b")
SQL_ESCAPE_MODULE = "crates/core/src/sql_text.rs"
SQL_ESCAPE_ALLOWED = (SQL_ESCAPE_MODULE,)


def sql_escape_users(files: dict[str, str]) -> list[tuple[str, int]]:
    """Every line outside the SqlText module that names AssertSqlSafe or QueryBuilder."""
    users: list[tuple[str, int]] = []
    for rel, text in sorted(files.items()):
        if rel in SQL_ESCAPE_ALLOWED:
            continue
        for index, line in enumerate(text.splitlines(), start=1):
            if SQL_ESCAPE_NAMES.search(line):
                users.append((rel, index))
    return users


SQL_ESCAPE_SELF = "scripts/check-architecture-guardrails.py"


def sql_escape_files(root: Path) -> dict[str, str]:
    """Every file a commit in `root` can contain, whatever its name or suffix.

    The list comes from git: tracked files plus untracked files that are not
    ignored, so a new file is checked before it is added. An ignored file (a
    build directory, an extra worktree, a stale copy) cannot be part of a commit
    and is never read. A `#[path = ".escape.rs"]` or `include!("escape.inc")`
    pulls any file into the build, and the pulled file must be in the commit for
    the build to pass, so the scan cannot go by suffix. Skipped: this script,
    symlinks, files deleted in the working tree, and files that are not UTF-8.
    Exits when git cannot answer.
    """
    listing = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root,
        capture_output=True,
        check=False,
    )
    if listing.returncode != 0:
        raise SystemExit(f"cannot list the files of a commit: git ls-files failed in {root}")
    files: dict[str, str] = {}
    for rel in sorted(set(os.fsdecode(listing.stdout).split("\0")) - {"", SQL_ESCAPE_SELF}):
        path = root / rel
        if path.is_symlink() or not path.is_file():
            continue
        try:
            files[rel] = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
    return files


def check_sql_escape(findings: list[Finding]) -> None:
    # Keep the raw SQLx composition escape in the checked SQL text module.
    files = sql_escape_files(ROOT)
    if not re.search(r"\bAssertSqlSafe\b", files.get(SQL_ESCAPE_MODULE, "")):
        findings.append(Finding(ROOT / SQL_ESCAPE_MODULE, 1, "sql text", "the SqlText module no longer names AssertSqlSafe"))
    for rel, line_no in sql_escape_users(files):
        line = files[rel].splitlines()[line_no - 1]
        findings.append(
            Finding(
                ROOT / rel,
                line_no,
                "sqlx::AssertSqlSafe and sqlx::QueryBuilder are named only in crates/core/src/sql_text.rs; build the statement with proxiima_core::SqlText or SqlBuilder",
                line,
            )
        )


# The facade gives the system witness out by borrow only, so no host owns
# one and a writer that outlives the boot handle holds a SystemContextSealer
# (Proxiima.Authentication.systemHoldGrants). A text scan of public
# signatures: a `pub fn` returns the witness as `&SystemAuthority` or not at
# all, and no `pub` field or `pub type` names it. It reads the witness's own
# name, so a wrapper type that hides the name passes it. `pub(crate)` items
# are not read.
WITNESS_ROOT = "crates/proxiima/src/"
WITNESS_NAME = re.compile(r"\bSystemAuthority\b")
WITNESS_BORROW = re.compile(r"&(?:'\w+)?(?:\w+::)*SystemAuthority")
PUB_FN = re.compile(r"\bpub\s+(?:(?:const|async|unsafe)\s+)*fn\s+\w+")
ITEM_KEYWORD = r"(?:struct|enum|union|fn|const|static|type|trait|mod|use|impl|async|unsafe|extern)\b"
PUB_FIELD = re.compile(r"(?:\bpub\s+\w+\s*:|[(,]\s*pub\s+(?!\w+\s*:|" + ITEM_KEYWORD + r"))")
PUB_ALIAS = re.compile(r"\bpub\s+type\s+\w+\s*(?:<[^>]*>\s*)?=")


def rust_type_at(text: str, start: int) -> str:
    """The Rust type spelled from `start` to a `,`, `;`, `=`, `{`, `}`, `where` or unmatched closing bracket at depth 0."""
    depth = 0
    index = start
    while index < len(text):
        if text.startswith("->", index):
            index += 2
            continue
        char = text[index]
        if char in "<([":
            depth += 1
        elif char in ">)]":
            if depth == 0:
                break
            depth -= 1
        elif depth == 0 and (char in ",;={}" or re.match(r"\bwhere\b", text[index:])):
            break
        index += 1
    return text[start:index]


def fn_return_type(text: str, start: int) -> str:
    """The return type of the function whose parameter list is the first one after `start`, or ''."""
    index = text.find("(", start)
    depth = 0
    while index < len(text):
        depth += {"(": 1, ")": -1}.get(text[index], 0)
        index += 1
        if depth == 0:
            break
    arrow = re.compile(r"\s*->").match(text, index)
    return rust_type_at(text, arrow.end()) if arrow else ""


def owned_witness_handouts(files: dict[str, str]) -> list[tuple[str, int]]:
    """Every public facade function, field or alias that gives the witness other than as `&SystemAuthority`."""
    handouts: list[tuple[str, int]] = []
    for rel, text in sorted(files.items()):
        if not (rel.startswith(WITNESS_ROOT) and rel.endswith(".rs")):
            continue
        starts = [
            match.start()
            for match in PUB_FN.finditer(text)
            if WITNESS_NAME.search(returned := fn_return_type(text, match.end()))
            and not WITNESS_BORROW.fullmatch("".join(returned.split()))
        ]
        starts += [
            match.start()
            for pattern in (PUB_FIELD, PUB_ALIAS)
            for match in pattern.finditer(text)
            if WITNESS_NAME.search(rust_type_at(text, match.end()))
        ]
        handouts += [(rel, text.count("\n", 0, start) + 1) for start in sorted(starts)]
    return handouts


def check_owned_witness(findings: list[Finding]) -> None:
    files = sql_escape_files(ROOT)
    for rel, line_no in owned_witness_handouts(files):
        findings.append(
            Finding(
                ROOT / rel,
                line_no,
                "a public facade item gives the system witness only as &SystemAuthority; a writer that outlives the boot handle takes a SystemContextSealer",
                files[rel].splitlines()[line_no - 1],
            )
        )


def run_self_test() -> int:
    """Assert each check's detector fires on its committed fixture or inline sample."""
    failures: list[str] = []
    memory_fixture = ROOT / "scripts/fixtures/architecture-guardrails/memory_reads.rs"
    rel = memory_fixture.relative_to(ROOT)
    fixture_text = memory_fixture.read_text(encoding="utf-8")
    flagged = bare_memory_reads(fixture_text, ".rs")
    expected = [5, 6, 7, 8, 9, 13, 47]  # the BAD lines of the fixture; a multi-line read counts at its FROM
    if flagged != expected:
        failures.append(f"memory reads: flagged lines {flagged}, expected {expected}")
    sql_sample = (
        "-- FROM proxiima_core.memory in a comment\n"
        "SELECT 1 FROM proxiima_core.memory m\n"
        "  WHERE m.id = 1\n"
        "  FOR UPDATE;\n"
        "SELECT 1 FROM proxiima_core.memory m;\n"
        "SELECT 1 FROM proxiima_core.live_memory FOR SHARE;\n"
        "SELECT 1 FROM proxiima_core.memory_head;\n"
        "DELETE FROM proxiima_core.memory WHERE id = 1;\n"
        "SELECT 1 FROM proxiima_core.memory;\n"
        "select 1 from proxiima_core.memory;\n"
    )
    if bare_memory_reads(sql_sample, ".sql") != [5, 9, 10]:
        failures.append(f"memory reads: sql sample flagged {bare_memory_reads(sql_sample, '.sql')}, expected [5, 9, 10]")
    gated = '#![cfg(test)]\nconst READ: &str = "SELECT 1 FROM proxiima_core.memory";\n'
    if bare_memory_reads(gated, ".rs"):
        failures.append("memory reads: a file gated #![cfg(test)] was scanned")
    guc_files = {
        LIFECYCLE_GUC_MODULE: "sqlx::query(\"SELECT set_config('app.proxiima_lifecycle', 'on', true)\")",
        "crates/storage-pg/src/other.rs": "sqlx::query(\"SELECT set_config( 'app.proxiima_lifecycle', 'on', true)\")",
        "crates/x/src/y.sql": "SET LOCAL app.proxiima_lifecycle = 'on';",
        "crates/storage-pg/definitions/policies.sql": "current_setting('app.proxiima_lifecycle'::text, true) = 'on'::text",
    }
    if [rel for rel, _line in lifecycle_guc_writers(guc_files)] != ["crates/storage-pg/src/other.rs", "crates/x/src/y.sql"]:
        failures.append("lifecycle scope: a second writer of app.proxiima_lifecycle was not detected (or a reader was)")
    sql_files = {
        SQL_ESCAPE_MODULE: "pub struct SqlText; fn seal(sql: String) { sqlx::AssertSqlSafe(sql); }",
        "crates/x/src/call.rs": "let q = sqlx::query(sqlx::AssertSqlSafe(sql));",
        "crates/x/src/value.rs": "let q = sqls.map(sqlx::AssertSqlSafe);",
        "crates/x/src/literal.rs": "let q = sqlx::AssertSqlSafe { 0: sql };",
        "crates/x/src/import.rs": "use sqlx::QueryBuilder;",
        "crates/x/src/clean.rs": "use proxiima_core::SqlBuilder;\nstruct MyQueryBuilderish;",
    }
    sql_expected = [
        ("crates/x/src/call.rs", 1),
        ("crates/x/src/import.rs", 1),
        ("crates/x/src/literal.rs", 1),
        ("crates/x/src/value.rs", 1),
    ]
    if sql_escape_users(sql_files) != sql_expected:
        failures.append(f"sql text: flagged {sql_escape_users(sql_files)}, expected {sql_expected}")
    witness_files = {
        "crates/proxiima/src/borrow.rs": (
            "pub fn system_authority(&self) -> &SystemAuthority {\n"
            "pub fn named<'a>(&'a self) -> &'a proxiima_core::SystemAuthority {\n"
        ),
        "crates/proxiima/src/shared.rs": "pub fn system_authority_handle(&self) -> Arc<SystemAuthority> {\n",
        "crates/proxiima/src/owned.rs": "pub const fn take(self)\n    -> SystemAuthority\nwhere\n    Self: Sized,\n{\n",
        "crates/proxiima/src/field.rs": "pub struct Handle {\n    pub authority: HashMap<u8, Arc<SystemAuthority>>,\n}\n",
        "crates/proxiima/src/tuple.rs": "pub struct Handle(u8, pub Arc<SystemAuthority>);\n",
        "crates/proxiima/src/alias.rs": "pub type Shared = Arc<SystemAuthority>;\n",
        "crates/proxiima/src/inside.rs": (
            "pub(crate) fn shared(&self) -> Arc<SystemAuthority> {\n"
            "pub(crate) authority: SystemAuthority,\n"
            "pub struct Kept(pub(crate) Arc<SystemAuthority>);\n"
            "    a: u8,\npub struct Next(SystemAuthority);\n"
            "pub fn binding(&self) -> SystemAuthorityBinding {\n"
            "pub fn seal(&self, authority: &SystemAuthority) -> AuthzContext {\n"
            "pub fn sealer(&self) -> SystemContextSealer {\n"
            "pub fn guard<F: Fn(&SystemAuthority) -> u8>(f: F) -> u8 {\n"
            "pub use proxiima_core::authz::SystemAuthority;\n"
        ),
        "crates/core/src/engine/builder.rs": "pub fn into_system_authority(self) -> (Self, SystemAuthority) {\n",
    }
    witness_expected = [
        ("crates/proxiima/src/alias.rs", 1),
        ("crates/proxiima/src/field.rs", 2),
        ("crates/proxiima/src/owned.rs", 1),
        ("crates/proxiima/src/shared.rs", 1),
        ("crates/proxiima/src/tuple.rs", 1),
    ]
    if owned_witness_handouts(witness_files) != witness_expected:
        failures.append(f"owned witness: flagged {owned_witness_handouts(witness_files)}, expected {witness_expected}")
    with tempfile.TemporaryDirectory() as tmp:
        tree = Path(tmp)
        subprocess.run(["git", "init", "-q"], cwd=tree, check=True)
        # The sample ignores only what its own .gitignore names.
        subprocess.run(["git", "config", "core.excludesFile", os.devnull], cwd=tree, check=True)
        for rel_path, content in {
            ".gitignore": b"target/\n.local/\nstale/\n",
            ".hidden.rs": b"sqlx::AssertSqlSafe",
            "x.inc": b"sqlx::AssertSqlSafe",
            "target/y.rs": b"sqlx::AssertSqlSafe",
            "notes.md": b"sqlx::AssertSqlSafe",
            ".local/z.rs": b"sqlx::AssertSqlSafe",
            "stale/old.rs": b"sqlx::AssertSqlSafe",
            "scripts/check-architecture-guardrails.py": b"sqlx::AssertSqlSafe",
            "blob.bin": b"\xff\xfe\x00sqlx::AssertSqlSafe",
        }.items():
            (tree / rel_path).parent.mkdir(parents=True, exist_ok=True)
            (tree / rel_path).write_bytes(content)
        discovered = sorted(sql_escape_files(tree))
        expected_files = [".gitignore", ".hidden.rs", "notes.md", "x.inc"]
        if discovered != expected_files:
            failures.append(f"sql text: discovery returned {discovered}, expected {expected_files}")
    if failures:
        for failure in failures:
            print(f"self-test failed: {failure}: {rel}", file=sys.stderr)
        return 1
    print("self-test passed", file=sys.stderr)
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="assert the detectors fire on their fixtures; exits zero when they do",
    )
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()

    findings: list[Finding] = []
    check_memory_reads(findings)
    check_lifecycle_guc(findings)
    check_sql_escape(findings)
    check_owned_witness(findings)

    if findings:
        print("architecture guardrail violations:", file=sys.stderr)
        for finding in findings:
            print(f"  {finding.render()}", file=sys.stderr)
        return 1
    print("architecture guardrails passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
