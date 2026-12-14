//! `profile_tier_level()` (H.265 7.3.3).

use crate::Error;
use crate::bits::Reader;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProfileTierLevel {
    pub profile_idc: u8,
    /// `general_profile_compatibility_flag[j]` as bits (j = bit number).
    pub compatibility: u32,
    pub tier: bool,
    pub level_idc: u8,
}

impl ProfileTierLevel {
    /// Main (1), Main 10 (2) or Main Still Picture (3), directly or by compatibility.
    pub fn is_main_or_main10(&self) -> bool {
        matches!(self.profile_idc, 1..=3) || self.compatibility & 0b1110 != 0
    }

    pub fn read(
        r: &mut Reader,
        profile_present: bool,
        max_sub_layers_minus1: u32,
    ) -> Result<Self, Error> {
        let mut p = ProfileTierLevel::default();
        if profile_present {
            r.u("general_profile_space", 2)?;
            p.tier = r.f("general_tier_flag")?;
            p.profile_idc = r.u("general_profile_idc", 5)? as u8;
            for j in 0..32 {
                if r.f("general_profile_compatibility_flag")? {
                    p.compatibility |= 1 << j;
                }
            }
            r.f("general_progressive_source_flag")?;
            r.f("general_interlaced_source_flag")?;
            r.f("general_non_packed_constraint_flag")?;
            r.f("general_frame_only_constraint_flag")?;
            let compat = |j: u32| p.profile_idc as u32 == j || p.compatibility & (1 << j) != 0;
            if (4..=11).any(compat) {
                // Range extension style constraint flags (43 bits): read, not kept.
                for name in [
                    "general_max_12bit_constraint_flag",
                    "general_max_10bit_constraint_flag",
                    "general_max_8bit_constraint_flag",
                    "general_max_422chroma_constraint_flag",
                    "general_max_420chroma_constraint_flag",
                    "general_max_monochrome_constraint_flag",
                    "general_intra_constraint_flag",
                    "general_one_picture_only_constraint_flag",
                    "general_lower_bit_rate_constraint_flag",
                ] {
                    r.f(name)?;
                }
                r.u("general_reserved_zero_34bits", 24)?;
                r.u("general_reserved_zero_34bits", 10)?;
            } else if compat(2) {
                r.u("general_reserved_zero_7bits", 7)?;
                r.f("general_one_picture_only_constraint_flag")?;
                r.u("general_reserved_zero_35bits", 24)?;
                r.u("general_reserved_zero_35bits", 11)?;
            } else {
                r.u("general_reserved_zero_43bits", 24)?;
                r.u("general_reserved_zero_43bits", 19)?;
            }
            if (1..=5).any(compat) || compat(9) || compat(11) {
                r.f("general_inbld_flag")?;
            } else {
                r.f("general_reserved_zero_bit")?;
            }
        }
        p.level_idc = r.u("general_level_idc", 8)? as u8;
        let n = max_sub_layers_minus1 as usize;
        let mut profile_flags = [false; 8];
        let mut level_flags = [false; 8];
        for i in 0..n {
            profile_flags[i] = r.f("sub_layer_profile_present_flag")?;
            level_flags[i] = r.f("sub_layer_level_present_flag")?;
        }
        if n > 0 {
            for _ in n..8 {
                r.u("reserved_zero_2bits", 2)?;
            }
        }
        for i in 0..n {
            if profile_flags[i] {
                // 2 + 1 + 5 + 32 + 4 + 43 + 1 bits: kept for nobody.
                r.u("sub_layer_profile_space", 2)?;
                r.f("sub_layer_tier_flag")?;
                r.u("sub_layer_profile_idc", 5)?;
                r.u("sub_layer_profile_compatibility_flags", 32)?;
                r.u("sub_layer_source_and_constraint_flags", 4)?;
                r.u("sub_layer_reserved_bits", 24)?;
                r.u("sub_layer_reserved_bits", 19)?;
                r.f("sub_layer_inbld_flag")?;
            }
            if level_flags[i] {
                r.u("sub_layer_level_idc", 8)?;
            }
        }
        Ok(p)
    }
}
