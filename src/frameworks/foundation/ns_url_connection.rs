/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `NSURLConnection`.

use super::{ns_error::FAILING_URL_STRING_KEY, ns_string, NSInteger};
use crate::abi::CallFromHost;
use crate::environment::Environment;
use crate::mem::{MutPtr, MutVoidPtr};
use crate::objc::{
    autorelease, id, msg, msg_class, nil, objc_classes, release, retain, ClassExports, HostObject,
    NSZonePtr,
};
use std::borrow::Cow;

const NSURLErrorDomain: &str = "NSURLErrorDomain";

/// Our helper type, Foundation just uses ints.
type NSURLErrorCode = NSInteger;
const NSURLErrorNotConnectedToInternet: NSURLErrorCode = -1009;

#[derive(Default)]
pub struct State {
    pending: Vec<id>,
    completions: Vec<(id, id)>, // retained queue and invocation operation
}

struct Completion {
    block: MutVoidPtr,
}
impl HostObject for Completion {}
#[derive(Default)]
struct Connection {
    request: id,
    delegate: id,
    started: bool,
    cancelled: bool,
}
impl HostObject for Connection {}

/// Deliver pending connection failures asynchronously on the main loop.
/// This backend does not send HTTP requests.
pub(crate) fn pump(env: &mut Environment) {
    let pending = std::mem::take(&mut env.framework_state.foundation.ns_url_connection.pending);
    let completions =
        std::mem::take(&mut env.framework_state.foundation.ns_url_connection.completions);
    for connection in pending {
        let c = env.objc.borrow::<Connection>(connection);
        let (request, delegate, cancelled) = (c.request, c.delegate, c.cancelled);
        if !cancelled && delegate != nil {
            let selector = env
                .objc
                .register_host_selector("connection:didFailWithError:".into(), &mut env.mem);
            let responds: bool = msg![env; delegate respondsToSelector:selector];
            if responds {
                let domain = ns_string::get_static_str(env, NSURLErrorDomain);
                let url: id = msg![env; request URL];
                let url_string: id = msg![env; url absoluteString];
                let user_info = if url_string == nil {
                    nil
                } else {
                    let key = ns_string::get_static_str(env, FAILING_URL_STRING_KEY);
                    msg_class![env; NSDictionary dictionaryWithObject:url_string forKey:key]
                };
                let error: id = msg_class![env; NSError errorWithDomain:domain code:NSURLErrorNotConnectedToInternet userInfo:user_info];
                retain(env, error);
                retain(env, delegate);
                let _: () = msg![env; delegate connection:connection didFailWithError:error];
                release(env, delegate);
                release(env, error);
            }
        }
        let c = env.objc.borrow_mut::<Connection>(connection);
        let delegate = std::mem::replace(&mut c.delegate, nil);
        release(env, delegate);
        release(env, connection);
    }
    for (queue, operation) in completions {
        let _: () = msg![env; queue addOperation:operation];
        release(env, operation);
        release(env, queue);
    }
}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation NSURLConnection: NSObject

+ (bool)canHandleRequest:(id)request {
    // This backend reports transport failures asynchronously. It still
    // advertises the standard URL schemes it understands; returning false for
    // every request makes callers treat HTTP(S) loads as impossible and skip
    // creating a connection (so no failure callback is ever delivered).
    let Some(scheme) = request_scheme(env, request) else {
        return false;
    };
    can_handle_url_scheme(&scheme)
}

+ (id)allocWithZone:(NSZonePtr)_zone {
    env.objc.alloc_object(this,Box::<Connection>::default(),&mut env.mem)
}
+ (())sendAsynchronousRequest:(id)_request queue:(id)queue completionHandler:(id)handler {
    if handler == nil { return; }
    // Match the existing offline HTTP backend, delivering failure later.
    let block = crate::libc::dispatch::_Block_copy(env, handler.cast_const().cast());
    let class = env.objc.get_known_class("_PomeHLEURLConnectionCompletion", &mut env.mem);
    let target = env.objc.alloc_object(class, Box::new(Completion { block }), &mut env.mem);
    let selector = env.objc.register_host_selector("complete".into(), &mut env.mem);
    let operation: id = msg_class![env; NSInvocationOperation alloc];
    let operation: id = msg![env; operation initWithTarget:target selector:selector object:nil];
    release(env, target);
    let queue = if queue == nil { msg_class![env; NSOperationQueue mainQueue] } else { queue };
    retain(env, queue);
    env.framework_state.foundation.ns_url_connection.completions.push((queue, operation));
}
+ (id)sendSynchronousRequest:(id)request // NSURLRequest *
           returningResponse:(MutPtr<id>)response // NSURLResponse **
                       error:(MutPtr<id>)out_error { // NSError **
    log!(
        "TODO: [NSURLConnection sendSynchronousRequest:{:?} ('{}') response:{:?} error:{:?}] -> nil",
        request,
        url_string_from_request(env, request),
        response,
        out_error,
    );
    if !response.is_null() {
        env.mem.write(response, nil);
    }
    if !out_error.is_null() {
        let domain = ns_string::get_static_str(env, NSURLErrorDomain);
        let error = msg_class![env; NSError alloc];
        // TODO: fill userInfo
        let error = msg![env; error initWithDomain:domain code:NSURLErrorNotConnectedToInternet userInfo:nil];
        autorelease(env, error);
        env.mem.write(out_error, error);
        if env.options.network_trace {
            crate::network_trace::record(env, "network_error", serde_json::json!({
                "api":"NSURLConnection.sendSynchronousRequest",
                "error_object":error.to_bits(), "domain":NSURLErrorDomain,
                "code":NSURLErrorNotConnectedToInternet, "source":"existing_stub"
            }));
        }
    }
    nil
}

+ (id)connectionWithRequest:(id)request // NSURLRequest *
                   delegate:(id)delegate {
    let new: id = msg![env; this alloc];
    let new: id = msg![env; new initWithRequest:request delegate:delegate];
    autorelease(env, new)
}

- (())dealloc {
    let c=env.objc.borrow::<Connection>(this);
    let (request,delegate)=(c.request,c.delegate);
    release(env,request);release(env,delegate);
    env.objc.dealloc_object(this,&mut env.mem)
}
- (())start {
    let c=env.objc.borrow_mut::<Connection>(this);
    if c.started || c.cancelled {return;}
    c.started=true;
    retain(env,this);
    env.framework_state.foundation.ns_url_connection.pending.push(this);
}
- (())cancel {env.objc.borrow_mut::<Connection>(this).cancelled=true;}
- (())scheduleInRunLoop:(id)_run_loop forMode:(id)_mode {
    // This local-only failure backend is drained by the existing main loop.
}
- (())unscheduleFromRunLoop:(id)_run_loop forMode:(id)_mode {}
- (id)originalRequest {env.objc.borrow::<Connection>(this).request}
- (id)currentRequest {env.objc.borrow::<Connection>(this).request}

- (id)initWithRequest:(id)request // NSURLRequest *
             delegate:(id)delegate {
    msg![env; this initWithRequest:request delegate:delegate startImmediately:true]
}

- (id)initWithRequest:(id)request // NSURLRequest *
             delegate:(id)delegate
     startImmediately:(bool)start_immediately {
    if request == nil {
        release(env, this);
        return nil;
    }
    retain(env, request);
    retain(env, delegate);
    let connection = env.objc.borrow_mut::<Connection>(this);
    connection.request = request;
    connection.delegate = delegate;
    if start_immediately {
        let _: () = msg![env; this start];
    }
    this
}

@end

@implementation _PomeHLEURLConnectionCompletion: NSObject

- (id)complete {
    let block = env.objc.borrow::<Completion>(this).block;
    let domain = ns_string::get_static_str(env, NSURLErrorDomain);
    let error: id = msg_class![env; NSError errorWithDomain:domain code:NSURLErrorNotConnectedToInternet userInfo:nil];
    let invoke = crate::libc::dispatch::block_invoke_function(env, block.cast_const());
    let _: () = invoke.call_from_host(env, (block, nil, nil, error));
    nil
}

- (())dealloc {
    let block = env.objc.borrow::<Completion>(this).block;
    crate::libc::dispatch::_Block_release(env, block);
    env.objc.dealloc_object(this, &mut env.mem);
}

@end

};

fn request_scheme(env: &mut Environment, request: id) -> Option<String> {
    if request == nil {
        return None;
    }
    let url: id = msg![env; request URL];
    if url == nil {
        return None;
    }
    let scheme: id = msg![env; url scheme];
    if scheme == nil {
        return None;
    }
    Some(ns_string::to_rust_string(env, scheme).to_ascii_lowercase())
}

fn can_handle_url_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "file")
}

fn url_string_from_request(env: &mut Environment, request: id) -> Cow<'static, str> {
    if request == nil {
        Cow::from("(null)")
    } else {
        let url = msg![env; request URL];
        let ns_string = msg![env; url absoluteString];
        ns_string::to_rust_string(env, ns_string)
    }
}

#[cfg(test)]
mod tests {
    use super::can_handle_url_scheme;

    #[test]
    fn can_handle_standard_url_schemes() {
        assert!(can_handle_url_scheme("http"));
        assert!(can_handle_url_scheme("https"));
        assert!(can_handle_url_scheme("file"));
        assert!(!can_handle_url_scheme("about"));
        assert!(!can_handle_url_scheme(""));
    }
}
