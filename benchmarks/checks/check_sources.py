#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 RustEDA contributors
"""Verify the frozen RustSpice corpus without simulating decks or applying patches."""
import argparse
from collections import Counter
import csv
from hashlib import sha256
import io
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
CASES = ROOT / "benchmarks/cases"
PATCHES = ROOT / "benchmarks/proposed-fixes"
GROUPS = {"accuracy": 157, "capability": 378, "performance": 48, "robustness": 295}
MISSING = {
    "cap_lang_inc_missing": "cap_lang_inc_missing_nonexistent.lib",
    "rob_hs_include_missing_file": "rob_hs_no_such_file.lib",
    "rob_hs_lib_missing_file": "rob_hs_no_such_file.lib",
}
LOOP = ("rob_hs_include_loop_a.lib", "rob_hs_include_loop_b.lib", "rob_hs_include_loop_a.lib")
GPU = "crates/rustspice-backend-cuda-simt/kernels"
HARNESS = "benchmarks/checks/untested_cli_surface"


def require(condition, detail):
    if not condition:
        raise ValueError(detail)


def contents(path):
    for part in path.relative_to(ROOT).parts:
        require(part not in {".", ".."}, path)
    require(path.is_file() and path.resolve() == path and path.stat().st_size <= 16_000_000, path)
    return path.read_bytes()


def metadata(path, data):
    fields = {}
    for key, value in re.findall(rb"(?im)^[ \t]*\*+[ \t]*bench\.(id|group|expect):[ \t]*([^\r\n]*)", data):
        key = key.lower()
        require(key not in fields, f"Duplicate {key} in {path.name}")
        fields[key] = value.strip()
    require(fields.get(b"id") == path.stem.encode() and
            fields.get(b"group") == path.parent.name.encode(), f"Case identity in {path.name}")
    return fields.get(b"expect")


def directives(path, data):
    # The reviewed subset has at most one outgoing edge per file. A .lib
    # declaration inside a library is distinct from a deck selecting a section.
    target = None
    sections = set()
    current = None
    for line in data.splitlines():
        if not line.lstrip().lower().startswith((b".inc", b".lib", b".endl")):
            continue
        words = line.decode("ascii").split()
        cmd = words[0].lower()
        if path.suffix == ".lib" and cmd in (".lib", ".endl"):
            require(len(words) == 2, path.name)
            if cmd == ".lib":
                require(current is None and words[1] not in sections, path.name)
                current = words[1]
            else:
                require(current == words[1], path.name)
                sections.add(current)
                current = None
            continue
        require(target is None and ((cmd in (".inc", ".include") and len(words) == 2)
                                    or (cmd == ".lib" and len(words) == 3)), path.name)
        name = words[1]
        if name.startswith('"') and name.endswith('"'):
            name = name[1:-1]
        require(re.fullmatch(r"[a-zA-Z0-9_-]+\.lib", name), f"Nonlocal library in {path.name}")
        target = (path.with_name(name), words[2] if cmd == ".lib" else None)
    require(current is None, f"Unclosed section in {path.name}")
    return target, sections


def trace(deck, expected, graph):
    # Resolve only against the already enumerated corpus. Never open a path
    # supplied by a directive, including those in intentional failure cases.
    chain = []
    node = deck
    while graph[node][0]:
        dest, section = graph[node][0]
        chain.append(dest.name)
        if dest not in graph:
            require(expected == b"loud_error" and MISSING.get(deck.stem) == dest.name
                    and len(chain) == 1, f"Unexpected missing library for {deck.name}")
            return chain, "expected missing library"
        require(section is None or section in graph[dest][1], f"Missing section in {dest.name}")
        if dest.name in chain[:-1]:
            require(expected == b"loud_error" and deck.stem == "rob_hs_include_loop"
                    and tuple(chain) == LOOP, f"Unexpected cycle for {deck.name}")
            return chain, "expected include loop"
        require(len(chain) <= 7, f"Too many includes for {deck.name}")
        node = dest
    require(deck.stem not in MISSING and deck.stem != "rob_hs_include_loop", deck.name)
    return chain, "local library" if chain else "differential test deck"


def cases():
    require({p.name for p in CASES.iterdir()} == GROUPS.keys(), "Review corpus groups")
    graph, decks, sidecars, roles = {}, {}, set(), {}
    for group in GROUPS:
        folder = CASES / group
        require(folder.resolve() == folder, group)
        for path in folder.iterdir():
            data = contents(path)
            if path.name.endswith(".sp.meta"):
                sidecars.add(path)
                roles[path] = "test harness metadata"
                continue
            require(path.suffix in (".sp", ".lib"), path.name)
            graph[path] = directives(path, data)
            if path.suffix == ".lib":
                roles[path] = "case support data"
            else:
                meta = path.with_suffix(".sp.meta")
                decks[path] = metadata(path, contents(meta) if meta.exists() else data)
    require(len(sidecars) == 3 and all(p.with_suffix("") in decks for p in sidecars), "Case metadata")
    require(Counter(p.parent.name for p in decks) == GROUPS and
            len({p.stem for p in decks}) == len(decks), "Review case counts and identifiers")
    used = set()
    for path, expected in decks.items():
        chain, role = trace(path, expected, graph)
        if chain:
            used.update(path.with_name(name) for name in chain)
            section = graph[path][0][1]
            role += " -> " + " -> ".join(chain) + (f" [{section}]" if section else "")
        roles[path] = role
    libraries = graph.keys() - decks.keys()
    require(len(libraries) == 7 and libraries <= used, "Unreferenced library or changed inventory")
    require(sum(bool(graph[p][0]) for p in decks) == 9, "Review library users")
    return roles


def patch_role(path):
    data = contents(path)
    stats = subprocess.run(["git", "apply", "--numstat", "-"], cwd=ROOT, input=data,
                           stdout=subprocess.PIPE, check=True, timeout=10).stdout.splitlines()
    targets = sorted(line.split(b"\t", 2)[2].decode("ascii") for line in stats)
    require(targets and all(re.fullmatch(r"crates/rustspice-(?:backend-cpu|core|cli|solver)/"
                                       r"(?:src|tests)/\w+\.rs", t) for t in targets), path.name)
    # Numstat reports the output path. Also check the original file headers.
    headers = re.findall(rb"(?m)^(?:---|\+\+\+) (\S+)", data)
    require(len(headers) == 2 * len(targets), path.name)
    for old, new in zip(headers[::2], headers[1::2]):
        output = new.decode("ascii").partition("/")[2]
        require(output in targets and (old == b"/dev/null" or
                old.decode("ascii").partition("/")[2] == output), path.name)
    return "archived patch for " + " ".join(targets)


def register():
    roles = cases()
    for path in PATCHES.iterdir():
        require(path.name == "README.md" or path.suffix in (".patch", ".diff"), path.name)
        roles[path] = "integration notes" if path.name == "README.md" else patch_role(path)
    require(len(roles) == 899, "Review the patch archive")
    for path in (ROOT / HARNESS).glob("*.rs"):
        roles[path] = "RustSpice library test harness"
    for path in (ROOT / "examples").glob("*.sp"):
        roles[path] = "example deck pending source review"
    for name in ("batch_newton.rs", "build_ptx.sh", "gpu/Cargo.lock", "gpu/Cargo.toml",
                 "gpu/.cargo/config.toml", "gpu/rust-toolchain.toml"):
        roles[ROOT / GPU / name] = "kernel build input"
    roles[ROOT / GPU / "batch_newton.ptx"] = "generated CUDA PTX, release held"
    require(len(roles) == 909, "Review the input register")
    buf = io.StringIO()
    writer = csv.writer(buf, lineterminator="\n")
    writer.writerow(["file", "sha256", "role"])
    for path, role in sorted(roles.items(), key=lambda pair: pair[0].as_posix()):
        writer.writerow([path.relative_to(ROOT).as_posix(), sha256(contents(path)).hexdigest(), role])
    return buf.getvalue().encode()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--csv", action="store_true", help="print a candidate register for review")
    if parser.parse_args().csv:
        sys.stdout.buffer.write(register())
    else:
        require(contents(ROOT / "third-party/inputs.csv") == register(), "Review third-party/inputs.csv")
        print("Verified 878 cases, 7 libraries, 3 sidecars, 10 patch files and 909 input hashes.")
