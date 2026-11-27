use std::process::Command;

#[test]
fn calibrated_input_crosses_processes_and_fails_closed_on_replacement_or_death() {
    for iteration in 0..10 {
        let output = Command::new(env!("CARGO_BIN_EXE_pcvr-lab"))
            .arg("calibration-ipc-check")
            .output()
            .expect("cross-process harness starts");
        assert!(
            output.status.success(),
            "iteration={iteration} stdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("CALIBRATION_IPC_CHECK passed"));
        assert!(String::from_utf8_lossy(&output.stdout)
            .contains("Physical Quest alignment NOT validated"));
    }
}

#[test]
fn explicit_calibration_reaches_own_provider_poses_without_a_headset_or_system_runtime() {
    let output = Command::new(env!("CARGO_BIN_EXE_pcvr-lab"))
        .arg("calibration-check")
        .output()
        .expect("calibration harness starts");
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("CALIBRATION_CHECK passed"));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Physical Quest alignment NOT validated")
    );
}

#[test]
fn standalone_provider_obeys_its_controlled_headless_abi_without_a_system_runtime() {
    let output = Command::new(env!("CARGO_BIN_EXE_pcvr-lab"))
        .arg("provider-check")
        .output()
        .expect("provider harness starts");
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("PROVIDER_CHECK passed"));
}

#[test]
fn internal_loader_probe_refuses_an_implicit_system_runtime() {
    let output = Command::new(env!("CARGO_BIN_EXE_pcvr-lab"))
        .arg("loader-child")
        .env_remove("XR_RUNTIME_JSON")
        .output()
        .expect("guarded loader harness starts");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("requires the explicit own runtime manifest"));
}
