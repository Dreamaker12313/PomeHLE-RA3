/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIImagePickerController`

use crate::dyld::{export_c_func, FunctionExports};
use crate::frameworks::foundation::ns_string::to_rust_string;
use crate::frameworks::foundation::NSInteger;
use crate::objc::{
    id, impl_HostObject_with_superclass, msg, msg_super, nil, objc_classes, ClassExports,
    NSZonePtr, SEL,
};
use crate::Environment;

type UIImagePickerControllerSourceType = NSInteger;

#[derive(Default)]
struct UIImagePickerControllerHostObject {
    superclass: super::ui_view_controller::UIViewControllerHostObject,
    delegate: id, // weak
    source_type: UIImagePickerControllerSourceType,
    allows_editing: bool,
}
impl_HostObject_with_superclass!(UIImagePickerControllerHostObject);

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

// TODO: should extend UINavigationController, which extends
//       UIViewController.
@implementation UIImagePickerController: UIViewController

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::<UIImagePickerControllerHostObject>::default();
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (bool)isSourceTypeAvailable:(UIImagePickerControllerSourceType)_type {
    // For now, simply claim no sources are available.
    // TODO: support some sources.
    false
}

- (id)delegate {
    env.objc.borrow::<UIImagePickerControllerHostObject>(this).delegate
}
- (())setDelegate:(id)delegate {
    env.objc.borrow_mut::<UIImagePickerControllerHostObject>(this).delegate = delegate;
}

- (UIImagePickerControllerSourceType)sourceType {
    env.objc.borrow::<UIImagePickerControllerHostObject>(this).source_type
}
- (())setSourceType:(UIImagePickerControllerSourceType)source_type {
    env.objc.borrow_mut::<UIImagePickerControllerHostObject>(this).source_type = source_type;
}

- (bool)allowsEditing {
    env.objc.borrow::<UIImagePickerControllerHostObject>(this).allows_editing
}
- (())setAllowsEditing:(bool)allows {
    env.objc.borrow_mut::<UIImagePickerControllerHostObject>(this).allows_editing = allows;
}
- (bool)allowsImageEditing {
    msg![env; this allowsEditing]
}
- (())setAllowsImageEditing:(bool)allows {
    () = msg![env; this setAllowsEditing:allows];
}

- (())viewDidAppear:(bool)animated {
    () = msg_super![env; this viewDidAppear:animated];
    // PomeHLE has no system photo picker UI yet; cancel cleanly instead of
    // leaving a transparent full-screen modal view trapping all touches.
    log!(
        "UIImagePickerController {:?} presented without a photo library backend; cancelling cleanly.",
        this
    );
    let delegate = env.objc.borrow::<UIImagePickerControllerHostObject>(this).delegate;
    if delegate != nil {
        let sel: SEL = env
            .objc
            .register_host_selector("imagePickerControllerDidCancel:".to_string(), &mut env.mem);
        if msg![env; delegate respondsToSelector:sel] {
            () = msg![env; delegate imagePickerControllerDidCancel:this];
        }
    }
    let presenter: id = msg![env; this presentingViewController];
    if presenter != nil {
        () = msg![env; this dismissModalViewControllerAnimated:false];
    }
}

@end

};

/// `UIVideoAtPathIsCompatibleWithSavedPhotosAlbum(NSString*)` — Apple's API
/// to ask whether a movie file can be saved to the Camera Roll. PomeHLE
/// has no Photos library, so the honest answer is "no". Returning `false`
/// also matches the documented behaviour for files with unsupported
/// codecs/containers.
fn UIVideoAtPathIsCompatibleWithSavedPhotosAlbum(env: &mut Environment, video_path: id) -> bool {
    let path_str = if video_path == nil {
        "(nil)".to_string()
    } else {
        to_rust_string(env, video_path).into_owned()
    };
    log!(
        "UIVideoAtPathIsCompatibleWithSavedPhotosAlbum({:?}): stubbed, returning false",
        path_str
    );
    false
}

/// `UISaveVideoAtPathToSavedPhotosAlbum(NSString*, id, SEL, void*)` — Apple's
/// API to copy a movie to the Camera Roll. PomeHLE has no Photos library
/// so we simply log and do nothing; the optional completion selector is
/// not invoked because the documented contract on real iOS is that the
/// callback signals "saved", not "ignored", and we'd rather have a quiet
/// no-op than spoof a false success.
fn UISaveVideoAtPathToSavedPhotosAlbum(
    env: &mut Environment,
    video_path: id,
    _completion_target: id,
    _completion_selector: crate::objc::SEL,
    _context_info: crate::mem::MutVoidPtr,
) {
    let path_str = if video_path == nil {
        "(nil)".to_string()
    } else {
        to_rust_string(env, video_path).into_owned()
    };
    log!(
        "UISaveVideoAtPathToSavedPhotosAlbum({:?}): stubbed (no Photos library in PomeHLE)",
        path_str
    );
}

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(UIVideoAtPathIsCompatibleWithSavedPhotosAlbum(_)),
    export_c_func!(UISaveVideoAtPathToSavedPhotosAlbum(_, _, _, _)),
];
