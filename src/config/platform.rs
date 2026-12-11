use serde::{Deserialize, Serialize};

use crate::schema;

/// Game platform whose traffic the proxy intercepts. Determines which
/// [`crate::bridge::Bridge`] is instantiated per WebSocket flow.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Platform {
    #[default]
    Majsoul,
    /// Mahjong Soul JP server (`https://game.mahjongsoul.com/`). Shares the
    /// Majsoul protocol bridge and Unity autoplay implementation.
    MajsoulJp,
    /// Mahjong Soul Global/EN server (`https://mahjongsoul.game.yo-star.com/`).
    /// Shares the Majsoul protocol bridge and Unity autoplay implementation.
    MajsoulEn,
    Tenhou,
    /// Riichi City (麻雀一番街). Native client only (no web build), so it is
    /// captured exclusively through the MITM proxy — the Chromium/CDP backend
    /// does not apply. Observe-only (no autoplay).
    RiichiCity,
    /// HoloMahjong. A native client: its battle connection is read through
    /// the local CONNECT proxy at `[capture] listen` (see `capture::proxy`),
    /// and its window is mirrored by the shell. Observe-only (no autoplay).
    HoloMahjong,
}

impl Platform {
    /// True for any Mahjong Soul regional server (CN, JP, EN/Global) that
    /// shares the `MajsoulBridge` protocol and Unity WebGL autoplay surface.
    pub fn is_majsoul(self) -> bool {
        matches!(
            self,
            Platform::Majsoul | Platform::MajsoulJp | Platform::MajsoulEn
        )
    }

    /// Short name used as a subdirectory under the log session
    /// (e.g. `<session>/<subdir>/<flow>.log`).
    pub fn subdir(self) -> &'static str {
        match self {
            Platform::Majsoul => "majsoul",
            Platform::MajsoulJp => "majsoul_jp",
            Platform::MajsoulEn => "majsoul_en",
            Platform::Tenhou => "tenhou",
            Platform::RiichiCity => "riichi_city",
            Platform::HoloMahjong => "holomahjong",
        }
    }
}

/// Map the bridge selector to its history-record tag. Keep the two enums
/// separate because the schema enum needs extra variants (`Mjai`, `Unknown`,
/// `RiichiCity`) that don't make sense as a runtime bridge selector.
impl From<Platform> for schema::Platform {
    fn from(p: Platform) -> Self {
        match p {
            Platform::Majsoul => schema::Platform::Majsoul,
            Platform::MajsoulJp => schema::Platform::MajsoulJp,
            Platform::MajsoulEn => schema::Platform::MajsoulEn,
            Platform::Tenhou => schema::Platform::Tenhou,
            Platform::RiichiCity => schema::Platform::RiichiCity,
            Platform::HoloMahjong => schema::Platform::HoloMahjong,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlatformConfig {
    pub kind: Platform,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_to_schema_platform_round_trip() {
        assert_eq!(
            schema::Platform::from(Platform::Majsoul),
            schema::Platform::Majsoul
        );
        assert_eq!(
            schema::Platform::from(Platform::MajsoulJp),
            schema::Platform::MajsoulJp
        );
        assert_eq!(
            schema::Platform::from(Platform::MajsoulEn),
            schema::Platform::MajsoulEn
        );
        assert_eq!(
            schema::Platform::from(Platform::Tenhou),
            schema::Platform::Tenhou
        );
        assert_eq!(
            schema::Platform::from(Platform::RiichiCity),
            schema::Platform::RiichiCity
        );
        assert_eq!(
            schema::Platform::from(Platform::HoloMahjong),
            schema::Platform::HoloMahjong
        );
    }

    #[test]
    fn majsoul_family_classification_and_subdirs() {
        for p in [Platform::Majsoul, Platform::MajsoulJp, Platform::MajsoulEn] {
            assert!(p.is_majsoul(), "{p:?} should belong to Majsoul family");
        }
        for p in [
            Platform::Tenhou,
            Platform::RiichiCity,
            Platform::HoloMahjong,
        ] {
            assert!(!p.is_majsoul(), "{p:?} must not belong to Majsoul family");
        }
        assert_eq!(Platform::Majsoul.subdir(), "majsoul");
        assert_eq!(Platform::MajsoulJp.subdir(), "majsoul_jp");
        assert_eq!(Platform::MajsoulEn.subdir(), "majsoul_en");
    }
}
