/* Shared wire-format helpers for pidx/pgraph: CRC32C, varints, the
 * 64-byte header + section directory + trailing CRC32C layout. */
#ifndef PIDX_COMMON_H
#define PIDX_COMMON_H

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

#define PX_HEADER_LEN 64u
#define PX_DIR_ENTRY_LEN 24u
#define PX_MAX_SECTIONS 16u

typedef struct {
    char fourcc[4];
    uint64_t offset;
    uint64_t len;
} px_section_t;

typedef struct {
    char magic[4];
    uint8_t version;
    uint8_t flags;
    uint16_t section_count;
    uint32_t header_len;
    uint64_t total_len;   /* bytes before the CRC32C trailer */
    uint64_t dir_offset;  /* directory follows the last section */
    uint64_t field_a;
    uint64_t field_b;
    uint64_t field_c;
    uint8_t reserved[8];
} px_header_t; /* exactly 64 bytes (static-asserted in common.c) */

uint32_t px_crc32c(const void *data, size_t len, uint32_t crc);
/* CRC over a whole file from an open FILE* positioned at start; used at
 * open time before mmap when verification is requested. */
int px_crc_file(const char *path, uint32_t *out_crc);

void px_put_u16le(uint8_t *p, uint16_t v);
void px_put_u32le(uint8_t *p, uint32_t v);
void px_put_u64le(uint8_t *p, uint64_t v);
uint16_t px_get_u16le(const uint8_t *p);
uint32_t px_get_u32le(const uint8_t *p);
uint64_t px_get_u64le(const uint8_t *p);

/* Encode v as unsigned LEB128 into out (needs 10 bytes); return length. */
size_t px_varint_put(uint8_t *out, uint64_t v);
/* Decode one varint from [p,end); return bytes consumed or 0 on error. */
size_t px_varint_get(const uint8_t *p, const uint8_t *end, uint64_t *out);

/* Buffered file writer that tracks the running CRC and offset. */
typedef struct {
    FILE *fp;
    const char *path;
    uint32_t crc; /* running CRC over sections (header is patched later) */
    uint64_t off;
    int err;
} px_writer_t;
int px_writer_init(px_writer_t *w, const char *path);
int px_writer_write(px_writer_t *w, const void *data, size_t len);
int px_writer_pad8(px_writer_t *w); /* pad to 8-byte alignment with zeros */
/* Appends the section directory (at the current 8-aligned offset, which
 * the caller must have recorded in hdr->dir_offset via px_writer_tell),
 * then patches the real header in place, recomputes the whole-file
 * CRC32C over everything before the trailer, and writes the trailer. */
uint64_t px_writer_tell(const px_writer_t *w);
int px_writer_align8(px_writer_t *w);
int px_writer_finish(px_writer_t *w, const px_header_t *hdr,
                     const px_section_t *secs, uint32_t n_secs);

void px_header_pack(uint8_t out[PX_HEADER_LEN], const px_header_t *h);
int px_header_unpack(px_header_t *h, const uint8_t *p, size_t len,
                     const char want_magic[4]);

/* Growable byte buffer for builder scratch (1.25x growth, fidx-style). */
typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
} px_buf_t;
int px_buf_push(px_buf_t *b, const void *data, size_t len);
int px_buf_reserve(px_buf_t *b, size_t need);
void px_buf_free(px_buf_t *b);

#endif /* PIDX_COMMON_H */
