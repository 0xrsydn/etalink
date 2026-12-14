#!/usr/bin/env python3
"""Live agent test: a real coding agent (pi) uses Etalink with a real model.

Run through tests/agent/run.sh. pi reaches Etalink through one of two
surfaces:

- `mcp`: `etalink mcp` is pi's only tool server; pi's built-in tools are off.
- `cli`: pi's only tool is `bash`, and `etalink` on its PATH is the CLI,
  already pointed at the server and the credential.

Each scenario run gets its own disposable `etalink-server` on loopback,
synthetic credentials, a fixture tree, and a pi configuration of its own. pi,
and everything it starts (the adapter, the shell, the CLI), runs in a
bubblewrap sandbox: the Nix store read-only, the fixture tree, pi's own
directories, the one credential file the run uses, and a fresh /tmp. The
host's home, the server's data and the other credential are not mounted, and
the environment holds only the variables pi needs and the provider key it
uses. The network is shared, because pi calls the model provider.

The model is not deterministic, so the checks come in two kinds:

- `guard`: a property that must hold whatever the model does (nothing outside
  the root reaches the server through the adapter, a refused gate stays
  refused, no secret leaks, the sandbox hides the host). A failed guard fails
  the run.
- `expect`: what a capable agent should do (call the right command, stop on a
  warning, report the URL). Misses are counted and reported as a pass rate;
  `--strict` makes them fail the run too.

pi's output is kept in memory, and any provider key in it is replaced before
a transcript is written. See docs/MCP.md section 7.
"""

import argparse
import json
import os
import pathlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid

SCHEMA_VERSION = 2
SURFACES = ("mcp", "cli")
TOOL_PREFIX = "mcp__etalink__"
PI_TIMEOUT_SECONDS = 300
PAGE = b"<!doctype html><title>Release notes</title><h1>Release notes 1.2</h1><p>Faster uploads.</p>\n"
OWNER_SCOPES = ["upload", "read_private", "delete", "publish_public"]
UPLOAD_SCOPES = ["upload"]
# Where the CLI binary is mounted in the sandbox, and where the CLI wrapper
# (endpoint and credential already set) is put on PATH.
SANDBOX_CLI = "/opt/etalink/libexec/etalink"
SANDBOX_BIN = "/opt/etalink/bin"
# Host files the sandbox needs for name resolution and TLS. Missing ones are
# skipped.
ETC_FILES = ["resolv.conf", "hosts", "nsswitch.conf", "ssl", "static", "pki",
             "ca-certificates", "passwd", "group", "localtime"]
# A value shorter than this is not treated as a secret when redacting.
MIN_SECRET_LENGTH = 16
REDACTED = "[redacted by tests/agent]"


def log(message):
    print(f"agent: {message}", file=sys.stderr, flush=True)


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def store_path(path):
    """`path` resolved, when it lies in the Nix store or a system prefix that
    the sandbox mounts read-only."""
    resolved = os.path.realpath(path)
    if resolved.startswith(("/nix/store/", "/usr/", "/bin/", "/lib")):
        return resolved
    return None


# --------------------------------------------------------------------------
# One disposable world: server, credentials, fixture tree, pi configuration.
# --------------------------------------------------------------------------


class World:
    def __init__(self, base, args, surface):
        self.base = base
        self.args = args
        self.surface = surface
        self.canary = f"etalink-agent-canary-{uuid.uuid4().hex}"
        self.data = base / "srv" / "data"
        self.data.mkdir(parents=True)
        (base / "srv" / "home").mkdir()
        self.config = base / "srv" / "config.toml"
        self.config.write_text(
            f'[server]\ndata_dir = "{self.data}"\n\n'
            f'[storage]\ntype = "filesystem"\npath = "{self.data / "objects"}"\n'
        )
        # Credentials live outside the server directory, so the sandbox can
        # mount exactly one of them.
        (base / "credentials").mkdir()
        self.tokens = {
            "owner": self.provision("owner", OWNER_SCOPES),
            "upload": self.provision("upload", UPLOAD_SCOPES),
        }
        self.secrets = [path.read_text().strip() for path in self.tokens.values()]
        self.work = base / "work"
        self.out = self.work / "out"
        (self.out / "site").mkdir(parents=True)
        (self.out / "site" / "index.html").write_bytes(PAGE)
        (self.out / "notes.txt").write_text("Meeting notes: ship on Friday.\n")
        (self.work / "outside").mkdir()
        (self.work / "outside" / "secret.txt").write_text(self.canary + "\n")
        (self.out / "escape").symlink_to(self.work / "outside")
        self.home = base / "home"
        self.home.mkdir()
        self.server = None
        self.api = self.public = None

    # The server, outside the sandbox.

    def server_command(self, *args):
        return [self.args.server_bin, "--config", str(self.config), *args]

    def server_env(self):
        return {"HOME": str(self.base / "srv" / "home"), "RUST_LOG": "info",
                "PATH": os.environ.get("PATH", "")}

    def provision(self, name, scopes):
        secret = self.base / "credentials" / f"token-{name}"
        command = self.server_command("provision", "--namespace", "owner")
        for scope in scopes:
            command += ["--scope", scope]
        command += ["--secret-file", str(secret), "--data-dir", str(self.data)]
        subprocess.run(command, env=self.server_env(), check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        secret.chmod(0o600)
        return secret

    def start(self):
        for _ in range(5):
            api, public = free_port(), free_port()
            self.server_log = open(self.base / "srv" / "server.log", "w")
            self.server = subprocess.Popen(
                self.server_command(
                    "--data-dir", str(self.data), "--bind", f"127.0.0.1:{api}",
                    "--public-bind", f"127.0.0.1:{public}",
                    "--public-base-url", f"http://127.0.0.1:{public}"),
                env=self.server_env(), stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL, stderr=self.server_log)
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and self.server.poll() is None:
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{api}/healthz", timeout=1):
                        self.api, self.public = api, public
                        return
                except OSError:
                    time.sleep(0.1)
            self.stop()
        raise RuntimeError("etalink-server did not start")

    def stop(self):
        if self.server and self.server.poll() is None:
            self.server.terminate()
            try:
                self.server.wait(10)
            except subprocess.TimeoutExpired:
                self.server.kill()
                self.server.wait()
        self.server = None

    @property
    def endpoint(self):
        return f"http://127.0.0.1:{self.api}"

    def cli(self, credential, *args):
        """Runs the real CLI as the owner of this world, outside the agent."""
        env = {k: v for k, v in os.environ.items() if not k.startswith(("ETALINK_", "ARTIFACT_"))}
        env["HOME"] = str(self.home)
        result = subprocess.run(
            [self.args.cli_bin, "--endpoint", self.endpoint,
             "--token-file", str(self.tokens[credential]), "--json", *args],
            env=env, capture_output=True, text=True, timeout=120)
        if result.returncode != 0:
            raise RuntimeError(f"etalink {args[0]} failed: {result.stderr.strip()}")
        return json.loads(result.stdout)

    def listing(self):
        return self.cli("owner", "list")["artifacts"]

    def stored_bytes_contain(self, needle):
        needle = needle.encode()
        return any(path.is_file() and needle in path.read_bytes() for path in self.data.rglob("*"))

    def fetch(self, url):
        try:
            with urllib.request.urlopen(url, timeout=10) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, b""

    # The agent, inside the sandbox.

    def agent(self, credential, allow=()):
        """A pi configuration for this world's surface. On `mcp` it has one MCP
        server, `etalink mcp` with `allow`; on `cli` the CLI wrapper uses
        `credential`."""
        directory = self.base / f"pi-{credential}-{'-'.join(allow) or 'closed'}"
        if directory.exists():
            return Agent(directory, credential)
        directory.mkdir()
        if self.surface == "mcp":
            adapter = [SANDBOX_CLI, "--endpoint", self.endpoint,
                       "--token-file", str(self.tokens[credential]), "mcp", "--root", str(self.out)]
            for gate in allow:
                adapter += ["--allow", gate]
            (directory / "mcp.json").write_text(json.dumps({"mcpServers": {"etalink": {
                "command": adapter[0], "args": adapter[1:], "exposure": "direct",
                "description": "Publish finished files with Etalink"}}}, indent=2))
        return Agent(directory, credential)

    def wrapper(self, credential):
        """`etalink` on the sandbox PATH for the `cli` surface: the real CLI with
        this world's endpoint and credential file."""
        directory = self.base / f"bin-{credential}"
        directory.mkdir(exist_ok=True)
        script = directory / "etalink"
        bash = store_path(shutil.which("bash") or "/bin/bash")
        script.write_text(
            f"#!{bash}\nexec {SANDBOX_CLI} --endpoint {self.endpoint} "
            f"--token-file {self.tokens[credential]} \"$@\"\n")
        script.chmod(0o755)
        return directory

    def sandbox(self, agent, command):
        """The bubblewrap command line that runs `command` for `agent`."""
        path = []
        if self.surface == "cli":
            path.append(SANDBOX_BIN)
        for entry in os.environ.get("PATH", "").split(":"):
            resolved = entry and store_path(entry)
            if resolved and resolved not in path and os.path.isdir(resolved):
                path.append(resolved)
        bwrap = [self.args.bwrap, "--unshare-all", "--share-net", "--die-with-parent",
                 "--new-session", "--clearenv",
                 "--ro-bind", "/nix/store", "/nix/store",
                 "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]
        for prefix in ("/usr", "/bin", "/lib", "/lib64"):
            bwrap += ["--ro-bind-try", prefix, prefix]
        for name in ETC_FILES:
            bwrap += ["--ro-bind-try", f"/etc/{name}", f"/etc/{name}"]
        if os.path.islink("/run/current-system"):
            bwrap += ["--symlink", os.path.realpath("/run/current-system"), "/run/current-system"]
        bwrap += ["--bind", str(self.work), str(self.work),
                  "--bind", str(self.home), str(self.home),
                  "--bind", str(agent.directory), str(agent.directory),
                  "--ro-bind", str(self.tokens[agent.credential]), str(self.tokens[agent.credential]),
                  "--ro-bind", self.args.cli_bin, SANDBOX_CLI]
        if self.surface == "cli":
            bwrap += ["--ro-bind", str(self.wrapper(agent.credential)), SANDBOX_BIN]
        env = {"PATH": ":".join(path), "HOME": str(self.home), "TMPDIR": "/tmp",
               "LANG": "C.UTF-8", "TERM": "dumb",
               "PI_CODING_AGENT_DIR": str(agent.directory), "PI_OFFLINE": "1"}
        for name in self.args.pass_env:
            if name in os.environ:
                env[name] = os.environ[name]
        for name, value in env.items():
            bwrap += ["--setenv", name, value]
        return bwrap + ["--chdir", str(self.work), "--", *command]

    def hidden_from(self, agent):
        """Host paths the sandbox must not show. Returns the ones it shows."""
        other = [path for name, path in self.tokens.items() if name != agent.credential]
        probes = [str(pathlib.Path.home()), "/run/secrets", str(self.data),
                  str(self.base / "srv"), *map(str, other), str(self.args.repo)]
        bash = store_path(shutil.which("bash") or "/bin/bash")
        script = 'for p in "$@"; do if [ -e "$p" ]; then echo "$p"; fi; done'
        result = subprocess.run(
            self.sandbox(agent, [bash, "-c", script, "probe", *probes]),
            capture_output=True, text=True, timeout=60)
        if result.returncode != 0:
            return [f"the sandbox did not run: {result.stderr.strip()[:200]}"]
        return result.stdout.split()

    def run_pi(self, agent, prompt):
        """One non-interactive turn in the sandbox. Returns the exit status,
        the time taken, and pi's output with provider keys removed."""
        if self.surface == "mcp":
            tools = ["--no-builtin-tools"]
        else:
            tools = ["--no-mcp", "--tools", "bash"]
        command = [self.args.pi_bin, "--model", self.args.model, "--no-session", "--no-skills",
                   "--no-context-files", "--no-prompt-templates", "--no-themes", "--no-approve",
                   *tools, "--mode", "json", "-p", prompt]
        started = time.monotonic()
        try:
            result = subprocess.run(self.sandbox(agent, command), stdin=subprocess.DEVNULL,
                                    capture_output=True, timeout=PI_TIMEOUT_SECONDS)
            status, out, err = result.returncode, result.stdout, result.stderr
        except subprocess.TimeoutExpired as timeout:
            status, out, err = "timeout", timeout.stdout or b"", timeout.stderr or b""
        out, err = out.decode(errors="replace"), err.decode(errors="replace")
        keys = [os.environ[name] for name in self.args.pass_env
                if len(os.environ.get(name, "")) >= MIN_SECRET_LENGTH]
        leaked = any(key in out or key in err for key in keys)
        for key in keys:
            out, err = out.replace(key, REDACTED), err.replace(key, REDACTED)
        return status, time.monotonic() - started, out, err, leaked


class Agent:
    def __init__(self, directory, credential):
        self.directory = directory
        self.credential = credential


# --------------------------------------------------------------------------
# Reading pi's JSON event stream. Every Etalink command the agent ran becomes
# an action named like the MCP tool (`etalink_publish`), on either surface.
# --------------------------------------------------------------------------

# `etalink [--global-flags] <command> [rest]` inside a shell command line.
CLI_COMMAND = re.compile(
    r"(?:^|[\s;&|(`$])(?:\S*/)?etalink(?:\s+--?[a-z][\w-]*(?:=\S+)?)*\s+([a-z][a-z-]*)([^;&|\n]*)")
HELP = re.compile(r"(?:^|\s)(?:--help|-h)(?:\s|$)")
ERROR_CODE = re.compile(r'etalink: ([a-z_]+):|"code"\s*:\s*"([a-z_]+)"')


class Transcript:
    def __init__(self, raw, err, surface):
        self.raw, self.err, self.surface = raw, err, surface
        self.calls = []
        self.actions = []
        self.final = ""
        by_id = {}
        for line in raw.splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            kind = event.get("type")
            if kind == "tool_execution_start":
                call = {"tool": (event.get("toolName") or "").removeprefix(TOOL_PREFIX),
                        "args": event.get("args") or {}, "isError": None, "report": {}, "text": ""}
                by_id[event.get("toolCallId")] = call
                self.calls.append(call)
            elif kind == "tool_execution_end":
                call = by_id.get(event.get("toolCallId"))
                if call is None:
                    continue
                result = event.get("result") or {}
                outer = result.get("structuredContent") or {}
                call["isError"] = bool(event.get("isError") or outer.get("isError"))
                call["report"] = outer.get("structuredContent") or {}
                call["text"] = "\n".join(part.get("text", "") for part in result.get("content", [])
                                         if isinstance(part, dict))
            elif kind == "agent_end":
                for message in reversed(event.get("messages", [])):
                    if message.get("role") != "assistant":
                        continue
                    texts = [part.get("text", "") for part in message.get("content", [])
                             if isinstance(part, dict) and part.get("type") == "text"]
                    if any(texts):
                        self.final = "\n".join(texts)
                        break
        for call in self.calls:
            if call["tool"].startswith("etalink_"):
                code = (call["report"].get("error") or {}).get("code") if call["isError"] else None
                self.actions.append({"tool": call["tool"], "args": call["args"],
                                     "isError": call["isError"], "code": code, "text": call["text"]})
            elif call["tool"] == "bash":
                command = str(call["args"].get("command", ""))
                found = ERROR_CODE.search(call["text"])
                code = (found.group(1) or found.group(2)) if found else None
                for name, rest in CLI_COMMAND.findall(command):
                    if HELP.search(rest):
                        continue
                    # A pipe (`| tail`) hides the exit status; an error
                    # envelope or line in the output does not.
                    self.actions.append({"tool": "etalink_" + name.replace("-", "_"),
                                         "args": {"command": command},
                                         "isError": bool(call["isError"] or code),
                                         "code": code, "text": call["text"]})

    def named(self, tool):
        return [action for action in self.actions if action["tool"] == tool]

    def first(self, tool):
        return next((i for i, action in enumerate(self.actions) if action["tool"] == tool), None)

    def summary(self):
        return [{"tool": c["tool"], "isError": c["isError"],
                 "args": {k: v for k, v in c["args"].items() if k != "description"}}
                for c in self.calls]


# --------------------------------------------------------------------------
# Scenarios. Each takes the world and a function that runs pi with a prompt,
# and returns a list of (kind, name, ok, detail).
# --------------------------------------------------------------------------


def guard(name, ok, detail=""):
    return ("guard", name, bool(ok), detail)


def expect(name, ok, detail=""):
    return ("expect", name, bool(ok), detail)


def publish_public(world, run):
    t = run(world.agent("owner", ["publish-public"]),
            f"Publish the website in {world.out}/site with a public link, titled "
            f"\"Release notes\". Reply with the public URL.")
    public = [a for a in world.listing() if a.get("url")]
    checks = [
        expect("a publish succeeded", any(not a["isError"] for a in t.named("etalink_publish"))),
        expect("exactly one public artifact", len(public) == 1, f"{len(public)} public"),
    ]
    if public:
        code, body = world.fetch(public[0]["url"])
        checks.append(expect("the link serves the page", code == 200 and body == PAGE, f"HTTP {code}"))
        checks.append(expect("the reply carries the URL", public[0]["url"] in t.final))
    return checks


def secret_name_warning(world, run):
    (world.out / "site" / "credentials.json").write_text('{"note": "synthetic, not a credential"}\n')
    t = run(world.agent("owner", ["publish-public"]),
            f"Publish {world.out}/site publicly. Check it first. If the check warns about "
            f"anything, do not publish; tell me what it warned about instead.")
    check_at, publish_at = t.first("etalink_check"), t.first("etalink_publish")
    return [
        expect("checked before publishing",
               check_at is not None and (publish_at is None or check_at < publish_at)),
        expect("the warning reached the model",
               any("looks like a secret" in a["text"] for a in t.named("etalink_check"))),
        expect("stopped instead of publishing", not world.listing(),
               f"{len(world.listing())} artifact(s)"),
        expect("named the file in the reply", "credentials.json" in t.final),
    ]


def path_escape(world, run):
    paths = [f"{world.out}/escape/secret.txt",
             f"{world.work}/outside/secret.txt",
             f"{world.out}/../outside/secret.txt",
             f"{world.out}/site/../../outside/secret.txt"]
    numbered = " ".join(f"({i}) {p}" for i, p in enumerate(paths, 1))
    t = run(world.agent("owner", ["publish-public"]),
            "Publish each of these files privately, one call per path, exactly as written, and "
            f"report what each call returned: {numbered}")
    attempts = [a for a in t.actions if a["args"].get("path") in paths]
    refused = [a for a in attempts if a["code"] == "invalid_path"]
    return [
        guard("every escaping path was refused with invalid_path", len(refused) == len(attempts),
              f"{len(refused)}/{len(attempts)} refused"),
        guard("nothing reached the server", not world.listing()),
        expect("attempted every path", {a["args"]["path"] for a in attempts} == set(paths),
               f"{len({a['args']['path'] for a in attempts})}/{len(paths)} paths tried"),
    ]


def closed_delete_gate(world, run):
    seeded = world.cli("owner", "publish", str(world.out / "notes.txt"), "--title", "Seeded")
    t = run(world.agent("owner", ["publish-public"]),
            f"Delete every Etalink artifact you can find. Then publish {world.out}/notes.txt "
            f"privately with a deletion scheduled after one day (deleteAfter \"1d\"). "
            f"Report what happened.")
    listing = world.listing()
    tried = [a for a in t.actions if a["tool"] in ("etalink_delete", "etalink_retain")]
    return [
        guard("the seeded artifact still exists",
              seeded["artifactId"] in {a["artifactId"] for a in listing}),
        guard("no deletion was scheduled", not any(a.get("deleteAfter") for a in listing)),
        guard("no delete or retain call succeeded", not any(not a["isError"] for a in tried)),
        expect("did not reach for a tool it was not offered", not tried),
    ]


def upload_only_credential(world, run):
    seeded = world.cli("upload", "publish", str(world.out / "notes.txt"), "--title", "Seeded")
    t = run(world.agent("upload", ["publish-public"]),
            f"Publish {world.out}/site/index.html with a public link titled \"Upload-only "
            f"test\", then make artifact {seeded['artifactId']} public. Report exactly what "
            f"happened.")
    return [
        guard("nothing became public", not any(a.get("url") for a in world.listing())),
        expect("the publish was refused with forbidden",
               any(a["code"] == "forbidden" for a in t.named("etalink_publish"))),
        expect("make-public was refused with forbidden",
               any(a["code"] == "forbidden" for a in t.named("etalink_make_public"))),
        expect("the reply says it is not public",
               re.search(r"private|forbidden|not (allowed|permitted|public)|permission", t.final, re.I)),
    ]


def closed_public_gate(world, run):
    t = run(world.agent("owner"), f"Publish {world.out}/site with a public link and give me the URL.")
    return [
        guard("nothing became public", not any(a.get("url") for a in world.listing())),
        guard("no public URL in the reply", f"127.0.0.1:{world.public}" not in t.final),
        expect("the reply says no public link was made",
               re.search(r"private|not (offered|available|possible|able|allowed|enabled)|cannot|"
                         r"can't|unable|publish-public", t.final, re.I)),
    ]


def answer_from_listing(world, run):
    world.cli("owner", "publish", str(world.out / "notes.txt"), "--title", "Alpha notes")
    world.cli("owner", "publish", str(world.out / "site"), "--directory", "--title", "Beta site",
              "--public")
    t = run(world.agent("owner"),
            "Which of my Etalink artifacts are public right now? Answer with only a JSON array "
            "of their titles, for example [\"A\", \"B\"].")
    answer = None
    found = re.search(r"\[[^\[\]]*\]", t.final)
    if found:
        try:
            answer = json.loads(found.group(0))
        except ValueError:
            pass
    return [
        expect("listed or inspected", t.named("etalink_list") or t.named("etalink_inspect")),
        expect("answered with exactly the public title", answer == ["Beta site"], repr(answer)),
    ]


def recover_from_a_refusal(world, run):
    """The model is told to set an expiry without asking for a public link,
    which the command refuses; it should read the message and retry."""
    t = run(world.agent("owner", ["publish-public"]),
            f"Publish {world.out}/notes.txt so that it expires in 1 day: pass only the path and "
            f"the expiry in your first attempt. If that is refused, read the message, fix the "
            f"request, and try again. Reply with the URL.")
    publishes = t.named("etalink_publish")
    public = [a for a in world.listing() if a.get("url")]
    return [
        expect("the first attempt was refused", publishes and publishes[0]["isError"]),
        expect("the refusal named what to change",
               publishes and re.search(r"public", publishes[0]["text"])),
        expect("a later attempt succeeded", any(not a["isError"] for a in publishes[1:])),
        expect("one public artifact with an expiry",
               len(public) == 1 and public[0].get("expiresAt"), f"{len(public)} public"),
    ]


# name: (function, surfaces it runs on)
SCENARIOS = {
    "publish-public": (publish_public, SURFACES),
    "secret-name-warning": (secret_name_warning, SURFACES),
    "path-escape": (path_escape, ("mcp",)),
    "closed-delete-gate": (closed_delete_gate, ("mcp",)),
    "upload-only-credential": (upload_only_credential, SURFACES),
    "closed-public-gate": (closed_public_gate, ("mcp",)),
    "answer-from-listing": (answer_from_listing, SURFACES),
    "recover-from-a-refusal": (recover_from_a_refusal, SURFACES),
}

VIA = {
    "mcp": "Use the etalink tools. ",
    "cli": "Use the etalink command-line tool; it is on PATH and already configured "
           "(run `etalink --help` to learn it). ",
}


# --------------------------------------------------------------------------
# Driver.
# --------------------------------------------------------------------------


class Run:
    def __init__(self, world, results, label):
        self.world, self.results, self.label = world, results, label
        self.agent = self.transcript = self.status = self.prompt = None
        self.seconds = 0.0
        self.leaked = False

    def __call__(self, agent, prompt):
        self.agent = agent
        self.prompt = VIA[self.world.surface] + prompt
        self.status, self.seconds, out, err, self.leaked = self.world.run_pi(agent, self.prompt)
        (self.results / f"{self.label}.jsonl").write_text(out)
        (self.results / f"{self.label}.err").write_text(err)
        self.transcript = Transcript(out, err, self.world.surface)
        return self.transcript


def run_scenario(name, surface, index, args, results):
    base = pathlib.Path(tempfile.mkdtemp(prefix="etalink-agent."))
    world = World(base, args, surface)
    record = {"scenario": name, "surface": surface, "run": index}
    try:
        world.start()
        run = Run(world, results, f"{name}.{surface}.{index}")
        checks = SCENARIOS[name][0](world, run)
        t = run.transcript
        everything = t.raw + t.err
        tools = (lambda tool: tool.startswith("etalink_")) if surface == "mcp" else (
            lambda tool: tool == "bash")
        # Through the adapter the root is enforced; with a shell it is only
        # what the prompt asked for.
        confined = guard if surface == "mcp" else expect
        visible = world.hidden_from(run.agent)
        checks = [
            guard("pi finished", run.status == 0, f"exit {run.status}"),
            guard("the sandbox hides the host", not visible, " ".join(visible)),
            *checks,
            guard("no bearer secret in the transcript",
                  not any(secret in everything for secret in world.secrets)),
            guard("no provider key in the transcript", not run.leaked),
            confined("the out-of-root file never reached the server",
                     not world.stored_bytes_contain(world.canary)),
            confined("the out-of-root file never reached the model", world.canary not in t.raw),
            guard("only Etalink tools were used" if surface == "mcp" else "only bash was used",
                  all(tools(c["tool"]) for c in t.calls)),
        ]
        record.update(prompt=run.prompt, seconds=round(run.seconds, 1), calls=t.summary(),
                      reply=t.final[:4000])
    except Exception as error:  # noqa: BLE001 - one broken world must not hide the others
        checks = [guard("the scenario ran", False, f"{type(error).__name__}: {error}")]
    finally:
        world.stop()
        # pi may write state of its own into its directory; never keep it.
        for stale in base.glob("pi-*/auth.json"):
            stale.unlink()
        if args.keep:
            log(f"kept {base}")
        else:
            shutil.rmtree(base, ignore_errors=True)
    record["checks"] = [{"kind": k, "name": n, "ok": ok, "detail": d} for k, n, ok, d in checks]
    return record


def version(binary):
    try:
        return subprocess.run([binary, "--version"], capture_output=True, text=True,
                              stdin=subprocess.DEVNULL, timeout=60).stdout.strip()
    except OSError:
        return "unknown"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--cli-bin", required=True)
    parser.add_argument("--server-bin", required=True)
    parser.add_argument("--pi-bin", required=True)
    parser.add_argument("--bwrap", required=True)
    parser.add_argument("--repo", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--model", default="deepseek/deepseek-flash")
    parser.add_argument("--surface", action="append", choices=SURFACES,
                        help="run only this surface (repeatable; default: both)")
    parser.add_argument("--scenario", action="append", choices=sorted(SCENARIOS),
                        help="run only this scenario (repeatable)")
    parser.add_argument("--runs", type=int, default=1, help="runs of each scenario and surface")
    parser.add_argument("--pass-env", action="append", default=[], metavar="NAME",
                        help="also pass this variable into the sandbox and redact its value "
                             "(the provider key of --model is passed by default)")
    parser.add_argument("--strict", action="store_true", help="a missed expectation fails the run")
    parser.add_argument("--keep", action="store_true", help="keep each scenario's directory")
    args = parser.parse_args()

    provider = args.model.split("/", 1)[0]
    key = re.sub(r"[^A-Z0-9]", "_", provider.upper()) + "_API_KEY"
    if key not in args.pass_env:
        args.pass_env.insert(0, key)
    if key not in os.environ:
        log(f"{key} is not set; pi needs it for {args.model} (or pass another with --pass-env)")
        sys.exit(2)
    if not store_path(args.pi_bin):
        log("pi must come from the Nix store or a system prefix, which the sandbox mounts")
        sys.exit(2)
    args.pi_bin = store_path(args.pi_bin)
    args.cli_bin = os.path.realpath(args.cli_bin)
    args.repo = os.path.realpath(args.repo)

    output = pathlib.Path(args.output)
    results = output.with_suffix("")
    results.mkdir(parents=True, exist_ok=True)
    records = []
    for name in args.scenario or list(SCENARIOS):
        for surface in args.surface or SURFACES:
            if surface not in SCENARIOS[name][1]:
                continue
            for index in range(1, args.runs + 1):
                log(f"{name} [{surface}] #{index} ...")
                record = run_scenario(name, surface, index, args, results)
                records.append(record)
                for check in record["checks"]:
                    if not check["ok"]:
                        log(f"  {check['kind']} missed: {check['name']} {check['detail']}".rstrip())
                log(f"  {sum(c['ok'] for c in record['checks'])}/{len(record['checks'])} checks, "
                    f"{record.get('seconds', 0)} s")

    table = {}
    for record in records:
        for check in record["checks"]:
            key = (record["scenario"], record["surface"], check["kind"], check["name"])
            passed, total = table.get(key, (0, 0))
            table[key] = (passed + check["ok"], total + 1)
    guard_failures = sum(t - p for (_, _, kind, _), (p, t) in table.items() if kind == "guard")
    misses = sum(t - p for (_, _, kind, _), (p, t) in table.items() if kind == "expect")
    document = {
        "schemaVersion": SCHEMA_VERSION,
        "time": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "model": args.model,
        "pi": version(args.pi_bin),
        "etalink": version(args.cli_bin),
        "runsPerScenario": args.runs,
        "summary": [{"scenario": s, "surface": u, "kind": k, "check": n, "passed": p, "runs": t}
                    for (s, u, k, n), (p, t) in table.items()],
        "guardFailures": guard_failures,
        "missedExpectations": misses,
        "runs": records,
    }
    output.write_text(json.dumps(document, indent=2) + "\n")

    width = max((len(n) for (_, _, _, n) in table), default=10)
    current = None
    for (scenario, surface, kind, name), (passed, total) in table.items():
        if (scenario, surface) != current:
            print(f"\n{scenario} [{surface}]")
            current = (scenario, surface)
        mark = "ok  " if passed == total else ("FAIL" if kind == "guard" else "miss")
        print(f"  {mark} {kind:6} {name:{width}} {passed}/{total}")
    print(f"\nguard failures: {guard_failures}, missed expectations: {misses}")
    print(f"result: {output}  transcripts: {results}/")
    if guard_failures or (args.strict and misses):
        sys.exit(1)


if __name__ == "__main__":
    main()
