// SPDX-License-Identifier: GPL-3.0-or-later
// The FFmpeg side of the spike on Linux: demux, decode with VA-API, and describe a decoder surface as DMA-BUFs.
// C, because the layouts of AVCodecContext and AVFrame belong to the headers and not to a hand-written
// Rust mirror. The headers of libva are not needed: the two things used of it are declared below.

#include <dlfcn.h>
#include <errno.h>
#include <libavcodec/avcodec.h>
#include <libavformat/avformat.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#include <linux/dma-buf.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>

#define MAX_SURFACES 64

// The head of AVVAAPIDeviceContext (hwcontext_vaapi.h, which includes <va/va.h>): VADisplay is a void*.
typedef struct VaapiDevice {
    void *display;
} VaapiDevice;
// VAStatus vaSyncSurface(VADisplay, VASurfaceID)
typedef int (*SyncSurface)(void *display, unsigned surface);

typedef struct SpikeObject {
    int fd; // borrowed: closed with the description
    uint64_t size;
    uint64_t modifier;
} SpikeObject;

typedef struct SpikePlane {
    int object;
    uint64_t offset;
    uint64_t pitch;
} SpikePlane;

// A decoder surface as DMA-BUFs. The layers of the descriptor are flattened: one NV12 layer with two planes and
// two layers (R8, GR88) with one plane each describe the same memory.
typedef struct SpikeSurface {
    unsigned id; // VASurfaceID
    int width;   // of the surface, not of the picture in it
    int height;
    int nb_layers;
    int nb_objects;
    int nb_planes;
    SpikeObject objects[AV_DRM_MAX_PLANES];
    SpikePlane planes[AV_DRM_MAX_PLANES];
} SpikeSurface;

// Called for every surface of the pool, before the decoder writes to any of them. <0 stops the decoder.
typedef int (*SpikeOnSurface)(void *ctx, const SpikeSurface *surface);

typedef struct Spike {
    AVFormatContext *fmt;
    AVCodecContext *dec;
    AVPacket *pkt;
    AVFrame *sw;
    int stream;
    int draining;
    int pool;
    SpikeOnSurface on_surface;
    void *on_surface_ctx;
    void *libva;
    SyncSurface sync_surface;
} Spike;

typedef struct SpikeFrame {
    void *frame; // AVFrame*, owned by the caller until spike_frame_free
    unsigned surface;
    int width;
    int height;
} SpikeFrame;

typedef struct SpikePlanes {
    const uint8_t *data[2];
    int linesize[2];
} SpikePlanes;

// Describes the surface behind `f` and hands the description to `on_surface`, which has to dup the
// descriptors it keeps.
static int describe(const AVFrame *f, SpikeOnSurface on_surface, void *ctx) {
    AVFrame *drm = av_frame_alloc();
    if (!drm)
        return AVERROR(ENOMEM);
    drm->format = AV_PIX_FMT_DRM_PRIME;
    int r = av_hwframe_map(drm, f, AV_HWFRAME_MAP_READ);
    if (r >= 0) {
        const AVDRMFrameDescriptor *d = (const AVDRMFrameDescriptor *)drm->data[0];
        const AVHWFramesContext *frames = (const AVHWFramesContext *)f->hw_frames_ctx->data;
        SpikeSurface s = {
            .id = (unsigned)(uintptr_t)f->data[3],
            .width = frames->width,
            .height = frames->height,
            .nb_layers = d->nb_layers,
            .nb_objects = d->nb_objects,
        };
        for (int i = 0; i < d->nb_objects; i++) {
            s.objects[i].fd = d->objects[i].fd;
            s.objects[i].size = d->objects[i].size;
            s.objects[i].modifier = d->objects[i].format_modifier;
        }
        for (int l = 0; l < d->nb_layers; l++) {
            for (int p = 0; p < d->layers[l].nb_planes && s.nb_planes < AV_DRM_MAX_PLANES; p++) {
                const AVDRMPlaneDescriptor *plane = &d->layers[l].planes[p];
                s.planes[s.nb_planes].object = plane->object_index;
                s.planes[s.nb_planes].offset = (uint64_t)plane->offset;
                s.planes[s.nb_planes].pitch = (uint64_t)plane->pitch;
                s.nb_planes++;
            }
        }
        r = on_surface(ctx, &s);
    }
    av_frame_free(&drm);
    return r;
}

// Allocates the pool of the decoder here instead of in libavcodec: with a fixed size, and with every surface shown
// to the caller while there is no picture in it yet.
static int make_pool(Spike *s, AVCodecContext *ctx) {
    AVBufferRef *ref = NULL;
    int r = avcodec_get_hw_frames_parameters(ctx, ctx->hw_device_ctx, AV_PIX_FMT_VAAPI, &ref);
    if (r < 0)
        return r;
    AVHWFramesContext *frames = (AVHWFramesContext *)ref->data;
    if (frames->initial_pool_size <= 0 || frames->initial_pool_size > MAX_SURFACES)
        frames->initial_pool_size = 24; // the driver allows a growing pool; the import wants a fixed one
    s->pool = frames->initial_pool_size;
    if (frames->sw_format != AV_PIX_FMT_NV12)
        r = AVERROR(ENOSYS); // 8 bit only
    else
        r = av_hwframe_ctx_init(ref);
    AVFrame *all[MAX_SURFACES] = {0};
    for (int i = 0; r >= 0 && s->on_surface && i < s->pool; i++) {
        all[i] = av_frame_alloc();
        r = all[i] ? av_hwframe_get_buffer(ref, all[i], 0) : AVERROR(ENOMEM);
        if (r >= 0)
            r = describe(all[i], s->on_surface, s->on_surface_ctx);
    }
    for (int i = 0; i < MAX_SURFACES; i++)
        av_frame_free(&all[i]);
    if (r < 0)
        av_buffer_unref(&ref);
    else
        ctx->hw_frames_ctx = ref;
    return r;
}

static enum AVPixelFormat pick_hw(AVCodecContext *ctx, const enum AVPixelFormat *fmts) {
    for (const enum AVPixelFormat *p = fmts; *p != AV_PIX_FMT_NONE; p++) {
        if (*p != AV_PIX_FMT_VAAPI)
            continue;
        if (ctx->hw_frames_ctx) {
            av_log(ctx, AV_LOG_ERROR, "the stream changes its format: not part of the spike\n");
            return AV_PIX_FMT_NONE;
        }
        int r = make_pool(ctx->opaque, ctx);
        if (r >= 0)
            return *p;
        av_log(ctx, AV_LOG_ERROR, "surface pool: %s\n", av_err2str(r));
        return AV_PIX_FMT_NONE;
    }
    return AV_PIX_FMT_NONE; // no silent software fallback: the spike measures the hardware path
}

void spike_close(Spike *s) {
    if (!s)
        return;
    av_packet_free(&s->pkt);
    av_frame_free(&s->sw);
    avcodec_free_context(&s->dec);
    avformat_close_input(&s->fmt);
    if (s->libva)
        dlclose(s->libva);
    av_free(s);
}

static void *fail(Spike *s, char *err, int errlen, const char *what, int code) {
    char buf[128] = "";
    if (code)
        av_strerror(code, buf, sizeof buf);
    snprintf(err, (size_t)errlen, "%s%s%s", what, code ? ": " : "", buf);
    spike_close(s);
    return NULL;
}

// `render_node` is the DRM node of the GPU the pictures are imported on. `on_surface` may be NULL.
Spike *spike_open(const char *path, const char *render_node, int extra_frames, SpikeOnSurface on_surface,
                  void *on_surface_ctx, char *err, int errlen) {
    Spike *s = av_mallocz(sizeof *s);
    if (!s)
        return fail(NULL, err, errlen, "out of memory", 0);
    s->on_surface = on_surface;
    s->on_surface_ctx = on_surface_ctx;
    s->libva = dlopen("libva.so.2", RTLD_NOW);
    if (s->libva)
        s->sync_surface = (SyncSurface)dlsym(s->libva, "vaSyncSurface");
    if (!s->sync_surface)
        return fail(s, err, errlen, "no vaSyncSurface in libva.so.2", 0);
    int r = avformat_open_input(&s->fmt, path, NULL, NULL);
    if (r < 0)
        return fail(s, err, errlen, "avformat_open_input", r);
    if ((r = avformat_find_stream_info(s->fmt, NULL)) < 0)
        return fail(s, err, errlen, "avformat_find_stream_info", r);
    const AVCodec *codec = NULL;
    s->stream = av_find_best_stream(s->fmt, AVMEDIA_TYPE_VIDEO, -1, -1, &codec, 0);
    if (s->stream < 0)
        return fail(s, err, errlen, "no video stream", s->stream);
    s->dec = avcodec_alloc_context3(codec);
    s->pkt = av_packet_alloc();
    s->sw = av_frame_alloc();
    if (!s->dec || !s->pkt || !s->sw)
        return fail(s, err, errlen, "out of memory", 0);
    if ((r = avcodec_parameters_to_context(s->dec, s->fmt->streams[s->stream]->codecpar)) < 0)
        return fail(s, err, errlen, "avcodec_parameters_to_context", r);
    if ((r = av_hwdevice_ctx_create(&s->dec->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, render_node, NULL, 0)) < 0)
        return fail(s, err, errlen, "VA-API device", r);
    s->dec->opaque = s;
    s->dec->get_format = pick_hw;
    s->dec->extra_hw_frames = extra_frames; // frames the renderer holds beyond the reference pictures
    if ((r = avcodec_open2(s->dec, codec, NULL)) < 0)
        return fail(s, err, errlen, "avcodec_open2", r);
    return s;
}

const char *spike_decoder_name(const Spike *s) { return s->dec->codec->name; }
int spike_pool_size(const Spike *s) { return s->pool; }

// The next decoded frame of the video stream. 0: a frame, 1: end of stream, <0: AVERROR.
static int receive(Spike *s, AVFrame *f) {
    for (;;) {
        int r = avcodec_receive_frame(s->dec, f);
        if (r == 0)
            return 0;
        if (r == AVERROR_EOF || (r == AVERROR(EAGAIN) && s->draining))
            return 1;
        if (r != AVERROR(EAGAIN))
            return r;
        for (;;) {
            r = av_read_frame(s->fmt, s->pkt);
            if (r < 0) {
                s->draining = 1;
                avcodec_send_packet(s->dec, NULL);
                break;
            }
            if (s->pkt->stream_index != s->stream) {
                av_packet_unref(s->pkt);
                continue;
            }
            r = avcodec_send_packet(s->dec, s->pkt);
            av_packet_unref(s->pkt);
            if (r < 0)
                return r;
            break;
        }
    }
}

// 0: a frame, 1: end of stream, <0: AVERROR. The decode may still be running on the GPU.
int spike_next(Spike *s, SpikeFrame *out) {
    AVFrame *f = av_frame_alloc();
    if (!f)
        return AVERROR(ENOMEM);
    int r = receive(s, f);
    if (r == 0 && f->format != AV_PIX_FMT_VAAPI)
        r = AVERROR(ENOSYS);
    if (r != 0) {
        av_frame_free(&f);
        return r;
    }
    out->frame = f;
    out->surface = (unsigned)(uintptr_t)f->data[3];
    out->width = f->width;
    out->height = f->height;
    return 0;
}

int spike_describe(const void *frame, SpikeOnSurface on_surface, void *ctx) {
    return describe(frame, on_surface, ctx);
}

// Blocks this thread until the decoder is done with the surface.
int spike_sync(const Spike *s, unsigned surface) {
    const AVHWDeviceContext *dev = (const AVHWDeviceContext *)s->dec->hw_device_ctx->data;
    return s->sync_surface(((const VaapiDevice *)dev->hwctx)->display, surface);
}

// The CPU detour: copies the frame into system memory (hwdownload). The planes stay valid until the next call.
int spike_download(Spike *s, const void *frame, SpikePlanes *out) {
    av_frame_unref(s->sw);
    int r = av_hwframe_transfer_data(s->sw, frame, 0);
    if (r < 0)
        return r;
    if (s->sw->format != AV_PIX_FMT_NV12)
        return AVERROR(ENOSYS);
    for (int i = 0; i < 2; i++) {
        out->data[i] = s->sw->data[i];
        out->linesize[i] = s->sw->linesize[i];
    }
    return 0;
}

void spike_frame_free(void *frame) {
    AVFrame *f = frame;
    av_frame_free(&f);
}

// The fence of the last write to a DMA-BUF as a sync file. Returns its descriptor or -errno; `pending` says
// whether it was still unsignalled.
int spike_export_sync_file(int dma_buf, int *pending) {
    struct dma_buf_export_sync_file arg = {.flags = DMA_BUF_SYNC_READ, .fd = -1};
    if (ioctl(dma_buf, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &arg) < 0)
        return -errno;
    struct pollfd p = {.fd = arg.fd, .events = POLLIN};
    *pending = poll(&p, 1, 0) == 0;
    return arg.fd;
}
