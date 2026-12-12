/* pidx — segmented inverted index for code search.
 *
 * Zero-dependency C11 library in the fidx family tradition: one immutable
 * file per snapshot, section directory + trailing CRC32C, mmap reader with
 * zero hot-path allocation, block-max (BMW-style) top-k pruning over
 * BM25 scores. Pure C11 + POSIX mmap; no threads, no globals.
 */
#ifndef PIDX_H
#define PIDX_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    PIDX_OK = 0,
    PIDX_ERR_IO = -1,
    PIDX_ERR_FORMAT = -2,
    PIDX_ERR_CRC = -3,
    PIDX_ERR_NOMEM = -4,
    PIDX_ERR_ARG = -5,
    PIDX_ERR_TOO_LARGE = -6
};

/* Reader flags. */
#define PIDX_OPEN_FAST 0x01u /* skip whole-file CRC32C verification */

/* Builder flags (tokenization views). */
#define PIDX_BUILD_NO_CAMEL 0x01u
#define PIDX_BUILD_NO_SNAKE 0x02u
#define PIDX_BUILD_NO_FULL 0x04u

typedef struct pidx_builder pidx_builder;
typedef struct pidx_reader pidx_reader;
typedef struct pidx_scratch pidx_scratch;

/* ------------------------------------------------------------------ */
/* Builder                                                             */
/* ------------------------------------------------------------------ */

pidx_builder *pidx_builder_new(uint32_t flags);
/* Tokenize `text` (NUL-terminated not required; `text_len` bytes),
 * index it as the next docid. `path` and `payload` are stored verbatim
 * in the doc store. Line numbers recorded for postings are the 1-based
 * line index within `text`. Returns PIDX_OK and stores the docid. */
int pidx_builder_add_doc(pidx_builder *b, const char *path, uint32_t path_len,
                         const void *payload, uint32_t payload_len,
                         const char *text, size_t text_len,
                         uint32_t *out_docid);
/* Write the immutable index file and free the builder. On error the
 * builder is still freed and a partial file may remain at `path`. */
int pidx_builder_finish(pidx_builder *b, const char *path);
void pidx_builder_free(pidx_builder *b);

/* ------------------------------------------------------------------ */
/* Reader                                                              */
/* ------------------------------------------------------------------ */

/* Open (mmap) an index file. On failure returns NULL and sets *err. */
pidx_reader *pidx_open(const char *path, uint32_t flags, int *err);
void pidx_close(pidx_reader *r);

uint64_t pidx_doc_count(const pidx_reader *r);
uint64_t pidx_term_count(const pidx_reader *r);
double pidx_avg_doc_len(const pidx_reader *r);

/* Doc store lookup. Returned pointers borrow the mapping. */
int pidx_doc(const pidx_reader *r, uint32_t docid, const char **path,
             uint32_t *path_len, const void **payload,
             uint32_t *payload_len, uint32_t *token_len);

/* Per-query reusable scratch. One scratch per concurrent query thread;
 * a single reader may be shared across threads with distinct scratches. */
pidx_scratch *pidx_scratch_new(void);
void pidx_scratch_free(pidx_scratch *s);

typedef struct {
    uint32_t docid;
    float score;
} pidx_hit;

/* Tokenize `query` with the same views as indexing, AND its terms, and
 * return up to `k` hits in scratch-owned `out` (caller provides storage
 * for k entries; k must be >= 1). Results sorted by score descending,
 * ties by docid ascending. `*n_out` receives the hit count. */
int pidx_search(pidx_reader *r, pidx_scratch *s, const char *query,
                uint32_t k, pidx_hit *out, uint32_t *n_out);

/* Collect the recorded line numbers of `term` (a single already-tokenized
 * term, e.g. "compute_magic") in `docid`. Lines are ascending. */
int pidx_doc_term_lines(pidx_reader *r, pidx_scratch *s, const char *term,
                        uint32_t docid, uint32_t *lines, uint32_t cap,
                        uint32_t *n_out);

/* Does the index contain `term` (single tokenized term)? */
int pidx_term_df(const pidx_reader *r, const char *term, uint32_t *out_df);

#ifdef __cplusplus
}
#endif
#endif /* PIDX_H */
