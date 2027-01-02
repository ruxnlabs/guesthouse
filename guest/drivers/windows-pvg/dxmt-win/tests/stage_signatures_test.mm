// SPDX-License-Identifier: MIT
//
// Regression test for AirConv DXBC producer/consumer stage signature matching
// (geometry shaders, tessellation domain shaders, packed/unwritten/stripped OSGN,
// and draw-vertex clip distance semantics), verified with Metal 4 pipeline creation.
#import <Metal/Metal.h>

#include "airconv_public.h"

#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <string>
#include <vector>

namespace {

std::vector<uint8_t>
read_file(const char *path) {
  std::ifstream f(path, std::ios::binary | std::ios::ate);
  if (!f) {
    fprintf(stderr, "cannot open %s\n", path);
    exit(2);
  }
  auto sz = f.tellg();
  std::vector<uint8_t> buf(static_cast<size_t>(sz));
  f.seekg(0);
  f.read(reinterpret_cast<char *>(buf.data()), sz);
  return buf;
}

std::string
take_error(sm50_error_t err) {
  if (!err)
    return "no error message";
  size_t n = SM50GetErrorMessage(err, nullptr, 0);
  std::string s(n, '\0');
  if (n)
    SM50GetErrorMessage(err, s.data(), n);
  SM50FreeError(err);
  while (!s.empty() && s.back() == '\0')
    s.pop_back();
  return s;
}

sm50_shader_t
init_shader(const char *path) {
  auto bytes = read_file(path);
  sm50_shader_t sh = nullptr;
  MTL_SHADER_REFLECTION refl{};
  sm50_error_t err = nullptr;
  if (SM50Initialize(bytes.data(), bytes.size(), &sh, &refl, &err)) {
    fprintf(stderr, "SM50Initialize(%s) failed: %s\n", path, take_error(err).c_str());
    exit(1);
  }
  return sh;
}

id<MTLLibrary>
lib_from_bitcode(id<MTLDevice> dev, sm50_bitcode_t bc, const char *label) {
  SM50_COMPILED_BITCODE out{};
  SM50GetCompiledBitcode(bc, &out);
  dispatch_data_t dd = dispatch_data_create(out.Data, out.Size, dispatch_get_main_queue(),
                                            DISPATCH_DATA_DESTRUCTOR_DEFAULT);
  NSError *err = nil;
  id<MTLLibrary> lib = [dev newLibraryWithData:dd error:&err];
  SM50DestroyBitcode(bc);
  if (!lib) {
    fprintf(stderr, "newLibraryWithData(%s) failed: %s\n", label,
            err ? err.localizedDescription.UTF8String : "?");
    return nil;
  }
  return lib;
}

SM50_SHADER_COMMON_DATA
common_args() {
  SM50_SHADER_COMMON_DATA c{};
  c.type = SM50_SHADER_COMMON;
  c.next = nullptr;
  c.metal_version = SM50_SHADER_METAL_320;
  c.flags = SM50_SHADER_FLAG{};
  return c;
}

MTL4LibraryFunctionDescriptor *
fn_desc(id<MTLLibrary> lib, NSString *name) {
  MTL4LibraryFunctionDescriptor *d = [MTL4LibraryFunctionDescriptor new];
  d.library = lib;
  d.name = name;
  return d;
}

bool
build_mesh_pso(id<MTL4Compiler> comp, id<MTLLibrary> olib, NSString *oname,
               id<MTLLibrary> mlib, NSString *mname,
               id<MTLLibrary> flib, NSString *fname,
               const char *tag) {
  MTL4MeshRenderPipelineDescriptor *d = [MTL4MeshRenderPipelineDescriptor new];
  if (olib)
    d.objectFunctionDescriptor = fn_desc(olib, oname);
  d.meshFunctionDescriptor = fn_desc(mlib, mname);
  d.fragmentFunctionDescriptor = fn_desc(flib, fname);
  d.payloadMemoryLength = 16256;
  d.rasterSampleCount = 1;
  d.rasterizationEnabled = YES;
  d.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
  NSError *err = nil;
  id<MTLRenderPipelineState> pso = [comp newRenderPipelineStateWithDescriptor:d
                                                          compilerTaskOptions:nil
                                                                        error:&err];
  if (!pso) {
    printf("FAIL %s: %s\n", tag, err ? err.localizedDescription.UTF8String : "?");
    return false;
  }
  printf("PASS %s\n", tag);
  return true;
}

bool
build_render_pso(id<MTL4Compiler> comp, id<MTLLibrary> vlib, NSString *vname,
                 id<MTLLibrary> flib, NSString *fname, const char *tag) {
  MTL4RenderPipelineDescriptor *d = [MTL4RenderPipelineDescriptor new];
  d.vertexFunctionDescriptor = fn_desc(vlib, vname);
  d.fragmentFunctionDescriptor = fn_desc(flib, fname);
  d.rasterSampleCount = 1;
  d.rasterizationEnabled = YES;
  d.inputPrimitiveTopology = MTLPrimitiveTopologyClassTriangle;
  d.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
  NSError *err = nil;
  id<MTLRenderPipelineState> pso = [comp newRenderPipelineStateWithDescriptor:d
                                                          compilerTaskOptions:nil
                                                                        error:&err];
  if (!pso) {
    printf("FAIL %s: %s\n", tag, err ? err.localizedDescription.UTF8String : "?");
    return false;
  }
  printf("PASS %s\n", tag);
  return true;
}

int
test_gs_case(id<MTLDevice> dev, id<MTL4Compiler> comp, const char *tag,
             const char *vs_path, const char *gs_path, const char *ps_path,
             bool also_draw_vertex) {
  sm50_shader_t vs = init_shader(vs_path);
  sm50_shader_t gs = init_shader(gs_path);
  sm50_shader_t ps = init_shader(ps_path);
  auto common = common_args();
  SM50_SHADER_PSO_GEOMETRY_SHADER_DATA gs_data{};
  gs_data.type = SM50_SHADER_PSO_GEOMETRY_SHADER;
  gs_data.next = &common;
  gs_data.strip_topology = false;

  sm50_bitcode_t obc = nullptr, mbc = nullptr, fbc = nullptr, vbc = nullptr;
  sm50_error_t err = nullptr;
  int failed = 0;

  if (SM50Compile(ps, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&common),
                  "ps_main", &fbc, &err)) {
    printf("FAIL %s (compile ps): %s\n", tag, take_error(err).c_str());
    failed = 1;
  }
  if (!failed && SM50CompileGeometryPipelineVertex(
                     vs, gs, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&gs_data),
                     "obj_main", &obc, &err)) {
    printf("FAIL %s (compile obj): %s\n", tag, take_error(err).c_str());
    failed = 1;
  }
  if (!failed && SM50CompileGeometryPipelineGeometry(
                     vs, gs, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&gs_data),
                     "mesh_main", &mbc, &err)) {
    printf("FAIL %s (compile mesh): %s\n", tag, take_error(err).c_str());
    failed = 1;
  }

  id<MTLLibrary> flib = fbc ? lib_from_bitcode(dev, fbc, "ps") : nil;
  id<MTLLibrary> olib = obc ? lib_from_bitcode(dev, obc, "obj") : nil;
  id<MTLLibrary> mlib = mbc ? lib_from_bitcode(dev, mbc, "mesh") : nil;
  if (!failed && (!olib || !mlib || !flib ||
                  !build_mesh_pso(comp, olib, @"obj_main", mlib, @"mesh_main", flib, @"ps_main", tag))) {
    failed = 1;
  }

  if (also_draw_vertex && flib) {
    std::string dv_tag = std::string(tag) + "_draw_vertex";
    if (SM50CompileGeometryPipelineDrawVertex(
            gs, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&common),
            "dv_main", &vbc, &err)) {
      printf("FAIL %s (compile draw_vertex): %s\n", dv_tag.c_str(), take_error(err).c_str());
      failed = 1;
    } else {
      id<MTLLibrary> vlib = lib_from_bitcode(dev, vbc, "dv");
      if (!vlib || !build_render_pso(comp, vlib, @"dv_main", flib, @"ps_main", dv_tag.c_str()))
        failed = 1;
    }
  }

  SM50Destroy(vs);
  SM50Destroy(gs);
  SM50Destroy(ps);
  return failed;
}

int
test_ds_case(id<MTLDevice> dev, id<MTL4Compiler> comp, const char *tag,
             const char *vs_path, const char *hs_path, const char *ds_path, const char *ps_path) {
  sm50_shader_t vs = init_shader(vs_path);
  sm50_shader_t hs = init_shader(hs_path);
  sm50_shader_t ds = init_shader(ds_path);
  sm50_shader_t ps = init_shader(ps_path);
  auto common = common_args();
  SM50_SHADER_PSO_TESSELLATOR_DATA ts_data{};
  ts_data.type = SM50_SHADER_PSO_TESSELLATOR;
  ts_data.next = &common;
  ts_data.max_potential_tess_factor = 4;

  sm50_bitcode_t hbc = nullptr, dbc = nullptr, fbc = nullptr, pbc = nullptr;
  sm50_error_t err = nullptr;
  int failed = 0;

  if (SM50Compile(ps, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&common),
                  "ps_main", &fbc, &err)) {
    printf("FAIL %s (compile ps): %s\n", tag, take_error(err).c_str());
    failed = 1;
  }
  if (!failed && SM50CompileTessellationPipelineHull(
                     vs, hs, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&ts_data),
                     "hs_main", &hbc, &err)) {
    printf("FAIL %s (compile hs): %s\n", tag, take_error(err).c_str());
    failed = 1;
  }
  if (!failed && SM50CompileTessellationPipelineDomain(
                     hs, ds, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&ts_data),
                     "ds_main", &dbc, &err)) {
    printf("FAIL %s (compile ds): %s\n", tag, take_error(err).c_str());
    failed = 1;
  }
  id<MTLLibrary> flib = fbc ? lib_from_bitcode(dev, fbc, "ps") : nil;
  id<MTLLibrary> hlib = hbc ? lib_from_bitcode(dev, hbc, "hs") : nil;
  id<MTLLibrary> dlib = dbc ? lib_from_bitcode(dev, dbc, "ds") : nil;
  if (!failed && (!hlib || !dlib || !flib ||
                  !build_mesh_pso(comp, hlib, @"hs_main", dlib, @"ds_main", flib, @"ps_main", tag))) {
    failed = 1;
  }

  // Also test native post-tessellation domain vertex function against the same PS.
  if (flib) {
    std::string pt_tag = std::string(tag) + "_post_tess";
    if (SM50CompileTessellationPipelineDomainPostTessellation(
            hs, ds, reinterpret_cast<SM50_SHADER_COMPILATION_ARGUMENT_DATA *>(&common),
            "ds_pt_main", &pbc, &err)) {
      printf("FAIL %s (compile post_tess): %s\n", pt_tag.c_str(), take_error(err).c_str());
      failed = 1;
    } else {
      id<MTLLibrary> plib = lib_from_bitcode(dev, pbc, "ds_pt");
      if (!plib) {
        failed = 1;
      } else {
        MTLRenderPipelineDescriptor *d = [MTLRenderPipelineDescriptor new];
        d.vertexFunction = [plib newFunctionWithName:@"ds_pt_main"];
        d.fragmentFunction = [flib newFunctionWithName:@"ps_main"];
        d.tessellationFactorScaleEnabled = NO;
        d.tessellationFactorFormat = MTLTessellationFactorFormatHalf;
        d.tessellationControlPointIndexType = MTLTessellationControlPointIndexTypeNone;
        d.tessellationFactorStepFunction = MTLTessellationFactorStepFunctionPerPatch;
        d.tessellationOutputWindingOrder = MTLWindingClockwise;
        d.tessellationPartitionMode = MTLTessellationPartitionModeInteger;
        d.maxTessellationFactor = 4;
        d.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
        NSError *merr = nil;
        id<MTLRenderPipelineState> pso = [dev newRenderPipelineStateWithDescriptor:d error:&merr];
        if (!pso) {
          printf("FAIL %s: %s\n", pt_tag.c_str(), merr ? merr.localizedDescription.UTF8String : "?");
          failed = 1;
        } else {
          printf("PASS %s\n", pt_tag.c_str());
        }
      }
    }
  }

  SM50Destroy(vs);
  SM50Destroy(hs);
  SM50Destroy(ds);
  SM50Destroy(ps);
  return failed;
}

} // namespace

int
main(int argc, char **argv) {
  setvbuf(stdout, nullptr, _IONBF, 0);
  if (argc < 2) {
    fprintf(stderr, "usage: %s DIR\n", argv[0]);
    return 2;
  }
  @autoreleasepool {
    id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
    if (!dev || ![dev supportsFamily:MTLGPUFamilyMetal4]) {
      fprintf(stderr, "Metal 4 device required\n");
      return 77;
    }
    NSError *err = nil;
    id<MTL4Compiler> comp = [dev newCompilerWithDescriptor:[MTL4CompilerDescriptor new] error:&err];
    if (!comp) {
      fprintf(stderr, "newCompilerWithDescriptor failed: %s\n",
              err ? err.localizedDescription.UTF8String : "?");
      return 1;
    }

    std::string dir = argv[1];
    int failures = 0;
    failures += test_gs_case(dev, comp, "gs_stripped_osgn",
                             (dir + "/vs_uv_pos_layer.dxbc").c_str(),
                             (dir + "/gs_stripped_osgn.dxbc").c_str(),
                             (dir + "/ps_uv_pos_layer.dxbc").c_str(),
                             true);
    failures += test_gs_case(dev, comp, "gs_packed_osgn",
                             (dir + "/vs_packed.dxbc").c_str(),
                             (dir + "/gs_packed_osgn.dxbc").c_str(),
                             (dir + "/ps_packed.dxbc").c_str(),
                             true);
    failures += test_gs_case(dev, comp, "gs_unwritten_osgn",
                             (dir + "/vs_uv_pos_layer.dxbc").c_str(),
                             (dir + "/gs_unwritten_osgn.dxbc").c_str(),
                             (dir + "/ps_uv_pos_layer.dxbc").c_str(),
                             true);
    failures += test_gs_case(dev, comp, "gs_clip_distance",
                             (dir + "/vs_clip.dxbc").c_str(),
                             (dir + "/gs_clip.dxbc").c_str(),
                             (dir + "/ps_clip.dxbc").c_str(),
                             true);
    failures += test_ds_case(dev, comp, "ds_stripped_osgn",
                             (dir + "/vs_tess.dxbc").c_str(),
                             (dir + "/hs_tess.dxbc").c_str(),
                             (dir + "/ds_stripped_osgn.dxbc").c_str(),
                             (dir + "/ps_uv_pos.dxbc").c_str());

    printf("stage_signatures_test: %d failures (AIRCONV_VERSION=%d)\n", failures, AIRCONV_VERSION);
    return failures ? 1 : 0;
  }
}
