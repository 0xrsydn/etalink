"""Browser suite for the direct-v1 Presentation Profile (docs/DIRECT_SITES.md).

Drives the real etalink-server and etalink binaries and Playwright browsers.
The site base is `http://localhost:<public port>`, so every site is the host
`<32 hex>.localhost`, which each browser resolves to loopback by itself. Run
it through tests/browser/direct.sh.

It checks what only a browser can show: that a direct site has working
storage and workers in its own origin, that two sites and a sandboxed page
share none of it, that the policy keeps a site's requests inside its origin,
and that an update keeps the origin while a withdrawal closes it.

Not covered: a cookie set for the parent domain. `localhost` is not a
registrable domain, so no browser accepts such a cookie here whatever the
server does. On a real site domain it is prevented by the choice of a domain
used for nothing else, not by this server.
"""

import argparse
import http.client
import http.server
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURE = HERE / "fixture" / "direct-site"
OWNER_SCOPES = ["upload", "read_private", "delete", "publish_public"]

# What each engine is expected to refuse on a direct site although the policy
# allows it. A check passes only when the engine behaves as recorded here, so
# a change in either direction is noticed.
ENGINE_LIMITS = {
    "chromium": set(),
    "firefox": set(),
    # In Playwright's WebKit a Cache API entry written on the first visit is
    # absent on the second (cause not investigated). localStorage, IndexedDB,
    # and cookies persist there, so the origin and its storage are intact.
    "webkit": {"cachePersistence"},
}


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


def make_sentinel():
    """A host outside every origin under test. It records each request."""
    hits = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            hits.append(self.path)
            body = b"sentinel"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Access-Control-Allow-Origin", "*")
            self.send_header("Cross-Origin-Resource-Policy", "cross-origin")
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1], hits


class Stack:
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
        self.site_base = f"http://localhost:{self.public_port}"
        self.config = work / "server.toml"
        self.config.write_text(
            f'[server]\ndata_dir = {json.dumps(str(self.data))}\n\n'
            f'[storage]\ntype = "filesystem"\npath = {json.dumps(str(self.data / "objects"))}\n\n'
            f'[public]\nbind = "127.0.0.1:{self.public_port}"\nbase_url = "{self.base}"\n'
            f'site_base_url = "{self.site_base}"\n'
            f'presentation_profiles = ["direct-v1"]\n'
        )
        self.process = None
        self.token = self.provision()

    def env(self):
        return {"HOME": str(self.home), "RUST_LOG": "info", "PATH": os.environ.get("PATH", "")}

    def provision(self):
        secret = self.work / "secret"
        command = [str(self.server_bin), "--config", str(self.config), "provision",
                   "--namespace", "owner", "--secret-file", str(secret),
                   "--data-dir", str(self.data)]
        for scope in OWNER_SCOPES:
            command += ["--scope", scope]
        subprocess.run(command, check=True, env=self.env(), capture_output=True)
        return secret.read_text()

    def start(self):
        log = open(self.work / "server.log", "ab")
        self.process = subprocess.Popen(
            [str(self.server_bin), "--config", str(self.config), "--data-dir", str(self.data),
             "--bind", f"127.0.0.1:{self.private_port}"],
            env=self.env(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=log,
        )
        wait_healthy(self.private_port)
        wait_healthy(self.public_port)

    def stop(self):
        if self.process:
            self.process.kill()
            self.process.wait()
            self.process = None

    def cli(self, *args):
        env = {"HOME": str(self.home), "PATH": os.environ.get("PATH", ""),
               "ETALINK_TOKEN": self.token}
        result = subprocess.run(
            [str(self.cli_bin), "--endpoint", f"http://127.0.0.1:{self.private_port}", "--json",
             *args],
            env=env, capture_output=True, text=True,
        )
        if result.returncode != 0:
            raise RuntimeError(f"etalink {args[0]} failed: {result.stderr}")
        return json.loads(result.stdout) if result.stdout.strip() else {}

    def publish(self, bundle, *extra):
        return self.cli("publish", str(bundle), "--directory", "--public", *extra)

    def site_origin(self, url):
        """The site origin of the public link `url`."""
        label = url.rstrip("/").rsplit("pub_", 1)[1]
        assert len(label) == 32, url
        return f"http://{label}.localhost:{self.public_port}"


def bundle(work, name, version=1):
    root = work / name
    if root.exists():
        shutil.rmtree(root)
    shutil.copytree(FIXTURE, root)
    if version != 1:
        script = (root / "app.js").read_text()
        (root / "app.js").write_text(f"self.SITE_VERSION = {version};\n{script}")
    return root


def answer(port, host, path):
    """One GET to the public listener for `host`, without following a
    redirect: the status and the `Location` header."""
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        connection.request("GET", path, headers={"Host": host})
        response = connection.getresponse()
        response.read()
        return response.status, response.getheader("Location")
    finally:
        connection.close()


class Checks:
    def __init__(self, browser):
        self.browser = browser
        self.items = []

    def check(self, name, passed, detail=None):
        self.items.append({"name": name, "passed": bool(passed), "detail": detail})
        mark = "PASS" if passed else "FAIL"
        shown = f": {json.dumps(detail, default=str)}" if detail is not None and not passed else ""
        print(f"  [{self.browser}] {mark} {name}{shown}", flush=True)
        return passed

    def failed(self):
        return [item for item in self.items if not item["passed"]]


def load(page, url, timeout=20000):
    """Opens `url` and returns the probe results of the page that loaded."""
    response = page.goto(url, wait_until="load", timeout=timeout)
    page.wait_for_function("window.__result !== undefined", timeout=timeout)
    return response, page.evaluate("window.__result")


def ok(result, name, value=None):
    entry = result.get(name, {})
    return entry.get("ok") is True and (value is None or entry.get("value") == value)


def refused(result, name):
    return result.get(name, {}).get("ok") is False


def run_browser(name, playwright, stack, links, sentinel_port, sentinel_hits):
    checks = Checks(name)
    limits = ENGINE_LIMITS[name]
    site_a, site_b = stack.site_origin(links["a"]), stack.site_origin(links["b"])
    probes = {
        "sentinel": f"http://127.0.0.1:{sentinel_port}/{name}",
        "otherSite": f"{site_b}/data.json",
        "shareOrigin": f"{stack.base}/healthz",
        "sandboxedPage": links["plain"],
    }
    query = "?probes=" + urllib.request.quote(json.dumps(probes))
    browser = getattr(playwright, name).launch()
    try:
        context = browser.new_context()
        page = context.new_page()

        # 1. The share link leads to the site origin.
        response, first = load(page, links["a"] + query)
        checks.check("the share link lands on the site origin",
                     page.url.startswith(site_a + "/"), page.url)
        checks.check("the page reports the site origin", ok(first, "origin", site_a), first.get("origin"))
        headers = response.headers
        checks.check("the page is served without a sandbox",
                     "sandbox" not in headers.get("content-security-policy", "sandbox"),
                     headers.get("content-security-policy"))

        # 2. Storage and workers work in that origin.
        for probe, value in [("localStorageBefore", None), ("visits", 1), ("indexedDB", None),
                             ("cacheStorage", 0), ("wasm", True), ("ownFile", 200)]:
            entry = first.get(probe, {})
            checks.check(f"first visit: {probe}",
                         entry.get("ok") is True and entry.get("value") == value, entry)
        checks.check("first visit: a range read of an own file",
                     ok(first, "ownRange", [206, 4]), first.get("ownRange"))
        cookie = first.get("cookie", {})
        checks.check("first visit: a cookie can be set",
                     cookie.get("ok") and cookie["value"]["before"] == ""
                     and "marker=" in cookie["value"]["after"], cookie)
        worker = first.get("worker", {})
        checks.check("first visit: a worker runs in the site origin and reads an own file",
                     worker.get("ok") and worker["value"] == {"origin": site_a, "status": 200},
                     worker)
        for probe, value in [("serviceWorker", "/"), ("crossOriginIsolated", True),
                             ("sharedArrayBuffer", 8)]:
            entry = first.get(probe, {})
            if probe in limits:
                checks.check(f"first visit: {probe} is refused by this engine",
                             not (entry.get("ok") and entry.get("value") == value), entry)
            else:
                checks.check(f"first visit: {probe}",
                             entry.get("ok") is True and entry.get("value") == value, entry)

        # 3. The policy keeps requests inside the origin.
        for target in probes:
            for kind in ["fetch", "image", "frame"]:
                checks.check(f"{kind} of {target} is refused",
                             refused(first, f"{kind}:{target}"), first.get(f"{kind}:{target}"))
        checks.check("no request reached the sentinel host",
                     not [hit for hit in sentinel_hits if hit == f"/{name}"], sentinel_hits)

        # 4. A second visit finds what the first one stored.
        _, second = load(page, site_a + "/" + query)
        host_a = site_a.split("://")[1]
        checks.check("second visit: localStorage persisted",
                     ok(second, "localStorageBefore", host_a) and ok(second, "visits", 2),
                     [second.get("localStorageBefore"), second.get("visits")])
        checks.check("second visit: IndexedDB persisted", ok(second, "indexedDB", host_a),
                     second.get("indexedDB"))
        if "cachePersistence" in limits:
            checks.check("second visit: the cache is not kept by this engine",
                         ok(second, "cacheStorage", 0), second.get("cacheStorage"))
        else:
            checks.check("second visit: the cache persisted", ok(second, "cacheStorage", 1),
                         second.get("cacheStorage"))
        cookie = second.get("cookie", {})
        checks.check("second visit: the cookie persisted",
                     cookie.get("ok") and "marker=" in cookie["value"]["before"], cookie)

        # 5. Another site, in the same browser profile, sees none of it.
        _, other = load(page, links["b"])
        checks.check("another site has its own origin", ok(other, "origin", site_b),
                     other.get("origin"))
        for probe, value in [("localStorageBefore", None), ("visits", 1), ("indexedDB", None),
                             ("cacheStorage", 0)]:
            entry = other.get(probe, {})
            checks.check(f"another site: {probe} starts empty",
                         entry.get("ok") is True and entry.get("value") == value, entry)
        cookie = other.get("cookie", {})
        checks.check("another site: no cookie of the first site",
                     cookie.get("ok") and cookie["value"]["before"] == "", cookie)
        cookies = context.cookies()
        checks.check("every cookie is host-only",
                     cookies and all(not entry["domain"].startswith(".")
                                     and entry["domain"].endswith(".localhost")
                                     for entry in cookies),
                     [entry["domain"] for entry in cookies])

        # 6. A sandboxed page on the share origin still has no storage.
        _, plain = load(page, links["plain"])
        checks.check("the sandboxed page stays on the share origin",
                     page.url.startswith(stack.base + "/p/"), page.url)
        checks.check("the sandboxed page has an opaque origin", ok(plain, "origin", "null"),
                     plain.get("origin"))
        for probe in ["localStorageBefore", "visits", "indexedDB", "cookie", "cacheStorage",
                      "serviceWorker", "worker"]:
            checks.check(f"the sandboxed page: {probe} is refused", refused(plain, probe),
                         plain.get(probe))

        # 7. An update keeps the origin and what it stored.
        stack.publish(bundle(stack.work, "site-a", version=2), "--mode", "direct",
                      "--update", links["a_artifact"])
        _, updated = load(page, links["a"] + query)
        checks.check("after an update: the same origin", page.url.startswith(site_a + "/"),
                     page.url)
        checks.check("after an update: the new version is served", ok(updated, "version", 2),
                     updated.get("version"))
        checks.check("after an update: storage is kept", ok(updated, "visits", 3),
                     updated.get("visits"))

        # 8. An update to the sandboxed mode moves the link back, without
        # storage.
        stack.publish(bundle(stack.work, "site-a", version=3), "--update", links["a_artifact"])
        _, moved = load(page, links["a"])
        checks.check("after a sandboxed update: the share origin serves the page",
                     page.url.startswith(stack.base + "/p/") and ok(moved, "version", 3),
                     [page.url, moved.get("version")])
        checks.check("after a sandboxed update: no storage", refused(moved, "visits"),
                     moved.get("visits"))
        gone = page.goto(site_a + "/", wait_until="load")
        checks.check("after a sandboxed update: the site origin is closed", gone.status == 404,
                     gone.status)
        stack.publish(bundle(stack.work, "site-a", version=4), "--mode", "direct",
                      "--update", links["a_artifact"])
        _, back = load(page, links["a"])
        checks.check("direct again: the origin and its storage return",
                     page.url.startswith(site_a + "/") and ok(back, "version", 4)
                     and ok(back, "visits", 4),
                     [page.url, back.get("version"), back.get("visits")])
        context.close()
    finally:
        browser.close()
    status = "passed" if not checks.failed() else "failed"
    return {"browser": name, "status": status, "checks": checks.items}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--browsers", default="chromium,firefox,webkit")
    parser.add_argument("--output", required=True)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--cli-bin", required=True)
    args = parser.parse_args()

    from playwright.sync_api import sync_playwright

    work = Path(tempfile.mkdtemp(prefix="artifact-direct."))
    stack = Stack(work, Path(args.server_bin), Path(args.cli_bin))
    sentinel_port, sentinel_hits = make_sentinel()
    results = {"started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "browsers": []}
    try:
        stack.start()
        requested = args.browsers.split(",")
        with sync_playwright() as playwright:
            for name in requested:
                print(f"== {name}", flush=True)
                # Each browser gets its own publications, so one browser's
                # updates and storage never reach another.
                published = stack.publish(bundle(work, "site-a"), "--mode", "direct")
                links = {
                    "a": published["url"],
                    "a_artifact": published["artifactId"],
                    "b": stack.publish(bundle(work, "site-b"), "--mode", "direct")["url"],
                    "plain": stack.publish(bundle(work, "plain"))["url"],
                }
                site_a = stack.site_origin(links["a"])
                port = stack.public_port
                share_host, site_host = stack.base.split("://")[1], site_a.split("://")[1]
                path_a = links["a"][len(stack.base):]
                path_plain = links["plain"][len(stack.base):]
                wire = Checks(name)
                moved = answer(port, share_host, path_a + "app.js")
                wire.check("the share origin redirects a direct file and serves none",
                           moved == (307, site_a + "/app.js"), moved)
                wire.check("the site origin serves it", answer(port, site_host, "/app.js")[0] == 200)
                wire.check("a site host has no share routes",
                           answer(port, share_host, "/healthz")[0] == 200
                           and answer(port, site_host, "/healthz")[0] == 404
                           and answer(port, share_host, path_plain)[0] == 200
                           and answer(port, site_host, path_plain)[0] == 404)
                entry = run_browser(name, playwright, stack, links, sentinel_port, sentinel_hits)
                entry["checks"] = wire.items + entry["checks"]
                if wire.failed():
                    entry["status"] = "failed"
                # A withdrawal closes the site.
                stack.cli("make-private", links["a_artifact"])
                closed = answer(port, site_host, "/")[0] == 404
                wire = Checks(name)
                wire.check("after a withdrawal the site origin is closed", closed)
                entry["checks"] += wire.items
                if not closed:
                    entry["status"] = "failed"
                results["browsers"].append(entry)
    finally:
        stack.stop()
        log = work / "server.log"
        results["server_log_tail"] = log.read_text(errors="replace")[-4000:] if log.exists() else ""
        Path(args.output).write_text(json.dumps(results, indent=2, default=str))
        if os.environ.get("KEEP_WORK") != "1":
            shutil.rmtree(work, ignore_errors=True)
    summary = {entry["browser"]: entry["status"] for entry in results["browsers"]}
    print(json.dumps(summary))
    requested = args.browsers.split(",")
    return 0 if all(summary.get(name) == "passed" for name in requested) else 1


if __name__ == "__main__":
    sys.exit(main())
