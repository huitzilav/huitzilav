# SPDX-License-Identifier: MPL-2.0
"""Compares list-media3.txt and list-engine.txt track by track."""
import collections
def load(a):
    d = collections.defaultdict(list)
    for l in open(f"list-{a}.txt"):
        t, us, n, k, h = l.split(); d[int(t)].append((int(us), int(n), int(k), h))
    return d
m, e = load("media3"), load("engine")
for t in sorted(set(m) | set(e)):
    a, b = m[t], e[t]; n = min(len(a), len(b))
    same = sum(x[1] == y[1] and x[3] == y[3] for x, y in zip(a, b)); dt = [y[0] - x[0] for x, y in zip(a, b)]
    keys = sum(x[2] != y[2] for x, y in zip(a, b))
    print(f"track {t}: media3 {len(a)} engine {len(b)}; same data {same}/{n}; time difference us {min(dt, default=0)}..{max(dt, default=0)}; keyframe flag differs {keys}")
    if same != n:
        i = next(i for i, (x, y) in enumerate(zip(a, b)) if x[1] != y[1] or x[3] != y[3]); print("   first difference at", i, a[i:i+2], b[i:i+2])
