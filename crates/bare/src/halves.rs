//! The instructions that calculate in half precision, for the program `halves`.

/// Each encoding of FEAT_FP16 and FEAT_FHM, and those that have halves as one of their sizes, with V0 or X0 for the result and registers 1, 2 and 3 for the
/// operands. Those of vectors are the short ones. The names are Arm's.
const HALVES: &[u32] = &[
    0x5e42_1c20, // FMULX_asisdsamefp16_only
    0x5e42_2420, // FCMEQ_asisdsamefp16_only
    0x5e42_3c20, // FRECPS_asisdsamefp16_only
    0x5ec2_3c20, // FRSQRTS_asisdsamefp16_only
    0x7e42_2420, // FCMGE_asisdsamefp16_only
    0x7e42_2c20, // FACGE_asisdsamefp16_only
    0x7ec2_1420, // FABD_asisdsamefp16_only
    0x7ec2_2420, // FCMGT_asisdsamefp16_only
    0x7ec2_2c20, // FACGT_asisdsamefp16_only
    0x5e79_a820, // FCVTNS_asisdmiscfp16_R
    0x5e79_b820, // FCVTMS_asisdmiscfp16_R
    0x5e79_c820, // FCVTAS_asisdmiscfp16_R
    0x5e79_d820, // SCVTF_asisdmiscfp16_R
    0x5ef8_c820, // FCMGT_asisdmiscfp16_FZ
    0x5ef8_d820, // FCMEQ_asisdmiscfp16_FZ
    0x5ef8_e820, // FCMLT_asisdmiscfp16_FZ
    0x5ef9_a820, // FCVTPS_asisdmiscfp16_R
    0x5ef9_b820, // FCVTZS_asisdmiscfp16_R
    0x5ef9_d820, // FRECPE_asisdmiscfp16_R
    0x5ef9_f820, // FRECPX_asisdmiscfp16_R
    0x7e79_a820, // FCVTNU_asisdmiscfp16_R
    0x7e79_b820, // FCVTMU_asisdmiscfp16_R
    0x7e79_c820, // FCVTAU_asisdmiscfp16_R
    0x7e79_d820, // UCVTF_asisdmiscfp16_R
    0x7ef8_c820, // FCMGE_asisdmiscfp16_FZ
    0x7ef8_d820, // FCMLE_asisdmiscfp16_FZ
    0x7ef9_a820, // FCVTPU_asisdmiscfp16_R
    0x7ef9_b820, // FCVTZU_asisdmiscfp16_R
    0x7ef9_d820, // FRSQRTE_asisdmiscfp16_R
    0x5e30_c820, // FMAXNMP_asisdpair_only_H
    0x5e30_d820, // FADDP_asisdpair_only_H
    0x5e30_f820, // FMAXP_asisdpair_only_H
    0x5eb0_c820, // FMINNMP_asisdpair_only_H
    0x5eb0_f820, // FMINP_asisdpair_only_H
    0x5f18_e420, // SCVTF_asisdshf_C
    0x5f18_fc20, // FCVTZS_asisdshf_C
    0x7f18_e420, // UCVTF_asisdshf_C
    0x7f18_fc20, // FCVTZU_asisdshf_C
    0x5f12_1820, // FMLA_asisdelem_RH_H
    0x5f12_5820, // FMLS_asisdelem_RH_H
    0x5f12_9820, // FMUL_asisdelem_RH_H
    0x7f12_9820, // FMULX_asisdelem_RH_H
    0x0e42_0420, // FMAXNM_asimdsamefp16_only
    0x0e42_0c20, // FMLA_asimdsamefp16_only
    0x0e42_1420, // FADD_asimdsamefp16_only
    0x0e42_1c20, // FMULX_asimdsamefp16_only
    0x0e42_2420, // FCMEQ_asimdsamefp16_only
    0x0e42_3420, // FMAX_asimdsamefp16_only
    0x0e42_3c20, // FRECPS_asimdsamefp16_only
    0x0ec2_0420, // FMINNM_asimdsamefp16_only
    0x0ec2_0c20, // FMLS_asimdsamefp16_only
    0x0ec2_1420, // FSUB_asimdsamefp16_only
    0x0ec2_3420, // FMIN_asimdsamefp16_only
    0x0ec2_3c20, // FRSQRTS_asimdsamefp16_only
    0x2e42_0420, // FMAXNMP_asimdsamefp16_only
    0x2e42_1420, // FADDP_asimdsamefp16_only
    0x2e42_1c20, // FMUL_asimdsamefp16_only
    0x2e42_2420, // FCMGE_asimdsamefp16_only
    0x2e42_2c20, // FACGE_asimdsamefp16_only
    0x2e42_3420, // FMAXP_asimdsamefp16_only
    0x2e42_3c20, // FDIV_asimdsamefp16_only
    0x2ec2_0420, // FMINNMP_asimdsamefp16_only
    0x2ec2_1420, // FABD_asimdsamefp16_only
    0x2ec2_2420, // FCMGT_asimdsamefp16_only
    0x2ec2_2c20, // FACGT_asimdsamefp16_only
    0x2ec2_3420, // FMINP_asimdsamefp16_only
    0x0e79_8820, // FRINTN_asimdmiscfp16_R
    0x0e79_9820, // FRINTM_asimdmiscfp16_R
    0x0e79_a820, // FCVTNS_asimdmiscfp16_R
    0x0e79_b820, // FCVTMS_asimdmiscfp16_R
    0x0e79_c820, // FCVTAS_asimdmiscfp16_R
    0x0e79_d820, // SCVTF_asimdmiscfp16_R
    0x0ef8_c820, // FCMGT_asimdmiscfp16_FZ
    0x0ef8_d820, // FCMEQ_asimdmiscfp16_FZ
    0x0ef8_e820, // FCMLT_asimdmiscfp16_FZ
    0x0ef8_f820, // FABS_asimdmiscfp16_R
    0x0ef9_8820, // FRINTP_asimdmiscfp16_R
    0x0ef9_9820, // FRINTZ_asimdmiscfp16_R
    0x0ef9_a820, // FCVTPS_asimdmiscfp16_R
    0x0ef9_b820, // FCVTZS_asimdmiscfp16_R
    0x0ef9_d820, // FRECPE_asimdmiscfp16_R
    0x2e79_8820, // FRINTA_asimdmiscfp16_R
    0x2e79_9820, // FRINTX_asimdmiscfp16_R
    0x2e79_a820, // FCVTNU_asimdmiscfp16_R
    0x2e79_b820, // FCVTMU_asimdmiscfp16_R
    0x2e79_c820, // FCVTAU_asimdmiscfp16_R
    0x2e79_d820, // UCVTF_asimdmiscfp16_R
    0x2ef8_c820, // FCMGE_asimdmiscfp16_FZ
    0x2ef8_d820, // FCMLE_asimdmiscfp16_FZ
    0x2ef8_f820, // FNEG_asimdmiscfp16_R
    0x2ef9_9820, // FRINTI_asimdmiscfp16_R
    0x2ef9_a820, // FCVTPU_asimdmiscfp16_R
    0x2ef9_b820, // FCVTZU_asimdmiscfp16_R
    0x2ef9_d820, // FRSQRTE_asimdmiscfp16_R
    0x2ef9_f820, // FSQRT_asimdmiscfp16_R
    0x2e42_cc20, // FCMLA_asimdsame2_C
    0x2e42_f420, // FCADD_asimdsame2_C
    0x0e30_c820, // FMAXNMV_asimdall_only_H
    0x0e30_f820, // FMAXV_asimdall_only_H
    0x0eb0_c820, // FMINNMV_asimdall_only_H
    0x0eb0_f820, // FMINV_asimdall_only_H
    0x0e22_ec20, // FMLAL_asimdsame_F
    0x0ea2_ec20, // FMLSL_asimdsame_F
    0x2e22_cc20, // FMLAL2_asimdsame_F
    0x2ea2_cc20, // FMLSL2_asimdsame_F
    0x0f05_fec0, // FMOV_asimdimm_H_h
    0x0f18_e420, // SCVTF_asimdshf_C
    0x0f18_fc20, // FCVTZS_asimdshf_C
    0x2f18_e420, // UCVTF_asimdshf_C
    0x2f18_fc20, // FCVTZU_asimdshf_C
    0x0f12_1820, // FMLA_asimdelem_RH_H
    0x0f12_5820, // FMLS_asimdelem_RH_H
    0x0f12_9820, // FMUL_asimdelem_RH_H
    0x0f92_0820, // FMLAL_asimdelem_LH
    0x0f92_4820, // FMLSL_asimdelem_LH
    0x2f12_9820, // FMULX_asimdelem_RH_H
    0x2f72_3020, // FCMLA_advsimd_elt
    0x2f92_8820, // FMLAL2_asimdelem_LH
    0x2f92_c820, // FMLSL2_asimdelem_LH
    0x1ec2_e020, // SCVTF_H32_float2fix
    0x1ec3_e020, // UCVTF_H32_float2fix
    0x1ed8_e020, // FCVTZS_32H_float2fix
    0x1ed9_e020, // FCVTZU_32H_float2fix
    0x9ec2_e020, // SCVTF_H64_float2fix
    0x9ec3_e020, // UCVTF_H64_float2fix
    0x9ed8_e020, // FCVTZS_64H_float2fix
    0x9ed9_e020, // FCVTZU_64H_float2fix
    0x1ee0_0020, // FCVTNS_32H_float2int
    0x1ee1_0020, // FCVTNU_32H_float2int
    0x1ee2_0020, // SCVTF_H32_float2int
    0x1ee3_0020, // UCVTF_H32_float2int
    0x1ee4_0020, // FCVTAS_32H_float2int
    0x1ee5_0020, // FCVTAU_32H_float2int
    0x1ee6_0020, // FMOV_32H_float2int
    0x1ee7_0020, // FMOV_H32_float2int
    0x1ee8_0020, // FCVTPS_32H_float2int
    0x1ee9_0020, // FCVTPU_32H_float2int
    0x1ef0_0020, // FCVTMS_32H_float2int
    0x1ef1_0020, // FCVTMU_32H_float2int
    0x1ef8_0020, // FCVTZS_32H_float2int
    0x1ef9_0020, // FCVTZU_32H_float2int
    0x9ee0_0020, // FCVTNS_64H_float2int
    0x9ee1_0020, // FCVTNU_64H_float2int
    0x9ee2_0020, // SCVTF_H64_float2int
    0x9ee3_0020, // UCVTF_H64_float2int
    0x9ee4_0020, // FCVTAS_64H_float2int
    0x9ee5_0020, // FCVTAU_64H_float2int
    0x9ee6_0020, // FMOV_64H_float2int
    0x9ee7_0020, // FMOV_H64_float2int
    0x9ee8_0020, // FCVTPS_64H_float2int
    0x9ee9_0020, // FCVTPU_64H_float2int
    0x9ef0_0020, // FCVTMS_64H_float2int
    0x9ef1_0020, // FCVTMU_64H_float2int
    0x9ef8_0020, // FCVTZS_64H_float2int
    0x9ef9_0020, // FCVTZU_64H_float2int
    0x1ee0_4020, // FMOV_H_floatdp1
    0x1ee0_c020, // FABS_H_floatdp1
    0x1ee1_4020, // FNEG_H_floatdp1
    0x1ee1_c020, // FSQRT_H_floatdp1
    0x1ee4_4020, // FRINTN_H_floatdp1
    0x1ee4_c020, // FRINTP_H_floatdp1
    0x1ee5_4020, // FRINTM_H_floatdp1
    0x1ee5_c020, // FRINTZ_H_floatdp1
    0x1ee6_4020, // FRINTA_H_floatdp1
    0x1ee7_4020, // FRINTX_H_floatdp1
    0x1ee7_c020, // FRINTI_H_floatdp1
    0x1ee2_2020, // FCMP_H_floatcmp
    0x1ee0_2028, // FCMP_HZ_floatcmp
    0x1ee2_2030, // FCMPE_H_floatcmp
    0x1ee0_2038, // FCMPE_HZ_floatcmp
    0x1eeb_5000, // FMOV_H_floatimm
    0x1ee2_142a, // FCCMP_H_floatccmp
    0x1ee2_143a, // FCCMPE_H_floatccmp
    0x1ee2_0820, // FMUL_H_floatdp2
    0x1ee2_1820, // FDIV_H_floatdp2
    0x1ee2_2820, // FADD_H_floatdp2
    0x1ee2_3820, // FSUB_H_floatdp2
    0x1ee2_4820, // FMAX_H_floatdp2
    0x1ee2_5820, // FMIN_H_floatdp2
    0x1ee2_6820, // FMAXNM_H_floatdp2
    0x1ee2_7820, // FMINNM_H_floatdp2
    0x1ee2_8820, // FNMUL_H_floatdp2
    0x1ee2_1c20, // FCSEL_H_floatsel
    0x1fc2_0c20, // FMADD_H_floatdp3
    0x1fc2_8c20, // FMSUB_H_floatdp3
    0x1fe2_0c20, // FNMADD_H_floatdp3
    0x1fe2_8c20, // FNMSUB_H_floatdp3
];

/// All of them, vectors in both lengths.
pub fn halves() -> impl Iterator<Item = u32> {
    let is_vector = |word: u32| word & 0x9e00_0000 == 0x0e00_0000;
    HALVES.iter().flat_map(move |&word| {
        let long = is_vector(word).then_some(word | 1 << 30);
        core::iter::once(word).chain(long)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From Arm's table: what needs one of the two extensions, outside SVE and SME.
    #[test]
    fn every_encoding_in_half_precision_is_there_in_both_lengths() {
        let table = include_str!("../../../spec/a64.tsv");
        let mut encodings = 0;
        for line in table.lines().filter(|line| !line.starts_with('#')) {
            let mut columns = line.split('\t');
            let mut next = || columns.next().unwrap();
            let (name, _group) = (next(), next());
            let [mask, value] = [next(), next()].map(|hex| u32::from_str_radix(hex, 16).unwrap());
            let (_loose, fields, condition) = (next(), next(), next());
            let is_half = condition.contains("FEAT_FP16") || condition.contains("FEAT_FHM");
            if !is_half || condition.contains("SVE") || condition.contains("SME") {
                continue;
            }
            encodings += 1;
            let of_it = halves().filter(|word| word & mask == value);
            let lengths = 1 + usize::from(fields.contains("Q:30:30"));
            assert_eq!(of_it.count(), lengths, "{name}");
        }
        assert_eq!(encodings, 176);
    }
}
