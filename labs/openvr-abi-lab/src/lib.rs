//! Path utilities for invoking the compiled OpenVR C++ ABI + Vulkan probe.

use std::path::{Path, PathBuf};

pub const OPENVR_ABI_PROBE_BIN: &str = env!("OPENVR_ABI_PROBE_BIN");

pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}
