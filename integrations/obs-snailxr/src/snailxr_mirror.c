/* SnailXR OBS mirror protocol, client side. See snailxr_mirror.h. */
#define _GNU_SOURCE
#include "snailxr_mirror.h"

#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static void put32(uint8_t *p, uint32_t v)
{
	p[0] = (uint8_t)v;
	p[1] = (uint8_t)(v >> 8);
	p[2] = (uint8_t)(v >> 16);
	p[3] = (uint8_t)(v >> 24);
}

static uint32_t get32(const uint8_t *p)
{
	return (uint32_t)p[0] | (uint32_t)p[1] << 8 | (uint32_t)p[2] << 16 | (uint32_t)p[3] << 24;
}

static uint64_t get64(const uint8_t *p)
{
	return (uint64_t)get32(p) | (uint64_t)get32(p + 4) << 32;
}

void sxmr_default_path(char *out, size_t len)
{
	const char *home = getenv("HOME");
	const char *runtime = getenv("XDG_RUNTIME_DIR");
	if (home && home[0] == '/')
		snprintf(out, len, "%s/.local/share/snailxr/run/spectator.sock", home);
	else if (runtime && runtime[0] == '/')
		snprintf(out, len, "%s/snailxr/spectator.sock", runtime);
	else if (len)
		out[0] = '\0';
}

int sxmr_connect(const char *path)
{
	struct sockaddr_un addr;
	if (!path || !path[0]) {
		errno = EINVAL;
		return -1;
	}
	size_t path_len = strlen(path);
	if (path_len >= sizeof(addr.sun_path)) {
		errno = ENAMETOOLONG;
		return -1;
	}
	int sock = socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
	if (sock < 0)
		return -1;
	memset(&addr, 0, sizeof(addr));
	addr.sun_family = AF_UNIX;
	memcpy(addr.sun_path, path, path_len + 1);
	if (connect(sock, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
		if (errno != EINPROGRESS) {
			int saved = errno;
			close(sock);
			errno = saved;
			return -1;
		}
		struct pollfd pfd = {.fd = sock, .events = POLLOUT};
		int ready;
		do {
			ready = poll(&pfd, 1, 500);
		} while (ready < 0 && errno == EINTR);
		int err = 0;
		socklen_t err_len = sizeof(err);
		if (ready <= 0 || getsockopt(sock, SOL_SOCKET, SO_ERROR, &err, &err_len) != 0 || err != 0) {
			int saved = err != 0 ? err : (ready < 0 ? errno : ETIMEDOUT);
			close(sock);
			errno = saved;
			return -1;
		}
	}
	return sock;
}

int sxmr_send(int sock, const struct sxmr_msg *msg)
{
	uint8_t b[SXMR_MSG_LEN];
	memset(b, 0, sizeof(b));
	put32(b, SXMR_MAGIC);
	b[4] = msg->type;
	b[5] = SXMR_VERSION;
	switch (msg->type) {
	case SXMR_HELLO:
		put32(b + 8, msg->u.caps);
		break;
	case SXMR_RELEASE:
	case SXMR_BUFFER:
		put32(b + 8, msg->u.buffer.generation);
		put32(b + 12, msg->u.buffer.slot);
		break;
	default:
		errno = EINVAL;
		return -1; /* the client only sends hello and release */
	}
	ssize_t sent;
	do {
		sent = send(sock, b, sizeof(b), MSG_NOSIGNAL | MSG_DONTWAIT);
	} while (sent < 0 && errno == EINTR);
	return sent == (ssize_t)sizeof(b) ? 0 : -1;
}

int sxmr_recv(int sock, struct sxmr_msg *msg, int *fd_out, int timeout_ms)
{
	*fd_out = -1;
	if (timeout_ms != 0) {
		struct pollfd pfd = {.fd = sock, .events = POLLIN};
		int ready;
		do {
			ready = poll(&pfd, 1, timeout_ms);
		} while (ready < 0 && errno == EINTR);
		if (ready == 0)
			return 0;
		if (ready < 0)
			return -1;
	}

	uint8_t b[SXMR_MSG_LEN];
	union {
		struct cmsghdr align;
		char buf[CMSG_SPACE(sizeof(int) * 4)];
	} control;
	struct iovec iov = {.iov_base = b, .iov_len = sizeof(b)};
	struct msghdr mh;
	ssize_t got;
	do {
		memset(&control, 0, sizeof(control));
		memset(&mh, 0, sizeof(mh));
		mh.msg_iov = &iov;
		mh.msg_iovlen = 1;
		mh.msg_control = control.buf;
		mh.msg_controllen = sizeof(control.buf);
		got = recvmsg(sock, &mh, MSG_CMSG_CLOEXEC | MSG_DONTWAIT);
	} while (got < 0 && errno == EINTR);
	if (got < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
		return 0;
	if (got <= 0)
		return -1;
	for (struct cmsghdr *c = CMSG_FIRSTHDR(&mh); c; c = CMSG_NXTHDR(&mh, c)) {
		if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_RIGHTS &&
		    c->cmsg_len >= CMSG_LEN(0)) {
			const unsigned char *data = (const unsigned char *)c + CMSG_LEN(0);
			size_t data_len = c->cmsg_len - CMSG_LEN(0);
			for (size_t off = 0; off + sizeof(int) <= data_len; off += sizeof(int)) {
				int fd_in = -1;
				memcpy(&fd_in, data + off, sizeof(fd_in));
				if (*fd_out < 0)
					*fd_out = fd_in;
				else if (fd_in >= 0)
					close(fd_in);
			}
		}
	}
	if (got != SXMR_MSG_LEN || get32(b) != SXMR_MAGIC || b[5] != SXMR_VERSION ||
	    (mh.msg_flags & (MSG_TRUNC | MSG_CTRUNC))) {
		if (*fd_out >= 0) {
			close(*fd_out);
			*fd_out = -1;
		}
		errno = EPROTO;
		return -1;
	}
	memset(msg, 0, sizeof(*msg));
	msg->type = b[4];
	switch (msg->type) {
	case SXMR_HELLO:
		msg->u.caps = get32(b + 8);
		break;
	case SXMR_CONFIG:
		msg->u.config.generation = get32(b + 8);
		msg->u.config.width = get32(b + 12);
		msg->u.config.height = get32(b + 16);
		msg->u.config.drm_fourcc = get32(b + 20);
		msg->u.config.modifier = get64(b + 24);
		msg->u.config.stride = get32(b + 32);
		msg->u.config.offset = get32(b + 36);
		msg->u.config.size = get64(b + 40);
		msg->u.config.slots = get32(b + 48);
		msg->u.config.mode = get32(b + 52);
		msg->u.config.fps = get32(b + 56);
		break;
	case SXMR_BUFFER:
	case SXMR_RELEASE:
		msg->u.buffer.generation = get32(b + 8);
		msg->u.buffer.slot = get32(b + 12);
		break;
	case SXMR_FRAME:
		msg->u.frame.generation = get32(b + 8);
		msg->u.frame.slot = get32(b + 12);
		msg->u.frame.sequence = get64(b + 16);
		msg->u.frame.pts_ns = get64(b + 24);
		break;
	case SXMR_BYE:
		msg->u.reason = get32(b + 8);
		break;
	default:
		if (*fd_out >= 0) {
			close(*fd_out);
			*fd_out = -1;
		}
		errno = EPROTO;
		return -1;
	}
	return 1;
}

const char *sxmr_bye_text(uint32_t reason)
{
	switch (reason) {
	case SXMR_BYE_BUSY:
		return "another OBS is already connected";
	case SXMR_BYE_MIRROR_OFF:
		return "the mirror is off in SnailXR";
	case SXMR_BYE_SHUTDOWN:
		return "the SnailXR server is stopping";
	case SXMR_BYE_UNSUPPORTED:
		return "no buffer type this OBS can import";
	default:
		return "unknown reason";
	}
}
