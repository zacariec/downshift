use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const HOT_PLAN_NAME: &str = "Hot Day Cool Mode";
pub const CS2_PLAN_NAME: &str = "CS2 330Hz Cool Mode";
pub const WOW_PROCESS_NAMES: &[&str] = &["Wow", "WowClassic", "WowB", "WowT"];

/// Verified Windows 11 power plan & subgroup/setting GUIDs (confirmed on target X870I + 9950X3D).
pub struct PowerGuids;

impl PowerGuids {
    pub const BALANCED: Uuid = Uuid::from_u128(0x381b4222_f694_41f0_9685_ff5bb260df2e);
    pub const HIGH_PERF: Uuid = Uuid::from_u128(0x8c5e7fda_e8bf_4a96_9a85_a6e23a8c635c);

    // SUB_PROCESSOR
    pub const SUB_PROCESSOR: Uuid = Uuid::from_u128(0x54533251_82be_4824_96c1_47b60b740d00);
    pub const PROC_BOOST: Uuid = Uuid::from_u128(0xbe337238_0d82_4146_a960_4f3749d470c7);
    pub const PROC_FREQ_MAX: Uuid = Uuid::from_u128(0x75b0ae3f_bce0_45a7_8c89_c9611c25e100);
    pub const PROC_THROTTLE_MIN: Uuid = Uuid::from_u128(0x893dee8e_2bef_41e0_89c6_b55d0929964c);
    pub const PROC_THROTTLE_MAX: Uuid = Uuid::from_u128(0xbc5038f7_23e0_4960_96da_33abaf5935ec);

    // SUB_USB
    pub const SUB_USB: Uuid = Uuid::from_u128(0x2a737441_1930_4402_8d77_b2bebba308a3);
    pub const USB_SELECTIVE_SUSPEND: Uuid = Uuid::from_u128(0x48e6b7a6_50f5_4782_a5d4_53bb8f07e226);
    pub const USB3_LPM: Uuid = Uuid::from_u128(0xd4e98f31_5ffe_4ce1_be31_1b38b384c009);

    // SUB_PCIEXPRESS
    pub const SUB_PCIEXPRESS: Uuid = Uuid::from_u128(0x501a4d13_42af_4429_9fd1_a8218c268e20);
    pub const PCIE_ASPM: Uuid = Uuid::from_u128(0xee12f906_d277_404b_b6da_e5fa1a576df5);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProfileId {
    Normal,
    Cool,
    UltraCool,
    General,
    CS2Cool,
}

impl ProfileId {
    pub const ALL: [ProfileId; 5] = [
        ProfileId::Normal,
        ProfileId::Cool,
        ProfileId::UltraCool,
        ProfileId::General,
        ProfileId::CS2Cool,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProfileId::Normal => "Normal",
            ProfileId::Cool => "Cool",
            ProfileId::UltraCool => "UltraCool",
            ProfileId::General => "General",
            ProfileId::CS2Cool => "CS2Cool",
        }
    }

    pub fn from_id_str(s: &str) -> Option<Self> {
        match s {
            "Normal" => Some(ProfileId::Normal),
            "Cool" => Some(ProfileId::Cool),
            "UltraCool" => Some(ProfileId::UltraCool),
            "General" => Some(ProfileId::General),
            "CS2Cool" => Some(ProfileId::CS2Cool),
            _ => None,
        }
    }

    pub fn spec(self) -> ProfileSpec {
        match self {
            ProfileId::Normal => ProfileSpec {
                id: ProfileId::Normal,
                name: "Normal",
                short_name: "Normal",
                full_name: "Normal",
                description: "Windows Balanced · Restore WoW",
                watts: 600,
                max_clock_mhz: None,
                managed_plan: None,
                icon: "power",
                color_hex: "8AB4F8",
            },
            ProfileId::Cool => ProfileSpec {
                id: ProfileId::Cool,
                name: "Hot Day Cool",
                short_name: "Hot Day Cool",
                full_name: "Hot Day Cool",
                description: "400 W · 1,800 MHz · CPU boost off",
                watts: 400,
                max_clock_mhz: Some(1800),
                managed_plan: Some(HOT_PLAN_NAME),
                icon: "drop",
                color_hex: "6CCB5F",
            },
            ProfileId::UltraCool => ProfileSpec {
                id: ProfileId::UltraCool,
                name: "Hot Day UltraCool",
                short_name: "Hot Day UltraCool",
                full_name: "Hot Day UltraCool",
                description: "400 W · 1,500 MHz · Deep cooling",
                watts: 400,
                max_clock_mhz: Some(1500),
                managed_plan: Some(HOT_PLAN_NAME),
                icon: "snow",
                color_hex: "60CDFF",
            },
            ProfileId::General => ProfileSpec {
                id: ProfileId::General,
                name: "Local AI Cool",
                short_name: "Local AI Cool",
                full_name: "Local AI Cool",
                description: "Local AI / General · No WoW edits",
                watts: 400,
                max_clock_mhz: Some(1800),
                managed_plan: Some(HOT_PLAN_NAME),
                icon: "chip",
                color_hex: "C5A3FF",
            },
            ProfileId::CS2Cool => ProfileSpec {
                id: ProfileId::CS2Cool,
                name: "CS2 330Hz Cool",
                short_name: "CS2 330Hz Cool",
                full_name: "CS2 330Hz Cool",
                description: "CPU boost · 4.9 GHz max",
                watts: 400,
                max_clock_mhz: Some(2100),
                managed_plan: Some(CS2_PLAN_NAME),
                icon: "target",
                color_hex: "FFB900",
            },
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSpec {
    pub id: ProfileId,
    pub name: &'static str,
    pub short_name: &'static str,
    pub full_name: &'static str,
    pub description: &'static str,
    pub watts: u32,
    pub max_clock_mhz: Option<u32>,
    pub managed_plan: Option<&'static str>,
    pub icon: &'static str,
    pub color_hex: &'static str,
}

pub fn is_managed_plan_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(HOT_PLAN_NAME) || name.eq_ignore_ascii_case(CS2_PLAN_NAME)
}

pub fn is_wow_process_name(name: &str) -> bool {
    let trimmed = name
        .strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name);
    WOW_PROCESS_NAMES
        .iter()
        .any(|w| trimmed.eq_ignore_ascii_case(w))
}
