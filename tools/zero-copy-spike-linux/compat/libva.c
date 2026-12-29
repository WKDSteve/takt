// SPDX-License-Identifier: GPL-3.0-or-later
// vaMapBuffer2 for a libva before 2.21. FFmpeg 9 calls it in av_hwframe_transfer_data and aborts without it; a newer
// libva falls back to vaMapBuffer by itself when the driver has no vaMapBuffer2, which is all this does. Built as a
// libva.so.2 that depends on the real one (see build.sh), so every other symbol comes from there.
typedef int VAStatus;
typedef unsigned int VABufferID;

VAStatus vaMapBuffer(void *display, VABufferID buffer, void **data);

VAStatus vaMapBuffer2(void *display, VABufferID buffer, void **data, unsigned flags) {
    (void)flags; // only a hint: read, write or both
    return vaMapBuffer(display, buffer, data);
}
