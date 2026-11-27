//! `ssw-lab`: offline SSW quality lab (plan PR-3). See the README.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use ssw_lab::run::{summarize, LabConfig, Summary};
use ssw_lab::scenes::catalog;
use ssw_lab::{
    run_sequence, Cadence, FrameResult, LabError, Recording, RecordingWriter, Sequence,
    SyntheticSequence,
};

const USAGE: &str = "\
usage:
  ssw-lab [synth] [--scene all|NAME[,NAME..]] [--size WxH] [--frames N] [--eyes 1|2] [OPTIONS]
  ssw-lab recording DIR [OPTIONS]
  ssw-lab export NAME DIR [--size WxH] [--frames N] [--eyes 1|2]
  ssw-lab list

options:
  --cadence half|drop:N   half = locked_half (r≈0.5); drop:N = last of every N missing (r≈1)
  --block 8|16|32  --quant 1|2|4  --levels 1-4  --passes N  --radius N
  --budget-kbps N         setting 16 (default 2000)
  --no-temporal           no temporal 3DRS candidate
  --margin N              border excluded from scores (stored px, default 4)
  --csv FILE              per-frame results
  --dump DIR [--dump-every N]   truth | ATW | SSW | error×4 images (eye 0)
  --check                 exit 1 if SSW is worse than ATW on average in any sequence";

#[derive(Debug)]
struct Args {
    command: String,
    positional: Vec<String>,
    scenes: Option<String>,
    size: (usize, usize),
    frames: usize,
    eyes: usize,
    lab: LabConfig,
    csv: Option<PathBuf>,
    check: bool,
}

fn parse<T: std::str::FromStr>(flag: &str, value: Option<String>) -> Result<T, LabError> {
    value
        .as_deref()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| LabError::Usage(format!("{flag} needs a valid value\n\n{USAGE}")))
}

fn parse_args(raw: Vec<String>) -> Result<Args, LabError> {
    let mut args = Args {
        command: "synth".to_owned(),
        positional: Vec::new(),
        scenes: None,
        size: (192, 208),
        frames: 48,
        eyes: 1,
        lab: LabConfig::default(),
        csv: None,
        check: false,
    };
    let mut it = raw.into_iter();
    let mut first = true;
    while let Some(arg) = it.next() {
        let est = &mut args.lab.estimator;
        match arg.as_str() {
            "--scene" => args.scenes = Some(parse(&arg, it.next())?),
            "--size" => {
                let v: String = parse(&arg, it.next())?;
                let (w, h) = v
                    .split_once('x')
                    .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                    .ok_or_else(|| LabError::Usage("--size expects WxH".into()))?;
                args.size = (w, h);
            }
            "--frames" => args.frames = parse(&arg, it.next())?,
            "--eyes" => args.eyes = parse(&arg, it.next())?,
            "--cadence" => {
                let v: String = parse(&arg, it.next())?;
                args.lab.cadence = match v.as_str() {
                    "half" => Cadence::Half,
                    other => match other.strip_prefix("drop:").and_then(|n| n.parse().ok()) {
                        Some(n) if n >= 3 => Cadence::Drop(n),
                        _ => return Err(LabError::Usage("--cadence half|drop:N (N ≥ 3)".into())),
                    },
                };
            }
            "--block" => est.block_px = parse(&arg, it.next())?,
            "--quant" => est.quant = parse(&arg, it.next())?,
            "--levels" => est.levels = parse(&arg, it.next())?,
            "--passes" => est.passes = parse(&arg, it.next())?,
            "--radius" => est.coarse_search_radius = parse(&arg, it.next())?,
            "--budget-kbps" => args.lab.budget_kbps = parse(&arg, it.next())?,
            "--no-temporal" => args.lab.temporal = false,
            "--margin" => args.lab.margin = parse(&arg, it.next())?,
            "--csv" => args.csv = Some(parse(&arg, it.next())?),
            "--dump" => args.lab.dump = Some(parse(&arg, it.next())?),
            "--dump-every" => args.lab.dump_every = parse(&arg, it.next())?,
            "--check" => args.check = true,
            "-h" | "--help" | "help" => {
                args.command = "help".to_owned();
            }
            flag if flag.starts_with("--") => {
                return Err(LabError::Usage(format!("unknown option {flag}\n\n{USAGE}")))
            }
            _ if first && matches!(arg.as_str(), "synth" | "recording" | "export" | "list") => {
                args.command = arg;
            }
            _ => args.positional.push(arg),
        }
        first = false;
    }
    Ok(args)
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("ssw-lab: {error}");
            ExitCode::from(2)
        }
    }
}

fn real_main() -> Result<ExitCode, LabError> {
    let args = parse_args(std::env::args().skip(1).collect())?;
    let width = args.size.0;
    match args.command.as_str() {
        "help" => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        "list" => {
            for spec in catalog(width, args.frames) {
                println!("{:<12} {}", spec.name, spec.about);
            }
            Ok(ExitCode::SUCCESS)
        }
        "export" => {
            let [name, dir] = args.positional.as_slice() else {
                return Err(LabError::Usage(USAGE.into()));
            };
            let sequence = synthetic(name, &args)?;
            let mut writer = RecordingWriter::create(dir, sequence.plane_scale(), sequence.eyes())?;
            for (i, meta) in sequence.frames().iter().enumerate() {
                let planes = sequence.load(i)?;
                let views: Vec<_> = planes.iter().map(|p| p.view()).collect();
                writer.push(meta, &views)?;
            }
            let n = writer.finish()?;
            println!("wrote {n} frames of `{name}` to {dir}");
            Ok(ExitCode::SUCCESS)
        }
        "recording" => {
            let [dir] = args.positional.as_slice() else {
                return Err(LabError::Usage(USAGE.into()));
            };
            let recording = Recording::open(dir)?;
            if recording.ignored_keys() > 0 {
                eprintln!(
                    "note: {} unknown manifest lines ignored",
                    recording.ignored_keys()
                );
            }
            evaluate(&[&recording], &args)
        }
        "synth" => {
            if !args.positional.is_empty() {
                return Err(LabError::Usage(USAGE.into()));
            }
            let wanted = args.scenes.clone().unwrap_or_else(|| "all".to_owned());
            let names: Vec<String> = if wanted == "all" {
                catalog(width, args.frames)
                    .iter()
                    .map(|s| s.name.to_owned())
                    .collect()
            } else {
                wanted.split(',').map(str::to_owned).collect()
            };
            let sequences = names
                .iter()
                .map(|n| synthetic(n, &args))
                .collect::<Result<Vec<_>, _>>()?;
            let refs: Vec<&dyn Sequence> = sequences.iter().map(|s| s as &dyn Sequence).collect();
            evaluate(&refs, &args)
        }
        _ => unreachable!(),
    }
}

fn synthetic(name: &str, args: &Args) -> Result<SyntheticSequence, LabError> {
    let (width, height) = args.size;
    let spec = catalog(width, args.frames)
        .into_iter()
        .find(|s| s.name == name)
        .ok_or_else(|| LabError::Usage(format!("unknown scene `{name}` (see `ssw-lab list`)")))?;
    SyntheticSequence::new(spec, args.eyes, width, height, args.frames)
}

fn evaluate(sequences: &[&dyn Sequence], args: &Args) -> Result<ExitCode, LabError> {
    let lab = &args.lab;
    let e = &lab.estimator;
    println!(
        "cadence {}  block {}  quant {}  levels {}  passes {}  radius {}  budget {} kbps  temporal {}",
        lab.cadence,
        e.block_px,
        e.quant,
        e.levels,
        e.passes,
        e.coarse_search_radius,
        lab.budget_kbps,
        if lab.temporal { "on" } else { "off" }
    );
    println!(
        "{:<12} {:>5} | {:>6} {:>6} {:>6} | {:>6} {:>6} | {:>5} {:>5} | {:>5} {:>5} {:>5} {:>5} | {:>6} {:>6} | {:>4} | {:>6} {:>6}",
        "sequence", "miss", "repeat", "ATW", "SSW", "Δmean", "Δp5", "SSIMa", "SSIMs",
        "synth", "cut", "skip", "worse", "B p50", "B p95", "conf", "ME ms", "warp"
    );
    let mut csv = match &args.csv {
        Some(path) => {
            let file = File::create(path).map_err(|e| LabError::Io(path.clone(), e))?;
            let mut w = BufWriter::new(file);
            writeln!(
                w,
                "sequence,index,current,ratio,outcome,psnr_repeat,psnr_atw,psnr_ssw,ssim_repeat,ssim_atw,ssim_ssw,field_bytes,confident,residual,estimate_ms,warp_ms"
            )
            .map_err(|e| LabError::Io(path.clone(), e))?;
            Some((path.clone(), w))
        }
        None => None,
    };
    let mut failed = Vec::new();
    for sequence in sequences {
        let results = run_sequence(*sequence, lab)?;
        let summary = summarize(sequence.name(), &results);
        print_summary(&summary);
        if let Some((path, w)) = &mut csv {
            write_csv(w, sequence.name(), &results).map_err(|e| LabError::Io(path.clone(), e))?;
        }
        if summary.synthesized > 0 && summary.delta_psnr() < -0.1 {
            failed.push(summary.name.clone());
        }
    }
    if let Some((path, mut w)) = csv {
        w.flush().map_err(|e| LabError::Io(path, e))?;
    }
    if args.check && !failed.is_empty() {
        eprintln!("check failed: SSW worse than ATW in {}", failed.join(", "));
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}

fn print_summary(s: &Summary) {
    println!(
        "{:<12} {:>5} | {:>6.2} {:>6.2} {:>6.2} | {:>+6.2} {:>+6.2} | {:>5.3} {:>5.3} | {:>5} {:>5} {:>5} {:>5} | {:>6} {:>6} | {:>3.0}% | {:>6.1} {:>6.1}",
        s.name,
        s.frames,
        s.repeat.psnr,
        s.atw.psnr,
        s.ssw.psnr,
        s.delta_psnr(),
        s.delta_p5,
        s.atw.ssim,
        s.ssw.ssim,
        s.synthesized,
        s.scene_cuts,
        s.over_budget + s.no_field + s.ratio_skips,
        s.worse_frames,
        s.bytes_p50,
        s.bytes_p95,
        s.confident * 100.0,
        s.estimate_ms,
        s.warp_ms,
    );
}

fn write_csv(w: &mut impl Write, name: &str, results: &[FrameResult]) -> std::io::Result<()> {
    for r in results {
        writeln!(
            w,
            "{name},{},{},{:.4},{},{:.3},{:.3},{:.3},{:.5},{:.5},{:.5},{},{:.4},{:.2},{:.3},{:.3}",
            r.index,
            r.current,
            r.ratio,
            r.outcome.label(),
            r.repeat.psnr,
            r.atw.psnr,
            r.ssw.psnr,
            r.repeat.ssim,
            r.atw.ssim,
            r.ssw.ssim,
            r.field_bytes,
            r.confident,
            r.residual,
            r.estimate_ms,
            r.warp_ms
        )?;
    }
    Ok(())
}
