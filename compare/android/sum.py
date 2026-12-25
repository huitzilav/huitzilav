# SPDX-License-Identifier: MPL-2.0
"""Medians per kind, film and reader."""
import json, sys, collections, statistics as S
d = collections.defaultdict(list)
for l in open(sys.argv[1]):
    j = json.loads(l)
    if "error" in j: continue
    for k, v in j.items():
        if k in ("before", "opened", "playing"): d[j["what"], j["film"], j["arm"], k].append(v)
        elif isinstance(v, list) and v and isinstance(v[0], (int, float)) and k != "landed_ms": d[j["what"], j["film"], j["arm"], k] += v
        elif k == "open_ms": d[j["what"], j["film"], j["arm"], k].append(v)
for (w, f, a, k), v in sorted(d.items()):
    if k in ("before", "opened", "playing"): print(f"{w:9}{f:19}{a:13}{k:10} MiB java/native/pss/peak", [round(S.median(x[i] for x in v) / 1024, 1) for i in range(4)])
    else: print(f"{w:9}{f:19}{a:13}{k:10} n={len(v):3} median {S.median(v):8.2f}  min {min(v):8.2f}  max {max(v):8.2f}")
