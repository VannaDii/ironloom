#!/usr/bin/python3
"""Deterministic owned-helper HTTP fixture. Never imports or loads an inference engine."""
import argparse
import http.server
import json
import pathlib
import time
import os
import sys
parser = argparse.ArgumentParser()
parser.add_argument('--port', type=int)
parser.add_argument('--api-key-file')
args, flags = parser.parse_known_args()
key = pathlib.Path(args.api_key_file).read_text()
# The rename makes the file appear with its full content, so a test never reads it half written.
pathlib.Path('helper.pid.partial').write_text(str(os.getpid()))
os.rename('helper.pid.partial', 'helper.pid')
while pathlib.Path('hold-startup').exists():
    time.sleep(0.01)
mode_file = pathlib.Path('startup-mode')
mode = mode_file.read_text() if mode_file.exists() else 'ready'
ready = {"type": "log", "level": "info", "msg": "srv  server_run_i: model loaded\n"}
if mode == 'exit':
    sys.exit(0)
if mode == 'stdout-eof':
    os.close(1)
    time.sleep(120)
if mode == 'malformed':
    print('{broken', flush=True)
    sys.exit(0)
if mode == 'oversized':
    print('x' * (16 * 1024 + 1), flush=True)
    time.sleep(120)
if mode == 'early':
    print(json.dumps(ready), flush=True)
    time.sleep(120)
assert all(flag in flags for flag in ['--offline', '--no-warmup', '--jinja', '--log-jsonl'])
device = flags[flags.index('--device')+1]
if device == 'none':
    assert flags[flags.index('--n-gpu-layers')+1] == '0'
    assert 'CUDA_VISIBLE_DEVICES' not in os.environ
elif device == 'CUDA0':
    assert flags[flags.index('--n-gpu-layers')+1] == '999'
    assert os.environ['CUDA_VISIBLE_DEVICES'] == pathlib.Path('expected-cuda-uuid').read_text()
else:
    raise AssertionError('Unexpected fixture backend; no native device is discovered or used')
assert flags[flags.index('--fit')+1] == 'off'
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass
    def authorized(self):
        authorized = self.headers.get('Authorization') == 'Bearer ' + key
        if authorized:
            assert getattr(self, "public_head_seen", False), "protected request replaced the HEAD stream"
        return authorized
    def do_HEAD(self):
        assert self.path == '/health'
        assert set(self.headers) == {'Host', 'Connection'}
        assert self.headers['Host'] == '127.0.0.1'
        assert self.headers['Connection'] == 'keep-alive'
        assert not getattr(self, 'public_head_seen', False), 'duplicate HEAD on one connection'
        self.public_head_seen = True
        self.send_response(200)
        self.send_header('Content-Length', '0')
        self.send_header('Connection', 'keep-alive')
        self.end_headers()
        self.close_connection = False
    def do_GET(self):
        authorized = self.authorized()
        if authorized and self.path == '/v1/models':
            with pathlib.Path('metadata-requests').open('a') as requests:
                requests.write('models\n')
        self.send_response(503 if mode == 'fail-confirmation' and self.path == '/v1/models' else (200 if authorized else 403))
        self.send_header('Content-Type', 'application/json')
        self.end_headers()
        if authorized and self.path == '/props':
            props = pathlib.Path('helper-props.json')
            self.wfile.write(props.read_bytes() if props.exists() else b'{}')
        else:
            self.wfile.write(b'{"data":[]}')
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        assert self.authorized() and body['cache_prompt'] is False
        pathlib.Path('generation-requested').touch()
        if pathlib.Path('expected-tools').exists():
            assert body.get('tools')
        expected_effort = pathlib.Path('expected-effort')
        if expected_effort.exists():
            assert body.get('reasoning_effort') == expected_effort.read_text()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        first = {'choices': [{'delta': {'content': 'scripted'}, 'finish_reason': None}]}
        self.wfile.write(('data: ' + json.dumps(first) + '\n\n').encode())
        self.wfile.flush()
        while pathlib.Path('hold-completion').exists():
            time.sleep(0.01)
        if body['messages'][-1]['content'] == 'wait':
            time.sleep(120)
        final = {'choices': [{'delta': {}, 'finish_reason': 'stop'}], 'usage': {'prompt_tokens': 2, 'completion_tokens': 1}}
        self.wfile.write(('data: ' + json.dumps(final) + '\n\ndata: [DONE]\n\n').encode())
http.server.HTTPServer.allow_reuse_address = True
server = http.server.HTTPServer(('127.0.0.1', args.port), Handler)
server.timeout = 0.02
pathlib.Path('listener-ready').touch()
if mode != 'no-hint':
    print(json.dumps(ready), flush=True)
    if mode == 'duplicate':
        print(json.dumps(ready), flush=True)
while not pathlib.Path('close-listener').exists():
    server.handle_request()
server.server_close()
pathlib.Path('listener-closed').touch()
# Retain the original process identity after relinquishing the endpoint.
while True:
    time.sleep(0.02)
