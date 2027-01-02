//! x86's vector instructions that emitters use, scalar and packed, by their opcodes.
//!
//! In each table a line has the name; the mandatory prefix; the opcode; VEX.W; and EVEX.W. That one is
//! `NO` where registers 16 to 31 can't be had: there is no EVEX form, or it writes a mask register. An
//! emitter that uses them there is wrong, and the assembler says so.

use crate::asm::Vop;

/// No mandatory prefix, or this one.
const NP: u8 = 0;
const P66: u8 = 1;
const PF3: u8 = 2;
const PF2: u8 = 3;

/// Both values of VEX.W mean the same, or 0 is meant.
const W0: bool = false;
const W1: bool = true;

/// EVEX.W, or no such form.
const E0: Option<bool> = Some(false);
const E1: Option<bool> = Some(true);
const NO: Option<bool> = None;

macro_rules! table {
    ($all:ident, $map:literal: $($name:ident $prefix:ident $opcode:literal $w:ident $evex:ident,)*) => {
        $(pub(crate) const $name: Vop = Vop::new($prefix, $map, $opcode, $w, $evex);)*
        #[cfg(test)]
        pub(crate) const $all: &[(&str, Vop)] = &[$((stringify!($name), $name)),*];
    };
}

// 0F. A name that ends in `_STORE` has the vector register as its source; the shifts by an immediate
// are told apart by the opcode's extension, which their names have.
table! { MAP_0F, 1:
    VMOVUPS       NP  0x10 W0 E0,
    VMOVSD        PF2 0x10 W0 E1,
    VMOVUPS_STORE NP  0x11 W0 E0,
    VMOVLPS       NP  0x12 W0 E0,
    VUNPCKLPS     NP  0x14 W0 E0,
    VUNPCKLPD     P66 0x14 W0 E1,
    VUNPCKHPD     P66 0x15 W0 E1,
    VMOVDDUP      PF2 0x12 W0 E1,
    VMOVSLDUP     PF3 0x12 W0 E0,
    VMOVSHDUP     PF3 0x16 W0 E0,
    VMOVHPS       NP  0x16 W0 E0,
    VMOVHPS_STORE NP  0x17 W0 E0,
    VMOVAPS       NP  0x28 W0 E0,
    VCVTSI2SS     PF3 0x2a W0 E0,
    VCVTSI2SD     PF2 0x2a W0 E0,
    VCVTTSS2SI    PF3 0x2c W0 E0,
    VCVTTSD2SI    PF2 0x2c W0 E0,
    VUCOMISS      NP  0x2e W0 E0,
    VUCOMISD      P66 0x2e W0 E1,
    VCOMISS       NP  0x2f W0 E0,
    VCOMISD       P66 0x2f W0 E1,
    VMOVMSKPS     NP  0x50 W0 NO,
    VMOVMSKPD     P66 0x50 W0 NO,
    VSQRTPS       NP  0x51 W0 E0,
    VSQRTPD       P66 0x51 W0 E1,
    VSQRTSS       PF3 0x51 W0 E0,
    VSQRTSD       PF2 0x51 W0 E1,
    VRSQRTPS      NP  0x52 W0 NO,
    VRCPPS        NP  0x53 W0 NO,
    VANDPS        NP  0x54 W0 E0,
    VANDNPS       NP  0x55 W0 E0,
    VORPS         NP  0x56 W0 E0,
    VXORPS        NP  0x57 W0 E0,
    VADDPS        NP  0x58 W0 E0,
    VADDPD        P66 0x58 W0 E1,
    VADDSS        PF3 0x58 W0 E0,
    VADDSD        PF2 0x58 W0 E1,
    VMULPS        NP  0x59 W0 E0,
    VMULPD        P66 0x59 W0 E1,
    VMULSS        PF3 0x59 W0 E0,
    VMULSD        PF2 0x59 W0 E1,
    VCVTPS2PD     NP  0x5a W0 E0,
    VCVTPD2PS     P66 0x5a W0 E1,
    VCVTSS2SD     PF3 0x5a W0 E0,
    VCVTSD2SS     PF2 0x5a W0 E1,
    VCVTDQ2PS     NP  0x5b W0 E0,
    VCVTTPS2DQ    PF3 0x5b W0 E0,
    VSUBPS        NP  0x5c W0 E0,
    VSUBPD        P66 0x5c W0 E1,
    VSUBSS        PF3 0x5c W0 E0,
    VSUBSD        PF2 0x5c W0 E1,
    VMINPS        NP  0x5d W0 E0,
    VMINPD        P66 0x5d W0 E1,
    VMINSS        PF3 0x5d W0 E0,
    VMINSD        PF2 0x5d W0 E1,
    VDIVPS        NP  0x5e W0 E0,
    VDIVPD        P66 0x5e W0 E1,
    VDIVSS        PF3 0x5e W0 E0,
    VDIVSD        PF2 0x5e W0 E1,
    VMAXPS        NP  0x5f W0 E0,
    VMAXPD        P66 0x5f W0 E1,
    VMAXSS        PF3 0x5f W0 E0,
    VMAXSD        PF2 0x5f W0 E1,
    VPUNPCKLBW    P66 0x60 W0 E0,
    VPUNPCKLWD    P66 0x61 W0 E0,
    VPUNPCKLDQ    P66 0x62 W0 E0,
    VPACKSSWB     P66 0x63 W0 E0,
    VPCMPGTB      P66 0x64 W0 NO,
    VPCMPGTW      P66 0x65 W0 NO,
    VPCMPGTD      P66 0x66 W0 NO,
    VPACKUSWB     P66 0x67 W0 E0,
    VPUNPCKHBW    P66 0x68 W0 E0,
    VPUNPCKHWD    P66 0x69 W0 E0,
    VPUNPCKHDQ    P66 0x6a W0 E0,
    VPACKSSDW     P66 0x6b W0 E0,
    VPUNPCKLQDQ   P66 0x6c W0 E1,
    VPUNPCKHQDQ   P66 0x6d W0 E1,
    VMOVD         P66 0x6e W0 E0,
    VMOVDQA       P66 0x6f W0 E1,
    VPSHUFD       P66 0x70 W0 E0,
    VPSRLW_2      P66 0x71 W0 E0,
    VPSRAW_4      P66 0x71 W0 E0,
    VPSLLW_6      P66 0x71 W0 E0,
    VPSRLD_2      P66 0x72 W0 E0,
    VPSRAD_4      P66 0x72 W0 E0,
    VPSLLD_6      P66 0x72 W0 E0,
    VPSRLQ_2      P66 0x73 W0 E1,
    VPSRLDQ_3     P66 0x73 W0 E1,
    VPSLLQ_6      P66 0x73 W0 E1,
    VPSLLDQ_7     P66 0x73 W0 E1,
    VPCMPEQB      P66 0x74 W0 NO,
    VPCMPEQW      P66 0x75 W0 NO,
    VPCMPEQD      P66 0x76 W0 NO,
    VMOVD_STORE   P66 0x7e W0 E0,
    VMOVQ         PF3 0x7e W0 E1,
    VMOVDQU_STORE PF3 0x7f W0 E1,
    VCMPPS        NP  0xc2 W0 NO,
    VCMPPD        P66 0xc2 W0 NO,
    VCMPSS        PF3 0xc2 W0 NO,
    VCMPSD        PF2 0xc2 W0 NO,
    VPINSRW       P66 0xc4 W0 E0,
    VSHUFPS       NP  0xc6 W0 E0,
    VSHUFPD       P66 0xc6 W0 E1,
    VPADDQ        P66 0xd4 W0 E1,
    VPMULLW       P66 0xd5 W0 E0,
    VMOVQ_STORE   P66 0xd6 W0 E1,
    VPMOVMSKB     P66 0xd7 W0 NO,
    VPSUBUSB      P66 0xd8 W0 E0,
    VPSUBUSW      P66 0xd9 W0 E0,
    VPMINUB       P66 0xda W0 E0,
    VPAND         P66 0xdb W0 E0,
    VPADDUSB      P66 0xdc W0 E0,
    VPADDUSW      P66 0xdd W0 E0,
    VPMAXUB       P66 0xde W0 E0,
    VPANDN        P66 0xdf W0 E0,
    VPAVGB        P66 0xe0 W0 E0,
    VPAVGW        P66 0xe3 W0 E0,
    VPMULHUW      P66 0xe4 W0 E0,
    VPMULHW       P66 0xe5 W0 E0,
    VPSUBSB       P66 0xe8 W0 E0,
    VPSUBSW       P66 0xe9 W0 E0,
    VPMINSW       P66 0xea W0 E0,
    VPOR          P66 0xeb W0 E0,
    VPADDSB       P66 0xec W0 E0,
    VPADDSW       P66 0xed W0 E0,
    VPMAXSW       P66 0xee W0 E0,
    VPXOR         P66 0xef W0 E0,
    VPMULUDQ      P66 0xf4 W0 E1,
    VPMADDWD      P66 0xf5 W0 E0,
    VPSADBW       P66 0xf6 W0 E0,
    VPSUBB        P66 0xf8 W0 E0,
    VPSUBW        P66 0xf9 W0 E0,
    VPSUBD        P66 0xfa W0 E0,
    VPSUBQ        P66 0xfb W0 E1,
    VPADDB        P66 0xfc W0 E0,
    VPADDW        P66 0xfd W0 E0,
    VPADDD        P66 0xfe W0 E0,
}

// 0F 38. The multiply-adds with both factors as sources and the addend in the destination. Names of
// broadcasts and of `VPMOV..` say what is read from the lowest elements.
table! { MAP_0F38, 2:
    VPSHUFB         P66 0x00 W0 E0,
    VPMADDUBSW      P66 0x04 W0 E0,
    VPSIGNB         P66 0x08 W0 NO,
    VPMULHRSW       P66 0x0b W0 E0,
    VCVTPH2PS       P66 0x13 W0 E0,
    VPTEST          P66 0x17 W0 NO,
    VPABSB          P66 0x1c W0 E0,
    VPABSW          P66 0x1d W0 E0,
    VPABSD          P66 0x1e W0 E0,
    VPMOVSXBW       P66 0x20 W0 E0,
    VPMOVSXWD       P66 0x23 W0 E0,
    VPMOVSXDQ       P66 0x25 W0 E0,
    VPMULDQ         P66 0x28 W0 E1,
    VPCMPEQQ        P66 0x29 W0 NO,
    VPACKUSDW       P66 0x2b W0 E0,
    VPMOVZXBW       P66 0x30 W0 E0,
    VPMOVZXWD       P66 0x33 W0 E0,
    VPMOVZXDQ       P66 0x35 W0 E0,
    VPCMPGTQ        P66 0x37 W0 NO,
    VPMINSB         P66 0x38 W0 E0,
    VPMINSD         P66 0x39 W0 E0,
    VPMINUW         P66 0x3a W0 E0,
    VPMINUD         P66 0x3b W0 E0,
    VPMAXSB         P66 0x3c W0 E0,
    VPMAXSD         P66 0x3d W0 E0,
    VPMAXUW         P66 0x3e W0 E0,
    VPMAXUD         P66 0x3f W0 E0,
    VPMULLD         P66 0x40 W0 E0,
    VPHMINPOSUW     P66 0x41 W0 NO,
    VPSRLVD         P66 0x45 W0 E0,
    VPSRLVQ         P66 0x45 W1 E1,
    VPSRAVD         P66 0x46 W0 E0,
    VPSLLVD         P66 0x47 W0 E0,
    VPSLLVQ         P66 0x47 W1 E1,
    VPBROADCASTD    P66 0x58 W0 E0,
    VPBROADCASTQ    P66 0x59 W0 E1,
    VPBROADCASTB    P66 0x78 W0 E0,
    VPBROADCASTW    P66 0x79 W0 E0,
    VFMADD231PS     P66 0xb8 W0 E0,
    VFMADD231PD     P66 0xb8 W1 E1,
    VFMADD231SS     P66 0xb9 W0 E0,
    VFMADD231SD     P66 0xb9 W1 E1,
    VFMADD132SS     P66 0x99 W0 E0,
    VFMADD132SD     P66 0x99 W1 E1,
    VFMSUB132SS     P66 0x9b W0 E0,
    VFMSUB132SD     P66 0x9b W1 E1,
    VFNMADD132SS    P66 0x9d W0 E0,
    VFNMADD132SD    P66 0x9d W1 E1,
    VFNMSUB132SS    P66 0x9f W0 E0,
    VFNMSUB132SD    P66 0x9f W1 E1,
    VFMSUB213PS     P66 0xaa W0 E0,
    VFMSUB213SS     P66 0xab W0 E0,
    VFMSUB231PS     P66 0xba W0 E0,
    VFMSUB231PD     P66 0xba W1 E1,
    VFMSUB231SS     P66 0xbb W0 E0,
    VFMSUB231SD     P66 0xbb W1 E1,
    VFNMADD231PS    P66 0xbc W0 E0,
    VFNMADD231PD    P66 0xbc W1 E1,
    VFNMADD231SS    P66 0xbd W0 E0,
    VFNMADD231SD    P66 0xbd W1 E1,
    VFNMSUB231PS    P66 0xbe W0 E0,
    VFNMSUB231PD    P66 0xbe W1 E1,
    VFNMSUB231SS    P66 0xbf W0 E0,
    VFNMSUB231SD    P66 0xbf W1 E1,
    VAESIMC         P66 0xdb W0 NO,
    VAESENC         P66 0xdc W0 E0,
    VAESENCLAST     P66 0xdd W0 E0,
    VAESDEC         P66 0xde W0 E0,
    VAESDECLAST     P66 0xdf W0 E0,
}

// 0F 3A, all with an immediate. The roundings are `vrndscale` in EVEX, which means the same by the
// immediates below 16. A blend by a register has that in the immediate's upper half.
table! { MAP_0F3A, 3:
    VPBLENDD         P66 0x02 W0 NO,
    VROUNDPS         P66 0x08 W0 E0,
    VROUNDPD         P66 0x09 W0 E1,
    VROUNDSS         P66 0x0a W0 E0,
    VROUNDSD         P66 0x0b W0 E1,
    VPBLENDW         P66 0x0e W0 NO,
    VPERMILPS        P66 0x04 W0 E0,
    VPERMILPD        P66 0x05 W0 E1,
    VPALIGNR         P66 0x0f W0 E0,
    VPEXTRB          P66 0x14 W0 E0,
    VPEXTRW          P66 0x15 W0 E0,
    VPEXTRD          P66 0x16 W0 E0,
    VPEXTRQ          P66 0x16 W1 E1,
    VCVTPS2PH        P66 0x1d W0 E0,
    VPINSRB          P66 0x20 W0 E0,
    VINSERTPS        P66 0x21 W0 E0,
    VPINSRD          P66 0x22 W0 E0,
    VPINSRQ          P66 0x22 W1 E1,
    VPCLMULQDQ       P66 0x44 W0 E0,
    VBLENDVPS        P66 0x4a W0 NO,
    VBLENDVPD        P66 0x4b W0 NO,
    VPBLENDVB        P66 0x4c W0 NO,
    VGF2P8AFFINEQB   P66 0xce W1 E1,
}

// Instructions of 256 bits alone. In EVEX they are named after four elements of 32 bits.
pub(crate) const VBROADCASTI128: Vop = Vop::new(P66, 2, 0x5a, W0, E0).wide();
pub(crate) const VPERMQ: Vop = Vop::new(P66, 3, 0x00, W1, E1).wide();
pub(crate) const VINSERTI128: Vop = Vop::new(P66, 3, 0x38, W0, E0).wide();
pub(crate) const VEXTRACTI128: Vop = Vop::new(P66, 3, 0x39, W0, E0).wide();
// The upper half of 512 bits.
pub(crate) const VINSERTI64X4: Vop = Vop::new_evex(P66, 3, 0x3a, W1).widest();
pub(crate) const VPERM2I128: Vop = Vop::new(P66, 3, 0x46, W0, NO).wide();
pub(crate) const VSHA512MSG1: Vop = Vop::new(PF2, 2, 0xcc, W0, NO).wide();
pub(crate) const VSHA512MSG2: Vop = Vop::new(PF2, 2, 0xcd, W0, NO).wide();
pub(crate) const VSHA512RNDS2: Vop = Vop::new(PF2, 2, 0xcb, W0, NO).wide();
// Of `Features::DOT`: both sides signed; the first; neither.
pub(crate) const VPDPBSSD: Vop = Vop::new(PF2, 2, 0x50, W0, NO);
pub(crate) const VPDPBSUD: Vop = Vop::new(PF3, 2, 0x50, W0, NO);
pub(crate) const VPDPBUUD: Vop = Vop::new(NP, 2, 0x50, W0, NO);
// Of `Features::VNNI`: the first is not signed. AVX-512's is `VPDPBUSD`.
pub(crate) const VPDPBUSD_VEX: Vop = Vop::new(P66, 2, 0x50, W0, NO);
#[cfg(test)]
pub(crate) const WIDE: &[(&str, Vop)] = &[
    ("VBROADCASTI128", VBROADCASTI128),
    ("VPERMQ", VPERMQ),
    ("VINSERTI128", VINSERTI128),
    ("VEXTRACTI128", VEXTRACTI128),
    ("VPERM2I128", VPERM2I128),
    ("VSHA512MSG1", VSHA512MSG1),
    ("VSHA512MSG2", VSHA512MSG2),
    ("VSHA512RNDS2", VSHA512RNDS2),
    ("VPDPBSSD", VPDPBSSD),
    ("VPDPBSUD", VPDPBSUD),
    ("VPDPBUUD", VPDPBUUD),
    ("VPDPBUSD", VPDPBUSD_VEX),
];

macro_rules! evex {
    ($($name:ident $prefix:ident $map:literal $opcode:literal $w:ident,)*) => {
        $(pub(crate) const $name: Vop = Vop::new_evex($prefix, $map, $opcode, $w);)*
        #[cfg(test)]
        pub(crate) const EVEX: &[(&str, Vop)] = &[$((stringify!($name), $name)),*];
    };
}

// What AVX-512 adds, with the opcode map in front of the opcode. The comparisons and tests write a mask
// register, and so do the moves whose names end in `2M`.
evex! {
    VCVTTPD2QQ    P66 1 0x7a W1,
    VCVTUDQ2PS    PF2 1 0x7a W0,
    VCVTUSI2SS    PF3 1 0x7b W0,
    VCVTUSI2SD    PF2 1 0x7b W0,
    VCVTUQQ2PD    PF3 1 0x7a W1,
    VCVTQQ2PD     PF3 1 0xe6 W1,
    VPRORD_0      P66 1 0x72 W0,
    VPRORQ_0      P66 1 0x72 W1,
    VPROLD_1      P66 1 0x72 W0,
    VPROLQ_1      P66 1 0x72 W1,
    VPSRAQ_4      P66 1 0x72 W1,
    VPSRLVW       P66 2 0x10 W1,
    VPSRAVW       P66 2 0x11 W1,
    VPSLLVW       P66 2 0x12 W1,
    VPMOVUSQD     PF3 2 0x15 W0,
    VPABSQ        P66 2 0x1f W1,
    VPMOVSQD      PF3 2 0x25 W0,
    VPTESTMB      P66 2 0x26 W0,
    VPTESTMW      P66 2 0x26 W1,
    VPTESTMD      P66 2 0x27 W0,
    VPTESTMQ      P66 2 0x27 W1,
    VPMOVM2B      PF3 2 0x28 W0,
    VPMOVM2W      PF3 2 0x28 W1,
    VPMOVB2M      PF3 2 0x29 W0,
    VPMOVW2M      PF3 2 0x29 W1,
    VPMOVWB       PF3 2 0x30 W0,
    VPMOVDW       PF3 2 0x33 W0,
    VPMOVM2D      PF3 2 0x38 W0,
    VPMOVM2Q      PF3 2 0x38 W1,
    VPMINUQ       P66 2 0x3b W1,
    VPMOVD2M      PF3 2 0x39 W0,
    VPMOVQ2M      PF3 2 0x39 W1,
    VPMAXSQ       P66 2 0x3d W1,
    VPMAXUQ       P66 2 0x3f W1,
    VPLZCNTD      P66 2 0x44 W0,
    VPSRAVQ       P66 2 0x46 W1,
    VPDPBUSD      P66 2 0x50 W0,
    VPOPCNTB      P66 2 0x54 W0,
    VPBLENDMD     P66 2 0x64 W0,
    VPBLENDMQ     P66 2 0x64 W1,
    VPBLENDMB     P66 2 0x66 W0,
    VPBLENDMW     P66 2 0x66 W1,
    VPERMI2B      P66 2 0x75 W0,
    VPERMB        P66 2 0x8d W0,
    VPCMPUD       P66 3 0x1e W0,
    VPCMPUQ       P66 3 0x1e W1,
    VPCMPD        P66 3 0x1f W0,
    VPCMPQ        P66 3 0x1f W1,
    VPTERNLOGQ    P66 3 0x25 W1,
    VPCMPUB       P66 3 0x3e W0,
    VPCMPUW       P66 3 0x3e W1,
    VPCMPB        P66 3 0x3f W0,
    VPCMPW        P66 3 0x3f W1,
}
