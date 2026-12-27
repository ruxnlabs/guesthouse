// SPDX-License-Identifier: MIT
//
// pipelines_test JOBS [FIRST], for check-pipelines.py: shaders through DXMT's converter in the forms its Direct3D 12 pipelines ask for (d3d12_pipeline_*.cpp),
// with LLVM's verifier, which the converter runs itself. No GPU. A job is a line: FORM ROOTSIG SHADER [SHADER [SHADER]].
//   vs, ps, cs   alone; ps in every kind of target format, sample mask, both blend sources
//   gs           vertex and geometry shader: folded, else as three functions for compute, list and strip
//   ts           vertex, hull and domain shader: mesh pipeline, and Metal's own tessellator
// Answers one line a compile: NUMBER ok|FAIL|refused WHAT: MESSAGE
#include "airconv_public.h"
#include <cstdio>
#include <cstring>
#include <fstream>
#include <functional>
#include <map>
#include <sstream>
#include <vector>

using Bytes = std::vector<unsigned char>;
static int job;
static const char *save;

static Bytes
read(const std::string &path) {
  std::ifstream f(path, std::ios::binary);
  Bytes b((std::istreambuf_iterator<char>(f)), {});
  if (b.empty())
    printf("%d FAIL no file %s\n", job, path.c_str()), exit(1);
  return b;
}

static uint32_t
u32(const Bytes &b, size_t at) {
  uint32_t v = 0;
  if (at + 4 <= b.size())
    memcpy(&v, &b[at], 4);
  return v;
}

static void
say(const char *how, const std::string &what, std::string message = {}) {
  for (auto &c : message)
    if (c == '\n')
      c = '~';
  printf("%d %s %s: %s\n", job, how, what.c_str(), message.c_str());
}

struct Shader {
  Bytes code;
  sm50_shader_t s{};
  MTL_SHADER_REFLECTION r{};
  Shader(const std::string &path) : code(read(path)) {}
  bool
  open(const char *what) {
    sm50_error_t e{};
    if (!SM50Initialize(code.data(), code.size(), &s, &r, &e))
      return true;
    say("FAIL", std::string(what) + " open", SM50GetErrorMessageString(e));
    return false;
  }
};

// The vertex shader's inputs, as a program's layout would feed them. kind: another set of formats.
static std::vector<SM50_IA_INPUT_ELEMENT>
layout(const Bytes &b, int kind) {
  std::vector<SM50_IA_INPUT_ELEMENT> out;
  for (uint32_t i = 0; i < u32(b, 28); i++) {
    size_t at = u32(b, 32 + 4 * i);
    bool one = !memcmp(&b[at], "ISG1", 4);
    if (!one && memcmp(&b[at], "ISGN", 4))
      continue;
    size_t step = one ? 32 : 24, p = at + 8 + u32(b, at + 12);
    for (uint32_t k = 0; k < u32(b, at + 8); k++, p += step) {
      size_t q = p + (one ? 4 : 0); // name, index, system value, type, register, masks
      uint32_t type = u32(b, q + 12);
      if (u32(b, q + 8) || u32(b, q + 16) >= 32)
        continue;
      static const uint32_t f[3] = {31, 9, 30}, u[3] = {36, 39, 3}, s[3] = {32, 35, 6};
      SM50_IA_INPUT_ELEMENT e{};
      e.reg = u32(b, q + 16), e.slot = k & 15, e.aligned_byte_offset = 4 * k;
      e.format = type == 1 ? u[kind] : type == 2 ? s[kind] : f[kind];
      e.step_function = k & 1, e.step_rate = 1;
      out.push_back(e);
    }
  }
  return out;
}

struct Arguments {
  SM50_SHADER_COMMON_DATA common{};
  SM50_SHADER_ROOT_SIGNATURE_DATA root{}, root2{};
  SM50_SHADER_IA_INPUT_LAYOUT_DATA ia{};
  std::vector<SM50_IA_INPUT_ELEMENT> elements;
  Arguments(const Bytes &rs) {
    common.type = SM50_SHADER_COMMON, common.metal_version = SM50_SHADER_METAL_320;
    root.type = SM50_SHADER_ROOT_SIGNATURE, root.bytecode = rs.data(), root.bytecode_length = rs.size();
    root2 = root, root2.type = SM50_SHADER_ROOT_SIGNATURE2;
    root.next = &common;
  }
  void
  inputs(const Bytes &vs, SM50_INDEX_BUFFER_FORMAT index, int kind = 0) {
    elements = layout(vs, kind);
    ia.type = SM50_SHADER_IA_INPUT_LAYOUT, ia.index_buffer_format = index;
    ia.elements = elements.data(), ia.num_elements = elements.size(), ia.slot_mask = 0;
    for (auto &e : elements)
      ia.slot_mask |= 1u << e.slot;
    ia.next = &common, root.next = &ia;
  }
};

static bool
compile(const std::string &what, const std::function<int(sm50_bitcode_t *, sm50_error_t *)> &f) {
  sm50_bitcode_t code{};
  sm50_error_t e{};
  if (f(&code, &e)) {
    auto m = SM50GetErrorMessageString(e);
    say(m.find("library is broken") != std::string::npos ? "FAIL" : "refused", what, m);
    return false;
  }
  SM50_COMPILED_BITCODE c{};
  SM50GetCompiledBitcode(code, &c);
  if (save) {
    std::string path = std::string(save) + "/" + std::to_string(job) + "-" + what + ".metallib";
    for (auto &x : path)
      if (x == ' ')
        x = '_';
    std::ofstream(path, std::ios::binary).write((const char *)(void *)c.Data, c.Size);
  }
  say("ok", what, std::to_string(c.Size));
  SM50DestroyBitcode(code);
  return true;
}
#define ARGS(x) reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&(x))

static void
pixel(const Bytes &rs, const std::string &path) {
  Shader ps(path);
  if (!ps.open("ps"))
    return;
  static const struct { const char *name; uint32_t format; } targets[] = {
      {"none", 0}, {"RGBA16F", 115}, {"RGBA8", 70}, {"R8", 10}, {"R32F", 55}, {"RG16F", 65}, {"RGBA8U", 73}, {"R32U", 53}, {"RGBA32I", 124}};
  for (auto &t : targets)
    for (int how = 0; how < (t.format == 115 ? 4 : 1); how++) {
      static const char *const names[] = {"", " two sources", " mask 1", " multisample"};
      Arguments a(rs);
      SM50_SHADER_PSO_PIXEL_SHADER_DATA d{};
      d.type = SM50_SHADER_PSO_PIXEL_SHADER, d.next = &a.common, a.root.next = &d;
      d.sample_mask = how == 2 ? 1 : ~0u, d.dual_source_blending = how == 1;
      if (how == 1 && !(ps.r.PixelShader.ValidRenderTargets & 2))
        continue;
      if (how == 3)
        a.common.flags = SM50_SHADER_FLAG_MULTISAMPLE;
      for (auto &f : d.pixel_formats)
        f = t.format;
      compile(std::string("ps to ") + t.name + names[how], [&](auto c, auto e) { return SM50Compile(ps.s, ARGS(a.root), "ps_main", c, e); });
    }
}

static void
vertex(const Bytes &rs, const std::string &path) {
  Shader vs(path);
  if (!vs.open("vs"))
    return;
  for (int kind = 0; kind < 3; kind++) {
    Arguments a(rs);
    a.inputs(vs.code, SM50_INDEX_BUFFER_FORMAT_NONE, kind);
    compile("vs formats " + std::to_string(kind), [&](auto c, auto e) { return SM50Compile(vs.s, ARGS(a.root), "vs_main", c, e); });
  }
}

static void
compute(const Bytes &rs, const std::string &path) {
  Shader cs(path);
  if (!cs.open("cs"))
    return;
  Arguments a(rs);
  a.root.next = nullptr, a.common.next = &a.root;
  compile("cs", [&](auto c, auto e) { return SM50Compile(cs.s, ARGS(a.common), "cs_main", c, e); });
}

static void
geometry(const Bytes &rs, const std::string &v, const std::string &g) {
  Shader vs(v), gs(g);
  sm50_shader_t folded{};
  MTL_SHADER_REFLECTION r{};
  sm50_error_t e{};
  uint32_t times = 1;
  if (!SM50InitializeFoldedVertexEx(vs.code.data(), vs.code.size(), gs.code.data(), gs.code.size(), &folded, &r, &e, &times)) {
    Arguments a(rs);
    a.inputs(vs.code, SM50_INDEX_BUFFER_FORMAT_NONE);
    compile("gs folded", [&](auto c, auto err) { return SM50Compile(folded, ARGS(a.root), "vs_main", c, err); });
  } else {
    say("note", "gs fold", SM50GetErrorMessageString(e));
  }
  // The pipeline asks for these only without a fold; here always.
  if (!vs.open("gs vs") || !gs.open("gs"))
    return;
  SM50_GEOMETRY_COMPUTE_LAYOUT l;
  if (SM50GetGeometryComputeLayout(vs.s, gs.s, &l))
    return say("refused", "gs layout");
  Arguments a(rs);
  a.inputs(vs.code, SM50_INDEX_BUFFER_FORMAT_DYNAMIC);
  SM50_SHADER_PSO_GEOMETRY_SHADER_DATA d{};
  d.type = SM50_SHADER_PSO_GEOMETRY_SHADER, d.next = &a.root;
  for (int strip = 0; strip < 2; strip++) {
    d.strip_topology = strip;
    compile(strip ? "gs vertex kernel strip" : "gs vertex kernel", [&](auto c, auto err) { return SM50CompileGeometryPipelineComputeVertex(vs.s, gs.s, ARGS(d), "vs_kernel", c, err); });
    compile(strip ? "gs geometry kernel strip" : "gs geometry kernel", [&](auto c, auto err) { return SM50CompileGeometryPipelineComputeGeometry(vs.s, gs.s, ARGS(d), "gs_kernel", c, err); });
  }
  Arguments n(rs);
  compile("gs draw vertex", [&](auto c, auto err) { return SM50CompileGeometryPipelineDrawVertex(gs.s, ARGS(n.root), "gs_draw_vertex", c, err); });
}

static void
tessellation(const Bytes &rs, const std::string &v, const std::string &h, const std::string &d) {
  Shader vs(v), hs(h), ds(d);
  if (!vs.open("ts vs") || !hs.open("hs") || !ds.open("ds"))
    return;
  Arguments a(rs);
  a.inputs(vs.code, SM50_INDEX_BUFFER_FORMAT_DYNAMIC);
  a.root2.next = &a.ia, a.root.next = &a.root2;
  SM50_SHADER_PSO_TESSELLATOR_DATA t{};
  t.type = SM50_SHADER_PSO_TESSELLATOR, t.next = &a.root, t.max_potential_tess_factor = ds.r.PostTessellator.MaxPotentialTessFactor;
  compile("ts mesh hull", [&](auto c, auto e) { return SM50CompileTessellationPipelineHull(vs.s, hs.s, ARGS(t), "vshs_main", c, e); });
  compile("ts mesh domain", [&](auto c, auto e) { return SM50CompileTessellationPipelineDomain(hs.s, ds.s, ARGS(t), "ds_main", c, e); });
  t.max_potential_tess_factor = 64;
  compile("ts hull kernel", [&](auto c, auto e) { return SM50CompileTessellationPipelineHullKernel(vs.s, hs.s, ARGS(t), "hull_kernel", c, e); });
  compile("ts patch vertex", [&](auto c, auto e) { return SM50CompileTessellationPipelineDomainPostTessellation(hs.s, ds.s, ARGS(t), "domain_vertex", c, e); });
}

int
main(int argc, char **argv) {
  setvbuf(stdout, nullptr, _IOLBF, 0);
  save = getenv("SAVE");
  std::ifstream jobs(argv[1]);
  std::string line;
  for (int first = argc > 2 ? atoi(argv[2]) : 0; std::getline(jobs, line); job++) {
    if (job < first)
      continue;
    std::istringstream in(line);
    std::string form, r, a, b, c;
    in >> form >> r >> a >> b >> c;
    printf("%d start\n", job);
    Bytes rs = read(r);
    if (form == "ps") pixel(rs, a);
    else if (form == "vs") vertex(rs, a);
    else if (form == "cs") compute(rs, a);
    else if (form == "gs") geometry(rs, a, b);
    else if (form == "ts") tessellation(rs, a, b, c);
  }
  puts("end");
}
