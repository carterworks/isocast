//! Synchronous Linux NVENC H.264 using the system NVIDIA driver.
//!
//! One input and one output are retained per encoder. Native completion blocks
//! the calling writer/live-encoder worker, just like the software backend; no
//! detached worker or timeout pretends to cancel a driver call. BGRA readback
//! and Rec.709 conversion remain on the CPU in this first hardware path.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use isocast_engine::record::pressure::EncoderPressure;
use isocast_engine::{EncodedVideo, LiveVideoSpec, ParameterSets, Time, VideoEncoder};
use isocast_protocol::CanvasId;
use isocast_protocol::api::H264Profile;

use crate::annexb::{MAX_PACKET, ParsedPacket, nals, parameters, parse_packet};
use crate::encoder::avcc;
use crate::frames::{EncoderInput, Frame};
use crate::nv12::bgra_to_nv12;

const MAX_KBPS: u32 = 100_000;
const ERROR_CAPACITY: usize = 512;
/// Slots kept free for recording/stream outputs once the driver's session cap
/// has been observed, when software fallback is available for previews.
const RESERVED_FOR_PRIMARY: usize = 2;
/// Conservative preview cap before any driver session limit is observed (so
/// previews cannot fill an 8-session GeForce card before recording starts).
const MAX_UNPROBED_PREVIEWS: usize = 4;

const ERR_PERMANENT: c_int = 2;
const ERR_SESSION_LIMIT: c_int = 3;
const SET_RATE_REFUSED: c_int = -2;

type PacketFn = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> c_int;

// A failed initial session probe can be transient (for example another app
// holds every session). A later successful open supersedes that verdict,
// without probing again while our own encoders may hold the session budget.
static SESSION_OPENED: AtomicBool = AtomicBool::new(false);
static PERMANENT_ERROR: OnceLock<String> = OnceLock::new();
static LEDGER: Mutex<SessionLedger> = Mutex::new(SessionLedger::new());

#[derive(Debug, Default)]
struct SessionLedger {
    primary: usize,
    preview: usize,
    observed_cap: Option<usize>,
}

impl SessionLedger {
    const fn new() -> Self {
        Self {
            primary: 0,
            preview: 0,
            observed_cap: None,
        }
    }

    fn active(&self) -> usize {
        self.primary + self.preview
    }

    fn try_reserve(&mut self, preview: bool, allow_preview_cap: bool) -> Result<(), String> {
        if preview && allow_preview_cap {
            let active = self.active();
            if let Some(cap) = self.observed_cap {
                if active + 1 + RESERVED_FOR_PRIMARY > cap {
                    return Err(format!(
                        "NVENC: reserving {RESERVED_FOR_PRIMARY} of {cap} observed sessions for recording/streaming"
                    ));
                }
            } else if self.preview >= MAX_UNPROBED_PREVIEWS {
                return Err(format!(
                    "NVENC: limiting low-latency previews to {MAX_UNPROBED_PREVIEWS} sessions to keep headroom for recording/streaming"
                ));
            }
        }
        if preview {
            self.preview += 1;
        } else {
            self.primary += 1;
        }
        Ok(())
    }

    fn note_opened(&mut self) {
        let active = self.active();
        if self.observed_cap.is_some_and(|cap| active > cap) {
            self.observed_cap = Some(active);
        }
    }

    fn note_session_limit(&mut self) {
        // The failing caller still holds its tentative lease until Drop.
        let others = self.active().saturating_sub(1);
        if others > 0 {
            self.observed_cap = Some(others);
        }
    }

    fn release(&mut self, preview: bool) {
        if preview {
            self.preview = self.preview.saturating_sub(1);
        } else {
            self.primary = self.primary.saturating_sub(1);
        }
    }
}

struct SessionLease {
    preview: bool,
}

impl SessionLease {
    fn acquire(preview: bool) -> Result<Self> {
        {
            let mut ledger = LEDGER.lock().unwrap_or_else(|p| p.into_inner());
            if ledger.try_reserve(preview, true).is_ok() {
                return Ok(Self { preview });
            }
        }
        // Only hold back a preview session when software fallback is installed.
        let has_software = isocast_openh264::check().is_ok();
        let mut ledger = LEDGER.lock().unwrap_or_else(|p| p.into_inner());
        ledger
            .try_reserve(preview, has_software)
            .map_err(anyhow::Error::msg)?;
        Ok(Self { preview })
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        LEDGER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .release(self.preview);
    }
}

unsafe extern "C" {
    fn ic_nvenc_probe(err_kind: *mut c_int, error: *mut c_char, error_cap: usize) -> c_int;
    fn ic_nvenc_open(
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        gop: u32,
        qp: u32,
        cbr: u32,
        profile: u32,
        err_kind: *mut c_int,
        error: *mut c_char,
        error_cap: usize,
    ) -> *mut c_void;
    fn ic_nvenc_headers(
        encoder: *mut c_void,
        out: *mut u8,
        capacity: usize,
        written: *mut usize,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
    fn ic_nvenc_staging(encoder: *mut c_void, size: *mut usize, pitch: *mut usize) -> *mut u8;
    fn ic_nvenc_encode(
        encoder: *mut c_void,
        pts: i64,
        force_idr: u32,
        on_packet: PacketFn,
        user: *mut c_void,
        output_pts: *mut i64,
        keyframe: *mut u32,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
    fn ic_nvenc_set_rate(
        encoder: *mut c_void,
        kbps: u32,
        fps: u32,
        error: *mut c_char,
        error_cap: usize,
    ) -> i32;
    fn ic_nvenc_close(encoder: *mut c_void);
}

struct Native(NonNull<c_void>);

// SAFETY: the bridge detaches its CUDA context between calls and pushes it on
// each caller thread. Borrowing staging requires exclusive access to the owner,
// so it cannot move or submit work while borrowed. NonNull keeps it !Sync.
unsafe impl Send for Native {}

impl Native {
    fn staging(&mut self) -> Result<(&mut [u8], usize)> {
        let (mut size, mut pitch) = (0, 0);
        // SAFETY: live exclusive session and writable scalar outputs.
        let ptr = unsafe { ic_nvenc_staging(self.0.as_ptr(), &mut size, &mut pitch) };
        ensure!(
            !ptr.is_null(),
            "NVENC: staging unavailable after encoder failure"
        );
        // SAFETY: the bridge owns one initialized `size`-byte host allocation
        // until close. No driver use overlaps this borrow: upload is synchronous.
        Ok((unsafe { std::slice::from_raw_parts_mut(ptr, size) }, pitch))
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of the live native session.
        unsafe { ic_nvenc_close(self.0.as_ptr()) };
    }
}

fn error_message(error: &[c_char; ERROR_CAPACITY]) -> String {
    // The last byte remains zero even if the bridge fills the rest.
    // SAFETY: the zero-initialized fixed array is always NUL-terminated.
    unsafe { CStr::from_ptr(error.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

unsafe extern "C" fn collect_packet(user: *mut c_void, ptr: *const u8, len: usize) -> c_int {
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        if ptr.is_null() || len == 0 || len > MAX_PACKET {
            bail!("NVENC: invalid Annex B packet size {len}");
        }
        // SAFETY: `ic_nvenc_encode` holds the bitstream locked for the duration
        // of this synchronous callback and guarantees `len` readable bytes.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        parse_packet(bytes)
    }));
    let result = match outcome {
        Ok(result) => result,
        Err(_) => Err(anyhow!("NVENC: panic while parsing encoded packet")),
    };
    let ok = result.is_ok();
    // SAFETY: `user` points to the caller's stack `Option<Result<ParsedPacket>>`,
    // exclusively borrowed for the synchronous `ic_nvenc_encode` call.
    unsafe {
        *user.cast::<Option<Result<ParsedPacket>>>() = Some(result);
    }
    if ok { 0 } else { -1 }
}

fn read_headers(native: &Native, profile: H264Profile) -> Result<ParameterSets> {
    let mut headers = vec![0u8; 4096];
    let mut length = 0;
    let mut error = [0; ERROR_CAPACITY];
    // SAFETY: native is live and output/length/error have the given capacity.
    let mut result = unsafe {
        ic_nvenc_headers(
            native.0.as_ptr(),
            headers.as_mut_ptr(),
            headers.len(),
            &mut length,
            error.as_mut_ptr(),
            error.len(),
        )
    };
    if result != 0 && length > headers.len() && length <= 64 * 1024 {
        headers.resize(length, 0);
        // SAFETY: resized to the required length reported by the bridge.
        result = unsafe {
            ic_nvenc_headers(
                native.0.as_ptr(),
                headers.as_mut_ptr(),
                headers.len(),
                &mut length,
                error.as_mut_ptr(),
                error.len(),
            )
        };
    }
    ensure!(result == 0, "{}", error_message(&error));
    let slice = headers
        .get(..length)
        .context("NVENC: invalid header length")?;
    let params = parameters(&nals(slice)?);
    avcc(&params)?;
    ensure!(
        params.sps.iter().all(|sps| match profile {
            H264Profile::High => sps.get(1) == Some(&100),
            H264Profile::ConstrainedBaseline => {
                sps.get(1) == Some(&66) && sps.get(2).is_some_and(|f| f & 0x40 != 0)
            }
        }),
        "video.profile: NVENC did not make the requested {profile:?} profile in its SPS"
    );
    Ok(params)
}

fn record_open_failure(kind: c_int, reason: &str) {
    if kind == ERR_PERMANENT && !SESSION_OPENED.load(Ordering::Acquire) {
        if PERMANENT_ERROR.set(reason.to_owned()).is_ok() {
            isocast_diagnostics::output::deferred(
                "info",
                module_path!(),
                format!("NVENC unavailable: {reason}"),
            );
        }
    } else if kind == ERR_SESSION_LIMIT {
        LEDGER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .note_session_limit();
    }
}

pub struct Encoder {
    // Drop `native` before `_lease` so the driver session closes before the
    // ledger slot is returned to another caller.
    native: Native,
    _lease: SessionLease,
    spec: LiveVideoSpec,
    input: EncoderInput,
    parameters: ParameterSets,
    ready: Option<EncodedVideo>,
    last: Option<Time>,
    dropped: u64,
    pending_keyframe: bool,
    recording: bool,
    rate_uncertain: bool,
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
            &LiveVideoSpec {
                profile: H264Profile::High,
                width,
                height,
                fps,
                bitrate_kbps: 100_000,
                constant_bitrate: false,
                keyframe_interval: fps.saturating_mul(2),
                low_latency: true,
            },
            Some(38 - u32::from(quality) * 22 / 100),
        )
    }

    fn configured(spec: &LiveVideoSpec, qp: Option<u32>) -> Result<Self> {
        ensure!(
            crate::format::dimensions_supported(spec.width, spec.height),
            "video.width/height: NVENC requires even dimensions from 16 up to 3840x2160 (or portrait)"
        );
        ensure!(
            crate::format::fps_supported(spec.fps)
                && (1..=100_000).contains(&spec.bitrate_kbps)
                && spec.keyframe_interval > 0,
            "video: fps must be 1..=60, bitrate_kbps 1..=100000 and keyframe_interval positive"
        );
        if let Some(reason) = permanently_unavailable() {
            bail!("{reason}");
        }
        let preview = qp.is_none() && spec.low_latency;
        let lease = SessionLease::acquire(preview)?;
        let mut err_kind = 0;
        let mut error = [0; ERROR_CAPACITY];
        // SAFETY: scalar settings were bounded above; err_kind and error are
        // writable and the bridge returns either a uniquely owned session or null.
        let raw = unsafe {
            ic_nvenc_open(
                spec.width,
                spec.height,
                spec.fps,
                spec.bitrate_kbps,
                spec.keyframe_interval,
                qp.unwrap_or(u32::MAX),
                u32::from(spec.constant_bitrate),
                match spec.profile {
                    H264Profile::High => 0,
                    H264Profile::ConstrainedBaseline => 1,
                },
                &mut err_kind,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let Some(raw) = NonNull::new(raw) else {
            let reason = error_message(&error);
            record_open_failure(err_kind, &reason);
            bail!("{reason}");
        };
        let native = Native(raw);
        let parameters = read_headers(&native, spec.profile)?;
        LEDGER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .note_opened();
        SESSION_OPENED.store(true, Ordering::Release);
        Ok(Self {
            native,
            _lease: lease,
            spec: *spec,
            input: EncoderInput::new(spec.width, spec.height),
            parameters,
            ready: None,
            last: None,
            dropped: 0,
            pending_keyframe: false,
            recording: qp.is_some(),
            rate_uncertain: false,
            priority: None,
        })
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
        if self.ready.is_some()
            || !self.input.convert(frame, pts, |bgra, stride| {
                let (staging, pitch) = self.native.staging()?;
                let (width, height) = (self.spec.width as usize, self.spec.height as usize);
                let (y, uv) = staging.split_at_mut(pitch * height);
                bgra_to_nv12(bgra, stride, y, uv, pitch, width, height)
            })?
        {
            if !first && let Some(priority) = &mut self.priority {
                priority.set(true);
            }
            self.dropped += 1;
            return Ok(());
        }
        let force_idr = self.pending_keyframe || first;
        let mut parsed: Option<Result<ParsedPacket>> = None;
        let mut output_pts = 0;
        let mut idr = 0;
        let mut error = [0; ERROR_CAPACITY];
        let started = Instant::now();
        // SAFETY: the staging borrow has ended; `parsed` and all scalar
        // outputs remain alive and exclusively used for this synchronous call.
        let result = unsafe {
            ic_nvenc_encode(
                self.native.0.as_ptr(),
                pts.as_nanos(),
                u32::from(force_idr),
                collect_packet,
                (&raw mut parsed).cast(),
                &mut output_pts,
                &mut idr,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let elapsed = started.elapsed();
        if result != 0 {
            if let Some(priority) = &mut self.priority {
                priority.clear();
            }
            if let Some(Err(err)) = parsed {
                return Err(err);
            }
            bail!("{}", error_message(&error));
        }
        if let Some(priority) = &mut self.priority {
            // Never mark a cold-start frame stalled: a warm reservation may
            // park after its first picture.
            let period = Duration::from_secs(1) / self.spec.fps.max(1);
            priority.set(!first && elapsed >= period);
        }
        ensure!(
            output_pts == pts.as_nanos(),
            "NVENC: reordered or mismatched output timestamp"
        );
        let packet = parsed.context("NVENC: missing encoded packet")??;
        if !packet.parameters.sps.is_empty() || !packet.parameters.pps.is_empty() {
            avcc(&packet.parameters)?;
            ensure!(
                !self.recording || packet.parameters == self.parameters,
                "NVENC: SPS/PPS changed during a recording; a new file is required"
            );
            self.parameters = packet.parameters;
        }
        ensure!(
            packet.picture && packet.keyframe == (idr != 0),
            "NVENC: missing or inconsistent coded picture"
        );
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
        self.receive()
    }

    fn dropped(&self) -> u64 {
        self.dropped
    }

    fn rate_uncertain(&self) -> bool {
        self.rate_uncertain
    }

    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        ensure!(
            !self.recording,
            "video.rate: cannot change a fixed-quality recording encoder"
        );
        ensure!(
            (1..=60).contains(&fps) && (1..=MAX_KBPS).contains(&bitrate_kbps),
            "video.rate: fps must be 1..=60 and bitrate_kbps 1..={MAX_KBPS}"
        );
        if fps == self.spec.fps && bitrate_kbps == self.spec.bitrate_kbps && !self.rate_uncertain {
            return Ok(());
        }
        let mut error = [0; ERROR_CAPACITY];
        // SAFETY: exclusive live session and bounded scalar settings/error buffer.
        let result = unsafe {
            ic_nvenc_set_rate(
                self.native.0.as_ptr(),
                bitrate_kbps,
                fps,
                error.as_mut_ptr(),
                error.len(),
            )
        };
        if result == SET_RATE_REFUSED {
            // Refused before touching the live session; keep rate_uncertain as-is.
            bail!("{}", error_message(&error));
        }
        if result != 0 {
            self.rate_uncertain = true;
            bail!("{}", error_message(&error));
        }
        self.rate_uncertain = false;
        self.spec.fps = fps;
        self.spec.bitrate_kbps = bitrate_kbps;
        self.parameters = read_headers(&self.native, self.spec.profile)?;
        Ok(())
    }
}

pub(crate) fn permanently_unavailable() -> Option<&'static str> {
    if SESSION_OPENED.load(Ordering::Acquire) {
        return None;
    }
    PERMANENT_ERROR.get().map(String::as_str)
}

pub(crate) fn availability() -> &'static Result<(), String> {
    static AVAILABLE: OnceLock<Result<(), String>> = OnceLock::new();
    static OPENED: Result<(), String> = Ok(());
    if SESSION_OPENED.load(Ordering::Acquire) {
        return &OPENED;
    }
    let probe = AVAILABLE.get_or_init(|| {
        if let Some(reason) = PERMANENT_ERROR.get() {
            return Err(reason.clone());
        }
        let mut err_kind = 0;
        let mut error = [0; ERROR_CAPACITY];
        // SAFETY: writable scalar and bounded error buffer; probe allocates no
        // encoder staging or bitstream buffers.
        let rc = unsafe { ic_nvenc_probe(&mut err_kind, error.as_mut_ptr(), error.len()) };
        if rc == 0 {
            Ok(())
        } else {
            let reason = error_message(&error);
            if err_kind == ERR_PERMANENT {
                record_open_failure(err_kind, &reason);
            } else {
                isocast_diagnostics::output::deferred(
                    "info",
                    module_path!(),
                    format!("NVENC unavailable: {reason}"),
                );
            }
            Err(reason)
        }
    });
    if SESSION_OPENED.load(Ordering::Acquire) {
        &OPENED
    } else {
        probe
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use isocast_engine::FramePool as _;
    use isocast_openh264::openh264;
    use openh264::formats::YUVSource;

    #[test]
    fn session_ledger_reserves_slots_for_primary_outputs() {
        let mut ledger = SessionLedger::new();
        for _ in 0..MAX_UNPROBED_PREVIEWS {
            ledger.try_reserve(true, true).unwrap();
            ledger.note_opened();
        }
        assert!(ledger.try_reserve(true, true).is_err());
        // Without software fallback, previews are not artificially blocked.
        ledger.try_reserve(true, false).unwrap();
        ledger.release(true);
        // Primary outputs (recording/stream) are never blocked by the preview cap.
        ledger.try_reserve(false, true).unwrap();
        ledger.note_opened();
        // Observing a driver cap of 5 keeps 2 slots reserved for primary.
        ledger.try_reserve(false, true).unwrap();
        ledger.note_session_limit();
        ledger.release(false);
        assert_eq!(ledger.observed_cap, Some(5));
        ledger.release(true);
        ledger.release(true);
        // active = 3 (1 primary + 2 preview); 3 + 1 + 2 > 5 -> refused.
        assert!(ledger.try_reserve(true, true).is_err());
        ledger.release(true);
        // active = 2; 2 + 1 + 2 <= 5 -> allowed.
        ledger.try_reserve(true, true).unwrap();
        // Higher-cap GPUs grow observed_cap when more sessions succeed.
        for _ in 0..4 {
            ledger.try_reserve(false, true).unwrap();
            ledger.note_opened();
        }
        assert_eq!(ledger.observed_cap, Some(7));
    }

    #[test]
    fn parse_packet_converts_annex_b_once_to_avcc() {
        let raw = [
            0, 0, 0, 1, 0x67, 100, 0, 31, 0, 0, 1, 0x68, 1, 0, 0, 1, 0x65, 0xaa, 0xbb,
        ];
        let mut out: Option<Result<ParsedPacket>> = None;
        // SAFETY: `out` and `raw` are valid for the synchronous callback.
        let rc = unsafe { collect_packet((&raw mut out).cast(), raw.as_ptr(), raw.len()) };
        assert_eq!(rc, 0);
        let parsed = out.unwrap().unwrap();
        assert!(parsed.picture && parsed.keyframe);
        assert_eq!(parsed.parameters.sps, vec![vec![0x67, 100, 0, 31]]);
        assert_eq!(parsed.parameters.pps, vec![vec![0x68, 1]]);
        assert_eq!(parsed.data, [0, 0, 0, 3, 0x65, 0xaa, 0xbb]);
    }

    #[test]
    #[ignore = "requires NVIDIA GPU and NVENC/CUDA driver libraries"]
    fn hardware_threads_admission_timestamps_rate_and_idr() {
        let spec = LiveVideoSpec {
            profile: H264Profile::High,
            width: 320,
            height: 180,
            fps: 30,
            bitrate_kbps: 1000,
            constant_bitrate: true,
            keyframe_interval: 60,
            low_latency: true,
        };
        // Open three simultaneous sessions on this thread, then move them to
        // separate writer threads. CUDA context ownership must follow each call.
        let encoders: Vec<_> = [
            H264Profile::High,
            H264Profile::ConstrainedBaseline,
            H264Profile::ConstrainedBaseline,
        ]
        .into_iter()
        .map(|profile| Encoder::new(&LiveVideoSpec { profile, ..spec }).unwrap())
        .collect();
        let workers: Vec<_> = encoders
            .into_iter()
            // One live encoder gets a larger canvas. All three must
            // decode at the configured stream size.
            .zip([1, 1, 2])
            .map(|(mut encoder, scale)| {
                std::thread::spawn(move || {
                    let mut pool = crate::frames::FramePool::new(320 * scale, 180 * scale).unwrap();
                    let frame = pool
                        .draw(&mut |pixels, _| pixels.fill(255))
                        .unwrap()
                        .unwrap();
                    let first = Time::from_nanos(1_000_000_000);
                    encoder.encode(&frame, first, false).unwrap();
                    encoder
                        .encode(&frame, first.add_ticks(1, 30), false)
                        .unwrap();
                    assert_eq!(encoder.dropped(), 1);
                    let packet = encoder.receive().unwrap().unwrap();
                    assert!(packet.keyframe);
                    assert_eq!((packet.pts, packet.dts), (first, first));
                    let mut annex_b = Vec::new();
                    let parameters = packet.parameter_sets.unwrap();
                    match encoder.spec.profile {
                        H264Profile::High => assert_eq!(parameters.sps[0][1], 100),
                        H264Profile::ConstrainedBaseline => {
                            assert_eq!(parameters.sps[0][1], 66);
                            assert_eq!(parameters.sps[0][2] & 0x40, 0x40);
                            // PPS ids 0, 0 ("1", "1"), then CAVLC ("0").
                            assert_eq!(parameters.pps[0][1] & 0xe0, 0xc0);
                        }
                    }
                    for nal in parameters.sps.iter().chain(&parameters.pps) {
                        annex_b.extend_from_slice(&[0, 0, 0, 1]);
                        annex_b.extend_from_slice(nal);
                    }
                    let mut bytes = packet.data.as_slice();
                    while !bytes.is_empty() {
                        let size = u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize;
                        annex_b.extend_from_slice(&[0, 0, 0, 1]);
                        annex_b.extend_from_slice(&bytes[4..4 + size]);
                        bytes = &bytes[4 + size..];
                    }
                    let mut decoder = openh264::decoder::Decoder::with_api_config(
                        isocast_openh264::api().unwrap(),
                        openh264::decoder::DecoderConfig::new(),
                    )
                    .unwrap();
                    let decoded = decoder.decode(&annex_b).unwrap().unwrap();
                    assert_eq!(decoded.dimensions(), (320, 180));
                    // The independent decoder pads its 320-pixel rows to384;
                    // padding bytes are not part of the decoded picture.
                    assert!(
                        decoded
                            .y()
                            .chunks_exact(decoded.strides().0)
                            .take(180)
                            .all(|row| row[..320].iter().all(|value| (230..=240).contains(value)))
                    );
                    assert!(encoder.receive().unwrap().is_none());
                    assert!(encoder.encode(&frame, first, false).is_err());
                    encoder.set_rate(15, 500).unwrap();
                    assert!(!encoder.rate_uncertain());
                    assert!(encoder.set_rate(0, 500).is_err());
                    encoder.set_rate(15, 1500).unwrap();
                    assert!(encoder.set_rate(15, MAX_KBPS + 1).is_err());
                    encoder.set_rate(15, 500).unwrap();
                    encoder
                        .encode(&frame, first.add_ticks(2, 30), false)
                        .unwrap();
                    assert!(!encoder.receive().unwrap().unwrap().keyframe);
                    encoder
                        .encode(&frame, first.add_ticks(3, 30), true)
                        .unwrap();
                    assert!(encoder.receive().unwrap().unwrap().keyframe);
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        // Run this test alone to check the last-session boundary. NOLOAD
        // observes residency without loading a missing library; balance only
        // this test's extra reference, never the bridge's process-lifetime one.
        // SAFETY: static NUL-terminated name and valid POSIX loader flags.
        let library = unsafe {
            libc::dlopen(
                c"libnvidia-encode.so.1".as_ptr(),
                libc::RTLD_NOW | libc::RTLD_NOLOAD,
            )
        };
        assert!(!library.is_null(), "last encoder unloaded the NVENC driver");
        // SAFETY: dlopen above returned this live extra library reference.
        assert_eq!(unsafe { libc::dlclose(library) }, 0);
        // Opening again uses the same retained function table after every
        // previous session has closed, not a new driver initialization.
        drop(Encoder::new(&spec).unwrap());
    }

    #[test]
    #[ignore = "requires NVIDIA GPU and NVENC/CUDA driver libraries"]
    fn hardware_constant_bitrate_padding_and_rate_change() {
        let mut pool = crate::frames::FramePool::new(320, 240).unwrap();
        let frame = pool
            .draw(&mut |pixels, _| pixels.fill(128))
            .unwrap()
            .unwrap();
        let mut encoder = Encoder::new(&LiveVideoSpec {
            profile: H264Profile::High,
            width: 320,
            height: 240,
            fps: 30,
            bitrate_kbps: 1000,
            constant_bitrate: true,
            keyframe_interval: 60,
            low_latency: true,
        })
        .unwrap();
        let mut bytes = [0usize; 6];
        for n in 0..180u32 {
            if n == 90 {
                encoder.set_rate(30, 500).unwrap();
            }
            let pts = Time::from_nanos(1_000_000_000).add_ticks(u64::from(n), 30);
            encoder.encode(&frame, pts, n % 60 == 0).unwrap();
            bytes[(n / 30) as usize] += encoder.receive().unwrap().unwrap().data.len();
        }
        let kbps = |range: std::ops::Range<usize>| {
            bytes[range.clone()].iter().sum::<usize>() as f64 * 8.0 / range.len() as f64 / 1000.0
        };
        assert!((800.0..=1100.0).contains(&kbps(1..3)), "{:?}", bytes);
        assert!((400.0..=560.0).contains(&kbps(4..6)), "{:?}", bytes);
    }
}
