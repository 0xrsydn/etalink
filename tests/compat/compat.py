"""Old/new client-server combinations for the data-viewer-v1 profile.

Runs the binaries of the baseline build (OLD: the revision in
tests/compat/BASELINE, whose binaries are bin/artifact-server and bin/artifact)
against this build's (NEW), with disposable data directories on loopback:

1. new CLI -> old server: a legacy bundle publishes; a bundle that requires
   the profile stops before any reservation; `capabilities` and
   `check --server` report that the server predates capabilities.
2. old CLI -> new server: a legacy bundle publishes; the old CLI refuses a
   manifest with `presentationProfile` locally, sending nothing; the old CLI
   inspects and downloads a data-viewer version published by the new CLI.
3. data directory: the new server opens an old data directory (migration),
   serves its existing link unchanged, and reports the old version without a
   profile; the old server refuses the migrated directory.

Standard library only. Run through tests/compat/run.sh.
"""

import argparse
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
import urllib.error
import urllib.request
from pathlib import Path

SCOPES = ["upload", "read_private", "delete", "publish_public"]
PAGE = b"<!doctype html><title>Legacy</title><p>legacy page</p>"


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def get(url, headers=None):
    request = urllib.request.Request(url, headers=headers or {})
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            return response.status, response.headers, response.read()
    except urllib.error.HTTPError as error:
        # The headers stay an HTTPMessage: name lookups ignore case.
        return error.code, error.headers, error.read()


class RecordingProxy:
    """Forwards to a listener and records `METHOD path` of every request on
    arrival, so a check can prove what a client sent, not only what the server
    later lists."""

    def __init__(self, upstream_port):
        self.requests = []
        lock = threading.Lock()
        requests = self.requests

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def forward(self):
                with lock:
                    requests.append(f"{self.command} {self.path}")
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length else None
                upstream = http.client.HTTPConnection("127.0.0.1", upstream_port, timeout=30)
                headers = {k: v for k, v in self.headers.items()
                           if k.lower() not in ("connection", "transfer-encoding")}
                upstream.request(self.command, self.path, body=body, headers=headers)
                response = upstream.getresponse()
                data = response.read()
                self.send_response_only(response.status, response.reason)
                for name, value in response.getheaders():
                    if name.lower() not in ("connection", "transfer-encoding", "content-length"):
                        self.send_header(name, value)
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Connection", "close")
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(data)
                upstream.close()
                self.close_connection = True

            do_GET = do_HEAD = do_POST = do_PUT = do_DELETE = do_PATCH = do_OPTIONS = forward

        self.server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Server:
    def __init__(self, binary, work, profiles):
        self.binary = binary
        self.work = work
        self.data = work / "data"
        self.data.mkdir(parents=True, exist_ok=True)
        self.home = work / "home"
        self.home.mkdir(exist_ok=True)
        self.private_port = free_port()
        self.public_port = free_port()
        self.config = work / "server.toml"
        lines = [
            "[server]", f"data_dir = {json.dumps(str(self.data))}", "",
            "[storage]", 'type = "filesystem"', f"path = {json.dumps(str(self.data / 'objects'))}", "",
            "[public]", f'bind = "127.0.0.1:{self.public_port}"',
            f'base_url = "http://127.0.0.1:{self.public_port}"',
        ]
        if profiles:
            lines.append("presentation_profiles = [" + ", ".join(json.dumps(p) for p in profiles) + "]")
        self.config.write_text("\n".join(lines) + "\n")
        self.process = None

    def env(self):
        return {"HOME": str(self.home), "PATH": os.environ.get("PATH", ""), "RUST_LOG": "info"}

    def provision(self, name):
        secret = self.work / f"secret-{name}"
        command = [program(self.binary, "etalink-server", "artifact-server"), "--config", str(self.config), "provision",
                   "--namespace", "owner", "--secret-file", str(secret), "--data-dir", str(self.data)]
        for scope in SCOPES:
            command += ["--scope", scope]
        subprocess.run(command, check=True, env=self.env(), capture_output=True)
        return secret.read_text()

    def start(self):
        self.log = open(self.work / "server.log", "ab")
        self.process = subprocess.Popen(
            [program(self.binary, "etalink-server", "artifact-server"), "--config", str(self.config),
             "--data-dir", str(self.data), "--bind", f"127.0.0.1:{self.private_port}"],
            env=self.env(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=self.log)
        deadline = time.time() + 20
        while time.time() < deadline:
            if self.process.poll() is not None:
                return False
            try:
                for port in (self.private_port, self.public_port):
                    urllib.request.urlopen(f"http://127.0.0.1:{port}/healthz", timeout=1)
                return True
            except OSError:
                time.sleep(0.05)
        return False

    def stop(self):
        if self.process and self.process.poll() is None:
            self.process.kill()
            self.process.wait()

    def log_text(self):
        return (self.work / "server.log").read_text(errors="replace")


def program(directory, name, legacy):
    """The binary `name` in `directory`, or `legacy` in a build from before the rename."""
    path = directory / name
    return str(path if path.exists() else directory / legacy)


def cli(binary, server, token, *args, port=None):
    env = {"HOME": str(server.home), "PATH": os.environ.get("PATH", ""), "ETALINK_TOKEN": token,
           "ARTIFACT_TOKEN": token}
    result = subprocess.run(
        [program(binary, "etalink", "artifact"), "--endpoint", f"http://127.0.0.1:{port or server.private_port}",
         "--json", *args], env=env, capture_output=True, text=True)
    return result


def envelope(result):
    lines = [line for line in result.stderr.splitlines() if line.startswith("{")]
    return json.loads(lines[-1]) if lines else {}


def bundle(root, profile, data=None):
    root.mkdir(parents=True)
    (root / "index.html").write_bytes(PAGE)
    manifest = {"schemaVersion": 1, "title": "Compat " + root.name, "kind": "web",
                "entrypoint": "index.html"}
    if profile:
        manifest["presentationProfile"] = profile
        (root / "data").mkdir()
        (root / "data" / "x.parquet").write_bytes(data)
    (root / "artifact.json").write_text(json.dumps(manifest))
    return root


def parquet():
    body = bytes(range(256)) * 4
    footer = b"\x15" * 32
    return b"PAR1" + body + footer + len(footer).to_bytes(4, "little") + b"PAR1"


class Report:
    def __init__(self):
        self.items = []

    def check(self, name, passed, detail=None):
        self.items.append({"name": name, "passed": bool(passed), "detail": detail})
        print(("PASS " if passed else "FAIL ") + name + ("" if passed else f": {detail}"), flush=True)


def listing(binary, server, token):
    result = cli(binary, server, token, "list")
    return [entry["title"] for entry in json.loads(result.stdout)["artifacts"]] if result.returncode == 0 else None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--old", required=True, type=Path)
    parser.add_argument("--new", required=True, type=Path)
    parser.add_argument("--output", required=True)
    args = parser.parse_args()
    # Every check assumes the old build predates capability reports. A newer
    # "old" build fails checks that are not regressions, so stop here instead.
    probe = subprocess.run([program(args.old, "etalink", "artifact"), "capabilities", "--help"],
                           capture_output=True)
    if probe.returncode == 0:
        print(f"{args.old} is not a baseline build: its CLI has the capabilities command.\n"
              "Use the revision in tests/compat/BASELINE (run.sh builds it when OLD_PACKAGE is unset).",
              file=sys.stderr)
        return 2
    report = Report()
    root = Path(tempfile.mkdtemp(prefix="artifact-compat."))
    servers = []
    try:
        # 1. new CLI -> old server.
        old_server = Server(args.old, root / "old-server", [])
        token = old_server.provision("owner")
        report.check("old server starts", old_server.start(), old_server.log_text()[-500:])
        servers.append(old_server)
        legacy = cli(args.new, old_server, token, "publish", str(bundle(root / "b1", None)), "--directory")
        report.check("new CLI publishes a legacy bundle to the old server", legacy.returncode == 0, legacy.stderr)
        before = listing(args.new, old_server, token)
        proxy = RecordingProxy(old_server.private_port)
        viewer = cli(args.new, old_server, token, "publish",
                     str(bundle(root / "b2", "data-viewer-v1", parquet())), "--directory", "--public",
                     port=proxy.port)
        proxy.close()
        report.check("new CLI with a profile against the old server: unsupported, exit 3",
                     viewer.returncode == 3 and envelope(viewer).get("error", {}).get("code") == "unsupported",
                     {"exit": viewer.returncode, "stderr": viewer.stderr[-400:]})
        report.check("the only request was the capability report",
                     proxy.requests == ["GET /v1/capabilities"], proxy.requests)
        after = listing(args.new, old_server, token)
        report.check("the listing is unchanged (a supporting check; the proxy is the proof)",
                     before is not None and after == before, {"before": before, "after": after})
        capabilities = cli(args.new, old_server, token, "capabilities")
        report.check("new CLI capabilities against the old server: unsupported, exit 3",
                     capabilities.returncode == 3, capabilities.stderr[-300:])
        checked = cli(args.new, old_server, token, "check", str(root / "b2"), "--directory", "--server")
        report.check("check --server reports that the old server predates capabilities",
                     checked.returncode == 4 and "predates capability reports" in checked.stdout,
                     checked.stdout[-400:])
        old_server.stop()

        # 2. old CLI -> new server.
        new_server = Server(args.new, root / "new-server", ["data-viewer-v1"])
        token = new_server.provision("owner")
        report.check("new server starts", new_server.start(), new_server.log_text()[-500:])
        servers.append(new_server)
        legacy = cli(args.old, new_server, token, "publish", str(bundle(root / "b3", None)), "--directory")
        report.check("old CLI publishes a legacy bundle to the new server", legacy.returncode == 0, legacy.stderr)
        before = listing(args.old, new_server, token)
        proxy = RecordingProxy(new_server.private_port)
        refused = cli(args.old, new_server, token, "publish", str(root / "b2"), "--directory",
                      port=proxy.port)
        proxy.close()
        report.check("old CLI refuses a manifest with presentationProfile locally",
                     refused.returncode == 4
                     and envelope(refused).get("error", {}).get("code") == "invalid_manifest",
                     {"exit": refused.returncode, "stderr": refused.stderr[-300:]})
        report.check("the refusal sent no request", proxy.requests == [], proxy.requests)
        after = listing(args.old, new_server, token)
        report.check("the listing is unchanged (a supporting check; the proxy is the proof)",
                     before is not None and after == before, {"before": before, "after": after})
        published = cli(args.new, new_server, token, "publish", str(root / "b2"), "--directory", "--public")
        report.check("new CLI publishes the data-viewer bundle", published.returncode == 0, published.stderr)
        artifact_id = json.loads(published.stdout)["artifactId"] if published.returncode == 0 else ""
        inspected = cli(args.old, new_server, token, "inspect", artifact_id)
        report.check("old CLI inspects a data-viewer artifact", inspected.returncode == 0, inspected.stderr)
        target = root / "download"
        downloaded = cli(args.old, new_server, token, "download", artifact_id, "--output", str(target))
        same = (target / "data" / "x.parquet").exists() and \
            (target / "data" / "x.parquet").read_bytes() == parquet()
        report.check("old CLI downloads a data-viewer version byte for byte",
                     downloaded.returncode == 0 and same, downloaded.stderr)
        new_server.stop()

        # 3. Data directory: old -> new, and new -> old.
        shared = Server(args.old, root / "shared", [])
        token = shared.provision("owner")
        report.check("old server starts on a fresh directory", shared.start())
        servers.append(shared)
        old_link = cli(args.old, shared, token, "publish", str(bundle(root / "b4", None)), "--directory", "--public")
        url = json.loads(old_link.stdout)["url"]
        status, headers, body = get(url + "index.html")
        old_policy = headers.get("Content-Security-Policy")
        report.check("the old link serves a page with a sandbox policy",
                     status == 200 and (old_policy or "").startswith("sandbox"),
                     {"status": status, "policy": old_policy})
        shared.stop()
        shared.binary = args.new
        report.check("new server opens the old directory (migration)", shared.start(), shared.log_text()[-500:])
        status_new, headers_new, body_new = get(url + "index.html")
        report.check("the old link serves the same bytes and policy",
                     (status_new, body_new, headers_new.get("Content-Security-Policy"))
                     == (status, body, old_policy),
                     {"status": status_new, "policy": headers_new.get("Content-Security-Policy")})
        opener = urllib.request.build_opener(NoRedirect)
        try:
            root_status = opener.open(url, timeout=10).status
        except urllib.error.HTTPError as error:
            root_status = error.code
        report.check("the old link's root is not redirected", root_status == 200, root_status)
        artifact_id = json.loads(old_link.stdout)["artifactId"]
        detail = cli(args.new, shared, token, "inspect", artifact_id)
        report.check("new CLI inspects the old artifact", detail.returncode == 0, detail.stderr)
        shared.stop()
        shared.binary = args.old
        started = shared.start()
        report.check("old server refuses the migrated directory",
                     not started and "newer than the supported version" in shared.log_text(),
                     shared.log_text()[-400:])
    finally:
        for server in servers:
            server.stop()
        Path(args.output).write_text(json.dumps({"checks": report.items}, indent=2))
        if os.environ.get("KEEP_WORK") != "1":
            shutil.rmtree(root, ignore_errors=True)
    failed = [item for item in report.items if not item["passed"]]
    print(f"{len(report.items) - len(failed)} passed, {len(failed)} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
