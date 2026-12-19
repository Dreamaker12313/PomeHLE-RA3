/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `NSShadow`.
//!
//! On iPhone OS this lives in UIKit (`UIKit/NSShadow.h`, iOS 6+). It is a
//! small value object describing a drop shadow, used as the value of
//! `NSShadowAttributeName` in attributed strings and by AppKit-style view
//! drawing code.
//!
//! References:
//! - <https://developer.apple.com/documentation/uikit/nsshadow>

use crate::frameworks::core_graphics::{CGFloat, CGSize};
use crate::objc::{
    autorelease, id, nil, objc_classes, release, retain, ClassExports, HostObject, NSZonePtr,
};
use crate::Environment;

struct NSShadowHostObject {
    shadow_offset: CGSize,
    shadow_blur_radius: CGFloat,
    shadow_color: id,
}
impl Default for NSShadowHostObject {
    fn default() -> Self {
        NSShadowHostObject {
            shadow_offset: CGSize {
                width: 0.0,
                height: 0.0,
            },
            shadow_blur_radius: 0.0,
            shadow_color: nil,
        }
    }
}
impl HostObject for NSShadowHostObject {}

fn copy_shadow_into(env: &mut Environment, src: id, dst: id) {
    let (offset, blur_radius, color) = {
        let host = env.objc.borrow::<NSShadowHostObject>(src);
        (
            host.shadow_offset,
            host.shadow_blur_radius,
            host.shadow_color,
        )
    };
    {
        let dst = env.objc.borrow_mut::<NSShadowHostObject>(dst);
        dst.shadow_offset = offset;
        dst.shadow_blur_radius = blur_radius;
    }
    let color = retain(env, color);
    let old = {
        let dst = env.objc.borrow_mut::<NSShadowHostObject>(dst);
        std::mem::replace(&mut dst.shadow_color, color)
    };
    release(env, old);
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation NSShadow: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<NSShadowHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)init {
    this
}

- (())dealloc {
    let color = {
        let host = env.objc.borrow_mut::<NSShadowHostObject>(this);
        std::mem::replace(&mut host.shadow_color, nil)
    };
    release(env, color);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (CGSize)shadowOffset {
    env.objc.borrow::<NSShadowHostObject>(this).shadow_offset
}
- (())setShadowOffset:(CGSize)offset {
    env.objc.borrow_mut::<NSShadowHostObject>(this).shadow_offset = offset;
}

- (CGFloat)shadowBlurRadius {
    env.objc.borrow::<NSShadowHostObject>(this).shadow_blur_radius
}
- (())setShadowBlurRadius:(CGFloat)radius {
    env.objc.borrow_mut::<NSShadowHostObject>(this).shadow_blur_radius = radius;
}

- (id)shadowColor {
    env.objc.borrow::<NSShadowHostObject>(this).shadow_color
}
- (())setShadowColor:(id)color {
    let color = retain(env, color);
    let old = {
        let host = env.objc.borrow_mut::<NSShadowHostObject>(this);
        std::mem::replace(&mut host.shadow_color, color)
    };
    release(env, old);
}

- (id)copyWithZone:(NSZonePtr)_zone {
    let copy: id = crate::msg_class![env; NSShadow alloc];
    copy_shadow_into(env, this, copy);
    copy
}
- (id)mutableCopyWithZone:(NSZonePtr)_zone {
    let copy: id = crate::msg_class![env; NSShadow alloc];
    copy_shadow_into(env, this, copy);
    copy
}

- (id)description {
    let host = env.objc.borrow::<NSShadowHostObject>(this);
    let desc = format!(
        "<NSShadow: {:?}; shadowOffset={}; blurRadius={}; color={:?}>",
        this,
        host.shadow_offset,
        host.shadow_blur_radius,
        host.shadow_color
    );
    let desc = crate::frameworks::foundation::ns_string::from_rust_string(env, desc);
    autorelease(env, desc)
}

@end

};
