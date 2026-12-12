#define _POSIX_C_SOURCE 200809L
#define _FILE_OFFSET_BITS 64
#include "pidx.h"
#include "common.h"

#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <unistd.h>

#define PX_MAGIC "PIDX"
#define PX_VERSION 1u
#define PX_TERM_BLOCK 32u
#define PX_POST_BLOCK 128u
#define PX_POST_HDR 20u /* max_tf, n, byte_len, first_doc, last_doc (u32le) */
#define PX_TERM_MAX 64u
#define PX_TERM_MIN 2u
#define PX_MAX_POS 64u
#define PX_DOC_ENTRY 20u
#define PX_MAX_QUERY_TERMS 64u

/* ------------------------------------------------------------------ */
/* helpers                                                             */
/* ------------------------------------------------------------------ */

static uint64_t px_hash(const char *s, size_t len) {
    uint64_t h = 1469598103934665603ULL;
    for (size_t i = 0; i < len; i++) {
        h ^= (uint8_t)s[i];
        h *= 1099511628211ULL;
    }
    h ^= h >> 33;
    h *= 0xff51afd7ed558ccdULL;
    h ^= h >> 33;
    return h;
}

static char px_lower(char c) {
    return (c >= 'A' && c <= 'Z') ? (char)(c - 'A' + 'a') : c;
}

static int px_is_token_char(unsigned char c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
           (c >= '0' && c <= '9') || c == '_' || c >= 0x80u;
}

/* -------------------------------------------------------------- builder */

typedef struct {
    uint32_t docid;
    uint32_t tf;
    uint32_t *lines;
    uint32_t n_lines;
} bposting_t;

typedef struct {
    char *term;
    uint32_t len;
    uint64_t hash;
    bposting_t *posts;
    uint32_t n_posts;
    uint32_t cap_posts;
} bterm_t;

typedef struct {
    uint32_t path_off, path_len, token_len, payload_off, payload_len;
} bdoc_t;

struct pidx_builder {
    uint32_t flags;
    px_buf_t strings;
    bdoc_t *docs;
    uint32_t n_docs, cap_docs;
    bterm_t *terms;
    uint32_t table_size;
    uint32_t n_terms;
    uint64_t total_tokens;
};

static int bterm_push_posting(bterm_t *t, uint32_t docid, uint32_t tf,
                              const uint32_t *lines, uint32_t n_lines) {
    if (t->n_posts == t->cap_posts) {
        uint32_t cap = t->cap_posts ? t->cap_posts * 2 : 4;
        bposting_t *p = (bposting_t *)realloc(t->posts, cap * sizeof *p);
        if (!p)
            return PIDX_ERR_NOMEM;
        t->posts = p;
        t->cap_posts = cap;
    }
    bposting_t *post = &t->posts[t->n_posts++];
    post->docid = docid;
    post->tf = tf;
    post->n_lines = n_lines;
    post->lines = NULL;
    if (n_lines) {
        post->lines = (uint32_t *)malloc(n_lines * sizeof(uint32_t));
        if (!post->lines)
            return PIDX_ERR_NOMEM;
        memcpy(post->lines, lines, n_lines * sizeof(uint32_t));
    }
    return PIDX_OK;
}

static int builder_grow_table(pidx_builder *b) {
    uint32_t nsize = b->table_size ? b->table_size * 2 : 1024;
    bterm_t *nt = (bterm_t *)calloc(nsize, sizeof *nt);
    if (!nt)
        return PIDX_ERR_NOMEM;
    uint32_t mask = nsize - 1;
    for (uint32_t i = 0; i < b->table_size; i++) {
        bterm_t *t = &b->terms[i];
        if (!t->term)
            continue;
        uint32_t at = (uint32_t)(t->hash & mask);
        while (nt[at].term)
            at = (at + 1) & mask;
        nt[at] = *t;
    }
    free(b->terms);
    b->terms = nt;
    b->table_size = nsize;
    return PIDX_OK;
}

static bterm_t *builder_term(pidx_builder *b, const char *s, uint32_t len,
                             int create) {
    if (b->table_size == 0) {
        if (!create || builder_grow_table(b) != PIDX_OK)
            return NULL;
    }
    uint64_t h = px_hash(s, len);
    uint32_t mask = b->table_size - 1;
    uint32_t at = (uint32_t)(h & mask);
    while (b->terms[at].term) {
        bterm_t *t = &b->terms[at];
        if (t->hash == h && t->len == len && memcmp(t->term, s, len) == 0)
            return t;
        at = (at + 1) & mask;
    }
    if (!create)
        return NULL;
    if ((b->n_terms + 1) * 2 > b->table_size) {
        if (builder_grow_table(b) != PIDX_OK)
            return NULL;
        return builder_term(b, s, len, create);
    }
    char *dup = (char *)malloc((size_t)len + 1);
    if (!dup)
        return NULL;
    memcpy(dup, s, len);
    dup[len] = '\0';
    at = (uint32_t)(h & (b->table_size - 1));
    while (b->terms[at].term)
        at = (at + 1) & (b->table_size - 1);
    bterm_t *t = &b->terms[at];
    memset(t, 0, sizeof *t);
    t->term = dup;
    t->len = len;
    t->hash = h;
    b->n_terms++;
    return t;
}

/* Token occurrence. `s` is an offset into the doc lowercase buffer while
 * tokenizing (stored as a uintptr_t-packed offset), rebased to a real
 * pointer before sorting. */
typedef struct {
    const char *s;
    uint32_t len;
    uint32_t line;
} tok_t;

static int tok_push(tok_t **arr, uint32_t *n, uint32_t *cap, uint32_t off,
                    uint32_t len, uint32_t line) {
    if (len < PX_TERM_MIN || len > PX_TERM_MAX)
        return PIDX_OK;
    if (*n == *cap) {
        uint32_t ncap = *cap ? *cap * 2 : 256;
        tok_t *p = (tok_t *)realloc(*arr, ncap * sizeof *p);
        if (!p)
            return PIDX_ERR_NOMEM;
        *arr = p;
        *cap = ncap;
    }
    (*arr)[*n].s = (const char *)(uintptr_t)off;
    (*arr)[*n].len = len;
    (*arr)[*n].line = line;
    (*n)++;
    return PIDX_OK;
}

static int tok_cmp(const void *a, const void *b) {
    const tok_t *x = (const tok_t *)a;
    const tok_t *y = (const tok_t *)b;
    uint32_t m = x->len < y->len ? x->len : y->len;
    int c = memcmp(x->s, y->s, m);
    if (c != 0)
        return c;
    if (x->len != y->len)
        return x->len < y->len ? -1 : 1;
    if (x->line != y->line)
        return x->line < y->line ? -1 : 1;
    return 0;
}

static int emit_view(px_buf_t *lower, tok_t **arr, uint32_t *n, uint32_t *cap,
                     const char *s, size_t len, uint32_t line) {
    if (len > PX_TERM_MAX)
        len = PX_TERM_MAX; /* tok_push drops len>MAX; parts stay exact */
    size_t off = lower->len;
    char tmp[PX_TERM_MAX] = {0};
    for (size_t i = 0; i < len; i++)
        tmp[i] = px_lower(s[i]);
    if (px_buf_push(lower, tmp, len) != 0)
        return PIDX_ERR_NOMEM;
    return tok_push(arr, n, cap, (uint32_t)off, (uint32_t)len, line);
}

/* Write segment starts of camelCase parts into starts[]; return count. */
static uint32_t camel_starts(const char *s, size_t len, size_t *starts) {
    uint32_t n = 1;
    starts[0] = 0;
    for (size_t i = 1; i < len; i++) {
        unsigned char prev = (unsigned char)s[i - 1];
        unsigned char cur = (unsigned char)s[i];
        int next_lower =
            (i + 1 < len && s[i + 1] >= 'a' && s[i + 1] <= 'z');
        int boundary =
            (((prev >= 'a' && prev <= 'z') || (prev >= '0' && prev <= '9')) &&
             (cur >= 'A' && cur <= 'Z')) ||
            ((prev >= 'A' && prev <= 'Z') && (cur >= 'A' && cur <= 'Z') &&
             next_lower);
        if (boundary)
            starts[n++] = i;
    }
    return n;
}

static int emit_token_views(pidx_builder *b, px_buf_t *lower, tok_t **arr,
                            uint32_t *n, uint32_t *cap, const char *raw,
                            size_t len, uint32_t line) {
    int rc;
    if (!(b->flags & PIDX_BUILD_NO_FULL)) {
        rc = emit_view(lower, arr, n, cap, raw, len, line);
        if (rc != PIDX_OK)
            return rc;
    }
    size_t i = 0;
    int first_part = 1;
    while (i <= len) {
        size_t j = i;
        while (j < len && raw[j] != '_')
            j++;
        size_t plen = j - i;
        int whole = first_part && j == len;
        if (plen > 0 && !(b->flags & PIDX_BUILD_NO_SNAKE)) {
            if (!whole || (b->flags & PIDX_BUILD_NO_FULL)) {
                rc = emit_view(lower, arr, n, cap, raw + i, plen, line);
                if (rc != PIDX_OK)
                    return rc;
            }
        }
        if (!(b->flags & PIDX_BUILD_NO_CAMEL)) {
            size_t starts[PX_TERM_MAX + 1];
            uint32_t nseg = camel_starts(raw + i, plen, starts);
            if (nseg > 1) {
                for (uint32_t k = 0; k < nseg; k++) {
                    size_t seg_start = starts[k];
                    size_t seg_end = (k + 1 < nseg) ? starts[k + 1] : plen;
                    rc = emit_view(lower, arr, n, cap, raw + i + seg_start,
                                   seg_end - seg_start, line);
                    if (rc != PIDX_OK)
                        return rc;
                }
            }
        }
        first_part = 0;
        if (j >= len)
            break;
        i = j + 1;
    }
    return PIDX_OK;
}

pidx_builder *pidx_builder_new(uint32_t flags) {
    pidx_builder *b = (pidx_builder *)calloc(1, sizeof *b);
    if (!b)
        return NULL;
    b->flags = flags;
    if (builder_grow_table(b) != PIDX_OK) {
        free(b);
        return NULL;
    }
    return b;
}

int pidx_builder_add_doc(pidx_builder *b, const char *path, uint32_t path_len,
                         const void *payload, uint32_t payload_len,
                         const char *text, size_t text_len,
                         uint32_t *out_docid) {
    if (!b || !path || !text)
        return PIDX_ERR_ARG;
    uint32_t docid = b->n_docs;
    uint32_t path_off = (uint32_t)b->strings.len;
    if (px_buf_push(&b->strings, path, path_len) != 0)
        return PIDX_ERR_NOMEM;
    uint32_t payload_off = (uint32_t)b->strings.len;
    if (payload && payload_len &&
        px_buf_push(&b->strings, payload, payload_len) != 0)
        return PIDX_ERR_NOMEM;
    if (b->n_docs == b->cap_docs) {
        uint32_t ncap = b->cap_docs ? b->cap_docs * 2 : 256;
        bdoc_t *p = (bdoc_t *)realloc(b->docs, ncap * sizeof *p);
        if (!p)
            return PIDX_ERR_NOMEM;
        b->docs = p;
        b->cap_docs = ncap;
    }

    px_buf_t lower = {0};
    tok_t *toks = NULL;
    uint32_t n_toks = 0, cap_toks = 0;
    uint32_t line = 1;
    size_t i = 0;
    int rc = PIDX_OK;
    while (i < text_len) {
        unsigned char c = (unsigned char)text[i];
        if (c == '\n') {
            line++;
            i++;
            continue;
        }
        if (!px_is_token_char(c)) {
            i++;
            continue;
        }
        size_t start = i;
        while (i < text_len && px_is_token_char((unsigned char)text[i]) &&
               text[i] != '\n')
            i++;
        rc = emit_token_views(b, &lower, &toks, &n_toks, &cap_toks,
                              text + start, i - start, line);
        if (rc != PIDX_OK)
            break;
    }
    for (uint32_t t = 0; rc == PIDX_OK && t < n_toks; t++)
        toks[t].s = (const char *)(lower.data + (uintptr_t)toks[t].s);

    uint32_t doc_tokens = 0;
    if (rc == PIDX_OK && n_toks > 1)
        qsort(toks, n_toks, sizeof *toks, tok_cmp);
    if (rc == PIDX_OK) {
        uint32_t t = 0;
        uint32_t lines_tmp[PX_MAX_POS];
        while (t < n_toks) {
            uint32_t run_end = t + 1;
            uint32_t n_lines = 0;
            uint32_t last_line = 0;
            while (run_end < n_toks && toks[run_end].len == toks[t].len &&
                   memcmp(toks[run_end].s, toks[t].s, toks[t].len) == 0)
                run_end++;
            for (uint32_t x = t; x < run_end; x++) {
                if (toks[x].line != last_line) {
                    if (n_lines < PX_MAX_POS)
                        lines_tmp[n_lines++] = toks[x].line;
                    last_line = toks[x].line;
                }
            }
            bterm_t *term = builder_term(b, toks[t].s, toks[t].len, 1);
            if (!term) {
                rc = PIDX_ERR_NOMEM;
                break;
            }
            rc = bterm_push_posting(term, docid, run_end - t, lines_tmp,
                                    n_lines);
            if (rc != PIDX_OK)
                break;
            doc_tokens += run_end - t;
            t = run_end;
        }
    }
    free(toks);
    px_buf_free(&lower);
    if (rc != PIDX_OK)
        return rc;

    b->docs[b->n_docs].path_off = path_off;
    b->docs[b->n_docs].path_len = path_len;
    b->docs[b->n_docs].token_len = doc_tokens;
    b->docs[b->n_docs].payload_off = payload_off;
    b->docs[b->n_docs].payload_len = payload_len;
    b->n_docs++;
    b->total_tokens += doc_tokens;
    if (out_docid)
        *out_docid = docid;
    return PIDX_OK;
}

static int term_ptr_cmp(const void *a, const void *b) {
    const bterm_t *x = *(bterm_t * const *)a;
    const bterm_t *y = *(bterm_t * const *)b;
    return strcmp(x->term, y->term);
}

void pidx_builder_free(pidx_builder *b) {
    if (!b)
        return;
    if (b->terms) {
        for (uint32_t i = 0; i < b->table_size; i++) {
            if (b->terms[i].term) {
                for (uint32_t p = 0; p < b->terms[i].n_posts; p++)
                    free(b->terms[i].posts[p].lines);
                free(b->terms[i].posts);
                free(b->terms[i].term);
            }
        }
    }
    free(b->terms);
    free(b->docs);
    px_buf_free(&b->strings);
    free(b);
}

int pidx_builder_finish(pidx_builder *b, const char *path) {
    if (!b || !path)
        return PIDX_ERR_ARG;
    int rc = PIDX_ERR_IO;
    px_writer_t w;
    int w_live = 0;
    bterm_t **sorted = NULL;
    uint64_t *post_off = NULL, *post_len = NULL;
    px_buf_t block = {0};

    uint32_t n_terms = 0;
    for (uint32_t i = 0; i < b->table_size; i++)
        if (b->terms[i].term)
            n_terms++;
    sorted = (bterm_t **)malloc((n_terms ? n_terms : 1) * sizeof *sorted);
    post_off = (uint64_t *)calloc(n_terms ? n_terms : 1, sizeof(uint64_t));
    post_len = (uint64_t *)calloc(n_terms ? n_terms : 1, sizeof(uint64_t));
    if (!sorted || !post_off || !post_len)
        goto done;
    {
        uint32_t si = 0;
        for (uint32_t i = 0; i < b->table_size; i++)
            if (b->terms[i].term)
                sorted[si++] = &b->terms[i];
    }
    if (n_terms > 1)
        qsort(sorted, n_terms, sizeof *sorted, term_ptr_cmp);
    if (px_writer_init(&w, path) != 0)
        goto done;
    w_live = 1;

    px_section_t secs[4];
    uint32_t n_secs = 0;

    if (px_writer_align8(&w) != 0)
        goto done;
    secs[n_secs].offset = px_writer_tell(&w);
    memcpy(secs[n_secs].fourcc, "STRN", 4);
    secs[n_secs].len = b->strings.len;
    if (px_writer_write(&w, b->strings.data, b->strings.len) != 0)
        goto done;
    n_secs++;

    if (px_writer_align8(&w) != 0)
        goto done;
    secs[n_secs].offset = px_writer_tell(&w);
    memcpy(secs[n_secs].fourcc, "DOCS", 4);
    secs[n_secs].len = (uint64_t)b->n_docs * PX_DOC_ENTRY;
    for (uint32_t d = 0; d < b->n_docs; d++) {
        uint8_t ent[PX_DOC_ENTRY];
        px_put_u32le(ent + 0, b->docs[d].path_off);
        px_put_u32le(ent + 4, b->docs[d].path_len);
        px_put_u32le(ent + 8, b->docs[d].token_len);
        px_put_u32le(ent + 12, b->docs[d].payload_off);
        px_put_u32le(ent + 16, b->docs[d].payload_len);
        if (px_writer_write(&w, ent, sizeof ent) != 0)
            goto done;
    }
    n_secs++;

    if (px_writer_align8(&w) != 0)
        goto done;
    secs[n_secs].offset = px_writer_tell(&w);
    memcpy(secs[n_secs].fourcc, "POST", 4);
    uint64_t post_start = px_writer_tell(&w);
    for (uint32_t t = 0; t < n_terms; t++) {
        bterm_t *term = sorted[t];
        post_off[t] = px_writer_tell(&w);
        uint32_t p = 0;
        while (p < term->n_posts) {
            uint32_t chunk = term->n_posts - p;
            if (chunk > PX_POST_BLOCK)
                chunk = PX_POST_BLOCK;
            block.len = 0;
            float block_max_norm = 0.0f;
            {
                /* Block-max bound: max over the block of the BM25
                 * tf-normalization (without idf). Query-time UB is
                 * idf * block_max_norm, valid for every doc in the
                 * block regardless of its length. */
                double avg = b->n_docs ? (double)b->total_tokens / (double)b->n_docs : 1.0;
                for (uint32_t x = 0; x < chunk; x++) {
                    bposting_t *post = &term->posts[p + x];
                    double f = (double)post->tf;
                    double dl = b->docs[post->docid].token_len ? (double)b->docs[post->docid].token_len : 1.0;
                    double norm = (f * 2.2) / (f + 1.2 * (0.25 + 0.75 * dl / avg));
                    if ((float)norm > block_max_norm)
                        block_max_norm = (float)norm;
                }
            }
            uint64_t prev_doc = 0;
            for (uint32_t x = 0; x < chunk; x++) {
                bposting_t *post = &term->posts[p + x];
                uint8_t vb[10];
                size_t vn = px_varint_put(vb, post->docid - prev_doc);
                prev_doc = post->docid;
                if (px_buf_push(&block, vb, vn) != 0)
                    goto done;
                vn = px_varint_put(vb, post->tf);
                if (px_buf_push(&block, vb, vn) != 0)
                    goto done;
                vn = px_varint_put(vb, post->n_lines);
                if (px_buf_push(&block, vb, vn) != 0)
                    goto done;
                uint64_t prev_line = 0;
                for (uint32_t li = 0; li < post->n_lines; li++) {
                    vn = px_varint_put(vb, post->lines[li] - prev_line);
                    prev_line = post->lines[li];
                    if (px_buf_push(&block, vb, vn) != 0)
                        goto done;
                }
            }
            uint8_t hdr[PX_POST_HDR];
            {
                uint32_t norm_bits;
                memcpy(&norm_bits, &block_max_norm, 4);
                px_put_u32le(hdr + 0, norm_bits);
            }
            px_put_u32le(hdr + 4, chunk);
            px_put_u32le(hdr + 8, (uint32_t)block.len);
            px_put_u32le(hdr + 12, term->posts[p].docid);
            px_put_u32le(hdr + 16, term->posts[p + chunk - 1].docid);
            if (px_writer_write(&w, hdr, sizeof hdr) != 0 ||
                px_writer_write(&w, block.data, block.len) != 0)
                goto done;
            p += chunk;
        }
        post_len[t] = px_writer_tell(&w) - post_off[t];
    }
    secs[n_secs].len = px_writer_tell(&w) - post_start;
    n_secs++;

    if (px_writer_align8(&w) != 0)
        goto done;
    secs[n_secs].offset = px_writer_tell(&w);
    memcpy(secs[n_secs].fourcc, "TERM", 4);
    uint64_t term_start = px_writer_tell(&w);
    for (uint32_t base = 0; base < n_terms; base += PX_TERM_BLOCK) {
        uint32_t chunk = n_terms - base;
        if (chunk > PX_TERM_BLOCK)
            chunk = PX_TERM_BLOCK;
        bterm_t *first = sorted[base];
        uint8_t lh[4];
        px_put_u32le(lh, first->len);
        if (px_writer_write(&w, lh, 4) != 0 ||
            px_writer_write(&w, first->term, first->len) != 0)
            goto done;
        px_put_u32le(lh, chunk);
        if (px_writer_write(&w, lh, 4) != 0)
            goto done;
        const char *prev = first->term;
        uint32_t prev_len = first->len;
        for (uint32_t x = 0; x < chunk; x++) {
            bterm_t *term = sorted[base + x];
            uint32_t limit = prev_len < term->len ? prev_len : term->len;
            uint32_t shared = 0;
            while (shared < limit && prev[shared] == term->term[shared])
                shared++;
            uint32_t suffix_len = term->len - shared;
            uint8_t eh[2];
            eh[0] = (uint8_t)shared;
            eh[1] = (uint8_t)suffix_len;
            uint8_t fx[12];
            px_put_u32le(fx + 0, term->n_posts);
            px_put_u32le(fx + 4, (uint32_t)post_off[base + x]);
            px_put_u32le(fx + 8, (uint32_t)post_len[base + x]);
            if (px_writer_write(&w, eh, 2) != 0 ||
                px_writer_write(&w, term->term + shared, suffix_len) != 0 ||
                px_writer_write(&w, fx, 12) != 0)
                goto done;
            prev = term->term;
            prev_len = term->len;
        }
    }
    secs[n_secs].len = px_writer_tell(&w) - term_start;
    n_secs++;

    if (px_writer_align8(&w) != 0)
        goto done;
    {
        px_header_t hdr;
        memset(&hdr, 0, sizeof hdr);
        memcpy(hdr.magic, PX_MAGIC, 4);
        hdr.version = PX_VERSION;
        hdr.flags = (uint8_t)(b->flags & 0xFFu);
        hdr.section_count = (uint16_t)n_secs;
        hdr.header_len = PX_HEADER_LEN;
        hdr.field_a = b->n_docs;
        hdr.field_b = n_terms;
        hdr.field_c = b->total_tokens;
        if (px_writer_finish(&w, &hdr, secs, n_secs) == 0)
            rc = PIDX_OK;
        w_live = 0; /* finish closed the file either way */
    }

done:
    if (w_live && w.fp)
        fclose(w.fp);
    free(post_off);
    free(post_len);
    free(sorted);
    px_buf_free(&block);
    pidx_builder_free(b);
    return rc;
}

/* ---------------------------------------------------------------- reader */

struct pidx_reader {
    const uint8_t *base;
    size_t map_len;
    int fd;
    px_section_t secs[PX_MAX_SECTIONS];
    uint32_t n_secs;
    uint64_t doc_count, term_count, total_tokens;
    uint32_t *block_offs;
    const char **block_first;
    uint32_t *block_first_len;
    uint32_t n_blocks;
    /* Per-term posting-block suffix maxima of block_max_norm, built once
     * at open: blk_suffix[term_blk_start[t] + j] = max norm over blocks
     * j..end of term t. Enables exact early termination in search. */
    float *blk_suffix;
    uint32_t *term_blk_start;
    uint64_t n_post_blocks;
};

static const px_section_t *reader_section(const pidx_reader *r,
                                          const char *fourcc) {
    for (uint32_t i = 0; i < r->n_secs; i++)
        if (memcmp(r->secs[i].fourcc, fourcc, 4) == 0)
            return &r->secs[i];
    return NULL;
}

static int term_cmp_slice(const char *a, uint32_t a_len, const char *b,
                          uint32_t b_len) {
    uint32_t m = a_len < b_len ? a_len : b_len;
    int c = memcmp(a, b, m);
    if (c != 0)
        return c;
    if (a_len == b_len)
        return 0;
    return a_len < b_len ? -1 : 1;
}

typedef struct {
    uint32_t df;
    uint64_t post_off;
    uint64_t post_len;
    uint32_t ordinal;
} term_meta_t;

/* Decode one TERM block entry x (0-based within block) reconstructing
 * the term into buf (capacity PX_TERM_MAX+1). Returns 0 on success. */
static int decode_term_block_entry(const pidx_reader *r, uint32_t block_off,
                                   uint32_t x, char *buf, uint32_t *out_len,
                                   term_meta_t *meta) {
    const px_section_t *term_sec = reader_section(r, "TERM");
    if (!term_sec)
        return -1;
    uint64_t sec_end = term_sec->offset + term_sec->len;
    const uint8_t *p = r->base + block_off;
    const uint8_t *end = r->base + sec_end;
    if (p + 4 > end)
        return -1;
    uint32_t first_len = px_get_u32le(p);
    p += 4;
    if (p + first_len + 4 > end || first_len > PX_TERM_MAX)
        return -1;
    memcpy(buf, p, first_len);
    uint32_t cur_len = first_len;
    p += first_len;
    uint32_t n = px_get_u32le(p);
    p += 4;
    if (x >= n)
        return -1;
    for (uint32_t i = 0; i <= x; i++) {
        if (p + 2 > end)
            return -1;
        uint32_t shared = p[0];
        uint32_t suffix_len = p[1];
        p += 2;
        if (p + suffix_len + 12 > end || shared > cur_len ||
            shared + suffix_len > PX_TERM_MAX)
            return -1;
        if (i == x) {
            memcpy(buf + shared, p, suffix_len);
            *out_len = shared + suffix_len;
            p += suffix_len;
            meta->df = px_get_u32le(p);
            meta->post_off = px_get_u32le(p + 4);
            meta->post_len = px_get_u32le(p + 8);
            meta->ordinal = 0; /* filled by caller */
            buf[*out_len] = '\0';
            return 0;
        }
        /* advance reconstruction to entry i's term */
        memcpy(buf + shared, p, suffix_len);
        cur_len = shared + suffix_len;
        buf[cur_len] = '\0';
        p += suffix_len + 12;
    }
    return -1;
}

static int reader_lookup_term(const pidx_reader *r, const char *term,
                              uint32_t len, term_meta_t *out) {
    if (r->n_blocks == 0)
        return -1;
    /* last block whose first term <= query term */
    uint32_t lo = 0, hi = r->n_blocks;
    while (lo < hi) {
        uint32_t mid = lo + (hi - lo) / 2;
        int c = term_cmp_slice(r->block_first[mid], r->block_first_len[mid],
                               term, len);
        if (c <= 0)
            lo = mid + 1;
        else
            hi = mid;
    }
    if (lo == 0)
        return -1;
    uint32_t blk = lo - 1;
    char buf[PX_TERM_MAX + 1];
    /* block term count: last block may be short; decode until mismatch */
    for (uint32_t x = 0; x < PX_TERM_BLOCK; x++) {
        uint32_t tlen = 0;
        term_meta_t meta;
        if (decode_term_block_entry(r, r->block_offs[blk], x, buf, &tlen,
                                    &meta) != 0)
            return -1;
        int c = term_cmp_slice(buf, tlen, term, len);
        if (c == 0) {
            meta.ordinal = blk * PX_TERM_BLOCK + x;
            *out = meta;
            return 0;
        }
        if (c > 0)
            return -1;
    }
    return -1;
}

pidx_reader *pidx_open(const char *path, uint32_t flags, int *err) {
    int local_err = PIDX_OK;
    pidx_reader *r = NULL;
    if (!path) {
        local_err = PIDX_ERR_ARG;
        goto done;
    }
    r = (pidx_reader *)calloc(1, sizeof *r);
    if (!r) {
        local_err = PIDX_ERR_NOMEM;
        goto done;
    }
    r->fd = open(path, O_RDONLY);
    if (r->fd < 0) {
        local_err = PIDX_ERR_IO;
        goto done;
    }
    {
        struct stat st;
        if (fstat(r->fd, &st) != 0 ||
            st.st_size < (off_t)(PX_HEADER_LEN + 4)) {
            local_err = PIDX_ERR_FORMAT;
            goto done;
        }
        r->map_len = (size_t)st.st_size;
    }
    {
        void *map = mmap(NULL, r->map_len, PROT_READ, MAP_PRIVATE, r->fd, 0);
        if (map == MAP_FAILED) {
            local_err = PIDX_ERR_IO;
            goto done;
        }
        r->base = (const uint8_t *)map;
    }
    {
        px_header_t hdr;
        if (px_header_unpack(&hdr, r->base, r->map_len, PX_MAGIC) != 0 ||
            hdr.version != PX_VERSION || hdr.header_len != PX_HEADER_LEN ||
            hdr.section_count == 0 || hdr.section_count > PX_MAX_SECTIONS ||
            hdr.total_len + 4 != r->map_len ||
            hdr.dir_offset > hdr.total_len ||
            hdr.dir_offset + (uint64_t)hdr.section_count * PX_DIR_ENTRY_LEN >
                hdr.total_len) {
            local_err = PIDX_ERR_FORMAT;
            goto done;
        }
        r->n_secs = hdr.section_count;
        r->doc_count = hdr.field_a;
        r->term_count = hdr.field_b;
        r->total_tokens = hdr.field_c;
        for (uint32_t i = 0; i < r->n_secs; i++) {
            const uint8_t *ent = r->base + hdr.dir_offset +
                                 (uint64_t)i * PX_DIR_ENTRY_LEN;
            memcpy(r->secs[i].fourcc, ent, 4);
            r->secs[i].offset = px_get_u64le(ent + 4);
            r->secs[i].len = px_get_u64le(ent + 12);
            if (r->secs[i].offset > hdr.total_len ||
                r->secs[i].offset + r->secs[i].len > hdr.total_len) {
                local_err = PIDX_ERR_FORMAT;
                goto done;
            }
        }
        if (!(flags & PIDX_OPEN_FAST)) {
            uint32_t stored = px_get_u32le(r->base + hdr.total_len);
            uint32_t computed = px_crc32c(r->base, (size_t)hdr.total_len, 0);
            if (stored != computed) {
                local_err = PIDX_ERR_CRC;
                goto done;
            }
        }
    }
    /* term block index */
    {
        const px_section_t *term_sec = reader_section(r, "TERM");
        if (!term_sec) {
            local_err = PIDX_ERR_FORMAT;
            goto done;
        }
        uint32_t cap_blocks =
            (uint32_t)((r->term_count + PX_TERM_BLOCK - 1) / PX_TERM_BLOCK);
        if (cap_blocks == 0)
            cap_blocks = 1;
        r->block_offs = (uint32_t *)malloc(cap_blocks * sizeof(uint32_t));
        r->block_first = (const char **)malloc(cap_blocks * sizeof(char *));
        r->block_first_len =
            (uint32_t *)malloc(cap_blocks * sizeof(uint32_t));
        if (!r->block_offs || !r->block_first || !r->block_first_len) {
            local_err = PIDX_ERR_NOMEM;
            goto done;
        }
        uint64_t pos = term_sec->offset;
        uint64_t sec_end = term_sec->offset + term_sec->len;
        uint32_t nb = 0;
        while (pos < sec_end) {
            if (pos + 4 > sec_end) {
                local_err = PIDX_ERR_FORMAT;
                goto done;
            }
            uint32_t first_len = px_get_u32le(r->base + pos);
            if (first_len > PX_TERM_MAX || pos + 4 + first_len + 4 > sec_end) {
                local_err = PIDX_ERR_FORMAT;
                goto done;
            }
            r->block_offs[nb] = (uint32_t)pos;
            r->block_first[nb] = (const char *)(r->base + pos + 4);
            r->block_first_len[nb] = first_len;
            nb++;
            pos += 4 + first_len;
            uint32_t n = px_get_u32le(r->base + pos);
            pos += 4;
            for (uint32_t x = 0; x < n; x++) {
                if (pos + 2 > sec_end) {
                    local_err = PIDX_ERR_FORMAT;
                    goto done;
                }
                uint32_t suffix_len = r->base[pos + 1];
                pos += 2 + suffix_len + 12;
                if (pos > sec_end) {
                    local_err = PIDX_ERR_FORMAT;
                    goto done;
                }
            }
        }
        r->n_blocks = nb;
    }
    /* suffix-maxima over posting blocks, segmented by term */
    {
        const px_section_t *term_sec = reader_section(r, "TERM");
        const px_section_t *post_sec = reader_section(r, "POST");
        if (!term_sec || !post_sec ||
            r->term_count > UINT32_MAX / sizeof(uint32_t)) {
            local_err = PIDX_ERR_FORMAT;
            goto done;
        }
        uint32_t n_terms = (uint32_t)r->term_count;
        r->term_blk_start =
            (uint32_t *)malloc((n_terms ? n_terms : 1) * sizeof(uint32_t));
        /* upper bound on post blocks: scan needed; grow dynamically */
        size_t cap = 65536, nb2 = 0;
        float *norms = (float *)malloc(cap * sizeof(float));
        if (!r->term_blk_start || !norms) {
            free(norms);
            local_err = PIDX_ERR_NOMEM;
            goto done;
        }
        uint64_t pos = term_sec->offset;
        uint64_t sec_end = term_sec->offset + term_sec->len;
        uint32_t term_idx = 0;
        while (pos < sec_end && term_idx < n_terms) {
            uint32_t first_len = px_get_u32le(r->base + pos);
            pos += 4 + first_len;
            uint32_t n = px_get_u32le(r->base + pos);
            pos += 4;
            for (uint32_t x = 0; x < n; x++) {
                uint32_t suffix_len = r->base[pos + 1];
                const uint8_t *fx = r->base + pos + 2 + suffix_len;
                uint64_t post_off = px_get_u32le(fx + 4);
                uint64_t post_len = px_get_u32le(fx + 8);
                r->term_blk_start[term_idx] = (uint32_t)nb2;
                uint64_t boff = post_off, bend = post_off + post_len;
                while (boff + PX_POST_HDR <= bend) {
                    uint32_t payload_len = px_get_u32le(r->base + boff + 8);
                    uint32_t bits = px_get_u32le(r->base + boff);
                    float norm;
                    memcpy(&norm, &bits, 4);
                    if (nb2 == cap) {
                        cap = cap * 2;
                        float *np = (float *)realloc(norms, cap * sizeof(float));
                        if (!np) {
                            free(norms);
                            local_err = PIDX_ERR_NOMEM;
                            goto done;
                        }
                        norms = np;
                    }
                    norms[nb2++] = norm;
                    boff += PX_POST_HDR + payload_len;
                }
                pos += 2 + suffix_len + 12;
                term_idx++;
            }
        }
        r->blk_suffix = norms;
        r->n_post_blocks = nb2;
        /* suffix-maxify per term segment */
        for (uint32_t t = 0; t < n_terms; t++) {
            uint64_t seg_begin = r->term_blk_start[t];
            uint64_t seg_end = (t + 1 < n_terms)
                                   ? r->term_blk_start[t + 1]
                                   : nb2;
            float run = 0.0f;
            for (uint64_t i = seg_end; i > seg_begin; i--) {
                if (norms[i - 1] > run)
                    run = norms[i - 1];
                norms[i - 1] = run;
            }
        }
    }
    if (err)
        *err = PIDX_OK;
    return r;

done:
    if (err)
        *err = local_err;
    if (r) {
        if (r->base)
            munmap((void *)r->base, r->map_len);
        if (r->fd >= 0)
            close(r->fd);
        free(r->block_offs);
        free(r->block_first);
        free(r->block_first_len);
        free(r->blk_suffix);
        free(r->term_blk_start);
        free(r);
    }
    return NULL;
}

void pidx_close(pidx_reader *r) {
    if (!r)
        return;
    if (r->base)
        munmap((void *)r->base, r->map_len);
    if (r->fd >= 0)
        close(r->fd);
    free(r->block_offs);
    free(r->block_first);
    free(r->block_first_len);
    free(r->blk_suffix);
    free(r->term_blk_start);
    free(r);
}

uint64_t pidx_doc_count(const pidx_reader *r) { return r ? r->doc_count : 0; }
uint64_t pidx_term_count(const pidx_reader *r) { return r ? r->term_count : 0; }
double pidx_avg_doc_len(const pidx_reader *r) {
    if (!r || r->doc_count == 0)
        return 0.0;
    return (double)r->total_tokens / (double)r->doc_count;
}

int pidx_doc(const pidx_reader *r, uint32_t docid, const char **path,
             uint32_t *path_len, const void **payload,
             uint32_t *payload_len, uint32_t *token_len) {
    if (!r || docid >= r->doc_count)
        return PIDX_ERR_ARG;
    const px_section_t *docs = reader_section(r, "DOCS");
    const px_section_t *strn = reader_section(r, "STRN");
    if (!docs || !strn)
        return PIDX_ERR_FORMAT;
    const uint8_t *ent = r->base + docs->offset + (uint64_t)docid * PX_DOC_ENTRY;
    uint32_t path_off = px_get_u32le(ent + 0);
    uint32_t plen = px_get_u32le(ent + 4);
    uint32_t tlen = px_get_u32le(ent + 8);
    uint32_t payload_off = px_get_u32le(ent + 12);
    uint32_t paylen = px_get_u32le(ent + 16);
    if ((uint64_t)path_off + plen > strn->len ||
        (uint64_t)payload_off + paylen > strn->len)
        return PIDX_ERR_FORMAT;
    if (path)
        *path = (const char *)(r->base + strn->offset + path_off);
    if (path_len)
        *path_len = plen;
    if (payload)
        *payload = (const void *)(r->base + strn->offset + payload_off);
    if (payload_len)
        *payload_len = paylen;
    if (token_len)
        *token_len = tlen;
    return PIDX_OK;
}

int pidx_term_df(const pidx_reader *r, const char *term, uint32_t *out_df) {
    if (!r || !term)
        return PIDX_ERR_ARG;
    term_meta_t meta;
    if (reader_lookup_term(r, term, (uint32_t)strlen(term), &meta) != 0) {
        if (out_df)
            *out_df = 0;
        return PIDX_OK;
    }
    if (out_df)
        *out_df = meta.df;
    return PIDX_OK;
}

/* -------------------------------------------------------------- scratch */

typedef struct {
    uint64_t block_off;
    uint64_t post_end;
    float block_max_norm;
    uint32_t n;
    uint32_t payload_len;
    uint32_t first_doc, last_doc;
    uint32_t docs[PX_POST_BLOCK];
    uint32_t tfs[PX_POST_BLOCK];
    uint32_t pos;
    int decoded;
    int active;
    double idf;
    uint32_t blk_idx;
    uint32_t term_blk_start;
} cursor_t;

struct pidx_scratch {
    cursor_t cursors[PX_MAX_QUERY_TERMS];
    uint32_t n_cursors;
    pidx_hit *hits;
    uint32_t hits_cap;
    px_buf_t terms_buf; /* tokenized query terms, NUL-separated */
    uint32_t term_offs[PX_MAX_QUERY_TERMS];
    uint32_t term_lens[PX_MAX_QUERY_TERMS];
};

pidx_scratch *pidx_scratch_new(void) {
    return (pidx_scratch *)calloc(1, sizeof(pidx_scratch));
}

void pidx_scratch_free(pidx_scratch *s) {
    if (!s)
        return;
    free(s->hits);
    px_buf_free(&s->terms_buf);
    free(s);
}

static double bm25_score(double idf, uint32_t tf, uint32_t doc_len,
                         double avg_len) {
    const double k1 = 1.2, b = 0.75;
    double dl = doc_len ? (double)doc_len : 1.0;
    double av = avg_len > 0.0 ? avg_len : 1.0;
    double f = (double)tf;
    return idf * (f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * dl / av));
}

static int cursor_load_header(const pidx_reader *r, cursor_t *c) {
    if (c->block_off + PX_POST_HDR > c->post_end) {
        c->active = 0;
        return -1;
    }
    const uint8_t *p = r->base + c->block_off;
    {
        uint32_t bits = px_get_u32le(p + 0);
        memcpy(&c->block_max_norm, &bits, 4);
    }
    c->n = px_get_u32le(p + 4);
    c->payload_len = px_get_u32le(p + 8);
    c->first_doc = px_get_u32le(p + 12);
    c->last_doc = px_get_u32le(p + 16);
    c->pos = 0;
    c->decoded = 0;
    c->active = 1;
    return 0;
}

static int cursor_decode(const pidx_reader *r, cursor_t *c) {
    if (c->decoded)
        return 0;
    const uint8_t *p = r->base + c->block_off + PX_POST_HDR;
    const uint8_t *end = p + c->payload_len;
    uint64_t doc = 0;
    for (uint32_t i = 0; i < c->n; i++) {
        uint64_t delta = 0, tf = 0, npos = 0;
        size_t used;
        used = px_varint_get(p, end, &delta);
        if (!used)
            return -1;
        p += used;
        doc += delta;
        used = px_varint_get(p, end, &tf);
        if (!used)
            return -1;
        p += used;
        used = px_varint_get(p, end, &npos);
        if (!used)
            return -1;
        p += used;
        for (uint64_t x = 0; x < npos; x++) {
            uint64_t skip = 0;
            used = px_varint_get(p, end, &skip);
            if (!used)
                return -1;
            p += used;
        }
        c->docs[i] = (uint32_t)doc;
        c->tfs[i] = (uint32_t)tf;
    }
    c->decoded = 1;
    return 0;
}

static void cursor_advance_block(const pidx_reader *r, cursor_t *c) {
    c->blk_idx++;
    c->block_off += PX_POST_HDR + c->payload_len;
    if (c->block_off >= c->post_end) {
        c->active = 0;
        return;
    }
    cursor_load_header(r, c);
}

static int cursor_advance_posting(const pidx_reader *r, cursor_t *c) {
    c->pos++;
    if (c->pos >= c->n) {
        cursor_advance_block(r, c);
        return c->active ? 0 : -1;
    }
    return 0;
}

static uint32_t cursor_cur_doc(const pidx_reader *r, cursor_t *c) {
    if (!c->active)
        return UINT32_MAX;
    if (!c->decoded && cursor_decode(r, c) != 0) {
        c->active = 0;
        return UINT32_MAX;
    }
    return c->docs[c->pos];
}

/* Block-max upper bound contribution of cursor c for a hypothetical
 * match at docid `cand` with the given document length. */
static double cursor_ub(const pidx_reader *r, const cursor_t *c,
                        uint32_t cand, uint32_t cand_len, double avg_len) {
    if (!c->active)
        return 0.0;
    (void)cand_len;
    (void)avg_len;
    if (cand <= c->last_doc) {
        return c->idf * (double)c->block_max_norm;
    }
    /* candidate is past this block: use the next block's bound */
    uint64_t next_off = c->block_off + PX_POST_HDR + c->payload_len;
    if (next_off + PX_POST_HDR > c->post_end)
        return 0.0;
    uint32_t bits = px_get_u32le(r->base + next_off);
    float next_norm;
    memcpy(&next_norm, &bits, 4);
    return c->idf * (double)next_norm;
}

static int hits_push_min(pidx_scratch *s, uint32_t k, pidx_hit hit) {
    /* s->hits is a small unsorted top-k array managed by caller logic in
     * pidx_search; this helper only appends when below capacity. */
    (void)k;
    (void)hit;
    (void)s;
    return 0;
}

static int hit_worse(const pidx_hit *a, const pidx_hit *b) {
    /* true if a ranks below b (lower score, or equal score & higher id) */
    if (a->score != b->score)
        return a->score < b->score;
    return a->docid > b->docid;
}

int pidx_search(pidx_reader *r, pidx_scratch *s, const char *query,
                uint32_t k, pidx_hit *out, uint32_t *n_out) {
    if (!r || !s || !query || !out || !n_out || k == 0)
        return PIDX_ERR_ARG;
    *n_out = 0;
    if (r->doc_count == 0 || r->term_count == 0)
        return PIDX_OK;
    double avg_len = pidx_avg_doc_len(r);
    double n_docs = (double)r->doc_count;

    /* tokenize query into views (same tokenizer, no line tracking):
     * reuse a stack buffer of views via the builder flag defaults. */
    px_buf_t *tb = &s->terms_buf;
    tb->len = 0;
    uint32_t n_terms = 0;
    {
        /* Minimal re-tokenization: walk raw tokens, emit full+snake+camel
         * lowercase views into terms_buf, dedup small arrays. */
        size_t i = 0, qlen = strlen(query);
        while (i < qlen && n_terms < PX_MAX_QUERY_TERMS) {
            unsigned char c = (unsigned char)query[i];
            if (!px_is_token_char(c)) {
                i++;
                continue;
            }
            size_t start = i;
            while (i < qlen && px_is_token_char((unsigned char)query[i]))
                i++;
            const char *raw = query + start;
            size_t len = i - start;
            /* collect views of this token into a small local list */
            const char *views[8];
            size_t view_lens[8];
            uint32_t n_views = 0;
            views[n_views] = raw;
            view_lens[n_views++] = len;
            size_t j = 0;
            int first = 1;
            while (j <= len) {
                size_t e = j;
                while (e < len && raw[e] != '_')
                    e++;
                if (!(first && e == len) && e > j && n_views < 8) {
                    views[n_views] = raw + j;
                    view_lens[n_views++] = e - j;
                }
                if (e > j) {
                    size_t starts[PX_TERM_MAX + 1];
                    uint32_t nseg = camel_starts(raw + j, e - j, starts);
                    if (nseg > 1) {
                        for (uint32_t si = 0; si < nseg && n_views < 8; si++) {
                            size_t ss = starts[si];
                            size_t se = (si + 1 < nseg) ? starts[si + 1]
                                                        : (e - j);
                            views[n_views] = raw + j + ss;
                            view_lens[n_views++] = se - ss;
                        }
                    }
                }
                first = 0;
                if (e >= len)
                    break;
                j = e + 1;
            }
            for (uint32_t v = 0; v < n_views; v++) {
                size_t vlen = view_lens[v];
                if (vlen < PX_TERM_MIN || vlen > PX_TERM_MAX)
                    continue;
                char low[PX_TERM_MAX + 1];
                for (size_t x = 0; x < vlen; x++)
                    low[x] = px_lower(views[v][x]);
                /* dedup against collected terms */
                int dup = 0;
                for (uint32_t t = 0; t < n_terms; t++) {
                    if (s->term_lens[t] == vlen &&
                        memcmp(tb->data + s->term_offs[t], low, vlen) == 0) {
                        dup = 1;
                        break;
                    }
                }
                if (dup)
                    continue;
                s->term_offs[n_terms] = (uint32_t)tb->len;
                s->term_lens[n_terms] = (uint32_t)vlen;
                if (px_buf_push(tb, low, vlen) != 0)
                    return PIDX_ERR_NOMEM;
                if (px_buf_push(tb, "", 1) != 0)
                    return PIDX_ERR_NOMEM;
                n_terms++;
                if (n_terms >= PX_MAX_QUERY_TERMS)
                    break;
            }
        }
    }
    if (n_terms == 0)
        return PIDX_OK;

    /* resolve terms to cursors */
    s->n_cursors = 0;
    for (uint32_t t = 0; t < n_terms; t++) {
        const char *term = (const char *)(tb->data + s->term_offs[t]);
        term_meta_t meta;
        if (reader_lookup_term(r, term, s->term_lens[t], &meta) != 0)
            return PIDX_OK; /* AND semantics: missing term -> no hits */
        cursor_t *c = &s->cursors[s->n_cursors++];
        memset(c, 0, sizeof *c);
        c->block_off = meta.post_off;
        c->post_end = meta.post_off + meta.post_len;
        double df = (double)meta.df;
        c->idf = log(1.0 + (n_docs - df + 0.5) / (df + 0.5));
        c->term_blk_start = r->term_blk_start[meta.ordinal];
        if (cursor_load_header(r, c) != 0)
            return PIDX_OK;
    }

    /* top-k maintenance in scratch hits array (unsorted, k small) */
    if (s->hits_cap < k) {
        pidx_hit *nh = (pidx_hit *)realloc(s->hits, k * sizeof *nh);
        if (!nh)
            return PIDX_ERR_NOMEM;
        s->hits = nh;
        s->hits_cap = k;
    }
    uint32_t n_hits = 0;
    double theta = -1.0;

    /* Single-term fast path: header-only block skipping. The block
     * bound (idf * block_max_norm) is a true per-block score upper
     * bound, so blocks at or below theta are skipped undecoded. */
    if (s->n_cursors == 1) {
        cursor_t *c = &s->cursors[0];
        const px_section_t *docs_sec = reader_section(r, "DOCS");
        while (c->active) {
            if (n_hits >= k && c->idf * (double)c->block_max_norm <= theta) {
                cursor_advance_block(r, c);
                continue;
            }
            if (cursor_decode(r, c) != 0)
                break;
            for (uint32_t i = 0; i < c->n; i++) {
                uint32_t docid = c->docs[i];
                const uint8_t *ent = r->base + docs_sec->offset +
                                     (uint64_t)docid * PX_DOC_ENTRY;
                uint32_t dlen = px_get_u32le(ent + 8);
                double sc = bm25_score(c->idf, c->tfs[i], dlen, avg_len);
                pidx_hit hit;
                hit.docid = docid;
                hit.score = (float)sc;
                if (n_hits < k) {
                    s->hits[n_hits++] = hit;
                } else {
                    uint32_t worst_i = 0;
                    for (uint32_t x = 1; x < n_hits; x++)
                        if (hit_worse(&s->hits[x], &s->hits[worst_i]))
                            worst_i = x;
                    if (hit_worse(&s->hits[worst_i], &hit))
                        s->hits[worst_i] = hit;
                }
                if (n_hits >= k) {
                    pidx_hit worst = s->hits[0];
                    for (uint32_t x = 1; x < n_hits; x++)
                        if (hit_worse(&s->hits[x], &worst))
                            worst = s->hits[x];
                    theta = (double)worst.score;
                }
            }
            cursor_advance_block(r, c);
        }
        for (uint32_t i = 1; i < n_hits; i++) {
            pidx_hit key = s->hits[i];
            uint32_t j = i;
            while (j > 0 && hit_worse(&s->hits[j - 1], &key)) {
                s->hits[j] = s->hits[j - 1];
                j--;
            }
            s->hits[j] = key;
        }
        memcpy(out, s->hits, n_hits * sizeof *out);
        *n_out = n_hits;
        return PIDX_OK;
    }

    for (;;) {
        uint32_t cand = UINT32_MAX;
        int any_active = 0;
        for (uint32_t ci = 0; ci < s->n_cursors; ci++) {
            cursor_t *c = &s->cursors[ci];
            if (!c->active)
                continue;
            any_active = 1;
            uint32_t d = cursor_cur_doc(r, c);
            if (d < cand)
                cand = d;
        }
        if (!any_active || cand == UINT32_MAX)
            break;

        uint32_t cand_len = 0;
        {
            const px_section_t *docs_sec = reader_section(r, "DOCS");
            const uint8_t *ent =
                r->base + docs_sec->offset + (uint64_t)cand * PX_DOC_ENTRY;
            cand_len = px_get_u32le(ent + 8);
        }

        /* suffix-max early exit: no remaining doc in any term can
         * beat theta — terminate without further decoding. */
        if (n_hits >= k) {
            double ub_rem = 0.0;
            for (uint32_t ci = 0; ci < s->n_cursors; ci++) {
                cursor_t *c = &s->cursors[ci];
                if (c->active)
                    ub_rem += c->idf *
                              (double)r->blk_suffix[c->term_blk_start +
                                                    c->blk_idx];
            }
            if (ub_rem <= theta)
                break;
        }

        /* block-max pruning: if the upper bound cannot beat theta,
         * skip the whole current block of the weakest covering cursor */
        int pruned = 0;
        if (n_hits >= k) {
            double ub = 0.0;
            double contribs[PX_MAX_QUERY_TERMS];
            for (uint32_t ci = 0; ci < s->n_cursors; ci++) {
                contribs[ci] = cursor_ub(r, &s->cursors[ci], cand, cand_len,
                                         avg_len);
                ub += contribs[ci];
            }
            if (ub <= theta) {
                uint32_t victim = UINT32_MAX;
                double worst = 0.0;
                for (uint32_t ci = 0; ci < s->n_cursors; ci++) {
                    cursor_t *c = &s->cursors[ci];
                    if (!c->active)
                        continue;
                    if (cursor_cur_doc(r, c) == cand &&
                        (victim == UINT32_MAX || contribs[ci] < worst)) {
                        victim = ci;
                        worst = contribs[ci];
                    }
                }
                if (victim != UINT32_MAX) {
                    cursor_advance_block(r, &s->cursors[victim]);
                    pruned = 1;
                }
            }
        }
        if (pruned)
            continue;

        /* exact scoring pass for cand */
        double score = 0.0;
        int all = 1;
        for (uint32_t ci = 0; ci < s->n_cursors; ci++) {
            cursor_t *c = &s->cursors[ci];
            while (c->active && cursor_cur_doc(r, c) < cand)
                cursor_advance_posting(r, c);
            if (!c->active || cursor_cur_doc(r, c) != cand) {
                all = 0;
                break;
            }
            score += bm25_score(c->idf, c->tfs[c->pos], cand_len, avg_len);
        }
        if (all) {
            pidx_hit hit;
            hit.docid = cand;
            hit.score = (float)score;
            if (n_hits < k) {
                s->hits[n_hits++] = hit;
            } else {
                /* replace the worst current hit if this one is better */
                uint32_t worst_i = 0;
                for (uint32_t x = 1; x < n_hits; x++)
                    if (hit_worse(&s->hits[x], &s->hits[worst_i]))
                        worst_i = x;
                if (hit_worse(&s->hits[worst_i], &hit))
                    s->hits[worst_i] = hit;
            }
            if (n_hits >= k) {
                /* theta = worst hit score; pruning with <= is safe
                 * because candidates are visited in ascending docid
                 * order, so a tied later candidate would lose the
                 * docid tiebreak anyway. */
                pidx_hit worst;
                worst = s->hits[0];
                for (uint32_t x = 1; x < n_hits; x++)
                    if (hit_worse(&s->hits[x], &worst))
                        worst = s->hits[x];
                theta = (double)worst.score;
            }
        }
        /* advance every cursor sitting on cand */
        for (uint32_t ci = 0; ci < s->n_cursors; ci++) {
            cursor_t *c = &s->cursors[ci];
            if (c->active && cursor_cur_doc(r, c) == cand)
                cursor_advance_posting(r, c);
        }
    }

    /* sort hits: score desc, docid asc (insertion sort, k is small) */
    for (uint32_t i = 1; i < n_hits; i++) {
        pidx_hit key = s->hits[i];
        uint32_t j = i;
        while (j > 0 && hit_worse(&s->hits[j - 1], &key)) {
            s->hits[j] = s->hits[j - 1];
            j--;
        }
        s->hits[j] = key;
    }
    /* hit_worse(a,b) means a ranks strictly below b; the insertion above
     * moves elements greater-than key rightwards, yielding best-first. */
    memcpy(out, s->hits, n_hits * sizeof *out);
    *n_out = n_hits;
    (void)hits_push_min;
    return PIDX_OK;
}

int pidx_doc_term_lines(pidx_reader *r, pidx_scratch *s, const char *term,
                        uint32_t docid, uint32_t *lines, uint32_t cap,
                        uint32_t *n_out) {
    if (!r || !s || !term || !n_out)
        return PIDX_ERR_ARG;
    *n_out = 0;
    if (!lines)
        cap = 0;
    term_meta_t meta;
    if (reader_lookup_term(r, term, (uint32_t)strlen(term), &meta) != 0)
        return PIDX_OK;
    uint64_t off = meta.post_off;
    uint64_t end = meta.post_off + meta.post_len;
    while (off + PX_POST_HDR <= end) {
        const uint8_t *hdr = r->base + off;
        uint32_t n = px_get_u32le(hdr + 4);
        uint32_t payload_len = px_get_u32le(hdr + 8);
        uint32_t first = px_get_u32le(hdr + 12);
        uint32_t last = px_get_u32le(hdr + 16);
        const uint8_t *p = hdr + PX_POST_HDR;
        const uint8_t *pend = p + payload_len;
        if (docid < first || docid > last) {
            off += PX_POST_HDR + payload_len;
            continue;
        }
        uint64_t doc = 0;
        for (uint32_t i = 0; i < n; i++) {
            uint64_t delta = 0, tf = 0, npos = 0;
            size_t used = px_varint_get(p, pend, &delta);
            if (!used)
                return PIDX_ERR_FORMAT;
            p += used;
            doc += delta;
            used = px_varint_get(p, pend, &tf);
            if (!used)
                return PIDX_ERR_FORMAT;
            p += used;
            used = px_varint_get(p, pend, &npos);
            if (!used)
                return PIDX_ERR_FORMAT;
            p += used;
            uint64_t line = 0;
            uint32_t start_count = *n_out;
            for (uint64_t x = 0; x < npos; x++) {
                uint64_t d = 0;
                used = px_varint_get(p, pend, &d);
                if (!used)
                    return PIDX_ERR_FORMAT;
                p += used;
                line += d;
                if (doc == docid && lines && *n_out < cap)
                    lines[(*n_out)++] = (uint32_t)line;
            }
            if (doc == docid) {
                (void)start_count;
                return PIDX_OK;
            }
            if (doc > docid)
                return PIDX_OK;
        }
        off += PX_POST_HDR + payload_len;
    }
    return PIDX_OK;
}
