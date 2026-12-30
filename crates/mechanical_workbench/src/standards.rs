//! The sizes of the ISO standards that forms offer, and whether a person wants
//! them.

use settings::{RegisterSetting, Settings};

#[derive(Clone, Copy, Debug, Default, RegisterSetting)]
pub struct Standards {
    pub iso_holes: bool,
    pub iso_threads: bool,
}

impl Settings for Standards {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.mechanical_cad.clone().unwrap_or_default();
        Self {
            iso_holes: content.iso_holes.unwrap_or_default(),
            iso_threads: content.iso_threads.unwrap_or_default(),
        }
    }
}

/// Screws that ISO 273 has clearance holes for.
pub const SCREWS: &[&str] = &[
    "M1.6", "M2", "M2.5", "M3", "M3.5", "M4", "M5", "M6", "M8", "M10", "M12", "M14", "M16", "M18",
    "M20", "M22", "M24", "M27", "M30", "M33", "M36", "M39", "M42", "M48", "M56", "M64",
];

/// The sizes of ISO 261 that are in use, each before its fine pitches.
pub const THREADS: &[&str] = &[
    "M1.6", "M2", "M2.5", "M3", "M3.5", "M4", "M5", "M6", "M8", "M8x1", "M10", "M10x1", "M10x1.25",
    "M12", "M12x1.25", "M12x1.5", "M14", "M14x1.5", "M16", "M16x1.5", "M18", "M18x1.5", "M18x2",
    "M20", "M20x1.5", "M20x2", "M22", "M22x1.5", "M22x2", "M24", "M24x2", "M27", "M27x2", "M30",
    "M30x2", "M33", "M33x2", "M36", "M36x3", "M39", "M39x3", "M42", "M42x3", "M45", "M45x3", "M48",
    "M48x3", "M52", "M52x4", "M56", "M56x4", "M60", "M60x4", "M64", "M64x4",
];

/// Tolerance classes of ISO 965. Those with a capital are for holes.
pub const THREAD_CLASSES: &[&str] = &["6g", "6H", "4h", "6h", "6e", "4H", "5H", "7H", "6G"];

/// Those that a tapped hole can have at every size above.
pub const HOLE_CLASSES: &[&str] = &["6H", "4H", "5H", "6G"];
