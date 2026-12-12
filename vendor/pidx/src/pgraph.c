#define _POSIX_C_SOURCE 200809L
#define _FILE_OFFSET_BITS 64
#include "pgraph.h"
#include "common.h"

#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <unistd.h>

#define PG_MAGIC "PGRH"
#define PG_VERSION 1u

/* -------------------------------------------------------------- builder */

typedef struct {
    uint32_t src, dst;
    float w;
} edge_t;

struct pgraph_builder {
    uint32_t n_nodes;
    int with_weights;
    edge_t *edges;
    uint32_t n_edges, cap_edges;
};

static int edge_cmp(const void *a, const void *b) {
    const edge_t *x = (const edge_t *)a;
    const edge_t *y = (const edge_t *)b;
    if (x->src != y->src)
        return x->src < y->src ? -1 : 1;
    if (x->dst != y->dst)
        return x->dst < y->dst ? -1 : 1;
    return 0;
}

pgraph_builder *pgraph_builder_new(uint32_t n_nodes, int with_weights) {
    pgraph_builder *b = (pgraph_builder *)calloc(1, sizeof *b);
    if (!b)
        return NULL;
    b->n_nodes = n_nodes;
    b->with_weights = with_weights ? 1 : 0;
    return b;
}

int pgraph_builder_add_edge(pgraph_builder *b, uint32_t src, uint32_t dst,
                            float weight) {
    if (!b || src >= b->n_nodes || dst >= b->n_nodes)
        return PGRAPH_ERR_ARG;
    if (b->n_edges == b->cap_edges) {
        uint32_t ncap = b->cap_edges ? b->cap_edges * 2 : 1024;
        edge_t *p = (edge_t *)realloc(b->edges, ncap * sizeof *p);
        if (!p)
            return PGRAPH_ERR_NOMEM;
        b->edges = p;
        b->cap_edges = ncap;
    }
    b->edges[b->n_edges].src = src;
    b->edges[b->n_edges].dst = dst;
    b->edges[b->n_edges].w = weight;
    b->n_edges++;
    return PGRAPH_OK;
}

static int write_u32_array(px_writer_t *w, const uint32_t *data, size_t n) {
    uint8_t buf[8192];
    size_t done = 0;
    while (done < n) {
        size_t chunk = n - done;
        if (chunk > sizeof buf / 4)
            chunk = sizeof buf / 4;
        for (size_t i = 0; i < chunk; i++)
            px_put_u32le(buf + i * 4, data[done + i]);
        if (px_writer_write(w, buf, chunk * 4) != 0)
            return -1;
        done += chunk;
    }
    return 0;
}

static int write_f32_array(px_writer_t *w, const float *data, size_t n) {
    uint8_t buf[8192];
    size_t done = 0;
    while (done < n) {
        size_t chunk = n - done;
        if (chunk > sizeof buf / 4)
            chunk = sizeof buf / 4;
        for (size_t i = 0; i < chunk; i++) {
            uint32_t u;
            memcpy(&u, &data[done + i], 4);
            px_put_u32le(buf + i * 4, u);
        }
        if (px_writer_write(w, buf, chunk * 4) != 0)
            return -1;
        done += chunk;
    }
    return 0;
}

static int write_u64_array(px_writer_t *w, const uint64_t *data, size_t n) {
    uint8_t buf[8192];
    size_t done = 0;
    while (done < n) {
        size_t chunk = n - done;
        if (chunk > sizeof buf / 8)
            chunk = sizeof buf / 8;
        for (size_t i = 0; i < chunk; i++)
            px_put_u64le(buf + i * 8, data[done + i]);
        if (px_writer_write(w, buf, chunk * 8) != 0)
            return -1;
        done += chunk;
    }
    return 0;
}

int pgraph_builder_finish(pgraph_builder *b, const char *path) {
    if (!b || !path)
        return PGRAPH_ERR_ARG;
    int rc = PGRAPH_ERR_IO;
    px_writer_t w;
    int w_live = 0;
    edge_t *edges = NULL;
    uint64_t *off = NULL, *ioff = NULL;
    uint32_t *dsts = NULL, *srcs = NULL;
    float *ws = NULL, *iws = NULL;
    uint32_t *cursor = NULL;

    if (b->n_edges > 1)
        qsort(b->edges, b->n_edges, sizeof *b->edges, edge_cmp);
    /* dedup by (src,dst), max weight */
    uint32_t n_unique = 0;
    for (uint32_t i = 0; i < b->n_edges; i++) {
        if (n_unique && b->edges[n_unique - 1].src == b->edges[i].src &&
            b->edges[n_unique - 1].dst == b->edges[i].dst) {
            if (b->edges[i].w > b->edges[n_unique - 1].w)
                b->edges[n_unique - 1].w = b->edges[i].w;
            continue;
        }
        b->edges[n_unique++] = b->edges[i];
    }
    edges = b->edges;
    uint32_t n_nodes = b->n_nodes;
    off = (uint64_t *)calloc((size_t)n_nodes + 1, sizeof(uint64_t));
    ioff = (uint64_t *)calloc((size_t)n_nodes + 1, sizeof(uint64_t));
    dsts = (uint32_t *)malloc((n_unique ? n_unique : 1) * sizeof(uint32_t));
    srcs = (uint32_t *)malloc((n_unique ? n_unique : 1) * sizeof(uint32_t));
    cursor = (uint32_t *)calloc(n_nodes ? n_nodes : 1, sizeof(uint32_t));
    if (b->with_weights) {
        ws = (float *)malloc((n_unique ? n_unique : 1) * sizeof(float));
        iws = (float *)malloc((n_unique ? n_unique : 1) * sizeof(float));
    }
    if (!off || !ioff || !dsts || !srcs || !cursor || (b->with_weights && (!ws || !iws)))
        goto done;
    for (uint32_t i = 0; i < n_unique; i++) {
        off[edges[i].src + 1]++;
        ioff[edges[i].dst + 1]++;
        dsts[i] = edges[i].dst;
        if (ws)
            ws[i] = edges[i].w;
    }
    for (uint32_t i = 0; i < n_nodes; i++) {
        off[i + 1] += off[i];
        ioff[i + 1] += ioff[i];
    }
    /* scatter CSC: edges sorted by src, so in-lists end up src-ascending */
    for (uint32_t i = 0; i < n_nodes; i++)
        cursor[i] = (uint32_t)ioff[i];
    /* cursor tracks current write index per dst using 64-bit offsets cast */
    for (uint32_t i = 0; i < n_unique; i++) {
        uint32_t dst = edges[i].dst;
        uint64_t pos = (uint64_t)cursor[dst];
        /* cursor initialized from ioff, but ioff is u64 prefix; maintain
         * a running u64 position via a separate array would be cleaner —
         * here cursor values stay within u32 for graphs < 4G edges. */
        srcs[pos] = edges[i].src;
        if (iws)
            iws[pos] = edges[i].w;
        cursor[dst]++;
    }

    if (px_writer_init(&w, path) != 0)
        goto done;
    w_live = 1;
    px_section_t secs[6];
    uint32_t n_secs = 0;
    const char *names[6] = {"OFFS", "EDGE", "WGHT", "IOFF", "IEDG", "IWGT"};
    uint64_t lens[6];
    lens[0] = (uint64_t)(n_nodes + 1) * 8;
    lens[1] = (uint64_t)n_unique * 4;
    lens[2] = b->with_weights ? (uint64_t)n_unique * 4 : 0;
    lens[3] = (uint64_t)(n_nodes + 1) * 8;
    lens[4] = (uint64_t)n_unique * 4;
    lens[5] = b->with_weights ? (uint64_t)n_unique * 4 : 0;
    uint32_t count = b->with_weights ? 6u : 4u;
    /* when unweighted, IEDG is index 4 in a 4-section file; map carefully:
     * sections order: OFFS, EDGE, [WGHT], IOFF, IEDG, [IWGT] */
    {
        const char *order[6];
        uint32_t oi = 0;
        order[oi++] = "OFFS";
        order[oi++] = "EDGE";
        if (b->with_weights)
            order[oi++] = "WGHT";
        order[oi++] = "IOFF";
        order[oi++] = "IEDG";
        if (b->with_weights)
            order[oi++] = "IWGT";
        (void)names;
        (void)count;
        for (uint32_t si = 0; si < oi; si++) {
            if (px_writer_align8(&w) != 0)
                goto done;
            secs[n_secs].offset = px_writer_tell(&w);
            memcpy(secs[n_secs].fourcc, order[si], 4);
            int wtrc = 0;
            if (strcmp(order[si], "OFFS") == 0) {
                secs[n_secs].len = lens[0];
                wtrc = write_u64_array(&w, off, (size_t)n_nodes + 1);
            } else if (strcmp(order[si], "EDGE") == 0) {
                secs[n_secs].len = lens[1];
                wtrc = write_u32_array(&w, dsts, n_unique);
            } else if (strcmp(order[si], "WGHT") == 0) {
                secs[n_secs].len = lens[2];
                wtrc = write_f32_array(&w, ws, n_unique);
            } else if (strcmp(order[si], "IOFF") == 0) {
                secs[n_secs].len = lens[3];
                wtrc = write_u64_array(&w, ioff, (size_t)n_nodes + 1);
            } else if (strcmp(order[si], "IEDG") == 0) {
                secs[n_secs].len = lens[4];
                wtrc = write_u32_array(&w, srcs, n_unique);
            } else {
                secs[n_secs].len = lens[5];
                wtrc = write_f32_array(&w, iws, n_unique);
            }
            if (wtrc != 0)
                goto done;
            n_secs++;
        }
    }
    if (px_writer_align8(&w) != 0)
        goto done;
    {
        px_header_t hdr;
        memset(&hdr, 0, sizeof hdr);
        memcpy(hdr.magic, PG_MAGIC, 4);
        hdr.version = PG_VERSION;
        hdr.flags = b->with_weights ? PGRAPH_HAS_WEIGHTS : 0;
        hdr.section_count = (uint16_t)n_secs;
        hdr.header_len = PX_HEADER_LEN;
        hdr.field_a = n_nodes;
        hdr.field_b = n_unique;
        if (px_writer_finish(&w, &hdr, secs, n_secs) == 0)
            rc = PGRAPH_OK;
        w_live = 0;
    }

done:
    if (w_live && w.fp)
        fclose(w.fp);
    free(off);
    free(ioff);
    free(dsts);
    free(srcs);
    free(cursor);
    free(ws);
    free(iws);
    pgraph_builder_free(b);
    return rc;
}

void pgraph_builder_free(pgraph_builder *b) {
    if (!b)
        return;
    free(b->edges);
    free(b);
}

/* ---------------------------------------------------------------- reader */

struct pgraph_reader {
    const uint8_t *base;
    size_t map_len;
    int fd;
    px_section_t secs[PX_MAX_SECTIONS];
    uint32_t n_secs;
    uint32_t n_nodes;
    uint64_t n_edges;
    int has_weights;
};

static const px_section_t *g_section(const pgraph_reader *g,
                                     const char *fourcc) {
    for (uint32_t i = 0; i < g->n_secs; i++)
        if (memcmp(g->secs[i].fourcc, fourcc, 4) == 0)
            return &g->secs[i];
    return NULL;
}

pgraph_reader *pgraph_open(const char *path, uint32_t flags, int *err) {
    int local_err = PGRAPH_OK;
    pgraph_reader *g = NULL;
    if (!path) {
        local_err = PGRAPH_ERR_ARG;
        goto done;
    }
    g = (pgraph_reader *)calloc(1, sizeof *g);
    if (!g) {
        local_err = PGRAPH_ERR_NOMEM;
        goto done;
    }
    g->fd = open(path, O_RDONLY);
    if (g->fd < 0) {
        local_err = PGRAPH_ERR_IO;
        goto done;
    }
    {
        struct stat st;
        if (fstat(g->fd, &st) != 0 ||
            st.st_size < (off_t)(PX_HEADER_LEN + 4)) {
            local_err = PGRAPH_ERR_FORMAT;
            goto done;
        }
        g->map_len = (size_t)st.st_size;
    }
    {
        void *map = mmap(NULL, g->map_len, PROT_READ, MAP_PRIVATE, g->fd, 0);
        if (map == MAP_FAILED) {
            local_err = PGRAPH_ERR_IO;
            goto done;
        }
        g->base = (const uint8_t *)map;
    }
    {
        px_header_t hdr;
        if (px_header_unpack(&hdr, g->base, g->map_len, PG_MAGIC) != 0 ||
            hdr.version != PG_VERSION || hdr.header_len != PX_HEADER_LEN ||
            hdr.section_count == 0 || hdr.section_count > PX_MAX_SECTIONS ||
            hdr.total_len + 4 != g->map_len ||
            hdr.dir_offset > hdr.total_len ||
            hdr.dir_offset + (uint64_t)hdr.section_count * PX_DIR_ENTRY_LEN >
                hdr.total_len) {
            local_err = PGRAPH_ERR_FORMAT;
            goto done;
        }
        g->n_secs = hdr.section_count;
        g->n_nodes = (uint32_t)hdr.field_a;
        g->n_edges = hdr.field_b;
        g->has_weights = (hdr.flags & PGRAPH_HAS_WEIGHTS) != 0;
        for (uint32_t i = 0; i < g->n_secs; i++) {
            const uint8_t *ent = g->base + hdr.dir_offset +
                                 (uint64_t)i * PX_DIR_ENTRY_LEN;
            memcpy(g->secs[i].fourcc, ent, 4);
            g->secs[i].offset = px_get_u64le(ent + 4);
            g->secs[i].len = px_get_u64le(ent + 12);
            if (g->secs[i].offset > hdr.total_len ||
                g->secs[i].offset + g->secs[i].len > hdr.total_len) {
                local_err = PGRAPH_ERR_FORMAT;
                goto done;
            }
        }
        if (!(flags & PGRAPH_OPEN_FAST)) {
            uint32_t stored = px_get_u32le(g->base + hdr.total_len);
            uint32_t computed = px_crc32c(g->base, (size_t)hdr.total_len, 0);
            if (stored != computed) {
                local_err = PGRAPH_ERR_CRC;
                goto done;
            }
        }
    }
    if (err)
        *err = PGRAPH_OK;
    return g;

done:
    if (err)
        *err = local_err;
    if (g) {
        if (g->base)
            munmap((void *)g->base, g->map_len);
        if (g->fd >= 0)
            close(g->fd);
        free(g);
    }
    return NULL;
}

void pgraph_close(pgraph_reader *g) {
    if (!g)
        return;
    if (g->base)
        munmap((void *)g->base, g->map_len);
    if (g->fd >= 0)
        close(g->fd);
    free(g);
}

uint32_t pgraph_node_count(const pgraph_reader *g) {
    return g ? g->n_nodes : 0;
}
uint64_t pgraph_edge_count(const pgraph_reader *g) {
    return g ? g->n_edges : 0;
}

static int g_neighbors(const pgraph_reader *g, uint32_t node,
                       const char *off_cc, const char *edge_cc, int weighted,
                       const uint32_t **out_values, uint32_t *n,
                       const float **weights, const char *w_cc) {
    if (!g || node >= g->n_nodes)
        return PGRAPH_ERR_ARG;
    const px_section_t *offs = g_section(g, off_cc);
    const px_section_t *edges = g_section(g, edge_cc);
    if (!offs || !edges)
        return PGRAPH_ERR_FORMAT;
    const uint8_t *op = g->base + offs->offset;
    uint64_t begin = px_get_u64le(op + (uint64_t)node * 8);
    uint64_t finish = px_get_u64le(op + (uint64_t)(node + 1) * 8);
    if (finish < begin || (uint64_t)(node + 1) * 8 + 8 > offs->len)
        return PGRAPH_ERR_FORMAT;
    *out_values = (const uint32_t *)(g->base + edges->offset + begin * 4);
    *n = (uint32_t)(finish - begin);
    if (weights) {
        *weights = NULL;
        if (weighted && g->has_weights) {
            const px_section_t *ws = g_section(g, w_cc);
            if (ws)
                *weights = (const float *)(g->base + ws->offset + begin * 4);
        }
    }
    return PGRAPH_OK;
}

int pgraph_out_neighbors(const pgraph_reader *g, uint32_t node,
                         const uint32_t **dsts, uint32_t *n,
                         const float **weights) {
    return g_neighbors(g, node, "OFFS", "EDGE", 1, dsts, n, weights, "WGHT");
}

int pgraph_in_neighbors(const pgraph_reader *g, uint32_t node,
                        const uint32_t **srcs, uint32_t *n,
                        const float **weights) {
    return g_neighbors(g, node, "IOFF", "IEDG", 1, srcs, n, weights, "IWGT");
}
