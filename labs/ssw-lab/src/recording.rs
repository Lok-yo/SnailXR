//! On-disk recording format v1 (see the README): a directory with a text
//! `manifest.txt` and one binary PGM (`P5`) per frame holding the eyes side
//! by side. PGM keeps every frame viewable with any image viewer.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use snail_ssw::{EyeIntrinsics, Plane, PlaneRef, Quat};

use crate::sequence::{FrameMeta, LabError, Sequence};

/// First token of the manifest.
pub const MAGIC: &str = "snailxr-ssw-recording";
/// Format version written by this lab.
pub const VERSION: u32 = 1;
/// Manifest file name inside a recording directory.
pub const MANIFEST: &str = "manifest.txt";

/// A recording opened from disk. Frames are read on demand.
#[derive(Clone, Debug)]
pub struct Recording {
    dir: PathBuf,
    name: String,
    plane_scale: u8,
    eyes: Vec<EyeIntrinsics>,
    frames: Vec<FrameMeta>,
    files: Vec<String>,
    ignored_keys: usize,
}

impl Recording {
    /// Opens and validates `dir/manifest.txt`. Frame images are checked when
    /// loaded.
    pub fn open(dir: impl Into<PathBuf>) -> Result<Self, LabError> {
        let dir = dir.into();
        let path = dir.join(MANIFEST);
        let text = fs::read_to_string(&path).map_err(|e| LabError::Io(path.clone(), e))?;
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "recording".to_owned());
        let mut parsed = parse_manifest(&text)?;
        parsed.dir = dir;
        parsed.name = name;
        Ok(parsed)
    }

    /// Header keys this version does not know (skipped for forward compatibility).
    pub const fn ignored_keys(&self) -> usize {
        self.ignored_keys
    }
}

fn bad(line: usize, message: impl std::fmt::Display) -> LabError {
    LabError::Format(format!("{MANIFEST} line {line}: {message}"))
}

fn num<T: std::str::FromStr>(line: usize, what: &str, token: Option<&str>) -> Result<T, LabError> {
    token
        .ok_or_else(|| bad(line, format!("missing {what}")))?
        .parse()
        .map_err(|_| bad(line, format!("bad {what}")))
}

fn parse_manifest(text: &str) -> Result<Recording, LabError> {
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.split('#').next().unwrap_or("").trim()))
        .filter(|(_, l)| !l.is_empty());
    let (line, header) = lines
        .next()
        .ok_or_else(|| LabError::Format(format!("{MANIFEST} is empty")))?;
    let mut tokens = header.split_whitespace();
    if tokens.next() != Some(MAGIC) {
        return Err(bad(line, format!("expected `{MAGIC} {VERSION}`")));
    }
    let version: u32 = num(line, "version", tokens.next())?;
    if version != VERSION {
        return Err(bad(line, format!("unsupported version {version}")));
    }

    let mut plane_scale = None;
    let mut eyes: Vec<Option<EyeIntrinsics>> = Vec::new();
    let mut frames = Vec::new();
    let mut files = Vec::new();
    let mut ignored_keys = 0;
    for (line, content) in lines {
        let mut t = content.split_whitespace();
        match t.next() {
            Some("plane_scale") => {
                let scale: u8 = num(line, "plane_scale", t.next())?;
                if !matches!(scale, 1 | 2) {
                    return Err(bad(line, "plane_scale must be 1 or 2"));
                }
                plane_scale = Some(scale);
            }
            Some("eye") => {
                let index: usize = num(line, "eye index", t.next())?;
                let width: usize = num(line, "width", t.next())?;
                let height: usize = num(line, "height", t.next())?;
                let tan: [f32; 4] = [
                    num(line, "tan_left", t.next())?,
                    num(line, "tan_right", t.next())?,
                    num(line, "tan_up", t.next())?,
                    num(line, "tan_down", t.next())?,
                ];
                if index > 1 {
                    return Err(bad(line, "at most two eyes"));
                }
                if width == 0 || height == 0 || width > 8192 || height > 8192 {
                    return Err(bad(line, "eye size out of range"));
                }
                if tan.iter().any(|v| !v.is_finite()) || tan[0] >= tan[1] || tan[3] >= tan[2] {
                    return Err(bad(line, "invalid FOV tangents"));
                }
                if eyes.len() <= index {
                    eyes.resize(index + 1, None);
                }
                if eyes[index].is_some() {
                    return Err(bad(line, "duplicate eye"));
                }
                eyes[index] = Some(EyeIntrinsics {
                    tan_left: tan[0],
                    tan_right: tan[1],
                    tan_up: tan[2],
                    tan_down: tan[3],
                    width,
                    height,
                });
            }
            Some("frame") => {
                let file = t
                    .next()
                    .ok_or_else(|| bad(line, "missing file name"))?
                    .to_owned();
                if file.contains(['/', '\\']) || file.starts_with('.') {
                    return Err(bad(line, "file must be a plain name inside the directory"));
                }
                let frame_id: u64 = num(line, "frame_id", t.next())?;
                let render_ns: u64 = num(line, "render_ns", t.next())?;
                let config_revision: u32 = num(line, "config_revision", t.next())?;
                let reference_space_generation: u32 =
                    num(line, "reference_space_generation", t.next())?;
                let mut v = [0f32; 7];
                for (i, slot) in v.iter_mut().enumerate() {
                    *slot = num(
                        line,
                        ["px", "py", "pz", "qx", "qy", "qz", "qw"][i],
                        t.next(),
                    )?;
                }
                let orientation = Quat([v[3], v[4], v[5], v[6]])
                    .normalized()
                    .ok_or_else(|| bad(line, "invalid orientation"))?;
                if v.iter().any(|x| !x.is_finite()) {
                    return Err(bad(line, "non-finite pose"));
                }
                if let Some(prev) = frames.last() {
                    let prev: &FrameMeta = prev;
                    if frame_id <= prev.frame_id || render_ns <= prev.render_ns {
                        return Err(bad(line, "frame_id and render_ns must increase"));
                    }
                }
                frames.push(FrameMeta {
                    frame_id,
                    render_ns,
                    config_revision,
                    reference_space_generation,
                    position: [v[0], v[1], v[2]],
                    orientation,
                });
                files.push(file);
            }
            Some(_) => ignored_keys += 1,
            None => {}
        }
    }
    let plane_scale = plane_scale.ok_or_else(|| LabError::Format("missing plane_scale".into()))?;
    let eyes: Vec<EyeIntrinsics> = eyes
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| LabError::Format("eye indices must be 0 or 0 and 1".into()))?;
    if eyes.is_empty() {
        return Err(LabError::Format("no eyes declared".into()));
    }
    if eyes
        .iter()
        .any(|e| (e.width, e.height) != (eyes[0].width, eyes[0].height))
    {
        return Err(LabError::Format("all eyes must have the same size".into()));
    }
    Ok(Recording {
        dir: PathBuf::new(),
        name: String::new(),
        plane_scale,
        eyes,
        frames,
        files,
        ignored_keys,
    })
}

impl Sequence for Recording {
    fn name(&self) -> &str {
        &self.name
    }

    fn plane_scale(&self) -> u8 {
        self.plane_scale
    }

    fn eyes(&self) -> &[EyeIntrinsics] {
        &self.eyes
    }

    fn frames(&self) -> &[FrameMeta] {
        &self.frames
    }

    fn load(&self, index: usize) -> Result<Vec<Plane>, LabError> {
        let path = self.dir.join(&self.files[index]);
        let image = read_pgm(&path)?;
        let (w, h) = (self.eyes[0].width, self.eyes[0].height);
        if image.width() != w * self.eyes.len() || image.height() != h {
            return Err(LabError::Format(format!(
                "{}: expected {}×{h}, found {}×{}",
                path.display(),
                w * self.eyes.len(),
                image.width(),
                image.height()
            )));
        }
        let view = image.view();
        Ok((0..self.eyes.len())
            .map(|eye| Plane::from_fn(w, h, |x, y| view.at(eye * w + x, y)).expect("checked size"))
            .collect())
    }
}

/// Writes a recording in format v1.
#[derive(Debug)]
pub struct RecordingWriter {
    dir: PathBuf,
    manifest: BufWriter<File>,
    eyes: Vec<EyeIntrinsics>,
    count: usize,
}

impl RecordingWriter {
    /// Creates `dir` (if needed) and writes the manifest header.
    pub fn create(
        dir: impl Into<PathBuf>,
        plane_scale: u8,
        eyes: &[EyeIntrinsics],
    ) -> Result<Self, LabError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|e| LabError::Io(dir.clone(), e))?;
        let path = dir.join(MANIFEST);
        let file = File::create(&path).map_err(|e| LabError::Io(path.clone(), e))?;
        let mut manifest = BufWriter::new(file);
        let mut header = format!("{MAGIC} {VERSION}\nplane_scale {plane_scale}\n");
        for (i, e) in eyes.iter().enumerate() {
            header += &format!(
                "eye {i} {} {} {} {} {} {}\n",
                e.width, e.height, e.tan_left, e.tan_right, e.tan_up, e.tan_down
            );
        }
        header += "# frame file frame_id render_ns config_revision reference_space_generation px py pz qx qy qz qw\n";
        manifest
            .write_all(header.as_bytes())
            .map_err(|e| LabError::Io(path, e))?;
        Ok(Self {
            dir,
            manifest,
            eyes: eyes.to_vec(),
            count: 0,
        })
    }

    /// Appends one frame (one plane per eye).
    pub fn push(&mut self, meta: &FrameMeta, planes: &[PlaneRef<'_>]) -> Result<(), LabError> {
        let (w, h) = (self.eyes[0].width, self.eyes[0].height);
        if planes.len() != self.eyes.len()
            || planes.iter().any(|p| (p.width(), p.height()) != (w, h))
        {
            return Err(LabError::Usage("frame planes do not match the eyes".into()));
        }
        let file = format!("{:06}.pgm", self.count);
        let mut joined = vec![0u8; w * planes.len() * h];
        for (eye, plane) in planes.iter().enumerate() {
            for y in 0..h {
                for x in 0..w {
                    joined[y * w * planes.len() + eye * w + x] = plane.at(x, y);
                }
            }
        }
        write_pgm(&self.dir.join(&file), w * planes.len(), h, &joined)?;
        let [px, py, pz] = meta.position;
        let [qx, qy, qz, qw] = meta.orientation.0;
        let line = format!(
            "frame {file} {} {} {} {} {px} {py} {pz} {qx} {qy} {qz} {qw}\n",
            meta.frame_id, meta.render_ns, meta.config_revision, meta.reference_space_generation
        );
        self.manifest
            .write_all(line.as_bytes())
            .map_err(|e| LabError::Io(self.dir.join(MANIFEST), e))?;
        self.count += 1;
        Ok(())
    }

    /// Flushes the manifest and returns the number of frames written.
    pub fn finish(mut self) -> Result<usize, LabError> {
        self.manifest
            .flush()
            .map_err(|e| LabError::Io(self.dir.join(MANIFEST), e))?;
        Ok(self.count)
    }
}

/// Writes an 8-bit binary PGM.
pub fn write_pgm(path: &Path, width: usize, height: usize, data: &[u8]) -> Result<(), LabError> {
    let mut bytes = format!("P5\n{width} {height}\n255\n").into_bytes();
    bytes.extend_from_slice(&data[..width * height]);
    fs::write(path, bytes).map_err(|e| LabError::Io(path.to_owned(), e))
}

/// Reads an 8-bit binary PGM (`P5`, maxval 255, `#` comments allowed).
pub fn read_pgm(path: &Path) -> Result<Plane, LabError> {
    let bytes = fs::read(path).map_err(|e| LabError::Io(path.to_owned(), e))?;
    let err = |m: &str| LabError::Format(format!("{}: {m}", path.display()));
    let mut pos = 0;
    let mut fields = [0usize; 3];
    if bytes.get(..2) != Some(b"P5") {
        return Err(err("not a binary PGM (P5)"));
    }
    pos += 2;
    for field in &mut fields {
        loop {
            match bytes.get(pos) {
                Some(b'#') => {
                    while bytes.get(pos).is_some_and(|&b| b != b'\n') {
                        pos += 1;
                    }
                }
                Some(b) if b.is_ascii_whitespace() => pos += 1,
                _ => break,
            }
        }
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        *field = std::str::from_utf8(&bytes[start..pos])
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| err("bad header"))?;
    }
    let [width, height, maxval] = fields;
    if maxval != 255 {
        return Err(err("only maxval 255 is supported"));
    }
    if !bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
        return Err(err("bad header"));
    }
    pos += 1;
    let len = width.checked_mul(height).ok_or_else(|| err("too large"))?;
    let data = bytes
        .get(pos..pos + len)
        .ok_or_else(|| err("truncated pixel data"))?;
    Plane::from_vec(width, height, data.to_vec()).map_err(|e| err(&format!("{e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "snailxr-ssw-recording 1\nplane_scale 2\neye 0 4 2 -1 1 1 -1\n";

    #[test]
    fn manifest_rejects_bad_input() {
        let ok = format!("{HEADER}frame a.pgm 1 100 1 0 0 0 0 0 0 0 1\n");
        let r = parse_manifest(&ok).unwrap();
        assert_eq!(r.frames.len(), 1);
        for (text, what) in [
            ("snailxr-ssw-recording 2\n".to_owned(), "version"),
            (format!("{HEADER}frame ../a.pgm 1 100 1 0 0 0 0 0 0 0 1\n"), "path"),
            (format!("{HEADER}frame a.pgm 1 100 1 0 0 0 0 0 0 0 0\n"), "quat"),
            (
                format!("{HEADER}frame a.pgm 2 100 1 0 0 0 0 0 0 0 1\nframe b.pgm 2 200 1 0 0 0 0 0 0 0 1\n"),
                "order",
            ),
            ("snailxr-ssw-recording 1\nplane_scale 3\n".to_owned(), "scale"),
            ("snailxr-ssw-recording 1\nplane_scale 2\neye 1 4 2 -1 1 1 -1\n".to_owned(), "eyes"),
            (format!("{HEADER}eye 1 5 2 -1 1 1 -1\n"), "size"),
        ] {
            assert!(parse_manifest(&text).is_err(), "{what}");
        }
        let extra = format!("{HEADER}future_key 7 # comment\n");
        assert_eq!(parse_manifest(&extra).unwrap().ignored_keys, 1);
    }
}
