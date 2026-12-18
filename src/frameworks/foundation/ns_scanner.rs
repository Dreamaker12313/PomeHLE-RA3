/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! The `NSScanner` class.

use crate::frameworks::foundation::ns_string::{from_u16_vec, to_rust_string};
use crate::frameworks::foundation::{unichar, NSInteger, NSNotFound, NSRange, NSUInteger};
use crate::mem::MutPtr;
use crate::objc::{
    autorelease, id, msg, msg_class, nil, objc_classes, release, retain, ClassExports, HostObject,
    NSZonePtr,
};
use crate::Environment;

// TODO: Speed up by optimizing for internal subclasses
#[derive(Default, Clone)]
struct NSScannerHostObject {
    /// NSCharacterSet *, characters to be skipped
    to_be_skipped: id,
    /// NSString *, should always be immutable since it's copied
    string: id,
    /// Length is cached since it is immutable.
    len: NSUInteger,
    pos: NSUInteger,
}
impl HostObject for NSScannerHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation NSScanner: NSObject

+ (id)scannerWithString:(id)string {
    let new: id = msg![env; this alloc];
    let new = msg![env; new initWithString:string];
    autorelease(env, new)
}

+ (id)allocWithZone:(NSZonePtr)zone {
    // NSScanner might be subclassed by something which needs
    // allocWithZone: to have the normal behaviour. Unimplemented: call
    // superclass alloc then.
    assert!(this == env.objc.get_known_class("NSScanner", &mut env.mem));
    msg_class![env; _PomeHLE_NSScanner allocWithZone:zone]
}

@end

// Our private subclass that is the single implementation of NSScanner for
// the time being.
@implementation _PomeHLE_NSScanner: NSScanner

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSScannerHostObject::default());
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithString:(id)string { // NSString *
    assert!(string != nil);
    let string: id = msg![env; string copy]; // Same behaviour as simulator
    let len: NSUInteger = msg![env; string length];
    let default_set = msg_class![env; NSCharacterSet whitespaceAndNewlineCharacterSet];
    retain(env, default_set);
    *env.objc.borrow_mut(this) = NSScannerHostObject {
        to_be_skipped: default_set,
        string,
        len,
        pos: 0
    };
    this
}

- (())dealloc {
    let &NSScannerHostObject {
        to_be_skipped,
        string,
        ..
    } = env.objc.borrow(this);
    release(env, string);
    release(env, to_be_skipped);
    env.objc.dealloc_object(this, &mut env.mem);
}

- (())setCharactersToBeSkipped:(id)to_be_skipped { // NSCharacterSet *
    let old_to_be_skipped = env.objc.borrow::<NSScannerHostObject>(this).to_be_skipped;
    env.objc.borrow_mut::<NSScannerHostObject>(this).to_be_skipped = to_be_skipped;
    retain(env, to_be_skipped);
    release(env, old_to_be_skipped);
}
- (id)charactersToBeSkipped {
    env.objc.borrow::<NSScannerHostObject>(this).to_be_skipped
}

- (NSUInteger)scanLocation {
    env.objc.borrow::<NSScannerHostObject>(this).pos
}

- (())setScanLocation:(NSUInteger)loc {
    let host = env.objc.borrow_mut::<NSScannerHostObject>(this);
    assert!(loc <= host.len); // TODO: raise NSRangeException
    host.pos = loc;
}

- (bool)isAtEnd {
    skip_characters(env, this);
    let NSScannerHostObject { len, pos, .. } = env.objc.borrow::<NSScannerHostObject>(this);
    len == pos
}

- (bool)scanUpToCharactersFromSet:(id)cset intoString:(MutPtr<id>)str {
    skip_characters(env, this);

    let NSScannerHostObject { to_be_skipped, string, len, mut pos } = env.objc.borrow::<NSScannerHostObject>(this).clone();
    if pos >= len {
        // Does nothing (same as simulator)
        return false;
    }
    let first_scan: unichar = msg![env; string characterAtIndex:pos];
    if msg![env; cset characterIsMember:first_scan] {
        // Does nothing (same as simulator)
        return false;
    }
    let mut chars = vec![first_scan];
    pos += 1;
    while pos < len {
        let curr = msg![env; string characterAtIndex:pos];
        if msg![env; cset characterIsMember:curr] {
            break
        }
        pos += 1;
        chars.push(curr);
    }
    if !str.is_null() {
        let out = from_u16_vec(env, chars);
        autorelease(env, out);
        env.mem.write(str, out);
    }

    *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos };
    true
}

- (bool)scanCharactersFromSet:(id)cset intoString:(MutPtr<id>)str {
    let inv_cset: id = msg![env; cset invertedSet];
    msg![env; this scanUpToCharactersFromSet:inv_cset intoString:str]
}

- (bool)scanFloat:(MutPtr<f32>)result {
    if let Some(number) = scan_decimal_number(env, this) {
        let value: f32 = number.parse().unwrap();
        if !result.is_null() { env.mem.write(result, value); }
        true
    } else {
        false
    }
}

- (bool)scanDouble:(MutPtr<f64>)result {
    if let Some(number) = scan_decimal_number(env, this) {
        let value: f64 = number.parse().unwrap();
        if !result.is_null() { env.mem.write(result, value); }
        true
    } else {
        false
    }
}

- (bool)scanHexInt:(MutPtr<u32>)result {
    let original_pos = env.objc.borrow::<NSScannerHostObject>(this).pos;
    skip_characters(env, this);
    let NSScannerHostObject { string, len, pos, .. } = env.objc.borrow::<NSScannerHostObject>(this).clone();
    if pos < len {
        let substring: id = msg![env; string substringFromIndex:pos];
        if let Some((value, consumed)) = scan_hex_u32(&to_rust_string(env, substring)) {
            env.objc.borrow_mut::<NSScannerHostObject>(this).pos = pos + consumed as NSUInteger;
            if !result.is_null() {
                env.mem.write(result, value);
            }
            return true;
        }
    }
    // NSScanner leaves the location and output untouched when scanning fails,
    // including when the input contained only skipped characters.
    env.objc.borrow_mut::<NSScannerHostObject>(this).pos = original_pos;
    false
}

- (bool)scanUpToString:(id)stop_string // NSString *
            intoString:(MutPtr<id>)result { // NSString **
    let original_pos = env.objc.borrow::<NSScannerHostObject>(this).pos;
    skip_characters(env, this);

    let NSScannerHostObject { to_be_skipped, string, len, pos } = std::mem::take(env.objc.borrow_mut::<NSScannerHostObject>(this));
    log_dbg!("scanUpToString:'{}' intoString: from '{}' at {}", to_rust_string(env, stop_string), to_rust_string(env, string), pos);

    // TODO: avoid string copying
    let left: id = msg![env; string substringFromIndex:pos];
    let range: NSRange = msg![env; left rangeOfString:stop_string];
    let Some(scan_len) = scan_up_to_length(len, pos, range.location) else {
        // Failed scans leave both the output and the original scan location
        // untouched, even when leading whitespace was skipped.
        *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos: original_pos };
        return false;
    };
    assert!(pos + scan_len <= len);
    *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos: pos + scan_len };

    if !result.is_null() {
        let copy: id = msg![env; left substringToIndex:scan_len];
        log_dbg!("scanned '{}' up to {}", to_rust_string(env, copy), pos + scan_len);
        // Note: substring is already autoreleased
        env.mem.write(result, copy);
    }
    true
}

- (bool)scanString:(id)scan_string // NSString *
        intoString:(MutPtr<id>)result { // NSString **
    skip_characters(env, this);

    let NSScannerHostObject { to_be_skipped, string, len, pos } = std::mem::take(env.objc.borrow_mut::<NSScannerHostObject>(this));
    log_dbg!("scanString:{} intoString: from '{}' at {}", to_rust_string(env, scan_string), to_rust_string(env, string), pos);

    // TODO: avoid string copying
    let left: id = msg![env; string substringFromIndex:pos];
    let same_prefix: bool = msg![env; left hasPrefix:scan_string];
    if !same_prefix {
        *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos };
        return false;
    }

    let scan_len: NSUInteger = msg![env; scan_string length];
    assert!(pos + scan_len <= len);
    *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos: pos + scan_len };

    if !result.is_null() {
        let copy: id = msg![env; scan_string copy];
        autorelease(env, copy);
        env.mem.write(result, copy);
    }
    true
}

- (bool)scanLongLong:(MutPtr<i64>)result {
    skip_characters(env, this);

    let NSScannerHostObject { to_be_skipped, string, len, pos } = std::mem::take(env.objc.borrow_mut::<NSScannerHostObject>(this));
    let left: id = msg![env; string substringFromIndex:pos];
    if left == nil {
        *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos };
        return false;
    }

    let st = to_rust_string(env, left);
    let mut cutoff = st.len();
    for (i, c) in st.char_indices() {
        if !c.is_ascii_digit() && !(i == 0 && (c == '+' || c == '-')) {
            cutoff = i;
            break;
        }
    }
    if cutoff == 0 || (cutoff == 1 && (st.starts_with('+') || st.starts_with('-'))) {
        log_dbg!("scanLongLong: no valid int found for '{}'", st);
        *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos };
        return false;
    }

    if !result.is_null() {
        let res = st[..cutoff].parse().unwrap_or(0);
        log_dbg!("scanLongLong: from '{}' -> {}", st, res);
        env.mem.write(result, res);
    }

    *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos: pos + cutoff as NSUInteger };
    true
}

- (bool)scanInt:(MutPtr<i32>)result {
    skip_characters(env, this);

    let NSScannerHostObject { to_be_skipped, string, len, pos } = std::mem::take(env.objc.borrow_mut::<NSScannerHostObject>(this));
    let left: id = msg![env; string substringFromIndex:pos];
    if left == nil {
        *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos };
        return false;
    }

    let st = to_rust_string(env, left);
    let mut cutoff = st.len();
    for (i, c) in st.char_indices() {
        if !c.is_ascii_digit() && !(i == 0 && (c == '+' || c == '-')) {
            cutoff = i;
            break;
        }
    }
    if cutoff == 0 || (cutoff == 1 && (st.starts_with('+') || st.starts_with('-'))) {
        log_dbg!("scanInt: no valid int found for '{}'", st);
        *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos };
        return false;
    }

    if !result.is_null() {
        // TODO: handle over/underflow properly
        let res = st[..cutoff].parse().unwrap_or(0);
        log_dbg!("scanInt: from '{}' -> {}", st, res);
        env.mem.write(result, res);
    }

    *env.objc.borrow_mut::<NSScannerHostObject>(this) = NSScannerHostObject { to_be_skipped, string, len, pos: pos + cutoff as NSUInteger };
    true
}

- (bool)scanInteger:(MutPtr<NSInteger>)result {
    msg![env; this scanInt:result]
}

@end

};

/// Parse a decimal prefix into ASCII for Rust's float parser.  NSScanner
/// accepts Unicode BMP decimal digits and counts its position in UTF-16 code
/// units, but only ASCII signs, dot and exponent separators with its default
/// locale. Incomplete exponents do not consume the 'e'.
fn decimal_prefix(input: &str) -> Option<(String, NSUInteger)> {
    use std::sync::LazyLock;
    static ND: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\p{Nd}$").unwrap());
    fn digit(c: char, nd: &regex::Regex) -> Option<char> {
        if c.is_ascii_digit() {
            return Some(c);
        }
        if c.len_utf16() != 1 {
            return None;
        }
        let is_nd =
            |v: u32| char::from_u32(v).is_some_and(|x| nd.is_match(x.encode_utf8(&mut [0; 4])));
        let mut v = c as u32;
        if !is_nd(v) {
            return None;
        }
        let mut offset = 0u32;
        while v > 0 && is_nd(v - 1) {
            v -= 1;
            offset += 1;
        }
        char::from_digit(offset % 10, 10)
    }
    let mut chars = input.chars().peekable();
    let mut out = String::new();
    let mut units: NSUInteger = 0;
    if let Some(&c @ ('+' | '-')) = chars.peek() {
        out.push(c);
        chars.next();
        units += 1;
    }
    let mut count = 0;
    while let Some(&c) = chars.peek() {
        let Some(d) = digit(c, &ND) else {
            break;
        };
        out.push(d);
        chars.next();
        units += 1;
        count += 1;
    }
    if chars.peek() == Some(&'.') {
        out.push('.');
        chars.next();
        units += 1;
        while let Some(&c) = chars.peek() {
            let Some(d) = digit(c, &ND) else {
                break;
            };
            out.push(d);
            chars.next();
            units += 1;
            count += 1;
        }
    }
    if count == 0 {
        return None;
    }
    if matches!(chars.peek(), Some('e' | 'E')) {
        let mut trial = chars.clone();
        trial.next();
        let mut exponent = String::from("e");
        let mut exponent_units: NSUInteger = 1;
        if let Some(&c @ ('+' | '-')) = trial.peek() {
            exponent.push(c);
            trial.next();
            exponent_units += 1;
        }
        let mut exponent_digits = 0;
        while let Some(&c) = trial.peek() {
            let Some(d) = digit(c, &ND) else {
                break;
            };
            exponent.push(d);
            trial.next();
            exponent_units += 1;
            exponent_digits += 1;
        }
        if exponent_digits > 0 {
            out.push_str(&exponent);
            units += exponent_units;
        }
    }
    Some((out, units))
}

fn scan_decimal_number(env: &mut Environment, scanner: id) -> Option<String> {
    let original_pos = env.objc.borrow::<NSScannerHostObject>(scanner).pos;
    skip_characters(env, scanner);
    let NSScannerHostObject {
        string, len, pos, ..
    } = env.objc.borrow::<NSScannerHostObject>(scanner).clone();
    if pos < len {
        let substring: id = msg![env; string substringFromIndex:pos];
        if let Some((number, consumed)) = decimal_prefix(&to_rust_string(env, substring)) {
            env.objc.borrow_mut::<NSScannerHostObject>(scanner).pos = pos + consumed;
            return Some(number);
        }
    }
    env.objc.borrow_mut::<NSScannerHostObject>(scanner).pos = original_pos;
    None
}

#[cfg(test)]
#[test]
fn scan_decimal_prefix_matches_foundation() {
    assert_eq!(crate::mem::guest_size_of::<f32>(), 4);
    assert_eq!(crate::mem::guest_size_of::<f64>(), 8);
    for (input, expected) in [
        ("12.34xy", Some(("12.34", 5))),
        ("-1.25e+2xx", Some(("-1.25e+2", 8))),
        ("+.5", Some(("+.5", 3))),
        ("1e-", Some(("1", 1))),
        ("0x1.8p2", Some(("0", 1))),
        ("nan", None),
        ("inf", None),
        ("-.", None),
        ("1e4000", Some(("1e4000", 6))),
        ("１２.٣", Some(("12.3", 4))),
        ("12e３", Some(("12e3", 4))),
        ("𝟙𝟚", None),
    ] {
        assert_eq!(
            decimal_prefix(input),
            expected.map(|(s, n)| (s.to_string(), n)),
            "{input:?}"
        );
    }
    let (value, _) = decimal_prefix("1e4000").unwrap();
    assert!(value.parse::<f32>().unwrap().is_infinite());
    assert!(value.parse::<f64>().unwrap().is_infinite());
}

/// Number of UTF-16 code units before the delimiter, if a scan succeeds.
/// A scan of zero units (including at EOF) must fail rather than report
/// success without advancing, which can leave caller loops running forever.
fn scan_up_to_length(len: NSUInteger, pos: NSUInteger, location: NSUInteger) -> Option<NSUInteger> {
    let remaining = len.checked_sub(pos)?;
    let count = if location == NSNotFound as NSUInteger {
        remaining
    } else {
        location
    };
    (count != 0 && count <= remaining).then_some(count)
}

#[cfg(test)]
#[test]
fn scan_up_to_requires_progress() {
    assert_eq!(scan_up_to_length(0, 0, NSNotFound as NSUInteger), None);
    assert_eq!(scan_up_to_length(3, 3, NSNotFound as NSUInteger), None);
    assert_eq!(scan_up_to_length(5, 2, 0), None);
    assert_eq!(scan_up_to_length(5, 2, 2), Some(2));
    assert_eq!(scan_up_to_length(5, 2, NSNotFound as NSUInteger), Some(3));
    assert_eq!(scan_up_to_length(5, 2, 4), None);
}

/// Scan the longest ASCII hexadecimal prefix, saturating at UInt32.max as
/// Foundation does. A 0x prefix is consumed only when a hex digit follows it.
fn scan_hex_u32(input: &str) -> Option<(u32, usize)> {
    let bytes = input.as_bytes();
    let is_hex = |byte: u8| byte.is_ascii_hexdigit();
    let mut end = if bytes.len() >= 3
        && bytes[0] == b'0'
        && matches!(bytes[1], b'x' | b'X')
        && is_hex(bytes[2])
    {
        2
    } else {
        0
    };
    let digits_start = end;
    let mut value = 0u32;
    while let Some(&byte) = bytes.get(end).filter(|&&byte| is_hex(byte)) {
        let digit = (byte as char).to_digit(16).unwrap();
        value = value.saturating_mul(16).saturating_add(digit);
        end += 1;
    }
    (end > digits_start).then_some((value, end))
}

#[cfg(test)]
mod hex_tests {
    use super::scan_hex_u32;

    #[test]
    fn scans_prefix_and_saturates_like_foundation() {
        for (text, expected) in [
            ("0x1Aq", Some((0x1a, 4))),
            ("0XfF", Some((0xff, 4))),
            ("abc!", Some((0xabc, 3))),
            ("0x", Some((0, 1))),
            ("0xg", Some((0, 1))),
            ("ffffffff", Some((u32::MAX, 8))),
            ("100000000", Some((u32::MAX, 9))),
            ("fffffffffffffffff", Some((u32::MAX, 17))),
            ("-F", None),
            ("+F", None),
            ("xyz", None),
            ("", None),
        ] {
            assert_eq!(scan_hex_u32(text), expected, "{text:?}");
        }
    }
}

// Helper functions, skips characters from `charactersToBeSkipped` set
fn skip_characters(env: &mut Environment, scanner: id) {
    let &NSScannerHostObject {
        to_be_skipped,
        string,
        len,
        mut pos,
    } = env.objc.borrow::<NSScannerHostObject>(scanner);
    loop {
        if pos >= len {
            break;
        }
        let c: unichar = msg![env; string characterAtIndex:pos];
        if msg![env; to_be_skipped characterIsMember:c] {
            pos += 1;
        } else {
            break;
        }
    }
    env.objc.borrow_mut::<NSScannerHostObject>(scanner).pos = pos;
}
