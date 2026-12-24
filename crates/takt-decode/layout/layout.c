// SPDX-License-Identifier: GPL-3.0-or-later
// Prints the offsets src/bin/takt-decode-helper/ffi.rs asserts, from the headers of the FFmpeg at hand. How to run it: see README.md here.

#include <stddef.h>
#include <stdio.h>
#include <libavcodec/avcodec.h>
#include <libavcodec/codec_par.h>
#include <libavcodec/packet.h>
#include <libavutil/channel_layout.h>
#include <libavutil/frame.h>
#include <libavutil/opt.h>
#include <libavutil/samplefmt.h>

#define O(type, field) printf("%-20s %-22s %zu\n", #type, #field, offsetof(type, field))

int main(void) {
    printf("avcodec %d avutil %d\n", LIBAVCODEC_VERSION_MAJOR, LIBAVUTIL_VERSION_MAJOR);
    O(AVFrame, data);
    O(AVFrame, linesize);
    O(AVFrame, width);
    O(AVFrame, height);
    O(AVFrame, format);
    O(AVFrame, pts);
    O(AVFrame, side_data);
    O(AVFrame, nb_side_data);
    O(AVFrame, flags);
    O(AVFrame, color_range);
    O(AVFrame, color_primaries);
    O(AVFrame, color_trc);
    O(AVFrame, colorspace);
    O(AVFrame, chroma_location);
    O(AVFrame, best_effort_timestamp);
    O(AVFrame, extended_data);
    O(AVFrame, nb_samples);
    O(AVFrame, sample_rate);
    O(AVFrame, ch_layout);
    O(AVChannelLayout, order);
    O(AVChannelLayout, nb_channels);
    O(AVChannelLayout, u);
    O(AVChannelLayout, opaque);
    O(AVFrameSideData, type);
    O(AVFrameSideData, data);
    O(AVFrameSideData, size);
    O(AVCodecParameters, codec_type);
    O(AVCodecParameters, codec_id);
    O(AVCodecParameters, codec_tag);
    O(AVCodecParameters, extradata);
    O(AVCodecParameters, extradata_size);
    O(AVCodecParameters, format);
    O(AVCodecParameters, profile);
    O(AVCodecParameters, level);
    O(AVCodecParameters, width);
    O(AVCodecParameters, height);
    O(AVCodecParameters, color_range);
    O(AVCodecParameters, color_primaries);
    O(AVCodecParameters, color_trc);
    O(AVCodecParameters, color_space);
    O(AVCodecParameters, chroma_location);
    O(AVCodecParameters, bits_per_coded_sample);
    O(AVCodecParameters, ch_layout);
    O(AVCodecParameters, sample_rate);
    O(AVCodecParameters, block_align);
    O(AVPacket, pts);
    O(AVPacket, dts);
    O(AVPacket, data);
    O(AVPacket, size);
    O(AVPacket, flags);
    O(AVPacket, duration);
    O(AVCodec, name);
    O(AVCodec, type);
    O(AVCodec, id);
    printf("AVMEDIA_TYPE_VIDEO %d AVERROR_EOF %d AVERROR(EAGAIN) %d AV_LOG_QUIET %d\n", AVMEDIA_TYPE_VIDEO, AVERROR_EOF,
           AVERROR(EAGAIN), AV_LOG_QUIET);
    printf("AV_PKT_FLAG_KEY %d AV_PKT_FLAG_CORRUPT %d AV_PKT_FLAG_DISCARD %d AV_FRAME_FLAG_KEY %d AV_FRAME_FLAG_CORRUPT %d\n",
           AV_PKT_FLAG_KEY, AV_PKT_FLAG_CORRUPT, AV_PKT_FLAG_DISCARD, AV_FRAME_FLAG_KEY, AV_FRAME_FLAG_CORRUPT);
    printf("AV_INPUT_BUFFER_PADDING_SIZE %d AV_NUM_DATA_POINTERS %d AV_CODEC_FLAG_OUTPUT_CORRUPT %d AV_OPT_SEARCH_CHILDREN %d\n",
           AV_INPUT_BUFFER_PADDING_SIZE, AV_NUM_DATA_POINTERS, AV_CODEC_FLAG_OUTPUT_CORRUPT, AV_OPT_SEARCH_CHILDREN);
    printf("AV_PKT_DATA_NEW_EXTRADATA %d\n", AV_PKT_DATA_NEW_EXTRADATA);
    printf("sizeof(AVChannelLayout) %zu AVMEDIA_TYPE_AUDIO %d AV_PKT_DATA_SKIP_SAMPLES %d AV_CHANNEL_ORDER_UNSPEC %d AV_CHANNEL_ORDER_NATIVE %d\n",
           sizeof(AVChannelLayout), AVMEDIA_TYPE_AUDIO, AV_PKT_DATA_SKIP_SAMPLES, AV_CHANNEL_ORDER_UNSPEC,
           AV_CHANNEL_ORDER_NATIVE);
    printf("AV_SAMPLE_FMT_U8 %d S16 %d S32 %d FLT %d DBL %d U8P %d S16P %d S32P %d FLTP %d DBLP %d S64 %d S64P %d\n",
           AV_SAMPLE_FMT_U8, AV_SAMPLE_FMT_S16, AV_SAMPLE_FMT_S32, AV_SAMPLE_FMT_FLT, AV_SAMPLE_FMT_DBL, AV_SAMPLE_FMT_U8P,
           AV_SAMPLE_FMT_S16P, AV_SAMPLE_FMT_S32P, AV_SAMPLE_FMT_FLTP, AV_SAMPLE_FMT_DBLP, AV_SAMPLE_FMT_S64,
           AV_SAMPLE_FMT_S64P);
    printf("AV_FRAME_DATA_MASTERING_DISPLAY_METADATA %d AV_FRAME_DATA_CONTENT_LIGHT_LEVEL %d\n",
           AV_FRAME_DATA_MASTERING_DISPLAY_METADATA, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);
    return 0;
}
