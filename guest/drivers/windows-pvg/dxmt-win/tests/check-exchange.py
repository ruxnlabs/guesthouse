#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Check that airconv retries Metal's weak texture atomic_compare_exchange.

Usage: python3 check-exchange.py TOOLS OUT
"""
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


SHADER = r'''target triple = "dxil-ms-dx"
%dx.types.Handle = type { i8* }
declare %dx.types.Handle @dx.op.createHandle(i32, i8, i32, i32, i1)
declare i32 @dx.op.threadId.i32(i32, i32)
declare i32 @dx.op.atomicCompareExchange.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32)
declare void @dx.op.rawBufferStore.i32(i32, %dx.types.Handle, i32, i32, i32, i32, i32, i32, i8, i32)

define void @main() {
  %tex = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 0, i32 0, i1 false)
  %out = call %dx.types.Handle @dx.op.createHandle(i32 57, i8 1, i32 1, i32 1, i1 false)
  %x = call i32 @dx.op.threadId.i32(i32 93, i32 0)
  %want = add i32 %x, 10
  %next = add i32 %x, 100
  %old = call i32 @dx.op.atomicCompareExchange.i32(i32 79, %dx.types.Handle %tex, i32 %x, i32 0, i32 undef, i32 %want, i32 %next)
  %off = mul i32 %x, 4
  call void @dx.op.rawBufferStore.i32(i32 140, %dx.types.Handle %out, i32 %off, i32 undef, i32 %old, i32 undef, i32 undef, i32 undef, i8 1, i32 4)
  ret void
}

!dx.shaderModel = !{!0}
!dx.entryPoints = !{!1}
!dx.resources = !{!2}
!0 = !{!"cs", i32 6, i32 5}
!1 = !{void ()* @main, !"main", null, !2, !8}
!2 = !{null, !3, null, null}
!3 = !{!4, !6}
!4 = !{i32 0, i8* undef, !"tex", i32 0, i32 0, i32 1, i32 2, i1 false, i1 false, i1 false, !5}
!5 = !{i32 0, i32 5}
!6 = !{i32 1, i8* undef, !"out", i32 0, i32 1, i32 1, i32 11, i1 false, i1 false, i1 false, null}
!8 = !{i32 4, !9}
!9 = !{i32 8, i32 1, i32 1}
'''

HOST_C = r'''
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

struct tex {
  uint32_t pixels[4];
  unsigned calls[4];
  bool always_fail[4];
};
static uint32_t tid;
uint32_t mock_id(uint32_t axis) { return axis ? 0 : tid; }

bool mock_cas(struct tex *t, uint32_t x, uint32_t y, uint32_t *want, uint32_t val) {
  (void)y;
  t->calls[x]++;
  const uint32_t texel[4] = {t->pixels[x], 0, 0, 1};
  // Compare all 4 channels (first attempt mismatches channel 3) and also fail
  // spuriously on the second call for pixel 1.
  if (!t->always_fail[x] && !memcmp(texel, want, sizeof(texel)) && !(x == 1 && t->calls[x] == 2)) {
    t->pixels[x] = val;
    return true;
  }
  memcpy(want, texel, sizeof(texel));
  return false;
}

void cs_main(void *);
int main(void) {
  struct tex t = {{10, 11, 99, 13}, {0, 0, 0, 0}, {false, false, false, true}};
  uint32_t out[4] = {0, 0, 0, 0};
  uint64_t table[8] = {(uint64_t)(uintptr_t)&t, 0, 0, 0, (uint64_t)(uintptr_t)out, sizeof(out), 0, 0};
  void *root[1] = {table};
  int bad = 0;
  for (tid = 0; tid < 4; tid++)
    cs_main(root);
  // x=0: succeeds on retry after 4-channel mismatch (2 calls)
  if (t.pixels[0] != 100 || out[0] != 10 || t.calls[0] != 2)
    bad = printf("FAIL x=0: pixel=%u out=%u calls=%u\n", t.pixels[0], out[0], t.calls[0]);
  // x=1: succeeds on retry after 4-channel mismatch + spurious weak failure (3 calls)
  if (t.pixels[1] != 101 || out[1] != 11 || t.calls[1] != 3)
    bad = printf("FAIL x=1: pixel=%u out=%u calls=%u\n", t.pixels[1], out[1], t.calls[1]);
  // x=2: channel 0 mismatch stops immediately (1 call)
  if (t.pixels[2] != 99 || out[2] != 99 || t.calls[2] != 1)
    bad = printf("FAIL x=2: pixel=%u out=%u calls=%u\n", t.pixels[2], out[2], t.calls[2]);
  // x=3: persistent weak failure stops at 64 retries (65 calls)
  if (t.pixels[3] != 13 || out[3] != 13 || t.calls[3] != 65)
    bad = printf("FAIL x=3: pixel=%u out=%u calls=%u\n", t.pixels[3], out[3], t.calls[3]);
  puts(bad ? "exchange: FAIL" : "exchange: ok");
  return bad != 0;
}
'''

tools, out = map(Path, sys.argv[1:3])
out.mkdir(parents=True, exist_ok=True)
llvm = tools / 'llvm15-mac/bin'
bc = out / 'exchange.bc'
subprocess.run([llvm / 'llvm-as', '-o', str(bc), '-'], input=SHADER.encode(), check=True)
code = bc.read_bytes()
dxil = out / 'exchange.dxil'
dxil.write_bytes(chunk(b'DXIL', words(0x50065, 6 + len(code) // 4) + b'DXIL' + words(0x105, 16, len(code)) + code))
# Single descriptor table with 2 UAVs (u0..u1).
rts = out / 'uav.rts'
rts.write_bytes(chunk(b'RTS0', words(1, 1, 24, 0, 64, 0, 0, 0, 36, 1, 44, 1, 2, 0, 0, 0)))

lib = out / 'exchange.metallib'
subprocess.run([os.environ.get('AIRCONVTEST', tools / 'airconv-mac/bin/airconvtest'), dxil, lib,
                'cs_main', rts], check=True)
data = lib.read_bytes()
start = data.index(b'BC\xc0\xde')
length = struct.unpack_from('<I', data, start - 8)[0]
ir = subprocess.run([llvm / 'llvm-dis', '-o', '-', '-'], input=data[start:start + length],
                    stdout=subprocess.PIPE, check=True).stdout.decode()
if subprocess.run([llvm / 'llvm-as', '-o', '/dev/null', '-'], input=ir.encode()).returncode:
    sys.exit('exchange: FAIL, converted library failed verification')

ir = ir[re.search(r'^%', ir, re.M).start():]
ir = re.sub(r'^declare .*$|^!.*$|^attributes .*$|^; .*$', '', ir, flags=re.M)
ir = re.sub(r' addrspace\(\d+\)| #\d+|, ![\w.]+ !\d+', '', ir)
standin = '''
declare i32 @mock_id(i32)
declare i1 @mock_cas(%struct._texture_2d_t*, i32, i32, i32*, i32)
define linkonce_odr i32 @air.get_global_id.i32(i32 %i) {
  %r = call i32 @mock_id(i32 %i)
  ret i32 %r
}
define linkonce_odr i1 @air.atomic_compare_exchange_weak_explicit_texture_2d.u.v4i32(
    %struct._texture_2d_t* %t, <2 x i32> %p, <4 x i32>* %e, <4 x i32> %c, i32 %o1, i32 %o2, i32 %a) {
  %x = extractelement <2 x i32> %p, i32 0
  %y = extractelement <2 x i32> %p, i32 1
  %v = extractelement <4 x i32> %c, i32 0
  %w = getelementptr <4 x i32>, <4 x i32>* %e, i32 0, i32 0
  %r = call i1 @mock_cas(%struct._texture_2d_t* %t, i32 %x, i32 %y, i32* %w, i32 %v)
  ret i1 %r
}
'''
(out / 'exchange-host.ll').write_text(ir + standin)
(out / 'exchange-host.c').write_text(HOST_C)
subprocess.run([os.environ.get('HOST_CC', '/usr/bin/clang'), '-Wall', '-Wextra', '-Werror',
                '-Wno-override-module', out / 'exchange-host.ll', out / 'exchange-host.c',
                '-o', out / 'exchange-host'], check=True)
sys.exit(subprocess.run([(out / 'exchange-host').resolve()], timeout=5).returncode)
