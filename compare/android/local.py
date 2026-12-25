# SPDX-License-Identifier: MPL-2.0
"""local.py open|cold|seek|read|mem|fresh <rounds>: files on the phone, readers in turn, appended to local.jsonl"""
import sys
from drive import *
what, rounds = sys.argv[1], int(sys.argv[2]); D = "/data/local/tmp/mb/"; W = D + "warm.mp4"
AT = "3600000,600500,7000000,1200000,5400000,30000,4000000,2500000"
K = {"open": dict(op="open", runs=8, pause=60, warm=W), "cold": dict(op="open", runs=6, pause=60, warm=W, cold=True), "fresh": dict(op="open", runs=1, cold=False),
     "seek": dict(op="seek", at=AT, pause=60, warm=W), "coldseek": dict(op="seek", at=AT, pause=60, warm=W, cold=True), "read": dict(op="read", mib=512, runs=3, pause=50, warm=W), "mem": dict(op="mem", mib=64)}[what]
ARMS = ["media3", "engine", "platform"]
with open("local.jsonl", "a") as out:
    for r in range(rounds):
        for f in ("film_4a.mkv", "film_4a_front.mp4"):
            for a in ARMS[r % 3:] + ARMS[:r % 3]:
                if what == "read" and a == "platform": continue
                j = job(arm=a, where=D + f, timeout=100, **K); j.update(what=what, film=f, round=r); out.write(json.dumps(j) + "\n"); out.flush()
                if "error" in j: print(j)
print(what, "done, battery", temp())
