#!/usr/bin/env python3
"""Load test of the Factory service; by default with simulated agents, no models, no tokens.

Starts an isolated factoryd, plays one runner over HTTP and drives intents
through orchestrator, implementer and reviewer. The Factory reviews one intent
at a time per project, so the simulated reviewer passes only --complete intents
and then stalls: the rest queue up in the Validation column. After every stage
the script measures response times, payload sizes and resource use while idle.

  python3 scripts/perf-load.py                               # 100 intents, 3 parallel
  python3 scripts/perf-load.py --stages 3:20,5:20,10:20,16:40
  python3 scripts/perf-load.py --budget scripts/fixtures/perf-budget.json

The simulated implementer answers after --agent-seconds, orchestrator and
reviewer at once. The numbers therefore describe the Factory service and its
database, not OpenCode or a model.

With --projects every project gets a runner of its own and all run a stage at
once. Their Reviewer streams are paused as soon as they exist, so --complete
does not apply: per project and runner only a first review may pass.

Every run downloads OpenCode and RTK into its fresh data directory, which is
part of first_start_seconds. FACTORY_OPENCODE_BIN and FACTORY_RTK_BIN name
installed ones instead.

With --runner real the factory-runner of this build and its OpenCode do the work.
--claude-model uses the Claude Code login that already exists on this machine and
consumes its limit; the script never signs in and stores no token. Without
--claude-model every agent fails at its first model call, which is a dry run of
everything before it. Intents stay in Validation because the script pauses the
Reviewer stream once --complete intents have passed it.

  python3 scripts/perf-load.py --runner real --claude-model haiku --stages 3:5 --data .factory-data/perf-pilot
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import contextlib
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid

from cargo_paths import profile_dir

ROOT = Path(__file__).resolve().parents[1]
# Looked up by name in the sources, so a version bump needs no change here.
RUNNER_CAPABILITIES = [
    "SESSION_LIFECYCLE_CAPABILITY", "CHECKPOINT_CAPABILITY", "REVIEW_CAPABILITY",
    "TARGET_GIT_CAPABILITY", "PROJECT_SETUP_CAPABILITY", "TASK_IMAGES_CAPABILITY",
    "TASK_FILES_CAPABILITY", "CONTEXT_PLANNING_CAPABILITY", "INTENT_RECOVERY_CAPABILITY",
    "REVIEWED_PUBLICATION_CAPABILITY",
]
OPENCODE = {"status": "ready", "version": "simulated"}
SAMPLES = 15
PROMPT = "Create the file notes/{0}.txt containing the number {0}."
SETTLE = 30  # seconds without a state change and without a working agent or stream that end a stage with real agents


def rid():
    return str(uuid.uuid4())


def protocol_constants():
    found = {}
    protocol = ROOT / "crates/factory-protocol/src"
    sources = [*(ROOT / "crates/factory-core/src").glob("*.rs"), protocol / "lib.rs", protocol / "models.rs"]
    for source in sources:
        found.update(re.findall(r'pub const (\w+): &str = "([^"]+)";', source.read_text()))
    return found


def intent_states():
    """Overview column per intent state, and the states in which an agent or the Factory is working."""
    lines = (ROOT / "shared/intent-states.tsv").read_text().splitlines()
    rows = [line.split("\t") for line in lines if line and not line.startswith("#")]
    working = next(line for line in lines if line.startswith("# pill_working=")).split("=")[1].split(",")
    return {row[0]: row[3] for row in rows}, {row[0] for row in rows if row[1] in working}


def process_tree(pid, *others):
    """Resident MiB of the process, of it and the others with their descendants, and their CPU seconds."""
    rows = [line.split() for line in subprocess.check_output(
        ["ps", "-axo", "pid=,ppid=,rss=,time="], text=True).splitlines()]
    family, grew = {str(pid), *map(str, others)}, True
    while grew:
        children = {child for child, parent, *_ in rows if parent in family}
        grew = not children <= family
        family |= children
    def seconds(text):
        days, _, clock = text.rpartition("-")
        total = sum(float(part) * 60 ** index for index, part in enumerate(reversed(clock.split(":"))))
        return total + 86400 * int(days or 0)
    members = [(int(rss) / 1024, seconds(cpu)) for member, _, rss, cpu in rows if member in family]
    own = next(int(rss) / 1024 for member, _, rss, _ in rows if member == str(pid))
    return own, sum(rss for rss, _ in members), sum(cpu for _, cpu in members)


def end(process, name):
    """Stops a process, by force after a minute: its data directory is deleted next."""
    if not process or process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=60)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
        raise RuntimeError(f"{name} did not stop within a minute and was killed; processes it started may still run") from None


class ModelStub(http.server.BaseHTTPRequestHandler):
    """Answers the Ollama model discovery, so the Factory accepts a model access."""

    def reply(self):
        self.rfile.read(int(self.headers.get("Content-Length", 0)))
        body = json.dumps({"models": [{"name": "simulated:latest"}], "capabilities": ["completion", "tools"]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_POST = reply

    def log_message(self, *_):
        pass


class Factory:
    def __init__(self, binary, directory, arguments=()):
        self.binary, self.directory, self.arguments = binary, directory, arguments
        self.token = secrets.token_hex(32)
        self.log = directory / "factoryd.log"
        self.address = "127.0.0.1:0"
        self.process = None
        self.write_ms = []  # duration of every request that is not a GET

    def start(self):
        """Returns the seconds until the service answers."""
        env = {**os.environ, "FACTORY_TOKEN": self.token}
        env.pop("FACTORY_TOKEN_FILE", None)
        offset = self.log.stat().st_size if self.log.exists() else 0
        started = time.monotonic()
        self.process = subprocess.Popen(
            [str(self.binary), "--listen", self.address, "--database", str(self.directory / "db"), *self.arguments],
            env=env, stdout=self.log.open("ab"), stderr=subprocess.STDOUT)
        while time.monotonic() - started < 300:
            match = re.search(r"listening on (\S+)", self.log.read_text(errors="replace")[offset:])
            if match:
                self.address = match[1]
                self.get("/v1/health")
                return time.monotonic() - started
            if self.process.poll() is not None:
                break
            time.sleep(0.05)
        raise RuntimeError("factoryd did not start:\n" + self.log.read_text(errors="replace")[-2000:])

    def stop(self):
        end(self.process, "factoryd")

    def call(self, method, path, body=None, registration=None):
        headers = {"Authorization": "Bearer " + self.token, "x-factory-protocol": "1", "Content-Type": "application/json"}
        if registration:
            headers["x-factory-runner-registration"] = registration
        request = urllib.request.Request(
            f"http://{self.address}{path}", method=method, headers=headers,
            data=None if body is None else json.dumps(body).encode())
        started = time.perf_counter()
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return response.read()
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"{method} {path}: {error.code} {error.read().decode(errors='replace')[:500]}") from None
        finally:
            if method != "GET":
                self.write_ms.append((time.perf_counter() - started) * 1000)

    def get(self, path, registration=None):
        return json.loads(self.call("GET", path, registration=registration))

    def post(self, path, body, registration=None, method="POST"):
        return json.loads(self.call(method, path, body, registration) or b"null")

    def resources(self):
        """Resident memory of factoryd; CPU seconds of it, its OpenCode and its PostgreSQL.

        A lower bound: processes that ended in between, such as autovacuum workers, are not in it.
        """
        # pg_ctl exits once PostgreSQL runs, so the postmaster is no descendant of factoryd.
        pidfile = self.directory / "db.postgres" / "data" / "postmaster.pid"
        postmaster = pidfile.read_text().split()[:1] if pidfile.exists() else []
        rss, _, cpu = process_tree(self.process.pid, *postmaster)
        return {"rss_mib": rss, "cpu_seconds": cpu}

    def database_bytes(self):
        data = self.directory / "db.postgres" / "data" / "base"
        return sum(file.stat().st_size for file in data.rglob("*") if file.is_file())


class Runner:
    """A runner that acknowledges every command and answers agents after a delay."""

    def __init__(self, factory, constants, agent_seconds):
        self.factory, self.constants, self.agent_seconds = factory, constants, agent_seconds
        self.id = rid()
        self.seen, self.due, self.pickup_ms = set(), [], []
        self.reviews, self.held = 0, None
        self.max_running = self.running = 0
        self.last_heartbeat = self.last_activity = 0.0
        self.poll_bytes = 0
        self.registration = None

    def register(self, capabilities):
        self.registration = self.factory.post("/v1/runners/register", {
            "id": self.id, "instance_id": rid(), "name": "Simulated", "location": "local",
            "version": "simulated", "capabilities": capabilities, "opencode": OPENCODE})["registration_id"]

    def result(self, command, result):
        self.factory.post(f"/v1/runners/{self.id}/commands/{command['id']}/result", {
            "request_id": rid(), "ownership_epoch": command["ownership_epoch"], "result": result}, self.registration)

    def answer(self, command):
        spec = command.get("agent_spec") or {}
        role = spec.get("role")
        if command["kind"] == "prepare_workspace":
            return 0, {"workspace": {"path": "/simulated/" + command["stream_id"],
                                     "branch": command["workspace_spec"]["branch"], "base_commit": "a" * 40}}
        if command["kind"] != "run_agent" or role not in (None, "orchestrator", "reviewer"):
            raise RuntimeError(f"The simulated runner does not know this command: {json.dumps(command)[:600]}")
        if role == "reviewer" and not self.reviews:
            self.held = command  # Left unanswered: this and all later intents stay in Validation.
            return None, None
        self.reviews -= role == "reviewer"
        text = {
            "orchestrator": '{"intent_title":"Simulated intent"}',
            "reviewer": '{"action":"approve","no_change_reason":"Simulated load test intent; no repository change is expected."}',
            None: f"{self.constants['PUBLICATION_PREPARED_PREFIX']}\n{self.constants['NO_GIT_CHANGES_MARKER']}\n\nAgentenergebnis:\nDone.",
        }[role]
        name = command["id"].replace("-", "")
        return self.agent_seconds if role is None else 0, {"agent": {
            "session_id": "ses_factory_" + name, "message_id": "msg_factory_" + name,
            "phase": "succeeded", "summary": text}}

    def step(self):
        now = time.monotonic()
        if now - self.last_heartbeat > 3:
            self.factory.post(f"/v1/runners/{self.id}/heartbeat",
                              {"registration_id": self.registration, "opencode": OPENCODE}, self.registration)
            self.last_heartbeat = now
        raw = self.factory.call("GET", f"/v1/runners/{self.id}/commands", registration=self.registration)
        self.poll_bytes = len(raw)
        held, self.held = self.held, None
        for command in [*([held] if held else []), *json.loads(raw)]:
            if command["id"] in self.seen and command is not held:
                continue
            if command is not held:
                self.pickup_ms.append(time.time() * 1000 - command["created_unix_ms"])
            self.seen.add(command["id"])
            delay, result = self.answer(command)
            if result is None:
                continue
            self.last_activity = now
            self.factory.post(f"/v1/runners/{self.id}/commands/{command['id']}/ack", {
                "request_id": rid(), "ownership_epoch": command["ownership_epoch"]}, self.registration)
            agent = command["kind"] == "run_agent"
            self.due.append((now + delay, command, result, agent and delay > 0))
            self.running += agent and delay > 0
            self.max_running = max(self.max_running, self.running)
        for entry in [entry for entry in self.due if entry[0] <= now]:
            self.due.remove(entry)
            self.result(entry[1], entry[2])
            self.running -= entry[3]
            self.last_activity = now


class RealRunner:
    """The factory-runner of this build with its own OpenCode."""
    poll_bytes = None

    def __init__(self, factory, binary, claude):
        self.factory, self.binary, self.claude = factory, binary, claude
        self.id = rid()
        self.process = None

    def start(self, timeout=300):
        directory = self.factory.directory
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            settings = {"port": probe.getsockname()[1], "model_key_file": str(directory / "db.opencode" / "model.key")}
        if self.claude:
            # The runner reads this login in place; nothing is copied to the Factory.
            settings["claude_agent_config_dir"] = str(self.claude)
        (directory / "runner-opencode.json").write_text(json.dumps(settings))
        env = {**os.environ, "FACTORY_TOKEN": self.factory.token}
        env.pop("FACTORY_TOKEN_FILE", None)
        self.process = subprocess.Popen(
            [str(self.binary), "--server", "http://" + self.factory.address, "--id", self.id, "--name", "Perf",
             "--location", "local", "--journal", str(directory / "runner.sqlite3"),
             "--workspace-root", str(directory / "worktrees"), "--managed-opencode", str(directory / "runner-opencode.json")],
            env=env, stdout=(directory / "runner.log").open("ab"), stderr=subprocess.STDOUT)
        started = time.monotonic()
        while time.monotonic() - started < timeout and self.process.poll() is None:
            runners = self.factory.get("/v1/desktop/view")["snapshot"]["runners"]
            if any(r["connection"] == "online" and r["opencode"]["status"] == "ready" for r in runners):
                return
            time.sleep(1)
        raise RuntimeError("The runner did not come online; see " + str(directory / "runner.log"))

    def stop(self):
        end(self.process, "factory-runner")


def streams(factory, project):
    path = f"/v1/streams?project={project}"
    while True:
        page = factory.get(path)
        yield from page["entries"]
        if not page["next"]:
            return
        path = f"/v1/streams?project={project}&before={page['next']}"


class Reviewer:
    """Pauses and resumes the Reviewer streams of a project; a paused stream starts no further review.

    The Factory keeps one per runner that implemented for the project and creates it with its first review.
    """

    def __init__(self, factory, project):
        self.factory, self.project, self.paused = factory, project, set()

    def pause(self, paused):
        if not paused and not self.paused:
            return
        for stream in streams(self.factory, self.project):
            if stream["label"] != "Reviewer" or (stream["id"] in self.paused) == paused:
                continue
            try:
                self.factory.post(f"/v1/streams/{stream['id']}/control", {
                    "request_id": rid(), "expected_revision": stream["revision"], "action": "pause" if paused else "resume"})
                (self.paused.add if paused else self.paused.discard)(stream["id"])
            except RuntimeError as error:  # 409: a command is in flight or the revision moved; the next poll tries again.
                if " 409 " not in str(error):
                    print("Reviewer stream:", error, flush=True)


def submission(project, prompt):
    return {
        "task": {"request_id": rid(), "id": None, "expected_revision": 0, "project_id": project,
                 "requested_session": None, "images": [], "prompt": prompt},
        "files": [], "draft": False, "edit_token": None, "include_project_knowledge": False,
        "grill_me": None, "runner_selection": None}


def claude_access(factory, runner, model, access, timeout=180):
    """Lets the Factory use the Claude Code login of the runner and makes model the default."""
    started = time.monotonic()
    while True:
        offered = next((r for r in factory.get("/v1/model-settings/claude-agent")["runners"] if r["id"] == runner), None)
        if offered and offered["catalog_ready"]:
            break
        if time.monotonic() - started > timeout:
            raise RuntimeError("The runner reported no Claude models; is Claude Code signed in on this machine?")
        time.sleep(2)
    if model not in offered["models"]:
        raise RuntimeError(f"Claude model {model} is not offered; available: {', '.join(offered['models'])}")
    factory.post("/v1/model-settings/claude-agent", {"name": "Claude", "runner_id": runner})
    settings = factory.get("/v1/model-settings")
    settings["default_model"] = {"access_id": access, "model_id": model}
    factory.post("/v1/model-settings", {"request_id": rid(), "settings": settings}, method="PUT")


def intents(factory, project):
    rows, path = [], f"/v1/desktop/projects/{project}/intents?bucket=active"
    while True:
        page = factory.get(path)
        rows += page["rows"]
        if not page["next"]:
            return rows
        path = (f"/v1/desktop/projects/{project}/intents?bucket=active"
                f"&before_time={page['next']['created_unix_ms']}&before_id={page['next']['id']}")


def percentile(values, share):
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * share))]


def measure(factory, runner, project, sample):
    """Idle measurement of the reads a desktop client makes; the page queries are those of the desktop client."""
    result = {}
    page = lambda **query: ("POST", "/v1/desktop/view", {"project": project, **query})
    for name, (method, path, query) in {
        "view": ("GET", f"/v1/desktop/view?project={project}", None),
        "intents": ("GET", f"/v1/desktop/projects/{project}/intents?bucket=active", None),
        "counts": ("GET", f"/v1/desktop/projects/{project}/intent-counts", None),
        "context": ("GET", f"/v1/desktop/intents/{sample}/context", None),
        "overview": page(view="overview", navigation_project=project),
        "all_projects": page(view="metadata", project=None),
        "tasks": page(view="tasks"),
        "runs_orchestrator": page(view="sessions", role="orchestrator"),
        "runs_reviewer": page(view="sessions", role="reviewer"),
        "activity": page(view="sessions", role="activity"),
    }.items():
        times = []
        for _ in range(SAMPLES):
            started = time.perf_counter()
            body = factory.call(method, path, query)
            times.append((time.perf_counter() - started) * 1000)
        result[name + "_ms"] = statistics.median(times)
        result[name + "_p95_ms"] = percentile(times, 0.95)
        result[name + "_bytes"] = len(body)
    result["events"] = factory.get("/v1/desktop/view")["snapshot"]["event_cursor"]
    result["database_mib"] = factory.database_bytes() / 2 ** 20
    result.update(factory.resources())
    if runner.poll_bytes is None:
        _, result["runner_tree_rss_mib"], result["runner_tree_cpu_seconds"] = process_tree(runner.process.pid)
    else:
        result["runner_poll_bytes"] = runner.poll_bytes
    return result


def session_limit(factory, project, parallel):
    detail = factory.get(f"/v1/desktop/projects/{project}/detail")
    factory.post(f"/v1/projects/{project}/session-limit", {
        "request_id": rid(), "expected_revision": detail["revision"], "max_sessions": parallel})


def drive(runner, stop):
    while not stop.is_set():
        runner.step()
        time.sleep(0.2)


def run_stage(factory, pairs, parallel, count, validation, accepted, number, timeout):
    """Submits count intents per project; returns once the given totals wait for review and for acceptance in each.

    Every runner is driven by a thread of its own until all projects are done, because the Factory may give a
    runner work of another project. For the same reason several projects cannot hold their reviews back in
    a runner: unanswered commands would fill the 16 commands a runner is offered and starve other projects.
    Their Reviewer streams are paused instead, and a stage is done once every intent waits in either column.
    """
    runners, stop = [runner for _, runner in pairs], threading.Event()
    reviewers = [Reviewer(factory, project) for project, _ in pairs] if len(pairs) > 1 else []
    for project, runner in pairs:
        session_limit(factory, project, parallel)
        runner.max_running, runner.pickup_ms = runner.running, []
    cpu, started, first_write = factory.resources()["cpu_seconds"], time.monotonic(), len(factory.write_ms)
    for project, _ in pairs:
        for index in range(count):
            factory.post("/v1/tasks/submit", submission(project, PROMPT.format(number + index)))
    with ThreadPoolExecutor(len(runners)) as pool:
        driven = [pool.submit(drive, runner, stop) for runner in runners]
        try:
            while True:
                for reviewer in reviewers:  # The stream exists once the first implementation is handed over.
                    reviewer.pause(True)
                status = [[row["status"] for row in intents(factory, project)] for project, _ in pairs]
                waits = [[name.startswith("validation"), name == "waiting_acceptance"] for names in status for name in names]
                reached = all(map(any, waits)) if reviewers else all(
                    sum(name.startswith("validation") for name in names) == validation
                    and names.count("waiting_acceptance") == accepted for names in status)
                # One scheduler interval without new commands: the stage has settled.
                if reached and not any(runner.due for runner in runners) \
                        and time.monotonic() - max(runner.last_activity for runner in runners) > 6:
                    break
                for failed in [future for future in driven if future.done()]:
                    failed.result()
                if time.monotonic() - started > timeout:
                    flat = [name for names in status for name in names]
                    counts = {name: flat.count(name) for name in set(flat)}
                    raise RuntimeError(f"Stage {parallel}x{count} timed out; intent states: {counts}")
                time.sleep(0.2)
        finally:
            stop.set()
    seconds = time.monotonic() - started - 6  # without the settle wait
    writes, pickups = factory.write_ms[first_write:], [ms for runner in runners for ms in runner.pickup_ms]
    return {
        "projects": len(pairs), "parallel": parallel, "intents": count, "seconds": seconds,
        "per_minute": len(pairs) * count * 60 / seconds,
        "pickup_ms": statistics.median(pickups), "pickup_p95_ms": percentile(pickups, 0.95),
        "max_running": max(runner.max_running for runner in runners),
        "cpu_seconds": factory.resources()["cpu_seconds"] - cpu,
        "writes": len(writes), "write_ms": statistics.median(writes), "write_p95_ms": percentile(writes, 0.95),
        "write_max_ms": max(writes),
    }


def reviewed(column, status):
    """Whether the state lies behind the review: integration and acceptance."""
    return column[status] == "Completed" or column[status] == "Validation" and not status.startswith(("validat", "review"))


def run_real_stage(factory, reviewer, project, parallel, count, quota, number, timeout):
    """Submits count intents to real agents; ends once nothing works any more.

    An agent that fails again and again keeps its stream busy; the stage then ends with the timeout.
    """
    column, working = intent_states()
    session_limit(factory, project, parallel)
    cpu, started, born = factory.resources()["cpu_seconds"], time.monotonic(), time.time() * 1000
    for index in range(count):
        factory.post("/v1/tasks/submit", submission(project, PROMPT.format(number + index)))
    implemented, last, quiet, max_running = {}, None, started, 0
    while True:
        rows = intents(factory, project)
        status = sorted(row["status"] for row in rows)
        active = {entry["state"] for entry in streams(factory, project)}
        if status != last or working & set(status) or active & {"queued", "running"}:
            quiet = time.monotonic()
        if status != last:
            last = status
            print(f"  {time.monotonic() - started:5.0f}s", {name: status.count(name) for name in sorted(set(status))}, flush=True)
        for row in rows:
            if column[row["status"]] in ("Validation", "Completed") and row["created_unix_ms"] >= born:
                implemented.setdefault(row["id"], (row["state_changed_unix_ms"] - row["created_unix_ms"]) / 1000)
        max_running = max(max_running, status.count("in_progress"))
        reviewer.pause(sum(reviewed(column, name) for name in status) >= quota)
        if time.monotonic() - quiet > SETTLE:
            break
        if time.monotonic() - started > timeout:
            raise RuntimeError(f"Stage {parallel}x{count} timed out; intent states: {last}")
        time.sleep(2)
    seconds = quiet - started
    took = sorted(implemented.values()) or [0.0]
    return {
        "parallel": parallel, "intents": count, "seconds": seconds, "per_minute": count * 60 / seconds,
        "implemented": len(implemented), "implement_s": statistics.median(took), "implement_p95_s": percentile(took, 0.95),
        "max_running": max_running, "cpu_seconds": factory.resources()["cpu_seconds"] - cpu,
    }


def report(agents, stages, checkpoints, extra, budget):
    def table(header, rows):
        return ["| " + " | ".join(header) + " |", "|" + " ---: |" * len(header),
                *("| " + " | ".join(row) + " |" for row in rows), ""]
    def cell(value):
        return f"{value:.1f}" if isinstance(value, float) else str(value)
    lines = [f"## Factory load test ({agents} agents)", "", "### Stages", ""]
    lines += table(list(stages[0]), [[cell(value) for value in stage.values()] for stage in stages])
    lines += ["### Idle after each stage, by intents in Validation", ""]
    lines += table(["Metric", *(str(total) for total, _ in checkpoints)],
                   [[name, *(cell(values[name]) for _, values in checkpoints)] for name in checkpoints[0][1]])
    lines += [f"- {name}: {value}" for name, value in extra.items()]
    failed = []
    if budget:
        final = {**checkpoints[-1][1], **extra}
        lines += ["", "### Budget", ""]
        rows = []
        for name, ceiling in budget.items():
            value = final.get(name)  # The real runner has no runner_poll_bytes, for one.
            ok = value is not None and value <= ceiling
            failed += [] if ok else [name]
            rows.append([name, "not measured" if value is None else cell(value), str(ceiling), "ok" if ok else "OVER"])
        lines += table(["Metric", "Value", "Ceiling", ""], rows)
    return "\n".join(lines) + "\n", failed


def arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--stages", default="3:100", help="comma-separated parallel:intents pairs")
    parser.add_argument("--complete", type=int, default=3, help="intents that also pass the reviewer; one project only")
    parser.add_argument("--agent-seconds", type=float, default=5.0, help="simulated duration of an implementation")
    parser.add_argument("--timeout", type=float, default=900, help="seconds allowed per stage")
    parser.add_argument("--factoryd", type=Path, help="default: the debug build of this checkout")
    parser.add_argument("--budget", type=Path, help="JSON object of metric ceilings; exceeding one fails the run. "
                             "scripts/fixtures/perf-budget.json fits the default run only")
    parser.add_argument("--json", type=Path, help="write all measurements to this file")
    parser.add_argument("--keep", action="store_true", help="keep the data directory")
    parser.add_argument("--data", type=Path, help="new directory for data and logs; it is kept")
    parser.add_argument("--runner", choices=["simulated", "real"], default="simulated",
                        help="real: factory-runner and OpenCode from the directory of factoryd")
    parser.add_argument("--claude-model", help="real runner: model id of the existing Claude Code login, e.g. haiku")
    parser.add_argument("--claude-config-dir", type=Path, default=Path.home() / ".claude")
    parser.add_argument("--projects", type=int, default=1,
                        help="simulated runner: projects, each with a runner of its own, that run every stage at once; "
                             "more than one pauses their Reviewers, so only a first review per runner passes")
    parser.add_argument("--setup-only", action="store_true", help="stop once runner and default model are ready")
    args = parser.parse_args()
    if args.runner == "simulated" and args.claude_model:
        parser.error("--claude-model needs --runner real")
    if args.runner == "real" and args.projects != 1:
        parser.error("--projects needs the simulated runner")
    return args


def simulated_project(args, factory, constants, number):
    """A project with a simulated runner of its own."""
    project = factory.post("/v1/projects", {
        "request_id": rid(), "name": f"Perf {number}", "repository": "factory:managed", "base_branch": "main"})["id"]
    server = factory.get("/v1/desktop/view")["snapshot"]["server_capabilities"]
    intent_state = max((c for c in server if c.startswith("typed-intent-state-v")), key=lambda c: int(c.rsplit("v", 1)[1]))
    runner = Runner(factory, constants, args.agent_seconds)
    runner.register([*(constants[name] for name in RUNNER_CAPABILITIES), intent_state])
    if args.projects > 1:  # Otherwise the Factory binds a project to whichever runner reports first.
        factory.post(f"/v1/projects/{project}/scheduler", {
            "request_id": rid(), "expected_revision": 0, "enabled": True, "runner_ids": [runner.id], "max_parallel": 1})
    return project, runner


def prepare(args, factory, stub, constants, cleanup):
    """Model access, projects and runners; returns project and runner pairs, the measured one first."""
    real, claude = args.runner == "real", args.claude_model and args.claude_config_dir
    runner = RealRunner(factory, factory.binary.with_name("factory-runner"), claude) if real else None
    if real:
        cleanup.callback(runner.stop)
        runner.start()
    if claude:
        claude_access(factory, runner.id, args.claude_model, constants["CLAUDE_AGENT_ACCESS"])
    else:
        factory.post(f"/v1/model-settings/accesses/factory-ollama-{rid()}/key",
                     {"name": "Simulated", "key": "", "url": f"http://127.0.0.1:{stub.server_port}"})
    if args.setup_only:  # Before the project: its Merger would already call the model.
        return [(None, runner)]
    if not real:
        return [simulated_project(args, factory, constants, number + 1) for number in range(args.projects)]
    project = factory.post("/v1/projects", {
        "request_id": rid(), "name": "Perf", "repository": "factory:managed", "base_branch": "main"})["id"]
    # The Factory binds only a runner without project synchronization on its own.
    factory.post(f"/v1/projects/{project}/scheduler", {
        "request_id": rid(), "expected_revision": 0, "enabled": True, "runner_ids": [runner.id], "max_parallel": 1})
    return [(project, runner)]


def usage_of(factory, project):
    """Tokens per agent role and the remaining provider limit, as the Factory reports them."""
    return {"project": factory.get(f"/v1/projects/{project}/usage"), "models": factory.get("/v1/models/usage")}


def run_stages(args, factory, pairs, stages):
    """Returns stage results, idle checkpoints by intents in Validation, and the usage the Factory reports.

    Simulated stages run in all projects at once; the checkpoints are those of the first project.
    """
    total, real, (project, runner) = sum(count for _, count in stages), args.runner == "real", pairs[0]
    reviewer, column = Reviewer(factory, project), intent_states()[0]
    results, checkpoints, usage, done, completed = [], [], [usage_of(factory, project)] if real else [], 0, 0
    for parallel, count in stages:
        # With several projects run_stage pauses the Reviewer streams; a review issued before that is answered.
        quota = round(args.complete * (done + count) / total) if len(pairs) == 1 else 0
        if real:
            results.append(run_real_stage(factory, reviewer, project, parallel, count, quota, done + 1, args.timeout))
            usage.append(usage_of(factory, project))
        else:
            for _, simulated in pairs:
                simulated.reviews = quota - completed if len(pairs) == 1 else float("inf")
            results.append(run_stage(factory, pairs, parallel, count, done + count - quota, quota, done + 1, args.timeout))
        done, completed = done + count, quota
        rows = intents(factory, project)
        waiting = sum(column[row["status"]] == "Validation" and not reviewed(column, row["status"]) for row in rows)
        checkpoints.append((waiting, measure(factory, runner, project, rows[0]["id"])))
        print(f"stage {parallel}x{count} done: {results[-1]['seconds']:.0f}s, {waiting} in Validation", flush=True)
    return results, checkpoints, usage


def main():
    args = arguments()
    stages = [tuple(map(int, stage.split(":"))) for stage in args.stages.split(",")]
    binary = args.factoryd or profile_dir() / "factoryd"
    constants = protocol_constants()
    if args.data:
        args.data.mkdir(parents=True)
    directory = args.data.resolve() if args.data else Path(tempfile.mkdtemp(prefix="yf-perf-"))
    stub = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ModelStub)
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    consent = ["--claude-agent-config-dir", str(args.claude_config_dir)] if args.claude_model else []
    factory = Factory(binary, directory, consent)
    def discard():
        if args.keep or args.data:
            print("Data kept in", directory)
        else:
            shutil.rmtree(directory, ignore_errors=True)
    with contextlib.ExitStack() as cleanup:  # Runs every step, last registered first, even if one fails.
        for step in (discard, stub.shutdown, factory.stop):
            cleanup.callback(step)
        extra = {"first_start_seconds": round(factory.start(), 1), "factoryd_binary_mib": round(binary.stat().st_size / 2 ** 20, 1)}
        pairs = prepare(args, factory, stub, constants, cleanup)
        project, runner = pairs[0]
        if args.setup_only:
            print("Setup ready:", json.dumps(factory.get("/v1/model-settings")["default_model"]))
            return 0
        results, checkpoints, usage = run_stages(args, factory, pairs, stages)
        factory.stop()
        extra["restart_seconds"] = round(factory.start(), 2)
        column = intent_states()[0]
        kept = sum(column[row["status"]] == "Validation" and not reviewed(column, row["status"])
                   for row in intents(factory, project))
        extra["validation_after_restart"] = kept
        # With several projects a late first review of a runner may still pass.
        if kept != checkpoints[-1][0] and args.runner == "simulated" and args.projects == 1:
            raise RuntimeError(f"{kept} intents are in Validation after the restart, expected {checkpoints[-1][0]}")
        submitted = args.projects * sum(count for _, count in stages)
        extra["events_per_intent"] = round(checkpoints[-1][1]["events"] / submitted, 1)
        budget = json.loads(args.budget.read_text()) if args.budget else {}
        text, failed = report(args.runner, results, checkpoints, extra, budget)
        print(text)
        if args.json:
            args.json.write_text(json.dumps(
                {"stages": results, "checkpoints": checkpoints, "extra": extra, "usage": usage}, indent=1))
        if failed:
            print("Over budget: " + ", ".join(failed), file=sys.stderr)
        return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
