/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIFont`.

use super::ui_graphics::UIGraphicsGetCurrentContext;
use crate::font::{Font, FontPlan, TextAlignment, WrapMode};
use crate::font_policy;
use crate::frameworks::core_graphics::cg_bitmap_context::CGBitmapContextDrawer;
use crate::frameworks::core_graphics::{CGFloat, CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::ns_string::{get_static_str, to_rust_string};
use crate::frameworks::foundation::NSInteger;
use crate::host_fonts::{FontStyle, GenericFamily};
use crate::objc::autorelease;
use crate::objc::{id, msg, objc_classes, ClassExports, HostObject};
use crate::Environment;
use std::collections::HashMap;
use std::ops::Range;

#[derive(Default)]
pub(super) struct State {
    /// `UIFont` objects are cached and never freed, as on iOS. Some apps rely
    /// on this and don't retain the fonts they get from convenience methods.
    instances: HashMap<(FontKind, u32), id>,
    /// The same, for fonts created by name.
    named_instances: HashMap<(String, u32), id>,
    /// Fonts the app itself provides (from a data provider or a bundle
    /// resource), by name. These always take priority over host fonts.
    app_fonts: HashMap<String, Font>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
enum FontKind {
    MonoRegular,
    MonoBold,
    MonoBoldItalic,
    MonoItalic,
    SansRegular,
    SansBold,
    SansBoldItalic,
    SansItalic,
    SerifRegular,
    SerifBold,
    SerifBoldItalic,
    SerifItalic,
}

impl FontKind {
    /// What this guest font kind asks the host for: a family role and a
    /// style. The guest decides the role (it is what iOS would call
    /// Helvetica/Courier/Times); the host decides which actual font file
    /// backs it.
    fn request(self) -> (GenericFamily, FontStyle) {
        use FontKind::*;
        match self {
            MonoRegular => (GenericFamily::Mono, FontStyle::REGULAR),
            MonoBold => (GenericFamily::Mono, FontStyle::BOLD),
            MonoBoldItalic => (GenericFamily::Mono, FontStyle::BOLD_ITALIC),
            MonoItalic => (GenericFamily::Mono, FontStyle::ITALIC),
            SansRegular => (GenericFamily::Sans, FontStyle::REGULAR),
            SansBold => (GenericFamily::Sans, FontStyle::BOLD),
            SansBoldItalic => (GenericFamily::Sans, FontStyle::BOLD_ITALIC),
            SansItalic => (GenericFamily::Sans, FontStyle::ITALIC),
            SerifRegular => (GenericFamily::Serif, FontStyle::REGULAR),
            SerifBold => (GenericFamily::Serif, FontStyle::BOLD),
            SerifBoldItalic => (GenericFamily::Serif, FontStyle::BOLD_ITALIC),
            SerifItalic => (GenericFamily::Serif, FontStyle::ITALIC),
        }
    }
}

struct UIFontHostObject {
    size: CGFloat,
    kind: FontKind,
    /// A font face the app provides itself, such as a Core Graphics font
    /// created from a data provider. It takes priority over host fonts.
    custom: Option<Font>,
    /// The language the guest's font name implies, if any (e.g. a
    /// `HiraKakuProN` face is Japanese). Only used when the text itself is
    /// ambiguous.
    language_hint: Option<String>,
    /// The name the guest created this font with, if any.
    name: Option<String>,
}
impl HostObject for UIFontHostObject {}

/// Get the shared `UIFont` instance for a font kind and size. The caller does
/// not own the returned object (like any convenience constructor), but it is
/// never freed.
fn get_font_instance(env: &mut Environment, kind: FontKind, size: CGFloat) -> id {
    let key = (kind, size.to_bits());
    if let Some(&font) = env.framework_state.uikit.ui_font.instances.get(&key) {
        return font;
    }
    let class = env.objc.get_known_class("UIFont", &mut env.mem);
    let host_object = UIFontHostObject {
        size,
        kind,
        custom: None,
        language_hint: None,
        name: None,
    };
    let new = env
        .objc
        .alloc_object(class, Box::new(host_object), &mut env.mem);
    env.framework_state.uikit.ui_font.instances.insert(key, new);
    new
}

/// Get the shared `UIFont` instance for a font created by name. Like
/// [get_font_instance], the returned object is never freed.
fn get_named_font_instance(
    env: &mut Environment,
    name: &str,
    kind: FontKind,
    custom: Option<Font>,
    language_hint: Option<String>,
    size: CGFloat,
) -> id {
    let key = (name.to_string(), size.to_bits());
    if let Some(&font) = env.framework_state.uikit.ui_font.named_instances.get(&key) {
        return font;
    }
    let class = env.objc.get_known_class("UIFont", &mut env.mem);
    let host_object = UIFontHostObject {
        size,
        kind,
        custom,
        language_hint,
        name: Some(name.to_string()),
    };
    let new = env
        .objc
        .alloc_object(class, Box::new(host_object), &mut env.mem);
    env.framework_state
        .uikit
        .ui_font
        .named_instances
        .insert(key, new);
    new
}

/// Line break mode.
///
/// This is put here for convenience since it's font-related.
/// Apple puts it in its own header, also in UIKit.
pub type UILineBreakMode = NSInteger;
pub const UILineBreakModeWordWrap: UILineBreakMode = 0;
pub const UILineBreakModeCharacterWrap: UILineBreakMode = 1;
#[allow(dead_code)]
pub const UILineBreakModeClip: UILineBreakMode = 2;
#[allow(dead_code)]
pub const UILineBreakModeHeadTruncation: UILineBreakMode = 3;
pub const UILineBreakModeTailTruncation: UILineBreakMode = 4;
#[allow(dead_code)]
pub const UILineBreakModeMiddleTruncation: UILineBreakMode = 5;

/// Text alignment.
///
/// This is put here for convenience since it's font-related.
/// Apple puts it in its own header, also in UIKit.
pub type UITextAlignment = NSInteger;
pub const UITextAlignmentLeft: UITextAlignment = 0;
pub const UITextAlignmentCenter: UITextAlignment = 1;
pub const UITextAlignmentRight: UITextAlignment = 2;

/// Returns `true` if `obj` is a UIFont instance (backed by [UIFontHostObject]).
pub fn is_uifont(env: &mut Environment, obj: crate::objc::id) -> bool {
    if obj.is_null() {
        return false;
    }
    let class = env.objc.get_known_class("UIFont", &mut env.mem);
    let obj_class = crate::objc::ObjC::read_isa(obj, &env.mem);
    obj_class == class || env.objc.class_is_subclass_of(obj_class, class)
}

/// Select the fonts used for a particular string.
///
/// The app's own font (if it has one) comes first; everything else is chosen
/// by the host for this text. The returned plan is what glyph lookup,
/// advances, line breaking and drawing all use, so they can never disagree.
/// Returns `None` if `obj` is not a UIFont, or if the host has no font at
/// all for the request.
pub fn font_for_text(env: &mut Environment, obj: id, text: &str) -> Option<FontPlan> {
    if !is_uifont(env, obj) {
        return None;
    }
    let (kind, custom, hint) = {
        let host = env.objc.borrow::<UIFontHostObject>(obj);
        (host.kind, host.custom.clone(), host.language_hint.clone())
    };
    let (family, style) = kind.request();
    font_policy::plan_for_text(env, family, style, custom.as_ref(), hint.as_deref(), text)
}

/// Register a font the app itself provides, so it can be found by name.
/// App fonts keep priority over host fonts.
pub fn register_app_font(env: &mut Environment, name: &str, font: Font) {
    if name.is_empty() {
        return;
    }
    log_dbg!("UIFont: registered app font {:?}", name);
    env.framework_state
        .uikit
        .ui_font
        .app_fonts
        .insert(name.to_string(), font);
}

/// Create a UIFont using the shared resolver used by the Core Text and
/// Core Graphics font-name entry points.
pub fn new_uifont_with_name(env: &mut Environment, name: &str, size: CGFloat) -> id {
    let (kind, custom, hint) = resolve_font_name(env, name);
    let host_object = UIFontHostObject {
        size,
        kind,
        custom,
        language_hint: hint,
        name: Some(name.to_string()),
    };
    let class = env.objc.get_known_class("UIFont", &mut env.mem);
    let new = env
        .objc
        .alloc_object(class, Box::new(host_object), &mut env.mem);
    autorelease(env, new)
}

/// Returns the primary [Font] backing a UIFont object: the app's own font if
/// it has one, otherwise the host's font for this kind.
/// Returns `None` if `obj` is not a UIFont, or if the host has no font.
pub fn font_from_uifont(env: &mut Environment, obj: crate::objc::id) -> Option<Font> {
    if !is_uifont(env, obj) {
        return None;
    }
    host_font(env, obj).map(|(font, _size)| font)
}

/// The primary font a UIFont draws with and its point size: the app's own
/// font if it has one, otherwise the host's default font for its kind.
fn host_font(env: &mut Environment, this: id) -> Option<(Font, CGFloat)> {
    let (kind, custom, hint, size) = {
        let host_object = env.objc.borrow::<UIFontHostObject>(this);
        (
            host_object.kind,
            host_object.custom.clone(),
            host_object.language_hint.clone(),
            host_object.size,
        )
    };
    if let Some(font) = custom {
        return Some((font, size));
    }
    let (family, style) = kind.request();
    let font = font_policy::primary_font(env, family, style, hint.as_deref())?;
    Some((font, size))
}

/// Resolve a guest font name to a kind, an app-provided font (if the app
/// registered one under this name) and the language the name implies.
fn resolve_font_name(
    env: &mut Environment,
    name: &str,
) -> (FontKind, Option<Font>, Option<String>) {
    let kind = get_equivalent_font(name).unwrap_or(FontKind::SansRegular);
    let custom = env
        .framework_state
        .uikit
        .ui_font
        .app_fonts
        .get(name)
        .cloned();
    let hint = language_hint_for_font_name(name);
    (kind, custom, hint)
}

/// The language a guest font name implies. This only matters when the text
/// itself is ambiguous (e.g. a Han character that is the same in Japanese and
/// Chinese); the host phone's UI language is never consulted.
fn language_hint_for_font_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("hirakaku")
        || lower.contains("hiragino")
        || lower.contains("yugothic")
        || lower.contains("klee")
        || lower.contains("japan")
    {
        return Some(String::from("ja"));
    }
    if lower.contains("heiti tc")
        || lower.contains("heititc")
        || lower.contains("pingfangtc")
        || lower.contains("pingfang-tc")
        || lower.contains("zh-hant")
    {
        return Some(String::from("zh-Hant"));
    }
    if lower.contains("heiti sc")
        || lower.contains("heitisc")
        || lower.contains("pingfangsc")
        || lower.contains("pingfang-sc")
        || lower.contains("zh-hans")
    {
        return Some(String::from("zh-Hans"));
    }
    None
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UIFont: NSObject

// Values are checked against iPhone 3GS, iOS 4.0.1
+ (CGFloat)labelFontSize {
    17.0
}
+ (CGFloat)buttonFontSize {
    18.0
}
+ (CGFloat)smallSystemFontSize {
    12.0
}
+ (CGFloat)systemFontSize {
    14.0
}

+ (id)systemFontOfSize:(CGFloat)size {
    get_font_instance(env, FontKind::SansRegular, size)
}
+ (id)boldSystemFontOfSize:(CGFloat)size {
    get_font_instance(env, FontKind::SansBold, size)
}
+ (id)italicSystemFontOfSize:(CGFloat)size {
    get_font_instance(env, FontKind::SansItalic, size)
}
+ (id)fontWithName:(id)fontName // NSString*
            size:(CGFloat)fontSize {
    let font_name = to_rust_string(env, fontName).to_string();
    let (kind, custom, hint) = resolve_font_name(env, &font_name);
    get_named_font_instance(env, &font_name, kind, custom, hint, fontSize)
}

- (id)fontWithSize:(CGFloat)size {
    let (kind, custom, hint, name) = {
        let host = env.objc.borrow::<UIFontHostObject>(this);
        (
            host.kind,
            host.custom.clone(),
            host.language_hint.clone(),
            host.name.clone(),
        )
    };
    match name {
        Some(name) => get_named_font_instance(env, &name, kind, custom, hint, size),
        None => get_font_instance(env, kind, size),
    }
}

- (CGFloat)pointSize {
    env.objc.borrow::<UIFontHostObject>(this).size
}

- (id)fontName {
    let name = match env.objc.borrow::<UIFontHostObject>(this).kind {
        FontKind::MonoRegular => "Courier",
        FontKind::MonoBold => "Courier-Bold",
        FontKind::MonoBoldItalic => "Courier-BoldOblique",
        FontKind::MonoItalic => "Courier-Oblique",
        FontKind::SansRegular => "Helvetica",
        FontKind::SansBold => "Helvetica-Bold",
        FontKind::SansBoldItalic => "Helvetica-BoldOblique",
        FontKind::SansItalic => "Helvetica-Oblique",
        FontKind::SerifRegular => "TimesNewRomanPSMT",
        FontKind::SerifBold => "TimesNewRomanPS-BoldMT",
        FontKind::SerifBoldItalic => "TimesNewRomanPS-BoldItalicMT",
        FontKind::SerifItalic => "TimesNewRomanPS-ItalicMT",
    };
    get_static_str(env, name)
}

- (id)familyName {
    let family = match env.objc.borrow::<UIFontHostObject>(this).kind {
        FontKind::MonoRegular
        | FontKind::MonoBold
        | FontKind::MonoBoldItalic
        | FontKind::MonoItalic => "Courier",
        FontKind::SansRegular
        | FontKind::SansBold
        | FontKind::SansBoldItalic
        | FontKind::SansItalic => "Helvetica",
        FontKind::SerifRegular
        | FontKind::SerifBold
        | FontKind::SerifBoldItalic
        | FontKind::SerifItalic => "Times New Roman",
    };
    get_static_str(env, family)
}

- (CGFloat)capHeight {
    let ascender: CGFloat = msg![env; this ascender];
    ascender * 0.7
}

- (CGFloat)xHeight {
    let ascender: CGFloat = msg![env; this ascender];
    ascender * 0.5
}

- (CGFloat)ascender {
    match host_font(env, this) {
        Some((font, size)) => font.ascent(size),
        None => 0.0,
    }
}
- (CGFloat)descender {
    match host_font(env, this) {
        Some((font, size)) => font.descent(size),
        None => 0.0,
    }
}
- (CGFloat)leading {
    match host_font(env, this) {
        Some((font, size)) => font.line_gap(size),
        None => 0.0,
    }
}

- (CGFloat)lineHeight {
    // This is calculated based on the documentation:
    // https://developer.apple.com/library/archive/documentation/TextFonts/Conceptual/CocoaTextArchitecture/FontHandling/FontHandling.html
    let ascender: CGFloat = msg![env; this ascender];
    let descender: CGFloat = msg![env; this descender];
    let leading: CGFloat = msg![env; this leading];
    assert!(descender <= 0.0);
    ascender + leading - descender
}

@end

};

fn convert_line_break_mode(ui_mode: UILineBreakMode) -> WrapMode {
    match ui_mode {
        UILineBreakModeWordWrap => WrapMode::Word,
        UILineBreakModeCharacterWrap => WrapMode::Char,
        // TODO: support this properly; fake support is so that UILabel works,
        // which has this as its default line break mode
        UILineBreakModeTailTruncation => WrapMode::Word,
        _ => unimplemented!("TODO: line break mode {}", ui_mode),
    }
}

/// Called by the `sizeWithFont:` method family on `NSString`.
pub fn size_with_font(
    env: &mut Environment,
    font: id,
    text: &str,
    constrained: Option<(CGSize, UILineBreakMode)>,
) -> CGSize {
    let size = env.objc.borrow::<UIFontHostObject>(font).size;
    let Some(plan) = font_for_text(env, font, text) else {
        return CGSize {
            width: 0.0,
            height: 0.0,
        };
    };
    let wrap = constrained.map(|(size, ui_mode)| (size.width, convert_line_break_mode(ui_mode)));
    let (width, height) = plan.calculate_text_size(size, text, wrap);
    CGSize { width, height }
}

/// Determine how the text lines will be rendered given a constraint
pub fn break_lines_with_font<'a>(
    env: &mut Environment,
    font: id,
    text: &'a str,
    constrained: Option<(CGSize, UILineBreakMode)>,
) -> Vec<(f32, &'a str)> {
    let size = env.objc.borrow::<UIFontHostObject>(font).size;
    let Some(plan) = font_for_text(env, font, text) else {
        // Nothing to draw with; report the text as one zero-width line so
        // callers that expect at least one line keep working.
        return vec![(0.0, text)];
    };
    let wrap = constrained.map(|(size, ui_mode)| (size.width, convert_line_break_mode(ui_mode)));
    plan.break_lines(size, text, wrap)
}

#[inline(always)]
pub fn draw_font_glyph(
    drawer: &mut CGBitmapContextDrawer,
    raster_glyph: crate::font::RasterGlyph,
    fill_color: (f32, f32, f32, f32),
    clip_x: Option<Range<f32>>,
    clip_y: Option<Range<f32>>,
) {
    let raster_scale = raster_glyph.pixels_per_point();
    let mut glyph_rect = {
        let (x, y) = raster_glyph.origin();
        let (width, height) = raster_glyph.dimensions();
        CGRect {
            origin: CGPoint { x, y },
            size: CGSize {
                width: width as f32 / raster_scale,
                height: height as f32 / raster_scale,
            },
        }
    };
    // The code in font.rs won't and can't clip glyphs hanging over the right
    // and bottom sides of the rect, so it has to be done here. Bear in mind
    // that this must not incorrectly affect the texture co-ordinates, otherwise
    // the glyphs become squashed instead.
    // Note that there isn't clipping for the other sides currently because it
    // doesn't seem to be needed.
    if let Some(clip_x) = clip_x {
        if glyph_rect.origin.x >= clip_x.end {
            return;
        }
        if glyph_rect.origin.x + glyph_rect.size.width > clip_x.end {
            glyph_rect.size.width = clip_x.end - glyph_rect.origin.x;
        }
    }
    if let Some(clip_y) = clip_y {
        if glyph_rect.origin.y >= clip_y.end {
            return;
        }
        if glyph_rect.origin.y + glyph_rect.size.height > clip_y.end {
            glyph_rect.size.height = clip_y.end - glyph_rect.origin.y;
        }
    }

    for ((x, y), (tex_x, tex_y)) in drawer.iter_transformed_pixels(glyph_rect) {
        // TODO: bilinear sampling
        let coverage = raster_glyph.pixel_at((
            (tex_x * glyph_rect.size.width * raster_scale - 0.5).round() as i32,
            (tex_y * glyph_rect.size.height * raster_scale - 0.5).round() as i32,
        ));
        let (r, g, b, a) = fill_color;
        let (r, g, b, a) = (r * coverage, g * coverage, b * coverage, a * coverage);
        drawer.put_pixel((x, y), (r, g, b, a), /* blend: */ true);
    }
}

fn text_raster_scale(
    env: &mut Environment,
    context: crate::frameworks::core_graphics::cg_context::CGContextRef,
) -> f32 {
    let ctm = crate::frameworks::core_graphics::cg_context::CGContextGetCTM(env, context);
    let scale = ctm.a.hypot(ctm.b).max(ctm.c.hypot(ctm.d));
    if scale.is_finite() {
        scale.clamp(1.0, 4.0)
    } else {
        1.0
    }
}

/// Called by the `drawAtPoint:` method family on `NSString`.
pub fn draw_at_point(
    env: &mut Environment,
    font: id,
    text: &str,
    point: CGPoint,
    width_and_line_break_mode: Option<(CGFloat, UILineBreakMode)>,
) -> CGSize {
    let context = UIGraphicsGetCurrentContext(env);
    let raster_scale = text_raster_scale(env, context);

    let size = env.objc.borrow::<UIFontHostObject>(font).size;
    let Some(plan) = font_for_text(env, font, text) else {
        return CGSize {
            width: 0.0,
            height: 0.0,
        };
    };

    let width_and_line_break_mode =
        width_and_line_break_mode.map(|(width, ui_mode)| (width, convert_line_break_mode(ui_mode)));
    let clip_x = width_and_line_break_mode.map(|(width, _)| point.x..(point.x + width));
    let (width, height) = plan.calculate_text_size(size, text, width_and_line_break_mode);

    let mut drawer = CGBitmapContextDrawer::new(&env.objc, &mut env.mem, context);
    let fill_color = drawer.rgb_fill_color();

    plan.draw(
        (size, raster_scale),
        text,
        (point.x, point.y),
        width_and_line_break_mode,
        TextAlignment::Left,
        |raster_glyph| {
            draw_font_glyph(
                &mut drawer,
                raster_glyph,
                fill_color,
                clip_x.clone(),
                /* clip_y: */ None,
            )
        },
    );

    CGSize { width, height }
}

/// Called by the `drawInRect:` method family on `NSString`.
pub fn draw_in_rect(
    env: &mut Environment,
    font: id,
    text: &str,
    rect: CGRect,
    line_break_mode: UILineBreakMode,
    alignment: UITextAlignment,
) -> CGSize {
    let context = UIGraphicsGetCurrentContext(env);
    let raster_scale = text_raster_scale(env, context);

    let text_size = size_with_font(env, font, text, Some((rect.size, line_break_mode)));

    let size = env.objc.borrow::<UIFontHostObject>(font).size;
    let Some(plan) = font_for_text(env, font, text) else {
        return text_size;
    };

    let mut drawer = CGBitmapContextDrawer::new(&env.objc, &mut env.mem, context);
    let fill_color = drawer.rgb_fill_color();

    let (origin_x_offset, alignment) = match alignment {
        UITextAlignmentLeft => (0.0, TextAlignment::Left),
        UITextAlignmentCenter => (rect.size.width / 2.0, TextAlignment::Center),
        UITextAlignmentRight => (rect.size.width, TextAlignment::Right),
        _ => unimplemented!(),
    };

    plan.draw(
        (size, raster_scale),
        text,
        (rect.origin.x + origin_x_offset, rect.origin.y),
        Some((rect.size.width, convert_line_break_mode(line_break_mode))),
        alignment,
        |raster_glyph| {
            draw_font_glyph(
                &mut drawer,
                raster_glyph,
                fill_color,
                /* clip_x: */ Some(rect.origin.x..(rect.origin.x + rect.size.width)),
                /* clip_y: */ Some(rect.origin.y..(rect.origin.y + rect.size.height)),
            )
        },
    );

    text_size
}

fn get_equivalent_font(system_font: &str) -> Option<FontKind> {
    // Maps every font found in every font family in an iOS 2 Simulator
    match system_font {
        // Font Family: Courier
        "Courier" => None,
        "Courier-BoldOblique" => None,
        "Courier-Oblique" => None,
        "Courier-Bold" => None,
        // Font Family: AppleGothic
        "AppleGothic" => None,
        // Font Family: Arial
        "ArialMT" => Some(FontKind::SansRegular),
        "Arial-BoldMT" => Some(FontKind::SansBold),
        "Arial-BoldItalicMT" => Some(FontKind::SansBoldItalic),
        "Arial-ItalicMT" => Some(FontKind::SansItalic),
        // Font Family: STHeiti TC
        "STHeitiTC-Light" => None,
        "STHeitiTC-Medium" => None,
        // Font Family: Hiragino Kaku Gothic ProN
        "HiraKakuProN-W6" => None,
        "HiraKakuProN-W3" => None,
        // Font Family: Courier New
        "CourierNewPS-BoldMT" => Some(FontKind::MonoRegular),
        "CourierNewPS-ItalicMT" => Some(FontKind::MonoBold),
        "CourierNewPS-BoldItalicMT" => Some(FontKind::MonoBoldItalic),
        "CourierNewPSMT" => Some(FontKind::MonoItalic),
        // Font Family: Zapfino
        "Zapfino" => None,
        // Font Family: Arial Unicode MS
        "ArialUnicodeMS" => None,
        // Font Family: STHeiti SC
        "STHeitiSC-Medium" => None,
        "STHeitiSC-Light" => None,
        // Font Family: American Typewriter
        "AmericanTypewriter" => Some(FontKind::MonoRegular),
        "AmericanTypewriter-Bold" => Some(FontKind::MonoBold),
        // Font Family: Helvetica
        "Helvetica-Oblique" => None,
        "Helvetica-BoldOblique" => None,
        "Helvetica" => None,
        "Helvetica-Bold" => None,
        // Font Family: Marker Felt
        "MarkerFelt-Thin" => None,
        // Font Family: Helvetica Neue
        "HelveticaNeue" => None,
        "HelveticaNeue-Bold" => None,
        // Font Family: DB LCD Temp
        "DBLCDTempBlack" => None,
        // Font Family: Verdana
        "Verdana-Bold" => None,
        "Verdana-BoldItalic" => None,
        "Verdana" => None,
        "Verdana-Italic" => None,
        // Font Family: Times New Roman
        "TimesNewRomanPSMT" => Some(FontKind::SerifRegular),
        "TimesNewRomanPS-BoldMT" => Some(FontKind::SerifBold),
        "TimesNewRomanPS-BoldItalicMT" => Some(FontKind::SerifBoldItalic),
        "TimesNewRomanPS-ItalicMT" => Some(FontKind::SerifItalic),
        // Font Family: Georgia
        "Georgia-Bold" => None,
        "Georgia" => None,
        "Georgia-BoldItalic" => None,
        "Georgia-Italic" => None,
        _ => None,
    }
}
