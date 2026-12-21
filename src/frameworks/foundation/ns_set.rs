/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The `NSSet` class cluster, including `NSMutableSet` and `NSCountedSet`.

use super::ns_array;
use super::ns_dictionary::DictionaryHostObject;
use super::ns_enumerator::{fast_enumeration_helper, NSFastEnumerationState};
use super::NSUInteger;
use crate::abi::{CallFromHost, DotDotDot};
use crate::environment::Environment;
use crate::mem::{ConstPtr, MutPtr};
use crate::objc::{
    autorelease, id, msg, msg_class, nil, objc_classes, release, retain, ClassExports, HostObject,
    NSZonePtr, SEL,
};

/// Belongs to _PomeHLE_NSSet
#[derive(Debug, Default)]
struct SetHostObject {
    dict: DictionaryHostObject,
}
impl HostObject for SetHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

// NSSet is an abstract class. A subclass must provide:
// - (NSUInteger)count;
// - (id)member:(id)object;
// - (NSEnumerator*)objectEnumerator;
// We can pick whichever subclass we want for the various alloc methods.
// For the time being, that will always be _PomeHLE_NSSet.
@implementation NSSet: NSObject

+ (id)allocWithZone:(NSZonePtr)zone {
    // NSSet might be subclassed by something which needs allocWithZone:
    // to have the normal behaviour. Unimplemented: call superclass alloc then.
    assert!(this == env.objc.get_known_class("NSSet", &mut env.mem));
    msg_class![env; _PomeHLE_NSSet allocWithZone:zone]
}

+ (id)set {
    let set: id = msg![env; this new];
    autorelease(env, set)
}

+ (id)setWithArray:(id)array { // NSArray *
    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithArray:array];
    autorelease(env, new)
}

+ (id)setWithSet:(id)set { // NSSet *
    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithSet:set];
    autorelease(env, new)
}

+ (id)setWithObject:(id)object {
    assert!(object != nil);
    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithObject:object];
    autorelease(env, new)
}

+ (id)setWithObjects:(ConstPtr<id>)objects count:(NSUInteger)count {
    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithObjects:objects count:count];
    autorelease(env, new)
}

+ (id)setWithObjects:(id)first_obj, ...args {
    assert!(this == env.objc.get_known_class("NSSet", &mut env.mem));
    let new: id = msg![env; this alloc];
    env.objc.borrow_mut::<SetHostObject>(new).dict = set_from_objects(env, first_obj, args);
    autorelease(env, new)
}

// NSCopying implementation
- (id)copyWithZone:(NSZonePtr)_zone {
    retain(env, this)
}

// NSMutableCopying implementation
- (id)mutableCopyWithZone:(NSZonePtr)_zone {
    let array: id = msg![env; this allObjects];
    let new: id = msg_class![env; NSMutableSet alloc];
    msg![env; new initWithArray:array]
}

- (bool)containsObject:(id)object {
    let enumerator: id = msg![env; this objectEnumerator];
    loop {
        let next: id = msg![env; enumerator nextObject];
        if next == nil {
            return false;
        }
        if msg![env; next isEqual:object] {
            return true;
        }
    }
}

- (())makeObjectsPerformSelector:(SEL)selector {
    let snapshot: id = msg![env; this allObjects];
    msg![env; snapshot makeObjectsPerformSelector:selector]
}

- (())enumerateObjectsUsingBlock:(id)block {
    () = msg![env; this enumerateObjectsWithOptions:0u32 usingBlock:block];
}

- (())enumerateObjectsWithOptions:(NSUInteger)_options usingBlock:(id)block {
    if block == nil {
        return;
    }
    retain(env, this);
    let snapshot: id = msg![env; this allObjects];
    let count: NSUInteger = msg![env; snapshot count];
    let invoke = crate::libc::dispatch::block_invoke_function(env, block.cast_const().cast());
    let stop: MutPtr<bool> = env.mem.alloc_and_write(false);
    for i in 0..count {
        let object: id = msg![env; snapshot objectAtIndex:i];
        let () = invoke.call_from_host(env, (block, object, stop));
        if env.mem.read(stop) {
            break;
        }
    }
    env.mem.free(stop.cast());
    release(env, this);
}

- (id)objectsPassingTest:(id)predicate {
    msg![env; this objectsWithOptions:0u32 passingTest:predicate]
}

- (id)objectsWithOptions:(NSUInteger)_options passingTest:(id)predicate {
    let result: id = msg_class![env; NSMutableSet set];
    if predicate == nil {
        return result;
    }
    retain(env, this);
    let snapshot: id = msg![env; this allObjects];
    let count: NSUInteger = msg![env; snapshot count];
    let invoke = crate::libc::dispatch::block_invoke_function(env, predicate.cast_const().cast());
    let stop: MutPtr<bool> = env.mem.alloc_and_write(false);
    for i in 0..count {
        let object: id = msg![env; snapshot objectAtIndex:i];
        let matched: bool = invoke.call_from_host(env, (predicate, object, stop));
        if matched {
            () = msg![env; result addObject:object];
        }
        if env.mem.read(stop) {
            break;
        }
    }
    env.mem.free(stop.cast());
    release(env, this);
    result
}

@end

// NSMutableSet is an abstract class. A subclass must provide everything
// NSSet provides, plus:
// - (void)addObject:(id)object;
// - (void)removeObject:(id)object;
// Note that it inherits from NSSet, so we must ensure we override any default
// methods that would be inappropriate for mutability.
@implementation NSMutableSet: NSSet

+ (id)allocWithZone:(NSZonePtr)zone {
    // NSSet might be subclassed by something which needs allocWithZone:
    // to have the normal behaviour. Unimplemented: call superclass alloc then.
    assert!(this == env.objc.get_known_class("NSMutableSet", &mut env.mem));
    msg_class![env; _PomeHLE_NSMutableSet allocWithZone:zone]
}

+ (id)setWithObjects:(id)first_obj, ...args {
    assert!(this == env.objc.get_known_class("NSMutableSet", &mut env.mem));
    let new: id = msg![env; this alloc];
    env.objc.borrow_mut::<SetHostObject>(new).dict = set_from_objects(env, first_obj, args);
    autorelease(env, new)
}

+ (id)setWithCapacity:(NSUInteger)capacity {
    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithCapacity:capacity];
    autorelease(env, new)
}

// NSCopying implementation
- (id)copyWithZone:(NSZonePtr)_zone {
    let array: id = msg![env; this allObjects];
    let new: id = msg_class![env; NSSet alloc];
    msg![env; new initWithArray:array]
}

@end

// Our private subclass that is the single implementation of NSSet for the
// time being.
@implementation _PomeHLE_NSSet: NSSet

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(SetHostObject {
        dict: Default::default(),
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithObject:(id)object {
    let null: id = msg_class![env; NSNull null];

    let mut dict = <DictionaryHostObject as Default>::default();
    dict.insert(env, object, null, /* copy_key: */ false);

    env.objc.borrow_mut::<SetHostObject>(this).dict = dict;

    this
}

- (id)initWithObjects:(id)first_obj, ...args {
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_objects(env, first_obj, args);
    this
}

- (id)initWithArray:(id)array {
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_array(env, array);
    this
}

- (id)initWithSet:(id)set { // NSSet *
    if set == nil {
        env.objc.borrow_mut::<SetHostObject>(this).dict = Default::default();
        return this;
    }
    let array: id = msg![env; set allObjects];
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_array(env, array);
    this
}

- (id)initWithObjects:(ConstPtr<id>)objects count:(NSUInteger)count {
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_c_array(env, objects, count);
    this
}

- (())dealloc {
    std::mem::take(&mut env.objc.borrow_mut::<SetHostObject>(this).dict).release(env);
    env.objc.dealloc_object(this, &mut env.mem)
}

// TODO: more init methods, etc

// TODO: accessors
- (NSUInteger)count {
    env.objc.borrow_mut::<SetHostObject>(this).dict.count
}

- (id)anyObject {
    let object_or_none = env.objc.borrow_mut::<SetHostObject>(this).dict.iter_keys().next();
    match object_or_none {
        Some(object) => object,
        None => nil
    }
}

- (id)allObjects {
    let objects: Vec<_> = env.objc.borrow::<SetHostObject>(this).dict.iter_keys().collect();
    for &object in &objects {
        retain(env, object);
    }
    let array = ns_array::from_vec(env, objects);
    autorelease(env, array)
}

- (id)objectEnumerator { // NSEnumerator*
    let array: id = msg![env; this allObjects];
    msg![env; array objectEnumerator]
}

// NSFastEnumeration implementation
- (NSUInteger)countByEnumeratingWithState:(MutPtr<NSFastEnumerationState>)state
                                  objects:(MutPtr<id>)stackbuf
                                    count:(NSUInteger)len {
    // We assume that order in which objects are reported is consistent
    // between calls!
    let objects: id = msg![env; this allObjects];
    let count: NSUInteger = msg![env; objects count];
    fast_enumeration_helper(env, this, |env, idx| {
        if idx < count {
            msg![env; objects objectAtIndex:idx]
        } else {
            nil
        }
    }, state, stackbuf, len)
}

@end

// Our private subclass that is the single implementation of NSMutableSet for
// the time being.
@implementation _PomeHLE_NSMutableSet: NSMutableSet

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(SetHostObject {
        dict: Default::default(),
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithObject:(id)object {
    let null: id = msg_class![env; NSNull null];

    let mut dict = <DictionaryHostObject as Default>::default();
    dict.insert(env, object, null, /* copy_key: */ false);

    env.objc.borrow_mut::<SetHostObject>(this).dict = dict;

    this
}

- (id)initWithObjects:(id)first_obj, ...args {
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_objects(env, first_obj, args);
    this
}

- (id)initWithArray:(id)array {
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_array(env, array);
    this
}

- (id)initWithSet:(id)set { // NSSet *
    if set == nil {
        env.objc.borrow_mut::<SetHostObject>(this).dict = Default::default();
        return this;
    }
    let array: id = msg![env; set allObjects];
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_array(env, array);
    this
}

- (id)initWithObjects:(ConstPtr<id>)objects count:(NSUInteger)count {
    env.objc.borrow_mut::<SetHostObject>(this).dict = set_from_c_array(env, objects, count);
    this
}

- (id)initWithCapacity:(NSUInteger)_capacity {
    // TODO: capacity
    msg![env; this init]
}

- (())dealloc {
    std::mem::take(&mut env.objc.borrow_mut::<SetHostObject>(this).dict).release(env);
    env.objc.dealloc_object(this, &mut env.mem)
}

// TODO: init methods etc

- (NSUInteger)count {
    env.objc.borrow_mut::<SetHostObject>(this).dict.count
}

- (id)anyObject {
    let object_or_none = env.objc.borrow_mut::<SetHostObject>(this).dict.iter_keys().next();
    match object_or_none {
        Some(object) => object,
        None => nil
    }
}

- (id)allObjects {
    let objects: Vec<_> = env.objc.borrow::<SetHostObject>(this).dict.iter_keys().collect();
    for &object in &objects {
        retain(env, object);
    }
    let array = ns_array::from_vec(env, objects);
    autorelease(env, array)
}

- (id)objectEnumerator { // NSEnumerator*
    let array: id = msg![env; this allObjects];
    msg![env; array objectEnumerator]
}

// NSFastEnumeration implementation
- (NSUInteger)countByEnumeratingWithState:(MutPtr<NSFastEnumerationState>)state
                                  objects:(MutPtr<id>)stackbuf
                                    count:(NSUInteger)len {
    // TODO: check that set wasn't mutated!
    // We assume that order in which objects are reported is consistent
    // between calls!
    let objects: id = msg![env; this allObjects];
    let count: NSUInteger = msg![env; objects count];
    fast_enumeration_helper(env, this, |env, idx| {
        if idx < count {
            msg![env; objects objectAtIndex:idx]
        } else {
            nil
        }
    }, state, stackbuf, len)
}

// TODO: more mutation methods

- (())addObject:(id)object {
    if object == nil {
        return;
    }
    let null: id = msg_class![env; NSNull null];
    let mut host_obj: SetHostObject = std::mem::take(env.objc.borrow_mut(this));
    host_obj.dict.insert(env, object, null, /* copy_key: */ false);
    *env.objc.borrow_mut(this) = host_obj;
}

- (())removeObject:(id)object {
    let mut host_obj: SetHostObject = std::mem::take(env.objc.borrow_mut(this));
    host_obj.dict.remove(env, object);
    *env.objc.borrow_mut(this) = host_obj;
}

- (())removeAllObjects {
    let mut old_host_obj = std::mem::replace(
        env.objc.borrow_mut(this),
        SetHostObject {
            dict: Default::default(),
        },
    );
    old_host_obj.dict.release(env);
}

- (())unionSet:(id)other { // NSSet *
    let enumerator: id = msg![env; other objectEnumerator];
    loop {
        let next: id = msg![env; enumerator nextObject];
        if next == nil {
            break;
        }
        () = msg![env; this addObject:next];
    }
}

- (())minusSet:(id)other { // NSSet *
    if other == nil {
        return;
    }
    let enumerator: id = msg![env; other objectEnumerator];
    loop {
        let next: id = msg![env; enumerator nextObject];
        if next == nil {
            break;
        }
        () = msg![env; this removeObject:next];
    }
}

- (())intersectSet:(id)other { // NSSet *
    if other == nil {
        () = msg![env; this removeAllObjects];
        return;
    }
    let all: id = msg![env; this allObjects];
    let count: NSUInteger = msg![env; all count];
    for i in 0..count {
        let obj: id = msg![env; all objectAtIndex:i];
        let contains: bool = msg![env; other containsObject:obj];
        if !contains {
            () = msg![env; this removeObject:obj];
        }
    }
}

@end

// NSCountedSet is a class cluster whose members carry a reference count.
// We back it with the same SetHostObject dictionary used by NSSet, but with
// NSNumber values holding each object's multiplicity.
@implementation NSCountedSet: NSMutableSet

+ (id)allocWithZone:(NSZonePtr)zone {
    assert!(this == env.objc.get_known_class("NSCountedSet", &mut env.mem));
    msg_class![env; _PomeHLE_NSCountedSet allocWithZone:zone]
}

+ (id)setWithObjects:(id)first_obj, ...args {
    let new: id = msg![env; this alloc];
    env.objc.borrow_mut::<SetHostObject>(new).dict = counted_set_from_objects(env, first_obj, args);
    autorelease(env, new)
}

@end

@implementation _PomeHLE_NSCountedSet: NSCountedSet

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(SetHostObject {
        dict: Default::default(),
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithCapacity:(NSUInteger)_capacity {
    this
}

- (id)initWithObject:(id)object {
    let mut dict = <DictionaryHostObject as Default>::default();
    if object != nil {
        counted_set_add_object(env, &mut dict, object);
    }
    env.objc.borrow_mut::<SetHostObject>(this).dict = dict;
    this
}

- (id)initWithArray:(id)array {
    env.objc.borrow_mut::<SetHostObject>(this).dict = counted_set_from_array(env, array);
    this
}

- (id)initWithSet:(id)set {
    if set == nil {
        env.objc.borrow_mut::<SetHostObject>(this).dict = Default::default();
        return this;
    }
    let array: id = msg![env; set allObjects];
    let mut dict = <DictionaryHostObject as Default>::default();
    let count: NSUInteger = msg![env; array count];
    for i in 0..count {
        let object: id = msg![env; array objectAtIndex:i];
        let counted_class = env.objc.get_known_class("NSCountedSet", &mut env.mem);
        let is_counted: bool = msg![env; set isKindOfClass:counted_class];
        let multiplicity: NSUInteger = if is_counted {
            msg![env; set countForObject:object]
        } else {
            1
        };
        if multiplicity > 0 {
            let number: id = msg_class![env; NSNumber numberWithUnsignedInteger:multiplicity];
            dict.insert(env, object, number, false);
        }
    }
    env.objc.borrow_mut::<SetHostObject>(this).dict = dict;
    this
}

- (id)initWithObjects:(ConstPtr<id>)objects count:(NSUInteger)count {
    let mut dict = <DictionaryHostObject as Default>::default();
    for i in 0..count {
        let object: id = env.mem.read(objects + i);
        if object != nil {
            counted_set_add_object(env, &mut dict, object);
        }
    }
    env.objc.borrow_mut::<SetHostObject>(this).dict = dict;
    this
}

- (id)initWithObjects:(id)first_obj, ...args {
    env.objc.borrow_mut::<SetHostObject>(this).dict = counted_set_from_objects(env, first_obj, args);
    this
}

- (())dealloc {
    std::mem::take(&mut env.objc.borrow_mut::<SetHostObject>(this).dict).release(env);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (NSUInteger)count {
    env.objc.borrow::<SetHostObject>(this).dict.count
}

- (NSUInteger)countForObject:(id)object {
    let mut host_obj: SetHostObject = std::mem::take(env.objc.borrow_mut(this));
    let value: id = host_obj.dict.lookup(env, object);
    let count: NSUInteger = if value == nil {
        0
    } else {
        msg![env; value unsignedIntegerValue]
    };
    *env.objc.borrow_mut(this) = host_obj;
    count
}

- (id)member:(id)object {
    let keys: Vec<id> = env.objc.borrow::<SetHostObject>(this).dict.iter_keys().collect();
    for key in keys {
        if key == object || msg![env; key isEqual:object] {
            return key;
        }
    }
    nil
}

- (bool)containsObject:(id)object {
    let member: id = msg![env; this member:object];
    member != nil
}

- (id)allObjects {
    let objects: Vec<_> = env.objc.borrow::<SetHostObject>(this).dict.iter_keys().collect();
    for &object in &objects {
        retain(env, object);
    }
    let array = ns_array::from_vec(env, objects);
    autorelease(env, array)
}

- (id)objectEnumerator {
    let array: id = msg![env; this allObjects];
    msg![env; array objectEnumerator]
}

- (())addObject:(id)object {
    if object == nil {
        return;
    }
    let mut host_obj: SetHostObject = std::mem::take(env.objc.borrow_mut(this));
    counted_set_add_object(env, &mut host_obj.dict, object);
    *env.objc.borrow_mut(this) = host_obj;
}

- (())removeObject:(id)object {
    if object == nil {
        return;
    }
    let mut host_obj: SetHostObject = std::mem::take(env.objc.borrow_mut(this));
    let value: id = host_obj.dict.lookup(env, object);
    if value != nil {
        let count: NSUInteger = msg![env; value unsignedIntegerValue];
        if count <= 1 {
            host_obj.dict.remove(env, object);
        } else {
            let new_count: NSUInteger = count - 1;
            let number: id = msg_class![env; NSNumber numberWithUnsignedInteger:new_count];
            host_obj.dict.insert(env, object, number, false);
        }
    }
    *env.objc.borrow_mut(this) = host_obj;
}

- (())removeAllObjects {
    let mut old_host_obj = std::mem::replace(
        env.objc.borrow_mut(this),
        SetHostObject { dict: Default::default() },
    );
    old_host_obj.dict.release(env);
}

- (id)copyWithZone:(NSZonePtr)_zone {
    let new: id = msg_class![env; NSCountedSet alloc];
    let all: id = msg![env; this allObjects];
    let count: NSUInteger = msg![env; all count];
    let mut dict = <DictionaryHostObject as Default>::default();
    for i in 0..count {
        let object: id = msg![env; all objectAtIndex:i];
        let multiplicity: NSUInteger = msg![env; this countForObject:object];
        if multiplicity > 0 {
            let number: id = msg_class![env; NSNumber numberWithUnsignedInteger:multiplicity];
            dict.insert(env, object, number, false);
        }
    }
    env.objc.borrow_mut::<SetHostObject>(new).dict = dict;
    new
}

- (id)mutableCopyWithZone:(NSZonePtr)zone {
    msg![env; this copyWithZone:zone]
}

@end

};

/// Helper method shared between `initWithObjects:` of `_PomeHLE_NSSet` and
/// `_PomeHLE_NSMutableSet`
fn set_from_objects(env: &mut Environment, first_obj: id, args: DotDotDot) -> DictionaryHostObject {
    let null: id = msg_class![env; NSNull null];

    let mut dict = <DictionaryHostObject as Default>::default();
    dict.insert(env, first_obj, null, /* copy_key: */ false);
    let mut varargs = args.start();
    loop {
        let next_arg: id = varargs.next(env);
        if next_arg == nil {
            break;
        }
        dict.insert(env, next_arg, null, /* copy_key: */ false);
    }
    dict
}

/// Helper method shared between `initWithObjects:count:` of `_PomeHLE_NSSet`
/// and `_PomeHLE_NSMutableSet`
fn set_from_c_array(
    env: &mut Environment,
    objects: ConstPtr<id>,
    count: NSUInteger,
) -> DictionaryHostObject {
    let null: id = msg_class![env; NSNull null];

    let mut dict = <DictionaryHostObject as Default>::default();
    for i in 0..count {
        let object: id = env.mem.read(objects + i);
        dict.insert(env, object, null, /* copy_key: */ false);
    }
    dict
}

/// Helper method shared between `initWithArray:` of `_PomeHLE_NSSet` and
/// `_PomeHLE_NSMutableSet`
fn set_from_array(env: &mut Environment, array: id) -> DictionaryHostObject {
    let null: id = msg_class![env; NSNull null];

    let mut dict = <DictionaryHostObject as Default>::default();
    let count: NSUInteger = msg![env; array count];
    for i in 0..count {
        let next: id = msg![env; array objectAtIndex:i];
        dict.insert(env, next, null, /* copy_key: */ false);
    }
    dict
}

fn counted_set_add_object(env: &mut Environment, dict: &mut DictionaryHostObject, object: id) {
    let value: id = dict.lookup(env, object);
    let count: NSUInteger = if value == nil {
        1
    } else {
        let old: NSUInteger = msg![env; value unsignedIntegerValue];
        old + 1
    };
    let number: id = msg_class![env; NSNumber numberWithUnsignedInteger:count];
    dict.insert(env, object, number, /* copy_key: */ false);
}

fn counted_set_from_objects(
    env: &mut Environment,
    first_obj: id,
    args: DotDotDot,
) -> DictionaryHostObject {
    let mut dict = <DictionaryHostObject as Default>::default();
    if first_obj != nil {
        counted_set_add_object(env, &mut dict, first_obj);
        let mut varargs = args.start();
        loop {
            let next_arg: id = varargs.next(env);
            if next_arg == nil {
                break;
            }
            counted_set_add_object(env, &mut dict, next_arg);
        }
    }
    dict
}

fn counted_set_from_array(env: &mut Environment, array: id) -> DictionaryHostObject {
    let mut dict = <DictionaryHostObject as Default>::default();
    let count: NSUInteger = msg![env; array count];
    for i in 0..count {
        let next: id = msg![env; array objectAtIndex:i];
        if next != nil {
            counted_set_add_object(env, &mut dict, next);
        }
    }
    dict
}
