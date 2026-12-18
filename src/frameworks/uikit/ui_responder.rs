/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `UIResponder`.

use crate::objc::{id, msg, msg_class, nil, objc_classes, ClassExports};

#[derive(Default)]
pub struct State {
    pub(crate) first_responder: id,
    pub(crate) undo_managers: std::collections::HashMap<id, id>,
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation UIResponder: NSObject

// TODO: real responder implementation etc

// The default implementation of these methods forward the message
// up the responder chain

- (())touchesBegan:(id)touches // NSSet* of UITouch*
         withEvent:(id)event { // UIEvent*
    log_dbg!(
        "[{:?} touchesBegan:{:?} withEvent:{:?}] (probably unhandled)",
        this,
        touches,
        event,
    );
    let next_responder: id = msg![env; this nextResponder];
    if next_responder != nil {
        () = msg![env; next_responder touchesBegan:touches withEvent:event];
    }
}

- (())touchesMoved:(id)touches // NSSet* of UITouch*
         withEvent:(id)event { // UIEvent*
    log_dbg!(
        "[{:?} touchesMoved:{:?} withEvent:{:?}] (probably unhandled)",
        this,
        touches,
        event,
    );
    let next_responder: id = msg![env; this nextResponder];
    if next_responder != nil {
        () = msg![env; next_responder touchesMoved:touches withEvent:event];
    }
}

- (())touchesEnded:(id)touches // NSSet* of UITouch*
         withEvent:(id)event { // UIEvent*
    log_dbg!(
        "[{:?} touchesEnded:{:?} withEvent:{:?}] (probably unhandled)",
        this,
        touches,
        event,
    );
    let next_responder: id = msg![env; this nextResponder];
    if next_responder != nil {
        () = msg![env; next_responder touchesEnded:touches withEvent:event];
    }
}

- (id)nextResponder {
    nil
}

- (bool)isFirstResponder {
    false
}
- (bool)canBecomeFirstResponder {
    false
}
- (bool)becomeFirstResponder {
    // TODO
    false
}
- (bool)canResignFirstResponder {
    true
}
- (bool)resignFirstResponder {
    // TODO
    true
}

- (id)undoManager {
    let existing = env.framework_state.uikit.ui_responder.undo_managers.get(&this).copied().unwrap_or(nil);
    if existing != nil {
        return existing;
    }
    let next_responder: id = msg![env; this nextResponder];
    let mut manager: id = nil;
    if next_responder != nil {
        let sel = env.objc.register_host_selector("undoManager".to_string(), &mut env.mem);
        let responds: bool = msg![env; next_responder respondsToSelector:sel];
        if responds {
            manager = msg![env; next_responder undoManager];
        }
    }
    if manager == nil {
        let new_manager: id = msg_class![env; NSUndoManager alloc];
        manager = msg![env; new_manager init];
    }
    env.framework_state.uikit.ui_responder.undo_managers.insert(this, manager);
    manager
}

@end

};
