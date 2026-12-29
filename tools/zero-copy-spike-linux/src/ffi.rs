// SPDX-License-Identifier: GPL-3.0-or-later
//! The FFI to the C shim (`shim.c`): demux and VA-API decode through FFmpeg, surfaces as DMA-BUFs.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

const MAX_PLANES: usize = 4;

#[repr(C)]
struct RawObject {
    fd: c_int,
    size: u64,
    modifier: u64,
}

#[repr(C)]
struct RawPlane {
    object: c_int,
    offset: u64,
    pitch: u64,
}

#[repr(C)]
struct RawSurface {
    id: c_uint,
    width: c_int,
    height: c_int,
    nb_layers: c_int,
    nb_objects: c_int,
    nb_planes: c_int,
    objects: [RawObject; MAX_PLANES],
    planes: [RawPlane; MAX_PLANES],
}

#[repr(C)]
struct RawFrame {
    frame: *mut c_void,
    surface: c_uint,
    width: c_int,
    height: c_int,
}

#[repr(C)]
struct RawPlanes {
    data: [*const u8; 2],
    linesize: [c_int; 2],
}

type OnSurface = unsafe extern "C" fn(ctx: *mut c_void, surface: *const RawSurface) -> c_int;

unsafe extern "C" {
    fn spike_open(
        path: *const c_char,
        render_node: *const c_char,
        extra_frames: c_int,
        on_surface: Option<OnSurface>,
        on_surface_ctx: *mut c_void,
        err: *mut c_char,
        errlen: c_int,
    ) -> *mut c_void;
    fn spike_decoder_name(s: *const c_void) -> *const c_char;
    fn spike_pool_size(s: *const c_void) -> c_int;
    fn spike_next(s: *mut c_void, out: *mut RawFrame) -> c_int;
    fn spike_describe(frame: *const c_void, on_surface: OnSurface, ctx: *mut c_void) -> c_int;
    fn spike_sync(s: *const c_void, surface: c_uint) -> c_int;
    fn spike_download(s: *mut c_void, frame: *const c_void, out: *mut RawPlanes) -> c_int;
    fn spike_frame_free(frame: *mut c_void);
    fn spike_close(s: *mut c_void);
    fn spike_export_sync_file(dma_buf: c_int, pending: *mut c_int) -> c_int;
}

/// One DMA-BUF of a surface, with a descriptor of our own.
pub struct Object {
    pub fd: OwnedFd,
    pub size: u64,
    pub modifier: u64,
}

/// Where a plane lies in the objects of its surface.
#[derive(Clone, Copy, Debug)]
pub struct Plane {
    pub object: usize,
    pub offset: u64,
    pub pitch: u64,
}

/// A surface of the decoder as DMA-BUFs.
pub struct Surface {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub layers: u32,
    pub objects: Vec<Object>,
    pub planes: Vec<Plane>,
}

/// Copies the description; the descriptors are duplicated, FFmpeg closes its own.
fn surface_from_raw(raw: &RawSurface) -> Result<Surface, String> {
    let count = |n: c_int| usize::try_from(n).unwrap_or(0).min(MAX_PLANES);
    let objects = raw.objects[..count(raw.nb_objects)]
        .iter()
        .map(|o| {
            // SAFETY: the descriptor is open for as long as the callback runs.
            let fd = unsafe { BorrowedFd::borrow_raw(o.fd) }
                .try_clone_to_owned()
                .map_err(|e| format!("dup of a DMA-BUF: {e}"))?;
            Ok(Object {
                fd,
                size: o.size,
                modifier: o.modifier,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let planes = raw.planes[..count(raw.nb_planes)]
        .iter()
        .map(|p| Plane {
            object: p.object as usize,
            offset: p.offset,
            pitch: p.pitch,
        })
        .collect::<Vec<_>>();
    if planes.len() != 2 || planes.iter().any(|p| p.object >= objects.len()) {
        return Err(format!(
            "a surface with {} planes in {} objects is not NV12",
            planes.len(),
            objects.len()
        ));
    }
    Ok(Surface {
        id: raw.id,
        width: raw.width as u32,
        height: raw.height as u32,
        layers: raw.nb_layers as u32,
        objects,
        planes,
    })
}

/// Collects the surfaces the shim describes.
unsafe extern "C" fn collect(ctx: *mut c_void, surface: *const RawSurface) -> c_int {
    // SAFETY: `ctx` is the Vec the caller of the shim passed, not used elsewhere during the call; `surface`
    // points to a description that lives as long as this callback.
    let (list, surface) = unsafe { (&mut *ctx.cast::<Vec<Surface>>(), &*surface) };
    match surface_from_raw(surface) {
        Ok(s) => {
            list.push(s);
            0
        }
        Err(e) => {
            eprintln!("surface: {e}");
            -libc::EINVAL
        }
    }
}

/// What to do with every surface of the pool, before a picture is in any of them.
pub type OnPool<'a> = Box<dyn FnMut(Surface) -> Result<(), String> + 'a>;

/// Hands a surface of the new pool to the closure of the `Decoder`.
unsafe extern "C" fn on_pool(ctx: *mut c_void, surface: *const RawSurface) -> c_int {
    // SAFETY: `ctx` is the closure the `Decoder` owns and nobody else touches; `surface` as in `collect`.
    let (hook, surface) = unsafe { (&mut *ctx.cast::<OnPool<'_>>(), &*surface) };
    match surface_from_raw(surface).and_then(hook) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("surface pool: {e}");
            -libc::EINVAL
        }
    }
}

/// A demuxer and a VA-API decoder.
pub struct Decoder<'a> {
    raw: *mut c_void,
    /// The address inside the Box went to the shim, so it has to live as long as `raw`.
    _hook: Option<Box<OnPool<'a>>>,
}

/// One decoded picture. The decoder does not write to its surface again while this value lives.
pub struct Frame {
    raw: *mut c_void,
    pub surface: u32,
    pub width: u32,
    pub height: u32,
}

impl Frame {
    /// The surface of this picture as DMA-BUFs.
    pub fn describe(&self) -> Result<Surface, String> {
        let mut list: Vec<Surface> = Vec::new();
        // SAFETY: the frame is live, and `collect` gets the Vec it expects.
        let code = unsafe { spike_describe(self.raw, collect, (&raw mut list).cast()) };
        if code < 0 {
            return Err(format!("av_hwframe_map failed (AVERROR {code})"));
        }
        list.pop().ok_or_else(|| "no surface described".to_string())
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: `raw` is the AVFrame `spike_next` handed out, freed exactly once.
        unsafe { spike_frame_free(self.raw) }
    }
}

/// The two planes of a downloaded picture, valid until the next download.
pub struct Planes<'a> {
    pub luma: &'a [u8],
    pub luma_stride: u32,
    pub chroma: &'a [u8],
    pub chroma_stride: u32,
}

impl<'a> Decoder<'a> {
    /// `hook` sees every surface of the pool before the first picture is decoded (during the first
    /// `next_frame`).
    pub fn open(
        path: &str,
        render_node: &str,
        extra_frames: u32,
        hook: Option<OnPool<'a>>,
    ) -> Result<Self, String> {
        let c_path = CString::new(path).map_err(|_| "path contains NUL".to_string())?;
        let c_node = CString::new(render_node).map_err(|_| "device contains NUL".to_string())?;
        let mut err = [0 as c_char; 256];
        let mut hook = hook.map(Box::new);
        let ctx = hook
            .as_deref_mut()
            .map_or(std::ptr::null_mut(), |h| (h as *mut OnPool<'a>).cast());
        // SAFETY: both strings are NUL-terminated, `ctx` stays valid (kept in the Decoder), and the shim writes
        // at most `errlen` bytes including the terminator.
        let raw = unsafe {
            spike_open(
                c_path.as_ptr(),
                c_node.as_ptr(),
                extra_frames as c_int,
                hook.is_some().then_some(on_pool as OnSurface),
                ctx,
                err.as_mut_ptr(),
                err.len() as c_int,
            )
        };
        if raw.is_null() {
            // SAFETY: the shim terminated the buffer (snprintf).
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) };
            return Err(msg.to_string_lossy().into_owned());
        }
        Ok(Self { raw, _hook: hook })
    }

    pub fn name(&self) -> String {
        // SAFETY: the name is a static string of libavcodec.
        unsafe { CStr::from_ptr(spike_decoder_name(self.raw)) }
            .to_string_lossy()
            .into_owned()
    }

    /// The number of surfaces, known after the first frame.
    pub fn pool_size(&self) -> i32 {
        // SAFETY: `raw` is live.
        unsafe { spike_pool_size(self.raw) }
    }

    /// The next picture in presentation order, `None` at the end of the stream. The GPU may still be decoding it.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, String> {
        // SAFETY: RawFrame is plain data; all-zero is a valid value.
        let mut out: RawFrame = unsafe { std::mem::zeroed() };
        // SAFETY: `raw` is a live Spike and `out` a valid place to write.
        match unsafe { spike_next(self.raw, &mut out) } {
            0 => Ok(Some(Frame {
                raw: out.frame,
                surface: out.surface,
                width: out.width as u32,
                height: out.height as u32,
            })),
            1 => Ok(None),
            code => Err(format!("decode failed (AVERROR {code})")),
        }
    }

    /// Blocks until the GPU has finished decoding the picture (vaSyncSurface).
    pub fn wait_decoded(&self, frame: &Frame) -> Result<(), String> {
        // SAFETY: the surface belongs to the display of this decoder.
        match unsafe { spike_sync(self.raw, frame.surface) } {
            0 => Ok(()),
            status => Err(format!("vaSyncSurface: VAStatus {status}")),
        }
    }

    /// The CPU detour (hwdownload): copies the picture into system memory.
    pub fn download(&mut self, frame: &Frame) -> Result<Planes<'_>, String> {
        // SAFETY: RawPlanes is plain data; all-zero is a valid value.
        let mut out: RawPlanes = unsafe { std::mem::zeroed() };
        // SAFETY: both pointers are live; the shim fills `out` on success.
        let code = unsafe { spike_download(self.raw, frame.raw, &mut out) };
        if code < 0 {
            return Err(format!("av_hwframe_transfer_data failed (AVERROR {code})"));
        }
        let (luma_stride, chroma_stride) = (out.linesize[0] as usize, out.linesize[1] as usize);
        let (luma_rows, chroma_rows) = (frame.height as usize, frame.height.div_ceil(2) as usize);
        // SAFETY: FFmpeg allocated `linesize * rows` bytes for each plane of the software frame, which lives
        // in the Spike until the next download; the borrow of `self` keeps that call away.
        let (luma, chroma) = unsafe {
            (
                std::slice::from_raw_parts(out.data[0], luma_stride * luma_rows),
                std::slice::from_raw_parts(out.data[1], chroma_stride * chroma_rows),
            )
        };
        Ok(Planes {
            luma,
            luma_stride: luma_stride as u32,
            chroma,
            chroma_stride: chroma_stride as u32,
        })
    }
}

impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        // SAFETY: `raw` came from `spike_open` and is closed exactly once.
        unsafe { spike_close(self.raw) }
    }
}

/// The fence of the last write to a DMA-BUF as a sync file, and whether it was still pending.
pub fn export_sync_file(dma_buf: &OwnedFd) -> Result<(OwnedFd, bool), String> {
    let mut pending = 0;
    // SAFETY: the descriptor is open, `pending` is writable.
    let fd = unsafe { spike_export_sync_file(dma_buf.as_raw_fd(), &mut pending) };
    if fd < 0 {
        let e = std::io::Error::from_raw_os_error(-fd);
        return Err(format!("DMA_BUF_IOCTL_EXPORT_SYNC_FILE: {e}"));
    }
    // SAFETY: the ioctl made a new descriptor that nobody else owns.
    Ok((unsafe { OwnedFd::from_raw_fd(fd) }, pending != 0))
}

/// Kernel plus user time of this process, in seconds.
pub fn process_cpu_seconds() -> f64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `t` is writable; the clock exists on every Linux.
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) } != 0 {
        return 0.0;
    }
    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
}
