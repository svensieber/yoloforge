#!/usr/bin/env python3
"""Shared local/CI checks; never starts PostgreSQL or a Factory service."""
import argparse
import ast
import errno
import json
import ntpath
from concurrent.futures import ThreadPoolExecutor
import os
import re
from pathlib import Path
import shlex
import subprocess
import sys
import signal
import tarfile
import tempfile
import tomllib

def io_path(path, *, windows=os.name == "nt"):
    """Python filesystem paths retain Win32 long-path support, including UNC."""
    path = os.fspath(path)
    if not windows:
        return path
    path = ntpath.abspath(path)
    if path.startswith("\\\\?\\") or path.startswith("\\\\.\\"):
        return path
    if path.startswith("\\\\"):
        return "\\\\?\\UNC\\" + path[2:]
    return "\\\\?\\" + path


PREFLIGHT = Path(io_path(__file__)).resolve()
ROOT = PREFLIGHT.parents[1]
SCOPES = ("source", "native", "android")
QUICK_TIMEOUT = 9
CORE_RUST_CHECK = ["cargo", "check", "--locked", "-p", "factory-core", "--all-targets"]
NATIVE_RELEASE_BUILD = ["cargo", "build", "--locked", "--release",
                        "-p", "factoryd", "-p", "factory-runner", "-p", "factory-gui"]
# Legacy integration fixtures exercise a live Factory backed by PostgreSQL.
# Neither local checks nor CI run these; domain decisions are tested offline.
POSTGRES_RUNNER_TESTS = (
    "project_sync::tests::two_runners_converge_on_confirmed_cache_without_mutating_local_checkouts",
    "project_sync::tests::project_sync_large_first_import_starts_intent_on_confirmed_commit",
)


def source_checks():
    python = sys.executable
    return [
        [python, "android/tools/check_kotlin_size.py"],
        [python, "-m", "unittest", "discover", "-s", "android/tools", "-p", "test_*.py"],
        [python, "scripts/test-read-boundaries.py"],
        [python, "docs/api/generate.py", "--check"],
        [python, "-m", "unittest", "discover", "-s", "docs/api", "-p", "test_*.py"],
        [python, "scripts/generate-intent-states.py", "--check"],
    ]


def checks(scopes, target=None, *, packages=None, release=False):
    python = sys.executable
    cargo = ["cargo"]
    target_args = ["--target", target] if target else []
    result = []
    if "source" in scopes:
        result.extend((False, command) for command in [
            [python, "scripts/test-preflight.py"],
            [python, "scripts/test-cleanup-deployment-cache.py"],
            [python, "scripts/test-play-release.py"],
            [python, "scripts/test-push-github-release.py"],
             [python, "scripts/test-release-runner-local.py"],
             [python, "scripts/test-release-native.py"],
            [python, "scripts/test-reuse-ci-packages.py"],
            [python, "scripts/test-android-signing.py"],
            [python, "scripts/test-app-icons.py"],
            *source_checks(),
        ])
    if "native" in scopes:
        result.extend((False, command) for command in [
            [python, "scripts/test-package-release.py"],
            [python, "scripts/test-cargo-paths.py"],
            [python, "scripts/test-install-rtk.py"],
            [*CORE_RUST_CHECK, *target_args],
             [*cargo, "check", "--locked",
              *([arg for package in packages for arg in ("-p", package)] if packages else ["--workspace"]),
              "--all-targets", *target_args],
            [*cargo, "test", "--locked", "--no-fail-fast", *target_args,
              "-p", "factory-core", "-p", "factory-protocol", "-p", "factory-platform",
              "-p", "factory-client-core", "-p", "factory-opencode",
              # One call with the runner: alone it would compile shared packages again with other features.
              "-p", "factory-runner",
               *([] if packages else ["-p", "factory-cli", "-p", "factory-gui"]), "--all-targets", "--",
             *[arg for name in POSTGRES_RUNNER_TESTS for arg in ("--skip", name)]],
            [*cargo, "test", "--locked", *target_args, "-p", "factoryd", "--lib", "stateless_"],
             [*cargo, "test", "--locked", *target_args, "-p", "factoryd", "--bin", "factoryd", "factory_sessions::tests"],
             [*cargo, "test", "--locked", *target_args, "-p", "factoryd", "--bin", "factoryd", "managed_opencode::tests"],
            ["node", "--test", "crates/factory-runner/tests/factory_handoff_tool.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/project_knowledge_tool.test.mjs"],
            ["node", "--test", "crates/factoryd/tests/factory_orchestrator_tools.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/token_saving.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/turn_signal.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/native_access.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/native_provider_runtime.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/model_startup_runtime.test.mjs"],
            ["node", "--test", "crates/factory-opencode/tests/continuity_runtime.test.mjs"],
            ["node", "--test", "crates/factory-opencode/runtime/scope.test.mjs"],
            ["node", "--test", "crates/factory-opencode/runtime/conversation-order.test.mjs"],
            ["node", "--test", "crates/factory-opencode/runtime/plugin-runtime.test.mjs"],
            ["node", "--test", "crates/factory-opencode/runtime/event-publication.test.mjs"],
            ["node", "--test", "crates/factory-opencode/runtime/statistics-capture.test.mjs",
             "crates/factory-opencode/tests/statistics_runtime.test.mjs",
             "crates/factory-opencode/tests/interaction_tools_runtime.test.mjs"],
        ])
    if "android" in scopes:
        # Compiled Kotlin/Java interop and all shared states run in IntentStateContractTest.
        result.append((False, [python, "scripts/generate-intent-states.py", "--check"]))
        result.append((False, [python, "scripts/check-android-signing.py"]))
        result.append((True, ["./gradlew", "--no-daemon", ":app:testDebugUnitTest",
                              ":app:assembleDebug", ":app:lintDebug"]))
    if release:
        # Tests already compile the selected native targets. Do not separately
        # compile their metadata first; retain the dedicated core warning gate.
        result = [(android, command) for android, command in result
                  if not (command[:3] == ["cargo", "check", "--locked"]
                          and command[:len(CORE_RUST_CHECK)] != CORE_RUST_CHECK)
                   and not (packages and "factoryd" not in packages and "factoryd" in command)]
        if "native" in scopes and not packages:
            # The spike and server integration targets are not compiled by the
            # service-free test commands. Keep their compile coverage, without
            # checking the entire already-tested workspace a second time.
            result.append((False, [*cargo, "check", "--locked", "-p", "factoryd",
                                   "-p", "factory-opencode-spike", "--all-targets", *target_args]))
        result = [(android, [arg for arg in command if arg != ":app:assembleDebug"])
                  for android, command in result]
        # The source partition already checks generated intent states.
        if "source" in scopes and "android" in scopes:
            duplicate = (False, [python, "scripts/generate-intent-states.py", "--check"])
            result.remove(duplicate)
    return result


def check_environment():
    env = dict(os.environ)
    # Never accidentally use an operator's or a developer's real database.
    for key in ("DATABASE_URL", "TEST_DATABASE_URL", "FACTORY_TEST_DATABASE_URL",
                "FACTORY_TEST_POSTGRES_URL", "PGHOST", "PGPORT", "PGDATABASE",
                "PGUSER", "PGPASSWORD", "PGSERVICE", "PGSERVICEFILE"):
        env.pop(key, None)
    # Git hooks export repository-local variables. They must not redirect
    # Git fixture commands or isolated commit checks into the user's checkout.
    for key in ("GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR",
                "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES"):
        env.pop(key, None)
    return env


def command_directory(path):
    """Keep extended-length paths for Python I/O, not native tool cwd values.

    On Windows rustfmt hangs when its working directory starts with \\?\\,
    even though the same relative input parses immediately from a normal cwd.
    """
    path = os.fspath(path)
    if os.name == "nt":
        if path.startswith("\\\\?\\UNC\\"):
            return "\\\\" + path[8:]
        if path.startswith("\\\\?\\"):
            return path[4:]
    return path


def python_tool(command):
    return bool(os.name == "nt" and command and (
        command[0] == sys.executable or ntpath.basename(command[0]).startswith("python")))


def source_command(command, source):
    """Give Python explicit filesystem paths; native tools keep native argv.

    Relative Python entrypoints lose the verbatim prefix when __file__ is
    resolved. The same applies to unittest's discovery/import directory.
    """
    if not python_tool(command):
        return command
    result = list(command)
    for index, value in enumerate(command[1:], 1):
        previous = command[index - 1]
        if (value.endswith(".py") and previous != "-p") or previous in ("-s", "--start-directory"):
            result[index] = io_path(ntpath.join(os.fspath(source), value), windows=True)
    return result


def source_directory(command, source):
    return io_path(source, windows=True) if python_tool(command) else command_directory(source)


def integration_source(source, env):
    for command in source_checks():
        command = source_command(command, source)
        print(f"\nINTEGRATION VERIFY: {shlex.join(command)}", flush=True)
        result = subprocess.run(command, cwd=source_directory(command, source), env=env)
        if result.returncode:
            print(f"INTEGRATION VERIFY FAILED: check exited with {result.returncode}.", flush=True)
            return 1
    return 0


def integration_contracts(source, env):
    """Cache-independent checks: never compile or allocate Cargo artifacts.

    The native release partition retains the core all-targets warning gate as
    well as the full workspace build/tests. Cold compilation cannot fit the
    integration deadline or the runner's temporary-storage budget reliably.
    """
    tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=command_directory(source), env=env)
    manifests = {}
    for name in tracked.decode().split("\0"):
        if name == ".build-cache" or name.startswith(".build-cache/"):
            raise ValueError(f"{name}: generated build cache must not be tracked; "
                             "remove it from the Git index and keep it ignored")
        path = source / name
        if not name or not path.is_file():
            continue
        if path.suffix == ".py":
            ast.parse(path.read_bytes(), filename=name)
        elif path.suffix == ".toml" or name == "Cargo.lock":
            manifests[name] = tomllib.loads(path.read_text(encoding="utf-8"))
        elif path.suffix == ".json" and path.parent == source / ".factory":
            json.loads(path.read_text(encoding="utf-8"))
    workspace_version = manifests["Cargo.toml"]["workspace"]["package"]["version"]
    locked = {package["name"]: package["version"]
              for package in manifests["Cargo.lock"]["package"] if "source" not in package}
    for name, manifest in manifests.items():
        package = manifest.get("package", {})
        if name == "Cargo.lock" or not isinstance(package, dict) or "name" not in package:
            continue
        version = package.get("version")
        if isinstance(version, dict) and version.get("workspace"):
            version = workspace_version
        if locked.get(package["name"]) != version:
            raise ValueError(f"{name}: package version {version} differs from Cargo.lock")
    print("INTEGRATION VERIFY: Python/TOML syntax, Factory JSON and workspace lock versions passed.",
          flush=True)
    return 0


def integration_step(check, source, env):
    try:
        return check(source, env)
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"INTEGRATION VERIFY ERROR: {error}", flush=True)
        if isinstance(error, OSError) and error.errno == errno.ENOSPC:
            print("INTEGRATION VERIFY ERROR: runner storage is exhausted; "
                  "restore free disk space/inodes before retrying. "
                  "No checks were waived.", flush=True)
        return 2
    except (SyntaxError, ValueError, KeyError) as error:
        print(f"INTEGRATION VERIFY FAILED: {error}", flush=True)
        return 1


def run_integration(source, env):
    # Both branches share the .factory/validate.sh process-group watchdog.
    with ThreadPoolExecutor(max_workers=2) as pool:
        futures = [pool.submit(integration_step, check, source, env)
                   for check in (integration_source, integration_contracts)]
        status = max(future.result() for future in futures)
    if status == 0:
        print("\nINTEGRATION VERIFY PASSED.", flush=True)
    return status


def failure_excerpt(lines):
    """Keep earlier Cargo failures visible after later gate partitions finish."""
    selected = set()
    markers = re.compile(r"panicked at|^error(?:\[|:)|^failures:|"
                         r"^test result: FAILED|^test .* \.\.\. FAILED")
    for index, line in enumerate(lines):
        if markers.search(line):
            selected.update(range(max(0, index - 2), min(len(lines), index + 9)))
    # Non-Cargo tools and startup errors still need a useful diagnostic tail.
    if not selected:
        selected.update(range(max(0, len(lines) - 20), len(lines)))
    text = "".join(lines[index] for index in sorted(selected))
    limit = 12000
    if len(text) > limit:
        text = text[:limit // 2] + "\n[diagnostic excerpt truncated; full output above]\n" + text[-limit // 2:]
    return text.rstrip()


def product_test_failure(command, lines):
    """Only concrete assertion failures authorize automatic product repair.

    Missing tools, clone/network errors, timeouts and compiler/environment errors
    do not become product defects merely because a gate returned nonzero.
    """
    text = "".join(lines)
    if command[:2] == ["cargo", "test"]:
        return "test result: FAILED." in text and "assertion" in text
    if command and Path(command[0]).name.startswith("python"):
        return bool(re.search(r"^FAILED \(failures=[1-9]\d*\)\s*$", text, re.M))
    if command[:2] == ["node", "--test"]:
        return bool(re.search(r"(?:#|ℹ) fail [1-9]\d*", text)) and (
            "ERR_ASSERTION" in text or "AssertionError" in text)
    return False


def report_product_failure(env):
    # This is an explicit machine receipt supplied by the Release runner.
    # Never create a key/file or infer authorization from a diagnostic sentence.
    path = env.get("FACTORY_RELEASE_FAILURE_FILE")
    if not path or not Path(path).is_absolute():
        return
    fd = os.open(path, os.O_WRONLY | getattr(os, "O_NOFOLLOW", 0))
    with os.fdopen(fd, "w") as file:
        file.write("product\n")
        file.truncate()
        file.flush()
        os.fsync(file.fileno())


def run_checks(source, scopes, target, env):
    failed = []
    product_failures = []
    packages = env.get("YOLOFORGE_RELEASE_PACKAGES", "").split()
    if env.get("YOLOFORGE_RELEASE_CHECKS") == "true":
        plan = checks(scopes, target, packages=packages, release=True)
    else:
        plan = checks(scopes, target, packages=packages) if packages else checks(scopes, target)
    for android, command in plan:
        directory = source / "android" if android else source
        command = source_command(command, directory)
        label = shlex.join(command)
        print(f"\nPREFLIGHT: {label}", flush=True)
        lines = []
        try:
            command_env = env
            if command[:len(CORE_RUST_CHECK)] == CORE_RUST_CHECK:
                command_env = dict(env, CARGO_ENCODED_RUSTFLAGS="-Dwarnings", CARGO_INCREMENTAL="0")
            process = subprocess.Popen(command, cwd=source_directory(command, directory),
                                       env=command_env, stdout=subprocess.PIPE,
                                       stderr=subprocess.STDOUT, text=True,
                                       encoding="utf-8", errors="replace")
            for line in process.stdout:
                print(line, end="", flush=True)
                lines.append(line)
            code = process.wait()
            # A renamed Rust test filter must not silently turn a gate green.
            if code == 0 and command[:2] == ["cargo", "test"]:
                if not any(re.search(r"test result: ok\. [1-9]\d* passed;", line) for line in lines):
                    code = 1
                    diagnostic = "PREFLIGHT ERROR: no Rust tests passed for this command.\n"
                    lines.append(diagnostic)
                    print(diagnostic, end="", flush=True)
        except OSError as error:
            code = 1
            diagnostic = f"PREFLIGHT ERROR: {error}\n"
            lines.append(diagnostic)
            print(diagnostic, end="", flush=True)
        if code:
            failed.append((label, code, failure_excerpt(lines)))
            product_failures.append(product_test_failure(command, lines))
    if failed:
        print("\nPREFLIGHT FAILED:", flush=True)
        for label, code, excerpt in failed:
            print(f"\n  {label}\n  exit status: {code}\n{excerpt}", flush=True)
        if all(product_failures):
            report_product_failure(env)
        return 1
    print("\nPREFLIGHT PASSED (shared database-free checks; release packaging is separate).", flush=True)
    return 0


def run_quick(source, env):
    """Syntax/contracts only: no compilation, network, JVM, or test services."""
    cwd = command_directory(source)
    if (source / ".git").exists():
        tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=cwd).decode().split("\0")
        files = [source / name for name in tracked if name and (source / name).is_file()]
    else:
        # An immutable git archive contains only versioned files.
        files = [path for path in source.rglob("*") if path.is_file()]
    for path in files:
        if path.suffix == ".py":
            ast.parse(path.read_bytes(), filename=str(path))
        elif path.suffix == ".toml":
            tomllib.loads(path.read_text(encoding="utf-8"))
    rust_files = [str(path.relative_to(source)) for path in files if path.suffix == ".rs"]
    # rustfmt is single-threaded. Partition its inputs without excluding any
    # tracked Rust file or recursively parsing modules a second time.
    rust_batches = [rust_files[index::4] for index in range(min(4, len(rust_files)) or 1)]
    commands = [
        *source_checks(),
        ["cargo", "metadata", "--offline", "--locked", "--no-deps", "--format-version", "1"],
        # Parse Rust without requiring rustc, dependencies, linking, or formatting changes.
        *[["rustfmt", "--edition", "2021", "--emit", "stdout", "--config", "skip_children=true", *batch]
          for batch in rust_batches],
    ]
    commands = [source_command(command, source) for command in commands]
    # These commands only read the checkout. Run every check concurrently:
    # serial API generation, contract tests and Rust parsing exceed the shared
    # nine-second watchdog on Windows even when each check succeeds.
    failed = 0
    with ThreadPoolExecutor(max_workers=len(commands)) as pool:
        pending = []
        for command in commands:
            print("QUICK CHECK:", shlex.join(command[:8]), flush=True)
            pending.append((command, pool.submit(
                subprocess.run, command,
                cwd=io_path(source, windows=True) if python_tool(command) else cwd, env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL if command[0] in ("cargo", "rustfmt") else subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, encoding="utf-8", errors="replace")))
        for command, future in pending:
            try:
                result = future.result()
                for output in (result.stdout, result.stderr):
                    if output:
                        print(output, end="", flush=True)
                code = result.returncode
            except OSError as error:
                print(f"QUICK CHECK ERROR: {shlex.join(command[:8])}: {error}", flush=True)
                code = 1
            if code:
                print(f"QUICK CHECK FAILED: {shlex.join(command[:8])} exited with {code}.", flush=True)
                failed = failed or code
    if failed:
        return failed
    print("QUICK CHECK PASSED (syntax/contracts; platform builds run on GitHub).", flush=True)
    return 0


def bounded_quick(arguments):
    """The budget includes commit export and all checks, not nine seconds per check."""
    command = [sys.executable, str(PREFLIGHT), "--quick-worker", *arguments]
    process = subprocess.Popen(command, start_new_session=os.name != "nt")
    try:
        return process.wait(timeout=QUICK_TIMEOUT)
    except subprocess.TimeoutExpired:
        if os.name == "nt":
            subprocess.run(["taskkill", "/F", "/T", "/PID", str(process.pid)],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        else:
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()
        print(f"QUICK CHECK FAILED: exceeded {QUICK_TIMEOUT}s; no full build was started.", flush=True)
        return 124


def git(*args):
    return subprocess.check_output(["git", "-C", command_directory(ROOT), *args], text=True).strip()


def push_commits(lines):
    """Use the outgoing object IDs, not HEAD; deletions need no build."""
    commits = []
    for line in lines:
        local_ref, oid, remote_ref, remote_oid = line.split()
        if set(oid) == {"0"}:
            continue
        commit = git("rev-parse", "--verify", oid + "^{commit}")
        if remote_ref.startswith("refs/tags/v"):
            version = tomllib.loads(git("show", commit + ":Cargo.toml"))["workspace"]["package"]["version"]
            if remote_ref != "refs/tags/v" + version:
                raise ValueError(f"{remote_ref}: expected refs/tags/v{version} for {commit}")
        if commit not in commits:
            commits.append(commit)
    return commits


def check_commit(commit, scopes, target, env, *, release_build=False, release_action=None,
                 skip_tests=False):
    commit = git("rev-parse", "--verify", commit + "^{commit}")
    env = dict(env)
    if scopes is not None and "native" in scopes and not skip_tests and "CARGO_TARGET_DIR" not in env:
        import json
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=command_directory(ROOT), env=env, text=True))
        env["CARGO_TARGET_DIR"] = metadata["target_directory"]
    scratch = Path("/tmp/opencode") if Path("/tmp/opencode").is_dir() else None
    with tempfile.TemporaryDirectory(prefix="yoloforge-preflight-", dir=scratch) as raw:
        directory = Path(io_path(raw))
        archive = directory / "source.tar"
        # Python can open extended-length Windows paths that Git's --output rejects.
        with archive.open("wb") as output:
            subprocess.run(["git", "-C", command_directory(ROOT), "archive", "--format=tar", commit],
                           stdout=output, check=True)
        source = directory / "source"
        source.mkdir()
        with tarfile.open(archive) as file:
            file.extractall(source, filter="data")
        print(f"PREFLIGHT COMMIT: {commit}", flush=True)
        if scopes is None:
            return run_quick(source, env)
        status = 0 if skip_tests else run_checks(source, scopes, target, env)
        if status == 0 and release_build:
            print(f"RELEASE GATE: {shlex.join(NATIVE_RELEASE_BUILD)}", flush=True)
            status = subprocess.run(NATIVE_RELEASE_BUILD, cwd=source, env=env).returncode
        if status == 0 and release_action:
            release_action(source, env)
        return status


def configure_output():
    # Windows redirected streams otherwise use cp1252 and can crash while
    # printing Unicode test diagnostics, hiding the actual failing assertion.
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")


def main():
    configure_output()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--quick-worker", action="store_true", help=argparse.SUPPRESS)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--commit", help="Check an immutable exported commit, ignoring checkout edits")
    mode.add_argument("--push", action="store_true", help="Read outgoing refs from Git's pre-push hook")
    mode.add_argument("--integration", action="store_true",
                      help="Worker for .factory/validate.sh, which enforces the integration deadline")
    parser.add_argument("--scope", action="append", choices=SCOPES,
                         help="Explicit CI partition; default: syntax/contracts only (9s total)")
    parser.add_argument("--target", help="Native Rust target, as used by the CI matrix")
    args = parser.parse_args()
    if args.integration and (args.scope or args.target):
        parser.error("--integration cannot be combined with --scope or --target")
    scopes = args.scope or SCOPES
    env = check_environment()
    if not args.quick_worker and not args.scope and not args.target and not args.integration:
        return bounded_quick(sys.argv[1:])
    if args.integration:
        return run_integration(ROOT, env)
    if args.push:
        commits = push_commits(sys.stdin)
        if args.quick_worker:
            return max((check_commit(commit, None, None, env) for commit in commits), default=0)
        return max((check_commit(commit, scopes, args.target, env) for commit in commits), default=0)
    if args.commit:
        return check_commit(args.commit, None if args.quick_worker else scopes, args.target, env)
    if args.quick_worker:
        return run_quick(ROOT, env)
    return run_checks(ROOT, scopes, args.target, env)


if __name__ == "__main__":
    raise SystemExit(main())
