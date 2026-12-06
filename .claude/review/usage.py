#!/usr/bin/env python3
"""Token cost of /review runs, from Claude Code transcripts.

Usage:
  python3 .claude/review/usage.py                 # every session whose first prompt is /review
  python3 .claude/review/usage.py --since 2026-12-07
  python3 .claude/review/usage.py <session-id> ...

Cost unit: Opus-input-equivalent tokens (cache read 0.1x, 5m cache write 1.25x, 1h write 2x,
output 5x; Sonnet 0.6x, Haiku 0.2x). Baseline: the 2026-12-05/06 run cost 26.3M across 204 agents.
"""
import glob
import json
import os
import subprocess
import sys
from collections import defaultdict
from datetime import datetime, timezone

root = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip()
PROJ = os.path.expanduser("~/.claude/projects/" + root.replace("/", "-").replace(".", "-"))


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


def first_prompt(path):
    for line in open(path, errors="replace"):
        d = json.loads(line)
        if d.get("type") == "user" and not d.get("isMeta"):
            c = d["message"]["content"]
            text = c if isinstance(c, str) else json.dumps(c)
            if "<command-name>" in text or "local-command" not in text:
                return text
    return ""


args = sys.argv[1:]
since = None
if args[:1] == ["--since"]:
    since = datetime.fromisoformat(args[1]).replace(tzinfo=timezone.utc).timestamp()
    args = args[2:]
if args:
    sessions = [os.path.join(PROJ, s + ".jsonl") for s in args]
else:
    sessions = [p for p in sorted(glob.glob(os.path.join(PROJ, "*.jsonl")), key=os.path.getmtime)
                if (since is None or os.path.getmtime(p) >= since) and "<command-name>/review" in first_prompt(p)]

by_type = defaultdict(lambda: [0, 0, 0.0, "?"])
total = 0.0
for s in sessions:
    w, t, m = usage(s)
    a = by_type["ORCHESTRATOR (main conversation)"]
    a[0] += 1; a[1] += t; a[2] += w; a[3] = m
    total += w
    for meta in glob.glob(os.path.join(s[:-6], "subagents", "*.meta.json")):
        kind = json.load(open(meta)).get("agentType", "?")
        w, t, m = usage(meta.replace(".meta.json", ".jsonl"))
        a = by_type[kind]
        a[0] += 1; a[1] += t; a[2] += w; a[3] = m
        total += w

print(f"sessions: {len(sessions)}  agents: {sum(a[0] for a in by_type.values())}  "
      f"total: {total / 1e6:.2f}M (baseline 26.3M)\n")
print(f"{'agent type':34} {'n':>4} {'turns':>6} {'cost(M)':>8} {'share':>6}  model")
for k, (n, t, w, m) in sorted(by_type.items(), key=lambda kv: -kv[1][2]):
    print(f"{k:34} {n:4} {t:6} {w / 1e6:8.2f} {100 * w / max(total, 1):5.1f}%  {m}")
