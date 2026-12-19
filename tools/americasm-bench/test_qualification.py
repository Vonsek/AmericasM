import json
from datetime import datetime, timedelta, timezone
from pathlib import Path
import tempfile
import unittest

from qualification import report_run


class QualificationTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.run = Path(self.temp.name)
        self.start = datetime(2026, 12, 18, tzinfo=timezone.utc)
        self.stage = self.run / 'stages' / 'p0064'
        self.stage.mkdir(parents=True)
        (self.run / 'monitor' / 'api').mkdir(parents=True)
        (self.run / 'environment.txt').write_text('run: example onesync=vehicles net=realistic\ngit: dev ' + 'a' * 40 + '\ncaps: server-cores=4 max-players=1024\n')
        self.write('stages/marks.txt', f'{self.stamp(0)} start p0064 players=64\n{self.stamp(10)} end p0064 rc=0\n')
        self.write('run.log', '00:00:11 stopping\n00:00:12 summarising\n')
        self.write('monitor/proc.csv', 'ts,pid\n' + ''.join(f'{self.stamp(i)},12\n' for i in range(11)))
        self.write('monitor/api/resmon.jsonl', ''.join(json.dumps({'ts': self.stamp(i), 'body': json.dumps({'tick_rate_hz': 50, 'tick_p99_us': 18000 + i * 10, 'tick_deadline_misses': 3})}) + '\n' for i in range(0, 11, 5)))
        self.summary = {'players': 64, 'peak_online': 64, 'online_at_end': 64, 'join_failures': 0, 'unexpected_disconnects': 0, 'generator_overloaded': False, 'rtt_ms': {'n': 12, 'p95': 72}, 'added_rtt_ms': {'n': 12, 'p95': 20}}
        self.write_summary()

    def write(self, name, content):
        (self.run / name).write_text(content, encoding='utf-8')

    def stamp(self, offset):
        return (self.start + timedelta(seconds=offset)).isoformat().replace('+00:00', 'Z')

    def write_summary(self):
        self.write('stages/p0064/summary.json', json.dumps(self.summary))

    def test_complete_run_reports_observed_capacity_and_measurements(self):
        result = report_run(self.run)
        self.assertEqual(result['configured_player_cap'], 1024)
        self.assertEqual(result['recorded_git_sha'], 'a' * 40)
        self.assertEqual(result['network_profile'], 'realistic')
        self.assertEqual(result['largest_qualified_simulated_stage'], 64)
        self.assertAlmostEqual(result['longest_observed_crash_free_hours'], 10 / 3600)
        row = result['stages'][0]
        self.assertEqual(row['tick_budget_ms'], 20)
        self.assertEqual(row['tick_p99_ms_max'], 18.1)
        self.assertEqual(row['rtt_p95_ms'], 72)
        self.assertEqual(row['rtt_samples'], 12)

    def test_missing_tick_and_empty_rtt_are_unknown(self):
        (self.run / 'monitor/api/resmon.jsonl').unlink()
        self.summary['rtt_ms'] = {'n': 0, 'p95': 0}
        self.write_summary()
        result = report_run(self.run)
        self.assertIsNone(result['largest_qualified_simulated_stage'])
        self.assertIsNone(result['stages'][0]['tick_p99_ms_max'])
        self.assertIsNone(result['stages'][0]['rtt_p95_ms'])

    def test_crash_in_stage_and_generator_overload_prevent_qualification(self):
        self.write('crashes.txt', f'start #1 exit=9 at {self.stamp(5)} stage=p0064\n')
        self.write('run.log', '00:00:05 !!! SERVER CRASHED (start #1, pid 12, exit code 9)\n00:00:11 summarising\n')
        self.summary['generator_overloaded'] = True
        self.write_summary()
        result = report_run(self.run)
        self.assertIsNone(result['longest_observed_crash_free_hours'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])
        self.assertEqual(result['stages'][0]['crash_events_in_stage'], 1)
        self.assertIn('generator overloaded', result['stages'][0]['qualification_blockers'])

    def test_process_gap_and_incomplete_run_are_not_crash_free(self):
        self.write('monitor/proc.csv', f'ts,pid\n{self.stamp(0)},1\n{self.stamp(10)},1\n')
        self.write('run.log', '')
        result = report_run(self.run)
        self.assertIsNone(result['longest_observed_crash_free_hours'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])

    def test_peak_online_must_not_qualify_if_end_or_tick_budget_fails(self):
        self.summary['online_at_end'] = 32
        self.write_summary()
        self.write('monitor/api/resmon.jsonl', json.dumps({'ts': self.stamp(5), 'body': json.dumps({'tick_rate_hz': 100, 'tick_p99_us': 18000, 'tick_deadline_misses': 0})}) + '\n')
        result = report_run(self.run)
        self.assertEqual(result['stages'][0]['peak_online'], 64)
        self.assertIsNone(result['largest_qualified_simulated_stage'])

    def test_missing_crash_ledger_with_crash_message_is_not_zero(self):
        self.write('run.log', '00:00:05 !!! SERVER CRASHED (start #1, pid 12, exit code 9)\n00:00:11 summarising\n')
        result = report_run(self.run)
        self.assertFalse(result['crash_ledger_consistent'])
        self.assertIsNone(result['stages'][0]['crash_events_in_stage'])
        self.assertIsNone(result['longest_observed_crash_free_hours'])

    def test_unfinished_stage_inhibits_capacity_claim(self):
        with (self.run / 'stages/marks.txt').open('a') as file:
            file.write(f'{self.stamp(12)} start p0128 players=128\n')
        result = report_run(self.run)
        self.assertFalse(result['run_finished_sampling'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])

    def test_process_restart_even_without_crash_ledger_blocks_stage(self):
        self.write('monitor/proc.csv', 'ts,pid\n' + ''.join(f'{self.stamp(i)},{12 if i < 5 else 13}\n' for i in range(11)))
        result = report_run(self.run)
        self.assertIsNone(result['longest_observed_crash_free_hours'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])

    def test_corrupt_utf8_and_nonpositive_pid_fail_closed(self):
        (self.run / 'crashes.txt').write_bytes(b'\xff\xfe\xfd')
        result = report_run(self.run)
        self.assertFalse(result['crash_ledger_consistent'])
        self.assertIsNone(result['stages'][0]['crash_events_in_stage'])
        self.assertIsNone(result['longest_observed_crash_free_hours'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])
        (self.run / 'crashes.txt').unlink()

        self.write('monitor/proc.csv', f'ts,pid\n{self.stamp(0)},12\n{self.stamp(2)},0\n{self.stamp(4)},12\n{self.stamp(10)},12\n')
        result = report_run(self.run)
        self.assertIsNone(result['longest_observed_crash_free_hours'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])

        (self.run / 'monitor/api/resmon.jsonl').write_bytes(b'\xff\xfe')
        result = report_run(self.run)
        self.assertIsNone(result['stages'][0]['tick_p99_ms_max'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])

    def test_nan_inf_negative_and_unsafe_int_are_null_and_block(self):
        self.write('environment.txt', f'run: example net=realistic\ngit: dev {"a" * 40}\ncaps: max-players={2**53}\n')
        self.write('stages/p0064/summary.json', '{"players": 64, "peak_online": 64, "online_at_end": 64, "join_failures": 0, "unexpected_disconnects": 0, "generator_overloaded": false, "rtt_ms": {"n": 12, "p95": NaN}, "added_rtt_ms": {"n": 12, "p95": -1}}')
        self.write('monitor/api/resmon.jsonl', ''.join(json.dumps({'ts': self.stamp(i), 'body': '{"tick_rate_hz": 50, "tick_p99_us": Infinity, "tick_deadline_misses": 0}'}) + '\n' for i in range(0, 11, 5)))
        result = report_run(self.run)
        self.assertIsNone(result['configured_player_cap'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])
        row = result['stages'][0]
        self.assertIsNone(row['rtt_p95_ms'])
        self.assertIsNone(row['rtt_samples'])
        self.assertIsNone(row['added_rtt_p95_ms'])
        self.assertIsNone(row['added_rtt_samples'])
        self.assertIsNone(row['tick_p99_ms_max'])
        dumped = json.dumps(result, allow_nan=False)
        self.assertNotIn('NaN', dumped)
        self.assertNotIn('Infinity', dumped)

    def test_overlapping_stage_marks_fail_run_completion(self):
        stage2 = self.run / 'stages' / 'p0128'
        stage2.mkdir()
        self.write('stages/p0128/summary.json', json.dumps({**self.summary, 'players': 128, 'peak_online': 128, 'online_at_end': 128}))
        self.write('stages/marks.txt', (
            f'{self.stamp(0)} start p0064 players=64\n'
            f'{self.stamp(10)} end p0064 rc=0\n'
            f'{self.stamp(5)} start p0128 players=128\n'
            f'{self.stamp(15)} end p0128 rc=0\n'
        ))
        result = report_run(self.run)
        self.assertFalse(result['run_finished_sampling'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])

    def test_synthetic_bench_artifacts_report_ticks_and_keep_unmeasured_null(self):
        (self.run / 'monitor/proc.csv').unlink()
        self.write('environment.txt', 'run: 2026-12-19T05:20:00.000001Z  onesync=lmp3-synthetic  net=synthetic-inproc  stages=[64]  ticks=20  tick=30\ncaps: mode=synthetic-lmp3\n')
        self.write('stages/marks.txt', f'{self.stamp(0)}.000001Z start p0064 players=64\n{self.stamp(0)}.050000Z end p0064 rc=0\n'.replace('Z.', '.'))
        self.write('stages/p0064/summary.json', json.dumps({'players': 64, 'clients': 64, 'ticks': 20, 'tick_rate_hz': 30, 'tick_p99_us': 2093.8}))
        self.write('monitor/api/resmon.jsonl', (
            json.dumps({'ts': f'{self.stamp(0)[:-1]}.010000Z', 'body': json.dumps({'tick_rate_hz': 30, 'tick_p99_us': 1800.0, 'tick_deadline_misses': 0})}) + '\n'
            + json.dumps({'ts': f'{self.stamp(0)[:-1]}.040000Z', 'body': json.dumps({'tick_rate_hz': 30, 'tick_p99_us': 2093.8, 'tick_deadline_misses': 0})}) + '\n'
        ))
        self.write('crashes.txt', '')
        self.write('run.log', '00:00:00 starting synthetic americasm-bench\n00:00:00 summarising\n')
        result = report_run(self.run)
        self.assertTrue(result['run_finished_sampling'])
        self.assertTrue(result['crash_ledger_consistent'])
        self.assertIsNone(result['configured_player_cap'])
        self.assertIsNone(result['largest_qualified_simulated_stage'])
        self.assertIsNone(result['longest_observed_crash_free_hours'])
        row = result['stages'][0]
        self.assertFalse(row['qualified_simulated_stage'])
        self.assertIsNone(row['observed_crash_free_hours'])
        self.assertIsNone(row['rtt_p95_ms'])
        self.assertIsNone(row['added_rtt_p95_ms'])
        self.assertAlmostEqual(row['tick_p99_ms_max'], 2.0938)
        self.assertEqual(row['tick_samples'], 2)
        self.assertEqual(row['sampled_tick_deadline_misses_increase'], 0)

if __name__ == '__main__':
    unittest.main()
