/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIScrollView`.

pub mod ui_text_view;
use crate::frameworks::core_graphics::cg_affine_transform::CGAffineTransform;
use crate::frameworks::core_graphics::{CGFloat, CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::NSInteger;
use crate::objc::{
    id, impl_HostObject_with_superclass, msg, nil, objc_classes, todo_objc_setter, ClassExports,
    NSZonePtr, SEL,
};
use crate::Environment;

type UIScrollViewIndicatorStyle = NSInteger;

pub struct UIScrollViewHostObject {
    superclass: super::UIViewHostObject,
    /// UIScrollViewDelegate, weak reference
    delegate: id,
    scroll_enabled: bool,
    content_offset: CGPoint,
    content_size: CGSize,
    minimum_zoom_scale: CGFloat,
    maximum_zoom_scale: CGFloat,
    zoom_scale: CGFloat,
}
impl_HostObject_with_superclass!(UIScrollViewHostObject);
impl Default for UIScrollViewHostObject {
    fn default() -> Self {
        UIScrollViewHostObject {
            superclass: Default::default(),
            delegate: nil,
            scroll_enabled: true,
            content_offset: CGPoint { x: 0.0, y: 0.0 },
            content_size: CGSize {
                width: 0.0,
                height: 0.0,
            },
            minimum_zoom_scale: 1.0,
            maximum_zoom_scale: 1.0,
            zoom_scale: 1.0,
        }
    }
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UIScrollView: UIView

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UIScrollViewHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)delegate {
    env.objc.borrow::<UIScrollViewHostObject>(this).delegate
}
- (())setDelegate:(id)delegate {
    env.objc.borrow_mut::<UIScrollViewHostObject>(this).delegate = delegate;
}

- (())setDelaysContentTouches:(id)_delay_content_touches{
    // TODO
}
- (())setBounces:(id)_bounces {
    // TODO
}
- (())setCanCancelContentTouches:(bool)_can_cancel {
    // TODO
}

- (bool)scrollEnabled {
    env.objc.borrow::<UIScrollViewHostObject>(this).scroll_enabled
}
- (())setScrollEnabled:(bool)scroll_enabled {
    env.objc.borrow_mut::<UIScrollViewHostObject>(this).scroll_enabled = scroll_enabled;
}

- (())setDirectionalLockEnabled:(bool)enabled {
    todo_objc_setter!(this, enabled);
}

- (())setPagingEnabled:(bool)enabled {
    todo_objc_setter!(this, enabled);
}

- (())setShowsHorizontalScrollIndicator:(bool)value {
    todo_objc_setter!(this, value);
}

- (())setShowsVerticalScrollIndicator:(bool)value {
    todo_objc_setter!(this, value);
}

- (())setScrollsToTop:(bool)value {
    todo_objc_setter!(this, value);
}

- (())setDecelerationRate:(CGFloat)rate {
    // Scrolling doesn't decelerate yet.
    todo_objc_setter!(this, rate);
}

- (CGPoint)contentOffset {
    env.objc.borrow::<UIScrollViewHostObject>(this).content_offset
}
- (())setContentOffset:(CGPoint)offset {
    env.objc.borrow_mut::<UIScrollViewHostObject>(this).content_offset = offset;
    // Bounds origin should be equals to the content offset
    let mut bounds: CGRect = msg![env; this bounds];
    bounds.origin = offset;
    () = msg![env; this setBounds:bounds];
    () = msg![env; this setNeedsDisplay];
}

- (CGSize)contentSize {
    env.objc.borrow::<UIScrollViewHostObject>(this).content_size
}
- (())setContentSize:(CGSize)size {
    env.objc.borrow_mut::<UIScrollViewHostObject>(this).content_size = size;
}

- (())setIndicatorStyle:(UIScrollViewIndicatorStyle)style {
    todo_objc_setter!(this, style);
}

- (CGFloat)minimumZoomScale {
    env.objc.borrow::<UIScrollViewHostObject>(this).minimum_zoom_scale
}
- (())setMinimumZoomScale:(CGFloat)scale {
    if scale.is_finite() {
        env.objc.borrow_mut::<UIScrollViewHostObject>(this).minimum_zoom_scale = scale;
    }
}

- (CGFloat)maximumZoomScale {
    env.objc.borrow::<UIScrollViewHostObject>(this).maximum_zoom_scale
}
- (())setMaximumZoomScale:(CGFloat)scale {
    if scale.is_finite() {
        env.objc.borrow_mut::<UIScrollViewHostObject>(this).maximum_zoom_scale = scale;
    }
}

- (CGFloat)zoomScale {
    env.objc.borrow::<UIScrollViewHostObject>(this).zoom_scale
}
- (())setZoomScale:(CGFloat)scale {
    set_zoom_scale(env, this, scale);
}
- (())setZoomScale:(CGFloat)scale animated:(bool)_animated {
    set_zoom_scale(env, this, scale);
}

- (())touchesMoved:(id)touches // NSSet* of UITouch*
         withEvent:(id)_event { // UIEvent*
    let scroll_enabled: bool = msg![env; this scrollEnabled];
    if !scroll_enabled {
        return;
    }

    let touch_arr: id = msg![env; touches allObjects];
    // Assume single finger touches for now
    let touch: id = msg![env; touch_arr objectAtIndex:0u32];
    let bounds: CGRect = msg![env; this bounds];

    let prev_location: CGPoint = msg![env; touch previousLocationInView:this];
    let prev_x = prev_location.x;
    let prev_y = prev_location.y;

    let new_location: CGPoint = msg![env; touch locationInView:this];
    let y = new_location.y;
    let x = new_location.x;

    let delta_y = y - prev_y;
    let delta_x = x - prev_x;

    let offset: CGPoint = msg![env; this contentOffset];
    let content_size: CGSize = msg![env; this contentSize];

    // Very rudimentary scrolling.
    // We emulate sliding up to scroll down like on the real iPhone.
    let mut new_content_offset: CGPoint = CGPoint { x: offset.x - delta_x, y: offset.y - delta_y };

    // Update content offset within bounds
    new_content_offset.y = new_content_offset.y.min(content_size.height - bounds.size.height).max(0.0);
    new_content_offset.x = new_content_offset.x.min(content_size.width - bounds.size.width).max(0.0);

    // Trigger rerender only if required.
    log_dbg!("content offset: old {:?}, new {:?}", offset, new_content_offset);
    if new_content_offset != offset {
        () = msg![env; this setContentOffset:new_content_offset];

        let delegate: id = msg![env; this delegate];
        let sel: SEL = env
            .objc
            .register_host_selector("scrollViewDidScroll:".to_string(), &mut env.mem);
        let responds: bool = msg![env; delegate respondsToSelector:sel];
        if responds {
            () = msg![env; delegate scrollViewDidScroll:this];
        }
    }
}

@end

};

/// Apply a new zoom scale, clamping it to the scroll view's configured range,
/// scaling the zooming view returned by the delegate, and notifying the
/// delegate (matching UIScrollView's basic zoom contract).
fn set_zoom_scale(env: &mut Environment, this: id, scale: CGFloat) {
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    let (minimum, maximum, delegate) = {
        let host = env.objc.borrow::<UIScrollViewHostObject>(this);
        (
            host.minimum_zoom_scale,
            host.maximum_zoom_scale,
            host.delegate,
        )
    };
    let zoom_scale = if minimum <= maximum {
        scale.clamp(minimum, maximum)
    } else {
        scale
    };
    env.objc
        .borrow_mut::<UIScrollViewHostObject>(this)
        .zoom_scale = zoom_scale;
    if delegate == nil {
        return;
    }
    let view_sel: SEL = env
        .objc
        .register_host_selector("viewForZoomingInScrollView:".to_string(), &mut env.mem);
    let responds_to_view: bool = msg![env; delegate respondsToSelector:view_sel];
    if responds_to_view {
        let view: id = msg![env; delegate viewForZoomingInScrollView:this];
        if view != nil {
            let transform = CGAffineTransform::make_scale(zoom_scale, zoom_scale);
            () = msg![env; view setTransform:transform];
        }
    }
    let did_zoom_sel: SEL = env
        .objc
        .register_host_selector("scrollViewDidZoom:".to_string(), &mut env.mem);
    let responds_to_did_zoom: bool = msg![env; delegate respondsToSelector:did_zoom_sel];
    if responds_to_did_zoom {
        () = msg![env; delegate scrollViewDidZoom:this];
    }
}
