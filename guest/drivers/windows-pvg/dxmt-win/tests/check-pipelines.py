# SPDX-License-Identifier: MIT
"""Take shaders through the converter in every form a Direct3D 12 pipeline asks for, on the CPU.

python3 check-pipelines.py ROOT OUT [SHADERS [SIGNATURES]]: after airconv-build.sh ROOT airconv_mac. Every pair of a
vertex and a geometry shader that fit goes through the fold and the three functions for compute, every tessellation
set through both of its pipelines, a pixel shader to each kind of target. LLVM's verifier looks at each library; what
Metal's compiler says of it is not known here. SHADERS: a folder of a program's shader containers, else the ones in
sm6/. SIGNATURES: a folder of its root signatures (*.rs serialized parts, *rootsig.bin containers), if the two made
here lack something a shader reads."""
import collections
import os
import re
import struct
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
root, out = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
here = Path(__file__).resolve().parent
given = [Path(p).resolve() for p in sys.argv[3:5]]
out.mkdir(parents=True, exist_ok=True)
MISSING = re.compile('descriptor for (resource|(64-bit )?atomic operation)|root signature|TLAS binding')  # this signature lacks something the shader reads
mac, llvm = root / '.tools/airconv-mac', root / '.tools/llvm15-mac/lib'
build = (here.parent / 'airconv-build.sh').read_text()
libraries = re.search(r'LLVM_LIBS="(.*?)"', build, re.S)[1].split()
pipes = out / 'pipelines'
subprocess.run(['clang++', '-std=c++20', '-O1', '-mmacosx-version-min=14.0', '-DAIRCONV_STATIC', '-I', mac / 'include',
                here / 'pipelines_test.cpp', '-o', pipes, mac / 'lib/libairconv.a', '-L', llvm,
                *('-l' + l for l in libraries)], check=True)
if given:
    shaders = given[0]
else:
    shaders = out / 'shaders'
    shaders.mkdir(exist_ok=True)
    for header in sorted((here.parent / 'sm6').glob('*.h')):
        for name, body in re.findall(r'unsigned char (\w+)\[\] = \{(.*?)\};', header.read_text(), re.S):
            (shaders / name).write_bytes(bytes(int(x, 0) for x in re.findall(r'0x[0-9a-fA-F]+|\d+', body)))

def words(*v):
    return struct.pack('<%dI' % len(v), *(x & 0xffffffff for x in v))

def boxed(part):
    return b'DXBC' + bytes(16) + words(1, 44 + len(part), 1, 36) + b'RTS0' + words(len(part)) + part

def signature(params):
    """version 1.0; a parameter is ('table', kind, count) or ('cbv', register)"""
    head, body = b'', b''
    at = 24 + 12 * len(params)
    for p in params:
        if p[0] == 'table':
            data = words(1, at + len(body) + 8, p[1], p[2], 0, 0, 0)
            head += words(0, 0, at + len(body))
        else:
            data = words(p[1], 0); head += words(2, 0, at + len(body))
        body += data
    return boxed(words(1, len(params), 24, 0, 0, 0) + head + body)
rs = out / 'rs'; rs.mkdir(exist_ok=True)
(rs / 'tables').write_bytes(signature([('table', 2, 64), ('table', 0, 128), ('table', 1, 64), ('table', 3, 32)]))
(rs / 'root').write_bytes(signature([('cbv', i) for i in range(14)] + [('table', 0, 128), ('table', 1, 64), ('table', 3, 32)]))
real = []
if len(given) > 1:
    for p in sorted(given[1].glob('*.rs')):
        (rs / p.stem).write_bytes(boxed(p.read_bytes()))
        real.append(p.stem)
    for p in sorted(given[1].glob('*rootsig.bin')):
        (rs / p.stem).write_bytes(p.read_bytes())
        real.append(p.stem)
def sig(d, *tags):
    r = {}
    for o in struct.unpack_from('<%dI' % struct.unpack_from('<I', d, 28)[0], d, 32):
        t = d[o:o + 4].decode('latin1')
        if t[:3] in tags:
            wide = t[3] == '1'; pre = 4 if wide else 4 if t[3] == '5' else 0; step = 24 + pre + (4 if wide else 0)
            n = struct.unpack_from('<I', d, o + 8)[0]; p = o + 8 + struct.unpack_from('<I', d, o + 12)[0]
            for k in range(n):
                name, index, _, _, reg = struct.unpack_from('<5I', d, p + pre + k * step); q = o + 8 + name
                r[(d[q:d.index(b'\0', q)].decode().upper(), index)] = reg
    return r
kinds = collections.defaultdict(dict)
for p in sorted(shaders.iterdir()):
    d = p.read_bytes()
    if d[:4] != b'DXBC': continue
    for o in struct.unpack_from('<%dI' % struct.unpack_from('<I', d, 28)[0], d, 32):
        if d[o:o + 4] in (b'SHEX', b'SHDR', b'DXIL'):
            k = struct.unpack_from('<I', d, o + 8)[0] >> 16
            if k < 6: kinds['ps vs gs hs ds cs'.split()[k]][p] = d
print({k: len(v) for k, v in kinds.items()})
feeds = lambda a, b: all(a.get(k) == r for k, r in b.items() if k[0] not in ('SV_PRIMITIVEID', 'SV_GSINSTANCEID'))
units = [(k, p) for k in ('ps', 'vs', 'cs') for p in kinds[k]]
for g, d in kinds['gs'].items():
    units += [('gs', v, g) for v, e in kinds['vs'].items() if feeds(sig(e, 'OSG'), sig(d, 'ISG'))]
for h, d in kinds['hs'].items():
    for t, e in kinds['ds'].items():
        if feeds({**sig(d, 'OSG'), **sig(d, 'PCS')}, {**sig(e, 'ISG')}):
            units += [('ts', v, h, t) for v, f in kinds['vs'].items() if feeds(sig(f, 'OSG'), sig(d, 'ISG'))]
print(collections.Counter(u[0] for u in units))
def go(jobs, name):
    """[(unit, rs)] -> {(unit, rs): [(how, what, message)]}, going on after a crash"""
    f = out / (name + '.jobs'); f.write_text(''.join(' '.join(map(str, (u[0], rs / r, *u[1:]))) + '\n' for u, r in jobs))
    res = collections.defaultdict(list); first = 0
    while first < len(jobs):
        try: r = subprocess.run([pipes, f, str(first)], capture_output=True, text=True, errors='replace', timeout=600)
        except subprocess.TimeoutExpired as e: r = subprocess.CompletedProcess([], 'time', (e.stdout or b'').decode(), '')
        last = first
        for l in r.stdout.splitlines():
            m = re.match(r'(\d+) (\w+) ?([^:]*):? ?(.*)', l)
            if not m: continue
            last = int(m[1])
            if m[2] != 'start': res[jobs[last]].append((m[2], m[3], m[4]))
        if r.stdout.rstrip().endswith('end'): break
        res[jobs[last]].append(('CRASH', 'after ' + (res[jobs[last]][-1][1] if res[jobs[last]] else 'the start'), f'{r.returncode} {r.stderr[-300:]}'))
        first = last + 1
    return res
def spread(jobs, tag):
    n = 6; parts = [jobs[i::n * 4] for i in range(n * 4)]; res = {}
    with ThreadPoolExecutor(n) as ex:
        for r in ex.map(go, [p for p in parts if p], [f'{tag}{i}' for i in range(n * 4)]): res.update(r)
    return res
res = spread([(u, r) for u in units for r in ('tables', 'root')], 'made')
alone = {u for u, _ in res if not all(any(MISSING.search(x[2]) for x in res[(u, r)]) for r in ('tables', 'root'))}
res = {k: v for k, v in res.items() if not any(MISSING.search(x[2]) for x in v)}
print('with all they read in one of the two made signatures:', len(alone), 'of', len(units))
if not real:
    for u in units:
        if u not in alone:
            print('not tried:', *(p.name if isinstance(p, Path) else p for p in u))
if real:
    left = {u: list(real) for u in units}; good = collections.Counter()
    while left:
        jobs = [(u, r) for u, c in left.items() for r in c[:4]]
        for (u, r), v in spread(jobs, 'real').items():
            if any(x[0] == 'refused' and MISSING.search(x[2]) for x in v): continue
            res[(u, r)] = v; good[u] += 1
        left = {u: c[4:] for u, c in left.items() if good[u] < 2 and c[4:]}
    print('with a root signature of the program:', sum(u in good for u in units), 'of', len(units))
    print('with none at all:', len(set(units) - alone - set(good)))
count = collections.Counter(); faults = collections.defaultdict(list)
for (u, r), v in res.items():
    for how, what, m in v:
        count[(u[0], how)] += 1
        if how in ('FAIL', 'refused', 'CRASH'):
            faults[(how, what, re.sub(r'0x[0-9a-f]+|%\S+|\d+', '#', m)[:170])].append((u, r, m))
for k in sorted(count): print(*k, count[k])
with open(out / 'faults.txt', 'w') as f:
    for k, v in sorted(faults.items(), key=lambda x: -len(x[1])):
        units_ = {u for u, _, _ in v}
        print(f'{len(v):5} compiles, {len(units_):4} shaders or sets | {" | ".join(k)}')
        f.write(f'{k}\n' + ''.join(f'   {" ".join(p.name if isinstance(p, Path) else p for p in u)} rs {r}: {m[:600]}\n' for u, r, m in v))
print('pipelines:', 'FAIL' if faults else 'PASS')
sys.exit(bool(faults))
