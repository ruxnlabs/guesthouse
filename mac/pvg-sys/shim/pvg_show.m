// SPDX-License-Identifier: GPL-2.0-or-later
//
// Kosmodrom's display (Mesa's bridge/remote/PROTOCOL.md section 7, protocol 1.7), as plain C
// functions for src/framework.rs: the guest shows a surface without telling the device's display,
// which then still has the picture before it. What is here puts such a surface's picture where
// the display's own frames go. The host's objects are pvg_shim.m's; this file asks it for them.
//
// A process has one device, so the textures kept here are the process's.

#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>
#include <os/lock.h>

void *pvg_frame_source_metal(void *source);
void *pvg_frame_source_export_queue(void *source);
void *pvg_frame_source_retain_surface(void *source, uint32_t mapping);

enum {
   SHOW_COMMITTED = 0,
   // The mapper has no surface under the id.
   SHOW_NO_SURFACE = 1,
   // The surface is not what the guest said, or not what the texture takes.
   SHOW_MISMATCH = 2,
   SHOW_FAILED = 3,
   // How many of the surfaces shown keep their texture: a compositor flips between two or three
   // buffers.
   SHOWN_KEPT = 4,
};

// Textures over the mapper's surfaces last shown, each with its IOSurface's id, so that a frame
// makes none. Under the lock.
static os_unfair_lock shown_lock = OS_UNFAIR_LOCK_INIT;
static id<MTLTexture> shown_textures[SHOWN_KEPT];
static uint32_t shown_surfaces[SHOWN_KEPT];
static uint32_t shown_next;

// A texture over the mapper's surface, from those kept or made now. The surface is asked for by
// its id each time, so one the guest unmapped is never read through a texture that was kept:
// the id then has no surface, or another one with another IOSurface id.
static id<MTLTexture>
shown_texture(id<MTLDevice> metal, IOSurfaceRef surface, uint32_t width, uint32_t height)
{
   uint32_t surface_id = IOSurfaceGetID(surface);
   id<MTLTexture> texture = nil;
   os_unfair_lock_lock(&shown_lock);
   for (uint32_t i = 0; i < SHOWN_KEPT && !texture; ++i) {
      if (shown_textures[i] && shown_surfaces[i] == surface_id && shown_textures[i].width == width &&
          shown_textures[i].height == height)
         texture = shown_textures[i];
   }
   os_unfair_lock_unlock(&shown_lock);
   if (texture)
      return texture;
   MTLTextureDescriptor *descriptor =
      [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                         width:width
                                                        height:height
                                                     mipmapped:NO];
   descriptor.usage = MTLTextureUsageShaderRead;
   descriptor.storageMode = MTLStorageModeShared;
   texture = [metal newTextureWithDescriptor:descriptor iosurface:surface plane:0];
   if (texture) {
      os_unfair_lock_lock(&shown_lock);
      uint32_t at = shown_next++ % SHOWN_KEPT;
      shown_textures[at] = texture;
      shown_surfaces[at] = surface_id;
      os_unfair_lock_unlock(&shown_lock);
   }
   return texture;
}

// Copies the mapper's surface under `mapping` into a texture of the caller's on the export queue,
// as pvg_frame_source_draw_texture_async_event draws the display's frame into one: on the GPU,
// without waiting. The guest's words are checked first: the mapper must have a surface under the
// id, of this width, height and pitch and four bytes a pixel, and the texture must be BGRA of the
// same size; nothing is touched otherwise. `ready` and `event` may be NULL. Returns SHOW_COMMITTED
// if the copy was committed; otherwise neither `ready` nor `done` is called.
int
pvg_frame_source_show_surface_async_event(void *source, uint32_t mapping, uint32_t width, uint32_t height,
                                          uint32_t pitch, void *opaque_texture, void *opaque_event,
                                          uint64_t signal_value, void (*ready)(void *context),
                                          void *ready_context,
                                          void (*done)(void *context, bool completed), void *done_context)
{
   id<MTLDevice> metal = (__bridge id<MTLDevice>)pvg_frame_source_metal(source);
   id<MTLCommandQueue> queue = (__bridge id<MTLCommandQueue>)pvg_frame_source_export_queue(source);
   id<MTLTexture> texture = (__bridge id<MTLTexture>)opaque_texture;
   id<MTLSharedEvent> event = (__bridge id<MTLSharedEvent>)opaque_event;
   @autoreleasepool {
      @try {
         if (!width || !height || texture.width != width || texture.height != height ||
             texture.pixelFormat != MTLPixelFormatBGRA8Unorm)
            return SHOW_MISMATCH;
         IOSurfaceRef surface = (IOSurfaceRef)pvg_frame_source_retain_surface(source, mapping);
         if (!surface)
            return SHOW_NO_SURFACE;
         id<MTLTexture> from = nil;
         if (IOSurfaceGetWidth(surface) == width && IOSurfaceGetHeight(surface) == height &&
             IOSurfaceGetBytesPerRow(surface) == pitch && IOSurfaceGetBytesPerElement(surface) == 4 &&
             IOSurfaceGetPlaneCount(surface) <= 1 && (uint64_t)pitch * height <= IOSurfaceGetAllocSize(surface))
            from = shown_texture(metal, surface, width, height);
         // The texture holds the surface from here on, if there is one.
         CFRelease(surface);
         if (!from)
            return SHOW_MISMATCH;
         id<MTLCommandBuffer> commands = [queue commandBuffer];
         id<MTLBlitCommandEncoder> blit = [commands blitCommandEncoder];
         if (!blit)
            return SHOW_FAILED;
         [blit copyFromTexture:from toTexture:texture];
         [blit endEncoding];
         if (event && signal_value > 0)
            [commands encodeSignalEvent:event value:signal_value];
         [commands addCompletedHandler:^(id<MTLCommandBuffer> completed) {
            done(done_context, completed.status == MTLCommandBufferStatusCompleted);
         }];
         if (ready)
            ready(ready_context);
         [commands commit];
         return SHOW_COMMITTED;
      } @catch (id thrown) {
         return SHOW_FAILED;
      }
   }
}

// Lets go of the texture kept over the mapper's surface under `mapping`, if there is one: the guest
// gives that surface up (protocol 1.8, K_UNSHOW), and the mapper unmaps none that is still in use.
// A copy on its way keeps its own hold until the GPU is done with it.
void
pvg_frame_source_forget_surface(void *source, uint32_t mapping)
{
   @autoreleasepool {
      IOSurfaceRef surface = (IOSurfaceRef)pvg_frame_source_retain_surface(source, mapping);
      if (!surface)
         return;
      uint32_t surface_id = IOSurfaceGetID(surface);
      CFRelease(surface);
      id<MTLTexture> gone[SHOWN_KEPT];
      os_unfair_lock_lock(&shown_lock);
      for (uint32_t i = 0; i < SHOWN_KEPT; ++i) {
         gone[i] = nil;
         if (shown_textures[i] && shown_surfaces[i] == surface_id) {
            gone[i] = shown_textures[i];
            shown_textures[i] = nil;
            shown_surfaces[i] = 0;
         }
      }
      os_unfair_lock_unlock(&shown_lock);
      for (uint32_t i = 0; i < SHOWN_KEPT; ++i)
         gone[i] = nil;
   }
}

// Lets the kept textures go, and with them their hold on the guest's surfaces: when the
// device's display shows frames again, the picture's size changes, or the frames end.
void
pvg_frame_source_forget_shown(void *source)
{
   (void)source;
   @autoreleasepool {
      id<MTLTexture> gone[SHOWN_KEPT];
      os_unfair_lock_lock(&shown_lock);
      for (uint32_t i = 0; i < SHOWN_KEPT; ++i) {
         gone[i] = shown_textures[i];
         shown_textures[i] = nil;
         shown_surfaces[i] = 0;
      }
      os_unfair_lock_unlock(&shown_lock);
      for (uint32_t i = 0; i < SHOWN_KEPT; ++i)
         gone[i] = nil;
   }
}
