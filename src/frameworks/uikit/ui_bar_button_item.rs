/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIBarItem` and `UIBarButtonItem`.
//!
//! Items store their configuration and expose it to bars such as
//! [UIToolbar](super::ui_view::ui_toolbar) for layout and interaction.

use crate::frameworks::core_graphics::CGFloat;
use crate::frameworks::foundation::{NSInteger, NSUInteger};
use crate::objc::{
    id, msg, nil, objc_classes, release, retain, ClassExports, HostObject, NSZonePtr, SEL,
};

pub(crate) type UIBarButtonItemStyle = NSInteger;
pub(crate) type UIBarButtonSystemItem = NSInteger;

pub(crate) const UIBarButtonItemStyleBordered: UIBarButtonItemStyle = 1;
pub(crate) const UIBarButtonItemStyleDone: UIBarButtonItemStyle = 2;

pub(crate) const UIBarButtonSystemItemDone: UIBarButtonSystemItem = 0;
pub(crate) const UIBarButtonSystemItemCancel: UIBarButtonSystemItem = 1;
pub(crate) const UIBarButtonSystemItemEdit: UIBarButtonSystemItem = 2;
pub(crate) const UIBarButtonSystemItemSave: UIBarButtonSystemItem = 3;
pub(crate) const UIBarButtonSystemItemAdd: UIBarButtonSystemItem = 4;
pub(crate) const UIBarButtonSystemItemFlexibleSpace: UIBarButtonSystemItem = 5;
pub(crate) const UIBarButtonSystemItemFixedSpace: UIBarButtonSystemItem = 6;
pub(crate) const UIBarButtonSystemItemStop: UIBarButtonSystemItem = 14;
pub(crate) const UIBarButtonSystemItemUndo: UIBarButtonSystemItem = 21;
pub(crate) const UIBarButtonSystemItemRedo: UIBarButtonSystemItem = 22;

#[derive(Clone, Copy)]
pub(crate) struct UIBarButtonItemInfo {
    pub custom_view: id,
    pub title: id,
    pub image: id,
    pub target: id,
    pub action: Option<SEL>,
    pub style: UIBarButtonItemStyle,
    pub system_item: Option<UIBarButtonSystemItem>,
    pub width: CGFloat,
    pub enabled: bool,
}

pub(crate) fn item_info(env: &crate::Environment, item: id) -> UIBarButtonItemInfo {
    let host = env.objc.borrow::<UIBarButtonItemHostObject>(item);
    UIBarButtonItemInfo {
        custom_view: host.custom_view,
        title: host.title,
        image: host.image,
        target: host.target,
        action: host.action,
        style: host.style,
        system_item: host.system_item,
        width: host.width,
        enabled: host.enabled,
    }
}

pub(crate) fn system_item_title(item: UIBarButtonSystemItem) -> Option<&'static str> {
    match item {
        UIBarButtonSystemItemDone => Some("Done"),
        UIBarButtonSystemItemCancel => Some("Cancel"),
        UIBarButtonSystemItemEdit => Some("Edit"),
        UIBarButtonSystemItemSave => Some("Save"),
        UIBarButtonSystemItemAdd => Some("+"),
        UIBarButtonSystemItemStop => Some("X"),
        UIBarButtonSystemItemUndo => Some("Undo"),
        UIBarButtonSystemItemRedo => Some("Redo"),
        _ => None,
    }
}

struct UIBarButtonItemHostObject {
    /// `UIView*`
    custom_view: id,
    /// `NSString*`, copied
    title: id,
    /// `UIImage*`
    image: id,
    /// Not retained.
    target: id,
    action: Option<SEL>,
    style: UIBarButtonItemStyle,
    system_item: Option<UIBarButtonSystemItem>,
    width: CGFloat,
    enabled: bool,
    tag: NSInteger,
}
impl HostObject for UIBarButtonItemHostObject {}
impl Default for UIBarButtonItemHostObject {
    fn default() -> Self {
        UIBarButtonItemHostObject {
            custom_view: nil,
            title: nil,
            image: nil,
            target: nil,
            action: None,
            style: 0,
            system_item: None,
            width: 0.0,
            enabled: true,
            tag: 0,
        }
    }
}

fn set_retained(
    env: &mut crate::Environment,
    this: id,
    value: id,
    field: fn(&mut UIBarButtonItemHostObject) -> &mut id,
) {
    retain(env, value);
    let old = std::mem::replace(field(env.objc.borrow_mut(this)), value);
    release(env, old);
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UIBarItem: NSObject
@end

@implementation UIBarButtonItem: UIBarItem

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UIBarButtonItemHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

// NSCoding implementation for bar button items archived in nibs.
- (id)initWithCoder:(id)_coder {
    this
}

- (id)initWithCustomView:(id)view { // UIView*
    () = msg![env; this setCustomView:view];
    this
}

- (id)initWithTitle:(id)title // NSString*
              style:(UIBarButtonItemStyle)style
             target:(id)target
             action:(SEL)action {
    () = msg![env; this setTitle:title];
    () = msg![env; this setStyle:style];
    () = msg![env; this setTarget:target];
    () = msg![env; this setAction:action];
    this
}

- (id)initWithImage:(id)image // UIImage*
              style:(UIBarButtonItemStyle)style
             target:(id)target
             action:(SEL)action {
    () = msg![env; this setImage:image];
    () = msg![env; this setStyle:style];
    () = msg![env; this setTarget:target];
    () = msg![env; this setAction:action];
    this
}

- (id)initWithBarButtonSystemItem:(UIBarButtonSystemItem)system_item
                           target:(id)target
                           action:(SEL)action {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).system_item = Some(system_item);
    () = msg![env; this setTarget:target];
    () = msg![env; this setAction:action];
    this
}

- (())dealloc {
    let &UIBarButtonItemHostObject { custom_view, title, image, .. } = env.objc.borrow(this);
    release(env, custom_view);
    release(env, title);
    release(env, image);
    env.objc.dealloc_object(this, &mut env.mem);
}

- (id)customView {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).custom_view
}
- (())setCustomView:(id)view { // UIView*
    set_retained(env, this, view, |h| &mut h.custom_view);
}

- (id)title {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).title
}
- (())setTitle:(id)title { // NSString*
    let copy: id = if title == nil { nil } else { msg![env; title copy] };
    let old = std::mem::replace(&mut env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).title, copy);
    release(env, old);
}

- (id)image {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).image
}
- (())setImage:(id)image { // UIImage*
    set_retained(env, this, image, |h| &mut h.image);
}

- (())addTarget:(id)target action:(SEL)action forControlEvents:(NSUInteger)_events {
    () = msg![env; this setTarget:target];
    () = msg![env; this setAction:action];
}

- (id)target {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).target
}
- (())setTarget:(id)target {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).target = target;
}

- (SEL)action {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).action.unwrap_or(SEL::null())
}
- (())setAction:(SEL)action {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).action = (!action.is_null()).then_some(action);
}

- (UIBarButtonItemStyle)style {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).style
}
- (())setStyle:(UIBarButtonItemStyle)style {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).style = style;
}

- (CGFloat)width {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).width
}
- (())setWidth:(CGFloat)width {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).width = width;
}

- (bool)isEnabled {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).enabled
}
- (())setEnabled:(bool)enabled {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).enabled = enabled;
}

- (NSInteger)tag {
    env.objc.borrow::<UIBarButtonItemHostObject>(this).tag
}
- (())setTag:(NSInteger)tag {
    env.objc.borrow_mut::<UIBarButtonItemHostObject>(this).tag = tag;
}

- (())setTintColor:(id)_color { // UIColor*
    // Items aren't drawn yet.
}

@end

};
