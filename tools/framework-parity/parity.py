"""Nightly headless Lua startup coverage, not an installation ranking.

Start with the call-bearing entries in fivem-corpus.json. Omit qb-hud and
qbx_hud (unclear licenses) and include esx_menu_dialog and esx_menu_list
from that same ESX revision. sources.txt lists repo, full SHA and resources.
Run from the checkout root on Linux after building the release CLI.
"""
import json
import os
import re
import shutil
import subprocess
import tempfile
import tomllib
from dataclasses import dataclass
from pathlib import Path

# Ubuntu 24.04, linux/amd64, matching the hosted build runner.
IMAGE = "ubuntu@sha256:2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a"
CLI = Path("target/release/americasm-cli").resolve()


@dataclass(frozen=True)
class Source:
    repo: str
    sha: str
    names: list[str]


def source(line: str) -> Source:
    repo, sha, *names = line.split()
    if not (re.fullmatch(r"[\w-]+/[\w-]+", repo)
            and re.fullmatch(r"[0-9a-f]{40}", sha)
            and names and all(re.fullmatch(r"[\w-]+", n) for n in names)):
        raise ValueError("invalid pinned source")
    return Source(repo, sha, names)


def sources() -> list[Source]:
    lines = Path(__file__).with_name("sources.txt").read_text().splitlines()
    result = [source(line) for line in lines]
    names = [name for item in result for name in item.names]
    if len(names) != 50 or len(set(names)) != 50:
        raise ValueError("expected 50 distinct resources")
    return result


def fetch(item: Source, dest: Path) -> None:
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot") if k in os.environ}
    env.update({
        "GIT_TERMINAL_PROMPT": "0",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
    })

    def git(*args: str) -> str:
        return subprocess.check_output(
            ["git", "-C", str(dest), *args], timeout=90, stderr=subprocess.PIPE,
            env=env,
            text=True,
        ).strip()

    dest.mkdir()
    git("init", "-q")
    git("fetch", "-q", "--depth=1", "--no-tags",
        f"https://github.com/{item.repo}.git", item.sha)
    if git("rev-parse", "FETCH_HEAD") != item.sha:
        raise ValueError("unexpected revision")
    git("-c", "core.hooksPath=" + os.devnull, "checkout", "-q", "--detach", item.sha)
    if any(p.is_symlink() for p in dest.rglob("*")):
        raise ValueError("linked files in source")


def has_lua(root: Path) -> bool:
    with (root / "resource.toml").open("rb") as file:
        manifest = tomllib.load(file)
    resource = manifest["resource"]
    if resource["name"] != root.name or resource.get("runtime", "lua") != "lua":
        return False
    return any(
        script.endswith(".lua") and not script.startswith("americasm_")
        and (root / script).resolve().is_relative_to(root.resolve())
        and (root / script).is_file() and (root / script).stat().st_size
        for side in ("shared", "server", "client")
        for script in manifest["scripts"].get(side, [])
    )


def stage(src: Path, target: Path) -> None:
    if not (src / "fxmanifest.lua").is_file() or (src / "resource.toml").exists():
        raise ValueError("expected original fxmanifest")
    shutil.copytree(src, target, ignore=shutil.ignore_patterns(".git"))
    # Give the converter write access to this resource copy alone.
    subprocess.run(import_command(target), check=True,
                   timeout=75, capture_output=True)
    if not has_lua(target):
        raise ValueError("no converted Lua entry point")


def sandbox(user: str) -> list[str]:
    return [
        "docker", "run", "--rm", "--pull=never", "--platform=linux/amd64",
        "--network=none", "--cap-drop=ALL", "--security-opt=no-new-privileges",
        "--user=" + user, "--read-only", "--memory=1g", "--pids-limit=64",
        "-v", f"{CLI}:/cli:ro",
    ]


def import_command(target: Path) -> list[str]:
    container_target = f"/import/{target.name}"
    return sandbox(f"{os.getuid()}:{os.getgid()}") + [
        "-v", f"{target.resolve()}:{container_target}:rw",
        IMAGE, "timeout", "-k", "5", "45", "/cli", "import-fivem", container_target,
    ]


def boot_command(pool: Path, name: str) -> list[str]:
    return sandbox("65534:65534") + [
        "--workdir=/pool", "-v", f"{Path('resources').resolve()}:/resources:ro",
        "-v", f"{pool}:/pool:ro", IMAGE, "timeout", "-k", "5", "45",
        "/cli", "test", f"/pool/{name}", "--resources-dir", "/resources",
        "--profile", "10",
    ]


def check_receipt(name: str, output: str) -> None:
    match = re.fullmatch(
        rf"PASS: '{re.escape(name)}' \(\d+ test file\(s\), ([1-9]\d*) ticks, "
        r"loaded=\[([^\]]+)\], leaks=0/0\)",
        output.strip().splitlines()[-1] if output.strip() else "",
    )
    if not match or name not in match.group(2).split(", ") or int(match.group(1)) < 10:
        raise ValueError("missing successful boot receipt")


def boot(pool: Path, name: str) -> None:
    result = subprocess.run(boot_command(pool, name), capture_output=True,
                            timeout=75, text=True, errors="replace", check=True)
    check_receipt(name, result.stdout)


def run_boots(pool: Path, names: list[str]) -> dict[str, str]:
    results = {}
    for name in names:
        try:
            boot(pool, name)
            results[name] = "passed"
        except subprocess.TimeoutExpired:
            results[name] = "timeout"
        except subprocess.CalledProcessError as err:
            # Never forward untrusted output or workflow commands to Actions.
            if err.returncode in (124, 137):
                results[name] = "timeout or killed"
            elif err.returncode in (125, 126, 127):
                results[name] = "container error"
            elif "missing dependency" in err.stderr:
                results[name] = "missing dependency"
            elif "conflict preflight" in err.stderr:
                results[name] = "conflict preflight"
            elif "failed to resolve imports" in err.stderr:
                results[name] = "unresolved import"
            elif "failed to load target resource" in err.stderr and "index.html" in err.stderr:
                results[name] = "missing UI build"
            elif "game natives are not available here" in err.stderr:
                results[name] = "requires game native"
            elif "client local event error" in err.stderr:
                results[name] = "client event error"
            elif "load_resource" in err.stderr:
                results[name] = "Lua load failed"
            else:
                results[name] = "harness failed"
        except ValueError:
            results[name] = "invalid receipt"
        print(f"{name} | {results[name]}", flush=True)
    return results


def run(root: Path) -> dict[str, str]:
    pool = root / "pool"
    pool.mkdir()
    results: dict[str, str] = {}
    ready = []
    for item in sources():
        checkout = root / item.repo.split("/")[1]
        try:
            fetch(item, checkout)
        except (OSError, ValueError, subprocess.SubprocessError):
            results.update(dict.fromkeys(item.names, "source unavailable or rejected"))
            continue
        for name in item.names:
            src = checkout if name == checkout.name else checkout / "[core]" / name
            try:
                stage(src, pool / name)
                ready.append(name)
            except (OSError, ValueError, KeyError, subprocess.SubprocessError) as err:
                if isinstance(err, subprocess.CalledProcessError) and (
                    b"invalid import '@es_extended/client/modules/wrapper.lua'" in err.stderr
                ):
                    results[name] = "ESX wrapper import failed"
                else:
                    results[name] = "import failed or no Lua"
                if (pool / name).exists():
                    (pool / name).rename(root / ("rejected-" + name))
    results.update(run_boots(pool, ready))
    return results


def baseline() -> dict[str, str]:
    # Windows debug CLI, 0364174c. Update after verified improvements only.
    # Known failures still run every night and never count as successful boots.
    return json.loads(Path(__file__).with_name("baseline.json").read_text())


def regressions(actual: dict[str, str], expected: dict[str, str]) -> set[str]:
    return {name for name in actual.keys() | expected.keys()
            if name not in expected or actual.get(name) not in ("passed", expected[name])}


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        outcomes = run(Path(temp))
    passed = sum(state == "passed" for state in outcomes.values())
    expected = baseline()
    changed = regressions(outcomes, expected)
    lines = [
        f"## FiveM Lua startup — {passed}/50 passed",
        "Headless client and server smoke checks. No gameplay, UI or database qualification.",
        f"{len(changed)} new or changed failures against the pinned baseline.",
        "", "| Resource | Result | Baseline |", "|---|---|---|",
        *(f"| {name} | {state} | {expected.get(name, 'unknown')} |"
          for name, state in sorted(outcomes.items())),
    ]
    summary = "\n".join(lines)
    print(summary)
    if "GITHUB_STEP_SUMMARY" in os.environ:
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as file:
            print(summary, file=file)
    raise SystemExit(1 if changed else 0)
