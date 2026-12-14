#!/usr/bin/env python3
"""Benchmark of the artifact server: publish time and public read latency.

Run through tests/bench/run.sh inside `nix develop .#bench`. It starts a
release-build server on disposable local storage, publishes synthetic bundles
with the CLI, and drives the public viewer with `oha`. A plain static file
server (Caddy) serves the same files as the comparison.

What is measured:

- publish: wall-clock time of `etalink publish` for each bundle size, and of
  one `--update`;
- cold read: the first public request for a version after a server restart;
- read: for each case, the highest throughput the server sustains
  (closed loop), then latency percentiles at a fixed request rate of half that
  throughput (open loop, with latency correction, so a slow response delays
  nothing and hides nothing);
- peak resident memory of the server process.

The load generator and the server share one machine and the loopback
interface. The figures compare builds of this server on one host; they are not
production latency. See docs/BENCHMARKS.md.
"""

import argparse
import json
import os
import pathlib
import platform
import random
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import urllib.request

SCOPES = ["upload", "read_private", "delete", "publish_public"]
SMALL_FILE_BYTES = 2048
BIG_FILE_BYTES = 1 << 20
RANGE_BYTES = 64 << 10
CONNECTIONS = 16
# The share of the measured maximum throughput used for the latency runs.
RATE_SHARE = 0.5
# Files in the temporary artifact of a remote run.
REMOTE_FILES = 50
PERCENTILES = ["p50", "p90", "p95", "p99", "p99.9"]

LIMITS = {
    "maxUploadBytes": 1 << 30,
    "maxFileBytes": 1 << 30,
    "maxFiles": 8192,
    "maxPathBytes": 1024,
    "maxManifestBytes": 64 << 10,
    "maxTitleChars": 200,
    "maxEntrypointBytes": 512,
    "uploadExpirySeconds": 3600,
    "maxUploadDurationSeconds": 1800,
    "maxConcurrentUploadsPerCredential": 4,
    "maxRangeBytes": 16 << 20,
    "maxPublicationExpirySeconds": 31_536_000,
    "requestHeadTimeoutSeconds": 30,
    "transferIdleTimeoutSeconds": 60,
}

PROFILES = {
    # name: (bundle sizes, repeats, requests per latency run, saturation seconds)
    "quick": ([10, 500], 1, 4_000, 3),
    "standard": ([10, 500, 2000], 3, 20_000, 5),
    "full": ([10, 500, 2000, 8000], 3, 20_000, 5),
}


def log(message):
    print(f"bench: {message}", file=sys.stderr, flush=True)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_for(url, deadline=30):
    end = time.time() + deadline
    while time.time() < end:
        try:
            with urllib.request.urlopen(url, timeout=1):
                return
        except urllib.error.HTTPError:
            return
        except OSError:
            time.sleep(0.05)
    raise RuntimeError(f"{url} did not answer")


def timed_get(url):
    """Seconds to fetch `url` completely on a new connection."""
    start = time.perf_counter()
    with urllib.request.urlopen(url, timeout=30) as response:
        response.read()
        assert response.status == 200, response.status
    return time.perf_counter() - start


class Stack:
    """One artifact server with a provisioned credential."""

    def __init__(self, work, server_bin, cli_bin):
        self.work = work
        self.server_bin = server_bin
        self.cli_bin = cli_bin
        self.data = work / "data"
        self.data.mkdir()
        self.home = work / "home"
        self.home.mkdir()
        self.private_port = free_port()
        self.public_port = free_port()
        self.base = f"http://127.0.0.1:{self.public_port}"
        self.limits = work / "limits.json"
        self.limits.write_text(json.dumps(LIMITS))
        self.config = work / "server.toml"
        self.config.write_text(
            f'[server]\ndata_dir = {json.dumps(str(self.data))}\n\n'
            f'[storage]\ntype = "filesystem"\npath = {json.dumps(str(self.data / "objects"))}\n\n'
            f'[public]\nbind = "127.0.0.1:{self.public_port}"\nbase_url = "{self.base}"\n'
        )
        self.process = None
        self.peak_rss_kib = 0
        secret = work / "secret"
        command = [str(server_bin), "--config", str(self.config), "provision",
                   "--namespace", "owner", "--secret-file", str(secret),
                   "--data-dir", str(self.data)]
        for scope in SCOPES:
            command += ["--scope", scope]
        subprocess.run(command, check=True, env=self.env(), capture_output=True)
        self.token = secret.read_text()

    def env(self):
        # Warnings only: request logging at `info` would be part of the cost.
        return {"HOME": str(self.home), "RUST_LOG": "warn", "PATH": os.environ.get("PATH", "")}

    def start(self):
        log_file = open(self.work / "server.log", "ab")
        self.process = subprocess.Popen(
            [str(self.server_bin), "--config", str(self.config), "--data-dir", str(self.data),
             "--bind", f"127.0.0.1:{self.private_port}", "--limits", str(self.limits)],
            env=self.env(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=log_file,
        )
        wait_for(f"http://127.0.0.1:{self.private_port}/healthz")
        wait_for(f"{self.base}/healthz")

    def note_memory(self):
        """Records the peak resident memory of the running server."""
        if not self.process:
            return
        try:
            status = pathlib.Path(f"/proc/{self.process.pid}/status").read_text()
        except OSError:
            return
        for line in status.splitlines():
            if line.startswith("VmHWM:"):
                self.peak_rss_kib = max(self.peak_rss_kib, int(line.split()[1]))

    def stop(self):
        if self.process:
            self.note_memory()
            self.process.kill()
            self.process.wait()
            self.process = None

    def restart(self):
        self.stop()
        self.start()

    def publish(self, bundle, *extra):
        """Publishes `bundle`; returns (seconds, report)."""
        env = {"HOME": str(self.home), "PATH": os.environ.get("PATH", ""),
               "ETALINK_TOKEN": self.token}
        start = time.perf_counter()
        result = subprocess.run(
            [str(self.cli_bin), "--endpoint", f"http://127.0.0.1:{self.private_port}", "--json",
             "publish", str(bundle), "--directory", *extra],
            env=env, capture_output=True, text=True,
        )
        elapsed = time.perf_counter() - start
        if result.returncode != 0:
            raise RuntimeError(f"etalink publish failed: {result.stderr}")
        return elapsed, json.loads(result.stdout)


def write_bundle(root, files):
    """A synthetic web bundle of `files` files: a page, small scripts, one large script.

    Returns the bundle paths of the small files. Content is deterministic.
    """
    root.mkdir(parents=True)
    (root / "index.html").write_text("<!doctype html><title>Benchmark bundle</title>\n")
    filler = "// " + "x" * 61 + "\n"
    (root / "big.js").write_text((filler * (BIG_FILE_BYTES // len(filler) + 1))[:BIG_FILE_BYTES])
    small = []
    for index in range(files - 2):
        # Directories of 256, like a real asset tree.
        path = f"assets/{index // 256:03}/{index:05}.js"
        target = root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        head = f"// file {index}\n"
        target.write_text((head + filler * (SMALL_FILE_BYTES // len(filler) + 1))[:SMALL_FILE_BYTES])
        small.append(path)
    return small


def oha(urls, *, rate=None, requests=None, seconds=None, headers=(), connections=CONNECTIONS):
    """Runs oha against `urls` (chosen at random per request); returns its JSON report."""
    with tempfile.NamedTemporaryFile("w", suffix=".urls", delete=False) as handle:
        handle.write("\n".join(urls) + "\n")
        url_file = handle.name
    command = ["oha", "--no-tui", "--output-format", "json", "-c", str(connections),
               "--urls-from-file"]
    if rate is not None:
        command += ["-q", str(rate), "--latency-correction", "-n", str(requests)]
    else:
        command += ["-z", f"{seconds}s"]
    for header in headers:
        command += ["-H", header]
    command.append(url_file)
    try:
        result = subprocess.run(command, capture_output=True, text=True, check=True)
    finally:
        os.unlink(url_file)
    return json.loads(result.stdout)


def checked(report, status):
    """Requires every response of an oha run to carry `status`."""
    codes = report.get("statusCodeDistribution", {})
    errors = report.get("errorDistribution", {})
    # A closed-loop run cuts off requests in flight at its deadline.
    errors = {name: count for name, count in errors.items() if "deadline" not in name.lower()}
    if set(codes) != {str(status)} or errors:
        raise RuntimeError(f"unexpected responses: statuses {codes}, errors {errors}")
    return report


def measure_read(name, urls, repeats, requests, saturation_seconds, *, status=200, headers=()):
    """Maximum throughput, then latency percentiles at a fixed share of it."""
    # Warm-up, discarded: connections, page cache, and the server's own caches.
    checked(oha(urls, seconds=1, headers=headers), status)
    saturated = checked(oha(urls, seconds=saturation_seconds, headers=headers), status)
    max_rps = saturated["summary"]["requestsPerSec"]
    rate = max(1, int(max_rps * RATE_SHARE))
    runs = []
    for _ in range(repeats):
        report = checked(oha(urls, rate=rate, requests=requests, headers=headers), status)
        runs.append({name: report["latencyPercentiles"][name] * 1000 for name in PERCENTILES})
    latency = {}
    for percentile in PERCENTILES:
        values = [run[percentile] for run in runs]
        latency[percentile] = {
            "medianMs": round(statistics.median(values), 3),
            "minMs": round(min(values), 3),
            "maxMs": round(max(values), 3),
        }
    case = {
        "maxRequestsPerSecond": round(max_rps, 1),
        "fixedRateRequestsPerSecond": rate,
        "requestsPerRun": requests,
        "runs": repeats,
        "latency": latency,
    }
    log(f"{name}: max {case['maxRequestsPerSecond']} rps; at {rate} rps "
        f"p50 {latency['p50']['medianMs']} ms, p99 {latency['p99']['medianMs']} ms")
    return case


def sample(paths, count=200):
    """A fixed pseudo-random sample, the same in every run."""
    chooser = random.Random(1)
    return paths if len(paths) <= count else chooser.sample(paths, count)


def host():
    model = ""
    try:
        for line in pathlib.Path("/proc/cpuinfo").read_text().splitlines():
            if line.startswith("model name"):
                model = line.split(":", 1)[1].strip()
                break
    except OSError:
        pass
    return {"cpu": model, "cores": os.cpu_count(), "kernel": platform.release(),
            "machine": platform.machine()}


def version_of(*command):
    try:
        return subprocess.run(command, capture_output=True, text=True).stdout.strip().splitlines()[0]
    except (OSError, IndexError):
        return ""


def run(args):
    sizes, repeats, requests, saturation_seconds = PROFILES[args.profile]
    work = pathlib.Path(tempfile.mkdtemp(prefix="artifact-bench-"))
    stack = Stack(work, args.server_bin, args.cli_bin)
    caddy = None
    results = {
        "schemaVersion": 1,
        "profile": args.profile,
        "revision": args.revision,
        "host": host(),
        "tools": {"oha": version_of("oha", "--version"), "caddy": version_of("caddy", "version")},
        "settings": {
            "connections": CONNECTIONS, "rateShare": RATE_SHARE,
            "smallFileBytes": SMALL_FILE_BYTES, "bigFileBytes": BIG_FILE_BYTES,
            "rangeBytes": RANGE_BYTES,
        },
        "publish": {}, "coldRead": {}, "read": {}, "baseline": {},
    }
    try:
        stack.start()
        bundles = {}
        for size in sizes:
            root = work / f"bundle-{size}"
            small = write_bundle(root, size)
            # Publishing thousands of files takes minutes; repeat the small ones.
            times = []
            for _ in range(repeats if size <= 500 else 1):
                elapsed, report = stack.publish(root, "--public")
                times.append(elapsed)
            url = report["url"]
            assert url.endswith("/"), url
            bundles[size] = (root, small, url)
            results["publish"][str(size)] = {
                "runs": len(times),
                "medianSeconds": round(statistics.median(times), 3),
                "minSeconds": round(min(times), 3),
                "maxSeconds": round(max(times), 3),
                "medianMsPerFile": round(statistics.median(times) * 1000 / size, 2),
            }
            log(f"publish {size} files: {results['publish'][str(size)]['medianSeconds']} s")
        mid = sizes[min(1, len(sizes) - 1)]
        elapsed, _ = stack.publish(bundles[mid][0], "--update", report_id(stack, bundles[mid]))
        results["publish"][f"{mid}-update"] = {"runs": 1, "medianSeconds": round(elapsed, 3)}

        # Cold: the first request for a version after a restart, when nothing
        # about it is in the server's memory. The operating system's page cache
        # stays warm, so this is the server's own cold cost.
        for size in sizes:
            _, small, url = bundles[size]
            times = []
            for _ in range(5):
                stack.restart()
                times.append(timed_get(url + small[-1]) * 1000)
            warm = [timed_get(url + small[-1]) * 1000 for _ in range(5)]
            results["coldRead"][str(size)] = {
                "coldMedianMs": round(statistics.median(times), 3),
                "warmMedianMs": round(statistics.median(warm), 3),
            }
            log(f"cold read {size} files: {results['coldRead'][str(size)]}")

        for size in sizes:
            _, small, url = bundles[size]
            results["read"][f"small-file/{size}"] = measure_read(
                f"small file, {size}-file bundle", [url + path for path in sample(small)],
                repeats, requests, saturation_seconds)
        root, small, url = bundles[mid]
        results["read"][f"root-page/{mid}"] = measure_read(
            f"root page, {mid}-file bundle", [url], repeats, requests, saturation_seconds)
        results["read"][f"big-file/{mid}"] = measure_read(
            "1 MiB file", [url + "big.js"], repeats, max(requests // 10, 1000),
            saturation_seconds)
        results["read"][f"range/{mid}"] = measure_read(
            "64 KiB range of the 1 MiB file", [url + "big.js"], repeats, requests,
            saturation_seconds, status=206, headers=[f"Range: bytes=0-{RANGE_BYTES - 1}"])
        stack.note_memory()

        # The comparison: the same files from a static file server that makes
        # no per-request decision. The gap is what a public link costs.
        caddy_port = free_port()
        caddy = subprocess.Popen(
            ["caddy", "file-server", "--listen", f"127.0.0.1:{caddy_port}", "--root", str(root)],
            env={"HOME": str(stack.home), "PATH": os.environ.get("PATH", "")},
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        static = f"http://127.0.0.1:{caddy_port}/"
        wait_for(static)
        results["baseline"][f"small-file/{mid}"] = measure_read(
            "static server, small file", [static + path for path in sample(small)],
            repeats, requests, saturation_seconds)
        results["baseline"][f"big-file/{mid}"] = measure_read(
            "static server, 1 MiB file", [static + "big.js"], repeats,
            max(requests // 10, 1000), saturation_seconds)
    finally:
        if caddy:
            caddy.kill()
            caddy.wait()
        stack.stop()
        results["serverPeakRssMiB"] = round(stack.peak_rss_kib / 1024, 1)
        if args.keep:
            log(f"work directory kept: {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
    return results


def report_id(stack, bundle):
    """The artifact a bundle was last published as, from a fresh publish report."""
    _, report = stack.publish(bundle[0], "--public")
    return report["artifactId"]


def remote_step(label, urls, rate, seconds, connections, floor_ms=None):
    """One fixed-rate step against a deployed server; returns its figures."""
    report = oha(urls, rate=rate, requests=rate * seconds, connections=connections)
    codes = report.get("statusCodeDistribution", {})
    total = sum(codes.values()) + sum(report.get("errorDistribution", {}).values())
    good = codes.get("200", 0)
    step = {
        "requestsPerSecond": rate,
        "requests": total,
        "errorShare": round(1 - good / total, 4) if total else 1.0,
        "statuses": codes,
        "errors": report.get("errorDistribution", {}),
    }
    if good:
        for name in PERCENTILES:
            value = report["latencyPercentiles"].get(name)
            if value is not None:
                step[name + "Ms"] = round(value * 1000, 1)
    log(f"{label} at {rate} rps: p50 {step.get('p50Ms')} ms, p99 {step.get('p99Ms')} ms, "
        f"errors {step['errorShare']:.1%}")
    return step


def run_remote(args):
    """A bounded, read-only load test of a deployed server.

    Publishes one temporary artifact with the configured CLI, sends GET
    requests for its files at a few fixed rates, and deletes it. It never
    requests the root page, so no view is counted. A step that fails too often
    or answers too slowly ends its case; every later, faster step is skipped.
    """
    if max(args.rates) > args.max_rate:
        raise SystemExit(f"a rate above --max-rate ({args.max_rate}) was asked for")
    work = pathlib.Path(tempfile.mkdtemp(prefix="artifact-bench-remote-"))
    env = dict(os.environ)
    results = {
        "schemaVersion": 1, "profile": "remote", "tools": {"oha": version_of("oha", "--version")},
        "settings": {"connections": args.connections, "stepSeconds": args.step_seconds,
                     "rates": args.rates, "maxErrorShare": args.max_error_share,
                     "maxP99Ms": args.max_p99_ms, "files": REMOTE_FILES},
        "remote": {},
    }
    small = write_bundle(work / "bundle", REMOTE_FILES)

    def cli(*arguments):
        result = subprocess.run([str(args.cli_bin), *arguments, "--json"], env=env,
                                capture_output=True, text=True)
        if result.returncode != 0:
            raise RuntimeError(f"etalink {arguments[0]} failed: {result.stderr}")
        return json.loads(result.stdout)

    start = time.perf_counter()
    published = cli("publish", str(work / "bundle"), "--directory", "--title",
                    "Benchmark bundle (temporary)", "--temporary", "1h")
    results["publishSeconds"] = round(time.perf_counter() - start, 2)
    artifact_id, url = published["artifactId"], published["url"]
    log(f"published {REMOTE_FILES} files in {results['publishSeconds']} s as {artifact_id}")
    try:
        origin = url.split("/p/", 1)[0]
        with urllib.request.urlopen(urllib.request.Request(
                url + small[0], headers={"User-Agent": "artifact-bench"}), timeout=30) as response:
            results["responseHeaders"] = {
                name.lower(): value for name, value in response.headers.items()
                if name.lower() in ("cache-control", "cf-cache-status", "content-encoding",
                                    "server", "via", "age")}
        cases = [
            # No publication, no metadata, no storage: the network and the
            # proxies in front of the server.
            ("health", [origin + "/healthz"], args.rates),
            ("small-file", [url + path for path in sample(small)], args.rates),
            # A megabyte per request: a tenth of the rate.
            ("big-file", [url + "big.js"],
             sorted({max(1, rate // 10) for rate in args.rates})),
        ]
        for name, urls, rates in cases:
            steps = []
            for rate in rates:
                step = remote_step(name, urls, rate, args.step_seconds, args.connections)
                steps.append(step)
                if step["errorShare"] > args.max_error_share or \
                        step.get("p99Ms", float("inf")) > args.max_p99_ms:
                    step["stoppedHere"] = True
                    log(f"{name}: stopping, the server is past the abort limits")
                    break
                time.sleep(2)
            results["remote"][name] = steps
    finally:
        try:
            cli("delete", artifact_id)
            log(f"deleted {artifact_id}")
        except RuntimeError as error:
            log(f"could not delete {artifact_id}; it expires within the hour: {error}")
        shutil.rmtree(work, ignore_errors=True)
    return results


def summarize_remote(results):
    print(f"publish of {results['settings']['files']} files: {results['publishSeconds']} s")
    print(f"response headers: {results.get('responseHeaders')}")
    for name, steps in results["remote"].items():
        for step in steps:
            print(f"{name:<11} {step['requestsPerSecond']:>4} rps  "
                  f"p50 {step.get('p50Ms', '-'):>7} ms  p95 {step.get('p95Ms', '-'):>7} ms  "
                  f"p99 {step.get('p99Ms', '-'):>7} ms  errors {step['errorShare']:.1%}"
                  + ("  STOPPED" if step.get("stoppedHere") else ""))


def flatten(results):
    """The comparable figures of a result, as {name: (value, unit, lower_is_better)}."""
    flat = {}
    for name, case in results.get("publish", {}).items():
        flat[f"publish/{name}"] = (case["medianSeconds"], "s", True)
    for name, case in results.get("coldRead", {}).items():
        flat[f"cold-read/{name}"] = (case["coldMedianMs"], "ms", True)
    for group in ("read", "baseline"):
        for name, case in results.get(group, {}).items():
            flat[f"{group}/{name} max"] = (case["maxRequestsPerSecond"], "rps", False)
            flat[f"{group}/{name} p50"] = (case["latency"]["p50"]["medianMs"], "ms", True)
            flat[f"{group}/{name} p99"] = (case["latency"]["p99"]["medianMs"], "ms", True)
    if results.get("serverPeakRssMiB"):
        flat["server peak RSS"] = (results["serverPeakRssMiB"], "MiB", True)
    return flat


def summarize(results, baseline, threshold):
    """Prints the figures, and the change against `baseline` when one is given.

    Returns the names of the figures that got worse by more than `threshold`.
    """
    now = flatten(results)
    before = flatten(baseline) if baseline else {}
    worse = []
    width = max(len(name) for name in now)
    for name, (value, unit, lower_is_better) in now.items():
        line = f"{name:<{width}}  {value:>10} {unit}"
        if name in before and before[name][0]:
            change = (value - before[name][0]) / before[name][0]
            line += f"  {change:+7.1%} vs {before[name][0]} {unit}"
            if (change if lower_is_better else -change) > threshold:
                line += "  WORSE"
                worse.append(name)
        print(line)
    return worse


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--server-bin", type=pathlib.Path)
    parser.add_argument("--cli-bin", type=pathlib.Path)
    parser.add_argument("--profile", choices=sorted(PROFILES), default="standard")
    parser.add_argument("--output", type=pathlib.Path)
    parser.add_argument("--revision", default="")
    parser.add_argument("--compare", type=pathlib.Path,
                        help="an earlier result to compare against")
    parser.add_argument("--threshold", type=float, default=0.25,
                        help="relative change reported as WORSE (default 0.25)")
    parser.add_argument("--fail-on-worse", action="store_true",
                        help="exit 1 when a figure is worse than the threshold")
    parser.add_argument("--show", type=pathlib.Path,
                        help="print an earlier result instead of running")
    parser.add_argument("--keep", action="store_true", help="keep the work directory")
    remote = parser.add_argument_group(
        "remote", "a bounded, read-only load test of a deployed server (see BENCHMARKS.md)")
    remote.add_argument("--remote", action="store_true",
                        help="test the server the CLI at --cli-bin is configured for")
    remote.add_argument("--rates", type=lambda text: [int(rate) for rate in text.split(",")],
                        default=[2, 5, 10, 20], help="requests per second of each step")
    remote.add_argument("--max-rate", type=int, default=50,
                        help="refuse to run a step above this rate (default 50)")
    remote.add_argument("--step-seconds", type=int, default=20)
    remote.add_argument("--connections", type=int, default=8)
    remote.add_argument("--max-error-share", type=float, default=0.01,
                        help="stop a case when a step fails more often than this")
    remote.add_argument("--max-p99-ms", type=float, default=3000,
                        help="stop a case when a step's p99 is above this")
    args = parser.parse_args()

    if args.remote:
        if not (args.cli_bin and args.output):
            parser.error("--cli-bin and --output are required with --remote")
        results = run_remote(args)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(results, indent=2) + "\n")
        log(f"results written to {args.output}")
        summarize_remote(results)
        return
    baseline = json.loads(args.compare.read_text()) if args.compare else None
    if args.show:
        results = json.loads(args.show.read_text())
    else:
        if not (args.server_bin and args.cli_bin and args.output):
            parser.error("--server-bin, --cli-bin, and --output are required to run")
        results = run(args)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(results, indent=2) + "\n")
        log(f"results written to {args.output}")
    if baseline and baseline.get("host") != results.get("host"):
        log("the compared result is from another host; the changes below mean little")
    worse = summarize(results, baseline, args.threshold)
    if worse and args.fail_on_worse:
        sys.exit(1)


if __name__ == "__main__":
    main()
