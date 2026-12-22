use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=csrc/font_engine.c");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj_path = out_dir.join("font_engine.o");
    let lib_path = out_dir.join("libfont_engine.a");

    let status = Command::new("gcc")
        .args([
            "-O3",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-I/usr/include/freetype2",
            "-I/usr/include/harfbuzz",
            "-c",
            "csrc/font_engine.c",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke gcc for csrc/font_engine.c");
    assert!(status.success(), "gcc failed compiling csrc/font_engine.c");

    let ar = Command::new("ar")
        .args(["crus"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar");
    assert!(ar.success(), "ar failed archiving libfont_engine.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=font_engine");
    println!("cargo:rustc-link-lib=dylib=freetype");
    println!("cargo:rustc-link-lib=dylib=harfbuzz");
    println!("cargo:rustc-link-lib=dylib=fontconfig");
}
