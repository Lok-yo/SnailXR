use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use snail_codec::{parse_annex_b_access_units, AccessUnitDependency};
use snail_core::{ClockDomain, FrameId, TimestampNs};

const MAX_FRAMES: usize = 16;
const MAX_INPUT: usize = 16 * 1024 * 1024;
const MAX_ACCESS_UNIT: usize = 64 * 1024;
const MAX_DIAGNOSTIC: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HardwareAvcBackend {
    Vaapi { render_node: PathBuf },
    Vulkan { device_index: u32 },
}

pub struct EncoderFrame {
    pub frame_id: FrameId,
    pub source_time: TimestampNs,
    pub nv12: Vec<u8>,
}

pub struct EncodedAccessUnit {
    pub frame_id: FrameId,
    pub source_time: TimestampNs,
    pub dependency: AccessUnitDependency,
    pub bytes: Vec<u8>,
}

pub struct EncoderReport {
    pub backend: HardwareAvcBackend,
    pub access_units: Vec<EncodedAccessUnit>,
    pub input_bytes: usize,
    pub encoded_bytes: usize,
    /// Includes process/device initialization; not frame encode latency.
    pub finite_batch_time: Duration,
}

/// Explicit finite hardware experiment. No CPU codec fallback and no real-time
/// API promise: call from a lab/worker, never from an OpenXR frame callback.
pub fn encode_finite_avc(
    backend: HardwareAvcBackend,
    width: u32,
    height: u32,
    frames: &[EncoderFrame],
    timeout: Duration,
) -> Result<EncoderReport, String> {
    validate(width, height, frames, timeout)?;
    let mut command = build_command(&backend, width, height, frames.len());
    let started = Instant::now();
    let input: Vec<u8> = frames
        .iter()
        .flat_map(|frame| frame.nv12.iter().copied())
        .collect();
    let (output, diagnostic) = run_bounded(
        &mut command,
        &input,
        MAX_ACCESS_UNIT * frames.len(),
        timeout,
    )?;
    let table = parse_annex_b_access_units::<MAX_FRAMES>(&output).map_err(|error| {
        format!(
            "hardware output framing: {error}; {}",
            String::from_utf8_lossy(&diagnostic)
        )
    })?;
    if table.len() != frames.len() {
        return Err(format!(
            "hardware output count {} does not match input {}",
            table.len(),
            frames.len()
        ));
    }
    let mut access_units = Vec::with_capacity(frames.len());
    for (index, frame) in frames.iter().enumerate() {
        let bytes = table.bytes(&output, index).ok_or("missing encoded unit")?;
        if bytes.len() > MAX_ACCESS_UNIT || !all_idr_with_headers(bytes) {
            return Err("hardware output is oversized or lacks real IDR/SPS/PPS; no metadata-only recovery flags allowed".into());
        }
        access_units.push(EncodedAccessUnit {
            frame_id: frame.frame_id,
            source_time: frame.source_time,
            dependency: AccessUnitDependency::Independent,
            bytes: bytes.to_vec(),
        });
    }
    Ok(EncoderReport {
        backend,
        access_units,
        input_bytes: input.len(),
        encoded_bytes: output.len(),
        finite_batch_time: started.elapsed(),
    })
}

/// Laboratory-only bitstream verification by a bounded FFmpeg software decoder.
/// This does not provide an application decoder or a software encode fallback.
/// Returns the maximum NV12 byte difference from the supplied original frames.
pub fn verify_finite_avc_decode(
    report: &EncoderReport,
    width: u32,
    height: u32,
    originals: &[EncoderFrame],
    timeout: Duration,
) -> Result<u8, String> {
    validate(width, height, originals, timeout)?;
    if report.access_units.len() != originals.len() {
        return Err("decode verification count mismatch".into());
    }
    let mut input = Vec::new();
    for (unit, frame) in report.access_units.iter().zip(originals) {
        if unit.frame_id != frame.frame_id
            || unit.source_time != frame.source_time
            || unit.bytes.len() > MAX_ACCESS_UNIT
            || !all_idr_with_headers(&unit.bytes)
        {
            return Err("invalid verification identity/bitstream".into());
        }
        input.extend_from_slice(&unit.bytes);
    }
    let expected = originals
        .iter()
        .map(|frame| frame.nv12.len())
        .sum::<usize>();
    let mut command = Command::new("ffmpeg");
    command.args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-hwaccel",
        "none",
        "-c:v",
        "h264",
        "-f",
        "h264",
        "-i",
        "pipe:0",
        "-frames:v",
        &originals.len().to_string(),
        "-pix_fmt",
        "nv12",
        "-f",
        "rawvideo",
        "pipe:1",
    ]);
    let (decoded, _) = run_bounded(&mut command, &input, expected, timeout)?;
    if decoded.len() != expected {
        return Err("decoded dimensions/frame count differs from source".into());
    }
    Ok(decoded
        .iter()
        .zip(originals.iter().flat_map(|frame| &frame.nv12))
        .map(|(actual, expected)| actual.abs_diff(*expected))
        .max()
        .unwrap_or(0))
}

/// Laboratory-only verification of one actual encoded IDR's color VUI.
/// Uses bounded FFprobe pipes outside XR callbacks; never changes the stream
/// or overrides the Android driver's queried conversion parameters.
pub fn verify_avc_bt709_vui(unit: &EncodedAccessUnit, timeout: Duration) -> Result<(), String> {
    if unit.frame_id.get() == 0
        || unit.source_time.domain() != ClockDomain::Pc
        || unit.dependency != AccessUnitDependency::Independent
        || unit.bytes.len() > MAX_ACCESS_UNIT
        || !all_idr_with_headers(&unit.bytes)
        || timeout.is_zero()
        || timeout > Duration::from_secs(30)
    {
        return Err("invalid AVC color verification identity/bitstream/limits".into());
    }
    let mut command = Command::new("ffprobe");
    command.args([
        "-v",
        "error",
        "-f",
        "h264",
        "-i",
        "pipe:0",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=color_range,color_space,color_transfer,color_primaries",
        "-of",
        "default=noprint_wrappers=1",
    ]);
    let (output, _) = run_bounded(&mut command, &unit.bytes, 1024, timeout)?;
    if !has_bt709_limited_fields(&output) {
        return Err(format!(
            "encoded AVC VUI is not declared BT709 limited: {}",
            String::from_utf8_lossy(&output)
        ));
    }
    Ok(())
}

fn has_bt709_limited_fields(output: &[u8]) -> bool {
    let Ok(output) = std::str::from_utf8(output) else {
        return false;
    };
    let expected = [
        "color_range=tv",
        "color_space=bt709",
        "color_transfer=bt709",
        "color_primaries=bt709",
    ];
    output.lines().count() == expected.len()
        && expected
            .iter()
            .all(|field| output.lines().any(|line| line == *field))
}

fn validate(
    width: u32,
    height: u32,
    frames: &[EncoderFrame],
    timeout: Duration,
) -> Result<(), String> {
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|x| x.checked_mul(3))
        .map(|x| x / 2)
        .filter(|x| *x <= MAX_INPUT)
        .ok_or("NV12 extent exceeds bound")?;
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || frames.is_empty()
        || frames.len() > MAX_FRAMES
        || bytes
            .checked_mul(frames.len())
            .is_none_or(|x| x > MAX_INPUT)
        || timeout.is_zero()
        || timeout > Duration::from_secs(30)
    {
        return Err("invalid finite hardware encoder limits".into());
    }
    let mut previous = None;
    for frame in frames {
        if frame.nv12.len() != bytes
            || frame.frame_id.get() == 0
            || frame.source_time.domain() != ClockDomain::Pc
            || previous.is_some_and(|(id, time)| {
                frame.frame_id <= id || frame.source_time.as_nanos() < time
            })
        {
            return Err(
                "invalid/duplicate/reordered encoder frame identity, domain or length".into(),
            );
        }
        previous = Some((frame.frame_id, frame.source_time.as_nanos()));
    }
    Ok(())
}

fn build_command(backend: &HardwareAvcBackend, width: u32, height: u32, frames: usize) -> Command {
    build_command_inner(backend, width, height, Some(frames), "h264")
}

pub(crate) fn build_streaming_command(
    backend: &HardwareAvcBackend,
    width: u32,
    height: u32,
) -> Command {
    build_command_inner(backend, width, height, None, "avi")
}

fn build_command_inner(
    backend: &HardwareAvcBackend,
    width: u32,
    height: u32,
    frames: Option<usize>,
    container: &str,
) -> Command {
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-nostdin", "-loglevel", "warning"]);
    match backend {
        HardwareAvcBackend::Vaapi { render_node } => {
            command.arg("-vaapi_device").arg(render_node);
        }
        HardwareAvcBackend::Vulkan { device_index } => {
            command.args([
                "-init_hw_device",
                &format!("vulkan=snailgpu:{device_index}"),
                "-filter_hw_device",
                "snailgpu",
            ]);
        }
    }
    if frames.is_none() {
        // Raw input dimensions/rate are explicit. Do not collect a probe FIFO
        // or discard a first probe frame with the nobuffer input flag.
        command.args([
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-fpsprobesize",
            "0",
        ]);
    }
    command.args([
        "-f",
        "rawvideo",
        "-pixel_format",
        "nv12",
        "-video_size",
        &format!("{width}x{height}"),
        "-framerate",
        "30",
        "-color_range",
        "tv",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-i",
        "pipe:0",
        "-vf",
        "hwupload",
    ]);
    match backend {
        HardwareAvcBackend::Vaapi { .. } => {
            command.args([
                "-c:v",
                "h264_vaapi",
                "-low_power",
                "1",
                "-rc_mode",
                "CQP",
                "-qp",
                "24",
                "-aud",
                "1",
                "-coder",
                "vlc",
            ]);
        }
        HardwareAvcBackend::Vulkan { .. } => {
            command.args([
                "-c:v",
                "h264_vulkan",
                "-rc_mode",
                "cqp",
                "-qp",
                "24",
                "-tune",
                "ull",
                "-coder",
                "vlc",
            ]);
        }
    }
    command.args([
        "-profile:v",
        "constrained_baseline",
        "-bf",
        "0",
        "-g",
        "1",
        "-async_depth",
        "1",
    ]);
    // CPU staging and raw input declare BT709 limited range. Ensure those
    // existing declarations reach the AVC SPS VUI even when the hardware
    // backend omits them. Header-only bitstream metadata, not software encode
    // or a decoder-side override of its actual queried YCbCr conversion key.
    command.args([
        "-bsf:v",
        "h264_metadata=video_full_range_flag=0:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1",
    ]);
    if let Some(frames) = frames {
        command.args(["-frames:v", &frames.to_string()]);
    } else {
        command.args(["-fps_mode", "passthrough", "-an"]);
    }
    command.args(["-flush_packets", "1", "-f", container, "pipe:1"]);
    command
}

struct OwnedProcess(Child);
impl Drop for OwnedProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Nonblocking pipe pump: finite byte caps plus one deadline for the entire
/// process. stderr/stdout are drained together so neither can deadlock stdin.
fn run_bounded(
    command: &mut Command,
    input: &[u8],
    output_limit: usize,
    timeout: Duration,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut process = OwnedProcess(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("start hardware encoder: {error}"))?,
    );
    let mut stdin = process.0.stdin.take();
    let mut stdout = process.0.stdout.take().ok_or("missing encoder stdout")?;
    let mut stderr = process.0.stderr.take().ok_or("missing encoder stderr")?;
    for fd in [
        stdin.as_ref().ok_or("missing encoder stdin")?.as_raw_fd(),
        stdout.as_raw_fd(),
        stderr.as_raw_fd(),
    ] {
        nonblocking(fd)?;
    }
    let mut output = Vec::with_capacity(output_limit);
    let mut diagnostic = Vec::with_capacity(MAX_DIAGNOSTIC);
    let mut sent = 0;
    let mut output_eof = false;
    let mut diagnostic_eof = false;
    let started = Instant::now();
    loop {
        if started.elapsed() >= timeout {
            return Err(
                "hardware encoder whole-process deadline expired; owned process terminated".into(),
            );
        }
        if let Some(writer) = stdin.as_mut() {
            if sent == input.len() {
                stdin = None;
            } else {
                match writer.write(&input[sent..]) {
                    Ok(0) => return Err("encoder stdin made no progress".into()),
                    Ok(count) => sent += count,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        // Keep draining diagnostics if the encoder rejected input.
                        stdin = None;
                        if error.kind() != std::io::ErrorKind::BrokenPipe {
                            return Err(error.to_string());
                        }
                    }
                }
            }
        }
        read_available(&mut stdout, &mut output, output_limit, &mut output_eof)?;
        read_available(
            &mut stderr,
            &mut diagnostic,
            MAX_DIAGNOSTIC,
            &mut diagnostic_eof,
        )?;
        if let Some(status) = process.0.try_wait().map_err(|error| error.to_string())? {
            if output_eof && diagnostic_eof {
                if !status.success() || sent != input.len() {
                    return Err(format!(
                        "hardware encoder failed ({status}, sent={sent}/{}): {}",
                        input.len(),
                        String::from_utf8_lossy(&diagnostic)
                    ));
                }
                return Ok((output, diagnostic));
            }
        }
        let mut descriptors = [
            libc::pollfd {
                fd: stdin.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLOUT,
                revents: 0,
            },
            libc::pollfd {
                fd: if output_eof { -1 } else { stdout.as_raw_fd() },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if diagnostic_eof {
                    -1
                } else {
                    stderr.as_raw_fd()
                },
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: descriptors reference three initialized, owned pipe fds (or
        // -1 ignored entries). Short finite poll belongs only to this lab worker.
        let polled = unsafe {
            libc::poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as libc::nfds_t,
                5,
            )
        };
        if polled < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error().to_string());
        }
    }
}

pub(crate) fn nonblocking(fd: std::os::fd::RawFd) -> Result<(), String> {
    // SAFETY: fd belongs to a live owned process pipe. F_GETFL/F_SETFL preserve
    // its existing status flags and add O_NONBLOCK; no lifetime changes.
    let result = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            -1
        } else {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK)
        }
    };
    if result < 0 {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

fn read_available(
    reader: &mut impl Read,
    destination: &mut Vec<u8>,
    limit: usize,
    eof: &mut bool,
) -> Result<(), String> {
    if *eof {
        return Ok(());
    }
    let mut buffer = [0; 4096];
    // Bound each scheduling pass, even if a peer produces indefinitely.
    for _ in 0..16 {
        match reader.read(&mut buffer) {
            Ok(0) => {
                *eof = true;
                break;
            }
            Ok(count) => {
                if destination
                    .len()
                    .checked_add(count)
                    .is_none_or(|size| size > limit)
                {
                    return Err("encoder output/diagnostic byte cap exceeded".into());
                }
                destination.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

pub(crate) fn all_idr_with_headers(bytes: &[u8]) -> bool {
    let mut idr = false;
    let mut sps = false;
    let mut pps = false;
    for index in 0..bytes.len().saturating_sub(3) {
        let offset = if bytes.get(index..index + 4) == Some(&[0, 0, 0, 1]) {
            Some(index + 4)
        } else if bytes.get(index..index + 3) == Some(&[0, 0, 1]) {
            Some(index + 3)
        } else {
            None
        };
        if let Some(header) = offset.and_then(|offset| bytes.get(offset)) {
            match header & 0x1f {
                1..=4 => return false,
                5 => idr = true,
                7 => sps = true,
                8 => pps = true,
                _ => {}
            }
        }
    }
    idr && sps && pps
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn color_vui_check_requires_every_explicit_field_once() {
        let fields =
            b"color_range=tv\ncolor_space=bt709\ncolor_transfer=bt709\ncolor_primaries=bt709\n";
        assert!(has_bt709_limited_fields(fields));
        for invalid in [
            "color_range=pc\ncolor_space=bt709\ncolor_transfer=bt709\ncolor_primaries=bt709\n",
            "color_range=tv\ncolor_space=bt709\ncolor_transfer=unknown\ncolor_primaries=bt709\n",
            "color_range=tv\ncolor_space=bt709\ncolor_transfer=bt709\n",
            "color_range=tv\ncolor_space=bt709\ncolor_transfer=bt709\ncolor_primaries=bt709\ncolor_range=tv\n",
        ] {
            assert!(!has_bt709_limited_fields(invalid.as_bytes()));
        }
        assert!(!has_bt709_limited_fields(&[0xff]));
    }

    #[test]
    fn color_vui_check_rejects_invalid_input_before_spawning_ffprobe() {
        let mut unit = EncodedAccessUnit {
            frame_id: FrameId::new(0),
            source_time: TimestampNs::new(ClockDomain::Pc, 1),
            dependency: AccessUnitDependency::Independent,
            bytes: vec![0, 0, 1, 7, 1, 0, 0, 1, 8, 1, 0, 0, 1, 5, 1],
        };
        assert!(verify_avc_bt709_vui(&unit, Duration::from_secs(1))
            .is_err_and(|error| error.starts_with("invalid AVC color")));
        unit.frame_id = FrameId::new(1);
        unit.source_time = TimestampNs::new(ClockDomain::Headset, 1);
        assert!(verify_avc_bt709_vui(&unit, Duration::from_secs(1))
            .is_err_and(|error| error.starts_with("invalid AVC color")));
        unit.source_time = TimestampNs::new(ClockDomain::Pc, 1);
        unit.bytes.clear();
        assert!(verify_avc_bt709_vui(&unit, Duration::from_secs(1))
            .is_err_and(|error| error.starts_with("invalid AVC color")));
    }

    #[test]
    fn profiles_never_select_a_software_encoder_or_b_frame_queue() {
        for backend in [
            HardwareAvcBackend::Vaapi {
                render_node: "/dev/dri/renderD128".into(),
            },
            HardwareAvcBackend::Vulkan { device_index: 0 },
        ] {
            for command in [
                build_command(&backend, 128, 64, 4),
                build_streaming_command(&backend, 640, 360),
            ] {
                let arguments: Vec<_> = command
                    .get_args()
                    .map(|x| x.to_string_lossy().into_owned())
                    .collect();
                assert!(!arguments.iter().any(|x| x.contains("libx264")));
                assert!(arguments.windows(2).any(|x| x == ["-bf", "0"]));
                assert!(arguments.windows(2).any(|x| x == ["-async_depth", "1"]));
                assert!(arguments.windows(2).any(|x| x == [
                    "-bsf:v",
                    "h264_metadata=video_full_range_flag=0:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1",
                ]));
            }
        }
    }
    #[test]
    fn validation_rejects_unbounded_duplicate_and_wrong_domain_inputs_before_spawn() {
        let frame = EncoderFrame {
            frame_id: FrameId::new(1),
            source_time: TimestampNs::new(ClockDomain::Pc, 1),
            nv12: vec![0; 12],
        };
        assert!(validate(4, 2, &[frame], Duration::from_secs(1)).is_ok());
        let frames: Vec<_> = (0..17)
            .map(|_| EncoderFrame {
                frame_id: FrameId::new(1),
                source_time: TimestampNs::new(ClockDomain::Pc, 1),
                nv12: vec![0; 12],
            })
            .collect();
        assert!(validate(4, 2, &frames, Duration::from_secs(1)).is_err());
        assert!(validate(4, 2, &frames[..2], Duration::from_secs(1)).is_err());
        assert!(validate(0, 2, &[], Duration::from_secs(1)).is_err());
    }
    #[test]
    fn bitstream_recovery_requires_real_idr_and_parameter_sets() {
        assert!(all_idr_with_headers(&[
            0, 0, 1, 7, 1, 0, 0, 1, 8, 1, 0, 0, 1, 5, 1
        ]));
        assert!(!all_idr_with_headers(&[0, 0, 1, 5, 1]));
        assert!(!all_idr_with_headers(&[
            0, 0, 1, 7, 1, 0, 0, 1, 8, 1, 0, 0, 1, 1, 1
        ]));
    }
    #[test]
    fn stalled_child_is_terminated_at_a_whole_process_deadline() {
        let started = Instant::now();
        let result = run_bounded(
            Command::new("sleep").arg("1"),
            &[],
            4096,
            Duration::from_millis(25),
        );
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn process_output_has_a_byte_cap_even_before_it_exits() {
        let result = run_bounded(
            Command::new("printf").arg("oversized output"),
            &[],
            4,
            Duration::from_secs(1),
        );
        assert!(result.is_err_and(|error| error.contains("byte cap")));
    }

    #[test]
    fn bitstream_verification_rejects_invalid_identity_before_starting_a_decoder() {
        let source = EncoderFrame {
            frame_id: FrameId::new(1),
            source_time: TimestampNs::new(ClockDomain::Pc, 1),
            nv12: vec![0; 12],
        };
        let report = EncoderReport {
            backend: HardwareAvcBackend::Vaapi {
                render_node: "/not/a/device".into(),
            },
            access_units: vec![EncodedAccessUnit {
                frame_id: FrameId::new(2),
                source_time: source.source_time,
                dependency: AccessUnitDependency::Independent,
                bytes: vec![0, 0, 1, 7, 1, 0, 0, 1, 8, 1, 0, 0, 1, 5, 1],
            }],
            input_bytes: 12,
            encoded_bytes: 15,
            finite_batch_time: Duration::ZERO,
        };
        assert!(
            verify_finite_avc_decode(&report, 4, 2, &[source], Duration::from_secs(1)).is_err()
        );
    }
}
