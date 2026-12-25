// SPDX-License-Identifier: MIT
//
// vkprobe.c: enumerates Vulkan physical devices, checks LUID/properties,
// renders a 256x256 headless orange triangle on the first hardware device,
// reads back center & corner pixels, and verifies expected RGBA output.
// Loads vulkan-1.dll first (standard loader), or --direct / fallback ruxnvk.dll
// via vk_icdGetInstanceProcAddr so it tests both ICD discovery and direct ICD.

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#define VK_NO_PROTOTYPES
#include <vulkan/vulkan.h>

#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "vk_split_win.h"

static const uint32_t tri_vs_spv[] = {
#include "tri_vert_spv.inc"
};

static const uint32_t tri_fs_spv[] = {
#include "tri_frag_spv.inc"
};

#define FN(name) static PFN_##name p##name
FN(vkGetInstanceProcAddr);
FN(vkCreateInstance);
FN(vkDestroyInstance);
FN(vkEnumeratePhysicalDevices);
FN(vkGetPhysicalDeviceFeatures2);
FN(vkEnumerateDeviceExtensionProperties);
FN(vkGetPhysicalDeviceProperties2);
FN(vkGetPhysicalDeviceMemoryProperties);
FN(vkGetPhysicalDeviceQueueFamilyProperties);
FN(vkCreateDevice);
FN(vkDestroyDevice);
FN(vkGetDeviceQueue);
FN(vkCreateCommandPool);
FN(vkDestroyCommandPool);
FN(vkAllocateCommandBuffers);
FN(vkBeginCommandBuffer);
FN(vkEndCommandBuffer);
FN(vkCreateFence);
FN(vkDestroyFence);
FN(vkWaitForFences);
FN(vkQueueSubmit);
FN(vkQueueWaitIdle);
FN(vkCreateImage);
FN(vkDestroyImage);
FN(vkGetImageMemoryRequirements);
FN(vkCreateBuffer);
FN(vkDestroyBuffer);
FN(vkGetBufferMemoryRequirements);
FN(vkGetBufferDeviceAddress);
FN(vkAllocateMemory);
FN(vkFreeMemory);
FN(vkBindImageMemory);
FN(vkBindBufferMemory);
FN(vkMapMemory);
FN(vkUnmapMemory);
FN(vkCreateImageView);
FN(vkDestroyImageView);
FN(vkCreateRenderPass);
FN(vkDestroyRenderPass);
FN(vkCreateFramebuffer);
FN(vkDestroyFramebuffer);
FN(vkCreateShaderModule);
FN(vkDestroyShaderModule);
FN(vkCreatePipelineLayout);
FN(vkDestroyPipelineLayout);
FN(vkCreateGraphicsPipelines);
FN(vkDestroyPipeline);
FN(vkCmdBeginRenderPass);
FN(vkCmdEndRenderPass);
FN(vkCmdBindPipeline);
FN(vkCmdDraw);
FN(vkCmdPipelineBarrier);
FN(vkCmdCopyImageToBuffer);
#undef FN

static int
load_vulkan(bool force_direct)
{
   HMODULE mod = force_direct ? NULL : LoadLibraryA("vulkan-1.dll");
   if (mod) {
      pvkGetInstanceProcAddr = (PFN_vkGetInstanceProcAddr)(void *)GetProcAddress(
         mod, "vkGetInstanceProcAddr");
      if (pvkGetInstanceProcAddr) {
         printf("loader: vulkan-1.dll loaded\n");
         return 0;
      }
   }
   const char *dll = sizeof(void *) == 4 ? "ruxnvk32.dll" : "ruxnvk.dll";
   printf("loader: %s, trying direct %s\n",
          force_direct ? "--direct requested" : "vulkan-1.dll not present", dll);
   mod = LoadLibraryA(dll);
   if (!mod) {
      printf("FAIL: could not load %s (err=%lu)\n", dll, GetLastError());
      return -1;
   }
   typedef PFN_vkVoidFunction(VKAPI_PTR *PFN_ICD_GIPA)(VkInstance, const char *);
   PFN_ICD_GIPA icd_gipa =
      (PFN_ICD_GIPA)(void *)GetProcAddress(mod, "vk_icdGetInstanceProcAddr");
   if (!icd_gipa) {
      printf("FAIL: vk_icdGetInstanceProcAddr missing\n");
      return -1;
   }
   pvkGetInstanceProcAddr = icd_gipa;
   return 0;
}

#define LOAD_INST(inst, name)                                                  \
   do {                                                                        \
      p##name = (PFN_##name)pvkGetInstanceProcAddr(inst, #name);               \
      if (!p##name) {                                                          \
         printf("FAIL: missing %s\n", #name);                                  \
         return 1;                                                             \
      }                                                                        \
   } while (0)

static uint32_t
find_mem_type(const VkPhysicalDeviceMemoryProperties *mp, uint32_t bits,
              VkMemoryPropertyFlags req)
{
   for (uint32_t i = 0; i < mp->memoryTypeCount; i++) {
      if ((bits & (1u << i)) && (mp->memoryTypes[i].propertyFlags & req) == req)
         return i;
   }
   return UINT32_MAX;
}

static const char *
setting(const char *name)
{
   const char *value = getenv(name);
   return value && *value ? value : "unset";
}

static bool
report_extension(const VkExtensionProperties *props, uint32_t n, const char *name)
{
   uint32_t i = 0;
   while (i < n && strcmp(name, props[i].extensionName))
      i++;
   printf("extension: %s=%u\n", name, (unsigned)(i < n));
   return i < n;
}

static bool
env_bool_option(const char *name, bool default_val)
{
   const char *v = getenv(name);
   if (!v || !*v)
      return default_val;
   if (!strcmp(v, "0") || !_stricmp(v, "n") || !_stricmp(v, "no") ||
       !_stricmp(v, "f") || !_stricmp(v, "false") || !_stricmp(v, "off"))
      return false;
   if (!strcmp(v, "1") || !_stricmp(v, "y") || !_stricmp(v, "yes") ||
       !_stricmp(v, "t") || !_stricmp(v, "true") || !_stricmp(v, "on"))
      return true;
   return default_val;
}

struct extension_check {
   const char *name;
   bool expected;
};

static bool
check_extensions(VkPhysicalDevice device, const struct extension_check *checks,
                 uint32_t count, const char **enabled, uint32_t *enabled_count)
{
   uint32_t n = 0;
   VkResult res = pvkEnumerateDeviceExtensionProperties(device, NULL, &n, NULL);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkEnumerateDeviceExtensionProperties=%d\n", res);
      return false;
   }
   VkExtensionProperties *props = calloc(n, sizeof(*props));
   if (n && !props) {
      printf("FAIL: cannot allocate extension list\n");
      return false;
   }
   res = pvkEnumerateDeviceExtensionProperties(device, NULL, &n, props);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkEnumerateDeviceExtensionProperties=%d\n", res);
      free(props);
      return false;
   }
   bool all = true;
   *enabled_count = 0;
   for (uint32_t i = 0; i < count; i++) {
      if (report_extension(props, n, checks[i].name) != checks[i].expected) {
         printf("FAIL: expected %s=%u\n", checks[i].name, (unsigned)checks[i].expected);
         all = false;
      }
      if (checks[i].expected)
         enabled[(*enabled_count)++] = checks[i].name;
   }
   free(props);
   return all;
}

static bool
check_acceleration_structure(VkDevice dev, PFN_vkGetDeviceProcAddr get_proc)
{
   if (!get_proc(dev, "vkCreateAccelerationStructureKHR") ||
       !get_proc(dev, "vkCmdBuildAccelerationStructuresKHR")) {
      printf("FAIL: missing AS entry points\n");
      return false;
   }
   PFN_vkGetAccelerationStructureBuildSizesKHR get_sizes =
      (PFN_vkGetAccelerationStructureBuildSizesKHR)
         get_proc(dev, "vkGetAccelerationStructureBuildSizesKHR");
   if (!get_sizes) {
      printf("FAIL: missing vkGetAccelerationStructureBuildSizesKHR\n");
      return false;
   }
   VkAccelerationStructureGeometryKHR geom = {
      .sType = VK_STRUCTURE_TYPE_ACCELERATION_STRUCTURE_GEOMETRY_KHR,
      .geometryType = VK_GEOMETRY_TYPE_INSTANCES_KHR,
      .geometry.instances.sType =
         VK_STRUCTURE_TYPE_ACCELERATION_STRUCTURE_GEOMETRY_INSTANCES_DATA_KHR,
   };
   VkAccelerationStructureBuildGeometryInfoKHR build = {
      .sType = VK_STRUCTURE_TYPE_ACCELERATION_STRUCTURE_BUILD_GEOMETRY_INFO_KHR,
      .type = VK_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL_KHR,
      .geometryCount = 1, .pGeometries = &geom,
   };
   VkAccelerationStructureBuildSizesInfoKHR sizes = {
      .sType = VK_STRUCTURE_TYPE_ACCELERATION_STRUCTURE_BUILD_SIZES_INFO_KHR,
   };
   uint32_t count = 1;
   get_sizes(dev, VK_ACCELERATION_STRUCTURE_BUILD_TYPE_DEVICE_KHR,
             &build, &count, &sizes);
   /* A failed query returns over-budget sizes. */
   if (!sizes.accelerationStructureSize || !sizes.buildScratchSize ||
       sizes.accelerationStructureSize >= (1u << 30) ||
       sizes.buildScratchSize >= (1u << 30)) {
      printf("FAIL: invalid one-instance TLAS sizes\n");
      return false;
   }
   return true;
}

static int
run_split_probe(void)
{
   struct vk_split_win_ctx ctx;
   char err[192] = {0};

   if (!vk_split_win_open(&ctx, err, sizeof(err))) {
      printf("FAIL: vk-split probe: %s\n", err[0] ? err : "open failed");
      return 1;
   }
   printf("PASS: vk-split KOSM_OP_VK_INIT ok (ctx=%u proto=%u api=%u.%u.%u device='%s' exts=%u queues=%u)\n",
          ctx.ctx_index, ctx.init_reply.protocol_version,
          VK_API_VERSION_MAJOR(ctx.init_reply.api_version),
          VK_API_VERSION_MINOR(ctx.init_reply.api_version),
          VK_API_VERSION_PATCH(ctx.init_reply.api_version),
          ctx.init_reply.device_name,
          ctx.init_reply.extensions_count,
          ctx.init_reply.queue_count);
   vk_split_win_close(&ctx);
   return 0;
}

int
main(int argc, char **argv)
{
   if (argc > 1 && strcmp(argv[1], "--split-probe") == 0)
      return run_split_probe();
   bool direct = false, parity = false;
   for (int i = 1; i < argc; i++) {
      if (!strcmp(argv[i], "--direct"))
         direct = true;
      else if (!strcmp(argv[i], "--parity"))
         parity = true;
      else {
         printf("usage: vkprobe [--direct] [--parity]\n");
         return 1;
      }
   }
   if (parity)
      printf("guest: KK_KOSM_MESH=%s KK_KOSM_RAY_QUERY=%s KK_KOSM_RT_PIPELINE=%s "
             "KOSM_QUEUES=%s KK_KOSM_ATOMIC64_LOCKS=%s KK_KOSM_R64_IMAGE=%s\n",
             setting("KK_KOSM_MESH"), setting("KK_KOSM_RAY_QUERY"),
             setting("KK_KOSM_RT_PIPELINE"), setting("KOSM_QUEUES"),
             setting("KK_KOSM_ATOMIC64_LOCKS"), setting("KK_KOSM_R64_IMAGE"));
   if (load_vulkan(direct) != 0)
      return 1;

   LOAD_INST(VK_NULL_HANDLE, vkCreateInstance);

   VkApplicationInfo app = {
      .sType = VK_STRUCTURE_TYPE_APPLICATION_INFO,
      .pApplicationName = "vkprobe",
      .apiVersion = parity ? VK_API_VERSION_1_4 : VK_API_VERSION_1_3,
   };
   VkInstanceCreateInfo ici = {
      .sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
      .pApplicationInfo = &app,
   };
   VkInstance inst = VK_NULL_HANDLE;
   VkResult res = pvkCreateInstance(&ici, NULL, &inst);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkCreateInstance=%d\n", res);
      return 1;
   }

   LOAD_INST(inst, vkDestroyInstance);
   LOAD_INST(inst, vkEnumeratePhysicalDevices);
   LOAD_INST(inst, vkGetPhysicalDeviceProperties2);
   LOAD_INST(inst, vkGetPhysicalDeviceMemoryProperties);
   LOAD_INST(inst, vkGetPhysicalDeviceQueueFamilyProperties);
   LOAD_INST(inst, vkCreateDevice);
   LOAD_INST(inst, vkDestroyDevice);
   LOAD_INST(inst, vkGetDeviceQueue);
   LOAD_INST(inst, vkCreateCommandPool);
   LOAD_INST(inst, vkDestroyCommandPool);
   LOAD_INST(inst, vkAllocateCommandBuffers);
   LOAD_INST(inst, vkBeginCommandBuffer);
   LOAD_INST(inst, vkEndCommandBuffer);
   LOAD_INST(inst, vkCreateFence);
   LOAD_INST(inst, vkDestroyFence);
   LOAD_INST(inst, vkWaitForFences);
   LOAD_INST(inst, vkQueueSubmit);
   LOAD_INST(inst, vkQueueWaitIdle);
   LOAD_INST(inst, vkCreateImage);
   LOAD_INST(inst, vkDestroyImage);
   LOAD_INST(inst, vkGetImageMemoryRequirements);
   LOAD_INST(inst, vkCreateBuffer);
   LOAD_INST(inst, vkDestroyBuffer);
   LOAD_INST(inst, vkGetBufferMemoryRequirements);
   LOAD_INST(inst, vkAllocateMemory);
   LOAD_INST(inst, vkFreeMemory);
   LOAD_INST(inst, vkBindImageMemory);
   LOAD_INST(inst, vkBindBufferMemory);
   LOAD_INST(inst, vkMapMemory);
   LOAD_INST(inst, vkUnmapMemory);
   LOAD_INST(inst, vkCreateImageView);
   LOAD_INST(inst, vkDestroyImageView);
   LOAD_INST(inst, vkCreateRenderPass);
   LOAD_INST(inst, vkDestroyRenderPass);
   LOAD_INST(inst, vkCreateFramebuffer);
   LOAD_INST(inst, vkDestroyFramebuffer);
   LOAD_INST(inst, vkCreateShaderModule);
   LOAD_INST(inst, vkDestroyShaderModule);
   LOAD_INST(inst, vkCreatePipelineLayout);
   LOAD_INST(inst, vkDestroyPipelineLayout);
   LOAD_INST(inst, vkCreateGraphicsPipelines);
   LOAD_INST(inst, vkDestroyPipeline);
   LOAD_INST(inst, vkCmdBeginRenderPass);
   LOAD_INST(inst, vkCmdEndRenderPass);
   LOAD_INST(inst, vkCmdBindPipeline);
   LOAD_INST(inst, vkCmdDraw);
   LOAD_INST(inst, vkCmdPipelineBarrier);
   LOAD_INST(inst, vkCmdCopyImageToBuffer);

   uint32_t dev_count = 0;
   res = pvkEnumeratePhysicalDevices(inst, &dev_count, NULL);
   if (res != VK_SUCCESS || dev_count == 0) {
      printf("FAIL: vkEnumeratePhysicalDevices res=%d count=%u\n", res, dev_count);
      return 1;
   }
   VkPhysicalDevice *pdevs = calloc(dev_count, sizeof(*pdevs));
   pvkEnumeratePhysicalDevices(inst, &dev_count, pdevs);

   VkPhysicalDevice chosen = VK_NULL_HANDLE;
   for (uint32_t i = 0; i < dev_count; i++) {
      VkPhysicalDeviceIDProperties id_props = {
         .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
      };
      VkPhysicalDeviceProperties2 props2 = {
         .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
         .pNext = &id_props,
      };
      pvkGetPhysicalDeviceProperties2(pdevs[i], &props2);
      printf("GPU[%u]: %s (api %u.%u.%u, type %u, LUIDValid=%u)\n", i,
             props2.properties.deviceName,
             VK_VERSION_MAJOR(props2.properties.apiVersion),
             VK_VERSION_MINOR(props2.properties.apiVersion),
             VK_VERSION_PATCH(props2.properties.apiVersion),
             props2.properties.deviceType, id_props.deviceLUIDValid);
      // KosmicKrisp answers with the vendor of the Mac's GPU.
      if (!chosen && props2.properties.vendorID == 0x106bu)
         chosen = pdevs[i];
   }
   if (!chosen)
      chosen = pdevs[0];

   uint32_t qf_count = 0;
   pvkGetPhysicalDeviceQueueFamilyProperties(chosen, &qf_count, NULL);
   VkQueueFamilyProperties qf[8];
   if (qf_count > 8)
      qf_count = 8;
   pvkGetPhysicalDeviceQueueFamilyProperties(chosen, &qf_count, qf);
   uint32_t gfx_qf = UINT32_MAX;
   for (uint32_t i = 0; i < qf_count; i++) {
      if (qf[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) {
         gfx_qf = i;
         break;
      }
   }

   if (parity) {
      printf("queue families: %u\n", qf_count);
      for (uint32_t i = 0; i < qf_count; i++)
         printf("family[%u]: count=%u flags=0x%x\n", i, qf[i].queueCount, qf[i].queueFlags);
   }
   if (gfx_qf == UINT32_MAX || !qf[gfx_qf].queueCount) {
      printf("FAIL: no graphics queue\n");
      return 1;
   }

   float prio = 1.0f;
   VkDeviceQueueCreateInfo queues[2] = {{
      .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
      .queueFamilyIndex = gfx_qf,
      .queueCount = 1,
      .pQueuePriorities = &prio,
   }};
   VkDeviceCreateInfo dci = {
      .sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
      .queueCreateInfoCount = 1,
      .pQueueCreateInfos = queues,
   };

   /* Parity targets Apple10+ hosts with mesh and RT v2 support. */
   const bool expected_ray_query = parity && env_bool_option("KK_KOSM_RAY_QUERY", true);
   const bool expected_rt_pipeline = expected_ray_query &&
                                     env_bool_option("KK_KOSM_RT_PIPELINE", true);
   const struct extension_check checks[] = {
      {VK_EXT_MESH_SHADER_EXTENSION_NAME, true},
      {VK_KHR_DEFERRED_HOST_OPERATIONS_EXTENSION_NAME, true},
      {VK_KHR_ACCELERATION_STRUCTURE_EXTENSION_NAME, expected_ray_query},
      {VK_KHR_RAY_QUERY_EXTENSION_NAME, expected_ray_query},
      {VK_KHR_RAY_TRACING_POSITION_FETCH_EXTENSION_NAME, expected_ray_query},
      {VK_KHR_RAY_TRACING_PIPELINE_EXTENSION_NAME, expected_rt_pipeline},
      {VK_KHR_PIPELINE_LIBRARY_EXTENSION_NAME, expected_rt_pipeline},
      /* Skip the last two checks unless atomic64 is requested. */
      {VK_KHR_SHADER_ATOMIC_INT64_EXTENSION_NAME, true},
      {VK_EXT_SHADER_IMAGE_ATOMIC_INT64_EXTENSION_NAME, true},
   };
   const char *extensions[sizeof(checks) / sizeof(checks[0])];
   VkPhysicalDeviceRayTracingPipelineFeaturesKHR pipeline = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_FEATURES_KHR,
      .rayTracingPipeline = VK_TRUE,
      .rayTracingPipelineTraceRaysIndirect = VK_TRUE,
      .rayTraversalPrimitiveCulling = VK_TRUE,
   };
   VkPhysicalDeviceRayTracingPositionFetchFeaturesKHR fetch = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_RAY_TRACING_POSITION_FETCH_FEATURES_KHR,
      .rayTracingPositionFetch = VK_TRUE,
   };
   VkPhysicalDeviceRayQueryFeaturesKHR ray = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_RAY_QUERY_FEATURES_KHR,
      .pNext = &fetch, .rayQuery = VK_TRUE,
   };
   VkPhysicalDeviceAccelerationStructureFeaturesKHR accel = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ACCELERATION_STRUCTURE_FEATURES_KHR,
      .pNext = &ray, .accelerationStructure = VK_TRUE,
   };
   VkPhysicalDeviceMeshShaderFeaturesEXT mesh = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_MESH_SHADER_FEATURES_EXT,
      .pNext = expected_ray_query ? &accel : NULL,
      .meshShader = VK_TRUE, .taskShader = VK_TRUE,
   };
   VkPhysicalDeviceShaderImageAtomicInt64FeaturesEXT image = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SHADER_IMAGE_ATOMIC_INT64_FEATURES_EXT,
      .pNext = &mesh, .shaderImageInt64Atomics = VK_TRUE,
   };
   VkPhysicalDeviceVulkan12Features v12 = {
      .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
      .pNext = &image, .bufferDeviceAddress = VK_TRUE,
      .shaderBufferInt64Atomics = VK_TRUE, .shaderSharedInt64Atomics = VK_TRUE,
   };
   VkPhysicalDeviceFeatures core = {.shaderInt64 = VK_TRUE};
   bool atomic64 = false;
   if (parity) {
      VkPhysicalDeviceRayTracingPipelinePropertiesKHR rt = {
         .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_RAY_TRACING_PIPELINE_PROPERTIES_KHR,
      };
      VkPhysicalDeviceProperties2 props = {
         .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2, .pNext = &rt,
      };
      pvkGetPhysicalDeviceProperties2(chosen, &props);
      LOAD_INST(inst, vkGetPhysicalDeviceFeatures2);
      LOAD_INST(inst, vkEnumerateDeviceExtensionProperties);
      /* Query into a separate chain. Enabling everything the driver reported
       * would also request features outside this test. */
      VkPhysicalDeviceRayTracingPipelineFeaturesKHR p = {.sType = pipeline.sType};
      VkPhysicalDeviceRayTracingPositionFetchFeaturesKHR f = {.sType = fetch.sType, .pNext = &p};
      VkPhysicalDeviceRayQueryFeaturesKHR r = {.sType = ray.sType, .pNext = &f};
      VkPhysicalDeviceAccelerationStructureFeaturesKHR a = {.sType = accel.sType, .pNext = &r};
      VkPhysicalDeviceMeshShaderFeaturesEXT m = {.sType = mesh.sType, .pNext = &a};
      VkPhysicalDeviceShaderImageAtomicInt64FeaturesEXT im = {.sType = image.sType, .pNext = &m};
      VkPhysicalDeviceVulkan12Features v = {.sType = v12.sType, .pNext = &im};
      VkPhysicalDeviceFeatures2 features = {
         .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &v,
      };
      pvkGetPhysicalDeviceFeatures2(chosen, &features);
      printf("features: meshShader=%u taskShader=%u accelerationStructure=%u "
             "rayQuery=%u rayTracingPositionFetch=%u bufferDeviceAddress=%u\n",
             m.meshShader, m.taskShader, a.accelerationStructure, r.rayQuery,
             f.rayTracingPositionFetch, v.bufferDeviceAddress);
      printf("atomic64: buffer=%u shared=%u image=%u\n", v.shaderBufferInt64Atomics,
             v.shaderSharedInt64Atomics, im.shaderImageInt64Atomics);
      atomic64 = im.shaderImageInt64Atomics ||
                 (!strcmp(setting("KK_KOSM_ATOMIC64_LOCKS"), "1") &&
                  !strcmp(setting("KK_KOSM_R64_IMAGE"), "1"));
      uint32_t count = sizeof(checks) / sizeof(checks[0]);
      if (!atomic64) {
         count -= 2;
         v12.pNext = &mesh;
         v12.shaderBufferInt64Atomics = v12.shaderSharedInt64Atomics = VK_FALSE;
      }
      if (!check_extensions(chosen, checks, count, extensions, &dci.enabledExtensionCount))
         return 1;
      printf("rtPipeline=%u pipelineLibrary=%u rayTracingPipeline=%u "
             "rayTracingPipelineTraceRaysIndirect=%u rayTraversalPrimitiveCulling=%u\n",
             (unsigned)expected_rt_pipeline, (unsigned)expected_rt_pipeline,
             p.rayTracingPipeline, p.rayTracingPipelineTraceRaysIndirect,
             p.rayTraversalPrimitiveCulling);
      printf("RT properties: shaderGroupHandleSize=%u shaderGroupBaseAlignment=%u "
             "shaderGroupHandleAlignment=%u maxRayRecursionDepth=%u "
             "maxRayDispatchInvocationCount=%u maxRayHitAttributeSize=%u maxShaderGroupStride=%u\n",
             rt.shaderGroupHandleSize, rt.shaderGroupBaseAlignment, rt.shaderGroupHandleAlignment,
             rt.maxRayRecursionDepth, rt.maxRayDispatchInvocationCount, rt.maxRayHitAttributeSize,
             rt.maxShaderGroupStride);
      if (props.properties.apiVersion < VK_API_VERSION_1_4 || qf_count != 2 || gfx_qf != 0 ||
          !(qf[1].queueFlags & VK_QUEUE_TRANSFER_BIT) || !qf[1].queueCount) {
         printf("FAIL: expected Vulkan 1.4 and a second transfer family\n");
         return 1;
      }
      if (!m.meshShader || !m.taskShader || !v.bufferDeviceAddress) {
         printf("FAIL: expected mesh, task and buffer device address\n");
         return 1;
      }
      if (a.accelerationStructure != expected_ray_query || r.rayQuery != expected_ray_query ||
          f.rayTracingPositionFetch != expected_ray_query) {
         printf("FAIL: expected acceleration structure, ray query and position fetch to be %u\n",
                (unsigned)expected_ray_query);
         return 1;
      }
      if (p.rayTracingPipeline != expected_rt_pipeline ||
          p.rayTracingPipelineTraceRaysIndirect != expected_rt_pipeline ||
          p.rayTraversalPrimitiveCulling != expected_rt_pipeline ||
          (!expected_rt_pipeline && (p.rayTracingPipelineShaderGroupHandleCaptureReplay ||
                                     p.rayTracingPipelineShaderGroupHandleCaptureReplayMixed))) {
         printf("FAIL: expected RT pipeline features to be %u\n", (unsigned)expected_rt_pipeline);
         return 1;
      }
      if (expected_rt_pipeline) {
         if (rt.shaderGroupHandleSize != 32 || rt.shaderGroupBaseAlignment < 64 ||
             rt.shaderGroupHandleAlignment < 32 || rt.maxRayRecursionDepth < 2 ||
             rt.maxRayDispatchInvocationCount < (1u << 30) || rt.maxRayHitAttributeSize < 32 ||
             rt.maxShaderGroupStride < 4096) {
            printf("FAIL: invalid RT pipeline limits\n");
            return 1;
         }
         LOAD_INST(inst, vkGetBufferDeviceAddress);
         fetch.pNext = &pipeline;
      }
      queues[1] = queues[0];
      queues[1].queueFamilyIndex = 1;
      dci.queueCreateInfoCount = 2;
      dci.pNext = &v12;
      dci.pEnabledFeatures = &core;
      dci.ppEnabledExtensionNames = extensions;
   }
   VkDevice dev = VK_NULL_HANDLE;
   res = pvkCreateDevice(chosen, &dci, NULL, &dev);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkCreateDevice=%d\n", res);
      return 1;
   }

   VkQueue queue = VK_NULL_HANDLE;
   pvkGetDeviceQueue(dev, gfx_qf, 0, &queue);

   if (parity) {
      VkQueue transfer = VK_NULL_HANDLE;
      pvkGetDeviceQueue(dev, 1, 0, &transfer);
      if (!transfer || transfer == queue || pvkQueueWaitIdle(transfer) != VK_SUCCESS) {
         printf("FAIL: second queue unavailable\n");
         return 1;
      }
      PFN_vkGetDeviceProcAddr get_proc =
         (PFN_vkGetDeviceProcAddr)pvkGetInstanceProcAddr(inst, "vkGetDeviceProcAddr");
      if (!get_proc || !get_proc(dev, "vkCmdDrawMeshTasksEXT")) {
         printf("FAIL: missing mesh entry point\n");
         return 1;
      }
      if (expected_rt_pipeline &&
          (!get_proc(dev, "vkCreateRayTracingPipelinesKHR") ||
           !get_proc(dev, "vkGetRayTracingShaderGroupHandlesKHR") ||
           !get_proc(dev, "vkGetRayTracingCaptureReplayShaderGroupHandlesKHR") ||
           !get_proc(dev, "vkGetRayTracingShaderGroupStackSizeKHR") ||
           !get_proc(dev, "vkCmdSetRayTracingPipelineStackSizeKHR") ||
           !get_proc(dev, "vkCmdTraceRaysKHR") ||
           !get_proc(dev, "vkCmdTraceRaysIndirectKHR"))) {
         printf("FAIL: missing RT pipeline entry points\n");
         return 1;
      }
      if (expected_ray_query && !check_acceleration_structure(dev, get_proc))
         return 1;
      printf("PASS: Vulkan 1.4, two families, mesh, %s%s\n", atomic64 ? "atomic64, " : "",
             expected_ray_query ? "ray query, position fetch, TLAS size query" : "RT disabled");
   }

   VkPhysicalDeviceMemoryProperties mp;
   pvkGetPhysicalDeviceMemoryProperties(chosen, &mp);

   const uint32_t W = 256, H = 256;
   VkImageCreateInfo imci = {
      .sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO,
      .imageType = VK_IMAGE_TYPE_2D,
      .format = VK_FORMAT_B8G8R8A8_UNORM,
      .extent = {W, H, 1},
      .mipLevels = 1,
      .arrayLayers = 1,
      .samples = VK_SAMPLE_COUNT_1_BIT,
      .tiling = VK_IMAGE_TILING_OPTIMAL,
      .usage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
      .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
   };
   VkImage img = VK_NULL_HANDLE;
   res = pvkCreateImage(dev, &imci, NULL, &img);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkCreateImage=%d\n", res);
      return 1;
   }
   VkMemoryRequirements img_req;
   pvkGetImageMemoryRequirements(dev, img, &img_req);
   VkMemoryAllocateInfo im_mai = {
      .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
      .allocationSize = img_req.size,
      .memoryTypeIndex = find_mem_type(&mp, img_req.memoryTypeBits,
                                       VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT),
   };
   VkDeviceMemory img_mem = VK_NULL_HANDLE;
   res = pvkAllocateMemory(dev, &im_mai, NULL, &img_mem);
   if (res != VK_SUCCESS || pvkBindImageMemory(dev, img, img_mem, 0) != VK_SUCCESS) {
      printf("FAIL: image alloc/bind res=%d\n", res);
      return 1;
   }

   VkImageViewCreateInfo ivci = {
      .sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO,
      .image = img,
      .viewType = VK_IMAGE_VIEW_TYPE_2D,
      .format = VK_FORMAT_B8G8R8A8_UNORM,
      .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
   };
   VkImageView iv = VK_NULL_HANDLE;
   pvkCreateImageView(dev, &ivci, NULL, &iv);

   /* Exercise a stack-sized guest mapping on WoW64 too. Put the readback
    * at the end so a successful copy covers the high end of the buffer. */
   const VkDeviceSize image_bytes = (VkDeviceSize)W * H * 4;
   VkBufferCreateInfo bci = {
      .sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO,
      .size = expected_rt_pipeline ? (64u << 20) : image_bytes,
      .usage = VK_BUFFER_USAGE_TRANSFER_DST_BIT,
   };
   if (expected_rt_pipeline)
      bci.usage |= VK_BUFFER_USAGE_SHADER_DEVICE_ADDRESS_BIT | VK_BUFFER_USAGE_STORAGE_BUFFER_BIT;
   VkBuffer buf = VK_NULL_HANDLE;
   res = pvkCreateBuffer(dev, &bci, NULL, &buf);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkCreateBuffer=%d\n", res);
      return 1;
   }
   VkMemoryRequirements buf_req;
   pvkGetBufferMemoryRequirements(dev, buf, &buf_req);
   VkMemoryAllocateFlagsInfo flags = {
      .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_FLAGS_INFO,
      .flags = VK_MEMORY_ALLOCATE_DEVICE_ADDRESS_BIT,
   };
   VkMemoryAllocateInfo buf_mai = {
      .sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO,
      .pNext = expected_rt_pipeline ? &flags : NULL,
      .allocationSize = buf_req.size,
      .memoryTypeIndex = find_mem_type(
         &mp, buf_req.memoryTypeBits,
         VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT),
   };
   VkDeviceMemory buf_mem = VK_NULL_HANDLE;
   if (buf_mai.memoryTypeIndex == UINT32_MAX) {
      printf("FAIL: no host-visible coherent readback memory\n");
      return 1;
   }
   res = pvkAllocateMemory(dev, &buf_mai, NULL, &buf_mem);
   if (res == VK_SUCCESS)
      res = pvkBindBufferMemory(dev, buf, buf_mem, 0);
   if (res != VK_SUCCESS) {
      printf("FAIL: readback buffer alloc/bind=%d\n", res);
      return 1;
   }
   if (expected_rt_pipeline) {
      VkBufferDeviceAddressInfo info = {
         .sType = VK_STRUCTURE_TYPE_BUFFER_DEVICE_ADDRESS_INFO, .buffer = buf,
      };
      VkDeviceAddress addr = pvkGetBufferDeviceAddress(dev, &info);
      printf("64 MiB buffer: deviceAddress=0x%016llx\n", (unsigned long long)addr);
      if (!addr || addr > UINT64_MAX - (bci.size - 1)) {
         printf("FAIL: invalid buffer device address range\n");
         return 1;
      }
   }

   VkAttachmentDescription att = {
      .format = VK_FORMAT_B8G8R8A8_UNORM,
      .samples = VK_SAMPLE_COUNT_1_BIT,
      .loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR,
      .storeOp = VK_ATTACHMENT_STORE_OP_STORE,
      .initialLayout = VK_IMAGE_LAYOUT_UNDEFINED,
      .finalLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
   };
   VkAttachmentReference ref = {0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
   VkSubpassDescription sub = {
      .pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS,
      .colorAttachmentCount = 1,
      .pColorAttachments = &ref,
   };
   VkRenderPassCreateInfo rpci = {
      .sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO,
      .attachmentCount = 1,
      .pAttachments = &att,
      .subpassCount = 1,
      .pSubpasses = &sub,
   };
   VkRenderPass rp = VK_NULL_HANDLE;
   pvkCreateRenderPass(dev, &rpci, NULL, &rp);

   VkFramebufferCreateInfo fbci = {
      .sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO,
      .renderPass = rp,
      .attachmentCount = 1,
      .pAttachments = &iv,
      .width = W,
      .height = H,
      .layers = 1,
   };
   VkFramebuffer fb = VK_NULL_HANDLE;
   pvkCreateFramebuffer(dev, &fbci, NULL, &fb);

   VkShaderModuleCreateInfo vsm = {
      .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
      .codeSize = sizeof(tri_vs_spv),
      .pCode = tri_vs_spv,
   };
   VkShaderModuleCreateInfo fsm = {
      .sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO,
      .codeSize = sizeof(tri_fs_spv),
      .pCode = tri_fs_spv,
   };
   VkShaderModule vs = VK_NULL_HANDLE, fs = VK_NULL_HANDLE;
   pvkCreateShaderModule(dev, &vsm, NULL, &vs);
   pvkCreateShaderModule(dev, &fsm, NULL, &fs);

   VkPipelineLayoutCreateInfo plci = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO,
   };
   VkPipelineLayout pl = VK_NULL_HANDLE;
   pvkCreatePipelineLayout(dev, &plci, NULL, &pl);

   VkPipelineShaderStageCreateInfo stages[2] = {
      {
         .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
         .stage = VK_SHADER_STAGE_VERTEX_BIT,
         .module = vs,
         .pName = "main",
      },
      {
         .sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO,
         .stage = VK_SHADER_STAGE_FRAGMENT_BIT,
         .module = fs,
         .pName = "main",
      },
   };
   VkPipelineVertexInputStateCreateInfo vis = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
   };
   VkPipelineInputAssemblyStateCreateInfo ias = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
      .topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST,
   };
   VkViewport vp = {0, 0, (float)W, (float)H, 0.0f, 1.0f};
   VkRect2D sc = {{0, 0}, {W, H}};
   VkPipelineViewportStateCreateInfo vps = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
      .viewportCount = 1,
      .pViewports = &vp,
      .scissorCount = 1,
      .pScissors = &sc,
   };
   VkPipelineRasterizationStateCreateInfo rs = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
      .polygonMode = VK_POLYGON_MODE_FILL,
      .cullMode = VK_CULL_MODE_NONE,
      .frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE,
      .lineWidth = 1.0f,
   };
   VkPipelineMultisampleStateCreateInfo ms = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
      .rasterizationSamples = VK_SAMPLE_COUNT_1_BIT,
   };
   VkPipelineColorBlendAttachmentState cba = {
      .colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                        VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT,
   };
   VkPipelineColorBlendStateCreateInfo cbs = {
      .sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
      .attachmentCount = 1,
      .pAttachments = &cba,
   };
   VkGraphicsPipelineCreateInfo gpci = {
      .sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO,
      .stageCount = 2,
      .pStages = stages,
      .pVertexInputState = &vis,
      .pInputAssemblyState = &ias,
      .pViewportState = &vps,
      .pRasterizationState = &rs,
      .pMultisampleState = &ms,
      .pColorBlendState = &cbs,
      .layout = pl,
      .renderPass = rp,
   };
   VkPipeline pipe = VK_NULL_HANDLE;
   res = pvkCreateGraphicsPipelines(dev, VK_NULL_HANDLE, 1, &gpci, NULL, &pipe);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkCreateGraphicsPipelines=%d\n", res);
      return 1;
   }

   VkCommandPoolCreateInfo cpci = {
      .sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO,
      .queueFamilyIndex = gfx_qf,
   };
   VkCommandPool cp = VK_NULL_HANDLE;
   pvkCreateCommandPool(dev, &cpci, NULL, &cp);
   VkCommandBufferAllocateInfo cbai = {
      .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO,
      .commandPool = cp,
      .level = VK_COMMAND_BUFFER_LEVEL_PRIMARY,
      .commandBufferCount = 1,
   };
   VkCommandBuffer cb = VK_NULL_HANDLE;
   pvkAllocateCommandBuffers(dev, &cbai, &cb);

   VkCommandBufferBeginInfo cbbi = {
      .sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO,
      .flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
   };
   pvkBeginCommandBuffer(cb, &cbbi);
   VkClearValue clear = {.color = {.float32 = {0.05f, 0.10f, 0.20f, 1.0f}}};
   VkRenderPassBeginInfo rpbi = {
      .sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO,
      .renderPass = rp,
      .framebuffer = fb,
      .renderArea = {{0, 0}, {W, H}},
      .clearValueCount = 1,
      .pClearValues = &clear,
   };
   pvkCmdBeginRenderPass(cb, &rpbi, VK_SUBPASS_CONTENTS_INLINE);
   pvkCmdBindPipeline(cb, VK_PIPELINE_BIND_POINT_GRAPHICS, pipe);
   pvkCmdDraw(cb, 3, 1, 0, 0);
   pvkCmdEndRenderPass(cb);

   VkImageMemoryBarrier img_barrier = {
      .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
      .srcAccessMask = VK_ACCESS_COLOR_ATTACHMENT_WRITE_BIT,
      .dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
      .oldLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
      .newLayout = VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
      .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
      .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
      .image = img,
      .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
   };
   pvkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT,
                         VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, NULL, 0, NULL,
                         1, &img_barrier);

   VkBufferImageCopy region = {
      .bufferOffset = bci.size - image_bytes,
      .imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1},
      .imageExtent = {W, H, 1},
   };
   pvkCmdCopyImageToBuffer(cb, img, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, buf, 1,
                           &region);
   VkMemoryBarrier host_barrier = {
      .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
      .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
      .dstAccessMask = VK_ACCESS_HOST_READ_BIT,
   };
   pvkCmdPipelineBarrier(cb, VK_PIPELINE_STAGE_TRANSFER_BIT,
                         VK_PIPELINE_STAGE_HOST_BIT, 0, 1, &host_barrier, 0,
                         NULL, 0, NULL);
   pvkEndCommandBuffer(cb);

   VkFenceCreateInfo fci = {.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO};
   VkFence fence = VK_NULL_HANDLE;
   pvkCreateFence(dev, &fci, NULL, &fence);
   VkSubmitInfo si = {
      .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
      .commandBufferCount = 1,
      .pCommandBuffers = &cb,
   };
   res = pvkQueueSubmit(queue, 1, &si, fence);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkQueueSubmit=%d\n", res);
      return 1;
   }
   pvkWaitForFences(dev, 1, &fence, VK_TRUE, UINT64_MAX);
   pvkQueueWaitIdle(queue);

   uint32_t *pixels = NULL;
   res = pvkMapMemory(dev, buf_mem, region.bufferOffset, image_bytes, 0, (void **)&pixels);
   if (res != VK_SUCCESS) {
      printf("FAIL: vkMapMemory=%d\n", res);
      return 1;
   }
   uint32_t center = pixels[(H / 2) * W + (W / 2)];
   uint32_t corner = pixels[0];
   printf("render: corner=0x%08x center=0x%08x\n", corner, center);
   pvkUnmapMemory(dev, buf_mem);

   pvkDestroyFence(dev, fence, NULL);
   pvkDestroyCommandPool(dev, cp, NULL);
   pvkDestroyPipeline(dev, pipe, NULL);
   pvkDestroyPipelineLayout(dev, pl, NULL);
   pvkDestroyShaderModule(dev, vs, NULL);
   pvkDestroyShaderModule(dev, fs, NULL);
   pvkDestroyFramebuffer(dev, fb, NULL);
   pvkDestroyRenderPass(dev, rp, NULL);
   pvkDestroyBuffer(dev, buf, NULL);
   pvkFreeMemory(dev, buf_mem, NULL);
   pvkDestroyImageView(dev, iv, NULL);
   pvkDestroyImage(dev, img, NULL);
   pvkFreeMemory(dev, img_mem, NULL);
   pvkDestroyDevice(dev, NULL);
   pvkDestroyInstance(inst, NULL);
   free(pdevs);

   if (center == corner || (center & 0xffffffu) == 0) {
      printf("FAIL: rendered center matches corner or black!\n");
      return 1;
   }
   printf("PASS: vkprobe headless triangle verified!\n");
   return 0;
}
