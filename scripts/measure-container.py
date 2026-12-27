#!/usr/bin/env python3
"""Measures the container under the free plan's limits, on a real index.

    python scripts/measure-container.py --image coldseek:dev \\
        --store data/store-100k --queries data/prepared/papers-100k.queries.jsonl

Needs Docker with cgroup v2 and nothing outside the standard library. The index is
mounted read-only, and what the server writes beside it is thrown away. A folder is
copied into a temporary Docker volume first, because folders shared from Windows or
macOS are far slower than a real disk; --bind skips that. For a large store, copy it
once yourself and pass --store volume:NAME.

How it gets past the server's limits, which stay as they ship:
  * Limits per visitor: every request names a different visitor in
    X-Forwarded-For. That works only because nothing sits in front of the
    container here. A hosting proxy appends the real address, and the server
    reads the list from that end.
  * The caps on storage and traffic: ordinary settings, raised here.

The cache fills slowly on a tenth of a CPU. To see the most memory the server ever
uses, run `--only filling` with a larger --cpus.

What it can't show: the time real object storage takes to answer, and what its TLS
connections use in memory and send. The store here is a local disk.
"""

import argparse
import http.client
import itertools
import json
import math
import os
import platform
import random
import subprocess
import sys
import threading
import time
from collections import Counter
from collections.abc import Callable, Iterator, Sequence
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
from typing import Any, NamedTuple, Self

WATCHER_IMAGE = "alpine:3.23"
TAG = f"coldseek-measure-{os.getpid()}"
VOLUME = f"{TAG}-store"
# Before a store that is a Docker volume already, and not a folder.
VOLUME_PREFIX = "volume:"
# Marks every container this run makes, so that none is left behind.
LABEL = f"coldseek-measure={os.getpid()}"
START_LIMIT_S = 180
OPENING_LIMIT_S = 60
REQUEST_LIMIT_S = 60
# Render gives a health check this long to answer.
HEALTH_LIMIT_S = 5
HEALTH_EVERY_S = 0.5
UNLIMITED = 10**15
# What makes a guest's search cost the most storage requests, as far as measured.
DEAREST_FILTER = {"eq": {"attr": "year", "value": 2015}}

Report = dict[str, Any]


class Answer(NamedTuple):
    status: str
    """The HTTP status, or the error if the connection failed or timed out."""
    took_ms: float
    trace: Report | None = None

    @property
    def storage_requests(self) -> int | None:
        return sum(read["requests"] for read in self.trace["reads"]) if self.trace else None


class Check(NamedTuple):
    healthy: bool
    took_ms: float


# Runs beside the server, in the same process namespace but outside its limits.
WATCH = """
cg=$(find /sys/fs/cgroup -type d -name "*$1*" | head -1)
[ -n "$cg" ] || { echo "no cgroup for $1" >&2; exit 1; }
while [ -d /proc/1 ]; do
  read -r now _ < /proc/uptime
  echo "$now $(sed -n 's/^anon //p' $cg/memory.stat)"
  usleep 100000
done
"""
SUMMARY = """
cg=$(find /sys/fs/cgroup -type d -name "*$1*" | head -1)
echo "peak $(cat $cg/memory.peak)"
sed 's/^/event_/' $cg/memory.events
sed 's/^/cpu_/' $cg/cpu.stat
sed -n 's/^VmHWM:[ \\t]*\\([0-9]*\\) kB/resident_peak_kb \\1/p' /proc/1/status
"""


def docker(*args: str, check: bool = True) -> str:
    # Without this, Git Bash rewrites container paths such as /store.
    env = {**os.environ, "MSYS_NO_PATHCONV": "1"}
    done = subprocess.run(["docker", *args], capture_output=True, text=True, env=env)
    if check and done.returncode != 0:
        sys.exit(f"docker {' '.join(args)}\n{done.stderr.strip()}")
    return done.stdout.strip()


def percentile(values: Sequence[float], p: int) -> float:
    """Nearest rank, so the answer is always a value that was really measured."""
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * p / 100) - 1)]


def spread(values: Sequence[float], digits: int = 1) -> Report | None:
    if not values:
        return None
    return {
        "n": len(values),
        "p50": round(percentile(values, 50), digits),
        "p99": round(percentile(values, 99), digits),
        "max": round(max(values), digits),
    }


class Server:
    """One container, from start to removal."""

    def __init__(self, options: argparse.Namespace, name: str) -> None:
        self.options = options
        self.name = f"{TAG}-{name}"
        self.asked = random.randrange(1 << 20)
        self.lock = threading.Lock()

    def __enter__(self) -> Self:
        o = self.options
        if o.bind:
            index = f"type=bind,source={Path(o.store).resolve() / 'ns'}"
        else:
            volume = o.store.removeprefix(VOLUME_PREFIX) if o.store.startswith(VOLUME_PREFIX) else VOLUME
            index = f"type=volume,volume-subpath=ns,source={volume}"
        docker(
            "create", "--name", self.name, "--label", LABEL,
            f"--memory={o.memory}", f"--memory-swap={o.memory}", f"--cpus={o.cpus}",
            # The budget's ledger goes next to the index.
            "--mount", "type=tmpfs,destination=/store,tmpfs-mode=1777",
            "--mount", f"{index},destination=/store/ns,readonly",
            "--env", "COLDSEEK_STORE=local:/store",
            "--env", f"COLDSEEK_NAMESPACE={o.namespace}",
            "--env", f"COLDSEEK_STORAGE_READS_PER_MONTH={UNLIMITED}",
            "--env", f"COLDSEEK_BYTES_SENT_PER_MONTH={UNLIMITED}",
            "--env", f"COLDSEEK_STORAGE_READS_PER_5_MINUTES={UNLIMITED}",
            *(part for setting in o.env for part in ("--env", setting)),
            "--publish", f"127.0.0.1:{o.port}:8080",
            o.image,
        )  # fmt: skip
        self.started = time.monotonic()
        docker("start", self.name)
        self.docker_start_s = time.monotonic() - self.started
        self.healthy_s = self.wait_until_healthy()
        return self

    def __exit__(self, *_: object) -> None:
        docker("rm", "--force", self.name, check=False)

    def wait_until_healthy(self) -> float:
        while (waited := time.monotonic() - self.started) < START_LIMIT_S:
            if self.health().healthy:
                return time.monotonic() - self.started
            time.sleep(0.1)
        print(docker("logs", self.name, check=False)[-2000:], file=sys.stderr)
        sys.exit(f"not healthy after {waited:.0f} s")

    def wait_until_opened(self) -> Report | None:
        """The server's own log line about opening the namespace. None if there is none."""
        until = time.monotonic() + OPENING_LIMIT_S
        while time.monotonic() < until:
            for line in docker("logs", self.name).splitlines():
                if '"namespace opened"' in line:
                    return json.loads(line)
            time.sleep(0.1)
        return None

    def health(self) -> Check:
        started = time.monotonic()
        try:
            status, _ = self.request("GET", "/healthz", None, HEALTH_LIMIT_S)
        except (OSError, http.client.HTTPException):
            status = None
        return Check(status == 200, (time.monotonic() - started) * 1000)

    def request(self, method: str, path: str, body: Report | None, limit: float) -> tuple[int, bytes]:
        connection = http.client.HTTPConnection("127.0.0.1", self.options.port, timeout=limit)
        with self.lock:
            self.asked += 1
            visitor = f"203.{self.asked >> 16 & 255}.{self.asked >> 8 & 255}.{self.asked & 255}"
        try:
            headers = {"content-type": "application/json", "x-forwarded-for": visitor}
            connection.request(method, path, json.dumps(body) if body else None, headers)
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def search(self, query: str, **settings: Any) -> Answer:
        started = time.monotonic()
        path = f"/v1/ns/{self.options.namespace}/search"
        try:
            status, body = self.request("POST", path, {"query": query, **settings}, REQUEST_LIMIT_S)
        except (OSError, http.client.HTTPException) as error:
            return Answer(repr(error), (time.monotonic() - started) * 1000)
        took_ms = (time.monotonic() - started) * 1000
        return Answer(str(status), took_ms, json.loads(body)["trace"] if status == 200 else None)

    def state(self) -> Report:
        return json.loads(docker("inspect", "--format", "{{json .State}}", self.name))


def megabytes(size: int) -> float:
    return round(size / 1e6, 1)


class Watcher:
    """Samples the container's memory ten times a second."""

    def __init__(self, server: Server) -> None:
        self.name = f"{server.name}-watcher"
        self.id = docker("inspect", "--format", "{{.Id}}", server.name)
        self.server = server

    def __enter__(self) -> Self:
        docker(
            "run", "--detach", "--name", self.name, "--label", LABEL, f"--pid=container:{self.server.name}", "--cgroupns=host",
            WATCHER_IMAGE, "sh", "-c", WATCH, "watch", self.id,
        )  # fmt: skip
        self.before = self.read()
        return self

    def __exit__(self, *_: object) -> None:
        docker("rm", "--force", self.name, check=False)

    def read(self) -> dict[str, int]:
        text = docker("exec", self.name, "sh", "-c", SUMMARY, "summary", self.id, check=False)
        pairs = (line.split() for line in text.splitlines())
        return {pair[0]: int(pair[1]) for pair in pairs if len(pair) == 2 and pair[1].isdigit()}

    def report(self) -> Report:
        after = self.read()
        lines = [line.split() for line in docker("logs", self.name, check=False).splitlines()]
        times = [float(line[0]) for line in lines if len(line) == 2]
        samples = [int(line[1]) for line in lines if len(line) == 2]
        used = {name: count - self.before.get(name, 0) for name, count in after.items() if name.startswith("cpu_")}
        return {
            # Includes the disk cache, which the kernel gives back under pressure.
            "peak_with_disk_cache_mb": megabytes(after.get("peak", 0)),
            # The process's own memory. This is what gets a container killed.
            "peak_anonymous_mb": megabytes(max(samples, default=0)),
            "peak_resident_mb": megabytes(after.get("resident_peak_kb", 0) * 1024),
            "anonymous_after_opening_mb": megabytes(samples[0]) if samples else None,
            # Quarter by quarter, to show whether it was still growing at the end.
            "anonymous_over_time_mb": [megabytes(samples[len(samples) * i // 4 - 1]) for i in (1, 2, 3, 4) if samples],
            "samples": len(samples),
            "hit_memory_limit": after.get("event_max"),
            "oom_kills": after.get("event_oom_kill"),
            "cpu_used_s": round(used.get("cpu_usage_usec", 0) / 1e6, 2),
            "cpu_periods_throttled": f"{used.get('cpu_nr_throttled')} of {used.get('cpu_nr_periods')}",
            # The watcher has no limits of its own. If it was held up for long, so was
            # the whole machine, and slow answers say little about the server.
            "longest_gap_between_samples_s": round(max((b - a for a, b in itertools.pairwise(times)), default=0), 2),
        }


def measure_starts(options: argparse.Namespace, queries: Sequence[str]) -> list[Report]:
    """Every other visitor waits until the server has opened the namespace by itself."""
    runs = []
    for i in range(options.starts):
        with Server(options, f"start{i}") as server:
            early = i % 2 == 0
            opened = None if early else server.wait_until_opened()
            first = server.search(queries[i])
            opened = opened or server.wait_until_opened()
            runs.append(
                {
                    "visitor": "at once" if early else "once opened",
                    "docker_start_s": round(server.docker_start_s, 2),
                    "healthy_s": round(server.healthy_s, 2),
                    "opening_took_ms": opened and opened["took_ms"],
                    "first_search_ms": round(first.took_ms, 1),
                    "first_search_status": first.status,
                    "first_search_storage_requests": first.storage_requests,
                }
            )
            print(f"  start {i + 1}: {runs[-1]}", flush=True)
    return runs


def summarize(answers: Sequence[Answer], seconds: float | None = None) -> Report:
    answered = [answer for answer in answers if answer.trace]
    summary = {
        "statuses": dict(Counter(answer.status for answer in answers)),
        "client_ms": spread([answer.took_ms for answer in answered]),
        "server_ms": spread([answer.trace["total_us"] / 1000 for answer in answered]),
        "storage_requests": spread([answer.storage_requests for answer in answered], 0),
    }
    if seconds:
        summary["answered_per_second"] = round(len(answered) / seconds, 1)
    return summary


def measure_latency(options: argparse.Namespace, queries: Sequence[str]) -> Report:
    """One search at a time."""
    chosen = queries[: options.searches]
    with Server(options, "latency") as server:
        server.wait_until_opened()
        # Repeated at once, because the cache of a large index soon drops old blocks.
        pairs = [(server.search(query), server.search(query)) for query in chosen]
        fresh = [server.search(query, fresh=True) for query in chosen]
    first, again = zip(*pairs, strict=True)
    return {"new_query": summarize(first), "repeated_query": summarize(again), "cache_bypassed": summarize(fresh)}


def typical(i: int) -> Report:
    return [{}, {"fresh": True}, {"mode": "vector"}, {"mode": "text"}][i % 4]


def heaviest(_: int) -> Report:
    """The most that a visitor without the admin token may ask for."""
    return {"k": 20, "probes": 128, "fresh": True, "filter": DEAREST_FILTER}


def filling(i: int) -> Report:
    """Half fill the block cache, half bypass it and hold large buffers of their own."""
    return {"k": 20, "probes": 128, "fresh": i % 2 == 1}


def measure_load(
    options: argparse.Namespace, queries: Sequence[str], name: str, settings: Callable[[int], Report]
) -> Report:
    """`clients` searches at once, once the namespace is open."""

    def search(server: Server, client: int, until: float) -> list[Answer]:
        answers = []
        for i in itertools.count():
            if time.monotonic() >= until:
                return answers
            query = queries[(client + i * options.clients) % len(queries)]
            answers.append(server.search(query, **settings(i + client)))

    with Server(options, name) as server:
        server.wait_until_opened()
        with Watcher(server) as watcher, health_checks(server) as checks, ThreadPoolExecutor(options.clients) as pool:
            started = time.monotonic()
            until = started + options.load_seconds
            running = [pool.submit(search, server, client, until) for client in range(options.clients)]
            answers = [answer for client in running for answer in client.result()]
            seconds = time.monotonic() - started
            memory, state = watcher.report(), server.state()
    return {
        "clients": options.clients,
        "seconds": round(seconds, 1),
        **summarize(answers, seconds),
        "memory": memory,
        "health_checks": {
            "sent": len(checks),
            "failed": sum(not check.healthy for check in checks),
            "answer_ms": spread([check.took_ms for check in checks if check.healthy]),
        },
        "still_running": state["Running"],
        "killed_for_memory": state["OOMKilled"],
    }


@contextmanager
def health_checks(server: Server) -> Iterator[list[Check]]:
    """Keeps checking health in the background, as a hosting platform does."""
    checks: list[Check] = []
    stop = threading.Event()

    def keep_checking() -> None:
        while not stop.wait(HEALTH_EVERY_S):
            checks.append(server.health())

    checker = threading.Thread(target=keep_checking)
    checker.start()
    try:
        yield checks
    finally:
        stop.set()
        checker.join()


def copy_store(options: argparse.Namespace) -> None:
    docker("volume", "create", VOLUME)
    source = f"{Path(options.store).resolve()}:/from:ro"
    docker("run", "--rm", "--label", LABEL, "--volume", source, "--volume", f"{VOLUME}:/to",
           WATCHER_IMAGE, "cp", "-r", "/from/.", "/to/")  # fmt: skip


def clean_up() -> None:
    left = docker("ps", "--all", "--quiet", "--filter", f"label={LABEL}", check=False).split()
    if left:
        docker("rm", "--force", *left, check=False)
    docker("volume", "rm", "--force", VOLUME, check=False)


def parse_options() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--image", required=True)
    parser.add_argument("--store", required=True, help="folder that holds ns/<namespace>/manifest.json, or volume:NAME")
    parser.add_argument("--queries", required=True, help='one {"query": "..."} per line')
    parser.add_argument("--namespace", default="arxiv")
    parser.add_argument("--memory", default="512m")
    parser.add_argument("--cpus", default="0.1")
    parser.add_argument("--port", type=int, default=18090)
    parser.add_argument("--starts", type=int, default=6)
    parser.add_argument("--searches", type=int, default=300, help="of each kind, one at a time")
    parser.add_argument("--clients", type=int, default=8, help="searches running at once under load")
    parser.add_argument("--load-seconds", type=int, default=60)
    parser.add_argument("--bind", action="store_true", help="mount the folder itself, without copying it")
    parser.add_argument("--env", action="append", default=[], metavar="NAME=VALUE", help="for the server")
    parser.add_argument("--only", choices=["starts", "latency", "typical", "heaviest", "filling"], help="run one part")
    parser.add_argument("--out", help="write the results here as JSON")
    options = parser.parse_args()
    in_volume = options.store.startswith(VOLUME_PREFIX)
    if not in_volume and not (Path(options.store) / "ns" / options.namespace / "manifest.json").is_file():
        parser.error(f"{options.store} has no namespace {options.namespace}")
    return options


def main() -> None:
    options = parse_options()
    lines = Path(options.queries).read_text(encoding="utf-8").splitlines()
    queries = [json.loads(line)["query"] for line in lines if line.strip()]
    random.Random(1).shuffle(queries)
    parts = {
        "starts": lambda: measure_starts(options, queries),
        "latency": lambda: measure_latency(options, queries),
        "typical": lambda: measure_load(options, queries, "typical", typical),
        "heaviest": lambda: measure_load(options, queries, "heaviest", heaviest),
        "filling": lambda: measure_load(options, queries, "filling", filling),
    }
    report = {
        "image": docker("image", "inspect", "--format", "{{.Id}}", options.image),
        "limits": {"memory": options.memory, "cpus": options.cpus},
        "env": options.env,
        "store": Path(options.store).name,
        "store_on": "the folder itself" if options.bind else "a Docker volume",
        "host": f"{platform.system()} {platform.machine()}",
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    try:
        if not options.bind and not options.store.startswith(VOLUME_PREFIX):
            copy_store(options)
        for name, measure in parts.items():
            if options.only in (None, name):
                print(f"{name}:", flush=True)
                report[name] = measure()
                if name != "starts":
                    print(json.dumps(report[name], indent=2), flush=True)
    finally:
        clean_up()
    if options.out:
        Path(options.out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
