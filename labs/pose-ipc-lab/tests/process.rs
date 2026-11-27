use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn slow_separate_process_reads_newest_pose_without_a_fifo_backlog() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time follows the epoch")
        .as_nanos();
    let socket = std::env::temp_dir().join(format!(
        "snailxr-pose-ipc-{}-{unique}.sock",
        std::process::id()
    ));
    let binary = env!("CARGO_BIN_EXE_pose-ipc-lab");
    let server = Command::new(binary)
        .args([
            "serve",
            socket.to_str().expect("temporary socket path is UTF-8"),
            "120",
            "1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("synthetic publisher process starts");
    let mut server = ChildGuard(server);
    let stdout = server.0.stdout.take().expect("server stdout is piped");
    let mut reader = BufReader::new(stdout);
    let mut ready = String::new();
    reader
        .read_line(&mut ready)
        .expect("server readiness line is readable");
    assert!(ready.starts_with("READY socket="), "{ready}");

    let client = Command::new(binary)
        .args([
            "consume",
            socket.to_str().expect("temporary socket path is UTF-8"),
            "20",
            "8",
        ])
        .output()
        .expect("separate slow consumer process runs");
    assert!(
        client.status.success(),
        "{}",
        String::from_utf8_lossy(&client.stderr)
    );
    let client_report = String::from_utf8(client.stdout).expect("client report is UTF-8");
    assert!(client_report.contains("updated="), "{client_report}");
    let skipped = parse_report_value(&client_report, "skipped_updates=");
    assert!(
        skipped > 0,
        "consumer did not skip stale history: {client_report}"
    );

    let mut server_tail = String::new();
    reader
        .read_to_string(&mut server_tail)
        .expect("server report is readable after disconnect");
    let status = server.0.wait().expect("server process exits cleanly");
    assert!(status.success(), "{server_tail}");
    assert!(server_tail.contains("replaced=119"), "{server_tail}");
    let _ = fs::remove_file(socket);
}

fn parse_report_value(report: &str, name: &str) -> u64 {
    let value = report
        .split_whitespace()
        .find_map(|field| field.strip_prefix(name))
        .unwrap_or_else(|| panic!("missing {name} in report: {report}"));
    value.parse().expect("report value is numeric")
}
