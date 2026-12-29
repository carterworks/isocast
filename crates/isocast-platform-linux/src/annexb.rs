//! Annex B access units, as hardware encoders return them, to AVCC.

use anyhow::{Context, Result, ensure};
use isocast_engine::ParameterSets;

/// Upper sanity bound on one access unit. No fixed buffer is retained; NALs
/// are copied once straight from the driver's buffer.
pub(crate) const MAX_PACKET: usize = 64 * 1024 * 1024;

pub(crate) struct ParsedPacket {
    pub data: Vec<u8>,
    pub parameters: ParameterSets,
    pub picture: bool,
    pub keyframe: bool,
}

pub(crate) fn parse_packet(bytes: &[u8]) -> Result<ParsedPacket> {
    let list = nals(bytes)?;
    let params = parameters(&list);
    let mut data = Vec::with_capacity(bytes.len() + list.len());
    let mut picture = false;
    let mut keyframe = false;
    for nal in list {
        let kind = nal[0] & 31;
        if matches!(kind, 7 | 8) {
            continue;
        }
        picture |= matches!(kind, 1..=5);
        keyframe |= kind == 5;
        data.extend_from_slice(&u32::try_from(nal.len())?.to_be_bytes());
        data.extend_from_slice(nal);
    }
    Ok(ParsedPacket {
        data,
        parameters: params,
        picture,
        keyframe,
    })
}

pub(crate) fn parameters(nals: &[&[u8]]) -> ParameterSets {
    let mut parameters = ParameterSets::default();
    for nal in nals {
        match nal[0] & 31 {
            7 => parameters.sps.push(nal.to_vec()),
            8 => parameters.pps.push(nal.to_vec()),
            _ => {}
        }
    }
    parameters
}

pub(crate) fn nals(bytes: &[u8]) -> Result<Vec<&[u8]>> {
    fn start(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut i = from;
        while i + 2 < bytes.len() {
            match bytes[i + 2] {
                0 => i += 1,
                1 if bytes[i] == 0 && bytes[i + 1] == 0 => {
                    return if i > from && bytes[i - 1] == 0 {
                        Some((i - 1, 4))
                    } else {
                        Some((i, 3))
                    };
                }
                _ => i += 3,
            }
        }
        None
    }
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_PACKET,
        "video.encoder: invalid Annex B packet size"
    );
    let (at, prefix) = start(bytes, 0).context("video.encoder: missing Annex B start code")?;
    ensure!(
        bytes[..at].iter().all(|byte| *byte == 0),
        "video.encoder: invalid Annex B prefix"
    );
    let mut begin = at + prefix;
    let mut result = Vec::new();
    loop {
        let next = start(bytes, begin);
        let mut end = next.map_or(bytes.len(), |(at, _)| at);
        while end > begin && bytes[end - 1] == 0 {
            end -= 1;
        }
        let nal = &bytes[begin..end];
        ensure!(
            !nal.is_empty() && nal[0] & 0x80 == 0 && (1..=23).contains(&(nal[0] & 31)),
            "video.encoder: invalid H.264 NAL header"
        );
        result.push(nal);
        ensure!(
            result.len() <= 1024,
            "video.encoder: too many NALs in one packet"
        );
        let Some((at, prefix)) = next else {
            break;
        };
        begin = at + prefix;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::avcc;

    #[test]
    fn annex_b_handles_both_prefixes_and_rejects_invalid_nals() {
        let bytes = [0, 0, 0, 0, 1, 0x67, 100, 0, 31, 0, 0, 1, 0x68, 1, 0, 0];
        let parsed = nals(&bytes).unwrap();
        assert_eq!(parsed, [&[0x67, 100, 0, 31][..], &[0x68, 1][..]]);
        assert!(avcc(&parameters(&parsed)).is_ok());
        for invalid in [
            &[][..],
            &[1, 0, 0, 1, 0x65],
            &[0, 0, 1],
            &[0, 0, 1, 0x80],
            &[0, 0, 1, 0x65, 0, 0, 1],
        ] {
            assert!(nals(invalid).is_err());
        }
    }
}
