"""Times this server against the bash-language-server on the PATH, and lists what each offers.

Needs `cargo build --release`, and both bash-language-server and shellcheck on the PATH.
"""

import json, subprocess, sys, time, statistics, os, threading, queue

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OURS = [os.path.join(ROOT, "target/release/bash-ls-rs"), "start"]
THEIRS = ["bash-language-server", "start"]


class Srv:
    def __init__(s, cmd):
        s.t0 = time.perf_counter()
        s.p = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        s.n = 0
        s.q = queue.Queue()
        s.diag = queue.Queue()
        s.r = {}
        threading.Thread(target=s.read, daemon=True).start()
        r = s.req(
            "initialize",
            {
                "processId": None,
                "rootUri": None,
                "capabilities": {"textDocument": {"publishDiagnostics": {}}},
            },
        )
        s.start = (time.perf_counter() - s.t0) * 1000
        s.caps = r["result"]["capabilities"]
        s.send("initialized", {})

    def read(s):
        f = s.p.stdout
        while True:
            n = 0
            while l := f.readline().strip():
                if l.lower().startswith(b"content-length"):
                    n = int(l.split(b":")[1])
            if not n:
                return
            m = json.loads(f.read(n))
            t = time.perf_counter()
            if "method" in m and "id" in m:
                s.raw(
                    {
                        "id": m["id"],
                        "result": [None] * len(m.get("params", {}).get("items", []))
                        if m["method"] == "workspace/configuration"
                        else None,
                    }
                )
            elif m.get("method") == "textDocument/publishDiagnostics":
                s.diag.put((t, m["params"]))
            elif "id" in m:
                s.q.put(m)

    def raw(s, m):
        b = json.dumps({"jsonrpc": "2.0", **m}).encode()
        s.p.stdin.write(b"Content-Length: %d\r\n\r\n" % len(b) + b)
        s.p.stdin.flush()

    def send(s, m, p):
        s.raw({"method": m, "params": p})

    def req(s, m, p):
        s.n += 1
        s.raw({"id": s.n, "method": m, "params": p})
        while True:
            r = s.q.get(timeout=30)
            if r["id"] == s.n:
                return r


def script(n):
    return "#!/bin/bash\n" + "".join(
        f'# Does {i}.\nstep{i}() {{\n  local name=$1 to=${{2:-x}}\n  if [ "$name" = a ]; then\n    echo "$name" "$to"\n  else\n    step{max(0, i - 1)} "$to" b\n  fi\n}}\n\n'
        for i in range(n)
    )


res = {}
for label, cmd in (("ours", OURS), ("theirs", THEIRS)):
    starts = []
    for _ in range(10):
        s = Srv(cmd)
        starts.append(s.start)
        s.p.kill()
    r = {"start": statistics.median(starts)}
    s = Srv(cmd)
    r["caps"] = s.caps
    t = script(300)
    d = {"uri": "file:///tmp/bench.sh"}
    s.send(
        "textDocument/didOpen",
        {"textDocument": dict(d, languageId="shellscript", version=1, text=t)},
    )
    s.req("textDocument/documentSymbol", {"textDocument": d})
    time.sleep(3)
    at = {"line": 1507, "character": 6}
    for m, p in (
        ("documentSymbol", {}),
        ("hover", {"position": at}),
        ("completion", {"position": at}),
        ("definition", {"position": at}),
        ("references", {"position": at, "context": {"includeDeclaration": True}}),
        ("documentHighlight", {"position": at}),
        ("rename", {"position": at, "newName": "other"}),
    ):
        x = []
        for _ in range(15):
            a = time.perf_counter()
            s.req("textDocument/" + m, dict(p, textDocument=d))
            x.append((time.perf_counter() - a) * 1000)
        r[m] = statistics.median(x)
    r["mb"] = (
        int(
            subprocess.run(
                ["ps", "-o", "rss=", "-p", str(s.p.pid)], capture_output=True, text=True
            ).stdout
        )
        / 1024
    )
    s.p.kill()
    for n, name in ((1, "lint10"), (30, "lint300")):
        s = Srv(cmd)
        t = script(n)
        s.send(
            "textDocument/didOpen",
            {"textDocument": dict(d, languageId="shellscript", version=1, text=t)},
        )
        time.sleep(2)
        x = []
        for v in range(2, 12):
            while not s.diag.empty():
                s.diag.get()
            bad = v % 2 == 0
            a = time.perf_counter()
            s.send(
                "textDocument/didChange",
                {
                    "textDocument": dict(d, version=v),
                    "contentChanges": [{"text": t + ("echo $zz\n" if bad else "")}],
                },
            )
            while True:
                tt, p = s.diag.get(timeout=20)
                if (
                    any(
                        str(q.get("code")) in ("SC2086", "2086")
                        for q in p["diagnostics"]
                    )
                    == bad
                ):
                    x.append((tt - a) * 1000)
                    break
            time.sleep(0.2)
        r[name] = statistics.median(x)
        s.p.kill()
    res[label] = r
for k in res["ours"]:
    if k != "caps":
        print(f"{k:18}{res['theirs'][k]:9.1f}{res['ours'][k]:9.1f}")
for l in res:
    print(l, json.dumps(res[l]["caps"])[:2500])
