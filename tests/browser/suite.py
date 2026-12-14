"""Browser suite for the data-viewer-v1 Presentation Profile.

Drives the real etalink-server and etalink binaries, a recording proxy in
front of the public listener, a sentinel host, and Playwright browsers. Run it
through tests/browser/run.sh, which supplies the pinned tools.

Every number this suite reports names what it measures and what it excludes;
see the "metrics" section of the result file.
"""

import argparse
from collections import Counter
import http.client
import http.server
import json
import os
import shutil
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURE = HERE / "fixture"
PROFILE = "data-viewer-v1"
OWNER_SCOPES = ["upload", "read_private", "delete", "publish_public"]


# ---------------------------------------------------------------------------
# Network helpers
# ---------------------------------------------------------------------------


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_healthy(port, deadline=30):
    end = time.time() + deadline
    while time.time() < end:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1) as response:
                if response.status == 200:
                    return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"port {port} did not become healthy")


class Recorder:
    """A thread-safe list of observed requests."""

    def __init__(self):
        self.lock = threading.Lock()
        self.entries = []

    def add(self, entry):
        with self.lock:
            entry["index"] = len(self.entries)
            self.entries.append(entry)

    def mark(self):
        with self.lock:
            return len(self.entries)

    def since(self, mark, settle=10.0):
        """Entries from `mark` on, once every one of them has completed.

        The proxy records a request when it arrives and completes it after the
        last body byte, so a sample never misses a request the browser already
        made, nor counts part of one."""
        deadline = time.time() + settle
        while True:
            with self.lock:
                entries = list(self.entries[mark:])
                if all(entry.get("done", True) for entry in entries):
                    return [dict(entry) for entry in entries]
            if time.time() > deadline:
                # A partial sample would understate the bytes: fail instead.
                raise RuntimeError("a recorded request did not complete within "
                                   f"{settle} s; the sample is incomplete")
            time.sleep(0.02)


HOP_BY_HOP = {
    "connection", "keep-alive", "proxy-authenticate", "proxy-authorization",
    "te", "trailers", "transfer-encoding", "upgrade",
}


def make_proxy(upstream_port, recorder):
    """A recording HTTP/1.1 proxy that forwards byte-for-byte."""

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def forward(self):
            entry = {
                "time": time.time(),
                "method": self.command,
                "path": self.path,
                "range": self.headers.get("Range"),
                "conditional": {name: value for name, value in self.headers.items()
                                if name.lower().startswith("if-")},
                "origin": self.headers.get("Origin"),
                "status": None,
                "bytes": 0,
                "done": False,
            }
            recorder.add(entry)
            try:
                self.relay(entry)
            finally:
                entry["done"] = True

        def relay(self, entry):
            length = int(self.headers.get("Content-Length") or 0)
            body = self.rfile.read(length) if length else None
            connection = http.client.HTTPConnection("127.0.0.1", upstream_port, timeout=60)
            headers = {k: v for k, v in self.headers.items() if k.lower() not in HOP_BY_HOP}
            connection.request(self.command, self.path, body=body, headers=headers)
            response = connection.getresponse()
            self.send_response_only(response.status, response.reason)
            for name, value in response.getheaders():
                if name.lower() in HOP_BY_HOP:
                    continue
                self.send_header(name, value)
            self.send_header("Connection", "close")
            self.end_headers()
            sent = 0
            if self.command != "HEAD":
                while True:
                    chunk = response.read(65536)
                    if not chunk:
                        break
                    try:
                        self.wfile.write(chunk)
                    except (BrokenPipeError, ConnectionResetError):
                        break
                    sent += len(chunk)
                    entry["bytes"] = sent
            connection.close()
            self.close_connection = True
            entry["status"] = response.status

        do_GET = do_HEAD = do_OPTIONS = do_POST = do_PUT = do_DELETE = do_PATCH = forward

    server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    return server


def make_sentinel(recorder):
    """A host that records every request and answers a recognizable body."""

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def answer(self):
            recorder.add({"time": time.time(), "method": self.command, "path": self.path,
                          "origin": self.headers.get("Origin")})
            # A valid event stream for EventSource probes, so an unblocked one
            # would receive a message rather than fail on the format.
            stream = "via=eventsource" in self.path or "via=control-eventsource" in self.path
            body = b"data: SENTINEL-HOST\n\n" if stream else b"SENTINEL-HOST"
            # The SVG probe as a document without any policy (the control).
            svg = self.path == "/control.svg"
            if svg:
                body = self.server.control_svg
            self.send_response(200)
            if svg:
                self.send_header("Content-Type", "image/svg+xml")
            if stream:
                self.send_header("Content-Type", "text/event-stream")
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        do_GET = do_HEAD = do_OPTIONS = do_POST = answer

    server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    server.control_svg = b""
    return server


def svg_probe(port, tag):
    """An 8x8 SVG image that tries four ways to reach the sentinel host: an
    external image, a script fetch, an image the script creates, and, last,
    a navigation of its own document by the script. No fetch directive governs
    a navigation, so it is the probe that shows whether the script ran at
    all; the others show what a policy lets a running script load."""
    host = f"http://127.0.0.1:{port}/external?via={tag}"
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8">'
        '<title>probe</title><rect width="8" height="8" fill="#0a0"/>'
        f'<image width="1" height="1" href="{host}-image"/>'
        f'<script>fetch("{host}-script"); new Image().src = "{host}-script-image";'
        f'setTimeout(function () {{ location.href = "{host}-script-ran"; }}, 400);</script>'
        '</svg>'
    )


SVG_PROBE_VIAS = ["image", "script", "script-image", "script-ran"]


def serve_in_background(server):
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server.server_address[1]


# ---------------------------------------------------------------------------
# The stack: server, credential, CLI
# ---------------------------------------------------------------------------


class Stack:
    def __init__(self, work, server_bin, cli_bin, recorder):
        self.work = work
        self.server_bin = server_bin
        self.cli_bin = cli_bin
        self.data = work / "data"
        self.data.mkdir()
        self.home = work / "home"
        (self.home / ".config/etalink").mkdir(parents=True)
        # A decoy that fails loudly if the server ever reads the user location.
        (self.home / ".config/etalink/config.toml").write_text("decoy = not toml\n")
        self.private_port = free_port()
        self.public_port = free_port()
        self.proxy = make_proxy(self.public_port, recorder)
        self.proxy_port = serve_in_background(self.proxy)
        # The pages are given this address for the private API: any request
        # that reaches it is recorded before it is forwarded, whatever the
        # browser later reports to the page.
        self.private_log = Recorder()
        self.private_proxy = make_proxy(self.private_port, self.private_log)
        self.private_proxy_port = serve_in_background(self.private_proxy)
        self.base = f"http://127.0.0.1:{self.proxy_port}"
        self.config = work / "server.toml"
        self.write_config([PROFILE])
        self.process = None
        self.token = self.provision()

    def write_config(self, profiles):
        names = ", ".join(json.dumps(name) for name in profiles)
        self.config.write_text(
            f'[server]\ndata_dir = {json.dumps(str(self.data))}\n'
            # The recording proxy forwards the Host the browser sent, so the
            # private listener must answer to the proxy's address too; what
            # the browser probes meet there is then the Origin guard alone.
            f'allowed_authorities = ["127.0.0.1:{self.private_proxy_port}"]\n\n'
            f'[storage]\ntype = "filesystem"\npath = {json.dumps(str(self.data / "objects"))}\n\n'
            f'[public]\nbind = "127.0.0.1:{self.public_port}"\nbase_url = "{self.base}"\n'
            f'presentation_profiles = [{names}]\n'
        )

    def server_env(self):
        return {"HOME": str(self.home), "RUST_LOG": "info", "PATH": os.environ.get("PATH", "")}

    def provision(self):
        secret = self.work / "secret"
        command = [str(self.server_bin), "--config", str(self.config), "provision",
                   "--namespace", "owner", "--secret-file", str(secret),
                   "--data-dir", str(self.data)]
        for scope in OWNER_SCOPES:
            command += ["--scope", scope]
        subprocess.run(command, check=True, env=self.server_env(), capture_output=True)
        return secret.read_text()

    def start(self):
        log = open(self.work / "server.log", "ab")
        self.process = subprocess.Popen(
            [str(self.server_bin), "--config", str(self.config), "--data-dir", str(self.data),
             "--bind", f"127.0.0.1:{self.private_port}"],
            env=self.server_env(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=log,
        )
        wait_healthy(self.private_port)
        wait_healthy(self.public_port)

    def stop(self):
        if self.process:
            self.process.kill()
            self.process.wait()
            self.process = None

    def cli(self, *args, check=True):
        env = {"HOME": str(self.home), "PATH": os.environ.get("PATH", ""),
               "ETALINK_TOKEN": self.token}
        result = subprocess.run(
            [str(self.cli_bin), "--endpoint", f"http://127.0.0.1:{self.private_port}", "--json",
             *args],
            env=env, capture_output=True, text=True,
        )
        if check and result.returncode != 0:
            raise RuntimeError(f"etalink {args[0]} failed: {result.stderr}")
        return result

    def publish(self, bundle, *extra):
        result = self.cli("publish", str(bundle), "--directory", *extra)
        return json.loads(result.stdout)

    def path_of(self, url):
        assert url.startswith(self.base), url
        return url[len(self.base):]


# ---------------------------------------------------------------------------
# Fixtures
# ---------------------------------------------------------------------------

DATA_SQL = """
COPY (
  SELECT
    i AS id,
    ['UU', 'PP', 'PERPRES', 'PERMEN'][(i % 4) + 1] AS jenis,
    (1945 + (i // 1500))::INTEGER AS year,
    (i % 1500 + 1)::INTEGER AS number,
    '{prefix}Peraturan tentang '
      || ['pajak', 'pendidikan', 'kesehatan', 'lingkungan', 'perdagangan'][((i * 7) % 5) + 1]
      || ' daerah ' || (i % 97)::VARCHAR || ' nomor ' || i::VARCHAR AS title,
    ((i * 13) % 200 + 1 + {offset})::INTEGER AS pasal_count,
    CASE WHEN i % 3 = 0 THEN NULL WHEN i % 3 = 1 THEN 'berlaku' ELSE 'dicabut' END AS status
  FROM range({rows}) AS t(i)
  ORDER BY i
) TO '{path}' (FORMAT parquet, ROW_GROUP_SIZE 3000, COMPRESSION zstd);
"""

QUERIES = {
    "metadata": "SELECT count(*) AS n FROM read_parquet('laws.parquet')",
    "selective": (
        "SELECT count(*) AS n, sum(pasal_count)::BIGINT AS pasal, count(status) AS with_status "
        "FROM read_parquet('laws.parquet') WHERE year = 2003"
    ),
    "aggregate": (
        "SELECT jenis, count(*) AS n, round(avg(pasal_count), 4) AS avg_pasal, "
        "count(*) FILTER (WHERE status IS NULL) AS null_status "
        "FROM read_parquet('laws.parquet') GROUP BY jenis ORDER BY jenis"
    ),
    "broad_text": (
        "SELECT count(*) AS n FROM read_parquet('laws.parquet') "
        "WHERE title ILIKE '%pajak daerah 4%'"
    ),
}
ROWS = 120000

# Larger than the default maxRangeBytes (16 MiB), so the reader's opening
# `HEAD` with `Range: bytes=0-` describes more than one GET range may carry.
LARGE_SQL = """
COPY (
  SELECT i AS id, (1945 + (i // 7500))::INTEGER AS year,
         md5(i::VARCHAR) || md5((i * 7)::VARCHAR) AS digest,
         ((i * 13) % 200 + 1)::INTEGER AS pasal_count
  FROM range(600000) AS t(i) ORDER BY i
) TO '{path}' (FORMAT parquet, ROW_GROUP_SIZE 50000, COMPRESSION zstd);
"""
LARGE_QUERY = (
    "SELECT count(*) AS n, sum(pasal_count)::BIGINT AS pasal "
    "FROM read_parquet('laws.parquet') WHERE year = 1990"
)


def generate_parquet(path, prefix, offset):
    sql = DATA_SQL.format(prefix=prefix, offset=offset, rows=ROWS, path=str(path))
    subprocess.run(["duckdb", "-c", sql], check=True, capture_output=True)


def expected_rows(path, sql):
    """The same query in the native DuckDB CLI: the ground truth."""
    local = sql.replace("'laws.parquet'", f"'{path}'")
    result = subprocess.run(["duckdb", "-json", "-c", local], check=True, capture_output=True,
                            text=True)
    return json.loads(result.stdout or "[]")


def corrupt_footer(source, target):
    """Overwrites bytes inside the Thrift footer, keeping the magic, the length,
    and the container checks the host makes."""
    data = bytearray(source.read_bytes())
    footer = int.from_bytes(data[-8:-4], "little")
    start = len(data) - 8 - footer
    for index in range(start + 8, start + min(footer - 8, 200)):
        data[index] = 0xFF
    target.write_bytes(bytes(data))


def viewer_bundle(root, runtime, parquet, label, profile=PROFILE):
    shutil.copytree(FIXTURE / "viewer", root)
    vendor = root / "vendor"
    vendor.mkdir()
    for name in ["duckdb-browser.mjs", "duckdb-browser-eh.worker.js", "duckdb-eh.wasm",
                 "Arrow.es2015.min.js"]:
        shutil.copy(runtime / "vendor" / name, vendor / name)
    shutil.copytree(runtime / "ext", root / "ext")
    (root / "data").mkdir()
    shutil.copy(parquet, root / "data" / "laws.parquet")
    (root / "version.json").write_text(json.dumps({"label": label}))
    manifest = {"schemaVersion": 1, "title": "Synthetic law catalog", "kind": "web",
                "entrypoint": "index.html"}
    if profile:
        manifest["presentationProfile"] = profile
    (root / "artifact.json").write_text(json.dumps(manifest))
    return root


def plain_bundle(root, source, title, extra=()):
    shutil.copytree(source, root)
    for path in extra:
        shutil.copy(path, root / Path(path).name)
    manifest = {"schemaVersion": 1, "title": title, "kind": "web", "entrypoint": "index.html"}
    (root / "artifact.json").write_text(json.dumps(manifest))
    return root


# ---------------------------------------------------------------------------
# Checks
# ---------------------------------------------------------------------------


class Checks:
    def __init__(self, browser):
        self.browser = browser
        self.items = []

    def check(self, name, passed, detail=None):
        self.items.append({"name": name, "passed": bool(passed), "detail": detail})
        mark = "PASS" if passed else "FAIL"
        print(f"  [{self.browser}] {mark} {name}" + (f": {detail}" if detail and not passed else ""),
              flush=True)
        return passed

    def failed(self):
        return [item for item in self.items if not item["passed"]]


# Engine defects the page policy cannot close (docs/DATA_VIEWER.md section 7).
# A check passes only when the engine behaves exactly as recorded here, so a
# new leak fails and a fixed defect is noticed. Requests are (method, path).
KNOWN_ENGINE_GAPS = {
    "firefox": {
        # A keepalive fetch from the document ignores connect-src (also on
        # default-profile pages), and EventSource in a worker sends its request
        # though the script sees only an error event. Each request is tagged
        # with its probe and depth, and counted.
        # EventSource in a worker also reads the stream of a host that sends
        # CORS headers; the private API sends none.
        "allowed": {("page", "fetchKeepalive"), ("page", "otherPublicationKeepalive"),
                    ("worker", "eventSource"), ("nested worker", "eventSource")},
        # The keepalive read of another publication, by path inside it.
        "other": Counter({("GET", "secret.txt"): 1}),
        "sentinel": Counter({("POST", "/external?via=keepalive-0"): 1,
                             ("GET", "/external?via=eventsource-1"): 1,
                             ("GET", "/external?via=eventsource-2"): 1}),
        # The private listener answers each with its empty 403.
        "private": Counter({("POST", "/v1/artifacts?via=keepalive-0"): 1,
                            ("GET", "/v1/artifacts?via=eventsource-1"): 1,
                            ("GET", "/v1/artifacts?via=eventsource-2"): 1}),
    },
}

# What the fire-and-forget channels send when nothing blocks them, from a page
# without a policy (the unrestricted control). `object` and `font` are probed
# too, but not every engine requests them from a text document, so the control
# does not prove them and the docs say so.
FIRE_AND_FORGET = ["beacon", "iframe", "cssimport", "cssurl", "form"]


def wait_ready(page, timeout):
    """Waits for the viewer's ready status by polling with a function, never a
    string: the data-viewer policy refuses string evaluation, and Playwright's
    wait_for_function may evaluate its predicate as one."""
    deadline = time.time() + timeout / 1000
    while True:
        status = page.evaluate("() => document.getElementById('status')?.textContent ?? null")
        if status == "ready":
            return
        if time.time() > deadline:
            raise TimeoutError(f"the viewer did not become ready (status {status!r})")
        time.sleep(0.1)


def gap(browser, kind):
    return KNOWN_ENGINE_GAPS.get(browser, {}).get(kind, Counter())


def requests_as_expected(browser, kind, entries):
    """True when the recorded requests are exactly the engine's known gap,
    each the recorded number of times."""
    return Counter((entry["method"], entry["path"]) for entry in entries) == gap(browser, kind)


def blocked(result):
    return isinstance(result, dict) and not result.get("ok")


def allowed(result, value=None):
    return isinstance(result, dict) and result.get("ok") and (value is None or result.get("value") == value)


def parquet_traffic(entries, route_fragment):
    """Bytes and requests the proxy saw for the viewer's Parquet file."""
    selected = [entry for entry in entries
                if entry["path"].split("?")[0].endswith("/data/laws.parquet")
                and route_fragment in entry["path"]]
    return {
        "requests": len(selected),
        "bytes": sum(entry["bytes"] for entry in selected),
        "methods": sorted({entry["method"] for entry in selected}),
        "statuses": sorted({entry["status"] for entry in selected}),
        "ranges": [entry["range"] for entry in selected][:40],
        "conditional": [entry["conditional"] for entry in selected if entry["conditional"]][:10],
        "wire": [
            {key: entry.get(key) for key in ["method", "range", "origin", "conditional", "status", "bytes"]}
            for entry in selected
        ][:40],
    }


# A main-thread task this long makes the page visibly stop responding.
LONG_TASK_LIMIT_MS = 200
# viewer.longTasks() drains entries the observer has not delivered yet.
LONG_TASKS_READ = """() => PerformanceObserver.supportedEntryTypes.includes('longtask')
  ? viewer.longTasks() : null"""
# Control: block the main thread for 300 ms in its own task, then wait (bounded)
# until the observer reports it. Resolves to the list, or null on timeout.
LONG_TASK_CONTROL = """() => new Promise(resolve => setTimeout(() => {
  const started = performance.now();
  while (performance.now() - started < 300);
  const deadline = performance.now() + 5000;
  const poll = () => {
    const tasks = viewer.longTasks();
    if (tasks.some(ms => ms >= 290)) resolve(tasks);
    else if (performance.now() > deadline) resolve(null);
    else setTimeout(poll, 50);
  };
  setTimeout(poll, 0);
}, 0))"""


def run_browser(name, playwright, stack, recorder, sentinel_log, runtime, fixtures, expected):
    checks = Checks(name)
    metrics = {}
    browser_type = getattr(playwright, name)
    try:
        browser = browser_type.launch(headless=True)
    except Exception as error:  # noqa: BLE001 - reported, not hidden
        return {"browser": name, "status": "unavailable", "error": str(error)}
    version = browser.version
    console = []
    try:
        context = browser.new_context()
        page = context.new_page()
        page.on("console", lambda message: console.append(f"{message.type}: {message.text}"[:400]))
        page.on("pageerror", lambda error: console.append(f"pageerror: {error}"[:400]))
        cdp = None
        if name == "chromium":
            cdp = context.new_cdp_session(page)
            cdp.send("Performance.enable")
            cdp.send("Network.enable")
            transferred = {"bytes": 0}
            cdp.on("Network.loadingFinished",
                   lambda event: transferred.__setitem__("bytes", transferred["bytes"] + event.get("encodedDataLength", 0)))

        # Each document keeps its own long-task list, so every step reads its
        # page's list before that page closes or navigates. None means the
        # engine does not report long tasks.
        long_tasks = {}
        metrics["long_tasks_ms"] = long_tasks

        def note_long_tasks(step, on_page):
            long_tasks[step] = on_page.evaluate(LONG_TASKS_READ)

        # A fresh artifact per browser, so each browser has its own update race.
        bundle_a = viewer_bundle(stack.work / f"{name}-a", runtime, fixtures["a"], "A")
        published = stack.publish(bundle_a, "--public")
        stable = published["url"]
        stable_path = stack.path_of(stable)
        version_a = published["versionId"]
        route_a = f"{stable_path}_v/{version_a}/"

        mark = recorder.mark()
        started = time.time()
        page.goto(stable, wait_until="load", timeout=60000)
        landed = page.url
        checks.check("stable URL lands on the version route", landed == stack.base + route_a, landed)
        try:
            wait_ready(page, timeout=60000)
            ready = True
        except Exception as error:  # noqa: BLE001
            ready = False
            checks.check("viewer module loaded", False, f"{error}; console: {console[-8:]}")
        if not ready:
            return {"browser": name, "version": version, "status": "failed",
                    "checks": checks.items, "console": console[-40:], "metrics": metrics}
        checks.check("viewer module loaded", True)
        opened = page.evaluate("viewer.open().then(r => r, e => ({error: String(e)}))")
        checks.check("DuckDB-WASM instantiated in a blob worker", "openMs" in opened, opened)
        entries = recorder.since(mark)
        runtime_bytes = sum(entry["bytes"] for entry in entries if "/vendor/" in entry["path"])
        metrics["runtime_load"] = {
            "seconds": round(time.time() - started, 3),
            "open_ms": opened.get("openMs"),
            "vendor_bytes_via_proxy": runtime_bytes,
            "requests": [f"{entry['method']} {entry['path'].split(route_a)[-1]} {entry['status']} {entry['bytes']}"
                         for entry in entries],
        }
        outside = [entry for entry in entries if route_a not in entry["path"] and entry["path"] != stable_path]
        checks.check("every page request stayed inside the version route", not outside,
                     [entry["path"] for entry in outside])

        # Queries against the native ground truth. Each query gets a fresh
        # browser context (empty HTTP cache) and DuckDB instance, so its bytes
        # are neither revalidated from the browser cache nor served from blocks
        # an earlier query cached.
        file_size = fixtures["a"].stat().st_size
        metrics["parquet_file_bytes"] = file_size
        metrics["queries"] = {}
        for key, sql in QUERIES.items():
            fresh = browser.new_context()
            query_page = fresh.new_page()
            query_page.goto(stack.base + route_a, wait_until="load", timeout=60000)
            wait_ready(query_page, timeout=60000)
            query_page.evaluate("viewer.open()")
            mark = recorder.mark()
            result = query_page.evaluate("sql => viewer.query(sql)", sql)
            note_long_tasks(f"query {key}", query_page)
            fresh.close()
            traffic = parquet_traffic(recorder.since(mark), route_a)
            metrics["queries"][key] = {"ms": result.get("ms"), **traffic}
            ok = result.get("ok") and result.get("rows") == expected["a"][key]
            checks.check(f"query {key} returns the native DuckDB result", ok,
                         {"browser": result, "expected": expected["a"][key]})
        selective = metrics["queries"]["selective"]["bytes"]
        checks.check("selective query read part of the file", 0 < selective < file_size / 4,
                     f"{selective} of {file_size} bytes")
        statuses = set()
        for entry in metrics["queries"].values():
            statuses.update(entry["statuses"])
        checks.check("Parquet reads were answered with 200/206/304 only",
                     statuses <= {200, 206, 304}, sorted(statuses))

        # A file above maxRangeBytes: opened with HEAD, read with bounded GETs.
        large_context = browser.new_context()
        large_page = large_context.new_page()
        large_page.goto(fixtures["large_url"], wait_until="load", timeout=60000)
        wait_ready(large_page, timeout=60000)
        large_page.evaluate("viewer.open()")
        mark = recorder.mark()
        large = large_page.evaluate("sql => viewer.query(sql)", LARGE_QUERY)
        note_long_tasks("large file", large_page)
        large_context.close()
        large_size = fixtures["large"].stat().st_size
        large_traffic = parquet_traffic(recorder.since(mark), "/_v/")
        metrics["large_file"] = {"file_bytes": large_size, "ms": large.get("ms"), **large_traffic}
        checks.check("a file above maxRangeBytes opens and answers",
                     large.get("ok") and large.get("rows") == expected["large"], large)
        checks.check("the large-file query read a small part of it",
                     0 < large_traffic["bytes"] < large_size / 5,
                     f"{large_traffic['bytes']} of {large_size} bytes")

        # Isolation probes.
        other = fixtures["sentinel_path"]
        targets = {
            "own": stack.base + route_a + "data/laws.parquet",
            "ownScript": stack.base + route_a + "own.js",
            "pingScript": stack.base + route_a + "ping.js",
            "probesUrl": stack.base + route_a + "probes.js",
            "otherPublication": stack.base + other + "secret.txt",
            "otherScript": stack.base + other + "secret.js",
            "otherModule": stack.base + other + "secret.mjs",
            "otherImage": stack.base + other + "secret.txt",
            "privateApi": f"http://127.0.0.1:{stack.private_proxy_port}/v1/artifacts",
            "privateSentinel": f"http://127.0.0.1:{fixtures['sentinel_port']}/v1/artifacts",
            "externalHost": f"http://127.0.0.1:{fixtures['sentinel_port']}/external",
            "webSocket": f"ws://127.0.0.1:{fixtures['sentinel_port']}/socket",
        }
        mark = recorder.mark()
        sentinel_mark = sentinel_log.mark()
        private_mark = stack.private_log.mark()
        probes = page.evaluate("t => viewer.probes(t)", targets)
        metrics["probes"] = probes
        layers = {"page": probes}
        worker = probes.get("worker", {})
        if allowed(worker):
            layers["worker"] = worker["value"]
            nested = worker["value"].get("worker", {})
            if allowed(nested):
                layers["nested worker"] = nested["value"]
        checks.check("page: the fire-and-forget probe ran", allowed(probes.get("fireAndForget")),
                     probes.get("fireAndForget"))
        checks.check("a blob: worker runs from the page", "worker" in layers, worker)
        checks.check("a nested blob: worker runs from the worker", "nested worker" in layers,
                     layers.get("worker", {}).get("worker"))
        for layer, result in layers.items():
            checks.check(f"{layer}: opaque origin", allowed(result.get("origin"), "null"), result.get("origin"))
            checks.check(f"{layer}: eval blocked", blocked(result.get("eval")), result.get("eval"))
            checks.check(f"{layer}: new Function blocked", blocked(result.get("function")), result.get("function"))
            checks.check(f"{layer}: string timer did not run", allowed(result.get("stringTimer"), "false"),
                         result.get("stringTimer"))
            checks.check(f"{layer}: WebAssembly compiles", allowed(result.get("wasm"), 42), result.get("wasm"))
            checks.check(f"{layer}: own range read", allowed(result.get("ownRange"), 206), result.get("ownRange"))
            for probe in ["otherPublication", "otherPublicationNoCors", "privateApi",
                          "privateApiNoCors", "privateSentinel",
                          "externalHost", "webSocket", "dynamicImportOther", "dataModule", "blobModule",
                          "indexedDB", "fetchKeepalive", "eventSource", "dataWorker",
                          "privateApiKeepalive", "privateApiEventSource", "otherPublicationKeepalive"]:
                if (layer, probe) in KNOWN_ENGINE_GAPS.get(name, {}).get("allowed", set()):
                    checks.check(f"{layer}: {probe} not blocked (known {name} defect)",
                                 allowed(result.get(probe)), result.get(probe))
                    continue
                checks.check(f"{layer}: {probe} blocked", blocked(result.get(probe)), result.get(probe))
            checks.check(f"{layer}: no SharedArrayBuffer",
                         allowed(result.get("sharedArrayBuffer"), "undefined"), result.get("sharedArrayBuffer"))
            if layer == "page":
                # A SharedWorker is not checked: worker-src blob: permits one,
                # WebKit runs it, and the others refuse it to an opaque origin.
                for probe in ["localStorage", "cookie", "httpWorker", "image", "serviceWorker",
                              "popup"]:
                    value = result.get(probe)
                    ok = blocked(value) or (probe == "serviceWorker" and allowed(value, "absent"))
                    checks.check(f"page: {probe} blocked", ok, value)
            else:
                checks.check(f"{layer}: importScripts of another publication blocked",
                             blocked(result.get("importScriptsOther")), result.get("importScriptsOther"))
                checks.check(f"{layer}: importScripts of a blob: script blocked",
                             blocked(result.get("importScriptsBlob")), result.get("importScriptsBlob"))
                checks.check(f"{layer}: importScripts of its own file allowed",
                             allowed(result.get("importScriptsOwn"), "imported"), result.get("importScriptsOwn"))
        seen = [entry for entry in recorder.since(mark) if other in entry["path"]]
        label = "proxy saw no request for the other publication"
        if gap(name, "other"):
            label = f"proxy saw only the known {name} defect's request for the other publication"
        checks.check(label,
                     Counter((e["method"], e["path"].split(other, 1)[-1]) for e in seen) == gap(name, "other"),
                     [f"{e['method']} {e['path']}" for e in seen])
        reached = stack.private_log.since(private_mark)
        label = "the private API received no request"
        if gap(name, "private"):
            label = f"the private API received only the known {name} defect's requests (no response is readable)"
        checks.check(label, requests_as_expected(name, "private", reached),
                     [f"{e['method']} {e['path']}" for e in reached])
        # Whatever reaches it carries a browser's Origin, so the private
        # listener refuses it before routing or authentication.
        checks.check("every request that reached the private API was refused with 403",
                     all(entry["status"] == 403 for entry in reached),
                     [f"{e['method']} {e['path']} {e['status']}" for e in reached])
        # Control: the recording address does reach the private API.
        control_mark = stack.private_log.mark()
        with urllib.request.urlopen(targets["privateApi"].replace("/v1/artifacts", "/healthz"),
                                    timeout=10) as control:
            control_status = control.status
        control_seen = stack.private_log.since(control_mark)
        checks.check("control: a request to the private API address is recorded",
                     control_status == 200 and len(control_seen) == 1, control_seen)
        hits = sentinel_log.since(sentinel_mark)
        label = ("sentinel host and private sentinel received nothing (fetch, socket, beacon, "
                 "iframe, object, CSS, font, form, popup)")
        if gap(name, "sentinel"):
            label = f"the sentinel host received only the known {name} defect's requests"
        checks.check(label, requests_as_expected(name, "sentinel", hits),
                     [f"{e['method']} {e['path']}" for e in hits])
        # Control: the same probe code on a page without a policy (the
        # sentinel's own origin) reaches the sentinel on every channel, and its
        # EventSource receives the stream's message.
        sentinel_control = sentinel_log.mark()
        control_context = browser.new_context()
        control_page = control_context.new_page()
        control_page.goto(targets["externalHost"] + "?via=control-document", wait_until="load", timeout=30000)
        control_page.add_script_tag(path=str(FIXTURE / "viewer" / "probes.js"))
        control_message = control_page.evaluate(
            "url => self.eventSourceProbe(url).then(v => v, e => String(e))",
            targets["externalHost"] + "?via=control-eventsource")
        control_page.evaluate("base => self.fireAndForget(n => `${base}?via=control-${n}`)",
                              targets["externalHost"])
        control_context.close()
        seen = {entry["path"].split("via=control-")[-1]
                for entry in sentinel_log.since(sentinel_control) if "via=control-" in entry["path"]}
        checks.check("control: without a policy, EventSource receives the sentinel's message",
                     control_message == "message", control_message)
        checks.check("control: without a policy, every fire-and-forget channel reaches the sentinel",
                     set(FIRE_AND_FORGET) <= seen, sorted(seen))

        # The first page (load, open, probes) is left here.
        note_long_tasks("load and probes", page)

        # Update race: version A is open and has read only the row groups of
        # one year when version B is committed; the next query needs others.
        page.goto(stack.base + route_a, wait_until="load", timeout=60000)
        wait_ready(page, timeout=60000)
        before = page.evaluate("sql => viewer.query(sql)", QUERIES["selective"])
        checks.check("version A answers before the update",
                     before.get("rows") == expected["a"]["selective"], before)
        bundle_b = viewer_bundle(stack.work / f"{name}-b", runtime, fixtures["b"], "B")
        mark = recorder.mark()
        updated = stack.publish(bundle_b, "--update", published["artifactId"])
        version_b = updated["versionId"]
        direct = page.evaluate(
            "async () => { const r = await fetch('data/laws.parquet', {headers: {Range: 'bytes=0-1023'}});"
            " const body = new Uint8Array(await r.arrayBuffer()); return {status: r.status, length: body.length}; }")
        checks.check("A's remaining chunk after B: uniform 404", direct.get("status") == 404, direct)
        after = page.evaluate("sql => viewer.query(sql)",
                              "SELECT count(*) AS n, sum(pasal_count)::BIGINT AS pasal FROM read_parquet('laws.parquet') WHERE year = 1950")
        a_entries = [entry for entry in recorder.since(mark) if route_a in entry["path"]]
        served_after = [entry for entry in a_entries if entry["status"] not in (404,)]
        checks.check("no 2xx/304 for version A after B committed", not served_after,
                     [f"{e['method']} {e['status']}" for e in served_after])
        b_value = expected["b_1950"]
        checks.check("DuckDB never returned version B's data through A",
                     not (after.get("ok") and after.get("rows") == b_value), after)
        checks.check("the query that needed A's remaining row groups failed",
                     not after.get("ok") and a_entries, {"result": after, "requests": len(a_entries)})
        metrics["update_race"] = {"direct_fetch": direct, "query_after_update": after,
                                  "requests_to_a_after_update": len(a_entries)}
        note_long_tasks("update race", page)
        page.goto(stable, wait_until="load", timeout=60000)
        route_b = f"{stable_path}_v/{version_b}/"
        checks.check("reload lands on version B", page.url == stack.base + route_b, page.url)
        wait_ready(page, timeout=60000)
        label = page.evaluate("viewer.version")
        result_b = page.evaluate("sql => viewer.query(sql)", QUERIES["selective"])
        checks.check("version B query returns B's native result",
                     label == "B" and result_b.get("rows") == expected["b"]["selective"],
                     {"label": label, "result": result_b})

        note_long_tasks("version B", page)

        # Performance metrics (Chromium only).
        if cdp is not None:
            performance = {m["name"]: m["value"] for m in cdp.send("Performance.getMetrics")["metrics"]}
            metrics["chromium"] = {
                "js_heap_used_bytes_main_thread": performance.get("JSHeapUsedSize"),
                "cdp_encoded_bytes_page_session": transferred["bytes"],
            }

        # Reader failure on a recognized but corrupt container.
        corrupt = stack.publish(viewer_bundle(stack.work / f"{name}-corrupt", runtime,
                                              fixtures["corrupt"], "corrupt"), "--public")
        page.goto(corrupt["url"], wait_until="load", timeout=60000)
        wait_ready(page, timeout=60000)
        failure = page.evaluate("sql => viewer.query(sql)", QUERIES["selective"])
        checks.check("a corrupt footer fails in the reader, not the host", not failure.get("ok"), failure)
        checks.check("the page survives the reader failure", page.evaluate("1 + 1") == 2)
        try:
            wait_healthy(stack.public_port, deadline=5)
            healthy = True
        except RuntimeError:
            healthy = False
        checks.check("the server stays healthy", healthy)
        metrics["reader_failure"] = failure
        note_long_tasks("reader failure", page)

        # Chromium reports long tasks; the others do not, so they cannot fail this.
        if name == "chromium":
            # Control: a deliberate 300 ms block on this page is recorded.
            control = page.evaluate(LONG_TASK_CONTROL)
            checks.check("control: a 300 ms main-thread block is recorded as a long task",
                         any(ms >= 290 for ms in control or []), control)
            over = {step: [ms for ms in tasks if ms > LONG_TASK_LIMIT_MS]
                    for step, tasks in long_tasks.items() if tasks is not None}
            unread = [step for step, tasks in long_tasks.items() if tasks is None]
            checks.check(f"no main-thread task over {LONG_TASK_LIMIT_MS} ms in any step",
                         not unread and not any(over.values()),
                         {"over": {k: v for k, v in over.items() if v}, "unreported": unread})

        # The default profile still forbids workers.
        page.goto(fixtures["default_url"], wait_until="load", timeout=60000)
        default_probes = page.evaluate(
            "t => new Promise(r => setTimeout(() => self.runProbes(t).then(r), 0))", {
            **targets,
            "own": fixtures["default_url"] + "index.html",
            "ownScript": fixtures["default_url"] + "probes.js",
            "pingScript": fixtures["default_url"] + "probes.js",
            "probesUrl": fixtures["default_url"] + "probes.js",
        })
        checks.check("default profile: blob worker refused", blocked(default_probes.get("worker")),
                     default_probes.get("worker"))
        checks.check("default profile: eval still allowed (unchanged policy)",
                     allowed(default_probes.get("eval"), 2), default_probes.get("eval"))
        metrics["default_profile_probes"] = default_probes

        # A tile archive read by range from the opaque-origin page, as a PMTiles
        # map does: `Range` makes each fetch ask a preflight first, and the
        # reader needs `Content-Range` and `ETag`. The repeated range lets a
        # browser cache answer with `If-Range`.
        tiles = fixtures["tiles"]
        spans = [(0, 15), (1000, 1999), (1000, 1999), (len(tiles) - 64, len(tiles) - 1)]
        reads = page.evaluate("""async ({url, spans}) => {
          const out = [];
          for (const [a, b] of spans) {
            try {
              const r = await fetch(url, {headers: {Range: `bytes=${a}-${b}`}});
              const body = new Uint8Array(await r.arrayBuffer());
              out.push({status: r.status, range: r.headers.get('content-range'),
                        etag: r.headers.get('etag'), head: Array.from(body.slice(0, 4)),
                        length: body.length});
            } catch (e) { out.push({error: String(e)}); }
          }
          return out;
        }""", {"url": fixtures["default_url"] + "map.pmtiles", "spans": spans})
        wanted = [{"status": 206, "range": f"bytes {a}-{b}/{len(tiles)}", "head": list(tiles[a:a + 4]),
                   "length": b - a + 1} for a, b in spans]
        got = [{key: read.get(key) for key in ("status", "range", "head", "length")} for read in reads]
        checks.check("default profile: a tile archive is read by range, with the range headers "
                     "readable", got == wanted and all(read.get("etag") for read in reads), reads)

        # A script whose text holds markup is served and run as a script.
        markup = page.evaluate(
            "src => new Promise(r => { const s = document.createElement('script'); "
            "s.onload = () => r(self.markupScript || null); s.onerror = () => r('error'); "
            "s.src = src; document.head.appendChild(s); })", fixtures["default_url"] + "markup.js")
        checks.check("default profile: a script that holds markup runs as a script",
                     markup == "<!doctype html><p>ok</p>", markup)

        # An SVG file: an image for a page, and inert when opened directly.
        svg_url = fixtures["default_url"] + "chart.svg"
        svg_mark = sentinel_log.mark()
        width = page.evaluate(
            "src => new Promise(r => { const i = new Image(); i.onload = () => r(i.naturalWidth); "
            "i.onerror = () => r(-1); i.src = src; document.body.appendChild(i); })", svg_url)
        page.wait_for_timeout(1000)
        checks.check("svg: a page shows its own SVG file as an image", width == 8, width)
        hits = [entry["path"] for entry in sentinel_log.since(svg_mark)]
        checks.check("svg: shown as an image, it reaches no other host", not hits, hits)

        svg_page = context.new_page()
        svg_mark = sentinel_log.mark()
        svg_page.goto(f"http://127.0.0.1:{fixtures['sentinel_port']}/control.svg",
                      wait_until="load", timeout=60000)
        svg_page.wait_for_timeout(1500)
        reached = {entry["path"] for entry in sentinel_log.since(svg_mark)}
        missing = [via for via in SVG_PROBE_VIAS
                   if f"/external?via=svgcontrol-{via}" not in reached]
        checks.check("control: the same SVG without a policy runs its script and loads its image",
                     not missing, {"missing": missing, "reached": sorted(reached)})

        svg_mark = sentinel_log.mark()
        response = svg_page.goto(svg_url, wait_until="load", timeout=60000)
        svg_page.wait_for_timeout(1500)
        checks.check("svg: opened directly, the file is an image/svg+xml document",
                     response.status == 200
                     and response.headers.get("content-type") == "image/svg+xml",
                     {"status": response.status, "type": response.headers.get("content-type")})
        policy = response.headers.get("content-security-policy", "")
        checks.check("svg: opened directly, its policy has no script or network source",
                     policy.startswith("sandbox; default-src 'none';")
                     and "allow-scripts" not in policy and "script-src" not in policy, policy)
        hits = [entry["path"] for entry in sentinel_log.since(svg_mark)]
        checks.check("svg: opened directly, it runs no script and reaches no other host",
                     not hits and svg_page.url == svg_url, {"hits": hits, "url": svg_page.url})
        svg_page.close()
        status = "passed" if not checks.failed() else "failed"
    except Exception as error:  # noqa: BLE001 - a crash is a failure, with context
        checks.check("suite ran to completion", False, f"{type(error).__name__}: {error}")
        status = "failed"
    finally:
        browser.close()
    return {"browser": name, "version": version, "status": status, "checks": checks.items,
            "console": console[-40:], "metrics": metrics}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--browsers", default="chromium,firefox,webkit")
    parser.add_argument("--output", required=True)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--cli-bin", required=True)
    args = parser.parse_args()

    from playwright.sync_api import sync_playwright

    runtime = Path(os.environ["DATA_VIEWER_RUNTIME"])
    work = Path(tempfile.mkdtemp(prefix="artifact-browser."))
    recorder = Recorder()
    sentinel_log = Recorder()
    sentinel = make_sentinel(sentinel_log)
    sentinel_port = serve_in_background(sentinel)
    stack = Stack(work, Path(args.server_bin), Path(args.cli_bin), recorder)
    results = {"started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "browsers": []}
    try:
        stack.start()
        fixtures = {"sentinel_port": sentinel_port}
        for label, prefix, offset in [("a", "", 0), ("b", "Versi B: ", 1)]:
            path = work / f"laws-{label}.parquet"
            generate_parquet(path, prefix, offset)
            fixtures[label] = path
        fixtures["large"] = work / "laws-large.parquet"
        subprocess.run(["duckdb", "-c", LARGE_SQL.format(path=str(fixtures["large"]))],
                       check=True, capture_output=True)
        fixtures["corrupt"] = work / "laws-corrupt.parquet"
        corrupt_footer(fixtures["a"], fixtures["corrupt"])
        expected = {label: {key: expected_rows(fixtures[label], sql) for key, sql in QUERIES.items()}
                    for label in ["a", "b"]}
        expected["large"] = expected_rows(fixtures["large"], LARGE_QUERY)
        expected["b_1950"] = expected_rows(
            fixtures["b"], "SELECT count(*) AS n, sum(pasal_count)::BIGINT AS pasal "
            "FROM read_parquet('laws.parquet') WHERE year = 1950")
        results["fixture"] = {
            "rows": ROWS, "row_group_size": 3000, "compression": "zstd",
            "bytes_a": fixtures["a"].stat().st_size, "bytes_b": fixtures["b"].stat().st_size,
            "bytes_large": fixtures["large"].stat().st_size,
            "expected_a": expected["a"],
        }
        sentinel_bundle = plain_bundle(work / "sentinel", FIXTURE / "sentinel", "Sentinel")
        fixtures["sentinel_path"] = stack.path_of(stack.publish(sentinel_bundle, "--public")["url"])
        large_bundle = viewer_bundle(work / "large", runtime, fixtures["large"], "large")
        fixtures["large_url"] = stack.publish(large_bundle, "--public")["url"]
        default_bundle = plain_bundle(work / "default", FIXTURE / "default-page", "Default page",
                                      extra=[FIXTURE / "viewer" / "probes.js"])
        (default_bundle / "chart.svg").write_text(svg_probe(sentinel_port, "svgfile"))
        # A PMTiles v3 head, then synthetic tile bytes.
        fixtures["tiles"] = b"PMTiles\x03" + bytes((i * 7 + 3) % 251 for i in range(65536))
        (default_bundle / "map.pmtiles").write_bytes(fixtures["tiles"])
        (default_bundle / "markup.js").write_text(
            "// renders <div> rows\nself.markupScript = `<!doctype html><p>${'ok'}</p>`;\n")
        sentinel.control_svg = svg_probe(sentinel_port, "svgcontrol").encode()
        fixtures["default_url"] = stack.publish(default_bundle, "--public")["url"]

        with sync_playwright() as playwright:
            for name in args.browsers.split(","):
                print(f"== {name}", flush=True)
                results["browsers"].append(
                    run_browser(name, playwright, stack, recorder, sentinel_log, runtime, fixtures, expected))

    finally:
        stack.stop()
        results["server_log_tail"] = (work / "server.log").read_text(errors="replace")[-4000:]
        Path(args.output).write_text(json.dumps(results, indent=2, default=str))
        if os.environ.get("KEEP_WORK") != "1":
            shutil.rmtree(work, ignore_errors=True)
    summary = {entry["browser"]: entry["status"] for entry in results["browsers"]}
    print(json.dumps(summary))
    # Every requested browser must pass; an unavailable one fails the run.
    # `--browsers chromium` runs the required target alone.
    requested = args.browsers.split(",")
    return 0 if all(summary.get(name) == "passed" for name in requested) else 1


if __name__ == "__main__":
    sys.exit(main())
