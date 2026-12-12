#define _POSIX_C_SOURCE 200809L
#include "common.h"

#include <stdlib.h>
#include <string.h>

_Static_assert(sizeof(px_header_t) == 64, "px_header_t must pack to 64B");
_Static_assert(PX_DIR_ENTRY_LEN == 24, "dir entry is 24B");

/* ------------------------------------------------------------ CRC32C */

static uint32_t px_crc_table[256];
static int px_crc_table_done = 0;

static void px_crc_table_build(void) {
    for (uint32_t i = 0; i < 256; i++) {
        uint32_t c = i;
        for (int k = 0; k < 8; k++)
            c = (c & 1u) ? (0x82F63B78u ^ (c >> 1)) : (c >> 1);
        px_crc_table[i] = c;
    }
    px_crc_table_done = 1;
}

uint32_t px_crc32c(const void *data, size_t len, uint32_t crc) {
    if (!px_crc_table_done)
        px_crc_table_build();
    const uint8_t *p = (const uint8_t *)data;
    uint32_t c = crc ^ 0xFFFFFFFFu;
    /* slice-by-4 over the bulk, byte loop for the tail */
    while (len >= 4) {
        uint32_t w = (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
                     ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
        c ^= w;
        c = px_crc_table[c & 0xFFu] ^ (c >> 8);
        c = px_crc_table[c & 0xFFu] ^ (c >> 8);
        c = px_crc_table[c & 0xFFu] ^ (c >> 8);
        c = px_crc_table[c & 0xFFu] ^ (c >> 8);
        p += 4;
        len -= 4;
    }
    while (len--) {
        c = px_crc_table[(c ^ *p++) & 0xFFu] ^ (c >> 8);
    }
    return c ^ 0xFFFFFFFFu;
}

int px_crc_file(const char *path, uint32_t *out_crc) {
    FILE *fp = fopen(path, "rb");
    if (!fp)
        return -1;
    uint8_t buf[65536];
    uint32_t crc = 0;
    size_t n;
    /* CRC covers everything except the final 4 trailer bytes: stream
     * all but the last 4 by holding back a small tail. */
    uint8_t tail[4];
    size_t tail_len = 0;
    while ((n = fread(buf, 1, sizeof buf, fp)) > 0) {
        uint8_t joined[4 + 65536];
        size_t all = tail_len;
        memcpy(joined, tail, tail_len);
        memcpy(joined + tail_len, buf, n);
        all += n;
        if (all <= 4) {
            memcpy(tail, joined, all);
            tail_len = all;
            continue;
        }
        crc = px_crc32c(joined, all - 4, crc);
        memcpy(tail, joined + all - 4, 4);
        tail_len = 4;
    }
    fclose(fp);
    if (tail_len != 4)
        return -1;
    *out_crc = crc;
    return 0;
}

/* -------------------------------------------------------- LE scalars */

void px_put_u16le(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
}
void px_put_u32le(uint8_t *p, uint32_t v) {
    for (int i = 0; i < 4; i++)
        p[i] = (uint8_t)((v >> (8 * i)) & 0xFFu);
}
void px_put_u64le(uint8_t *p, uint64_t v) {
    for (int i = 0; i < 8; i++)
        p[i] = (uint8_t)((v >> (8 * i)) & 0xFFu);
}
uint16_t px_get_u16le(const uint8_t *p) {
    return (uint16_t)((uint16_t)p[0] | ((uint16_t)p[1] << 8));
}
uint32_t px_get_u32le(const uint8_t *p) {
    uint32_t v = 0;
    for (int i = 3; i >= 0; i--)
        v = (v << 8) | p[i];
    return v;
}
uint64_t px_get_u64le(const uint8_t *p) {
    uint64_t v = 0;
    for (int i = 7; i >= 0; i--)
        v = (v << 8) | p[i];
    return v;
}

/* ------------------------------------------------------------- varint */

size_t px_varint_put(uint8_t *out, uint64_t v) {
    size_t n = 0;
    do {
        uint8_t byte = (uint8_t)(v & 0x7Fu);
        v >>= 7;
        if (v)
            byte = (uint8_t)(byte | 0x80u);
        out[n++] = byte;
    } while (v);
    return n;
}

size_t px_varint_get(const uint8_t *p, const uint8_t *end, uint64_t *out) {
    uint64_t v = 0;
    unsigned shift = 0;
    const uint8_t *q = p;
    while (q < end && shift < 64) {
        uint8_t byte = *q++;
        v |= (uint64_t)(byte & 0x7Fu) << shift;
        if (!(byte & 0x80u)) {
            *out = v;
            return (size_t)(q - p);
        }
        shift += 7;
    }
    return 0;
}

/* ------------------------------------------------------------ writer */

int px_writer_init(px_writer_t *w, const char *path) {
    memset(w, 0, sizeof *w);
    w->path = path;
    w->fp = fopen(path, "wb");
    if (!w->fp)
        return -1;
    uint8_t zeros[PX_HEADER_LEN];
    memset(zeros, 0, sizeof zeros);
    if (fwrite(zeros, 1, sizeof zeros, w->fp) != sizeof zeros) {
        w->err = 1;
        return -1;
    }
    w->off = PX_HEADER_LEN;
    return 0;
}

uint64_t px_writer_tell(const px_writer_t *w) { return w->off; }

int px_writer_align8(px_writer_t *w) {
    size_t pad = (8u - (size_t)(w->off & 7u)) & 7u;
    static const uint8_t zeros[8] = {0};
    uint64_t before = w->off;
    (void)before;
    return px_writer_write(w, zeros, pad);
}

int px_writer_write(px_writer_t *w, const void *data, size_t len) {
    if (w->err)
        return -1;
    if (len && fwrite(data, 1, len, w->fp) != len) {
        w->err = 1;
        return -1;
    }
    if (len)
        w->crc = px_crc32c(data, len, w->crc);
    w->off += len;
    return 0;
}

int px_writer_pad8(px_writer_t *w) {
    size_t pad = (8u - (size_t)(w->off & 7u)) & 7u;
    static const uint8_t zeros[8] = {0};
    return px_writer_write(w, zeros, pad);
}

void px_header_pack(uint8_t out[PX_HEADER_LEN], const px_header_t *h) {
    memset(out, 0, PX_HEADER_LEN);
    memcpy(out, h->magic, 4);
    out[4] = h->version;
    out[5] = h->flags;
    px_put_u16le(out + 6, h->section_count);
    px_put_u32le(out + 8, h->header_len);
    px_put_u64le(out + 16, h->total_len);
    px_put_u64le(out + 24, h->dir_offset);
    px_put_u64le(out + 32, h->field_a);
    px_put_u64le(out + 40, h->field_b);
    px_put_u64le(out + 48, h->field_c);
    memcpy(out + 56, h->reserved, 8);
}

int px_header_unpack(px_header_t *h, const uint8_t *p, size_t len,
                     const char want_magic[4]) {
    if (len < PX_HEADER_LEN)
        return -1;
    memset(h, 0, sizeof *h);
    if (memcmp(p, want_magic, 4) != 0)
        return -1;
    memcpy(h->magic, p, 4);
    h->version = p[4];
    h->flags = p[5];
    h->section_count = px_get_u16le(p + 6);
    h->header_len = px_get_u32le(p + 8);
    h->total_len = px_get_u64le(p + 16);
    h->dir_offset = px_get_u64le(p + 24);
    h->field_a = px_get_u64le(p + 32);
    h->field_b = px_get_u64le(p + 40);
    h->field_c = px_get_u64le(p + 48);
    memcpy(h->reserved, p + 56, 8);
    return 0;
}

int px_writer_finish(px_writer_t *w, const px_header_t *hdr,
                     const px_section_t *secs, uint32_t n_secs) {
    if (w->err) {
        fclose(w->fp);
        return -1;
    }
    uint64_t dir_offset = w->off;
    for (uint32_t i = 0; i < n_secs; i++) {
        uint8_t ent[PX_DIR_ENTRY_LEN];
        memset(ent, 0, sizeof ent);
        memcpy(ent, secs[i].fourcc, 4);
        px_put_u64le(ent + 4, secs[i].offset);
        px_put_u64le(ent + 12, secs[i].len);
        px_put_u32le(ent + 20, 0);
        if (px_writer_write(w, ent, sizeof ent) != 0) {
            fclose(w->fp);
            return -1;
        }
    }
    /* placeholder trailer, replaced after header patch + CRC recompute */
    uint8_t zeros4[4] = {0, 0, 0, 0};
    if (px_writer_write(w, zeros4, 4) != 0) {
        fclose(w->fp);
        return -1;
    }
    if (fclose(w->fp) != 0)
        return -1;
    w->fp = NULL;

    px_header_t patched = *hdr;
    patched.dir_offset = dir_offset;
    patched.total_len = w->off - 4;
    uint8_t hbuf[PX_HEADER_LEN];
    px_header_pack(hbuf, &patched);
    FILE *fp = fopen(w->path, "r+b");
    if (!fp)
        return -1;
    if (fseek(fp, 0, SEEK_SET) != 0 || fwrite(hbuf, 1, PX_HEADER_LEN, fp) != PX_HEADER_LEN) {
        fclose(fp);
        return -1;
    }
    if (fclose(fp) != 0)
        return -1;
    uint32_t crc = 0;
    if (px_crc_file(w->path, &crc) != 0)
        return -1;
    fp = fopen(w->path, "r+b");
    if (!fp)
        return -1;
    uint8_t crcb[4];
    px_put_u32le(crcb, crc);
    if (fseek(fp, (long)(w->off - 4), SEEK_SET) != 0 ||
        fwrite(crcb, 1, 4, fp) != 4) {
        fclose(fp);
        return -1;
    }
    if (fclose(fp) != 0)
        return -1;
    return 0;
}

/* -------------------------------------------------------------- buffer */

int px_buf_reserve(px_buf_t *b, size_t need) {
    if (need <= b->cap)
        return 0;
    size_t cap = b->cap ? b->cap : 256;
    while (cap < need)
        cap = cap + cap / 4 + 64; /* 1.25x growth */
    uint8_t *p = (uint8_t *)realloc(b->data, cap);
    if (!p)
        return -1;
    b->data = p;
    b->cap = cap;
    return 0;
}

int px_buf_push(px_buf_t *b, const void *data, size_t len) {
    if (px_buf_reserve(b, b->len + len) != 0)
        return -1;
    if (len)
        memcpy(b->data + b->len, data, len);
    b->len += len;
    return 0;
}

void px_buf_free(px_buf_t *b) {
    free(b->data);
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
}
