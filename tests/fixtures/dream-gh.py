#!/usr/bin/env python3
"""Simulated GitHub CLI for the daily dream publication workflow."""
import fcntl
import json
import os
from pathlib import Path
import sys

repo = Path.cwd()
root = repo.parent
token = (root / 'github-token').read_text().strip()
assert os.environ['GH_TOKEN'] == os.environ['GITHUB_TOKEN'] == token
assert all(token not in arg for arg in sys.argv)
assert sys.argv[1:4] == ['api', '--hostname', 'github.com']
args = sys.argv[4:]
project = repo.name
assert project in ('p0', 'p1', 'p4')
with (root / 'events').open('a+') as file:
    fcntl.flock(file, fcntl.LOCK_EX)
    file.seek(0)
    events = list(map(json.loads, file))
    assert [e['name'] for e in events if e['kind'] == 'dream_finish' and e['project'] == project] == [
        '01-first.md', '02-second.md', '03-noop.md'
    ]

base = 'release/main'
pulls = f'repos/fixture/{project}/pulls'
url = f'https://github.com/fixture/{project}/pull/1'
method = args[args.index('--method') + 1]
fields = dict(args[i + 1].split('=', 1) for i, arg in enumerate(args) if arg == '-f')
if method == 'POST':
    assert project == 'p0'
    assert pulls in args and fields['head'] == 'dreams' and fields['base'] == base
    with (root / 'events').open('a') as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        file.write(json.dumps(dict(kind='dream_pr_created', project=project)) + '\n')
    print(url)
elif pulls in args:
    assert method == 'GET'
    assert fields['state'] == 'open' and fields['head'] == 'fixture:dreams' and fields['base'] == base
    if project == 'p1':
        print(url)
else:
    assert project in ('p0', 'p4')
    assert method == 'GET' and f'/repos/fixture/{project}/compare/release%2Fmain...dreams' in args
    print(2 if project == 'p0' else 0)
