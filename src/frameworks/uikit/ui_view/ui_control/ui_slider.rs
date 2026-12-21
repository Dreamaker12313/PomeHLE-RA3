/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UISlider`.

use super::{UIControlEventValueChanged, UIControlState};
use crate::frameworks::core_graphics::{CGFloat, CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::ns_string::get_static_str;
use crate::objc::{
    id, impl_HostObject_with_superclass, msg, msg_class, msg_super, nil, objc_classes, release,
    retain, todo_objc_setter, ClassExports, NSZonePtr,
};
use crate::Environment;

struct UISliderHostObject {
    superclass: super::UIControlHostObject,
    value: f32,
    minimum_value: f32,
    maximum_value: f32,
    continuous: bool,
    minimum_value_image: id,
    maximum_value_image: id,
    minimum_track_tint_color: id,
    maximum_track_tint_color: id,
    thumb_tint_color: id,
    /// Visual subviews (owned by view hierarchy once added; retained here)
    track_bg: id,
    track_fill: id,
    thumb_view: id,
}
impl_HostObject_with_superclass!(UISliderHostObject);
impl Default for UISliderHostObject {
    fn default() -> Self {
        Self {
            superclass: Default::default(),
            value: 0.0,
            minimum_value: 0.0,
            maximum_value: 1.0,
            continuous: true,
            minimum_value_image: nil,
            maximum_value_image: nil,
            minimum_track_tint_color: nil,
            maximum_track_tint_color: nil,
            thumb_tint_color: nil,
            track_bg: nil,
            track_fill: nil,
            thumb_view: nil,
        }
    }
}

fn setup_visuals(env: &mut Environment, this: id) {
    if env.objc.borrow::<UISliderHostObject>(this).track_bg != nil {
        return;
    }
    let track_bg: id = msg_class![env; UIView new];
    let bg_color: id = msg_class![env; UIColor lightGrayColor];
    () = msg![env; track_bg setBackgroundColor:bg_color];
    () = msg![env; track_bg setUserInteractionEnabled:false];
    let bg_layer: id = msg![env; track_bg layer];
    () = msg![env; bg_layer setCornerRadius:2.0f32];

    let track_fill: id = msg_class![env; UIView new];
    let fill_color: id =
        msg_class![env; UIColor colorWithRed:0.15f32 green:0.50f32 blue:0.95f32 alpha:1.0f32];
    () = msg![env; track_fill setBackgroundColor:fill_color];
    () = msg![env; track_fill setUserInteractionEnabled:false];
    let fill_layer: id = msg![env; track_fill layer];
    () = msg![env; fill_layer setCornerRadius:2.0f32];

    let thumb_view: id = msg_class![env; UIView new];
    let thumb_color: id = msg_class![env; UIColor whiteColor];
    () = msg![env; thumb_view setBackgroundColor:thumb_color];
    () = msg![env; thumb_view setUserInteractionEnabled:false];
    let thumb_layer: id = msg![env; thumb_view layer];
    () = msg![env; thumb_layer setCornerRadius:10.0f32];

    {
        let host = env.objc.borrow_mut::<UISliderHostObject>(this);
        host.track_bg = track_bg;
        host.track_fill = track_fill;
        host.thumb_view = thumb_view;
    }
    () = msg![env; this addSubview:track_bg];
    () = msg![env; this addSubview:track_fill];
    () = msg![env; this addSubview:thumb_view];
    layout_visuals(env, this);
}

fn layout_visuals(env: &mut Environment, this: id) {
    let (value, min_v, max_v, track_bg, track_fill, thumb_view) = {
        let host = env.objc.borrow::<UISliderHostObject>(this);
        (
            host.value,
            host.minimum_value,
            host.maximum_value,
            host.track_bg,
            host.track_fill,
            host.thumb_view,
        )
    };
    if track_bg == nil {
        return;
    }
    let bounds: CGRect = msg![env; this bounds];
    if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
        return;
    }
    let thumb_d: CGFloat = 20.0f32.min(bounds.size.height.max(12.0));
    let track_h: CGFloat = 4.0;
    let pad = thumb_d * 0.5;
    let track_w = (bounds.size.width - thumb_d).max(1.0);
    let track_y = bounds.origin.y + (bounds.size.height - track_h) * 0.5;
    let frac = if max_v > min_v {
        ((value - min_v) / (max_v - min_v)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fill_w = track_w * frac;

    let bg_frame = CGRect {
        origin: CGPoint {
            x: bounds.origin.x + pad,
            y: track_y,
        },
        size: CGSize {
            width: track_w,
            height: track_h,
        },
    };
    let fill_frame = CGRect {
        origin: CGPoint {
            x: bounds.origin.x + pad,
            y: track_y,
        },
        size: CGSize {
            width: fill_w,
            height: track_h,
        },
    };
    let thumb_frame = CGRect {
        origin: CGPoint {
            x: bounds.origin.x + fill_w,
            y: bounds.origin.y + (bounds.size.height - thumb_d) * 0.5,
        },
        size: CGSize {
            width: thumb_d,
            height: thumb_d,
        },
    };
    () = msg![env; track_bg setFrame:bg_frame];
    () = msg![env; track_fill setFrame:fill_frame];
    () = msg![env; thumb_view setFrame:thumb_frame];
}

fn update_value_from_touch(env: &mut Environment, this: id, touch: id, send_event: bool) {
    if touch == nil {
        return;
    }
    let pt: CGPoint = msg![env; touch locationInView:this];
    let bounds: CGRect = msg![env; this bounds];
    if bounds.size.width <= 0.0 {
        return;
    }
    let thumb_d: CGFloat = 20.0f32.min(bounds.size.height.max(12.0));
    let track_w = (bounds.size.width - thumb_d).max(1.0);
    let frac = ((pt.x - bounds.origin.x - thumb_d * 0.5) / track_w).clamp(0.0, 1.0);
    let (min_v, max_v, old_v) = {
        let host = env.objc.borrow::<UISliderHostObject>(this);
        (host.minimum_value, host.maximum_value, host.value)
    };
    let new_v = min_v + (max_v - min_v) * frac;
    env.objc.borrow_mut::<UISliderHostObject>(this).value = new_v;
    layout_visuals(env, this);
    if send_event && (new_v - old_v).abs() > f32::EPSILON {
        super::send_actions(env, this, nil, UIControlEventValueChanged);
    }
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UISlider: UIControl

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UISliderHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithFrame:(CGRect)frame {
    let this: id = msg_super![env; this initWithFrame:frame];
    if this != nil {
        setup_visuals(env, this);
    }
    this
}

// NSCoding implementation
- (id)initWithCoder:(id)coder {
    let this: id = msg_super![env; this initWithCoder:coder];
    if this != nil && coder != nil {
        let k_min = get_static_str(env, "UIMinValue");
        if msg![env; coder containsValueForKey:k_min] {
            let v: f32 = msg![env; coder decodeFloatForKey:k_min];
            env.objc.borrow_mut::<UISliderHostObject>(this).minimum_value = v;
        }
        let k_max = get_static_str(env, "UIMaxValue");
        if msg![env; coder containsValueForKey:k_max] {
            let v: f32 = msg![env; coder decodeFloatForKey:k_max];
            env.objc.borrow_mut::<UISliderHostObject>(this).maximum_value = v;
        }
        let k_val = get_static_str(env, "UIValue");
        if msg![env; coder containsValueForKey:k_val] {
            let v: f32 = msg![env; coder decodeFloatForKey:k_val];
            let host = env.objc.borrow_mut::<UISliderHostObject>(this);
            host.value = v.clamp(host.minimum_value, host.maximum_value);
        }
        let k_cont = get_static_str(env, "UIContinuous");
        if msg![env; coder containsValueForKey:k_cont] {
            let c: bool = msg![env; coder decodeBoolForKey:k_cont];
            env.objc.borrow_mut::<UISliderHostObject>(this).continuous = c;
        }
        setup_visuals(env, this);
    }
    this
}

- (())dealloc {
    let (min_img, max_img, min_tint, max_tint, thumb_tint, track_bg, track_fill, thumb_view) = {
        let host = env.objc.borrow::<UISliderHostObject>(this);
        (
            host.minimum_value_image,
            host.maximum_value_image,
            host.minimum_track_tint_color,
            host.maximum_track_tint_color,
            host.thumb_tint_color,
            host.track_bg,
            host.track_fill,
            host.thumb_view,
        )
    };
    release(env, min_img);
    release(env, max_img);
    release(env, min_tint);
    release(env, max_tint);
    release(env, thumb_tint);
    release(env, track_bg);
    release(env, track_fill);
    release(env, thumb_view);
    msg_super![env; this dealloc]
}

- (())layoutSubviews {
    () = msg_super![env; this layoutSubviews];
    layout_visuals(env, this);
}

- (f32)value {
    env.objc.borrow::<UISliderHostObject>(this).value
}
- (())setValue:(f32)value {
    () = msg![env; this setValue:value animated:false];
}
- (())setValue:(f32)value animated:(bool)_animated {
    let clamped = {
        let host = env.objc.borrow_mut::<UISliderHostObject>(this);
        let c = value.clamp(host.minimum_value, host.maximum_value);
        host.value = c;
        c
    };
    let _ = clamped;
    layout_visuals(env, this);
}

- (f32)minimumValue {
    env.objc.borrow::<UISliderHostObject>(this).minimum_value
}
- (())setMinimumValue:(f32)min_val {
    {
        let host = env.objc.borrow_mut::<UISliderHostObject>(this);
        host.minimum_value = min_val;
        if host.value < min_val {
            host.value = min_val;
        }
    }
    layout_visuals(env, this);
}

- (f32)maximumValue {
    env.objc.borrow::<UISliderHostObject>(this).maximum_value
}
- (())setMaximumValue:(f32)max_val {
    {
        let host = env.objc.borrow_mut::<UISliderHostObject>(this);
        host.maximum_value = max_val;
        if host.value > max_val {
            host.value = max_val;
        }
    }
    layout_visuals(env, this);
}

- (bool)isContinuous {
    env.objc.borrow::<UISliderHostObject>(this).continuous
}
- (())setContinuous:(bool)continuous {
    env.objc.borrow_mut::<UISliderHostObject>(this).continuous = continuous;
}

- (id)minimumValueImage {
    env.objc.borrow::<UISliderHostObject>(this).minimum_value_image
}
- (())setMinimumValueImage:(id)img {
    retain(env, img);
    let old = std::mem::replace(
        &mut env.objc.borrow_mut::<UISliderHostObject>(this).minimum_value_image,
        img,
    );
    release(env, old);
}

- (id)maximumValueImage {
    env.objc.borrow::<UISliderHostObject>(this).maximum_value_image
}
- (())setMaximumValueImage:(id)img {
    retain(env, img);
    let old = std::mem::replace(
        &mut env.objc.borrow_mut::<UISliderHostObject>(this).maximum_value_image,
        img,
    );
    release(env, old);
}

- (id)minimumTrackTintColor {
    env.objc.borrow::<UISliderHostObject>(this).minimum_track_tint_color
}
- (())setMinimumTrackTintColor:(id)color {
    retain(env, color);
    let old = std::mem::replace(
        &mut env.objc.borrow_mut::<UISliderHostObject>(this).minimum_track_tint_color,
        color,
    );
    release(env, old);
    let fill = env.objc.borrow::<UISliderHostObject>(this).track_fill;
    if fill != nil && color != nil {
        () = msg![env; fill setBackgroundColor:color];
    }
}

- (id)maximumTrackTintColor {
    env.objc.borrow::<UISliderHostObject>(this).maximum_track_tint_color
}
- (())setMaximumTrackTintColor:(id)color {
    retain(env, color);
    let old = std::mem::replace(
        &mut env.objc.borrow_mut::<UISliderHostObject>(this).maximum_track_tint_color,
        color,
    );
    release(env, old);
    let bg = env.objc.borrow::<UISliderHostObject>(this).track_bg;
    if bg != nil && color != nil {
        () = msg![env; bg setBackgroundColor:color];
    }
}

- (id)thumbTintColor {
    env.objc.borrow::<UISliderHostObject>(this).thumb_tint_color
}
- (())setThumbTintColor:(id)color {
    retain(env, color);
    let old = std::mem::replace(
        &mut env.objc.borrow_mut::<UISliderHostObject>(this).thumb_tint_color,
        color,
    );
    release(env, old);
    let thumb = env.objc.borrow::<UISliderHostObject>(this).thumb_view;
    if thumb != nil && color != nil {
        () = msg![env; thumb setBackgroundColor:color];
    }
}

- (())setThumbImage:(id)img forState:(UIControlState)_state {
    todo_objc_setter!(this, img);
}
- (())setMinimumTrackImage:(id)img forState:(UIControlState)_state {
    todo_objc_setter!(this, img);
}
- (())setMaximumTrackImage:(id)img forState:(UIControlState)_state {
    todo_objc_setter!(this, img);
}

- (bool)beginTrackingWithTouch:(id)touch withEvent:(id)_event {
    let cont = env.objc.borrow::<UISliderHostObject>(this).continuous;
    update_value_from_touch(env, this, touch, cont);
    true
}

- (bool)continueTrackingWithTouch:(id)touch withEvent:(id)_event {
    let cont = env.objc.borrow::<UISliderHostObject>(this).continuous;
    update_value_from_touch(env, this, touch, cont);
    true
}

- (())endTrackingWithTouch:(id)touch withEvent:(id)_event {
    let cont = env.objc.borrow::<UISliderHostObject>(this).continuous;
    update_value_from_touch(env, this, touch, !cont);
}

@end

};
