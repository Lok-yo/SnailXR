//! Optional socket-queue observations isolated from portable transport code.

use std::fmt;
use std::net::{SocketAddr, UdpSocket};

#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::{self, Read};

#[cfg(target_os = "linux")]
const PROC_FILE_BYTES_LIMIT: u64 = 256 * 1024;

/// Platform backend used for best-effort socket queue observations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SocketDiagnosticsBackend {
    LinuxProcUdp,
    UnsupportedPlatform,
}

impl SocketDiagnosticsBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxProcUdp => "linux_proc_udp",
            Self::UnsupportedPlatform => "unsupported",
        }
    }
}

/// Bounded summary sampled from one UDP socket without changing its behavior.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SocketQueueReport {
    pub backend: SocketDiagnosticsBackend,
    pub samples_attempted: u64,
    pub samples_observed: u64,
    pub sample_failures: u64,
    pub maximum_transmit_queue_bytes: Option<u64>,
    pub maximum_receive_queue_bytes: Option<u64>,
    pub initial_kernel_drops: Option<u64>,
    pub final_kernel_drops: Option<u64>,
}

impl SocketQueueReport {
    pub fn kernel_drop_delta(self) -> Option<u64> {
        Some(
            self.final_kernel_drops?
                .saturating_sub(self.initial_kernel_drops?),
        )
    }
}

impl fmt::Display for SocketQueueReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "socket_backend={} socket_samples_attempted={} socket_samples_observed={} socket_sample_failures={} socket_tx_queue_peak=",
            self.backend.as_str(),
            self.samples_attempted,
            self.samples_observed,
            self.sample_failures,
        )?;
        write_optional(formatter, self.maximum_transmit_queue_bytes)?;
        write!(formatter, " socket_rx_queue_peak=")?;
        write_optional(formatter, self.maximum_receive_queue_bytes)?;
        write!(formatter, " socket_kernel_drop_delta=")?;
        write_optional(formatter, self.kernel_drop_delta())
    }
}

fn write_optional(formatter: &mut fmt::Formatter<'_>, value: Option<u64>) -> fmt::Result {
    match value {
        Some(value) => write!(formatter, "{value}"),
        None => write!(formatter, "na"),
    }
}

/// Fixed-state sampler; it retains no per-sample history.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SocketQueueSampler {
    local_address: SocketAddr,
    report: SocketQueueReport,
}

impl SocketQueueSampler {
    pub fn new(socket: &UdpSocket) -> Self {
        let local_address = socket
            .local_addr()
            .unwrap_or_else(|_| "0.0.0.0:0".parse().expect("constant address is valid"));
        Self::from_local_address(local_address)
    }

    pub fn from_local_address(local_address: SocketAddr) -> Self {
        let backend = if cfg!(target_os = "linux") {
            SocketDiagnosticsBackend::LinuxProcUdp
        } else {
            SocketDiagnosticsBackend::UnsupportedPlatform
        };
        let mut sampler = Self {
            local_address,
            report: SocketQueueReport {
                backend,
                samples_attempted: 0,
                samples_observed: 0,
                sample_failures: 0,
                maximum_transmit_queue_bytes: None,
                maximum_receive_queue_bytes: None,
                initial_kernel_drops: None,
                final_kernel_drops: None,
            },
        };
        sampler.sample();
        sampler
    }

    pub fn sample(&mut self) {
        if self.report.backend == SocketDiagnosticsBackend::UnsupportedPlatform {
            return;
        }
        self.report.samples_attempted = self.report.samples_attempted.saturating_add(1);
        match read_socket_queues(self.local_address) {
            Some(observation) => {
                self.report.samples_observed = self.report.samples_observed.saturating_add(1);
                self.report.maximum_transmit_queue_bytes = Some(
                    self.report
                        .maximum_transmit_queue_bytes
                        .unwrap_or(0)
                        .max(observation.transmit_queue_bytes),
                );
                self.report.maximum_receive_queue_bytes = Some(
                    self.report
                        .maximum_receive_queue_bytes
                        .unwrap_or(0)
                        .max(observation.receive_queue_bytes),
                );
                self.report
                    .initial_kernel_drops
                    .get_or_insert(observation.kernel_drops);
                self.report.final_kernel_drops = Some(observation.kernel_drops);
            }
            None => {
                self.report.sample_failures = self.report.sample_failures.saturating_add(1);
            }
        }
    }

    pub fn finish(mut self) -> SocketQueueReport {
        self.sample();
        self.report
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct QueueObservation {
    transmit_queue_bytes: u64,
    receive_queue_bytes: u64,
    kernel_drops: u64,
}

#[cfg(target_os = "linux")]
fn read_socket_queues(local_address: SocketAddr) -> Option<QueueObservation> {
    let path = if local_address.is_ipv4() {
        "/proc/net/udp"
    } else {
        "/proc/net/udp6"
    };
    let mut contents = String::new();
    File::open(path)
        .ok()?
        .take(PROC_FILE_BYTES_LIMIT)
        .read_to_string(&mut contents)
        .ok()?;
    find_unique_port_observation(&contents, local_address.port()).ok()
}

#[cfg(not(target_os = "linux"))]
fn read_socket_queues(_local_address: SocketAddr) -> Option<QueueObservation> {
    None
}

#[cfg(target_os = "linux")]
fn find_unique_port_observation(contents: &str, port: u16) -> io::Result<QueueObservation> {
    let mut matching = contents
        .lines()
        .filter_map(|line| parse_proc_udp_line(line, port));
    let observation = matching
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "UDP socket row not found"))?;
    if matching.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "UDP socket port was ambiguous",
        ));
    }
    Ok(observation)
}

#[cfg(target_os = "linux")]
fn parse_proc_udp_line(line: &str, expected_port: u16) -> Option<QueueObservation> {
    let fields: Vec<_> = line.split_whitespace().collect();
    let local = fields.get(1)?;
    let (_, port) = local.rsplit_once(':')?;
    if u16::from_str_radix(port, 16).ok()? != expected_port {
        return None;
    }
    let queues = fields.get(4)?;
    let (transmit, receive) = queues.split_once(':')?;
    Some(QueueObservation {
        transmit_queue_bytes: u64::from_str_radix(transmit, 16).ok()?,
        receive_queue_bytes: u64::from_str_radix(receive, 16).ok()?,
        kernel_drops: fields.last()?.parse().ok()?,
    })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

    #[cfg(target_os = "linux")]
    use super::{find_unique_port_observation, parse_proc_udp_line, QueueObservation};
    use super::{SocketDiagnosticsBackend, SocketQueueSampler};

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_udp_line_exposes_queues_and_drop_counter() {
        let line = "42: 0100007F:9A1B 00000000:0000 07 00000020:00001200 00:00000000 00000000 1000 0 12345 2 0000000000000000 7";
        assert_eq!(
            parse_proc_udp_line(line, 0x9a1b),
            Some(QueueObservation {
                transmit_queue_bytes: 0x20,
                receive_queue_bytes: 0x1200,
                kernel_drops: 7,
            })
        );
        assert_eq!(parse_proc_udp_line(line, 1), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn duplicate_port_rows_are_rejected_as_ambiguous() {
        let line = "42: 0100007F:9A1B 00000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 12345 2 0000000000000000 0";
        let contents = format!("{line}\n{line}\n");
        assert!(find_unique_port_observation(&contents, 0x9a1b).is_err());
    }

    #[test]
    fn sampler_is_bounded_and_platform_support_is_explicit() {
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .expect("localhost UDP socket must bind");
        let mut sampler = SocketQueueSampler::new(&socket);
        sampler.sample();
        let report = sampler.finish();
        if cfg!(target_os = "linux") {
            assert_eq!(report.backend, SocketDiagnosticsBackend::LinuxProcUdp);
            assert!(report.samples_attempted >= 3);
        } else {
            assert_eq!(
                report.backend,
                SocketDiagnosticsBackend::UnsupportedPlatform
            );
            assert_eq!(report.samples_attempted, 0);
        }
    }
}
