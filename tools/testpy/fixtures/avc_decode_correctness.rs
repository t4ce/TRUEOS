#![allow(dead_code)]
extern crate alloc;

#[path = "@AVC_PATH@"]
mod avc;

#[path = "@SFC_PATH@"]
mod sfc_cmd;

pub(crate) mod intel {
    pub(crate) use crate::avc as xelp_media_avc_decode_recipe;
}

mod dpb {
    @DPB@

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::avc::{AvcRefListModification, AvcSliceClass};

        fn dpb_entry(slot: usize, frame_num: u16, poc: i32) -> AvcDpbEntry {
            AvcDpbEntry {
                slot,
                frame_store_id: slot as u8,
                frame_num,
                top_field_order_cnt: poc,
                bottom_field_order_cnt: poc,
            }
        }

        fn b_l0_order(dpb: &AvcDpbState, current_poc: i32) -> Vec<AvcDpbEntry> {
            let mut ordered: Vec<AvcDpbEntry> = dpb.entries.iter().flatten().copied().collect();
            ordered.sort_by(|lhs, rhs| {
                let lhs_poc = lhs.top_field_order_cnt;
                let rhs_poc = rhs.top_field_order_cnt;
                match (lhs_poc < current_poc, rhs_poc < current_poc) {
                    (true, true) => rhs_poc.cmp(&lhs_poc),
                    (false, false) => lhs_poc.cmp(&rhs_poc),
                    (true, false) => core::cmp::Ordering::Less,
                    (false, true) => core::cmp::Ordering::Greater,
                }
            });
            ordered
        }

        fn p_l0_order(dpb: &AvcDpbState, current_frame_num: u16, max_frame_num: i32) -> Vec<AvcDpbEntry> {
            let mut ordered: Vec<AvcDpbEntry> = dpb.entries.iter().flatten().copied().collect();
            ordered.sort_by(|lhs, rhs| {
                let lhs_wrap = avc_frame_num_wrap(*lhs, current_frame_num, max_frame_num);
                let rhs_wrap = avc_frame_num_wrap(*rhs, current_frame_num, max_frame_num);
                rhs_wrap.cmp(&lhs_wrap)
            });
            ordered
        }

        #[test]
        fn sliding_window_evicts_oldest_occupied_slot_even_with_empty_head_or_tail() {
            const MAX_REFS: usize = 4;
            const MAX_FN: i32 = 16;
            let mut dpb = AvcDpbState::new();
            // Fill 4 references inside the 8-slot array, leaving entries[4..8] empty.
            for (slot, (frame_num, poc)) in [(0, 0), (1, 2), (2, 8), (3, 6)].into_iter().enumerate() {
                dpb.insert_decoded_ref(dpb_entry(slot, frame_num, poc), MAX_REFS, MAX_FN);
            }
            assert_eq!(dpb.live_count(), 4);

            // Next reference must evict oldest (frame_num=0, slot=0), keeping live_count == 4.
            dpb.insert_decoded_ref(dpb_entry(4, 4, 16), MAX_REFS, MAX_FN);
            assert_eq!(dpb.live_count(), 4);
            assert!(!dpb.contains_slot(0));
            assert!(dpb.entries[0].is_some() || dpb.entries.iter().flatten().count() == 4);

            // Empty slot 0 already happened if slot 1 was removed by MMCO; verify oldest when
            // entries[0] is None and entries[4..8] are None too.
            dpb.remove_frame_num(4);
            assert_eq!(dpb.live_count(), 3);
            dpb.insert_decoded_ref(dpb_entry(0, 4, 16), MAX_REFS, MAX_FN);
            assert_eq!(dpb.live_count(), 4);
            dpb.remove_frame_num(4); // leaves entries[0] == None
            assert!(dpb.entries[0].is_none());
            dpb.insert_decoded_ref(dpb_entry(5, 5, 18), MAX_REFS, MAX_FN);
            assert_eq!(dpb.live_count(), 4);
            dpb.insert_decoded_ref(dpb_entry(6, 6, 20), MAX_REFS, MAX_FN);
            assert_eq!(dpb.live_count(), 4);
            // Oldest (frame_num=1) was evicted rather than filling an empty slot.
            assert!(!dpb.contains_slot(1));
        }

        #[test]
        fn mib2_max_ref_4_wraparound_mmco_and_dup_mod_avoid_collisions() {
            const MAX_REFS: usize = 4;
            const MAX_FN: i32 = 16;
            let mut dpb = AvcDpbState::new();
            // Replay the MIB2 first-20-frame reference pattern with MMCO=1 and MaxFrameNum=16:
            // (frame_num, poc, is_idr, mmco_diff_minus1s)
            let refs = [
                (0u16, 0i32, true, &[][..]),
                (1, 2, false, &[]),
                (2, 8, false, &[]),
                (3, 6, false, &[]),
                (4, 12, false, &[]), // 5th ref -> evicts fn=0
                (6, 16, false, &[]), // note nonref B frames didn't increment fn; P has fn=6
                (7, 24, false, &[]),
                (8, 20, false, &[]),
                (9, 30, false, &[]),
                (10, 28, false, &[]),
                (11, 32, false, &[4u16, 1u16]), // B_ref(poc 26) had mmco=[4,1]; I(fn=11) next
                (12, 38, false, &[]),
                (13, 36, false, &[]),
                (14, 46, false, &[]),
                (15, 42, false, &[]),
                (0, 54, false, &[]), // frame_num wraps from 15 to 0!
                (1, 50, false, &[]),
                (2, 62, false, &[]),
                (3, 58, false, &[]),
                (4, 70, false, &[]),
            ];
            let mut slot = 0usize;
            for (idx, &(fn_num, poc, is_idr, mmco)) in refs.iter().enumerate() {
                if is_idr {
                    dpb.reset();
                }
                for &dm1 in mmco {
                    let target = (u32::from(fn_num) + MAX_FN as u32 - ((u32::from(dm1) + 1) % MAX_FN as u32))
                        % MAX_FN as u32;
                    dpb.remove_frame_num(target as u16);
                }
                while dpb.contains_slot(slot) {
                    slot = (slot + 1) % 8;
                }
                dpb.insert_decoded_ref(dpb_entry(slot, fn_num, poc), MAX_REFS, MAX_FN);
                assert!(dpb.live_count() <= MAX_REFS);
                let live_fns: Vec<u16> = dpb.entries.iter().flatten().map(|e| e.frame_num).collect();
                let mut sorted_fns = live_fns.clone();
                sorted_fns.sort_unstable();
                sorted_fns.dedup();
                assert_eq!(live_fns.len(), sorted_fns.len(), "duplicate frame_num at step {idx}");

                // Verify frame-19 equivalent point: P-slice duplicate ref mod at fn=12 uses L0 cleanly.
                if fn_num == 12 {
                    let mut p_l0 = p_l0_order(&dpb, 13, MAX_FN);
                    let mut mods = [AvcRefListModification::default(); 32];
                    mods[0] = AvcRefListModification { modification_of_pic_nums_idc: 0, abs_diff_pic_num_minus1: 0 };
                    mods[1] = AvcRefListModification { modification_of_pic_nums_idc: 0, abs_diff_pic_num_minus1: 15 };
                    avc_apply_ref_list_modifications(&mut p_l0, &mods, 2, 13, MAX_FN).unwrap();
                    assert_eq!(p_l0[0].frame_num, 12);
                    assert_eq!(p_l0[1].frame_num, 12);
                    let _ = AvcSliceClass::B;
                    let b_l0 = b_l0_order(&dpb, 34);
                    assert_eq!(b_l0.len(), 4);
                }
            }
        }
    }
}

mod backend {
    mod media {
        @MEDIA@
    }
    @BACKEND@

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::avc::*;

        #[derive(Default)]
        struct Bits(Vec<bool>);
        impl Bits {
            fn bit(&mut self, value: bool) { self.0.push(value); }
            fn fixed(&mut self, value: u32, count: u32) {
                for bit in (0..count).rev() { self.bit(value & (1 << bit) != 0); }
            }
            fn ue(&mut self, value: u32) {
                let code = value + 1;
                let bits = 32 - code.leading_zeros();
                for _ in 1..bits { self.bit(false); }
                self.fixed(code, bits);
            }
            fn se(&mut self, value: i32) {
                self.ue(if value > 0 { value as u32 * 2 - 1 } else { value.unsigned_abs() * 2 });
            }
            fn bytes(mut self) -> Vec<u8> {
                self.bit(true);
                while !self.0.len().is_multiple_of(8) { self.bit(false); }
                self.0.chunks(8).map(|bits| bits.iter().fold(0, |n, b| n * 2 + *b as u8)).collect()
            }
        }

        fn nal(out: &mut Vec<u8>, header: u8, payload: Vec<u8>) {
            out.extend_from_slice(&[0, 0, 1, header]);
            // Annex-B must escape RBSP zeros independently of the parser.
            let mut zeros = 0;
            for byte in payload {
                if zeros == 2 && byte <= 3 { out.push(3); zeros = 0; }
                out.push(byte);
                zeros = if byte == 0 { zeros + 1 } else { 0 };
            }
        }

        fn access_unit(class: AvcSliceClass, entropy: bool, cabac: &[u32]) -> Vec<u8> {
            let mut out = Vec::new();
            let mut sps = Bits::default();
            sps.fixed(77, 8); sps.fixed(0, 8); sps.fixed(40, 8);
            sps.ue(0); sps.ue(0); sps.ue(0); sps.ue(0); // SPS, frame_num, POC type/width
            sps.ue(1); sps.bit(false); // one reference, no gaps
            sps.ue(1); sps.ue(1); // 2x2 macroblocks
            sps.bit(true); sps.bit(true); // progressive, direct 8x8 inference
            sps.bit(false); sps.bit(false); // no cropping/VUI
            nal(&mut out, 0x67, sps.bytes());
            let mut pps = Bits::default();
            pps.ue(0); pps.ue(0); pps.bit(entropy); pps.bit(false);
            pps.ue(0); pps.ue(0); pps.ue(0); // no groups, default reference indices
            pps.bit(false); pps.fixed(0, 2); // no weighted prediction
            pps.se(0); pps.se(0); pps.se(0);
            pps.bit(true); pps.bit(false); pps.bit(false); // deblock control
            nal(&mut out, 0x68, pps.bytes());
            for (index, &idc) in cabac.iter().enumerate() {
                let mut slice = Bits::default();
                slice.ue(index as u32 * 2);
                slice.ue(match class { AvcSliceClass::P => 0, AvcSliceClass::B => 1, _ => 2 });
                slice.ue(0); slice.fixed(1, 4); slice.fixed(2, 4);
                if class == AvcSliceClass::B { slice.bit(true); }
                if matches!(class, AvcSliceClass::P | AvcSliceClass::B) {
                    slice.bit(false); // no reference-count override
                    slice.bit(false); // no list-0 modification
                    if class == AvcSliceClass::B { slice.bit(false); }
                }
                slice.bit(false); // adaptive reference marking disabled
                if entropy && matches!(class, AvcSliceClass::P | AvcSliceClass::B) { slice.ue(idc); }
                slice.se(-2); slice.ue(1); // QP delta, deblocking disabled
                nal(&mut out, 0x41, slice.bytes());
            }
            out
        }

        #[test]
        fn cabac_slice_header_reaches_the_hardware_state_for_all_legal_tables() {
            for class in [AvcSliceClass::P, AvcSliceClass::B] {
                for idc in 0..=2 {
                    let plan = parse_annexb_single_picture_plan(&access_unit(class, true, &[idc])).unwrap();
                    assert_eq!(plan.slice.cabac_init_idc, idc as u8);
                    assert_eq!(plan.slice.slice_qp_delta, -2);
                    let command = encode_mfx_avc_slice_state(
                        mfx_avc_slice_state_params_for_single_idr(plan)
                    );
                    assert_eq!((command.dwords[3] >> 24) & 3, idc);
                    assert_eq!((command.dwords[3] >> 16) & 0x3F, 24);
                }
            }
        }

        #[test]
        fn independent_slices_keep_their_own_cabac_initialization() {
            let plan = parse_annexb_single_picture_plan(&access_unit(AvcSliceClass::P, true, &[1, 2])).unwrap();
            assert_eq!(plan.slice_count, 2);
            for index in 0..2 {
                let command = encode_mfx_avc_slice_state(mfx_avc_slice_state_params_for_slice(
                    plan, plan.slices[index], index, index == 1,
                ));
                assert_eq!((command.dwords[3] >> 24) & 3, index as u32 + 1);
            }
        }

        #[test]
        fn absent_cabac_syntax_keeps_qp_and_deblock_fields_aligned() {
            for (class, entropy) in [(AvcSliceClass::I, true), (AvcSliceClass::P, false)] {
                let plan = parse_annexb_single_picture_plan(&access_unit(class, entropy, &[2])).unwrap();
                assert_eq!(plan.slice.cabac_init_idc, 0);
                assert_eq!(plan.slice.slice_qp_delta, -2);
                assert_eq!(plan.slice.disable_deblocking_filter_idc, 1);
            }
        }

        #[test]
        fn reserved_cabac_table_is_rejected_instead_of_truncated() {
            for idc in [3, 4, 255] {
                assert!(matches!(
                    parse_annexb_single_picture_plan(&access_unit(AvcSliceClass::P, true, &[idc])),
                    Err(AvcAnnexBPlanError::UnsupportedSlice),
                ));
            }
        }

        #[test]
        fn command_validation_rejects_reserved_cabac_values_from_constructed_plans() {
            let mut plan = parse_annexb_single_picture_plan(&access_unit(AvcSliceClass::I, true, &[0])).unwrap();
            plan.slices[0].cabac_init_idc = 3;
            let references = AvcReferenceState {
                refs: [None; 16], ref_count: 0, l0: [0; 16], l0_count: 0,
                l1: [0; 16], l1_count: 0,
            };
            assert!(matches!(validate_long_format_single_picture(plan, references),
                Err(AvcCommandStreamBlocker::Milestone(AvcMilestoneBlocker::InvalidSliceRange))));
        }

        #[test]
        fn platform_and_physical_engine_select_the_status_mmio_map() {
            for device in [0x4680, 0xA780] {
                assert_eq!(avc_decode_status_registers(device, 0x1C0000), Some((0x1C0800, 0x1C0868)));
                assert_eq!(avc_decode_status_registers(device, 0x1D0000), Some((0x1D0800, 0x1D0868)));
                assert_eq!(avc_decode_status_registers(device, 0x1C4000), None);
            }
            assert_eq!(avc_decode_status_registers(0xFFFF, 0x1D0000), None);
        }

        #[test]
        fn health_uses_intels_error_mask_and_preserves_concealment_as_a_count() {
            assert!(!AvcDecodeHealth::from_raw(true, 0, 0).known_bad());
            assert!(!AvcDecodeHealth::from_raw(true, 1 << 10, 0).known_bad());
            for bit in 0..16 {
                assert_eq!(AvcDecodeHealth::from_raw(true, 1 << bit, 0).known_bad(), bit != 10);
            }
            let health = AvcDecodeHealth::from_raw(true, 0, (123 << 16) | 7);
            assert_eq!(health.concealed_macroblocks(), 7);
            assert!(!health.known_bad()); // count alone does not widen Intel's failure policy
            assert!(!AvcDecodeHealth::from_raw(false, 1, 1).known_bad());
            assert!(!AvcDecodeHealth::from_raw(true, u32::MAX, u32::MAX).captured);
            assert!(!AvcDecodeHealth::from_raw(true, 1, u32::MAX).known_bad());
        }

        fn batch(registers: Option<(u32, u32)>) -> Vec<u32> {
            let mut words = vec![0; 256];
            let codec = [0x1122_3344, media::MI_FLUSH_DW | media::MI_FLUSH_DW_VIDEO_PIPELINE_CACHE_INVALIDATE, 0, 0, 0, 0];
            let bytes = build_avc_single_idr_batch_skeleton(
                words.as_mut_ptr().cast(), words.len() * 4,
                0x1_0010_0000, 0x2000, 0x3000, 4096, 100,
                32, 32, &codec, 0xA0, 0xA1, 0xA2, 0xA3, registers,
            ).unwrap();
            words.truncate(bytes / 4);
            words
        }

        #[test]
        fn register_stores_execute_after_codec_flush_before_completion_with_ppgtt_destinations() {
            let words = batch(avc_decode_status_registers(0x4680, 0x1D0000));
            let codec = words.iter().position(|&word| word == 0x1122_3344).unwrap();
            let status = codec + 6;
            assert_eq!(&words[status..status + 8], &[
                AVC_MI_STORE_REGISTER_MEM_PPGTT, 0x1D0800, 0x0010_0100, 1,
                AVC_MI_STORE_REGISTER_MEM_PPGTT, 0x1D0868, 0x0010_0108, 1,
            ]);
            let complete = words.iter().rposition(|&word| word == 0xA3).unwrap();
            assert!(complete > status + 8);
            assert_eq!(words[complete - 3], media::MI_FLUSH_DW
                | media::MI_FLUSH_DW_VIDEO_PIPELINE_CACHE_INVALIDATE
                | media::MI_FLUSH_DW_POST_SYNC_WRITE_IMMEDIATE);
        }

        #[test]
        fn unsupported_platform_emits_no_status_reads_and_short_buffers_cannot_submit() {
            let words = batch(None);
            assert!(!words.contains(&AVC_MI_STORE_REGISTER_MEM_PPGTT));
            let mut words = [0; 7];
            let mut index = 0;
            assert_eq!(emit_avc_decode_status(&mut words, &mut index, 0x1000, Some((0x1D0800, 0x1D0868))), None);
        }
    }
}
