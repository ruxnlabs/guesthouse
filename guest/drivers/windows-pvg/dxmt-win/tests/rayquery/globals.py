# SPDX-License-Identifier: MIT
"""Shaders of one library that share a variable of the module: each call has its
own copy. usage: globals.py TOOLS OUT, after fixture.py"""
from pathlib import Path
import os
import re
import struct
import subprocess
import sys

tools, out = map(Path, sys.argv[1:])
converter = os.environ.get('AIRCONVTEST', tools / 'airconv-mac/bin/airconvtest')


def words(*v):
    return struct.pack('<%dI' % len(v), *v)


def key(name):
    h = 2166136261
    for b in name.encode():
        h = ((h ^ b) * 16777619) & 0xffffffff
    return h or 1


def convert(library, name):
    lib = (out / (library + '.dxil')).read_bytes()
    (out / (name + '.rt')).write_bytes(
        words(0x52585650, 1, 1, 0, 1, 3, 0, key('Generate')) +
        b''.join(words(0, key(n), key(n)) for n in ('Generate', 'Inner', 'Outer')) + words(len(lib)) + lib)
    return subprocess.run([converter, out / (name + '.rt'), out / (name + '.metallib'), 'cs_main', out / 'root.rts'],
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)


good = convert('globals', 'globals')
if good.returncode:
    sys.exit('globals: FAIL, not converted: ' + good.stdout.decode())
# A function of the library that a shader calls would need the shader's copy.
bad = convert('globals-called', 'globals-called')
if not bad.returncode or b'used by a function that is called' not in bad.stdout:
    sys.exit('globals: FAIL, a variable shared with a called function was accepted: %s' % bad.stdout.decode())
data = (out / 'globals.metallib').read_bytes()
start = data.index(b'BC\xc0\xde')
length = struct.unpack_from('<I', data, start - 8)[0]
ir = subprocess.run([tools / 'llvm15-mac/bin/llvm-dis', '-o', '-', '-'], input=data[start:start + length],
                    stdout=subprocess.PIPE, check=True).stdout.decode()
ir = ir[re.search(r'^%', ir, re.M).start():]
ir = re.sub(r' addrspace\(\d+\)| #\d+|^attributes .*$|^!.*$|, ![\w.]+ !\d+', '', ir, flags=re.M)
(out / 'globals-host.ll').write_text(ir.replace('@air.get_global_id.i32', '@thread'))
(out / 'globals-host.c').write_text('''
#include <stdint.h>
#include <stdio.h>
static uint32_t at;
uint32_t thread(uint32_t axis) { return axis ? 0 : at; }
void cs_main(void *);
int main(void) {
  uint32_t raygen[8] = {%uu}, call[2][8] = {{%uu}, {%uu}}, bad = 0;
  struct { uint64_t table[11]; uint32_t extent[3], pad, foreign, more; } d = {
    {(uintptr_t)raygen, 32, 0, 0, 0, 0, 0, 0, (uintptr_t)call, 64, 32}, {8, 1, 1}, 0, 0, 0};
  for (at = 0; at < 8; at++) {
    uint32_t got[4] = {0}, want[4] = {7, 77760, 100, at + 5};
    void *args[3] = {0, got, &d};
    cs_main(args);
    for (int i = 0; i < 4; i++)
      if (got[i] != want[i]) bad = printf("globals: thread %%u, word %%d is %%u, not %%u\\n", at, i, got[i], want[i]);
  }
  puts(bad || d.foreign ? "globals: FAIL" : "globals: ok");
  return bad || d.foreign;
}
''' % (key('Generate'), key('Inner'), key('Outer')))
subprocess.run([os.environ.get('HOST_CC', '/usr/bin/clang'), '-Wno-override-module', '-fsanitize=address,undefined',
                out / 'globals-host.ll', out / 'globals-host.c', '-o', out / 'globals-host'], check=True)
sys.exit(subprocess.run([(out / 'globals-host').resolve()], timeout=20).returncode)
