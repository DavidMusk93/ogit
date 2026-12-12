# ogit Agent Policy

Repository-wide policy for Agent work in ogit. The full authority is the
Flowkit policy in the `flowkit` repository (hosted in this ogit instance,
source of truth: `D:/flowkit` mirrors may differ — always read the hosted
`flowkit` repo's `AGENTS.md` at the current commit). This file distills the
parts that apply to every ogit task; where they conflict, Flowkit's
`AGENTS.md` governs.

```text
+------------------------------------------------------+
| layer: authority                                     |
| system/developer > user > this file > Flowkit      |
| AGENTS.md > active design > runbook > summary      |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| Startup gate: fix workspace path, read Working       |
| Memory, search nmem, inspect source + tests          |
+------------------------------------------------------+
```

## 1. Startup gate

Before any non-trivial write:

1. `git rev-parse --show-toplevel` — fix one workspace path per run.
2. Read this file plus the hosted flowkit `AGENTS.md` sections that apply.
3. Read nmem Working Memory; search task history with exact IDs/symbols.
4. Resolve the governing design (`docs/`, flowkit designs) and dependencies.
5. Inspect current source, tests, config, and runtime evidence.

If nmem is unavailable, say so. Never substitute local Markdown or a
conversation summary for nmem.

## 2. Memory (nmem is the only cross-session authority)

Memories are immutable. Search first, then create a complete successor and
link it (EVOLVES / supports / contradicts / supersedes). Never edit an
existing memory.

Every durable draft must pass the global `nmem-lint` applet before
`memory_add`:

```bash
nmem-lint check --input .tmp/<domain>/draft.md \
  --unit-type <type> --profile <design|attribution|solution|procedure|general>
# exit 0 + valid=true -> write; exit 2 -> repair and rerun; exit 1 -> tool error
```

Full procedure: the global `nmem-write` skill (`~/.pi/agent/skills/nmem-write/`,
mirrored at `skills/nmem-write/SKILL.md` in this repo) and
`docs/global-capabilities.md`. One topic per memory; structured Markdown
with tables for evidence; fenced `text` ASCII graphs for every selected
mechanism profile; prose paragraphs ≤ 320 characters by default.

## 3. Code understanding

Start with the codebase-memory graph (`cbm`), then read exact source:

```text
+------------------------------------------------------+
| cbm tools / projects -> index_status (refresh if     |
| stale) -> search_graph / trace_path / query_graph    |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| check_index_coverage -> read real source             |
+------------------------------------------------------+
```

Graph-empty is never proof of absence. `rg` is for exact strings, paths,
config, logs, and verification — with an explicit scope, never a recursive
search over a huge tree.

## 4. Rust rules (from flowkit `rust-engineering-taste`)

Before writing, modifying, refactoring, reviewing, debugging, explaining,
or porting Rust, load the global `rust-engineering-taste` skill
(`~/.pi/agent/skills/rust-engineering-taste/`). Non-negotiables:

| Rule | Requirement |
| --- | --- |
| Gates | `cargo fmt -- --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --all-targets` — all clean before commit |
| Errors | Typed errors at boundaries; no panics on input-derived paths; `?` with context |
| Ownership | Explicit ownership/borrowing; no gratuitous cloning or `unsafe` without a documented invariant |
| Comments | English only; explain invariants and non-obvious reasons, not mechanics |
| Structure | Structured parsers/APIs for structured data; argv arrays, never shell strings, for subprocesses |
| Tests | Behavior-proof tests: unit for logic, e2e (`tests/e2e.sh`, UI regression) for wiring and persistence paths |

ogit has no Blaze integration; plain Cargo is the oracle here (unlike
Flowkit, where `scripts/flowkit-rust` governs). Do not report Cargo results
as Blaze evidence.

## 5. UI rules

- All UI copy is English. No CJK strings in `src/ui.html` (test data aside).
- Production-ready bar: no horizontal overflow at 360px; touch targets
  ≥ 40px on coarse pointers; safe-area insets honored; Markdown tables and
  code blocks scroll within their container; modals become bottom sheets.
- Visual source of truth: `docs/design-taste.md`. Animations only
  opacity/transform; honor `prefers-reduced-motion`.

## 6. Engineering discipline

- Temporary artifacts only under `.tmp/<domain>/` (gitignored).
- Prefer reuse/thin integration over rebuilding mature capabilities;
  record the reuse/adapt/build decision for new subsystems.
- One coherent change = one commit, pushed promptly (fetch → rebase →
  push; `--force-with-lease` only, never bare `--force`).
- After the final artifact write, re-run `git status` and ship anything
  authorized that appeared afterward.
- A green test suite is not coverage; state residuals explicitly
  (unverified paths, known parser limits) instead of claiming readiness.

## 7. Global capabilities

Skills and applets distilled from Flowkit are installed globally on this
host so every agent benefits — catalog, install paths, and gate commands
live in [`docs/global-capabilities.md`](docs/global-capabilities.md).
Highlights: `nmem-lint` applet (`/usr/local/bin/nmem-lint`), `nmem-write`,
`rust-engineering-taste`, and `apple-design` skills.
