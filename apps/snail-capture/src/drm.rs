//! The few DRM/KMS ioctls the helper needs, declared here from the kernel
//! UAPI (`drm.h`, `drm_mode.h`) instead of linking libdrm.
//!
//! Reading CRTCs, connectors and planes works for any user with access to
//! the card. `DRM_IOCTL_MODE_GETFB2` only fills buffer handles for the DRM
//! master or a process with `CAP_SYS_ADMIN`; otherwise they come back as 0,
//! which [`Framebuffer::has_handles`] reports.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const DRM_IOCTL_BASE: u64 = b'd' as u64;

const fn iowr(nr: u64, size: usize) -> u64 {
    (3 << 30) | ((size as u64) << 16) | (DRM_IOCTL_BASE << 8) | nr
}

const fn iow(nr: u64, size: usize) -> u64 {
    (1 << 30) | ((size as u64) << 16) | (DRM_IOCTL_BASE << 8) | nr
}

#[repr(C)]
#[derive(Default)]
struct DrmSetClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmGemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmPrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

#[repr(C)]
#[derive(Default)]
struct DrmWaitVblank {
    kind: u32,
    sequence: u32,
    /// Request: `signal`; reply: `tval_sec`.
    seconds: libc::c_long,
    /// Reply only: `tval_usec`.
    microseconds: libc::c_long,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeCardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DrmModeModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Default)]
struct DrmModeCrtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: DrmModeModeInfo,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetPlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeFbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

#[repr(C)]
#[derive(Default)]
struct DrmModeObjGetProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
}

#[repr(C)]
#[derive(Default)]
struct DrmModeGetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

const DRM_IOCTL_GEM_CLOSE: u64 = iow(0x09, size_of::<DrmGemClose>());
const DRM_IOCTL_SET_CLIENT_CAP: u64 = iow(0x0d, size_of::<DrmSetClientCap>());
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u64 = iowr(0x2d, size_of::<DrmPrimeHandle>());
const DRM_IOCTL_WAIT_VBLANK: u64 = iowr(0x3a, size_of::<DrmWaitVblank>());
const DRM_IOCTL_MODE_GETRESOURCES: u64 = iowr(0xa0, size_of::<DrmModeCardRes>());
const DRM_IOCTL_MODE_GETCRTC: u64 = iowr(0xa1, size_of::<DrmModeCrtc>());
const DRM_IOCTL_MODE_GETENCODER: u64 = iowr(0xa6, size_of::<DrmModeGetEncoder>());
const DRM_IOCTL_MODE_GETCONNECTOR: u64 = iowr(0xa7, size_of::<DrmModeGetConnector>());
const DRM_IOCTL_MODE_GETPROPERTY: u64 = iowr(0xaa, size_of::<DrmModeGetProperty>());
const DRM_IOCTL_MODE_GETPLANERESOURCES: u64 = iowr(0xb5, size_of::<DrmModeGetPlaneRes>());
const DRM_IOCTL_MODE_GETPLANE: u64 = iowr(0xb6, size_of::<DrmModeGetPlane>());
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u64 = iowr(0xb9, size_of::<DrmModeObjGetProperties>());
const DRM_IOCTL_MODE_GETFB2: u64 = iowr(0xce, size_of::<DrmModeFbCmd2>());

const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_FB_MODIFIERS: u32 = 1 << 1;
const DRM_MODE_CONNECTED: u32 = 1;
const DRM_VBLANK_RELATIVE: u32 = 0x1;
const DRM_VBLANK_HIGH_CRTC_SHIFT: u32 = 1;
const DRM_VBLANK_HIGH_CRTC_MASK: u32 = 0x0000_003e;
/// `DRM_FORMAT_MOD_INVALID`: the framebuffer was created without modifiers.
pub const MODIFIER_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Limit on object lists, against a confused kernel or a hostile device.
const MAX_OBJECTS: u32 = 256;

/// Plane role (`type` property).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaneType {
    Overlay,
    Primary,
    Cursor,
}

#[derive(Clone, Debug, Default)]
pub struct Resources {
    pub crtcs: Vec<u32>,
    pub connectors: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub refresh_millihz: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Crtc {
    pub fb_id: u32,
    pub mode: Option<Mode>,
}

#[derive(Clone, Copy, Debug)]
pub struct Connector {
    pub kind: u32,
    pub kind_id: u32,
    pub encoder_id: u32,
    pub connected: bool,
}

impl Connector {
    /// Name as compositors print it: `DP-1`, `HDMI-A-2`, `eDP-1`.
    pub fn name(&self) -> String {
        format!("{}-{}", connector_type_name(self.kind), self.kind_id)
    }
}

/// `DRM_MODE_CONNECTOR_*` names used by the kernel and wlroots-based compositors.
pub fn connector_type_name(kind: u32) -> &'static str {
    const NAMES: [&str; 21] = [
        "Unknown",
        "VGA",
        "DVI-I",
        "DVI-D",
        "DVI-A",
        "Composite",
        "SVIDEO",
        "LVDS",
        "Component",
        "DIN",
        "DP",
        "HDMI-A",
        "HDMI-B",
        "TV",
        "eDP",
        "Virtual",
        "DSI",
        "DPI",
        "Writeback",
        "SPI",
        "USB",
    ];
    NAMES.get(kind as usize).copied().unwrap_or("Unknown")
}

#[derive(Clone, Copy, Debug)]
pub struct Plane {
    pub id: u32,
    pub crtc_id: u32,
    pub fb_id: u32,
    pub possible_crtcs: u32,
}

/// A framebuffer as `GETFB2` describes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub modifier: u64,
    pub handles: [u32; 4],
    pub pitches: [u32; 4],
    pub offsets: [u32; 4],
}

impl Framebuffer {
    pub fn plane_count(&self) -> u8 {
        self.pitches.iter().take_while(|pitch| **pitch != 0).count() as u8
    }

    /// The kernel gave buffer handles (we are master or `CAP_SYS_ADMIN`).
    pub fn has_handles(&self) -> bool {
        self.handles[0] != 0
    }

    /// The one handle shared by every plane; `None` when planes live in
    /// different buffer objects.
    pub fn single_handle(&self) -> Option<u32> {
        let first = self.handles[0];
        let planes = usize::from(self.plane_count());
        (first != 0 && self.handles[..planes].iter().all(|handle| *handle == first))
            .then_some(first)
    }

    /// Distinct nonzero handles, each of which must be closed.
    pub fn distinct_handles(&self) -> Vec<u32> {
        let mut handles: Vec<u32> = self.handles.iter().copied().filter(|h| *h != 0).collect();
        handles.sort_unstable();
        handles.dedup();
        handles
    }
}

/// A vblank event.
#[derive(Clone, Copy, Debug)]
pub struct Vblank {
    /// `CLOCK_MONOTONIC` nanoseconds.
    pub time_ns: u64,
}

/// An open DRM card.
pub struct Card {
    file: File,
    path: PathBuf,
    property_names: HashMap<u32, String>,
}

impl Card {
    /// Opens the card and enables universal planes (primary and cursor
    /// planes are listed with the overlays).
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC)
            .open(path)?;
        let card = Self {
            file,
            path: path.to_owned(),
            property_names: HashMap::new(),
        };
        let mut cap = DrmSetClientCap {
            capability: DRM_CLIENT_CAP_UNIVERSAL_PLANES,
            value: 1,
        };
        card.ioctl(DRM_IOCTL_SET_CLIENT_CAP, &mut cap)?;
        // Atomic exposes `CRTC_X`/`CRTC_Y` plane properties needed to place
        // the hardware cursor; best-effort so non-atomic drivers still open.
        let mut atomic = DrmSetClientCap {
            capability: DRM_CLIENT_CAP_ATOMIC,
            value: 1,
        };
        let _ = card.ioctl(DRM_IOCTL_SET_CLIENT_CAP, &mut atomic);
        Ok(card)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn ioctl<T>(&self, request: u64, argument: &mut T) -> io::Result<()> {
        loop {
            // SAFETY: `request` encodes the size of `T`, a `repr(C)` mirror
            // of the kernel struct; the kernel reads and writes only that
            // many bytes. Pointers inside it (list ioctls) point to live
            // buffers sized by the counts set alongside.
            let result = unsafe {
                libc::ioctl(
                    self.file.as_raw_fd(),
                    request as _,
                    (argument as *mut T).cast::<libc::c_void>(),
                )
            };
            if result == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR | libc::EAGAIN) => continue,
                _ => return Err(error),
            }
        }
    }

    pub fn resources(&self) -> io::Result<Resources> {
        let mut counts = DrmModeCardRes::default();
        self.ioctl(DRM_IOCTL_MODE_GETRESOURCES, &mut counts)?;
        let mut crtcs = vec![0_u32; counts.count_crtcs.min(MAX_OBJECTS) as usize];
        let mut connectors = vec![0_u32; counts.count_connectors.min(MAX_OBJECTS) as usize];
        let mut lists = DrmModeCardRes {
            crtc_id_ptr: crtcs.as_mut_ptr() as u64,
            count_crtcs: crtcs.len() as u32,
            connector_id_ptr: connectors.as_mut_ptr() as u64,
            count_connectors: connectors.len() as u32,
            ..DrmModeCardRes::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETRESOURCES, &mut lists)?;
        crtcs.truncate(lists.count_crtcs.min(crtcs.len() as u32) as usize);
        connectors.truncate(lists.count_connectors.min(connectors.len() as u32) as usize);
        Ok(Resources { crtcs, connectors })
    }

    pub fn crtc(&self, id: u32) -> io::Result<Crtc> {
        let mut crtc = DrmModeCrtc {
            crtc_id: id,
            ..DrmModeCrtc::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETCRTC, &mut crtc)?;
        let mode = (crtc.mode_valid != 0).then(|| mode_of(&crtc.mode));
        Ok(Crtc {
            fb_id: crtc.fb_id,
            mode,
        })
    }

    pub fn encoder_crtc(&self, encoder_id: u32) -> io::Result<u32> {
        let mut encoder = DrmModeGetEncoder {
            encoder_id,
            ..DrmModeGetEncoder::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETENCODER, &mut encoder)?;
        Ok(encoder.crtc_id)
    }

    /// The connector's current state. Asks for one mode on purpose: with
    /// zero, the kernel re-probes the monitor (slow, may blink the screen).
    pub fn connector(&self, id: u32) -> io::Result<Connector> {
        let mut mode = DrmModeModeInfo::default();
        let mut connector = DrmModeGetConnector {
            connector_id: id,
            modes_ptr: (&mut mode as *mut DrmModeModeInfo) as u64,
            count_modes: 1,
            ..DrmModeGetConnector::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETCONNECTOR, &mut connector)?;
        Ok(Connector {
            kind: connector.connector_type,
            kind_id: connector.connector_type_id,
            encoder_id: connector.encoder_id,
            connected: connector.connection == DRM_MODE_CONNECTED,
        })
    }

    pub fn planes(&self) -> io::Result<Vec<u32>> {
        let mut counts = DrmModeGetPlaneRes::default();
        self.ioctl(DRM_IOCTL_MODE_GETPLANERESOURCES, &mut counts)?;
        let mut planes = vec![0_u32; counts.count_planes.min(MAX_OBJECTS) as usize];
        let mut list = DrmModeGetPlaneRes {
            plane_id_ptr: planes.as_mut_ptr() as u64,
            count_planes: planes.len() as u32,
        };
        self.ioctl(DRM_IOCTL_MODE_GETPLANERESOURCES, &mut list)?;
        planes.truncate(list.count_planes.min(planes.len() as u32) as usize);
        Ok(planes)
    }

    pub fn plane(&self, id: u32) -> io::Result<Plane> {
        let mut plane = DrmModeGetPlane {
            plane_id: id,
            ..DrmModeGetPlane::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETPLANE, &mut plane)?;
        Ok(Plane {
            id,
            crtc_id: plane.crtc_id,
            fb_id: plane.fb_id,
            possible_crtcs: plane.possible_crtcs,
        })
    }

    /// `(property name, value)` pairs of a plane.
    pub fn plane_properties(&mut self, plane_id: u32) -> io::Result<Vec<(String, u64)>> {
        let mut counts = DrmModeObjGetProperties {
            obj_id: plane_id,
            obj_type: DRM_MODE_OBJECT_PLANE,
            ..DrmModeObjGetProperties::default()
        };
        self.ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut counts)?;
        let count = counts.count_props.min(MAX_OBJECTS) as usize;
        let mut ids = vec![0_u32; count];
        let mut values = vec![0_u64; count];
        let mut lists = DrmModeObjGetProperties {
            props_ptr: ids.as_mut_ptr() as u64,
            prop_values_ptr: values.as_mut_ptr() as u64,
            count_props: count as u32,
            obj_id: plane_id,
            obj_type: DRM_MODE_OBJECT_PLANE,
        };
        self.ioctl(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, &mut lists)?;
        let returned = (lists.count_props as usize).min(count);
        let mut properties = Vec::with_capacity(returned);
        for (id, value) in ids.into_iter().zip(values).take(returned) {
            properties.push((self.property_name(id)?, value));
        }
        Ok(properties)
    }

    fn property_name(&mut self, id: u32) -> io::Result<String> {
        if let Some(name) = self.property_names.get(&id) {
            return Ok(name.clone());
        }
        let mut property = DrmModeGetProperty {
            prop_id: id,
            ..DrmModeGetProperty::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETPROPERTY, &mut property)?;
        let end = property
            .name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(property.name.len());
        let name = String::from_utf8_lossy(&property.name[..end]).into_owned();
        self.property_names.insert(id, name.clone());
        Ok(name)
    }

    pub fn framebuffer(&self, fb_id: u32) -> io::Result<Framebuffer> {
        let mut fb = DrmModeFbCmd2 {
            fb_id,
            ..DrmModeFbCmd2::default()
        };
        self.ioctl(DRM_IOCTL_MODE_GETFB2, &mut fb)?;
        let modifier = if fb.flags & DRM_MODE_FB_MODIFIERS != 0 {
            fb.modifier[0]
        } else {
            MODIFIER_INVALID
        };
        Ok(Framebuffer {
            width: fb.width,
            height: fb.height,
            format: fb.pixel_format,
            modifier,
            handles: fb.handles,
            pitches: fb.pitches,
            offsets: fb.offsets,
        })
    }

    /// Exports a buffer handle as a read-only DMA-BUF.
    pub fn export(&self, handle: u32) -> io::Result<OwnedFd> {
        let mut prime = DrmPrimeHandle {
            handle,
            flags: libc::O_CLOEXEC as u32,
            fd: -1,
        };
        self.ioctl(DRM_IOCTL_PRIME_HANDLE_TO_FD, &mut prime)?;
        if prime.fd < 0 {
            return Err(io::Error::other("PRIME export returned no fd"));
        }
        // SAFETY: the kernel just created this descriptor for us.
        Ok(unsafe { OwnedFd::from_raw_fd(prime.fd) })
    }

    /// Drops our reference to a buffer handle (every `GETFB2` takes one).
    pub fn close_handle(&self, handle: u32) {
        let mut close = DrmGemClose { handle, pad: 0 };
        if let Err(error) = self.ioctl(DRM_IOCTL_GEM_CLOSE, &mut close) {
            eprintln!("snail-capture: GEM_CLOSE {handle} failed: {error}");
        }
    }

    /// Blocks until the next vblank of the CRTC at `pipe` (its index in
    /// [`Resources::crtcs`]).
    pub fn wait_vblank(&self, pipe: u32) -> io::Result<Vblank> {
        let mut wait = DrmWaitVblank {
            kind: DRM_VBLANK_RELATIVE
                | ((pipe << DRM_VBLANK_HIGH_CRTC_SHIFT) & DRM_VBLANK_HIGH_CRTC_MASK),
            sequence: 1,
            ..DrmWaitVblank::default()
        };
        self.ioctl(DRM_IOCTL_WAIT_VBLANK, &mut wait)?;
        let seconds = u64::try_from(wait.seconds).unwrap_or(0);
        let microseconds = u64::try_from(wait.microseconds).unwrap_or(0);
        Ok(Vblank {
            time_ns: seconds * 1_000_000_000 + microseconds * 1_000,
        })
    }
}

fn mode_of(mode: &DrmModeModeInfo) -> Mode {
    let total = u64::from(mode.htotal) * u64::from(mode.vtotal);
    let refresh_millihz = (u64::from(mode.clock) * 1_000_000)
        .checked_div(total)
        .map_or(mode.vrefresh * 1_000, |millihz| millihz as u32);
    Mode {
        width: u32::from(mode.hdisplay),
        height: u32::from(mode.vdisplay),
        refresh_millihz,
    }
}

/// Plane role from its properties.
pub fn plane_type(properties: &[(String, u64)]) -> Option<PlaneType> {
    let (_, value) = properties.iter().find(|(name, _)| name == "type")?;
    Some(match value {
        0 => PlaneType::Overlay,
        1 => PlaneType::Primary,
        2 => PlaneType::Cursor,
        _ => return None,
    })
}

/// A plane property value, if present.
pub fn property(properties: &[(String, u64)], name: &str) -> Option<u64> {
    properties
        .iter()
        .find(|(property, _)| property == name)
        .map(|(_, value)| *value)
}

/// DRM fourcc as text (`XR24`).
pub fn fourcc(format: u32) -> String {
    format
        .to_le_bytes()
        .iter()
        .map(|byte| {
            if byte.is_ascii_graphic() {
                char::from(*byte)
            } else {
                '?'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structs_match_the_kernel_abi() {
        assert_eq!(size_of::<DrmModeCardRes>(), 64);
        assert_eq!(size_of::<DrmModeModeInfo>(), 68);
        assert_eq!(size_of::<DrmModeCrtc>(), 104);
        assert_eq!(size_of::<DrmModeGetEncoder>(), 20);
        assert_eq!(size_of::<DrmModeGetConnector>(), 80);
        assert_eq!(size_of::<DrmModeGetPlaneRes>(), 16);
        assert_eq!(size_of::<DrmModeGetPlane>(), 32);
        assert_eq!(size_of::<DrmModeFbCmd2>(), 104);
        assert_eq!(size_of::<DrmModeObjGetProperties>(), 32);
        assert_eq!(size_of::<DrmModeGetProperty>(), 64);
        assert_eq!(size_of::<DrmPrimeHandle>(), 12);
        assert_eq!(size_of::<DrmGemClose>(), 8);
        assert_eq!(size_of::<DrmSetClientCap>(), 16);
        assert_eq!(size_of::<DrmWaitVblank>(), 24);
    }

    #[test]
    fn ioctl_numbers_match_libdrm() {
        // Values printed by a C program including <drm/drm.h> on x86_64.
        assert_eq!(DRM_IOCTL_MODE_GETRESOURCES, 0xc040_64a0);
        assert_eq!(DRM_IOCTL_MODE_GETCRTC, 0xc068_64a1);
        assert_eq!(DRM_IOCTL_MODE_GETENCODER, 0xc014_64a6);
        assert_eq!(DRM_IOCTL_MODE_GETCONNECTOR, 0xc050_64a7);
        assert_eq!(DRM_IOCTL_MODE_GETPROPERTY, 0xc040_64aa);
        assert_eq!(DRM_IOCTL_MODE_GETPLANERESOURCES, 0xc010_64b5);
        assert_eq!(DRM_IOCTL_MODE_GETPLANE, 0xc020_64b6);
        assert_eq!(DRM_IOCTL_MODE_OBJ_GETPROPERTIES, 0xc020_64b9);
        assert_eq!(DRM_IOCTL_MODE_GETFB2, 0xc068_64ce);
        assert_eq!(DRM_IOCTL_PRIME_HANDLE_TO_FD, 0xc00c_642d);
        assert_eq!(DRM_IOCTL_WAIT_VBLANK, 0xc018_643a);
        assert_eq!(DRM_IOCTL_GEM_CLOSE, 0x4008_6409);
        assert_eq!(DRM_IOCTL_SET_CLIENT_CAP, 0x4010_640d);
    }

    #[test]
    fn framebuffer_handles_and_names() {
        let mut fb = Framebuffer {
            width: 2_560,
            height: 1_440,
            format: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            handles: [5, 5, 0, 0],
            pitches: [10_240, 512, 0, 0],
            offsets: [0, 14_745_600, 0, 0],
        };
        assert_eq!(fb.plane_count(), 2);
        assert_eq!(fb.single_handle(), Some(5));
        assert_eq!(fb.distinct_handles(), [5]);
        fb.handles[1] = 6;
        assert_eq!(fb.single_handle(), None);
        assert_eq!(fb.distinct_handles(), [5, 6]);
        fb.handles = [0; 4];
        assert!(!fb.has_handles());
        assert_eq!(fourcc(fb.format), "XR24");
        let connector = Connector {
            kind: 11,
            kind_id: 2,
            encoder_id: 0,
            connected: true,
        };
        assert_eq!(connector.name(), "HDMI-A-2");
        assert_eq!(connector_type_name(99), "Unknown");
    }

    #[test]
    fn refresh_comes_from_the_pixel_clock() {
        // 2560x1440 @ 165 Hz (CVT-RB): 645 MHz, 2640 x 1481.
        let mode = DrmModeModeInfo {
            clock: 645_000,
            hdisplay: 2_560,
            htotal: 2_640,
            vdisplay: 1_440,
            vtotal: 1_481,
            vrefresh: 165,
            ..DrmModeModeInfo::default()
        };
        let mode = mode_of(&mode);
        assert_eq!((mode.width, mode.height), (2_560, 1_440));
        assert!(
            (164_900..=165_100).contains(&mode.refresh_millihz),
            "{mode:?}"
        );
        let properties = vec![("type".to_owned(), 2), ("CRTC_X".to_owned(), 40)];
        assert_eq!(plane_type(&properties), Some(PlaneType::Cursor));
        assert_eq!(property(&properties, "CRTC_X"), Some(40));
    }
}
