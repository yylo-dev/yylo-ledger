"""Time a successful universal lookup with a missing derived cache, on synthetic data.

Run from the Ledger checkout: PYTHONPATH=src python scripts/benchmark_exact_record_get.py
"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from yylo_ledger.codec import MarkdownTaskCodec
from yylo_ledger.config import Config
from yylo_ledger.documents import DocumentStore, create_document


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
        template = MarkdownTaskCodec().dumps(dict(id='task_000000', status='todo', schema_version=1,
            body='example', created_date='2026-01-01T00:00:00Z', last_modified='2026-01-01T00:00:00Z'))
        for i in range(count):
            key = f'task_A{i:05d}'
            (shard / f'{key}.md').write_text(template.replace('task_000000', key))
        record = create_document(record_id='Aa1Bb2', title='Benchmark', profile='wiki',
                                 media_type='text/markdown', text='example')
        directory = DocumentStore(root)._directory(record['id'])
        directory.mkdir(parents=True)
        (directory / '00000001.json').write_text(json.dumps(record))
        start = time.perf_counter()
        result = subprocess.run([sys.executable, '-c', 'from yylo_ledger.cli import main; raise SystemExit(main())',
            '--config', str(config), 'record', 'get', record['id'], '--format', 'json'],
            check=True, stdout=subprocess.PIPE)
        elapsed = time.perf_counter() - start
        assert json.loads(result.stdout) == record
        print(f'legacy document lookup, {count} unrelated hot tasks, no cache: {elapsed:.3f}s')


if __name__ == '__main__':
    main()
