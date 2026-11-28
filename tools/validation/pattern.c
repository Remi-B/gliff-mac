// Run only on the named temporary Wayland output. A layer surface with an
// explicit wl_output and no keyboard focus never opens on the active desktop.
#define _POSIX_C_SOURCE 200809L
#include <cairo/cairo.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>
#include <wayland-client.h>
#include "layer-shell.h"

static struct wl_compositor *compositor;
static struct wl_shm *shm;
static struct zwlr_layer_shell_v1 *shell;
static struct wl_output *output;
static const char *output_name;
static int width, height;
static bool configured, closed;

static void name(void *data, struct wl_output *candidate, const char *value) {
    (void)data;
    if (strcmp(value, output_name) == 0) output = candidate;
}
static void geometry(void *data, struct wl_output *o, int32_t x, int32_t y,
                     int32_t physical_width, int32_t physical_height, int32_t subpixel,
                     const char *make, const char *model, int32_t transform) {
    (void)data; (void)o; (void)x; (void)y; (void)physical_width; (void)physical_height;
    (void)subpixel; (void)make; (void)model; (void)transform;
}
static void mode(void *data, struct wl_output *o, uint32_t flags, int32_t w, int32_t h, int32_t hz) {
    (void)data; (void)o; (void)flags; (void)w; (void)h; (void)hz;
}
static void done(void *data, struct wl_output *o) { (void)data; (void)o; }
static void scale(void *data, struct wl_output *o, int32_t factor) { (void)data; (void)o; (void)factor; }
static void description(void *data, struct wl_output *o, const char *text) { (void)data; (void)o; (void)text; }
static const struct wl_output_listener output_events = {
    geometry, mode, done, scale, name, description
};

static void global(void *data, struct wl_registry *registry, uint32_t id,
                   const char *interface, uint32_t version) {
    (void)data;
    if (!strcmp(interface, wl_compositor_interface.name))
        compositor = wl_registry_bind(registry, id, &wl_compositor_interface, 4);
    else if (!strcmp(interface, wl_shm_interface.name))
        shm = wl_registry_bind(registry, id, &wl_shm_interface, 1);
    else if (!strcmp(interface, zwlr_layer_shell_v1_interface.name))
        shell = wl_registry_bind(registry, id, &zwlr_layer_shell_v1_interface, 1);
    else if (!strcmp(interface, wl_output_interface.name) && version >= 4) {
        struct wl_output *candidate = wl_registry_bind(registry, id, &wl_output_interface, 4);
        wl_output_add_listener(candidate, &output_events, NULL);
    }
}
static void removed(void *data, struct wl_registry *registry, uint32_t id) {
    (void)data; (void)registry; (void)id;
}
static const struct wl_registry_listener registry_events = { global, removed };

static void configure(void *data, struct zwlr_layer_surface_v1 *layer, uint32_t serial,
                      uint32_t w, uint32_t h) {
    (void)data;
    if (w != (uint32_t)width || h != (uint32_t)height) {
        fprintf(stderr, "Unexpected layer size %ux%u\n", w, h);
        exit(1);
    }
    zwlr_layer_surface_v1_ack_configure(layer, serial);
    configured = true;
}
static void close_layer(void *data, struct zwlr_layer_surface_v1 *layer) {
    (void)data; (void)layer;
    closed = true;
}
static const struct zwlr_layer_surface_v1_listener layer_events = { configure, close_layer };

struct image {
    struct wl_buffer *buffer;
    cairo_surface_t *pixels;
    bool busy;
};
static void release(void *data, struct wl_buffer *buffer) {
    (void)buffer;
    ((struct image *)data)->busy = false;
}
static const struct wl_buffer_listener buffer_events = { release };

static void allocate(struct image *image) {
    int size = width * height * 4;
    FILE *file = tmpfile();
    if (!file || ftruncate(fileno(file), size) != 0) exit(1);
    unsigned char *pixels = mmap(NULL, size, PROT_READ | PROT_WRITE, MAP_SHARED, fileno(file), 0);
    if (pixels == MAP_FAILED) exit(1);
    struct wl_shm_pool *pool = wl_shm_create_pool(shm, fileno(file), size);
    image->buffer = wl_shm_pool_create_buffer(pool, 0, width, height, width * 4, WL_SHM_FORMAT_XRGB8888);
    wl_shm_pool_destroy(pool);
    fclose(file);
    image->pixels = cairo_image_surface_create_for_data(pixels, CAIRO_FORMAT_RGB24, width, height, width * 4);
    wl_buffer_add_listener(image->buffer, &buffer_events, image);
}

static void paint(struct image *image, unsigned offset) {
    cairo_t *cr = cairo_create(image->pixels);
    cairo_set_source_rgb(cr, .09, .10, .12);
    cairo_paint(cr);
    cairo_select_font_face(cr, "monospace", CAIRO_FONT_SLANT_NORMAL, CAIRO_FONT_WEIGHT_NORMAL);
    for (int y = -(int)(offset % 64); y < height * 3 / 4; y += 16) {
        cairo_set_font_size(cr, 10 + ((y + (int)offset) / 16 & 3) * 2);
        for (int x = 8; x < width; x += 310) {
            cairo_set_source_rgb(cr, .93, .93, .93);
            cairo_move_to(cr, x, y + 14);
            cairo_show_text(cr, "Gliff  iIlL1 | 0123456789 :/= MmWw");
        }
    }
    cairo_set_antialias(cr, CAIRO_ANTIALIAS_NONE);
    for (int x = 0; x < width; ++x) {
        bool first = (x / (1 + x * 4 / width)) % 2 == 0;
        cairo_set_source_rgb(cr, first ? .92 : .04, first ? .12 : .74, first ? .14 : .85);
        cairo_rectangle(cr, x, height * 3 / 4, 1, height - height * 3 / 4);
        cairo_fill(cr);
    }
    cairo_destroy(cr);
    cairo_surface_flush(image->pixels);
}

int main(int argc, char **argv) {
    if (argc != 5) return 2;
    output_name = argv[1];
    width = atoi(argv[2]);
    height = atoi(argv[3]);
    const char *png = argv[4];
    bool scroll = !strcmp(png, "-");
    if (strncmp(output_name, "GLIFF-VALIDATE-", 15) || width <= 0 || width > 3840 ||
        height <= 0 || height > 2160) return 2;
    struct wl_display *display = wl_display_connect(NULL);
    if (!display) return 1;
    struct wl_registry *registry = wl_display_get_registry(display);
    wl_registry_add_listener(registry, &registry_events, NULL);
    if (wl_display_roundtrip(display) < 0 || wl_display_roundtrip(display) < 0 ||
        !output || !compositor || !shm || !shell) return 1;

    struct wl_surface *surface = wl_compositor_create_surface(compositor);
    struct zwlr_layer_surface_v1 *layer = zwlr_layer_shell_v1_get_layer_surface(
        shell, surface, output, ZWLR_LAYER_SHELL_V1_LAYER_OVERLAY, "gliff-validation");
    zwlr_layer_surface_v1_add_listener(layer, &layer_events, NULL);
    zwlr_layer_surface_v1_set_size(layer, width, height);
    zwlr_layer_surface_v1_set_exclusive_zone(layer, -1);
    wl_surface_commit(surface);
    if (wl_display_roundtrip(display) < 0 || !configured || closed) return 1;
    struct image images[2] = {0};
    allocate(&images[0]);
    if (scroll) allocate(&images[1]);

    unsigned offset = 0;
    struct pollfd fd = { .fd = wl_display_get_fd(display), .events = POLLIN };
    while (!closed) {
        struct image *image = images[0].busy ? &images[1] : &images[0];
        if ((!offset || scroll) && image->buffer && !image->busy) {
            paint(image, offset);
            wl_surface_attach(surface, image->buffer, 0, 0);
            wl_surface_damage_buffer(surface, 0, 0, width, height);
            wl_surface_commit(surface);
            image->busy = true;
            if (offset == 0) {
                if (wl_display_roundtrip(display) < 0 || closed) return 1;
                if (!scroll && cairo_surface_write_to_png(image->pixels, png) != CAIRO_STATUS_SUCCESS) return 1;
                puts("ready");
                fflush(stdout);
            }
            offset += 3;
        }
        if (wl_display_flush(display) < 0) return 1;
        if (scroll) {
            struct timespec interval = { .tv_nsec = 33000000 };
            nanosleep(&interval, NULL);
        }
        int ready = poll(&fd, 1, scroll ? 0 : -1);
        if (ready < 0 || (ready > 0 && wl_display_dispatch(display) < 0)) return 1;
    }
    wl_display_disconnect(display);
    return 0;
}
