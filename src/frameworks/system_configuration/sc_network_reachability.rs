/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! SCNetworkReachability

use crate::abi::{CallFromHost, GuestFunction};
use crate::dyld::{export_c_func, FunctionExports};
use crate::frameworks::core_foundation::cf_allocator::{kCFAllocatorDefault, CFAllocatorRef};
use crate::frameworks::core_foundation::CFRelease;
use crate::frameworks::core_foundation::CFRetain;
use crate::frameworks::core_foundation::CFTypeRef;
use crate::libc::sys::socket::sockaddr;
use crate::mem::{ConstPtr, MutPtr, MutVoidPtr, Ptr};
use crate::objc::{msg, objc_classes, release, retain, Class, ClassExports, HostObject};
use crate::Environment;
use std::net::SocketAddrV4;

type SCNetworkReachabilityFlags = u32;
const kSCNetworkReachabilityFlagsReachable: SCNetworkReachabilityFlags = 1 << 1;
const kSCNetworkReachabilityFlagsIsDirect: SCNetworkReachabilityFlags = 1 << 17;

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

// SCNetworkReachabilityRef is not explicitly stated to be CFType-based type,
// but the result of "Create" or "Copy" functions here is expected to be
// released with CFRelease().
@implementation _PomeHLE_SCNetworkReachability: NSObject
@end

};

#[derive(Default)]
struct SCNetworkReachabilityHostObject {
    address: Option<SocketAddrV4>,
    /// Created from a host name rather than an address.
    named: bool,
    callback: Option<GuestFunction>,
    info: MutVoidPtr,
    scheduled: bool,
}
impl HostObject for SCNetworkReachabilityHostObject {}

struct PendingReachabilityCallback {
    target: SCNetworkReachabilityRef,
    callout: GuestFunction,
    info: MutVoidPtr,
}

#[derive(Default)]
pub struct State {
    pending: Vec<PendingReachabilityCallback>,
}

fn reachability_flags(env: &mut Environment, target: SCNetworkReachabilityRef) -> u32 {
    if !env.options.network_access {
        return 0;
    }
    let (named, address) = {
        let host_object = env.objc.borrow::<SCNetworkReachabilityHostObject>(target);
        (host_object.named, host_object.address)
    };
    if named || address.is_some_and(|addr| addr.ip().is_unspecified()) {
        if let Some(reachable) = crate::frameworks::game_kit::local_route(env) {
            return if reachable {
                kSCNetworkReachabilityFlagsReachable
            } else {
                0
            };
        }
    }
    if address.is_some_and(|addr| addr.ip().is_link_local()) {
        return kSCNetworkReachabilityFlagsReachable | kSCNetworkReachabilityFlagsIsDirect;
    }
    0
}

/// Deliver scheduled reachability callbacks on the main loop.
pub(crate) fn pump(env: &mut Environment) {
    let pending = std::mem::take(&mut env.framework_state.system_configuration.pending);
    for item in pending {
        let scheduled = {
            let host_object = env
                .objc
                .borrow::<SCNetworkReachabilityHostObject>(item.target);
            host_object.scheduled
                && host_object.callback.is_some_and(|cb| {
                    cb.addr_with_thumb_bit() == item.callout.addr_with_thumb_bit()
                })
        };
        if scheduled {
            let flags = reachability_flags(env, item.target);
            let _: () = item
                .callout
                .call_from_host(env, (item.target, flags, item.info));
        }
        release(env, item.target);
    }
}

// See comment for `_PomeHLE_SCNetworkReachability` class
type SCNetworkReachabilityRef = CFTypeRef;

fn SCNetworkReachabilityCreateWithName(
    env: &mut Environment,
    allocator: CFAllocatorRef,
    name: ConstPtr<u8>,
) -> SCNetworkReachabilityRef {
    assert!(allocator == kCFAllocatorDefault || env.mem.read(allocator).is_system_default()); // unimplemented
    if env
        .bundle
        .bundle_identifier()
        .starts_with("com.chillingo.cuttherope")
        && env.mem.cstr_at_utf8(name).unwrap() == "chillingo-crystal.appspot.com"
    {
        log!("Applying game-specific hack for Cut the Rope: SCNetworkReachabilityCreateWithName(\"chillingo-crystal.appspot.com\") returns NULL");
        return Ptr::null();
    }
    let isa = env
        .objc
        .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem);
    if env.options.network_trace {
        let name = env.mem.cstr_at_utf8(name).ok().map(str::to_owned);
        crate::network_trace::record(
            env,
            "reachability_name",
            serde_json::json!({ "name": name }),
        );
    }
    let res = env.objc.alloc_object(
        isa,
        Box::new(SCNetworkReachabilityHostObject {
            address: None,
            named: true,
            callback: None,
            info: MutVoidPtr::null(),
            scheduled: false,
        }),
        &mut env.mem,
    );
    log!(
        "TODO: SCNetworkReachabilityCreateWithName({:?}, {:?} {:?}) -> {:?}",
        allocator,
        name,
        env.mem.cstr_at_utf8(name),
        res
    );
    res
}

fn SCNetworkReachabilityCreateWithAddress(
    env: &mut Environment,
    allocator: CFAllocatorRef,
    address: ConstPtr<sockaddr>,
) -> SCNetworkReachabilityRef {
    assert!(allocator == kCFAllocatorDefault || env.mem.read(allocator).is_system_default()); // unimplemented
    let isa = env
        .objc
        .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem);
    let address_val = env.mem.read(address);
    if env.options.network_trace {
        crate::network_trace::record(
            env,
            "reachability_address",
            serde_json::json!({
                "address":address_val.to_sockaddr_v4().to_string()
            }),
        );
    }
    let res = env.objc.alloc_object(
        isa,
        Box::new(SCNetworkReachabilityHostObject {
            address: Some(address_val.to_sockaddr_v4()),
            named: false,
            callback: None,
            info: MutVoidPtr::null(),
            scheduled: false,
        }),
        &mut env.mem,
    );
    log_dbg!(
        "SCNetworkReachabilityCreateWithAddress({:?}, {:?} ({})) -> {:?}",
        allocator,
        address,
        address_val.to_sockaddr_v4(),
        res
    );
    res
}

fn SCNetworkReachabilityGetFlags(
    env: &mut Environment,
    target: SCNetworkReachabilityRef,
    flags: MutPtr<SCNetworkReachabilityFlags>,
) -> bool {
    if !env.options.network_access {
        if env.options.network_trace {
            crate::network_trace::record(
                env,
                "reachability_result",
                serde_json::json!({
                    "target":target.to_bits(), "network_access":false,
                    "success":false, "flags_written":false
                }),
            );
        }
        log_dbg!(
            "Network access is disabled, SCNetworkReachabilityGetFlags({:?}, {:?}) -> false",
            target,
            flags
        );
        return false;
    }

    let target_class: Class = msg![env; target class];
    assert_eq!(
        target_class,
        env.objc
            .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem)
    );
    let host_object = env.objc.borrow::<SCNetworkReachabilityHostObject>(target);
    let local_default = host_object.named
        || host_object
            .address
            .is_some_and(|addr| addr.ip().is_unspecified());
    // MHP2G queries the default route before it calls GameKit, and MHFU does
    // the same with a host name (www.capcom.co.jp). A name can't be resolved
    // without sending packets, so it is answered like the default route. Keep
    // the old behavior unless the local backend is explicitly enabled, and
    // report an actual OS route snapshot rather than treating configuration as
    // success.
    if local_default {
        if let Some(reachable) = crate::frameworks::game_kit::local_route(env) {
            let out_flags = if reachable {
                kSCNetworkReachabilityFlagsReachable
            } else {
                0
            };
            env.mem.write(flags, out_flags);
            if env.options.network_trace {
                crate::network_trace::record(
                    env,
                    "reachability_result",
                    serde_json::json!({
                        "target":target.to_bits(),"success":true,"flags_written":true,
                        "flags":out_flags,"source":"local_gamekit_os_route_no_peer_probe"
                    }),
                );
            }
            return true;
        }
    }
    let host_object = env.objc.borrow::<SCNetworkReachabilityHostObject>(target);
    if let Some(addr) = host_object.address {
        if addr.ip().is_link_local() {
            log_dbg!(
                "SCNetworkReachabilityGetFlags({:?}, {:?}) -> true",
                target,
                flags
            );
            // Those corresponds to local WiFi connection on a real iOS device
            // TODO: actually check for the connectivity
            // (but do we _really_ need it?)
            let out_flags =
                kSCNetworkReachabilityFlagsReachable | kSCNetworkReachabilityFlagsIsDirect;
            env.mem.write(flags, out_flags);
            if env.options.network_trace {
                crate::network_trace::record(
                    env,
                    "reachability_result",
                    serde_json::json!({
                        "target":target.to_bits(), "network_access":true,
                        "success":true, "flags_written":true, "flags":out_flags,
                        "source":"existing_link_local_shortcut"
                    }),
                );
            }
            return true;
        }
    }
    log!(
        "TODO: SCNetworkReachabilityGetFlags({:?}, {:?}) -> false",
        target,
        flags
    );
    false
}

fn SCNetworkReachabilitySetCallback(
    env: &mut Environment,
    target: SCNetworkReachabilityRef,
    callout: GuestFunction, // SCNetworkReachabilityCallBack
    context: MutVoidPtr,    // SCNetworkReachabilityContext *
) -> bool {
    let target_class: Class = msg![env; target class];
    assert_eq!(
        target_class,
        env.objc
            .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem)
    );
    let info = if context.is_null() {
        MutVoidPtr::null()
    } else {
        // 32-bit guest layout: { CFIndex version; void *info; ... }.
        let info_bits = env.mem.read(context.cast::<u32>() + 1);
        MutVoidPtr::from_bits(info_bits)
    };
    let callout = if callout.addr_with_thumb_bit() == 0 {
        None
    } else {
        Some(callout)
    };
    let host_object = env
        .objc
        .borrow_mut::<SCNetworkReachabilityHostObject>(target);
    host_object.callback = callout;
    host_object.info = info;
    true
}

fn SCNetworkReachabilityScheduleWithRunLoop(
    env: &mut Environment,
    target: SCNetworkReachabilityRef,
    _run_loop: CFTypeRef,      // CFRunLoopRef
    _run_loop_mode: CFTypeRef, // CFStringRef
) -> bool {
    if target.is_null() {
        return false;
    }
    let target_class: Class = msg![env; target class];
    assert_eq!(
        target_class,
        env.objc
            .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem)
    );
    let (callback, info, already_scheduled) = {
        let host_object = env.objc.borrow::<SCNetworkReachabilityHostObject>(target);
        (
            host_object.callback,
            host_object.info,
            host_object.scheduled,
        )
    };
    if already_scheduled {
        return true;
    }
    let Some(callout) = callback else {
        return false;
    };
    env.objc
        .borrow_mut::<SCNetworkReachabilityHostObject>(target)
        .scheduled = true;
    retain(env, target);
    env.framework_state
        .system_configuration
        .pending
        .push(PendingReachabilityCallback {
            target,
            callout,
            info,
        });
    true
}

fn SCNetworkReachabilityUnscheduleFromRunLoop(
    env: &mut Environment,
    target: SCNetworkReachabilityRef,
    _run_loop: CFTypeRef,      // CFRunLoopRef
    _run_loop_mode: CFTypeRef, // CFStringRef
) -> bool {
    if target.is_null() {
        return false;
    }
    let target_class: Class = msg![env; target class];
    assert_eq!(
        target_class,
        env.objc
            .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem)
    );
    env.objc
        .borrow_mut::<SCNetworkReachabilityHostObject>(target)
        .scheduled = false;
    true
}

fn SCNetworkReachabilityCreateWithAddressPair(
    env: &mut Environment,
    _allocator: CFAllocatorRef,
    _local: ConstPtr<u8>,
    _remote: ConstPtr<u8>,
) -> SCNetworkReachabilityRef {
    let isa = env
        .objc
        .get_known_class("_PomeHLE_SCNetworkReachability", &mut env.mem);
    env.objc.alloc_object(
        isa,
        Box::new(SCNetworkReachabilityHostObject::default()),
        &mut env.mem,
    )
}

pub fn SCNetworkReachabilityRelease(env: &mut Environment, target: SCNetworkReachabilityRef) {
    if !target.is_null() {
        CFRelease(env, target);
    }
}

pub fn SCNetworkReachabilityRetain(
    env: &mut Environment,
    target: SCNetworkReachabilityRef,
) -> SCNetworkReachabilityRef {
    if !target.is_null() {
        CFRetain(env, target)
    } else {
        target
    }
}

fn SCNetworkReachabilitySetDispatchQueue(
    _env: &mut Environment,
    _target: SCNetworkReachabilityRef,
    _queue: MutVoidPtr,
) -> bool {
    false
}

pub const FUNCTIONS: FunctionExports = &[
    export_c_func!(SCNetworkReachabilityCreateWithName(_, _)),
    export_c_func!(SCNetworkReachabilityCreateWithAddress(_, _)),
    export_c_func!(SCNetworkReachabilityGetFlags(_, _)),
    export_c_func!(SCNetworkReachabilitySetCallback(_, _, _)),
    export_c_func!(SCNetworkReachabilityScheduleWithRunLoop(_, _, _)),
    export_c_func!(SCNetworkReachabilityUnscheduleFromRunLoop(_, _, _)),
    export_c_func!(SCNetworkReachabilityCreateWithAddressPair(_, _, _)),
    export_c_func!(SCNetworkReachabilityRelease(_)),
    export_c_func!(SCNetworkReachabilityRetain(_)),
    export_c_func!(SCNetworkReachabilitySetDispatchQueue(_, _)),
];
