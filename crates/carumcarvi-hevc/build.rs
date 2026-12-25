use std::{env, fs, path::PathBuf};

fn main() {
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let is_msvc = target_env == "msvc";
    let is_x86_64 = target_arch == "x86_64";
    let is_windows = target_os == "windows";

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native");
    println!("cargo:rerun-if-changed=vendor");

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR missing"));
    let vendor = PathBuf::from("vendor").join("libde265");
    let libde265_dir = vendor.join("libde265");

    fs::create_dir_all(out.join("libde265")).expect("create OUT_DIR/libde265");

    let mut config = String::new();
    if is_windows {
        config.push_str("#define HAVE_MALLOC_H 1\n");
    } else {
        config.push_str("#define HAVE_POSIX_MEMALIGN 1\n");
        if target_os == "linux" {
            config.push_str("#define HAVE_MALLOC_H 1\n");
        }
    }
    if is_x86_64 {
        config.push_str("#define HAVE_SSE4_1 1\n");
    }
    fs::write(out.join("config.h"), config).expect("write config.h");

    let version = fs::read_to_string(libde265_dir.join("de265-version.h.in"))
        .expect("read de265-version.h.in")
        .replace("@NUMERIC_VERSION@", "0x01010300")
        .replace("@PACKAGE_VERSION@", "1.1.3");
    fs::write(out.join("libde265").join("de265-version.h"), version)
        .expect("write de265-version.h");

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .opt_level(2)
        .debug(false)
        .warnings(false)
        .include(&out)
        .include(&vendor)
        .include(&libde265_dir)
        .define("HAVE_CONFIG_H", "1")
        .define("LIBDE265_STATIC_BUILD", "1")
        .define("NDEBUG", "1");

    if is_msvc {
        let crt_static = env::var("CARGO_CFG_TARGET_FEATURE")
            .unwrap_or_default()
            .split(',')
            .any(|feature| feature == "crt-static");
        build
            .static_crt(crt_static)
            .define("NOMINMAX", "1")
            .define("_CRT_SECURE_NO_WARNINGS", "1")
            .flag("/EHsc")
            .flag("/utf-8");
    }

    for source in [
        "alloc_pool",
        "bitstream",
        "cabac",
        "contextmodel",
        "de265",
        "deblock",
        "decctx",
        "dpb",
        "fallback-dct",
        "fallback-deblk",
        "fallback-intrapred",
        "fallback-motion",
        "fallback",
        "image-io",
        "image",
        "intrapred",
        "md5",
        "motion",
        "nal-parser",
        "nal",
        "pps",
        "quality",
        "refpic",
        "sao",
        "scan",
        "sei",
        "slice",
        "sps",
        "threads",
        "transform",
        "util",
        "visualize",
        "vps",
        "vui",
    ] {
        build.file(libde265_dir.join(format!("{source}.cc")));
    }

    if is_x86_64 {
        if !is_msvc {
            build.flag("-msse4.1");
        }
        for source in ["sse", "sse-dct", "sse-deblk", "sse-intrapred", "sse-motion"] {
            build.file(libde265_dir.join("x86").join(format!("{source}.cc")));
        }
    }

    build
        .file(PathBuf::from("native").join("bridge.cc"))
        .compile("carumcarvi_de265");

    if is_windows {
        let mut cond = cc::Build::new();
        cond.warnings(false)
            .opt_level(2)
            .debug(false)
            .define("_CRT_SECURE_NO_WARNINGS", "1")
            .file(vendor.join("extra").join("win32cond.c"));
        if is_msvc {
            let crt_static = env::var("CARGO_CFG_TARGET_FEATURE")
                .unwrap_or_default()
                .split(',')
                .any(|feature| feature == "crt-static");
            cond.static_crt(crt_static);
        }
        cond.compile("carumcarvi_de265_win32");
    } else if target_os == "linux" {
        println!("cargo:rustc-link-lib=pthread");
    }
}
