use crate::MergeFrom;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Language used for the user interface.
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    /// Keep the interface in English.
    #[default]
    English,
    /// Simplified Chinese.
    ChineseSimplified,
    /// Traditional Chinese.
    ChineseTraditional,
    /// Japanese.
    Japanese,
}

impl UiLanguage {
    /// Locale identifier passed to the i18n layer.
    pub fn locale(self) -> &'static str {
        match self {
            UiLanguage::English => "en",
            UiLanguage::ChineseSimplified => "zh-CN",
            UiLanguage::ChineseTraditional => "zh-TW",
            UiLanguage::Japanese => "ja",
        }
    }
}
