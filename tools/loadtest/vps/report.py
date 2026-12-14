#!/usr/bin/env python3
"""Turns a run.sh results folder into report.md + report.html (charts) + stages.csv.

    python3 report.py <run folder> [<run folder> ...]

Only the Python standard library. Safe to re-run; it only reads the run folder and writes the
three report files into it.
"""
import csv
import html
import json
import os
import re
import sys
from collections import Counter, defaultdict
from datetime import datetime, timezone

ANSI = re.compile(r"\x1b\[[0-9;]*m")
LOG_LINE = re.compile(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)\S*\s+(WARN|ERROR)\s+(.*)$")


def ts(s):
    return datetime.strptime(s[:19], "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc).timestamp()


def read_csv(path):
    if not os.path.exists(path):
        return []
    with open(path, newline="") as f:
        return list(csv.DictReader(f))


def fnum(v, default=0.0):
    try:
        return float(v)
    except (TypeError, ValueError):
        return default


def stage_windows(run):
    marks = os.path.join(run, "stages", "marks.txt")
    starts, out = {}, []
    if not os.path.exists(marks):
        return out
    for line in open(marks):
        parts = line.split()
        if len(parts) < 3:
            continue
        t, kind, label = ts(parts[0]), parts[1], parts[2]
        if kind == "start":
            players = int(parts[3].split("=")[1]) if len(parts) > 3 else 0
            starts[label] = (t, players)
        elif kind == "end" and label in starts:
            out.append((label, starts[label][1], starts[label][0], t))
    return out


def in_window(rows, a, b):
    return [r for r in rows if "ts" in r and a <= ts(r["ts"]) <= b]


def jsonl(path):
    rows = []
    if os.path.exists(path):
        for line in open(path):
            try:
                o = json.loads(line)
                o["data"] = json.loads(o["body"])
                rows.append(o)
            except (ValueError, KeyError):
                pass
    return rows


def server_log_issues(run, a, b):
    """WARN/ERROR lines in [a, b], grouped by message (numbers and ids collapsed)."""
    c = Counter()
    sample = {}
    srv = os.path.join(run, "server")
    for name in sorted(os.listdir(srv)) if os.path.isdir(srv) else []:
        if not (name.startswith("server-") and name.endswith(".log")):
            continue
        for raw in open(os.path.join(srv, name), errors="replace"):
            line = ANSI.sub("", raw).strip()
            m = LOG_LINE.match(line)
            if not m:
                if "panicked" in line or "SIGSEGV" in line or "stack backtrace" in line:
                    c["CRASH " + line[:160]] += 1
                continue
            t = ts(m.group(1))
            if not (a <= t <= b):
                continue
            msg = m.group(3)
            # Message text comes before the first key=value field.
            text = re.split(r"\s\w+=", " " + msg, maxsplit=1)[0].strip() or msg[:80]
            key = f"{m.group(2)} {text[:140]}"
            c[key] += 1
            sample.setdefault(key, msg[:400])
    return c, sample


def summarise(run):
    proc = read_csv(os.path.join(run, "monitor", "proc.csv"))
    system = read_csv(os.path.join(run, "monitor", "system.csv"))
    resmon = jsonl(os.path.join(run, "monitor", "api", "resmon.jsonl"))
    stages = []
    for label, players, a, b in stage_windows(run):
        d = os.path.join(run, "stages", label)
        s = {"run": os.path.basename(run.rstrip("/")), "stage": label, "players": players}
        try:
            s["swarm"] = json.load(open(os.path.join(d, "summary.json")))
        except (OSError, ValueError):
            s["swarm"] = {}
        p = in_window(proc, a, b)
        cpu = [fnum(r["cpu_pct"]) for r in p]
        s["server_cpu_avg_pct"] = sum(cpu) / len(cpu) if cpu else 0
        s["server_cpu_max_pct"] = max(cpu) if cpu else 0
        s["server_rss_max_mb"] = max((fnum(r["rss_mb"]) for r in p), default=0)
        s["server_threads_max"] = max((int(fnum(r["threads"])) for r in p), default=0)
        sy = in_window(system, a, b)
        s["udp_rcvbuf_errors"] = sum(int(fnum(r["udp_rcvbuf_errors"])) for r in sy)
        s["udp_in_errors"] = sum(int(fnum(r["udp_in_errors"])) for r in sy)
        s["udp_sndbuf_errors"] = sum(int(fnum(r["udp_sndbuf_errors"])) for r in sy)
        s["lo_mbit_avg"] = sum(fnum(r.get("lo_mbit")) for r in sy) / len(sy) if sy else 0
        s["net_tx_mbit_avg"] = sum(fnum(r["net_tx_mbit"]) for r in sy) / len(sy) if sy else 0
        s["machine_cpu_max_pct"] = max((fnum(r["cpu_pct"]) for r in sy), default=0)
        rm = [r["data"] for r in resmon if a <= ts(r["ts"]) <= b]
        s["tick_ema_ms_avg"] = sum(x.get("tick_ema_us", 0) for x in rm) / len(rm) / 1000 if rm else 0
        s["tick_p99_ms_max"] = max((x.get("tick_p99_us", 0) for x in rm), default=0) / 1000
        # Counter; a server restart resets it, so add up only the increases.
        misses = [x.get("tick_deadline_misses", 0) for x in rm]
        s["tick_deadline_misses"] = sum(max(0, b2 - a2) for a2, b2 in zip(misses, misses[1:]))
        res = defaultdict(lambda: {"p99_us": 0, "peak_us": 0, "warnings": 0, "quarantined": False, "throttled_ticks": 0})
        for x in rm:
            for r in x.get("resources", []):
                e = res[r["name"]]
                e["p99_us"] = max(e["p99_us"], r.get("p99_us", 0))
                e["peak_us"] = max(e["peak_us"], r.get("peak_us", 0))
                e["warnings"] = max(e["warnings"], r.get("warnings", 0))
                e["throttled_ticks"] = max(e["throttled_ticks"], r.get("throttled_ticks", 0))
                e["quarantined"] = e["quarantined"] or r.get("quarantined", False) or r.get("status") != "running"
        s["resources"] = dict(res)
        s["issues"], s["issue_samples"] = server_log_issues(run, a, b)
        s["timeline"] = read_csv(os.path.join(d, "timeline.csv"))
        stages.append(s)
    return stages


# ----------------------------------------------------------------------------------------------
# Tiny SVG charts
# ----------------------------------------------------------------------------------------------

COLORS = ["#2563eb", "#dc2626", "#16a34a", "#d97706", "#7c3aed", "#0891b2"]


def svg_chart(title, xs, series, xlabel, ylabel, w=560, h=260):
    pad_l, pad_r, pad_t, pad_b = 56, 16, 30, 40
    allx = [x for x in xs]
    ally = [y for _, ys in series for y in ys if y is not None]
    if not allx or not ally:
        return f"<p><i>{html.escape(title)}: no data</i></p>"
    x0, x1 = min(allx), max(allx)
    y0, y1 = 0, max(ally) * 1.1 or 1
    if x1 == x0:
        x1 = x0 + 1
    sx = lambda x: pad_l + (x - x0) / (x1 - x0) * (w - pad_l - pad_r)
    sy = lambda y: h - pad_b - (y - y0) / (y1 - y0) * (h - pad_t - pad_b)
    out = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" font-family="sans-serif" font-size="11">',
           f'<text x="{w / 2}" y="16" text-anchor="middle" font-size="13" font-weight="bold">{html.escape(title)}</text>']
    for i in range(5):
        yv = y0 + (y1 - y0) * i / 4
        out.append(f'<line x1="{pad_l}" x2="{w - pad_r}" y1="{sy(yv):.1f}" y2="{sy(yv):.1f}" stroke="#e5e7eb"/>')
        out.append(f'<text x="{pad_l - 4}" y="{sy(yv) + 4:.1f}" text-anchor="end">{yv:.4g}</text>')
    ticks = sorted(set(allx)) if len(set(allx)) <= 12 else [x0 + (x1 - x0) * i / 6 for i in range(7)]
    for xv in ticks:
        out.append(f'<text x="{sx(xv):.1f}" y="{h - pad_b + 14}" text-anchor="middle">{xv:.4g}</text>')
    out.append(f'<text x="{w / 2}" y="{h - 6}" text-anchor="middle">{html.escape(xlabel)}</text>')
    out.append(f'<text x="12" y="{h / 2}" text-anchor="middle" transform="rotate(-90 12 {h / 2})">{html.escape(ylabel)}</text>')
    for i, (name, ys) in enumerate(series):
        col = COLORS[i % len(COLORS)]
        pts = [(sx(x), sy(y)) for x, y in zip(xs, ys) if y is not None]
        if pts:
            out.append(f'<polyline fill="none" stroke="{col}" stroke-width="2" points="{" ".join(f"{a:.1f},{b:.1f}" for a, b in pts)}"/>')
            if len(pts) <= 12:
                out += [f'<circle cx="{a:.1f}" cy="{b:.1f}" r="3" fill="{col}"/>' for a, b in pts]
        out.append(f'<text x="{pad_l + 8 + i * 150}" y="{pad_t + 4}" fill="{col}">{html.escape(name)}</text>')
    out.append("</svg>")
    return "".join(out)


def g(s, *path, default=None):
    cur = s
    for k in path:
        if not isinstance(cur, dict) or k not in cur:
            return default
        cur = cur[k]
    return cur


def main(runs):
    for run in runs:
        stages = summarise(run)
        if not stages:
            print(f"{run}: no finished stages yet")
            continue
        normal = [s for s in stages if not s["stage"].startswith("chaos")]
        crashes = open(os.path.join(run, "crashes.txt")).read() if os.path.exists(os.path.join(run, "crashes.txt")) else ""
        chaos_events = open(os.path.join(run, "chaos", "events.txt")).read() if os.path.exists(os.path.join(run, "chaos", "events.txt")) else ""
        env = open(os.path.join(run, "environment.txt")).read() if os.path.exists(os.path.join(run, "environment.txt")) else ""

        # stages.csv: one flat row per stage for spreadsheets / later comparison.
        cols = ["run", "stage", "players", "peak_online", "join_failures", "unexpected_disconnects",
                "server_cpu_avg_pct", "server_cpu_max_pct", "server_rss_max_mb", "server_threads_max",
                "tick_ema_ms_avg", "tick_p99_ms_max", "tick_deadline_misses", "rtt_p95", "added_rtt_p50", "added_rtt_p95",
                "added_rtt_p99", "visual_delay_p50", "visual_delay_p95", "hitches_per_min_per_peer", "snaps_back",
                "near_visible_pct", "avg_peers_seen", "rx_kbps_per_player", "lo_mbit_avg", "udp_rcvbuf_errors",
                "udp_in_errors", "force_teleports", "generator_overloaded"]
        with open(os.path.join(run, "stages.csv"), "w", newline="") as f:
            wr = csv.writer(f)
            wr.writerow(cols)
            for s in stages:
                sw = s["swarm"]
                wr.writerow([s["run"], s["stage"], s["players"], sw.get("peak_online"), sw.get("join_failures"),
                             sw.get("unexpected_disconnects"), f'{s["server_cpu_avg_pct"]:.1f}', f'{s["server_cpu_max_pct"]:.1f}',
                             f'{s["server_rss_max_mb"]:.0f}', s["server_threads_max"], f'{s["tick_ema_ms_avg"]:.2f}',
                             f'{s["tick_p99_ms_max"]:.2f}', s["tick_deadline_misses"], g(sw, "rtt_ms", "p95"),
                             g(sw, "added_rtt_ms", "p50"), g(sw, "added_rtt_ms", "p95"), g(sw, "added_rtt_ms", "p99"),
                             g(sw, "visual_delay_ms", "p50"), g(sw, "visual_delay_ms", "p95"), sw.get("hitches_per_min_per_peer"),
                             sw.get("snaps_back"), sw.get("near_visible_pct"), sw.get("avg_peers_seen"), sw.get("avg_rx_kbps"),
                             f'{s["lo_mbit_avg"]:.1f}', s["udp_rcvbuf_errors"], s["udp_in_errors"], sw.get("force_teleports"),
                             sw.get("generator_overloaded")])

        # report.md
        md = [f"# AmericasM load test report: {os.path.basename(run.rstrip('/'))}", "", "```", env.strip(), "```", ""]
        md += ["## Stages", "",
               "| stage | players | online peak | server CPU avg/max % (100 = 1 core) | RSS MB | tick avg / p99 ms | deadline misses | server-added RTT p95 ms | others seen behind p95 ms | hitches/min/peer | snaps | near visible % | kbit/s per player | UDP buffer drops |",
               "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
        for s in stages:
            sw = s["swarm"]
            md.append(f'| {s["stage"]} | {s["players"]} | {sw.get("peak_online", "?")} | {s["server_cpu_avg_pct"]:.0f} / {s["server_cpu_max_pct"]:.0f} | {s["server_rss_max_mb"]:.0f} | '
                      f'{s["tick_ema_ms_avg"]:.1f} / {s["tick_p99_ms_max"]:.1f} | {s["tick_deadline_misses"]} | {g(sw, "added_rtt_ms", "p95", default="?")} | '
                      f'{g(sw, "visual_delay_ms", "p95", default="?")} | {sw.get("hitches_per_min_per_peer", "?")} | {sw.get("snaps_back", "?")} | '
                      f'{sw.get("near_visible_pct", "?")} | {sw.get("avg_rx_kbps", "?")} | {s["udp_rcvbuf_errors"] + s["udp_in_errors"]} |')
        md += ["", "## Crashes", "", "```", crashes.strip() or "none", "```", ""]
        if chaos_events:
            md += ["## Chaos events (script side)", "", "```", chaos_events.strip(), "```", ""]
        for s in stages:
            md += [f"## {s['stage']}: problems and server log", ""]
            for p in s["swarm"].get("problems", []):
                md.append(f"- player-visible: {p}")
            bad = {k: v for k, v in s["resources"].items() if v["quarantined"] or v["warnings"] or v["p99_us"] > 500}
            for name, v in sorted(bad.items(), key=lambda kv: -kv[1]["p99_us"]):
                md.append(f"- Lua `{name}`: p99 {v['p99_us']} us, peak {v['peak_us']} us, warnings {v['warnings']}, throttled {v['throttled_ticks']}, {'QUARANTINED/STOPPED' if v['quarantined'] else 'running'}")
            for reason, n in sorted(s["swarm"].get("disconnect_reasons", {}).items(), key=lambda kv: -kv[1]):
                md.append(f"- disconnect x{n}: {reason}")
            for reason, n in sorted(s["swarm"].get("join_fail_reasons", {}).items(), key=lambda kv: -kv[1]):
                md.append(f"- join failure x{n}: {reason}")
            if s["issues"]:
                md += ["", "| count | server WARN/ERROR | example |", "|---|---|---|"]
                for k, n in s["issues"].most_common(25):
                    md.append(f"| {n} | {k.replace('|', '/')} | `{s['issue_samples'].get(k, '').replace('|', '/')[:200]}` |")
            md.append("")
        open(os.path.join(run, "report.md"), "w").write("\n".join(md) + "\n")

        # report.html with charts.
        xs = [s["players"] for s in normal]
        charts = [
            svg_chart("Server CPU (100% = one core)", xs, [("avg", [s["server_cpu_avg_pct"] for s in normal]), ("max", [s["server_cpu_max_pct"] for s in normal])], "players", "%"),
            svg_chart("Server tick time", xs, [("avg ms", [s["tick_ema_ms_avg"] for s in normal]), ("p99 ms", [s["tick_p99_ms_max"] for s in normal])], "players", "ms (budget 40 ms @25 Hz)"),
            svg_chart("Server memory", xs, [("RSS MB", [s["server_rss_max_mb"] for s in normal])], "players", "MB"),
            svg_chart("Lag the server adds (round trip)", xs, [("p50", [g(s["swarm"], "added_rtt_ms", "p50") for s in normal]), ("p95", [g(s["swarm"], "added_rtt_ms", "p95") for s in normal]), ("p99", [g(s["swarm"], "added_rtt_ms", "p99") for s in normal])], "players", "ms"),
            svg_chart("How far in the past players see others", xs, [("p50", [g(s["swarm"], "visual_delay_ms", "p50") for s in normal]), ("p95", [g(s["swarm"], "visual_delay_ms", "p95") for s in normal])], "players", "ms"),
            svg_chart("Stutter", xs, [("hitches/min/peer", [s["swarm"].get("hitches_per_min_per_peer") for s in normal])], "players", "hitches"),
            svg_chart("Download per player", xs, [("kbit/s", [s["swarm"].get("avg_rx_kbps") for s in normal])], "players", "kbit/s"),
            svg_chart("Peers streamed per player", xs, [("peers", [s["swarm"].get("avg_peers_seen") for s in normal])], "players", "peers"),
        ]
        for s in stages:
            tl = s["timeline"]
            if not tl:
                continue
            t = [fnum(r["t_s"]) for r in tl]
            events = [f'{r["t_s"]}s {r["event"]}' for r in tl if r.get("event")]
            charts.append(svg_chart(f"{s['stage']}: players online over time", t, [("online", [fnum(r["online"]) for r in tl]), ("drops", [fnum(r["drops"]) for r in tl])], "seconds", "players"))
            charts.append(svg_chart(f"{s['stage']}: lag over time" + (" | " + ", ".join(events) if events else ""), t, [("server-added RTT p95", [fnum(r["added_rtt_p95"]) for r in tl]), ("seen-behind p95", [fnum(r["visual_delay_p95"]) for r in tl]), ("load-gen lag ms", [fnum(r["gen_lag_ms"]) for r in tl])], "seconds", "ms", w=900))
        page = ["<!DOCTYPE html><html><head><meta charset='utf-8'><title>AmericasM load test</title>",
                "<style>body{font-family:sans-serif;margin:24px;max-width:1900px}svg{border:1px solid #ddd;margin:6px;background:#fff}table{border-collapse:collapse;font-size:12px}td,th{border:1px solid #ccc;padding:3px 6px}</style></head><body>",
                f"<h1>AmericasM load test: {html.escape(os.path.basename(run.rstrip('/')))}</h1><pre>{html.escape(env)}</pre>",
                "<h2>Crashes</h2><pre>" + html.escape(crashes.strip() or "none") + "</pre>",
                "<div>" + "".join(charts) + "</div>",
                "<h2>Details</h2><p>See report.md, stages.csv and the raw files in this folder.</p></body></html>"]
        open(os.path.join(run, "report.html"), "w").write("\n".join(page))
        print("\n".join(md[: 8 + len(stages) + 4]))
        print(f"\nwrote {run}/report.md, report.html, stages.csv")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(2)
    main(sys.argv[1:])
