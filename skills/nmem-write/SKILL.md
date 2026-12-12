---
name: nmem-write
description: "Write durable Nowledge Mem (nmem) memories correctly: search-first successor discipline, structured-Markdown contract, profile selection, ASCII-graph requirements, and the nmem-lint gate that must pass before memory_add. Use whenever creating, drafting, linting, or linking nmem memories, or when an agent does not know how to write a memory."
---

# nmem-write

nmem is the only cross-session memory authority. Memories are **immutable**:
never edit an existing memory. To change knowledge, create a complete
successor and link it. API success proves persistence only — not structure,
evidence quality, or chain correctness. That is what this skill + the
`nmem-lint` applet are for.

## State machine

```text
+------------------------------------------------------+
| [read Working Memory]                                |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| [search exact terms; follow EVOLVES chain]           |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| [draft one topic in .tmp/<domain>/]                  |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| [select unit_type + profiles]                        |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| nmem-lint check --input <draft>                      |
|   valid=false -> repair + rerun                      |
|   valid=true  -> memory_add                          |
+------------------------------------------------------+
                          |
                          v
+------------------------------------------------------+
| [content readback] -> [typed relation] ->            |
| [relation readback]                                  |
+------------------------------------------------------+
```

## Gate command (global applet)

```bash
nmem-lint check --input .tmp/nmem/draft.md \
  --unit-type learning \
  --profile attribution --profile solution
```

| Exit | Meaning | Action |
| --- | --- | --- |
| 0 | `valid=true` | Proceed to `memory_add`, then read back content + relations |
| 2 | `valid=false` (JSON receipt lists NMEM codes) | Repair the draft and rerun; never write an invalid draft |
| 1 | Tool/input failure | Fix the invocation (missing file, bad flags); do not bypass the gate |

`nmem-lint` lives at `/usr/local/bin/nmem-lint` (built from flowkit's
`src/nmem_lint` submodule, upstream `github.com/DavidMusk93/nmem-lint`).
It validates structure deterministically; it does not prove claims true.

## Retrieval discipline (before writing)

- One focused query per retrieval axis: exact IDs, symbols, product names,
  short domain terms. Split broad prompts into several short searches.
- Search results are previews. Read every relied-on memory in full
  (`get_memory_by_id`), check `is_latest`, follow the EVOLVES chain.
- A zero-result search proves nothing: retry with synonyms/exact spellings.
- Distinguish a valid empty result from a tool/schema/transport error.

## Structure contract

The draft is Markdown starting with one H1. Required H2 sections:

| unit_type | Required sections |
| --- | --- |
| `preference`, `fact` | 一句话结论, 证据, 后续动作 |
| all others | base + 背景与范围, 不变量与边界, 替代方案, 影响与风险, 验证与复核, 剩余未知与演进条件 |

Rules the linter enforces (NMEM codes in the receipt):

- `证据` must be a Markdown **table** — never paste raw logs.
- Full-schema sections (背景与范围 identity binding, 不变量与边界,
  替代方案, 剩余未知与演进条件, 影响与风险, 验证与复核) use tables.
  验证与复核 rows distinguish passed / failed / unknown.
- One prose paragraph ≤ 320 Unicode characters by default
  (`--max-prose-chars`); move long content into tables or graphs.
- No raw HTML. Forbidden headings: `Context / Evidence / Flow / Lessons /
  Next Action` (semantic headings must match the selected profiles).
- Executable citations need a same-section fenced excerpt (NMEM014-017);
  formulas use rendered LaTeX `$...$` / `$$...$$` (NMEM013).

## Profiles and ASCII graphs

Select every applicable profile; each selected mechanism needs a fenced
`text` graph in its owning section:

| profile | mechanism | graph section (any of) |
| --- | --- | --- |
| `design` | structure, boundaries, data flow | 设计图 / 设计 / 架构图 / 架构 |
| `attribution` | root cause, failure chain | 归因图 / 归因 / 故障链 |
| `solution` | fix, compensation, isolation | 方案图 / 方案 / 修复方案 |
| `procedure` | executable flow, recovery steps | 流程图 / 流程 / 路径与机制 |
| `general` | none of the above (only choice when no mechanism exists) | — |

`decision` auto-requires `design`; `procedure` auto-requires `procedure`.
Attribution + solution in one memory ⇒ pass both profiles and draw both
graphs. `general` cannot coexist with a mechanism section or any graph.

Graph grammar: at least two `[node]` brackets (or two aligned `+---+`
boxes) and at least two ASCII connectors (`->`, `<-`, `|`, `v`, `^`).
Chinese labels are allowed; Unicode box-drawing/arrow glyphs are not.
Misaligned box sides report NMEM022 with the offending line.

```text
[trigger state]
      |
      v
[decisive check] -> [stable root cause]
      |
      v
[repair at owning boundary]
```

## What belongs in nmem

| Write | Never write |
| --- | --- |
| Stable preferences, rules, constraints | Secrets, tokens, cookies, login state |
| Designs, attributions, solutions, procedures | Temporary progress, commit/push status |
| Verifiable facts, metric definitions | Raw large logs, one-off terminal output |
| Reusable failure mechanisms, verification methods | Housekeeping, unsourced guesses |

One memory = one reusable topic, self-contained: a reader without the
conversation must be able to reconstruct scope, invariant, causal chain,
evidence, alternatives, and unknowns from the memory alone.

## After writing

1. `memory_add` with the exact linted draft content.
2. Read the memory back by ID; confirm content matches the draft.
3. Add typed relations (EVOLVES/supersedes/supports/contradicts) to the
   prior chain; read relations back.
4. Never `memory_update`, never append to an old memory, never treat a
   local draft file as a memory system.
