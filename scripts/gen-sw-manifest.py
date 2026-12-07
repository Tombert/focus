#!/usr/bin/env python3
"""Stamp the service worker with a content hash + precache list so updates are atomic."""
import hashlib, json, os, sys
out = sys.argv[1]
files, h = [], hashlib.sha256()
for dirpath, _, names in os.walk(out):
    for n in sorted(names):
        p = os.path.join(dirpath, n)
        rel = os.path.relpath(p, out).replace(os.sep, "/")
        if rel == "sw.js" or rel.endswith((".br", ".gz")):
            continue
        files.append(rel)
for rel in sorted(files):
    h.update(rel.encode())
    with open(os.path.join(out, rel), "rb") as f:
        h.update(f.read())
sw = os.path.join(out, "sw.js")
if os.path.exists(sw):
    src = open(sw).read()
    h.update(src.encode())  # a change to the worker itself is a new version too
    src = src.replace('"__VERSION__"', json.dumps(h.hexdigest()[:16]))
    src = src.replace("__PRECACHE__", json.dumps(["./"] + [f for f in sorted(files) if f != "index.html"]))
    os.chmod(sw, 0o644)
    open(sw, "w").write(src)
print(f"precache: {len(files)} files, version {h.hexdigest()[:16]}")
