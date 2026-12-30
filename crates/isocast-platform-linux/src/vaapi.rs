//! Synchronous H.264 on AMD and Intel GPUs through VA-API.
//!
//! libva and the GPU's driver are loaded at run time. As with NVENC, frames
//! cross the CPU: BGRA is read back, converted to NV12 and uploaded, so the
//! encoding GPU need not be the one that composites.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use isocast_engine::record::pressure::EncoderPressure;
use isocast_engine::{EncodedVideo, LiveVideoSpec, ParameterSets, Time, VideoEncoder};
use isocast_protocol::CanvasId;
use isocast_protocol::api::H264Profile;

use crate::annexb::{MAX_PACKET, ParsedPacket, parse_packet};
use crate::encoder::avcc;
use crate::frames::{EncoderInput, Frame};
use crate::h264;
use crate::nv12::bgra_to_nv12;

const MAX_KBPS: u32 = 100_000;
const TEXT_CAPACITY: usize = 512;
/// Where rate control starts; it moves the quantizer from the first picture.
const BITRATE_INIT_QP: u32 = 26;

const CQP: u32 = 0;
const VBR: u32 = 1;
const CBR: u32 = 2;

// These mirror native/vaapi.h.
#[repr(C)]
struct NativeConfig {
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    gop: u32,
    qp: u32,
    rate_control: u32,
    profile: u32,
    level_idc: u32,
    log2_max_frame_num: u32,
}

#[repr(C)]
struct NativeHeader {
    data: *const u8,
    bits: u32,
}

#[repr(C)]
struct NativePicture {
    idr: u32,
    frames_since_idr: u32,
    idr_pic_id: u32,
    level_idc: u32,
    sps: NativeHeader,
    pps: NativeHeader,
    slice: NativeHeader,
}

#[repr(C)]
struct NativeInput {
    y: *mut u8,
    uv: *mut u8,
    pitch: usize,
}

type PacketFn = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int;

unsafe extern "C" {
    fn ic_vaapi_probe(
        path: *const c_char,
        name: *mut c_char,
        name_cap: usize,
        error: *mut c_char,
        error_cap: usize,
    ) -> c_int;
    fn ic_vaapi_open(
        path: *const c_char,
        config: *const NativeConfig,
        error: *mut c_char,
        error_cap: usize,
    ) -> *mut c_void;
    fn ic_vaapi_input(
        encoder: *mut c_void,
        input: *mut NativeInput,
        error: *mut c_char,
        error_cap: usize,
    ) -> c_int;
    fn ic_vaapi_encode(
        encoder: *mut c_void,
        picture: *const NativePicture,
        on_packet: PacketFn,
        user: *mut c_void,
        error: *mut c_char,
        error_cap: usize,
    ) -> c_int;
    fn ic_vaapi_set_rate(encoder: *mut c_void, kbps: u32, fps: u32);
    fn ic_vaapi_close(encoder: *mut c_void);
}

struct Text([c_char; TEXT_CAPACITY]);

impl Text {
    fn new() -> Self {
        Self([0; TEXT_CAPACITY])
    }

    fn read(&self) -> String {
        // SAFETY: the bridge writes with snprintf, which always terminates
        // within the capacity it is given, and the array starts zeroed.
        unsafe { CStr::from_ptr(self.0.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }
}

struct Device {
    path: CString,
    name: String,
}

fn probe(path: &Path) -> std::result::Result<Device, String> {
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
    let (mut name, mut error) = (Text::new(), Text::new());
    // SAFETY: NUL-terminated path and writable buffers of the given sizes.
    let result = unsafe {
        ic_vaapi_probe(
            path.as_ptr(),
            name.0.as_mut_ptr(),
            TEXT_CAPACITY,
            error.0.as_mut_ptr(),
            TEXT_CAPACITY,
        )
    };
    if result != 0 {
        return Err(error.read());
    }
    let device = Device {
        path,
        name: name.read(),
    };
    // Some drivers list an encoder they can't run. Opening one encodes a
    // picture, so Doctor and the choice of GPU don't rest on the list.
    Encoder::on(&device, &recording_spec(1280, 720, 30), Some(26))
        .map_err(|error| format!("{error:#}"))?;
    Ok(device)
}

fn first_device(
    nodes: &[PathBuf],
    probe: impl Fn(&Path) -> std::result::Result<Device, String>,
) -> std::result::Result<Device, String> {
    let mut reasons = Vec::new();
    for node in nodes {
        match probe(node) {
            Ok(device) => return Ok(device),
            Err(reason) => reasons.push(format!("{}: {reason}", node.display())),
        }
    }
    if reasons.is_empty() {
        return Err("no GPU render node (/dev/dri/renderD*)".into());
    }
    Err(reasons.join("; "))
}

fn render_nodes() -> Vec<PathBuf> {
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"renderD"))
        .map(|entry| entry.path())
        .collect();
    nodes.sort();
    nodes
}

/// Probed once: a driver installed later needs an engine restart, as with
/// NVENC.
fn device() -> std::result::Result<&'static Device, &'static str> {
    static DEVICE: OnceLock<std::result::Result<Device, String>> = OnceLock::new();
    DEVICE
        .get_or_init(|| {
            let device = first_device(&render_nodes(), probe);
            if let Err(reason) = &device {
                isocast_diagnostics::output::deferred(
                    "info",
                    module_path!(),
                    format!("VA-API unavailable: {reason}"),
                );
            }
            device
        })
        .as_ref()
        .map_err(String::as_str)
}

/// The driver that would encode, or why none can.
pub(crate) fn availability() -> std::result::Result<&'static str, &'static str> {
    device().map(|device| device.name.as_str())
}

struct Native(NonNull<c_void>);

// SAFETY: libva has no thread affinity; the bridge needs one caller at a
// time, which exclusive ownership gives. NonNull keeps it !Sync.
unsafe impl Send for Native {}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the live native encoder.
        unsafe { ic_vaapi_close(self.0.as_ptr()) };
    }
}

unsafe extern "C" fn collect(user: *mut c_void, data: *const u8, len: usize) -> c_int {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `user` is the `Vec` borrowed by `Native::encode` for this
        // synchronous call; the bridge gives `len` readable bytes.
        let (packet, bytes) = unsafe {
            (
                &mut *user.cast::<Vec<u8>>(),
                std::slice::from_raw_parts(data, len),
            )
        };
        let fits = packet.len() + len <= MAX_PACKET;
        if fits {
            packet.extend_from_slice(bytes);
        }
        fits
    }));
    if outcome.unwrap_or(false) { 0 } else { -1 }
}

impl Native {
    fn open(device: &Device, config: &NativeConfig) -> Result<Self> {
        let mut error = Text::new();
        // SAFETY: valid path, configuration and error buffer.
        let raw = unsafe {
            ic_vaapi_open(
                device.path.as_ptr(),
                config,
                error.0.as_mut_ptr(),
                TEXT_CAPACITY,
            )
        };
        match NonNull::new(raw) {
            Some(raw) => Ok(Self(raw)),
            None => bail!("VA-API: {}", error.read()),
        }
    }

    /// The Y and interleaved UV planes to fill, `height` rows of the display
    /// size, and their shared pitch.
    fn input(&mut self, height: usize) -> Result<(&mut [u8], &mut [u8], usize)> {
        let mut input = NativeInput {
            y: std::ptr::null_mut(),
            uv: std::ptr::null_mut(),
            pitch: 0,
        };
        let mut error = Text::new();
        // SAFETY: live exclusive encoder and writable outputs.
        let result = unsafe {
            ic_vaapi_input(
                self.0.as_ptr(),
                &mut input,
                error.0.as_mut_ptr(),
                TEXT_CAPACITY,
            )
        };
        ensure!(result == 0, "VA-API: {}", error.read());
        // SAFETY: at open the bridge checked that both planes hold at least
        // the coded height, which is no less than `height`, without overlap.
        // The mapping stays valid until the next `encode`, which needs `self`.
        Ok(unsafe {
            (
                std::slice::from_raw_parts_mut(input.y, input.pitch * height),
                std::slice::from_raw_parts_mut(input.uv, input.pitch * (height / 2)),
                input.pitch,
            )
        })
    }

    fn encode(&mut self, picture: &NativePicture) -> Result<ParsedPacket> {
        let mut packet: Vec<u8> = Vec::new();
        let mut error = Text::new();
        // SAFETY: header pointers in `picture` outlive this synchronous
        // call, as do the packet and error buffers.
        let result = unsafe {
            ic_vaapi_encode(
                self.0.as_ptr(),
                picture,
                collect,
                (&raw mut packet).cast(),
                error.0.as_mut_ptr(),
                TEXT_CAPACITY,
            )
        };
        ensure!(result == 0, "VA-API: {}", error.read());
        let packet = parse_packet(&packet).context("VA-API")?;
        ensure!(
            packet.picture && packet.keyframe == (picture.idr != 0),
            "VA-API: missing or inconsistent coded picture"
        );
        Ok(packet)
    }
}

/// Mesa 24.2 writes its own Baseline SPS without the constraint flags,
/// though what it encodes for this profile meets them. Without the flags
/// decoders of Constrained Baseline, such as browsers, may refuse it.
fn mark_constrained(sps: &mut [u8]) {
    if let [_, 66, flags, ..] = sps {
        *flags |= 0xc0;
    }
}

fn check_profile(profile: H264Profile, parameters: &ParameterSets) -> Result<()> {
    ensure!(
        parameters.sps.iter().all(|sps| match profile {
            H264Profile::High => sps.get(1) == Some(&100),
            H264Profile::ConstrainedBaseline => {
                sps.get(1) == Some(&66) && sps.get(2).is_some_and(|flags| flags & 0x40 != 0)
            }
        }),
        "video.profile: VA-API did not make the requested {profile:?} profile in its SPS"
    );
    Ok(())
}

pub struct Encoder {
    native: Native,
    spec: LiveVideoSpec,
    qp: Option<u32>,
    input: EncoderInput,
    parameters: ParameterSets,
    ready: Option<EncodedVideo>,
    last: Option<Time>,
    dropped: u64,
    pending_keyframe: bool,
    frames_since_idr: u32,
    idr_pic_id: u32,
    priority: Option<EncoderPressure>,
}

impl Encoder {
    pub fn new(spec: &LiveVideoSpec) -> Result<Self> {
        Self::configured(spec, None)
    }

    pub(crate) fn recording(width: u32, height: u32, fps: u32, quality: u8) -> Result<Self> {
        ensure!(
            (1..=100).contains(&quality),
            "video.encoder.quality: valid range is 1..=100"
        );
        Self::configured(
            &recording_spec(width, height, fps),
            Some(38 - u32::from(quality) * 22 / 100),
        )
    }

    fn configured(spec: &LiveVideoSpec, qp: Option<u32>) -> Result<Self> {
        ensure!(
            crate::format::dimensions_supported(spec.width, spec.height),
            "video.width/height: VA-API requires even dimensions from 16 up to 3840x2160 (or portrait)"
        );
        ensure!(
            crate::format::fps_supported(spec.fps)
                && (1..=MAX_KBPS).contains(&spec.bitrate_kbps)
                && spec.keyframe_interval > 0,
            "video: fps must be 1..=60, bitrate_kbps 1..={MAX_KBPS} and keyframe_interval positive"
        );
        let device = device().map_err(|reason| anyhow::anyhow!("VA-API: {reason}"))?;
        Self::on(device, spec, qp)
    }

    fn on(device: &Device, spec: &LiveVideoSpec, qp: Option<u32>) -> Result<Self> {
        let native = Native::open(
            device,
            &NativeConfig {
                width: spec.width,
                height: spec.height,
                fps: spec.fps,
                kbps: spec.bitrate_kbps,
                gop: spec.keyframe_interval,
                qp: qp.unwrap_or(BITRATE_INIT_QP),
                rate_control: match (qp, spec.constant_bitrate) {
                    (Some(_), _) => CQP,
                    (None, false) => VBR,
                    (None, true) => CBR,
                },
                profile: match spec.profile {
                    H264Profile::High => 0,
                    H264Profile::ConstrainedBaseline => 1,
                },
                level_idc: u32::from(stream(spec, qp).level_idc()),
                log2_max_frame_num: h264::LOG2_MAX_FRAME_NUM,
            },
        )?;
        let mut encoder = Self {
            native,
            spec: *spec,
            qp,
            input: EncoderInput::new(spec.width, spec.height),
            parameters: ParameterSets::default(),
            ready: None,
            last: None,
            dropped: 0,
            pending_keyframe: false,
            frames_since_idr: 0,
            idr_pic_id: 0,
            priority: None,
        };
        // Drivers may rewrite the SPS and PPS they are given, so a black
        // picture tells what the file must describe. It also fails here, not
        // in a take, on a driver that lists the encoder but can't run it.
        let (y, uv, _) = encoder.native.input(spec.height as usize)?;
        y.fill(16);
        uv.fill(128);
        let probe = encoder.encode_input(true)?;
        ensure!(
            !probe.parameters.sps.is_empty() && !probe.parameters.pps.is_empty(),
            "VA-API: the driver returned no SPS/PPS"
        );
        Ok(encoder)
    }

    /// Encode the filled input image, keeping any SPS and PPS it returns.
    fn encode_input(&mut self, idr: bool) -> Result<ParsedPacket> {
        if idr {
            self.frames_since_idr = 0;
            // Clause 7.4.3: consecutive IDR pictures differ in idr_pic_id.
            self.idr_pic_id ^= 1;
        }
        let stream = stream(&self.spec, self.qp);
        let (sps, pps) = (stream.sps(), stream.pps());
        let slice = stream.slice(idr.then_some(self.idr_pic_id), self.frames_since_idr);
        let mut packet = self.native.encode(&NativePicture {
            idr: u32::from(idr),
            frames_since_idr: self.frames_since_idr,
            idr_pic_id: self.idr_pic_id,
            level_idc: u32::from(stream.level_idc()),
            sps: native_header(&sps),
            pps: native_header(&pps),
            slice: native_header(&slice),
        })?;
        self.frames_since_idr += 1;
        if !packet.parameters.sps.is_empty() || !packet.parameters.pps.is_empty() {
            if self.spec.profile == H264Profile::ConstrainedBaseline {
                for sps in &mut packet.parameters.sps {
                    mark_constrained(sps);
                }
            }
            avcc(&packet.parameters)?;
            check_profile(self.spec.profile, &packet.parameters)?;
            ensure!(
                self.qp.is_none()
                    || self.parameters == ParameterSets::default()
                    || packet.parameters == self.parameters,
                "VA-API: SPS/PPS changed during a recording; a new file is required"
            );
            self.parameters = packet.parameters.clone();
        }
        Ok(packet)
    }

    pub(crate) fn decoder_config(&self) -> Result<Vec<u8>> {
        avcc(&self.parameters)
    }

    pub(crate) fn has_priority(&self) -> bool {
        self.priority.is_some()
    }

    pub(crate) fn release_stale_pressure(&mut self) {
        if let Some(priority) = &mut self.priority {
            priority.release_if_stale(self.spec.fps, self.ready.is_none());
        }
    }

    pub(crate) fn clear_priority(&mut self) {
        self.priority = None;
    }
}

fn recording_spec(width: u32, height: u32, fps: u32) -> LiveVideoSpec {
    LiveVideoSpec {
        profile: H264Profile::High,
        width,
        height,
        fps,
        bitrate_kbps: MAX_KBPS,
        constant_bitrate: false,
        keyframe_interval: fps.saturating_mul(2),
        low_latency: true,
    }
}

fn stream(spec: &LiveVideoSpec, qp: Option<u32>) -> h264::Stream {
    h264::Stream {
        profile: spec.profile,
        width: spec.width,
        height: spec.height,
        fps: spec.fps,
        kbps: qp.is_none().then_some(spec.bitrate_kbps),
        init_qp: qp.unwrap_or(BITRATE_INIT_QP),
    }
}

fn native_header(header: &h264::Header) -> NativeHeader {
    NativeHeader {
        data: header.bytes.as_ptr(),
        bits: header.bits,
    }
}

impl VideoEncoder for Encoder {
    type Frame = Frame;

    fn intentional_video_drops(&self) -> u64 {
        self.priority.as_ref().map_or(0, EncoderPressure::refused)
    }

    fn prioritize_video(&mut self, canvas: CanvasId) {
        if self.priority.as_ref().is_some_and(|p| p.canvas == canvas) {
            return;
        }
        self.priority = Some(EncoderPressure::new(canvas));
    }

    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<()> {
        ensure!(
            pts.as_nanos() >= 0 && self.last.is_none_or(|last| pts > last),
            "video.pts: timestamps must be nonnegative and strictly increasing"
        );
        self.pending_keyframe |= keyframe;
        if let Some(priority) = &mut self.priority
            && !priority.admit()
        {
            priority.clear();
            self.dropped += 1;
            return Ok(());
        }
        let first = self.last.is_none();
        let (width, height) = (self.spec.width as usize, self.spec.height as usize);
        if self.ready.is_some()
            || !self.input.convert(frame, pts, |bgra, stride| {
                let (y, uv, pitch) = self.native.input(height)?;
                bgra_to_nv12(bgra, stride, y, uv, pitch, width, height)
            })?
        {
            if !first && let Some(priority) = &mut self.priority {
                priority.set(true);
            }
            self.dropped += 1;
            return Ok(());
        }
        let idr =
            self.pending_keyframe || first || self.frames_since_idr >= self.spec.keyframe_interval;
        let started = Instant::now();
        let packet = self.encode_input(idr);
        let elapsed = started.elapsed();
        if let Some(priority) = &mut self.priority {
            if packet.is_err() {
                priority.clear();
            } else {
                // Never mark a cold-start frame stalled: a warm reservation
                // may park after its first picture.
                let period = Duration::from_secs(1) / self.spec.fps.max(1);
                priority.set(!first && elapsed >= period);
            }
        }
        let packet = packet?;
        if packet.keyframe {
            self.pending_keyframe = false;
        }
        self.last = Some(pts);
        self.ready = Some(EncodedVideo {
            data: packet.data,
            pts,
            dts: pts,
            keyframe: packet.keyframe,
            parameter_sets: packet.keyframe.then(|| self.parameters.clone()),
        });
        Ok(())
    }

    fn receive(&mut self) -> Result<Option<EncodedVideo>> {
        let packet = self.ready.take();
        if packet.is_none() {
            self.release_stale_pressure();
        }
        Ok(packet)
    }

    fn receive_timeout(&mut self, _timeout: Duration) -> Result<Option<EncodedVideo>> {
        // Encoding completes synchronously; there is no worker to wait for.
        self.receive()
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }

    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        ensure!(
            self.qp.is_none(),
            "video.rate: cannot change a fixed-quality recording encoder"
        );
        ensure!(
            (1..=60).contains(&fps) && (1..=MAX_KBPS).contains(&bitrate_kbps),
            "video.rate: fps must be 1..=60 and bitrate_kbps 1..={MAX_KBPS}"
        );
        if fps == self.spec.fps && bitrate_kbps == self.spec.bitrate_kbps {
            return Ok(());
        }
        // SAFETY: exclusive live encoder and bounded scalars.
        unsafe { ic_vaapi_set_rate(self.native.0.as_ptr(), bitrate_kbps, fps) };
        self.spec.fps = fps;
        self.spec.bitrate_kbps = bitrate_kbps;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::FramePool as _;
    use isocast_openh264::openh264;
    use openh264::formats::YUVSource;

    #[test]
    fn the_first_render_node_that_encodes_is_used() {
        let nodes = ["/dev/dri/renderD128", "/dev/dri/renderD129"].map(PathBuf::from);
        let encodes = |wanted: &'static str| {
            move |path: &Path| {
                if path.ends_with(wanted) {
                    Ok(Device {
                        path: CString::new(wanted).unwrap(),
                        name: wanted.into(),
                    })
                } else {
                    Err("the driver has no H.264 encoder".into())
                }
            }
        };
        assert_eq!(
            first_device(&nodes, encodes("renderD129"))
                .ok()
                .unwrap()
                .name,
            "renderD129"
        );
        assert_eq!(
            first_device(&nodes, encodes("neither")).err().unwrap(),
            "/dev/dri/renderD128: the driver has no H.264 encoder; \
             /dev/dri/renderD129: the driver has no H.264 encoder"
        );
        assert_eq!(
            first_device(&[], encodes("neither")).err().unwrap(),
            "no GPU render node (/dev/dri/renderD*)"
        );
    }

    #[test]
    fn an_unmarked_baseline_sps_becomes_constrained() {
        let baseline = |flags| ParameterSets {
            sps: vec![vec![0x67, 66, flags, 31]],
            pps: vec![vec![0x68]],
        };
        let mut parameters = baseline(0);
        assert!(check_profile(H264Profile::ConstrainedBaseline, &parameters).is_err());
        mark_constrained(&mut parameters.sps[0]);
        assert_eq!(parameters, baseline(0xc0));
        check_profile(H264Profile::ConstrainedBaseline, &parameters).unwrap();
        let mut high = [0x67, 100, 0, 31];
        mark_constrained(&mut high);
        assert_eq!(high, [0x67, 100, 0, 31]);
    }

    const SPEC: LiveVideoSpec = LiveVideoSpec {
        profile: H264Profile::High,
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_kbps: 4000,
        constant_bitrate: true,
        keyframe_interval: 60,
        low_latency: false,
    };

    /// Moving diagonal bars over a gradient, so P pictures carry motion.
    fn moving(pool: &mut crate::frames::FramePool, n: usize) -> Frame {
        pool.draw(&mut |pixels, stride| {
            for (y, row) in pixels.chunks_exact_mut(stride).enumerate() {
                for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    let bar = (x + y + n * 4) / 32 % 2 * 60;
                    let level = (40 + (x + 2 * y) % 128 + bar) as u8;
                    *pixel = [level, 128, 255 - level, 255];
                }
            }
        })
        .unwrap()
        .unwrap()
    }

    fn fill_noise(pixels: &mut [u8], seed: &mut u32) {
        for byte in pixels {
            *seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            *byte = (*seed >> 16) as u8;
        }
    }

    struct Decoder(openh264::decoder::Decoder);

    impl Decoder {
        fn new() -> Self {
            Self(
                openh264::decoder::Decoder::with_api_config(
                    isocast_openh264::api().unwrap(),
                    openh264::decoder::DecoderConfig::new(),
                )
                .unwrap(),
            )
        }

        /// The larger of the mean luma and mean chroma errors against `frame`.
        fn error(&mut self, packet: &EncodedVideo, frame: &Frame) -> f64 {
            let mut annex_b = Vec::new();
            let parameters = packet.parameter_sets.clone().unwrap_or_default();
            for nal in parameters.sps.iter().chain(&parameters.pps) {
                annex_b.extend_from_slice(&[0, 0, 0, 1]);
                annex_b.extend_from_slice(nal);
            }
            let mut bytes = packet.data.as_slice();
            while let Some((size, rest)) = bytes.split_first_chunk::<4>() {
                let (nal, rest) = rest.split_at(u32::from_be_bytes(*size) as usize);
                annex_b.extend_from_slice(&[0, 0, 0, 1]);
                annex_b.extend_from_slice(nal);
                bytes = rest;
            }
            let decoded = self.0.decode(&annex_b).unwrap().unwrap();
            let (width, height) = (frame.width() as usize, frame.height() as usize);
            assert_eq!(decoded.dimensions(), (width, height));
            let source = frame.read_bgra().unwrap();
            let (mut y, mut uv) = (vec![0; width * height], vec![0; width * height / 2]);
            bgra_to_nv12(&source, width * 4, &mut y, &mut uv, width, width, height).unwrap();
            let strides = decoded.strides();
            let mean = |want: &[u8], got: &dyn Fn(usize, usize) -> u8| {
                let sum: u64 = want
                    .iter()
                    .enumerate()
                    .map(|(n, want)| u64::from(want.abs_diff(got(n % width, n / width))))
                    .sum();
                sum as f64 / want.len() as f64
            };
            let luma = mean(&y, &|x, row| decoded.y()[row * strides.0 + x]);
            let chroma = mean(&uv, &|x, row| {
                if x % 2 == 0 {
                    decoded.u()[row * strides.1 + x / 2]
                } else {
                    decoded.v()[row * strides.2 + x / 2]
                }
            });
            luma.max(chroma)
        }
    }

    fn at(n: u32, fps: u32) -> Time {
        Time::from_nanos(1_000_000_000).add_ticks(u64::from(n), fps)
    }

    #[test]
    #[ignore = "requires a GPU with VA-API H.264 encoding, and OpenH264"]
    fn hardware_pictures_decode_to_the_input() {
        // Cropped both ways, exact, and portrait.
        for (width, height) in [(1920, 1080), (1366, 768), (1280, 720), (1080, 1920)] {
            for profile in [H264Profile::High, H264Profile::ConstrainedBaseline] {
                let mut pool = crate::frames::FramePool::new(width, height).unwrap();
                let mut encoder = Encoder::new(&LiveVideoSpec {
                    profile,
                    width,
                    height,
                    bitrate_kbps: 20_000,
                    keyframe_interval: 5,
                    ..SPEC
                })
                .unwrap();
                let mut decoder = Decoder::new();
                for n in 0..12 {
                    let frame = moving(&mut pool, n as usize);
                    encoder.encode(&frame, at(n, 30), n == 7).unwrap();
                    let packet = encoder.receive().unwrap().unwrap();
                    // Every fifth picture, and again five after the forced one.
                    assert_eq!(packet.keyframe, matches!(n, 0 | 5 | 7), "picture {n}");
                    assert_eq!((packet.pts, packet.dts), (at(n, 30), at(n, 30)));
                    let error = decoder.error(&packet, &frame);
                    assert!(error < 4.0, "{width}x{height} {profile:?} {n}: {error}");
                }
                assert_eq!(encoder.dropped(), 0);
            }
        }
    }

    #[test]
    #[ignore = "requires a GPU with VA-API H.264 encoding, and OpenH264"]
    fn hardware_sizes_encode_correctly_or_refuse() {
        for (width, height) in [
            (16, 16),
            (64, 64),
            (96, 128),
            (128, 96),
            (128, 128),
            (256, 144),
            (320, 180),
            (3840, 2160),
            (2160, 3840),
        ] {
            let mut encoder = match Encoder::recording(width, height, 30, 80) {
                Ok(encoder) => encoder,
                Err(error) => {
                    // The smallest size every known driver takes is 256x128.
                    assert!(width.min(height) < 128 || width < 256, "{error:#}");
                    continue;
                }
            };
            assert!(height >= 96, "{width}x{height} can hang a GPU");
            let mut pool = crate::frames::FramePool::new(width, height).unwrap();
            let mut decoder = Decoder::new();
            for n in 0..3 {
                let frame = moving(&mut pool, n as usize);
                encoder.encode(&frame, at(n, 30), false).unwrap();
                let packet = encoder.receive().unwrap().unwrap();
                let error = decoder.error(&packet, &frame);
                assert!(error < 4.0, "{width}x{height} {n}: {error}");
            }
        }
    }

    #[test]
    #[ignore = "requires a GPU with VA-API H.264 encoding, and OpenH264"]
    fn hardware_encoders_work_at_once_on_other_threads() {
        let encoders: Vec<_> = (0..6).map(|_| Encoder::new(&SPEC).unwrap()).collect();
        let workers: Vec<_> = encoders
            .into_iter()
            .map(|mut encoder| {
                std::thread::spawn(move || {
                    let mut pool = crate::frames::FramePool::new(1280, 720).unwrap();
                    let mut decoder = Decoder::new();
                    for n in 0..30 {
                        let frame = moving(&mut pool, n as usize);
                        encoder.encode(&frame, at(n, 30), false).unwrap();
                        let packet = encoder.receive().unwrap().unwrap();
                        assert!(decoder.error(&packet, &frame) < 6.0);
                    }
                    let frame = moving(&mut pool, 30);
                    assert!(encoder.encode(&frame, at(0, 30), false).is_err());
                    encoder.encode(&frame, at(30, 30), false).unwrap();
                    encoder.encode(&frame, at(31, 30), false).unwrap();
                    assert_eq!(encoder.dropped(), 1);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    #[ignore = "requires a GPU with VA-API H.264 encoding"]
    fn hardware_pictures_at_low_frame_rates_fit() {
        let mut pool = crate::frames::FramePool::new(1280, 720).unwrap();
        let still = moving(&mut pool, 0);
        let mut seed = 1u32;
        let noise = pool
            .draw(&mut |pixels, _| {
                fill_noise(pixels, &mut seed);
            })
            .unwrap()
            .unwrap();
        // Opened slow, and slowed down after opening.
        for (constant, opened, fps) in [(true, 1, 1), (false, 5, 5), (true, 30, 1), (false, 30, 2)]
        {
            let mut encoder = Encoder::new(&LiveVideoSpec {
                fps: opened,
                bitrate_kbps: 50_000,
                constant_bitrate: constant,
                ..SPEC
            })
            .unwrap();
            encoder.set_rate(fps, 50_000).unwrap();
            for n in 0..90 {
                let frame = if n < 70 { &still } else { &noise };
                encoder
                    .encode(frame, at(n, fps), false)
                    .unwrap_or_else(|error| panic!("{constant} {opened} {fps} {n}: {error:#}"));
                assert!(encoder.receive().unwrap().is_some());
            }
        }
    }

    #[test]
    #[ignore = "requires a GPU with VA-API H.264 encoding"]
    fn hardware_holds_and_changes_its_bitrate() {
        let mut pool = crate::frames::FramePool::new(1280, 720).unwrap();
        let still = moving(&mut pool, 0);
        let mut seed = 1u32;
        for constant in [true, false] {
            let mut encoder = Encoder::new(&LiveVideoSpec {
                constant_bitrate: constant,
                ..SPEC
            })
            .unwrap();
            let mut seconds = [0usize; 8];
            for n in 0..240 {
                if n == 120 {
                    encoder.set_rate(30, 2000).unwrap();
                }
                // A still picture needs padding; noise needs holding back.
                // More noise than this passes 2000 kbps at any quantizer.
                let noise = pool
                    .draw(&mut |pixels, _| {
                        let noisy = pixels.len() / 6;
                        fill_noise(&mut pixels[..noisy], &mut seed);
                    })
                    .unwrap()
                    .unwrap();
                let frame = if constant { &still } else { &noise };
                encoder.encode(frame, at(n, 30), n % 60 == 0).unwrap();
                let packet = encoder.receive().unwrap().unwrap();
                assert_eq!(packet.keyframe, n % 60 == 0);
                seconds[(n / 30) as usize] += packet.data.len() * 8 / 1000;
            }
            // The first second after a start or change is rate control settling.
            if constant {
                assert!(seconds[1..4].iter().all(|k| (3400..=4600).contains(k)));
                assert!(seconds[5..].iter().all(|k| (1700..=2300).contains(k)));
            } else {
                assert!(seconds[1..4].iter().all(|k| *k <= 4800));
                assert!(seconds[5..].iter().all(|k| *k <= 2400));
            }
        }
        assert!(
            Encoder::recording(1280, 720, 30, 80)
                .unwrap()
                .set_rate(30, 2000)
                .is_err()
        );
    }
}
