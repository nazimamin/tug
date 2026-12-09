//! Reasoning effort scanning (`output_config.effort`) without building a JSON
//! tree.
//!
//! Read for display and usage history only. Nothing routes on it, and unknown
//! effort labels are sanitized and length-capped to 128 characters.

use tug_domain::Text;

use crate::json;

/// Maximum length of an effort label stored in usage history.
const EFFORT_MAX: usize = 128;

/// Reads the direct `effort` string field of the root `output_config` object
/// starting at `start`, returning `None` when `output_config` is absent, not
/// an object, or holds no non-empty string `effort`.
pub(super) fn read_effort(body: &[u8], output_config: Option<usize>) -> Option<Text> {
    let start = output_config?;
    if body.get(start) != Some(&b'{') {
        return None;
    }
    let object = start..json::value_end(body, start);
    let raw = json::members(body, &object).find_map(|(name, value)| {
        if !json::is_text(body, &name, "effort") || body.get(value.start) != Some(&b'"') {
            return None;
        }
        let close = json::closing_quote(body, value.start)?;
        body.get(value.start + 1..close)
    })?;
    let capped: String = json::chars(raw)
        .skip_while(|c| c.is_whitespace())
        .take(EFFORT_MAX)
        .collect();
    Text::new(capped.trim_end())
}
