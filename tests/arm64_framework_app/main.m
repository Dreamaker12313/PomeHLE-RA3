// Guest-side acceptance for the minimal ARM64 embedded-framework loader.
// The app starts without a static link to Tiny.framework: it builds the
// framework path from its own NSBundle, loads it via NSBundle, asks the
// bundle for its principal class, and invokes a class method on that class.
#import <UIKit/UIKit.h>

@interface TinyAnswer : NSObject
+ (long)answer;
+ (long)initializerCount;
+ (long)loadCount;
@end

static long g_status = -1;
static long g_answer = -1;
static long g_initializer_count = -1;
static long g_load_count = -1;
static long g_was_loaded_before = -1;
static long g_is_loaded_after = -1;
static long g_second_load_result = -1;
static long g_second_initializer_count = -1;
static long g_second_load_count = -1;
static long g_principal_was_nil_before = -1;
static long g_missing_bundle_was_nil = -1;
static long g_bad_load_result = -1;
static long g_bad_loaded_after = -1;
static long g_bad_principal_was_nil = -1;

@interface FrameworkTestResult : NSObject
+ (long)status;
+ (long)answer;
+ (long)initializerCount;
+ (long)loadCount;
+ (long)wasLoadedBefore;
+ (long)isLoadedAfter;
+ (long)secondLoadResult;
+ (long)secondInitializerCount;
+ (long)secondLoadCount;
+ (long)principalWasNilBefore;
+ (long)missingBundleWasNil;
+ (long)badLoadResult;
+ (long)badLoadedAfter;
+ (long)badPrincipalWasNil;
@end

@implementation FrameworkTestResult
+ (long)status { return g_status; }
+ (long)answer { return g_answer; }
+ (long)initializerCount { return g_initializer_count; }
+ (long)loadCount { return g_load_count; }
+ (long)wasLoadedBefore { return g_was_loaded_before; }
+ (long)isLoadedAfter { return g_is_loaded_after; }
+ (long)secondLoadResult { return g_second_load_result; }
+ (long)secondInitializerCount { return g_second_initializer_count; }
+ (long)secondLoadCount { return g_second_load_count; }
+ (long)principalWasNilBefore { return g_principal_was_nil_before; }
+ (long)missingBundleWasNil { return g_missing_bundle_was_nil; }
+ (long)badLoadResult { return g_bad_load_result; }
+ (long)badLoadedAfter { return g_bad_loaded_after; }
+ (long)badPrincipalWasNil { return g_bad_principal_was_nil; }
@end

static int fail(long code) {
    g_status = code;
    return (int)code;
}

int main(int argc, char *argv[]) {
    @autoreleasepool {
        NSBundle *mainBundle = [NSBundle mainBundle];
        NSString *appPath = [mainBundle bundlePath];
        if (!appPath) return fail(101);

        NSString *frameworkPath =
            [appPath stringByAppendingPathComponent:@"Frameworks/Tiny.framework"];
        NSBundle *tiny = [NSBundle bundleWithPath:frameworkPath];
        if (!tiny) return fail(102);

        g_was_loaded_before = [tiny isLoaded] ? 1 : 0;
        if (g_was_loaded_before != 0) return fail(103);

        Class principalBefore = [tiny principalClass];
        g_principal_was_nil_before = (principalBefore == nil) ? 1 : 0;
        if (principalBefore != nil) return fail(104);

        BOOL loaded = [tiny load];
        g_is_loaded_after = [tiny isLoaded] ? 1 : 0;
        if (!loaded) return fail(105);
        if (g_is_loaded_after != 1) return fail(106);

        Class principal = [tiny principalClass];
        if (!principal) return fail(107);
        g_answer = [(id)principal answer];
        g_initializer_count = [(id)principal initializerCount];
        g_load_count = [(id)principal loadCount];
        if (g_answer != 4242) return fail(108);
        if (g_initializer_count != 1) return fail(109);
        if (g_load_count != 1) return fail(110);

        // Loading the same bundle again must be a no-op: no second mapping,
        // no second +load and no second module initializer.
        BOOL loadedAgain = [tiny load];
        g_second_load_result = loadedAgain ? 1 : 0;
        g_second_initializer_count = [(id)principal initializerCount];
        g_second_load_count = [(id)principal loadCount];
        if (!loadedAgain) return fail(111);
        if (g_second_initializer_count != 1) return fail(112);
        if (g_second_load_count != 1) return fail(113);

        NSString *missingPath =
            [appPath stringByAppendingPathComponent:@"Frameworks/Missing.framework"];
        NSBundle *missing = [NSBundle bundleWithPath:missingPath];
        g_missing_bundle_was_nil = (missing == nil) ? 1 : 0;
        if (missing != nil) return fail(114);

        NSString *badPath =
            [appPath stringByAppendingPathComponent:@"Frameworks/Bad.framework"];
        NSBundle *bad = [NSBundle bundleWithPath:badPath];
        if (!bad) return fail(115);
        BOOL badLoaded = [bad load];
        g_bad_load_result = badLoaded ? 1 : 0;
        g_bad_loaded_after = [bad isLoaded] ? 1 : 0;
        g_bad_principal_was_nil = ([bad principalClass] == nil) ? 1 : 0;
        if (badLoaded) return fail(116);
        if (g_bad_loaded_after != 0) return fail(117);
        if (g_bad_principal_was_nil != 1) return fail(118);

        g_status = 0;
        return 0;
    }
}
