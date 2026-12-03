//! Compile src/mlx5/shim.c and link rdma-core statically.
//!
//! The libraries come from Debian's libibverbs-dev for the target architecture
//! (the Dockerfile installs it): libibverbs.a, libmlx5.a, and libnl, which
//! libibverbs uses. libmlx5 is linked whole: in a static build the provider
//! registers itself from a constructor, which the linker would otherwise drop
//! as unreferenced -- and libibverbs would then find no devices at all.

fn main() {
    println!("cargo:rerun-if-changed=src/mlx5/shim.c");

    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").expect("cargo sets the target arch");
    let triple = match arch.as_str() {
        "aarch64" => "aarch64-linux-gnu",
        "x86_64" => "x86_64-linux-gnu",
        other => panic!("unsupported target architecture {other}"),
    };
    let libdir = format!("/usr/lib/{triple}");

    cc::Build::new().file("src/mlx5/shim.c").include("/usr/include").warnings(true).compile("bf2s_shim");

    println!("cargo:rustc-link-search=native={libdir}");
    println!("cargo:rustc-link-lib=static:+whole-archive=mlx5");
    println!("cargo:rustc-link-lib=static=ibverbs");
    println!("cargo:rustc-link-lib=static=nl-route-3");
    println!("cargo:rustc-link-lib=static=nl-3");
}
