#!/usr/bin/env python3
"""Simulated agents with a test-only external board, real local Git operations."""
import fcntl
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time

ROOT = Path(__ROOT__)
args = sys.argv[1:]
claude = Path(sys.argv[0]).name == 'fake-claude'
agy = Path(sys.argv[0]).name == 'fake-agy'
provider = 'agy' if agy else 'claude' if claude else 'codex'
if agy and args == ['--help']:
    print('--agent --add-dir --disable-slash-commands --input-format --output-format --json-schema --model --settings --dangerously-skip-permissions --effort', file=sys.stderr)
    sys.exit(0)
if agy and args == ['models']:
    print('gemini-fixture')
    sys.exit(0)
if args == ['exec', '--help']:
    assert not claude
    print('--json --output-schema --ephemeral --ignore-user-config')
    sys.exit(0)
if args == ['login', 'status']:
    assert not claude
    sys.exit(0)
if args == ['--help']:
    assert claude
    print('--print --output-format --json-schema --model --no-session-persistence --strict-mcp-config --mcp-config --tools --allowedTools --disallowedTools --setting-sources --settings --permission-mode --dangerously-skip-permissions')
    if not (ROOT / 'no-effort-flag').exists():
        print('--effort')
    sys.exit(0)
if args == ['auth', 'status']:
    assert claude
    print(json.dumps({'loggedIn': not (ROOT / 'logged-out').exists()}))
    sys.exit(0)
model_flag = '--model' if claude or agy else '-m'
model = args[args.index(model_flag) + 1] if model_flag in args else None
prompt = sys.stdin.read()
if agy:
    agent = args[args.index('--agent') + 1]
    profile = json.loads((Path.cwd() / '.agents/agents' / (agent + '.md')).read_text().splitlines()[1])
    assert profile['name'] == agent and profile['mainAgent']
    assert not any(profile[key] for key in ('subagent', 'inheritCustomizations', 'inheritMcp'))
    assert '--disable-slash-commands' in args
    for flag in ('--input-format', '--output-format'):
        assert args[args.index(flag) + 1] == 'stream-json'
    message = json.loads(prompt)
    assert message['event'] == 'user'
    prompt = message['message']['content']
    connections = {server['name']: server for server in profile['mcpServers']}
    if '--add-dir' in args:
        repo = Path(args[args.index('--add-dir') + 1])
        assert repo.parent == ROOT and Path.cwd() != repo
        prefix = f'Run repository commands from {repo}.\n\n'
        assert prompt.startswith(prefix)
        prompt = prompt.removeprefix(prefix)
        assert 'run_command' in profile['tools']
    else:
        repo = None
        assert profile['tools'] == ['send_message']
    if '--json-schema' in args:
        json.loads(Path(args[args.index('--json-schema') + 1]).read_text())
    if repo is not None:
        os.chdir(repo)
coordinator = '\nPROJECTS=' in prompt
dream = '\nDREAM=' in prompt
manager = prompt.startswith('Manager fixture')
defaults = {'agy': [None, None], 'claude': ['haiku', 'opus'], 'codex': ['gpt-6-luna', 'gpt-6-astra']}[provider]
models = json.loads((ROOT / 'models.json').read_text()) if (ROOT / 'models.json').exists() else defaults
efforts = json.loads((ROOT / 'efforts.json').read_text()) if (ROOT / 'efforts.json').exists() else [None, None]
expected_model = models[0 if coordinator or manager else 1]
effort = efforts[0 if coordinator or manager else 1]
if manager:
    project = Path.cwd().name
    expected_prompt, expected_model, effort = json.loads((ROOT / 'manager-settings.json').read_text())[project]
    assert prompt == expected_prompt
elif not coordinator and (ROOT / 'project-settings.json').exists():
    project = json.loads(prompt.split('\nPROJECT=')[1].splitlines()[0])['id'] if dream else json.loads(prompt.split('\nASSIGNMENT=')[1].splitlines()[0])['project_id']
    expected_model, effort = json.loads((ROOT / 'project-settings.json').read_text())[project]
assert model == expected_model
if claude or agy:
    assert args.count('--effort') == (0 if effort is None else 1)
    if effort is not None:
        assert args[args.index('--effort') + 1] == effort
        if claude:
            assert 'CLAUDE_CODE_EFFORT_LEVEL' not in os.environ
    elif claude and (ROOT / 'inherited-effort.json').exists():
        assert os.environ.get('CLAUDE_CODE_EFFORT_LEVEL') == json.loads((ROOT / 'inherited-effort.json').read_text())
else:
    overrides = [args[i + 1] for i, arg in enumerate(args) if arg == '-c' and args[i + 1].startswith('model_reasoning_effort=')]
    assert overrides == ([] if effort is None else [f'model_reasoning_effort="{effort}"'])
token_path = ROOT / 'github-token'
token = token_path.read_text().strip() if token_path.exists() else None
if token:
    assert token not in prompt and not any(token in arg for arg in args)
if claude:
    assert '--print' in args and '--no-session-persistence' in args
    assert args[args.index('--output-format') + 1] == 'stream-json'
    assert '--verbose' in args and '--strict-mcp-config' in args
    assert json.loads(args[args.index('--settings') + 1])['disableAllHooks'] is True
    assert args[args.index('--disallowedTools') + 1] == 'Agent,Task'
    connections = json.loads(Path(args[args.index('--mcp-config') + 1]).read_text())['mcpServers']
    if manager:
        assert '--json-schema' not in args
    else:
        json.loads(args[args.index('--json-schema') + 1])
elif not agy:
    assert 'features.multi_agent=false' in args
    assert '--no-daemon' in args and '--ephemeral' in args
    if manager:
        assert '--output-schema' not in args and '-o' not in args
    else:
        output = Path(args[args.index('-o') + 1])
        json.loads(Path(args[args.index('--output-schema') + 1]).read_text())


def event(kind, **fields):
    with (ROOT / 'events').open('a') as file:
        fcntl.flock(file, fcntl.LOCK_EX)
        file.write(json.dumps(dict(kind=kind, pid=os.getpid(), **fields)) + '\n')


def finish(result):
    if claude:
        print(json.dumps({'type': 'result', 'subtype': 'success', 'is_error': False, 'structured_output': result}), flush=True)
    elif agy:
        print(json.dumps({'event': 'result', 'result': {'status': 'SUCCESS', 'structured_output': result}}), flush=True)
    else:
        output.write_text(json.dumps(result))
        print(json.dumps({'type': 'turn.completed'}), flush=True)


def stopped(signum, frame):
    event('stopped', model=model)
    sys.exit(0)


signal.signal(signal.SIGTERM, stopped)
print(json.dumps({'type': 'thread.started', 'thread_id': str(os.getpid())}), flush=True)
if manager:
    assert Path.cwd() == ROOT / project
    if agy:
        assert not connections and '--json-schema' not in args
    elif claude:
        assert set(connections) == {'utility'}
    else:
        assert 'mcp_servers.appflowy.enabled=false' in args
    event('manager_start', project=project, model=model, effort=effort, provider=provider)
    while (ROOT / ('hold-manager-' + project)).exists():
        time.sleep(0.05)
    event('manager_finish', project=project)
    if claude:
        print(json.dumps({'type': 'result', 'subtype': 'success', 'is_error': False, 'result': 'Manager checked.'}))
    elif agy:
        finish(None)
    else:
        print(json.dumps({'type': 'turn.completed'}))
    sys.exit(0)
(ROOT / ('coordinator-prompt.txt' if coordinator else Path.cwd().name + '-worker-prompt.txt')).write_text(prompt)
if coordinator:
    assert all(name not in os.environ for name in ('GH_TOKEN', 'GITHUB_TOKEN', 'MAISTRO_GITHUB_TOKEN'))
    if claude:
        assert args[args.index('--setting-sources') + 1] == ''
        assert args[args.index('--tools') + 1] == ''
        assert args[args.index('--permission-mode') + 1] == 'dontAsk'
        assert '--dangerously-skip-permissions' not in args
    elif agy:
        assert '--dangerously-skip-permissions' not in args
    else:
        assert '--ignore-user-config' in args
        assert args[args.index('--sandbox') + 1] == 'read-only'
    # Detect simultaneous coordinator processes independently of the test board lock.
    singleton = (ROOT / 'coordinator.lock').open('w')
    fcntl.flock(singleton, fcntl.LOCK_EX | fcntl.LOCK_NB)
    snapshot = json.loads(prompt.split('\nSNAPSHOT=', 1)[1].splitlines()[0])
    projects = json.loads(prompt.split('\nPROJECTS=', 1)[1].split('\nSNAPSHOT=', 1)[0])
    configured = {arg.split('=', 1)[0].split('.', 1)[1] for arg in args
                  if arg.startswith('mcp_servers.') and '={' in arg}
    assert (set(connections) if claude or agy else configured) == {p['mcp_server'] for p in projects if p['source'] != 'Vaultite'}
    for project in projects:
        source = project['source']
        if source == 'Vaultite':
            assert 'vaultite_base_snapshot' in project
            continue
        if agy:
            setting = connections[project['mcp_server']]['enabledTools']
        elif claude:
            setting = args[args.index('--allowedTools') + 1]
            setting = ','.join(t for t in setting.split(',') if t.startswith(f"mcp__{project['mcp_server']}__"))
        else:
            setting = next(arg for arg in args if arg.startswith(f"mcp_servers.{project['mcp_server']}={{"))
        if source == 'Shortcut':
            assert 'get_story' in setting and 'update_story' in setting
            assert 'list_workflows' in setting and 'get_workflow' in setting
            assert 'list_workflow_states' in setting
            assert 'list_workflow_stories' in setting and 'list_stories' in setting
            assert 'appflowy_rows' not in setting and 'create_story_comment' in setting
        else:
            assert source == 'AppFlowy' and 'appflowy_rows' in setting
            assert project['appflowy_board'] == dict(workspace_id='workspace',
                database_id=project['id'], view_id='view-' + project['id'])
            if not claude and not agy:
                import tomllib
                policy = tomllib.loads(setting)['mcp_servers'][project['mcp_server']]['tools']
                assert policy['appflowy_database']['approval_mode'] == 'approve'

            assert 'update_story' not in setting
    event('coordinator', model=model, snapshot=snapshot, projects=[p['id'] for p in projects], provider=provider)
    if (ROOT / 'luna-fail').exists():
        sys.exit(4)
    with (ROOT / 'board.lock').open('w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        board = json.loads((ROOT / 'board.json').read_text())
        result = dict(assignments=[], cancel=[], acknowledged=[], recorded=[], notes=[], observations=[], retry_projects=[], vaultite_blockers=[])
        for project in projects:
            if project['source'] == 'Vaultite':
                continue
            counts = dict(ready=0, in_progress=0, blocked=0, review=0, backlog=0, done=0)
            key = board[project['id']]['status'].lower().replace(' ', '_')
            if key in counts:
                counts[key] += 1
            result['observations'].append(dict(project_id=project['id'], counts=counts,
                                               read='complete', reason='no_eligible_work', counted_assignment=None))
        for active in snapshot['active']:
            if board[active['project_id']]['status'] == 'Cancelled' or (ROOT / 'archived').exists():
                result['cancel'].append(active)
        # Simulate an unavailable AppFlowy write while a completion remains pending.
        if snapshot['pending'] and (ROOT / 'outage').exists():
            event('outage')
            sys.exit(4)
        for completion in snapshot['pending']:
            story = board[completion['story']['project_id']]
            if story['status'] == 'In Progress':
                story['status'] = completion['target_status']
                story['result'] = completion['report']
                result['recorded'].append(completion['id'])
            result['acknowledged'].append(completion['id'])
            queued = [ROOT / 'queued-ready', ROOT / ('queued-ready-' + completion['story']['project_id'])]
            if any(path.exists() for path in queued):
                for path in queued:
                    path.unlink(missing_ok=True)
                story['id'] = 'next-story'
                story['status'] = 'Ready'
        busy = {a['project_id'] for a in snapshot['active']}
        busy.update(c['story']['project_id'] for c in snapshot['pending'])
        for project in projects:
            if project['source'] == 'Vaultite':
                statuses = project['statuses']
                stories = project['vaultite_base_snapshot']['stories']
                story = next((s for s in stories if s['status'] == statuses['in_progress']), None)
                if story is None:
                    story = next((s for s in stories if s['status'] == statuses['ready']), None)
                if story is not None:
                    if (ROOT / 'vaultite-requirements-blocker').exists():
                        result['vaultite_blockers'].append(dict(project_id=project['id'], story_id=story['id'],
                                                              reason='Please specify the CSV delimiter.'))
                    else:
                        result['assignments'].append(dict(project_id=project['id'], story_id=story['id'],
                            title=story['title'], story_url=None, context=story['context'], pr=None,
                            recovery=story['status'] == statuses['in_progress']))
                continue
            story = board[project['id']]
            if project['id'] in busy or story['status'] not in ('Ready', 'In Progress') or (ROOT / 'archived').exists() or (ROOT / ('hold-story-' + project['id'])).exists():
                continue
            result['assignments'].append(dict(project_id=project['id'], story_id=story['id'],
                                             title='Fixture story', story_url='https://appflowy.example/story', context='Complete fixture requirements',
                                             recovery=story['status'] == 'In Progress', pr=story.get('pr')))
            observation = next(o for o in result['observations'] if o['project_id'] == project['id'])
            observation['counted_assignment'] = dict(story_id=story['id'],
                                                     status=story['status'].lower().replace(' ', '_'))
            story['status'] = 'In Progress'
        (ROOT / 'board.json').write_text(json.dumps(board))
    if (ROOT / 'luna-incomplete').exists():
        result['retry_projects'] = [p['id'] for p in projects]
    if (ROOT / 'missing-observations').exists():
        result['observations'] = []
    if (ROOT / 'delivery-incomplete').exists():
        result['acknowledged'] = []
        result['recorded'] = []
    event('coordinator_read', observations=result['observations'])
    while (ROOT / 'luna-hold').exists():
        time.sleep(0.05)
    time.sleep(0.1)
    finish(result)
else:
    dream_project = json.loads(prompt.split('\nPROJECT=')[1].splitlines()[0]) if dream else None
    dream_source = dream_project['mcp_server'] if dream else None
    if agy:
        assert '--dangerously-skip-permissions' in args
        assert set(connections) == ({dream_source} if dream else set())
        assert json.loads(args[args.index('--settings') + 1])['enableTerminalSandbox'] is False
    elif claude:
        assert '--dangerously-skip-permissions' in args
        assert '--setting-sources' not in args
        assert set(connections) == ({'utility', dream_source} if dream else {'utility'})
    else:
        assert '--ignore-user-config' not in args
        assert args[args.index('--sandbox') + 1] == 'danger-full-access'
        user_config = (ROOT / 'codex-home/config.toml').read_text()
        for server in ('appflowy', 'shortcut', 'shortcut_team', 'vaultite'):
            assert (f'mcp_servers.{server}.enabled=false' in args) == (server != dream_source and f'[mcp_servers.{server}]' in user_config)
        if dream:
            prefix = f'mcp_servers.{dream_source}'
            assert f'{prefix}.enabled=true' in args
            assert f'{prefix}.required=false' in args
            assert any(arg.startswith(f'{prefix}.enabled_tools=') for arg in args)
        assert 'shell_environment_policy.ignore_default_excludes=true' in args
        assert 'shell_environment_policy.exclude=[]' in args
        assert 'shell_environment_policy.include_only=[]' in args
    assert os.environ['GIT_TERMINAL_PROMPT'] == '0'
    git_config = json.loads(prompt.split('\nGIT=', 1)[1].splitlines()[0])
    local = git_config['remote'] is False
    if local:
        assert all(name not in os.environ for name in ('GH_TOKEN', 'GITHUB_TOKEN', 'MAISTRO_GITHUB_TOKEN'))
    else:
        assert token and os.environ['GH_TOKEN'] == os.environ['GITHUB_TOKEN'] == token
        # Exercise Git's actual credential lookup without a network request.
        credentials = subprocess.run(['git', 'credential', 'fill'],
            input='protocol=https\nhost=github.com\n\n', text=True, capture_output=True)
        assert credentials.returncode == 0
        assert f'password={token}' in credentials.stdout

    def git(*command):
        return subprocess.check_output(['git', *command], text=True, stderr=subprocess.PIPE).strip()

    if dream:
        instructions = json.loads(prompt.split('\nDREAM=', 1)[1].splitlines()[0])
        project = dream_project['id']
        assert Path.cwd() == ROOT / project
        event('dream_start', project=project, name=instructions['name'], model=model, provider=provider)
        while (ROOT / ('hold-dream-' + project)).exists():
            time.sleep(0.05)
        branch, base, remote = (git_config[key] for key in ('branch', 'base_branch', 'remote'))
        lease = []
        if local:
            assert branch == base
            assert dream_project['remote'] is False
            git('switch', branch)
        else:
            git('fetch', remote)
            local_branch = subprocess.run(['git', 'show-ref', '--verify', '--quiet', f'refs/heads/{branch}']).returncode == 0
            remote_branch = subprocess.run(['git', 'show-ref', '--verify', '--quiet', f'refs/remotes/{remote}/{branch}']).returncode == 0
            branch_start = f'{remote}/{branch}' if remote_branch else f'{remote}/{base}'
            git('switch', branch) if local_branch else git('switch', '-c', branch, branch_start)
            if git_config['mode'] == 'pr':
                assert branch == 'dreams' and branch != base
                old = git('rev-parse', branch_start)
                git('rebase', f'{remote}/{base}')
                if remote_branch:
                    lease = [f'--force-with-lease=refs/heads/{branch}:{old}']
            else:
                assert branch == base
                git('merge', '--ff-only', branch_start)
        commit = None
        content = instructions['instructions'].strip()
        if content != 'no changes':
            if 'after first' in content:
                assert Path('01-first.txt').is_file()
            path = Path(instructions['name']).with_suffix('.txt')
            path.write_text(content + '\n')
            git('add', str(path))
            git('commit', '-m', f"Dream: {instructions['name']}")
            if not local:
                git('push', *lease, remote, branch)
            commit = git('rev-parse', 'HEAD')
        event('dream_finish', project=project, name=instructions['name'])
        finish(dict(outcome='completed', summary='Dream checked', tests=['fixture verified dream output'], commit=commit))
        sys.exit(0)

    assignment = json.loads(prompt.split('\nASSIGNMENT=', 1)[1].splitlines()[0])
    project = assignment['project_id']
    assert Path.cwd() == ROOT / project
    event('worker_start', model=model, project=project, recovery=assignment['recovery'], git=git_config, provider=provider)
    if (ROOT / ('block-worker-' + project)).exists():
        finish(dict(outcome='blocked', summary='Fixture blocker', tests=[], commit=None, pr_url=None))
        sys.exit(0)
    if assignment['story_id'] == 'next-story':
        while (ROOT / 'hold-next-story').exists():
            time.sleep(0.05)
    if local:
        assert 'LOCAL MASTER MODE:' in prompt and 'PR MODE:' not in prompt
    elif git_config['mode'] == 'pr':
        assert 'PR MODE:' in prompt and 'MASTER MODE:' not in prompt
    else:
        assert 'MASTER MODE:' in prompt and 'PR MODE:' not in prompt
    if (ROOT / 'hang').exists():
        while True:
            time.sleep(0.05)
    branch = git_config['story_branch'] if git_config['mode'] == 'pr' else git_config['base_branch']
    existing = subprocess.run(['git', 'show-ref', '--verify', '--quiet', f'refs/heads/{branch}']).returncode == 0
    git('checkout', branch) if existing else git('checkout', '-b', branch, git_config['base_branch'])
    marker = git_config['story_marker']
    if local:
        sha = git('log', '-1', '--format=%H', '--fixed-strings', f'--grep={marker}', branch)
    else:
        sha = git('rev-parse', 'HEAD') if marker in git('log', '-1', '--format=%B') else ''
    if not sha:
        Path('result.txt').write_text('implemented\n')
        git('add', 'result.txt')
        git('commit', '--allow-empty', '-m', marker)
        sha = git('rev-parse', 'HEAD')
    if not local:
        git('push', git_config['remote'], branch)
    if (ROOT / 'reported-commit').exists():
        sha = (ROOT / 'reported-commit').read_text().strip()
    result = dict(outcome='completed', summary='Implemented fixture', tests=['fixture check'],
                  commit=sha, pr_url=f'https://example.test/pull/{project}' if git_config['mode'] == 'pr' else None)
    if (ROOT / 'missing-pr-url').exists():
        result['pr_url'] = None
    finish(result)
