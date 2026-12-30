"""Fixture contract for MAN-676 nightly progress and digest."""
import csv
import argparse
from datetime import datetime, timezone
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'scripts/progress-trend.py'
spec = importlib.util.spec_from_file_location('progress_trend', SCRIPT)
trend = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trend)


class ProgressTrendTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.manifest = self.root / 'sets.json'
        self.packet = self.root / 'run.json'
        self.tsv = self.root / 'bench/trend.tsv'
        self.csv = self.root / 'truth.csv'
        with self.csv.open('w', newline='') as f:
            writer = csv.writer(f)
            writer.writerow(['callsign', 'de_pfx', 'de_cont', 'freq', 'band', 'dx', 'dx_pfx', 'dx_cont', 'mode', 'db', 'date', 'speed', 'tx_mode'])
            writer.writerow(['K5TR', '', '', '7021.0', '40m', 'N4RV', '', '', 'CQ', '20', '2026-12-16 00:00:00', '33', 'CW'])
        self.slices = []
        reports = {}
        for i in range(54):
            sid = f's{i:02d}'
            # Two distinct days keep fixed and held-out hours disjoint.
            day = '16' if i < 21 else '19'
            hour = (i if i < 21 else i - 21) % 24
            start = f'2026-12-{day}T{hour:02d}:00:00Z'
            entry = dict(id=sid, capture_start=start, duration_s=600, sample_rate_hz=48000, rbn_csv='truth.csv')
            self.slices.append(entry)
            report = self.root / f'{sid}.json'
            report.write_text(json.dumps({'spots': []}))
            reports[sid] = report.name
        self.sets = dict(fixed=self.slices[:21], heldout=self.slices[21:], prior_used_hours=[], inj_total=40)
        self.run = dict(build_date='2026-12-16', commit='111111111111', reports=reports, injected=dict(spotted=10, total=40))
        self.save()

    def save(self):
        self.manifest.write_text(json.dumps(self.sets))
        self.packet.write_text(json.dumps(self.run))

    def call(self, command='nightly', gate='passed'):
        args = [sys.executable, str(SCRIPT), command, '--trend', str(self.tsv)]
        if command == 'nightly':
            args += ['--gate-result', gate, '--sets', str(self.manifest), '--run', str(self.packet)]
        return subprocess.run(args, text=True, capture_output=True, cwd=self.root)

    def rows(self):
        with self.tsv.open(newline='') as f:
            return list(csv.DictReader(f, delimiter='\t'))

    def set_spots(self, sid, spots):
        def spot(call, frequency=7021000):
            return dict(dxCall=call, frequency=frequency, sampleTs=0, snr=10, decodeConfidence=0.9, spotType='cq')
        (self.root / f'{sid}.json').write_text(json.dumps({'spots': [spot(*s) if isinstance(s, tuple) else spot(s) for s in spots]}))

    def record(self, day, commit, fixed=1, held=1):
        self.run['build_date'], self.run['commit'] = day, commit
        self.set_spots('s00', ['N4RV'] * fixed)
        self.set_spots('s21', ['N4RV'] * held)
        # Create one matching truth row at each capture time.
        with self.csv.open('w', newline='') as f:
            w = csv.writer(f)
            w.writerow(['callsign', 'de_pfx', 'de_cont', 'freq', 'band', 'dx', 'dx_pfx', 'dx_cont', 'mode', 'db', 'date', 'speed', 'tx_mode'])
            for daycode in ('16', '19'):
                w.writerow(['K5TR', '', '', '7021.0', '40m', 'N4RV', '', '', 'CQ', '20', f'2026-12-{daycode} 00:00:00', '33', 'CW'])
        self.save()
        return self.call()

    def start_next_build(self):
        # A valid 12-16 baseline plus a 12-18 packet that would record, so a
        # rejection can only come from the rule each case breaks.
        self.assertEqual(self.record('2026-12-16', '111111111111').returncode, 0)
        self.run['build_date'], self.run['commit'] = '2026-12-18', '222222222222'

    def assert_rejected(self, message):
        self.save()
        result = self.call()
        self.assertEqual(result.returncode, 2, result.stdout)
        self.assertIn(message, result.stderr)
        self.assertEqual(len(self.rows()), 1)

    def assert_recorded(self):
        self.save()
        result = self.call()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.rows()), 2)

    def test_nightly_totals_use_hourly_grade_counts(self):
        self.set_spots('s00', ['N4RV', 'W1AW', 'K2NEAR', 'K2PEER'])
        self.set_spots('s21', ['N4RV'])
        peer = self.root / 'peer.json'
        peer.write_text(json.dumps({'spots': [dict(dxCall='K2PEER', frequency=7021000, sampleTs=0,
                                                    snr=10, decodeConfidence=.9, spotType='cq')]}))
        self.slices[0]['peers'] = [dict(report='peer.json', capture_start='2026-12-16T00:00:00Z', sample_rate_hz=48000)]
        with self.csv.open('w', newline='') as f:
            w = csv.writer(f)
            w.writerow(['callsign', 'de_pfx', 'de_cont', 'freq', 'band', 'dx', 'dx_pfx', 'dx_cont', 'mode', 'db', 'date', 'speed', 'tx_mode'])
            for call, when in [('N4RV', '00:00:00'), ('K2NEAR', '00:05:00')]:
                w.writerow(['K5TR', '', '', '7021.0', '40m', call, '', '', 'CQ', '20', f'2026-12-16 {when}', '33', 'CW'])
            w.writerow(['K5TR', '', '', '7021.0', '40m', 'N4RV', '', '', 'CQ', '20', '2026-12-19 00:00:00', '33', 'CW'])
        self.save()
        result = self.call()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.rows()[0]['matched'], '1')
        self.assertEqual(self.rows()[0]['false'], '1')
        evidence = trend.scorer.score_report(
            str(self.root / 's00.json'), str(self.csv),
            datetime(2026, 12, 16, tzinfo=timezone.utc), 48000,
            receiver_reports=[(str(peer), datetime(2026, 12, 16, tzinfo=timezone.utc), 48000)])
        self.assertEqual([len(evidence[k]) for k in ('tp', 'false_spots', 'rbn_near', 'corroborated_not_in_rbn')], [1, 1, 1, 1])

    def test_trend_matched_stays_strict_between_rbn_reports(self):
        # MAN-731: K2BRK is spotted at 00:05:00, 300 s from K5TR's two reports of it on
        # 7021.0 kHz. The hourly grade's bracket pass credits it; the trend does not.
        with self.csv.open('w', newline='') as f:
            w = csv.writer(f)
            w.writerow(['callsign', 'de_pfx', 'de_cont', 'freq', 'band', 'dx', 'dx_pfx', 'dx_cont', 'mode', 'db', 'date', 'speed', 'tx_mode'])
            for call, when in [('N4RV', '00:00:00'), ('K2BRK', '00:00:00'), ('K2BRK', '00:10:00')]:
                w.writerow(['K5TR', '', '', '7021.0', '40m', call, '', '', 'CQ', '20', f'2026-12-16 {when}', '33', 'CW'])
            w.writerow(['K5TR', '', '', '7021.0', '40m', 'N4RV', '', '', 'CQ', '20', '2026-12-19 00:00:00', '33', 'CW'])
        self.set_spots('s21', ['N4RV'])
        spots = [dict(dxCall='N4RV', frequency=7021000, sampleTs=0, snr=10, decodeConfidence=0.9, spotType='cq'),
                 dict(dxCall='K2BRK', frequency=7021000, sampleTs=300 * 48000, snr=10, decodeConfidence=0.9, spotType='cq')]
        (self.root / 's00.json').write_text(json.dumps({'spots': spots}))
        self.save()
        graded = trend.scorer.score_report(str(self.root / 's00.json'), str(self.csv),
                                           datetime(2026, 12, 16, tzinfo=timezone.utc), 48000)
        self.assertEqual([s['callsign'] for s in graded['tp']], ['N4RV', 'K2BRK'])
        self.assertEqual([s['callsign'] for s in graded['bracketed']], ['K2BRK'])
        result = self.call()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.rows()[0]['matched'], '1')
        self.assertEqual(self.rows()[0]['false'], '0')
        result = self.compare('--slices', 's00', f'--arm=a={self.root}', f'--arm=b={self.root}')
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in ('a', 'b'):
            row = next(line.split() for line in result.stdout.splitlines() if line.split()[:1] == [name])
            self.assertEqual((int(row[2]), int(row[3])), (1, 0))

    def test_injection_recall_preserves_counts(self):
        self.assertEqual(self.record('2026-12-16', '111111111111').returncode, 0)
        self.assertEqual((self.rows()[0]['inj_spotted'], self.rows()[0]['inj_total'], self.rows()[0]['inj_recall']), ('10', '40', '0.250000'))
        for bad in ({'spotted': True, 'total': 40}, {'spotted': 41, 'total': 40}, {'spotted': 1, 'total': 39}, {'total': 40}):
            self.run['injected'] = bad
            self.save()
            self.assertEqual(self.call().returncode, 2)
        self.run['build_date'], self.run['commit'] = '2026-12-18', '222222222222'
        self.run['injected'] = {'spotted': 11, 'total': 41}
        self.sets['inj_total'] = 41
        self.save()
        self.assertEqual(self.call().returncode, 2)
        self.assertEqual(len(self.rows()), 1)

    def test_reference_excludes_primary_receiver_uploads(self):
        self.set_spots('s00', ['N4RV'])
        entry = self.slices[0]
        reports = {'s00': self.root / 's00.json'}
        self.assertEqual(trend.score([entry], reports, self.manifest), (1, 0))
        entry['primary_receiver'] = 'K5TR'
        self.assertEqual(trend.score([entry], reports, self.manifest), (0, 1))

    def test_backfill_then_nightly_is_idempotent(self):
        for day, commit in [('2026-12-16', '111111111111'), ('2026-12-18', '222222222222'), ('2026-12-22', '333333333333'), ('2026-12-22', '444444444444')]:
            self.assertEqual(self.record(day, commit).returncode, 0)
        self.assertIn('Already recorded', self.record('2026-12-16', '111111111111').stdout)
        self.assertEqual(len(self.rows()), 4)

    def test_failed_gate_skips_inputs(self):
        self.manifest.unlink()
        self.packet.unlink()
        r = self.call(gate='failed')
        self.assertEqual((r.returncode, r.stdout), (0, 'Skipped: build did not pass the gate.\n'))
        self.assertFalse(self.tsv.exists())

    def test_concurrent_append_keeps_each_commit_once(self):
        self.assertEqual(self.record('2026-12-16', '111111111111').returncode, 0)
        self.run['build_date'], self.run['commit'] = '2026-12-18', '222222222222'
        self.save()
        results = []
        threads = [threading.Thread(target=lambda: results.append(self.call())) for _ in range(3)]
        for t in threads: t.start()
        for t in threads: t.join()
        self.assertTrue(all(r.returncode == 0 for r in results))
        self.assertEqual(len(self.rows()), 2)

    def test_failed_score_leaves_history_intact(self):
        self.assertEqual(self.record('2026-12-16', '111111111111').returncode, 0)
        before = self.tsv.read_bytes()
        self.run['commit'] = '222222222222'
        self.run['reports']['s00'] = 'missing.json'
        self.save()
        self.assertEqual(self.call().returncode, 2)
        self.assertEqual(self.tsv.read_bytes(), before)
        self.tsv.write_text('malformed\n')
        self.run['reports']['s00'] = 's00.json'
        self.save()
        self.assertEqual(self.call().returncode, 2)
        self.assertEqual(self.tsv.read_text(), 'malformed\n')
        self.tsv.unlink()
        with mock.patch.object(trend.os, 'replace', side_effect=OSError('publish failed')):
            with self.assertRaisesRegex(OSError, 'publish failed'):
                trend.publish(self.tsv, [dict(zip(trend.HEADER, ['2026-12-16', '111111111111', '1', '0', '0.250000', '10', '40', '1', 'baseline']))])
        self.assertFalse(self.tsv.exists())
        self.assertFalse(list(self.tsv.parent.glob('.trend-*')))

    def test_threshold_and_half_gain_boundaries(self):
        baseline = [dict(zip(trend.HEADER, ['2026-12-16', '111111111111', '200', '4', '.25', '10', '40', '400', 'baseline']))]
        self.assertEqual(trend.decision(baseline, 209, 400)[0], 'below_trigger')
        self.assertEqual(trend.decision(baseline, 210, 409)[0], 'flagged')
        self.assertEqual(trend.decision(baseline, 210, 410)[0], 'ok')
        self.assertEqual(trend.decision(baseline, 210, 399)[0], 'flagged')
        args = argparse.Namespace(gate_result='passed', sets=str(self.manifest), run=str(self.packet), trend=str(self.tsv))
        with mock.patch.object(trend, 'score', side_effect=[(200, 4), (400, 0)]):
            self.assertEqual(trend.nightly(args), 0)
        self.run['build_date'], self.run['commit'] = '2026-12-18', '222222222222'
        self.save()
        with mock.patch.object(trend, 'score', side_effect=[(210, 5), (409, 0)]) as scoring:
            self.assertEqual(trend.nightly(args), 0)
            self.assertEqual(scoring.call_count, 2)
        self.assertEqual(self.rows()[-1]['heldout_flag'], 'flagged')

    def test_anchor_advances_only_on_successful_check(self):
        rows = [dict(zip(trend.HEADER, ['2026-12-16', '111111111111', '200', '4', '.25', '10', '40', '400', 'baseline']))]
        self.assertEqual(trend.decision(rows, 206, 405)[0], 'below_trigger')
        rows.append(dict(rows[0], matched='206', heldout_matched='405', heldout_flag='below_trigger'))
        self.assertEqual(trend.decision(rows, 210, 410)[0], 'ok')
        rows.append(dict(rows[0], matched='210', heldout_matched='410', heldout_flag='ok'))
        self.assertEqual(trend.anchor(rows), rows[-1])

    def test_heldout_overlap_rejected_before_scoring(self):
        self.start_next_build()
        overlap = 'held-out capture hour overlaps prior use: '
        for start in ('2026-12-16T00:59:00Z', '2026-12-16T00:00:00Z'):
            self.slices[21]['capture_start'] = start
            self.assert_rejected(overlap + '2026-12-16T00:00:00+00:00')
        # The fixed slice crosses midnight, and a differently named receiver
        # on the same UTC hour is still a reused capture hour.
        self.slices[0]['capture_start'] = '2026-12-16T23:59:00Z'
        self.slices[21]['capture_start'] = '2026-12-17T00:00:00Z'
        self.assert_rejected(overlap + '2026-12-17T00:00:00+00:00')
        self.slices[0]['capture_start'] = '2026-12-16T00:00:00Z'
        self.slices[21]['capture_start'] = '2026-12-19T00:00:00Z'
        self.sets['prior_used_hours'] = ['2026-12-19T00:00:00Z']
        self.assert_rejected(overlap + '2026-12-19T00:00:00+00:00')
        self.sets['prior_used_hours'] = []
        self.assert_recorded()

    def test_nightly_requires_complete_frozen_sets(self):
        self.start_next_build()
        last = self.sets['heldout'].pop()
        self.run['reports'].pop(last['id'])
        self.assert_rejected('held-out set must have 33 slices')
        self.sets['heldout'].append(dict(self.sets['heldout'][0]))
        self.assert_rejected('duplicate or invalid slice id: s21')
        # Missing report, then an extra one.
        self.sets['heldout'][-1] = last
        self.assert_rejected('reports must match frozen slice IDs exactly')
        self.run['reports'][last['id']] = f"{last['id']}.json"
        self.run['reports']['extra'] = f"{last['id']}.json"
        self.assert_rejected('reports must match frozen slice IDs exactly')
        del self.run['reports']['extra']
        self.assert_recorded()

    def test_digest_shows_last_fourteen_builds(self):
        rows = []
        for i in range(16):
            flag = 'baseline' if i == 0 else 'flagged' if i in (1, 15) else 'below_trigger'
            rows.append(dict(zip(trend.HEADER, ['2026-12-%02d' % (16 + i // 4), f'{i+1:012x}', str(200 + i), '4', '.250000', '10', '40', str(400 + i), flag])))
        text = trend.render(rows)
        self.assertEqual(text.count('| 2026-12-'), 14)
        self.assertIn('| 2026-12-16 | 000000000003 | 202 | +1 |', text)
        self.assertIn('| Flagged |', text)
        self.assertIn('Flagged 000000000010 against 000000000001.', text)
        self.assertNotIn('Flagged 000000000002 against', text)

    def test_digest_empty_and_unavailable_states(self):
        self.assertIn('No builds recorded yet.', self.call('trend').stdout)
        self.tsv.parent.mkdir()
        self.tsv.write_text('broken\n')
        result = self.call('trend')
        self.assertEqual(result.returncode, 2)
        self.assertIn('unavailable', result.stdout)
        self.assertIn('invalid trend header', result.stderr)

    def test_bench_job_contract_end_to_end(self):
        self.assertEqual(self.record('2026-12-16', '111111111111').returncode, 0)
        result = self.call('trend')
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('25.00% (10/40)', result.stdout)
        self.manifest.unlink()
        self.packet.unlink()
        self.assertEqual(self.call('trend').returncode, 0)


    # MAN-755: `compare` scores several arms on chosen slices.
    RBN_HEADER = ['callsign', 'de_pfx', 'de_cont', 'freq', 'band', 'dx', 'dx_pfx', 'dx_cont', 'mode', 'db', 'date', 'speed', 'tx_mode']

    def write_truth(self, rows):
        with self.csv.open('w', newline='') as f:
            w = csv.writer(f)
            w.writerow(self.RBN_HEADER)
            for call, khz, when in rows:
                w.writerow(['K5TR', '', '', khz, '40m', call, '', '', 'CQ', '20', when, '33', 'CW'])

    def write_arm(self, name, spots_by_sid, without=None):
        def spot(call, frequency=7021000):
            return dict(dxCall=call, frequency=frequency, sampleTs=0, snr=10, decodeConfidence=0.9, spotType='cq')
        folder = self.root / 'ladder' / name
        folder.mkdir(parents=True)
        for sid, spots in spots_by_sid.items():
            report = {'spots': [spot(*s) if isinstance(s, tuple) else spot(s) for s in spots]}
            if without is not None:
                report['without'] = without
            (folder / f'{sid}.json').write_text(json.dumps(report))
        return folder

    def compare(self, *extra, sets=None):
        args = [sys.executable, str(SCRIPT), 'compare', '--sets', str(sets or self.manifest), *extra]
        return subprocess.run(args, text=True, capture_output=True, cwd=self.root)

    def ladder(self):
        self.write_truth([('N4RV', '7021.0', '2026-12-19 00:00:00'), ('K1ABC', '7025.0', '2026-12-19 01:00:00')])
        k1abc = ('K1ABC', 7025000)
        arms = [('base', {'s21': ['N4RV', 'N4RV'], 's22': [k1abc]}, None),
                ('main', {'s21': ['N4RV', ('W9XYZ', 7030000)], 's22': []}, None),
                ('main-tr', {'s21': ['N4RV', 'N4RV'], 's22': [k1abc]}, ['turn-recheck'])]
        return [f'--arm={name}={self.write_arm(name, spots, without)}' for name, spots, without in arms]

    def test_compare_prints_ladder_and_call_changes(self):
        result = self.compare('--slices', 's21,s22', *self.ladder())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, (
            'Slices: s21, s22\n'
            '\n'
            'Arm      Without       Matched  False  Calls  Matched change  False change\n'
            'base     none                3      0      2               \u2014             \u2014\n'
            'main     none                1      1      1              -2            +1\n'
            'main-tr  turn-recheck        3      0      2              +0            +0\n'
            '\n'
            'Per slice:\n'
            'Slice  Arm      Matched  False  Calls\n'
            's21    base           2      0      1\n'
            's21    main           1      1      1\n'
            's21    main-tr        2      0      1\n'
            's22    base           1      0      1\n'
            's22    main           0      0      0\n'
            's22    main-tr        1      0      1\n'
            '\n'
            'Calls whose matched count differs from base:\n'
            's21  main  N4RV 2 -> 1\n'
            's22  main  K1ABC 1 -> 0\n'))

    def test_compare_totals_equal_nightly_scoring(self):
        self.set_spots('s00', ['N4RV', 'W1AW'])
        self.set_spots('s21', ['N4RV'])
        self.set_spots('s05', ['K2XX'])
        self.write_truth([('N4RV', '7021.0', '2026-12-16 00:00:00'), ('N4RV', '7021.0', '2026-12-19 00:00:00')])
        copy = self.root / 'copy'
        copy.mkdir()
        for entry in self.slices:
            (copy / f"{entry['id']}.json").write_text((self.root / f"{entry['id']}.json").read_text())
        expected = trend.score(self.slices, {e['id']: self.root / f"{e['id']}.json" for e in self.slices}, self.manifest)
        self.assertEqual(expected, (2, 2))
        result = self.compare(f'--arm=a={self.root}', f'--arm=b={copy}')
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        self.assertEqual(lines[0], 'Slices: ' + ', '.join(e['id'] for e in self.slices))
        for name in ('a', 'b'):
            row = next(line.split() for line in lines if line.split()[:1] == [name])
            self.assertEqual((int(row[2]), int(row[3])), expected)
        self.assertEqual(lines[-1], 'none')

    def test_compare_reads_a_slices_manifest(self):
        arms = self.ladder()
        manifest = self.root / 'slices.json'
        manifest.write_text(json.dumps({'slices': [self.slices[21], self.slices[22]]}))
        nightly = self.compare('--slices', 's21,s22', *arms)
        small = self.compare(*arms, sets=manifest)
        self.assertEqual(nightly.returncode, 0, nightly.stderr)
        self.assertEqual(small.returncode, 0, small.stderr)
        self.assertEqual(small.stdout, nightly.stdout)

    def test_compare_rejects_bad_arms(self):
        arms = self.ladder()
        mixed = self.write_arm('mixed', {'s21': ['N4RV']}, ['split-copies'])
        self.write_arm('mixed-rest', {'s22': []})
        (self.root / 'ladder/mixed-rest/s22.json').rename(mixed / 's22.json')
        (self.root / 'ladder/main/s22.json').unlink()
        for extra, message in [
                (['--slices', 's21,s22', *arms], 'missing report for arm main'),
                (['--slices', 's21,s99', arms[0], arms[2]], 'unknown slice id: s99'),
                (['--slices', 's21', arms[0]], 'at least two --arm'),
                (['--slices', 's21', arms[0], arms[0]], 'duplicate arm name: base'),
                (['--slices', 's21,s22', arms[0], f'--arm=mixed={mixed}'],
                 'arm mixed mixes without values: s21 has split-copies, s22 has none')]:
            result = self.compare(*extra)
            self.assertEqual(result.returncode, 2, (extra, result.stdout))
            self.assertIn(message, result.stderr)
            self.assertEqual(result.stdout, '')
        # A slice id is a file name in each arm's directory, never a path.
        outside = self.root / 'outside.json'
        outside.write_text(json.dumps({'slices': [dict(self.slices[21], id='../s21')]}))
        result = self.compare(*arms[:2], sets=outside)
        self.assertEqual(result.returncode, 2, result.stdout)
        self.assertIn('slice id is not a file name: ../s21', result.stderr)
        self.assertEqual(result.stdout, '')


if __name__ == '__main__':
    unittest.main()
