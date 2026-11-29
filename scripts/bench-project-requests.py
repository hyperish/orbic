"""Compare two release playground-server binaries over authenticated loopback HTTP and SQLite."""
import argparse
import contextlib
import http.client
import json
import math
import os
from pathlib import Path
import re
import sqlite3
import statistics
import subprocess
import tempfile
import time


@contextlib.contextmanager
def server(binary, directory, rows):
    db = directory / "projects.db"
    env = dict(os.environ, SERGE_PLAYGROUND_ADDR="127.0.0.1:0",
               HYPERISH_ORBIC_DATABASE_URL=f"sqlite:{db}?mode=rwc")
    with subprocess.Popen([binary], cwd=directory, env=env, stdout=subprocess.PIPE, text=True) as proc:
        try:
            port = re.search(r"127\.0\.0\.1:(\d+)", proc.stdout.readline())[1]
            conn = http.client.HTTPConnection("127.0.0.1", int(port), timeout=10)
            conn.request("POST", "/v1/demo/login", "false", {"Content-Type": "application/json"})
            response = conn.getresponse()
            assert response.status == 200
            headers = {"Authorization": "Bearer " + json.load(response)["data"]}
            with sqlite3.connect(db) as cx:
                cx.executemany("INSERT INTO projects(owner,title) VALUES(?,?)",
                               [("demo", f"프로젝트 {i}") for i in range(rows)] + [("other", "private")])
            yield conn, headers
        finally:
            proc.terminate()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs=2, type=Path)
    parser.add_argument("--rows", type=int, default=1024)
    args = parser.parse_args()
    rows = args.rows
    expected = [{"id": i+1, "title": f"프로젝트 {i}"} for i in range(rows)]
    with contextlib.ExitStack() as stack:
        servers = []
        for binary in args.binaries:
            directory = Path(stack.enter_context(tempfile.TemporaryDirectory()))
            servers.append(stack.enter_context(server(Path(binary).resolve(), directory, rows)))
        times = [[], []]
        for round_no in range(22):
            for i in (round_no % 2, 1 - round_no % 2):
                conn, headers = servers[i]
                for _ in range(30):
                    start = time.perf_counter_ns()
                    conn.request("GET", "/v1/projects", headers=headers)
                    reply = conn.getresponse()
                    body = reply.read()
                    elapsed = (time.perf_counter_ns() - start) / 1000
                    assert reply.status == 200 and json.loads(body)["data"] == expected
                    if round_no:
                        times[i].append(elapsed)
        for binary, values in zip(args.binaries, times):
            print(binary, "us/request p50", round(statistics.median(values), 1),
                  "p99", round(sorted(values)[math.ceil(.99 * len(values)) - 1], 1))


if __name__ == "__main__":
    main()
