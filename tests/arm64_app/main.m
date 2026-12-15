// Minimal iOS 11 ARM64 ObjC/UIKit app for the experimental ARM64 path.
// Built with MRC so the only ObjC runtime entry points are objc_msgSend and
// the autorelease-pool push/pop helpers, all of which the prototype HLE
// implements.
#import <UIKit/UIKit.h>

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

@interface AppDelegate : UIResponder <UIApplicationDelegate>
@property(nonatomic, retain) UIWindow *window;
@property(nonatomic, retain) TouchView *view;
@end

@implementation AppDelegate
- (BOOL)application:(UIApplication *)application
    didFinishLaunchingWithOptions:(NSDictionary *)launchOptions {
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
