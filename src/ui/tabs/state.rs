//! Every decision about the open-tab list that needs no display (doc 03
//! §Restoring tabs). The stored format itself lives in
//! `crate::store::open_tabs`.

pub use crate::store::open_tabs::{OPEN_TABS_SETTING_KEY, TabState, tabs_from_json, tabs_to_json};

/// Reopen order: `(order, created_at, session_id)`, a total order so ties
/// never reorder tabs between runs.
pub fn sorted_for_restore(tabs: &[TabState]) -> Vec<TabState> {
    let mut sorted = tabs.to_vec();
    sorted.sort_by(|a, b| {
        a.order
            .cmp(&b.order)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    sorted
}

/// The notebook page of restored tab `index` (after the home tab).
pub fn restore_page_index(index: usize) -> u32 {
    index as u32 + 1
}

/// Rewrite `order` to `0..len`, closing any gaps.
pub fn renumber(tabs: &mut [TabState]) {
    for (index, tab) in tabs.iter_mut().enumerate() {
        tab.order = index as i64;
    }
}

/// One notebook page as plain values.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PageInfo {
    pub session_id: Option<i64>,
    pub label: String,
    pub renamed: bool,
    pub created_at: i64,
}

/// The pages to save, skipping the home tab (rebuilt every launch; found
/// by identity, so reordering cannot confuse it).
pub fn states_from_pages(pages: &[PageInfo], home_index: Option<usize>) -> Vec<TabState> {
    let mut tabs: Vec<TabState> = pages
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != home_index)
        .map(|(_, page)| TabState {
            session_id: page.session_id,
            label: page.label.clone(),
            renamed: page.renamed,
            created_at: page.created_at,
            order: 0,
        })
        .collect();
    renumber(&mut tabs);
    tabs
}

/// Unix millis; never panics on an odd clock.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since_epoch| i64::try_from(since_epoch.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests;
