// SPDX-License-Identifier: GPL-3.0-or-later
//! Spike `takt/spike-zero-copy-linux-vulkan-import`: FFmpeg decodes with VA-API, and the picture reaches a wgpu
//! shader on Vulkan either without touching system memory (the DMA-BUFs of the decoder surface imported as an
//! image on the device of wgpu) or over system memory (hwdownload plus upload). Headless: it renders into an
//! offscreen target and prints one line of numbers. The options are explained in README.md and in `USAGE`.
#![deny(unsafe_code)]

mod ffi;
mod interop;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const USAGE: &str =
    "usage: zero-copy-spike-linux <file> [--mode zero-copy|cpu|decode] [--layout nv12|planes]
    [--acquire foreign|wgpu] [--wait sync-file|va|none] [--in-flight N] [--frames N] [--fps F]
    [--verify FILE] [--validate] [--split-objects] [--device /dev/dri/renderD128] [--adapter NAME]
  | --probe";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    ZeroCopy,
    Cpu,
    /// Decode and wait for it, without wgpu work: the floor under the other two.
    Decode,
}

/// Who moves an imported surface out of `VK_IMAGE_LAYOUT_UNDEFINED`, and when.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Acquire {
    /// wgpu gets its transition out of UNDEFINED before the decoder has written anything; from then on barriers
    /// of our own take the surface from the decoder and give it back (VK_QUEUE_FAMILY_FOREIGN_EXT).
    Foreign,
    /// Nothing but what wgpu does by itself: UNDEFINED to SHADER_READ_ONLY_OPTIMAL on the first use, with a
    /// picture already in the surface, and no barrier after that.
    Wgpu,
}

/// How the renderer waits for the decoder.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wait {
    /// On the GPU, for the fence the kernel keeps with the DMA-BUF.
    SyncFile,
    /// On the CPU, with vaSyncSurface.
    Va,
    /// Not at all: shows whether anything waits implicitly.
    None,
}

struct Args {
    file: String,
    mode: Mode,
    layout: interop::Layout,
    acquire: Acquire,
    wait: Wait,
    in_flight: usize,
    frames: u64,
    fps: Option<f64>,
    verify: Option<String>,
    validate: bool,
    split_objects: bool,
    device: String,
    adapter: Option<String>,
    probe: bool,
}

fn choose<T: Copy>(name: &str, value: &str, options: &[(&str, T)]) -> Result<T, String> {
    options
        .iter()
        .find(|(n, _)| *n == value)
        .map(|(_, v)| *v)
        .ok_or_else(|| format!("{name}: unknown value {value}"))
}

fn number<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, String> {
    value
        .parse()
        .map_err(|_| format!("{name}: {value} is not a number that fits"))
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        file: String::new(),
        mode: Mode::ZeroCopy,
        layout: interop::Layout::Planes,
        acquire: Acquire::Foreign,
        wait: Wait::SyncFile,
        in_flight: 1,
        frames: u64::MAX,
        fps: None,
        verify: None,
        validate: false,
        split_objects: false,
        device: "/dev/dri/renderD128".into(),
        adapter: None,
        probe: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let name = arg.as_str();
        let mut value = || it.next().ok_or(format!("{name} needs a value"));
        match name {
            "--probe" => args.probe = true,
            "--mode" => {
                let options = [
                    ("zero-copy", Mode::ZeroCopy),
                    ("cpu", Mode::Cpu),
                    ("decode", Mode::Decode),
                ];
                args.mode = choose(name, &value()?, &options)?;
            }
            "--layout" => {
                let options = [
                    ("nv12", interop::Layout::Nv12),
                    ("planes", interop::Layout::Planes),
                ];
                args.layout = choose(name, &value()?, &options)?;
            }
            "--acquire" => {
                let options = [("foreign", Acquire::Foreign), ("wgpu", Acquire::Wgpu)];
                args.acquire = choose(name, &value()?, &options)?;
            }
            "--wait" => {
                let options = [
                    ("sync-file", Wait::SyncFile),
                    ("va", Wait::Va),
                    ("none", Wait::None),
                ];
                args.wait = choose(name, &value()?, &options)?;
            }
            "--in-flight" => args.in_flight = number::<usize>(name, &value()?)?.clamp(1, 8),
            "--frames" => args.frames = number(name, &value()?)?,
            "--fps" => args.fps = Some(number(name, &value()?)?),
            "--verify" => args.verify = Some(value()?),
            "--validate" => args.validate = true,
            "--split-objects" => args.split_objects = true,
            "--device" => args.device = value()?,
            "--adapter" => args.adapter = Some(value()?),
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other}\n{USAGE}"));
            }
            other => args.file = other.to_string(),
        }
    }
    if args.file.is_empty() && !args.probe {
        return Err(USAGE.into());
    }
    if args.acquire == Acquire::Wgpu && args.wait == Wait::SyncFile {
        return Err(
            "--acquire wgpu has no barrier a semaphore could chain to: --wait va or none".into(),
        );
    }
    Ok(args)
}

struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_name: String,
}

impl Gpu {
    fn wait_for(&self, submission: Option<wgpu::SubmissionIndex>) -> Result<(), String> {
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: submission,
                timeout: Some(Duration::from_secs(5)), // a hung GPU ends the run
            })
            .map(|_| ())
            .map_err(|e| format!("poll: {e}"))
    }
}

/// The Vulkan adapter to use: by name, or the first that is a GPU (llvmpipe is a Vulkan adapter too).
fn pick_adapter(validate: bool, name: Option<&str>) -> Result<wgpu::Adapter, String> {
    let flags = if validate {
        wgpu::InstanceFlags::VALIDATION | wgpu::InstanceFlags::DEBUG
    } else {
        wgpu::InstanceFlags::empty()
    };
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        flags,
        ..Default::default()
    });
    instance
        .enumerate_adapters(wgpu::Backends::VULKAN)
        .into_iter()
        .find(|adapter| {
            let info = adapter.get_info();
            match name {
                Some(name) => info.name.contains(name),
                None => matches!(
                    info.device_type,
                    wgpu::DeviceType::IntegratedGpu | wgpu::DeviceType::DiscreteGpu
                ),
            }
        })
        .ok_or_else(|| "no such Vulkan adapter".to_string())
}

fn open_gpu(args: &Args) -> Result<Gpu, String> {
    let adapter = pick_adapter(args.validate, args.adapter.as_deref())?;
    let info = adapter.get_info();
    eprintln!(
        "adapter {} | {:?} | {} {}",
        info.name, info.device_type, info.driver, info.driver_info
    );
    let missing = interop::missing_extensions(&adapter);
    if !missing.is_empty() {
        return Err(format!("the adapter lacks {}", missing.join(", ")));
    }
    let required_features = match args.layout {
        interop::Layout::Nv12 => wgpu::Features::TEXTURE_FORMAT_NV12,
        interop::Layout::Planes => wgpu::Features::empty(),
    };
    if !adapter.features().contains(required_features) {
        return Err(format!("the adapter lacks {required_features:?}"));
    }
    let desc = wgpu::DeviceDescriptor {
        label: Some("zero-copy-spike-linux"),
        required_features,
        ..Default::default()
    };
    let (device, queue) = interop::open_device(&adapter, &desc)?;
    Ok(Gpu {
        device,
        queue,
        adapter_name: info.name,
    })
}

/// What the machine offers for the import, without decoding anything.
fn probe(args: &Args) -> Result<(), String> {
    let adapter = pick_adapter(false, args.adapter.as_deref())?;
    let info = adapter.get_info();
    let missing = interop::missing_extensions(&adapter);
    println!(
        "{} | {:?} | {} {} | TEXTURE_FORMAT_NV12 {} | missing extensions: {}",
        info.name,
        info.device_type,
        info.driver,
        info.driver_info,
        adapter
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_NV12),
        if missing.is_empty() {
            "none".into()
        } else {
            missing.join(", ")
        },
    );
    let gpu = open_gpu(args)?;
    let bridge = interop::Bridge::new(&gpu.device, 1)?;
    for format in [
        ash::vk::Format::G8_B8R8_2PLANE_420_UNORM,
        ash::vk::Format::R8_UNORM,
        ash::vk::Format::R8G8_UNORM,
    ] {
        for (modifier, planes, features) in bridge.modifiers(format) {
            println!(
                "{format:?} modifier {modifier:#018x} planes {planes} sampled {} disjoint {}",
                features.contains(ash::vk::FormatFeatureFlags::SAMPLED_IMAGE),
                features.contains(ash::vk::FormatFeatureFlags::DISJOINT),
            );
        }
    }
    Ok(())
}

struct Renderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
}

impl Renderer {
    fn new(device: &wgpu::Device, width: u32, height: u32) -> Self {
        // The shader of the Windows spike, not a copy of it.
        let shader =
            device.create_shader_module(wgpu::include_wgsl!("../../zero-copy-spike/src/nv12.wgsl"));
        let plane = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("planes"),
            entries: &[plane(0), plane(1)],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12 to rgb"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(format.into())],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("target"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            pipeline,
            layout,
            target,
            target_view,
        }
    }

    fn bind(
        &self,
        device: &wgpu::Device,
        luma: &wgpu::TextureView,
        chroma: &wgpu::TextureView,
    ) -> wgpu::BindGroup {
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(luma),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(chroma),
                },
            ],
        })
    }

    fn draw(&self, encoder: &mut wgpu::CommandEncoder, planes: &wgpu::BindGroup) {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: None,
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &self.target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, planes, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Reads the target back and folds it into one number (FNV-1a over 64 bit words), so two paths can be
    /// compared.
    fn checksum(&self, gpu: &Gpu) -> Result<u64, String> {
        let size = self.target.size();
        let row = size.width * 4;
        let padded = row.div_ceil(256) * 256;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: u64::from(padded) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.copy_texture_to_buffer(
            self.target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: None,
                },
            },
            size,
        );
        gpu.queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        gpu.wait_for(None)?;
        let data = buffer.slice(..).get_mapped_range();
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        for line in data.chunks(padded as usize) {
            for word in line[..row as usize].chunks(8) {
                let mut bytes = [0; 8];
                bytes[..word.len()].copy_from_slice(word);
                hash = (hash ^ u64::from_le_bytes(bytes)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        Ok(hash)
    }
}

/// The decoder surfaces already wrapped, by VASurfaceID. The pool of the decoder is fixed and lives as long as
/// the decoder, so every import happens once and an id never means another surface.
struct Imports<'a> {
    gpu: &'a Gpu,
    bridge: &'a interop::Bridge,
    layout: interop::Layout,
    split_objects: bool,
    surfaces: HashMap<u32, (interop::Imported, Option<wgpu::BindGroup>)>,
}

impl Imports<'_> {
    fn add(&mut self, mut surface: ffi::Surface) -> Result<(), String> {
        if self.surfaces.is_empty() {
            eprintln!(
                "surface {}x{} | {} layer(s), {} object(s) of {} bytes, modifier {:#018x} | planes {:?}",
                surface.width,
                surface.height,
                surface.layers,
                surface.objects.len(),
                surface.objects[0].size,
                surface.objects[0].modifier,
                surface.planes,
            );
        }
        if self.split_objects && surface.objects.len() == 1 {
            // The same memory under two descriptors: what a driver with one object per plane would hand out.
            let first = &surface.objects[0];
            let second = ffi::Object {
                fd: first.fd.try_clone().map_err(|e| format!("dup: {e}"))?,
                size: first.size,
                modifier: first.modifier,
            };
            surface.objects.push(second);
            surface.planes[1].object = 1;
        }
        let imported = self
            .bridge
            .import(&self.gpu.device, &surface, self.layout)?;
        self.surfaces.insert(surface.id, (imported, None));
        Ok(())
    }

    /// Imports a surface that has no picture yet and leaves it with the decoder: wgpu makes its transition
    /// out of UNDEFINED now, when there is nothing to lose, and never again.
    fn add_empty(&mut self, surface: ffi::Surface) -> Result<(), String> {
        let id = surface.id;
        self.add(surface)?;
        let (imported, _) = &self.surfaces[&id];
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        encoder.transition_resources(
            std::iter::empty(),
            imported
                .textures
                .iter()
                .map(|texture| wgpu::TextureTransition {
                    texture,
                    selector: None,
                    state: wgpu::TextureUses::RESOURCE,
                }),
        );
        let release = self.bridge.ownership(&self.gpu.device, imported, false)?;
        self.gpu.queue.submit([encoder.finish(), release]);
        self.gpu.wait_for(None)
    }

    fn get(
        &mut self,
        renderer: &Renderer,
        frame: &ffi::Frame,
    ) -> Result<(&interop::Imported, &wgpu::BindGroup), String> {
        if !self.surfaces.contains_key(&frame.surface) {
            self.add(frame.describe()?)?;
        }
        let device = &self.gpu.device;
        let (imported, bind) = self
            .surfaces
            .get_mut(&frame.surface)
            .ok_or("no such surface")?;
        let bind =
            bind.get_or_insert_with(|| renderer.bind(device, &imported.luma, &imported.chroma));
        Ok((imported, bind))
    }
}

/// The textures of the CPU path: two ordinary wgpu textures the downloaded planes are written into.
struct Uploaded {
    luma: wgpu::Texture,
    chroma: wgpu::Texture,
    bind: wgpu::BindGroup,
}

impl Uploaded {
    fn new(gpu: &Gpu, renderer: &Renderer, frame: &ffi::Frame) -> Self {
        let make = |format, width, height| {
            gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("uploaded plane"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let luma = make(wgpu::TextureFormat::R8Unorm, frame.width, frame.height);
        let chroma = make(
            wgpu::TextureFormat::Rg8Unorm,
            frame.width.div_ceil(2),
            frame.height.div_ceil(2),
        );
        let bind = renderer.bind(
            &gpu.device,
            &luma.create_view(&wgpu::TextureViewDescriptor::default()),
            &chroma.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        Self { luma, chroma, bind }
    }

    fn write(&self, queue: &wgpu::Queue, planes: &ffi::Planes<'_>) {
        for (texture, data, stride) in [
            (&self.luma, planes.luma, planes.luma_stride),
            (&self.chroma, planes.chroma, planes.chroma_stride),
        ] {
            queue.write_texture(
                texture.as_image_copy(),
                data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
                texture.size(),
            );
        }
    }
}

#[derive(Default)]
struct Phases {
    decode: Duration,
    transfer: Duration,
    submit: Duration,
    wait: Duration,
}

/// The nanoseconds this process has kept the render and the video engine busy, from the DRM file descriptors
/// (`drm-engine-*` in fdinfo; i915 and amdgpu have them).
fn engine_ns() -> (u64, u64) {
    let (mut render, mut video) = (0, 0);
    let mut clients = HashSet::new();
    let Ok(dir) = std::fs::read_dir("/proc/self/fdinfo") else {
        return (0, 0);
    };
    for entry in dir.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let field = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
                .map(str::trim)
        };
        let Some(client) = field("drm-client-id") else {
            continue;
        };
        if !clients.insert(client.to_string()) {
            continue;
        }
        let ns = |name| -> u64 {
            field(name)
                .and_then(|v| v.split(' ').next()?.parse().ok())
                .unwrap_or(0)
        };
        render += ns("drm-engine-render");
        video += ns("drm-engine-video");
    }
    (render, video)
}

/// The value `share` of the way through the sorted list, in milliseconds.
fn percentile(sorted: &[Duration], share: f64) -> f64 {
    let at = (sorted.len() as f64 * share) as usize;
    sorted
        .get(at.min(sorted.len().saturating_sub(1)))
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// A picture the GPU may still be reading. Dropping it gives the surface back to the decoder.
struct Pending {
    submission: wgpu::SubmissionIndex,
    slot: usize,
    frame: ffi::Frame,
}

fn run(args: &Args) -> Result<(), String> {
    let gpu = open_gpu(args)?;
    let bridge = interop::Bridge::new(&gpu.device, args.in_flight)?;
    let imports = RefCell::new(Imports {
        gpu: &gpu,
        bridge: &bridge,
        layout: args.layout,
        split_objects: args.split_objects,
        surfaces: HashMap::new(),
    });
    let own_barriers = args.mode == Mode::ZeroCopy && args.acquire == Acquire::Foreign;
    let hook: Option<ffi::OnPool<'_>> = if own_barriers {
        Some(Box::new(|surface| imports.borrow_mut().add_empty(surface)))
    } else {
        None
    };
    let mut decoder = ffi::Decoder::open(&args.file, &args.device, args.in_flight as u32, hook)?;

    let mut renderer: Option<Renderer> = None;
    let mut uploaded: Option<Uploaded> = None;
    let mut in_flight: VecDeque<Pending> = VecDeque::new();
    let mut free_slots: Vec<usize> = (0..args.in_flight).collect();
    let mut phases = Phases::default();
    let mut times: Vec<Duration> = Vec::new();
    let mut checksums: Vec<u64> = Vec::new();
    let (mut frames, mut late, mut fences_pending) = (0_u64, 0_u64, 0_u64);

    // The first picture brings the start-up cost of the decoder with it (surfaces, imports): it is decoded
    // before the clock starts, and rendered and counted like any other.
    let mut next = decoder.next_frame()?;
    if let Some(frame) = &next {
        eprintln!(
            "decoder {} | {}x{} | pool of {} surfaces",
            decoder.name(),
            frame.width,
            frame.height,
            decoder.pool_size(),
        );
        if args.mode != Mode::Decode {
            let r = renderer.insert(Renderer::new(&gpu.device, frame.width, frame.height));
            if args.mode == Mode::Cpu {
                uploaded = Some(Uploaded::new(&gpu, r, frame));
            }
        }
    }
    let engines_start = engine_ns();
    let cpu_start = ffi::process_cpu_seconds();
    let start = Instant::now();
    while frames < args.frames {
        let begin = Instant::now();
        let frame = match next.take() {
            Some(frame) => frame,
            None => match decoder.next_frame()? {
                Some(frame) => frame,
                None => break,
            },
        };
        phases.decode += begin.elapsed();

        if let Some(renderer) = &renderer {
            let slot = free_slots
                .pop()
                .ok_or("no free slot, although one was waited for")?;
            let mut encoder = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            let (mut acquire, mut release) = (None, None);
            let t = Instant::now();
            if let Some(textures) = &uploaded {
                textures.write(&gpu.queue, &decoder.download(&frame)?);
                renderer.draw(&mut encoder, &textures.bind);
            } else {
                let mut imports = imports.borrow_mut();
                let (imported, bind) = imports.get(renderer, &frame)?;
                match args.wait {
                    Wait::SyncFile => {
                        let (fence, pending) = ffi::export_sync_file(&imported.fence_source)?;
                        fences_pending += u64::from(pending);
                        bridge.submit_acquire(slot, imported, fence)?;
                    }
                    Wait::Va => decoder.wait_decoded(&frame)?,
                    Wait::None => {}
                }
                if own_barriers && args.wait != Wait::SyncFile {
                    acquire = Some(bridge.ownership(&gpu.device, imported, true)?);
                }
                renderer.draw(&mut encoder, bind);
                if own_barriers {
                    release = Some(bridge.ownership(&gpu.device, imported, false)?);
                }
            }
            phases.transfer += t.elapsed();

            let t = Instant::now();
            let submission = gpu
                .queue
                .submit(acquire.into_iter().chain([encoder.finish()]).chain(release));
            phases.submit += t.elapsed();

            let t = Instant::now();
            in_flight.push_back(Pending {
                submission,
                slot,
                frame,
            });
            while in_flight.len() >= args.in_flight {
                let Some(done) = in_flight.pop_front() else {
                    break;
                };
                gpu.wait_for(Some(done.submission))?;
                free_slots.push(done.slot);
                drop(done.frame); // only now may the decoder write to the surface again
            }
            phases.wait += t.elapsed();
        } else {
            let t = Instant::now();
            decoder.wait_decoded(&frame)?;
            phases.wait += t.elapsed();
        }

        times.push(begin.elapsed());
        if let (Some(_), Some(renderer)) = (&args.verify, &renderer) {
            checksums.push(renderer.checksum(&gpu)?);
        }
        frames += 1;
        if let Some(fps) = args.fps {
            let due = start + Duration::from_secs_f64(frames as f64 / fps);
            let left = due.saturating_duration_since(Instant::now());
            late += u64::from(left.is_zero());
            std::thread::sleep(left);
        }
    }
    if let Some(last) = in_flight.back() {
        gpu.wait_for(Some(last.submission.clone()))?;
    }
    let wall = start.elapsed().as_secs_f64();
    let cpu = ffi::process_cpu_seconds() - cpu_start;
    let engines = engine_ns();
    in_flight.clear();

    // The imports go before the decoder (its surfaces) and the bridge (its device).
    imports.borrow_mut().surfaces.clear();
    gpu.wait_for(None)?;

    times.sort_unstable();
    let count = frames.max(1) as f64;
    let per_frame = |d: Duration| d.as_secs_f64() * 1e3 / count;
    let how = match args.mode {
        Mode::ZeroCopy => format!(
            "zero-copy layout={:?} acquire={:?} wait={:?} fences_pending={fences_pending}",
            args.layout, args.acquire, args.wait
        ),
        Mode::Cpu => "cpu".into(),
        Mode::Decode => "decode".into(),
    };
    println!(
        "mode={how} in_flight={} adapter=\"{}\" frames={frames} wall_s={wall:.2} fps={:.1} cpu_s={cpu:.2} \
         cpu_pct_of_one_core={:.1} frame_ms: p50={:.2} p99={:.2} max={:.2} late={late} \
         gpu_ms_per_frame: render={:.2} video={:.2} \
         ms_per_frame: decode={:.3} transfer={:.3} submit={:.3} wait={:.3}",
        args.in_flight,
        gpu.adapter_name,
        frames as f64 / wall,
        cpu / wall * 100.0,
        percentile(&times, 0.5),
        percentile(&times, 0.99),
        percentile(&times, 1.0),
        (engines.0 - engines_start.0) as f64 / 1e6 / count,
        (engines.1 - engines_start.1) as f64 / 1e6 / count,
        per_frame(phases.decode),
        per_frame(phases.transfer),
        per_frame(phases.submit),
        per_frame(phases.wait),
    );
    if let Some(path) = &args.verify {
        let list: String = checksums.iter().map(|c| format!("{c:016x}\n")).collect();
        std::fs::write(path, list).map_err(|e| format!("{path}: {e}"))?;
    }
    Ok(())
}

/// Warnings and errors of wgpu, and with `--validate` those of the validation layer, to stderr. Counted, so that
/// a run with a complaint does not end as a success.
struct StderrLog;

static COMPLAINTS: AtomicU64 = AtomicU64::new(0);

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            // wgpu-hal 27 looks for a device extension among those of the instance and warns on every start.
            let harmless = "Unable to find extension: VK_EXT_physical_device_drm";
            if record.args().to_string() == harmless {
                return;
            }
            COMPLAINTS.fetch_add(1, Ordering::Relaxed);
            eprintln!("[{}] {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

fn main() -> std::process::ExitCode {
    if log::set_logger(&StderrLog).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    let result = parse_args().and_then(|args| {
        if args.probe {
            return probe(&args);
        }
        run(&args)?;
        // After `run`, so that what the layer says while everything is destroyed counts as well.
        let complaints = COMPLAINTS.load(Ordering::Relaxed);
        if args.validate {
            println!("validation_messages={complaints}");
            if complaints > 0 {
                return Err(format!("{complaints} message(s) with --validate"));
            }
        }
        Ok(())
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("zero-copy-spike-linux: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
