use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(snail_has_vaapi)");
    println!("cargo::rustc-check-cfg=cfg(snail_has_nvenc)");
    println!("cargo:rerun-if-changed=c/vaapi_dmabuf_enc.h");
    println!("cargo:rerun-if-changed=c/vaapi_dmabuf_enc.c");
    println!("cargo:rerun-if-changed=c/nvenc_cuda_enc.h");
    println!("cargo:rerun-if-changed=c/nvenc_cuda_enc.c");
    println!("cargo:rerun-if-changed=assets/cas_upscale.comp");
    println!("cargo:rerun-if-changed=assets/dynamic_sbs_nv12.comp");
    println!("cargo:rerun-if-changed=assets/sgsr1_edge_direction.glsl");
    println!("cargo:rerun-if-changed=assets/dynamic_sbs_nv12.spv");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        return;
    }

    let va_hdr = Path::new("/usr/include/va/va.h");
    let va_drm_hdr = Path::new("/usr/include/va/va_drm.h");
    if va_hdr.exists() && va_drm_hdr.exists() {
        let mut build = cc::Build::new();
        build.file("c/vaapi_dmabuf_enc.c").include("c");
        if Path::new("/usr/include/libdrm").exists() {
            build.include("/usr/include/libdrm");
        }
        build.compile("snail_vaapi_dmabuf_enc");
        println!("cargo:rustc-cfg=snail_has_vaapi");
        println!("cargo:rustc-link-lib=va");
        println!("cargo:rustc-link-lib=va-drm");
    }

    let nvenc_hdr = Path::new("/usr/include/ffnvcodec/nvEncodeAPI.h");
    if nvenc_hdr.exists() {
        println!("cargo:rerun-if-changed=/usr/include/ffnvcodec/nvEncodeAPI.h");
        let major = parse_nvenc_major_version(nvenc_hdr);
        if major.is_some_and(|v| v < 11) {
            println!(
                "cargo:warning=snail-gpu: ignoring /usr/include/ffnvcodec/nvEncodeAPI.h (NVENCAPI_MAJOR_VERSION={} < 11)",
                major.unwrap()
            );
        } else {
            cc::Build::new()
                .file("c/nvenc_cuda_enc.c")
                .include("c")
                .include("/usr/include/ffnvcodec")
                .compile("snail_nvenc_cuda_enc");
            println!("cargo:rustc-cfg=snail_has_nvenc");
            println!("cargo:rustc-link-lib=dl");
        }
    }
}

fn parse_nvenc_major_version(header: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(header).ok()?;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("#define") {
            let mut parts = rest.split_whitespace();
            if parts.next() == Some("NVENCAPI_MAJOR_VERSION") {
                return parts.next()?.parse::<u32>().ok();
            }
        }
    }
    None
}
