# SPDX-License-Identifier: MPL-2.0
"""net.py <name> <ms per request> <Mbit/s> <rounds> <film>: over HTTP, appended to net.jsonl"""
import sys
from drive import *
name, ms, mbit, rounds, film = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
AT = "3600000,600500,7000000,1200000,5400000,3000000,4000000,2500000"; ARMS = ["media3-engine", "engine-own", "engine-hints", "media3-okhttp", "platform"]
s = Server(film, ms, mbit)
with open("net.jsonl", "a") as out:
    for r in range(rounds):
        for a in ARMS[r % 4:4] + ARMS[:r % 4] + (ARMS[4:] if r == 0 else []):
            for k in (dict(op="open", runs=3, pause=300), dict(op="seek", at=AT, pause=300)):
                if a == "platform" and k["op"] == "open": continue
                c0 = s.counts(); j = job(arm=a, where=s.url, timeout=90, **k); c1 = s.counts()
                j.update(what=name + "-" + k["op"], film=film, round=r, req=c1[0] - c0[0], mib=round((c1[1] - c0[1]) / 2**20, 1), conns=c1[2] - c0[2]); out.write(json.dumps(j) + "\n"); out.flush()
                if "error" in j: print(j)
                print(a, k["op"], j.get("first_ms") or [j.get("open_ms")] + j.get("seek_ms", []), "req", j["req"], "MiB", j["mib"], "conns", j["conns"])
s.stop(); print(name, film, "battery", temp())
