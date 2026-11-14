use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ThemeAppearance {
    Dark,
    Light,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeVariants {
    pub dark: ThemeVariant,
    pub light: ThemeVariant,
}

/// A registered declarative theme. Colors and style values are validated by the provider.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeNameParams {
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeSelectParams {
    pub name: String,
    #[serde(default)]
    pub save: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeRegisterParams {
    pub definition: ThemeDefinition,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icons: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<ThemeAppearance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub styles: Option<std::collections::BTreeMap<String, ThemeStyle>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variants: Option<ThemeVariants>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeVariant {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<ThemeAppearance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub styles: Option<std::collections::BTreeMap<String, ThemeStyle>>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeStyle {
    pub fg: Option<String>,
    pub bg: Option<String>,
    pub bold: Option<bool>,
    pub dim: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strike: Option<bool>,
    pub reverse: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeOverrideParams {
    pub id: String,
    pub styles: std::collections::BTreeMap<String, ThemeStyle>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThemeResetParams {
    pub id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ThemeDescriptor {
    pub name: String,
    pub label: String,
    pub variants: Vec<ThemeAppearance>,
    pub origin: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct ThemeSnapshot {
    pub syntax: Option<String>,
    pub preference: String,
    pub active: String,
    pub appearance: ThemeAppearance,
    pub dark: String,
    pub light: String,
    pub preview: Option<String>,
    pub revision: u64,
    pub styles: std::collections::BTreeMap<String, ThemeStyle>,
    pub component: Value,
    pub icons: std::collections::BTreeMap<String, String>,
}
