// SPDX-License-Identifier: GPL-3.0-or-later
//! The seam the spike is about: a decoder surface (DMA-BUFs) becomes a `wgpu::Texture` of the Vulkan backend.
//! wgpu-hal has no function for it, so the `VkImage` is made with `ash` on the device of wgpu and then wrapped
//! with `texture_from_raw`. Also here: the barriers and the wait that wgpu cannot express.
#![allow(unsafe_code)]

use std::ffi::CStr;
use std::os::fd::{AsRawFd, IntoRawFd, OwnedFd};

use ash::{ext, khr, vk};
use wgpu::hal::api::Vulkan;

use crate::ffi::{Object, Plane, Surface};

/// What the import needs beyond the device extensions wgpu-hal enables by itself (it already takes
/// VK_KHR_external_memory_fd and VK_EXT_external_memory_dma_buf where they exist).
const EXTENSIONS: [&CStr; 5] = [
    ext::image_drm_format_modifier::NAME,
    ext::queue_family_foreign::NAME,
    khr::external_semaphore_fd::NAME,
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
];

const DMA_BUF: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;

/// The extensions of the import this adapter lacks.
pub fn missing_extensions(adapter: &wgpu::Adapter) -> Vec<String> {
    // SAFETY: the adapter is only asked for its capabilities.
    let Some(hal) = (unsafe { adapter.as_hal::<Vulkan>() }) else {
        return vec!["the Vulkan backend".into()];
    };
    let caps = hal.physical_device_capabilities();
    EXTENSIONS
        .iter()
        .filter(|name| !caps.supports_extension(name))
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

/// `Adapter::request_device`, plus the extensions of the import.
pub fn open_device(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), String> {
    // SAFETY: the guard is dropped before the adapter is used again.
    let hal = unsafe { adapter.as_hal::<Vulkan>() }.ok_or("the adapter is not on Vulkan")?;
    // SAFETY: the callback only adds extensions, and `missing_extensions` has found the adapter to have them.
    let open = unsafe {
        hal.open_with_callback(
            desc.required_features,
            &desc.memory_hints,
            Some(Box::new(|args| {
                for name in EXTENSIONS {
                    if !args.extensions.contains(&name) {
                        args.extensions.push(name);
                    }
                }
            })),
        )
    }
    .map_err(|e| format!("open_with_callback: {e}"))?;
    drop(hal);
    // SAFETY: the hal device was just opened on this adapter with the features of `desc`.
    unsafe { adapter.create_device_from_hal(open, desc) }
        .map_err(|e| format!("create_device_from_hal: {e}"))
}

/// How a surface is presented to wgpu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layout {
    /// One `NV12` image, sampled through views of its planes (as on Windows).
    Nv12,
    /// One `R8Unorm` and one `Rg8Unorm` image on the same memory.
    Planes,
}

/// A decoder surface as wgpu textures: the views of the two planes, and what the barriers need.
pub struct Imported {
    pub luma: wgpu::TextureView,
    pub chroma: wgpu::TextureView,
    pub textures: Vec<wgpu::Texture>,
    images: Vec<vk::Image>,
    /// A descriptor of the first object, for its fences.
    pub fence_source: OwnedFd,
}

/// Raw Vulkan on the device of wgpu. Has to go before the device.
pub struct Bridge {
    device: ash::Device,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    queue: vk::Queue,
    family: u32,
    memory_fd: khr::external_memory_fd::Device,
    semaphore_fd: khr::external_semaphore_fd::Device,
    pool: vk::CommandPool,
    slots: Vec<(vk::CommandBuffer, vk::Semaphore)>,
}

fn vk_err(what: &str) -> impl Fn(vk::Result) -> String + '_ {
    move |e| format!("{what}: {e}")
}

impl Bridge {
    /// `slots` is the number of pictures that can be on the GPU at a time.
    pub fn new(device: &wgpu::Device, slots: usize) -> Result<Self, String> {
        // SAFETY: the handles are copied; the caller drops the Bridge before the device.
        let hal = unsafe { device.as_hal::<Vulkan>() }.ok_or("the device is not on Vulkan")?;
        let raw = hal.raw_device().clone();
        let instance = hal.shared_instance().raw_instance().clone();
        let family = hal.queue_family_index();
        let info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(family);
        // SAFETY: a live device and its own queue family.
        let pool = unsafe { raw.create_command_pool(&info, None) }
            .map_err(vk_err("vkCreateCommandPool"))?;
        let mut bridge = Self {
            memory_fd: khr::external_memory_fd::Device::new(&instance, &raw),
            semaphore_fd: khr::external_semaphore_fd::Device::new(&instance, &raw),
            physical: hal.raw_physical_device(),
            queue: hal.raw_queue(),
            device: raw,
            instance,
            family,
            pool,
            slots: Vec::new(),
        };
        let info = vk::CommandBufferAllocateInfo::default()
            .command_pool(pool)
            .command_buffer_count(slots as u32);
        // SAFETY: the pool was just made on this device.
        let buffers = unsafe { bridge.device.allocate_command_buffers(&info) }
            .map_err(vk_err("vkAllocateCommandBuffers"))?;
        for buffer in buffers {
            // SAFETY: a live device.
            let semaphore = unsafe {
                bridge
                    .device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }
            .map_err(vk_err("vkCreateSemaphore"))?;
            bridge.slots.push((buffer, semaphore));
        }
        Ok(bridge)
    }

    /// The DRM modifiers the driver takes for `format`: (modifier, planes, features).
    pub fn modifiers(&self, format: vk::Format) -> Vec<(u64, u32, vk::FormatFeatureFlags)> {
        let query = |list: &mut [vk::DrmFormatModifierPropertiesEXT]| {
            let mut out = vk::DrmFormatModifierPropertiesListEXT::default();
            if !list.is_empty() {
                out = out.drm_format_modifier_properties(list);
            }
            let mut props = vk::FormatProperties2::default().push_next(&mut out);
            // SAFETY: the structs are chained as the extension asks for.
            unsafe {
                self.instance.get_physical_device_format_properties2(
                    self.physical,
                    format,
                    &mut props,
                );
            }
            out.drm_format_modifier_count as usize
        };
        let count = query(&mut []);
        let mut list = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let count = query(&mut list);
        list.truncate(count);
        list.iter()
            .map(|p| {
                (
                    p.drm_format_modifier,
                    p.drm_format_modifier_plane_count,
                    p.drm_format_modifier_tiling_features,
                )
            })
            .collect()
    }

    /// Wraps a surface as wgpu textures. No pixel is copied. The surface must be free of layout expectations:
    /// wgpu takes the images for `VK_IMAGE_LAYOUT_UNDEFINED`.
    pub fn import(
        &self,
        device: &wgpu::Device,
        surface: &Surface,
        layout: Layout,
    ) -> Result<Imported, String> {
        use wgpu::TextureFormat as F;
        let fence_source = surface.objects[0]
            .fd
            .try_clone()
            .map_err(|e| format!("dup of a DMA-BUF: {e}"))?;
        let full = (surface.width, surface.height);
        let half = (surface.width.div_ceil(2), surface.height.div_ceil(2));
        let view = |texture: &wgpu::Texture, aspect, format| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                aspect,
                format: Some(format),
                ..Default::default()
            })
        };
        let planes = &surface.planes;
        let objects = &surface.objects;
        Ok(match layout {
            Layout::Nv12 => {
                let (texture, image) = self.wrap(device, objects, planes, F::NV12, full)?;
                Imported {
                    luma: view(&texture, wgpu::TextureAspect::Plane0, F::R8Unorm),
                    chroma: view(&texture, wgpu::TextureAspect::Plane1, F::Rg8Unorm),
                    textures: vec![texture],
                    images: vec![image],
                    fence_source,
                }
            }
            Layout::Planes => {
                let (luma, y) = self.wrap(device, objects, &planes[..1], F::R8Unorm, full)?;
                let (chroma, uv) = self.wrap(device, objects, &planes[1..], F::Rg8Unorm, half)?;
                Imported {
                    luma: view(&luma, wgpu::TextureAspect::All, F::R8Unorm),
                    chroma: view(&chroma, wgpu::TextureAspect::All, F::Rg8Unorm),
                    textures: vec![luma, chroma],
                    images: vec![y, uv],
                    fence_source,
                }
            }
        })
    }

    /// One image over `planes`, as a wgpu texture that owns the image and its memory.
    fn wrap(
        &self,
        device: &wgpu::Device,
        objects: &[Object],
        planes: &[Plane],
        format: wgpu::TextureFormat,
        (width, height): (u32, u32),
    ) -> Result<(wgpu::Texture, vk::Image), String> {
        let (image, memory) = self.make_image(objects, planes, format, width, height)?;
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let raw = self.device.clone();
        let release: wgpu::hal::DropCallback = Box::new(move || {
            // SAFETY: wgpu calls this once, after the last submission that used the texture, while its device
            // is still alive. Image and memory belong to the texture alone.
            unsafe {
                raw.destroy_image(image, None);
                for memory in memory {
                    raw.free_memory(memory, None);
                }
            }
        });
        let hal_desc = wgpu::hal::TextureDescriptor {
            label: Some("decoder surface"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        // SAFETY: the image was made on this device to match `hal_desc`, and lives until `release` runs.
        let texture = unsafe {
            let hal = device
                .as_hal::<Vulkan>()
                .ok_or("the device is not on Vulkan")?;
            hal.texture_from_raw(image, &hal_desc, Some(release))
        };
        let desc = wgpu::TextureDescriptor {
            label: Some("decoder surface"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        // SAFETY: as above; the memory behind the image is initialised as far as wgpu is concerned (the decoder
        // writes it before a shader reads it).
        let texture = unsafe { device.create_texture_from_hal::<Vulkan>(texture, &desc) };
        Ok((texture, image))
    }

    fn make_image(
        &self,
        objects: &[Object],
        planes: &[Plane],
        format: wgpu::TextureFormat,
        width: u32,
        height: u32,
    ) -> Result<(vk::Image, Vec<vk::DeviceMemory>), String> {
        let modifier = objects[planes[0].object].modifier;
        if planes
            .iter()
            .any(|p| objects[p.object].modifier != modifier)
        {
            return Err("the objects of a surface have different modifiers".into());
        }
        // Planes in different objects need a disjoint image, with memory bound per plane.
        let disjoint = planes.iter().any(|p| p.object != planes[0].object);
        let (raw_format, plane_formats): (_, &[vk::Format]) = match format {
            wgpu::TextureFormat::NV12 => (
                vk::Format::G8_B8R8_2PLANE_420_UNORM,
                &[
                    vk::Format::G8_B8R8_2PLANE_420_UNORM,
                    vk::Format::R8_UNORM,
                    vk::Format::R8G8_UNORM,
                ],
            ),
            wgpu::TextureFormat::R8Unorm => (vk::Format::R8_UNORM, &[]),
            _ => (vk::Format::R8G8_UNORM, &[]),
        };
        let Some((_, count, features)) = self
            .modifiers(raw_format)
            .into_iter()
            .find(|(m, ..)| *m == modifier)
        else {
            return Err(format!(
                "the driver takes no {raw_format:?} with modifier {modifier:#x}"
            ));
        };
        if count as usize != planes.len() {
            return Err(format!(
                "modifier {modifier:#x} has {count} memory planes for {raw_format:?}, the surface {}",
                planes.len()
            ));
        }
        let mut wanted = vk::FormatFeatureFlags::SAMPLED_IMAGE;
        if disjoint {
            wanted |= vk::FormatFeatureFlags::DISJOINT;
        }
        if !features.contains(wanted) {
            return Err(format!(
                "{raw_format:?} with modifier {modifier:#x} lacks {:?}",
                wanted & !features
            ));
        }
        let mut flags = vk::ImageCreateFlags::empty();
        if !plane_formats.is_empty() {
            flags |= vk::ImageCreateFlags::MUTABLE_FORMAT; // for the views of the planes
        }
        if disjoint {
            flags |= vk::ImageCreateFlags::DISJOINT;
        }

        let layouts = planes
            .iter()
            .map(|p| vk::SubresourceLayout {
                // A disjoint plane starts at the offset in its own memory; vkBindImageMemory gets 0 either way.
                offset: p.offset,
                row_pitch: p.pitch,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let mut tiling = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&layouts);
        let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(DMA_BUF);
        let mut views = vk::ImageFormatListCreateInfo::default().view_formats(plane_formats);
        let mut info = vk::ImageCreateInfo::default()
            .flags(flags)
            .image_type(vk::ImageType::TYPE_2D)
            .format(raw_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .push_next(&mut tiling)
            .push_next(&mut external);
        if !plane_formats.is_empty() {
            info = info.push_next(&mut views);
        }
        // SAFETY: modifier, plane count and features were checked against the driver; the layouts are those of the
        // memory.
        let image = unsafe { self.device.create_image(&info, None) }
            .map_err(vk_err("vkCreateImage(DRM modifier)"))?;
        let mut memory = Vec::new();
        match self.bind_memory(image, objects, planes, disjoint, &mut memory) {
            Ok(()) => Ok((image, memory)),
            Err(e) => {
                // SAFETY: nothing uses the image yet.
                unsafe {
                    self.device.destroy_image(image, None);
                    for m in memory {
                        self.device.free_memory(m, None);
                    }
                }
                Err(e)
            }
        }
    }

    fn bind_memory(
        &self,
        image: vk::Image,
        objects: &[Object],
        planes: &[Plane],
        disjoint: bool,
        memory: &mut Vec<vk::DeviceMemory>,
    ) -> Result<(), String> {
        if !disjoint {
            let info = vk::ImageMemoryRequirementsInfo2::default().image(image);
            let m = self.import_memory(&objects[planes[0].object], &info, Some(image))?;
            memory.push(m);
            // SAFETY: fresh image and memory of the same device; the size was checked on import.
            return unsafe { self.device.bind_image_memory(image, m, 0) }
                .map_err(vk_err("vkBindImageMemory"));
        }
        let aspects = [
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
            vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
        ];
        for (plane, aspect) in planes.iter().zip(aspects) {
            let mut which = vk::ImagePlaneMemoryRequirementsInfo::default().plane_aspect(aspect);
            let info = vk::ImageMemoryRequirementsInfo2::default()
                .image(image)
                .push_next(&mut which);
            memory.push(self.import_memory(&objects[plane.object], &info, None)?);
        }
        let mut which = aspects.map(|a| vk::BindImagePlaneMemoryInfo::default().plane_aspect(a));
        let binds = memory
            .iter()
            .zip(&mut which)
            .map(|(m, w)| {
                vk::BindImageMemoryInfo::default()
                    .image(image)
                    .memory(*m)
                    .push_next(w)
            })
            .collect::<Vec<_>>();
        // SAFETY: both planes are bound in one call, each to memory that fits its requirements.
        unsafe { self.device.bind_image_memory2(&binds) }.map_err(vk_err("vkBindImageMemory2"))
    }

    /// Imports one DMA-BUF. Vulkan takes the descriptor over on success, so it gets a duplicate. `image` is
    /// `None` for the planes of a disjoint image, which cannot have a dedicated allocation.
    fn import_memory(
        &self,
        object: &Object,
        requirements: &vk::ImageMemoryRequirementsInfo2<'_>,
        image: Option<vk::Image>,
    ) -> Result<vk::DeviceMemory, String> {
        let mut dedicated = vk::MemoryDedicatedRequirements::default();
        let mut need = vk::MemoryRequirements2::default().push_next(&mut dedicated);
        // SAFETY: the image of `requirements` is live.
        unsafe {
            self.device
                .get_image_memory_requirements2(requirements, &mut need);
        }
        let need = need.memory_requirements;
        if need.size > object.size {
            return Err(format!(
                "the image needs {} bytes, the DMA-BUF has {}",
                need.size, object.size
            ));
        }
        let mut props = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: an open DMA-BUF.
        unsafe {
            self.memory_fd
                .get_memory_fd_properties(DMA_BUF, object.fd.as_raw_fd(), &mut props)
        }
        .map_err(vk_err("vkGetMemoryFdPropertiesKHR"))?;
        let types = props.memory_type_bits & need.memory_type_bits;
        if types == 0 {
            return Err("no memory type takes this DMA-BUF for this image".into());
        }
        let fd = object
            .fd
            .try_clone()
            .map_err(|e| format!("dup of a DMA-BUF: {e}"))?;
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(DMA_BUF)
            .fd(fd.as_raw_fd());
        let mut whole = vk::MemoryDedicatedAllocateInfo::default();
        let mut info = vk::MemoryAllocateInfo::default()
            .allocation_size(object.size)
            .memory_type_index(types.trailing_zeros())
            .push_next(&mut import);
        if let Some(image) = image.filter(|_| dedicated.requires_dedicated_allocation == vk::TRUE) {
            whole = whole.image(image);
            // The size of a dedicated allocation is that of its image, not of the DMA-BUF.
            info = info.allocation_size(need.size).push_next(&mut whole);
        }
        // SAFETY: type and size fit the DMA-BUF.
        let memory = unsafe { self.device.allocate_memory(&info, None) }
            .map_err(vk_err("vkAllocateMemory(DMA-BUF)"))?;
        // The import succeeded: the descriptor belongs to Vulkan now.
        let _ = fd.into_raw_fd();
        Ok(memory)
    }

    /// The transfer of `imported` from the decoder (`acquire`) or back to it.
    fn ownership_barrier(&self, buffer: vk::CommandBuffer, imported: &Imported, acquire: bool) {
        let foreign = (vk::QUEUE_FAMILY_FOREIGN_EXT, vk::ImageLayout::GENERAL);
        let own = (self.family, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let (from, to) = if acquire {
            (foreign, own)
        } else {
            (own, foreign)
        };
        // The access of the foreign side is not ours to name; ALL_COMMANDS chains to the wait of `acquire`.
        let shader = (
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::SHADER_READ,
        );
        let outside = (
            vk::PipelineStageFlags::ALL_COMMANDS,
            vk::AccessFlags::empty(),
        );
        let (src, dst) = if acquire {
            (outside, shader)
        } else {
            (shader, outside)
        };
        let barriers = imported
            .images
            .iter()
            .map(|image| {
                vk::ImageMemoryBarrier::default()
                    .image(*image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_queue_family_index(from.0)
                    .old_layout(from.1)
                    .src_access_mask(src.1)
                    .dst_queue_family_index(to.0)
                    .new_layout(to.1)
                    .dst_access_mask(dst.1)
            })
            .collect::<Vec<_>>();
        // SAFETY: the buffer is recording, the images are live.
        unsafe {
            self.device.cmd_pipeline_barrier(
                buffer,
                src.0,
                dst.0,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers,
            );
        }
    }

    /// The acquire or release as a command buffer of its own, to be submitted next to those that use the images.
    /// Not recorded into the encoder that draws: wgpu-core 27 keeps the commands of an encoder in a list and
    /// encodes them in `finish`, while what goes through `as_hal_mut` is encoded at once, so it would run before
    /// everything else in that encoder, wherever the call stands.
    pub fn ownership(
        &self,
        device: &wgpu::Device,
        imported: &Imported,
        acquire: bool,
    ) -> Result<wgpu::CommandBuffer, String> {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        // SAFETY: the buffer is only added to. Before an acquire and after a release wgpu has the images in
        // SHADER_READ_ONLY_OPTIMAL in its books, and that is what they are whenever its own commands run.
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|hal| {
                let hal = hal.ok_or("the encoder is not on Vulkan")?;
                self.ownership_barrier(hal.raw_handle(), imported, acquire);
                Ok::<_, String>(())
            })
        }?;
        Ok(encoder.finish())
    }

    /// Submits the acquire by itself, with a wait on the GPU for `fence` (a sync file). wgpu has no way to
    /// attach a wait semaphore to its own submission; the barrier carries the dependency over to it.
    /// The slot must not be in use on the GPU.
    pub fn submit_acquire(
        &self,
        slot: usize,
        imported: &Imported,
        fence: OwnedFd,
    ) -> Result<(), String> {
        let (buffer, semaphore) = self.slots[slot];
        let import = vk::ImportSemaphoreFdInfoKHR::default()
            .semaphore(semaphore)
            .flags(vk::SemaphoreImportFlags::TEMPORARY)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
            .fd(fence.as_raw_fd());
        // SAFETY: the semaphore is idle (the slot is); on success Vulkan owns the descriptor.
        unsafe { self.semaphore_fd.import_semaphore_fd(&import) }
            .map_err(vk_err("vkImportSemaphoreFdKHR"))?;
        let _ = fence.into_raw_fd();
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        let (semaphores, buffers) = ([semaphore], [buffer]);
        let stages = [vk::PipelineStageFlags::ALL_COMMANDS];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&semaphores)
            .wait_dst_stage_mask(&stages)
            .command_buffers(&buffers);
        // SAFETY: the buffer is not pending (the slot is idle); the queue is that of wgpu, which this
        // single-threaded program does not use at the same time.
        unsafe {
            self.device
                .begin_command_buffer(buffer, &begin)
                .map_err(vk_err("vkBeginCommandBuffer"))?;
            self.ownership_barrier(buffer, imported, true);
            self.device
                .end_command_buffer(buffer)
                .map_err(vk_err("vkEndCommandBuffer"))?;
            self.device
                .queue_submit(self.queue, &[submit], vk::Fence::null())
                .map_err(vk_err("vkQueueSubmit(acquire)"))
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // SAFETY: the caller has waited for the GPU and still holds the device.
        unsafe {
            let _ = self.device.device_wait_idle();
            for (_, semaphore) in &self.slots {
                self.device.destroy_semaphore(*semaphore, None);
            }
            self.device.destroy_command_pool(self.pool, None);
        }
    }
}
