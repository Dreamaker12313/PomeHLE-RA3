/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `GKAchievement`
//!
//! Stub implementation of the GameKit achievement class. Games use this
//! to report achievement progress to Game Center. Since there is no
//! Game Center backend in PomeHLE, all methods are stubs that succeed
//! silently.
//!
//! Reference: <https://developer.apple.com/documentation/gamekit/gkachievement>

use crate::frameworks::foundation::ns_string;
use crate::objc::{
    autorelease, id, msg, nil, objc_classes, release, retain, ClassExports, HostObject, NSZonePtr,
};

#[derive(Default)]
struct GKAchievementHostObject {
    /// The achievement identifier string (retained NSString*).
    identifier: id,
    /// Percentage complete (0.0 to 100.0).
    percent_complete: f64,
    /// Whether a banner should be shown on completion.
    shows_completion_banner: bool,
}
impl HostObject for GKAchievementHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation GKAchievement: NSObject

// MARK: - Class methods (must come before instance methods in objc_classes!
// macro)

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(GKAchievementHostObject {
        identifier: nil,
        percent_complete: 0.0,
        shows_completion_banner: false,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

// + (void)loadAchievementsWithCompletionHandler:(void (^)(NSArray *, NSError
//   *))handler
+ (())loadAchievementsWithCompletionHandler:(id)_handler {
    log!("GKAchievement loadAchievementsWithCompletionHandler: stubbed (returning empty)");
}

// + (void)resetAchievementsWithCompletionHandler:(void (^)(NSError *))handler
+ (())resetAchievementsWithCompletionHandler:(id)_handler {
    log!("GKAchievement resetAchievementsWithCompletionHandler: stubbed");
}

// + (void)reportAchievements:(NSArray *)achievements
//       withCompletionHandler:(void (^)(NSError *))handler
+ (())reportAchievements:(id)_achievements withCompletionHandler:(id)_handler {
    log!("GKAchievement reportAchievements:withCompletionHandler: stubbed");
}

// MARK: - NSCoding

// This app archives its own state with NSKeyedArchiver and encodes its
// GKAchievement objects alongside it. Real iOS GKAchievement conforms to
// NSCoding, so the archiver sends encodeWithCoder: to us; without it the
// archiver aborts the game with an "does not respond to selector" panic.
// Keys match the ivar names exposed by the class.
- (())encodeWithCoder:(id)coder {
    let host = env.objc.borrow::<GKAchievementHostObject>(this);
    let identifier = host.identifier;
    let percent_complete = host.percent_complete;
    let shows_completion_banner = host.shows_completion_banner;
    let key_identifier = ns_string::get_static_str(env, "identifier");
    let key_percent = ns_string::get_static_str(env, "percentComplete");
    let key_banner = ns_string::get_static_str(env, "showsCompletionBanner");
    let ident_s = if identifier != nil {
        ns_string::to_rust_string(env, identifier).into_owned()
    } else {
        "<nil>".to_string()
    };
    log_dbg!(
        "GKAchievement encodeWithCoder: id={}, pct={}, banner={}",
        ident_s, percent_complete, shows_completion_banner
    );
    () = msg![env; coder encodeObject:identifier forKey:key_identifier];
    () = msg![env; coder encodeDouble:percent_complete forKey:key_percent];
    () = msg![env; coder encodeBool:shows_completion_banner forKey:key_banner];
}

- (id)initWithCoder:(id)coder {
    let key_identifier = ns_string::get_static_str(env, "identifier");
    let key_percent = ns_string::get_static_str(env, "percentComplete");
    let key_banner = ns_string::get_static_str(env, "showsCompletionBanner");
    let identifier: id = msg![env; coder decodeObjectForKey:key_identifier];
    let percent_complete: f64 = msg![env; coder decodeDoubleForKey:key_percent];
    let shows_completion_banner: bool = msg![env; coder decodeBoolForKey:key_banner];
    let ident_s = if identifier != nil {
        ns_string::to_rust_string(env, identifier).into_owned()
    } else {
        "<nil>".to_string()
    };
    log_dbg!(
        "GKAchievement initWithCoder: id={}, pct={}, banner={}",
        ident_s, percent_complete, shows_completion_banner
    );
    retain(env, identifier);
    let host = env.objc.borrow_mut::<GKAchievementHostObject>(this);
    host.identifier = identifier;
    host.percent_complete = percent_complete;
    host.shows_completion_banner = shows_completion_banner;
    this
}

// MARK: - Instance methods

- (id)initWithIdentifier:(id)identifier {
    retain(env, identifier);
    env.objc.borrow_mut::<GKAchievementHostObject>(this).identifier = identifier;
    this
}

- (id)initWithIdentifier:(id)identifier player:(id)_player {
    retain(env, identifier);
    env.objc.borrow_mut::<GKAchievementHostObject>(this).identifier = identifier;
    this
}

- (id)identifier {
    env.objc.borrow::<GKAchievementHostObject>(this).identifier
}

- (())setIdentifier:(id)identifier {
    let old = env.objc.borrow::<GKAchievementHostObject>(this).identifier;
    release(env, old);
    retain(env, identifier);
    env.objc.borrow_mut::<GKAchievementHostObject>(this).identifier = identifier;
}

- (f64)percentComplete {
    env.objc.borrow::<GKAchievementHostObject>(this).percent_complete
}

- (())setPercentComplete:(f64)value {
    env.objc.borrow_mut::<GKAchievementHostObject>(this).percent_complete = value;
}

- (bool)showsCompletionBanner {
    env.objc.borrow::<GKAchievementHostObject>(this).shows_completion_banner
}

- (())setShowsCompletionBanner:(bool)value {
    env.objc.borrow_mut::<GKAchievementHostObject>(this).shows_completion_banner = value;
}

- (bool)isCompleted {
    env.objc.borrow::<GKAchievementHostObject>(this).percent_complete >= 100.0
}

- (id)lastReportedDate {
    nil
}

// - (void)reportAchievementWithCompletionHandler:(void (^)(NSError
//   *))completionHandler
- (())reportAchievementWithCompletionHandler:(id)_handler {
    let ident = env.objc.borrow::<GKAchievementHostObject>(this).identifier;
    let pct = env.objc.borrow::<GKAchievementHostObject>(this).percent_complete;
    if ident != nil {
        let s = ns_string::to_rust_string(env, ident);
        log!(
            "GKAchievement reportAchievementWithCompletionHandler: stubbed (id={}, pct={})",
            s, pct
        );
    } else {
        log!(
            "GKAchievement reportAchievementWithCompletionHandler: stubbed (id=nil, pct={})",
            pct
        );
    }
}

- (())dealloc {
    let ident = env.objc.borrow::<GKAchievementHostObject>(this).identifier;
    release(env, ident);
    env.objc.dealloc_object(this, &mut env.mem);
}

- (id)description {
    let ident = env.objc.borrow::<GKAchievementHostObject>(this).identifier;
    let pct = env.objc.borrow::<GKAchievementHostObject>(this).percent_complete;
    let ident_s = if ident != nil {
        ns_string::to_rust_string(env, ident).into_owned()
    } else {
        "<nil>".to_string()
    };
    let desc = format!("<GKAchievement: id={} percentComplete={}>", ident_s, pct);
    let ns = ns_string::from_rust_string(env, desc);
    autorelease(env, ns)
}

@end

};
