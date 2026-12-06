#!/usr/bin/env python3
"""Deterministic helper for the /review loop in outbox-dispatcher.

Everything that needs no judgment lives here: scope, triage, per-job packets,
snapshots, the touched set, counting, the loop state machine, the summary and
the commit gate. The orchestrator agent only dispatches what `next` prints.

Every subcommand prints one `KEY=value ...` line. `jobs` and `collect` also print
one tab-separated line per agent to spawn: `L<TAB>agent<TAB>description<TAB>prompt`.

Cache directory: .claude/.review-cache (override with REVIEW_CACHE, for testing).
"""
from __future__ import annotations

import argparse
import difflib
import os
import re
import shutil
import signal
import subprocess
import sys
import time
from dataclasses import dataclass, field
from datetime import date, datetime, timezone
from pathlib import Path


def run(*args: str, check: bool = False) -> subprocess.CompletedProcess:
    return subprocess.run(list(args), capture_output=True, text=True, check=check)


ROOT = Path(run("git", "rev-parse", "--show-toplevel", check=True).stdout.strip())
os.chdir(ROOT)
CACHE = Path(os.environ.get("REVIEW_CACHE") or ROOT / ".claude" / ".review-cache").resolve()

LIGHT_MAX = 20        # a diff with at most this many changed lines gets one combined `light` job
DIFF_CAP = 400        # diff lines copied into a packet before truncating
CONTRACT_CAP = 30     # identifiers in the integration contract map
CONTRACT_HITS = 6     # mentions listed per identifier
WORDING_CAP = 10      # replaced phrases in the integration wording map
WORDING_MIN = 12      # shortest backticked phrase (with a space) the wording map tracks
LARGE_SCOPE = 60      # job count above which /review asks before starting

EXCLUDE = re.compile(r"^(target/|\.sqlx/|\.claude/|\.idea/|code-review/)|\.stderr$|Cargo\.lock$|proptest-regressions")
REVIEWABLE = re.compile(r"\.(rs|sql|toml|ya?ml)$|(^|/)Dockerfile")
SQLX = re.compile(r"sqlx::|query(_as|_scalar)?!|PgPool|PgConnection|Transaction<")
SEC_PATH = re.compile(r"signing|auth|keyring|callbacks|client|config|routes|main\.rs")
SEC_PATH_ALWAYS = re.compile(r"signing|auth|keyring|callbacks|client|routes")
SEC_TEXT = re.compile(r"hmac|secret|bearer|signature|authorization|password|token", re.I)
SEC_HUNK = re.compile(
    r"hmac|secret|bearer|signature|authoriz|password|token|auth|ssrf|denylist|keyring|\btls\b|https?://"
    r"|redirect|header|reqwest|redact|api[_-]?key|credential", re.I)
DB_HUNK = re.compile(
    r"sqlx|query(_as|_scalar)?!|\b(select|insert|update|delete|create|alter|drop)\b|\bindex\b|on conflict"
    r"|advisory|statement_timeout|lock_timeout|pgpool|pgconnection|transaction|\btx\b|\.begin\(|commit|rollback"
    r"|repo\.|\brepo\b|cursor|lookback|sweep|retention|claim|locked_until|deliver|migrat|schedule_event", re.I)
HEAD = re.compile(r"^### \[([ x])\] F(\d+) · (\w+) · (.+?)\s*$")
MARKER = re.compile(r"^<!-- DOMAIN=", re.M)
NONZERO = re.compile(r"^<!-- DOMAIN=.* COUNT=[1-9]", re.M)
PATH_COMMENT = re.compile(r"^\s*(//|#|--)\s*\S+:\d+(-\d+)?\s*$")


# ───────────────────────────── small helpers ─────────────────────────────

def emit(**kv: object) -> None:
    print(" ".join(f"{k}={v}" for k, v in kv.items()))


def die(msg: str) -> None:
    print(f"ERROR={msg.replace(' ', '_')} MESSAGE={msg}")
    sys.exit(2)


def read(p: Path) -> str:
    try:
        return p.read_text(encoding="utf-8", errors="replace")
    except (FileNotFoundError, IsADirectoryError):
        return ""


def lines_of(p: Path) -> list[str]:
    return [line for line in read(p).splitlines() if line.strip()]


def write_lines(p: Path, items) -> None:
    p.write_text("".join(f"{x}\n" for x in items))


def slug(path: str) -> str:
    return re.sub(r"^crates/", "", path).replace("/", "__")


def is_reviewable(path: str) -> bool:
    return bool(REVIEWABLE.search(path)) and not EXCLUDE.search(path) and (ROOT / path).is_file()


def load_env() -> dict[str, str]:
    env: dict[str, str] = {}
    for line in lines_of(CACHE / "scope.env"):
        k, _, v = line.partition("=")
        env[k] = v
    return env


def save_env(env: dict[str, str]) -> None:
    (CACHE / "scope.env").write_text("".join(f"{k}={v}\n" for k, v in env.items()))


def porcelain() -> list[str]:
    return sorted(run("git", "status", "--porcelain", "-uall").stdout.splitlines())


def porcelain_paths() -> list[str]:
    out = []
    for line in porcelain():
        p = line[3:]
        out.append(p.split(" -> ", 1)[1] if " -> " in p else p)
    return out


# ───────────────────────────── ledger (loop state) ─────────────────────────────

@dataclass
class Entry:
    kind: str
    name: str
    kv: dict[str, str] = field(default_factory=dict)


def ledger() -> list[Entry]:
    out = []
    for line in lines_of(CACHE / "ledger.txt"):
        parts = line.split()
        kv = dict(p.split("=", 1) for p in parts[2:] if "=" in p)
        out.append(Entry(parts[0], parts[1] if len(parts) > 1 else "-", kv))
    return out


def append_ledger(kind: str, name: str, **kv: object) -> None:
    with open(CACHE / "ledger.txt", "a") as fh:
        fh.write(" ".join([kind, name] + [f"{k}={v}" for k, v in kv.items()]) + "\n")


def impl_entries() -> list[Entry]:
    return [e for e in ledger() if e.kind == "implement"]


def review_entries() -> list[Entry]:
    return [e for e in ledger() if e.kind == "review"]


# ───────────────────────────── triage ─────────────────────────────

def base_domains(f: str) -> list[str]:
    text = read(ROOT / f)
    if f.startswith("migrations/") and f.endswith(".sql"):
        return ["db"]
    if re.match(r"crates/[^/]+/src/.*\.rs$", f):
        d = ["rust"]
        if SEC_PATH.search(f) or SEC_TEXT.search(text):
            d.append("security")
        if SQLX.search(text):
            d.append("db")
        d.append("coverage")
        return d
    if f.endswith(".rs"):
        return ["rust", "db"] if SQLX.search(text) else ["rust"]
    if re.match(r"(crates/[^/]+/)?Cargo\.toml$|rust-toolchain\.toml$", f):
        return ["rust"]
    return ["rust", "security"]


def triage_rows() -> dict[str, list[str]]:
    rows = {}
    for line in lines_of(CACHE / "triage.tsv"):
        parts = line.split("\t")
        rows[parts[0]] = [d for d in (parts[2] if len(parts) > 2 else "").split(",") if d]
    return rows


def append_triage(paths) -> int:
    rows = triage_rows()
    added = 0
    with open(CACHE / "triage.tsv", "a") as fh:
        for f in paths:
            if f not in rows and is_reviewable(f):
                fh.write(f"{f}\t{slug(f)}\t{','.join(base_domains(f))}\n")
                added += 1
    return added


# ───────────────────────────── diffs ─────────────────────────────

def git_show(rev: str, path: str) -> str | None:
    r = subprocess.run(["git", "show", f"{rev}:{path}"], capture_output=True)
    return r.stdout.decode("utf-8", "replace") if r.returncode == 0 else None


def pre_blob(n: int | None, path: str) -> str | None:
    if n is None:
        return None
    for line in lines_of(CACHE / f"pre-{n}.txt"):
        h, _, p = line.partition(" ")
        if p == path:
            r = subprocess.run(["git", "cat-file", "-p", h], capture_output=True)
            return r.stdout.decode("utf-8", "replace") if r.returncode == 0 else None
    return None


@dataclass
class FileDiff:
    text: str = ""            # unified diff, 3 lines of context
    changed: int = -1         # added + removed lines; -1 = no base (full mode)
    is_new: bool = False      # the file did not exist at the base
    ranges: list[tuple[int, int]] = field(default_factory=list)   # new-file hunk ranges

    @property
    def hunks(self) -> str:
        """Only the added/removed lines — what the routing regexes look at."""
        return "".join(line[1:] + "\n" for line in self.text.splitlines()[2:] if line[:1] in "+-")


def file_diff(base: str, path: str, pre_n: int | None) -> FileDiff:
    if base == "none":
        return FileDiff()
    old = git_show(base, path)
    if old is None:
        old = pre_blob(pre_n, path)
    if old is None:
        old = ""
    new = read(ROOT / path)
    if old == new:
        return FileDiff(changed=0)
    diff = list(difflib.unified_diff(old.splitlines(), new.splitlines(), f"a/{path}", f"b/{path}", n=3, lineterm=""))
    ranges = []
    for line in diff:
        m = re.match(r"@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@", line)
        if m:
            ranges.append((int(m.group(1)), int(m.group(2) or 1)))
    changed = sum(1 for line in diff[2:] if line[:1] in "+-")
    return FileDiff("\n".join(diff) + "\n", changed, old == "", ranges)


def test_only(path: str, fd: FileDiff) -> bool:
    text = read(ROOT / path)
    m = re.search(r"^#\[cfg\(test\)\]", text, re.M)
    if not m or not fd.ranges:
        return False
    first_test_line = text.count("\n", 0, m.start()) + 1
    return all(start >= first_test_line for start, _ in fd.ranges)


# ───────────────────────────── finding blocks ─────────────────────────────

def split_blocks(text: str) -> list[str]:
    """Finding blocks (`### [ ] F<n> · …` up to the next block or `## ` section), fence-aware."""
    out: list[str] = []
    cur: list[str] | None = None
    fence = False
    for line in text.splitlines(keepends=True):
        if line.lstrip().startswith("```"):
            fence = not fence
        if not fence and line.startswith("### [") and HEAD.match(line.rstrip("\n")):
            if cur is not None:
                out.append("".join(cur))
            cur = [line]
            continue
        if not fence and line.startswith("## ") and cur is not None:
            out.append("".join(cur))
            cur = None
            continue
        if cur is not None:
            cur.append(line)
    if cur is not None:
        out.append("".join(cur))
    return [b.rstrip() + "\n" for b in out]


def head(block: str) -> re.Match:
    m = HEAD.match(block.splitlines()[0])
    assert m, block.splitlines()[0]
    return m


def field_values(block: str, name: str) -> list[str]:
    return [m.group(1).strip() for m in re.finditer(rf"^\*\*{re.escape(name)}:\*\*\s*(.*)$", block, re.M)]


def field_value(block: str, name: str) -> str | None:
    v = field_values(block, name)
    return v[0] if v else None


def location(block: str) -> tuple[str, int | None, int | None] | None:
    v = field_value(block, "Location")
    m = re.search(r"`([^`:]+)(?::(\d+)(?:-(\d+))?)?`", v or "")
    if not m:
        return None
    s = int(m.group(2)) if m.group(2) else None
    e = int(m.group(3)) if m.group(3) else s
    return m.group(1), s, e


def mentions(block: str, path: str) -> bool:
    for name in ("Location", "Endpoints", "Also at", "Out-of-scope"):
        if any(path in v for v in field_values(block, name)):
            return True
    return False


def strip_context(block: str) -> str:
    return re.sub(r"^\*\*Context:\*\*\n```[^\n]*\n.*?^```[ \t]*\n?", "**Context:** _(omitted — the packet diff shows the change)_\n",
                  block, flags=re.M | re.S)


def context_first_line(block: str) -> str | None:
    m = re.search(r"^\*\*Context:\*\*\n```[^\n]*\n(.*?)^```", block, re.M | re.S)
    if not m:
        return None
    for line in m.group(1).splitlines():
        s = line.strip()
        if not s or PATH_COMMENT.match(line) or s in ("...", "…", "// ...", "# ...", "-- ..."):
            continue
        return s
    return None


def issue_key(block: str) -> tuple[str, str]:
    loc = location(block)
    issue = re.sub(r"\s+", " ", field_value(block, "Issue") or "")[:120]
    return (loc[0] if loc else "?", issue)


def first_sentence(text: str, limit: int) -> str:
    text = re.sub(r"\s+", " ", text or "").strip()
    m = re.match(r"(.+?[.!?])(\s|$)", text)
    s = m.group(1) if m else text
    return s if len(s) <= limit else s[: limit - 1].rstrip() + "…"


def count(path: Path) -> dict[str, int]:
    c = dict(TOTAL=0, OPEN=0, FIXED=0, CRITICAL=0, HIGH=0, MEDIUM=0, LOW=0, BLOCKED=0, DECISIONS=0,
             DECIDED=0, FIXABLE=0, CARRIED=0, RISKY=0)
    for b in split_blocks(read(path)):
        m = head(b)
        c["TOTAL"] += 1
        if field_value(b, "Carried"):
            c["CARRIED"] += 1
        if m.group(1) == "x":
            c["FIXED"] += 1
            continue
        c["OPEN"] += 1
        sev = m.group(3).upper()
        c[sev] = c.get(sev, 0) + 1
        decided = field_value(b, "Decision") is not None
        needs = field_value(b, "Decision needed") is not None
        blocked = field_value(b, "Blocked") is not None
        c["DECIDED"] += decided
        c["DECISIONS"] += needs and not decided
        c["BLOCKED"] += blocked and not needs and not decided
        if decided or not (needs or blocked):
            c["FIXABLE"] += 1
            loc = location(b)
            if sev in ("CRITICAL", "HIGH") or m.group(4).strip() in ("Migration", "Concurrency") \
                    or (loc and loc[0].startswith("migrations/")):
                c["RISKY"] += 1
    return c


# ───────────────────────────── init / scope ─────────────────────────────

def cmd_init(a) -> None:
    if a.fresh:
        shutil.rmtree(CACHE, ignore_errors=True)
        CACHE.mkdir(parents=True)
        note = ""
        if CACHE.is_relative_to(ROOT) and run("git", "check-ignore", "-q", str(CACHE / "x")).returncode != 0:
            with open(ROOT / ".gitignore", "a") as fh:
                fh.write(f"{CACHE.relative_to(ROOT)}/\n")
            note = " NOTE=added_cache_dir_to_.gitignore"
        write_lines(CACHE / "baseline.txt", porcelain())
        print(f"INIT=fresh CACHE={CACHE}{note}")
        return
    if not all((CACHE / f).exists() for f in ("scope.env", "files.txt", "triage.tsv")):
        emit(INIT="missing")
        return
    env = load_env()
    n_impl = len(impl_entries())
    work = [e for e in ledger() if e.kind in ("review", "implement", "finish")]
    stopped_early = not work or work[-1].kind != "finish" or work[-1].name == "rate-limited"
    if a.iterations is not None:
        env["MAX_ITERATIONS"] = str(n_impl + a.iterations)
    elif stopped_early:   # killed, stalled or rate-limited before Finish: keep the run's fix budget
        env["MAX_ITERATIONS"] = str(max(int(env.get("MAX_ITERATIONS", "1") or 1), n_impl + 1))
    else:
        env["MAX_ITERATIONS"] = str(n_impl + 1)
    if a.fix:
        env["REVIEW_ONLY"] = "false"
    save_env(env)
    if not (CACHE / "baseline.txt").exists():
        write_lines(CACHE / "baseline.txt", porcelain())
    append_ledger("extra" if a.extra else "continue", "-", MAX_ITERATIONS=env["MAX_ITERATIONS"])
    emit(INIT="continue", IMPL_ITER=n_impl, MAX_ITERATIONS=env["MAX_ITERATIONS"],
         EXTRA_CYCLES=sum(e.kind == "extra" for e in ledger()))


def cmd_scope(a) -> None:
    C = CACHE
    if a.target:
        if not (ROOT / a.target).exists():
            die(f"no such path: {a.target}")
        raw = set(run("git", "ls-files", "--", a.target).stdout.split("\n"))
        raw |= set(run("git", "ls-files", "--others", "--exclude-standard", "--", a.target).stdout.split("\n"))
        mode, mb = "full", "none"
    else:
        r = run("git", "merge-base", a.base, "HEAD")
        if r.returncode != 0:
            die(f"cannot find merge-base with {a.base}")
        mb = r.stdout.strip()
        raw = set(run("git", "diff", "--name-only", "--diff-filter=d", mb).stdout.split("\n"))
        raw |= set(run("git", "ls-files", "--others", "--exclude-standard").stdout.split("\n"))
        mode = "diff"
    raw.discard("")
    write_lines(C / "raw.txt", sorted(raw))
    files = sorted(f for f in raw if is_reviewable(f))
    docs = sorted(f for f in raw if f.endswith(".md") and not re.match(r"^(code-review/|\.claude/)", f)) \
        if mode == "diff" else []
    note = ""
    if not files:
        if mode == "full":
            die(f"nothing reviewable under {a.target}")
        if docs:
            write_lines(C / "docs.txt", docs)
            emit(SCOPE="docs-only", DOCS=len(docs))
            return
        newest = max((f for f in run("git", "ls-files", "*.rs").stdout.split("\n") if f),
                     key=lambda f: (ROOT / f).stat().st_mtime, default=None)
        if not newest:
            die("nothing reviewable")
        files, mode, mb, note = [newest], "full", "none", " NOTE=empty_diff_fell_back_to_newest_rust_file"
    if len(files) > a.max_files:
        write_lines(C / "files.txt", files)
        die(f"scope too large ({len(files)} > {a.max_files}) — target a crate/directory, use --base <newer-ref>, or raise --max-files; list in {C / 'files.txt'}")
    write_lines(C / "files.txt", files)
    write_lines(C / "docs.txt", docs)
    write_lines(C / "triage.tsv", [f"{f}\t{slug(f)}\t{','.join(base_domains(f))}" for f in files])
    target_slug = "diff" if not a.target else ("workspace" if a.target in (".", "./") else Path(a.target.rstrip("/")).stem)
    env = dict(MODE=mode, BASE_REF=a.base, MB=mb, TARGET=a.target or "", TARGET_SLUG=target_slug,
               REVIEW_ONLY="true" if a.review_only else "false",
               MAX_ITERATIONS="0" if a.review_only else str(a.iterations))
    save_env(env)
    jobs, _ = plan(files, mode, mb if mode == "diff" else "none", None)
    light = sum(j.domain == "light" for j in jobs)
    integ = "yes" if len(files) >= 2 else "no"
    emit(SCOPE="ok", MODE=mode, BASE=a.base if mode == "diff" else "-", FILES=len(files), DOCS=len(docs),
         JOBS=len(jobs), LIGHT=light, INTEGRATION=integ, ASK="yes" if len(jobs) > LARGE_SCOPE else "no")
    if note:
        print(note.strip())


def cmd_drop_domain(a) -> None:
    rows = []
    for line in lines_of(CACHE / "triage.tsv"):
        p, s, d = (line.split("\t") + ["", ""])[:3]
        rows.append(f"{p}\t{s}\t{','.join(x for x in d.split(',') if x and x != a.domain)}")
    write_lines(CACHE / "triage.tsv", rows)
    jobs, _ = plan(lines_of(CACHE / "files.txt"), load_env()["MODE"], load_env()["MB"], None)
    emit(DROPPED=a.domain, JOBS=len(jobs))


# ───────────────────────────── job planning ─────────────────────────────

@dataclass
class Job:
    target: str
    domain: str              # rust | security | db | coverage | light
    domains: list[str]       # for light: every domain the change needs


def plan(files: list[str], mode: str, base: str, pre_n: int | None) -> tuple[list[Job], dict[str, FileDiff]]:
    rows = triage_rows()
    jobs: list[Job] = []
    diffs: dict[str, FileDiff] = {}
    for f in files:
        d = list(rows.get(f) or base_domains(f))
        fd = file_diff(base, f, pre_n)
        if mode != "full" and fd.changed == 0:
            continue
        hunks = read(ROOT / f) if fd.is_new else fd.hunks
        if mode != "full":
            if "security" in d and not (SEC_PATH_ALWAYS.search(f) or SEC_HUNK.search(hunks)):
                d.remove("security")
            if "db" in d and not (f.startswith("migrations/") or DB_HUNK.search(hunks)):
                d.remove("db")
            if "db" not in d and SQLX.search(hunks):
                d.append("db")
            if "coverage" in d and (mode != "diff" or test_only(f, fd)):
                d.remove("coverage")
        if not d:
            continue
        diffs[f] = fd
        light = mode in ("diff", "regression") and 0 < fd.changed <= LIGHT_MAX and not fd.is_new \
            and not f.startswith("migrations/")
        if light:
            jobs.append(Job(f, "light", [x for x in d if x != "coverage"] or ["rust"]))
        else:
            jobs.extend(Job(f, dom, [dom]) for dom in d)
    return jobs, diffs


def pass_params(p: str) -> dict[str, str]:
    env = load_env()
    reviews = review_entries()
    prior = str(CACHE / reviews[-1].kv["FEEDBACK"]) if reviews else "none"
    rows = triage_rows()
    if p == "iter-0":
        return dict(mode=env["MODE"], base=env["MB"] if env["MODE"] == "diff" else "none", pre="none",
                    prior="none", files="\n".join(lines_of(CACHE / "files.txt")))
    if p.startswith("iter-"):
        n = int(p.split("-", 1)[1])
        files = [f for f in lines_of(CACHE / f"touched-{n}.txt") if f in rows]
        return dict(mode="regression", base=read(CACHE / f"snap-{n}.txt").strip(), pre=str(n), prior=prior,
                    files="\n".join(files))
    if p == "sweep":
        return dict(mode="sweep", base=read(CACHE / "snap-1.txt").strip(), pre="1", prior=prior,
                    files="\n".join(sweep_files()))
    die(f"unknown pass {p}")
    return {}


def sweep_files() -> list[str]:
    rows = triage_rows()
    return sorted({f for e in impl_entries() for f in lines_of(CACHE / f"touched-{e.name}.txt") if f in rows})


def load_params(pdir: Path) -> dict[str, str]:
    prm = {}
    for line in lines_of(pdir / "params.env"):
        k, _, v = line.partition("=")
        prm[k] = v
    prm["files"] = "\n".join(lines_of(pdir / "files.txt"))
    return prm


def done(p: Path) -> bool:
    return bool(MARKER.search(read(p)))


def packet_diff_section(fd: FileDiff, mode: str) -> list[str]:
    if mode == "full":
        return ["Full review — the whole file is in scope (no diff)."]
    if fd.is_new:
        return ["New file — the whole file is in scope; there is no diff to show."]
    dl = fd.text.rstrip("\n").splitlines()
    out = ["```diff"] + dl[:DIFF_CAP] + ["```"]
    if len(dl) > DIFF_CAP:
        rest = [f"{s}-{s + n - 1}" for s, n in fd.ranges if s > 0]
        out.append(f"_Diff truncated ({len(dl) - DIFF_CAP} more lines). All changed regions (new-file lines): {', '.join(rest)}._")
    return out


def write_local_packet(path: Path, job: Job, mode: str, out: Path, fd: FileDiff, prior_text: str) -> None:
    lines = [f"# Review job — {job.domain} · {job.target}", "",
             f"- target: {job.target}",
             f"- domains: {','.join(job.domains)}",
             f"- mode: {mode}",
             f"- output_path: {out}",
             f"- changed_lines: {fd.changed if fd.changed >= 0 else 'n/a'}{' (new file)' if fd.is_new else ''}",
             "", "## Change under review", ""]
    lines += packet_diff_section(fd, mode)
    if mode in ("regression", "sweep"):
        lines += ["", "## Prior findings that touch this file", ""]
        blocks = [strip_context(b) for b in split_blocks(prior_text) if mentions(b, job.target)]
        lines += blocks or ["_None._"]
    path.write_text("\n".join(lines) + "\n")


# ───────────────────────────── integration contract map ─────────────────────────────

CONTRACT_PATTERNS = [   # (kind, file suffixes it applies to, regex)
    ("config-key", (".toml", ".yml", ".yaml"), re.compile(r"^\s*#?\s*([a-z][a-z0-9]*_[a-z0-9_]+)\s*=")),
    ("metric", None, re.compile(r"\"(outbox_[a-z0-9_]+)\"")),
    ("header", None, re.compile(r"\"([Xx]-[A-Za-z0-9-]{3,})\"")),
    ("cli-flag", None, re.compile(r"(?<![\w-])(--[a-z][a-z0-9]+(?:-[a-z0-9]+)+)")),
    ("sql-index", (".sql", ".rs"), re.compile(
        r"\b(?:create|drop)\s+(?:unique\s+)?index\s+(?:concurrently\s+)?(?:if\s+(?:not\s+)?exists\s+)?([a-z][a-z0-9]*_[a-z0-9_]+)",
        re.I)),
    ("const", (".rs",), re.compile(r"\b(?:const|static)\s+([A-Z][A-Z0-9_]{3,})")),
    ("type", (".rs",), re.compile(r"\b(?:struct|enum|trait|type)\s+([A-Z][A-Za-z0-9]{3,})")),
    ("field", (".rs",), re.compile(r"^\s*pub\s+([a-z][a-z0-9]*_[a-z0-9_]+)\s*:")),
    ("fn", (".rs",), re.compile(r"\bfn\s+([a-z][a-z0-9]*_[a-z0-9_]+)")),
]
KIND_RANK = {k: i for i, (k, _, _) in enumerate(CONTRACT_PATTERNS)}


def contract_map(diffs: dict[str, FileDiff]) -> list[str]:
    found: dict[str, dict] = {}
    for f, fd in diffs.items():
        if f.endswith(".md"):
            continue
        for line in fd.text.splitlines()[2:]:
            if line[:1] not in "+-" or line.startswith(("+++", "---")):
                continue
            for kind, suffixes, rx in CONTRACT_PATTERNS:
                if suffixes and not f.endswith(suffixes):
                    continue
                for m in rx.finditer(line[1:]):
                    ident = m.group(1)
                    e = found.setdefault(ident, dict(kind=kind, added=set(), removed=set()))
                    e["added" if line[0] == "+" else "removed"].add(f)
                    if KIND_RANK[kind] < KIND_RANK[e["kind"]]:
                        e["kind"] = kind
    if not found:
        return ["_No contract-like identifiers in the changed lines._"]
    args = ["git", "grep", "-n", "-I", "-w", "--untracked", "-F"]
    for ident in found:
        args += ["-e", ident]
    args += ["--", ".", ":(exclude).claude", ":(exclude)code-review", ":(exclude).sqlx", ":(exclude)target"]
    hits: dict[str, list[str]] = {ident: [] for ident in found}
    for line in run(*args).stdout.splitlines():
        path, lineno, text = (line.split(":", 2) + ["", ""])[:3]
        for ident in found:
            if re.search(rf"(?<![\w-]){re.escape(ident)}(?![\w-])", text):
                hits[ident].append(f"{path}:{lineno}")
    rows = []
    for ident, e in found.items():
        defining = e["added"] | e["removed"]
        others = [h for h in hits[ident] if h.split(":", 1)[0] not in defining]
        removed_only = bool(e["removed"]) and not e["added"]
        if not others:
            continue
        change = "removed" if removed_only else "added" if not e["removed"] else "changed"
        rows.append((0 if removed_only and others else 1, KIND_RANK[e["kind"]], ident, e["kind"], change,
                     sorted(defining), others))
    rows.sort()
    out = ["| Identifier | Kind | Change | In | Other mentions (path:line) |", "|:--|:--|:--|:--|:--|"]
    for _, _, ident, kind, change, defining, others in rows[:CONTRACT_CAP]:
        more = f" … +{len(others) - CONTRACT_HITS}" if len(others) > CONTRACT_HITS else ""
        out.append(f"| `{ident}` | {kind} | {change} | {', '.join(defining)} | "
                   f"{', '.join(others[:CONTRACT_HITS]) or '—'}{more} |")
    if len(rows) > CONTRACT_CAP:
        out.append(f"\n_{len(rows) - CONTRACT_CAP} more identifiers omitted (lowest priority)._")
    out.append("\n`removed` rows still mentioned elsewhere are the strongest drift signal. The map is a "
               "starting point from regexes — confirm every lead in the source.")
    return out


WORDING = re.compile(r"`([^`\n]+)`")


def wording_map(diffs: dict[str, FileDiff]) -> list[str]:
    """Backticked phrases the diff removed or replaced that other lines still use: fixes not carried to every copy."""
    # Compare each change block (`-` lines, then the `+` lines that replace them): a phrase counts when its
    # own block drops it, even if another block adds a bare copy elsewhere (one fix adds `RUST_LOG=off` to
    # `… migrations dump` while another writes the old form into a new message).
    new_forms: dict[str, set[str]] = {}
    for fd in diffs.values():
        minus: set[str] = set()
        plus: set[str] = set()
        for line in fd.text.splitlines()[2:] + [" "]:
            tag = line[:1] if line[:1] in ("+", "-") else " "
            if tag == " " or (tag == "-" and plus):
                for s in minus - plus:
                    if " " in s and len(s) >= WORDING_MIN:
                        new_forms.setdefault(s, set()).update(n for n in plus if s in n)
                minus, plus = set(), set()
            if tag != " ":
                (plus if tag == "+" else minus).update(s.strip() for s in WORDING.findall(line[1:]))
    gone = sorted(new_forms)
    if not gone:
        return ["_No multi-word backticked phrase was removed or replaced in the diff._"]
    args = ["git", "grep", "-n", "-I", "--untracked", "-F"]
    for s in gone:
        args += ["-e", s]
    args += ["--", ".", ":(exclude).claude", ":(exclude)code-review", ":(exclude).sqlx", ":(exclude)target"]
    hits: dict[str, list[str]] = {s: [] for s in gone}
    for line in run(*args).stdout.splitlines():
        path, lineno, text = (line.split(":", 2) + ["", ""])[:3]
        for s in gone:
            if s in text and not any(n in text for n in new_forms[s]):
                hits[s].append(f"{path}:{lineno}")
    rows = sorted((not new_forms[s], s) for s in gone if hits[s])
    if not rows:
        return ["_No phrase the diff removed or replaced is still used elsewhere._"]
    out = ["| Old phrase | Now reads | Still at (path:line) |", "|:--|:--|:--|"]
    for _, s in rows[:WORDING_CAP]:
        more = f" … +{len(hits[s]) - CONTRACT_HITS}" if len(hits[s]) > CONTRACT_HITS else ""
        old, now = (f"`{s}`", ", ".join(f"`{n}`" for n in sorted(new_forms[s])[:2]) or "removed")
        old, now = old.replace("|", r"\|"), now.replace("|", r"\|")
        out.append(f"| {old} | {now} | {', '.join(hits[s][:CONTRACT_HITS])}{more} |")
    if len(rows) > WORDING_CAP:
        out.append(f"\n_{len(rows) - WORDING_CAP} more phrases omitted._")
    out.append("\nEach row is wording the diff changed in one place while other lines still use the old form: "
               "a stale copy, or a deliberate difference — confirm in the source.")
    return out


def write_integration_packet(pdir: Path, p: str, prm: dict[str, str]) -> Path:
    mode, base = prm["mode"], prm["base"]
    pre = None if prm["pre"] == "none" else int(prm["pre"])
    scope_files = lines_of(CACHE / "files.txt") + lines_of(CACHE / "docs.txt")
    diffs = {f: file_diff(base, f, pre) for f in scope_files} if mode != "full" else {}
    diffs = {f: fd for f, fd in diffs.items() if fd.changed > 0}
    (pdir / "diff.patch").write_text("".join(fd.text for fd in diffs.values()))
    stat = ["| File | Changed lines | New |", "|:--|--:|:--|"] + \
        [f"| {f} | {fd.changed} | {'yes' if fd.is_new else ''} |" for f, fd in diffs.items()]
    sqlx = [line for line in porcelain() if line[3:].startswith(".sqlx/")]
    lines = [f"# Integration job — {p}", "",
             f"- mode: {mode}",
             f"- output_path: {pdir / 'integration.md'}",
             f"- files_list: {CACHE / 'files.txt'} (whole scope)",
             f"- pass_files: {pdir / 'files.txt'} (reviewed locally this pass)",
             f"- docs_list: {CACHE / 'docs.txt'}",
             f"- local_reports_list: {pdir / 'local-reports.txt'}",
             f"- prior_feedback: {prm['prior']}",
             f"- diff_patch: {pdir / 'diff.patch'} ({sum(fd.text.count(chr(10)) for fd in diffs.values())} lines; "
             f"`grep -n '^--- a/' <diff_patch>` lists the files, untracked files included)",
             "", "## Diff stat", ""]
    lines += stat if diffs else ["_Full mode — no diff; each contract defined in scope is in play._"]
    lines += ["", "## Changed contracts (script-extracted)", ""]
    lines += contract_map(diffs) if diffs else ["_Full mode — not computed._"]
    lines += ["", "## Changed wording (script-extracted)", ""]
    lines += wording_map(diffs) if diffs else ["_Full mode — not computed._"]
    lines += ["", "## .sqlx working-tree status", ""]
    lines += [f"- `{line}`" for line in sqlx] or ["- clean"]
    lines.append("\n`??` or `A` entries are expected: the implementator stages new cache files and the commit gate "
                 "stages the rest. Report a cache problem only for a macro query with no cache file, or an orphan.")
    path = pdir / "integration.packet.md"
    path.write_text("\n".join(lines) + "\n")
    return path


def cmd_jobs(a) -> None:
    p = a.pass_name
    pdir = CACHE / p
    (pdir / "local").mkdir(parents=True, exist_ok=True)
    (pdir / "packets").mkdir(exist_ok=True)
    if (pdir / "params.env").exists():
        prm = load_params(pdir)
    else:
        prm = pass_params(p)
        write_lines(pdir / "files.txt", prm["files"].splitlines())
        write_lines(pdir / "params.env", [f"{k}={v}" for k, v in prm.items() if k != "files"])
    files = lines_of(pdir / "files.txt")
    mode, base = prm["mode"], prm["base"]
    pre = None if prm["pre"] == "none" else int(prm["pre"])
    jobs, diffs = plan(files, mode, base, pre)
    prior_text = read(Path(prm["prior"])) if prm["prior"] != "none" else ""
    rows, spawn = [], []
    for j in jobs:
        out = pdir / "local" / f"{slug(j.target)}.{j.domain}.md"
        packet = pdir / "packets" / f"{slug(j.target)}.{j.domain}.md"
        line = "\t".join(["L", f"review-{j.domain}", f"{p} {j.domain} {Path(j.target).name}",
                          f"packet={packet} target={j.target}", str(out)])
        rows.append(line)
        if not done(out):
            write_local_packet(packet, j, mode, out, diffs.get(j.target, FileDiff()), prior_text)
            spawn.append(line)
    write_lines(pdir / "jobs.tsv", rows)
    integ = len(lines_of(CACHE / "files.txt")) >= 2 and bool(files)
    ipacket = write_integration_packet(pdir, p, prm) if integ else None
    emit(PASS=p, MODE=mode, FILES=len(files), LOCAL=len(rows), PENDING=len(spawn),
         LIGHT=sum(j.domain == "light" for j in jobs),
         INTEGRATION=("done" if done(pdir / "integration.md") else "yes") if integ else "no",
         INTEGRATION_PACKET=ipacket or "none")
    for line in spawn:
        print("\t".join(line.split("\t")[:4]))


def cmd_collect(a) -> None:
    p = a.pass_name
    pdir = CACHE / p
    if a.stage == 2:
        ok = done(pdir / "integration.md")
        if a.final and not ok:
            with open(CACHE / "failed.txt", "a") as fh:
                fh.write(f"integration:{p}\n")
        emit(INTEGRATION="done" if ok else "missing")
        return
    rows = [line.split("\t") for line in lines_of(pdir / "jobs.tsv")]
    missing = [r for r in rows if not done(Path(r[4]))]
    if a.final:
        with open(CACHE / "failed.txt", "a") as fh:
            for r in missing:
                fh.write(f"{r[1].removeprefix('review-')}:{r[3].rsplit('target=', 1)[-1]}@{p}\n")
        write_lines(pdir / "local-reports.txt", [r[4] for r in rows if NONZERO.search(read(Path(r[4])))])
    findings = sum(int(m.group(1)) for r in rows for m in [re.search(r"COUNT=(\d+)", read(Path(r[4])))] if m)
    emit(DONE=f"{len(rows) - len(missing)}/{len(rows)}", MISSING=len(missing), FINDINGS=findings)
    if not a.final:
        for r in missing:
            print("\t".join(r[:4]))


# ───────────────────────────── location check + synthesis ─────────────────────────────

def norm(s: str) -> str:
    return re.sub(r"\s+", " ", s).strip()


def loccheck(reports: list[str]) -> list[tuple[str, str, str, str]]:
    rows = []
    for rep in reports:
        for b in split_blocks(read(Path(rep))):
            fid = f"F{head(b).group(2)}"
            loc = location(b)
            ctx = context_first_line(b)
            loc_s = field_value(b, "Location") or "?"
            if not loc or loc[1] is None or not ctx:
                rows.append((rep, fid, "SKIP", loc_s))
                continue
            path, s, e = loc
            fp = ROOT / path
            if not fp.is_file():
                rows.append((rep, fid, "STALE", loc_s))
                continue
            text = read(fp).splitlines()
            target = norm(ctx)
            lo, hi = max(0, s - 16), min(len(text), (e or s) + 15)
            if any(norm(text[i]) == target for i in range(lo, hi)):
                rows.append((rep, fid, "OK", loc_s))
                continue
            hits = [i + 1 for i, x in enumerate(text) if norm(x) == target]
            rows.append((rep, fid, f"MOVED:{min(hits, key=lambda h: abs(h - s))}" if hits else "STALE", loc_s))
    return rows


def write_feedback(path: Path, p: str, blocks: list[str], carried: int, dropped: list[str], prm: dict) -> None:
    env = load_env()
    sev = {k: 0 for k in ("Critical", "High", "Medium", "Low")}
    out = []
    for i, b in enumerate(blocks, 1):
        m = head(b)
        sev[m.group(3)] = sev.get(m.group(3), 0) + 1
        first, rest = b.split("\n", 1)
        out.append(re.sub(r" F\d+ · ", f" F{i} · ", first, count=1) + "\n" + rest)
    target = env.get("TARGET") or f"diff vs {env.get('BASE_REF', 'main')}"
    text = [f"# Code Review — {p}", "",
            f"**Target:** {target}",
            f"**Scope:** {len(prm['files'].splitlines())} files · mode {prm['mode']}",
            f"**Date:** {date.today().isoformat()}", "", "## Summary", "",
            f"- Total findings: {len(blocks)} (carried: {carried}, new: {len(blocks) - carried})",
            f"- Critical: {sev['Critical']} | High: {sev['High']} | Medium: {sev['Medium']} | Low: {sev['Low']}",
            "", "## Findings", ""]
    text += ["\n".join(out)] if out else ["_No findings — every reviewer reported zero._"]
    text += ["", "## Dropped", ""] + (dropped or ["_None._"])
    path.write_text("\n".join(text).rstrip() + "\n")


def carried_block(b: str, carry_name: str) -> str:
    cur = field_value(b, "Carried")
    if cur:
        orig = re.search(r"\(originally ([^)]+)\)", cur)
        first = cur.split()[0]
        new = f"{carry_name} (originally {orig.group(1) if orig else first})"
        return re.sub(r"^\*\*Carried:\*\*.*$", f"**Carried:** {new}", b, count=1, flags=re.M)
    return b.rstrip("\n") + f"\n**Carried:** {carry_name}\n"


def cmd_synth(a) -> None:
    p = a.pass_name
    pdir = CACHE / p
    prm = load_params(pdir)
    reports = lines_of(pdir / "local-reports.txt")
    if NONZERO.search(read(pdir / "integration.md")):
        reports.append(str(pdir / "integration.md"))
    write_lines(pdir / "reports.txt", reports)
    rows = loccheck(reports)
    write_lines(pdir / "loccheck.tsv", ["\t".join(r) for r in rows])
    fb = CACHE / f"{p}.md"
    carry = prm["prior"]
    if not reports:
        blocks = [carried_block(b, Path(carry).name) for b in split_blocks(read(Path(carry)))
                  if head(b).group(1) == " "] if carry != "none" else []
        write_feedback(fb, p, blocks, len(blocks), [], prm)
        emit(SYNTH="skip", FEEDBACK=fb, CARRIED=len(blocks))
        return
    env = load_env()
    prior_blocks = split_blocks(read(Path(carry))) if carry != "none" else []
    carry_open = [carried_block(b, Path(carry).name) for b in prior_blocks if head(b).group(1) == " "]
    (pdir / "carry_open.md").write_text("\n".join(carry_open) if carry_open else "_None._\n")
    fixed = []
    for b in prior_blocks:
        m = head(b)
        if m.group(1) == "x":
            chain = field_value(b, "Chain")
            fixed.append(f"- F{m.group(2)} · {m.group(3)} · {field_value(b, 'Location')}"
                         f"{' · Chain: ' + chain if chain else ''} — {first_sentence(field_value(b, 'Issue') or '', 200)}")
    (pdir / "fixed_index.md").write_text("\n".join(fixed) + "\n" if fixed else "_None._\n")
    packet = pdir / "synthesis.packet.md"
    packet.write_text("\n".join([
        f"# Synthesis job — {p}", "",
        f"- reports_list: {pdir / 'reports.txt'}",
        f"- loccheck: {pdir / 'loccheck.tsv'} (report<TAB>finding<TAB>OK | MOVED:<line> | STALE | SKIP<TAB>location)",
        f"- carry_from: {carry} (do not read it whole — use the two files below)",
        f"- carry_open: {pdir / 'carry_open.md'} ({len(carry_open)} open findings, already marked **Carried:**)",
        f"- fixed_index: {pdir / 'fixed_index.md'} ({len(fixed)} fixes the implementator made — the chain sources)",
        f"- feedback_path: {fb}",
        f"- pass: {p}",
        f"- target: {env.get('TARGET') or 'diff vs ' + env.get('BASE_REF', 'main')}",
        f"- scope: {len(prm['files'].splitlines())} files · mode {prm['mode']}",
    ]) + "\n")
    emit(SYNTH="run", PACKET=packet, REPORTS=len(reports), STALE=sum(r[2] == "STALE" for r in rows),
         MOVED=sum(r[2].startswith("MOVED") for r in rows))


# ───────────────────────────── implementator snapshots ─────────────────────────────

def cmd_snapshot(a) -> None:
    n = a.n
    snap, pre, fbf = CACHE / f"snap-{n}.txt", CACHE / f"pre-{n}.txt", CACHE / f"impl-{n}.feedback"
    if not snap.exists():
        s = run("git", "stash", "create").stdout.strip() or run("git", "rev-parse", "HEAD").stdout.strip()
        snap.write_text(s + "\n")
    if not pre.exists():
        files = set(lines_of(CACHE / "files.txt")) | set(lines_of(CACHE / "docs.txt")) | set(porcelain_paths())
        out = []
        for f in sorted(files):
            if (ROOT / f).is_file():
                out.append(f"{run('git', 'hash-object', '-w', f).stdout.strip()} {f}")
        write_lines(pre, out)
    if not fbf.exists():
        fbf.write_text(Path(a.feedback).name + "\n")
    emit(SNAP=read(snap).strip(), FILES=len(lines_of(pre)), FEEDBACK=CACHE / read(fbf).strip())


def compute_touched(n: int) -> tuple[list[str], list[str]]:
    before = {}
    for line in lines_of(CACHE / f"pre-{n}.txt"):
        h, _, p = line.partition(" ")
        before[p] = h
    touched = set()
    for p, h in before.items():
        cur = run("git", "hash-object", p).stdout.strip() if (ROOT / p).is_file() else ""
        if cur != h:
            touched.add(p)
    touched |= {p for p in porcelain_paths() if p not in before}
    touched_list = sorted(t for t in touched if (ROOT / t).is_file())
    write_lines(CACHE / f"touched-{n}.txt", touched_list)
    append_triage(touched_list)
    docs = lines_of(CACHE / "docs.txt")
    new_docs = [t for t in touched_list if t.endswith(".md") and not re.match(r"^(code-review/|\.claude/)", t)
                and t not in docs]
    if new_docs:
        write_lines(CACHE / "docs.txt", docs + new_docs)
    rows = triage_rows()
    return touched_list, [t for t in touched_list if t in rows]


# ───────────────────────────── record / next ─────────────────────────────

def parse_kv(line: str) -> dict[str, str]:
    return dict(m.groups() for m in re.finditer(r"([A-Z_]+)=(\S+)", line))


def cmd_record(a) -> None:
    if a.kind == "review":
        p = a.name
        fb = CACHE / f"{p}.md"
        if not fb.exists():
            die(f"missing feedback file {fb}")
        c = count(fb)
        local = len(lines_of(CACHE / p / "jobs.tsv"))
        integ = "yes" if done(CACHE / p / "integration.md") else "no"
        append_ledger("review", p, FEEDBACK=fb.name, LOCAL=local, INTEGRATION=integ,
                      **{k: c[k] for k in ("TOTAL", "OPEN", "CRITICAL", "HIGH", "MEDIUM", "LOW", "DECISIONS", "CARRIED")})
        emit(PASS=p, TOTAL=c["TOTAL"], OPEN=c["OPEN"], CRITICAL=c["CRITICAL"], HIGH=c["HIGH"], MEDIUM=c["MEDIUM"],
             LOW=c["LOW"], DECISIONS=c["DECISIONS"], CARRIED=c["CARRIED"], FIXABLE=c["FIXABLE"])
    elif a.kind == "implement":
        n = int(a.name)
        kv = parse_kv(a.line or "")
        if "FIXED" not in kv:
            die("unparseable implementator result line")
        (CACHE / f"impl-{n}.done").write_text((a.line or "").strip() + "\n")
        touched, reviewable = compute_touched(n)
        append_ledger("implement", str(n), FEEDBACK=Path(kv.get("FEEDBACK_FILE", "?")).name,
                      FIXED=kv.get("FIXED", "0"), BLOCKED=kv.get("BLOCKED", "0"), REMAINING=kv.get("REMAINING", "0"),
                      DECISIONS=kv.get("DECISIONS", "0"), VERIFY=kv.get("VERIFY", "n/a"),
                      TOUCHED=len(touched), REVIEWABLE=len(reviewable))
        emit(IMPLEMENT=n, FIXED=kv.get("FIXED"), REMAINING=kv.get("REMAINING"), TOUCHED=len(touched),
             REVIEWABLE=len(reviewable))
    elif a.kind == "ratelimit":
        (CACHE / "RESUME_AT.txt").write_text((a.line or "").strip() + "\n")
        append_ledger("ratelimit", "-")
        emit(RECORDED="ratelimit")


def finish(outcome: str, c: dict[str, int]) -> None:
    failed = lines_of(CACHE / "failed.txt")
    degraded = any(e.kv.get("VERIFY", "").startswith("scoped-unit-only") for e in impl_entries())
    emit(ACTION="FINISH", OUTCOME=outcome, OPEN=c["OPEN"], DECISIONS=c["DECISIONS"],
         INCOMPLETE="yes" if failed or degraded else "no")


def cmd_next(_a) -> None:
    env = load_env()
    led = ledger()
    max_it = int(env.get("MAX_ITERATIONS", "1") or 1)
    impls, reviews = impl_entries(), review_entries()
    n_impl = len(impls)
    nxt = n_impl + 1
    if (CACHE / f"snap-{nxt}.txt").exists() and (CACHE / f"impl-{nxt}.feedback").exists():
        fb = CACHE / read(CACHE / f"impl-{nxt}.feedback").strip()
        emit(ACTION="IMPLEMENT", N=nxt, FEEDBACK=fb, MODEL="opus" if count(fb)["RISKY"] else "sonnet",
             NOTE="resuming_interrupted_pass")
        return
    if not reviews:
        emit(ACTION="REVIEW", PASS="iter-0")
        return
    i_work = max(i for i, e in enumerate(led) if e.kind in ("review", "implement"))
    last_work = led[i_work]
    resumed = any(e.kind in ("continue", "extra") for e in led[i_work + 1:])
    if last_work.kind == "implement" and int(last_work.kv.get("REVIEWABLE", "0")) > 0:
        emit(ACTION="REVIEW", PASS=f"iter-{last_work.name}")
        return
    fb = CACHE / reviews[-1].kv["FEEDBACK"]
    c = count(fb)
    if env.get("REVIEW_ONLY") == "true" and n_impl == 0 and c["OPEN"] > 0:
        return finish("reviewed", c)
    if not resumed and impls and int(impls[-1].kv.get("FIXED", "0")) == 0 and c["FIXABLE"] > 0:
        return finish("stuck", c)
    if c["FIXABLE"] > 0 and n_impl < max_it:
        emit(ACTION="IMPLEMENT", N=nxt, FEEDBACK=fb, MODEL="opus" if c["RISKY"] else "sonnet")
        return
    if n_impl > 0 and not any(e.name == "sweep" for e in reviews) and sweep_files():
        emit(ACTION="REVIEW", PASS="sweep")
        return
    if c["OPEN"] == 0:
        outcome = "clean"
    elif c["FIXABLE"] == 0:
        outcome = "decisions" if c["DECISIONS"] else "residual-blocked"
    else:
        outcome = "capped"
    finish(outcome, c)


# ───────────────────────────── reporter input, summary, decisions ─────────────────────────────

def feedback_files() -> list[Path]:
    seen, out = set(), []
    for e in review_entries():
        f = CACHE / e.kv["FEEDBACK"]
        if f not in seen and f.exists():
            seen.add(f)
            out.append(f)
    return out


def unique_findings() -> list[tuple[str, str, str, int]]:
    """(status, block, source file, source F#) per distinct finding, first-seen order."""
    files = feedback_files()
    latest: dict[tuple[str, str], tuple[str, Path]] = {}
    order: list[tuple[str, str]] = []
    for f in files:
        for b in split_blocks(read(f)):
            k = issue_key(b)
            if k not in latest:
                order.append(k)
            latest[k] = (b, f)
    last_file = files[-1] if files else None
    out = []
    for k in order:
        b, f = latest[k]
        m = head(b)
        if m.group(1) == "x":
            status = "DONE"
        elif f != last_file:
            status = "SUPERSEDED"
        elif field_value(b, "Decision needed") is not None and field_value(b, "Decision") is None:
            status = "DECISION"
        elif field_value(b, "Blocked") is not None and field_value(b, "Decision") is None:
            status = "SKIPPED"
        else:
            status = "TODO"
        out.append((status, b, f.name, int(m.group(2))))
    return out


def cmd_consolidate(a) -> None:
    env = load_env()
    items = unique_findings()
    reviews, impls = review_entries(), impl_entries()
    n_files = len(lines_of(CACHE / "files.txt"))
    scope = env.get("TARGET") or f"{n_files} files — diff vs {env.get('BASE_REF', 'main')}"
    passes = (f"{len(reviews)} reviewer passes ({sum(int(e.kv.get('LOCAL', '0')) for e in reviews)} local jobs + "
              f"{sum(e.kv.get('INTEGRATION') == 'yes' for e in reviews)} integration), {len(impls)} implementator passes")
    parts = [f"- branch: {a.branch}", f"- target_slug: {env.get('TARGET_SLUG')}", f"- scope: {scope}",
             f"- outcome: {a.outcome}", f"- passes: {passes}", "",
             f"# Consolidated findings — {len(items)} distinct", ""]
    for status, b, src, fid in items:
        if status == "SUPERSEDED":
            continue
        b = re.sub(r"^\*\*Carried:\*\*.*\n?", "", b, flags=re.M)
        first, rest = b.split("\n", 1)
        parts.append(f"{first}\n**Status:** {status}\n**Source:** {src} F{fid}\n{rest}")
    out = CACHE / "consolidated.md"
    out.write_text("\n".join(parts) + "\n")
    tally = {s: sum(1 for x in items if x[0] == s) for s in ("DONE", "TODO", "SKIPPED", "DECISION", "SUPERSEDED")}
    emit(CONSOLIDATED=out, FINDINGS=len(items) - tally["SUPERSEDED"], **tally)


def offer_extra(c: dict[str, int]) -> tuple[bool, str]:
    led = ledger()
    k = sum(e.kind == "extra" for e in led)
    finishes = [e for e in led if e.kind == "finish"]
    impls = impl_entries()
    if c["FIXABLE"] == 0:
        return False, "nothing_fixable_left"
    if k >= 2:
        return False, "two_extra_cycles_used"
    if not impls or int(impls[-1].kv.get("FIXED", "0")) == 0:
        return False, "last_fix_pass_fixed_nothing"
    if finishes and c["OPEN"] >= int(finishes[-1].kv.get("OPEN", "0")):
        return False, "open_count_did_not_decrease"
    return True, "ok"


def cmd_summary(a) -> None:
    env = load_env()
    reviews, impls = review_entries(), impl_entries()
    fb = CACHE / reviews[-1].kv["FEEDBACK"] if reviews else None
    c = count(fb) if fb else count(Path("/nonexistent"))
    blocks = split_blocks(read(fb)) if fb else []
    open_blocks = [b for b in blocks if head(b).group(1) == " "]
    failed = lines_of(CACHE / "failed.txt")
    verify = [e.kv.get("VERIFY", "n/a") for e in impls]
    pkgs = sorted({p for v in verify if v.startswith("scoped:") for p in v.split(":", 1)[1].split(",")})
    if not impls:
        vtext = "n/a — review only / nothing compilable changed"
    elif int(impls[-1].kv.get("REMAINING", "0")) > 0 and impls[-1].kv.get("VERIFY", "n/a") == "n/a":
        vtext = "NOT verified — the last fix pass returned with open findings and no verify run"
    elif any(v.startswith("scoped-unit-only") for v in verify):
        vtext = "scoped unit tests only — Docker was down, container-backed tests did not run"
    elif pkgs:
        vtext = f"scoped: {', '.join(pkgs)} — full `cargo test --workspace` still owed on CI"
    else:
        vtext = "n/a — nothing compilable changed"
    offer, why = offer_extra(c)
    outcome = a.outcome
    incomplete = bool(failed) or any(v.startswith("scoped-unit-only") for v in verify)
    target = env.get("TARGET") or f"diff vs {env.get('BASE_REF', 'main')}"
    local_jobs = sum(int(e.kv.get("LOCAL", "0")) for e in reviews)
    integ = sum(e.kv.get("INTEGRATION") == "yes" for e in reviews)
    rep = parse_kv(a.report or "")
    L = [f"# Review Loop Result", "",
         f"**Target:** {target} · {len(lines_of(CACHE / 'files.txt'))} files · mode {env.get('MODE')}",
         f"**Outcome:** {outcome}{' (incomplete — see notes)' if incomplete else ''}",
         f"**Open findings:** {c['OPEN']} ({c['CRITICAL']} critical, {c['HIGH']} high) · decisions needed: {c['DECISIONS']}",
         f"**Passes:** {len(reviews)} reviewer ({local_jobs} LOCAL jobs, {integ} integration) · "
         f"{len(impls)}/{env.get('MAX_ITERATIONS')} implementator",
         f"**Verification:** {vtext}",
         f"**Report:** {rep.get('REPORT', 'not written')}"
         f"{' (appended)' if rep.get('APPENDED') == 'true' else ' (new)' if rep.get('REPORT') else ''}", ""]
    undecided = [b for b in open_blocks if field_value(b, "Decision needed") and not field_value(b, "Decision")]
    if undecided:
        L += ["## Decisions needed", "", "| # | Severity | Location | Question and options |", "|:--|:--|:--|:--|"]
        for b in undecided:
            m = head(b)
            L.append(f"| F{m.group(2)} | {m.group(3)} | `{(location(b) or ('?',))[0]}` | "
                     f"{field_value(b, 'Decision needed').replace('|', '/')} |")
        L.append("")
    L += ["## Open findings", ""]
    if not open_blocks:
        L += ["**None — nothing left to fix.**", ""]
    else:
        L += ["| # | Severity | Domain | Location | Issue |", "|:--|:--|:--|:--|:--|"]
        for b in open_blocks:
            m = head(b)
            tag = " (decision)" if b in undecided else " (blocked)" if field_value(b, "Blocked") else ""
            L.append(f"| F{m.group(2)}{tag} | {m.group(3)} | {field_value(b, 'Domain') or '?'} | "
                     f"{field_value(b, 'Location') or '?'} | {first_sentence(field_value(b, 'Issue') or '', 160).replace('|', '/')} |")
        L += ["", f"Full detail: `{fb}`", ""]
    fixed = [(b, src) for status, b, src, _ in unique_findings() if status == "DONE"]
    if fixed:
        rank = {"Critical": 0, "High": 1, "Medium": 2, "Low": 3}
        fixed.sort(key=lambda x: rank.get(head(x[0]).group(3), 9))
        L += [f"## Fixed this run ({len(fixed)})", ""]
        for b, src in fixed[:12]:
            m = head(b)
            L.append(f"- {m.group(3)} · {field_value(b, 'Location')} — {first_sentence(field_value(b, 'Issue') or '', 110)}")
        if len(fixed) > 12:
            L.append(f"- … {len(fixed) - 12} more in the report")
        L.append("")
    L += ["## Passes", "", "| Pass | Role | LOCAL jobs | Total | Crit | High | Med | Low | Fixed | Blocked |",
          "|:--|:--|--:|--:|--:|--:|--:|--:|--:|--:|"]
    for e in ledger():
        if e.kind == "review":
            kv = e.kv
            L.append(f"| {e.name} | {'sweep' if e.name == 'sweep' else 'review' if e.name == 'iter-0' else 'regression'} | "
                     f"{kv.get('LOCAL')}{' + integration' if kv.get('INTEGRATION') == 'yes' else ''} | {kv.get('TOTAL')} | "
                     f"{kv.get('CRITICAL')} | {kv.get('HIGH')} | {kv.get('MEDIUM')} | {kv.get('LOW')} | — | — |")
        elif e.kind == "implement":
            L.append(f"| {e.name} | implementator | — | — | | | | | {e.kv.get('FIXED')} | {e.kv.get('BLOCKED')} |")
    notes = []
    if failed:
        notes.append(f"- Jobs that never completed (their files were not fully reviewed): {', '.join(failed)}")
    if (CACHE / "RESUME_AT.txt").exists():
        notes.append(f"- Rate limit hit: {read(CACHE / 'RESUME_AT.txt').strip()} — resume with `/review --continue`")
    dropped = sum(len(re.findall(r"^- ", read(f).split("## Dropped", 1)[1], re.M))
                  for f in feedback_files() if "## Dropped" in read(f))
    if dropped:
        notes.append(f"- Synthesis dropped {dropped} stale finding(s) over the run")
    if a.partial:
        notes.append(f"- Partial: the run stopped before it finished (last ledger entry "
                     f"`{ledger()[-1].kind}:{ledger()[-1].name}`); findings above are as of `{fb.name if fb else 'none'}` "
                     f"and later in-flight passes are not reflected — resume with `/review --continue`")
    else:
        notes.append(f"- Another fix cycle: {'can be offered' if offer else 'not offered (' + why.replace('_', ' ') + ')'}")
    L += ["", "## Notes", ""] + notes
    out = CACHE / "summary.md"
    out.write_text("\n".join(L) + "\n")
    if not a.partial:
        append_ledger("finish", outcome, OPEN=c["OPEN"])
    emit(OUTCOME=outcome, OPEN=c["OPEN"], CRITICAL=c["CRITICAL"], HIGH=c["HIGH"], DECISIONS=c["DECISIONS"],
         INCOMPLETE="yes" if incomplete else "no", OFFER_EXTRA="yes" if offer else "no",
         REPORT=rep.get("REPORT", "none"), SUMMARY=out)


def latest_feedback() -> Path:
    reviews = review_entries()
    if not reviews:
        die("no feedback file yet")
    return CACHE / reviews[-1].kv["FEEDBACK"]


def cmd_decisions(_a) -> None:
    fb = latest_feedback()
    rows = []
    for b in split_blocks(read(fb)):
        m = head(b)
        need = field_value(b, "Decision needed")
        if m.group(1) == " " and need and not field_value(b, "Decision"):
            rows.append(f"F{m.group(2)}\t{m.group(3)}\t{(location(b) or ('?',))[0]}\t{need}")
    emit(FEEDBACK=fb, DECISIONS=len(rows))
    for r in rows:
        print(r)


def cmd_decide(a) -> None:
    fb = latest_feedback()
    text = read(fb)
    m = re.search(rf"^### \[ \] {re.escape(a.fid)} · .*$", text, re.M)
    if not m:
        die(f"no open finding {a.fid} in {fb.name}")
    nxt = re.compile(r"^(### \[[ x]\] F\d+ · |## )", re.M).search(text, m.end())
    end = nxt.start() if nxt else len(text)
    block = text[m.start():end]
    stamp = f"**Decision:** {a.text.strip()} (owner, {date.today().isoformat()})"
    need = re.search(r"^\*\*Decision needed:\*\*.*$", block, re.M)
    if need:
        block = block[:need.end()] + "\n" + stamp + block[need.end():]
    else:
        block = block.rstrip("\n") + "\n" + stamp + "\n\n"
    fb.write_text(text[:m.start()] + block + text[end:])
    emit(DECIDED=a.fid, FEEDBACK=fb)


# ───────────────────────────── status, gate, cleanup ─────────────────────────────

def cmd_status(_a) -> None:
    if not CACHE.exists():
        emit(STATUS="no-run")
        return
    newest = max((p.stat().st_mtime for p in CACHE.rglob("*") if p.is_file()), default=0)
    age = int(time.time() - newest) if newest else -1
    led = ledger()
    dirs = sorted((d for d in CACHE.iterdir() if d.is_dir() and (d / "jobs.tsv").exists()),
                  key=lambda d: d.stat().st_mtime)
    pass_info = "none"
    if dirs:
        d = dirs[-1]
        rows = [line.split("\t") for line in lines_of(d / "jobs.tsv")]
        pass_info = f"{d.name}:{sum(done(Path(r[4])) for r in rows)}/{len(rows)}"
        if (d / "integration.packet.md").exists():
            pass_info += f",integration={'done' if done(d / 'integration.md') else 'pending'}"
        if (CACHE / f"{d.name}.md").exists():
            pass_info += ",synthesized"
    n_impl = len(impl_entries())
    impl = f"running:{n_impl + 1}" if (CACHE / f"snap-{n_impl + 1}.txt").exists() else f"done:{n_impl}"
    emit(STATUS="ok", LAST_ENTRY=f"{led[-1].kind}:{led[-1].name}" if led else "none", PASS=pass_info,
         IMPL=impl, IDLE_SECS=age)


def cmd_gate(_a) -> None:
    after = porcelain()
    write_lines(CACHE / "after.txt", after)
    base = set(lines_of(CACHE / "baseline.txt"))
    touched = [line[3:] for line in after if line not in base]
    pre = [line[3:] for line in after if line in base]
    loop_edits = {f for p in CACHE.glob("touched-*.txt") for f in lines_of(p)}
    mixed = [p for p in pre if (p.split(" -> ")[-1]) in loop_edits]
    out = ["TOUCHED (made by this loop — stage these by path):"] + [f"  {p}" for p in touched] + \
          ["PRE-EXISTING (left unstaged):"] + [f"  {p}" for p in pre if p not in mixed] + \
          ["MIXED (pre-existing edits the loop changed again — stage only if the user says so):"] + [f"  {p}" for p in mixed]
    write_lines(CACHE / "gate.txt", out)
    emit(TOUCHED=len(touched), PRE_EXISTING=len(pre) - len(mixed), MIXED=len(mixed), LIST=CACHE / "gate.txt")


def cmd_timeout(a) -> None:
    """Run a command in its own process group; kill the whole group after `seconds`."""
    argv = a.argv[1:] if a.argv and a.argv[0] == "--" else a.argv
    if not argv:
        die("timeout needs a command")
    proc = subprocess.Popen(argv, start_new_session=True)

    def stop(*_):
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass

    signal.signal(signal.SIGTERM, lambda *_: (stop(), sys.exit(143)))
    try:
        sys.exit(proc.wait(timeout=a.seconds))
    except subprocess.TimeoutExpired:
        stop()
        try:
            proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
        print(f"TIMEOUT after {a.seconds}s — killed the whole process group", file=sys.stderr)
        sys.exit(124)


def cmd_docker_up(_a) -> None:
    if run("docker", "info").returncode == 0:
        emit(DOCKER="up")
        return
    run("open", "-a", "OrbStack")
    if run("pgrep", "-x", "OrbStack").returncode != 0:
        run("open", "-a", "Docker")
    for _ in range(45):
        time.sleep(2)
        if run("docker", "info").returncode == 0:
            emit(DOCKER="up", STARTED="yes")
            return
    emit(DOCKER="down")


def cmd_cleanup(_a) -> None:
    self_pgid = os.getpgid(0)
    reaped = 0
    for pid in run("pgrep", "-f", "review.py timeout").stdout.split():
        if int(pid) != os.getpid():
            try:
                os.kill(int(pid), signal.SIGTERM)
                reaped += 1
            except ProcessLookupError:
                pass
    for pid in run("pgrep", "-f", "caffeinate -i bash -c").stdout.split():
        try:
            pgid = os.getpgid(int(pid))
        except (ProcessLookupError, ValueError):
            continue
        if pgid != self_pgid:
            try:
                os.killpg(pgid, signal.SIGTERM)
                reaped += 1
            except ProcessLookupError:
                pass
    removed = running = 0
    if shutil.which("docker") and run("docker", "info").returncode == 0:
        ids = run("docker", "ps", "-aq", "--filter", "status=exited", "--filter", "ancestor=postgres:16-alpine").stdout.split()
        if ids:
            run("docker", "rm", "-f", *ids)
            removed = len(ids)
        running = len(run("docker", "ps", "-q", "--filter", "ancestor=postgres:16-alpine").stdout.split())
    emit(REAPED=reaped, CONTAINERS_REMOVED=removed, CONTAINERS_RUNNING=running)


# ───────────────────────────── CLI ─────────────────────────────

def main() -> None:
    ap = argparse.ArgumentParser(prog="review.py", description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    s = sub.add_parser("init", help="fresh cache, or prepare a --continue run")
    g = s.add_mutually_exclusive_group(required=True)
    g.add_argument("--fresh", action="store_true")
    g.add_argument("--continue", dest="cont", action="store_true")
    s.add_argument("--iterations", type=int)
    s.add_argument("--extra", action="store_true", help="an extra cycle granted at the decision gate")
    s.add_argument("--fix", action="store_true", help="turn a --review-only run into a fix run")
    s.set_defaults(fn=cmd_init)
    s = sub.add_parser("scope", help="resolve scope + triage (Phase 0)")
    s.add_argument("--base", default="main")
    s.add_argument("--target", default="")
    s.add_argument("--max-files", type=int, default=40)
    s.add_argument("--iterations", type=int, default=3)
    s.add_argument("--review-only", action="store_true")
    s.set_defaults(fn=cmd_scope)
    s = sub.add_parser("drop-domain")
    s.add_argument("domain")
    s.set_defaults(fn=cmd_drop_domain)
    s = sub.add_parser("next", help="the next loop action")
    s.set_defaults(fn=cmd_next)
    s = sub.add_parser("jobs", help="write packets; print the LOCAL jobs to spawn")
    s.add_argument("pass_name")
    s.set_defaults(fn=cmd_jobs)
    s = sub.add_parser("collect", help="check completion markers")
    s.add_argument("pass_name")
    s.add_argument("--stage", type=int, choices=(1, 2), default=1)
    s.add_argument("--final", action="store_true")
    s.set_defaults(fn=cmd_collect)
    s = sub.add_parser("synth", help="location check; short-circuit or write the synthesis packet")
    s.add_argument("pass_name")
    s.set_defaults(fn=cmd_synth)
    s = sub.add_parser("snapshot")
    s.add_argument("n", type=int)
    s.add_argument("feedback")
    s.set_defaults(fn=cmd_snapshot)
    s = sub.add_parser("record")
    s.add_argument("kind", choices=("review", "implement", "ratelimit"))
    s.add_argument("name")
    s.add_argument("line", nargs="?")
    s.set_defaults(fn=cmd_record)
    s = sub.add_parser("count")
    s.add_argument("file")
    s.set_defaults(fn=lambda a: emit(**count(Path(a.file))))
    s = sub.add_parser("consolidate", help="distinct findings with status, for the reporter")
    s.add_argument("--branch", default=run("git", "branch", "--show-current").stdout.strip())
    s.add_argument("--outcome", default="?")
    s.set_defaults(fn=cmd_consolidate)
    s = sub.add_parser("summary", help="write summary.md for the main conversation")
    s.add_argument("--outcome", required=True)
    s.add_argument("--report", default="")
    s.add_argument("--partial", action="store_true",
                   help="the run stopped early: write summary.md without recording a finish")
    s.set_defaults(fn=cmd_summary)
    s = sub.add_parser("decisions", help="findings waiting for an owner decision")
    s.set_defaults(fn=cmd_decisions)
    s = sub.add_parser("decide", help="record an owner decision")
    s.add_argument("fid")
    s.add_argument("text")
    s.set_defaults(fn=cmd_decide)
    s = sub.add_parser("status")
    s.set_defaults(fn=cmd_status)
    s = sub.add_parser("gate")
    s.set_defaults(fn=cmd_gate)
    s = sub.add_parser("cleanup")
    s.set_defaults(fn=cmd_cleanup)
    s = sub.add_parser("timeout", help="run a command in its own process group with a hard time limit")
    s.add_argument("seconds", type=int)
    s.add_argument("argv", nargs=argparse.REMAINDER)
    s.set_defaults(fn=cmd_timeout)
    s = sub.add_parser("docker-up", help="make sure Docker is running (starts OrbStack/Docker Desktop)")
    s.set_defaults(fn=cmd_docker_up)
    a = ap.parse_args()
    if a.command not in ("init", "status", "timeout", "docker-up", "cleanup") and not CACHE.exists():
        die(f"no cache at {CACHE} — run init --fresh first")
    a.fn(a)


if __name__ == "__main__":
    main()
