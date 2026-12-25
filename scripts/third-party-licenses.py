#!/usr/bin/env python3
"""Writes the licence texts of every crate linked into the app to the file named as argument."""
import json, pathlib, subprocess, sys
from collections import defaultdict

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = pathlib.Path(sys.argv[1])
NAMES = ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE."""
# These packages are published without their licence file; the text is in their repository.
WITHOUT_FILE = {"https://github.com/madsmtm/objc2": "Copyright 2026 Mads Marquart\n\n" + MIT}

def cargo(*args):
    return subprocess.run(["cargo", *args], cwd=ROOT, check=True, stdout=subprocess.PIPE, text=True).stdout

TARGET = "aarch64-apple-darwin"
tree = cargo("tree", "--locked", "-p", "remota-app", "-e", "normal,no-proc-macro",
             "--target", TARGET, "--prefix", "none", "-f", "{p}")
linked = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
rows, texts = [], defaultdict(list)
for p in json.loads(cargo("metadata", "--locked", "--filter-platform", TARGET, "--format-version", "1"))["packages"]:
    if p["source"] is None or (p["name"], "v" + p["version"]) not in linked:
        continue
    label = f"{p['name']} {p['version']}"
    rows.append(f"| {label} | {p['license']} | {p['repository'] or ''} |")
    folder = pathlib.Path(p["manifest_path"]).parent
    files = [f for f in sorted(folder.iterdir()) if f.is_file() and f.name.upper().startswith(NAMES)]
    found = [f.read_text(errors="replace").strip() for f in files]
    if not found:
        if p["repository"] not in WITHOUT_FILE:
            sys.exit(f"{label} has no licence file")
        found = [WITHOUT_FILE[p["repository"]]]
    for text in found:
        texts[text].append(label)
parts = ["# Third-party licences\n\nRemota is licensed under the AGPL-3.0 (see LICENSE). Its program also contains the Rust standard "
         "library (MIT OR Apache-2.0, https://github.com/rust-lang/rust) and these crates.\n",
         "| Crate | Licence | Source |\n| --- | --- | --- |\n" + "\n".join(sorted(rows)) + "\n"]
for text, labels in sorted(texts.items(), key=lambda item: sorted(item[1])):
    parts.append(f"## {', '.join(sorted(set(labels)))}\n\n~~~text\n{text}\n~~~\n")
OUT.write_text("\n".join(parts))
print(f"{OUT}: {len(rows)} crates, {len(texts)} texts")
