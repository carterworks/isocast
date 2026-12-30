//! Select hardware before opening an output; never switch codecs mid-file.

use std::time::Duration;

use anyhow::{Context, Result};
use isocast_engine::{EncodedVideo, LiveVideoSpec, Time, VideoEncoder};
use isocast_protocol::CanvasId;

use crate::{encoder, frames::Frame, nvenc, vaapi};

pub enum Encoder {
    Nvenc(Box<nvenc::Encoder>),
    Vaapi(Box<vaapi::Encoder>),
    Software(Box<encoder::Encoder>),
}

impl Encoder {
    pub fn new(spec: &LiveVideoSpec) -> Result<Self> {
        Self::first_working(
            "live",
            || nvenc::Encoder::new(spec),
            || vaapi::Encoder::new(spec),
            || encoder::Encoder::new(spec),
        )
    }

    pub(crate) fn recording(width: u32, height: u32, fps: u32, quality: u8) -> Result<Self> {
        Self::first_working(
            "recording",
            || nvenc::Encoder::recording(width, height, fps, quality),
            || vaapi::Encoder::recording(width, height, fps, quality),
            || encoder::Encoder::recording(width, height, fps, quality),
        )
    }

    fn first_working(
        purpose: &str,
        nvenc: impl FnOnce() -> Result<nvenc::Encoder>,
        vaapi: impl FnOnce() -> Result<vaapi::Encoder>,
        software: impl FnOnce() -> Result<encoder::Encoder>,
    ) -> Result<Self> {
        let nvenc_error = match nvenc::permanently_unavailable() {
            Some(reason) => reason.to_owned(),
            None => match nvenc() {
                Ok(encoder) => return Ok(Self::Nvenc(Box::new(encoder))),
                Err(error) => {
                    if nvenc::permanently_unavailable().is_none() {
                        note_refusal(
                            purpose,
                            "NVENC",
                            "previews or other applications may hold the available sessions",
                            &error,
                        );
                    }
                    format!("{error:#}")
                }
            },
        };
        let vaapi_error = match vaapi::availability() {
            Err(reason) => reason.to_owned(),
            Ok(_) => match vaapi() {
                Ok(encoder) => return Ok(Self::Vaapi(Box::new(encoder))),
                Err(error) => {
                    note_refusal(
                        purpose,
                        "VA-API",
                        "the GPU may not support this size",
                        &error,
                    );
                    format!("{error:#}")
                }
            },
        };
        software()
            .map(|encoder| Self::Software(Box::new(encoder)))
            .with_context(|| {
                format!(
                    "OpenH264 fallback failed (NVENC unavailable: {nvenc_error}; VA-API unavailable: {vaapi_error})"
                )
            })
    }

    pub(crate) fn decoder_config(&self) -> Result<Vec<u8>> {
        match self {
            Self::Nvenc(encoder) => encoder.decoder_config(),
            Self::Vaapi(encoder) => encoder.decoder_config(),
            Self::Software(encoder) => encoder.decoder_config(),
        }
    }

    pub(crate) fn hardware_accelerated(&self) -> bool {
        !matches!(self, Self::Software(_))
    }

    pub(crate) fn has_priority(&self) -> bool {
        match self {
            Self::Nvenc(encoder) => encoder.has_priority(),
            Self::Vaapi(encoder) => encoder.has_priority(),
            Self::Software(_) => false,
        }
    }

    pub(crate) fn release_stale_pressure(&mut self) {
        match self {
            Self::Nvenc(encoder) => encoder.release_stale_pressure(),
            Self::Vaapi(encoder) => encoder.release_stale_pressure(),
            Self::Software(_) => {}
        }
    }

    pub(crate) fn clear_priority(&mut self) {
        match self {
            Self::Nvenc(encoder) => encoder.clear_priority(),
            Self::Vaapi(encoder) => encoder.clear_priority(),
            Self::Software(_) => {}
        }
    }
}

/// The hardware works but not for this encoder. Files are meant to stay on
/// it, so that is a warning for them.
fn note_refusal(purpose: &str, name: &str, hint: &str, error: &anyhow::Error) {
    isocast_diagnostics::output::deferred(
        if purpose == "recording" {
            "warn"
        } else {
            "info"
        },
        module_path!(),
        format!(
            "{name} {purpose} encoder could not open although {name} is available; trying the next encoder ({hint}): {error:#}"
        ),
    );
}

impl VideoEncoder for Encoder {
    type Frame = Frame;

    fn intentional_video_drops(&self) -> u64 {
        match self {
            Self::Nvenc(encoder) => encoder.intentional_video_drops(),
            Self::Vaapi(encoder) => encoder.intentional_video_drops(),
            Self::Software(encoder) => encoder.intentional_video_drops(),
        }
    }

    fn prioritize_video(&mut self, canvas: CanvasId) {
        match self {
            Self::Nvenc(encoder) => encoder.prioritize_video(canvas),
            Self::Vaapi(encoder) => encoder.prioritize_video(canvas),
            Self::Software(encoder) => encoder.prioritize_video(canvas),
        }
    }

    fn encode(&mut self, frame: &Frame, pts: Time, keyframe: bool) -> Result<()> {
        match self {
            Self::Nvenc(encoder) => encoder.encode(frame, pts, keyframe),
            Self::Vaapi(encoder) => encoder.encode(frame, pts, keyframe),
            Self::Software(encoder) => encoder.encode(frame, pts, keyframe),
        }
    }

    fn receive(&mut self) -> Result<Option<EncodedVideo>> {
        match self {
            Self::Nvenc(encoder) => encoder.receive(),
            Self::Vaapi(encoder) => encoder.receive(),
            Self::Software(encoder) => encoder.receive(),
        }
    }

    fn receive_timeout(&mut self, timeout: Duration) -> Result<Option<EncodedVideo>> {
        match self {
            Self::Nvenc(encoder) => encoder.receive_timeout(timeout),
            Self::Vaapi(encoder) => encoder.receive_timeout(timeout),
            Self::Software(encoder) => encoder.receive_timeout(timeout),
        }
    }

    fn dropped(&self) -> u64 {
        match self {
            Self::Nvenc(encoder) => encoder.dropped(),
            Self::Vaapi(encoder) => encoder.dropped(),
            Self::Software(encoder) => encoder.dropped(),
        }
    }

    fn rate_uncertain(&self) -> bool {
        match self {
            Self::Nvenc(encoder) => encoder.rate_uncertain(),
            Self::Vaapi(encoder) => encoder.rate_uncertain(),
            Self::Software(encoder) => encoder.rate_uncertain(),
        }
    }

    fn set_rate(&mut self, fps: u32, bitrate_kbps: u32) -> Result<()> {
        match self {
            Self::Nvenc(encoder) => encoder.set_rate(fps, bitrate_kbps),
            Self::Vaapi(encoder) => encoder.set_rate(fps, bitrate_kbps),
            Self::Software(encoder) => encoder.set_rate(fps, bitrate_kbps),
        }
    }
}
