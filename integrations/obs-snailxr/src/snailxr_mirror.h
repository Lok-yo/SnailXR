/* SnailXR OBS mirror protocol (RFC-0010 §3.5, ADR-0013).
 *
 * Client side of `spectator.sock`: an AF_UNIX SOCK_SEQPACKET socket in the
 * SnailXR server's private IPC directory. Every message is exactly 64 bytes,
 * little endian, with at most one file descriptor. The server side is
 * `snail_local_ipc::mirror` (Rust); both follow the same table:
 *
 *   0  u32 magic "SXMR"   4  u8 type   5  u8 version (1)   6  u16 reserved
 *   8  body (56 bytes, zero padded)
 *
 * No dependency beyond libc, so the probe tool and the plugin share it. */
#ifndef SNAILXR_MIRROR_H
#define SNAILXR_MIRROR_H

#include <stddef.h>
#include <stdint.h>

#define SXMR_MAGIC 0x524D5853u /* "SXMR" */
#define SXMR_VERSION 1
#define SXMR_MSG_LEN 64
#define SXMR_MAX_SLOTS 8

#define SXMR_CAP_DMABUF (1u << 0)
#define SXMR_CAP_SHM (1u << 1)

#define SXMR_MODE_DMABUF 1u
#define SXMR_MODE_SHM 2u

/* DRM_FORMAT_ABGR8888: bytes R, G, B, A in memory. */
#define SXMR_DRM_FORMAT_ABGR8888 0x34324241u

enum sxmr_type {
	SXMR_HELLO = 1,
	SXMR_CONFIG = 2,
	SXMR_BUFFER = 3,
	SXMR_FRAME = 4,
	SXMR_RELEASE = 5,
	SXMR_BYE = 6,
};

enum sxmr_bye_reason {
	SXMR_BYE_BUSY = 1,
	SXMR_BYE_MIRROR_OFF = 2,
	SXMR_BYE_SHUTDOWN = 3,
	SXMR_BYE_UNSUPPORTED = 4,
};

struct sxmr_config {
	uint32_t generation;
	uint32_t width;
	uint32_t height;
	uint32_t drm_fourcc;
	uint64_t modifier;
	uint32_t stride;
	uint32_t offset;
	uint64_t size;
	uint32_t slots;
	uint32_t mode;
	uint32_t fps;
};

struct sxmr_msg {
	uint8_t type;
	union {
		uint32_t caps;
		struct sxmr_config config;
		struct {
			uint32_t generation;
			uint32_t slot;
		} buffer;
		struct {
			uint32_t generation;
			uint32_t slot;
			uint64_t sequence;
			uint64_t pts_ns;
		} frame;
		uint32_t reason;
	} u;
};

/* `$HOME/.local/share/snailxr/run/spectator.sock`, else
 * `$XDG_RUNTIME_DIR/snailxr/spectator.sock` (same order as the server). */
void sxmr_default_path(char *out, size_t len);

/* Connected socket, or -1 (errno set). */
int sxmr_connect(const char *path);

/* 0 on success, -1 on error. */
int sxmr_send(int sock, const struct sxmr_msg *msg);

/* 1: a message (and *fd_out the fd it carried, or -1); 0: timeout;
 * -1: closed or error. */
int sxmr_recv(int sock, struct sxmr_msg *msg, int *fd_out, int timeout_ms);

const char *sxmr_bye_text(uint32_t reason);

#endif
