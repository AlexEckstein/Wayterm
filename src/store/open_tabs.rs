//! The open-tab list's stored format (doc 03 §Restoring tabs). It is one
//! JSON array in the `open_tabs` settings row — always read and written
//! whole, so no table. Only tab identity is stored, never a credential or
//! connection detail.

use serde::{Deserialize, Serialize};

/// The settings row holding the list.
pub const OPEN_TABS_SETTING_KEY: &str = "open_tabs";

/// One saved tab. Missing fields default and unknown ones are ignored, so
/// lists from older and newer builds both restore; an incompatible format
/// change should use a new settings key.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabState {
    /// `None` for a tab without a saved session (it restores unconnected).
    pub session_id: Option<i64>,
    /// As shown.
    pub label: String,
    /// The user gave the tab this name with Rename Tab. A session's tab
    /// restores under it; without this it takes its session's name as it is
    /// by then. Written only when set.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub renamed: bool,
    /// Unix millis; restored tabs keep their age.
    pub created_at: i64,
    /// Notebook position among saved tabs, dense from 0.
    pub order: i64,
}

impl TabState {
    pub fn session(session_id: i64, label: impl Into<String>, created_at: i64, order: i64) -> Self {
        Self {
            session_id: Some(session_id),
            label: label.into(),
            renamed: false,
            created_at,
            order,
        }
    }

    pub fn detached(label: impl Into<String>, created_at: i64, order: i64) -> Self {
        Self {
            session_id: None,
            label: label.into(),
            renamed: false,
            created_at,
            order,
        }
    }
}

pub fn tabs_to_json(tabs: &[TabState]) -> Result<String, serde_json::Error> {
    serde_json::to_string(tabs)
}

/// Malformed JSON is an error, for the caller to handle.
pub fn tabs_from_json(json: &str) -> Result<Vec<TabState>, serde_json::Error> {
    serde_json::from_str(json)
}
