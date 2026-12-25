# SPDX-License-Identifier: MPL-2.0
"""Runs jobs of the test app on the phone and prints one JSON line per job.  drive.job(arm=..., op=..., where=..., ...)"""
import json, os, subprocess, sys, time
PKG = "dev.mediabench"; OUT = f"/sdcard/Android/data/{PKG}/files/out.json"
def sh(c, t=60): return subprocess.run(["adb", "shell", c], capture_output=True, text=True, timeout=t)
def job(timeout=300, **k):
    ints = {"runs", "buffer", "pause", "mib"}; bools = {"cold", "hash"}
    ex = " ".join(f"--{'ei' if n in ints else 'ez' if n in bools else 'es'} {n} '{str(v).lower() if n in bools else v}'" for n, v in k.items())
    r = sh(f"rm -f {OUT}; am start -S -W -n {PKG}/.Main {ex} >/dev/null 2>&1; n=0; while [ ! -f {OUT} ]; do sleep 0.1; n=$((n+1)); [ $n -gt {timeout*10} ] && break; [ $((n%20)) = 0 ] && [ -z \"$(pidof {PKG})\" ] && [ ! -f {OUT} ] && break; done; cat {OUT}", timeout + 20)
    try: return json.loads(r.stdout)
    except ValueError:
        log = sh("logcat -d -t 400 | grep -E 'AndroidRuntime|DEBUG  |mediabench' | tail -25").stdout
        return {"arm": k.get("arm"), "op": k.get("op"), "error": "no result: " + log[-1500:]}
def temp(): return int(sh("dumpsys battery | grep temperature").stdout.split()[-1]) / 10
class Server:
    def __init__(s, file, ms, mbit, trace=None):
        """The server runs on the phone, so the USB link plays no part."""
        s.p = subprocess.Popen(["adb", "shell", ("TRACE=1 " if trace else "") + f"/data/local/tmp/mb/srv /data/local/tmp/mb/{file} {ms} {mbit}" + (" 2>/data/local/tmp/mb/trace.txt" if trace else "")], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        port = s.p.stdout.readline().strip(); s.url = f"http://127.0.0.1:{port}/media"
    def counts(s): s.p.stdin.write("\n"); s.p.stdin.flush(); return [int(x) for x in s.p.stdout.readline().split()]
    def stop(s): s.p.stdin.close(); s.p.terminate(); s.p.wait()
class UsbServer:
    def __init__(s, file, ms, mbit):
        s.p = subprocess.Popen([os.environ["CARGO_TARGET_DIR"] + "/release/srv", file, str(ms), str(mbit)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        port = s.p.stdout.readline().strip(); subprocess.run(["adb", "reverse", "tcp:18080", f"tcp:{port}"], check=True, capture_output=True); s.url = "http://127.0.0.1:18080/media"
    def counts(s): s.p.stdin.write("\n"); s.p.stdin.flush(); return [int(x) for x in s.p.stdout.readline().split()]
    def stop(s): s.p.stdin.close(); s.p.terminate(); s.p.wait()
