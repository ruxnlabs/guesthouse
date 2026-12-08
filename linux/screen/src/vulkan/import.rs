//! Vulkan dmabuf image import (`VK_EXT_external_memory_dma_buf` + `VK_EXT_image_drm_format_modifier`)
//! and reusable host-visible staging texture for CPU frames and `tiny-skia` overlays.

use ash::vk;
use guesthouse_frame_socket::Descriptor;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};

/// Maps a DRM fourcc into `(vk::Format, swap_rb_in_shader)`.
pub fn drm_fourcc_to_vk(fourcc: u32) -> Option<(vk::Format, bool)> {
    match &fourcc.to_le_bytes() {
        b"XR24" | b"AR24" => Some((vk::Format::B8G8R8A8_UNORM, false)),
        b"XB24" | b"AB24" => Some((vk::Format::R8G8B8A8_UNORM, false)),
        b"XR30" | b"AR30" => Some((vk::Format::A2R10G10B10_UNORM_PACK32, false)),
        b"XB30" | b"AB30" => Some((vk::Format::A2B10G10R10_UNORM_PACK32, false)),
        b"XR4H" | b"AR4H" | b"XB4H" | b"AB4H" => Some((vk::Format::R16G16B16A16_SFLOAT, false)),
        _ => None,
    }
}

pub fn find_memory_type(
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..mem_props.memory_type_count).find(|&i| {
        (type_bits & (1 << i)) != 0 && mem_props.memory_types[i as usize].property_flags.contains(required)
    })
}

/// An imported GPU dmabuf image ready to sample in the Vulkan render pass.
pub struct ImportedDmabuf {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub desc_set: vk::DescriptorSet,
    pub swap_rb: bool,
    pub width: u32,
    pub height: u32,
}

impl ImportedDmabuf {
    pub fn import(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        desc_pool: vk::DescriptorPool,
        desc_layout: vk::DescriptorSetLayout,
        sampler: vk::Sampler,
        file: &OwnedFd,
        d: Descriptor,
    ) -> Result<Self, &'static str> {
        let (format, swap_rb) = drm_fourcc_to_vk(d.format.fourcc).ok_or("unsupported dmabuf fourcc")?;
        let plane_layout = vk::SubresourceLayout {
            offset: d.offset,
            size: 0,
            row_pitch: u64::from(d.stride),
            array_pitch: 0,
            depth_pitch: 0,
        };
        let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(d.format.modifier)
            .plane_layouts(std::slice::from_ref(&plane_layout));
        let mut ext_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let img_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_info)
            .push_next(&mut mod_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: d.width, height: d.height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        // SAFETY: `device` is valid and `img_info` pointers live through creation.
        let image =
            unsafe { device.create_image(&img_info, None).map_err(|_| "vkCreateImage dmabuf failed")? };
        // SAFETY: `image` is valid.
        let reqs = unsafe { device.get_image_memory_requirements(image) };
        let mem_type = find_memory_type(mem_props, reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
            .ok_or("no matching memory type for dmabuf")?;

        // Vulkan takes ownership of the imported fd on success, so dup it first.
        let dup_fd = rustix::io::fcntl_dupfd_cloexec(file, 0).map_err(|_| "dup dmabuf fd failed")?;
        let raw_fd = dup_fd.into_raw_fd();
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut import_fd)
            .push_next(&mut dedicated)
            .allocation_size(reqs.size)
            .memory_type_index(mem_type);

        // SAFETY: `raw_fd` is a valid dup'd dmabuf fd.
        let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(_) => {
                // SAFETY: allocation failed so Vulkan did not consume `raw_fd`.
                unsafe { libc::close(raw_fd) };
                unsafe { device.destroy_image(image, None) };
                return Err("vkAllocateMemory dmabuf import failed");
            }
        };

        // SAFETY: `image` and `memory` were created on `device`.
        if unsafe { device.bind_image_memory(image, memory, 0) }.is_err() {
            unsafe {
                device.free_memory(memory, None);
                device.destroy_image(image, None);
            }
            return Err("vkBindImageMemory dmabuf failed");
        }

        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        // SAFETY: `image` is bound and valid.
        let view = match unsafe { device.create_image_view(&view_info, None) } {
            Ok(v) => v,
            Err(_) => {
                unsafe {
                    device.free_memory(memory, None);
                    device.destroy_image(image, None);
                }
                return Err("vkCreateImageView dmabuf failed");
            }
        };

        let set_alloc = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(desc_pool)
            .set_layouts(std::slice::from_ref(&desc_layout));
        // SAFETY: `desc_pool` and `desc_layout` are valid.
        let desc_set = match unsafe { device.allocate_descriptor_sets(&set_alloc) } {
            Ok(mut v) => v.remove(0),
            Err(_) => {
                unsafe {
                    device.destroy_image_view(view, None);
                    device.free_memory(memory, None);
                    device.destroy_image(image, None);
                }
                return Err("allocate descriptor set failed");
            }
        };

        let img_desc = vk::DescriptorImageInfo::default()
            .sampler(sampler)
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let write = vk::WriteDescriptorSet::default()
            .dst_set(desc_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .image_info(std::slice::from_ref(&img_desc));
        // SAFETY: `desc_set` and `view` are valid.
        unsafe { device.update_descriptor_sets(std::slice::from_ref(&write), &[]) };

        let _ = file.as_raw_fd();
        Ok(Self { image, memory, view, desc_set, swap_rb, width: d.width, height: d.height })
    }

    pub fn destroy(&self, device: &ash::Device, desc_pool: vk::DescriptorPool) {
        // SAFETY: Caller has waited for GPU idle before destroying imported resources.
        unsafe {
            let _ = device.free_descriptor_sets(desc_pool, &[self.desc_set]);
            device.destroy_image_view(self.view, None);
            device.free_memory(self.memory, None);
            device.destroy_image(self.image, None);
        }
    }
}

/// Reusable linear host-visible texture for CPU frames (QEMU D-Bus / memory slots) and `tiny-skia` overlays.
pub struct UploadTexture {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub desc_set: vk::DescriptorSet,
    pub staging_buf: vk::Buffer,
    pub staging_mem: vk::DeviceMemory,
    pub staging_ptr: *mut u8,
    pub staging_cap: usize,
    pub width: u32,
    pub height: u32,
    pub format: vk::Format,
    pub initialized: bool,
}

impl UploadTexture {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        desc_pool: vk::DescriptorPool,
        desc_layout: vk::DescriptorSetLayout,
        sampler: vk::Sampler,
        width: u32,
        height: u32,
        format: vk::Format,
    ) -> Result<Self, &'static str> {
        let w = width.max(1);
        let h = height.max(1);
        let img_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(format)
            .extent(vk::Extent3D { width: w, height: h, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: `device` is valid.
        let image = unsafe { device.create_image(&img_info, None).map_err(|_| "create upload image")? };
        let reqs = unsafe { device.get_image_memory_requirements(image) };
        let mem_type =
            find_memory_type(mem_props, reqs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| {
                    find_memory_type(mem_props, reqs.memory_type_bits, vk::MemoryPropertyFlags::empty())
                })
                .ok_or("no device memory type")?;
        let memory = unsafe {
            device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default().allocation_size(reqs.size).memory_type_index(mem_type),
                    None,
                )
                .map_err(|_| "alloc upload image")?
        };
        unsafe { device.bind_image_memory(image, memory, 0).map_err(|_| "bind upload image")? };
        let view = unsafe {
            device
                .create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        }),
                    None,
                )
                .map_err(|_| "create upload view")?
        };
        let staging_cap = (w as usize) * (h as usize) * 4;
        let staging_buf = unsafe {
            device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(staging_cap as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
                .map_err(|_| "create staging buf")?
        };
        let breqs = unsafe { device.get_buffer_memory_requirements(staging_buf) };
        let host_type = find_memory_type(
            mem_props,
            breqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .ok_or("no host visible memory")?;
        let staging_mem = unsafe {
            device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(breqs.size)
                        .memory_type_index(host_type),
                    None,
                )
                .map_err(|_| "alloc staging mem")?
        };
        unsafe { device.bind_buffer_memory(staging_buf, staging_mem, 0).map_err(|_| "bind staging")? };
        let staging_ptr = unsafe {
            device
                .map_memory(staging_mem, 0, staging_cap as u64, vk::MemoryMapFlags::empty())
                .map_err(|_| "map staging")?
        }
        .cast::<u8>();

        let desc_set = unsafe {
            device
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(desc_pool)
                        .set_layouts(std::slice::from_ref(&desc_layout)),
                )
                .map_err(|_| "alloc upload desc")?
                .remove(0)
        };
        let img_desc = vk::DescriptorImageInfo::default()
            .sampler(sampler)
            .image_view(view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        unsafe {
            device.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(desc_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(std::slice::from_ref(&img_desc))],
                &[],
            );
        }
        Ok(Self {
            image,
            memory,
            view,
            desc_set,
            staging_buf,
            staging_mem,
            staging_ptr,
            staging_cap,
            width: w,
            height: h,
            format,
            initialized: false,
        })
    }

    pub fn write_rows(&self, src: &[u8], stride: usize) {
        let row_bytes = (self.width as usize) * 4;
        // SAFETY: `staging_ptr` is persistently mapped for `staging_cap == width * height * 4` bytes.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.staging_ptr, self.staging_cap) };
        if stride == row_bytes && src.len() >= self.staging_cap {
            dst.copy_from_slice(&src[..self.staging_cap]);
        } else {
            for y in 0..self.height as usize {
                let s0 = y * stride;
                let d0 = y * row_bytes;
                if s0 + row_bytes <= src.len() {
                    dst[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
                }
            }
        }
    }

    pub fn destroy(&self, device: &ash::Device, desc_pool: vk::DescriptorPool) {
        // SAFETY: GPU is idle before destruction.
        unsafe {
            let _ = device.free_descriptor_sets(desc_pool, &[self.desc_set]);
            device.unmap_memory(self.staging_mem);
            device.destroy_buffer(self.staging_buf, None);
            device.free_memory(self.staging_mem, None);
            device.destroy_image_view(self.view, None);
            device.free_memory(self.memory, None);
            device.destroy_image(self.image, None);
        }
    }
}
