#!/usr/bin/env python3
"""Checks the S2 package plan in 00-contract.md mechanically.

Reads four tables of the contract: the package table (§2.1: Id, Depends on, Lane, Files), the lanes
table, the hot-file table (File | Serialize (merge order) | Append-only (A)) and the waves table,
and checks that

  1. every dependency names a package, and the dependencies form a DAG;
  2. every package is in exactly one wave, and all its dependencies are in earlier waves;
  3. no two packages of one wave both restructure a hot file (the parallel rule);
  4. each hot file's restructuring packages are listed in the order of their waves;
  5. every package is in exactly one lane, its lane column agrees, and a lane's packages are in
     strictly increasing waves;
  6. every package the hot-file table names for a file lists that file in its Files column;
  7. the wave counts add up to the number of packages;
  8. a file that two packages list in their Files columns is in the hot-file table, which names
     both of them (so no shared file escapes the parallel rule);
  9. every other package the hot-file table names for a file that one package "(creates)"
     depends on the creator, directly or through others (it edits a file its branch would lack).

Then prints, per wave, where a restructuring package and an append-only one share a file (the
restructuring one merges first). Run: python3 docs/design/panel/check-plan.py
"""
import re
import sys
from pathlib import Path

DOC = Path(__file__).with_name("00-contract.md")
ID = re.compile(r"\b(?:CFG|PROTO|CORE|HLP|AUTH|TKIT|KIT|CMP|TEST|DEL|DOC)\.\d+\b")


def tables(text):
    """Yields (header cells, rows of cells) for every Markdown table."""
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        if lines[i].startswith("|") and i + 1 < len(lines) and re.match(r"^\|[-| :]+\|$", lines[i + 1]):
            header = cells(lines[i])
            rows = []
            j = i + 2
            while j < len(lines) and lines[j].startswith("|"):
                rows.append(cells(lines[j]))
                j += 1
            yield header, rows
            i = j
        else:
            i += 1


def cells(line):
    # Split on pipes that are not escaped (\|) and not inside backticks.
    out, cur, tick, k = [], "", False, 0
    s = line.strip()[1:-1]
    while k < len(s):
        c = s[k]
        if c == "\\" and k + 1 < len(s) and s[k + 1] == "|":
            cur += "|"
            k += 2
            continue
        if c == "`":
            tick = not tick
        if c == "|" and not tick:
            out.append(cur.strip())
            cur = ""
        else:
            cur += c
        k += 1
    out.append(cur.strip())
    return out


def expand(path):
    """Brace expansion, nested, with spaces after commas allowed."""
    m = re.search(r"\{", path)
    if not m:
        return [path.strip()]
    start = m.start()
    depth, k = 0, start
    parts, cur = [], ""
    while k < len(path):
        c = path[k]
        if c == "{":
            depth += 1
            if depth > 1:
                cur += c
        elif c == "}":
            depth -= 1
            if depth == 0:
                parts.append(cur)
                break
            cur += c
        elif c == "," and depth == 1:
            parts.append(cur)
            cur = ""
        else:
            cur += c
        k += 1
    head, tail = path[:start], path[k + 1:]
    out = []
    for p in parts:
        out.extend(expand(head + p.strip() + tail))
    return out


def paths_in(cell):
    out = []
    for tok in re.findall(r"`([^`]+)`", cell):
        out.extend(expand(tok))
    return out


def is_path(tok):
    """A backticked token in a Files cell names a file when it has a slash or an extension (crate
    and feature names, `zeroize` or rustix `mm`, do not)."""
    return " " not in tok and ("/" in tok or "." in tok or tok == "Makefile")


def covers(cell_paths, hot):
    for hp in expand(hot):
        for cp in cell_paths:
            if cp == hp:
                return True
            if cp.endswith("/**") and hp.startswith(cp[:-2]):
                return True
            if hp.endswith("/**") and cp.startswith(hp[:-2]):
                return True
    return False


def main():
    text = DOC.read_text()
    pkgs, lanes, hot, waves, creators = {}, {}, [], {}, []
    for header, rows in tables(text):
        h = [c.lower() for c in header]
        if h[:6] == ["id", "package", "files", "depends on", "lane", "acceptance"]:
            for r in rows:
                pid = r[0]
                dep_cell = r[3]
                deps = ["*"] if "every other" in dep_cell else ID.findall(dep_cell)
                pkgs[pid] = {"deps": deps, "files": paths_in(r[2]), "lane": r[4].strip("`")}
        elif h[:2] == ["lane", "packages"]:
            for r in rows:
                lanes[r[0].strip("`")] = ID.findall(r[1])
        elif h[:3] == ["file", "serialize (merge order)", "append-only (a)"]:
            for r in rows:
                made = re.findall(r"(" + ID.pattern + r")\s*\(creates", r[1])
                for f in re.findall(r"`([^`]+)`", r[0]):
                    hot.append((f, ID.findall(r[1]), ID.findall(r[2])))
                    if made:
                        creators.append((f, made[0], ID.findall(r[1]) + ID.findall(r[2])))
        elif h[:3] == ["wave", "packages", "count"]:
            for r in rows:
                if r[0].isdigit():
                    ids = ID.findall(r[1])
                    waves[int(r[0])] = ids
                    if r[2].strip("*") and int(r[2].strip("*")) != len(ids):
                        err(f"wave {r[0]}: count {r[2]} but {len(ids)} packages")
    for p in pkgs.values():
        if p["deps"] == ["*"]:
            p["deps"] = [q for q in pkgs if pkgs[q] is not p]
    print(f"{len(pkgs)} packages, {len(lanes)} lanes, {len(hot)} hot-file rows, {len(waves)} waves")

    # 1. DAG
    for k, p in pkgs.items():
        for d in p["deps"]:
            if d not in pkgs:
                err(f"{k}: unknown dependency {d}")
    state = {}

    def visit(k, stack):
        if state.get(k) == 1:
            err("cycle: " + " -> ".join(stack + [k]))
            return
        if state.get(k) == 2:
            return
        state[k] = 1
        for d in pkgs[k]["deps"]:
            if d in pkgs:
                visit(d, stack + [k])
        state[k] = 2

    for k in pkgs:
        visit(k, [])

    # 2. waves
    wave_of = {}
    for w, ids in waves.items():
        for i in ids:
            if i in wave_of:
                err(f"{i} in waves {wave_of[i]} and {w}")
            wave_of[i] = w
    for k in pkgs:
        if k not in wave_of:
            err(f"{k} in no wave")
    for k in wave_of:
        if k not in pkgs:
            err(f"wave names unknown package {k}")
    for k, p in pkgs.items():
        for d in p["deps"]:
            if k in wave_of and d in wave_of and wave_of[d] >= wave_of[k]:
                err(f"{k} (wave {wave_of[k]}) depends on {d} (wave {wave_of[d]})")

    # 3, 4, 6. hot files
    for f, ser, app in hot:
        for w in set(wave_of.get(s) for s in ser):
            same = [s for s in ser if wave_of.get(s) == w]
            if len(same) > 1:
                err(f"{f}: {', '.join(same)} restructure it in the same wave {w}")
        ws = [wave_of.get(s, 0) for s in ser]
        if ws != sorted(ws):
            err(f"{f}: serialize order {ser} is not in wave order {ws}")
        for pkg in ser + app:
            if pkg not in pkgs:
                err(f"{f}: unknown package {pkg}")
            elif not covers(pkgs[pkg]["files"], f):
                err(f"{f}: {pkg} does not list it in its Files column")

    # 5. lanes
    lane_of = {}
    for lane, ids in lanes.items():
        prev = 0
        for i in ids:
            if i in lane_of:
                err(f"{i} in lanes {lane_of[i]} and {lane}")
            lane_of[i] = lane
            w = wave_of.get(i, 0)
            if w <= prev:
                err(f"lane {lane}: {i} (wave {w}) does not come after the previous package (wave {prev})")
            prev = w
    for k, p in pkgs.items():
        if k not in lane_of:
            err(f"{k} in no lane")
        elif p["lane"] != lane_of[k]:
            err(f"{k}: lane column says {p['lane']}, lanes table {lane_of[k]}")

    # 7. counts
    if sum(len(v) for v in waves.values()) != len(pkgs):
        err("wave counts do not add up to the package count")

    # 8. every shared file is a hot file naming its packages
    ids = sorted(pkgs)
    for i, a in enumerate(ids):
        for b in ids[i + 1:]:
            for fa in pkgs[a]["files"]:
                if not is_path(fa):
                    continue
                shared = [fb for fb in pkgs[b]["files"] if is_path(fb) and covers([fa], fb)]
                if not shared:
                    continue
                rows = [(f, ser, app) for f, ser, app in hot if covers([fa], f) or any(covers([fb], f) for fb in shared)]
                if not any(a in ser + app and b in ser + app for f, ser, app in rows):
                    err(f"{fa}: listed by {a} and {b} but no hot-file row names both")

    # 9. editors of a created file depend on its creator
    def closure(k, seen=None):
        seen = set() if seen is None else seen
        for d in pkgs.get(k, {}).get("deps", []):
            if d not in seen:
                seen.add(d)
                closure(d, seen)
        return seen

    for f, maker, editors in creators:
        for e in editors:
            if e != maker and e in pkgs and maker not in closure(e):
                err(f"{f}: {e} edits it but does not depend on {maker}, which creates it")

    # merge order inside waves
    print("\nInside a wave, the restructuring package merges before the append-only ones:")
    for w in sorted(waves):
        notes = []
        for f, ser, app in hot:
            s = [x for x in ser if wave_of.get(x) == w]
            a = [x for x in app if wave_of.get(x) == w]
            if s and a:
                notes.append(f"{'/'.join(s)} before {', '.join(a)} ({f})")
        if notes:
            print(f"  wave {w}: " + "; ".join(notes))
    if ERRORS:
        print(f"\n{len(ERRORS)} problem(s):")
        for e in ERRORS:
            print("  " + e)
        sys.exit(1)
    print("\nOK: the plan satisfies every rule.")


ERRORS = []


def err(msg):
    ERRORS.append(msg)


if __name__ == "__main__":
    main()
