//! Dynamic `ash` Vulkan presenter (`libvulkan.so.1`) for X11 (`VK_KHR_xcb_surface`), Wayland
//! fallback (`VK_KHR_wayland_surface`), and hybrid GPU offload (`VK_EXT_physical_device_drm`).
//!
//! Renders the guest frame (zero-copy imported dmabuf OR CPU staging upload) and the `tiny-skia`
//! UI overlay in a single render pass, with `VK_ERROR_DEVICE_LOST` detection for `gpu_reset`.

pub mod import;
pub mod offload;
pub mod shaders;
pub mod thumbnail;

use crate::frames::ring::is_dmabuf;
use crate::frames::screen_frame::Placement;
use crate::frames::{CpuFrame, SlotFrame};
use ash::khr::{surface as khr_surface, swapchain as khr_swapchain, wayland_surface, xcb_surface};
use ash::vk;
use import::{ImportedDmabuf, UploadTexture};
use shaders::{FLAG_FORCE_OPAQUE, FLAG_SWAP_RB, FRAG_SPV, PushConstants, VERT_SPV, placement_to_ndc};
use std::collections::HashMap;
use std::ffi::{CStr, c_void};
use tiny_skia::Pixmap;

#[derive(Debug, Clone, Copy)]
pub enum SurfaceTarget {
    Xcb { connection: *mut c_void, window: u32 },
    Wayland { display: *mut c_void, surface: *mut c_void },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentError {
    DeviceLost,
    OutOfDate,
    DmabufUnsupported,
    Failed,
}

struct SwapchainState {
    handle: vk::SwapchainKHR,
    extent: vk::Extent2D,
    views: Vec<vk::ImageView>,
    framebuffers: Vec<vk::Framebuffer>,
}

pub struct VulkanPresenter {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_loader: khr_surface::Instance,
    surface: vk::SurfaceKHR,
    physical: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    device: ash::Device,
    queue: vk::Queue,
    swapchain_loader: khr_swapchain::Device,
    render_pass: vk::RenderPass,
    desc_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    sampler: vk::Sampler,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    sem_avail: vk::Semaphore,
    sem_done: vk::Semaphore,
    fence: vk::Fence,
    swapchain: Option<SwapchainState>,
    dmabuf_cache: HashMap<(u32, u32), ImportedDmabuf>,
    cpu_tex: Option<UploadTexture>,
    overlay_tex: Option<UploadTexture>,
    pub device_name: String,
    pub matched_guest_gpu: bool,
    pub supports_dmabuf: bool,
}

impl VulkanPresenter {
    pub fn new(target: SurfaceTarget, width: u32, height: u32, guest_card_pci: &str) -> Result<Self, String> {
        // SAFETY: Dynamically loads `libvulkan.so.1`.
        let entry = unsafe { ash::Entry::load().map_err(|e| format!("vulkan load: {e}"))? };
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"guesthouse-screen")
            .api_version(vk::make_api_version(0, 1, 1, 0));

        let surface_ext = match target {
            SurfaceTarget::Xcb { .. } => xcb_surface::NAME.as_ptr(),
            SurfaceTarget::Wayland { .. } => wayland_surface::NAME.as_ptr(),
        };
        let inst_exts = [khr_surface::NAME.as_ptr(), surface_ext];
        let inst_info =
            vk::InstanceCreateInfo::default().application_info(&app_info).enabled_extension_names(&inst_exts);
        // SAFETY: Extension pointers are static NUL-terminated strings.
        let instance =
            unsafe { entry.create_instance(&inst_info, None).map_err(|e| format!("vkCreateInstance: {e}"))? };
        let surface_loader = khr_surface::Instance::new(&entry, &instance);

        let surface = match target {
            SurfaceTarget::Xcb { connection, window } => {
                let xcb_loader = xcb_surface::Instance::new(&entry, &instance);
                let info = vk::XcbSurfaceCreateInfoKHR::default().connection(connection).window(window);
                // SAFETY: Caller supplies a live XCB connection and window id.
                unsafe { xcb_loader.create_xcb_surface(&info, None) }
            }
            SurfaceTarget::Wayland { display, surface } => {
                let wl_loader = wayland_surface::Instance::new(&entry, &instance);
                let info = vk::WaylandSurfaceCreateInfoKHR::default().display(display).surface(surface);
                // SAFETY: Caller supplies a live wl_display and wl_surface pointer.
                unsafe { wl_loader.create_wayland_surface(&info, None) }
            }
        }
        .map_err(|e| format!("create Vulkan surface: {e}"))?;

        let chosen = offload::pick_physical_device(&instance, &surface_loader, surface, guest_card_pci)
            .ok_or_else(|| "no suitable Vulkan GPU found".to_owned())?;

        // SAFETY: `chosen.physical` is valid.
        let mem_props = unsafe { instance.get_physical_device_memory_properties(chosen.physical) };
        let avail_exts =
            unsafe { instance.enumerate_device_extension_properties(chosen.physical).unwrap_or_default() };
        let has_ext = |name: &CStr| {
            avail_exts.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) == name })
        };

        let mut dev_exts = vec![khr_swapchain::NAME.as_ptr()];
        for opt in [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
            ash::khr::image_format_list::NAME,
        ] {
            if has_ext(opt) {
                dev_exts.push(opt.as_ptr());
            }
        }

        let prio = [1.0f32];
        let q_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(chosen.queue_family)
            .queue_priorities(&prio);
        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(std::slice::from_ref(&q_info))
            .enabled_extension_names(&dev_exts);
        // SAFETY: All pointers live for the call.
        let device = unsafe {
            instance
                .create_device(chosen.physical, &dev_info, None)
                .map_err(|e| format!("vkCreateDevice: {e}"))?
        };
        // SAFETY: Queue family 0 was requested.
        let queue = unsafe { device.get_device_queue(chosen.queue_family, 0) };
        let swapchain_loader = khr_swapchain::Device::new(&instance, &device);

        let swap_format = pick_surface_format(&surface_loader, chosen.physical, surface);
        let render_pass = create_render_pass(&device, swap_format.format)?;
        let desc_layout = create_desc_layout(&device)?;
        let desc_pool = create_desc_pool(&device)?;
        let (pipeline_layout, pipeline) = create_pipeline(&device, render_pass, desc_layout)?;
        let sampler = create_sampler(&device)?;
        let cmd_pool = unsafe {
            device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(chosen.queue_family),
                    None,
                )
                .map_err(|e| format!("cmd pool: {e}"))?
        };
        let cmd_buf = unsafe {
            device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(cmd_pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                )
                .map_err(|e| format!("cmd buf: {e}"))?[0]
        };
        let sem_avail = unsafe {
            device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|e| e.to_string())?
        };
        let sem_done = unsafe {
            device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(|e| e.to_string())?
        };
        let fence = unsafe {
            device
                .create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)
                .map_err(|e| e.to_string())?
        };

        let mut this = Self {
            _entry: entry,
            instance,
            surface_loader,
            surface,
            physical: chosen.physical,
            mem_props,
            device,
            queue,
            swapchain_loader,
            render_pass,
            desc_layout,
            desc_pool,
            pipeline_layout,
            pipeline,
            sampler,
            cmd_pool,
            cmd_buf,
            sem_avail,
            sem_done,
            fence,
            swapchain: None,
            dmabuf_cache: HashMap::new(),
            cpu_tex: None,
            overlay_tex: None,
            device_name: chosen.name,
            matched_guest_gpu: chosen.matched_guest_gpu,
            supports_dmabuf: chosen.supports_dmabuf,
        };
        this.recreate_swapchain(width, height)?;
        Ok(this)
    }

    pub fn recreate_swapchain(&mut self, width: u32, height: u32) -> Result<(), String> {
        // SAFETY: Wait for device idle before recreating swapchain.
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        self.destroy_swapchain();

        // SAFETY: `self.physical` and `self.surface` are valid.
        let caps = unsafe {
            self.surface_loader
                .get_physical_device_surface_capabilities(self.physical, self.surface)
                .map_err(|e| format!("surface caps: {e}"))?
        };
        let fmt = pick_surface_format(&self.surface_loader, self.physical, self.surface);
        let modes = unsafe {
            self.surface_loader
                .get_physical_device_surface_present_modes(self.physical, self.surface)
                .unwrap_or_default()
        };
        let present_mode = if modes.contains(&vk::PresentModeKHR::MAILBOX) {
            vk::PresentModeKHR::MAILBOX
        } else {
            vk::PresentModeKHR::FIFO
        };
        let extent = if caps.current_extent.width != u32::MAX && caps.current_extent.width > 0 {
            caps.current_extent
        } else {
            vk::Extent2D {
                width: width.clamp(caps.min_image_extent.width.max(1), caps.max_image_extent.width.max(1)),
                height: height
                    .clamp(caps.min_image_extent.height.max(1), caps.max_image_extent.height.max(1)),
            }
        };
        let mut count = caps.min_image_count + 1;
        if caps.max_image_count > 0 && count > caps.max_image_count {
            count = caps.max_image_count;
        }
        let info = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(count)
            .image_format(fmt.format)
            .image_color_space(fmt.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true);
        // SAFETY: `info` is valid.
        let handle = unsafe {
            self.swapchain_loader
                .create_swapchain(&info, None)
                .map_err(|e| format!("create_swapchain: {e}"))?
        };
        let images = unsafe {
            self.swapchain_loader
                .get_swapchain_images(handle)
                .map_err(|e| format!("get_swapchain_images: {e}"))?
        };
        let mut views = Vec::with_capacity(images.len());
        let mut framebuffers = Vec::with_capacity(images.len());
        for img in images {
            let v = unsafe {
                self.device
                    .create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(img)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(fmt.format)
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            }),
                        None,
                    )
                    .map_err(|e| format!("swapchain view: {e}"))?
            };
            let fb = unsafe {
                self.device
                    .create_framebuffer(
                        &vk::FramebufferCreateInfo::default()
                            .render_pass(self.render_pass)
                            .attachments(std::slice::from_ref(&v))
                            .width(extent.width)
                            .height(extent.height)
                            .layers(1),
                        None,
                    )
                    .map_err(|e| format!("framebuffer: {e}"))?
            };
            views.push(v);
            framebuffers.push(fb);
        }
        self.swapchain = Some(SwapchainState { handle, extent, views, framebuffers });
        Ok(())
    }

    fn destroy_swapchain(&mut self) {
        if let Some(sc) = self.swapchain.take() {
            // SAFETY: Device is idle before destroying swapchain objects.
            unsafe {
                for fb in sc.framebuffers {
                    self.device.destroy_framebuffer(fb, None);
                }
                for v in sc.views {
                    self.device.destroy_image_view(v, None);
                }
                self.swapchain_loader.destroy_swapchain(sc.handle, None);
            }
        }
    }

    /// Presents a frame (zero-copy dmabuf `SlotFrame`, CPU `CpuFrame`, or black screen) plus
    /// optional `tiny-skia` overlay in a single Vulkan render pass.
    pub fn present(
        &mut self,
        slot: Option<&SlotFrame>,
        cpu: Option<&CpuFrame>,
        placement: Placement,
        win_w: f32,
        win_h: f32,
        overlay: Option<&Pixmap>,
    ) -> Result<(), PresentError> {
        let Some(sc_handle) = self.swapchain.as_ref().map(|s| s.handle) else {
            return Err(PresentError::OutOfDate);
        };
        let extent = self.swapchain.as_ref().map(|s| s.extent).unwrap();

        // Wait for previous frame to finish before reusing command buffer / staging textures.
        // SAFETY: Fence is valid.
        unsafe {
            match self.device.wait_for_fences(&[self.fence], true, 2_000_000_000) {
                Ok(()) => {}
                Err(vk::Result::ERROR_DEVICE_LOST) => return Err(PresentError::DeviceLost),
                Err(_) => return Err(PresentError::Failed),
            }
        }

        // Acquire swapchain image.
        let image_idx = unsafe {
            match self.swapchain_loader.acquire_next_image(
                sc_handle,
                1_000_000_000,
                self.sem_avail,
                vk::Fence::null(),
            ) {
                Ok((idx, _)) => idx,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR | vk::Result::SUBOPTIMAL_KHR) => {
                    return Err(PresentError::OutOfDate);
                }
                Err(vk::Result::ERROR_DEVICE_LOST) => return Err(PresentError::DeviceLost),
                Err(_) => return Err(PresentError::Failed),
            }
        };

        // Prepare picture descriptor set (dmabuf zero-copy OR CPU/memfd upload).
        let mut dmabuf_to_transition: Option<vk::Image> = None;
        let mut cpu_upload_needed = false;
        let mut pic_desc: Option<(vk::DescriptorSet, u32)> = None;

        if let Some(s) = slot {
            if is_dmabuf(&s.file) {
                if !self.supports_dmabuf {
                    return Err(PresentError::DmabufUnsupported);
                }
                let key = (s.generation, s.slot);
                if self.dmabuf_cache.keys().any(|(g, _)| *g != s.generation) {
                    let old: Vec<_> = self.dmabuf_cache.drain().collect();
                    for (_, imp) in old {
                        imp.destroy(&self.device, self.desc_pool);
                    }
                }
                if !self.dmabuf_cache.contains_key(&key) {
                    let imp = ImportedDmabuf::import(
                        &self.device,
                        &self.mem_props,
                        self.desc_pool,
                        self.desc_layout,
                        self.sampler,
                        &s.file,
                        s.descriptor,
                    )
                    .map_err(|_| PresentError::DmabufUnsupported)?;
                    self.dmabuf_cache.insert(key, imp);
                }
                if let Some(imp) = self.dmabuf_cache.get(&key) {
                    dmabuf_to_transition = Some(imp.image);
                    let flags = FLAG_FORCE_OPAQUE | if imp.swap_rb { FLAG_SWAP_RB } else { 0 };
                    pic_desc = Some((imp.desc_set, flags));
                }
            } else {
                // Memory slot (`!is_dmabuf`): pread into staging texture.
                let d = s.descriptor;
                let total = (d.stride as usize).saturating_mul(d.height as usize);
                let mut bytes = vec![0u8; total];
                let mut done = 0;
                while done < total {
                    match rustix::io::pread(s.file.as_ref(), &mut bytes[done..], d.offset + done as u64) {
                        Ok(n) if n > 0 => done += n,
                        _ => break,
                    }
                }
                if done == total {
                    self.ensure_cpu_tex(d.width, d.height, vk::Format::B8G8R8A8_UNORM)?;
                    if let Some(tex) = &self.cpu_tex {
                        tex.write_rows(&bytes, d.stride as usize);
                        cpu_upload_needed = true;
                        pic_desc = Some((tex.desc_set, FLAG_FORCE_OPAQUE));
                    }
                }
            }
        } else if let Some(c) = cpu {
            self.ensure_cpu_tex(c.width, c.height, vk::Format::B8G8R8A8_UNORM)?;
            if let Some(tex) = &self.cpu_tex {
                tex.write_rows(&c.bgra, c.stride as usize);
                cpu_upload_needed = true;
                pic_desc = Some((tex.desc_set, FLAG_FORCE_OPAQUE));
            }
        }

        // Prepare overlay texture if visible.
        let mut overlay_upload_needed = false;
        let overlay_desc = if let Some(pm) = overlay {
            self.ensure_overlay_tex(pm.width(), pm.height())?;
            if let Some(tex) = &self.overlay_tex {
                tex.write_rows(pm.data(), (pm.width() as usize) * 4);
                overlay_upload_needed = true;
                Some(tex.desc_set)
            } else {
                None
            }
        } else {
            None
        };

        // Record command buffer.
        let fb = self.swapchain.as_ref().unwrap().framebuffers[image_idx as usize];
        // SAFETY: Fence was waited so `cmd_buf` is idle.
        unsafe {
            self.device
                .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())
                .map_err(|_| PresentError::Failed)?;
            self.device
                .begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(|_| PresentError::Failed)?;

            if let Some(img) = dmabuf_to_transition {
                transition_image(
                    &self.device,
                    self.cmd_buf,
                    img,
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::SHADER_READ,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::FRAGMENT_SHADER,
                );
            }
            if cpu_upload_needed && let Some(tex) = &mut self.cpu_tex {
                record_upload(&self.device, self.cmd_buf, tex);
            }
            if overlay_upload_needed && let Some(tex) = &mut self.overlay_tex {
                record_upload(&self.device, self.cmd_buf, tex);
            }

            let clear = vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] } };
            let rp_begin = vk::RenderPassBeginInfo::default()
                .render_pass(self.render_pass)
                .framebuffer(fb)
                .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent })
                .clear_values(std::slice::from_ref(&clear));
            self.device.cmd_begin_render_pass(self.cmd_buf, &rp_begin, vk::SubpassContents::INLINE);
            self.device.cmd_bind_pipeline(self.cmd_buf, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            let vp = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: extent.width as f32,
                height: extent.height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let scissor = vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent };
            self.device.cmd_set_viewport(self.cmd_buf, 0, &[vp]);
            self.device.cmd_set_scissor(self.cmd_buf, 0, &[scissor]);

            if let Some((set, flags)) = pic_desc {
                let pc = PushConstants { rect: placement_to_ndc(placement, win_w, win_h), flags };
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline_layout,
                    0,
                    &[set],
                    &[],
                );
                self.device.cmd_push_constants(
                    self.cmd_buf,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    pc.bytes(),
                );
                self.device.cmd_draw(self.cmd_buf, 4, 1, 0, 0);
            }

            if let Some(set) = overlay_desc {
                let pc = PushConstants { rect: [-1.0, -1.0, 1.0, 1.0], flags: 0 };
                self.device.cmd_bind_descriptor_sets(
                    self.cmd_buf,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.pipeline_layout,
                    0,
                    &[set],
                    &[],
                );
                self.device.cmd_push_constants(
                    self.cmd_buf,
                    self.pipeline_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    pc.bytes(),
                );
                self.device.cmd_draw(self.cmd_buf, 4, 1, 0, 0);
            }

            self.device.cmd_end_render_pass(self.cmd_buf);
            self.device.end_command_buffer(self.cmd_buf).map_err(|_| PresentError::Failed)?;

            let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(std::slice::from_ref(&self.sem_avail))
                .wait_dst_stage_mask(&wait_stages)
                .command_buffers(std::slice::from_ref(&self.cmd_buf))
                .signal_semaphores(std::slice::from_ref(&self.sem_done));
            let _ = self.device.reset_fences(&[self.fence]);
            match self.device.queue_submit(self.queue, &[submit], self.fence) {
                Ok(()) => {}
                Err(vk::Result::ERROR_DEVICE_LOST) => return Err(PresentError::DeviceLost),
                Err(_) => return Err(PresentError::Failed),
            }

            let present_info = vk::PresentInfoKHR::default()
                .wait_semaphores(std::slice::from_ref(&self.sem_done))
                .swapchains(std::slice::from_ref(&sc_handle))
                .image_indices(std::slice::from_ref(&image_idx));
            match self.swapchain_loader.queue_present(self.queue, &present_info) {
                Ok(_) => Ok(()),
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR | vk::Result::SUBOPTIMAL_KHR) => {
                    Err(PresentError::OutOfDate)
                }
                Err(vk::Result::ERROR_DEVICE_LOST) => Err(PresentError::DeviceLost),
                Err(_) => Err(PresentError::Failed),
            }
        }
    }

    fn ensure_cpu_tex(&mut self, w: u32, h: u32, fmt: vk::Format) -> Result<(), PresentError> {
        if self.cpu_tex.as_ref().is_some_and(|t| t.width == w && t.height == h && t.format == fmt) {
            return Ok(());
        }
        if let Some(old) = self.cpu_tex.take() {
            old.destroy(&self.device, self.desc_pool);
        }
        let tex = UploadTexture::new(
            &self.device,
            &self.mem_props,
            self.desc_pool,
            self.desc_layout,
            self.sampler,
            w,
            h,
            fmt,
        )
        .map_err(|_| PresentError::Failed)?;
        self.cpu_tex = Some(tex);
        Ok(())
    }

    fn ensure_overlay_tex(&mut self, w: u32, h: u32) -> Result<(), PresentError> {
        if self.overlay_tex.as_ref().is_some_and(|t| t.width == w && t.height == h) {
            return Ok(());
        }
        if let Some(old) = self.overlay_tex.take() {
            old.destroy(&self.device, self.desc_pool);
        }
        let tex = UploadTexture::new(
            &self.device,
            &self.mem_props,
            self.desc_pool,
            self.desc_layout,
            self.sampler,
            w,
            h,
            vk::Format::R8G8B8A8_UNORM,
        )
        .map_err(|_| PresentError::Failed)?;
        self.overlay_tex = Some(tex);
        Ok(())
    }
}

impl Drop for VulkanPresenter {
    fn drop(&mut self) {
        // SAFETY: Synchronize device before releasing Vulkan handles.
        unsafe {
            let _ = self.device.device_wait_idle();
            for (_, imp) in self.dmabuf_cache.drain() {
                imp.destroy(&self.device, self.desc_pool);
            }
            if let Some(t) = self.cpu_tex.take() {
                t.destroy(&self.device, self.desc_pool);
            }
            if let Some(t) = self.overlay_tex.take() {
                t.destroy(&self.device, self.desc_pool);
            }
            self.destroy_swapchain();
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_semaphore(self.sem_done, None);
            self.device.destroy_semaphore(self.sem_avail, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_descriptor_set_layout(self.desc_layout, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_device(None);
            self.surface_loader.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn transition_image(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .src_access_mask(src_access)
        .dst_access_mask(dst_access);
    // SAFETY: Caller guarantees `cmd` is recording and `image` is valid.
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

unsafe fn record_upload(device: &ash::Device, cmd: vk::CommandBuffer, tex: &mut UploadTexture) {
    let old =
        if tex.initialized { vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL } else { vk::ImageLayout::UNDEFINED };
    // SAFETY: Caller guarantees `cmd` is recording.
    unsafe {
        transition_image(
            device,
            cmd,
            tex.image,
            old,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
        );
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: tex.width, height: tex.height, depth: 1 });
        device.cmd_copy_buffer_to_image(
            cmd,
            tex.staging_buf,
            tex.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            &[region],
        );
        transition_image(
            device,
            cmd,
            tex.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
        );
    }
    tex.initialized = true;
}

fn pick_surface_format(
    loader: &khr_surface::Instance,
    pd: vk::PhysicalDevice,
    surface: vk::SurfaceKHR,
) -> vk::SurfaceFormatKHR {
    // SAFETY: `pd` and `surface` are valid.
    let list = unsafe { loader.get_physical_device_surface_formats(pd, surface).unwrap_or_default() };
    list.iter()
        .copied()
        .find(|f| matches!(f.format, vk::Format::B8G8R8A8_UNORM | vk::Format::R8G8B8A8_UNORM))
        .or_else(|| list.first().copied())
        .unwrap_or(vk::SurfaceFormatKHR {
            format: vk::Format::B8G8R8A8_UNORM,
            color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
        })
}

fn create_render_pass(device: &ash::Device, format: vk::Format) -> Result<vk::RenderPass, String> {
    let att = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR);
    let color_ref =
        vk::AttachmentReference { attachment: 0, layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL };
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(std::slice::from_ref(&color_ref));
    let dep = vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
    let info = vk::RenderPassCreateInfo::default()
        .attachments(std::slice::from_ref(&att))
        .subpasses(std::slice::from_ref(&subpass))
        .dependencies(std::slice::from_ref(&dep));
    // SAFETY: `device` and `info` are valid.
    unsafe { device.create_render_pass(&info, None).map_err(|e| format!("render pass: {e}")) }
}

fn create_desc_layout(device: &ash::Device) -> Result<vk::DescriptorSetLayout, String> {
    let binding = vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT);
    unsafe {
        device
            .create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(std::slice::from_ref(&binding)),
                None,
            )
            .map_err(|e| format!("desc layout: {e}"))
    }
}

fn create_desc_pool(device: &ash::Device) -> Result<vk::DescriptorPool, String> {
    let size =
        vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 64 };
    unsafe {
        device
            .create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(64)
                    .pool_sizes(std::slice::from_ref(&size)),
                None,
            )
            .map_err(|e| format!("desc pool: {e}"))
    }
}

fn create_sampler(device: &ash::Device) -> Result<vk::Sampler, String> {
    unsafe {
        device
            .create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )
            .map_err(|e| format!("sampler: {e}"))
    }
}

fn create_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    desc_layout: vk::DescriptorSetLayout,
) -> Result<(vk::PipelineLayout, vk::Pipeline), String> {
    let vs = unsafe {
        device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(VERT_SPV), None)
            .map_err(|e| format!("vs: {e}"))?
    };
    let fs = unsafe {
        device
            .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(FRAG_SPV), None)
            .map_err(|e| format!("fs: {e}"))?
    };
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs)
            .name(c"main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs)
            .name(c"main"),
    ];
    let pc_range = vk::PushConstantRange {
        stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
        offset: 0,
        size: 20,
    };
    let layout = unsafe {
        device
            .create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&desc_layout))
                    .push_constant_ranges(std::slice::from_ref(&pc_range)),
                None,
            )
            .map_err(|e| format!("pipeline layout: {e}"))?
    };
    let vi = vk::PipelineVertexInputStateCreateInfo::default();
    let ia =
        vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
    let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
    let rast = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let ms =
        vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
    // Premultiplied alpha blending (matches tiny-skia Pixmap output).
    let blend_att = vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ONE)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(vk::ColorComponentFlags::RGBA);
    let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(std::slice::from_ref(&blend_att));
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vi)
        .input_assembly_state(&ia)
        .viewport_state(&vp)
        .rasterization_state(&rast)
        .multisample_state(&ms)
        .color_blend_state(&cb)
        .dynamic_state(&ds)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0);
    let pipe = unsafe {
        device
            .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
            .map_err(|(_, e)| format!("pipeline: {e}"))?[0]
    };
    unsafe {
        device.destroy_shader_module(vs, None);
        device.destroy_shader_module(fs, None);
    }
    Ok((layout, pipe))
}
