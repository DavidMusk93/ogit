# Global capabilities (from Flowkit)

Flowkit — hosted in this ogit's ostore as the `flowkit` repository — carries
the team's agent policy (`AGENTS.md`), ~80 skills (`.trae/skills/`), and
Rust applets under `src/` (e.g. `src/nmem_lint`, `src/mr_lint`,
`src/cpp_lint`). Per the Flowkit policy (Sections 6 and 11), a defect or
know-how found while using a tool belongs to that tool, and reusable
capabilities should be installed once, globally, so every agent on the host
benefits instead of rediscovering them per session.

This host therefore installs selected Flowkit capabilities globally:

| Capability | Kind | Global install | Source of truth |
| --- | --- | --- | --- |
| `nmem-lint` | applet (binary) | `/usr/local/bin/nmem-lint` | flowkit `src/nmem_lint` (submodule of `github.com/DavidMusk93/nmem-lint`) |
| `nmem-write` | skill | `~/.pi/agent/skills/nmem-write/` (mirror: `skills/nmem-write/SKILL.md`) | distilled from flowkit AGENTS.md §6 + `docs/runbooks/nmem-knowledge-format.md` |
| `rust-engineering-taste` | skill | `~/.pi/agent/skills/rust-engineering-taste/` | flowkit `.trae/skills/rust-engineering-taste/` |
| `apple-design` | skill | `~/.pi/agent/skills/apple-design/` | flowkit `.trae/skills/apple-design/` |

Rebuild/reinstall when the pinned submodule moves:

```bash
git -C <flowkit-clone> submodule update --init src/nmem_lint
cargo build --release --manifest-path src/nmem_lint/Cargo.toml
install -m 0755 src/nmem_lint/target/release/nmem-lint /usr/local/bin/nmem-lint
nmem-lint check --input <draft> --unit-type <type> --profile <profile>
```

Intentionally **not** installed globally: `blaze-rust-build` (Flowkit-only
command execution policy; ogit uses plain Cargo — see `AGENTS.md` §4) and
product-specific skills (tide/byted/cf families) whose context does not
exist on this host. They remain available in the hosted `flowkit` repo.

## Full Flowkit skill catalog

Generated from `.trae/skills/*/SKILL.md` frontmatter at catalog time.
Copy any entry to `~/.pi/agent/skills/<name>/` to globalize it.

| Skill | Description |
| --- | --- |
| `apple-design` | Apply restrained web typography, responsive report composition, and fluid interfaces. Use when building or reviewing HTML reports, Apple-sty |
| `archify` | Create validated interactive HTML diagrams and explainers. Use for architectures, workflows, pipelines, schemas, histories, or explorable di |
| `archimate` | Create ArchiMate enterprise architecture diagrams using PlantUML stdlib macros. Best for TOGAF viewpoints, layered EA modeling (Business/App |
| `architecture` | Create layered system architecture diagrams using HTML/CSS templates with color-coded tiers and grid layouts. Best for technology stacks, mi |
| `"baton-task"` | Registers and tracks Agent work in Baton only when the user explicitly asks for Baton, supplies a Baton Task ID, or requests Baton acceptanc |
| `blaze-rust-build` | Use for every Rust toolchain or compilation action in Flowkit, including rustc and cargo build, check, test, run, clippy, fmt, doc, bench, i |
| `bmq-offset-recovery` | Reset BMQ consumer offsets and verify Tide job recovery. Use for lag, newest resets, or reset retries. Do not use for deleting groups, ACL c |
| `"bpftrace-release-binary"` | Downloads and validates upstream bpftrace release binaries. Invoke when target bpftrace is too old or eBPF scripts need newer syntax. |
| `bpmn` | Create business process diagrams using PlantUML syntax with BPMN, EIP, and Lean Mapping stencil icons. Best for workflow automation, approva |
| `"byted-network"` | Configures ByteDance proxy, PyPI mirror, and the scoped git proxy for GitHub. Invoke when pip, Python dependency installs, git clone/push/fe |
| `bytedance-auth` | Explains and verifies ByteDance SSO login and personal cloud JWT (x-jwt-token) used by TiView and other ByteCloud frontends, and how to asso |
| `canvas` | Create spatial diagrams with free-positioned nodes using JSON format. Best for concept maps, knowledge graphs, and planning boards requiring |
| `ce-babysit-pr` | Babysits or watches an open GitHub PR until merge-ready, continuously reacting to review comments, CI failures, and routine base movement th |
| `ce-brainstorm` | 'Explore vague or ambitious ideas into a right-sized requirements-only unified plan. Use when the user wants to brainstorm, think through sc |
| `ce-code-review` | Structured code review for bugs, regressions, tests, and standards. Use before PRs or when asked for review; report-only by default, with ex |
| `ce-commit` | Create a git commit with a clear, value-communication message. Use when the user asks to commit/save staged or unstaged changes with a repo- |
| `ce-commit-push-pr` | Commit, push, and open a PR. Use when asked to ship/open a PR, or for PR-description-only flows like writing, rewriting, or describing a PR  |
| `ce-compound` | Document a recently solved problem as a durable repo learning, or capture project vocabulary in CONCEPTS.md. Use when capturing a learning a |
| `ce-compound-refresh` | Refresh the repo's captured learnings against the current codebase. Use when auditing stale, overlapping, superseded, or drifted learnings;  |
| `ce-debug` | 'Diagnosis loop for bugs and failing behavior. Use for errors, stack traces, regressions, failed tests, issue-tracker bugs, stuck investigat |
| `ce-doc-review` | Review requirements, plans, or specs with role-specific lenses. Use when the user wants to improve an existing planning document. |
| `ce-dogfood` | Hands-off, diff-scoped browser QA of the active branch: maps user flows, drives a real browser, autonomously fixes small breakages with regr |
| `ce-explain` | Create a durable, visual teaching artifact — plus an optional check-in (predict-then-reveal for diffs, corrected exercises) that makes it st |
| `ce-handoff` | Create a session handoff for another agent, or resume, find, and read any user-selected continuity source. Use when work or conversation mus |
| `ce-ideate` | Generate and evaluate grounded ideas. Use when the user asks for ideas, improvements, surprising options, or AI-generated directions before  |
| `ce-optimize` | Run metric-driven optimization loops. Use when improving measurable outcomes such as search relevance, clustering quality, build performance |
| `ce-plan` | Create structured plans for multi-step work, including software and non-software tasks. Use when asked to plan, break down implementation, p |
| `ce-polish` | Start the dev server, inspect the feature in browser, and iterate on polish. |
| `ce-pov` | Give a decisive, project-grounded point of view in the subject's own shape: a graded verdict on an external-adoption question, a holistic ta |
| `ce-product-pulse` | Generate time-windowed product pulse reports from configured signals. |
| `ce-promote` | Draft launch or promotion copy for a shipped feature. |
| `ce-proof` | Publish, read, comment on, or edit markdown in Proof. Use for Proof links, sharing specs/plans/drafts, or publish handoffs from planning wor |
| `ce-resolve-pr-feedback` | Resolve PR review feedback. Use when addressing review comments, resolving review threads, or fixing code-review feedback. |
| `ce-retune` | Retune a skill corpus for a new model, measurement-first: mine the run archive for a baseline, establish a noise floor, audit the corpus adv |
| `ce-riffrec-feedback-analysis` | Analyze Riffrec feedback captures from bundles or standalone recordings. Always load for `riffrec-*.zip`, `session.json` + `events.json` + ` |
| `ce-setup` | Check Compound Engineering health and repo-local config. |
| `ce-simplify-code` | Simplify recently changed code for clarity, reuse, quality, and efficiency while preserving behavior. Use for tidy/refactor passes; use ce-d |
| `ce-strategy` | Create or update STRATEGY.md. Use when starting a product, changing direction or roadmap, or when ce-ideate, ce-brainstorm, or ce-plan need  |
| `ce-sweep` | Sweep configured feedback sources (Slack, GitHub Issues; email experimental) for new items: acknowledge at source, analyze recordings, verif |
| `ce-test-browser` | Run browser tests for pages affected by the current branch or PR. |
| `ce-test-xcode` | Build and test iOS apps on simulator with XcodeBuildMCP. |
| `ce-work` | Execute a plan or concrete work prompt end-to-end. Use when implementing from a plan document, a spec path, or a clear build request; use ce |
| `ce-worktree` | Set up isolated git worktrees — create a new branch for fresh work, or attach a worktree to an existing branch/PR/commit to work on it in is |
| `cf-products-ci-performance` | Speed up and stabilize the cmake-foundation products CI (cmake-foundation-products) without weakening its gates. Use when a products run tak |
| `"clean-code-for-ai-agents"` | Writes agent-navigable, testable code with explicit context. Invoke when adding modules, restructuring code, or defining AI-agent coding sta |
| `cloud` | Create cloud provider architecture diagrams using PlantUML syntax with official AWS, Azure, GCP, and Alibaba Cloud service icons. Best for m |
| `data-analytics` | Create data pipeline and analytics architecture diagrams using PlantUML syntax with database/analytics stencil icons. Best for ETL pipelines |
| `deslop-please` | Diagnose and refactor Rust structure with pinned deslop-please. Use for module cycles, tangled ownership, field leaks, shallow APIs, or arch |
| `eval-design` | Assess component or system architecture with the eval-design applet and Archify. Use for architecture reviews, design scores, resource bound |
| `formal-verification` | Model and maintain core state invariants with TLA+/TLC, replay counterexamples in implementation tests, and derive copyable ASCII statechart |
| `"goal"` | Runs evidence-driven long-cycle goal loops. Invoke when success criteria are explicit or user asks to continue until the goal is met. |
| `"gordma-rdma-transfer"` | Benchmarks gordma RDMA transfer safely. Invoke when testing RDMA throughput or diagnosing gordma send/write/read failures between hosts. |
| `graphviz` | Create directed/undirected graphs using DOT language with automatic layout. Best for dependency trees, call graphs, package hierarchies, and |
| `"graphviz-state-machine"` | Creates WYSIWYG Graphviz DOT state-machine diagrams and verifies them in WebGraphviz. Invoke when ASCII graphs cannot express state clearly. |
| `ian-xiaohei-illustrations` | 生成 Ian 风格的中文正文配图。用于用户要求为中文文章、帖子、博客、Notion 文档、工作流文档、方法论、流程、结构、状态、隐喻或观点生成“怪诞”“小黑”“手绘”“正文配图”“文章插图”“配图建议”“shot list”“去标题/改图”等任务；默认使用小黑 IP、纯白手绘、少 |
| `infocard` | Create editorial-style information cards using HTML/CSS in Markdown. Best for knowledge summaries, data highlights, event announcements, and |
| `infographic` | Create template-based infographics with space-separated key-value syntax (NOT YAML). Best for KPI dashboards, timelines, roadmaps, SWOT anal |
| `iot` | Create IoT architecture diagrams using PlantUML syntax with device and sensor stencil icons. Best for smart home, industrial IoT (IIoT), fle |
| `kubai-icons` | Draw functional icons in the Kubai style. Use when a product UI needs a coherent icon set, hover-motion icons, or static SVG icons with laye |
| `layerfs-rust-dev` | Develop gw-pulse (a Rust + PostgreSQL service) inside a LayerFS Workspace so each task's source history, edits and throwaway build/test garb |
| `lfg` | Run the full autonomous shipping pipeline end-to-end, hands-off with no check-ins: plan, implement, review and fix, commit, push a branch, o |
| `microsoft-rust-guidelines` | Apply Microsoft's Pragmatic Rust Guidelines when writing, reviewing, or refactoring Rust code. Selects the relevant M-* rules by topic or id |
| `migrate-to-rust` | >- |
| `mindmap` | Create hierarchical mind maps using PlantUML @startmindmap syntax. Best for brainstorming, topic decomposition, study notes, and decision tr |
| `"minimal-config-design"` | Designs minimal production configuration surfaces. Invoke when adding options, reviewing SQL/runtime configs, or deciding defaults. |
| `network` | Create network topology diagrams using PlantUML syntax with mxgraph device icons (Cisco, Citrix, etc.). Best for LAN/WAN layouts, datacenter |
| `pele-diagrams` | Render Mermaid diagrams to SVG with Pele. Use when a Flowkit or product UI needs fast, responsive flowcharts, sequence, state, class, ER, ga |
| `query-latency-dag` | Reconstructs Tide query latency and ASCII operator DAGs from identity-bound metrics. Use for slow queries, metadata cost or latency distribu |
| `relax-rust-dev` | Evaluate and use Relax for fast Rust checks, JIT runs, and live tests in Flowkit. Use for Relax, Rust hot reload, or iteration speedups. Kee |
| `runtime-context-gate` | Prevents blind runtime tracing and false upgrade acceptance. Use when runtime evidence is missing, multiple jobs share a process, or process |
| `rust-engineering-taste` | Use whenever an Agent will write, modify, refactor, review, debug, explain, or port Rust code, including .rs files, Cargo manifests, public  |
| `security` | Create security architecture diagrams using PlantUML syntax with identity, encryption, firewall, and compliance stencil icons. Best for IAM  |
| `stateright-distributed-design` | Model distributed storage and coordination with Stateright. Use for quorum replication, leader handoff, durable acknowledgements, linearizab |
| `temporary-workspace` | Keep temporary work grouped by domain. Use when creating scratch scripts, logs, experiments, downloads, browser profiles, or review evidence |
| `"tide-gateway-logid"` | Generates Tide Gateway x-tt-logid locally. Invoke when gateway requests need client logid correlation or x-tt-logid headers. |
| `tide-gateway-node-control` | Operate fast gw-pulse resource-group routing. Use for scale-in/out and explicit restart/upgrade; load maintenance gates only for the latter. |
| `tide-gateway-query` | Runs bounded SQL through a fresh Tide Gateway query_text instance. Use for direct online Tide table or metrics queries. Do not reuse histori |
| `tide-metrics-analysis` | Analyzes Tide request metrics and extension data. Use for reason or logid, tide_function_stats, RuntimeInfo, and slow SQL investigations. |
| `trae-session-recall` | 'Recover the full context of a Trae/pi chat session from its session id. Use when given "session id: <hex>", asked to continue a previous se |
| `uml` | Create UML diagrams using PlantUML syntax. Best for software modeling — Class, Sequence, Activity, State Machine, Component, Use Case, and D |
| `vega` | Create data-driven charts with Vega-Lite (declarative) and Vega (programmatic). Best for statistical visualization of numeric data — bar, li |
| `"xiaohei-local"` | Renders deterministic local Xiaohei SVG illustrations. Invoke when image_gen is unavailable or Flowkit HTML reports need reproducible Xiaohe |
