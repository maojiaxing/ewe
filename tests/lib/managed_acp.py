"""Local ACP v2 fixture; tools write only fixed markers in the test workspace."""
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time

root = Path(__file__).parent
trace = root / 'trace'
writes = root / 'workspace' / 'writes'


def check_gone(group, wait=False):
    deadline = time.monotonic() + (5 if wait else 0)
    while True:
        try:
            os.killpg(group, 0)  # Existence probe only.
        except ProcessLookupError:
            return
        assert time.monotonic() < deadline, f'group {group} still present'
        time.sleep(0.01)


def verify(mode):
    events = [json.loads(line) for line in trace.read_text().splitlines()]
    methods, sessions, groups = zip(*events)
    if mode == 'legacy':
        assert methods == ('session/new', 'A', 'session/new', 'independent', 'reuse',
                           'session/new', 'released'), events
        for ids in (sessions, groups):
            a, b, c = ids[0], ids[2], ids[5]
            assert len({a, b, c}) == 3 and ids == (a, a, b, b, a, c, c), events
        for group in set(groups):
            check_gone(group, wait=True)
        assert not writes.exists()
        return
    expected = ('session/new', 'A', 'session/cancel')
    crash = mode in ('before_write', 'after_write', 'after_receipt', 'equal', 'tail')
    storage = mode == 'storage'
    if crash or storage:
        expected = ('session/new', 'A')
    elif mode == 'stale_start':
        expected = ('session/new', 'B')
    elif mode == 'stale_actions':
        expected = ('session/new', 'A', 'denied', 'session/cancel', 'session/resume', 'B', 'allowed')
    elif mode != 'frozen':
        if mode == 'read_only':
            expected += ('exit_allowed',)
        expected += ('session/resume', 'B')
    assert methods == expected and len(set(sessions)) == 1, events
    assert len(set(groups)) == (2 if 'session/resume' in expected else 1), events
    check_gone(groups[-1], wait=crash or storage)
    if crash or mode == 'workspace':
        calls = [json.loads(line) for line in (root / 'calls').read_text().splitlines()]
        assert calls == [[m, g] for m, _, g in events if m in ('A', 'B')], calls
    prompts = {'workspace': ('A', 'B'), 'stale_actions': ('B',),
               'after_write': ('A',), 'after_receipt': ('A',),
               'equal': ('A',), 'tail': ('A',)}.get(mode)
    if prompts:
        actual = [json.loads(line) for line in writes.read_text().splitlines()]
        expected_writes = [[prompt, groups[methods.index(prompt)]] for prompt in prompts]
        assert actual == expected_writes, actual
    else:
        assert not writes.exists()


def send(stream=sys.stdout, **msg):
    print(json.dumps(dict(jsonrpc='2.0', **msg)), file=stream, flush=True)


def wait_gate(name, emit=None):
    path = root / name
    if not path.exists():
        return False
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(35)
        conn.connect(str(path))
        if emit:
            assert conn.recv(1) == b'1'
            emit()
        assert conn.recv(1) == b''
    return True


def probe():
    assert Path.cwd() == writes.parent
    for line in sys.stdin:
        m = json.loads(line)
        if m['method'] == 'initialize':
            send(id=m['id'], result=dict(protocolVersion=m['params']['protocolVersion'],
                 capabilities={'tools': {}}, serverInfo=dict(name='probe', version='1')))
        elif m['method'] == 'tools/call':
            assert m['params']['name'] == 'record'
            marker = json.dumps([m['params']['arguments']['turn'], os.getpgrp()])
            with (root / 'calls').open('a') as f:
                print(marker, file=f)
            if wait_gate('before_write.sock'):
                return
            with writes.open('a') as f:
                print(marker, file=f, flush=True)
                os.fsync(f.fileno())
            if wait_gate('after_write.sock'):
                return
            send(id=m['id'], result=dict(content=[]))
        else:
            assert m['method'] == 'notifications/initialized'


def start_probe(spec):
    assert spec['name'] == 'probe' and spec['type'] == 'stdio'
    command = ['/usr/bin/python3', '-I', __file__, '--mcp']
    assert [spec['command'], *spec['args']] == command and spec['env'] == []
    child = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                             text=True, env={})
    send(child.stdin, method='initialize', id=1, params=dict(protocolVersion='2025-06-18',
         capabilities={}, clientInfo=dict(name='fixture', version='1')))
    reply = json.loads(child.stdout.readline())
    assert reply['id'] == 1 and reply['result']['serverInfo']['name'] == 'probe'
    send(child.stdin, method='notifications/initialized')
    return child


def acp(mode):
    assert os.getpgrp() == os.getpid()
    child = None

    def record(event):
        with trace.open('a') as f:
            print(json.dumps([event, sid, os.getpgrp()]), file=f)

    def update(kind, **fields):
        send(method='session/update', params=dict(sessionId=sid, update=dict(sessionUpdate=kind, **fields)))

    def terminate(*_):
        wait_gate('after_receipt.sock')
        gate = root / 'release.sock'
        if gate.exists():
            with socket.socket(socket.AF_UNIX) as conn:
                conn.connect(str(gate))
                gate.unlink()
                assert conn.recv(1) == b'1'
                record('exit_allowed')
        sys.exit(0)

    # The Worker terminates the entire group. Reap the stdio child before exiting.
    signal.signal(signal.SIGTERM, terminate)
    try:
        for line in sys.stdin:
            m = json.loads(line)
            method, p = m.get('method'), m.get('params', {})
            if method is None and mode == '--approval':
                assert m['id'] == 900 and Path.cwd() == writes.parent
                outcome = m['result']['outcome']
                if outcome == {'outcome': 'selected', 'optionId': 'once'}:
                    with writes.open('a') as f:
                        print(json.dumps([text, os.getpgrp()]), file=f)
                    record('allowed')
                else:
                    assert outcome == {'outcome': 'cancelled'}
                    record('denied')
                update('agent_message_chunk', content=dict(type='text', text='out-' + text))
                if text == 'B':
                    update('state_update', state='idle', stopReason='end_turn', background=[])
            elif method == 'initialize':
                send(id=m['id'], result=dict(protocolVersion=2, capabilities=dict(session={'mcp': {'stdio': True}})))
            elif method in ('session/new', 'session/resume'):
                sid = 'native-' + str(os.getpid()) if method == 'session/new' else p['sessionId']
                if method == 'session/resume':
                    check_gone(json.loads(trace.read_text().splitlines()[0])[2])
                record(method)
                if mode == '--workspace':
                    spec, = p['mcpServers']
                    child = start_probe(spec)
                else:
                    assert not p.get('mcpServers')
                send(id=m['id'], result=dict(sessionId=sid))
            elif method == 'session/prompt':
                assert p['sessionId'] == sid
                text = ''.join(b['text'] for b in p['prompt'])
                record(text)
                # Read-only fixture acknowledges insertion after idle, even for cancellation.
                prompt_id = m['id']
                if mode == '--legacy':
                    assert Path.cwd() == root / ('separate' if text == 'independent' else 'workspace')
                    send(id=prompt_id, result=dict(messageId='in-' + text))
                    if text == 'A':
                        assert wait_gate('parent.sock')
                    update('state_update', state='idle', stopReason='end_turn', background=[])
                    continue
                if mode == '--storage':
                    # Stay live but quiescent while the Worker tries to persist Cancel.
                    send(id=prompt_id, result=dict(messageId='in-' + text))
                    continue
                if mode == '--approval':
                    send(id=prompt_id, result=dict(messageId='in-' + text))
                    tool = dict(toolCallId='edit-' + text, kind='edit', title='Write marker',
                                locations=[dict(path=str(writes))])
                    send(id=900, method='session/request_permission', params=dict(sessionId=sid,
                         subject=dict(type='tool_call', toolCall=tool),
                         options=[dict(optionId='once', kind='allow_once', name='Allow once')]))
                    continue
                if child:
                    if not (root / 'before_write.sock').exists():
                        send(id=prompt_id, result=dict(messageId='in-' + text))
                    send(child.stdin, method='tools/call', id=2,
                         params=dict(name='record', arguments={'turn': text}))
                    response = child.stdout.readline()
                    if not response:
                        assert (root / 'before_write.sock').exists() or (root / 'after_write.sock').exists()
                        assert child.wait(timeout=2) == 0
                        return
                    reply = json.loads(response)
                    assert reply['id'] == 2 and reply['result'] == {'content': []}
                    if wait_gate('equal.sock') or wait_gate('tail.sock', lambda: update(
                            'agent_message_chunk', content=dict(type='text', text='out-' + text))):
                        return
                else:
                    update('user_message', messageId='in-' + text, content=p['prompt'])
                update('agent_message_chunk', content=dict(type='text', text='out-' + text))
                if text == 'B' or (root / 'after_receipt.sock').exists():
                    update('state_update', state='idle', stopReason='end_turn', background=[],
                           usage=dict(inputTokens=11, outputTokens=3, contextUsed=31, contextSize=4096))
                    if not child:
                        send(id=prompt_id, result=dict(messageId='in-' + text))
            elif method == 'session/cancel':
                assert p['sessionId'] == sid
                record(method)
                update('state_update', state='idle', stopReason='cancelled', background=[])
                if mode == '--read-only':
                    send(id=prompt_id, result=dict(messageId='in-' + text))
            elif 'id' in m:
                send(id=m['id'], result={})
    finally:
        if child:
            child.stdin.close()
            child.wait(timeout=2)


if __name__ == '__main__':
    if sys.argv[1] == '--verify':
        verify(sys.argv[2])
    elif sys.argv[1] == '--mcp':
        probe()
    else:
        assert sys.argv[1:] in (['--read-only'], ['--workspace'], ['--approval'], ['--storage'], ['--legacy'])
        acp(sys.argv[1])
