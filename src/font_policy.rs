/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Guest-facing font policy.
//!
//! The *guest* (an iPhone OS app) decides what a font is called, how heavy it
//! is by default and which scripts it is expected to cover; the *host* only
//! supplies the actual glyphs. This module is the one place that turns a
//! guest request ("Helvetica, bold, this text") into a [FontPlan] over host
//! fonts, so UIKit, Core Text, Core Graphics and the ARM64 path all select
//! fonts the same way.
//!
//! Rules:
//!
//! * A font the app itself provides always wins (it is first in the stack).
//! * Everything else comes from the host, chosen by family role, weight,
//!   italic style and the language of the text.
//! * The language comes from the text first (kana → `ja`, distinctly
//!   simplified/traditional characters → `zh-Hans`/`zh-Hant`) and only falls
//!   back to the guest's own language tags (the bundle's declared
//!   languages, then the guest's preferred languages). The host phone's UI
//!   language is never used to decide this, so Japanese kanji in an app that
//!   happens to run on a Chinese-language phone is still drawn with a
//!   Japanese font.
//! * If the host has no font at all for the request, callers get `None` and
//!   must skip drawing rather than panic. There is no bundled fallback font.

use crate::font::{Font, FontPlan};
use crate::host_fonts::{self, FontStyle, GenericFamily, HostFontRequest};
use crate::Environment;

/// The language tags the guest itself would use for font selection, most
/// preferred first.
///
/// The preferred languages come from `window::get_preferred_language_codes`,
/// not `window::system_language_codes`: on Android the SDL call behind it
/// makes a JNI call into `SDLActivity`, which ART only allows on the thread's
/// original stack. Guest font work runs on a coroutine stack, so the direct
/// call gets a `StackOverflowError` from the JNI entry check, `getContext()`
/// returns null and the process aborts in `GetObjectClass(NULL)`.
pub fn guest_language_tags(env: &mut Environment) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut push = |code: &str| {
        if let Some(tag) = normalize_language_tag(code) {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    };
    for code in env.bundle.declared_language_codes() {
        push(&code);
    }
    if env.window.is_some() {
        for code in crate::window::get_preferred_language_codes(env) {
            push(&code);
        }
    }
    tags
}

/// Turn a bundle/locale language code (e.g. `zh_TW`, `Japanese`, `zh-Hans`)
/// into a BCP-47 tag the host matcher understands.
pub fn normalize_language_tag(code: &str) -> Option<String> {
    let code = code.trim().replace('_', "-");
    if code.is_empty() {
        return None;
    }
    let lower = code.to_ascii_lowercase();
    if lower.starts_with("ja") || lower == "japanese" {
        return Some(String::from("ja"));
    }
    if lower.starts_with("zh") || lower == "chinese" {
        let traditional = lower.contains("hant")
            || lower.contains("tw")
            || lower.contains("hk")
            || lower.contains("mo");
        return Some(if traditional { "zh-Hant" } else { "zh-Hans" }.to_string());
    }
    // Other languages are passed through; the host ignores what it can't use.
    Some(lower)
}

/// Language tags to ask the host for when drawing `text`.
pub fn language_tags_for_text(
    env: &mut Environment,
    text: &str,
    hint: Option<&str>,
) -> Vec<String> {
    let mut guest = guest_language_tags(env);
    if let Some(hint) = hint.and_then(normalize_language_tag) {
        guest.retain(|tag| tag != &hint);
        guest.insert(0, hint);
    }
    let detected = host_fonts::detect_language(text, &guest);
    if detected.is_empty() {
        guest
    } else {
        detected
    }
}

/// The host's default font for a guest font kind, with no text requirement.
/// This is the face that provides metrics (`ascender`, `descender`, …) for a
/// `UIFont`/`CTFont` the app never draws text with.
pub fn primary_font(
    env: &mut Environment,
    family: GenericFamily,
    style: FontStyle,
    hint: Option<&str>,
) -> Option<Font> {
    let tags = language_tags_for_text(env, "", hint);
    host_fonts::primary_font(family, style, &tags).map(|(font, _matched)| font)
}

/// Resolve the fonts that should draw `text`.
///
/// `custom` is a font the app provides itself (an IPA resource font or a
/// `CGFont` from a data provider); it is always first in the stack, so it
/// keeps its priority over host fonts. Host fonts are appended in the order
/// the host matched them.
pub fn plan_for_text(
    env: &mut Environment,
    family: GenericFamily,
    style: FontStyle,
    custom: Option<&Font>,
    hint: Option<&str>,
    text: &str,
) -> Option<FontPlan> {
    let mut stack: Vec<Font> = Vec::new();
    if let Some(custom) = custom {
        stack.push(custom.clone());
    }

    let language_tags = language_tags_for_text(env, text, hint);
    let request = HostFontRequest {
        family,
        style,
        language_tags: language_tags.clone(),
        text: text.to_string(),
    };
    for run in host_fonts::resolve_runs(&request) {
        stack.push(run.font);
    }

    if stack.is_empty() {
        // No host font matched the text (e.g. an unsupported script). Still
        // use the host's default face for this kind so metrics and the
        // missing-glyph (`.notdef`) behaviour stay well defined.
        if let Some((font, _matched)) = host_fonts::primary_font(family, style, &language_tags) {
            stack.push(font);
        }
    }

    if stack.is_empty() {
        log!(
            "font: the host has no font for family={:?} style={:?} lang={:?}; text will not be drawn",
            family,
            style,
            language_tags
        );
        return None;
    }
    Some(FontPlan::new(stack))
}

#[cfg(test)]
mod tests {
    use super::normalize_language_tag;

    #[test]
    fn language_tag_normalisation() {
        assert_eq!(normalize_language_tag("ja").as_deref(), Some("ja"));
        assert_eq!(normalize_language_tag("Japanese").as_deref(), Some("ja"));
        assert_eq!(normalize_language_tag("zh_CN").as_deref(), Some("zh-Hans"));
        assert_eq!(
            normalize_language_tag("zh-Hant").as_deref(),
            Some("zh-Hant")
        );
        assert_eq!(normalize_language_tag("zh_TW").as_deref(), Some("zh-Hant"));
        assert_eq!(normalize_language_tag("zh_HK").as_deref(), Some("zh-Hant"));
        assert_eq!(normalize_language_tag("en").as_deref(), Some("en"));
        assert_eq!(normalize_language_tag("  "), None);
    }
}
