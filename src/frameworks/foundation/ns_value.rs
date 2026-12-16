/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The `NSValue` class cluster, including `NSNumber`.

use super::ns_string::{from_rust_ordering, from_rust_string};
use super::{
    _nib_archive_decoder, ns_keyed_unarchiver, NSComparisonResult, NSOrderedSame, NSUInteger,
};
use crate::frameworks::core_animation::ca_transform3d::CATransform3D;
use crate::frameworks::core_foundation::cf_number::{
    kCFNumberCharType, kCFNumberDoubleType, kCFNumberFloat32Type, kCFNumberFloat64Type,
    kCFNumberFloatType, kCFNumberIntType, kCFNumberLongLongType, kCFNumberSInt16Type,
    kCFNumberSInt32Type, kCFNumberSInt64Type, kCFNumberSInt8Type, kCFNumberShortType, CFNumberType,
};
use crate::frameworks::core_graphics::{CGPoint, CGRect, CGSize};
use crate::frameworks::foundation::ns_keyed_archiver::get_value_to_encode_for_current_key;
use crate::frameworks::foundation::NSInteger;
use crate::mem::{ConstPtr, ConstVoidPtr, MutVoidPtr};
use crate::objc::{
    autorelease, id, msg, msg_class, nil, objc_classes, release, retain, Class, ClassExports,
    HostObject, NSZonePtr,
};
use crate::Environment;
use std::cmp::Ordering;
use std::collections::HashMap;

#[derive(Default)]
pub struct State {
    encodings: HashMap<&'static str, ConstPtr<u8>>,
}

#[derive(Debug)]
pub(super) enum NSValueHostObject {
    CGPoint(CGPoint),
    CGSize(CGSize),
    CGRect(CGRect),
    CATransform3D(CATransform3D),
    Bytes { encoding: String, bytes: Vec<u8> },
}
impl HostObject for NSValueHostObject {}

macro_rules! impl_AsValue {
    ($method_name:tt, $typ:tt) => {
        pub fn $method_name(&self) -> $typ {
            match self {
                // Cast to u8 is needed for float conversions
                NSNumberHostObject::Bool(x) => *x as u8 as _,
                NSNumberHostObject::UnsignedLongLong(x) => *x as _,
                NSNumberHostObject::UnsignedInt(x) => *x as _,
                NSNumberHostObject::Int(x) => *x as _,
                NSNumberHostObject::LongLong(x) => *x as _,
                NSNumberHostObject::Float(x) => *x as _,
                NSNumberHostObject::Double(x) => *x as _,
                NSNumberHostObject::Short(x) => *x as _,
                NSNumberHostObject::UnsignedShort(x) => *x as _,
                NSNumberHostObject::Char(x) => *x as _,
            }
        }
    };
}

#[derive(Debug)]
pub(super) enum NSNumberHostObject {
    Bool(bool),
    UnsignedLongLong(u64),
    UnsignedInt(u32),
    Int(i32), // Also covers Integer and Long since this is a 32-bit platform.
    LongLong(i64),
    Float(f32),
    Double(f64),
    Short(i16),
    UnsignedShort(u16),
    Char(i8),
}
impl HostObject for NSNumberHostObject {}

impl NSNumberHostObject {
    fn as_bool(&self) -> bool {
        match self {
            NSNumberHostObject::Bool(x) => *x,
            NSNumberHostObject::UnsignedLongLong(x) => *x != 0,
            NSNumberHostObject::UnsignedInt(x) => *x != 0,
            NSNumberHostObject::Int(x) => *x != 0,
            NSNumberHostObject::LongLong(x) => *x != 0,
            NSNumberHostObject::Float(x) => *x != 0.0,
            NSNumberHostObject::Double(x) => *x != 0.0,
            NSNumberHostObject::Short(x) => *x != 0,
            NSNumberHostObject::UnsignedShort(x) => *x != 0,
            NSNumberHostObject::Char(x) => *x != 0,
        }
    }
    fn is_float(&self) -> bool {
        matches!(
            self,
            NSNumberHostObject::Float(_) | NSNumberHostObject::Double(_)
        )
    }
    impl_AsValue!(as_int, i32);
    impl_AsValue!(as_long_long, i64);
    impl_AsValue!(as_unsigned_long_long, u64);
    impl_AsValue!(as_unsigned_int, u32);
    impl_AsValue!(as_float, f32);
    impl_AsValue!(as_double, f64);
    impl_AsValue!(as_short, i16);
    impl_AsValue!(as_unsigned_short, u16);
    impl_AsValue!(as_char, i8);
    impl_AsValue!(as_i128, i128);
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

// NSValue is an abstract class. None of the things it should provide are
// implemented here yet (TODO).
@implementation NSValue: NSObject

+ (id)valueWithPointer:(ConstVoidPtr)ptr {
    // TODO: implement with `value:withObjCType:` instead
    msg_class![env; NSNumber numberWithUnsignedInt:(ptr.to_bits())]
}

+ (id)valueWithNonretainedObject:(id)object {
    msg_class![env; NSNumber numberWithUnsignedInt:(object.to_bits())]
}

+ (id)value:(ConstVoidPtr)value withObjCType:(ConstPtr<u8>)type_ptr {
    msg![env; this valueWithBytes:value objCType:type_ptr]
}

+ (id)valueWithBytes:(ConstVoidPtr)value objCType:(ConstPtr<u8>)type_ptr {
    let enc = if type_ptr.is_null() {
        String::new()
    } else {
        String::from_utf8_lossy(env.mem.cstr_at(type_ptr)).into_owned()
    };
    let size = objc_type_size(&enc).unwrap_or(4);
    let bytes = if value.is_null() || size == 0 {
        vec![0u8; size]
    } else {
        env.mem.bytes_at(value.cast(), size as u32).to_vec()
    };
    let host_object = Box::new(NSValueHostObject::Bytes {
        encoding: enc,
        bytes,
    });
    let nsvalue_class = env.objc.get_known_class("NSValue", &mut env.mem);
    let new = env
        .objc
        .alloc_object(nsvalue_class, host_object, &mut env.mem);
    autorelease(env, new)
}

+ (id)valueWithCGPoint:(CGPoint)value {
    let host_object = Box::new(NSValueHostObject::CGPoint(value));
    let new = env.objc.alloc_object(this, host_object, &mut env.mem);
    autorelease(env, new)
}

+ (id)valueWithCGSize:(CGSize)value {
    let host_object = Box::new(NSValueHostObject::CGSize(value));
    let new = env.objc.alloc_object(this, host_object, &mut env.mem);
    autorelease(env, new)
}

+ (id)valueWithCGRect:(CGRect)value {
    let host_object = Box::new(NSValueHostObject::CGRect(value));
    let new = env.objc.alloc_object(this, host_object, &mut env.mem);
    autorelease(env, new)
}

+ (id)valueWithCATransform3D:(CATransform3D)value {
    let host_object = Box::new(NSValueHostObject::CATransform3D(value));
    let new = env.objc.alloc_object(this, host_object, &mut env.mem);
    autorelease(env, new)
}

- (CATransform3D)CATransform3DValue {
    let host_object = env.objc.borrow::<NSValueHostObject>(this);
    match host_object {
        NSValueHostObject::CATransform3D(transform) => *transform,
        _ => unimplemented!()
    }
}

- (CGPoint)CGPointValue {
    let host_object = env.objc.borrow::<NSValueHostObject>(this);
    match host_object {
        NSValueHostObject::CGPoint(cg_point) => *cg_point,
        _ => unimplemented!()
    }
}

- (CGSize)CGSizeValue {
    let host_object = env.objc.borrow::<NSValueHostObject>(this);
    match host_object {
        NSValueHostObject::CGSize(cg_size) => *cg_size,
        _ => unimplemented!()
    }
}

- (CGRect)CGRectValue {
    let host_object = env.objc.borrow::<NSValueHostObject>(this);
    match host_object {
        NSValueHostObject::CGRect(cg_rect) => *cg_rect,
        _ => unimplemented!()
    }
}

// NSCopying implementation
- (id)copyWithZone:(NSZonePtr)_zone {
    retain(env, this)
}

- (MutVoidPtr)pointerValue {
    let class: Class = msg![env; this class];
    if class == env.objc.get_known_class("NSNumber", &mut env.mem) {
        let val: u32 = msg![env; this unsignedIntValue];
        return MutVoidPtr::from_bits(val);
    }
    if let Some(NSValueHostObject::Bytes { bytes, .. }) = env
        .objc
        .get_host_object(this)
        .and_then(|o| o.as_any().downcast_ref::<NSValueHostObject>())
    {
        if bytes.len() >= 4 {
            let bits = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            return MutVoidPtr::from_bits(bits);
        }
    }
    MutVoidPtr::null()
}

- (id)nonretainedObjectValue {
    let ptr: MutVoidPtr = msg![env; this pointerValue];
    ptr.cast()
}

- (())getValue:(MutVoidPtr)buffer {
    if buffer.is_null() {
        return;
    }
    let class: Class = msg![env; this class];
    if class == env.objc.get_known_class("NSNumber", &mut env.mem) {
        let num = env.objc.borrow::<NSNumberHostObject>(this);
        match *num {
            NSNumberHostObject::Bool(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::Char(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::Short(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::UnsignedShort(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::Int(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::UnsignedInt(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::LongLong(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::UnsignedLongLong(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::Float(v) => env.mem.write(buffer.cast(), v),
            NSNumberHostObject::Double(v) => env.mem.write(buffer.cast(), v),
        }
        return;
    }
    let val = env.objc.borrow::<NSValueHostObject>(this);
    match val {
        NSValueHostObject::CGPoint(p) => {
            let p = *p;
            env.mem.write(buffer.cast(), p);
        }
        NSValueHostObject::CGSize(s) => {
            let s = *s;
            env.mem.write(buffer.cast(), s);
        }
        NSValueHostObject::CGRect(r) => {
            let r = *r;
            env.mem.write(buffer.cast(), r);
        }
        NSValueHostObject::CATransform3D(t) => {
            let t = *t;
            env.mem.write(buffer.cast(), t);
        }
        NSValueHostObject::Bytes { bytes, .. } => {
            let bytes = bytes.clone();
            if !bytes.is_empty() {
                env.mem
                    .bytes_at_mut(buffer.cast(), bytes.len() as u32)
                    .copy_from_slice(&bytes);
            }
        }
    }
}

- (ConstPtr<u8>)objCType {
    let enc_str: &'static str = match env.objc.borrow::<NSValueHostObject>(this) {
        NSValueHostObject::CGPoint(_) => "{CGPoint=ff}",
        NSValueHostObject::CGSize(_) => "{CGSize=ff}",
        NSValueHostObject::CGRect(_) => "{CGRect={CGPoint=ff}{CGSize=ff}}",
        NSValueHostObject::CATransform3D(_) => "{CATransform3D=ffffffffffffffff}",
        NSValueHostObject::Bytes { encoding, .. } => {
            let enc = encoding.clone();
            let ptr = env.mem.alloc_and_write_cstr(enc.as_bytes());
            return ptr.cast_const();
        }
    };
    *env.framework_state
        .foundation
        .ns_value
        .encodings
        .entry(enc_str)
        .or_insert_with(|| env.mem.alloc_and_write_cstr(enc_str.as_bytes()).cast_const())
}

@end

// NSNumber is not an abstract class.
@implementation NSNumber: NSValue

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSNumberHostObject::Bool(false));
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)numberWithBool:(bool)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithBool:value];
    autorelease(env, new)
}

+ (id)numberWithFloat:(f32)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithFloat:value];
    autorelease(env, new)
}

+ (id)numberWithDouble:(f64)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithDouble:value];
    autorelease(env, new)
}

// `unsigned long` is 32-bit on iPhone OS.
+ (id)numberWithUnsignedLong:(u32)value {
    msg![env; this numberWithUnsignedInt:value]
}

+ (id)numberWithUnsignedInt:(u32)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithUnsignedInt:value];
    autorelease(env, new)
}

+ (id)numberWithInt:(i32)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithInt:value];
    autorelease(env, new)
}

+ (id)numberWithLong:(i32)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithLong:value];
    autorelease(env, new)
}

+ (id)numberWithInteger:(NSInteger)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithInteger:value];
    autorelease(env, new)
}

+ (id)numberWithUnsignedInteger:(NSUInteger)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithUnsignedInteger:value];
    autorelease(env, new)
}

+ (id)numberWithLongLong:(i64)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithLongLong:value];
    autorelease(env, new)
}

+ (id)numberWithUnsignedLongLong:(u64)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithUnsignedLongLong:value];
    autorelease(env, new)
}

+ (id)numberWithShort:(i16)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithShort:value];
    autorelease(env, new)
}

+ (id)numberWithUnsignedShort:(u16)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithUnsignedShort:value];
    autorelease(env, new)
}

+ (id)numberWithChar:(i8)value {
    // TODO: for greater efficiency we could return a static-lifetime value

    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithChar:value];
    autorelease(env, new)
}

// TODO: types other than booleans and long longs

// NSCoding implementation
- (id)initWithCoder:(id)coder {
    let class: Class = msg![env; coder class];
    let keyed_unarch_class: Class = msg_class![env; NSKeyedUnarchiver class];
    let nib_archive_class: Class = msg_class![env; _PomeHLE_NIBArchiveDecoder class];
    let new_num = if env.objc.class_is_subclass_of(class, keyed_unarch_class) {
        ns_keyed_unarchiver::decode_current_number(env, coder)
    } else if env.objc.class_is_subclass_of(class, nib_archive_class) {
        _nib_archive_decoder::decode_current_number(env, coder)
    } else {
        unimplemented!();
    };
    release(env, this);
    new_num
}
- (())encodeWithCoder:(id)coder {
    let host_object = env.objc.borrow::<NSNumberHostObject>(this);
    let (key, val) = match host_object {
        NSNumberHostObject::Char(i) => ("NS.intval", plist::Value::Integer((*i).into())),
        NSNumberHostObject::Short(i) => ("NS.intval", plist::Value::Integer((*i).into())),
        NSNumberHostObject::UnsignedShort(i) => ("NS.intval", plist::Value::Integer((*i).into())),
        NSNumberHostObject::Int(i) => ("NS.intval", plist::Value::Integer((*i).into())),
        NSNumberHostObject::UnsignedInt(i) => ("NS.intval", plist::Value::Integer((*i).into())),
        NSNumberHostObject::LongLong(i) => ("NS.intval", plist::Value::Integer((*i).into())),
        NSNumberHostObject::UnsignedLongLong(i) => {
            ("NS.intval", plist::Value::Integer((*i).into()))
        }
        NSNumberHostObject::Float(f) => ("NS.dblval", plist::Value::Real(f64::from(*f))),
        NSNumberHostObject::Double(d) => ("NS.dblval", plist::Value::Real(*d)),
        NSNumberHostObject::Bool(b) => ("NS.boolval", plist::Value::Boolean(*b)),
    };

    let scope = get_value_to_encode_for_current_key(env, coder);
    scope.insert(key.to_string(), val);
}

- (id)initWithBool:(bool)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Bool(value);
    this
}

- (id)initWithFloat:(f32)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Float(value);
    this
}

- (id)initWithDouble:(f64)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Double(value);
    this
}

- (id)initWithLongLong:(i64)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::LongLong(value);
    this
}

- (id)initWithUnsignedInt:(u32)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::UnsignedInt(value);
    this
}

// `unsigned long` is 32-bit on iPhone OS.
- (id)initWithUnsignedLong:(u32)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::UnsignedInt(value);
    this
}

- (id)initWithInt:(i32)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Int(value);
    this
}

- (id)initWithLong:(i32)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Int(value);
    this
}

- (id)initWithInteger:(NSInteger)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Int(value);
    this
}

- (id)initWithUnsignedInteger:(NSUInteger)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::UnsignedInt(value);
    this
}

- (id)initWithUnsignedLongLong:(u64)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::UnsignedLongLong(value);
    this
}

- (id)initWithShort:(i16)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Short(value);
    this
}

- (id)initWithUnsignedShort:(u16)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::UnsignedShort(value);
    this
}

- (id)initWithChar:(i8)value {
    *env.objc.borrow_mut(this) = NSNumberHostObject::Char(value);
    this
}

- (bool)boolValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_bool()
}

- (NSInteger)integerValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_int()
}

- (i32)intValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_int()
}

- (i32)longValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_int()
}

- (ConstPtr<u8>)objCType {
    use NSNumberHostObject::*;
    let encoding = match env.objc.borrow::<NSNumberHostObject>(this) {
        Bool(_) | Char(_) => "c",
        UnsignedLongLong(_) => "Q",
        UnsignedInt(_) => "I",
        Int(_) => "i",
        LongLong(_) => "q",
        Float(_) => "f",
        Double(_) => "d",
        Short(_) => "s",
        UnsignedShort(_) => "S",
    };
    let encodings = &mut env.framework_state.foundation.ns_value.encodings;
    *encodings.entry(encoding).or_insert_with(|| {
        env.mem.alloc_and_write_cstr(encoding.as_bytes()).cast_const()
    })
}

- (f32)floatValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_float()
}

- (f64)doubleValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_double()
}

- (i64)longLongValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_long_long()
}

- (u64)unsignedLongLongValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_unsigned_long_long()
}

- (u32)unsignedIntValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_unsigned_int()
}

// `unsigned long` is 32-bit on iPhone OS.
- (u32)unsignedLongValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_unsigned_int()
}

- (NSUInteger)unsignedIntegerValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_unsigned_int()
}

- (i16)shortValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_short()
}

- (u16)unsignedShortValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_unsigned_short()
}

- (i8)charValue {
    env.objc.borrow::<NSNumberHostObject>(this).as_char()
}

- (id)description {
    msg![env; this stringValue]
}

- (id)stringValue {
    msg![env; this descriptionWithLocale:nil]
}
- (id)descriptionWithLocale:(id)locale {
    assert_eq!(locale, nil); // TODO
    // TODO: do not alloc format strings each time
    let format = match env.objc.borrow(this) {
        NSNumberHostObject::Bool(_) | NSNumberHostObject::Char(_) | NSNumberHostObject::Int(_) => from_rust_string(env, "%i".to_string()),
        NSNumberHostObject::Double(_) => from_rust_string(env, "%0.16g".to_string()),
        NSNumberHostObject::Float(_) => from_rust_string(env, "%0.7g".to_string()),
        NSNumberHostObject::LongLong(_) => from_rust_string(env, "%lli".to_string()),
        NSNumberHostObject::Short(_) => from_rust_string(env, "%hi".to_string()),
        NSNumberHostObject::UnsignedInt(_) => from_rust_string(env, "%u".to_string()),
        NSNumberHostObject::UnsignedLongLong(_) => from_rust_string(env, "%llu".to_string()),
        NSNumberHostObject::UnsignedShort(_) => from_rust_string(env, "%hu".to_string()),
    };
    let ns_string_class = env.objc.get_known_class("NSString", &mut env.mem);
    let sel = env.objc.lookup_selector("stringWithFormat:").unwrap();
    // TODO: type info for host-to-host message calls with var-args
    let res = match env.objc.borrow(this) {
        NSNumberHostObject::Bool(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value as i32)),
        NSNumberHostObject::Char(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::Double(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::Float(value) => {
            // Need to promote float to double for the expected argument of %g
            crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value as f64))
        },
        NSNumberHostObject::Int(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::LongLong(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::Short(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::UnsignedInt(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::UnsignedLongLong(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
        NSNumberHostObject::UnsignedShort(value) => crate::objc::msg_send_no_type_checking(env, (ns_string_class, sel, format, *value)),
    };
    release(env, format);
    res
}

- (NSUInteger)hash {
    // The only requirement for [obj hash] is that values that compare equal
    // (via [obj isEqual] have the same hash. Hashing the underlying
    // bits works here.
    let number = env.objc.borrow::<NSNumberHostObject>(this);
    if number.as_double().is_nan() {
        return super::hash_helper(&f64::NAN.to_bits());
    }
    let value = match number {
        NSNumberHostObject::Bool(value) => *value as u64,
        NSNumberHostObject::UnsignedLongLong(value) => *value,
        NSNumberHostObject::UnsignedInt(value) => *value as u64,
        NSNumberHostObject::Int(value) => *value as u64,
        NSNumberHostObject::LongLong(value) => *value as u64,
        NSNumberHostObject::Float(value) => value.to_bits() as u64,
        NSNumberHostObject::Double(value) => value.to_bits(),
        NSNumberHostObject::Short(value) => *value as u64,
        NSNumberHostObject::UnsignedShort(value) => *value as u64,
        NSNumberHostObject::Char(value) => *value as u64,
    };
    super::hash_helper(&value)
}

- (bool)isEqual:(id)other {
    if this == other {
        return true;
    }
    let class: Class = msg_class![env; NSNumber class];
    if !msg![env; other isKindOfClass:class] {
        return false;
    }
    msg![env; this isEqualToNumber:other]
}

- (bool)isEqualToNumber:(id)other {
    let res: NSComparisonResult = msg![env; this compare:other];
    res == NSOrderedSame
}

- (NSComparisonResult)compare:(id)other { // NSNumber *
    let num = env.objc.borrow::<NSNumberHostObject>(this);
    let other_num = env.objc.borrow::<NSNumberHostObject>(other);
    let ordering = match (num.is_float(), other_num.is_float()) {
        (false, false) => num.as_i128().cmp(&other_num.as_i128()),
        // In case of having a float, we promote to double for comparison
        _ => {
            let (left, right) = (num.as_double(), other_num.as_double());
            // CFNumber treats NaN as equal to itself and sorts it between
            // negative and nonnegative values.
            let Some(res) = left.partial_cmp(&right) else {
                let rank = |value: f64| {
                    if value.is_nan() { 1 } else if value.is_sign_negative() { 0 } else { 2 }
                };
                return from_rust_ordering(rank(left).cmp(&rank(right)));
            };
            if res == Ordering::Equal {
                // On ties, we compare as i128 as well
                num.as_i128().cmp(&other_num.as_i128())
            } else {
                res
            }
        },
    };
    from_rust_ordering(ordering)
}

// TODO: accessors etc

@end

};

pub(crate) fn is_boolean(env: &Environment, this: id) -> bool {
    matches!(
        env.objc.borrow::<NSNumberHostObject>(this),
        NSNumberHostObject::Bool(_)
    )
}

pub fn is_conversion_lossless(env: &mut Environment, this: id, type_: CFNumberType) -> bool {
    let num = env.objc.borrow::<NSNumberHostObject>(this);
    let num2: id = match type_ {
        kCFNumberSInt32Type | kCFNumberIntType => {
            let val: i32 = num.as_int();
            msg_class![env; NSNumber numberWithInt:val]
        }
        kCFNumberFloat32Type | kCFNumberFloatType => {
            let val: f32 = num.as_float();
            msg_class![env; NSNumber numberWithFloat:val]
        }
        kCFNumberSInt64Type | kCFNumberLongLongType => {
            let val = num.as_long_long();
            msg_class![env; NSNumber numberWithLongLong:val]
        }
        kCFNumberFloat64Type | kCFNumberDoubleType => {
            let val = num.as_double();
            msg_class![env; NSNumber numberWithDouble:val]
        }
        kCFNumberSInt16Type | kCFNumberShortType => {
            let val: i16 = num.as_short();
            msg_class![env; NSNumber numberWithShort:val]
        }
        kCFNumberSInt8Type | kCFNumberCharType => {
            let val: i8 = num.as_char();
            msg_class![env; NSNumber numberWithChar:val]
        }
        _ => unimplemented!("is_conversion_lossless for {}", type_),
    };
    msg![env; this isEqualToNumber:num2]
}

fn objc_type_size(enc: &str) -> Option<usize> {
    let mut pos = 0;
    let (_, size) = objc_type_align_size(enc.as_bytes(), &mut pos)?;
    Some(size)
}

fn objc_type_align_size(bytes: &[u8], pos: &mut usize) -> Option<(usize, usize)> {
    // Skip qualifiers (const/in/inout/out/bycopy/byref/oneway) and field names
    // ("name")
    while *pos < bytes.len() {
        match bytes[*pos] {
            b'r' | b'n' | b'N' | b'o' | b'O' | b'R' | b'V' => *pos += 1,
            b'"' => {
                *pos += 1;
                while *pos < bytes.len() && bytes[*pos] != b'"' {
                    *pos += 1;
                }
                if *pos < bytes.len() {
                    *pos += 1;
                }
            }
            _ => break,
        }
    }
    let ch = *bytes.get(*pos)?;
    *pos += 1;
    match ch {
        b'c' | b'C' | b'B' => Some((1, 1)),
        b's' | b'S' => Some((2, 2)),
        b'i' | b'I' | b'l' | b'L' | b'f' | b'*' | b'@' | b'#' | b':' => {
            if ch == b'@' && bytes.get(*pos) == Some(&b'?') {
                *pos += 1;
            }
            Some((4, 4))
        }
        b'q' | b'Q' | b'd' => Some((4, 8)), // 32-bit ARMv7 iOS aligns 64-bit types to 4 or 8 (max 4 on iOS armv7 ABI!)
        b'v' => Some((1, 0)),
        b'^' => {
            // Pointer to another type: consume pointee, size is 4 bytes.
            let _ = objc_type_align_size(bytes, pos);
            Some((4, 4))
        }
        b'[' => {
            let start = *pos;
            while *pos < bytes.len() && bytes[*pos].is_ascii_digit() {
                *pos += 1;
            }
            let count: usize = std::str::from_utf8(&bytes[start..*pos])
                .ok()?
                .parse()
                .ok()?;
            let (align, elem_size) = objc_type_align_size(bytes, pos)?;
            if bytes.get(*pos) == Some(&b']') {
                *pos += 1;
            }
            Some((align, elem_size.checked_mul(count)?))
        }
        b'{' => {
            while *pos < bytes.len() && bytes[*pos] != b'=' && bytes[*pos] != b'}' {
                *pos += 1;
            }
            if bytes.get(*pos) == Some(&b'}') {
                *pos += 1;
                return Some((1, 0));
            }
            if bytes.get(*pos) == Some(&b'=') {
                *pos += 1;
            }
            let mut max_align = 1usize;
            let mut offset = 0usize;
            while *pos < bytes.len() && bytes[*pos] != b'}' {
                let (a, s) = objc_type_align_size(bytes, pos)?;
                max_align = max_align.max(a);
                offset = (offset + a - 1) & !(a - 1);
                offset += s;
            }
            if bytes.get(*pos) == Some(&b'}') {
                *pos += 1;
            }
            let total = (offset + max_align - 1) & !(max_align - 1);
            Some((max_align, total))
        }
        b'(' => {
            while *pos < bytes.len() && bytes[*pos] != b'=' && bytes[*pos] != b')' {
                *pos += 1;
            }
            if bytes.get(*pos) == Some(&b')') {
                *pos += 1;
                return Some((1, 0));
            }
            if bytes.get(*pos) == Some(&b'=') {
                *pos += 1;
            }
            let mut max_align = 1usize;
            let mut max_size = 0usize;
            while *pos < bytes.len() && bytes[*pos] != b')' {
                let (a, s) = objc_type_align_size(bytes, pos)?;
                max_align = max_align.max(a);
                max_size = max_size.max(s);
            }
            if bytes.get(*pos) == Some(&b')') {
                *pos += 1;
            }
            let total = (max_size + max_align - 1) & !(max_align - 1);
            Some((max_align, total))
        }
        _ => None,
    }
}
