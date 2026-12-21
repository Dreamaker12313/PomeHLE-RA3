/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIToolbar`.
//!
//! Renders the toolbar background and lays out `UIBarButtonItem`s horizontally,
//! supporting custom views, standard title/image/system items, and flexible or
//! fixed space items.

use super::ui_control::{UIControlEventTouchUpInside, UIControlStateNormal};
use crate::frameworks::core_graphics::{CGFloat, CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::ns_string::get_static_str;
use crate::frameworks::foundation::{NSInteger, NSUInteger};
use crate::frameworks::uikit::ui_bar_button_item::{
    self, UIBarButtonItemStyleBordered, UIBarButtonItemStyleDone, UIBarButtonSystemItemFixedSpace,
    UIBarButtonSystemItemFlexibleSpace,
};
use crate::objc::{
    id, impl_HostObject_with_superclass, msg, msg_class, msg_super, nil, objc_classes, release,
    retain, ClassExports, NSZonePtr,
};
use crate::Environment;

type UIBarStyle = NSInteger;
const UIBarStyleDefault: UIBarStyle = 0;

#[derive(Default)]
struct UIToolbarHostObject {
    superclass: super::UIViewHostObject,
    /// `NSArray*` of `UIBarButtonItem*`
    items: id,
    bar_style: UIBarStyle,
    /// `UIColor*` — retained
    tint_color: id,
    translucent: bool,
    /// Subviews currently managed by the toolbar: `(view, owned_by_toolbar)`.
    item_views: Vec<(id, bool)>,
}
impl_HostObject_with_superclass!(UIToolbarHostObject);

fn update_bar_background(env: &mut Environment, this: id) {
    let (tint_color, bar_style) = {
        let host = env.objc.borrow::<UIToolbarHostObject>(this);
        (host.tint_color, host.bar_style)
    };
    let bg_color: id = if tint_color != nil {
        tint_color
    } else if bar_style == UIBarStyleDefault {
        msg_class![env; UIColor darkGrayColor]
    } else {
        msg_class![env; UIColor blackColor]
    };
    () = msg![env; this setBackgroundColor:bg_color];
}

fn clear_item_views(env: &mut Environment, this: id) {
    let old_views =
        std::mem::take(&mut env.objc.borrow_mut::<UIToolbarHostObject>(this).item_views);
    for (view, owned) in old_views {
        () = msg![env; view removeFromSuperview];
        if owned {
            release(env, view);
        }
    }
}

fn rebuild_item_views(env: &mut Environment, this: id) {
    clear_item_views(env, this);
    let items = env.objc.borrow::<UIToolbarHostObject>(this).items;
    if items == nil {
        return;
    }
    let count: NSUInteger = msg![env; items count];
    let mut created = Vec::new();
    for i in 0..count {
        let item: id = msg![env; items objectAtIndex:i];
        let info = ui_bar_button_item::item_info(env, item);
        if matches!(
            info.system_item,
            Some(UIBarButtonSystemItemFlexibleSpace | UIBarButtonSystemItemFixedSpace)
        ) {
            continue;
        }
        if info.custom_view != nil {
            () = msg![env; this addSubview:(info.custom_view)];
            created.push((info.custom_view, false));
            continue;
        }
        let btn: id = msg_class![env; UIButton alloc];
        let btn: id = msg![env; btn initWithFrame:(CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: 44.0, height: 28.0 },
        })];
        let title: id = if info.title != nil {
            info.title
        } else if let Some(s) = info
            .system_item
            .and_then(ui_bar_button_item::system_item_title)
        {
            get_static_str(env, s)
        } else {
            nil
        };
        if title != nil {
            () = msg![env; btn setTitle:title forState:UIControlStateNormal];
        }
        if info.image != nil {
            () = msg![env; btn setImage:(info.image) forState:UIControlStateNormal];
        }
        let label: id = msg![env; btn titleLabel];
        let font: id = msg_class![env; UIFont boldSystemFontOfSize:13.0f32];
        () = msg![env; label setFont:font];
        let white: id = msg_class![env; UIColor whiteColor];
        () = msg![env; btn setTitleColor:white forState:UIControlStateNormal];
        if info.style == UIBarButtonItemStyleBordered || info.style == UIBarButtonItemStyleDone {
            let bg: id = if info.style == UIBarButtonItemStyleDone {
                msg_class![env; UIColor colorWithRed:0.15f32 green:0.42f32 blue:0.85f32 alpha:0.95f32]
            } else {
                msg_class![env; UIColor colorWithRed:0.25f32 green:0.25f32 blue:0.28f32 alpha:0.95f32]
            };
            () = msg![env; btn setBackgroundColor:bg];
            let layer: id = msg![env; btn layer];
            () = msg![env; layer setCornerRadius:5.0f32];
        }
        () = msg![env; btn setEnabled:(info.enabled)];
        if let Some(action) = info.action {
            () = msg![env; btn addTarget:(info.target) action:action forControlEvents:UIControlEventTouchUpInside];
        }
        () = msg![env; this addSubview:btn];
        created.push((btn, true));
    }
    env.objc.borrow_mut::<UIToolbarHostObject>(this).item_views = created;
}

enum LayoutSlot {
    FlexibleSpace,
    FixedSpace(CGFloat),
    View { view: id, width: CGFloat },
}

fn layout_item_views(env: &mut Environment, this: id) {
    let bounds: CGRect = msg![env; this bounds];
    if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
        return;
    }
    let (items, item_views): (id, Vec<(id, bool)>) = {
        let host = env.objc.borrow::<UIToolbarHostObject>(this);
        (host.items, host.item_views.clone())
    };
    if items == nil || item_views.is_empty() {
        return;
    }
    let count: NSUInteger = msg![env; items count];
    let item_height = if bounds.size.height >= 22.0 {
        (bounds.size.height - 6.0).max(16.0)
    } else {
        bounds.size.height
    };
    let mut slots = Vec::with_capacity(count as usize);
    let mut view_idx = 0usize;
    let mut flex_count = 0usize;
    let mut fixed_total: CGFloat = 0.0;
    let gap: CGFloat = 8.0;
    let mut prev_was_view = false;

    for i in 0..count {
        let item: id = msg![env; items objectAtIndex:i];
        let info = ui_bar_button_item::item_info(env, item);
        match info.system_item {
            Some(UIBarButtonSystemItemFlexibleSpace) => {
                slots.push(LayoutSlot::FlexibleSpace);
                flex_count += 1;
                prev_was_view = false;
            }
            Some(UIBarButtonSystemItemFixedSpace) => {
                let w = info.width.max(0.0);
                slots.push(LayoutSlot::FixedSpace(w));
                fixed_total += w;
                prev_was_view = false;
            }
            _ => {
                let Some(&(view, owned)) = item_views.get(view_idx) else {
                    continue;
                };
                view_idx += 1;
                let width = if info.width > 0.0 {
                    info.width
                } else if !owned {
                    let vbounds: CGRect = msg![env; view bounds];
                    if vbounds.size.width > 0.0 {
                        vbounds.size.width
                    } else {
                        32.0
                    }
                } else {
                    let fitting = CGSize {
                        width: bounds.size.width,
                        height: item_height,
                    };
                    let size: CGSize = msg![env; view sizeThatFits:fitting];
                    (size.width + 16.0).max(44.0)
                };
                if prev_was_view {
                    fixed_total += gap;
                }
                fixed_total += width;
                slots.push(LayoutSlot::View { view, width });
                prev_was_view = true;
            }
        }
    }

    let edge_pad: CGFloat = 8.0;
    let avail = (bounds.size.width - edge_pad * 2.0).max(0.0);
    let flex_width = if flex_count > 0 {
        (avail - fixed_total).max(0.0) / (flex_count as CGFloat)
    } else {
        0.0
    };

    let mut x = bounds.origin.x + edge_pad;
    let y = bounds.origin.y + (bounds.size.height - item_height) * 0.5;
    let mut prev_view = false;
    for slot in slots {
        match slot {
            LayoutSlot::FlexibleSpace => {
                x += flex_width;
                prev_view = false;
            }
            LayoutSlot::FixedSpace(w) => {
                x += w;
                prev_view = false;
            }
            LayoutSlot::View { view, width } => {
                if prev_view {
                    x += gap;
                }
                let frame = CGRect {
                    origin: CGPoint { x, y },
                    size: CGSize {
                        width,
                        height: item_height,
                    },
                };
                () = msg![env; view setFrame:frame];
                () = msg![env; view layoutSubviews];
                x += width;
                prev_view = true;
            }
        }
    }
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UIToolbar: UIView

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UIToolbarHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithFrame:(CGRect)frame {
    let this: id = msg_super![env; this initWithFrame:frame];
    if this != nil {
        update_bar_background(env, this);
    }
    this
}

- (id)initWithCoder:(id)coder {
    let this: id = msg_super![env; this initWithCoder:coder];
    if this != nil {
        update_bar_background(env, this);
    }
    this
}

- (())dealloc {
    clear_item_views(env, this);
    let (items, tint_color) = {
        let host = env.objc.borrow::<UIToolbarHostObject>(this);
        (host.items, host.tint_color)
    };
    release(env, items);
    release(env, tint_color);
    msg_super![env; this dealloc]
}

- (())setFrame:(CGRect)frame {
    () = msg_super![env; this setFrame:frame];
    layout_item_views(env, this);
}

- (())setBounds:(CGRect)bounds {
    () = msg_super![env; this setBounds:bounds];
    layout_item_views(env, this);
}

- (())layoutSubviews {
    () = msg_super![env; this layoutSubviews];
    layout_item_views(env, this);
}

- (id)items {
    env.objc.borrow::<UIToolbarHostObject>(this).items
}
- (())setItems:(id)items { // NSArray*
    let copy: id = if items == nil { nil } else { msg![env; items copy] };
    let old = std::mem::replace(&mut env.objc.borrow_mut::<UIToolbarHostObject>(this).items, copy);
    rebuild_item_views(env, this);
    layout_item_views(env, this);
    release(env, old);
}
- (())setItems:(id)items animated:(bool)_animated {
    () = msg![env; this setItems:items];
}

- (UIBarStyle)barStyle {
    env.objc.borrow::<UIToolbarHostObject>(this).bar_style
}
- (())setBarStyle:(UIBarStyle)style {
    env.objc.borrow_mut::<UIToolbarHostObject>(this).bar_style = style;
    update_bar_background(env, this);
}

- (id)tintColor {
    env.objc.borrow::<UIToolbarHostObject>(this).tint_color
}
- (())setTintColor:(id)color { // UIColor*
    retain(env, color);
    let old = std::mem::replace(&mut env.objc.borrow_mut::<UIToolbarHostObject>(this).tint_color, color);
    release(env, old);
    update_bar_background(env, this);
}

- (bool)isTranslucent {
    env.objc.borrow::<UIToolbarHostObject>(this).translucent
}
- (())setTranslucent:(bool)translucent {
    env.objc.borrow_mut::<UIToolbarHostObject>(this).translucent = translucent;
}

@end

};
