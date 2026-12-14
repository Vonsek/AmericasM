#!/usr/bin/env python3
"""Samples everything about a running AmericasM server once a second until it is stopped.

Writes into --out:
  proc.csv       server process: CPU %, per-thread top CPU, RSS, threads, open files, context switches
  system.csv     whole machine: CPU %, load, memory, UDP counters (drops!), network bytes/packets
  cores.csv      busy % of every CPU core every 5 s
  threads.csv    CPU % per server thread (fanout workers, Lua, main loop) every 5 s
  api/*.jsonl    Admin API snapshots every 5 s (/v1/status, /v1/resmon, /v1/onesync, /v1/anticheat)
  metrics/*.prom Prometheus /metrics text every 15 s
  events.log     server start/exit, missing process, API failures

Only the Python standard library. Linux only (/proc).
"""
import argparse
import json
import os
import signal
import sys
import time
import urllib.request

HZ = os.sysconf("SC_CLK_TCK")
STOP = False


def on_signal(*_):
    global STOP
    STOP = True


def read(path, default=""):
    try:
        with open(path) as f:
            return f.read()
    except OSError:
        return default


def proc_times(pid):
    s = read(f"/proc/{pid}/stat")
    if not s:
        return None
    rest = s[s.rfind(")") + 2:].split()
    utime, stime = int(rest[11]), int(rest[12])
    threads = int(rest[17])
    return utime + stime, threads


def proc_status(pid):
    out = {}
    for line in read(f"/proc/{pid}/status").splitlines():
        k, _, v = line.partition(":")
        out[k] = v.strip()
    return out


def thread_times(pid):
    res = {}
    base = f"/proc/{pid}/task"
    try:
        tids = os.listdir(base)
    except OSError:
        return res
    for tid in tids:
        s = read(f"{base}/{tid}/stat")
        if not s:
            continue
        name = s[s.find("(") + 1:s.rfind(")")]
        rest = s[s.rfind(")") + 2:].split()
        res[tid] = (name, int(rest[11]) + int(rest[12]))
    return res


def cpu_total():
    parts = read("/proc/stat").splitlines()[0].split()[1:]
    vals = [int(x) for x in parts]
    idle = vals[3] + vals[4]
    return sum(vals), idle


def per_core():
    out = {}
    for line in read("/proc/stat").splitlines()[1:]:
        if not line.startswith("cpu"):
            break
        f = line.split()
        vals = [int(x) for x in f[1:]]
        out[f[0]] = (sum(vals), vals[3] + vals[4])
    return out


def snmp_udp():
    lines = [l for l in read("/proc/net/snmp").splitlines() if l.startswith("Udp:")]
    if len(lines) < 2:
        return {}
    keys, vals = lines[0].split()[1:], lines[1].split()[1:]
    return dict(zip(keys, (int(v) for v in vals)))


def net_dev(loopback=False):
    """Totals over real interfaces, or only `lo` (bots on this machine talk to the server there)."""
    rx = tx = rxp = txp = rxd = txd = 0
    for line in read("/proc/net/dev").splitlines()[2:]:
        name, _, data = line.partition(":")
        f = data.split()
        if len(f) < 16 or (name.strip() == "lo") != loopback:
            continue
        rx += int(f[0]); rxp += int(f[1]); rxd += int(f[3])
        tx += int(f[8]); txp += int(f[9]); txd += int(f[11])
    return rx, tx, rxp, txp, rxd, txd


def meminfo():
    m = {}
    for line in read("/proc/meminfo").splitlines():
        k, _, v = line.partition(":")
        m[k] = int(v.split()[0]) if v.split() else 0
    return m


def api_get(base, token, path, timeout=3):
    req = urllib.request.Request(base + path, headers={"Authorization": f"Bearer {token}"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return r.read().decode("utf-8", "replace")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--pidfile", required=True, help="file holding the server pid (re-read every second, survives restarts)")
    ap.add_argument("--out", required=True)
    ap.add_argument("--api", default="http://127.0.0.1:30123")
    ap.add_argument("--token-file", default="")
    args = ap.parse_args()
    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)
    os.makedirs(os.path.join(args.out, "api"), exist_ok=True)
    os.makedirs(os.path.join(args.out, "metrics"), exist_ok=True)
    token = read(args.token_file).strip() if args.token_file else ""

    pf = open(os.path.join(args.out, "proc.csv"), "a", buffering=1)
    sf = open(os.path.join(args.out, "system.csv"), "a", buffering=1)
    tf = open(os.path.join(args.out, "threads.csv"), "a", buffering=1)
    cf = open(os.path.join(args.out, "cores.csv"), "a", buffering=1)
    ef = open(os.path.join(args.out, "events.log"), "a", buffering=1)
    if pf.tell() == 0:
        pf.write("ts,pid,cpu_pct,threads,rss_mb,vm_hwm_mb,open_fds,vol_ctx_sw,invol_ctx_sw\n")
    if sf.tell() == 0:
        sf.write("ts,cpu_pct,load1,mem_used_mb,mem_avail_mb,udp_in_dgrams,udp_out_dgrams,udp_in_errors,udp_rcvbuf_errors,udp_sndbuf_errors,udp_no_ports,net_rx_mbit,net_tx_mbit,net_rx_pps,net_tx_pps,net_rx_drop,net_tx_drop,lo_mbit,lo_pps\n")
    if cf.tell() == 0:
        cf.write("ts,core,busy_pct\n")
    if tf.tell() == 0:
        tf.write("ts,tid,name,cpu_pct\n")

    def ev(msg):
        ef.write(f"{time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())} {msg}\n")

    last_pid = None
    last_p = None
    last_cpu = cpu_total()
    last_cores = per_core()
    last_udp = snmp_udp()
    last_net = net_dev()
    last_lo = net_dev(True)
    last_thr = {}
    last_thr_t = time.monotonic()
    last_t = time.monotonic()
    tick = 0
    while not STOP:
        time.sleep(max(0.0, 1.0 - (time.monotonic() - last_t)))
        now = time.monotonic()
        dt = max(now - last_t, 1e-3)
        last_t = now
        tick += 1
        ts = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        try:
            pid = int(read(args.pidfile).strip() or 0)
        except ValueError:
            pid = 0
        if pid != last_pid:
            ev(f"server pid {last_pid} -> {pid}")
            last_pid, last_p, last_thr = pid, None, {}
        pt = proc_times(pid) if pid else None
        if pid and pt is None:
            ev(f"server pid {pid} is gone")
            last_pid = None
        if pt:
            st = proc_status(pid)
            cpu = 0.0 if last_p is None else (pt[0] - last_p) / HZ / dt * 100.0
            last_p = pt[0]
            try:
                fds = len(os.listdir(f"/proc/{pid}/fd"))
            except OSError:
                fds = -1
            kb = lambda k: int(st.get(k, "0 kB").split()[0]) / 1024.0
            pf.write(f"{ts},{pid},{cpu:.1f},{pt[1]},{kb('VmRSS'):.1f},{kb('VmHWM'):.1f},{fds},{st.get('voluntary_ctxt_switches', 0)},{st.get('nonvoluntary_ctxt_switches', 0)}\n")
            if tick % 5 == 0:
                tt = thread_times(pid)
                tdt = max(now - last_thr_t, 1e-3)
                for tid, (name, t) in tt.items():
                    if tid in last_thr:
                        pct = (t - last_thr[tid][1]) / HZ / tdt * 100.0
                        if pct >= 0.5:
                            tf.write(f"{ts},{tid},{name},{pct:.1f}\n")
                last_thr, last_thr_t = tt, now
        if tick % 5 == 0:
            pc = per_core()
            for core, (tot, idle) in pc.items():
                if core in last_cores:
                    dt_, di_ = tot - last_cores[core][0], idle - last_cores[core][1]
                    if dt_ > 0:
                        cf.write(f"{ts},{core},{(1 - di_ / dt_) * 100:.0f}\n")
            last_cores = pc
        c = cpu_total()
        dtot, didle = c[0] - last_cpu[0], c[1] - last_cpu[1]
        last_cpu = c
        sys_cpu = 0.0 if dtot <= 0 else (1.0 - didle / dtot) * 100.0
        u = snmp_udp()
        d = {k: u.get(k, 0) - last_udp.get(k, 0) for k in u}
        last_udp = u
        n = net_dev()
        nd = [b - a for a, b in zip(last_net, n)]
        last_net = n
        lo = net_dev(True)
        lod = [b - a for a, b in zip(last_lo, lo)]
        last_lo = lo
        m = meminfo()
        load1 = read("/proc/loadavg").split()[0] if read("/proc/loadavg") else "0"
        sf.write(
            f"{ts},{sys_cpu:.1f},{load1},{(m.get('MemTotal', 0) - m.get('MemAvailable', 0)) / 1024:.0f},{m.get('MemAvailable', 0) / 1024:.0f},"
            f"{d.get('InDatagrams', 0)},{d.get('OutDatagrams', 0)},{d.get('InErrors', 0)},{d.get('RcvbufErrors', 0)},{d.get('SndbufErrors', 0)},{d.get('NoPorts', 0)},"
            f"{nd[0] * 8 / 1e6 / dt:.2f},{nd[1] * 8 / 1e6 / dt:.2f},{nd[2] / dt:.0f},{nd[3] / dt:.0f},{nd[4]},{nd[5]},{lod[0] * 8 / 1e6 / dt:.2f},{lod[2] / dt:.0f}\n"
        )
        if token and pt and tick % 5 == 0:
            for path, name in (("/v1/status", "status"), ("/v1/resmon", "resmon"), ("/v1/onesync", "onesync"), ("/v1/anticheat", "anticheat")):
                try:
                    body = api_get(args.api, token, path)
                    with open(os.path.join(args.out, "api", f"{name}.jsonl"), "a") as f:
                        f.write(json.dumps({"ts": ts, "body": body}) + "\n")
                except Exception as e:  # noqa: BLE001 - keep sampling whatever fails
                    ev(f"api {path} failed: {e}")
        if token and pt and tick % 15 == 0:
            try:
                body = api_get(args.api, token, "/metrics")
                with open(os.path.join(args.out, "metrics", f"{ts.replace(':', '')}.prom"), "w") as f:
                    f.write(body)
            except Exception as e:  # noqa: BLE001
                ev(f"api /metrics failed: {e}")
    ev("monitor stopped")


if __name__ == "__main__":
    sys.exit(main())
