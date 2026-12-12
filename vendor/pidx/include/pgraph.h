/* pgraph — CSR/CSC directed graph sidecar in the pidx/fidx format family.
 *
 * Separately-versioned from the inverted index on purpose (see
 * docs/graph.md): traversal access patterns and update shapes differ from
 * ranked retrieval, but the storage conventions are shared — 64-byte
 * header, section directory, trailing CRC32C, mmap zero-copy reader,
 * docid space shared with the matching pidx snapshot.
 */
#ifndef PGRAPH_H
#define PGRAPH_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    PGRAPH_OK = 0,
    PGRAPH_ERR_IO = -1,
    PGRAPH_ERR_FORMAT = -2,
    PGRAPH_ERR_CRC = -3,
    PGRAPH_ERR_NOMEM = -4,
    PGRAPH_ERR_ARG = -5
};

#define PGRAPH_OPEN_FAST 0x01u /* skip whole-file CRC32C verification */
#define PGRAPH_HAS_WEIGHTS 0x01u /* header flag: WEIGHTS/IWEIGHTS present */

typedef struct pgraph_builder pgraph_builder;
typedef struct pgraph_reader pgraph_reader;

pgraph_builder *pgraph_builder_new(uint32_t n_nodes, int with_weights);
/* Duplicate (src,dst) edges merge by maximum weight (1.0 if unweighted). */
int pgraph_builder_add_edge(pgraph_builder *b, uint32_t src, uint32_t dst,
                            float weight);
int pgraph_builder_finish(pgraph_builder *b, const char *path);
void pgraph_builder_free(pgraph_builder *b);

pgraph_reader *pgraph_open(const char *path, uint32_t flags, int *err);
void pgraph_close(pgraph_reader *g);

uint32_t pgraph_node_count(const pgraph_reader *g);
uint64_t pgraph_edge_count(const pgraph_reader *g); /* deduplicated */
/* Out-neighbors of `node`, ascending. Pointers borrow the mapping;
 * *weights is NULL when the graph is unweighted. */
int pgraph_out_neighbors(const pgraph_reader *g, uint32_t node,
                         const uint32_t **dsts, uint32_t *n,
                         const float **weights);
/* In-neighbors of `node`, ascending by source id. */
int pgraph_in_neighbors(const pgraph_reader *g, uint32_t node,
                        const uint32_t **srcs, uint32_t *n,
                        const float **weights);

#ifdef __cplusplus
}
#endif
#endif /* PGRAPH_H */
