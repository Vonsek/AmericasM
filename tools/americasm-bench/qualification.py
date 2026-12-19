#!/usr/bin/env python3
"""Offline qualification summary for an existing tools/loadtest/vps/run.sh recording.

Usage: python tools/americasm-bench/qualification.py RUN_DIRECTORY [--output FILE]

Outputs JSON from archived evidence only. No game, server or synthetic workload is
started. The qualified simulated-stage size is a conservative evidence threshold,
not the server's hard player limit or a real-player capacity claim. Missing data
produces null metrics or explicit blockers. The existing detailed load-test report
remains the source for per-resource costs, visibility and visual delay.
"""

import argparse
import csv
from dataclasses import dataclass
from datetime import datetime
import json
import math
from pathlib import Path
import re
from typing import Optional


MAX_SAFE_INT = 2**53 - 1


@dataclass(frozen=True)
class Stage:
    name: str
    requested: int
    start: float
    end: float
    exit_code: int


def timestamp(value: str) -> float:
    if not isinstance(value, str):
        raise ValueError('Timestamp must be a string')
    parsed = datetime.fromisoformat(value.replace('Z', '+00:00'))
    if parsed.tzinfo is None:
        raise ValueError(f'Timestamp lacks timezone: {value}')
    return parsed.timestamp()


def read_text_checked(path: Path) -> tuple[Optional[str], bool]:
    try:
        return path.read_text(encoding='utf-8-sig'), True
    except FileNotFoundError:
        return None, True
    except (OSError, UnicodeError):
        return None, False


def read_text(path: Path) -> Optional[str]:
    return read_text_checked(path)[0]


def number(value: object) -> Optional[float]:
    if type(value) not in (int, float):
        return None
    if not math.isfinite(value) or value < 0 or value > MAX_SAFE_INT:
        return None
    return 0.0 if value == 0 else float(value)


def count(value: object) -> Optional[int]:
    return value if type(value) is int and 0 <= value <= MAX_SAFE_INT else None


def mapping(value: object) -> dict[str, object]:
    return value if isinstance(value, dict) else {}


def read_stages(run: Path) -> tuple[list[Stage], bool]:
    marks = read_text(run / 'stages' / 'marks.txt')
    if marks is None:
        return [], False
    pending: dict[str, tuple[float, int]] = {}
    complete: list[Stage] = []
    known: set[str] = set()
    valid = True
    for line in marks.splitlines():
        match = re.fullmatch(r'(\S+) (start|end) ([A-Za-z0-9_-]+) (players|rc)=(-?\d+)', line)
        if not match:
            valid = False
            continue
        raw_ts, kind, name, key, quantity = match.groups()
        try:
            at, value = timestamp(raw_ts), int(quantity)
        except ValueError:
            valid = False
            continue
        if (kind == 'start' and key == 'players' and 0 < value <= MAX_SAFE_INT
                and name not in known and not pending):
            if complete and at < complete[-1].end:
                valid = False
            known.add(name)
            pending[name] = (at, value)
        elif kind == 'end' and key == 'rc' and name in pending:
            start, requested = pending.pop(name)
            if at > start:
                complete.append(Stage(name, requested, start, at, value))
            else:
                valid = False
        else:
            valid = False
    return complete, valid and not pending and bool(complete)


def proc_samples(run: Path) -> list[tuple[float, int]]:
    path = run / 'monitor' / 'proc.csv'
    if not path.exists():
        return []
    out: list[tuple[float, int]] = []
    try:
        with path.open(encoding='utf-8-sig', newline='') as source:
            for row in csv.DictReader(source):
                if None in row:
                    return []
                at, pid = timestamp(row['ts']), int(row['pid'])
                if pid <= 0:
                    return []
                out.append((at, pid))
    except (OSError, UnicodeError, csv.Error, KeyError, TypeError, ValueError):
        # Malformed or unreadable records make continuity unverifiable.
        return []
    return sorted(out)


def tick_samples(run: Path) -> list[tuple[float, dict[str, object]]]:
    raw, ok = read_text_checked(run / 'monitor' / 'api' / 'resmon.jsonl')
    if not ok:
        return []
    out: list[tuple[float, dict[str, object]]] = []
    for line in (raw or '').splitlines():
        try:
            row = json.loads(line)
            if not isinstance(row, dict) or not isinstance(row.get('body'), str):
                return []
            data = json.loads(row['body'])
            if not isinstance(data, dict):
                return []
            out.append((timestamp(row['ts']), data))
        except (ValueError, KeyError, TypeError):
            return []
    return sorted(out, key=lambda row: row[0])


def covered(stage: Stage, times: list[float], max_gap_s: float) -> bool:
    return (len(times) >= 2 and times[-1] > times[0]
            and times[0] - stage.start <= max_gap_s
            and stage.end - times[-1] <= max_gap_s
            and all(b - a <= max_gap_s for a, b in zip(times, times[1:])))


def crash_events(run: Path) -> tuple[list[float], bool]:
    raw, ok = read_text_checked(run / 'crashes.txt')
    if not ok:
        return [], False
    events: list[float] = []
    for line in (raw or '').splitlines():
        match = re.fullmatch(r'start #\d+ exit=-?\d+ at (\S+) stage=[A-Za-z0-9_-]+(?: \(.*\))?', line)
        if not match:
            return events, False
        try:
            events.append(timestamp(match.group(1)))
        except ValueError:
            return events, False
    # Cross-check runner log count so an omitted crash ledger cannot establish health.
    log = read_text(run / 'run.log')
    return events, log is not None and log.count('!!! SERVER CRASHED (') == len(events)


def ping(summary: dict[str, object], key: str) -> tuple[Optional[float], Optional[int]]:
    dist = mapping(summary.get(key))
    n = count(dist.get('n'))
    if n is None:
        return None, None
    if n == 0:
        return None, 0
    p95 = number(dist.get('p95'))
    return (p95, n) if p95 is not None else (None, None)


def report_stage(run: Path, stage: Stage, processes: list[tuple[float, int]],
                 ticks: list[tuple[float, dict[str, object]]], crashes: list[float],
                 complete_run: bool, crash_log_ok: bool,
                 configured_cap: Optional[int]) -> dict[str, object]:
    raw = read_text(run / 'stages' / stage.name / 'summary.json')
    try:
        summary = mapping(json.loads(raw)) if raw is not None else {}
    except ValueError:
        summary = {}
    peak = count(summary.get('peak_online'))
    ending = count(summary.get('online_at_end'))
    rtt, rtt_n = ping(summary, 'rtt_ms')
    added_rtt, added_n = ping(summary, 'added_rtt_ms')
    proc = [(at, pid) for at, pid in processes if stage.start <= at <= stage.end]
    snapshots = [(at, data) for at, data in ticks if stage.start <= at <= stage.end]
    values = [number(data.get('tick_p99_us')) for _, data in snapshots]
    maximum = max(values) / 1000 if values and all(v is not None and v > 0 for v in values) else None
    rates = [count(data.get('tick_rate_hz')) for _, data in snapshots]
    budget = 1000 / rates[0] if rates and rates[0] and len(set(rates)) == 1 else None
    misses = [count(data.get('tick_deadline_misses')) for _, data in snapshots]
    misses_delta = None
    if (len(misses) >= 2 and all(v is not None for v in misses)
            and all(a <= b for a, b in zip(misses, misses[1:]))):
        misses_delta = misses[-1] - misses[0]
    crash_count = sum(stage.start <= at <= stage.end for at in crashes)
    process_ok = (covered(stage, [at for at, _ in proc], 3)
                  and len({pid for _, pid in proc}) == 1)
    normal = not stage.name.startswith('chaos')
    clean = (normal and complete_run and crash_log_ok and crash_count == 0
             and stage.exit_code == 0 and process_ok)
    hours = (proc[-1][0] - proc[0][0]) / 3600 if clean else None
    blockers: list[str] = []
    if not clean:
        blockers.append('normal completed crash-free process observation missing')
    if configured_cap is None or stage.requested > configured_cap:
        blockers.append('configured player cap missing or exceeded')
    if count(summary.get('players')) != stage.requested or peak != stage.requested or ending != stage.requested:
        blockers.append('requested population not confirmed at peak and end')
    if count(summary.get('join_failures')) != 0 or count(summary.get('unexpected_disconnects')) != 0:
        blockers.append('join/disconnect evidence missing or failures recorded')
    overloaded = summary.get('generator_overloaded')
    if overloaded is not False:
        blockers.append('generator overloaded' if overloaded is True else 'generator health unknown')
    if rtt is None or added_rtt is None or added_rtt >= 50:
        blockers.append('RTT evidence missing or server-added p95 at least 50 ms')
    if (maximum is None or budget is None or maximum >= budget or misses_delta != 0
            or not covered(stage, [at for at, _ in snapshots], 10)):
        blockers.append('tick coverage, budget or deadlines failed qualification')
    return {
        'stage': stage.name, 'requested_players': stage.requested, 'peak_online': peak,
        'online_at_end': ending, 'normal_stage': normal, 'exit_code': stage.exit_code,
        'stage_elapsed_seconds': stage.end - stage.start, 'process_samples': len(proc),
        'crash_events_in_stage': crash_count if crash_log_ok else None,
        'observed_crash_free_hours': hours, 'tick_samples': len(snapshots),
        'tick_budget_ms': budget, 'tick_p99_ms_max': maximum,
        'sampled_tick_deadline_misses_increase': misses_delta,
        'rtt_p95_ms': rtt, 'rtt_samples': rtt_n, 'added_rtt_p95_ms': added_rtt,
        'added_rtt_samples': added_n, 'qualification_blockers': blockers,
        'qualified_simulated_stage': not blockers,
    }


def report_run(run: Path) -> dict[str, object]:
    if not run.is_dir():
        raise FileNotFoundError(f'No load-test directory: {run}')
    env = read_text(run / 'environment.txt') or ''
    cap = re.search(r'^caps: .*\bmax-players=(\d+)\s*$', env, re.MULTILINE)
    configured_cap = count(int(cap.group(1))) if cap else None
    revision = re.search(r'^git: \S+ ([0-9a-f]{40})\s*$', env, re.MULTILINE)
    net = re.search(r'^run: .*?\bnet=(\S+)', env, re.MULTILINE)
    stages, marks_ok = read_stages(run)
    runner = read_text(run / 'run.log') or ''
    complete = marks_ok and bool(re.search(r'^\d\d:\d\d:\d\d summarising$', runner, re.MULTILINE))
    processes = proc_samples(run)
    ticks = tick_samples(run)
    crashes, crash_log_ok = crash_events(run)
    rows = [report_stage(run, stage, processes, ticks, crashes, complete, crash_log_ok, configured_cap)
            for stage in stages]
    return {
        'schema': 'americasm.loadtest.qualification/1',
        'scope': 'Archived simulated-client server load test; not a real-player or gameplay test',
        'recorded_git_sha': revision.group(1) if revision else None,
        'network_profile': net.group(1) if net else None,
        'configured_player_cap': configured_cap, 'run_finished_sampling': complete,
        'crash_ledger_consistent': crash_log_ok,
        'largest_qualified_simulated_stage': max((row['requested_players'] for row in rows
                                                  if row['qualified_simulated_stage']), default=None),
        'longest_observed_crash_free_hours': max((row['observed_crash_free_hours'] for row in rows
                                                 if row['observed_crash_free_hours'] is not None), default=None),
        'qualification_method': 'Normal completed stage; same PID, process samples <=3s apart; crash ledger matches runner; requested count at peak and end; no failed joins/drops; generator healthy; sampled tick p99 below configured tick budget, <=10s sample gaps, no observed deadline counter increase; RTT samples and added RTT p95 <50ms.',
        'limitations': 'Crash-free hours are the longest sampled single-stage interval, excluding gaps and chaos. Tick p99 is the maximum sampled rolling p99, not a pooled percentile. This report does not qualify engine rendering or player-visible sync.',
        'stages': rows,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('run', type=Path)
    parser.add_argument('--output', type=Path, help='JSON report file (defaults to stdout)')
    args = parser.parse_args()
    result = json.dumps(report_run(args.run), indent=2, allow_nan=False) + '\n'
    if args.output is None:
        print(result, end='')
    else:
        args.output.write_text(result, encoding='utf-8')


if __name__ == '__main__':
    main()
