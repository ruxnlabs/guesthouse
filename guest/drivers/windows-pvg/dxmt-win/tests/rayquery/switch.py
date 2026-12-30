# SPDX-License-Identifier: MIT
"""A switch whose cases share a block: the library is sound and computes the
same. usage: switch.py TOOLS OUT"""
from pathlib import Path
import os
import re
import struct
import subprocess
import sys


def words(*v):
    return struct.pack('<%dI' % len(v), *v)


def chunk(tag, data):
    return b'DXBC' + bytes(16) + words(1, 44 + len(data), 1, 36) + tag + words(len(data)) + data


tools, out = map(Path, sys.argv[1:])
out.mkdir(parents=True, exist_ok=True)
here = Path(__file__).resolve().parent
dxil = out / 'switch.dxil'
rts = out / 'root.rts'
if not dxil.exists():
    bc = out / 'switch.bc'
    subprocess.run([tools / 'llvm15-mac/bin/llvm-as', '-o', str(bc), str(here / 'switch.ll')], check=True)
    code = bc.read_bytes()
    program = words(0x50065, 6 + len(code) // 4) + b'DXIL' + words(0x105, 16, len(code)) + code
    dxil.write_bytes(chunk(b'DXIL', program))
if not rts.exists():
    sig = words(1, 2, 24, 0, 64, 0, 3, 0, 48, 4, 0, 56, 0, 0, 0, 0)
    rts.write_bytes(chunk(b'RTS0', sig))

lib = out / 'switch.metallib'
subprocess.run([os.environ.get('AIRCONVTEST', tools / 'airconv-mac/bin/airconvtest'), dxil, lib,
                'cs_main', rts], check=True)
data = lib.read_bytes()
start = data.index(b'BC\xc0\xde')
length = struct.unpack_from('<I', data, start - 8)[0]
ir = subprocess.run([tools / 'llvm15-mac/bin/llvm-dis', '-o', '-', '-'], input=data[start:start + length],
                    stdout=subprocess.PIPE, check=True).stdout.decode()
# LLVM's reader of text verifies, that of bitcode does not.
if subprocess.run([tools / 'llvm15-mac/bin/llvm-as', '-o', '/dev/null', '-'], input=ir.encode()).returncode:
    sys.exit('switch: FAIL, the converter wrote a broken library')
ir = ir[re.search(r'^%', ir, re.M).start():]
ir = re.sub(r' addrspace\(\d+\)| #\d+|^attributes .*$|^!.*$|, ![\w.]+ !\d+', '', ir, flags=re.M)
ir = re.sub(r'@air\.get_global_id\.i32', '@thread', ir)
(out / 'switch-host.ll').write_text(ir)
(out / 'switch-host.c').write_text('''
#include <stdint.h>
#include <stdio.h>
static uint32_t at, words[8];
uint32_t thread(uint32_t axis) { return axis ? 0 : at; }
void cs_main(void *);
int main(void) {
  static const uint32_t want[8] = {0, 101, 102, 6, 8, 500, 12, 14};
  void *table[2] = {words, words};
  int bad = 0;
  for (at = 0; at < 8; at++) cs_main(table);
  for (at = 0; at < 8; at++) if (words[at] != want[at]) bad = printf("switch: %u gave %u, not %u\\n", at, words[at], want[at]);
  puts(bad ? "switch: FAIL" : "switch: ok");
  return bad != 0;
}
''')
subprocess.run([os.environ.get('HOST_CC', '/usr/bin/clang'), '-Wno-override-module', out / 'switch-host.ll', out / 'switch-host.c',
                '-o', out / 'switch-host'], check=True)
sys.exit(subprocess.run([(out / 'switch-host').resolve()], timeout=5).returncode)
