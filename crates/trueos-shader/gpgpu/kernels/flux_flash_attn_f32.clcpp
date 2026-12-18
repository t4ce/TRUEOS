// Cooperative SIMD16 FlashAttention (head_dim = 128, FP16 Q/K/V, FP32 online softmax + accum)
// for FLUX.2, with Bc = 16 KV-block tiling.
//
// Storing Q/K/V as packed binary16 pairs (`uint` = 2 x fp16 in standard row-major order)
// halves buffer footprint and cache/DRAM bandwidth while fitting 3 query rows (q0..q2) per
// SIMD16 work-group in <=128 GRFs with zero scratch and zero SLM.
//
// Tiling the KV sweep in blocks of Bc = 16 stores one block's 16 attention scores across the
// 16 SIMD lanes (3 GRFs total for q0..q2), computing all 16 softmax weights in parallel with
// a single SIMD16 `native_exp2` per query and rescaling `o0..o2` once per 16 KV tokens.

#pragma OPENCL EXTENSION cl_khr_fp16 : enable
#include "include/trueos_clcpp.hpp"

namespace trueos::gpgpu::flux_attn {

inline constexpr uint head_dim = 128u;
inline constexpr uint row_words = head_dim / 2u; // 64 uints = 128 fp16s
inline constexpr uint lanes = 16u;
inline constexpr uint kv_tile = 16u;
inline constexpr uint max_heads = 64u;
inline constexpr uint max_seq_len = 8192u;
inline constexpr float neg_inf = -3.402823466e+38f;
inline constexpr float log2_e = 1.4426950408889634f;

__attribute__((always_inline)) inline half2 u32_to_h2(uint packed) {
    return as_half2(packed);
}

__attribute__((always_inline)) inline float h2_sum_f32(half2 v) {
    return convert_float(v.x) + convert_float(v.y);
}

__attribute__((always_inline)) inline float f16_lo(uint packed) {
    return convert_float(as_half(ushort(packed & 0xffffu)));
}

__attribute__((always_inline)) inline float f16_hi(uint packed) {
    return convert_float(as_half(ushort(packed >> 16u)));
}

} // namespace trueos::gpgpu::flux_attn

TRUEOS_REQD_SUB_GROUP_SIZE_16
__attribute__((reqd_work_group_size(16, 1, 1)))
__kernel void flux_flash_attn_f32(
    __global const uint *q_f16x2,
    __global const uint *k_f16x2,
    __global const uint *v_f16x2,
    __global float2 *out_f32x2,
    uint heads,
    uint seq_len,
    uint q_triples_per_group,
    float scale)
{
    using namespace trueos::gpgpu::flux_attn;

    const uint group_q = uint(get_group_id(0));
    const uint head = uint(get_group_id(1));
    const uint lane = uint(get_local_id(0));

    if (heads == 0u || heads > max_heads || seq_len == 0u || seq_len > max_seq_len
        || q_triples_per_group == 0u || head >= heads) {
        return;
    }

    const uint head_word_base = head * seq_len * row_words;
    const uint q_group_start = group_q * (q_triples_per_group * 3u);
    if (q_group_start >= seq_len) {
        return;
    }
    const float q_scale = scale * log2_e;

    for (uint tri = 0u; tri < q_triples_per_group; ++tri) {
        const uint q0_idx = q_group_start + tri * 3u;
        if (q0_idx >= seq_len) {
            break;
        }
        const uint q1_idx = q0_idx + 1u;
        const uint q2_idx = q0_idx + 2u;
        const bool has_q1 = q1_idx < seq_len;
        const bool has_q2 = q2_idx < seq_len;

        const __global uint *qp0 = q_f16x2 + head_word_base + q0_idx * row_words;
        const __global uint *qp1 = q_f16x2 + head_word_base + (has_q1 ? q1_idx : q0_idx) * row_words;
        const __global uint *qp2 = q_f16x2 + head_word_base + (has_q2 ? q2_idx : q0_idx) * row_words;

        const half2 q0_0 = u32_to_h2(qp0[0u * lanes + lane]), q0_1 = u32_to_h2(qp0[1u * lanes + lane]),
                    q0_2 = u32_to_h2(qp0[2u * lanes + lane]), q0_3 = u32_to_h2(qp0[3u * lanes + lane]);
        const half2 q1_0 = u32_to_h2(qp1[0u * lanes + lane]), q1_1 = u32_to_h2(qp1[1u * lanes + lane]),
                    q1_2 = u32_to_h2(qp1[2u * lanes + lane]), q1_3 = u32_to_h2(qp1[3u * lanes + lane]);
        const half2 q2_0 = u32_to_h2(qp2[0u * lanes + lane]), q2_1 = u32_to_h2(qp2[1u * lanes + lane]),
                    q2_2 = u32_to_h2(qp2[2u * lanes + lane]), q2_3 = u32_to_h2(qp2[3u * lanes + lane]);

        float o0_0 = 0.0f, o0_1 = 0.0f, o0_2 = 0.0f, o0_3 = 0.0f,
              o0_4 = 0.0f, o0_5 = 0.0f, o0_6 = 0.0f, o0_7 = 0.0f;
        float o1_0 = 0.0f, o1_1 = 0.0f, o1_2 = 0.0f, o1_3 = 0.0f,
              o1_4 = 0.0f, o1_5 = 0.0f, o1_6 = 0.0f, o1_7 = 0.0f;
        float o2_0 = 0.0f, o2_1 = 0.0f, o2_2 = 0.0f, o2_3 = 0.0f,
              o2_4 = 0.0f, o2_5 = 0.0f, o2_6 = 0.0f, o2_7 = 0.0f;

        float m0 = neg_inf, l0 = 0.0f;
        float m1 = neg_inf, l1 = 0.0f;
        float m2 = neg_inf, l2 = 0.0f;

        for (uint kv_base = 0u; kv_base < seq_len; kv_base += kv_tile) {
            const uint bc = min(kv_tile, seq_len - kv_base);

            // Pass 1: compute Bc scores for q0..q2 and pack lane j = score(kv_base + j).
            float s0_blk = neg_inf;
            float s1_blk = neg_inf;
            float s2_blk = neg_inf;

            for (uint j = 0u; j < bc; ++j) {
                const __global uint *kp = k_f16x2 + head_word_base + (kv_base + j) * row_words;
                const half2 k0 = u32_to_h2(kp[0u * lanes + lane]);
                const half2 k1 = u32_to_h2(kp[1u * lanes + lane]);
                const half2 k2 = u32_to_h2(kp[2u * lanes + lane]);
                const half2 k3 = u32_to_h2(kp[3u * lanes + lane]);

                const half2 p0 = fma(q0_3, k3, fma(q0_2, k2, fma(q0_1, k1, q0_0 * k0)));
                const half2 p1 = fma(q1_3, k3, fma(q1_2, k2, fma(q1_1, k1, q1_0 * k0)));
                const half2 p2 = fma(q2_3, k3, fma(q2_2, k2, fma(q2_1, k1, q2_0 * k0)));

                const float s0 = sub_group_reduce_add(h2_sum_f32(p0)) * q_scale;
                const float s1 = sub_group_reduce_add(h2_sum_f32(p1)) * q_scale;
                const float s2 = sub_group_reduce_add(h2_sum_f32(p2)) * q_scale;

                s0_blk = (lane == j) ? s0 : s0_blk;
                s1_blk = (lane == j) ? s1 : s1_blk;
                s2_blk = (lane == j) ? s2 : s2_blk;
            }

            // Online softmax update once per Bc = 16 KV tokens, with all 16 exp2s in parallel.
            const float m0_new = fmax(m0, sub_group_reduce_max(s0_blk));
            const float a0 = native_exp2(m0 - m0_new);
            const float w0_blk = (lane < bc) ? native_exp2(s0_blk - m0_new) : 0.0f;
            m0 = m0_new;
            l0 = fma(l0, a0, sub_group_reduce_add(w0_blk));

            const float m1_new = fmax(m1, sub_group_reduce_max(s1_blk));
            const float a1 = native_exp2(m1 - m1_new);
            const float w1_blk = (lane < bc) ? native_exp2(s1_blk - m1_new) : 0.0f;
            m1 = m1_new;
            l1 = fma(l1, a1, sub_group_reduce_add(w1_blk));

            const float m2_new = fmax(m2, sub_group_reduce_max(s2_blk));
            const float a2 = native_exp2(m2 - m2_new);
            const float w2_blk = (lane < bc) ? native_exp2(s2_blk - m2_new) : 0.0f;
            m2 = m2_new;
            l2 = fma(l2, a2, sub_group_reduce_add(w2_blk));

            // Rescale output accumulators once per Bc = 16 KV tokens.
            o0_0 *= a0; o0_1 *= a0; o0_2 *= a0; o0_3 *= a0;
            o0_4 *= a0; o0_5 *= a0; o0_6 *= a0; o0_7 *= a0;

            o1_0 *= a1; o1_1 *= a1; o1_2 *= a1; o1_3 *= a1;
            o1_4 *= a1; o1_5 *= a1; o1_6 *= a1; o1_7 *= a1;

            o2_0 *= a2; o2_1 *= a2; o2_2 *= a2; o2_3 *= a2;
            o2_4 *= a2; o2_5 *= a2; o2_6 *= a2; o2_7 *= a2;

            // Pass 2: accumulate weighted V rows with pure FMA (no per-token rescale).
            for (uint j = 0u; j < bc; ++j) {
                const float w0 = sub_group_broadcast(w0_blk, j);
                const float w1 = sub_group_broadcast(w1_blk, j);
                const float w2 = sub_group_broadcast(w2_blk, j);

                const __global uint *vp = v_f16x2 + head_word_base + (kv_base + j) * row_words;
                {
                    const uint vw = vp[0u * lanes + lane];
                    const float vl = f16_lo(vw), vh = f16_hi(vw);
                    o0_0 = fma(w0, vl, o0_0); o0_1 = fma(w0, vh, o0_1);
                    o1_0 = fma(w1, vl, o1_0); o1_1 = fma(w1, vh, o1_1);
                    o2_0 = fma(w2, vl, o2_0); o2_1 = fma(w2, vh, o2_1);
                }
                {
                    const uint vw = vp[1u * lanes + lane];
                    const float vl = f16_lo(vw), vh = f16_hi(vw);
                    o0_2 = fma(w0, vl, o0_2); o0_3 = fma(w0, vh, o0_3);
                    o1_2 = fma(w1, vl, o1_2); o1_3 = fma(w1, vh, o1_3);
                    o2_2 = fma(w2, vl, o2_2); o2_3 = fma(w2, vh, o2_3);
                }
                {
                    const uint vw = vp[2u * lanes + lane];
                    const float vl = f16_lo(vw), vh = f16_hi(vw);
                    o0_4 = fma(w0, vl, o0_4); o0_5 = fma(w0, vh, o0_5);
                    o1_4 = fma(w1, vl, o1_4); o1_5 = fma(w1, vh, o1_5);
                    o2_4 = fma(w2, vl, o2_4); o2_5 = fma(w2, vh, o2_5);
                }
                {
                    const uint vw = vp[3u * lanes + lane];
                    const float vl = f16_lo(vw), vh = f16_hi(vw);
                    o0_6 = fma(w0, vl, o0_6); o0_7 = fma(w0, vh, o0_7);
                    o1_6 = fma(w1, vl, o1_6); o1_7 = fma(w1, vh, o1_7);
                    o2_6 = fma(w2, vl, o2_6); o2_7 = fma(w2, vh, o2_7);
                }
            }
        }

        {
            const float inv = l0 > 0.0f ? (1.0f / l0) : 0.0f;
            __global float2 *dst = out_f32x2 + head_word_base + q0_idx * row_words;
            dst[0u * lanes + lane] = (float2)(o0_0 * inv, o0_1 * inv);
            dst[1u * lanes + lane] = (float2)(o0_2 * inv, o0_3 * inv);
            dst[2u * lanes + lane] = (float2)(o0_4 * inv, o0_5 * inv);
            dst[3u * lanes + lane] = (float2)(o0_6 * inv, o0_7 * inv);
        }
        if (has_q1) {
            const float inv = l1 > 0.0f ? (1.0f / l1) : 0.0f;
            __global float2 *dst = out_f32x2 + head_word_base + q1_idx * row_words;
            dst[0u * lanes + lane] = (float2)(o1_0 * inv, o1_1 * inv);
            dst[1u * lanes + lane] = (float2)(o1_2 * inv, o1_3 * inv);
            dst[2u * lanes + lane] = (float2)(o1_4 * inv, o1_5 * inv);
            dst[3u * lanes + lane] = (float2)(o1_6 * inv, o1_7 * inv);
        }
        if (has_q2) {
            const float inv = l2 > 0.0f ? (1.0f / l2) : 0.0f;
            __global float2 *dst = out_f32x2 + head_word_base + q2_idx * row_words;
            dst[0u * lanes + lane] = (float2)(o2_0 * inv, o2_1 * inv);
            dst[1u * lanes + lane] = (float2)(o2_2 * inv, o2_3 * inv);
            dst[2u * lanes + lane] = (float2)(o2_4 * inv, o2_5 * inv);
            dst[3u * lanes + lane] = (float2)(o2_6 * inv, o2_7 * inv);
        }
    }
}