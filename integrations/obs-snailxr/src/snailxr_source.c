/* "SnailXR (VR view)" OBS source (RFC-0010 §3.5, ADR-0013, plan STR-6).
 *
 * Shows the stable spectator view of the SnailXR server. Only this source
 * can see it: no window, no PipeWire node, no camera device. A worker
 * thread talks to `spectator.sock`; the graphics thread imports the
 * server's canvases once per configuration (DMA-BUF, zero copy; or shared
 * memory) and always draws the newest frame. A slot is handed back to the
 * server (`Release`) as soon as a newer frame replaces it on screen. */
#define _GNU_SOURCE
#include <obs-module.h>
#include <graphics/graphics.h>
#include <util/platform.h>

#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#include "snailxr_mirror.h"

OBS_DECLARE_MODULE()

MODULE_EXPORT const char *obs_module_description(void)
{
	return "SnailXR VR view: the stable spectator view of a SnailXR headset.";
}

#define RECONNECT_MS 1000

struct pending {
	struct sxmr_config config;
	bool have_config;
	int fds[SXMR_MAX_SLOTS];
	uint32_t buffers;
};

struct snailxr_source {
	obs_source_t *source;
	pthread_t thread;
	bool thread_started;
	int wake_fd;
	atomic_bool stop;

	pthread_mutex_t lock;
	/* Protected by `lock`. */
	char path[512];
	bool path_changed;
	bool reconnect;
	bool dmabuf_failed;
	bool clear_textures;
	struct pending pending; /* setup received, not yet imported */
	int latest_slot;        /* newest frame not yet shown, or -1 */
	uint32_t latest_generation;
	uint32_t release_mask;
	uint32_t release_generation;
	int current_slot;

	/* Graphics thread only. */
	gs_texture_t *textures[SXMR_MAX_SLOTS];
	void *maps[SXMR_MAX_SLOTS];
	size_t map_len;
	struct sxmr_config shown_config;
	bool have_textures;

	atomic_uint width;
	atomic_uint height;
};

static const char *snailxr_get_name(void *unused)
{
	UNUSED_PARAMETER(unused);
	const char *locale = obs_get_locale();
	if (locale && strncmp(locale, "es", 2) == 0)
		return "SnailXR (vista VR)";
	return "SnailXR (VR view)";
}

static void wake_worker(struct snailxr_source *s)
{
	if (s->wake_fd < 0)
		return;
	uint64_t one = 1;
	ssize_t r;
	do {
		r = write(s->wake_fd, &one, sizeof(one));
	} while (r < 0 && errno == EINTR);
}

static void drain_wake(int wake_fd)
{
	if (wake_fd < 0)
		return;
	uint64_t val = 0;
	ssize_t r;
	while ((r = read(wake_fd, &val, sizeof(val))) > 0 || (r < 0 && errno == EINTR)) {
	}
}

static void close_pending(struct pending *p)
{
	for (int i = 0; i < SXMR_MAX_SLOTS; i++) {
		if (p->fds[i] >= 0)
			close(p->fds[i]);
		p->fds[i] = -1;
	}
	p->buffers = 0;
	p->have_config = false;
}

static bool valid_config(const struct sxmr_config *c)
{
	if (c->slots == 0 || c->slots > SXMR_MAX_SLOTS)
		return false;
	if (c->width == 0 || c->height == 0 || c->width > 16384 || c->height > 16384)
		return false;
	if (c->drm_fourcc != SXMR_DRM_FORMAT_ABGR8888)
		return false;
	if (c->mode != SXMR_MODE_DMABUF && c->mode != SXMR_MODE_SHM)
		return false;
	uint64_t min_stride = (uint64_t)c->width * 4u;
	uint64_t needed = 0;
	if ((uint64_t)c->stride < min_stride || c->size == 0)
		return false;
	if (__builtin_mul_overflow((uint64_t)c->stride, (uint64_t)c->height, &needed))
		return false;
	if ((uint64_t)c->offset > c->size || needed > c->size - (uint64_t)c->offset)
		return false;
	return true;
}

static const char *mode_name(uint32_t mode)
{
	if (mode == SXMR_MODE_DMABUF)
		return "DMA-BUF";
	if (mode == SXMR_MODE_SHM)
		return "shared memory";
	return "unknown";
}

static void queue_release(struct snailxr_source *s, int slot, uint32_t generation)
{
	/* Called with `lock` held. */
	if (slot < 0 || slot >= SXMR_MAX_SLOTS)
		return;
	if (s->release_generation != generation)
		s->release_mask = 0;
	s->release_generation = generation;
	s->release_mask |= 1u << (uint32_t)slot;
}

/* ------------------------------------------------------------ worker */

static bool send_releases(struct snailxr_source *s, int sock)
{
	uint32_t mask;
	uint32_t generation;
	pthread_mutex_lock(&s->lock);
	mask = s->release_mask;
	generation = s->release_generation;
	s->release_mask = 0;
	pthread_mutex_unlock(&s->lock);
	for (uint32_t i = 0; i < SXMR_MAX_SLOTS; i++) {
		if (!(mask & (1u << i)))
			continue;
		struct sxmr_msg release = {.type = SXMR_RELEASE};
		release.u.buffer.generation = generation;
		release.u.buffer.slot = i;
		if (sxmr_send(sock, &release) != 0)
			return false;
	}
	return true;
}

static void forget_connection(struct snailxr_source *s)
{
	pthread_mutex_lock(&s->lock);
	close_pending(&s->pending);
	s->latest_slot = -1;
	s->release_mask = 0;
	s->clear_textures = true;
	pthread_mutex_unlock(&s->lock);
}

static void *worker(void *data)
{
	struct snailxr_source *s = data;
	int sock = -1;
	uint64_t next_attempt = 0;
	bool logged_connect_error = false;
	struct pending incoming;
	memset(&incoming, 0, sizeof(incoming));
	for (int i = 0; i < SXMR_MAX_SLOTS; i++)
		incoming.fds[i] = -1;

	while (!atomic_load(&s->stop)) {
		drain_wake(s->wake_fd);
		if (atomic_load(&s->stop))
			break;
		pthread_mutex_lock(&s->lock);
		bool changed = s->path_changed;
		bool reconnect = s->reconnect;
		bool dmabuf_failed = s->dmabuf_failed;
		char path[512];
		memcpy(path, s->path, sizeof(path));
		s->path_changed = false;
		s->reconnect = false;
		pthread_mutex_unlock(&s->lock);
		if (changed)
			logged_connect_error = false;
		if ((changed || reconnect) && sock >= 0) {
			close(sock);
			sock = -1;
			close_pending(&incoming);
			forget_connection(s);
			next_attempt = 0;
		}

		if (sock < 0) {
			uint64_t now = os_gettime_ns();
			if (now >= next_attempt) {
				next_attempt = now + (uint64_t)RECONNECT_MS * 1000000ull;
				sock = sxmr_connect(path);
				if (sock < 0) {
					if (!logged_connect_error && errno != ENOENT &&
					    errno != ECONNREFUSED) {
						blog(LOG_WARNING, "[snailxr] connect %s failed: %s",
						     path, strerror(errno));
						logged_connect_error = true;
					}
				} else {
					logged_connect_error = false;
					struct sxmr_msg hello = {.type = SXMR_HELLO};
					hello.u.caps = dmabuf_failed ? SXMR_CAP_SHM
								     : (SXMR_CAP_DMABUF | SXMR_CAP_SHM);
					if (sxmr_send(sock, &hello) != 0) {
						close(sock);
						sock = -1;
					} else {
						blog(LOG_INFO, "[snailxr] connected to %s (%s)",
						     path, dmabuf_failed ? "SHM fallback" : "DMA-BUF/SHM");
					}
				}
			}
		}

		if (sock >= 0) {
			if (!send_releases(s, sock)) {
				blog(LOG_INFO, "[snailxr] disconnected while releasing frame");
				close(sock);
				sock = -1;
				close_pending(&incoming);
				forget_connection(s);
				continue;
			}
			while (sock >= 0 && !atomic_load(&s->stop)) {
				struct sxmr_msg msg;
				int fd = -1;
				int got = sxmr_recv(sock, &msg, &fd, 0);
				if (got == 0)
					break;
				if (got < 0) {
					blog(LOG_INFO, "[snailxr] disconnected");
					close(sock);
					sock = -1;
					close_pending(&incoming);
					forget_connection(s);
					break;
				}
				switch (msg.type) {
				case SXMR_CONFIG:
					close_pending(&incoming);
					if (!valid_config(&msg.u.config)) {
						blog(LOG_WARNING, "[snailxr] bad configuration");
						break;
					}
					incoming.config = msg.u.config;
					incoming.have_config = true;
					break;
				case SXMR_BUFFER:
					if (!incoming.have_config ||
					    msg.u.buffer.generation != incoming.config.generation ||
					    msg.u.buffer.slot >= incoming.config.slots || fd < 0) {
						break;
					}
					if (incoming.config.mode == SXMR_MODE_SHM) {
						struct stat st;
						if (fstat(fd, &st) != 0 || st.st_size < 0 ||
						    (uint64_t)st.st_size < incoming.config.size) {
							blog(LOG_WARNING,
							     "[snailxr] SHM buffer smaller than config");
							break;
						}
					}
					if (incoming.fds[msg.u.buffer.slot] >= 0)
						close(incoming.fds[msg.u.buffer.slot]);
					else
						incoming.buffers++;
					incoming.fds[msg.u.buffer.slot] = fd;
					fd = -1;
					if (incoming.buffers == incoming.config.slots) {
						/* Complete: hand it to the graphics thread. */
						pthread_mutex_lock(&s->lock);
						close_pending(&s->pending);
						s->pending = incoming;
						s->latest_slot = -1;
						pthread_mutex_unlock(&s->lock);
						for (int i = 0; i < SXMR_MAX_SLOTS; i++)
							incoming.fds[i] = -1;
						incoming.buffers = 0;
						incoming.have_config = false;
					}
					break;
				case SXMR_FRAME: {
					if (msg.u.frame.slot >= SXMR_MAX_SLOTS)
						break;
					pthread_mutex_lock(&s->lock);
					if (s->latest_slot >= 0 &&
					    s->latest_slot != (int)msg.u.frame.slot) {
						/* Never shown: give it back right away. */
						queue_release(s, s->latest_slot, s->latest_generation);
					}
					s->latest_slot = (int)msg.u.frame.slot;
					s->latest_generation = msg.u.frame.generation;
					pthread_mutex_unlock(&s->lock);
					break;
				}
				case SXMR_BYE:
					blog(LOG_INFO, "[snailxr] server said goodbye: %s",
					     sxmr_bye_text(msg.u.reason));
					close(sock);
					sock = -1;
					close_pending(&incoming);
					forget_connection(s);
					next_attempt = os_gettime_ns() +
						       2ull * RECONNECT_MS * 1000000ull;
					break;
				default:
					break;
				}
				if (fd >= 0)
					close(fd);
			}
			if (sock >= 0 && !send_releases(s, sock)) {
				close(sock);
				sock = -1;
				close_pending(&incoming);
				forget_connection(s);
				continue;
			}
		}

		if (atomic_load(&s->stop))
			break;
		struct pollfd pfds[2];
		nfds_t npfds = 0;
		if (s->wake_fd >= 0)
			pfds[npfds++] = (struct pollfd){.fd = s->wake_fd, .events = POLLIN};
		if (sock >= 0)
			pfds[npfds++] = (struct pollfd){.fd = sock, .events = POLLIN};
		int wait_ms = 500;
		if (sock < 0) {
			uint64_t now = os_gettime_ns();
			if (now >= next_attempt)
				wait_ms = 0;
			else {
				uint64_t rem_ms = (next_attempt - now + 999999ull) / 1000000ull;
				wait_ms = rem_ms > 500 ? 500 : (int)rem_ms;
			}
		}
		if (npfds > 0 && wait_ms > 0) {
			int r;
			do {
				r = poll(pfds, npfds, wait_ms);
			} while (r < 0 && errno == EINTR);
		}
	}
	if (sock >= 0)
		close(sock);
	close_pending(&incoming);
	return NULL;
}

/* ------------------------------------------------------------ graphics */

static void destroy_textures(struct snailxr_source *s)
{
	for (int i = 0; i < SXMR_MAX_SLOTS; i++) {
		if (s->textures[i])
			gs_texture_destroy(s->textures[i]);
		s->textures[i] = NULL;
		if (s->maps[i] && s->maps[i] != MAP_FAILED)
			munmap(s->maps[i], s->map_len);
		s->maps[i] = NULL;
	}
	s->map_len = 0;
	pthread_mutex_lock(&s->lock);
	s->have_textures = false;
	s->current_slot = -1;
	pthread_mutex_unlock(&s->lock);
}

/* Imports a complete setup (graphics context active). Takes the fds. */
static bool import_setup(struct snailxr_source *s, struct pending *p)
{
	destroy_textures(s);
	const struct sxmr_config *c = &p->config;
	if (!valid_config(c)) {
		close_pending(p);
		return false;
	}
	bool ok = true;
	for (uint32_t i = 0; i < c->slots && ok; i++) {
		if (c->mode == SXMR_MODE_DMABUF) {
			int fd = p->fds[i];
			uint32_t stride = c->stride;
			uint32_t offset = c->offset;
			uint64_t modifier = c->modifier;
			s->textures[i] = gs_texture_create_from_dmabuf(c->width, c->height, c->drm_fourcc, GS_RGBA,
								       1, &fd, &stride, &offset, &modifier);
		} else if (c->mode == SXMR_MODE_SHM) {
			s->map_len = (size_t)c->size;
			s->maps[i] = mmap(NULL, s->map_len, PROT_READ, MAP_SHARED, p->fds[i], 0);
			if (s->maps[i] != MAP_FAILED)
				s->textures[i] = gs_texture_create(c->width, c->height, GS_RGBA, 1, NULL, GS_DYNAMIC);
		} else {
			ok = false;
		}
		ok = ok && s->textures[i] != NULL;
	}
	close_pending(p);
	if (!ok) {
		blog(LOG_WARNING, "[snailxr] could not import the %s buffers", mode_name(c->mode));
		destroy_textures(s);
		return false;
	}
	s->shown_config = *c;
	pthread_mutex_lock(&s->lock);
	s->have_textures = true;
	s->current_slot = -1;
	pthread_mutex_unlock(&s->lock);
	atomic_store(&s->width, c->width);
	atomic_store(&s->height, c->height);
	blog(LOG_INFO, "[snailxr] %ux%u, %u buffers (%s)", c->width, c->height, c->slots,
	     mode_name(c->mode));
	return true;
}

static void snailxr_render(void *data, gs_effect_t *unused)
{
	UNUSED_PARAMETER(unused);
	struct snailxr_source *s = data;
	struct pending setup;
	bool new_setup = false;
	bool clear_textures = false;
	int show = -1;
	bool release_queued = false;

	pthread_mutex_lock(&s->lock);
	clear_textures = s->clear_textures;
	s->clear_textures = false;
	if (s->pending.have_config && s->pending.buffers == s->pending.config.slots) {
		setup = s->pending;
		for (int i = 0; i < SXMR_MAX_SLOTS; i++)
			s->pending.fds[i] = -1;
		s->pending.buffers = 0;
		s->pending.have_config = false;
		new_setup = true;
	}
	pthread_mutex_unlock(&s->lock);
	if (clear_textures && !new_setup)
		destroy_textures(s);
	if (new_setup && !import_setup(s, &setup)) {
		if (setup.config.mode == SXMR_MODE_DMABUF) {
			pthread_mutex_lock(&s->lock);
			s->dmabuf_failed = true;
			s->reconnect = true;
			pthread_mutex_unlock(&s->lock);
			wake_worker(s);
		}
		return;
	}
	if (!s->have_textures)
		return;

	pthread_mutex_lock(&s->lock);
	if (s->latest_slot >= 0 && s->latest_generation == s->shown_config.generation) {
		if ((uint32_t)s->latest_slot < s->shown_config.slots) {
			show = s->latest_slot;
			s->latest_slot = -1;
			if (s->current_slot >= 0 && s->current_slot != show) {
				queue_release(s, s->current_slot, s->shown_config.generation);
				release_queued = true;
			}
			s->current_slot = show;
		} else {
			s->latest_slot = -1;
		}
	}
	int draw_slot = s->current_slot;
	pthread_mutex_unlock(&s->lock);
	if (release_queued)
		wake_worker(s);
	if (show >= 0 && s->shown_config.mode == SXMR_MODE_SHM) {
		const uint8_t *src = (const uint8_t *)s->maps[show] + s->shown_config.offset;
		gs_texture_set_image(s->textures[show], src, s->shown_config.stride, false);
	}
	if (draw_slot < 0 || (uint32_t)draw_slot >= s->shown_config.slots)
		return;

	gs_texture_t *texture = s->textures[draw_slot];
	gs_effect_t *effect = obs_get_base_effect(OBS_EFFECT_DEFAULT);
	gs_eparam_t *image = gs_effect_get_param_by_name(effect, "image");
	gs_effect_set_texture(image, texture);
	while (gs_effect_loop(effect, "Draw"))
		gs_draw_sprite(texture, 0, s->shown_config.width, s->shown_config.height);
}

static void snailxr_hide(void *data)
{
	struct snailxr_source *s = data;
	bool release_queued = false;
	pthread_mutex_lock(&s->lock);
	if (s->have_textures && s->current_slot >= 0) {
		queue_release(s, s->current_slot, s->shown_config.generation);
		s->current_slot = -1;
		release_queued = true;
	}
	if (s->latest_slot >= 0) {
		queue_release(s, s->latest_slot, s->latest_generation);
		s->latest_slot = -1;
		release_queued = true;
	}
	pthread_mutex_unlock(&s->lock);
	if (release_queued)
		wake_worker(s);
}

/* ------------------------------------------------------------ source */

static void snailxr_update(void *data, obs_data_t *settings)
{
	struct snailxr_source *s = data;
	const char *path = obs_data_get_string(settings, "socket");
	char fallback[512];
	if (!path || !*path) {
		sxmr_default_path(fallback, sizeof(fallback));
		path = fallback;
	}
	bool changed = false;
	pthread_mutex_lock(&s->lock);
	if (strncmp(s->path, path, sizeof(s->path)) != 0) {
		snprintf(s->path, sizeof(s->path), "%s", path);
		s->path_changed = true;
		s->dmabuf_failed = false;
		changed = true;
	}
	pthread_mutex_unlock(&s->lock);
	if (changed)
		wake_worker(s);
}

static void *snailxr_create(obs_data_t *settings, obs_source_t *source)
{
	struct snailxr_source *s = bzalloc(sizeof(*s));
	s->source = source;
	s->wake_fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
	s->current_slot = -1;
	s->latest_slot = -1;
	for (int i = 0; i < SXMR_MAX_SLOTS; i++)
		s->pending.fds[i] = -1;
	pthread_mutex_init(&s->lock, NULL);
	atomic_store(&s->width, 1920u);
	atomic_store(&s->height, 1080u);
	snailxr_update(s, settings);
	if (pthread_create(&s->thread, NULL, worker, s) == 0)
		s->thread_started = true;
	return s;
}

static void snailxr_destroy(void *data)
{
	struct snailxr_source *s = data;
	atomic_store(&s->stop, true);
	wake_worker(s);
	if (s->thread_started)
		pthread_join(s->thread, NULL);
	if (s->wake_fd >= 0) {
		close(s->wake_fd);
		s->wake_fd = -1;
	}
	obs_enter_graphics();
	destroy_textures(s);
	obs_leave_graphics();
	close_pending(&s->pending);
	pthread_mutex_destroy(&s->lock);
	bfree(s);
}

static uint32_t snailxr_width(void *data)
{
	struct snailxr_source *s = data;
	return atomic_load(&s->width);
}

static uint32_t snailxr_height(void *data)
{
	struct snailxr_source *s = data;
	return atomic_load(&s->height);
}

static void snailxr_defaults(obs_data_t *settings)
{
	char path[512];
	sxmr_default_path(path, sizeof(path));
	obs_data_set_default_string(settings, "socket", path);
}

static obs_properties_t *snailxr_properties(void *unused)
{
	UNUSED_PARAMETER(unused);
	obs_properties_t *props = obs_properties_create();
	obs_properties_add_text(props, "socket", "SnailXR socket (spectator.sock)", OBS_TEXT_DEFAULT);
	obs_properties_add_text(props, "help",
				"Turn on «OBS mirror» in the SnailXR menu (Streamers bubble). "
				"The image appears here while a game runs.",
				OBS_TEXT_INFO);
	return props;
}

static struct obs_source_info snailxr_source_info = {
	.id = "snailxr_vr_view",
	.type = OBS_SOURCE_TYPE_INPUT,
	.output_flags = OBS_SOURCE_VIDEO | OBS_SOURCE_CUSTOM_DRAW | OBS_SOURCE_DO_NOT_DUPLICATE,
	.get_name = snailxr_get_name,
	.create = snailxr_create,
	.destroy = snailxr_destroy,
	.update = snailxr_update,
	.hide = snailxr_hide,
	.get_defaults = snailxr_defaults,
	.get_properties = snailxr_properties,
	.get_width = snailxr_width,
	.get_height = snailxr_height,
	.video_render = snailxr_render,
	.icon_type = OBS_ICON_TYPE_GAME_CAPTURE,
};

bool obs_module_load(void)
{
	obs_register_source(&snailxr_source_info);
	blog(LOG_INFO, "[snailxr] SnailXR VR view source loaded");
	return true;
}
