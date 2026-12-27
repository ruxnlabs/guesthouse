# SPDX-License-Identifier: MIT
"""A kernel for one ray generation shader does what the kernel for all of them
does, and nothing for another shader's record. So does one whose TraceRay sites
share a copy of the hit and miss shaders. usage: raygen.py TOOLS OUT,
after fixture.py"""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import os
import re
import struct
import subprocess
import sys

tools, out = map(Path, sys.argv[1:])
converter = os.environ.get('AIRCONVTEST', tools / 'airconv-mac/bin/airconvtest')
RAYGEN, INTERSECTION, ANY, CLOSEST, MISS, CALLABLE = range(7, 13)
stages = {'Full': RAYGEN, 'Shadow': RAYGEN, 'Opaque': RAYGEN, 'Dynamic': RAYGEN, 'Partly': RAYGEN, 'Endless': RAYGEN,
          'Clear': RAYGEN, 'Inline': RAYGEN, 'ClosestA': CLOSEST, 'ClosestB': CLOSEST, 'AnyA': ANY, 'AnyB': ANY,
          'MissA': MISS, 'MissB': MISS, 'CallA': CALLABLE}
# What each may run, by reading raygen.ll.
hits = {ANY, CLOSEST, MISS, INTERSECTION}
runs = {'Full': hits, 'Shadow': hits - {CLOSEST}, 'Opaque': hits - {ANY}, 'Dynamic': hits,
        'Partly': hits - {CLOSEST}, 'Endless': hits, 'Inline': hits, 'Clear': set(),
        'ClosestA': hits | {CALLABLE}, 'MissB': hits - {CLOSEST}}


def words(*v):
    return struct.pack('<%dI' % len(v), *v)


def key(name):
    h = 2166136261
    for b in name.encode():
        h = ((h ^ b) * 16777619) & 0xffffffff
    return h or 1


told = subprocess.run([converter, '--dxr-facts', out / 'raygen.dxil'], stdout=subprocess.PIPE, check=True).stdout
(out / 'raygen.facts').write_bytes(told)
told = {int(k): (int(s), int(r)) for k, s, r in (line.split() for line in told.split(b'\n') if line)}
want = {key(n): (s, sum(1 << k for k in runs.get(n, ()))) for n, s in stages.items()}
if told != want:
    sys.exit('raygen: FAIL, what the shaders may run is %s, not %s' % (told, want))


def reached(name):
    kinds, old = set(runs.get(name, ())), None
    while old != kinds:
        old = set(kinds)
        for n, s in stages.items():
            if s in kinds:
                kinds |= runs.get(n, set())
    return [name] + [n for n, s in stages.items() if s in kinds]


lib = (out / 'raygen.dxil').read_bytes()


COPY, SHARE = 0x40000000, 0x80000000


def state(name, names, only, flags=COPY):
    # b0,space1 of ClosestB at byte 32 of its record
    if only:  # the driver's order
        names = sorted(names, key=key)
    local = words(key('ClosestB'), 1, 0, 1, 0, 1) if 'ClosestB' in names else b''
    (out / (name + '.rt')).write_bytes(
        words(0x52585650, 1, 3, flags, 1, len(names), len(local) // 24, only) +
        b''.join(words(0, key(n), key(n)) for n in names) + local + words(len(lib)) + lib)


def host(name):
    """The kernel's AIR as functions of the host, with the ray query replaced."""
    path = out / (name + '.metallib')
    subprocess.run([converter, out / (name + '.rt'), path, 'cs_main', out / 'root.rts'], check=True,
                   stdout=subprocess.DEVNULL)
    data = path.read_bytes()
    start = data.index(b'BC\xc0\xde')
    length = struct.unpack_from('<I', data, start - 8)[0]
    ir = subprocess.run([tools / 'llvm15-mac/bin/llvm-dis', '-o', '-', '-'], input=data[start:start + length],
                        stdout=subprocess.PIPE, check=True).stdout.decode()
    if 'unreachable' in ir:
        sys.exit('raygen: FAIL, %s has an end that is unreachable' % name)
    ir = ir[re.search(r'^%', ir, re.M).start():]
    ir = re.sub(r' addrspace\(\d+\)| #\d+|^attributes .*$|^!.*$|, ![\w.]+ !\d+', '', ir, flags=re.M)
    ir = re.sub(r'@air\.(\w+)_intersection_query\.instancing\.triangle_data', r'@mock_\1', ir)
    ir = ir.replace('@air.get_global_id.i32', '@mock_get_global_id').replace('@cs_main(', f'@run_{name}(')
    (out / (name + '-host.ll')).write_text(ir)
    return ir.count('\n')


names = [n for n, s in stages.items() if s == RAYGEN]
state('all', list(stages), 0)
state('all_shared', list(stages), 0, SHARE)
for n in names:
    state(n, reached(n), key(n))
    state(n + '_shared', reached(n), key(n), SHARE)
# The driver takes the same shaders for each kernel.
reducer = out / 'reduce'
subprocess.run([os.environ.get('HOST_CXX', '/usr/bin/clang++'), '-std=c++17', '-Wall', '-Wextra', '-Werror',
                Path(__file__).parents[1] / 'dxr_kernels_test.cpp', '-o', reducer], check=True)
state('driver', list(stages), 0)
for n in names:
    subprocess.run([reducer.resolve(), out / 'driver.rt', out / 'raygen.facts', str(key(n)), out / 'reduced.rt'], check=True)
    if (out / 'reduced.rt').read_bytes() != (out / (n + '.rt')).read_bytes():
        sys.exit('raygen: FAIL, the driver makes another kernel of ' + n)
# Not the shader the kernel is for, more than one, or none
state('bad-other', reached('Clear'), key('Full'))
state('bad-two', ['Full'] + reached('Shadow'), key('Shadow'))
for bad in ('bad-other', 'bad-two'):
    p = subprocess.run([converter, out / (bad + '.rt'), out / 'bad.metallib', 'cs_main', out / 'root.rts'],
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if not p.returncode or b"own ray generation shader" not in p.stdout:
        sys.exit('raygen: FAIL, %s was accepted' % bad)
with ThreadPoolExecutor(3) as pool:
    kernels = [n + how for n in ['all'] + names for how in ('', '_shared')]
    lines = dict(zip(kernels, pool.map(host, kernels)))
print('raygen: lines of code', lines)
if not lines['Clear'] < lines['Shadow'] < lines['all'] or lines['Full_shared'] >= lines['Full']:
    sys.exit('raygen: FAIL, the kernels are not smaller')
exe = out / 'raygen-host'
subprocess.run([os.environ.get('HOST_CC', '/usr/bin/clang'), '-Wno-override-module', '-O1', '-Wall', '-Wextra',
                '-Werror', '-fsanitize=address,undefined', *(out / (n + '-host.ll') for n in kernels),
                Path(__file__).with_name('raygen.c'), '-o', exe], check=True)
sys.exit(subprocess.run([exe.resolve()], timeout=60).returncode)
