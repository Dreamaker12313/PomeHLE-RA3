// Minimal iOS 11 ARM64 ObjC/UIKit app for the experimental ARM64 path.
// Built with MRC so the only ObjC runtime entry points are objc_msgSend and
// the autorelease-pool push/pop helpers, all of which the prototype HLE
// implements. The launch path also exercises the deferred-work primitives:
// `dispatch_once` must run its block exactly once, and `dispatch_async`
// blocks must wait for a run-loop tick instead of running inside the call.
#import <UIKit/UIKit.h>
#include <dispatch/dispatch.h>

@interface TouchView : UIView
@property(nonatomic, assign) NSInteger touchCount;
@end

@implementation TouchView
- (id)initWithFrame:(CGRect)frame {
    self = [super initWithFrame:frame];
    if (self) {
        _touchCount = 0;
    }
    return self;
}

- (void)touchesBegan:(NSSet *)touches withEvent:(UIEvent *)event {
    _touchCount += 1;
}
@end

// Deferred-work counters. They are statics, so the blocks capture nothing and
// clang emits global blocks for them.
static dispatch_once_t onceToken;
static NSInteger onceRuns = 0;
static NSInteger asyncRuns = 0;

@interface AppDelegate : UIResponder <UIApplicationDelegate>
@property(nonatomic, retain) UIWindow *window;
@property(nonatomic, retain) TouchView *view;
- (NSInteger)onceCount;
- (NSInteger)asyncCount;
@end

@implementation AppDelegate
- (NSInteger)onceCount {
    return onceRuns;
}

- (NSInteger)asyncCount {
    return asyncRuns;
}

- (BOOL)application:(UIApplication *)application
    didFinishLaunchingWithOptions:(NSDictionary *)launchOptions {
    // Two calls with one token: the block must run exactly once.
    dispatch_once(&onceToken, ^{
        onceRuns += 1;
    });
    dispatch_once(&onceToken, ^{
        onceRuns += 1;
    });

    // Two queued blocks: neither may run until the host ticks the run loop.
    dispatch_async(dispatch_get_main_queue(), ^{
        asyncRuns += 1;
    });
    dispatch_async(dispatch_get_main_queue(), ^{
        asyncRuns += 1;
    });

    CGRect frame = CGRectMake(0, 0, 320, 480);
    self.window = [[UIWindow alloc] initWithFrame:frame];
    self.view = [[TouchView alloc] initWithFrame:frame];
    [self.window addSubview:self.view];
    [self.window makeKeyAndVisible];
    return YES;
}
@end

int main(int argc, char *argv[]) {
    @autoreleasepool {
        return UIApplicationMain(argc, argv, nil, @"AppDelegate");
    }
}
