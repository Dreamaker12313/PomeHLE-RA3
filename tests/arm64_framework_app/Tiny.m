// Tiny embedded ARM64 framework used to exercise the minimal multi-image
// NSBundle -> dyld -> ObjC -> initializer path. Built with MRC so the only
// Objective-C runtime entry points are objc_msgSend and pool helpers.
#import <Foundation/Foundation.h>

static long g_initializer_count = 0;
static long g_load_count = 0;

__attribute__((constructor)) static void TinyFrameworkInitializer(void) {
    g_initializer_count += 1;
}

@interface TinyAnswer : NSObject
+ (void)load;
+ (long)answer;
+ (long)initializerCount;
+ (long)loadCount;
@end

@implementation TinyAnswer
+ (void)load {
    g_load_count += 1;
}
+ (long)answer {
    return 4242;
}
+ (long)initializerCount {
    return g_initializer_count;
}
+ (long)loadCount {
    return g_load_count;
}
@end
