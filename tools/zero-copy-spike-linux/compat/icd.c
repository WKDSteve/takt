// SPDX-License-Identifier: GPL-3.0-or-later
// A Vulkan driver that is Mesa's ANV with one repair, for --validate with an old validation layer. The layer
// 1.3.275 asks for the import support of an image with a DRM modifier (VkPhysicalDeviceImageFormatInfo2 with that
// tiling) and leaves out the VkPhysicalDeviceImageDrmFormatModifierInfoEXT the specification demands
// (VUID-VkPhysicalDeviceImageFormatInfo2-tiling-02249); ANV reads through the missing struct and crashes. This adds
// it, and touches nothing else: the spike runs the same calls with and without it.
// The Vulkan headers are not needed: the few declarations used are below.
#include <dlfcn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#define TILING_DRM_FORMAT_MODIFIER 1000158000
#define STYPE_IMAGE_DRM_FORMAT_MODIFIER_INFO 1000158002
#define I915_FORMAT_MOD_Y_TILED 0x0100000000000002ull // what the decoder surfaces have on this GPU

typedef void (*Fn)(void);
typedef struct Base {
    int32_t type;
    const struct Base *next;
} Base;
typedef struct ImageFormatInfo2 { // VkPhysicalDeviceImageFormatInfo2
    int32_t type;
    const void *next;
    int32_t format, image_type, tiling;
    uint32_t usage, flags;
} ImageFormatInfo2;
typedef struct ModifierInfo { // VkPhysicalDeviceImageDrmFormatModifierInfoEXT
    int32_t type;
    const void *next;
    uint64_t modifier;
    int32_t sharing_mode;
    uint32_t family_count;
    const uint32_t *families;
} ModifierInfo;
typedef int32_t (*Query)(void *device, const ImageFormatInfo2 *info, void *out);

static void *driver;
static Query query;

static Fn symbol(const char *name) {
    if (!driver)
        driver = dlopen("libvulkan_intel.so", RTLD_NOW | RTLD_LOCAL);
    if (!driver) {
        fprintf(stderr, "compat/icd: %s\n", dlerror());
        return NULL;
    }
    return (Fn)dlsym(driver, name);
}

static int32_t repaired_query(void *device, const ImageFormatInfo2 *info, void *out) {
    int found = info->tiling != TILING_DRM_FORMAT_MODIFIER;
    for (const Base *b = info->next; b && !found; b = b->next)
        found = b->type == STYPE_IMAGE_DRM_FORMAT_MODIFIER_INFO;
    if (found)
        return query(device, info, out);
    ModifierInfo modifier = {
        .type = STYPE_IMAGE_DRM_FORMAT_MODIFIER_INFO,
        .next = info->next,
        .modifier = I915_FORMAT_MOD_Y_TILED,
    };
    ImageFormatInfo2 whole = *info;
    whole.next = &modifier;
    return query(device, &whole, out);
}

static Fn repair(const char *name, Fn found) {
    if (!found || strncmp(name, "vkGetPhysicalDeviceImageFormatProperties2", 41) != 0)
        return found;
    query = (Query)found;
    return (Fn)repaired_query;
}

int32_t vk_icdNegotiateLoaderICDInterfaceVersion(uint32_t *version) {
    int32_t (*real)(uint32_t *) = (int32_t (*)(uint32_t *))symbol("vk_icdNegotiateLoaderICDInterfaceVersion");
    return real ? real(version) : -9; // VK_ERROR_INCOMPATIBLE_DRIVER
}

Fn vk_icdGetInstanceProcAddr(void *instance, const char *name) {
    Fn (*real)(void *, const char *) = (Fn (*)(void *, const char *))symbol("vk_icdGetInstanceProcAddr");
    return real ? repair(name, real(instance, name)) : NULL;
}

Fn vk_icdGetPhysicalDeviceProcAddr(void *instance, const char *name) {
    Fn (*real)(void *, const char *) = (Fn (*)(void *, const char *))symbol("vk_icdGetPhysicalDeviceProcAddr");
    return real ? repair(name, real(instance, name)) : NULL;
}
