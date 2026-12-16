use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=embedded/go");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let goos = match os.as_str() {
        "macos" => "darwin",
        "ios" => "ios",
        "linux" => "linux",
        "windows" => "windows",
        other => panic!("unsupported target {other}"),
    };
    let goarch = match arch.as_str() {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => panic!("unsupported target {other}"),
    };
    for key in ["GO", "TSN_CC", "TSN_CGO_CFLAGS"] {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let go = env::var("GO").unwrap_or_else(|_| "go".into());
    let mut command = Command::new(go);
    command
        .current_dir("embedded/go")
        .args(["build", "-trimpath", "-buildmode=c-archive", "-o"])
        .arg(out.join("libtsn.a"))
        .arg(".")
        .env("CGO_ENABLED", "1")
        .env("GOOS", goos)
        .env("GOARCH", goarch);
    // Cross builds pass their C compiler through, for example the iOS SDK
    // clang from `xcrun --sdk iphoneos --find clang`.
    if let Ok(cc) = env::var("TSN_CC") {
        command.env("CC", cc);
    }
    if let Ok(flags) = env::var("TSN_CGO_CFLAGS") {
        command.env("CGO_CFLAGS", &flags).env("CGO_LDFLAGS", flags);
    }
    let status = command
        .status()
        .expect("run go (install Go 1.27.5 or later)");
    assert!(status.success(), "building the Go shim failed");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=tsn");
    match goos {
        "darwin" | "ios" => {
            println!("cargo:rustc-link-lib=framework=CoreFoundation");
            println!("cargo:rustc-link-lib=framework=Security");
            println!("cargo:rustc-link-lib=resolv");
        }
        "windows" => {
            println!("cargo:rustc-link-lib=ws2_32");
            println!("cargo:rustc-link-lib=winmm");
            println!("cargo:rustc-link-lib=ntdll");
        }
        _ => {
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=resolv");
        }
    }
}
