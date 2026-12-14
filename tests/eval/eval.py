#!/usr/bin/env python3
"""Metrics eval: what publishers and visitors experience on a deployed server.

Run through tests/eval/run.sh. It uses the `etalink` CLI with its own
endpoint and credential, publishes three generated workloads as temporary
public artifacts, measures them from this machine through their public URLs,
deletes them, and writes one JSON document. `--compare` prints how each
figure moved against an earlier run. See docs/EVAL.md.

Workloads (deterministic; no third-party files):

- small: a page, a stylesheet, and a script;
- files-500: a page and 499 scripts of 2 KiB;
- app: a page that fetches a WebAssembly module, a compressible JSON file,
  and an incompressible model, then marks itself ready.

Every figure comes from the machine that runs the eval, through whatever
sits between it and the server (Cloudflare, a reverse proxy, TLS).
"""

import argparse
import json
import pathlib
import platform
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import uuid

SCHEMA_VERSION = 1
# A safety net: the run deletes what it publishes, and the server deletes it
# after this long if the run could not.
TEMPORARY = "2h"
LIVE_TIMEOUT_SECONDS = 60
POLL_SECONDS = 0.1
ACCEPT_ENCODING = "br, gzip, zstd"
APP_ASSETS = ["app.js", "runtime.wasm", "data.json", "model.onnx"]
# Figures where a larger value is better. Every other figure is a time, a
# size, or a count of failures, where smaller is better.
HIGHER_IS_BETTER = {"cdn/hit-share", "cdn/revalidated-share", "app/compression-saving"}
# What a browser sends when it opens a link. Without these marks a client is
# answered with the link preview page (docs/API_CONTRACT.md section 11.4).
USER_AGENT = ("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) "
              "Chrome/140.0 Safari/537.36 etalink-eval")
NAVIGATE = [f"User-Agent: {USER_AGENT}", "Sec-Fetch-Mode: navigate", "Sec-Fetch-Dest: document"]
# What a page's own `fetch()` of a file of its site sends.
SUBRESOURCE = [f"User-Agent: {USER_AGENT}", "Sec-Fetch-Mode: cors", "Sec-Fetch-Dest: empty",
               "Sec-Fetch-Site: same-origin"]
# Response headers kept for each transfer.
HEADERS = ["content-type", "content-encoding", "cache-control", "cf-cache-status", "etag"]


def log(message):
    print(f"eval: {message}", file=sys.stderr, flush=True)


# ---------------------------------------------------------------- workloads


def tokens(seed, count):
    """Deterministic words: text that compresses about as well as real code."""
    rng = random.Random(seed)
    alphabet = "abcdefghijklmnopqrstuvwxyz_"
    vocabulary = ["".join(rng.choice(alphabet) for _ in range(rng.randint(3, 9)))
                  for _ in range(400)]
    return [rng.choice(vocabulary) for _ in range(count)]


def filler(seed, size):
    """`size` bytes of deterministic, compressible text."""
    out = bytearray()
    for word in tokens(seed, size // 4 + 64):
        out += word.encode() + b" "
        if len(out) >= size:
            break
    return bytes(out[:size])


def page(title, marker, body):
    return (f"<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">"
            f"<title>{title}</title><link rel=\"stylesheet\" href=\"style.css\"></head>"
            f"<body><!-- {marker} -->{body}</body></html>\n").encode()


def write(root, path, data):
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(data)


def small_workload(root, marker):
    write(root, "index.html", page("small", marker, "<p>eval</p><script src=\"app.js\"></script>"))
    write(root, "style.css", b"@charset \"utf-8\";\nbody{font:16px sans-serif}\n" + filler(1, 1024))
    write(root, "app.js", b"// eval\n" + filler(2, 2048))


def files_workload(root, marker, count):
    write(root, "index.html", page("files", marker, "<p>eval</p>"))
    write(root, "style.css", b"@charset \"utf-8\";\nbody{font:16px sans-serif}\n")
    for index in range(count - 2):
        write(root, f"js/{index // 256:02}/m{index:04}.js", b"// eval\n" + filler(100 + index, 2040))


APP_SCRIPT = """<p id="state">loading</p><script>
const started = performance.now();
Promise.all(%s.map((path) => fetch(path).then((response) => {
  if (!response.ok) throw new Error(path + ": " + response.status);
  return response.arrayBuffer();
}))).then((buffers) => {
  window.evalResult = {ms: performance.now() - started,
                       bytes: buffers.reduce((sum, buffer) => sum + buffer.byteLength, 0)};
  document.getElementById("state").textContent = document.title = "ready";
}).catch((error) => {
  window.evalResult = {error: String(error)};
  document.getElementById("state").textContent = document.title = "failed";
});
</script>""" % json.dumps(APP_ASSETS)


def app_workload(root, marker):
    write(root, "index.html", page("loading", marker, APP_SCRIPT))
    write(root, "style.css", b"@charset \"utf-8\";\nbody{font:16px sans-serif}\n")
    write(root, "app.js", b"// eval\n" + filler(3, 256 << 10))
    # A WebAssembly header, then code-like bytes: compresses like a real module.
    write(root, "runtime.wasm", b"\x00asm\x01\x00\x00\x00" + filler(4, (4 << 20) - 8))
    records = [{"id": i, "name": word, "score": i * 7 % 101, "tags": ["eval", word[:3]]}
               for i, word in enumerate(tokens(5, 9000))]
    write(root, "data.json", json.dumps(records).encode())
    # An ONNX head (ir_version 8, a producer name), then float weights, which
    # compress hardly at all.
    weights = random.Random(6).randbytes((16 << 20) - 10)
    write(root, "model.onnx", b"\x08\x08\x12\x04eval" + weights)


# ---------------------------------------------------------------- tools


class Cli:
    def __init__(self, binary):
        self.binary = binary

    def run(self, *args):
        started = time.monotonic()
        done = subprocess.run([self.binary, "--json", *args], capture_output=True, text=True)
        seconds = time.monotonic() - started
        if done.returncode != 0:
            lines = [line for line in done.stderr.splitlines() if line.startswith("{")]
            try:
                code = json.loads(lines[-1])["error"]["code"]
            except (IndexError, KeyError, ValueError):
                code = f"exit {done.returncode}"
            return None, seconds, code
        return json.loads(done.stdout), seconds, None


def curl(urls, headers=(), follow=True):
    """One `curl` process for `urls`, reusing its connection; a dict per transfer.

    The body is discarded and never decoded, so `size_download` is what
    crossed the wire.
    """
    # Header values follow the JSON after control characters no header holds.
    write_out = "%{json}\x1e" + "\x1f".join(f"%header{{{name}}}" for name in HEADERS) + "\n"
    options = ["--silent", "--show-error", "--output", "/dev/null", "--max-time", "120",
               "--write-out", write_out]
    if follow:
        options.append("--location")
    for line in headers:
        options += ["--header", line]
    command = ["curl"]
    for index, url in enumerate(urls):
        command += (["--next"] if index else []) + options + [url]
    done = subprocess.run(command, capture_output=True, text=True)
    results = []
    for line in done.stdout.split("\n"):
        if "\x1e" in line:
            measured, _, values = line.partition("\x1e")
            results.append({**json.loads(measured),
                            "headers": dict(zip(HEADERS, values.split("\x1f")))})
    if len(results) != len(urls):
        raise RuntimeError(f"curl: {done.stderr.strip()[:300]}")
    return results


def fetch_text(url):
    command = ["curl", "--silent", "--location", "--max-time", "20",
               "--write-out", "\n%{http_code}"]
    for line in NAVIGATE:
        command += ["--header", line]
    done = subprocess.run(command + [url], capture_output=True, text=True)
    body, _, status = done.stdout.rpartition("\n")
    return (int(status) if status.isdigit() else 0), body


def header(transfer, name):
    return transfer["headers"].get(name) or None


def wait_live(url, marker, started):
    """Seconds from `started` until `url` serves a page holding `marker`."""
    deadline = time.monotonic() + LIVE_TIMEOUT_SECONDS
    while time.monotonic() < deadline:
        status, body = fetch_text(url)
        if status == 200 and marker in body:
            return time.monotonic() - started
        time.sleep(POLL_SECONDS)
    return None


def percentile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, round(share * (len(ordered) - 1)))]


def site_base(url):
    """The URL a direct site's link redirects to, or the link itself."""
    transfer = curl([url], headers=NAVIGATE)[0]
    effective = transfer["url_effective"]
    return effective if effective.endswith("/") else effective + "/"


# ---------------------------------------------------------------- measuring


def publish_workload(cli, name, directory, mode, marker, figures, details, failures):
    started = time.monotonic()
    result, seconds, error = cli.run("publish", str(directory), "--directory", "--mode", mode,
                                     "--title", f"etalink eval: {name}", "--temporary", TEMPORARY)
    if error:
        failures.append({"step": f"publish/{name}", "code": error})
        log(f"{name}: publish failed: {error}")
        return None
    figures[f"publish/{name}"] = round(seconds, 3)
    live = wait_live(result["url"], marker, started)
    if live is None:
        failures.append({"step": f"live/{name}", "code": "timeout"})
    else:
        figures[f"live/{name}"] = round(live, 3)
    details["artifacts"][name] = {"artifactId": result["artifactId"], "url": result["url"], "mode": mode}
    log(f"{name}: published in {seconds:.2f} s, live after "
        f"{'never' if live is None else round(live, 2)} s")
    return result


def update_workload(cli, name, directory, artifact_id, url, figures, failures):
    marker = f"eval-update-{uuid.uuid4().hex}"
    index = directory / "index.html"
    index.write_bytes(index.read_bytes().replace(b"<!-- eval-", f"<!-- {marker} eval-".encode(), 1))
    started = time.monotonic()
    _, seconds, error = cli.run("publish", str(directory), "--directory", "--update", artifact_id,
                                "--public")
    if error:
        failures.append({"step": f"update/{name}", "code": error})
        return
    figures[f"update/{name}"] = round(seconds, 3)
    live = wait_live(url, marker, started)
    if live is None:
        failures.append({"step": f"update-live/{name}", "code": "timeout"})
    else:
        figures[f"update-live/{name}"] = round(live, 3)
    log(f"{name}: update published in {seconds:.2f} s, served after "
        f"{'never' if live is None else round(live, 2)} s")


def time_to_first_byte(url, repeat, figures, details):
    # A new connection each time: DNS, TCP, TLS, the redirect of a direct
    # site, and the first byte, as a first-time visitor sees it.
    fresh = [curl([url], headers=NAVIGATE)[0] for _ in range(repeat)]
    # One connection for all: what a visitor's next requests cost.
    reused = curl([url] * (repeat + 1), headers=NAVIGATE)[1:]
    for label, transfers in (("new", fresh), ("reused", reused)):
        values = [transfer["time_starttransfer"] * 1000 for transfer in transfers]
        figures[f"ttfb/{label}/p50"] = round(statistics.median(values), 1)
        figures[f"ttfb/{label}/p95"] = round(percentile(values, 0.95), 1)
        details["ttfb"][label] = {
            "ms": [round(value, 1) for value in values],
            "connectMs": round(statistics.median(t["time_connect"] * 1000 for t in transfers), 1),
            "tlsMs": round(statistics.median(t["time_appconnect"] * 1000 for t in transfers), 1),
            "httpVersion": transfers[0].get("http_version"),
        }


def app_assets(base, figures, details):
    urls = [base + path for path in APP_ASSETS]
    accept = [f"Accept-Encoding: {ACCEPT_ENCODING}", *SUBRESOURCE]
    first = curl(urls, headers=accept, follow=False)
    # The same requests again: a CDN that caches these answers from its cache now.
    second = curl(urls, headers=accept, follow=False)
    raw = sum(t["size_download"] for t in curl(urls, headers=SUBRESOURCE, follow=False))
    assets = {}
    for url, one, two in zip(urls, first, second):
        etag = header(one, "etag")
        revalidated = curl([url], headers=accept + ([f"If-None-Match: {etag}"] if etag else []),
                           follow=False)[0]
        assets[url.rsplit("/", 1)[1]] = {
            "status": one["http_code"],
            "wireBytes": one["size_download"],
            "seconds": round(one["time_total"], 3),
            "contentType": header(one, "content-type"),
            "contentEncoding": header(one, "content-encoding"),
            "cacheControl": header(one, "cache-control"),
            "cdnCache": [header(one, "cf-cache-status"), header(two, "cf-cache-status")],
            "repeatStatus": revalidated["http_code"],
            "repeatWireBytes": revalidated["size_download"],
        }
    details["appAssets"] = assets
    first_bytes = sum(asset["wireBytes"] for asset in assets.values())
    figures["app/wire-bytes-first"] = first_bytes
    figures["app/wire-bytes-repeat"] = sum(asset["repeatWireBytes"] for asset in assets.values())
    figures["app/compression-saving"] = round(1 - first_bytes / raw, 3) if raw else 0
    # On the second request: `HIT` is served from the CDN alone; `REVALIDATED`
    # still asked the server whether its copy is current.
    second_status = [asset["cdnCache"][1] for asset in assets.values()]
    figures["cdn/hit-share"] = round(second_status.count("HIT") / len(second_status), 3)
    figures["cdn/revalidated-share"] = round(
        second_status.count("REVALIDATED") / len(second_status), 3)
    figures["app/download-seconds"] = round(sum(asset["seconds"] for asset in assets.values()), 3)


def browser_visits(url, browser_name, figures, details):
    try:
        from playwright.sync_api import sync_playwright
    except ImportError:
        details["browser"] = "skipped: Playwright is not available (use nix develop .#browser)"
        return
    # A profile on disk, as a visitor's browser has: a fresh context keeps its
    # HTTP cache in memory, where Chromium refuses a file of 16 MiB, so the
    # repeat visit would measure the test browser instead of the server.
    profile = tempfile.mkdtemp(prefix="etalink-eval-browser-")
    with sync_playwright() as playwright:
        context = getattr(playwright, browser_name).launch_persistent_context(profile)
        browser = context.browser
        page_ = context.pages[0] if context.pages else context.new_page()
        visits = {}
        for visit in ("first", "repeat"):
            started = time.monotonic()
            if visit == "first":
                page_.goto(url)
            else:
                page_.reload()
            page_.wait_for_function("window.evalResult !== undefined", timeout=120_000)
            ready = (time.monotonic() - started) * 1000
            result = page_.evaluate("window.evalResult")
            transferred = page_.evaluate(
                "performance.getEntriesByType('navigation').concat("
                "performance.getEntriesByType('resource'))"
                ".reduce((sum, entry) => sum + (entry.transferSize || 0), 0)")
            if "error" in result:
                details["browser"] = {"error": result["error"]}
                context.close()
                shutil.rmtree(profile, ignore_errors=True)
                return
            visits[visit] = {"readyMs": round(ready, 1), "fetchMs": round(result["ms"], 1),
                             "transferBytes": transferred}
            figures[f"browser/{visit}/ready-ms"] = round(ready, 1)
            figures[f"browser/{visit}/transfer-bytes"] = transferred
        version = browser.version if browser else context.pages[0].evaluate("navigator.userAgent")
        details["browser"] = {"name": browser_name, "version": version, "visits": visits}
        context.close()
    shutil.rmtree(profile, ignore_errors=True)


# ---------------------------------------------------------------- run


def run(args):
    cli = Cli(args.cli_bin)
    capabilities, _, error = cli.run("capabilities")
    if error:
        raise SystemExit(f"eval: the server's capability report failed: {error}")
    direct = any(profile["name"] == "direct-v1" for profile in capabilities["presentationProfiles"])
    run_id = uuid.uuid4().hex
    results = {
        "schemaVersion": SCHEMA_VERSION,
        "startedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "runner": {"host": platform.node(), "python": platform.python_version(),
                   "curl": subprocess.run(["curl", "--version"], capture_output=True,
                                          text=True).stdout.split("\n")[0]},
        "server": capabilities["build"],
        "cli": subprocess.run([args.cli_bin, "--version"], capture_output=True,
                              text=True).stdout.strip(),
        "repeat": args.repeat,
        "figures": {},
        "details": {"artifacts": {}, "ttfb": {}},
        "failures": [],
    }
    figures, details, failures = results["figures"], results["details"], results["failures"]
    work = pathlib.Path(tempfile.mkdtemp(prefix="etalink-eval-"))
    try:
        workloads = {
            "small": ("sandboxed", lambda root, marker: small_workload(root, marker)),
            "files-500": ("sandboxed", lambda root, marker: files_workload(root, marker, 500)),
            "app": ("direct" if direct else "sandboxed", app_workload),
        }
        published = {}
        for name, (mode, build) in workloads.items():
            root = work / name
            marker = f"eval-{run_id}-{name}"
            build(root, marker)
            result = publish_workload(cli, name, root, mode, marker, figures, details, failures)
            if result:
                published[name] = (root, result)
        if "small" in published:
            root, result = published["small"]
            update_workload(cli, "small", root, result["artifactId"], result["url"], figures, failures)
            time_to_first_byte(result["url"], args.repeat, figures, details)
        if "app" in published:
            _, result = published["app"]
            base = site_base(result["url"])
            details["artifacts"]["app"]["siteBase"] = base
            app_assets(base, figures, details)
            if args.browser:
                browser_visits(result["url"], args.browser, figures, details)
    finally:
        created = [entry["artifactId"] for entry in details["artifacts"].values()]
        if created:
            _, _, error = cli.run("delete", *created)
            if error:
                failures.append({"step": "cleanup", "code": error})
                log(f"cleanup failed ({error}); the artifacts expire after {TEMPORARY}")
        shutil.rmtree(work, ignore_errors=True)
    figures["failures"] = len(failures)
    return results


# ---------------------------------------------------------------- reporting


def show(results):
    server = results["server"]
    print(f"server {server['name']} {server['version']} ({server.get('revision', '?')[:12]}), "
          f"from {results['runner']['host']} at {results['startedAt']}")
    for name, value in sorted(results["figures"].items()):
        print(f"  {name:32} {value}")
    for failure in results["failures"]:
        print(f"  FAILED {failure['step']}: {failure['code']}")


def compare(old, new, threshold):
    print(f"against {old['startedAt']} (server {old['server'].get('revision', '?')[:12]}, "
          f"from {old['runner']['host']})")
    if old["runner"]["host"] != new["runner"]["host"]:
        print("  note: another runner; visitor figures are not comparable")
    worse = 0
    for name in sorted(set(old["figures"]) | set(new["figures"])):
        before, after = old["figures"].get(name), new["figures"].get(name)
        if before is None or after is None:
            print(f"  {name:32} {before!s:>12} -> {after!s:>12}")
            continue
        change = (after - before) / before if before else (0 if after == before else float("inf"))
        better = change > 0 if name in HIGHER_IS_BETTER else change < 0
        mark = ""
        if abs(change) > threshold:
            mark = "better" if better else "WORSE"
            worse += mark == "WORSE"
        print(f"  {name:32} {before!s:>12} -> {after!s:>12}  {change:+7.1%}  {mark}")
    return worse


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--cli-bin", help="the etalink CLI to publish with")
    parser.add_argument("--output", help="where to write the result JSON")
    parser.add_argument("--repeat", type=int, default=20, help="requests per latency figure")
    parser.add_argument("--browser", choices=["chromium", "firefox", "webkit"],
                        help="also load the app in this browser (needs Playwright)")
    parser.add_argument("--compare", help="an earlier result to compare with")
    parser.add_argument("--threshold", type=float, default=0.25,
                        help="share of change marked better or WORSE (default 0.25)")
    parser.add_argument("--show", help="print an earlier result and exit")
    args = parser.parse_args()
    if args.show:
        show(json.loads(pathlib.Path(args.show).read_text()))
        return 0
    if not args.cli_bin or not args.output:
        parser.error("--cli-bin and --output are required")
    if shutil.which("curl") is None:
        parser.error("curl is required")
    results = run(args)
    output = pathlib.Path(args.output)
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(results, indent=2) + "\n")
    show(results)
    log(f"wrote {output}")
    if args.compare:
        compare(json.loads(pathlib.Path(args.compare).read_text()), results, args.threshold)
    return 1 if results["failures"] else 0


if __name__ == "__main__":
    sys.exit(main())
