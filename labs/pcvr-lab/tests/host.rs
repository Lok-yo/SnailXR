use std::process::Command;

#[test]
fn actual_openxr_layer_uses_separate_process_pose_ipc_and_preserves_native_fallback() {
    let output = Command::new(env!("CARGO_BIN_EXE_pcvr-lab"))
        .arg("host-check")
        .output()
        .expect("host harness starts");
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("HOST_CHECK passed"));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("SnailXR projection metadata: accepted=1 no_projection=1 rejected=0 busy=0"),
        "successful projection metadata was not observed, or a non-success was admitted: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
