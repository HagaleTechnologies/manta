#!/usr/bin/env python3
"""Nightly fixed-corpus trend and advisory held-out comparison (MAN-676)."""
import argparse
import csv
from datetime import date, datetime, timedelta, timezone
import fcntl
import importlib.util
import json
import os
from pathlib import Path
import re
import sys
import tempfile

spec = importlib.util.spec_from_file_location('score_against_rbn', Path(__file__).with_name('score-against-rbn.py'))
scorer = importlib.util.module_from_spec(spec)
spec.loader.exec_module(scorer)
HEADER = ['build_date', 'commit', 'matched', 'false', 'inj_recall', 'inj_spotted', 'inj_total', 'heldout_matched', 'heldout_flag']
TITLE = '### Build progress (last 14 builds)\n\n'


class DataError(ValueError):
    pass


def require(ok, message):
    if not ok:
        raise DataError(message)


def read_json(path):
    with open(path, encoding='utf-8') as f:
        return json.load(f)


def utc(value):
    require(isinstance(value, str), f'invalid UTC time: {value!r}')
    dt = datetime.fromisoformat(value.replace('Z', '+00:00'))
    require(dt.tzinfo is not None and dt.utcoffset() == timedelta(0), f'invalid UTC time: {value}')
    return dt


def positive(value, name):
    require(type(value) in (int, float) and value > 0, f'invalid {name}: {value!r}')
    return value


def integer(value, name, minimum=0):
    require(type(value) is int and value >= minimum, f'invalid {name}: {value!r}')
    return value


def path_from(declaring, value):
    require(isinstance(value, str) and bool(value), f'invalid path in {declaring}')
    path = (Path(declaring).parent / value).resolve()
    require(path.is_file(), f'missing input: {path}')
    return path


def hours(start, duration):
    end = start + timedelta(seconds=duration)
    hour = start.replace(minute=0, second=0, microsecond=0)
    result = set()
    while hour < end:
        result.add(hour)
        hour += timedelta(hours=1)
    return result


def load_sets(path):
    obj = read_json(path)
    require(isinstance(obj, dict), f'invalid sets: {path}')
    fixed, held = obj.get('fixed'), obj.get('heldout')
    require(isinstance(fixed, list) and len(fixed) == 21, 'fixed set must have 21 slices')
    require(isinstance(held, list) and len(held) == 33, 'held-out set must have 33 slices')
    ids, fixed_hours, held_hours = set(), set(), set()
    for cohort, entries in [('fixed', fixed), ('heldout', held)]:
        for entry in entries:
            require(isinstance(entry, dict), f'invalid {cohort} slice')
            sid = entry.get('id')
            require(isinstance(sid, str) and sid and sid not in ids, f'duplicate or invalid slice id: {sid}')
            ids.add(sid)
            start = utc(entry.get('capture_start'))
            duration = positive(entry.get('duration_s'), f'{sid} duration_s')
            positive(entry.get('sample_rate_hz'), f'{sid} sample_rate_hz')
            path_from(path, entry.get('rbn_csv'))
            require(isinstance(entry.get('primary_receiver', ''), str), f'invalid primary_receiver for {sid}')
            require(isinstance(entry.get('peers', []), list), f'invalid peers for {sid}')
            for peer in entry.get('peers', []):
                require(isinstance(peer, dict), f'invalid peer for {sid}')
                path_from(path, peer.get('report'))
                utc(peer.get('capture_start'))
                positive(peer.get('sample_rate_hz'), f'{sid} peer rate')
            (fixed_hours if cohort == 'fixed' else held_hours).update(hours(start, duration))
    prior = obj.get('prior_used_hours')
    require(isinstance(prior, list), 'prior_used_hours must be a list')
    used = set()
    for value in prior:
        hour = utc(value)
        require(hour == hour.replace(minute=0, second=0, microsecond=0), f'not an hour start: {value}')
        used.add(hour)
    overlap = held_hours & (fixed_hours | used)
    if overlap:
        raise DataError(f'held-out capture hour overlaps prior use: {min(overlap).isoformat()}')
    integer(obj.get('inj_total'), 'inj_total', 1)
    return obj, ids


def load_run(path, ids, total):
    obj = read_json(path)
    require(isinstance(obj, dict), f'invalid run: {path}')
    day = obj.get('build_date')
    require(isinstance(day, str) and re.fullmatch(r'\d{4}-\d{2}-\d{2}', day), 'invalid build_date')
    date.fromisoformat(day)
    commit = obj.get('commit')
    require(isinstance(commit, str) and re.fullmatch(r'[0-9a-f]{12}', commit), 'commit must be 12 lowercase hex digits')
    reports = obj.get('reports')
    require(isinstance(reports, dict) and set(reports) == ids, 'reports must match frozen slice IDs exactly')
    resolved = {sid: path_from(path, report) for sid, report in reports.items()}
    require(len(set(resolved.values())) == len(resolved), 'primary report file reused')
    injected = obj.get('injected')
    require(isinstance(injected, dict), 'missing injected counts')
    spotted = integer(injected.get('spotted'), 'injected spotted')
    denominator = integer(injected.get('total'), 'injected total', 1)
    require(denominator == total and spotted <= denominator, 'injected counts differ from frozen cohort')
    return day, commit, resolved, spotted, denominator


def score(entries, reports, manifest):
    matched = false = 0
    for entry in entries:
        sid = entry['id']
        peers = [(str(path_from(manifest, p['report'])), utc(p['capture_start']), p['sample_rate_hz']) for p in entry.get('peers', [])]
        start = utc(entry['capture_start'])
        source = path_from(manifest, entry['rbn_csv'])
        # Use the same reference window for every build. A co-located receiver
        # cannot serve as independent evidence for its own decode.
        with source.open(newline='', encoding='utf-8') as f:
            reader = csv.DictReader(f)
            require(reader.fieldnames is not None and {'date', 'callsign'} <= set(reader.fieldnames), f'invalid RBN CSV: {source}')
            reference = [r for r in reader if start - timedelta(minutes=15) <=
                         datetime.strptime(r['date'], '%Y-%m-%d %H:%M:%S').replace(tzinfo=timezone.utc) <
                         start + timedelta(seconds=entry['duration_s'], minutes=15)
                         and r['callsign'].upper() != entry.get('primary_receiver', '').upper()]
            fields = reader.fieldnames
        try:
            with tempfile.NamedTemporaryFile('w', encoding='utf-8', newline='', suffix='.csv') as prepared:
                writer = csv.DictWriter(prepared, fieldnames=fields)
                writer.writeheader()
                writer.writerows(reference)
                prepared.flush()
                result = scorer.score_report(str(reports[sid]), prepared.name, start, entry['sample_rate_hz'], receiver_reports=peers)
        except Exception as exc:
            raise DataError(f'cannot score {sid}: {exc}') from exc
        matched += len(result['tp'])
        false += len(result['false_spots'])
    return matched, false


def read_rows(path):
    if not path.exists():
        return []
    with path.open(newline='', encoding='utf-8') as f:
        reader = csv.DictReader(f, delimiter='\t')
        require(reader.fieldnames == HEADER, f'invalid trend header: {path}')
        rows = list(reader)
    seen = set()
    for row in rows:
        require(None not in row and None not in row.values(), f'malformed trend row: {path}')
        require(re.fullmatch(r'[0-9a-f]{12}', row['commit']) and row['commit'] not in seen, f'invalid or duplicate commit in {path}')
        seen.add(row['commit'])
        require(re.fullmatch(r'\d{4}-\d{2}-\d{2}', row['build_date']), f'invalid build date in {path}')
        date.fromisoformat(row['build_date'])
        for key in ('matched', 'false', 'inj_spotted', 'inj_total', 'heldout_matched'):
            require(re.fullmatch(r'\d+', row[key]), f'invalid {key} in {path}')
            integer(int(row[key]), key)
        require(int(row['inj_total']) > 0 and int(row['inj_spotted']) <= int(row['inj_total']), f'invalid injection counts in {path}')
        require(row['inj_recall'] == f"{int(row['inj_spotted']) / int(row['inj_total']):.6f}", f'invalid recall in {path}')
        require(row['heldout_flag'] in ('baseline', 'below_trigger', 'flagged', 'ok'), f'invalid flag in {path}')
        require(0 <= float(row['inj_recall']) <= 1, f'invalid recall in {path}')
    require(not rows or rows[0]['build_date'] == '2026-12-16' and rows[0]['heldout_flag'] == 'baseline', 'missing December 16 baseline')
    require(not rows or int(rows[0]['matched']) > 0 and int(rows[0]['heldout_matched']) > 0, 'invalid baseline counts')
    require(len(rows) < 2 or rows[1]['build_date'] == '2026-12-18', 'missing December 18 build')
    require(all(a['build_date'] <= b['build_date'] for a, b in zip(rows, rows[1:])), 'out-of-order history')
    for i, row in enumerate(rows):
        require(int(row['inj_total']) == int(rows[0]['inj_total']), f'injection cohort changed in {path}')
        expected, _ = decision(rows[:i], int(row['matched']), int(row['heldout_matched']))
        require(row['heldout_flag'] == expected, f'invalid held-out decision in {path} at {row["commit"]}')
    return rows


def anchor(rows):
    return next((r for r in reversed(rows) if r['heldout_flag'] in ('baseline', 'ok')), None)


def decision(rows, matched, held):
    base = anchor(rows)
    if base is None:
        require(matched > 0 and held > 0, 'baseline must have positive matches on both sets')
        return 'baseline', None
    f, h = int(base['matched']), int(base['heldout_matched'])
    df, dh = matched - f, held - h
    if 100 * df < 5 * f:
        return 'below_trigger', base
    return ('flagged' if 2 * dh * f < df * h else 'ok'), base


def detail(row, base):
    f, h = int(base['matched']), int(base['heldout_matched'])
    fixed = 100 * (int(row['matched']) - f) / f
    held = 100 * (int(row['heldout_matched']) - h) / h
    return (f"Flagged {row['commit']} against {base['commit']}. Fixed gain {fixed:.2f}%. "
            f"Held-out gain {held:.2f}%. Required held-out gain {fixed / 2:.2f}%.")


def publish(path, rows):
    path.parent.mkdir(parents=True, exist_ok=True)
    name = None
    try:
        with tempfile.NamedTemporaryFile('w', encoding='utf-8', newline='', dir=path.parent, prefix='.trend-', delete=False) as f:
            name = f.name
            writer = csv.DictWriter(f, fieldnames=HEADER, delimiter='\t', lineterminator='\n')
            writer.writeheader()
            writer.writerows(rows)
            f.flush()
            os.fsync(f.fileno())
        os.replace(name, path)
    finally:
        if name and os.path.exists(name):
            os.unlink(name)


def nightly(args):
    if args.gate_result == 'failed':
        print('Skipped: build did not pass the gate.')
        return 0
    require(args.sets and args.run, 'passed gate requires --sets and --run')
    sets, ids = load_sets(args.sets)
    day, commit, reports, spotted, total = load_run(args.run, ids, sets['inj_total'])
    fixed, false = score(sets['fixed'], reports, args.sets)
    held, _ = score(sets['heldout'], reports, args.sets)
    trend = Path(args.trend)
    trend.parent.mkdir(parents=True, exist_ok=True)
    with open(str(trend) + '.lock', 'a+', encoding='utf-8') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        rows = read_rows(trend)
        require(not rows or total == int(rows[0]['inj_total']), 'injected cohort size changed; start a new trend')
        existing = next((r for r in rows if r['commit'] == commit), None)
        if existing:
            require(existing['build_date'] == day, 'commit already recorded with a different date')
            print(f'Already recorded: {commit}.')
            return 0
        require((not rows and day == '2026-12-16') or (rows and day >= rows[-1]['build_date']), 'build date out of order')
        require(not rows or len(rows) != 1 or day == '2026-12-18', 'December 18 build required next')
        flag, base = decision(rows, fixed, held)
        row = dict(zip(HEADER, [day, commit, str(fixed), str(false), f'{spotted / total:.6f}', str(spotted), str(total), str(held), flag]))
        publish(trend, rows + [row])
    print(f'Recorded {day} {commit} (21 fixed slices, 33 held-out slices).')
    if flag == 'flagged':
        print(detail(row, base))
    return 0


def render(rows):
    if not rows:
        return TITLE + 'No builds recorded yet.\n'
    out = [TITLE, '| Build date (UTC) | Commit | Matched | Change | False | Injected recall | Held-out matched | Held-out check |\n',
           '| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |\n']
    flags = []
    for i, row in list(enumerate(rows))[-14:]:
        previous = rows[i - 1] if i else None
        delta = '—' if previous is None else f"{int(row['matched']) - int(previous['matched']):+d}"
        status = {'baseline': 'Baseline', 'below_trigger': 'Below trigger', 'flagged': 'Flagged', 'ok': 'OK'}[row['heldout_flag']]
        out.append(f"| {row['build_date']} | {row['commit']} | {row['matched']} | {delta} | {row['false']} | {100 * float(row['inj_recall']):.2f}% ({row['inj_spotted']}/{row['inj_total']}) | {row['heldout_matched']} | {status} |\n")
        if status == 'Flagged':
            base = anchor(rows[:i])
            flags.append(detail(row, base))
    if flags:
        out.append('\n' + '\n'.join(flags) + '\n')
    return ''.join(out)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest='command', required=True)
    night = sub.add_parser('nightly')
    night.add_argument('--gate-result', choices=('passed', 'failed'), required=True)
    night.add_argument('--sets')
    night.add_argument('--run')
    for command in (night, sub.add_parser('trend')):
        command.add_argument('--trend', default='bench/trend.tsv')
    args = parser.parse_args()
    try:
        if args.command == 'nightly':
            return nightly(args)
        try:
            rows = read_rows(Path(args.trend))
        except (ValueError, OSError, TypeError) as exc:
            print(TITLE + 'Build progress unavailable. See the nightly job log.')
            print(f'progress-trend: {exc}', file=sys.stderr)
            return 2
        print(render(rows), end='')
        return 0
    except (ValueError, OSError, TypeError, KeyError) as exc:
        print(f'progress-trend: {exc}', file=sys.stderr)
        return 2


if __name__ == '__main__':
    sys.exit(main())
