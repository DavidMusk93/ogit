# Code intelligence & search: evaluation and the inverted-index upgrade

Status: evaluated against the working tree at the time of writing;
the inverted index described here is implemented in
`src/inverted_index.rs` and wired into `GET /api/repos/{name}/search`.

## What exists today

```text
+--------------------------------------------------------------+
| layer: current intelligence                                  |
| git ls-tree + cat-file --batch (one pass per commit)         |
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| line-oriented heuristic extractors (intel.rs)                |
| symbols / imports / outlines per language                    |
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| cached RepoIndex JSON keyed by commit SHA                    |
| (.analysis/<repo>/<sha>.json)                                |
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| derived APIs: definition / references / deps / graph /       |
| related / stats; search was per-request `git grep`           |
+--------------------------------------------------------------+
```

| Capability | Implementation | Assessment |
| --- | --- | --- |
| Symbols / outline | Regex + line heuristics per language (Rust, Go, Python, JS/TS, C/C++, Java, …) | Good coverage for declarations, no real grammar: macros, generics-heavy signatures, and multi-line constructs produce false negatives/positives |
| Imports / dependency graph | Heuristic import extraction + path resolution (crate roots, go dirs, header basenames) | Works for conventional layouts; aliasing/re-exports are approximated |
| Definition / references | Symbol table lookup + text scan for references | Definitions are reliable when extraction fires; references are textual, not scope-aware |
| Co-change (`related`) | File-pair counts over recent commits | Sound and cheap; the strongest signal per unit cost |
| Stats | Languages, hot files, contributors, heatmap | Solid |
| Search | `git grep -n -F/-E -i` per request, tree order, no ranking | Correct but O(repo) subprocess per query, unranked, repeated identical queries redo all work |

## Gaps, ranked by leverage

1. **No inverted index.** Search, references, and symbol-adjacent lookups
   re-scan the tree (or a subprocess) per request. This is the structural
   bottleneck for every "find" feature.
2. **No AST.** Heuristic extraction caps definition/reference precision.
   A tree-sitter-class parser would fix owners of false negatives
   (macros, impl blocks, decorators) but adds a large dependency and a
   grammar matrix to maintain.
3. **No incremental maintenance.** Indexes are rebuilt per commit SHA on
   first use after a push; correct, but a push touching one file rebuilds
   the whole symbol index. Acceptable at current repo sizes (bounded at
   20k files / 96 MiB of indexed text); revisit if repos grow past that.
4. **No semantic layer.** Token search cannot answer "where is the retry
   logic?" — that needs embeddings or a call graph. Both are larger
   projects than the index and should not block it.

## What was built: `src/inverted_index.rs`

```text
+--------------------------------------------------------------+
| commit SHA                                                   |
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| ls-tree + cat-file --batch (bounded: 512 KiB/file,           |
| 20k files, 96 MiB total; binary blobs skipped)               |
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| tokenizer: full lowercase form + snake_case parts +          |
| camelCase parts  (compute_magic -> compute_magic,            |
| compute, magic;  computeMagic -> computemagic, compute, magic)|
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| postings: term -> [(doc, tf, [line_no..]), ..]               |
| docs carry length + truncated line previews                  |
+--------------------------------------------------------------+
                          |
                          v
+--------------------------------------------------------------+
| BM25 (k1=1.2, b=0.75), AND semantics over query terms        |
| persisted {cache}/.inverted/<repo>/<sha>.json (atomic write, |
| stale SHAs pruned)                                           |
+--------------------------------------------------------------+
```

Design decisions and boundaries:

| Decision | Rationale |
| --- | --- |
| Keyed by commit SHA, disk-cached like the intel index | A new commit can never serve stale postings; rebuild is one batch pass |
| Three token views (full / snake / camel) | Identifier queries (`compute_magic`, `computeMagic`, `magic`) all land; this is where code search differs from prose search |
| AND semantics, BM25 ranking | Multi-term queries narrow instead of diluting; rare terms outweigh common ones via IDF |
| Regex and case-sensitive queries keep the `git grep` path | The index is case-folded and token-based; pretending otherwise would silently change semantics. Any index-build failure also falls back to `git grep` |
| Bounded like the intel indexer (512 KiB/file, 20k files, 96 MiB) | Worst-case build cost stays predictable; truncation is reported, not hidden |
| No new dependencies | Hand-rolled postings + BM25 over `serde_json` is ~600 lines with tests; a search crate (tantivy class) becomes attractive only if we need phrase queries, facets, or fuzzy matching — none of which the current API promises |

Response shape is backward compatible (`total`, `results[].path/matches[]`)
plus provenance: `engine: "inverted-index-bm25"`, `terms`, `commit`,
`indexed_files`, and per-file `score`.

## Verification

- Unit tests in `src/inverted_index.rs`: tokenizer views, AND semantics,
  BM25 properties, path filter, JSON shape, disk roundtrip.
- E2E (`tests/e2e.sh`): search returns `engine=inverted-index-bm25` with
  positive scores; regex search still returns exact `git grep` results.

## Recommended next steps (not in this change)

| Step | Trigger |
| --- | --- |
| Tree-sitter extraction behind the existing `RepoIndex` shape | When definition/reference precision complaints appear with concrete cases |
| Incremental index update on push (reuse unchanged blob postings by OID) | When first-search-after-push latency on large repos becomes visible |
| Phrase/fuzzy queries or a tantivy-class engine | When users consistently type multi-word natural-language queries |
| Call graph (callers/callees per symbol) | When "who calls this" outranks "where is this defined" in usage |

```text
+--------------------------------------------------------------+
| eval -> inverted index (now) -> measure on real repos        |
|        -> AST (tree-sitter) -> call graph / semantics        |
+--------------------------------------------------------------+
```
