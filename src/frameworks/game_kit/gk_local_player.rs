/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `GKLocalPlayer`.

use super::local_network::{self, AuthenticationCallback};
use crate::dyld::{ConstantExports, HostConstant};
use crate::frameworks::foundation::ns_string;
use crate::objc::{id, msg, msg_super, nil, objc_classes, ClassExports};

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation GKPlayer: NSObject

- (id)alias {
    ns_string::get_static_str(env, "Unknown")
}

@end

@implementation GKLocalPlayer: GKPlayer

+ (id)localPlayer {
    if let Some(player)=env.framework_state.game_kit.local.local_player {return player;}
    let player:id=msg![env; this new];
    env.framework_state.game_kit.local.local_player=Some(player);
    player
}

- (id)alias {
    if local_network::enabled(env) && env.framework_state.game_kit.local.authenticated {
        return msg![env; this playerID];
    }
    msg_super![env; this alias]
}

- (id)playerID {
    if !local_network::enabled(env) { return nil; }
    let identity=local_network::identity(env);
    let string=crate::frameworks::foundation::ns_string::from_rust_string(env,local_network::alias(identity));
    crate::objc::autorelease(env,string)
}
- (bool)isAuthenticated {env.framework_state.game_kit.local.authenticated}
- (id)authenticateHandler {
    local_network::authenticate_handler(env)
}
- (())setAuthenticateHandler:(id)handler {
    local_network::set_auth(env, handler, AuthenticationCallback::Handler);
}
- (())authenticateWithCompletionHandler:(id)completion {
    local_network::set_auth(env, completion, AuthenticationCallback::Completion);
}

@end

};

pub const GKPlayerAuthenticationDidChangeNotificationName: &str =
    "GKPlayerAuthenticationDidChangeNotificationName";

/// `NSNotificationName` values.
pub const CONSTANTS: ConstantExports = &[
    ("_GKErrorDomain", HostConstant::NSString("GKErrorDomain")),
    (
        "_GKPlayerAuthenticationDidChangeNotificationName",
        HostConstant::NSString(GKPlayerAuthenticationDidChangeNotificationName),
    ),
];
