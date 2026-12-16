#!/usr/bin/env python3
"""Checks docs/openapi.yaml against towa-api's routes: every `.route(...)` method and path in
crates/towa-api/src/api is in the spec, and the spec has nothing the code does not serve.
The shapes of bodies are not checked (the handlers build JSON by hand); this only keeps the
two lists of operations equal. Needs PyYAML."""
import pathlib
import re
import sys

import yaml

ROOT = pathlib.Path(__file__).resolve().parent.parent
METHODS = ('get', 'post', 'put', 'patch', 'delete')


def routes():
    found = set()
    for f in sorted((ROOT / 'crates/towa-api/src/api').rglob('*.rs')):
        text = f.read_text()
        for m in re.finditer(r'\.route\(\s*"([^"]+)"', text):
            # The route's handlers: from after the path to the call's closing parenthesis.
            depth, i = 1, m.end()
            while depth and i < len(text):
                depth += {'(': 1, ')': -1}.get(text[i], 0)
                i += 1
            for method in re.findall(r'\b(get|post|put|patch|delete)\(', text[m.end():i]):
                found.add((method, m.group(1)))
    return found


def spec():
    d = yaml.safe_load((ROOT / 'docs/openapi.yaml').read_text())
    return {(m, p) for p, item in d['paths'].items() for m in item if m in METHODS}


code, documented = routes(), spec()
ok = True
for method, path in sorted(code - documented):
    print(f'not in docs/openapi.yaml: {method.upper()} {path}', file=sys.stderr)
    ok = False
for method, path in sorted(documented - code):
    print(f'in docs/openapi.yaml but not served: {method.upper()} {path}', file=sys.stderr)
    ok = False
if ok:
    print(f'docs/openapi.yaml: {len(code)} operations, as served')
sys.exit(0 if ok else 1)
