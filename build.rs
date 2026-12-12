//! Build the vendored pidx/pgraph C libraries (pure C11, zero deps).
//! Sources live in vendor/pidx/ (snapshot of DavidMusk93/pidx v0.1.0);
//! upstream builds them with gcc, Fil-C (tests) and Zig LLVM (releases).

fn main() {
    println!("cargo:rerun-if-changed=vendor/pidx/src");
    println!("cargo:rerun-if-changed=vendor/pidx/include");
    cc::Build::new()
        .files([
            "vendor/pidx/src/common.c",
            "vendor/pidx/src/pidx.c",
            "vendor/pidx/src/pgraph.c",
        ])
        .include("vendor/pidx/include")
        .include("vendor/pidx/src")
        .warnings(true)
        .opt_level(3)
        .compile("pidx");
    println!("cargo:rustc-link-lib=m");
}
