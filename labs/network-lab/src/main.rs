//! SnailXR M4 PC-to-PC network baseline.

mod baseline;
mod flow;
mod socket_diag;
mod traffic;
mod video;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use baseline::{
    bind_server, run_adaptive_client, run_adaptive_self_test, run_adaptive_server, run_client,
    run_competing_adaptive_client, run_competing_adaptive_server, run_competing_fixed_client,
    run_competing_fixed_server, run_competing_self_test, run_impaired_adaptive_client,
    run_impaired_adaptive_server, run_impaired_fixed_client, run_impaired_fixed_server,
    run_impairment_self_test, run_self_test, run_server, run_soak_client, run_soak_self_test,
    run_soak_server, ClientReport, LabResult, ServerReport, SoakConfig, SYNC_PROBES,
};
use traffic::CompetingTrafficConfig;

const DEFAULT_COMPETING_PORT: u16 = 39_452;

fn main() -> LabResult<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.as_slice() {
        [] => run_self_test(SYNC_PROBES),
        [command] if command == "self-test" => run_self_test(SYNC_PROBES),
        [command] if command == "soak" => {
            run_soak_self_test(SYNC_PROBES, SoakConfig::m4_default())
        }
        [command, frames, frame_bytes, pacing] if command == "soak" => run_soak_self_test(
            SYNC_PROBES,
            parse_soak_config(frames, frame_bytes, pacing)?,
        ),
        [command] if command == "adaptive" => {
            run_adaptive_self_test(SYNC_PROBES, SoakConfig::m4_default())
        }
        [command, frames, frame_bytes, pacing] if command == "adaptive" => {
            run_adaptive_self_test(
                SYNC_PROBES,
                parse_soak_config(frames, frame_bytes, pacing)?,
            )
        }
        [command] if command == "impairment" => {
            run_impairment_self_test(SYNC_PROBES, SoakConfig::m4h_default())
        }
        [command, frames, frame_bytes, pacing] if command == "impairment" => {
            run_impairment_self_test(
                SYNC_PROBES,
                parse_soak_config(frames, frame_bytes, pacing)?,
            )
        }
        [command] if command == "competition" => run_competing_self_test(
            SYNC_PROBES,
            SoakConfig::m4h_default(),
            CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
        ),
        [
            command,
            frames,
            frame_bytes,
            pacing,
            traffic_port,
            traffic_bytes,
            traffic_pacing,
            traffic_duration,
        ] if command == "competition" => run_competing_self_test(
            SYNC_PROBES,
            parse_soak_config(frames, frame_bytes, pacing)?,
            parse_competing_config(
                traffic_port,
                traffic_bytes,
                traffic_pacing,
                traffic_duration,
            )?,
        ),
        [command] if command == "server" => run_server_command(default_address()),
        [command, address] if command == "server" => run_server_command(address.parse()?),
        [command] if command == "client" => {
            let report = run_client(default_address(), SYNC_PROBES)?;
            print_client_report(&report);
            Ok(())
        }
        [command, address] if command == "client" => {
            let report = run_client(address.parse()?, SYNC_PROBES)?;
            print_client_report(&report);
            Ok(())
        }
        [command] if command == "soak-server" => {
            run_soak_server_command(default_address(), SoakConfig::m4_default())
        }
        [command, address] if command == "soak-server" => {
            run_soak_server_command(address.parse()?, SoakConfig::m4_default())
        }
        [command, address, frames, frame_bytes, pacing] if command == "soak-server" => {
            run_soak_server_command(
                address.parse()?,
                parse_soak_config(frames, frame_bytes, pacing)?,
            )
        }
        [command] if command == "soak-client" => {
            let report = run_soak_client(
                default_address(),
                SYNC_PROBES,
                SoakConfig::m4_default(),
            )?;
            print_client_report(&report);
            Ok(())
        }
        [command, address] if command == "soak-client" => {
            let report = run_soak_client(
                address.parse()?,
                SYNC_PROBES,
                SoakConfig::m4_default(),
            )?;
            print_client_report(&report);
            Ok(())
        }
        [command, address, frames, frame_bytes, pacing] if command == "soak-client" => {
            let report = run_soak_client(
                address.parse()?,
                SYNC_PROBES,
                parse_soak_config(frames, frame_bytes, pacing)?,
            )?;
            print_client_report(&report);
            Ok(())
        }
        [command] if command == "adaptive-server" => {
            run_adaptive_server_command(default_address(), SoakConfig::m4_default())
        }
        [command, address] if command == "adaptive-server" => {
            run_adaptive_server_command(address.parse()?, SoakConfig::m4_default())
        }
        [command, address, frames, frame_bytes, pacing] if command == "adaptive-server" => {
            run_adaptive_server_command(
                address.parse()?,
                parse_soak_config(frames, frame_bytes, pacing)?,
            )
        }
        [command] if command == "adaptive-client" => {
            let report = run_adaptive_client(
                default_address(),
                SYNC_PROBES,
                SoakConfig::m4_default(),
            )?;
            print_client_report(&report);
            Ok(())
        }
        [command, address] if command == "adaptive-client" => {
            let report = run_adaptive_client(
                address.parse()?,
                SYNC_PROBES,
                SoakConfig::m4_default(),
            )?;
            print_client_report(&report);
            Ok(())
        }
        [command, address, frames, frame_bytes, pacing] if command == "adaptive-client" => {
            let report = run_adaptive_client(
                address.parse()?,
                SYNC_PROBES,
                parse_soak_config(frames, frame_bytes, pacing)?,
            )?;
            print_client_report(&report);
            Ok(())
        }
        [command] if command == "impairment-fixed-server" => run_impairment_server_command(
            default_address(),
            SoakConfig::m4h_default(),
            false,
        ),
        [command, address] if command == "impairment-fixed-server" => run_impairment_server_command(
            address.parse()?,
            SoakConfig::m4h_default(),
            false,
        ),
        [command, address, frames, frame_bytes, pacing]
            if command == "impairment-fixed-server" =>
        {
            run_impairment_server_command(
                address.parse()?,
                parse_soak_config(frames, frame_bytes, pacing)?,
                false,
            )
        }
        [command] if command == "impairment-adaptive-server" => run_impairment_server_command(
            default_address(),
            SoakConfig::m4h_default(),
            true,
        ),
        [command, address] if command == "impairment-adaptive-server" => {
            run_impairment_server_command(
                address.parse()?,
                SoakConfig::m4h_default(),
                true,
            )
        }
        [command, address, frames, frame_bytes, pacing]
            if command == "impairment-adaptive-server" =>
        {
            run_impairment_server_command(
                address.parse()?,
                parse_soak_config(frames, frame_bytes, pacing)?,
                true,
            )
        }
        [command] if command == "impairment-fixed-client" => run_impairment_client_command(
            default_address(),
            SoakConfig::m4h_default(),
            false,
        ),
        [command, address] if command == "impairment-fixed-client" => run_impairment_client_command(
            address.parse()?,
            SoakConfig::m4h_default(),
            false,
        ),
        [command, address, frames, frame_bytes, pacing]
            if command == "impairment-fixed-client" =>
        {
            run_impairment_client_command(
                address.parse()?,
                parse_soak_config(frames, frame_bytes, pacing)?,
                false,
            )
        }
        [command] if command == "impairment-adaptive-client" => run_impairment_client_command(
            default_address(),
            SoakConfig::m4h_default(),
            true,
        ),
        [command, address] if command == "impairment-adaptive-client" => {
            run_impairment_client_command(
                address.parse()?,
                SoakConfig::m4h_default(),
                true,
            )
        }
        [command, address, frames, frame_bytes, pacing]
            if command == "impairment-adaptive-client" =>
        {
            run_impairment_client_command(
                address.parse()?,
                parse_soak_config(frames, frame_bytes, pacing)?,
                true,
            )
        }
        [command] if command == "competition-fixed-server" => run_competing_server_command(
            default_address(),
            SoakConfig::m4h_default(),
            CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
            false,
        ),
        [command, address] if command == "competition-fixed-server" => {
            run_competing_server_command(
                address.parse()?,
                SoakConfig::m4h_default(),
                CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
                false,
            )
        }
        [
            command,
            address,
            frames,
            frame_bytes,
            pacing,
            traffic_port,
            traffic_bytes,
            traffic_pacing,
            traffic_duration,
        ] if command == "competition-fixed-server" => run_competing_server_command(
            address.parse()?,
            parse_soak_config(frames, frame_bytes, pacing)?,
            parse_competing_config(
                traffic_port,
                traffic_bytes,
                traffic_pacing,
                traffic_duration,
            )?,
            false,
        ),
        [command] if command == "competition-adaptive-server" => {
            run_competing_server_command(
                default_address(),
                SoakConfig::m4h_default(),
                CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
                true,
            )
        }
        [command, address] if command == "competition-adaptive-server" => {
            run_competing_server_command(
                address.parse()?,
                SoakConfig::m4h_default(),
                CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
                true,
            )
        }
        [
            command,
            address,
            frames,
            frame_bytes,
            pacing,
            traffic_port,
            traffic_bytes,
            traffic_pacing,
            traffic_duration,
        ] if command == "competition-adaptive-server" => run_competing_server_command(
            address.parse()?,
            parse_soak_config(frames, frame_bytes, pacing)?,
            parse_competing_config(
                traffic_port,
                traffic_bytes,
                traffic_pacing,
                traffic_duration,
            )?,
            true,
        ),
        [command] if command == "competition-fixed-client" => run_competing_client_command(
            default_address(),
            SoakConfig::m4h_default(),
            CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
            false,
        ),
        [command, address] if command == "competition-fixed-client" => {
            run_competing_client_command(
                address.parse()?,
                SoakConfig::m4h_default(),
                CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
                false,
            )
        }
        [
            command,
            address,
            frames,
            frame_bytes,
            pacing,
            traffic_port,
            traffic_bytes,
            traffic_pacing,
            traffic_duration,
        ] if command == "competition-fixed-client" => run_competing_client_command(
            address.parse()?,
            parse_soak_config(frames, frame_bytes, pacing)?,
            parse_competing_config(
                traffic_port,
                traffic_bytes,
                traffic_pacing,
                traffic_duration,
            )?,
            false,
        ),
        [command] if command == "competition-adaptive-client" => run_competing_client_command(
            default_address(),
            SoakConfig::m4h_default(),
            CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
            true,
        ),
        [command, address] if command == "competition-adaptive-client" => {
            run_competing_client_command(
                address.parse()?,
                SoakConfig::m4h_default(),
                CompetingTrafficConfig::m4i_default(DEFAULT_COMPETING_PORT),
                true,
            )
        }
        [
            command,
            address,
            frames,
            frame_bytes,
            pacing,
            traffic_port,
            traffic_bytes,
            traffic_pacing,
            traffic_duration,
        ] if command == "competition-adaptive-client" => run_competing_client_command(
            address.parse()?,
            parse_soak_config(frames, frame_bytes, pacing)?,
            parse_competing_config(
                traffic_port,
                traffic_bytes,
                traffic_pacing,
                traffic_duration,
            )?,
            true,
        ),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "usage: network-lab [self-test | server [IP:PORT] | client [IP:PORT] | soak [FRAMES FRAME_BYTES PACING_US] | soak-{server,client} [IP:PORT [FRAMES FRAME_BYTES PACING_US]] | adaptive [FRAMES FRAME_BYTES INITIAL_PACING_US] | adaptive-{server,client} [IP:PORT [FRAMES FRAME_BYTES INITIAL_PACING_US]] | impairment [FRAMES FRAME_BYTES INITIAL_PACING_US] | impairment-{fixed,adaptive}-{server,client} [IP:PORT [FRAMES FRAME_BYTES INITIAL_PACING_US]] | competition [FRAMES FRAME_BYTES INITIAL_PACING_US TRAFFIC_PORT TRAFFIC_BYTES TRAFFIC_PACING_US TRAFFIC_DURATION_MS] | competition-{fixed,adaptive}-{server,client} [IP:PORT [FRAMES FRAME_BYTES INITIAL_PACING_US TRAFFIC_PORT TRAFFIC_BYTES TRAFFIC_PACING_US TRAFFIC_DURATION_MS]]]",
        )
        .into()),
    }
}

fn run_impairment_server_command(
    address: SocketAddr,
    config: SoakConfig,
    adaptive: bool,
) -> LabResult<()> {
    let (listener, udp, actual) = bind_server(address)?;
    let mode = if adaptive { "adaptive" } else { "fixed" };
    println!(
        "network-lab controlled-impairment {mode} server listening on tcp+udp {actual}; config: {config:?}"
    );
    let report = if adaptive {
        run_impaired_adaptive_server(listener, udp, SYNC_PROBES, config)?
    } else {
        run_impaired_fixed_server(listener, udp, SYNC_PROBES, config)?
    };
    print_server_report(&report);
    Ok(())
}

fn run_competing_server_command(
    address: SocketAddr,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
    adaptive: bool,
) -> LabResult<()> {
    let (listener, udp, actual) = bind_server(address)?;
    let mode = if adaptive { "adaptive" } else { "fixed" };
    println!(
        "network-lab competition {mode} server listening on tcp+udp {actual}; video: {config:?}; traffic: {traffic:?}; offered_bps={}",
        traffic.offered_bits_per_second()
    );
    let report = if adaptive {
        run_competing_adaptive_server(listener, udp, SYNC_PROBES, config, traffic)?
    } else {
        run_competing_fixed_server(listener, udp, SYNC_PROBES, config, traffic)?
    };
    print_server_report(&report);
    if let Some(traffic) = report.competing_traffic {
        println!("competing_source_summary {traffic}");
    }
    Ok(())
}

fn run_competing_client_command(
    address: SocketAddr,
    config: SoakConfig,
    traffic: CompetingTrafficConfig,
    adaptive: bool,
) -> LabResult<()> {
    let report = if adaptive {
        run_competing_adaptive_client(address, SYNC_PROBES, config, traffic)?
    } else {
        run_competing_fixed_client(address, SYNC_PROBES, config, traffic)?
    };
    print_client_report(&report);
    if let Some(traffic) = report.competing_traffic {
        println!("competing_sink_summary {traffic}");
    }
    Ok(())
}

fn run_impairment_client_command(
    address: SocketAddr,
    config: SoakConfig,
    adaptive: bool,
) -> LabResult<()> {
    let report = if adaptive {
        run_impaired_adaptive_client(address, SYNC_PROBES, config)?
    } else {
        run_impaired_fixed_client(address, SYNC_PROBES, config)?
    };
    print_client_report(&report);
    Ok(())
}

fn run_adaptive_server_command(address: SocketAddr, config: SoakConfig) -> LabResult<()> {
    let (listener, udp, actual) = bind_server(address)?;
    println!("network-lab adaptive server listening on tcp+udp {actual}; config: {config:?}");
    let report = run_adaptive_server(listener, udp, SYNC_PROBES, config)?;
    print_server_report(&report);
    Ok(())
}

fn run_soak_server_command(address: SocketAddr, config: SoakConfig) -> LabResult<()> {
    let (listener, udp, actual) = bind_server(address)?;
    println!("network-lab soak server listening on tcp+udp {actual}; config: {config:?}");
    let report = run_soak_server(listener, udp, SYNC_PROBES, config)?;
    print_server_report(&report);
    Ok(())
}

fn parse_soak_config(frames: &str, frame_bytes: &str, pacing: &str) -> LabResult<SoakConfig> {
    SoakConfig::new(frames.parse()?, frame_bytes.parse()?, pacing.parse()?)
}

fn parse_competing_config(
    destination_port: &str,
    datagram_bytes: &str,
    pacing_microseconds: &str,
    duration_milliseconds: &str,
) -> LabResult<CompetingTrafficConfig> {
    CompetingTrafficConfig::new(
        destination_port.parse()?,
        datagram_bytes.parse()?,
        pacing_microseconds.parse()?,
        duration_milliseconds.parse()?,
    )
}

fn run_server_command(address: SocketAddr) -> LabResult<()> {
    let (listener, udp, actual) = bind_server(address)?;
    println!("network-lab server listening on tcp+udp {actual}");
    let report = run_server(listener, udp, SYNC_PROBES)?;
    print_server_report(&report);
    Ok(())
}

fn print_server_report(report: &ServerReport) {
    println!("server_summary {report}");
    println!("server report: {report:?}");
}

fn print_client_report(report: &ClientReport) {
    println!("client_summary {report}");
    println!("client report: {report:?}");
}

const fn default_address() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 39_451)
}
