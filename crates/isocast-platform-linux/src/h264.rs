//! H.264 (ITU-T H.264) parameter sets and slice headers for encoders whose
//! driver leaves them to the caller: progressive 4:2:0, one slice, one
//! reference, no B pictures, Rec. 709 limited range.

use isocast_protocol::api::H264Profile;

/// Table A-1, and clause A.3.4.2's 1.25 bitrate factor for High.
struct Level {
    idc: u8,
    macroblocks_per_second: u32,
    frame_macroblocks: u32,
    kbps: u32,
}

const fn level(idc: u8, macroblocks_per_second: u32, frame_macroblocks: u32, kbps: u32) -> Level {
    Level {
        idc,
        macroblocks_per_second,
        frame_macroblocks,
        kbps,
    }
}

const LEVELS: [Level; 16] = [
    level(10, 1_485, 99, 64),
    level(11, 3_000, 396, 192),
    level(12, 6_000, 396, 384),
    level(13, 11_880, 396, 768),
    level(20, 11_880, 396, 2_000),
    level(21, 19_800, 792, 4_000),
    level(22, 20_250, 1_620, 4_000),
    level(30, 40_500, 1_620, 10_000),
    level(31, 108_000, 3_600, 14_000),
    level(32, 216_000, 5_120, 20_000),
    level(40, 245_760, 8_192, 20_000),
    level(41, 245_760, 8_192, 50_000),
    level(42, 522_240, 8_704, 50_000),
    level(50, 589_824, 22_080, 135_000),
    level(51, 983_040, 36_864, 240_000),
    level(52, 2_073_600, 36_864, 240_000),
];

pub(crate) const LOG2_MAX_FRAME_NUM: u32 = 16;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Stream {
    pub profile: H264Profile,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// `None` for fixed-QP files, which no level's bitrate describes.
    pub kbps: Option<u32>,
    pub init_qp: u32,
}

/// A start code and NAL unit. A slice header ends mid-byte: the driver
/// continues with the slice data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Header {
    pub bytes: Vec<u8>,
    pub bits: u32,
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: u32,
}

impl Bits {
    fn u(&mut self, count: u32, value: u32) {
        for bit in (0..count).rev() {
            if self.used.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let last = self.bytes.last_mut().expect("pushed above");
            *last |= ((value >> bit & 1) as u8) << (7 - self.used % 8);
            self.used += 1;
        }
    }

    fn flag(&mut self, value: bool) {
        self.u(1, u32::from(value));
    }

    fn ue(&mut self, value: u32) {
        let code = value + 1;
        let length = 32 - code.leading_zeros();
        self.u(length - 1, 0);
        self.u(length, code);
    }

    fn se(&mut self, value: i32) {
        self.ue(if value > 0 {
            value as u32 * 2 - 1
        } else {
            value.unsigned_abs() * 2
        });
    }

    /// `rbsp_trailing_bits`, for complete NAL units.
    fn trail(&mut self) {
        self.flag(true);
        self.used = self.bytes.len() as u32 * 8;
    }

    /// Clause 7.4.1: 00 00 never precedes a byte below 04 inside a NAL.
    fn nal(self, header: u8) -> Header {
        let mut bytes = vec![0, 0, 0, 1, header];
        let mut bits = 40 + self.used;
        let mut zeros = 0;
        for byte in self.bytes {
            if zeros == 2 && byte <= 3 {
                bytes.push(3);
                bits += 8;
                zeros = 0;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            bytes.push(byte);
        }
        Header { bytes, bits }
    }
}

impl Stream {
    fn high(&self) -> bool {
        self.profile == H264Profile::High
    }

    fn macroblocks(&self) -> (u32, u32) {
        (self.width.div_ceil(16), self.height.div_ceil(16))
    }

    /// The lowest level that allows this stream, or the highest there is.
    pub(crate) fn level_idc(&self) -> u8 {
        let (columns, rows) = self.macroblocks();
        let frame = columns * rows;
        LEVELS
            .iter()
            .find(|level| {
                let kbps = if self.high() {
                    level.kbps * 5 / 4
                } else {
                    level.kbps
                };
                let longest = 8 * level.frame_macroblocks;
                frame <= level.frame_macroblocks
                    && frame * self.fps <= level.macroblocks_per_second
                    && columns * columns <= longest
                    && rows * rows <= longest
                    && self.kbps.is_none_or(|wanted| wanted <= kbps)
            })
            .unwrap_or(&LEVELS[LEVELS.len() - 1])
            .idc
    }

    pub(crate) fn sps(&self) -> Header {
        let (columns, rows) = self.macroblocks();
        let mut b = Bits::default();
        if self.high() {
            b.u(8, 100);
            b.u(8, 0);
        } else {
            // Baseline with constraint_set0 and 1: Constrained Baseline.
            b.u(8, 66);
            b.u(8, 0xc0);
        }
        b.u(8, u32::from(self.level_idc()));
        b.ue(0); // seq_parameter_set_id
        if self.high() {
            b.ue(1); // chroma_format_idc: 4:2:0
            b.ue(0); // bit_depth_luma_minus8
            b.ue(0); // bit_depth_chroma_minus8
            b.flag(false); // qpprime_y_zero_transform_bypass_flag
            b.flag(false); // seq_scaling_matrix_present_flag
        }
        b.ue(LOG2_MAX_FRAME_NUM - 4);
        b.ue(2); // pic_order_cnt_type: output order is decoding order
        b.ue(1); // max_num_ref_frames
        b.flag(false); // gaps_in_frame_num_value_allowed_flag
        b.ue(columns - 1);
        b.ue(rows - 1);
        b.flag(true); // frame_mbs_only_flag
        b.flag(true); // direct_8x8_inference_flag
        let right = (columns * 16 - self.width) / 2;
        let bottom = (rows * 16 - self.height) / 2;
        b.flag(right + bottom > 0); // frame_cropping_flag
        if right + bottom > 0 {
            b.ue(0);
            b.ue(right);
            b.ue(0);
            b.ue(bottom);
        }
        b.flag(true); // vui_parameters_present_flag
        b.flag(false); // aspect_ratio_info_present_flag
        b.flag(false); // overscan_info_present_flag
        b.flag(true); // video_signal_type_present_flag
        b.u(3, 5); // video_format: unspecified
        b.flag(false); // video_full_range_flag
        b.flag(true); // colour_description_present_flag
        b.u(8, 1); // Rec. 709 primaries, transfer and matrix
        b.u(8, 1);
        b.u(8, 1);
        b.flag(false); // chroma_loc_info_present_flag
        b.flag(true); // timing_info_present_flag
        b.u(32, 1); // num_units_in_tick
        b.u(32, 2 * self.fps); // time_scale, in fields
        b.flag(false); // fixed_frame_rate_flag
        b.flag(false); // nal_hrd_parameters_present_flag
        b.flag(false); // vcl_hrd_parameters_present_flag
        b.flag(false); // pic_struct_present_flag
        b.flag(true); // bitstream_restriction_flag
        b.flag(true); // motion_vectors_over_pic_boundaries_flag
        b.ue(0); // max_bytes_per_pic_denom
        b.ue(0); // max_bits_per_mb_denom
        b.ue(15); // log2_max_mv_length_horizontal
        b.ue(15); // log2_max_mv_length_vertical
        b.ue(0); // max_num_reorder_frames
        b.ue(1); // max_dec_frame_buffering
        b.trail();
        b.nal(0x67)
    }

    pub(crate) fn pps(&self) -> Header {
        let mut b = Bits::default();
        b.ue(0); // pic_parameter_set_id
        b.ue(0); // seq_parameter_set_id
        b.flag(self.high()); // entropy_coding_mode_flag: CABAC
        b.flag(false); // bottom_field_pic_order_in_frame_present_flag
        b.ue(0); // num_slice_groups_minus1
        b.ue(0); // num_ref_idx_l0_default_active_minus1
        b.ue(0); // num_ref_idx_l1_default_active_minus1
        b.flag(false); // weighted_pred_flag
        b.u(2, 0); // weighted_bipred_idc
        b.se(self.init_qp as i32 - 26);
        b.se(0); // pic_init_qs_minus26
        b.se(0); // chroma_qp_index_offset
        b.flag(true); // deblocking_filter_control_present_flag
        b.flag(false); // constrained_intra_pred_flag
        b.flag(false); // redundant_pic_cnt_present_flag
        if self.high() {
            b.flag(true); // transform_8x8_mode_flag
            b.flag(false); // pic_scaling_matrix_present_flag
            b.se(0); // second_chroma_qp_index_offset
        }
        b.trail();
        b.nal(0x68)
    }

    /// An I slice when `idr`, else a P slice of the previous picture.
    pub(crate) fn slice(&self, idr: Option<u32>, frames_since_idr: u32) -> Header {
        let mut b = Bits::default();
        b.ue(0); // first_mb_in_slice
        b.ue(if idr.is_some() { 7 } else { 5 }); // slice_type: all I or all P
        b.ue(0); // pic_parameter_set_id
        b.u(LOG2_MAX_FRAME_NUM, frames_since_idr);
        if let Some(idr_pic_id) = idr {
            b.ue(idr_pic_id);
            b.flag(false); // no_output_of_prior_pics_flag
            b.flag(false); // long_term_reference_flag
        } else {
            b.flag(false); // num_ref_idx_active_override_flag
            b.flag(false); // ref_pic_list_modification_flag_l0
            b.flag(false); // adaptive_ref_pic_marking_mode_flag
            if self.high() {
                b.ue(0); // cabac_init_idc
            }
        }
        b.se(0); // slice_qp_delta: rate control rewrites it
        b.ue(0); // disable_deblocking_filter_idc
        b.se(0); // slice_alpha_c0_offset_div2
        b.se(0); // slice_beta_offset_div2
        b.nal(if idr.is_some() { 0x65 } else { 0x61 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: Stream = Stream {
        profile: H264Profile::High,
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: None,
        init_qp: 21,
    };

    #[test]
    fn levels_follow_size_rate_and_bitrate() {
        let level = |width, height, fps, kbps| {
            Stream {
                width,
                height,
                fps,
                kbps,
                ..FILE
            }
            .level_idc()
        };
        assert_eq!(level(1280, 720, 30, None), 31);
        assert_eq!(level(1920, 1080, 30, None), 40);
        assert_eq!(level(1920, 1080, 30, Some(25_000)), 40);
        assert_eq!(level(1920, 1080, 30, Some(25_001)), 41);
        assert_eq!(level(1920, 1080, 60, None), 42);
        assert_eq!(level(3840, 2160, 30, None), 51);
        assert_eq!(level(3840, 2160, 60, None), 52);
        let baseline = Stream {
            profile: H264Profile::ConstrainedBaseline,
            fps: 30,
            kbps: Some(25_000),
            ..FILE
        };
        assert_eq!(baseline.level_idc(), 41);
    }

    #[test]
    fn emulation_prevention_is_inserted_and_counted() {
        let mut bits = Bits::default();
        bits.u(32, 0x0000_0001);
        bits.u(32, 0x0000_0000);
        bits.u(4, 0xf);
        let nal = bits.nal(0x67);
        assert_eq!(
            nal.bytes,
            [0, 0, 0, 1, 0x67, 0, 0, 3, 0, 1, 0, 0, 3, 0, 0, 0xf0]
        );
        assert_eq!(nal.bits, 15 * 8 + 4);
    }

    #[test]
    fn slice_headers_end_where_slice_data_starts() {
        let idr = FILE.slice(Some(1), 0);
        // ue(0) ue(7) ue(0) u(16)=0 ue(1) 0 0 se(0) ue(0) se(0) se(0)
        assert_eq!(idr.bytes, [0, 0, 0, 1, 0x65, 0x88, 0x80, 0, 0x23, 0xc0]);
        assert_eq!(idr.bits, 5 * 8 + 34);
        // frame_num wraps at 16 bits.
        assert_eq!(FILE.slice(None, 1), FILE.slice(None, 65_537));
        let p = FILE.slice(None, 1);
        // ue(0) ue(5) ue(0) u(16)=1 0 0 0 ue(0) se(0) ue(0) se(0) se(0)
        assert_eq!(p.bytes, [0, 0, 0, 1, 0x61, 0x9a, 0, 0x02, 0x3e]);
        assert_eq!(p.bits, 5 * 8 + 31);
    }
}
