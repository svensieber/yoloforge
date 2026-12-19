#!/usr/bin/env python3
"""Load test of the Factory service with simulated agents: no models, no tokens.

Starts an isolated factoryd, plays one runner over HTTP and drives intents
through implementer and reviewer. The Factory reviews one intent
at a time per project, so the simulated reviewer passes only --complete intents
and then stalls: the rest queue up in the Validation column. After every stage
the script measures response times, payload sizes and resource use while idle.

  python3 scripts/perf-load.py                               # 100 intents, 3 parallel
  python3 scripts/perf-load.py --stages 3:20,5:20,10:20,16:40
  python3 scripts/perf-load.py --budget scripts/fixtures/perf-budget.json

The simulated implementer answers after --agent-seconds, the reviewer at once.
The numbers therefore describe the Factory service and its database, not
OpenCode or a model. The Factory makes intent titles itself, not on a runner;
that step has no model here and is not measured. Two numbers mostly measure this
script: per_minute, because the simulated agents take most of the time, and
pickup_ms, because the runners poll every 0.2 seconds instead of waiting for work.

The simulated runner also plays the project synchronization: it offers an empty
first commit for a new project and confirms the project head once. factory-runner
confirms again only when the Factory announces a change, and a simulated run
changes no head. During the idle measurements the runners are silent.

With --projects every project adds a runner and all run a stage at once. Every
runner holds every project, so the Factory may give it work of any of them.
There every review is answered, so --complete does not apply: a stage ends
once every intent waits for acceptance.

Every run downloads OpenCode and RTK into its fresh data directory, which is
part of first_start_seconds. FACTORY_OPENCODE_BIN and FACTORY_RTK_BIN name
installed ones instead.

The script needs git and ps, so it runs on macOS and Linux, not on Windows. Where
the temporary directory lies in memory, as on many Linux systems, --data on a
disk gives write times that can be compared.

After a failure the data directory with the logs is kept and named.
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
import signal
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


def rid():
    return str(uuid.uuid4())


def protocol_constants():
    found = {}
    protocol = ROOT / "crates/factory-protocol/src"
    sources = [*(ROOT / "crates/factory-core/src").glob("*.rs"), protocol / "lib.rs", protocol / "models.rs"]
    for source in sources:
        found.update(re.findall(r'pub const (\w+): &str = "([^"]+)";', source.read_text()))
    return found


def overview_columns():
    """Overview column per intent state."""
    rows = [line.split("\t") for line in (ROOT / "shared/intent-states.tsv").read_text().splitlines()]
    return {row[0]: row[3] for row in rows if row[0] and not row[0].startswith("#")}


def process_tree(pid, *others):
    """Resident MiB of the process, and the CPU seconds of it and the others with all descendants."""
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
    own = next(int(rss) / 1024 for member, _, rss, _ in rows if member == str(pid))
    return own, sum(seconds(cpu) for member, _, _, cpu in rows if member in family)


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


def seed(directory):
    """The empty first commit of a new managed project as a runner offers it: its id and a Git bundle of it."""
    repo, bundle = directory / "seed.git", directory / "seed.bundle"
    who = {f"GIT_{role}_{field}": value for role in ("AUTHOR", "COMMITTER") for field, value in (
        ("NAME", "YoloForge"), ("EMAIL", "factory@yoloforge.invalid"), ("DATE", "2000-01-01T00:00:00Z"))}
    # Without the caller's GIT_DIR and its like: inside a Git hook they would point these commands at another repository.
    env = {**{name: value for name, value in os.environ.items() if not name.startswith("GIT_")}, **who}
    def git(*arguments):
        return subprocess.run(["git", "-C", str(repo), *arguments], check=True, capture_output=True, text=True,
                              input="", env=env).stdout.strip()
    subprocess.run(["git", "init", "--quiet", "--bare", "--object-format=sha1", str(repo)], check=True, env=env)
    oid = git("commit-tree", git("mktree"), "-m", "Initialize Factory project")
    git("update-ref", "refs/heads/main", oid)
    git("bundle", "create", str(bundle), "refs/heads/main")
    return oid, bundle.read_bytes()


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
    def __init__(self, binary, directory):
        self.binary, self.directory = binary, directory
        self.token = secrets.token_hex(32)
        self.log = directory / "factoryd.log"
        self.address = "127.0.0.1:0"
        self.process = None
        self.write_ms = []  # duration of every accepted request that is not a GET

    def start(self):
        """Returns the seconds until the service answers."""
        # The caller's settings must not reach this factoryd: DATABASE_URL would even replace its own database.
        env = {name: value for name, value in os.environ.items() if name in ("FACTORY_OPENCODE_BIN", "FACTORY_RTK_BIN")
               or name != "DATABASE_URL" and not name.startswith(("FACTORY_", "YOLOFORGE_"))}
        env["FACTORY_TOKEN"] = self.token
        offset = self.log.stat().st_size if self.log.exists() else 0
        started = time.monotonic()
        self.process = subprocess.Popen(
            [str(self.binary), "--listen", self.address, "--database", str(self.directory / "db")],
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
            data=body if body is None or isinstance(body, bytes) else json.dumps(body).encode())
        started = time.perf_counter()
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                answer = response.read()
        except urllib.error.HTTPError as error:
            raise RuntimeError(f"{method} {path}: {error.code} {error.read().decode(errors='replace')[:500]}") from None
        if method != "GET":  # A rejected request wrote nothing.
            self.write_ms.append((time.perf_counter() - started) * 1000)
        return answer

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
        rss, cpu = process_tree(self.process.pid, *postmaster)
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

    def heartbeat(self):
        """Every three seconds; the Factory turns away a runner it has not heard from for a minute."""
        if time.monotonic() - self.last_heartbeat > 3:
            self.factory.post(f"/v1/runners/{self.id}/heartbeat",
                              {"registration_id": self.registration, "opencode": OPENCODE}, self.registration)
            self.last_heartbeat = time.monotonic()

    def sync(self, seed=None):
        """One pass of the project synchronization; returns the projects it holds.

        It confirms the head the Factory names for every project, the receipt that makes this runner eligible.
        With seed it first offers that commit for every project that has none.
        """
        self.heartbeat()
        path, held = f"/v1/runners/{self.id}/project-sync", set()
        for project in self.factory.get(path, self.registration):
            head = project["state"].get("head")
            if seed and not head and not project["state"].get("observed"):
                self.factory.call("PUT", f"{path}/{project['id']}?registration={self.registration}&source=cache&oid={seed[0]}",
                                  seed[1], self.registration)
            if project["authoritative"]:
                self.factory.post(f"{path}/{project['id']}",
                                  {"registration": self.registration, "source": "", "oid": head}, self.registration)
                held.add(project["id"])
        return held

    def result(self, command, result):
        self.factory.post(f"/v1/runners/{self.id}/commands/{command['id']}/result", {
            "request_id": rid(), "ownership_epoch": command["ownership_epoch"], "result": result}, self.registration)

    def answer(self, command):
        spec = command.get("agent_spec") or {}
        role = spec.get("role")
        if command["kind"] == "prepare_workspace":
            return 0, {"workspace": {"path": "/simulated/" + command["stream_id"],
                                     "branch": command["workspace_spec"]["branch"], "base_commit": "a" * 40}}
        if command["kind"] != "run_agent" or role not in (None, "reviewer"):
            raise RuntimeError(f"The simulated runner does not know this command: {json.dumps(command)[:600]}")
        if role == "reviewer" and not self.reviews:
            self.held = command  # Left unanswered: this and all later intents stay in Validation.
            return None, None
        self.reviews -= role == "reviewer"
        text = {
            "reviewer": '{"action":"approve","no_change_reason":"Simulated load test intent; no repository change is expected."}',
            None: f"{self.constants['PUBLICATION_PREPARED_PREFIX']}\n{self.constants['NO_GIT_CHANGES_MARKER']}\n\nAgentenergebnis:\nDone.",
        }[role]
        name = command["id"].replace("-", "")
        return self.agent_seconds if role is None else 0, {"agent": {
            "session_id": "ses_factory_" + name, "message_id": "msg_factory_" + name,
            "phase": "succeeded", "summary": text}}

    def step(self):
        self.heartbeat()
        now = time.monotonic()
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


def submission(project, prompt):
    return {
        "task": {"request_id": rid(), "id": None, "expected_revision": 0, "project_id": project,
                 "requested_session": None, "images": [], "prompt": prompt},
        "files": [], "draft": False, "edit_token": None, "include_project_knowledge": False,
        "grill_me": None, "runner_selection": None}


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
        result[name + "_max_ms"] = max(times)
        result[name + "_bytes"] = len(body)
    result["events"] = factory.get("/v1/desktop/view")["snapshot"]["event_cursor"]
    result["database_mib"] = factory.database_bytes() / 2 ** 20
    result.update(factory.resources())
    result["runner_poll_bytes"] = runner.poll_bytes
    return result


def session_limit(factory, project, parallel):
    detail = factory.get(f"/v1/desktop/projects/{project}/detail")
    factory.post(f"/v1/projects/{project}/session-limit", {
        "request_id": rid(), "expected_revision": detail["revision"], "max_sessions": parallel})


def drive(work, pause, stop):
    while not stop.is_set():
        work()
        stop.wait(pause)


def run_stage(factory, pairs, parallel, count, validation, accepted, number, timeout):
    """Submits count intents per project; returns once the given totals wait for review and for acceptance in each.

    Every runner is driven by a thread of its own until all projects are done, because the Factory may give a
    runner work of another project. For the same reason several projects cannot hold their reviews back in
    a runner: unanswered commands would fill the 16 commands a runner is offered and starve other projects.
    The Factory lets no Reviewer stream be paused either, so there a stage is done once every intent waits for acceptance.
    """
    runners, stop = [runner for _, runner in pairs], threading.Event()
    for project, runner in pairs:
        session_limit(factory, project, parallel)
        runner.max_running, runner.pickup_ms = runner.running, []
    cpu, started, first_write = factory.resources()["cpu_seconds"], time.monotonic(), len(factory.write_ms)
    with ThreadPoolExecutor(len(runners)) as pool:
        driven = [pool.submit(drive, runner.step, 0.2, stop) for runner in runners]
        try:
            # The runners already work: the Factory gives no project to one that is silent for half a minute.
            for project, _ in pairs:
                for index in range(count):
                    factory.post("/v1/tasks/submit", submission(project, PROMPT.format(number + index)))
            while True:
                status = [[row["status"] for row in intents(factory, project)] for project, _ in pairs]
                reached = all(name == "waiting_acceptance" for names in status for name in names) if len(pairs) > 1 else all(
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


def report(stages, checkpoints, extra, budget):
    def table(header, rows):
        return ["| " + " | ".join(header) + " |", "|" + " ---: |" * len(header),
                *("| " + " | ".join(row) + " |" for row in rows), ""]
    def cell(value):
        return f"{value:.1f}" if isinstance(value, float) else str(value)
    lines = ["## Factory load test (simulated agents)", "", "### Stages", ""]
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
            value = final.get(name)  # Missing after a failure, or a name this script does not know.
            ok = value is not None and value <= ceiling
            failed += [] if ok else [name]
            rows.append([name, "not measured" if value is None else cell(value), str(ceiling), "ok" if ok else "OVER"])
        lines += table(["Metric", "Value", "Ceiling", ""], rows)
    return "\n".join(lines) + "\n", failed


def json_file(path):
    return json.loads(Path(path).read_text())


def arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--stages", default="3:100", help="comma-separated parallel:intents pairs")
    parser.add_argument("--complete", type=int, default=3, help="intents that also pass the reviewer; with one project only")
    parser.add_argument("--agent-seconds", type=float, default=5.0, help="simulated duration of an implementation")
    parser.add_argument("--timeout", type=float, default=900, help="seconds allowed per stage")
    parser.add_argument("--factoryd", type=Path, help="default: the debug build of this checkout")
    parser.add_argument("--budget", type=json_file, default={}, help="JSON object of metric ceilings; exceeding one fails the run. "
                             "scripts/fixtures/perf-budget.json fits the default run only")
    parser.add_argument("--json", type=Path, help="write all measurements to this file")
    parser.add_argument("--keep", action="store_true", help="keep the data directory")
    parser.add_argument("--data", type=Path, help="new directory for data and logs; it is kept")
    parser.add_argument("--projects", type=int, default=1,
                        help="projects, each adding a runner, that run every stage at once; "
                             "with more than one every intent is reviewed")
    return parser.parse_args()


def simulated_project(args, factory, constants, number):
    """A project and one more simulated runner."""
    project = factory.post("/v1/projects", {
        "request_id": rid(), "name": f"Perf {number}", "repository": "factory:managed", "base_branch": "main"})["id"]
    server = factory.get("/v1/desktop/view")["snapshot"]["server_capabilities"]
    intent_state = max((c for c in server if c.startswith("typed-intent-state-v")), key=lambda c: int(c.rsplit("v", 1)[1]))
    runner = Runner(factory, constants, args.agent_seconds)
    runner.register([*(constants[name] for name in RUNNER_CAPABILITIES), intent_state])
    # A project with synchronization starts work only with a policy; its runners are those that hold its head.
    factory.post(f"/v1/projects/{project}/scheduler", {
        "request_id": rid(), "expected_revision": 0, "enabled": True, "runner_ids": [runner.id], "max_parallel": 1})
    return project, runner


def synchronize(factory, pairs):
    """Gives every project a first commit and waits until every runner holds every project."""
    first, projects = seed(factory.directory), {project for project, _ in pairs}
    deadline = time.monotonic() + 60 + 10 * len(pairs)
    while not all(runner.sync(first) >= projects for _, runner in pairs):
        if time.monotonic() > deadline:
            raise RuntimeError("The projects did not synchronize: " + json.dumps(
                factory.get(f"/v1/runners/{pairs[0][1].id}/project-sync", pairs[0][1].registration))[:1500])
        time.sleep(1)


def prepare(args, factory, stub, constants):
    """Model access, projects and runners; returns project and runner pairs, the measured one first."""
    factory.post(f"/v1/model-settings/accesses/factory-ollama-{rid()}/key",
                 {"name": "Simulated", "key": "", "url": f"http://127.0.0.1:{stub.server_port}"})
    pairs = [simulated_project(args, factory, constants, number + 1) for number in range(args.projects)]
    synchronize(factory, pairs)
    return pairs


def waiting_for_review(factory, project):
    """All intents of the project, and how many of them wait in the Validation column for their review."""
    column, rows = overview_columns(), intents(factory, project)
    return rows, sum(column[row["status"]] == "Validation" and row["status"].startswith(("validat", "review")) for row in rows)


def run_stages(args, factory, pairs, stages, results, checkpoints):
    """Fills in the stage results and the idle checkpoints by intents in Validation, so a failure keeps the earlier ones.

    The stages run in all projects at once; the checkpoints are those of the first project.
    """
    total, (project, runner) = sum(count for _, count in stages), pairs[0]
    done, completed = 0, 0
    for parallel, count in stages:
        quota = round(min(args.complete, total) * (done + count) / total) if len(pairs) == 1 else 0
        for _, simulated in pairs:
            simulated.reviews = quota - completed if len(pairs) == 1 else float("inf")
        results.append(run_stage(factory, pairs, parallel, count, done + count - quota, quota, done + 1, args.timeout))
        done, completed = done + count, quota
        rows, waiting = waiting_for_review(factory, project)
        checkpoints.append((waiting, measure(factory, runner, project, rows[0]["id"])))
        print(f"stage {parallel}x{count} done: {results[-1]['seconds']:.0f}s, {waiting} in Validation", flush=True)


def restart(args, factory, project, expected):
    """Restarts factoryd; returns the seconds that takes and the intents in Validation afterwards."""
    factory.stop()
    seconds = round(factory.start(), 2)
    _, kept = waiting_for_review(factory, project)
    # With several projects a late first review of a runner may still pass.
    if kept != expected and args.projects == 1:
        raise RuntimeError(f"{kept} intents are in Validation after the restart, expected {expected}")
    return {"restart_seconds": seconds, "validation_after_restart": kept}


def main():
    args = arguments()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))  # Clean up as after Ctrl-C.
    stages = [tuple(map(int, stage.split(":"))) for stage in args.stages.split(",")]
    binary = args.factoryd or profile_dir() / "factoryd"
    constants = protocol_constants()
    if args.data:
        args.data.mkdir(parents=True)
    directory = args.data.resolve() if args.data else Path(tempfile.mkdtemp(prefix="yf-perf-"))
    stub = http.server.ThreadingHTTPServer(("127.0.0.1", 0), ModelStub)
    threading.Thread(target=stub.serve_forever, daemon=True).start()
    factory = Factory(binary, directory)
    def discard(failure, *_):
        # After a failure the logs are needed, and a process that did not stop may still use the data.
        if args.keep or args.data or failure:
            print("Data and logs kept in", directory, file=sys.stderr)
        else:
            shutil.rmtree(directory, ignore_errors=True)
    with contextlib.ExitStack() as cleanup:  # Runs every step, last registered first, even if one fails.
        cleanup.push(discard)
        for step in (stub.shutdown, factory.stop):
            cleanup.callback(step)
        extra = {"build": binary.parent.name, "factoryd_binary_mib": round(binary.stat().st_size / 2 ** 20, 1),
                 "first_start_seconds": round(factory.start(), 1)}
        pairs = prepare(args, factory, stub, constants)
        results, checkpoints = [], []
        try:
            run_stages(args, factory, pairs, stages, results, checkpoints)
            submitted = args.projects * sum(count for _, count in stages)
            extra["events_per_intent"] = round(checkpoints[-1][1]["events"] / submitted, 1)
            extra.update(restart(args, factory, pairs[0][0], checkpoints[-1][0]))
        finally:  # A failed stage or restart must not discard what was measured before it.
            if checkpoints:
                text, failed = report(results, checkpoints, extra, args.budget)
                print(text)
                if args.json:
                    args.json.write_text(json.dumps({"stages": results, "checkpoints": checkpoints, "extra": extra}, indent=1))
        if failed:
            sys.exit("Over budget: " + ", ".join(failed))


if __name__ == "__main__":
    main()
