"""Measure warm list latency on a standalone board, including CLI startup.

Run with PYTHONPATH=src python scripts/benchmark_warm_collection.py.
"""
import json
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from yylo_ledger.codec import MarkdownTaskCodec
from yylo_ledger.config import Config


def main():
    count = int(sys.argv[1]) if len(sys.argv) > 1 else 5000
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / '.juno_task'
        tasks = root / 'tasks'
        shard = tasks / 'ta'
        shard.mkdir(parents=True)
        config = root / 'config.json'
        config.write_text(json.dumps({**Config.DEFAULT_CONFIG, 'storage': {
            **Config.DEFAULT_CONFIG['storage'], 'base_path': str(tasks)}}))
        template = MarkdownTaskCodec().dumps(dict(
            id='task_000000', status='todo', schema_version=1, body='example',
            feature_tags=['cli', 'performance'], fields={'priority': 2, 'category': 'test'},
            created_date='2026-01-01T00:00:00Z', last_modified='2026-01-01T00:00:00Z'))
        for i in range(count):
            key = f'task_A{i:05d}'
            (shard / f'{key}.md').write_text(template.replace('task_000000', key))
        command = [sys.executable, '-c', 'from yylo_ledger.cli import main; raise SystemExit(main())',
                   '--config', str(config), 'list', '--limit', '5', '-f', 'json']
        baseline = json.loads(subprocess.check_output(command))
        assert len(baseline['tasks']) == min(5, count)
        times = []
        for _ in range(3):
            start = time.perf_counter()
            data = subprocess.check_output(command)
            times.append(time.perf_counter() - start)
            assert json.loads(data) == baseline
        print(f'{count} tasks, warm list median {statistics.median(times):.3f}s, samples {times}')


if __name__ == '__main__':
    main()
