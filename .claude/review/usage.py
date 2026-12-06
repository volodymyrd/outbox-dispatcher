#!/usr/bin/env python3
"""Token cost (and, with --compare, review yield) of /review runs, from Claude Code transcripts.

Usage:
  python3 .claude/review/usage.py                   # the latest run: newest fresh /review session onward
  python3 .claude/review/usage.py --since 2026-12-07
  python3 .claude/review/usage.py <session-id> ...
  python3 .claude/review/usage.py --compare         # latest run vs the 2026-12-05/06 baseline + signals

Cost unit: Opus-input-equivalent tokens (cache read 0.1x, 5m cache write 1.25x, 1h write 2x,
output 5x; Sonnet 0.6x, Haiku 0.2x). Nested agents are included (they share the session's subagents/).
"""
import glob
import json
import os
import re
import subprocess
import sys
from collections import defaultdict
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip())
PROJ = os.path.expanduser("~/.claude/projects/" + str(ROOT).replace("/", "-").replace(".", "-"))
CACHE = Path(os.environ.get("REVIEW_CACHE") or ROOT / ".claude" / ".review-cache")
MAIN = "main conversation"

# 2026-12-05/06 run on fix/commit-order-gap, before the redesign: (agents, turns, cost M, findings)
BASELINE = {
    MAIN: (9, 390, 7.31, None),
    "review-rust": (65, 487, 6.83, 27),
    "review-db": (38, 307, 4.27, 17),
    "review-security": (51, 251, 2.79, 0),
    "review-integration": (8, 187, 2.44, 27),
    "synthesis-reviewer": (8, 61, 0.90, None),
    "code-implementator": (8, 114, 0.65, None),
    "review-reporter": (8, 46, 0.59, None),
    "review-coverage": (9, 45, 0.49, 4),
}
BASELINE_RUN = dict(total=26.26, agents=204, fix_passes=8, review_passes=8, findings=66, wall="~14h incl. overnight")


def usage(path):
    msgs = {}
    for line in open(path, errors="replace"):
        try:
            d = json.loads(line)
        except ValueError:
            continue
        m = d.get("message") or {}
        if d.get("type") == "assistant" and m.get("usage") and m.get("model") != "<synthetic>":
            msgs[m.get("id") or d.get("uuid")] = (m["usage"], m.get("model", "?"))
    w, turns, model = 0.0, 0, "?"
    for u, model in msgs.values():
        c1 = (u.get("cache_creation") or {}).get("ephemeral_1h_input_tokens", 0) or 0
        c5 = (u.get("cache_creation_input_tokens", 0) or 0) - c1
        f = 0.6 if "sonnet" in model else 0.2 if "haiku" in model else 1.0
        w += f * ((u.get("input_tokens", 0) or 0) + 1.25 * c5 + 2 * c1
                  + 0.1 * (u.get("cache_read_input_tokens", 0) or 0) + 5 * (u.get("output_tokens", 0) or 0))
        turns += 1
    return w, turns, model


def first_command(path):
    """'<name> <args>' of the session's first slash command, or ''."""
    for line in open(path, errors="replace"):
        try:
            d = json.loads(line)
        except ValueError:
            continue
        if d.get("type") != "user":
            continue
        c = d["message"]["content"]
        if not isinstance(c, str):   # tool results can quote other sessions' commands
            c = "".join(b.get("text", "") for b in c if isinstance(b, dict) and b.get("type") == "text")
        text = c
        m = re.search(r"<command-name>/?([\w:-]+)</command-name>", text)
        if m and m.group(1) not in ("login", "effort", "model", "clear", "usage", "config"):
            a = re.search(r"<command-args>(.*?)</command-args>", text, re.S)
            return f"{m.group(1)} {a.group(1).strip() if a else ''}".strip()
    return ""


def select_sessions(args):
    if args[:1] == ["--since"]:
        since = datetime.fromisoformat(args[1]).replace(tzinfo=timezone.utc).timestamp()
        return [p for p in all_sessions() if os.path.getmtime(p) >= since and is_review(p)]
    if args:
        return [os.path.join(PROJ, s + ".jsonl") for s in args]
    runs = [p for p in all_sessions() if is_review(p)]
    fresh = [i for i, p in enumerate(runs) if "--continue" not in first_command(p)]
    return runs[fresh[-1]:] if fresh else runs[-1:]


def all_sessions():
    return sorted(glob.glob(os.path.join(PROJ, "*.jsonl")), key=os.path.getmtime)


def is_review(p):
    cmd = first_command(p)
    return cmd == "review" or cmd.startswith("review ")


def measure(sessions):
    by_type = defaultdict(lambda: [0, 0, 0.0, "?"])
    for s in sessions:
        rows = [(MAIN, s)] + [(json.load(open(m)).get("agentType", "?"), m.replace(".meta.json", ".jsonl"))
                              for m in glob.glob(os.path.join(s[:-6], "subagents", "*.meta.json"))]
        for kind, path in rows:
            w, t, m = usage(path)
            a = by_type[kind]
            a[0] += 1
            a[1] += t
            a[2] += w
            a[3] = m
    return by_type


def review_yield():
    """Findings per report domain and pass stats from the review cache (the latest run)."""
    found, jobs = defaultdict(int), defaultdict(int)
    for rep in glob.glob(str(CACHE / "*" / "local" / "*.md")) + glob.glob(str(CACHE / "*" / "integration.md")):
        m = re.search(r"<!-- DOMAIN=(\w+).*?COUNT=(\d+)", Path(rep).read_text(errors="replace"))
        if m:
            jobs[m.group(1)] += 1
            found[m.group(1)] += int(m.group(2))
    ledger = [line.split() for line in (CACHE / "ledger.txt").read_text().splitlines()] \
        if (CACHE / "ledger.txt").exists() else []
    kv = lambda parts: dict(p.split("=", 1) for p in parts[2:] if "=" in p)
    reviews = [(p[1], kv(p)) for p in ledger if p[0] == "review"]
    impls = [(p[1], kv(p)) for p in ledger if p[0] == "implement"]
    new = sum(int(k.get("TOTAL", 0)) - int(k.get("CARRIED", 0)) for _, k in reviews)
    last = CACHE / reviews[-1][1]["FEEDBACK"] if reviews else None
    text = "".join(Path(f).read_text(errors="replace") for f in glob.glob(str(CACHE / "*.md"))
                   if Path(f).name not in ("summary.md", "consolidated.md"))
    return dict(found=found, jobs=jobs, reviews=reviews, impls=impls, new=new,
                chains=len(re.findall(r"^\*\*Chain:\*\*.*round [2-9]", text, re.M)),
                decisions=len(re.findall(r"^\*\*Decision needed:\*\*", text, re.M)),
                failed=len((CACHE / "failed.txt").read_text().split()) if (CACHE / "failed.txt").exists() else 0,
                open=len(re.findall(r"^### \[ \]", last.read_text(), re.M)) if last and last.exists() else None,
                sweep=next((int(k.get("TOTAL", 0)) - int(k.get("CARRIED", 0)) for n, k in reviews if n == "sweep"), None))


DOMAIN_OF = {"review-rust": "rust", "review-db": "db", "review-security": "security", "review-coverage": "coverage",
             "review-light": "light", "review-integration": "integration"}


def compare(sessions, by_type):
    total = sum(a[2] for a in by_type.values()) / 1e6
    y = review_yield()
    b = BASELINE_RUN
    print(f"# /review run vs baseline\n")
    print(f"Sessions: {len(sessions)} ({', '.join(Path(s).stem[:8] for s in sessions)})  ·  cache: {CACHE}\n")
    print("| Metric | Baseline | This run | Change |\n|:--|--:|--:|--:|")
    rows = [("Total cost (M)", b["total"], round(total, 2)),
            ("Agents", b["agents"], sum(a[0] for a in by_type.values())),
            ("Fix passes", b["fix_passes"], len(y["impls"])),
            ("Review passes", b["review_passes"], len(y["reviews"])),
            ("New findings", b["findings"], y["new"]),
            ("Cost per finding (M)", round(b["total"] / b["findings"], 3),
             round(total / y["new"], 3) if y["new"] else "—")]
    for name, base, now in rows:
        ch = f"{100 * (now - base) / base:+.0f}%" if isinstance(now, (int, float)) and base else "—"
        print(f"| {name} | {base} | {now} | {ch} |")
    print(f"\nOpen at end: {y['open']} · decisions asked: {y['decisions']} · round≥2 chains: {y['chains']} · "
          f"failed jobs: {y['failed']} · sweep new findings: {y['sweep']}\n")
    print("| Agent type | n | turns/agent | cost (M) | share | findings | cost/finding | baseline cost | model |")
    print("|:--|--:|--:|--:|--:|--:|--:|--:|:--|")
    for k, (n, t, w, m) in sorted(by_type.items(), key=lambda kv: -kv[1][2]):
        d = DOMAIN_OF.get(k)
        f = y["found"].get(d) if d else None
        base = BASELINE.get(k)
        cpf = f"{w / 1e6 / f:.2f}" if f else ("∞" if f == 0 else "—")
        print(f"| {k} | {n} | {t / n:.1f} | {w / 1e6:.2f} | {100 * w / 1e6 / total:.0f}% | "
              f"{'—' if f is None else f} | {cpf} | {base[2] if base else '—'} | {m} |")
    print("\n## Signals")
    sig = []
    orch = sum(by_type[k][2] for k in (MAIN, "review-orchestrator") if k in by_type) / 1e6
    if orch / total > 0.15:
        sig.append(f"orchestration (main + review-orchestrator) is {100 * orch / total:.0f}% of cost (target < 15%)")
    for k, (n, t, w, m) in by_type.items():
        d = DOMAIN_OF.get(k)
        if d and n >= 4 and y["found"].get(d, 0) == 0:
            sig.append(f"{k}: {n} jobs, {w / 1e6:.2f}M, 0 findings — routing may be too broad")
        if k in BASELINE and BASELINE[k][1] / BASELINE[k][0] and t / n > 1.3 * BASELINE[k][1] / BASELINE[k][0]:
            sig.append(f"{k}: {t / n:.1f} turns/agent vs {BASELINE[k][1] / BASELINE[k][0]:.1f} before")
    if len(y["impls"]) > 3:
        sig.append(f"{len(y['impls'])} fix passes — check what the regression passes kept finding")
    if y["chains"]:
        sig.append(f"{y['chains']} round≥2 fix chains — escalation should have stopped them")
    if y["failed"]:
        sig.append(f"{y['failed']} jobs never completed — the run is incomplete")
    if y["sweep"]:
        sig.append(f"the sweep found {y['sweep']} new finding(s) the incremental passes missed")
    print("\n".join(f"- {s}" for s in sig) or "- none")


if __name__ == "__main__":
    args = [a for a in sys.argv[1:] if a != "--compare"]
    sessions = select_sessions(args)
    if not sessions:
        sys.exit("no /review session found")
    by_type = measure(sessions)
    if "--compare" in sys.argv:
        compare(sessions, by_type)
    else:
        total = sum(a[2] for a in by_type.values())
        print(f"sessions: {len(sessions)}  agents: {sum(a[0] for a in by_type.values())}  total: {total / 1e6:.2f}M\n")
        for k, (n, t, w, m) in sorted(by_type.items(), key=lambda kv: -kv[1][2]):
            print(f"{k:28} {n:4} {t:6} {w / 1e6:8.2f} {100 * w / total:5.1f}%  {m}")
