#ifndef ISOCAST_LINUX_VAAPI_H
#define ISOCAST_LINUX_VAAPI_H

#include <stddef.h>
#include <stdint.h>

typedef struct IcVaapi IcVaapi;

enum { IC_VAAPI_CQP = 0, IC_VAAPI_VBR = 1, IC_VAAPI_CBR = 2 };
enum { IC_VAAPI_HIGH = 0, IC_VAAPI_CONSTRAINED_BASELINE = 1 };

/* Fields repeat what the caller's SPS and PPS say: some drivers read these
 * structures, others the packed headers, and the two must agree.
 */
typedef struct {
    uint32_t width; /* display size; coded size is rounded up to 16 */
    uint32_t height;
    uint32_t fps;
    uint32_t kbps; /* ignored for CQP */
    uint32_t gop;
    uint32_t qp; /* pic_init_qp; the fixed quantizer for CQP */
    uint32_t rate_control;
    uint32_t profile;
    uint32_t level_idc;
    uint32_t log2_max_frame_num;
} IcVaapiConfig;

/* Start code + NAL, emulation prevention included. */
typedef struct {
    const uint8_t *data;
    uint32_t bits;
} IcVaapiHeader;

typedef struct {
    uint32_t idr;
    uint32_t frames_since_idr;
    uint32_t idr_pic_id;
    uint32_t level_idc;
    IcVaapiHeader sps; /* read for IDR pictures only */
    IcVaapiHeader pps;
    IcVaapiHeader slice;
} IcVaapiPicture;

/* The mapped input image: NV12, coded size, same pitch for both planes. */
typedef struct {
    uint8_t *y;
    uint8_t *uv;
    size_t pitch;
} IcVaapiInput;

/* One piece of the Annex B access unit; pieces arrive in order and are only
 * valid during the call. Return 0 to continue.
 */
typedef int (*IcVaapiPacketFn)(void *user, const uint8_t *data, size_t len);

/* Whether the DRM render node `path` encodes H.264 High from NV12 with fixed
 * QP and a bitrate mode. On success `name` gets the driver's vendor string.
 */
int ic_vaapi_probe(const char *path, char *name, size_t name_cap,
                   char *error, size_t error_cap);

/* Every encoder has its own DRM descriptor, VADisplay and context, so
 * encoders share no lock or failure. One caller at a time; calls may move
 * between threads. Errors are NUL-terminated when error_cap > 0.
 */
IcVaapi *ic_vaapi_open(const char *path, const IcVaapiConfig *config,
                       char *error, size_t error_cap);

/* Map the input image for writing. The mapping ends with the next encode. */
int ic_vaapi_input(IcVaapi *encoder, IcVaapiInput *input,
                   char *error, size_t error_cap);

/* Upload the mapped image and encode it, waiting for the GPU. After any
 * error the caller must close: the reference picture may be lost.
 */
int ic_vaapi_encode(IcVaapi *encoder, const IcVaapiPicture *picture,
                    IcVaapiPacketFn on_packet, void *user,
                    char *error, size_t error_cap);

/* Takes effect with the next picture, without an IDR. Bitrate modes only. */
void ic_vaapi_set_rate(IcVaapi *encoder, uint32_t kbps, uint32_t fps);

/* NULL-safe. */
void ic_vaapi_close(IcVaapi *encoder);

#endif
