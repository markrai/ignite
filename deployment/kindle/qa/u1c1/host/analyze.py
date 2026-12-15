#!/usr/bin/env python3
"""analyze.py LOG... : parse cycle.sh output (TIMING / SNAP5 / CPUW lines) into per-launch tables."""
import re, sys, statistics as st
rows, snaps, cpu = [], {}, []
def kv(s): return dict(re.findall(r'(\w+)=("[^"]*"|\S+)', s))
for path in sys.argv[1:]:
    tag = None
    for l in open(path, errors='replace'):
        l = l.rstrip('\n')
        if l.startswith('TIMING '):
            d = kv(l); d = {k: v.strip('"') for k, v in d.items()}
            try:
                tr, cs, ui = float(d['t_req']), float(d['child_start']), int(d['ui_ready_ms'])
                d['req_ready_ms'] = round((cs - tr) * 1000 + ui)
                d['ignite_only_ms'] = d['req_ready_ms'] - int(d['ns_total_ms'])
                d['spawn_ms'] = round((float(d['host_start']) - tr) * 1000)
            except (KeyError, ValueError):
                pass
            rows.append(d)
        elif l.startswith('SNAP5 '):
            p = l.split(None, 2); t = p[1]; rest = p[2] if len(p) > 2 else ''
            s = snaps.setdefault(t, {'procs': []})
            m = re.match(r'(MemFree|MemAvailable|Cached|Shmem):\s+(\d+)', rest)
            if m: s[m.group(1)] = int(m.group(2))
            m = re.match(r'(\d+)\s+/dev/shm/(ignite-qa-\w+)', rest)
            if m: s['du_' + m.group(2)] = int(m.group(1))
            if rest.startswith('PROC'): s['procs'].append(kv(rest))
            if rest.startswith('SMAPS') and s['procs']:
                s['procs'][-1].update({'S_' + k.rstrip(':'): int(v) for k, v in re.findall(r'(\w+:) (\d+) kB', rest)})
            if rest.startswith('VmHWM'):
                s['procs'][-1].update({k: int(v) for k, v in re.findall(r'(\w+):\s+(\d+) kB', rest)})
        elif l.startswith('CPUW '):
            cpu.append(kv(l))
print('| tag | profile | verify | spawn ms | ns setup ms (precheck/mount/verify) | staging | child start→ui_ready ms | request→ready ms | Ignite-only ms |')
print('|---|---|---|---|---|---|---|---|---|')
for d in rows:
    print(f"| {d.get('tag')} | {d.get('profile')} | {d.get('verify')} | {d.get('spawn_ms')} | {d.get('ns_total_ms')} ({d.get('precheck_ms')}/{d.get('mount_ms')}/{d.get('verify_ms')}) | {d.get('staging','').strip() or '—'} | {d.get('ui_ready_ms')} | {d.get('req_ready_ms')} | {d.get('ignite_only_ms')} |")
def med(p, prefix, key):
    v = [d[key] for d in rows if d.get('profile') == p and d.get('tag', '').startswith(prefix) and key in d]
    return (st.median(v), v) if v else (None, v)
print()
for prefix in ('T2-',):
    for key in ('req_ready_ms', 'ignite_only_ms', 'ns_total_ms'):
        for p in ('baseline', 'candidate'):
            m, v = med(p, prefix, key)
            if v: v = [int(x) for x in v]
            print(f"MEDIAN {prefix}{p} {key} = {m} from {v}")
print()
print('| snapshot | MemAvailable | MemFree | Cached | Shmem | du runtime kB | du ram-logs kB | host RSS/HWM kB | child RSS/HWM kB | child Pss / PrivDirty+PrivClean |')
print('|---|---|---|---|---|---|---|---|---|---|')
for t, s in snaps.items():
    pr = s['procs']; h = pr[0] if pr else {}; c = pr[1] if len(pr) > 1 else {}
    print(f"| {t} | {s.get('MemAvailable')} | {s.get('MemFree')} | {s.get('Cached')} | {s.get('Shmem')} | {s.get('du_ignite-qa-runtime','—')} | {s.get('du_ignite-qa-logs','—')} | {h.get('VmRSS')}/{h.get('VmHWM')} | {c.get('VmRSS')}/{c.get('VmHWM')} | {c.get('S_Pss','—')}/{c.get('S_Private_Dirty','—')}+{c.get('S_Private_Clean','—')} |")
if cpu:
    print(); print('| window | host % | child % | Ignite % (one core) | system busy % |'); print('|---|---|---|---|---|')
    for c in cpu: print(f"| {c.get('tag')} | {c.get('host_pct')} | {c.get('child_pct')} | {c.get('ignite_pct')} | {c.get('system_busy_pct')} |")
