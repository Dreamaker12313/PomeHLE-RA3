/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
#![allow(dead_code)]
//! Experimental 64-bit Objective-C runtime for the ARM64 path.
//!
//! The existing `src/objc/` runtime is built around 32-bit `id`/`Class`
//! pointers and 32-bit structure layouts. This module is deliberately
//! separate: `objc_object`/`class_t` are 64-bit, `isa` is a plain 64-bit
//! pointer (no arm64e PAC masking yet), and message dispatch uses x0/x1 as the
//! Apple ARM64 ABI requires.
//!
//! Scope of this layer:
//! - parse 64-bit ObjC metadata out of a loaded image (`__objc_classlist`),
//! - build in-memory class objects for HLE classes (NSObject etc.),
//! - resolve `_OBJC_CLASS_$_Foo` / `_OBJC_METACLASS_$_Foo` symbols so dyld can
//!   write real class pointers instead of trampolines,
//! - dispatch `objc_msgSend` to native methods, walking the superclass chain,
//! - report guest-implemented methods as an explicit blocker instead of
//!   pretending to call them.
//!
//! `objc_msgSendSuper2` is supported for instance methods, which is what
//! clang emits for `[super ...]` in the 64-bit ABI.
//!
//! Not implemented: ivars, properties, protocols, categories, tagged
//! pointers, arm64e PAC, autorelease pools with real lifetime semantics.

use crate::image::Image;
use crate::mach_o64::LoadedImage64;
use crate::mem64::Mem64;
use crate::xml64::XmlDocument;
use std::collections::{BTreeMap, HashMap};

/// Class objects and instances live here: above app `__TEXT`
/// (0x1_0000_0000), below the trampoline arena (0x5_0000_0000).
pub const OBJC64_ARENA_BASE: u64 = 0x6_0000_0000;
const OBJC64_ARENA_SIZE: u64 = 16 * 1024 * 1024;
const DEFAULT_INSTANCE_SIZE: u64 = 16;

#[derive(Debug, Clone)]
pub struct Method64 {
    pub name: String,
    pub types: String,
    pub imp: u64,
}

#[derive(Debug, Clone)]
pub struct Class64 {
    pub name: String,
    /// Guest address of the `class_t`.
    pub address: u64,
    /// Guest address of the metaclass.
    pub metaclass: u64,
    /// Guest address of the superclass `class_t`, if any.
    pub superclass: Option<u64>,
    pub instance_methods: Vec<Method64>,
    pub class_methods: Vec<Method64>,
    pub instance_size: u64,
    /// True for a class the image imports but neither the image nor the host
    /// implements. All messages to it return nil, like a faked 32-bit class.
    pub is_stub: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeMethod {
    Alloc,
    New,
    Init,
    Release,
    Retain,
    Autorelease,
    Dealloc,
    Drain,
    SelfMethod,
    ClassMethod,
    InitWithFrame,
    SetFrame,
    AddSubview,
    MakeKeyAndVisible,
    SharedApplication,
    SetDelegate,
    GetDelegate,
    Layer,
    Noop,
    EaglInitWithApi,
    EaglSetCurrent,
    EaglCurrent,
    EaglRenderbufferStorage,
    EaglPresent,
    ScreenMain,
    TimerScheduled,
    StringWithUtf8,
    StringWithContents,
    StringPathExtension,
    StringDeleteExtension,
    StringLastPath,
    StringDeleteLastPath,
    StringAppendExtension,
    StringFormat,
    StringInitFormat,
    StringInitBytes,
    StringInitString,
    StringGetBytes,
    StringLength,
    StringFloatValue,
    StringDoubleValue,
    StringUtf8Ptr,
    StringEquals,
    StringAppendPath,
    StringAppend,
    StringAppendFormat,
    StringAppendTo,
    StringAppendFormatTo,
    StringSet,
    StringCopy,
    StringDescription,
    NumberBool,
    NumberU64,
    NumberInt,
    NumberBoolValue,
    NumberU64Value,
    NumberIntValue,
    NumberFloatValue,
    NumberDoubleValue,
    NumberDescription,
    NumberInitU64,
    DictWithObjects,
    DictEmpty,
    DictGet,
    DictSet,
    DictRemove,
    DictRemoveAll,
    DictCount,
    DictAllKeys,
    ArrayEmpty,
    ArrayCount,
    ArrayObjectAt,
    ArrayAdd,
    ArrayLastObject,
    ArrayRemoveLastObject,
    ArrayRemoveAll,
    ArrayRemoveAtIndex,
    ArrayRemoveObject,
    ArrayInsertAtIndex,
    ArrayReplaceAtIndex,
    ArrayIndexOfObject,
    ArrayExchange,
    ArrayAddObjectsFromArray,
    ArrayRemoveObjectsInArray,
    ArrayFirstObject,
    BundleMain,
    BundlePath,
    BundleResourcePath,
    BundleLocalizedString,
    DefaultsStandard,
    DefaultsGet,
    DefaultsSet,
    DefaultsRegister,
    DefaultsSync,
    DeviceCurrent,
    DeviceSystemVersion,
    DeviceModel,
    NotificationCenter,
    NotificationAdd,
    FileManager,
    FileExists,
    FileContents,
    FileAttributes,
    UrlWithString,
    UrlFile,
    DateNow,
    DateInterval,
    DateWithTimeIntervalSinceNow,
    DateWithTimeIntervalSince1970,
    TimeIntervalSinceDate,
    RespondsToSelector,
    KeyedUnarchive,
    KeyedArchive,
    Null,
    Zero,
    StringHasPrefix,
    StringComponents,
    StringCompare,
    StringReplace,
    UrlHost,
    View,
    SetView,
    LoadNib,
    PostNotification,
    SetInteger,
    SetRootViewController,
    CurrentLocale,
    DataWithData,
    DataEmpty,
    DataAppendBytes,
    DataAppendData,
    MainThread,
    InitWithDictionary,
    KeyWindow,
    Windows,
    ApplicationDelegate,
    InfoDictionary,
    IsSubclass,
    IsKindOfClass,
    StatusBarOrientation,
    ShouldAutorotate,
    SystemName,
    LocaleIdentifier,
    ObjectEnumerator,
    KeyEnumerator,
    NextObject,
    FastEnumerate,
    DataWithContents,
    DataWithUrl,
    DataLength,
    DataBytes,
    DataGetBytes,
    StringDataUsingEncoding,
    Hash,
    ContainsObject,
    CreateFile,
    StringIntValue,
    StringSubstringFromIndex,
    ImageWithContents,
    ScannerWithString,
    ScannerScanUpToString,
    ScannerScanString,
    ScannerScanUpToCharacters,
    ScannerScanCharacters,
    ScannerScanFloat,
    ScannerScanDouble,
    ScannerScanInt,
    ScannerScanInteger,
    ScannerScanHexInt,
    ScannerIsAtEnd,
    ScannerSetCharactersToBeSkipped,
    ScannerCharactersToBeSkipped,
    ScannerSetScanLocation,
    ScannerScanLocation,
    CharacterSetWhitespaceAndNewline,
    CharacterSetWhitespace,
    CharacterSetNewline,
    CharacterSetLetter,
    CharacterSetWithCharactersInString,
    CharacterSetWithRange,
    CharacterSetCharacterIsMember,
    FontName,
    FontPointSize,
    SetWithObjects,
    SetAddObject,
    StringSubstringToIndex,
    Lock,
    Unlock,
    TryLock,
    ImageWithCgImage,
    ImageCgImage,
    ImageSize,
    XmlInit,
    XmlRoot,
    XmlAttributes,
    XmlChildCount,
    XmlChildAt,
    XmlChildren,
    XmlElementsForName,
    XmlAttributeForName,
    XmlName,
    XmlStringValue,
    XmlKind,
    SetCount,
    SetAnyObject,
    SetAllObjects,
    SetContainsObject,
    EventAllTouches,
    TouchPhase,
    TouchTapCount,
    TouchView,
}

/// Side effects the prototype UIKit layer reports to its host, so tests can
/// assert "a window became visible" without a renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEffect {
    WindowCreated(u64),
    WindowBecameVisible(u64),
    SubviewAdded { parent: u64, child: u64 },
    ApplicationCreated(u64),
}

/// The outcome of resolving `objc_msgSend` for one receiver/selector pair.
#[derive(Debug, Clone)]
pub enum Dispatch64 {
    Native {
        class: String,
        method: NativeMethod,
        class_address: u64,
        receiver_is_class: bool,
    },
    Guest {
        class: String,
        imp: u64,
    },
    Unknown {
        class: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageCall {
    pub receiver: u64,
    pub class: String,
    pub selector: String,
    pub class_method: bool,
}

#[derive(Debug, Clone)]
pub enum XmlObject {
    Document(u64),
    Node { doc: u64, index: usize },
    Attribute { name: String, value: String },
}

pub struct ImageInfo {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub alpha_info: u32,
}

#[derive(Debug, Clone)]
pub struct TouchInfo {
    pub view: u64,
    pub location: (f64, f64),
    pub phase: u64,
    pub tap_count: u64,
    pub timestamp: f64,
}

#[derive(Debug, Clone)]
pub struct InvocationInfo {
    pub signature: u64,
    pub target: u64,
    pub selector: u64,
    pub args: std::collections::HashMap<usize, u64>,
}

pub(crate) fn debug_guest_calls(class: &str) -> bool {
    if std::env::var("POMEHLE_ARM64_GUEST_TRACE").as_deref() == Ok("1") {
        return true;
    }
    let Ok(filter) = std::env::var("POMEHLE_ARM64_GUEST_TRACE_FILTER") else {
        return false;
    };
    filter
        .split(',')
        .map(str::trim)
        .any(|name| !name.is_empty() && class.contains(name))
}

fn debug_objc_class(class: &str) -> bool {
    let Ok(filter) = std::env::var("POMEHLE_ARM64_OBJC_TRACE") else {
        return false;
    };
    filter
        .split(',')
        .map(str::trim)
        .any(|name| !name.is_empty() && class.contains(name))
}

pub struct Objc64Runtime {
    classes: HashMap<String, Class64>,
    class_by_address: HashMap<u64, String>,
    selectors: HashMap<u64, String>,
    objects: HashMap<u64, String>,
    native: HashMap<(String, String, bool), NativeMethod>,
    interned_selectors: HashMap<String, u64>,
    singletons: HashMap<String, u64>,
    next_alloc: u64,
    arena_end: u64,
    /// Messages in call order, for evidence/reporting.
    pub calls: Vec<MessageCall>,
    /// UIKit-ish effects observed by native methods.
    pub effects: Vec<HostEffect>,
    application_delegate: Option<u64>,
    /// Missing selectors, keyed by `+selector` / `-selector`, for evidence.
    unrecognized: BTreeMap<String, usize>,
    eagl_current: Option<u64>,
    eagl_api: u64,
    eagl_drawable_size: (u32, u32),
    /// `UIInterfaceOrientation` reported to the guest. Defaults to portrait,
    /// matching the original prototype, and is switched to landscape by the
    /// session when Info.plist/`_screenDimensions` say the app is landscape.
    status_bar_orientation: i64,
    eagl_presents: usize,
    layers: HashMap<u64, u64>,
    numbers: HashMap<u64, u64>,
    number_floats: HashMap<u64, f64>,
    dictionaries: HashMap<u64, Vec<(u64, u64)>>,
    arrays: HashMap<u64, Vec<u64>>,
    sets: HashMap<u64, Vec<u64>>,
    touches: HashMap<u64, TouchInfo>,
    events: HashMap<u64, u64>,
    method_signatures: HashMap<u64, u64>,
    invocations: HashMap<u64, InvocationInfo>,
    urls: HashMap<u64, String>,
    bundle_path: Option<String>,
    views: HashMap<u64, u64>,
    windows: Vec<u64>,
    enumerators: HashMap<u64, Enumerator64>,
    datas: HashMap<u64, Vec<u8>>,
    images: HashMap<u64, ImageInfo>,
    xml_documents: HashMap<u64, XmlDocument>,
    xml_objects: HashMap<u64, XmlObject>,
    scanners: HashMap<u64, Scanner64>,
    character_sets: HashMap<u64, String>,
    fonts: HashMap<u64, Font64>,
    native_stack_pointer: u64,
    data_pointers: HashMap<u64, u64>,
    fast_enum_mutations: u64,
}

struct Font64 {
    name: String,
    size: f32,
}

struct Scanner64 {
    chars: Vec<char>,
    location: usize,
    skip_chars: Vec<char>,
    skip_object: u64,
}

#[derive(Clone)]
struct Enumerator64 {
    objects: Vec<u64>,
    index: usize,
}

impl Objc64Runtime {
    /// The `.app` directory used by `+[NSBundle mainBundle]`. Tests that boot
    /// a thin executable leave this unset and get the current directory.
    pub fn set_bundle_path(&mut self, path: impl Into<String>) {
        self.bundle_path = Some(path.into());
    }

    pub fn new(mem: &mut Mem64) -> Result<Self, String> {
        mem.map_zeroed_range(OBJC64_ARENA_BASE, OBJC64_ARENA_SIZE)
            .map_err(|e| format!("Could not map ObjC arena: {e}"))?;
        Ok(Self {
            classes: HashMap::new(),
            class_by_address: HashMap::new(),
            selectors: HashMap::new(),
            objects: HashMap::new(),
            native: HashMap::new(),
            interned_selectors: HashMap::new(),
            singletons: HashMap::new(),
            next_alloc: OBJC64_ARENA_BASE,
            arena_end: OBJC64_ARENA_BASE + OBJC64_ARENA_SIZE,
            calls: Vec::new(),
            effects: Vec::new(),
            application_delegate: None,
            unrecognized: BTreeMap::new(),
            eagl_current: None,
            eagl_api: 0,
            eagl_drawable_size: (320, 480),
            status_bar_orientation: 1,
            eagl_presents: 0,
            layers: HashMap::new(),
            numbers: HashMap::new(),
            number_floats: HashMap::new(),
            dictionaries: HashMap::new(),
            arrays: HashMap::new(),
            sets: HashMap::new(),
            touches: HashMap::new(),
            events: HashMap::new(),
            method_signatures: HashMap::new(),
            invocations: HashMap::new(),
            urls: HashMap::new(),
            bundle_path: None,
            views: HashMap::new(),
            windows: Vec::new(),
            enumerators: HashMap::new(),
            datas: HashMap::new(),
            images: HashMap::new(),
            xml_documents: HashMap::new(),
            xml_objects: HashMap::new(),
            scanners: HashMap::new(),
            character_sets: HashMap::new(),
            fonts: HashMap::new(),
            native_stack_pointer: 0,
            data_pointers: HashMap::new(),
            fast_enum_mutations: 0,
        })
    }

    fn alloc(&mut self, size: u64, align: u64) -> Result<u64, String> {
        let align = align.max(8);
        let start = self.next_alloc.div_ceil(align) * align;
        let end = start
            .checked_add(size)
            .ok_or("ObjC arena allocation overflow")?;
        if end > self.arena_end {
            return Err("ObjC arena exhausted".into());
        }
        self.next_alloc = end;
        Ok(start)
    }

    /// Create a class object for a host-implemented class. Real images get
    /// their own `class_t` from `__objc_classlist`, but NSObject and friends
    /// have no image behind them.
    pub fn register_hle_class(
        &mut self,
        name: &str,
        superclass: Option<&str>,
    ) -> Result<u64, String> {
        if let Some(existing) = self.classes.get(name) {
            return Ok(existing.address);
        }
        let super_address = match superclass {
            Some(parent) => Some(
                self.classes
                    .get(parent)
                    .ok_or_else(|| format!("Superclass {parent} must be registered first"))?
                    .address,
            ),
            None => None,
        };
        let class_address = self.alloc(40, 8)?;
        let metaclass_address = self.alloc(40, 8)?;
        let instance_size = match name {
            "NSString" | "__NSCFConstantString" => 32,
            _ => DEFAULT_INSTANCE_SIZE,
        };
        let mut class = Class64 {
            name: name.to_string(),
            address: class_address,
            metaclass: metaclass_address,
            superclass: super_address,
            instance_methods: Vec::new(),
            class_methods: Vec::new(),
            instance_size,
            is_stub: false,
        };
        // Native methods are inherited through the superclass chain, so a
        // subclass only needs its own overrides. NSObject gets the base set.
        if name == "NSObject" {
            for (selector, method, is_class) in [
                ("alloc", NativeMethod::Alloc, true),
                ("new", NativeMethod::New, true),
                ("init", NativeMethod::Init, false),
                ("release", NativeMethod::Release, false),
                ("retain", NativeMethod::Retain, false),
                ("autorelease", NativeMethod::Autorelease, false),
                ("dealloc", NativeMethod::Dealloc, false),
                ("self", NativeMethod::SelfMethod, false),
                ("class", NativeMethod::ClassMethod, false),
                ("initWithCoder:", NativeMethod::Init, false),
                (
                    "respondsToSelector:",
                    NativeMethod::RespondsToSelector,
                    false,
                ),
                (
                    "respondsToSelector:",
                    NativeMethod::RespondsToSelector,
                    true,
                ),
                ("isSubclassOfClass:", NativeMethod::IsSubclass, true),
                ("isKindOfClass:", NativeMethod::IsKindOfClass, false),
            ] {
                class.instance_methods.push(Method64 {
                    name: selector.to_string(),
                    types: String::new(),
                    imp: 0,
                });
                if is_class {
                    class.class_methods.push(Method64 {
                        name: selector.to_string(),
                        types: String::new(),
                        imp: 0,
                    });
                }
                self.native
                    .insert((name.to_string(), selector.to_string(), is_class), method);
            }
            for selector in ["class", "self"] {
                class.class_methods.push(Method64 {
                    name: selector.to_string(),
                    types: String::new(),
                    imp: 0,
                });
                self.native.insert(
                    (name.to_string(), selector.to_string(), true),
                    NativeMethod::ClassMethod,
                );
            }
        }
        self.class_by_address
            .insert(class_address, name.to_string());
        self.class_by_address
            .insert(metaclass_address, name.to_string());
        self.classes.insert(name.to_string(), class);

        match name {
            "NSAutoreleasePool" => {
                self.install_native(name, "drain", false, NativeMethod::Drain);
            }
            "UIView" => {
                self.install_native(name, "initWithFrame:", false, NativeMethod::InitWithFrame);
                self.install_native(name, "setFrame:", false, NativeMethod::SetFrame);
                self.install_native(name, "setBounds:", false, NativeMethod::SetFrame);
                self.install_native(name, "addSubview:", false, NativeMethod::AddSubview);
                self.install_native(name, "layer", false, NativeMethod::Layer);
                self.install_native(name, "bounds", false, NativeMethod::Noop);
                self.install_native(name, "frame", false, NativeMethod::Noop);
                self.install_native(name, "contentScaleFactor", false, NativeMethod::Noop);
                self.install_native(
                    name,
                    "setContentScaleFactor:",
                    false,
                    NativeMethod::SetFrame,
                );
                self.install_native(name, "setOpaque:", false, NativeMethod::SetFrame);
                self.install_native(name, "isOpaque", false, NativeMethod::Noop);
                self.install_native(name, "setMultipleTouchEnabled:", false, NativeMethod::Noop);
                self.install_native(
                    name,
                    "setUserInteractionEnabled:",
                    false,
                    NativeMethod::Noop,
                );
                self.install_native(name, "setNeedsDisplay", false, NativeMethod::Noop);
            }
            "UIViewController" => {
                self.install_native(name, "view", false, NativeMethod::View);
                self.install_native(name, "setView:", false, NativeMethod::SetView);
                self.install_native(name, "initWithNibName:bundle:", false, NativeMethod::Noop);
                self.install_native(
                    name,
                    "shouldAutorotateToInterfaceOrientation:",
                    false,
                    NativeMethod::ShouldAutorotate,
                );
            }
            "EAGLContext" => {
                self.install_native(name, "initWithAPI:", false, NativeMethod::EaglInitWithApi);
                self.install_native(
                    name,
                    "initWithAPI:sharegroup:",
                    false,
                    NativeMethod::EaglInitWithApi,
                );
                self.install_native(
                    name,
                    "setCurrentContext:",
                    true,
                    NativeMethod::EaglSetCurrent,
                );
                self.install_native(name, "currentContext", true, NativeMethod::EaglCurrent);
                self.install_native(
                    name,
                    "renderbufferStorage:fromDrawable:",
                    false,
                    NativeMethod::EaglRenderbufferStorage,
                );
                self.install_native(
                    name,
                    "presentRenderbuffer:",
                    false,
                    NativeMethod::EaglPresent,
                );
                self.install_native(name, "sharegroup", false, NativeMethod::Noop);
            }
            "CAEAGLLayer" => {
                for selector in [
                    "setOpaque:",
                    "isOpaque",
                    "setDrawableProperties:",
                    "drawableProperties",
                    "setContentsScale:",
                    "contentsScale",
                    "setBounds:",
                    "bounds",
                    "setFrame:",
                    "frame",
                    "setNeedsDisplay",
                    "display",
                ] {
                    self.install_native(name, selector, false, NativeMethod::Noop);
                }
            }
            "UIScreen" => {
                self.install_native(name, "mainScreen", true, NativeMethod::ScreenMain);
                for selector in ["bounds", "applicationFrame", "scale"] {
                    self.install_native(name, selector, false, NativeMethod::Noop);
                }
            }
            "NSTimer" => {
                self.install_native(
                    name,
                    "scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:",
                    true,
                    NativeMethod::TimerScheduled,
                );
                self.install_native(name, "invalidate", false, NativeMethod::Noop);
            }
            "NSThread" => {
                self.install_native(name, "sleepForTimeInterval:", true, NativeMethod::Noop);
                self.install_native(name, "mainThread", true, NativeMethod::MainThread);
                self.install_native(
                    name,
                    "detachNewThreadSelector:toTarget:withObject:",
                    true,
                    NativeMethod::Zero,
                );
            }
            "UIWindow" => {
                self.install_native(
                    name,
                    "makeKeyAndVisible",
                    false,
                    NativeMethod::MakeKeyAndVisible,
                );
                self.install_native(
                    name,
                    "setRootViewController:",
                    false,
                    NativeMethod::SetRootViewController,
                );
                self.install_native(name, "rootViewController", false, NativeMethod::View);
            }
            "UIApplication" => {
                self.install_native(
                    name,
                    "sharedApplication",
                    true,
                    NativeMethod::SharedApplication,
                );
                self.install_native(name, "delegate", false, NativeMethod::ApplicationDelegate);
                self.install_native(name, "keyWindow", false, NativeMethod::KeyWindow);
                self.install_native(name, "windows", false, NativeMethod::Windows);
                self.install_native(name, "isStatusBarHidden", false, NativeMethod::Zero);
                self.install_native(
                    name,
                    "statusBarOrientation",
                    false,
                    NativeMethod::StatusBarOrientation,
                );
                self.install_native(name, "setStatusBarOrientation:", false, NativeMethod::Noop);
                self.install_native(
                    name,
                    "setStatusBarHidden:animated:",
                    false,
                    NativeMethod::Noop,
                );
                self.install_native(name, "setStatusBarHidden:", false, NativeMethod::Noop);
                self.install_native(name, "setStatusBarStyle:", false, NativeMethod::Noop);
                self.install_native(name, "setIdleTimerDisabled:", false, NativeMethod::Noop);
                self.install_native(
                    name,
                    "setApplicationIconBadgeNumber:",
                    false,
                    NativeMethod::Noop,
                );
                self.install_native(
                    name,
                    "registerForRemoteNotificationTypes:",
                    false,
                    NativeMethod::Zero,
                );
                self.install_native(
                    name,
                    "unregisterForRemoteNotifications",
                    false,
                    NativeMethod::Noop,
                );
            }
            "NSString" => {
                self.install_native(
                    name,
                    "stringWithUTF8String:",
                    true,
                    NativeMethod::StringWithUtf8,
                );
                self.install_native(name, "stringWithFormat:", true, NativeMethod::StringFormat);
                self.install_native(
                    name,
                    "initWithFormat:",
                    false,
                    NativeMethod::StringInitFormat,
                );
                self.install_native(
                    name,
                    "stringWithContentsOfFile:",
                    true,
                    NativeMethod::StringWithContents,
                );
                self.install_native(
                    name,
                    "stringWithContentsOfFile:encoding:error:",
                    true,
                    NativeMethod::StringWithContents,
                );
                self.install_native(
                    name,
                    "initWithContentsOfFile:encoding:error:",
                    false,
                    NativeMethod::StringWithContents,
                );
                self.install_native(
                    name,
                    "pathExtension",
                    false,
                    NativeMethod::StringPathExtension,
                );
                self.install_native(
                    name,
                    "stringByDeletingPathExtension",
                    false,
                    NativeMethod::StringDeleteExtension,
                );
                self.install_native(
                    name,
                    "lastPathComponent",
                    false,
                    NativeMethod::StringLastPath,
                );
                self.install_native(
                    name,
                    "stringByDeletingLastPathComponent",
                    false,
                    NativeMethod::StringDeleteLastPath,
                );
                self.install_native(
                    name,
                    "stringByAppendingPathExtension:",
                    false,
                    NativeMethod::StringAppendExtension,
                );
                self.install_native(
                    name,
                    "initWithBytes:length:encoding:",
                    false,
                    NativeMethod::StringInitBytes,
                );
                self.install_native(
                    name,
                    "initWithString:",
                    false,
                    NativeMethod::StringInitString,
                );
                self.install_native(
                    name,
                    "getBytes:maxLength:usedLength:encoding:options:range:remainingRange:",
                    false,
                    NativeMethod::StringGetBytes,
                );
                self.install_native(name, "length", false, NativeMethod::StringLength);
                self.install_native(name, "UTF8String", false, NativeMethod::StringUtf8Ptr);
                self.install_native(name, "cString", false, NativeMethod::StringUtf8Ptr);
                self.install_native(
                    name,
                    "cStringUsingEncoding:",
                    false,
                    NativeMethod::StringUtf8Ptr,
                );
                self.install_native(name, "isEqualToString:", false, NativeMethod::StringEquals);
                self.install_native(name, "isEqual:", false, NativeMethod::StringEquals);
                self.install_native(
                    name,
                    "stringByAppendingPathComponent:",
                    false,
                    NativeMethod::StringAppendPath,
                );
                self.install_native(
                    name,
                    "stringByAppendingString:",
                    false,
                    NativeMethod::StringAppend,
                );
                self.install_native(
                    name,
                    "stringByAppendingFormat:",
                    false,
                    NativeMethod::StringAppendFormat,
                );
                self.install_native(name, "hasPrefix:", false, NativeMethod::StringHasPrefix);
                self.install_native(name, "hasSuffix:", false, NativeMethod::StringHasPrefix);
                self.install_native(
                    name,
                    "componentsSeparatedByString:",
                    false,
                    NativeMethod::StringComponents,
                );
                self.install_native(name, "compare:", false, NativeMethod::StringCompare);
                self.install_native(name, "compare:options:", false, NativeMethod::StringCompare);
                self.install_native(
                    name,
                    "caseInsensitiveCompare:",
                    false,
                    NativeMethod::StringCompare,
                );
                self.install_native(
                    name,
                    "stringByReplacingOccurrencesOfString:withString:",
                    false,
                    NativeMethod::StringReplace,
                );
                self.install_native(name, "copy", false, NativeMethod::StringCopy);
                self.install_native(name, "mutableCopy", false, NativeMethod::StringCopy);
                self.install_native(
                    name,
                    "dataUsingEncoding:",
                    false,
                    NativeMethod::StringDataUsingEncoding,
                );
                self.install_native(name, "hash", false, NativeMethod::Hash);
                self.install_native(
                    name,
                    "substringFromIndex:",
                    false,
                    NativeMethod::StringSubstringFromIndex,
                );
                self.install_native(
                    name,
                    "substringToIndex:",
                    false,
                    NativeMethod::StringSubstringToIndex,
                );
                self.install_native(name, "intValue", false, NativeMethod::StringIntValue);
                self.install_native(name, "integerValue", false, NativeMethod::StringIntValue);
                self.install_native(name, "floatValue", false, NativeMethod::StringFloatValue);
                self.install_native(name, "doubleValue", false, NativeMethod::StringDoubleValue);
                self.install_native(name, "longLongValue", false, NativeMethod::StringIntValue);
                self.install_native(
                    name,
                    "unsignedIntValue",
                    false,
                    NativeMethod::StringIntValue,
                );
                self.install_native(name, "description", false, NativeMethod::StringDescription);
            }
            "NSNumber" => {
                for selector in [
                    "numberWithBool:",
                    "numberWithUnsignedLongLong:",
                    "numberWithUnsignedInteger:",
                    "numberWithUnsignedInt:",
                    "numberWithInt:",
                    "numberWithInteger:",
                    "numberWithLong:",
                    "numberWithLongLong:",
                ] {
                    let method = if selector == "numberWithBool:" {
                        NativeMethod::NumberBool
                    } else {
                        NativeMethod::NumberU64
                    };
                    self.install_native(name, selector, true, method);
                }
                self.install_native(name, "boolValue", false, NativeMethod::NumberBoolValue);
                self.install_native(
                    name,
                    "unsignedLongLongValue",
                    false,
                    NativeMethod::NumberU64Value,
                );
                self.install_native(
                    name,
                    "unsignedIntegerValue",
                    false,
                    NativeMethod::NumberU64Value,
                );
                self.install_native(name, "intValue", false, NativeMethod::NumberIntValue);
                self.install_native(name, "integerValue", false, NativeMethod::NumberIntValue);
                self.install_native(name, "floatValue", false, NativeMethod::NumberFloatValue);
                self.install_native(name, "doubleValue", false, NativeMethod::NumberDoubleValue);
                // The narrower accessors all read the same stored value; the
                // guest only ever sees the low bits it asked for.
                for selector in [
                    "unsignedIntValue",
                    "unsignedLongValue",
                    "unsignedCharValue",
                    "unsignedShortValue",
                ] {
                    self.install_native(name, selector, false, NativeMethod::NumberU64Value);
                }
                for selector in ["longValue", "longLongValue", "charValue", "shortValue"] {
                    self.install_native(name, selector, false, NativeMethod::NumberIntValue);
                }
                self.install_native(name, "stringValue", false, NativeMethod::NumberDescription);
                for selector in [
                    "initWithInt:",
                    "initWithInteger:",
                    "initWithUnsignedInt:",
                    "initWithUnsignedInteger:",
                    "initWithLong:",
                    "initWithLongLong:",
                    "initWithUnsignedLongLong:",
                ] {
                    self.install_native(name, selector, false, NativeMethod::NumberInitU64);
                }
                self.install_native(name, "initWithBool:", false, NativeMethod::NumberInitU64);
                self.install_native(name, "description", false, NativeMethod::NumberDescription);
            }
            "NSDictionary" | "NSMutableDictionary" => {
                self.install_native(
                    name,
                    "dictionaryWithObjectsAndKeys:",
                    true,
                    NativeMethod::DictWithObjects,
                );
                self.install_native(name, "dictionary", true, NativeMethod::DictEmpty);
                self.install_native(
                    name,
                    "dictionaryWithContentsOfFile:",
                    true,
                    NativeMethod::DictEmpty,
                );
                self.install_native(name, "objectForKey:", false, NativeMethod::DictGet);
                self.install_native(name, "valueForKey:", false, NativeMethod::DictGet);
                self.install_native(
                    name,
                    "objectForKeyedSubscript:",
                    false,
                    NativeMethod::DictGet,
                );
                self.install_native(name, "setObject:forKey:", false, NativeMethod::DictSet);
                self.install_native(name, "setValue:forKey:", false, NativeMethod::DictSet);
                self.install_native(
                    name,
                    "setObject:forKeyedSubscript:",
                    false,
                    NativeMethod::DictSet,
                );
                self.install_native(name, "count", false, NativeMethod::DictCount);
                self.install_native(name, "allKeys", false, NativeMethod::DictAllKeys);
                self.install_native(name, "removeObjectForKey:", false, NativeMethod::DictRemove);
                self.install_native(name, "removeAllObjects", false, NativeMethod::DictRemoveAll);
                self.install_native(
                    name,
                    "dictionaryWithCapacity:",
                    true,
                    NativeMethod::DictEmpty,
                );
                self.install_native(name, "initWithCapacity:", false, NativeMethod::DictEmpty);
                self.install_native(name, "initWithDictionary:", false, NativeMethod::DictEmpty);
                self.install_native(name, "mutableCopy", false, NativeMethod::DictEmpty);
                self.install_native(name, "resourceId", false, NativeMethod::Zero);
                self.install_native(
                    name,
                    "objectEnumerator",
                    false,
                    NativeMethod::ObjectEnumerator,
                );
                self.install_native(name, "keyEnumerator", false, NativeMethod::KeyEnumerator);
                self.install_native(
                    name,
                    "countByEnumeratingWithState:objects:count:",
                    false,
                    NativeMethod::FastEnumerate,
                );
            }
            "NSSet" | "NSMutableSet" => {
                self.install_native(name, "setWithObjects:", true, NativeMethod::SetWithObjects);
                self.install_native(name, "addObject:", false, NativeMethod::SetAddObject);
                self.install_native(name, "count", false, NativeMethod::SetCount);
                self.install_native(name, "anyObject", false, NativeMethod::SetAnyObject);
                self.install_native(name, "allObjects", false, NativeMethod::SetAllObjects);
                self.install_native(
                    name,
                    "containsObject:",
                    false,
                    NativeMethod::SetContainsObject,
                );
                self.install_native(
                    name,
                    "objectEnumerator",
                    false,
                    NativeMethod::ObjectEnumerator,
                );
            }
            "UIEvent" => {
                self.install_native(name, "allTouches", false, NativeMethod::EventAllTouches);
            }
            "UITouch" => {
                self.install_native(name, "phase", false, NativeMethod::TouchPhase);
                self.install_native(name, "tapCount", false, NativeMethod::TouchTapCount);
                self.install_native(name, "view", false, NativeMethod::TouchView);
            }
            "NSArray" | "NSMutableArray" => {
                self.install_native(name, "array", true, NativeMethod::ArrayEmpty);
                self.install_native(name, "arrayWithObjects:", true, NativeMethod::ArrayAdd);
                self.install_native(name, "count", false, NativeMethod::ArrayCount);
                self.install_native(name, "objectAtIndex:", false, NativeMethod::ArrayObjectAt);
                self.install_native(name, "addObject:", false, NativeMethod::ArrayAdd);
                self.install_native(name, "lastObject", false, NativeMethod::ArrayLastObject);
                self.install_native(
                    name,
                    "removeLastObject",
                    false,
                    NativeMethod::ArrayRemoveLastObject,
                );
                self.install_native(
                    name,
                    "removeAllObjects",
                    false,
                    NativeMethod::ArrayRemoveAll,
                );
                self.install_native(name, "initWithCapacity:", false, NativeMethod::ArrayEmpty);
                self.install_native(name, "mutableCopy", false, NativeMethod::ArrayEmpty);
                self.install_native(
                    name,
                    "makeObjectsPerformSelector:",
                    false,
                    NativeMethod::Zero,
                );
                self.install_native(name, "resourceId", false, NativeMethod::Zero);
                self.install_native(
                    name,
                    "objectEnumerator",
                    false,
                    NativeMethod::ObjectEnumerator,
                );
                self.install_native(
                    name,
                    "countByEnumeratingWithState:objects:count:",
                    false,
                    NativeMethod::FastEnumerate,
                );
                self.install_native(name, "containsObject:", false, NativeMethod::ContainsObject);
                self.install_native(name, "sortUsingSelector:", false, NativeMethod::Zero);
                // Mutating array API. Fieldrunners removes dead enemies,
                // finished projectiles and sold towers every frame, and its
                // enemies read their own path nodes through
                // `-unsignedIntValue`, so both halves have to exist before the
                // first wave can walk.
                self.install_native(
                    name,
                    "removeObjectAtIndex:",
                    false,
                    NativeMethod::ArrayRemoveAtIndex,
                );
                self.install_native(
                    name,
                    "removeObject:",
                    false,
                    NativeMethod::ArrayRemoveObject,
                );
                self.install_native(
                    name,
                    "insertObject:atIndex:",
                    false,
                    NativeMethod::ArrayInsertAtIndex,
                );
                self.install_native(
                    name,
                    "replaceObjectAtIndex:withObject:",
                    false,
                    NativeMethod::ArrayReplaceAtIndex,
                );
                self.install_native(
                    name,
                    "indexOfObject:",
                    false,
                    NativeMethod::ArrayIndexOfObject,
                );
                self.install_native(
                    name,
                    "exchangeObjectAtIndex:withObjectAtIndex:",
                    false,
                    NativeMethod::ArrayExchange,
                );
                self.install_native(
                    name,
                    "addObjectsFromArray:",
                    false,
                    NativeMethod::ArrayAddObjectsFromArray,
                );
                self.install_native(
                    name,
                    "removeObjectsInArray:",
                    false,
                    NativeMethod::ArrayRemoveObjectsInArray,
                );
                self.install_native(name, "firstObject", false, NativeMethod::ArrayFirstObject);
            }
            "CXMLDocument" => {
                self.install_native(
                    name,
                    "initWithContentsOfURL:options:error:",
                    false,
                    NativeMethod::XmlInit,
                );
                self.install_native(
                    name,
                    "initWithData:options:error:",
                    false,
                    NativeMethod::XmlInit,
                );
                self.install_native(
                    name,
                    "initWithXMLString:options:error:",
                    false,
                    NativeMethod::XmlInit,
                );
                self.install_native(name, "rootElement", false, NativeMethod::XmlRoot);
            }
            "CXMLElement" | "CXMLNode" => {
                self.install_native(name, "name", false, NativeMethod::XmlName);
                self.install_native(name, "attributes", false, NativeMethod::XmlAttributes);
                self.install_native(name, "childCount", false, NativeMethod::XmlChildCount);
                self.install_native(name, "childAtIndex:", false, NativeMethod::XmlChildAt);
                self.install_native(name, "children", false, NativeMethod::XmlChildren);
                self.install_native(
                    name,
                    "elementsForName:",
                    false,
                    NativeMethod::XmlElementsForName,
                );
                self.install_native(
                    name,
                    "attributeForName:",
                    false,
                    NativeMethod::XmlAttributeForName,
                );
                self.install_native(name, "stringValue", false, NativeMethod::XmlStringValue);
            }
            "UIImage" => {
                self.install_native(
                    name,
                    "imageWithContentsOfFile:",
                    true,
                    NativeMethod::ImageWithContents,
                );
                self.install_native(
                    name,
                    "imageWithCGImage:",
                    true,
                    NativeMethod::ImageWithCgImage,
                );
                self.install_native(name, "CGImage", false, NativeMethod::ImageCgImage);
                self.install_native(name, "size", false, NativeMethod::ImageSize);
            }
            "NSBundle" => {
                self.install_native(name, "mainBundle", true, NativeMethod::BundleMain);
                self.install_native(name, "bundleWithPath:", true, NativeMethod::BundleMain);
                self.install_native(name, "bundlePath", false, NativeMethod::BundlePath);
                self.install_native(name, "resourcePath", false, NativeMethod::BundlePath);
                self.install_native(
                    name,
                    "pathForResource:ofType:",
                    false,
                    NativeMethod::BundleResourcePath,
                );
                self.install_native(
                    name,
                    "pathForResource:ofType:inDirectory:",
                    false,
                    NativeMethod::BundleResourcePath,
                );
                self.install_native(
                    name,
                    "localizedStringForKey:value:table:",
                    false,
                    NativeMethod::BundleLocalizedString,
                );
                self.install_native(name, "infoDictionary", false, NativeMethod::InfoDictionary);
                self.install_native(
                    name,
                    "loadNibNamed:owner:options:",
                    false,
                    NativeMethod::LoadNib,
                );
            }
            "NSUserDefaults" => {
                self.install_native(
                    name,
                    "standardUserDefaults",
                    true,
                    NativeMethod::DefaultsStandard,
                );
                self.install_native(name, "stringForKey:", false, NativeMethod::DefaultsGet);
                self.install_native(name, "objectForKey:", false, NativeMethod::DefaultsGet);
                self.install_native(name, "boolForKey:", false, NativeMethod::NumberU64Value);
                self.install_native(name, "integerForKey:", false, NativeMethod::NumberU64Value);
                self.install_native(name, "setObject:forKey:", false, NativeMethod::DefaultsSet);
                self.install_native(name, "setInteger:forKey:", false, NativeMethod::SetInteger);
                self.install_native(name, "setBool:forKey:", false, NativeMethod::SetInteger);
                self.install_native(name, "floatForKey:", false, NativeMethod::NumberU64Value);
                self.install_native(
                    name,
                    "registerDefaults:",
                    false,
                    NativeMethod::DefaultsRegister,
                );
                self.install_native(name, "synchronize", false, NativeMethod::DefaultsSync);
            }
            "NSFileManager" => {
                self.install_native(name, "defaultManager", true, NativeMethod::FileManager);
                self.install_native(name, "fileExistsAtPath:", false, NativeMethod::FileExists);
                self.install_native(
                    name,
                    "fileAttributesAtPath:traverseLink:",
                    false,
                    NativeMethod::FileAttributes,
                );
                self.install_native(name, "contentsAtPath:", false, NativeMethod::FileContents);
                self.install_native(
                    name,
                    "createFileAtPath:contents:attributes:",
                    false,
                    NativeMethod::CreateFile,
                );
            }
            "NSURL" => {
                self.install_native(name, "fileURLWithPath:", true, NativeMethod::UrlFile);
                self.install_native(
                    name,
                    "fileURLWithPath:isDirectory:",
                    true,
                    NativeMethod::UrlFile,
                );
                self.install_native(name, "URLWithString:", true, NativeMethod::UrlWithString);
                self.install_native(name, "path", false, NativeMethod::BundlePath);
                self.install_native(name, "absoluteString", false, NativeMethod::BundlePath);
                self.install_native(name, "host", false, NativeMethod::UrlHost);
            }
            "NSDate" => {
                self.install_native(name, "date", true, NativeMethod::DateNow);
                self.install_native(
                    name,
                    "dateWithTimeIntervalSinceNow:",
                    true,
                    NativeMethod::DateWithTimeIntervalSinceNow,
                );
                self.install_native(
                    name,
                    "dateWithTimeIntervalSince1970:",
                    true,
                    NativeMethod::DateWithTimeIntervalSince1970,
                );
                self.install_native(
                    name,
                    "timeIntervalSince1970",
                    false,
                    NativeMethod::DateInterval,
                );
                self.install_native(
                    name,
                    "timeIntervalSinceDate:",
                    false,
                    NativeMethod::TimeIntervalSinceDate,
                );
            }
            "NSNotificationCenter" => {
                self.install_native(
                    name,
                    "defaultCenter",
                    true,
                    NativeMethod::NotificationCenter,
                );
                self.install_native(
                    name,
                    "addObserver:selector:name:object:",
                    false,
                    NativeMethod::NotificationAdd,
                );
                self.install_native(name, "removeObserver:", false, NativeMethod::Noop);
                self.install_native(
                    name,
                    "postNotificationName:object:userInfo:",
                    false,
                    NativeMethod::PostNotification,
                );
                self.install_native(
                    name,
                    "postNotificationName:object:",
                    false,
                    NativeMethod::PostNotification,
                );
            }
            "UIDevice" => {
                self.install_native(name, "currentDevice", true, NativeMethod::DeviceCurrent);
                self.install_native(
                    name,
                    "systemVersion",
                    false,
                    NativeMethod::DeviceSystemVersion,
                );
                self.install_native(name, "model", false, NativeMethod::DeviceModel);
                self.install_native(name, "systemName", false, NativeMethod::SystemName);
                self.install_native(
                    name,
                    "userInterfaceIdiom",
                    false,
                    NativeMethod::NumberU64Value,
                );
            }
            "NSKeyedUnarchiver" => {
                self.install_native(
                    name,
                    "unarchiveObjectWithData:",
                    true,
                    NativeMethod::KeyedUnarchive,
                );
                self.install_native(
                    name,
                    "unarchiveObjectWithFile:",
                    true,
                    NativeMethod::KeyedUnarchive,
                );
            }
            "NSKeyedArchiver" => {
                self.install_native(
                    name,
                    "archivedDataWithRootObject:",
                    true,
                    NativeMethod::KeyedArchive,
                );
                self.install_native(
                    name,
                    "archiveRootObject:toFile:",
                    true,
                    NativeMethod::KeyedArchive,
                );
            }
            "NSNull" => {
                self.install_native(name, "null", true, NativeMethod::Null);
            }
            "NSError" => {
                self.install_native(
                    name,
                    "errorWithDomain:code:userInfo:",
                    true,
                    NativeMethod::Zero,
                );
                self.install_native(name, "domain", false, NativeMethod::Zero);
                self.install_native(name, "userInfo", false, NativeMethod::Zero);
                self.install_native(name, "code", false, NativeMethod::Zero);
            }
            "UIUserNotificationSettings" => {
                self.install_native(
                    name,
                    "settingsForTypes:categories:",
                    true,
                    NativeMethod::Zero,
                );
            }
            "UINavigationController" => {
                self.install_native(
                    name,
                    "initWithRootViewController:",
                    false,
                    NativeMethod::Noop,
                );
                self.install_native(
                    name,
                    "initWithNavigationBarClass:toolbarClass:",
                    false,
                    NativeMethod::Noop,
                );
                self.install_native(
                    name,
                    "pushViewController:animated:",
                    false,
                    NativeMethod::Noop,
                );
                self.install_native(name, "navigationBar", false, NativeMethod::View);
                self.install_native(
                    name,
                    "setNavigationBarHidden:animated:",
                    false,
                    NativeMethod::Noop,
                );
            }
            "NSLocale" => {
                self.install_native(name, "currentLocale", true, NativeMethod::CurrentLocale);
                self.install_native(
                    name,
                    "localeIdentifier",
                    false,
                    NativeMethod::LocaleIdentifier,
                );
            }
            "NSData" => {
                self.install_native(name, "data", true, NativeMethod::DataEmpty);
                self.install_native(name, "dataWithData:", true, NativeMethod::DataWithData);
                self.install_native(name, "initWithData:", false, NativeMethod::DataWithData);
                self.install_native(
                    name,
                    "dataWithContentsOfFile:",
                    true,
                    NativeMethod::DataWithContents,
                );
                self.install_native(
                    name,
                    "dataWithContentsOfURL:options:error:",
                    true,
                    NativeMethod::DataWithUrl,
                );
                self.install_native(name, "length", false, NativeMethod::DataLength);
                self.install_native(name, "bytes", false, NativeMethod::DataBytes);
                self.install_native(name, "getBytes:length:", false, NativeMethod::DataGetBytes);
                self.install_native(
                    name,
                    "writeToFile:atomically:",
                    false,
                    NativeMethod::DefaultsSync,
                );
            }
            "NSMutableString" => {
                self.install_native(name, "appendString:", false, NativeMethod::StringAppendTo);
                self.install_native(
                    name,
                    "appendFormat:",
                    false,
                    NativeMethod::StringAppendFormatTo,
                );
                self.install_native(name, "setString:", false, NativeMethod::StringSet);
            }
            "NSMutableData" => {
                self.install_native(name, "data", true, NativeMethod::DataEmpty);
                self.install_native(name, "initWithCapacity:", false, NativeMethod::DataEmpty);
                self.install_native(name, "initWithData:", false, NativeMethod::DataWithData);
                self.install_native(
                    name,
                    "appendBytes:length:",
                    false,
                    NativeMethod::DataAppendBytes,
                );
                self.install_native(name, "appendData:", false, NativeMethod::DataAppendData);
            }
            "NSEnumerator" => {
                self.install_native(name, "nextObject", false, NativeMethod::NextObject);
            }
            "NSLock" => {
                self.install_native(name, "lock", false, NativeMethod::Lock);
                self.install_native(name, "unlock", false, NativeMethod::Unlock);
                self.install_native(name, "tryLock", false, NativeMethod::TryLock);
            }
            "NSScanner" => {
                self.install_native(
                    name,
                    "scannerWithString:",
                    true,
                    NativeMethod::ScannerWithString,
                );
                self.install_native(
                    name,
                    "scanUpToString:intoString:",
                    false,
                    NativeMethod::ScannerScanUpToString,
                );
                self.install_native(
                    name,
                    "scanString:intoString:",
                    false,
                    NativeMethod::ScannerScanString,
                );
                self.install_native(
                    name,
                    "scanUpToCharactersFromSet:intoString:",
                    false,
                    NativeMethod::ScannerScanUpToCharacters,
                );
                self.install_native(
                    name,
                    "scanCharactersFromSet:intoString:",
                    false,
                    NativeMethod::ScannerScanCharacters,
                );
                self.install_native(name, "scanFloat:", false, NativeMethod::ScannerScanFloat);
                self.install_native(name, "scanDouble:", false, NativeMethod::ScannerScanDouble);
                self.install_native(name, "scanInt:", false, NativeMethod::ScannerScanInt);
                self.install_native(
                    name,
                    "scanInteger:",
                    false,
                    NativeMethod::ScannerScanInteger,
                );
                self.install_native(name, "scanHexInt:", false, NativeMethod::ScannerScanHexInt);
                self.install_native(name, "scanIsAtEnd", false, NativeMethod::ScannerIsAtEnd);
                self.install_native(name, "isAtEnd", false, NativeMethod::ScannerIsAtEnd);
                self.install_native(
                    name,
                    "setCharactersToBeSkipped:",
                    false,
                    NativeMethod::ScannerSetCharactersToBeSkipped,
                );
                self.install_native(
                    name,
                    "charactersToBeSkipped",
                    false,
                    NativeMethod::ScannerCharactersToBeSkipped,
                );
                self.install_native(
                    name,
                    "setScanLocation:",
                    false,
                    NativeMethod::ScannerSetScanLocation,
                );
                self.install_native(
                    name,
                    "scanLocation",
                    false,
                    NativeMethod::ScannerScanLocation,
                );
            }
            "UIFont" => {
                self.install_native(name, "fontName", false, NativeMethod::FontName);
                self.install_native(name, "pointSize", false, NativeMethod::FontPointSize);
            }
            "NSCharacterSet" => {
                self.install_native(
                    name,
                    "whitespaceAndNewlineCharacterSet",
                    true,
                    NativeMethod::CharacterSetWhitespaceAndNewline,
                );
                self.install_native(
                    name,
                    "whitespaceCharacterSet",
                    true,
                    NativeMethod::CharacterSetWhitespace,
                );
                self.install_native(
                    name,
                    "newlineCharacterSet",
                    true,
                    NativeMethod::CharacterSetNewline,
                );
                self.install_native(
                    name,
                    "letterCharacterSet",
                    true,
                    NativeMethod::CharacterSetLetter,
                );
                self.install_native(
                    name,
                    "characterSetWithCharactersInString:",
                    true,
                    NativeMethod::CharacterSetWithCharactersInString,
                );
                self.install_native(
                    name,
                    "characterSetWithRange:",
                    true,
                    NativeMethod::CharacterSetWithRange,
                );
                self.install_native(
                    name,
                    "characterIsMember:",
                    false,
                    NativeMethod::CharacterSetCharacterIsMember,
                );
            }
            _ => {}
        }
        Ok(class_address)
    }

    /// Attach a host implementation to a class/selector pair.
    pub fn install_native(
        &mut self,
        class_name: &str,
        selector: &str,
        is_class_method: bool,
        method: NativeMethod,
    ) {
        self.native.insert(
            (
                class_name.to_string(),
                selector.to_string(),
                is_class_method,
            ),
            method,
        );
        if let Some(class) = self.classes.get_mut(class_name) {
            let list = if is_class_method {
                &mut class.class_methods
            } else {
                &mut class.instance_methods
            };
            if !list.iter().any(|existing| existing.name == selector) {
                list.push(Method64 {
                    name: selector.to_string(),
                    types: String::new(),
                    imp: 0,
                });
            }
        }
    }

    pub fn class_address(&self, name: &str) -> Option<u64> {
        self.classes.get(name).map(|class| class.address)
    }

    pub fn class_name_for_address(&self, address: u64) -> Option<&str> {
        self.class_by_address.get(&address).map(String::as_str)
    }

    fn class_is_subclass_of(&self, class_address: u64, parent_address: u64) -> bool {
        let mut current = Some(class_address);
        while let Some(address) = current {
            if address == parent_address {
                return true;
            }
            current = self
                .class_name_for_address(address)
                .and_then(|name| self.classes.get(name))
                .and_then(|class| class.superclass);
        }
        false
    }

    /// Resolve ObjC class symbols during dyld binding. Classes the image
    /// imports but nobody implements become stubs, so messages to them return
    /// nil instead of turning the class pointer into a trampoline.
    pub fn resolve_symbol(&mut self, symbol: &str) -> Option<u64> {
        // Constant CFStrings store this class reference in their isa slot.
        if symbol == "___CFConstantStringClassReference" {
            return self.class_address("__NSCFConstantString");
        }
        if let Some(name) = symbol.strip_prefix("_OBJC_CLASS_$_") {
            if let Some(address) = self.class_address(name) {
                return Some(address);
            }
            return self.stub_class(name).ok();
        }
        if let Some(name) = symbol.strip_prefix("_OBJC_METACLASS_$_") {
            if let Some(address) = self.classes.get(name).map(|class| class.metaclass) {
                return Some(address);
            }
            let address = self.stub_class(name).ok()?;
            let _ = address;
            return self.classes.get(name).map(|class| class.metaclass);
        }
        None
    }

    /// Create a message-absorbing class for an imported-but-missing class.
    pub fn stub_class(&mut self, name: &str) -> Result<u64, String> {
        if let Some(existing) = self.classes.get(name) {
            return Ok(existing.address);
        }
        let class_address = self.alloc(40, 8)?;
        let metaclass_address = self.alloc(40, 8)?;
        let class = Class64 {
            name: name.to_string(),
            address: class_address,
            metaclass: metaclass_address,
            // Unknown imported classes still inherit NSObject's alloc/new/
            // init/release; only their own API is missing.
            superclass: self.classes.get("NSObject").map(|class| class.address),
            instance_methods: Vec::new(),
            class_methods: Vec::new(),
            instance_size: DEFAULT_INSTANCE_SIZE,
            is_stub: true,
        };
        self.class_by_address
            .insert(class_address, name.to_string());
        self.class_by_address
            .insert(metaclass_address, name.to_string());
        self.classes.insert(name.to_string(), class);
        log!("Using stub class {name} (all messages return nil)");
        Ok(class_address)
    }

    /// Re-read `class_t.superclass` after dyld has written classrefs. Classes
    /// are parsed before binding so that `_OBJC_CLASS_$_Foo` resolves to the
    /// real class rather than a stub; that leaves imported superclass pointers
    /// null until this second pass.
    pub fn refresh_superclasses(&mut self, mem: &Mem64) -> Result<(), String> {
        for class in self.classes.values_mut() {
            // Only image classes have a `class_t` in guest memory; HLE and
            // stub classes live in the host-side arena and keep the
            // superclass recorded when they were registered.
            if class.is_stub || class.address >= OBJC64_ARENA_BASE {
                continue;
            }
            let superclass = read_u64(mem, class.address + 8)?;
            class.superclass = if superclass == 0 {
                None
            } else {
                Some(superclass)
            };
        }
        Ok(())
    }

    /// Parse `__objc_classlist` from an image. Call before dyld binding so
    /// class symbols resolve to real classes; call
    /// [`Self::refresh_superclasses`] afterwards to pick up bound superclass
    /// pointers.
    pub fn load_image(&mut self, image: &LoadedImage64, mem: &Mem64) -> Result<usize, String> {
        let section = image
            .sections
            .iter()
            .find(|section| section.sectname == "__objc_classlist")
            .ok_or("Image has no __objc_classlist section")?;
        if section.size % 8 != 0 {
            return Err("__objc_classlist size is not a multiple of 8".into());
        }
        let mut count = 0;
        for i in 0..section.size / 8 {
            let entry = section.addr + i * 8;
            let class_address = read_u64(mem, entry)?;
            if class_address == 0 {
                continue;
            }
            match self.parse_class(class_address, mem) {
                Ok(name) => {
                    count += 1;
                    let _ = name;
                }
                Err(e) => {
                    // One malformed class must not hide the rest; report it
                    // and keep going, like a real runtime skipping a category
                    // whose load failed.
                    log!("Skipping ObjC class at {class_address:#x}: {e}");
                }
            }
        }
        Ok(count)
    }

    /// Parse one 64-bit `class_t`. Public so tests can build metadata by hand.
    pub fn parse_class(&mut self, address: u64, mem: &Mem64) -> Result<String, String> {
        if let Some(name) = self.class_by_address.get(&address) {
            return Ok(name.clone());
        }
        let metaclass = read_u64(mem, address)?;
        let superclass = read_u64(mem, address + 8)?;
        let data = read_u64(mem, address + 32)?;
        if data == 0 {
            return Err("class_t has null data pointer".into());
        }
        let flags = read_u32(mem, data)?;
        let instance_size = read_u32(mem, data + 8)? as u64;
        let name_ptr = read_u64(mem, data + 24)?;
        let methods_ptr = read_u64(mem, data + 32)?;
        let name = read_cstr(mem, name_ptr)?;
        let instance_methods = if methods_ptr != 0 {
            parse_method_list(mem, methods_ptr)?
        } else {
            Vec::new()
        };

        // Class methods live in the metaclass's rodata. `RO_META` (0x1) is
        // expected there; ignore the flag otherwise.
        let mut class_methods = Vec::new();
        if metaclass != 0 && metaclass != address {
            let meta_data = read_u64(mem, metaclass + 32)?;
            if meta_data != 0 {
                let _meta_flags = read_u32(mem, meta_data)?;
                let meta_methods = read_u64(mem, meta_data + 32)?;
                if meta_methods != 0 {
                    class_methods = parse_method_list(mem, meta_methods)?;
                }
            }
        }

        let class = Class64 {
            name: name.clone(),
            address,
            metaclass,
            superclass: if superclass == 0 {
                None
            } else {
                Some(superclass)
            },
            instance_methods,
            class_methods,
            instance_size: instance_size.max(DEFAULT_INSTANCE_SIZE),
            is_stub: false,
        };
        self.class_by_address.insert(address, name.clone());
        if metaclass != 0 {
            self.class_by_address
                .insert(metaclass, format!("{name}(meta)"));
        }
        let _ = flags;
        self.classes.insert(name.clone(), class);
        Ok(name)
    }

    fn selector_name(&mut self, mem: &Mem64, address: u64) -> Result<String, String> {
        if let Some(name) = self.selectors.get(&address) {
            return Ok(name.clone());
        }
        let name = read_cstr(mem, address)?;
        self.selectors.insert(address, name.clone());
        Ok(name)
    }

    /// Intern a selector string in guest memory so host code can send
    /// messages through the same `objc_msgSend` path guest code uses.
    pub fn intern_selector(&mut self, mem: &mut Mem64, name: &str) -> Result<u64, String> {
        if let Some(address) = self.interned_selectors.get(name) {
            return Ok(*address);
        }
        let mut data = name.as_bytes().to_vec();
        data.push(0);
        let address = self.alloc(data.len() as u64, 1)?;
        mem.write_bytes(address, &data)
            .ok_or_else(|| format!("Could not write selector {name} at {address:#x}"))?;
        self.interned_selectors.insert(name.to_string(), address);
        self.selectors.insert(address, name.to_string());
        Ok(address)
    }

    /// Resolve a message without invoking it. Host code uses this to decide
    /// between a native call and a guest call.
    pub fn lookup_method(
        &mut self,
        mem: &Mem64,
        receiver: u64,
        selector: u64,
    ) -> Result<(String, Dispatch64), String> {
        self.lookup_method_with_start(mem, receiver, selector, None)
    }

    /// Like `lookup_method`, but can start the method search at a chosen
    /// class instead of the receiver's isa. `objc_msgSendSuper2` passes the
    /// class that defines the calling method; the search starts at its
    /// superclass.
    pub fn lookup_method_with_start(
        &mut self,
        mem: &Mem64,
        receiver: u64,
        selector: u64,
        forced_start: Option<(u64, bool)>,
    ) -> Result<(String, Dispatch64), String> {
        let selector = self.selector_name(mem, selector)?;
        if receiver == 0 {
            self.calls.push(MessageCall {
                receiver,
                class: "nil".into(),
                selector: selector.clone(),
                class_method: false,
            });
            return Ok((
                selector,
                Dispatch64::Unknown {
                    class: "nil".into(),
                },
            ));
        }

        let (class_address, class_method) = if let Some(name) = self.class_by_address.get(&receiver)
        {
            let address = self
                .classes
                .get(name)
                .map(|c| c.address)
                .ok_or_else(|| format!("Class name {name} has no class_t"))?;
            (address, true)
        } else {
            let isa = read_u64(mem, receiver)?;
            let name = self
                .class_by_address
                .get(&isa)
                .ok_or_else(|| format!("Object at {receiver:#x} has unknown isa {isa:#x}"))?
                .clone();
            let address = self
                .classes
                .get(&name)
                .map(|c| c.address)
                .ok_or_else(|| format!("Class {name} has no class_t"))?;
            (address, false)
        };

        let (class_address, class_method) = forced_start.unwrap_or((class_address, class_method));
        let receiver_class = self
            .class_by_address
            .get(&class_address)
            .cloned()
            .unwrap_or_default();
        let mut current = Some(class_address);
        while let Some(address) = current {
            let Some(class) = self
                .classes
                .get(
                    self.class_by_address
                        .get(&address)
                        .map(String::as_str)
                        .unwrap_or(""),
                )
                .cloned()
            else {
                break;
            };

            if let Some(method) = self
                .native
                .get(&(class.name.clone(), selector.clone(), class_method))
                .copied()
            {
                if debug_objc_class(&class.name) {
                    log!(
                        "trace {}{} receiver={receiver:#x} class={}",
                        if class_method { "+" } else { "-" },
                        selector,
                        class.name
                    );
                }
                self.calls.push(MessageCall {
                    receiver,
                    class: class.name.clone(),
                    selector: selector.clone(),
                    class_method,
                });
                return Ok((
                    selector,
                    Dispatch64::Native {
                        class: class.name,
                        method,
                        class_address,
                        receiver_is_class: class_method,
                    },
                ));
            }

            let methods = if class_method {
                &class.class_methods
            } else {
                &class.instance_methods
            };
            if let Some(method) = methods.iter().find(|method| method.name == selector) {
                self.calls.push(MessageCall {
                    receiver,
                    class: class.name.clone(),
                    selector: selector.clone(),
                    class_method,
                });
                return Ok((
                    selector,
                    Dispatch64::Guest {
                        class: class.name,
                        imp: method.imp,
                    },
                ));
            }
            current = class.superclass;
        }

        self.calls.push(MessageCall {
            receiver,
            class: receiver_class.clone(),
            selector: selector.clone(),
            class_method,
        });
        let key = format!("{}{}", if class_method { "+" } else { "-" }, selector);
        *self.unrecognized.entry(key).or_insert(0) += 1;
        log!(
            "objc_msgSend: unrecognized selector {}{} on {receiver:#x} ({receiver_class})",
            if class_method { "+" } else { "-" },
            selector
        );
        Ok((
            selector,
            Dispatch64::Unknown {
                class: receiver_class,
            },
        ))
    }

    /// Does `receiver` implement `selector_name`? Used to pick the older
    /// `applicationDidFinishLaunching:` delegate callback when an app does
    /// not implement the iOS 4+ one.
    pub fn responds_to_selector(
        &self,
        mem: &Mem64,
        receiver: u64,
        selector_name: &str,
    ) -> Result<bool, String> {
        if receiver == 0 {
            return Ok(false);
        }
        let (class_address, class_method) = if let Some(name) = self.class_by_address.get(&receiver)
        {
            let address = self
                .classes
                .get(name)
                .map(|class| class.address)
                .ok_or_else(|| format!("Class name {name} has no class_t"))?;
            (address, true)
        } else {
            let isa = read_u64(mem, receiver)?;
            let name = self
                .class_by_address
                .get(&isa)
                .ok_or_else(|| format!("Object at {receiver:#x} has unknown isa {isa:#x}"))?
                .clone();
            let address = self
                .classes
                .get(&name)
                .map(|class| class.address)
                .ok_or_else(|| format!("Class {name} has no class_t"))?;
            (address, false)
        };
        let mut current = Some(class_address);
        while let Some(address) = current {
            let Some(class) = self.classes.get(
                self.class_by_address
                    .get(&address)
                    .map(String::as_str)
                    .unwrap_or(""),
            ) else {
                break;
            };
            if class.is_stub {
                return Ok(false);
            }
            if self.native.contains_key(&(
                class.name.clone(),
                selector_name.to_string(),
                class_method,
            )) {
                return Ok(true);
            }
            let methods = if class_method {
                &class.class_methods
            } else {
                &class.instance_methods
            };
            if methods.iter().any(|method| method.name == selector_name) {
                return Ok(true);
            }
            current = class.superclass;
        }
        Ok(false)
    }

    /// `objc_msgSend(receiver, selector, ...)` with native-only dispatch.
    /// Guest-implemented methods are reported as a blocker; the ARM64 session
    /// uses [`Self::lookup_method`] to invoke them.
    pub fn msg_send(
        &mut self,
        mem: &mut Mem64,
        receiver: u64,
        selector: u64,
        args: &[u64],
    ) -> Result<u64, String> {
        let (selector_name, dispatch) = self.lookup_method(mem, receiver, selector)?;
        match dispatch {
            Dispatch64::Native {
                method,
                class_address,
                receiver_is_class,
                ..
            } => self.call_native(
                method,
                mem,
                receiver,
                class_address,
                receiver_is_class,
                args,
            ),
            Dispatch64::Guest { class, imp } => Err(format!(
                "Guest method -[{class} {selector_name}] at {imp:#x} needs the ARM64 guest-call bridge"
            )),
            Dispatch64::Unknown { .. } => Ok(0),
        }
    }

    /// Allocate an instance of `class_address` the way `+alloc` does.
    pub fn alloc_for_class(&mut self, mem: &mut Mem64, class_address: u64) -> Result<u64, String> {
        let class_name = self
            .class_by_address
            .get(&class_address)
            .ok_or("alloc receiver is not a class object")?
            .clone();
        let size = self
            .classes
            .get(&class_name)
            .map(|class| class.instance_size)
            .unwrap_or(DEFAULT_INSTANCE_SIZE);
        let instance = self.alloc(size.max(DEFAULT_INSTANCE_SIZE), 16)?;
        write_u64(mem, instance, class_address)?;
        self.objects.insert(instance, class_name.clone());
        if class_name == "UIWindow" {
            self.windows.push(instance);
            self.effects.push(HostEffect::WindowCreated(instance));
        }
        Ok(instance)
    }

    pub fn alloc_string(&mut self, mem: &mut Mem64, text: &str) -> Result<u64, String> {
        let class = self
            .class_address("NSString")
            .ok_or("NSString is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.write_string_object(mem, object, text)?;
        Ok(object)
    }

    fn write_string_object(
        &mut self,
        mem: &mut Mem64,
        object: u64,
        text: &str,
    ) -> Result<(), String> {
        let bytes = text.as_bytes();
        let cstr = self.alloc(bytes.len() as u64 + 1, 1)?;
        mem.write_bytes(cstr, bytes)
            .ok_or_else(|| format!("Could not write string at {cstr:#x}"))?;
        mem.write_u8(cstr + bytes.len() as u64, 0)
            .ok_or_else(|| format!("Could not terminate string at {cstr:#x}"))?;
        write_u64(mem, object + 8, 0)?;
        write_u64(mem, object + 16, cstr)?;
        write_u64(mem, object + 24, bytes.len() as u64)?;
        Ok(())
    }

    pub fn read_string_object(&self, mem: &Mem64, object: u64) -> Result<Option<String>, String> {
        if object == 0 {
            return Ok(None);
        }
        let isa = read_u64(mem, object)?;
        let class = self.class_by_address.get(&isa).cloned().unwrap_or_default();
        if !class.contains("String") {
            return Ok(None);
        }
        let cstr = read_u64(mem, object + 16)?;
        if cstr == 0 {
            return Ok(Some(String::new()));
        }
        Ok(Some(read_cstr(mem, cstr)?))
    }

    fn alloc_number(&mut self, mem: &mut Mem64, value: u64) -> Result<u64, String> {
        let class = self
            .class_address("NSNumber")
            .ok_or("NSNumber is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.numbers.insert(object, value);
        Ok(object)
    }

    /// The boxed value of an `NSNumber`, for the selectors that have to hand
    /// it back in a floating point register instead of `x0`.
    pub fn number_value(&self, object: u64) -> Option<f64> {
        self.number_floats
            .get(&object)
            .copied()
            .or_else(|| self.numbers.get(&object).map(|value| *value as f64))
    }

    /// `-indexOfObject:` / `-removeObject:` semantics: pointer identity first,
    /// then value equality for the boxed numbers the guest keeps in its lists.
    fn array_index_of(&self, receiver: u64, target: u64) -> Option<usize> {
        let objects = self.arrays.get(&receiver)?;
        objects
            .iter()
            .position(|object| *object == target)
            .or_else(|| {
                let value = self.numbers.get(&target)?;
                objects
                    .iter()
                    .position(|object| self.numbers.get(object) == Some(value))
            })
    }

    pub fn alloc_number_float(&mut self, mem: &mut Mem64, value: f64) -> Result<u64, String> {
        let class = self
            .class_address("NSNumber")
            .ok_or("NSNumber is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.number_floats.insert(object, value);
        Ok(object)
    }

    fn alloc_enumerator(&mut self, mem: &mut Mem64, objects: Vec<u64>) -> Result<u64, String> {
        let class = self
            .class_address("NSEnumerator")
            .ok_or("NSEnumerator is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.enumerators
            .insert(object, Enumerator64 { objects, index: 0 });
        Ok(object)
    }

    pub fn alloc_data(&mut self, mem: &mut Mem64, bytes: Vec<u8>) -> Result<u64, String> {
        let class = self
            .class_address("NSData")
            .ok_or("NSData is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.datas.insert(object, bytes);
        Ok(object)
    }

    fn data_bytes_for_url(&self, object: u64) -> Option<Vec<u8>> {
        let text = self.urls.get(&object)?;
        let path = text.strip_prefix("file://").unwrap_or(text);
        std::fs::read(path).ok()
    }

    fn enumerator_source(&self, receiver: u64) -> (String, Vec<u64>) {
        let class = self
            .object_class(receiver)
            .map(str::to_string)
            .or_else(|| self.class_name_for_address(receiver).map(str::to_string))
            .unwrap_or_default();
        if matches!(class.as_str(), "NSDictionary" | "NSMutableDictionary") {
            let keys = self
                .dictionaries
                .get(&receiver)
                .map(|entries| entries.iter().map(|(key, _)| *key).collect())
                .unwrap_or_default();
            (class, keys)
        } else if matches!(class.as_str(), "NSSet" | "NSMutableSet") {
            (class, self.sets.get(&receiver).cloned().unwrap_or_default())
        } else {
            let objects = self.arrays.get(&receiver).cloned().unwrap_or_default();
            (class, objects)
        }
    }

    fn fast_enumeration_objects(&self, receiver: u64) -> Vec<u64> {
        let (class, objects) = self.enumerator_source(receiver);
        if matches!(class.as_str(), "NSDictionary" | "NSMutableDictionary") {
            self.dictionaries
                .get(&receiver)
                .map(|entries| entries.iter().map(|(_, value)| *value).collect())
                .unwrap_or(objects)
        } else {
            objects
        }
    }

    pub fn alloc_method_signature(
        &mut self,
        mem: &mut Mem64,
        selector: u64,
    ) -> Result<u64, String> {
        let class = self
            .class_address("NSMethodSignature")
            .ok_or("NSMethodSignature is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.method_signatures.insert(object, selector);
        Ok(object)
    }

    pub fn method_signature_selector(&self, object: u64) -> Option<u64> {
        self.method_signatures.get(&object).copied()
    }

    pub fn alloc_invocation(&mut self, mem: &mut Mem64, signature: u64) -> Result<u64, String> {
        let class = self
            .class_address("NSInvocation")
            .ok_or("NSInvocation is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        let selector = self.method_signature_selector(signature).unwrap_or(0);
        self.invocations.insert(
            object,
            InvocationInfo {
                signature,
                target: 0,
                selector,
                args: HashMap::new(),
            },
        );
        Ok(object)
    }

    pub fn invocation_mut(&mut self, object: u64) -> Option<&mut InvocationInfo> {
        self.invocations.get_mut(&object)
    }

    pub fn invocation(&self, object: u64) -> Option<&InvocationInfo> {
        self.invocations.get(&object)
    }

    pub fn alloc_touch(
        &mut self,
        mem: &mut Mem64,
        view: u64,
        location: (f64, f64),
        phase: u64,
    ) -> Result<u64, String> {
        let class = self
            .class_address("UITouch")
            .ok_or("UITouch is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.touches.insert(
            object,
            TouchInfo {
                view,
                location,
                phase,
                tap_count: 1,
                timestamp: 0.0,
            },
        );
        Ok(object)
    }

    pub fn update_touch(&mut self, object: u64, location: (f64, f64), phase: u64) {
        if let Some(touch) = self.touches.get_mut(&object) {
            touch.location = location;
            touch.phase = phase;
        }
    }

    pub fn alloc_set(&mut self, mem: &mut Mem64, objects: Vec<u64>) -> Result<u64, String> {
        let class = self
            .class_address("NSSet")
            .or_else(|| self.class_address("NSMutableSet"))
            .ok_or("NSSet is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.sets.insert(object, objects);
        Ok(object)
    }

    pub fn set_len(&self, object: u64) -> Option<usize> {
        self.sets.get(&object).map(Vec::len)
    }

    pub fn alloc_event(&mut self, mem: &mut Mem64, touches: Vec<u64>) -> Result<u64, String> {
        let class = self
            .class_address("UIEvent")
            .ok_or("UIEvent is not registered")?;
        let event = self.alloc_for_class(mem, class)?;
        let set = self.alloc_set(mem, touches)?;
        self.events.insert(event, set);
        Ok(event)
    }

    pub fn touch_location(&self, object: u64) -> Option<(f64, f64)> {
        self.touches.get(&object).map(|touch| touch.location)
    }

    pub fn event_touch_set(&self, object: u64) -> Option<u64> {
        self.events.get(&object).copied()
    }

    fn alloc_dictionary(&mut self, mem: &mut Mem64) -> Result<u64, String> {
        let class = self
            .class_address("NSMutableDictionary")
            .or_else(|| self.class_address("NSDictionary"))
            .ok_or("NSDictionary is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.dictionaries.insert(object, Vec::new());
        Ok(object)
    }

    fn alloc_array(&mut self, mem: &mut Mem64) -> Result<u64, String> {
        let class = self
            .class_address("NSMutableArray")
            .or_else(|| self.class_address("NSArray"))
            .ok_or("NSArray is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.arrays.insert(object, Vec::new());
        Ok(object)
    }

    fn dict_lookup(&self, mem: &Mem64, dictionary: u64, key: u64) -> u64 {
        let entries = self
            .dictionaries
            .get(&dictionary)
            .cloned()
            .unwrap_or_default();
        let key_text = self.read_string_object(mem, key).ok().flatten();
        for (entry_key, value) in entries {
            if entry_key == key {
                return value;
            }
            if let (Some(left), Some(right)) = (
                self.read_string_object(mem, entry_key).ok().flatten(),
                key_text.clone(),
            ) {
                if left == right {
                    return value;
                }
            }
        }
        0
    }

    fn dict_set(&mut self, dictionary: u64, key: u64, value: u64) {
        let entries = self.dictionaries.entry(dictionary).or_default();
        if let Some(entry) = entries.iter_mut().find(|(existing, _)| *existing == key) {
            entry.1 = value;
        } else {
            entries.push((key, value));
        }
    }

    fn format_string(&self, mem: &Mem64, format: &str, args: &[u64]) -> String {
        let mut output = String::new();
        let mut chars = format.chars().peekable();
        let mut arg_index = 0;
        while let Some(ch) = chars.next() {
            if ch != '%' {
                output.push(ch);
                continue;
            }
            if chars.peek() == Some(&'%') {
                chars.next();
                output.push('%');
                continue;
            }
            let mut spec = None;
            while let Some(&next) = chars.peek() {
                chars.next();
                if next.is_ascii_digit()
                    || matches!(next, '.' | '-' | '+' | ' ' | '#')
                    || matches!(next, 'l' | 'h' | 'q' | 'z' | 't' | 'j')
                {
                    continue;
                }
                if next.is_ascii_alphabetic() || next == '@' {
                    spec = Some(next);
                    break;
                }
            }
            let value = args.get(arg_index).copied().unwrap_or(0);
            arg_index += 1;
            match spec {
                Some('@') => {
                    if value == 0 {
                        output.push_str("(null)");
                    } else if let Ok(Some(text)) = self.read_string_object(mem, value) {
                        output.push_str(&text);
                    } else if let Some(number) = self.numbers.get(&value) {
                        output.push_str(&number.to_string());
                    } else {
                        output.push_str("<id>");
                    }
                }
                Some('d') | Some('i') => output.push_str(&(value as i64).to_string()),
                Some('u') => output.push_str(&value.to_string()),
                Some('x') => output.push_str(&format!("{value:x}")),
                Some('X') => output.push_str(&format!("{value:X}")),
                Some('p') => output.push_str(&format!("0x{value:x}")),
                Some('s') => {
                    if value != 0 {
                        if let Ok(text) = read_cstr(mem, value) {
                            output.push_str(&text);
                        }
                    }
                }
                Some('f') => output.push_str(&f64::from_bits(value).to_string()),
                _ => {}
            }
        }
        output
    }

    fn bundle_path(&self) -> String {
        self.bundle_path.clone().unwrap_or_else(|| ".".to_string())
    }

    fn singleton(&mut self, mem: &mut Mem64, class_name: &str) -> Result<u64, String> {
        if let Some(existing) = self.singletons.get(class_name) {
            return Ok(*existing);
        }
        let class = self
            .class_address(class_name)
            .ok_or_else(|| format!("{class_name} is not registered"))?;
        let object = self.alloc_for_class(mem, class)?;
        self.singletons.insert(class_name.to_string(), object);
        Ok(object)
    }

    pub fn set_native_stack_pointer(&mut self, sp: u64) {
        self.native_stack_pointer = sp;
    }

    pub fn font_size(&self, object: u64) -> Option<f32> {
        self.fonts.get(&object).map(|font| font.size)
    }

    pub fn alloc_font(&mut self, mem: &mut Mem64, name: &str, size: f32) -> Result<u64, String> {
        let class = self
            .class_address("UIFont")
            .ok_or("UIFont is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.fonts.insert(
            object,
            Font64 {
                name: if name.is_empty() {
                    "Helvetica".into()
                } else {
                    name.into()
                },
                size,
            },
        );
        Ok(object)
    }

    fn alloc_character_set(&mut self, mem: &mut Mem64, chars: &str) -> Result<u64, String> {
        let class = self
            .class_address("NSCharacterSet")
            .ok_or("NSCharacterSet is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.character_sets.insert(object, chars.to_string());
        Ok(object)
    }

    fn character_set_chars(&self, mem: &Mem64, object: u64) -> String {
        if object == 0 {
            return String::new();
        }
        if let Some(chars) = self.character_sets.get(&object) {
            return chars.clone();
        }
        self.read_string_object(mem, object)
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    fn scanner_skip(&self, scanner: &mut Scanner64) {
        while scanner.location < scanner.chars.len()
            && scanner
                .skip_chars
                .contains(&scanner.chars[scanner.location])
        {
            scanner.location += 1;
        }
    }

    fn scanner_write_string(
        &mut self,
        mem: &mut Mem64,
        out: u64,
        text: Option<&str>,
    ) -> Result<(), String> {
        if out == 0 {
            return Ok(());
        }
        let pointer = match text {
            Some(text) if !text.is_empty() => self.alloc_string(mem, text)?,
            _ => 0,
        };
        write_u64(mem, out, pointer)
    }

    fn cpu_sp_for_native(&self) -> u64 {
        // Variadic Foundation methods receive extra arguments on the guest
        // stack; Objc64Runtime itself has no CPU reference. Tests and the
        // session install this value before dispatch.
        self.native_stack_pointer
    }

    fn call_scanner_native(
        &mut self,
        method: NativeMethod,
        mem: &mut Mem64,
        receiver: u64,
        args: &[u64],
    ) -> Result<u64, String> {
        match method {
            NativeMethod::ScannerWithString => {
                let text = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let class = self
                    .class_address("NSScanner")
                    .ok_or("NSScanner is not registered")?;
                let object = self.alloc_for_class(mem, class)?;
                let skip_object = self.alloc_character_set(mem, " \t\r\n")?;
                self.scanners.insert(
                    object,
                    Scanner64 {
                        chars: text.chars().collect(),
                        location: 0,
                        skip_chars: vec![' ', '\t', '\r', '\n'],
                        skip_object,
                    },
                );
                Ok(object)
            }
            NativeMethod::CharacterSetWhitespaceAndNewline => {
                self.alloc_character_set(mem, " \t\r\n\u{000b}\u{000c}")
            }
            NativeMethod::CharacterSetWhitespace => {
                self.alloc_character_set(mem, " \t\r\n\u{000b}\u{000c}")
            }
            NativeMethod::CharacterSetNewline => self.alloc_character_set(mem, "\r\n"),
            NativeMethod::CharacterSetLetter => {
                let chars: String = ('a'..='z').chain('A'..='Z').collect();
                self.alloc_character_set(mem, &chars)
            }
            NativeMethod::CharacterSetWithCharactersInString => {
                let chars = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                self.alloc_character_set(mem, &chars)
            }
            NativeMethod::CharacterSetWithRange => {
                let start = args.first().copied().unwrap_or(0);
                let length = args.get(1).copied().unwrap_or(0);
                let mut chars = String::new();
                for value in start..start.saturating_add(length).min(0x110000) {
                    if let Some(ch) = char::from_u32(value as u32) {
                        chars.push(ch);
                    }
                }
                self.alloc_character_set(mem, &chars)
            }
            NativeMethod::CharacterSetCharacterIsMember => {
                let chars = self.character_set_chars(mem, receiver);
                let value = args.first().copied().unwrap_or(0) as u8 as char;
                Ok(chars.contains(value) as u64)
            }
            NativeMethod::ScannerSetCharactersToBeSkipped => {
                let object = args.first().copied().unwrap_or(0);
                let chars = self.character_set_chars(mem, object);
                let Some(scanner) = self.scanners.get_mut(&receiver) else {
                    return Ok(0);
                };
                scanner.skip_chars = chars.chars().collect();
                scanner.skip_object = object;
                Ok(0)
            }
            NativeMethod::ScannerCharactersToBeSkipped => Ok(self
                .scanners
                .get(&receiver)
                .map_or(0, |scanner| scanner.skip_object)),
            NativeMethod::ScannerSetScanLocation => {
                let location = args.first().copied().unwrap_or(0) as usize;
                let Some(scanner) = self.scanners.get_mut(&receiver) else {
                    return Ok(0);
                };
                scanner.location = location.min(scanner.chars.len());
                Ok(0)
            }
            NativeMethod::ScannerScanLocation => Ok(self
                .scanners
                .get(&receiver)
                .map_or(0, |scanner| scanner.location as u64)),
            NativeMethod::ScannerIsAtEnd => {
                let Some(mut scanner) = self.scanners.remove(&receiver) else {
                    return Ok(1);
                };
                self.scanner_skip(&mut scanner);
                let at_end = scanner.location >= scanner.chars.len();
                self.scanners.insert(receiver, scanner);
                Ok(at_end as u64)
            }
            NativeMethod::ScannerScanString => {
                let target = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let out = args.get(1).copied().unwrap_or(0);
                let Some(mut scanner) = self.scanners.remove(&receiver) else {
                    return Ok(0);
                };
                self.scanner_skip(&mut scanner);
                let rest: String = scanner.chars[scanner.location..].iter().collect();
                let matched = rest.starts_with(&target);
                if matched {
                    scanner.location += target.chars().count();
                }
                let matched_text = if matched { Some(target.as_str()) } else { None };
                self.scanners.insert(receiver, scanner);
                self.scanner_write_string(mem, out, matched_text)?;
                Ok(matched as u64)
            }
            NativeMethod::ScannerScanUpToString => {
                let stop = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let out = args.get(1).copied().unwrap_or(0);
                let Some(mut scanner) = self.scanners.remove(&receiver) else {
                    return Ok(0);
                };
                self.scanner_skip(&mut scanner);
                let start = scanner.location;
                let rest: String = scanner.chars[start..].iter().collect();
                let end = if stop.is_empty() {
                    scanner.chars.len()
                } else {
                    rest.find(&stop)
                        .map(|offset| start + rest[..offset].chars().count())
                        .unwrap_or(scanner.chars.len())
                };
                let text: String = scanner.chars[start..end].iter().collect();
                scanner.location = end;
                self.scanners.insert(receiver, scanner);
                let found = !text.is_empty();
                self.scanner_write_string(mem, out, found.then_some(text.as_str()))?;
                Ok(found as u64)
            }
            NativeMethod::ScannerScanUpToCharacters | NativeMethod::ScannerScanCharacters => {
                let set_object = args.first().copied().unwrap_or(0);
                let set = self.character_set_chars(mem, set_object);
                let out = args.get(1).copied().unwrap_or(0);
                let Some(mut scanner) = self.scanners.remove(&receiver) else {
                    return Ok(0);
                };
                self.scanner_skip(&mut scanner);
                let start = scanner.location;
                let mut end = start;
                let up_to = matches!(method, NativeMethod::ScannerScanUpToCharacters);
                while end < scanner.chars.len() {
                    let member = set.contains(scanner.chars[end]);
                    if (up_to && member) || (!up_to && !member) {
                        break;
                    }
                    end += 1;
                }
                let text: String = scanner.chars[start..end].iter().collect();
                scanner.location = end;
                self.scanners.insert(receiver, scanner);
                let found = !text.is_empty();
                self.scanner_write_string(mem, out, found.then_some(text.as_str()))?;
                Ok(found as u64)
            }
            NativeMethod::ScannerScanFloat
            | NativeMethod::ScannerScanDouble
            | NativeMethod::ScannerScanInt
            | NativeMethod::ScannerScanInteger
            | NativeMethod::ScannerScanHexInt => {
                let out = args.first().copied().unwrap_or(0);
                let Some(mut scanner) = self.scanners.remove(&receiver) else {
                    return Ok(0);
                };
                self.scanner_skip(&mut scanner);
                let rest: String = scanner.chars[scanner.location..].iter().collect();
                let mut consumed = 0usize;
                let mut text = rest.as_str();
                if method == NativeMethod::ScannerScanHexInt {
                    if text.starts_with("0x") || text.starts_with("0X") {
                        consumed = 2;
                        text = &text[2..];
                    }
                    let digits = text.chars().take_while(|ch| ch.is_ascii_hexdigit()).count();
                    if digits > 0 {
                        let value = u32::from_str_radix(&text[..digits], 16).unwrap_or(0);
                        if out != 0 {
                            mem.write_bytes(out, &value.to_le_bytes())
                                .ok_or("scanHexInt: bad out pointer")?;
                        }
                        scanner.location += consumed + digits;
                        self.scanners.insert(receiver, scanner);
                        return Ok(1);
                    }
                } else {
                    let number = text
                        .char_indices()
                        .take_while(|(_, ch)| {
                            ch.is_ascii_digit() || matches!(ch, '+' | '-' | '.' | 'e' | 'E')
                        })
                        .last()
                        .map(|(index, ch)| index + ch.len_utf8())
                        .unwrap_or(0);
                    if number > 0 {
                        let prefix = &text[..number];
                        let parsed = prefix.parse::<f64>().ok();
                        if let Some(value) = parsed {
                            if out != 0 {
                                match method {
                                    NativeMethod::ScannerScanFloat => {
                                        mem.write_bytes(out, &(value as f32).to_le_bytes())
                                    }
                                    NativeMethod::ScannerScanDouble => {
                                        mem.write_bytes(out, &value.to_le_bytes())
                                    }
                                    NativeMethod::ScannerScanInt => {
                                        mem.write_bytes(out, &(value as i32).to_le_bytes())
                                    }
                                    _ => mem.write_bytes(out, &(value as i64).to_le_bytes()),
                                }
                                .ok_or("scan numeric: bad out pointer")?;
                            }
                            scanner.location += number;
                            self.scanners.insert(receiver, scanner);
                            return Ok(1);
                        }
                    }
                }
                self.scanners.insert(receiver, scanner);
                Ok(0)
            }
            _ => Ok(0),
        }
    }

    pub fn call_native(
        &mut self,
        method: NativeMethod,
        mem: &mut Mem64,
        receiver: u64,
        class_address: u64,
        class_method: bool,
        args: &[u64],
    ) -> Result<u64, String> {
        match method {
            NativeMethod::Alloc | NativeMethod::New => self.alloc_for_class(mem, receiver),
            NativeMethod::Init | NativeMethod::Retain | NativeMethod::Autorelease => Ok(receiver),
            NativeMethod::Release | NativeMethod::Dealloc | NativeMethod::Drain => {
                self.objects.remove(&receiver);
                Ok(0)
            }
            NativeMethod::SelfMethod => Ok(receiver),
            NativeMethod::ClassMethod => {
                if class_method {
                    Ok(class_address)
                } else {
                    Ok(read_u64(mem, receiver)?)
                }
            }
            NativeMethod::InitWithFrame | NativeMethod::SetFrame | NativeMethod::Noop => {
                Ok(receiver)
            }
            NativeMethod::SetWithObjects => {
                let mut objects = Vec::new();
                if let Some(&first) = args.first() {
                    if first != 0 {
                        objects.push(first);
                    }
                }
                let sp = self.cpu_sp_for_native();
                for index in 0..64 {
                    let value = read_u64(mem, sp.wrapping_add(index * 8)).unwrap_or(0);
                    if value == 0 {
                        break;
                    }
                    objects.push(value);
                }
                self.alloc_set(mem, objects)
            }
            NativeMethod::SetAddObject => {
                let value = args.first().copied().unwrap_or(0);
                if value != 0 {
                    let set = self.sets.entry(receiver).or_default();
                    if !set.contains(&value) {
                        set.push(value);
                    }
                }
                Ok(0)
            }
            NativeMethod::Lock | NativeMethod::Unlock | NativeMethod::TryLock => Ok(1),
            NativeMethod::SetCount => {
                Ok(self.sets.get(&receiver).map_or(0, |set| set.len() as u64))
            }
            NativeMethod::SetAnyObject => Ok(self
                .sets
                .get(&receiver)
                .and_then(|set| set.first().copied())
                .unwrap_or(0)),
            NativeMethod::SetAllObjects => {
                let objects = self.sets.get(&receiver).cloned().unwrap_or_default();
                let array = self.alloc_for_class(
                    mem,
                    self.class_address("NSArray")
                        .ok_or("NSArray is not registered")?,
                )?;
                self.arrays.insert(array, objects);
                Ok(array)
            }
            NativeMethod::SetContainsObject => {
                let needle = args.first().copied().unwrap_or(0);
                Ok(u64::from(
                    self.sets
                        .get(&receiver)
                        .is_some_and(|set| set.contains(&needle)),
                ))
            }
            NativeMethod::EventAllTouches => Ok(self.events.get(&receiver).copied().unwrap_or(0)),
            NativeMethod::TouchPhase => {
                Ok(self.touches.get(&receiver).map_or(0, |touch| touch.phase))
            }
            NativeMethod::TouchTapCount => Ok(self
                .touches
                .get(&receiver)
                .map_or(0, |touch| touch.tap_count)),
            NativeMethod::TouchView => {
                Ok(self.touches.get(&receiver).map_or(0, |touch| touch.view))
            }
            NativeMethod::Layer => {
                if let Some(layer) = self.layers.get(&receiver) {
                    return Ok(*layer);
                }
                let class = self
                    .class_address("CAEAGLLayer")
                    .ok_or("CAEAGLLayer is not registered")?;
                let layer = self.alloc_for_class(mem, class)?;
                self.layers.insert(receiver, layer);
                Ok(layer)
            }
            NativeMethod::EaglInitWithApi => {
                self.eagl_api = args.first().copied().unwrap_or(0);
                Ok(receiver)
            }
            NativeMethod::EaglSetCurrent => {
                let context = args.first().copied().unwrap_or(0);
                self.eagl_current = (context != 0).then_some(context);
                Ok(1)
            }
            NativeMethod::EaglCurrent => Ok(self.eagl_current.unwrap_or(0)),
            NativeMethod::EaglRenderbufferStorage => {
                // Keep the size configured from the app's supported interface
                // orientation instead of resetting every app to portrait.
                Ok(1)
            }
            NativeMethod::EaglPresent => {
                self.eagl_presents += 1;
                Ok(1)
            }
            NativeMethod::ScreenMain => {
                if let Some(screen) = self.singletons.get("UIScreen") {
                    return Ok(*screen);
                }
                let screen = self.alloc_for_class(mem, receiver)?;
                self.singletons.insert("UIScreen".into(), screen);
                Ok(screen)
            }
            NativeMethod::TimerScheduled => self.alloc_for_class(mem, receiver),
            NativeMethod::AddSubview => {
                let child = args.first().copied().unwrap_or(0);
                self.effects.push(HostEffect::SubviewAdded {
                    parent: receiver,
                    child,
                });
                Ok(0)
            }
            NativeMethod::MakeKeyAndVisible => {
                self.effects.push(HostEffect::WindowBecameVisible(receiver));
                Ok(0)
            }
            NativeMethod::SharedApplication => {
                if let Some(instance) = self.singletons.get("UIApplication") {
                    return Ok(*instance);
                }
                let instance = self.alloc_for_class(mem, receiver)?;
                self.singletons.insert("UIApplication".into(), instance);
                self.effects.push(HostEffect::ApplicationCreated(instance));
                Ok(instance)
            }
            NativeMethod::SetDelegate => {
                let delegate = args.first().copied().unwrap_or(0);
                self.application_delegate = Some(delegate);
                Ok(0)
            }
            NativeMethod::GetDelegate => Ok(self.application_delegate.unwrap_or(0)),
            NativeMethod::StringWithUtf8 => {
                let text = read_cstr(mem, args.first().copied().unwrap_or(0))?;
                self.alloc_string(mem, &text)
            }
            NativeMethod::StringPathExtension => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let extension = std::path::Path::new(&text)
                    .extension()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.alloc_string(mem, &extension)
            }
            NativeMethod::StringDeleteExtension => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let path = std::path::Path::new(&text);
                let result = match (path.parent(), path.file_stem()) {
                    (Some(parent), Some(stem)) => parent.join(stem).to_string_lossy().into_owned(),
                    _ => text,
                };
                self.alloc_string(mem, &result)
            }
            NativeMethod::StringLastPath => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let result = std::path::Path::new(&text)
                    .file_name()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.alloc_string(mem, &result)
            }
            NativeMethod::StringDeleteLastPath => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let result = std::path::Path::new(&text)
                    .parent()
                    .map(|value| value.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.alloc_string(mem, &result)
            }
            NativeMethod::StringAppendExtension => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let extension = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let result = format!("{text}.{}", extension.trim_start_matches('.'));
                self.alloc_string(mem, &result)
            }
            NativeMethod::StringWithContents => {
                let path = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let bytes = std::fs::read(&path).unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes).into_owned();
                log!(
                    "NSString stringWithContentsOfFile: {path} -> {} bytes",
                    bytes.len()
                );
                self.alloc_string(mem, &text)
            }
            NativeMethod::StringFormat => {
                let format = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let text = self.format_string(mem, &format, args.get(1..).unwrap_or(&[]));
                self.alloc_string(mem, &text)
            }
            NativeMethod::StringInitFormat => {
                let format = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let text = self.format_string(mem, &format, args.get(1..).unwrap_or(&[]));
                self.write_string_object(mem, receiver, &text)?;
                Ok(receiver)
            }
            NativeMethod::StringInitBytes => {
                let bytes_ptr = args.first().copied().unwrap_or(0);
                let length = args.get(1).copied().unwrap_or(0).min(0x10000) as usize;
                let bytes = if bytes_ptr == 0 || length == 0 {
                    Vec::new()
                } else {
                    mem.read_bytes(bytes_ptr, length).unwrap_or_default()
                };
                let text = String::from_utf8_lossy(&bytes).into_owned();
                self.write_string_object(mem, receiver, &text)?;
                Ok(receiver)
            }
            NativeMethod::StringInitString => {
                let source = args.first().copied().unwrap_or(0);
                let text = self.read_string_object(mem, source)?.unwrap_or_default();
                self.write_string_object(mem, receiver, &text)?;
                Ok(receiver)
            }
            NativeMethod::StringGetBytes => {
                let destination = args.first().copied().unwrap_or(0);
                let max_length = args.get(1).copied().unwrap_or(0) as usize;
                let used_length = args.get(2).copied().unwrap_or(0);
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let bytes = text.as_bytes();
                let count = max_length.min(bytes.len());
                if destination != 0 && count != 0 {
                    mem.write_bytes(destination, &bytes[..count])
                        .ok_or("Could not copy NSString getBytes")?;
                }
                if used_length != 0 {
                    write_u64(mem, used_length, count as u64)?;
                }
                Ok(1)
            }
            NativeMethod::StringLength => Ok(self
                .read_string_object(mem, receiver)?
                .map_or(0, |s| s.len() as u64)),
            NativeMethod::StringFloatValue => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let value = text.trim().parse::<f32>().unwrap_or(0.0);
                Ok(value.to_bits() as u64)
            }
            NativeMethod::StringDoubleValue => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                Ok(text.trim().parse::<f64>().unwrap_or(0.0).to_bits())
            }
            NativeMethod::StringUtf8Ptr => Ok(read_u64(mem, receiver + 16)?),
            NativeMethod::StringEquals | NativeMethod::StringCopy => {
                if matches!(method, NativeMethod::StringCopy) {
                    return Ok(receiver);
                }
                let left = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let right = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                Ok((left == right) as u64)
            }
            NativeMethod::StringAppendPath => {
                let left = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let right = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let text = if right.is_empty() {
                    left
                } else if left.is_empty() {
                    right
                } else {
                    format!(
                        "{}/{}",
                        left.trim_end_matches('/'),
                        right.trim_start_matches('/')
                    )
                };
                self.alloc_string(mem, &text)
            }
            NativeMethod::StringAppend => {
                let left = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let right = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                self.alloc_string(mem, &(left + &right))
            }
            NativeMethod::StringAppendFormat => {
                let left = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let format = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let right = self.format_string(mem, &format, args.get(1..).unwrap_or(&[]));
                self.alloc_string(mem, &(left + &right))
            }
            NativeMethod::StringAppendTo | NativeMethod::StringAppendFormatTo => {
                let left = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let right = if matches!(method, NativeMethod::StringAppendTo) {
                    self.read_string_object(mem, args.first().copied().unwrap_or(0))?
                        .unwrap_or_default()
                } else {
                    let format = self
                        .read_string_object(mem, args.first().copied().unwrap_or(0))?
                        .unwrap_or_default();
                    self.format_string(mem, &format, args.get(1..).unwrap_or(&[]))
                };
                self.write_string_object(mem, receiver, &(left + &right))?;
                Ok(receiver)
            }
            NativeMethod::StringSet => {
                let text = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                self.write_string_object(mem, receiver, &text)?;
                Ok(receiver)
            }
            NativeMethod::StringDescription => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                self.alloc_string(mem, &text)
            }
            NativeMethod::NumberBool | NativeMethod::NumberU64 | NativeMethod::NumberInt => {
                let value = args.first().copied().unwrap_or(0);
                self.alloc_number(
                    mem,
                    if matches!(method, NativeMethod::NumberBool) {
                        (value != 0) as u64
                    } else {
                        value
                    },
                )
            }
            NativeMethod::NumberBoolValue
            | NativeMethod::NumberU64Value
            | NativeMethod::NumberIntValue => {
                let value = self
                    .number_floats
                    .get(&receiver)
                    .map(|value| *value as u64)
                    .unwrap_or_else(|| self.numbers.get(&receiver).copied().unwrap_or(0));
                Ok(if matches!(method, NativeMethod::NumberBoolValue) {
                    (value != 0) as u64
                } else {
                    value
                })
            }
            NativeMethod::NumberFloatValue => {
                let value = self
                    .number_floats
                    .get(&receiver)
                    .copied()
                    .unwrap_or_else(|| self.numbers.get(&receiver).copied().unwrap_or(0) as f64);
                if debug_objc_class("NSNumber") {
                    eprintln!("[number] floatValue {receiver:#x} -> {value}");
                }
                Ok((value as f32).to_bits() as u64)
            }
            NativeMethod::NumberDoubleValue => {
                let value = self
                    .number_floats
                    .get(&receiver)
                    .copied()
                    .unwrap_or_else(|| self.numbers.get(&receiver).copied().unwrap_or(0) as f64);
                if debug_objc_class("NSNumber") {
                    eprintln!("[number] doubleValue {receiver:#x} -> {value}");
                }
                Ok(value.to_bits())
            }
            NativeMethod::NumberDescription => {
                let value = self.numbers.get(&receiver).copied().unwrap_or(0);
                self.alloc_string(mem, &value.to_string())
            }
            NativeMethod::NumberInitU64 => {
                let value = args.first().copied().unwrap_or(0);
                if receiver != 0 {
                    self.numbers.insert(receiver, value);
                    self.number_floats.remove(&receiver);
                }
                Ok(receiver)
            }
            NativeMethod::DictWithObjects => {
                let dictionary = self.alloc_dictionary(mem)?;
                for pair in args.chunks(2) {
                    if pair.len() < 2 || pair[0] == 0 || pair[1] == 0 {
                        break;
                    }
                    self.dict_set(dictionary, pair[1], pair[0]);
                }
                Ok(dictionary)
            }
            NativeMethod::DictEmpty => self.alloc_dictionary(mem),
            NativeMethod::DictGet => {
                Ok(self.dict_lookup(mem, receiver, args.first().copied().unwrap_or(0)))
            }
            NativeMethod::DictSet => {
                let value = args.first().copied().unwrap_or(0);
                let key = args.get(1).copied().unwrap_or(0);
                self.dict_set(receiver, key, value);
                Ok(0)
            }
            NativeMethod::DictRemove => {
                let key = args.first().copied().unwrap_or(0);
                if let Some(entries) = self.dictionaries.get_mut(&receiver) {
                    entries.retain(|(existing, _)| *existing != key);
                }
                Ok(0)
            }
            NativeMethod::DictRemoveAll => {
                if let Some(entries) = self.dictionaries.get_mut(&receiver) {
                    entries.clear();
                }
                Ok(0)
            }
            NativeMethod::DictCount => Ok(self
                .dictionaries
                .get(&receiver)
                .map_or(0, |entries| entries.len() as u64)),
            NativeMethod::DictAllKeys => {
                let array = self.alloc_array(mem)?;
                let keys: Vec<u64> = self
                    .dictionaries
                    .get(&receiver)
                    .map(|entries| entries.iter().map(|(key, _)| *key).collect())
                    .unwrap_or_default();
                self.arrays.entry(array).or_default().extend(keys);
                Ok(array)
            }
            NativeMethod::ArrayEmpty => self.alloc_array(mem),
            NativeMethod::ArrayCount => Ok(self
                .arrays
                .get(&receiver)
                .map_or(0, |objects| objects.len() as u64)),
            NativeMethod::ArrayObjectAt => {
                let index = args.first().copied().unwrap_or(0) as usize;
                Ok(self
                    .arrays
                    .get(&receiver)
                    .and_then(|objects| objects.get(index))
                    .copied()
                    .unwrap_or(0))
            }
            NativeMethod::ArrayLastObject => Ok(self
                .arrays
                .get(&receiver)
                .and_then(|objects| objects.last().copied())
                .unwrap_or(0)),
            NativeMethod::ArrayRemoveLastObject => {
                if let Some(objects) = self.arrays.get_mut(&receiver) {
                    objects.pop();
                }
                Ok(0)
            }
            NativeMethod::ArrayAdd => {
                if class_method {
                    let array = self.alloc_array(mem)?;
                    let objects: Vec<u64> = args
                        .iter()
                        .copied()
                        .take_while(|value| *value != 0)
                        .collect();
                    self.arrays.entry(array).or_default().extend(objects);
                    Ok(array)
                } else {
                    let value = args.first().copied().unwrap_or(0);
                    self.arrays.entry(receiver).or_default().push(value);
                    Ok(0)
                }
            }
            NativeMethod::ArrayRemoveAll => {
                self.arrays.entry(receiver).or_default().clear();
                self.dictionaries.entry(receiver).or_default().clear();
                Ok(0)
            }
            NativeMethod::ArrayRemoveAtIndex => {
                let index = args.first().copied().unwrap_or(0) as usize;
                if let Some(objects) = self.arrays.get_mut(&receiver) {
                    if index < objects.len() {
                        objects.remove(index);
                    }
                }
                Ok(0)
            }
            NativeMethod::ArrayRemoveObject => {
                let target = args.first().copied().unwrap_or(0);
                let index = self.array_index_of(receiver, target);
                if let Some(index) = index {
                    if let Some(objects) = self.arrays.get_mut(&receiver) {
                        objects.remove(index);
                    }
                }
                Ok(0)
            }
            NativeMethod::ArrayInsertAtIndex => {
                let value = args.first().copied().unwrap_or(0);
                let index = args.get(1).copied().unwrap_or(0) as usize;
                let objects = self.arrays.entry(receiver).or_default();
                let index = index.min(objects.len());
                objects.insert(index, value);
                Ok(0)
            }
            NativeMethod::ArrayReplaceAtIndex => {
                let index = args.first().copied().unwrap_or(0) as usize;
                let value = args.get(1).copied().unwrap_or(0);
                if let Some(objects) = self.arrays.get_mut(&receiver) {
                    if index < objects.len() {
                        objects[index] = value;
                    }
                }
                Ok(0)
            }
            NativeMethod::ArrayIndexOfObject => {
                let target = args.first().copied().unwrap_or(0);
                Ok(self
                    .array_index_of(receiver, target)
                    .map_or(i64::MAX as u64, |index| index as u64))
            }
            NativeMethod::ArrayExchange => {
                let first = args.first().copied().unwrap_or(0) as usize;
                let second = args.get(1).copied().unwrap_or(0) as usize;
                if let Some(objects) = self.arrays.get_mut(&receiver) {
                    if first < objects.len() && second < objects.len() {
                        objects.swap(first, second);
                    }
                }
                Ok(0)
            }
            NativeMethod::ArrayAddObjectsFromArray => {
                let other = args.first().copied().unwrap_or(0);
                let objects = self.arrays.get(&other).cloned().unwrap_or_default();
                self.arrays.entry(receiver).or_default().extend(objects);
                Ok(0)
            }
            NativeMethod::ArrayRemoveObjectsInArray => {
                let other = args.first().copied().unwrap_or(0);
                let remove = self.arrays.get(&other).cloned().unwrap_or_default();
                if let Some(objects) = self.arrays.get_mut(&receiver) {
                    objects.retain(|object| !remove.contains(object));
                }
                Ok(0)
            }
            NativeMethod::ArrayFirstObject => Ok(self
                .arrays
                .get(&receiver)
                .and_then(|objects| objects.first().copied())
                .unwrap_or(0)),
            NativeMethod::BundleMain => {
                if class_method {
                    self.singleton(mem, "NSBundle")
                } else {
                    Ok(receiver)
                }
            }
            NativeMethod::BundlePath => {
                if self.object_class(receiver) == Some("NSURL") {
                    let text = self.urls.get(&receiver).cloned().unwrap_or_default();
                    return self.alloc_string(mem, &text);
                }
                let text = self.bundle_path();
                self.alloc_string(mem, &text)
            }
            NativeMethod::BundleLocalizedString => {
                let key = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let value = self
                    .read_string_object(mem, args.get(1).copied().unwrap_or(0))?
                    .unwrap_or_default();
                let table = self
                    .read_string_object(mem, args.get(2).copied().unwrap_or(0))?
                    .unwrap_or_default();
                let text = if !value.is_empty() {
                    value.clone()
                } else {
                    key.clone()
                };
                log!(
                    "NSBundle localizedStringForKey: {key:?} value={value:?} table={table:?} -> {text:?}"
                );
                self.alloc_string(mem, &text)
            }
            NativeMethod::BundleResourcePath => {
                let resource = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let extension = self
                    .read_string_object(mem, args.get(1).copied().unwrap_or(0))?
                    .unwrap_or_default();
                let mut path = self.bundle_path();
                if !resource.is_empty() {
                    path.push('/');
                    path.push_str(&resource);
                }
                if !extension.is_empty() {
                    path.push('.');
                    path.push_str(extension.trim_start_matches('.'));
                }
                log!("NSBundle pathForResource: {resource:?} ofType: {extension:?} -> {path}");
                self.alloc_string(mem, &path)
            }
            NativeMethod::DefaultsStandard => {
                let object = self.singleton(mem, "NSUserDefaults")?;
                self.dictionaries.entry(object).or_default();
                Ok(object)
            }
            NativeMethod::DefaultsGet => {
                Ok(self.dict_lookup(mem, receiver, args.first().copied().unwrap_or(0)))
            }
            NativeMethod::DefaultsSet => {
                let value = args.first().copied().unwrap_or(0);
                let key = args.get(1).copied().unwrap_or(0);
                self.dict_set(receiver, key, value);
                Ok(0)
            }
            NativeMethod::DefaultsRegister => {
                let defaults = args.first().copied().unwrap_or(0);
                let entries = self
                    .dictionaries
                    .get(&defaults)
                    .cloned()
                    .unwrap_or_default();
                for (key, value) in entries {
                    if self.dict_lookup(mem, receiver, key) == 0 {
                        self.dict_set(receiver, key, value);
                    }
                }
                Ok(0)
            }
            NativeMethod::DefaultsSync => Ok(1),
            NativeMethod::DeviceCurrent => self.singleton(mem, "UIDevice"),
            NativeMethod::DeviceSystemVersion => self.alloc_string(mem, "11.0"),
            NativeMethod::DeviceModel => self.alloc_string(mem, "iPhone"),
            NativeMethod::NotificationCenter => self.singleton(mem, "NSNotificationCenter"),
            NativeMethod::NotificationAdd => Ok(0),
            NativeMethod::FileManager => self.singleton(mem, "NSFileManager"),
            NativeMethod::FileExists => {
                let path = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let exists = std::path::Path::new(&path).exists();
                log!("NSFileManager fileExistsAtPath: {path} -> {exists}");
                Ok(exists as u64)
            }
            NativeMethod::FileAttributes => {
                let path = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let metadata = std::fs::metadata(&path);
                let size = metadata.map_or(0, |metadata| metadata.len());
                let dictionary = self.alloc_dictionary(mem)?;
                let key = self.alloc_string(mem, "NSFileSize")?;
                let value = self.alloc_number(mem, size)?;
                self.dict_set(dictionary, key, value);
                log!("NSFileManager fileAttributesAtPath: {path} size={size}");
                Ok(dictionary)
            }
            NativeMethod::FileContents => {
                let path = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let bytes = std::fs::read(&path).unwrap_or_default();
                log!(
                    "NSFileManager contentsAtPath: {path} -> {} bytes",
                    bytes.len()
                );
                self.alloc_data(mem, bytes)
            }
            NativeMethod::UrlWithString | NativeMethod::UrlFile => {
                let text = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let class = self
                    .class_address("NSURL")
                    .ok_or("NSURL is not registered")?;
                let object = self.alloc_for_class(mem, class)?;
                self.urls.insert(object, text);
                Ok(object)
            }
            NativeMethod::DateNow => self.singleton(mem, "NSDate"),
            NativeMethod::DateWithTimeIntervalSinceNow
            | NativeMethod::DateWithTimeIntervalSince1970 => self.singleton(mem, "NSDate"),
            NativeMethod::DateInterval | NativeMethod::TimeIntervalSinceDate => Ok(0),
            NativeMethod::RespondsToSelector => {
                let selector = args.first().copied().unwrap_or(0);
                if selector == 0 {
                    return Ok(0);
                }
                let name = self.selector_name(mem, selector)?;
                Ok(self.responds_to_selector(mem, receiver, &name)? as u64)
            }
            NativeMethod::IsKindOfClass => {
                let target = args.first().copied().unwrap_or(0);
                if target == 0 {
                    return Ok(0);
                }
                let isa = read_u64(mem, receiver).unwrap_or(0);
                Ok(self.class_is_subclass_of(isa, target) as u64)
            }
            NativeMethod::KeyedUnarchive => self.alloc_dictionary(mem),
            NativeMethod::KeyedArchive => self.alloc_data(mem, Vec::new()),
            NativeMethod::ObjectEnumerator => {
                let (class, objects) = self.enumerator_source(receiver);
                if matches!(class.as_str(), "NSDictionary" | "NSMutableDictionary") {
                    let values = self
                        .dictionaries
                        .get(&receiver)
                        .map(|entries| entries.iter().map(|(_, value)| *value).collect())
                        .unwrap_or_default();
                    self.alloc_enumerator(mem, values)
                } else {
                    self.alloc_enumerator(mem, objects)
                }
            }
            NativeMethod::KeyEnumerator => {
                let (_, objects) = self.enumerator_source(receiver);
                self.alloc_enumerator(mem, objects)
            }
            NativeMethod::NextObject => {
                let enumerator = self
                    .enumerators
                    .get_mut(&receiver)
                    .ok_or("nextObject on a non-enumerator")?;
                let object = enumerator.objects.get(enumerator.index).copied();
                enumerator.index += 1;
                Ok(object.unwrap_or(0))
            }
            NativeMethod::FastEnumerate => {
                let state = args.first().copied().unwrap_or(0);
                let buffer = args.get(1).copied().unwrap_or(0);
                let limit = args.get(2).copied().unwrap_or(0) as usize;
                if state == 0 || buffer == 0 || limit == 0 {
                    return Ok(0);
                }
                let objects = self.fast_enumeration_objects(receiver);
                let start = read_u64(mem, state)? as usize;
                if start >= objects.len() {
                    return Ok(0);
                }
                let end = (start + limit).min(objects.len());
                if self.fast_enum_mutations == 0 {
                    self.fast_enum_mutations = self.alloc(8, 8)?;
                }
                write_u64(mem, state, end as u64)?;
                write_u64(mem, state + 8, buffer)?;
                write_u64(mem, state + 16, self.fast_enum_mutations)?;
                for (index, object) in objects[start..end].iter().enumerate() {
                    write_u64(mem, buffer + (index as u64) * 8, *object)?;
                }
                Ok((end - start) as u64)
            }
            NativeMethod::DataWithContents => {
                let path = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let bytes = std::fs::read(&path).unwrap_or_default();
                if bytes.is_empty() {
                    log!("NSData dataWithContentsOfFile: {path} -> empty");
                }
                self.alloc_data(mem, bytes)
            }
            NativeMethod::DataWithUrl => {
                let url = args.first().copied().unwrap_or(0);
                let bytes = self.data_bytes_for_url(url).unwrap_or_default();
                if let Some(error) = args.get(2).copied().filter(|value| *value != 0) {
                    write_u64(mem, error, 0)?;
                }
                self.alloc_data(mem, bytes)
            }
            NativeMethod::DataEmpty => {
                let object = self.alloc_for_class(mem, class_address)?;
                self.datas.insert(object, Vec::new());
                Ok(object)
            }
            NativeMethod::DataAppendBytes => {
                let pointer = args.first().copied().unwrap_or(0);
                let length = args.get(1).copied().unwrap_or(0).min(0x1000000) as usize;
                let bytes = if pointer == 0 || length == 0 {
                    Vec::new()
                } else {
                    mem.read_bytes(pointer, length).unwrap_or_default()
                };
                self.datas
                    .entry(receiver)
                    .or_default()
                    .extend_from_slice(&bytes);
                Ok(0)
            }
            NativeMethod::DataAppendData => {
                let other = args.first().copied().unwrap_or(0);
                let bytes = self.datas.get(&other).cloned().unwrap_or_default();
                self.datas
                    .entry(receiver)
                    .or_default()
                    .extend_from_slice(&bytes);
                Ok(0)
            }
            NativeMethod::DataLength => Ok(self
                .datas
                .get(&receiver)
                .map_or(0, |bytes| bytes.len() as u64)),
            NativeMethod::DataBytes => {
                let bytes = self.datas.get(&receiver).cloned().unwrap_or_default();
                if let Some(pointer) = self.data_pointers.get(&receiver) {
                    return Ok(*pointer);
                }
                let pointer = self.alloc(bytes.len().max(1) as u64, 8)?;
                if !bytes.is_empty() {
                    mem.write_bytes(pointer, &bytes)
                        .ok_or("Could not copy NSData bytes")?;
                }
                self.data_pointers.insert(receiver, pointer);
                Ok(pointer)
            }
            NativeMethod::DataGetBytes => {
                let destination = args.first().copied().unwrap_or(0);
                let length = args.get(1).copied().unwrap_or(0) as usize;
                if destination != 0 && length != 0 {
                    let bytes = self.datas.get(&receiver).cloned().unwrap_or_default();
                    let count = length.min(bytes.len());
                    if count != 0 {
                        mem.write_bytes(destination, &bytes[..count])
                            .ok_or("Could not copy NSData getBytes")?;
                    }
                }
                Ok(0)
            }
            NativeMethod::StringDataUsingEncoding => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                self.alloc_data(mem, text.into_bytes())
            }
            NativeMethod::Hash => {
                let value = if let Some(text) = self.read_string_object(mem, receiver)? {
                    let mut hash = 0xcbf2_9ce4_8422_2325u64;
                    for byte in text.bytes() {
                        hash ^= byte as u64;
                        hash = hash.wrapping_mul(0x100_0000_01b3);
                    }
                    hash
                } else if let Some(number) = self.numbers.get(&receiver) {
                    *number
                } else {
                    receiver >> 4
                };
                Ok(value)
            }
            NativeMethod::StringSubstringToIndex => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let index = args.first().copied().unwrap_or(0) as usize;
                let result: String = text.chars().take(index).collect();
                self.alloc_string(mem, &result)
            }
            NativeMethod::StringSubstringFromIndex => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let index = args.first().copied().unwrap_or(0) as usize;
                let result: String = text.chars().skip(index).collect();
                self.alloc_string(mem, &result)
            }
            NativeMethod::StringIntValue => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let text = text.trim_start();
                let mut end = 0usize;
                for (index, ch) in text.char_indices() {
                    if (index == 0 && (ch == '+' || ch == '-')) || ch.is_ascii_digit() {
                        end = index + ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let value = text[..end].parse::<i64>().unwrap_or(0);
                Ok(value as u64)
            }
            NativeMethod::ContainsObject => {
                let target = args.first().copied().unwrap_or(0);
                let found = self
                    .arrays
                    .get(&receiver)
                    .map(|objects| objects.contains(&target))
                    .unwrap_or(false);
                Ok(found as u64)
            }
            NativeMethod::CreateFile => Ok(1),
            NativeMethod::Null => self.singleton(mem, "NSNull"),
            NativeMethod::Zero => Ok(0),
            NativeMethod::StringHasPrefix => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let prefix = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                Ok(text.starts_with(&prefix) as u64)
            }
            NativeMethod::StringComponents => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let separator = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let array = self.alloc_array(mem)?;
                let parts: Vec<String> = if separator.is_empty() {
                    vec![text]
                } else {
                    text.split(&separator).map(str::to_string).collect()
                };
                let mut objects = Vec::with_capacity(parts.len());
                for part in parts {
                    objects.push(self.alloc_string(mem, &part)?);
                }
                self.arrays.entry(array).or_default().extend(objects);
                Ok(array)
            }
            NativeMethod::StringCompare => {
                let left = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let right = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                Ok(match left.cmp(&right) {
                    std::cmp::Ordering::Less => (-1i64) as u64,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                })
            }
            NativeMethod::StringReplace => {
                let text = self.read_string_object(mem, receiver)?.unwrap_or_default();
                let target = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let replacement = self
                    .read_string_object(mem, args.get(1).copied().unwrap_or(0))?
                    .unwrap_or_default();
                let result = if target.is_empty() {
                    text
                } else {
                    text.replace(&target, &replacement)
                };
                self.alloc_string(mem, &result)
            }
            NativeMethod::UrlHost => {
                let text = self.urls.get(&receiver).cloned().unwrap_or_default();
                let host = text
                    .split_once("://")
                    .and_then(|(_, rest)| rest.split('/').next())
                    .unwrap_or("")
                    .to_string();
                self.alloc_string(mem, &host)
            }
            NativeMethod::View => {
                if let Some(view) = self.views.get(&receiver) {
                    return Ok(*view);
                }
                let class = self
                    .class_address("UIView")
                    .ok_or("UIView is not registered")?;
                let view = self.alloc_for_class(mem, class)?;
                self.views.insert(receiver, view);
                Ok(view)
            }
            NativeMethod::SetView => {
                if let Some(value) = args.first().copied() {
                    self.views.insert(receiver, value);
                }
                Ok(0)
            }
            NativeMethod::LoadNib => self.alloc_array(mem),
            NativeMethod::PostNotification => Ok(0),
            NativeMethod::SetInteger => {
                let value = args.first().copied().unwrap_or(0);
                let key = args.get(1).copied().unwrap_or(0);
                let number = self.alloc_number(mem, value)?;
                self.dict_set(receiver, key, number);
                Ok(0)
            }
            NativeMethod::SetRootViewController => {
                if let Some(controller) = args.first().copied() {
                    self.views.insert(receiver, controller);
                }
                Ok(0)
            }
            NativeMethod::CurrentLocale => self.singleton(mem, "NSLocale"),
            NativeMethod::LocaleIdentifier => self.alloc_string(mem, "en_US"),
            NativeMethod::DataWithData => {
                if class_method {
                    Ok(args.first().copied().unwrap_or(0))
                } else {
                    Ok(receiver)
                }
            }
            NativeMethod::MainThread => self.singleton(mem, "NSThread"),
            NativeMethod::InitWithDictionary => self.alloc_dictionary(mem),
            NativeMethod::KeyWindow => Ok(self.windows.last().copied().unwrap_or(0)),
            NativeMethod::Windows => {
                let array = self.alloc_array(mem)?;
                let windows = self.windows.clone();
                self.arrays.entry(array).or_default().extend(windows);
                Ok(array)
            }
            NativeMethod::ApplicationDelegate => Ok(self.application_delegate.unwrap_or(0)),
            NativeMethod::XmlInit => {
                let source = args.first().copied().unwrap_or(0);
                let text = if let Some(url) = self.urls.get(&source).cloned() {
                    let bytes = std::fs::read(&url).unwrap_or_default();
                    String::from_utf8_lossy(&bytes).into_owned()
                } else if let Some(path) = self.read_string_object(mem, source)? {
                    let bytes = std::fs::read(&path).unwrap_or_default();
                    String::from_utf8_lossy(&bytes).into_owned()
                } else {
                    String::new()
                };
                match XmlDocument::parse(&text) {
                    Ok(document) => {
                        log!("CXMLDocument parsed {} nodes", document.nodes.len());
                        self.xml_documents.insert(receiver, document);
                        self.xml_objects
                            .insert(receiver, XmlObject::Document(receiver));
                        Ok(receiver)
                    }
                    Err(error) => {
                        log!("CXMLDocument parse failed: {error}");
                        if let Some(error_ptr) = args.get(2).copied().filter(|value| *value != 0) {
                            write_u64(mem, error_ptr, 0)?;
                        }
                        Ok(0)
                    }
                }
            }
            NativeMethod::XmlRoot => {
                let doc_id = match self.xml_objects.get(&receiver) {
                    Some(XmlObject::Document(doc)) => *doc,
                    _ => return Ok(0),
                };
                let Some(document) = self.xml_documents.get(&doc_id).cloned() else {
                    return Ok(0);
                };
                self.xml_trace(format!(
                    "rootElement -> <{}> ({} nodes)",
                    document
                        .node(document.root)
                        .map(|node| node.name.as_str())
                        .unwrap_or("?"),
                    document.nodes.len()
                ));
                self.alloc_xml_node(mem, doc_id, document.root, "CXMLElement")
            }
            NativeMethod::XmlAttributes => {
                let Some(XmlObject::Node { doc, index }) = self.xml_objects.get(&receiver).cloned()
                else {
                    return Ok(0);
                };
                let Some(document) = self.xml_documents.get(&doc).cloned() else {
                    return Ok(0);
                };
                let Some(node) = document.node(index) else {
                    return Ok(0);
                };
                let attributes = node.attributes.clone();
                let mut objects = Vec::with_capacity(attributes.len());
                for (name, value) in attributes {
                    objects.push(self.alloc_xml_object(
                        mem,
                        "CXMLNode",
                        XmlObject::Attribute { name, value },
                    )?);
                }
                self.alloc_array_from(mem, objects)
            }
            NativeMethod::XmlChildCount => {
                let Some(XmlObject::Node { doc, index }) = self.xml_objects.get(&receiver).cloned()
                else {
                    return Ok(0);
                };
                let count = self
                    .xml_documents
                    .get(&doc)
                    .and_then(|document| document.node(index))
                    .map_or(0, |node| node.children.len() as u64);
                self.xml_trace(format!(
                    "childCount on <{}> -> {count}",
                    self.xml_documents
                        .get(&doc)
                        .and_then(|document| document.node(index))
                        .map(|node| node.name.as_str())
                        .unwrap_or("?")
                ));
                Ok(count)
            }
            NativeMethod::XmlChildAt => {
                let Some(XmlObject::Node { doc, index }) = self.xml_objects.get(&receiver).cloned()
                else {
                    return Ok(0);
                };
                let child_index = args.first().copied().unwrap_or(0) as usize;
                let Some(document) = self.xml_documents.get(&doc).cloned() else {
                    return Ok(0);
                };
                let Some(child) = document
                    .node(index)
                    .and_then(|node| node.children.get(child_index).copied())
                else {
                    self.xml_trace(format!(
                        "childAtIndex:{child_index} on <{}> -> OUT OF RANGE",
                        document
                            .node(index)
                            .map(|node| node.name.as_str())
                            .unwrap_or("?")
                    ));
                    return Ok(0);
                };
                self.xml_trace(format!(
                    "childAtIndex:{child_index} on <{}> -> <{}>",
                    document
                        .node(index)
                        .map(|node| node.name.as_str())
                        .unwrap_or("?"),
                    document
                        .node(child)
                        .map(|node| node.name.as_str())
                        .unwrap_or("?")
                ));
                self.alloc_xml_node(mem, doc, child, "CXMLElement")
            }
            NativeMethod::XmlChildren => {
                let Some(XmlObject::Node { doc, index }) = self.xml_objects.get(&receiver).cloned()
                else {
                    return Ok(0);
                };
                let Some(document) = self.xml_documents.get(&doc).cloned() else {
                    return Ok(0);
                };
                let children = document
                    .node(index)
                    .map(|node| node.children.clone())
                    .unwrap_or_default();
                self.xml_trace(format!(
                    "children on <{}> -> {}",
                    document
                        .node(index)
                        .map(|node| node.name.as_str())
                        .unwrap_or("?"),
                    children.len()
                ));
                let mut objects = Vec::with_capacity(children.len());
                for child in children {
                    objects.push(self.alloc_xml_node(mem, doc, child, "CXMLElement")?);
                }
                self.alloc_array_from(mem, objects)
            }
            NativeMethod::XmlElementsForName => {
                let Some(XmlObject::Node { doc, index }) = self.xml_objects.get(&receiver).cloned()
                else {
                    return Ok(0);
                };
                let wanted = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let Some(document) = self.xml_documents.get(&doc).cloned() else {
                    return Ok(0);
                };
                let children = document
                    .node(index)
                    .map(|node| node.children.clone())
                    .unwrap_or_default();
                let mut objects = Vec::new();
                for child in children {
                    if document.node(child).is_some_and(|node| node.name == wanted) {
                        objects.push(self.alloc_xml_node(mem, doc, child, "CXMLElement")?);
                    }
                }
                self.xml_trace(format!(
                    "elementsForName: on <{}> wanted={wanted:?} matches={}",
                    document
                        .node(index)
                        .map(|node| node.name.as_str())
                        .unwrap_or("?"),
                    objects.len()
                ));
                self.alloc_array_from(mem, objects)
            }
            NativeMethod::XmlAttributeForName => {
                let Some(XmlObject::Node { doc, index }) = self.xml_objects.get(&receiver).cloned()
                else {
                    return Ok(0);
                };
                let wanted = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let Some(document) = self.xml_documents.get(&doc).cloned() else {
                    return Ok(0);
                };
                let node_name = document
                    .node(index)
                    .map(|node| node.name.clone())
                    .unwrap_or_default();
                let Some(value) = document.node(index).and_then(|node| {
                    node.attributes
                        .iter()
                        .find(|(name, _)| *name == wanted)
                        .map(|(_, value)| value.clone())
                }) else {
                    self.xml_trace(format!(
                        "attributeForName: on <{node_name}> wanted={wanted:?} NOT FOUND (attributes: {:?})",
                        document
                            .node(index)
                            .map(|node| node
                                .attributes
                                .iter()
                                .map(|(name, _)| name.as_str())
                                .collect::<Vec<_>>())
                            .unwrap_or_default()
                    ));
                    return Ok(0);
                };
                self.xml_trace(format!(
                    "attributeForName: on <{node_name}> wanted={wanted:?} -> {value:?}"
                ));
                self.alloc_xml_object(
                    mem,
                    "CXMLNode",
                    XmlObject::Attribute {
                        name: wanted,
                        value,
                    },
                )
            }
            NativeMethod::XmlName => Ok(match self.xml_objects.get(&receiver).cloned() {
                Some(XmlObject::Attribute { name, .. }) => self.alloc_string(mem, &name)?,
                Some(XmlObject::Node { doc, index }) => {
                    let name = self
                        .xml_documents
                        .get(&doc)
                        .and_then(|document| document.node(index))
                        .map(|node| node.name.clone())
                        .unwrap_or_default();
                    self.alloc_string(mem, &name)?
                }
                Some(XmlObject::Document(_)) => self.alloc_string(mem, "CXMLDocument")?,
                None => 0,
            }),
            NativeMethod::XmlKind => Ok(match self.xml_objects.get(&receiver) {
                Some(XmlObject::Attribute { .. }) => 2,
                Some(XmlObject::Node { .. }) => 1,
                _ => 0,
            }),
            NativeMethod::XmlStringValue => {
                let text = match self.xml_objects.get(&receiver).cloned() {
                    Some(XmlObject::Attribute { value, .. }) => value,
                    Some(XmlObject::Node { doc, index }) => self
                        .xml_documents
                        .get(&doc)
                        .and_then(|document| document.node(index))
                        .map(|node| node.text.clone())
                        .unwrap_or_default(),
                    _ => {
                        self.xml_trace("stringValue on a non-node -> nil".into());
                        return Ok(0);
                    }
                };
                self.xml_trace(format!("stringValue -> {text:?}"));
                self.alloc_string(mem, &text)
            }
            NativeMethod::FontName => {
                let name = self
                    .fonts
                    .get(&receiver)
                    .map(|font| font.name.clone())
                    .unwrap_or_default();
                self.alloc_string(mem, &name)
            }
            NativeMethod::FontPointSize => Ok(self
                .fonts
                .get(&receiver)
                .map_or(0, |font| font.size.to_bits() as u64)),
            NativeMethod::ScannerWithString
            | NativeMethod::ScannerScanUpToString
            | NativeMethod::ScannerScanString
            | NativeMethod::ScannerScanUpToCharacters
            | NativeMethod::ScannerScanCharacters
            | NativeMethod::ScannerScanFloat
            | NativeMethod::ScannerScanDouble
            | NativeMethod::ScannerScanInt
            | NativeMethod::ScannerScanInteger
            | NativeMethod::ScannerScanHexInt
            | NativeMethod::ScannerIsAtEnd
            | NativeMethod::ScannerSetCharactersToBeSkipped
            | NativeMethod::ScannerCharactersToBeSkipped
            | NativeMethod::ScannerSetScanLocation
            | NativeMethod::ScannerScanLocation
            | NativeMethod::CharacterSetWhitespaceAndNewline
            | NativeMethod::CharacterSetWhitespace
            | NativeMethod::CharacterSetNewline
            | NativeMethod::CharacterSetLetter
            | NativeMethod::CharacterSetWithCharactersInString
            | NativeMethod::CharacterSetWithRange
            | NativeMethod::CharacterSetCharacterIsMember => {
                self.call_scanner_native(method, mem, receiver, args)
            }
            NativeMethod::ImageWithContents => {
                let path = self
                    .read_string_object(mem, args.first().copied().unwrap_or(0))?
                    .unwrap_or_default();
                let bytes = std::fs::read(&path).unwrap_or_default();
                let image = Image::from_bytes(&bytes)
                    .map_err(|e| format!("UIImage imageWithContentsOfFile: {path}: {e}"));
                let Ok(image) = image else {
                    log!("UIImage imageWithContentsOfFile: {path} failed");
                    return Ok(0);
                };
                let class = self
                    .class_address("UIImage")
                    .ok_or("UIImage is not registered")?;
                let object = self.alloc_for_class(mem, class)?;
                let (width, height) = image.dimensions();
                self.images.insert(
                    object,
                    ImageInfo {
                        width,
                        height,
                        pixels: image.pixels().to_vec(),
                        alpha_info: 1,
                    },
                );
                log!("UIImage imageWithContentsOfFile: {path} -> {width}x{height}");
                Ok(object)
            }
            NativeMethod::ImageWithCgImage => {
                log!(
                    "UIImage imageWithCGImage: source={:#x}",
                    args.first().copied().unwrap_or(0)
                );
                Ok(receiver)
            }
            NativeMethod::ImageCgImage => {
                log!(
                    "UIImage CGImage receiver={receiver:#x} class={:?}",
                    self.object_class(receiver)
                );
                Ok(receiver)
            }
            NativeMethod::ImageSize => Ok(0),
            NativeMethod::InfoDictionary => self.alloc_dictionary(mem),
            NativeMethod::IsSubclass => {
                let target = args.first().copied().unwrap_or(0);
                if target == 0 {
                    return Ok(0);
                }
                Ok(self.class_is_subclass_of(receiver, target) as u64)
            }
            NativeMethod::StatusBarOrientation => Ok(self.status_bar_orientation as u64),
            NativeMethod::ShouldAutorotate => Ok(1),
            NativeMethod::SystemName => self.alloc_string(mem, "iOS"),
        }
    }

    fn alloc_xml_object(
        &mut self,
        mem: &mut Mem64,
        class_name: &str,
        object: XmlObject,
    ) -> Result<u64, String> {
        let class = self
            .class_address(class_name)
            .ok_or_else(|| format!("{class_name} is not registered"))?;
        let address = self.alloc_for_class(mem, class)?;
        self.xml_objects.insert(address, object);
        Ok(address)
    }

    fn alloc_xml_node(
        &mut self,
        mem: &mut Mem64,
        doc: u64,
        index: usize,
        class_name: &str,
    ) -> Result<u64, String> {
        self.alloc_xml_object(mem, class_name, XmlObject::Node { doc, index })
    }

    /// Diagnostic only: trace TouchXML queries when
    /// `POMEHLE_ARM64_XML_TRACE` is set. Nothing in the emulator reads it.
    fn xml_trace(&self, text: String) {
        if std::env::var_os("POMEHLE_ARM64_XML_TRACE").is_some() {
            log!("[xml] {text}");
        }
    }

    pub fn array_objects(&self, object: u64) -> Option<&Vec<u64>> {
        self.arrays.get(&object)
    }

    pub fn alloc_array_from(&mut self, mem: &mut Mem64, objects: Vec<u64>) -> Result<u64, String> {
        let class = self
            .class_address("NSArray")
            .ok_or("NSArray is not registered")?;
        let address = self.alloc_for_class(mem, class)?;
        self.arrays.insert(address, objects);
        Ok(address)
    }

    /// `-copy` for the property runtime (`objc_setProperty_*_copy`).
    ///
    /// This returns the receiver, exactly like the native `-copy` installed on
    /// `NSString`: the runtime never deallocates, so a copied property stays
    /// valid, and cloning every copied value on a property write is what made
    /// the guest heap run out during launch. The deviation from Apple is that
    /// a mutable original stays observable through the property.
    pub fn copy_object(&mut self, _mem: &mut Mem64, object: u64) -> Result<u64, String> {
        Ok(object)
    }

    pub fn alloc_image_with(
        &mut self,
        mem: &mut Mem64,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    ) -> Result<u64, String> {
        let class = self
            .class_address("UIImage")
            .ok_or("UIImage is not registered")?;
        let object = self.alloc_for_class(mem, class)?;
        self.images.insert(
            object,
            ImageInfo {
                width,
                height,
                pixels,
                alpha_info: 1,
            },
        );
        Ok(object)
    }

    pub fn is_class_address(&self, address: u64) -> bool {
        self.class_by_address.contains_key(&address)
    }

    pub fn image_info(&self, object: u64) -> Option<&ImageInfo> {
        self.images.get(&object)
    }

    pub fn class_count(&self) -> usize {
        self.classes.len()
    }

    pub fn number_float(&self, object: u64) -> Option<f64> {
        self.number_floats
            .get(&object)
            .copied()
            .or_else(|| self.numbers.get(&object).map(|value| *value as f64))
    }

    pub fn object_class(&self, address: u64) -> Option<&str> {
        self.objects.get(&address).map(String::as_str)
    }

    /// Missing selectors with occurrence counts, most frequent first.
    pub fn unrecognized_selectors(&self) -> Vec<(String, usize)> {
        let mut entries: Vec<_> = self
            .unrecognized
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect();
        entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        entries
    }

    pub fn eagl_presents(&self) -> usize {
        self.eagl_presents
    }

    pub fn eagl_drawable_size(&self) -> (u32, u32) {
        self.eagl_drawable_size
    }

    /// Set the drawable size the UIKit layer reports to the guest and that
    /// `EAGLView`-style renderbuffers keep. Called by the ARM64 session once it
    /// knows the app's supported orientation from Info.plist.
    pub fn set_drawable_size(&mut self, size: (u32, u32)) {
        self.eagl_drawable_size = size;
    }

    /// `UIInterfaceOrientation`: 1 portrait, 3 landscape-left, 4
    /// landscape-right (the values iOS 3.2+ uses for this selector).
    pub fn set_status_bar_orientation(&mut self, orientation: i64) {
        self.status_bar_orientation = orientation;
    }

    pub fn eagl_api(&self) -> u64 {
        self.eagl_api
    }
}

fn parse_method_list(mem: &Mem64, address: u64) -> Result<Vec<Method64>, String> {
    let entsize = read_u32(mem, address)?;
    let count = read_u32(mem, address + 4)? as u64;
    // Low two bits are flags (relative/fixed-up), the rest is entry size.
    let entry_size = (entsize & 0xffff_fffc) as u64;
    if entry_size != 24 {
        return Err(format!(
            "Unsupported 64-bit method_list_t entry size {entry_size} (expected 24)"
        ));
    }
    if count > 10_000 {
        return Err(format!("Implausible method count {count}"));
    }
    let mut methods = Vec::with_capacity(count as usize);
    for i in 0..count {
        let entry = address + 8 + i * entry_size;
        let name = read_cstr(mem, read_u64(mem, entry)?)?;
        let types = read_cstr(mem, read_u64(mem, entry + 8)?)?;
        let imp = read_u64(mem, entry + 16)?;
        methods.push(Method64 { name, types, imp });
    }
    Ok(methods)
}

pub fn read_u64(mem: &Mem64, address: u64) -> Result<u64, String> {
    let mut bytes = [0u8; 8];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = mem
            .read_u8(address + i as u64)
            .ok_or_else(|| format!("ObjC read at {address:#x} is unmapped"))?;
    }
    Ok(u64::from_le_bytes(bytes))
}

pub fn read_u32(mem: &Mem64, address: u64) -> Result<u32, String> {
    let mut bytes = [0u8; 4];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = mem
            .read_u8(address + i as u64)
            .ok_or_else(|| format!("ObjC read at {address:#x} is unmapped"))?;
    }
    Ok(u32::from_le_bytes(bytes))
}

pub fn write_u64(mem: &mut Mem64, address: u64, value: u64) -> Result<(), String> {
    mem.write_bytes(address, &value.to_le_bytes())
        .ok_or_else(|| format!("ObjC write at {address:#x} is unmapped"))
}

pub fn read_cstr(mem: &Mem64, address: u64) -> Result<String, String> {
    if address == 0 {
        return Err("ObjC string pointer is null".into());
    }
    let mut bytes = Vec::new();
    for i in 0..4096u64 {
        let byte = mem
            .read_u8(address + i)
            .ok_or_else(|| format!("ObjC string at {address:#x} is unmapped"))?;
        if byte == 0 {
            return String::from_utf8(bytes).map_err(|_| "ObjC string is not UTF-8".into());
        }
        bytes.push(byte);
    }
    Err("ObjC string is not NUL-terminated within 4096 bytes".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u32(mem: &mut Mem64, address: u64, value: u32) {
        mem.write_bytes(address, &value.to_le_bytes()).unwrap();
    }

    fn map_strings(mem: &mut Mem64, base: u64) {
        mem.map_zeroed_range(base, 0x1000).unwrap();
    }

    fn write_cstr(mem: &mut Mem64, address: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        mem.write_bytes(address, &bytes).unwrap();
    }

    const CLASS_ADDR: u64 = 0x1_0000_2000;
    const META_ADDR: u64 = 0x1_0000_2100;
    const RO_ADDR: u64 = 0x1_0000_2200;
    const META_RO_ADDR: u64 = 0x1_0000_2300;
    const METHODS_ADDR: u64 = 0x1_0000_2400;
    const META_METHODS_ADDR: u64 = 0x1_0000_2500;
    const NAME_ADDR: u64 = 0x1_0000_2600;
    const SEL_ADDR: u64 = 0x1_0000_2650;
    const TYPES_ADDR: u64 = 0x1_0000_2680;

    /// Build a minimal 64-bit class with one instance method and one class
    /// method, mirroring the layout clang emits in `__DATA`/`__DATA_CONST`.
    fn build_class(mem: &mut Mem64) {
        mem.map_zeroed_range(CLASS_ADDR, 0x1000).unwrap();
        write_cstr(mem, NAME_ADDR, "TestClass");
        write_cstr(mem, SEL_ADDR, "doThing");
        write_cstr(mem, TYPES_ADDR, "v16@0:8");

        // class_t
        write_u64(mem, CLASS_ADDR, META_ADDR).unwrap();
        write_u64(mem, CLASS_ADDR + 8, 0).unwrap();
        write_u64(mem, CLASS_ADDR + 32, RO_ADDR).unwrap();
        // metaclass
        write_u64(mem, META_ADDR, CLASS_ADDR).unwrap();
        write_u64(mem, META_ADDR + 32, META_RO_ADDR).unwrap();
        // class_ro_t: flags, instanceStart, instanceSize, reserved, ivarLayout,
        // name, baseMethods
        write_u64(mem, RO_ADDR, 0).unwrap();
        write_u64(mem, RO_ADDR + 8, 16).unwrap();
        write_u64(mem, RO_ADDR + 24, NAME_ADDR).unwrap();
        write_u64(mem, RO_ADDR + 32, METHODS_ADDR).unwrap();
        write_u64(mem, META_RO_ADDR, 1).unwrap(); // RO_META
        write_u64(mem, META_RO_ADDR + 24, NAME_ADDR).unwrap();
        write_u64(mem, META_RO_ADDR + 32, META_METHODS_ADDR).unwrap();

        // method_list_t: entsize=24, count=1, then name/types/imp.
        write_u32(mem, METHODS_ADDR, 24);
        write_u32(mem, METHODS_ADDR + 4, 1);
        write_u64(mem, METHODS_ADDR + 8, SEL_ADDR).unwrap();
        write_u64(mem, METHODS_ADDR + 16, TYPES_ADDR).unwrap();
        write_u64(mem, METHODS_ADDR + 24, 0x1_0000_3000).unwrap();
        write_u32(mem, META_METHODS_ADDR, 24);
        write_u32(mem, META_METHODS_ADDR + 4, 1);
        write_u64(mem, META_METHODS_ADDR + 8, SEL_ADDR).unwrap();
        write_u64(mem, META_METHODS_ADDR + 16, TYPES_ADDR).unwrap();
        write_u64(mem, META_METHODS_ADDR + 24, 0x1_0000_3100).unwrap();
    }

    #[test]
    fn parses_64_bit_class_and_metaclass_methods() {
        let mut mem = Mem64::new();
        build_class(&mut mem);
        let mut runtime = Objc64Runtime::new(&mut mem).unwrap();
        let name = runtime.parse_class(CLASS_ADDR, &mem).unwrap();
        assert_eq!(name, "TestClass");
        let class = runtime.classes.get("TestClass").unwrap();
        assert_eq!(class.instance_size, 16);
        assert_eq!(class.instance_methods.len(), 1);
        assert_eq!(class.instance_methods[0].name, "doThing");
        assert_eq!(class.instance_methods[0].imp, 0x1_0000_3000);
        assert_eq!(class.class_methods.len(), 1);
        assert_eq!(class.class_methods[0].imp, 0x1_0000_3100);
    }

    #[test]
    fn alloc_init_release_dispatch_through_superclass_chain() {
        let mut mem = Mem64::new();
        map_strings(&mut mem, 0x1_0000_4000);
        write_cstr(&mut mem, 0x1_0000_4000, "alloc");
        write_cstr(&mut mem, 0x1_0000_4100, "init");
        write_cstr(&mut mem, 0x1_0000_4200, "release");
        let mut runtime = Objc64Runtime::new(&mut mem).unwrap();
        let nsobject = runtime.register_hle_class("NSObject", None).unwrap();
        runtime
            .register_hle_class("NSAutoreleasePool", Some("NSObject"))
            .unwrap();
        let pool_class = runtime.class_address("NSAutoreleasePool").unwrap();

        let pool = runtime
            .msg_send(&mut mem, pool_class, 0x1_0000_4000, &[])
            .unwrap();
        assert_ne!(pool, 0);
        assert_eq!(runtime.object_class(pool), Some("NSAutoreleasePool"));
        assert_eq!(read_u64(&mem, pool).unwrap(), pool_class);

        assert_eq!(
            runtime
                .msg_send(&mut mem, pool, 0x1_0000_4100, &[])
                .unwrap(),
            pool
        );
        assert_eq!(
            runtime
                .msg_send(&mut mem, pool, 0x1_0000_4200, &[])
                .unwrap(),
            0
        );
        assert_eq!(runtime.object_class(pool), None);

        // The class symbol resolver returns real class objects, not stubs.
        assert_eq!(
            runtime.resolve_symbol("_OBJC_CLASS_$_NSObject"),
            Some(nsobject)
        );
        assert_eq!(
            runtime.resolve_symbol("_OBJC_METACLASS_$_NSObject"),
            runtime.classes.get("NSObject").map(|c| c.metaclass)
        );
        assert_eq!(runtime.resolve_symbol("_UIApplicationMain"), None);
    }

    #[test]
    fn super_lookup_starts_at_the_given_superclass() {
        let mut mem = Mem64::new();
        map_strings(&mut mem, 0x1_0000_4000);
        write_cstr(&mut mem, 0x1_0000_4000, "foo");
        let mut runtime = Objc64Runtime::new(&mut mem).unwrap();
        runtime.register_hle_class("NSObject", None).unwrap();
        let base_class = runtime
            .register_hle_class("Base", Some("NSObject"))
            .unwrap();
        let sub_class = runtime.register_hle_class("Sub", Some("Base")).unwrap();
        runtime.install_native("Base", "foo", false, NativeMethod::Init);
        runtime.install_native("Sub", "foo", false, NativeMethod::ClassMethod);

        let object = runtime.alloc_for_class(&mut mem, sub_class).unwrap();
        let selector = runtime.intern_selector(&mut mem, "foo").unwrap();

        // Normal dispatch finds Sub's own override.
        let (_, dispatch) = runtime.lookup_method(&mem, object, selector).unwrap();
        match dispatch {
            Dispatch64::Native { class, .. } => assert_eq!(class, "Sub"),
            other => panic!("expected Sub native method, got {other:?}"),
        }

        // A super send starts at Base, so it sees Base's implementation.
        let (_, dispatch) = runtime
            .lookup_method_with_start(&mem, object, selector, Some((base_class, false)))
            .unwrap();
        match dispatch {
            Dispatch64::Native { class, .. } => assert_eq!(class, "Base"),
            other => panic!("expected Base native method, got {other:?}"),
        }
    }

    #[test]
    fn nil_receiver_returns_zero_and_is_recorded() {
        let mut mem = Mem64::new();
        map_strings(&mut mem, 0x1_0000_4000);
        write_cstr(&mut mem, 0x1_0000_4000, "release");
        let mut runtime = Objc64Runtime::new(&mut mem).unwrap();
        assert_eq!(
            runtime.msg_send(&mut mem, 0, 0x1_0000_4000, &[]).unwrap(),
            0
        );
        assert_eq!(runtime.calls.len(), 1);
        assert_eq!(runtime.calls[0].class, "nil");
    }
    #[test]
    fn foundation_string_format_components_and_dictionary() {
        let mut mem = Mem64::new();
        let mut objc = Objc64Runtime::new(&mut mem).unwrap();
        objc.register_hle_class("NSObject", None).unwrap();
        for (name, superclass) in [
            ("NSString", "NSObject"),
            ("__NSCFConstantString", "NSString"),
            ("NSNumber", "NSObject"),
            ("NSArray", "NSObject"),
            ("NSMutableArray", "NSArray"),
            ("NSDictionary", "NSObject"),
            ("NSMutableDictionary", "NSDictionary"),
        ] {
            objc.register_hle_class(name, Some(superclass)).unwrap();
        }

        let format = objc.alloc_string(&mut mem, "Hello %@ %d").unwrap();
        let name = objc.alloc_string(&mut mem, "world").unwrap();
        let format_text = objc.read_string_object(&mem, format).unwrap().unwrap();
        assert_eq!(
            objc.format_string(&mem, &format_text, &[name, 7]),
            "Hello world 7"
        );

        let separator = objc.alloc_string(&mut mem, ",").unwrap();
        let input = objc.alloc_string(&mut mem, "a,b,,c").unwrap();
        let array = objc
            .call_native(
                NativeMethod::StringComponents,
                &mut mem,
                input,
                0,
                false,
                &[separator],
            )
            .unwrap();
        let parts: Vec<String> = objc.arrays[&array]
            .iter()
            .map(|object| objc.read_string_object(&mem, *object).unwrap().unwrap())
            .collect();
        assert_eq!(parts, ["a", "b", "", "c"]);

        let number_text = objc.alloc_string(&mut mem, "-42abc").unwrap();
        assert_eq!(
            objc.call_native(
                NativeMethod::StringIntValue,
                &mut mem,
                number_text,
                0,
                false,
                &[],
            )
            .unwrap() as i64,
            -42
        );

        let key = objc.alloc_string(&mut mem, "key").unwrap();
        let value = objc.alloc_string(&mut mem, "value").unwrap();
        let dict_class = objc.class_address("NSDictionary").unwrap();
        let dictionary = objc
            .call_native(
                NativeMethod::DictWithObjects,
                &mut mem,
                0,
                dict_class,
                true,
                &[value, key],
            )
            .unwrap();
        assert_eq!(
            objc.call_native(
                NativeMethod::DictGet,
                &mut mem,
                dictionary,
                0,
                false,
                &[key]
            )
            .unwrap(),
            value
        );
        assert_eq!(
            objc.call_native(NativeMethod::DictCount, &mut mem, dictionary, 0, false, &[])
                .unwrap(),
            1
        );
    }
    #[test]
    fn ns_mutable_string_append_string_mutates_receiver() {
        let mut mem = Mem64::new();
        let mut objc = Objc64Runtime::new(&mut mem).unwrap();
        objc.register_hle_class("NSObject", None).unwrap();
        objc.register_hle_class("NSString", Some("NSObject"))
            .unwrap();
        objc.register_hle_class("NSMutableString", Some("NSString"))
            .unwrap();
        let class = objc.class_address("NSMutableString").unwrap();
        let receiver = objc.alloc_string(&mut mem, "Round#").unwrap();
        let suffix = objc.alloc_string(&mut mem, "3").unwrap();
        let result = objc
            .call_native(
                NativeMethod::StringAppendTo,
                &mut mem,
                receiver,
                class,
                false,
                &[suffix],
            )
            .unwrap();
        assert_eq!(result, receiver);
        assert_eq!(
            objc.read_string_object(&mem, receiver).unwrap().as_deref(),
            Some("Round#3")
        );
    }

    #[test]
    fn mutable_array_inherits_native_array_enumeration() {
        let mut mem = Mem64::new();
        let mut objc = Objc64Runtime::new(&mut mem).unwrap();
        objc.register_hle_class("NSObject", None).unwrap();
        objc.register_hle_class("NSArray", Some("NSObject"))
            .unwrap();
        objc.register_hle_class("NSMutableArray", Some("NSArray"))
            .unwrap();
        objc.register_hle_class("NSEnumerator", Some("NSObject"))
            .unwrap();
        let class = objc.class_address("NSMutableArray").unwrap();
        let object = objc.alloc_for_class(&mut mem, class).unwrap();
        let selector = objc.intern_selector(&mut mem, "objectEnumerator").unwrap();
        let (_, dispatch) = objc.lookup_method(&mem, object, selector).unwrap();
        assert!(matches!(dispatch, Dispatch64::Native { .. }));
    }

    /// `objc_setProperty_*_copy` stores a copy. This runtime returns the
    /// receiver for `-copy` (it never deallocates), so the property must end
    /// up holding the value the guest handed in rather than nil.
    #[test]
    fn copy_object_keeps_the_value_alive() {
        let mut mem = Mem64::new();
        let mut objc = Objc64Runtime::new(&mut mem).unwrap();
        for (name, superclass) in [
            ("NSObject", None),
            ("NSString", Some("NSObject")),
            ("NSArray", Some("NSObject")),
        ] {
            objc.register_hle_class(name, superclass).unwrap();
        }

        let text = objc.alloc_string(&mut mem, "unit_light_soldier").unwrap();
        assert_eq!(objc.copy_object(&mut mem, text).unwrap(), text);
        assert_eq!(
            objc.read_string_object(&mem, text).unwrap().as_deref(),
            Some("unit_light_soldier")
        );

        let array = objc.alloc_array_from(&mut mem, vec![text]).unwrap();
        assert_eq!(objc.copy_object(&mut mem, array).unwrap(), array);
        assert_eq!(objc.array_objects(array), Some(&vec![text]));

        // nil stays nil: a copied nil must not become a dangling pointer.
        assert_eq!(objc.copy_object(&mut mem, 0).unwrap(), 0);
    }

    #[test]
    fn mutating_array_and_number_accessors_are_installed() {
        let mut mem = Mem64::new();
        let mut objc = Objc64Runtime::new(&mut mem).unwrap();
        for (name, superclass) in [
            ("NSObject", None),
            ("NSNumber", Some("NSObject")),
            ("NSArray", Some("NSObject")),
            ("NSMutableArray", Some("NSArray")),
        ] {
            objc.register_hle_class(name, superclass).unwrap();
        }

        // The guest removes enemies, projectiles and towers from its own lists
        // every frame and reads path nodes through -unsignedIntValue; a missing
        // selector here silently stalls the wave instead of crashing.
        for selector in [
            "removeObject:",
            "removeObjectAtIndex:",
            "insertObject:atIndex:",
            "replaceObjectAtIndex:withObject:",
            "indexOfObject:",
            "exchangeObjectAtIndex:withObjectAtIndex:",
            "addObjectsFromArray:",
            "removeObjectsInArray:",
            "firstObject",
        ] {
            assert!(
                objc.native.contains_key(&(
                    "NSMutableArray".to_string(),
                    selector.to_string(),
                    false
                )),
                "{selector} must be installed on NSMutableArray"
            );
        }
        for selector in [
            "unsignedIntValue",
            "unsignedLongValue",
            "longLongValue",
            "stringValue",
            "initWithInt:",
            "initWithUnsignedInt:",
        ] {
            assert!(
                objc.native
                    .contains_key(&("NSNumber".to_string(), selector.to_string(), false)),
                "{selector} must be installed on NSNumber"
            );
        }

        let array_class = objc.class_address("NSMutableArray").unwrap();
        let number_class = objc.class_address("NSNumber").unwrap();
        let array = objc.alloc_for_class(&mut mem, array_class).unwrap();
        let first = objc.alloc_number(&mut mem, 103).unwrap();
        let second = objc.alloc_number(&mut mem, 104).unwrap();
        let third = objc.alloc_number(&mut mem, 105).unwrap();
        for object in [first, second, third] {
            objc.call_native(
                NativeMethod::ArrayAdd,
                &mut mem,
                array,
                array_class,
                false,
                &[object],
            )
            .unwrap();
        }
        assert_eq!(
            objc.array_objects(array).map(|objects| objects.len()),
            Some(3)
        );

        // A different NSNumber holding the same value is equal, like -isEqual:.
        let twin = objc.alloc_number(&mut mem, 104).unwrap();
        let index = objc
            .call_native(
                NativeMethod::ArrayIndexOfObject,
                &mut mem,
                array,
                array_class,
                false,
                &[twin],
            )
            .unwrap();
        assert_eq!(index, 1);

        objc.call_native(
            NativeMethod::ArrayRemoveObject,
            &mut mem,
            array,
            array_class,
            false,
            &[twin],
        )
        .unwrap();
        assert_eq!(
            objc.array_objects(array).cloned().unwrap(),
            vec![first, third]
        );

        objc.call_native(
            NativeMethod::ArrayRemoveAtIndex,
            &mut mem,
            array,
            array_class,
            false,
            &[0],
        )
        .unwrap();
        assert_eq!(objc.array_objects(array).cloned().unwrap(), vec![third]);

        // An out of range removal is a no-op instead of a panic.
        objc.call_native(
            NativeMethod::ArrayRemoveAtIndex,
            &mut mem,
            array,
            array_class,
            false,
            &[9],
        )
        .unwrap();
        assert_eq!(objc.array_objects(array).cloned().unwrap(), vec![third]);

        objc.call_native(
            NativeMethod::ArrayInsertAtIndex,
            &mut mem,
            array,
            array_class,
            false,
            &[first, 0],
        )
        .unwrap();
        objc.call_native(
            NativeMethod::ArrayReplaceAtIndex,
            &mut mem,
            array,
            array_class,
            false,
            &[1, second],
        )
        .unwrap();
        assert_eq!(
            objc.array_objects(array).cloned().unwrap(),
            vec![first, second]
        );

        let value = objc
            .call_native(
                NativeMethod::NumberU64Value,
                &mut mem,
                second,
                number_class,
                false,
                &[],
            )
            .unwrap();
        assert_eq!(value, 104);

        // -initWithInt: initialises the receiver it was sent to.
        let fresh = objc.alloc_for_class(&mut mem, number_class).unwrap();
        let initialised = objc
            .call_native(
                NativeMethod::NumberInitU64,
                &mut mem,
                fresh,
                number_class,
                false,
                &[7],
            )
            .unwrap();
        assert_eq!(initialised, fresh);
        assert_eq!(objc.number_value(fresh), Some(7.0));
    }
}
