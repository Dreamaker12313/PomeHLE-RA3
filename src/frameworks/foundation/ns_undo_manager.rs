use crate::frameworks::foundation::NSUInteger;
use crate::msg;
use crate::objc::{id, nil, SEL};
use crate::objc_classes;
use std::collections::HashMap;

pub struct UndoAction {
    #[allow(dead_code)]
    pub target: id,
    #[allow(dead_code)]
    pub selector: SEL,
    #[allow(dead_code)]
    pub object: id,
}

#[derive(Default)]
pub struct State {
    pub stacks: HashMap<id, Vec<UndoAction>>,
    pub redo_stacks: HashMap<id, Vec<UndoAction>>,
    pub levels_of_undo: HashMap<id, NSUInteger>,
}

pub const CLASSES: crate::objc::ClassExports = objc_classes! {
    (env, this, _cmd);

    @implementation NSUndoManager : NSObject

    - (id) init {
        env.framework_state.foundation.ns_undo_manager.stacks.insert(this, Vec::new());
        env.framework_state.foundation.ns_undo_manager.redo_stacks.insert(this, Vec::new());
        this
    }

    - (()) dealloc {
        env.framework_state.foundation.ns_undo_manager.stacks.remove(&this);
        env.framework_state.foundation.ns_undo_manager.redo_stacks.remove(&this);
    }

    - (()) registerUndoWithTarget:(id)target selector:(SEL)selector object:(id)anObject {
        if let Some(stack) = env.framework_state.foundation.ns_undo_manager.stacks.get_mut(&this) {
            stack.push(UndoAction { target, selector, object: anObject });
            if let Some(redo) = env.framework_state.foundation.ns_undo_manager.redo_stacks.get_mut(&this) {
                redo.clear();
            }
        }
    }

    - (()) removeAllActions {
        if let Some(stack) = env.framework_state.foundation.ns_undo_manager.stacks.get_mut(&this) {
            stack.clear();
        }
        if let Some(redo) = env.framework_state.foundation.ns_undo_manager.redo_stacks.get_mut(&this) {
            redo.clear();
        }
    }

    - (()) removeAllActionsWithTarget:(id)_target {
        () = msg![env; this removeAllActions];
    }

    - (id) prepareWithInvocationTarget:(id)_target {
        // NSInvocation-based undo recording is not implemented. Returning
        // nil makes the subsequent message to the prepared target a harmless
        // no-op, matching the existing undo/redo stubs.
        nil
    }

    - (()) disableUndoRegistration {}
    - (()) enableUndoRegistration {}

    - (bool) canUndo {
        env.framework_state.foundation.ns_undo_manager.stacks.get(&this).is_some_and(|s| !s.is_empty())
    }

    - (bool) canRedo {
        env.framework_state.foundation.ns_undo_manager.redo_stacks.get(&this).is_some_and(|s| !s.is_empty())
    }

    - (()) undo {
        if let Some(stack) = env.framework_state.foundation.ns_undo_manager.stacks.get_mut(&this) {
            if let Some(action) = stack.pop() {
                if let Some(redo) = env.framework_state.foundation.ns_undo_manager.redo_stacks.get_mut(&this) {
                    redo.push(action);
                }
                println!("NSUndoManager: Вызван метод undo! (Гостевой вызов пропущен)");
            }
        }
    }

    - (()) redo {
        if let Some(redo) = env.framework_state.foundation.ns_undo_manager.redo_stacks.get_mut(&this) {
            if let Some(action) = redo.pop() {
                if let Some(stack) = env.framework_state.foundation.ns_undo_manager.stacks.get_mut(&this) {
                    stack.push(action);
                }
                println!("NSUndoManager: Вызван метод redo! (Гостевой вызов пропущен)");
            }
        }
    }

    - (bool) isUndoing { false }
    - (bool) isRedoing { false }
    - (i32) groupingLevel { 0 }
    - (()) beginUndoGrouping {}
    - (()) endUndoGrouping {}
    - (()) setActionName:(id)_name {}
    - (()) setLevelsOfUndo:(NSUInteger)levels {
        env.framework_state.foundation.ns_undo_manager.levels_of_undo.insert(this, levels);
    }
    - (NSUInteger) levelsOfUndo {
        env.framework_state.foundation.ns_undo_manager.levels_of_undo.get(&this).copied().unwrap_or(0)
    }
    - (id) undoActionName { nil }
    - (id) redoActionName { nil }

    @end
};
