# Vendored pidx sources

Snapshot of https://github.com/DavidMusk93/pidx at commit 520a20c (v0.1.0),
vendored so ogit builds without network access. Build & test upstream with
`make test` (gcc), `make test-filc` (Fil-C), and `make release` (Zig LLVM);
ogit links the same C sources statically via build.rs (cc crate).
Refresh procedure: copy include/ + src/ from a newer upstream checkout and
update the commit reference above; ogit's e2e suite covers the FFI surface.
