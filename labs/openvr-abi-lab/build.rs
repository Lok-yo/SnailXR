use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=cpp/openvr_abi_probe.cpp");
    println!("cargo:rerun-if-changed=cpp/capi_probe.c");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR missing"));
    let obj_c = out_dir.join("capi_probe.o");
    let bin = out_dir.join("openvr_abi_probe");

    let cc_status = Command::new("gcc")
        .args(["-std=c11", "-O2", "-Wall", "-Wextra", "-c"])
        .arg("cpp/capi_probe.c")
        .arg("-o")
        .arg(&obj_c)
        .status()
        .expect("failed to invoke gcc for capi_probe.c");
    assert!(cc_status.success(), "gcc failed compiling cpp/capi_probe.c");

    let cxx_status = Command::new("g++")
        .args(["-std=c++17", "-O2", "-Wall", "-Wextra"])
        .arg("cpp/openvr_abi_probe.cpp")
        .arg(&obj_c)
        .arg("-o")
        .arg(&bin)
        .args(["-lopenvr_api", "-lvulkan", "-ldl"])
        .status()
        .expect("failed to invoke g++ for openvr_abi_probe.cpp");
    assert!(
        cxx_status.success(),
        "g++ failed building cpp/openvr_abi_probe.cpp (requires openvr headers/libopenvr_api & vulkan)"
    );

    println!("cargo:rustc-env=OPENVR_ABI_PROBE_BIN={}", bin.display());
}
