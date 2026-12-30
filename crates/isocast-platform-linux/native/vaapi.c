/* Synchronous VA-API H.264 bridge: one picture in, one access unit out.
 * Written against the libva API documentation:
 * https://intel.github.io/libva/group__api__enc__h264.html
 */
#define _GNU_SOURCE

#include "vaapi.h"
#include "va_h264.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#if UINTPTR_MAX == UINT64_MAX
_Static_assert(sizeof(VASurfaceAttrib) == 24, "VASurfaceAttrib ABI");
_Static_assert(sizeof(VAImage) == 120, "VAImage ABI");
_Static_assert(sizeof(VACodedBufferSegment) == 48, "VACodedBufferSegment ABI");
_Static_assert(sizeof(VAEncMiscParameterRateControl) == 60, "rate control ABI");
_Static_assert(sizeof(VAEncSequenceParameterBufferH264) == 1132, "sequence ABI");
_Static_assert(sizeof(VAEncPictureParameterBufferH264) == 648, "picture ABI");
_Static_assert(sizeof(VAEncSliceParameterBufferH264) == 3140, "slice ABI");
#endif

/* Table A-1 allows a macroblock 3200 bits, but drivers don't hold to it. */
enum { MAX_MB_BYTES = 2 * 400, CODED_SLACK = 64 * 1024 };
/* Mesa allows 32, but 25.0.7 hung the GPU at 34; 96 is the lowest tested there. */
enum { MIN_HEIGHT = 96 };
enum { MAX_SURFACE_ATTRIBS = 128, MAX_PARAMETER_BUFFERS = 16 };

struct Va {
    VADisplay (*GetDisplayDRM)(int);
    const char *(*ErrorStr)(VAStatus);
    VAMessageCallback (*SetErrorCallback)(VADisplay, VAMessageCallback, void *);
    VAMessageCallback (*SetInfoCallback)(VADisplay, VAMessageCallback, void *);
    VAStatus (*Initialize)(VADisplay, int *, int *);
    VAStatus (*Terminate)(VADisplay);
    const char *(*QueryVendorString)(VADisplay);
    VAStatus (*GetConfigAttributes)(VADisplay, VAProfile, VAEntrypoint, VAConfigAttrib *, int);
    VAStatus (*CreateConfig)(VADisplay, VAProfile, VAEntrypoint, VAConfigAttrib *, int, VAConfigID *);
    VAStatus (*DestroyConfig)(VADisplay, VAConfigID);
    VAStatus (*QuerySurfaceAttributes)(VADisplay, VAConfigID, VASurfaceAttrib *, unsigned int *);
    VAStatus (*CreateSurfaces)(VADisplay, unsigned int, unsigned int, unsigned int, VASurfaceID *,
                               unsigned int, VASurfaceAttrib *, unsigned int);
    VAStatus (*DestroySurfaces)(VADisplay, VASurfaceID *, int);
    VAStatus (*CreateContext)(VADisplay, VAConfigID, int, int, int, VASurfaceID *, int, VAContextID *);
    VAStatus (*DestroyContext)(VADisplay, VAContextID);
    VAStatus (*CreateBuffer)(VADisplay, VAContextID, VABufferType, unsigned int, unsigned int, void *,
                             VABufferID *);
    VAStatus (*DestroyBuffer)(VADisplay, VABufferID);
    VAStatus (*MapBuffer)(VADisplay, VABufferID, void **);
    VAStatus (*UnmapBuffer)(VADisplay, VABufferID);
    VAStatus (*CreateImage)(VADisplay, VAImageFormat *, int, int, VAImage *);
    VAStatus (*DestroyImage)(VADisplay, VAImageID);
    VAStatus (*PutImage)(VADisplay, VASurfaceID, VAImageID, int, int, unsigned int, unsigned int,
                         int, int, unsigned int, unsigned int);
    VAStatus (*BeginPicture)(VADisplay, VAContextID, VASurfaceID);
    VAStatus (*RenderPicture)(VADisplay, VAContextID, VABufferID *, int);
    VAStatus (*EndPicture)(VADisplay, VAContextID);
    VAStatus (*SyncSurface)(VADisplay, VASurfaceID);
};

/* Loaded once and kept until exit, like the NVENC bridge: unloading a GPU
 * driver under its own threads is not safe.
 */
static struct Va va;
static char va_error[256];
static int va_result = -1;
static pthread_once_t va_once = PTHREAD_ONCE_INIT;

struct IcVaapi {
    IcVaapiConfig config;
    uint32_t coded_width;
    uint32_t coded_height;
    uint32_t packed;
    int fd;
    VADisplay display;
    VAEntrypoint entrypoint;
    VAConfigID config_id;
    VAContextID context;
    VASurfaceID input;
    VASurfaceID recon[2];
    unsigned int current;
    VAPictureH264 reference;
    VAImage image;
    uint8_t *mapped;
    VABufferID coded;
    unsigned int coded_size;
    VABufferID buffers[MAX_PARAMETER_BUFFERS];
    int buffer_count;
    int initialized;
    int rate_changed;
};

static int fail(char *error, size_t capacity, const char *format, ...)
{
    if (error && capacity) {
        va_list args;
        va_start(args, format);
        vsnprintf(error, capacity, format, args);
        va_end(args);
    }
    return -1;
}

static int check(VAStatus status, const char *function, char *error, size_t capacity)
{
    if (status == VA_STATUS_SUCCESS)
        return 0;
    return fail(error, capacity, "%s: %s (%d)", function, va.ErrorStr(status), status);
}

static void load(void)
{
    static const struct {
        const char *name;
        size_t offset;
    } core[] = {
#define SYMBOL(name) {"va" #name, offsetof(struct Va, name)}
        SYMBOL(ErrorStr), SYMBOL(SetErrorCallback), SYMBOL(SetInfoCallback),
        SYMBOL(Initialize), SYMBOL(Terminate), SYMBOL(QueryVendorString),
        SYMBOL(GetConfigAttributes), SYMBOL(CreateConfig), SYMBOL(DestroyConfig),
        SYMBOL(QuerySurfaceAttributes), SYMBOL(CreateSurfaces), SYMBOL(DestroySurfaces),
        SYMBOL(CreateContext), SYMBOL(DestroyContext), SYMBOL(CreateBuffer),
        SYMBOL(DestroyBuffer), SYMBOL(MapBuffer), SYMBOL(UnmapBuffer),
        SYMBOL(CreateImage), SYMBOL(DestroyImage), SYMBOL(PutImage),
        SYMBOL(BeginPicture), SYMBOL(RenderPicture), SYMBOL(EndPicture),
        SYMBOL(SyncSurface),
#undef SYMBOL
    };
    void *library = dlopen("libva.so.2", RTLD_NOW | RTLD_LOCAL);
    void *drm = library ? dlopen("libva-drm.so.2", RTLD_NOW | RTLD_LOCAL) : NULL;
    void *symbol;
    size_t i;
    if (!library || !drm) {
        const char *detail = dlerror();
        fail(va_error, sizeof(va_error), "dlopen(%s): %s",
             library ? "libva-drm.so.2" : "libva.so.2", detail ? detail : "unknown error");
        return;
    }
    symbol = dlsym(drm, "vaGetDisplayDRM");
    if (!symbol) {
        fail(va_error, sizeof(va_error), "libva-drm.so.2: missing vaGetDisplayDRM");
        return;
    }
    memcpy(&va.GetDisplayDRM, &symbol, sizeof(symbol));
    for (i = 0; i < sizeof(core) / sizeof(core[0]); ++i) {
        symbol = dlsym(library, core[i].name);
        if (!symbol) {
            fail(va_error, sizeof(va_error), "libva.so.2: missing %s", core[i].name);
            return;
        }
        memcpy((char *)&va + core[i].offset, &symbol, sizeof(symbol));
    }
    va_result = 0;
}

static uint32_t attribute(IcVaapi *e, VAProfile profile, VAEntrypoint entrypoint, VAConfigAttribType type)
{
    VAConfigAttrib attrib = {type, 0};
    if (va.GetConfigAttributes(e->display, profile, entrypoint, &attrib, 1) != VA_STATUS_SUCCESS ||
        attrib.value == VA_ATTRIB_NOT_SUPPORTED)
        return 0;
    return attrib.value;
}

struct Messages {
    char driver[128];
    char error[256];
};

static void note_info(void *user, const char *message)
{
    struct Messages *m = user;
    const char *path = strstr(message, "Trying to open ");
    const char *name = path ? strrchr(path, '/') : NULL;
    if (name)
        snprintf(m->driver, sizeof(m->driver), "%.*s", (int)strcspn(name + 1, "\n"), name + 1);
}

static void note_error(void *user, const char *message)
{
    struct Messages *m = user;
    snprintf(m->error, sizeof(m->error), "%.*s", (int)strcspn(message, "\n"), message);
}

static IcVaapi *attach(const char *path, char *error, size_t error_cap)
{
    IcVaapi *e;
    struct Messages messages = {0};
    VAStatus status;
    int major = 0, minor = 0;
    pthread_once(&va_once, load);
    if (va_result < 0) {
        fail(error, error_cap, "%s", va_error);
        return NULL;
    }
    e = calloc(1, sizeof(*e));
    if (!e) {
        fail(error, error_cap, "encoder: allocation failed");
        return NULL;
    }
    e->config_id = e->context = e->input = e->recon[0] = e->recon[1] = VA_INVALID_ID;
    e->coded = e->image.image_id = VA_INVALID_ID;
    e->fd = open(path, O_RDWR | O_CLOEXEC);
    if (e->fd < 0) {
        fail(error, error_cap, "open: %s", strerror(errno));
        goto failed;
    }
    e->display = va.GetDisplayDRM(e->fd);
    if (!e->display) {
        fail(error, error_cap, "vaGetDisplayDRM: no display");
        goto failed;
    }
    /* libva otherwise prints its driver search to stderr on every open. Its
     * status for a missing driver is only "unknown", so keep what it searched.
     */
    va.SetErrorCallback(e->display, note_error, &messages);
    va.SetInfoCallback(e->display, note_info, &messages);
    status = va.Initialize(e->display, &major, &minor);
    va.SetErrorCallback(e->display, NULL, NULL);
    va.SetInfoCallback(e->display, NULL, NULL);
    if (status != VA_STATUS_SUCCESS) {
        fail(error, error_cap, "could not load the VA-API driver%s%s: %s (%d)", messages.driver[0] ? " " : "",
             messages.driver, messages.error[0] ? messages.error : va.ErrorStr(status), status);
        goto failed;
    }
    e->initialized = 1;
    return e;

failed:
    ic_vaapi_close(e);
    return NULL;
}

/* Newer Intel GPUs encode H.264 only through the low-power entry point. */
static int choose_entrypoint(IcVaapi *e, VAProfile profile, char *error, size_t error_cap)
{
    static const VAEntrypoint entrypoints[] = {VAEntrypointEncSlice, VAEntrypointEncSliceLP};
    size_t i;
    for (i = 0; i < 2; ++i) {
        if (attribute(e, profile, entrypoints[i], VAConfigAttribRTFormat) & VA_RT_FORMAT_YUV420) {
            e->entrypoint = entrypoints[i];
            return 0;
        }
    }
    return fail(error, error_cap, "the driver has no H.264 encoder (%s)",
                va.QueryVendorString(e->display));
}

int ic_vaapi_probe(const char *path, char *name, size_t name_cap, char *error, size_t error_cap)
{
    int result = -1;
    uint32_t modes;
    IcVaapi *e = attach(path, error, error_cap);
    if (!e)
        return -1;
    if (choose_entrypoint(e, VAProfileH264High, error, error_cap) == 0) {
        modes = attribute(e, VAProfileH264High, e->entrypoint, VAConfigAttribRateControl);
        if ((modes & VA_RC_CQP) && (modes & (VA_RC_CBR | VA_RC_VBR))) {
            snprintf(name, name_cap, "%s", va.QueryVendorString(e->display));
            result = 0;
        } else {
            fail(error, error_cap, "H.264 needs fixed-QP and bitrate rate control; the driver has 0x%x",
                 modes);
        }
    }
    ic_vaapi_close(e);
    return result;
}

static int check_size(IcVaapi *e, char *error, size_t error_cap)
{
    VASurfaceAttrib attribs[MAX_SURFACE_ATTRIBS];
    unsigned int count = MAX_SURFACE_ATTRIBS, i;
    uint32_t min_width = 0, min_height = MIN_HEIGHT, max_width = UINT32_MAX, max_height = UINT32_MAX;
    if (check(va.QuerySurfaceAttributes(e->display, e->config_id, attribs, &count),
              "vaQuerySurfaceAttributes", error, error_cap) < 0)
        return -1;
    for (i = 0; i < count; ++i) {
        uint32_t value = (uint32_t)attribs[i].value.value.i;
        switch (attribs[i].type) {
        case VASurfaceAttribMinWidth: min_width = value; break;
        case VASurfaceAttribMinHeight: min_height = value > MIN_HEIGHT ? value : MIN_HEIGHT; break;
        case VASurfaceAttribMaxWidth: max_width = value; break;
        case VASurfaceAttribMaxHeight: max_height = value; break;
        default: break;
        }
    }
    if (e->coded_width < min_width || e->coded_height < min_height ||
        e->coded_width > max_width || e->coded_height > max_height)
        return fail(error, error_cap, "%ux%u is outside the supported %ux%u to %ux%u",
                    e->config.width, e->config.height, min_width, min_height, max_width, max_height);
    return 0;
}

/* At a low frame rate, rate control may give one picture a second's bits. */
static int fit_coded_buffer(IcVaapi *e, char *error, size_t error_cap)
{
    const IcVaapiConfig *c = &e->config;
    VABufferID id = VA_INVALID_ID;
    unsigned int size = e->coded_width / 16 * (e->coded_height / 16) * MAX_MB_BYTES + CODED_SLACK;
    if (c->rate_control != IC_VAAPI_CQP)
        size += c->kbps * 125 / c->fps;
    if (size <= e->coded_size)
        return 0;
    if (check(va.CreateBuffer(e->display, e->context, VAEncCodedBufferType, size, 1, NULL, &id),
              "vaCreateBuffer(coded)", error, error_cap) < 0)
        return -1;
    if (e->coded != VA_INVALID_ID)
        va.DestroyBuffer(e->display, e->coded);
    e->coded = id;
    e->coded_size = size;
    return 0;
}

static int initialize(IcVaapi *e, char *error, size_t error_cap)
{
    const IcVaapiConfig *c = &e->config;
    VAProfile profile = c->profile == IC_VAAPI_HIGH ? VAProfileH264High : VAProfileH264ConstrainedBaseline;
    VAConfigAttrib attribs[3];
    VASurfaceAttrib format = {VASurfaceAttribPixelFormat, VA_SURFACE_ATTRIB_SETTABLE,
                              {VAGenericValueTypeInteger, {.i = VA_FOURCC_NV12}}};
    VAImageFormat nv12 = {.fourcc = VA_FOURCC_NV12, .byte_order = VA_LSB_FIRST, .bits_per_pixel = 12};
    VASurfaceID surfaces[3];
    uint32_t modes, mode;
    int count = 2;

    if (choose_entrypoint(e, profile, error, error_cap) < 0)
        return -1;
    modes = attribute(e, profile, e->entrypoint, VAConfigAttribRateControl);
    mode = c->rate_control == IC_VAAPI_CQP ? VA_RC_CQP : c->rate_control == IC_VAAPI_CBR ? VA_RC_CBR : VA_RC_VBR;
    if (!(modes & mode))
        return fail(error, error_cap, "%s rate control is not supported",
                    mode == VA_RC_CQP ? "fixed-QP" : mode == VA_RC_CBR ? "constant bitrate" : "variable bitrate");
    e->packed = attribute(e, profile, e->entrypoint, VAConfigAttribEncPackedHeaders) &
                (VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE);
    attribs[0] = (VAConfigAttrib){VAConfigAttribRTFormat, VA_RT_FORMAT_YUV420};
    attribs[1] = (VAConfigAttrib){VAConfigAttribRateControl, mode};
    if (e->packed)
        attribs[count++] = (VAConfigAttrib){VAConfigAttribEncPackedHeaders, e->packed};
    if (check(va.CreateConfig(e->display, profile, e->entrypoint, attribs, count, &e->config_id),
              "vaCreateConfig", error, error_cap) < 0 ||
        check_size(e, error, error_cap) < 0)
        return -1;
    if (check(va.CreateSurfaces(e->display, VA_RT_FORMAT_YUV420, e->coded_width, e->coded_height,
                                surfaces, 3, &format, 1),
              "vaCreateSurfaces", error, error_cap) < 0)
        return -1;
    e->input = surfaces[0];
    e->recon[0] = surfaces[1];
    e->recon[1] = surfaces[2];
    if (check(va.CreateContext(e->display, e->config_id, (int)e->coded_width, (int)e->coded_height,
                               VA_PROGRESSIVE, surfaces, 3, &e->context),
              "vaCreateContext", error, error_cap) < 0)
        return -1;
    if (fit_coded_buffer(e, error, error_cap) < 0)
        return -1;
    if (check(va.CreateImage(e->display, &nv12, (int)e->coded_width, (int)e->coded_height, &e->image),
              "vaCreateImage", error, error_cap) < 0) {
        e->image.image_id = VA_INVALID_ID;
        return -1;
    }
    if (e->image.num_planes != 2 || e->image.pitches[0] != e->image.pitches[1] ||
        e->image.pitches[0] < e->coded_width ||
        e->image.offsets[0] + (uint64_t)e->image.pitches[0] * e->coded_height > e->image.offsets[1] ||
        e->image.offsets[1] + (uint64_t)e->image.pitches[1] * (e->coded_height / 2) > e->image.data_size)
        return fail(error, error_cap, "vaCreateImage: unexpected NV12 layout");
    return 0;
}

IcVaapi *ic_vaapi_open(const char *path, const IcVaapiConfig *config, char *error, size_t error_cap)
{
    IcVaapi *e = attach(path, error, error_cap);
    if (!e)
        return NULL;
    e->config = *config;
    e->coded_width = (config->width + 15) & ~15u;
    e->coded_height = (config->height + 15) & ~15u;
    if (initialize(e, error, error_cap) < 0) {
        ic_vaapi_close(e);
        return NULL;
    }
    return e;
}

int ic_vaapi_input(IcVaapi *e, IcVaapiInput *input, char *error, size_t error_cap)
{
    void *base = NULL;
    if (!e->mapped) {
        if (check(va.MapBuffer(e->display, e->image.buf, &base), "vaMapBuffer(image)", error, error_cap) < 0)
            return -1;
        e->mapped = base;
    }
    input->y = e->mapped + e->image.offsets[0];
    input->uv = e->mapped + e->image.offsets[1];
    input->pitch = e->image.pitches[0];
    return 0;
}

/* The buffers live until the picture is done: libva 2 no longer frees them
 * in vaRenderPicture, and drivers may read them as late as vaEndPicture.
 */
static int add_buffer(IcVaapi *e, VABufferType type, const void *data, size_t size, char *error, size_t error_cap)
{
    VABufferID id = VA_INVALID_ID;
    if (e->buffer_count == MAX_PARAMETER_BUFFERS)
        return fail(error, error_cap, "encode: too many parameter buffers");
    if (check(va.CreateBuffer(e->display, e->context, type, (unsigned int)size, 1, (void *)data, &id),
              "vaCreateBuffer", error, error_cap) < 0)
        return -1;
    e->buffers[e->buffer_count++] = id;
    return 0;
}

static int add_misc(IcVaapi *e, VAEncMiscParameterType type, const void *data, size_t size,
                    char *error, size_t error_cap)
{
    uint32_t storage[1 + sizeof(VAEncMiscParameterRateControl) / 4];
    storage[0] = type;
    memcpy(storage + 1, data, size);
    return add_buffer(e, VAEncMiscParameterBufferType, storage, sizeof(uint32_t) + size, error, error_cap);
}

static int add_header(IcVaapi *e, uint32_t flag, VAEncPackedHeaderType type, const IcVaapiHeader *header,
                      char *error, size_t error_cap)
{
    VAEncPackedHeaderParameterBuffer parameter = {0};
    if (!(e->packed & flag))
        return 0;
    parameter.type = type;
    parameter.bit_length = header->bits;
    parameter.has_emulation_bytes = 1;
    if (add_buffer(e, VAEncPackedHeaderParameterBufferType, &parameter, sizeof(parameter), error, error_cap) < 0)
        return -1;
    return add_buffer(e, VAEncPackedHeaderDataBufferType, header->data, (header->bits + 7) / 8, error, error_cap);
}

static int add_sequence(IcVaapi *e, const IcVaapiPicture *p, char *error, size_t error_cap)
{
    const IcVaapiConfig *c = &e->config;
    VAEncSequenceParameterBufferH264 s = {0};
    s.level_idc = (uint8_t)p->level_idc;
    s.intra_period = s.intra_idr_period = c->gop;
    s.ip_period = 1;
    s.bits_per_second = c->rate_control == IC_VAAPI_CQP ? 0 : c->kbps * 1000;
    s.max_num_ref_frames = 1;
    s.picture_width_in_mbs = (uint16_t)(e->coded_width / 16);
    s.picture_height_in_mbs = (uint16_t)(e->coded_height / 16);
    s.seq_fields.bits.chroma_format_idc = 1;
    s.seq_fields.bits.frame_mbs_only_flag = 1;
    s.seq_fields.bits.direct_8x8_inference_flag = 1;
    s.seq_fields.bits.log2_max_frame_num_minus4 = c->log2_max_frame_num - 4;
    s.seq_fields.bits.pic_order_cnt_type = 2;
    if (e->coded_width != c->width || e->coded_height != c->height) {
        s.frame_cropping_flag = 1;
        s.frame_crop_right_offset = (e->coded_width - c->width) / 2;
        s.frame_crop_bottom_offset = (e->coded_height - c->height) / 2;
    }
    s.vui_parameters_present_flag = 1;
    s.vui_fields.bits.timing_info_present_flag = 1;
    s.vui_fields.bits.bitstream_restriction_flag = 1;
    s.vui_fields.bits.motion_vectors_over_pic_boundaries_flag = 1;
    s.vui_fields.bits.log2_max_mv_length_horizontal = 15;
    s.vui_fields.bits.log2_max_mv_length_vertical = 15;
    s.num_units_in_tick = 1;
    s.time_scale = 2 * c->fps;
    return add_buffer(e, VAEncSequenceParameterBufferType, &s, sizeof(s), error, error_cap);
}

static int add_rate(IcVaapi *e, char *error, size_t error_cap)
{
    const IcVaapiConfig *c = &e->config;
    VAEncMiscParameterFrameRate rate = {0};
    VAEncMiscParameterRateControl control = {0};
    VAEncMiscParameterHRD hrd = {0};
    rate.framerate = c->fps;
    if (add_misc(e, VAEncMiscParameterTypeFrameRate, &rate, sizeof(rate), error, error_cap) < 0)
        return -1;
    if (c->rate_control == IC_VAAPI_CQP)
        return 0;
    control.bits_per_second = c->kbps * 1000;
    control.target_percentage = 100;
    control.window_size = 1000;
    control.rc_flags.bits.disable_frame_skip = 1;
    control.rc_flags.bits.disable_bit_stuffing = c->rate_control != IC_VAAPI_CBR;
    /* Hold the target over one second, as the NVENC bridge does. */
    hrd.buffer_size = c->kbps * 1000;
    hrd.initial_buffer_fullness = hrd.buffer_size;
    if (add_misc(e, VAEncMiscParameterTypeRateControl, &control, sizeof(control), error, error_cap) < 0)
        return -1;
    return add_misc(e, VAEncMiscParameterTypeHRD, &hrd, sizeof(hrd), error, error_cap);
}

static int add_picture(IcVaapi *e, const IcVaapiPicture *p, char *error, size_t error_cap)
{
    const IcVaapiConfig *c = &e->config;
    VAEncPictureParameterBufferH264 pic = {0};
    VAPictureH264 none = {.picture_id = VA_INVALID_ID, .flags = VA_PICTURE_H264_INVALID};
    int high = c->profile == IC_VAAPI_HIGH;
    size_t i;
    pic.frame_num = (uint16_t)(p->frames_since_idr & ((1u << c->log2_max_frame_num) - 1));
    pic.CurrPic.picture_id = e->recon[e->current];
    pic.CurrPic.frame_idx = pic.frame_num;
    pic.CurrPic.flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE;
    pic.CurrPic.TopFieldOrderCnt = (int32_t)(p->frames_since_idr * 2);
    pic.CurrPic.BottomFieldOrderCnt = pic.CurrPic.TopFieldOrderCnt;
    for (i = 0; i < 16; ++i)
        pic.ReferenceFrames[i] = none;
    if (!p->idr)
        pic.ReferenceFrames[0] = e->reference;
    pic.coded_buf = e->coded;
    pic.pic_init_qp = (uint8_t)c->qp;
    pic.pic_fields.bits.idr_pic_flag = p->idr;
    pic.pic_fields.bits.reference_pic_flag = 1;
    pic.pic_fields.bits.entropy_coding_mode_flag = high;
    pic.pic_fields.bits.transform_8x8_mode_flag = high;
    pic.pic_fields.bits.deblocking_filter_control_present_flag = 1;
    return add_buffer(e, VAEncPictureParameterBufferType, &pic, sizeof(pic), error, error_cap);
}

static int add_slice(IcVaapi *e, const IcVaapiPicture *p, char *error, size_t error_cap)
{
    VAEncSliceParameterBufferH264 slice = {0};
    VAPictureH264 none = {.picture_id = VA_INVALID_ID, .flags = VA_PICTURE_H264_INVALID};
    size_t i;
    slice.num_macroblocks = e->coded_width / 16 * (e->coded_height / 16);
    slice.macroblock_info = VA_INVALID_ID;
    slice.slice_type = p->idr ? 2 : 0;
    slice.idr_pic_id = (uint16_t)p->idr_pic_id;
    for (i = 0; i < 32; ++i)
        slice.RefPicList0[i] = slice.RefPicList1[i] = none;
    if (!p->idr)
        slice.RefPicList0[0] = e->reference;
    return add_buffer(e, VAEncSliceParameterBufferType, &slice, sizeof(slice), error, error_cap);
}

static int add_buffers(IcVaapi *e, const IcVaapiPicture *p, char *error, size_t error_cap)
{
    if (p->idr && add_sequence(e, p, error, error_cap) < 0)
        return -1;
    if ((p->idr || e->rate_changed) && add_rate(e, error, error_cap) < 0)
        return -1;
    if (add_picture(e, p, error, error_cap) < 0)
        return -1;
    if (p->idr &&
        (add_header(e, VA_ENC_PACKED_HEADER_SEQUENCE, VAEncPackedHeaderSequence, &p->sps, error, error_cap) < 0 ||
         add_header(e, VA_ENC_PACKED_HEADER_PICTURE, VAEncPackedHeaderPicture, &p->pps, error, error_cap) < 0))
        return -1;
    if (add_header(e, VA_ENC_PACKED_HEADER_SLICE, VAEncPackedHeaderSlice, &p->slice, error, error_cap) < 0)
        return -1;
    return add_slice(e, p, error, error_cap);
}

/* Rows and columns past the display size are coded, then cropped: repeat the
 * edge so they cost no bits.
 */
static void pad_input(IcVaapi *e)
{
    uint32_t width = e->config.width, height = e->config.height, row;
    size_t pitch = e->image.pitches[0];
    uint8_t *y = e->mapped + e->image.offsets[0];
    uint8_t *uv = e->mapped + e->image.offsets[1];
    if (width != e->coded_width) {
        for (row = 0; row < height; ++row)
            memset(y + row * pitch + width, y[row * pitch + width - 1], e->coded_width - width);
        for (row = 0; row < height / 2; ++row) {
            uint8_t *line = uv + row * pitch;
            uint32_t x;
            for (x = width; x < e->coded_width; ++x)
                line[x] = line[x - 2];
        }
    }
    for (row = height; row < e->coded_height; ++row)
        memcpy(y + row * pitch, y + (size_t)(height - 1) * pitch, e->coded_width);
    for (row = height / 2; row < e->coded_height / 2; ++row)
        memcpy(uv + row * pitch, uv + (size_t)(height / 2 - 1) * pitch, e->coded_width);
}

static int read_coded(IcVaapi *e, IcVaapiPacketFn on_packet, void *user, char *error, size_t error_cap)
{
    const uint32_t bad = VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK | VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW |
                         VA_CODED_BUF_STATUS_BAD_BITSTREAM;
    const VACodedBufferSegment *segment;
    void *base = NULL;
    int result = 0;
    if (check(va.MapBuffer(e->display, e->coded, &base), "vaMapBuffer(coded)", error, error_cap) < 0)
        return -1;
    for (segment = base; segment && result == 0; segment = segment->next) {
        if (segment->status & bad)
            result = fail(error, error_cap, "the driver reported a bad picture (status 0x%x)", segment->status);
        else if (segment->bit_offset)
            result = fail(error, error_cap, "coded data is not byte aligned");
        else if (segment->size && on_packet(user, segment->buf, segment->size) != 0)
            result = fail(error, error_cap, "encode: packet consumer rejected %u bytes", segment->size);
    }
    if (check(va.UnmapBuffer(e->display, e->coded), "vaUnmapBuffer(coded)", result ? NULL : error, error_cap) < 0)
        result = -1;
    return result;
}

int ic_vaapi_encode(IcVaapi *e, const IcVaapiPicture *p, IcVaapiPacketFn on_packet, void *user,
                    char *error, size_t error_cap)
{
    VAStatus status;
    int result = -1;
    if (!e->mapped)
        return fail(error, error_cap, "encode: no input picture");
    pad_input(e);
    e->mapped = NULL;
    if (check(va.UnmapBuffer(e->display, e->image.buf), "vaUnmapBuffer(image)", error, error_cap) < 0 ||
        check(va.PutImage(e->display, e->input, e->image.image_id, 0, 0, e->coded_width, e->coded_height,
                          0, 0, e->coded_width, e->coded_height),
              "vaPutImage", error, error_cap) < 0 ||
        fit_coded_buffer(e, error, error_cap) < 0 ||
        add_buffers(e, p, error, error_cap) < 0 ||
        check(va.BeginPicture(e->display, e->context, e->input), "vaBeginPicture", error, error_cap) < 0)
        goto done;
    status = va.RenderPicture(e->display, e->context, e->buffers, e->buffer_count);
    /* A begun picture is always ended, or the context stays unusable. */
    if (check(status, "vaRenderPicture", error, error_cap) < 0) {
        va.EndPicture(e->display, e->context);
        goto done;
    }
    if (check(va.EndPicture(e->display, e->context), "vaEndPicture", error, error_cap) < 0 ||
        check(va.SyncSurface(e->display, e->input), "vaSyncSurface", error, error_cap) < 0 ||
        read_coded(e, on_packet, user, error, error_cap) < 0)
        goto done;
    e->reference = (VAPictureH264){
        .picture_id = e->recon[e->current],
        .frame_idx = p->frames_since_idr & ((1u << e->config.log2_max_frame_num) - 1),
        .flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE,
        .TopFieldOrderCnt = (int32_t)(p->frames_since_idr * 2),
        .BottomFieldOrderCnt = (int32_t)(p->frames_since_idr * 2),
    };
    e->current ^= 1;
    e->rate_changed = 0;
    result = 0;

done:
    while (e->buffer_count > 0)
        va.DestroyBuffer(e->display, e->buffers[--e->buffer_count]);
    return result;
}

void ic_vaapi_set_rate(IcVaapi *e, uint32_t kbps, uint32_t fps)
{
    e->config.kbps = kbps;
    e->config.fps = fps;
    e->rate_changed = 1;
}

void ic_vaapi_close(IcVaapi *e)
{
    if (!e)
        return;
    if (e->initialized) {
        if (e->mapped)
            va.UnmapBuffer(e->display, e->image.buf);
        if (e->image.image_id != VA_INVALID_ID)
            va.DestroyImage(e->display, e->image.image_id);
        if (e->coded != VA_INVALID_ID)
            va.DestroyBuffer(e->display, e->coded);
        if (e->context != VA_INVALID_ID)
            va.DestroyContext(e->display, e->context);
        if (e->input != VA_INVALID_ID) {
            VASurfaceID surfaces[] = {e->input, e->recon[0], e->recon[1]};
            va.DestroySurfaces(e->display, surfaces, 3);
        }
        if (e->config_id != VA_INVALID_ID)
            va.DestroyConfig(e->display, e->config_id);
    }
    /* Also frees a display whose driver failed to load. */
    if (e->display)
        va.Terminate(e->display);
    if (e->fd >= 0)
        close(e->fd);
    free(e);
}
