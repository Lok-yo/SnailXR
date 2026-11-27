/* snailxr-mirror-probe: checks the OBS mirror without OBS.
 *
 *   snailxr-mirror-probe [--shm|--dmabuf] [--frames N] [socket]
 *
 * Connects like the plugin, receives N frames (releasing each previous one),
 * prints the configuration, the frame rate and, in shared memory mode, the
 * centre pixel of the last frame. Exit status 0 when N frames arrived. */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include "snailxr_mirror.h"

static double now_s(void)
{
	struct timespec t;
	clock_gettime(CLOCK_MONOTONIC, &t);
	return (double)t.tv_sec + (double)t.tv_nsec * 1e-9;
}

static int valid_config(const struct sxmr_config *c)
{
	if (c->slots == 0 || c->slots > SXMR_MAX_SLOTS)
		return 0;
	if (c->width == 0 || c->height == 0 || c->width > 16384 || c->height > 16384)
		return 0;
	uint64_t min_stride = (uint64_t)c->width * 4u;
	uint64_t needed = 0;
	if ((uint64_t)c->stride < min_stride || c->size == 0)
		return 0;
	if (__builtin_mul_overflow((uint64_t)c->stride, (uint64_t)c->height, &needed))
		return 0;
	if ((uint64_t)c->offset > c->size || needed > c->size - (uint64_t)c->offset)
		return 0;
	return 1;
}

int main(int argc, char **argv)
{
	uint32_t caps = SXMR_CAP_DMABUF | SXMR_CAP_SHM;
	int frames = 60;
	char path[512];
	sxmr_default_path(path, sizeof(path));
	for (int i = 1; i < argc; i++) {
		if (strcmp(argv[i], "--shm") == 0)
			caps = SXMR_CAP_SHM;
		else if (strcmp(argv[i], "--dmabuf") == 0)
			caps = SXMR_CAP_DMABUF;
		else if (strcmp(argv[i], "--frames") == 0 && i + 1 < argc)
			frames = atoi(argv[++i]);
		else
			snprintf(path, sizeof(path), "%s", argv[i]);
	}
	int sock = sxmr_connect(path);
	if (sock < 0) {
		perror(path);
		return 2;
	}
	struct sxmr_msg hello = {.type = SXMR_HELLO};
	hello.u.caps = caps;
	if (sxmr_send(sock, &hello) != 0) {
		perror("hello");
		return 2;
	}
	struct sxmr_config config;
	memset(&config, 0, sizeof(config));
	int fds[SXMR_MAX_SLOTS];
	for (int i = 0; i < SXMR_MAX_SLOTS; i++)
		fds[i] = -1;
	int got = 0;
	int held = -1;
	uint32_t held_generation = 0;
	int last = -1;
	double first = 0.0, end = 0.0;
	double deadline = now_s() + 20.0;
	while (got < frames && now_s() < deadline) {
		struct sxmr_msg msg;
		int fd = -1;
		int r = sxmr_recv(sock, &msg, &fd, 200);
		if (r < 0) {
			fprintf(stderr, "connection lost\n");
			return 1;
		}
		if (r == 0)
			continue;
		switch (msg.type) {
		case SXMR_CONFIG:
			if (!valid_config(&msg.u.config)) {
				fprintf(stderr, "invalid config\n");
				goto out_fail;
			}
			config = msg.u.config;
			printf("config %ux%u fourcc=%#x modifier=%#llx stride=%u slots=%u mode=%s fps=%u\n",
			       config.width, config.height, config.drm_fourcc,
			       (unsigned long long)config.modifier, config.stride, config.slots,
			       config.mode == SXMR_MODE_DMABUF ? "dmabuf" : "shm", config.fps);
			break;
		case SXMR_BUFFER:
			if (msg.u.buffer.slot < SXMR_MAX_SLOTS && fd >= 0) {
				if (config.mode == SXMR_MODE_SHM) {
					struct stat st;
					if (fstat(fd, &st) != 0 || st.st_size < 0 ||
					    (uint64_t)st.st_size < config.size) {
						fprintf(stderr, "shm fd smaller than config size\n");
						goto out_fail;
					}
				}
				if (fds[msg.u.buffer.slot] >= 0)
					close(fds[msg.u.buffer.slot]);
				fds[msg.u.buffer.slot] = fd;
				fd = -1;
			}
			break;
		case SXMR_FRAME:
			if (msg.u.frame.slot >= SXMR_MAX_SLOTS) {
				fprintf(stderr, "invalid frame slot %u\n", msg.u.frame.slot);
				goto out_fail;
			}
			if (held >= 0) {
				struct sxmr_msg release = {.type = SXMR_RELEASE};
				release.u.buffer.generation = held_generation;
				release.u.buffer.slot = (uint32_t)held;
				sxmr_send(sock, &release);
			}
			held = (int)msg.u.frame.slot;
			held_generation = msg.u.frame.generation;
			last = held;
			if (got == 0)
				first = now_s();
			end = now_s();
			got++;
			break;
		case SXMR_BYE:
			fprintf(stderr, "bye: %s\n", sxmr_bye_text(msg.u.reason));
			goto out_fail;
		default:
			break;
		}
		if (fd >= 0)
			close(fd);
	}
	if (got > 1)
		printf("frames %d fps %.1f\n", got, (got - 1) / (end - first));
	if (config.mode == SXMR_MODE_SHM && last >= 0 && last < SXMR_MAX_SLOTS && fds[last] >= 0 &&
	    valid_config(&config)) {
		unsigned char *map = mmap(NULL, (size_t)config.size, PROT_READ, MAP_SHARED, fds[last], 0);
		if (map != MAP_FAILED) {
			size_t centre = (size_t)config.offset +
					((size_t)(config.height / 2) * config.stride) +
					(size_t)(config.width / 2) * 4;
			if (centre + 4 <= config.size) {
				printf("centre %u %u %u %u\n", map[centre], map[centre + 1],
				       map[centre + 2], map[centre + 3]);
			}
			munmap(map, (size_t)config.size);
		}
	}
	for (int i = 0; i < SXMR_MAX_SLOTS; i++) {
		if (fds[i] >= 0)
			close(fds[i]);
	}
	close(sock);
	return got >= frames ? 0 : 1;

out_fail:
	for (int i = 0; i < SXMR_MAX_SLOTS; i++) {
		if (fds[i] >= 0)
			close(fds[i]);
	}
	close(sock);
	return 1;
}
