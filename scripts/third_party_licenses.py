#!/usr/bin/env python3
"""Write THIRD_PARTY_LICENSES.txt: the licenses of everything built into
BetterSync's binaries (the desktop app and bsync).

    scripts/third_party_licenses.py           write it
    scripts/third_party_licenses.py --check   fail if it's out of date (CI)

The packages are the normal dependencies of `bettersync-desktop` and `bsync`
on every platform, from `cargo metadata`. Each package's own license, notice
and copyright files are copied in, each distinct text once with the packages
it covers. A package that ships no such file is listed with its license and
authors, under the standard text of that license (MIT where it offers MIT).

Both binaries embed the file (crates/platform/src/licenses.rs): the app
shows it from Settings → Advanced, and `bsync licenses` prints it. Run this
after changing dependencies; CI checks it.
"""

import hashlib
import json
import os
import re
import subprocess
import sys

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
OUT = os.path.join(ROOT, "THIRD_PARTY_LICENSES.txt")
BINARIES = ("bettersync-desktop", "bsync")
FILES = re.compile(r"^(licen[cs]e|copying|notice|unlicense|copyright)", re.IGNORECASE)

# Material that isn't a Cargo package.
OTHER = """\
Default ignore patterns
-----------------------

The built-in ignore patterns (crates/engine/src/ignore.rs) are adapted from
sync-exclude.lst of the Nextcloud desktop client,
https://github.com/nextcloud/desktop

    SPDX-FileCopyrightText: Nextcloud GmbH and Nextcloud contributors
    SPDX-FileCopyrightText: ownCloud GmbH
    SPDX-License-Identifier: GPL-2.0-or-later

Used here under the GPL, version 3 or later, as the "or later" allows (the
text is in LICENSE, shipped with BetterSync).
"""

MIT = """\
Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
"""


def metadata():
    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=ROOT,
        check=True,
        capture_output=True,
    ).stdout
    return json.loads(out)


def shipped(meta):
    """The non-workspace packages the binaries are built from."""
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    workspace = set(meta["workspace_members"])
    todo = [i for i in workspace if packages[i]["name"] in BINARIES]
    if len(todo) != len(BINARIES):
        sys.exit(f"didn't find all of {BINARIES} in the workspace")
    seen = set()
    while todo:
        i = todo.pop()
        if i in seen:
            continue
        seen.add(i)
        for dep in nodes[i]["deps"]:
            # Normal dependencies only: build scripts and dev-dependencies
            # aren't in the binaries.
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    found = [packages[i] for i in seen if i not in workspace]
    return sorted(found, key=lambda p: (p["name"].lower(), version_key(p["version"])))


def version_key(v):
    return [int(x) if x.isdigit() else x for x in re.split(r"[.+-]", v)]


def read(path):
    with open(path, "rb") as f:
        text = f.read().decode("utf-8", errors="replace")
    lines = [line.rstrip() for line in text.replace("\r\n", "\n").replace("\r", "\n").split("\n")]
    return "\n".join(lines).strip("\n") + "\n"


def license_files(p):
    d = os.path.dirname(p["manifest_path"])
    names = sorted(f for f in os.listdir(d) if FILES.match(f) and os.path.isfile(os.path.join(d, f)))
    paths = [os.path.join(d, f) for f in names]
    if not paths and p.get("license_file"):
        paths = [os.path.join(d, p["license_file"])]
    return [(os.path.basename(x), read(x)) for x in paths]


def standard_text(meta, spdx):
    """The text of a license, from a package that ships it alone."""
    if spdx == "MIT":
        return MIT
    names = {"Apache-2.0": r"apache", "MPL-2.0": r"^licen[cs]e"}
    marks = {"Apache-2.0": "END OF TERMS AND CONDITIONS", "MPL-2.0": "Mozilla Public License Version 2.0"}
    for p in sorted(meta["packages"], key=lambda p: (p["name"], p["version"])):
        if spdx not in (p.get("license") or ""):
            continue
        for name, text in license_files(p):
            if re.search(names[spdx], name, re.IGNORECASE) and marks[spdx] in text:
                if spdx == "Apache-2.0":
                    # Up to the end of the terms: what follows is an example
                    # notice, often filled in with that package's own name.
                    text = text[: text.index(marks[spdx]) + len(marks[spdx])] + "\n"
                return text
    sys.exit(f"no standard text for {spdx}")


def chosen(expr):
    """The license used for a package without license files."""
    options = [o.strip("() ") for o in re.split(r"\s+OR\s+|/", expr or "")]
    for want in ("MIT", "Apache-2.0", "MPL-2.0"):
        if want in options:
            return want
    sys.exit(f"no known license in {expr!r}")


def source(p):
    src = p.get("source") or ""
    if src.startswith("registry+"):
        return f"https://crates.io/crates/{p['name']}/{p['version']}"
    return p.get("repository") or src or "(unknown)"


def render(meta):
    packages = shipped(meta)
    texts = {}  # hash -> (text, [(package label, file name)])
    plain = {}  # spdx -> [(label, authors)]
    for p in packages:
        label = f"{p['name']} {p['version']}"
        files = license_files(p)
        if files:
            for name, text in files:
                # The same text laid out differently is the same text.
                key = hashlib.sha256(" ".join(text.split()).encode()).hexdigest()
                texts.setdefault(key, (text, []))[1].append((label, name))
        else:
            authors = ", ".join(p.get("authors") or []) or f"the {p['name']} authors"
            plain.setdefault(chosen(p.get("license")), []).append((label, authors))

    out = []
    w = out.append
    w("Third-party software in BetterSync")
    w("==================================")
    w("")
    w("BetterSync is free software under the GNU General Public License, version 3")
    w("or later (LICENSE). It is built with the open-source software listed here,")
    w("each under its own license. The license texts follow the list, each once,")
    w("with the packages it covers.")
    w("")
    w("This file is generated by scripts/third_party_licenses.py. Don't edit it.")
    w("")
    w("")
    w("Packages")
    w("--------")
    w("")
    for p in packages:
        w(f"{p['name']} {p['version']}  {p.get('license') or '(see its license file)'}")
        w(f"    {source(p)}")
    w("")
    w("")
    w(OTHER)
    w("")
    w("License texts")
    w("-------------")
    for text, users in sorted(texts.values(), key=lambda t: (t[1][0][0].lower(), t[1][0][1])):
        w("")
        w("=" * 78)
        w("")
        w("The following text is from:")
        for label, name in users:
            w(f"  {label} ({name})")
        w("")
        out.append(text.rstrip("\n"))
    for spdx in sorted(plain):
        w("")
        w("=" * 78)
        w("")
        w(f"These packages ship no license file. They are used under {spdx}, whose")
        w("text follows, with the copyright of their authors:")
        for label, authors in plain[spdx]:
            w(f"  {label}: Copyright (c) {authors}")
        w("")
        out.append(standard_text(meta, spdx).rstrip("\n"))
    return "\n".join(out) + "\n"


def main():
    check = sys.argv[1:] == ["--check"]
    if sys.argv[1:] not in ([], ["--check"]):
        sys.exit(__doc__)
    text = render(metadata())
    if check:
        try:
            current = read(OUT)
        except FileNotFoundError:
            current = ""
        if current != text:
            sys.exit("THIRD_PARTY_LICENSES.txt is out of date: run scripts/third_party_licenses.py")
        return
    with open(OUT, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)
    print(f"wrote {OUT}")


if __name__ == "__main__":
    main()
