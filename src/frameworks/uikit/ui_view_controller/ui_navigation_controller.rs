/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UINavigationController`.

use crate::frameworks::core_graphics::{CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::{ns_array, NSUInteger};
use crate::objc::{
    autorelease, id, impl_HostObject_with_superclass, msg, msg_class, msg_super, nil, objc_classes,
    release, retain, ClassExports, NSZonePtr, SEL,
};
use crate::Environment;

#[derive(Default)]
struct UINavigationControllerHostObject {
    superclass: super::UIViewControllerHostObject,
    /// something implementing UINavigationControllerDelegate
    delegate: id,
    /// Navigation stack of view controllers, non-retaining
    /// (we explicitly retain/release on push/pop messages)
    navigation_stack: Vec<id>,
    /// Retained `UINavigationBar*`
    navigation_bar: id,
    navigation_bar_hidden: bool,
}
impl_HostObject_with_superclass!(UINavigationControllerHostObject);

fn ensure_navigation_bar(env: &mut Environment, this: id) -> id {
    let existing = env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_bar;
    if existing != nil {
        return existing;
    }
    let bar: id = msg_class![env; UINavigationBar new];
    // UIViewAutoresizingFlexibleWidth (1 << 1 = 2)
    () = msg![env; bar setAutoresizingMask:2u32];
    env.objc
        .borrow_mut::<UINavigationControllerHostObject>(this)
        .navigation_bar = bar;
    bar
}

fn layout_navigation_chrome(env: &mut Environment, this: id) {
    let self_view: id = msg![env; this view];
    if self_view == nil {
        return;
    }
    let bounds: CGRect = msg![env; self_view bounds];
    let hidden = env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_bar_hidden;
    let bar = ensure_navigation_bar(env, this);
    () = msg![env; bar setHidden:hidden];

    let bar_h = if hidden {
        0.0
    } else {
        let fitting: CGSize = msg![env; bar sizeThatFits:(bounds.size)];
        fitting.height
    };
    if !hidden {
        let bar_frame = CGRect {
            origin: CGPoint {
                x: bounds.origin.x,
                y: bounds.origin.y,
            },
            size: CGSize {
                width: bounds.size.width,
                height: bar_h,
            },
        };
        () = msg![env; bar setFrame:bar_frame];
        let bar_super: id = msg![env; bar superview];
        if bar_super != self_view {
            () = msg![env; self_view addSubview:bar];
        }
        () = msg![env; self_view bringSubviewToFront:bar];
    }

    let top = env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_stack
        .last()
        .copied()
        .unwrap_or(nil);
    if top != nil && bounds.size.width > 0.0 && bounds.size.height > 0.0 {
        let vc_view: id = msg![env; top view];
        let content_frame = CGRect {
            origin: CGPoint {
                x: bounds.origin.x,
                y: bounds.origin.y + bar_h,
            },
            size: CGSize {
                width: bounds.size.width,
                height: (bounds.size.height - bar_h).max(0.0),
            },
        };
        () = msg![env; vc_view setAutoresizingMask:18u32];
        () = msg![env; vc_view setFrame:content_frame];
    }
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UINavigationController: UIViewController

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UINavigationControllerHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithRootViewController:(id)root_vc { // UIViewController *
    () = msg![env; this pushViewController:root_vc animated:false];
    this
}

- (())viewWillAppear:(bool)animated {
    () = msg_super![env; this viewWillAppear:animated];
    layout_navigation_chrome(env, this);
}

- (())dealloc {
    let (stack, bar) = {
        let host = env.objc.borrow_mut::<UINavigationControllerHostObject>(this);
        (
            std::mem::take(&mut host.navigation_stack),
            std::mem::replace(&mut host.navigation_bar, nil),
        )
    };
    for vc in stack {
        let cur = env.objc.borrow::<super::UIViewControllerHostObject>(vc).navigation_controller;
        if cur == this {
            env.objc.borrow_mut::<super::UIViewControllerHostObject>(vc).navigation_controller = nil;
        }
        release(env, vc);
    }
    release(env, bar);
    msg_super![env; this dealloc]
}

// weak/non-retaining
- (())setDelegate:(id)delegate { // something implementing UINavigationControllerDelegate
    log_dbg!("[(UINavigationController*){:?} setDelegate:{:?}]", this, delegate);
    let host_object = env.objc.borrow_mut::<UINavigationControllerHostObject>(this);
    host_object.delegate = delegate;
}
- (id)delegate {
    env.objc.borrow::<UINavigationControllerHostObject>(this).delegate
}

- (())pushViewController:(id)view_controller // UIViewController *
                animated:(bool)_animated {
    let stack = &mut env.objc.borrow_mut::<UINavigationControllerHostObject>(this).navigation_stack;
    assert!(!stack.contains(&view_controller));
    stack.push(view_controller);
    retain(env, view_controller);
    env.objc
        .borrow_mut::<super::UIViewControllerHostObject>(view_controller)
        .navigation_controller = this;

    let delegate = env.objc.borrow::<UINavigationControllerHostObject>(this).delegate;
    let sel: SEL = env
        .objc
        .register_host_selector(
            "navigationController:willShowViewController:animated:".to_string(),
            &mut env.mem
        );
    let responds: bool = msg![env; delegate respondsToSelector:sel];
    if responds {
        () = msg![env; delegate navigationController:this willShowViewController:view_controller animated:false];
    }
    let self_view: id = msg![env; this view];
    let vc_view: id = msg![env; view_controller view];
    let bar = ensure_navigation_bar(env, this);
    let nav_item: id = msg![env; view_controller navigationItem];
    if nav_item != nil {
        () = msg![env; bar pushNavigationItem:nav_item animated:false];
    }
    () = msg![env; view_controller viewWillAppear:false];
    () = msg![env; self_view addSubview:vc_view];
    layout_navigation_chrome(env, this);
    () = msg![env; view_controller viewDidAppear:false];
    let sel: SEL = env
        .objc
        .register_host_selector(
            "navigationController:didShowViewController:animated:".to_string(),
            &mut env.mem
        );
    let responds: bool = msg![env; delegate respondsToSelector:sel];
    if responds {
        () = msg![env; delegate navigationController:this didShowViewController:view_controller animated:false];
    }
}

- (id)popViewControllerAnimated:(bool)_animated {
    let stack_len = env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_stack
        .len();
    if stack_len <= 1 {
        return nil;
    }
    let popped = env
        .objc
        .borrow_mut::<UINavigationControllerHostObject>(this)
        .navigation_stack
        .pop()
        .unwrap();
    let vc_view: id = msg![env; popped view];
    () = msg![env; popped viewWillDisappear:false];
    () = msg![env; vc_view removeFromSuperview];
    () = msg![env; popped viewDidDisappear:false];
    let cur = env.objc.borrow::<super::UIViewControllerHostObject>(popped).navigation_controller;
    if cur == this {
        env.objc.borrow_mut::<super::UIViewControllerHostObject>(popped).navigation_controller = nil;
    }
    let bar = env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_bar;
    if bar != nil {
        let _: id = msg![env; bar popNavigationItemAnimated:false];
    }
    layout_navigation_chrome(env, this);
    if let Some(&new_top) = env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_stack
        .last()
    {
        () = msg![env; new_top viewWillAppear:false];
        () = msg![env; new_top viewDidAppear:false];
    }
    autorelease(env, popped)
}

- (id)popToRootViewControllerAnimated:(bool)animated {
    let mut popped = Vec::new();
    while env
        .objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_stack
        .len()
        > 1
    {
        let vc: id = msg![env; this popViewControllerAnimated:animated];
        if vc == nil {
            break;
        }
        retain(env, vc);
        popped.push(vc);
    }
    let arr = ns_array::from_vec(env, popped);
    autorelease(env, arr)
}

- (id)topViewController {
    if let Some(top_vc) = env.objc.borrow::<UINavigationControllerHostObject>(this).navigation_stack.last() {
        *top_vc
    } else {
        nil
    }
}

- (id)viewControllers {
    let vcs = env.objc.borrow::<UINavigationControllerHostObject>(this).navigation_stack.to_vec();
    for vc in &vcs {
        retain(env, *vc);
    }
    let res = ns_array::from_vec(env, vcs);
    autorelease(env, res)
}
- (())setViewControllers:(id)controllers { // NSArray *
    msg![env; this setViewControllers:controllers animated:false]
}

- (())setViewControllers:(id)controllers // NSArray *
                animated:(bool)animated {
    assert!(!animated);

    // Clean existing view controllers
    let mut stack = std::mem::take(&mut env.objc.borrow_mut::<UINavigationControllerHostObject>(this).navigation_stack);
    for controller in stack.drain(..) {
        let vc_view = env.objc.borrow::<super::UIViewControllerHostObject>(controller).view;
        () = msg![env; vc_view removeFromSuperview];
        let cur = env.objc.borrow::<super::UIViewControllerHostObject>(controller).navigation_controller;
        if cur == this {
            env.objc.borrow_mut::<super::UIViewControllerHostObject>(controller).navigation_controller = nil;
        }
        release(env, controller);
    }
    let bar = ensure_navigation_bar(env, this);
    let empty_arr = ns_array::from_vec(env, Vec::new());
    () = msg![env; bar setItems:empty_arr];
    release(env, empty_arr);

    let mut tmp_stack: Vec<id> = Vec::new();
    let count: NSUInteger = msg![env; controllers count];
    if count == 0 {
        return;
    }
    for i in 0..(count - 1) {
        let next: id = msg![env; controllers objectAtIndex:i];
        retain(env, next);
        env.objc
            .borrow_mut::<super::UIViewControllerHostObject>(next)
            .navigation_controller = this;
        let nav_item: id = msg![env; next navigationItem];
        if nav_item != nil {
            () = msg![env; bar pushNavigationItem:nav_item animated:false];
        }
        tmp_stack.push(next);
    }
    env.objc.borrow_mut::<UINavigationControllerHostObject>(this).navigation_stack = tmp_stack;

    let last_vc: id = msg![env; controllers objectAtIndex:(count - 1)];
    () = msg![env; this pushViewController:last_vc animated:animated];
}

- (id)navigationBar {
    ensure_navigation_bar(env, this)
}

- (bool)isNavigationBarHidden {
    env.objc
        .borrow::<UINavigationControllerHostObject>(this)
        .navigation_bar_hidden
}
- (())setNavigationBarHidden:(bool)hidden {
    () = msg![env; this setNavigationBarHidden:hidden animated:false];
}
- (())setNavigationBarHidden:(bool)hidden animated:(bool)_animated {
    env.objc
        .borrow_mut::<UINavigationControllerHostObject>(this)
        .navigation_bar_hidden = hidden;
    layout_navigation_chrome(env, this);
}

@end

};
