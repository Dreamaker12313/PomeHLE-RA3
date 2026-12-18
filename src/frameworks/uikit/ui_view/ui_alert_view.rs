/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIAlertView`.
//!
//! Single-button alerts are still dismissed automatically straight after
//! they're shown, since pressing the only button is the only thing the user
//! could do (Grand Theft Auto: Vice City waits for this before continuing).
//! Alerts with multiple buttons are drawn as a simple modal overlay and wait
//! for the user to choose a button.

use crate::frameworks::core_graphics::cg_affine_transform::{
    CGAffineTransform, CGAffineTransformIdentity,
};
use crate::frameworks::core_graphics::cg_context::{CGContextFillRect, CGContextSetRGBFillColor};
use crate::frameworks::core_graphics::{CGFloat, CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::{ns_string, NSInteger, NSUInteger};
use crate::frameworks::uikit::ui_font::{UILineBreakModeWordWrap, UITextAlignmentCenter};
use crate::frameworks::uikit::ui_graphics::UIGraphicsGetCurrentContext;
use crate::objc::{
    id, impl_HostObject_with_superclass, msg, msg_class, msg_super, nil, objc_classes, release,
    retain, ClassExports, NSZonePtr,
};
use std::borrow::Cow;

const ALERT_BUTTON_HEIGHT: CGFloat = 44.0;

#[derive(Default)]
pub struct UIAlertViewHostObject {
    superclass: super::UIViewHostObject,
    /// Weak reference
    delegate: id,
    /// `NSString*`, retained (nil if absent)
    title: id,
    /// `NSString*`, retained (nil if absent)
    message: id,
    /// `NSString*`s, retained
    button_titles: Vec<id>,
    /// Index of the cancel button, or -1 if there is none.
    cancel_button_index: NSInteger,
    visible: bool,
    dismissing: bool,
}
impl_HostObject_with_superclass!(UIAlertViewHostObject);

struct AlertLayout {
    panel: CGRect,
    title: CGRect,
    message: CGRect,
    buttons: Vec<CGRect>,
}

fn layout_alert(env: &mut crate::Environment, this: id) -> AlertLayout {
    let bounds: CGRect = msg![env; this bounds];
    let width = bounds.size.width;
    let height = bounds.size.height;
    let box_width = (width - 40.0).min(300.0).max(180.0);
    let content_width = box_width - 24.0;

    let (title, message, button_count) = {
        let host = env.objc.borrow::<UIAlertViewHostObject>(this);
        (host.title, host.message, host.button_titles.len())
    };

    let title_font: id = msg_class![env; UIFont boldSystemFontOfSize:17.0f32];
    let message_font: id = msg_class![env; UIFont systemFontOfSize:14.0f32];

    let title_size: CGSize = if title == nil {
        CGSize {
            width: 0.0,
            height: 0.0,
        }
    } else {
        let constraint = CGSize {
            width: content_width,
            height: 1000.0,
        };
        msg![env; title sizeWithFont:title_font
                    constrainedToSize:constraint
                        lineBreakMode:UILineBreakModeWordWrap]
    };
    let message_size: CGSize = if message == nil {
        CGSize {
            width: 0.0,
            height: 0.0,
        }
    } else {
        let constraint = CGSize {
            width: content_width,
            height: 1000.0,
        };
        msg![env; message sizeWithFont:message_font
                    constrainedToSize:constraint
                        lineBreakMode:UILineBreakModeWordWrap]
    };

    let mut content_height = 16.0;
    if title != nil {
        content_height += title_size.height.max(20.0) + 4.0;
    }
    if message != nil {
        content_height += message_size.height + 8.0;
    }
    content_height += 8.0;

    // Two buttons are laid out side by side, like on iOS. More buttons (or a
    // single button) stack vertically.
    let button_rows = if button_count == 2 {
        1
    } else {
        button_count.max(1)
    };
    let button_area_height = button_rows as f32 * ALERT_BUTTON_HEIGHT;
    let max_box_height = (height - 40.0).max(120.0);
    if content_height + button_area_height > max_box_height {
        content_height = (max_box_height - button_area_height).max(40.0);
    }
    let box_height = (content_height + button_area_height).min(max_box_height);

    let panel = CGRect {
        origin: CGPoint {
            x: ((width - box_width) / 2.0).round(),
            y: ((height - box_height) / 2.0).round(),
        },
        size: CGSize {
            width: box_width,
            height: box_height,
        },
    };

    let box_top = panel.origin.y;
    let box_bottom = box_top + box_height;
    let button_area_top = box_bottom - button_area_height;
    let mut y = box_top + 10.0;

    let title_rect = CGRect {
        origin: CGPoint {
            x: panel.origin.x + 12.0,
            y,
        },
        size: CGSize {
            width: content_width,
            height: title_size.height.max(20.0),
        },
    };
    if title != nil {
        y += title_size.height.max(20.0) + 2.0;
    }

    let message_rect = CGRect {
        origin: CGPoint {
            x: panel.origin.x + 12.0,
            y,
        },
        size: CGSize {
            width: content_width,
            height: message_size.height,
        },
    };

    let mut buttons = Vec::with_capacity(button_count);
    if button_count == 2 {
        let bw = (box_width / 2.0).round();
        buttons.push(CGRect {
            origin: CGPoint {
                x: panel.origin.x,
                y: button_area_top,
            },
            size: CGSize {
                width: bw,
                height: ALERT_BUTTON_HEIGHT,
            },
        });
        buttons.push(CGRect {
            origin: CGPoint {
                x: panel.origin.x + bw,
                y: button_area_top,
            },
            size: CGSize {
                width: box_width - bw,
                height: ALERT_BUTTON_HEIGHT,
            },
        });
    } else {
        for i in 0..button_count {
            buttons.push(CGRect {
                origin: CGPoint {
                    x: panel.origin.x,
                    y: button_area_top + i as f32 * ALERT_BUTTON_HEIGHT,
                },
                size: CGSize {
                    width: box_width,
                    height: ALERT_BUTTON_HEIGHT,
                },
            });
        }
    }

    AlertLayout {
        panel,
        title: title_rect,
        message: message_rect,
        buttons,
    }
}

fn dismiss_with_index(env: &mut crate::Environment, this: id, index: NSInteger) {
    let (delegate, visible, dismissing, button_count) = {
        let mut host = env.objc.borrow_mut::<UIAlertViewHostObject>(this);
        let visible = host.visible;
        if host.dismissing {
            return;
        }
        let count = host.button_titles.len() as NSInteger;
        if !visible {
            return;
        }
        host.dismissing = true;
        (host.delegate, visible, true, count)
    };
    if index < 0 || index >= button_count {
        log!(
            "UIAlertView: dismissing with out-of-range button index {}",
            index
        );
    }
    log_u8_alert("dismissing", env, this, index);
    debug_assert!(dismissing && visible);

    // Keep the alert alive through the delegate callbacks and removal.
    retain(env, this);

    if delegate != nil {
        if env
            .objc
            .object_has_method_named(&env.mem, delegate, "alertView:clickedButtonAtIndex:")
        {
            () = msg![env; delegate alertView:this clickedButtonAtIndex:index];
        }
        if env.objc.object_has_method_named(
            &env.mem,
            delegate,
            "alertView:willDismissWithButtonIndex:",
        ) {
            () = msg![env; delegate alertView:this willDismissWithButtonIndex:index];
        }
    }
    if env.objc.borrow::<UIAlertViewHostObject>(this).visible {
        env.objc.borrow_mut::<UIAlertViewHostObject>(this).visible = false;
        () = msg![env; this removeFromSuperview];
    }
    if delegate != nil
        && env.objc.object_has_method_named(
            &env.mem,
            delegate,
            "alertView:didDismissWithButtonIndex:",
        )
    {
        () = msg![env; delegate alertView:this didDismissWithButtonIndex:index];
    }
    release(env, this);
}

fn rust_string_or_empty(env: &mut crate::Environment, string: id) -> String {
    if string == nil {
        String::new()
    } else {
        ns_string::to_rust_string(env, string).into_owned()
    }
}

fn log_u8_alert(prefix: &str, env: &mut crate::Environment, this: id, index: NSInteger) {
    let (title, button) = {
        let host = env.objc.borrow::<UIAlertViewHostObject>(this);
        (
            host.title,
            host.button_titles
                .get(index as usize)
                .copied()
                .unwrap_or(nil),
        )
    };
    let title = rust_string_or_empty(env, title);
    let button = rust_string_or_empty(env, button);
    log!(
        "UIAlertView: {} ({}) with button {}: {:?}",
        prefix,
        title,
        index,
        button
    );
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UIAlertView: UIView

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UIAlertViewHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithTitle:(id)title
                      message:(id)message
                     delegate:(id)delegate
            cancelButtonTitle:(id)cancelButtonTitle
            otherButtonTitles:(id)otherButtonTitles, ...args {

    log!("[(UIAlertView*){:?} initWithTitle:{:?} message:{:?} delegate:{:?} cancelButtonTitle:{:?} otherButtonTitles:{:?}]", this, title, message, delegate, cancelButtonTitle, otherButtonTitles);

    let msg = if message == nil { Cow::from("(nil)") } else { ns_string::to_rust_string(env, message) };
    let title_text = if title == nil { Cow::from("(nil)") } else { ns_string::to_rust_string(env, title) };
    log!("UIAlertView: title: {:?}, message: {:?}", title_text, msg);
    // MHP2G save-analysis: when the game shows a save-load alert (e.g.
    // "游戏存档已损坏"), dump the captured CPU read/write logs so we can
    // recover which beta stream the game used to decrypt the inner layer.
    if crate::save_research::enabled() {
        crate::cpu::dump_mhp2g_write_log();
        // Also snapshot the main save buffers (plaintext region 0x345dae0 and
        // ciphertext staging 0x31561000) at alert time.
        let grab = |addr: u32| -> &[u8] {
            env.mem
                .get_bytes_fallible(crate::mem::Ptr::from_bits(addr), 0x170000)
                .unwrap_or(&[])
        };
        crate::save_research::write("alert_plain_345dae0.bin", grab(0x345dae0));
        crate::save_research::write("alert_cipher_31561000.bin", grab(0x31561000));
        crate::save_research::write("alert_cipher_313f6000.bin", grab(0x313f6000));
        log!("[MHP2G] alert-time buffer snapshot dumped");
    }

    let mut button_titles = Vec::new();
    if cancelButtonTitle != nil {
        retain(env, cancelButtonTitle);
        button_titles.push(cancelButtonTitle);
    }
    if otherButtonTitles != nil {
        retain(env, otherButtonTitles);
        button_titles.push(otherButtonTitles);
        let mut varargs = args.start();
        loop {
            let next_title: id = varargs.next(env);
            if next_title == nil {
                break;
            }
            retain(env, next_title);
            button_titles.push(next_title);
        }
    }

    let this: id = msg_super![env; this init];
    if title != nil {
        retain(env, title);
    }
    if message != nil {
        retain(env, message);
    }
    let host_object = env.objc.borrow_mut::<UIAlertViewHostObject>(this);
    host_object.delegate = delegate;
    host_object.title = title;
    host_object.message = message;
    host_object.button_titles = button_titles;
    host_object.cancel_button_index = if cancelButtonTitle != nil { 0 } else { -1 };
    () = msg![env; this setOpaque:false];
    () = msg![env; this setBackgroundColor:nil];
    this
}

- (())dealloc {
    let (title, message, button_titles) = {
        let mut host = env.objc.borrow_mut::<UIAlertViewHostObject>(this);
        (
            std::mem::take(&mut host.title),
            std::mem::take(&mut host.message),
            std::mem::take(&mut host.button_titles),
        )
    };
    if title != nil {
        release(env, title);
    }
    if message != nil {
        release(env, message);
    }
    for button_title in button_titles {
        release(env, button_title);
    }
    msg_super![env; this dealloc]
}

- (id)delegate {
    env.objc.borrow::<UIAlertViewHostObject>(this).delegate
}
- (())setDelegate:(id)delegate {
    env.objc.borrow_mut::<UIAlertViewHostObject>(this).delegate = delegate;
}

- (id)title {
    env.objc.borrow::<UIAlertViewHostObject>(this).title
}
- (id)message {
    env.objc.borrow::<UIAlertViewHostObject>(this).message
}

- (NSInteger)numberOfButtons {
    env.objc.borrow::<UIAlertViewHostObject>(this).button_titles.len() as NSInteger
}

- (NSInteger)cancelButtonIndex {
    env.objc.borrow::<UIAlertViewHostObject>(this).cancel_button_index
}

- (NSInteger)firstOtherButtonIndex {
    let (button_count, cancel_button_index) = {
        let host = env.objc.borrow::<UIAlertViewHostObject>(this);
        (host.button_titles.len() as NSInteger, host.cancel_button_index)
    };
    let first = if cancel_button_index == 0 { 1 } else { 0 };
    if button_count > first {
        first
    } else {
        -1
    }
}

- (NSInteger)addButtonWithTitle:(id)title {
    let title: id = if title == nil { nil } else { msg![env; title copy] };
    let index = {
        let mut host = env.objc.borrow_mut::<UIAlertViewHostObject>(this);
        host.button_titles.push(title);
        host.button_titles.len() as NSInteger - 1
    };
    if env.objc.borrow::<UIAlertViewHostObject>(this).visible {
        () = msg![env; this setNeedsDisplay];
    }
    index
}

- (id)buttonTitleAtIndex:(NSInteger)index {
    let host = env.objc.borrow::<UIAlertViewHostObject>(this);
    host.button_titles.get(index as usize).copied().unwrap_or(nil)
}

- (bool)isVisible {
    env.objc.borrow::<UIAlertViewHostObject>(this).visible
}

- (())show {
    let button_count = env.objc.borrow::<UIAlertViewHostObject>(this).button_titles.len();
    if button_count == 1 {
        log!("[(UIAlertView*){:?} show]: alert has one button, pressing it", this);
        // The delegate is told asynchronously, like when the user presses it.
        retain(env, this);
        let sel = env.objc.lookup_selector("_PomeHLE_pressOnlyButton").unwrap();
        () = msg![env; this performSelector:sel withObject:nil afterDelay:0.0f64];
        return;
    }
    if button_count == 0 {
        log!("UIAlertView: show called with no buttons, nothing to present");
        return;
    }
    if env.objc.borrow::<UIAlertViewHostObject>(this).visible {
        log!("UIAlertView: show called while already visible");
        return;
    }

    let app: id = msg_class![env; UIApplication sharedApplication];
    let mut window: id = msg![env; app keyWindow];
    if window == nil {
        let windows: id = msg![env; app windows];
        let count: NSUInteger = msg![env; windows count];
        if count > 0 {
            window = msg![env; windows lastObject];
        }
    }
    if window == nil {
        log!("UIAlertView: no window to present in, ignoring show");
        return;
    }

    // Present on the window, on top of everything else (games commonly add
    // their EAGL view directly to the window rather than to the root view
    // controller's view). Pre-iOS 8 landscape controllers are rotated by a
    // transform on the root view, so mirror that transform on the alert to
    // inherit the app's interface orientation.
    let root_vc: id = msg![env; window rootViewController];
    let window_bounds: CGRect = msg![env; window bounds];
    let mut root_transform = CGAffineTransformIdentity;
    if root_vc != nil {
        let root_view: id = msg![env; root_vc view];
        if root_view != nil {
            root_transform = msg![env; root_view transform];
        }
    }
    if root_transform != CGAffineTransformIdentity {
        () = msg![env; this setTransform:root_transform];
        () = msg![env; this setFrame:window_bounds];
    } else {
        () = msg![env; this setFrame:window_bounds];
    }
    env.objc.borrow_mut::<UIAlertViewHostObject>(this).visible = true;
    env.objc.borrow_mut::<UIAlertViewHostObject>(this).dismissing = false;
    () = msg![env; window addSubview:this];
    () = msg![env; this setNeedsDisplay];
    let alert_bounds: CGRect = msg![env; this bounds];
    log!("UIAlertView: showing alert with {} buttons over {:?} (transform {:?})", button_count, alert_bounds, root_transform);
}

- (())dismissWithClickedButtonIndex:(NSInteger)index animated:(bool)_animated {
    dismiss_with_index(env, this, index);
}

- (())_PomeHLE_pressOnlyButton {
    let delegate = env.objc.borrow::<UIAlertViewHostObject>(this).delegate;
    let index: NSInteger = 0;
    if delegate != nil {
        if env.objc.object_has_method_named(&env.mem, delegate, "alertView:clickedButtonAtIndex:") {
            () = msg![env; delegate alertView:this clickedButtonAtIndex:index];
        }
        if env.objc.object_has_method_named(&env.mem, delegate, "alertView:willDismissWithButtonIndex:") {
            () = msg![env; delegate alertView:this willDismissWithButtonIndex:index];
        }
        if env.objc.object_has_method_named(&env.mem, delegate, "alertView:didDismissWithButtonIndex:") {
            () = msg![env; delegate alertView:this didDismissWithButtonIndex:index];
        }
    }
    release(env, this);
}

- (())setAlertViewStyle:(i32)style {
    // The existing implementation only supports the default button alert.
    assert_eq!(style, 0, "Text-entry alert styles are not implemented");
}

- (i32)alertViewStyle { 0 }

// MARK: - Drawing

- (())drawRect:(CGRect)_rect {
    let context = UIGraphicsGetCurrentContext(env);
    let bounds: CGRect = msg![env; this bounds];
    let layout = layout_alert(env, this);
    let (title, message, button_titles) = {
        let host = env.objc.borrow::<UIAlertViewHostObject>(this);
        (host.title, host.message, host.button_titles.clone())
    };

    // Dim the rest of the screen.
    let screen = CGRect {
        origin: CGPoint { x: 0.0, y: 0.0 },
        size: bounds.size,
    };
    CGContextSetRGBFillColor(env, context, 0.0, 0.0, 0.0, 0.45);
    CGContextFillRect(env, context, screen);

    // Alert panel with a dark border.
    let border = CGRect {
        origin: CGPoint { x: layout.panel.origin.x - 2.0, y: layout.panel.origin.y - 2.0 },
        size: CGSize { width: layout.panel.size.width + 4.0, height: layout.panel.size.height + 4.0 },
    };
    CGContextSetRGBFillColor(env, context, 0.12, 0.12, 0.14, 0.96);
    CGContextFillRect(env, context, border);
    CGContextSetRGBFillColor(env, context, 0.86, 0.87, 0.90, 1.0);
    CGContextFillRect(env, context, layout.panel);

    // Button backgrounds and separators.
    let button_area_top = layout.panel.origin.y + layout.panel.size.height
        - if button_titles.len() == 2 {
            ALERT_BUTTON_HEIGHT
        } else {
            button_titles.len() as f32 * ALERT_BUTTON_HEIGHT
        };
    let separator = CGRect {
        origin: CGPoint { x: layout.panel.origin.x, y: button_area_top },
        size: CGSize { width: layout.panel.size.width, height: 1.0 },
    };
    CGContextSetRGBFillColor(env, context, 0.42, 0.44, 0.50, 1.0);
    CGContextFillRect(env, context, separator);

    for (i, button_rect) in layout.buttons.iter().enumerate() {
        let button_bg = CGRect {
            origin: CGPoint { x: button_rect.origin.x + 1.0, y: button_rect.origin.y + 1.0 },
            size: CGSize { width: button_rect.size.width - 2.0, height: button_rect.size.height - 2.0 },
        };
        CGContextSetRGBFillColor(env, context, 0.72, 0.74, 0.80, 1.0);
        CGContextFillRect(env, context, button_bg);
        if i > 0 {
            let x = button_rect.origin.x;
            let line = CGRect {
                origin: CGPoint { x, y: button_rect.origin.y },
                size: CGSize { width: 1.0, height: button_rect.size.height },
            };
            CGContextSetRGBFillColor(env, context, 0.42, 0.44, 0.50, 1.0);
            CGContextFillRect(env, context, line);
        }
    }

    // Text.
    let title_font: id = msg_class![env; UIFont boldSystemFontOfSize:17.0f32];
    let message_font: id = msg_class![env; UIFont systemFontOfSize:14.0f32];
    let button_font: id = msg_class![env; UIFont boldSystemFontOfSize:16.0f32];
    let title_rect = layout.title;
    let message_rect = layout.message;
    if title != nil {
        CGContextSetRGBFillColor(env, context, 0.05, 0.05, 0.08, 1.0);
        let _size: CGSize = msg![env; title drawInRect:title_rect
                                             withFont:title_font
                                        lineBreakMode:UILineBreakModeWordWrap
                                            alignment:UITextAlignmentCenter];
    }
    if message != nil {
        CGContextSetRGBFillColor(env, context, 0.12, 0.12, 0.16, 1.0);
        let _size: CGSize = msg![env; message drawInRect:message_rect
                                               withFont:message_font
                                          lineBreakMode:UILineBreakModeWordWrap
                                              alignment:UITextAlignmentCenter];
    }
    for (i, button_rect) in layout.buttons.iter().enumerate() {
        let Some(&button_title) = button_titles.get(i) else { continue };
        if button_title == nil {
            continue;
        }
        // Center the title vertically within the button.
        let line_height: CGFloat = 19.0;
        let text_rect = CGRect {
            origin: CGPoint {
                x: button_rect.origin.x + 4.0,
                y: button_rect.origin.y + (button_rect.size.height - line_height) / 2.0,
            },
            size: CGSize { width: button_rect.size.width - 8.0, height: line_height },
        };
        CGContextSetRGBFillColor(env, context, 0.05, 0.08, 0.20, 1.0);
        let _size: CGSize = msg![env; button_title drawInRect:text_rect
                                                     withFont:button_font
                                                lineBreakMode:UILineBreakModeWordWrap
                                                    alignment:UITextAlignmentCenter];
    }
}

// MARK: - Touch handling

- (())touchesBegan:(id)_touches withEvent:(id)_event {
    // Swallow the touch so views under the alert don't react.
}

- (())touchesMoved:(id)_touches withEvent:(id)_event {
    // Swallow the touch.
}

- (())touchesCancelled:(id)_touches withEvent:(id)_event {
    // Swallow the touch.
}

- (())touchesEnded:(id)touches withEvent:(id)event {
    let touch: id = msg![env; touches anyObject];
    if touch == nil {
        return;
    }
    let location: CGPoint = msg![env; touch locationInView:this];
    let layout = layout_alert(env, this);
    for (i, rect) in layout.buttons.iter().enumerate() {
        let inside = location.x >= rect.origin.x
            && location.x < rect.origin.x + rect.size.width
            && location.y >= rect.origin.y
            && location.y < rect.origin.y + rect.size.height;
        if inside {
            log!("UIAlertView: touch at {:?} pressed button {}", location, i);
            dismiss_with_index(env, this, i as NSInteger);
            return;
        }
    }
    log!("UIAlertView: touch at {:?} outside buttons, keeping alert", location);
}

@end

};
