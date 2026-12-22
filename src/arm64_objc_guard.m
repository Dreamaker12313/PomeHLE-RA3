// Objective-C exception guard for host API calls made from the ARM64 HLE
// bridge. An NSException thrown by Metal validation must not unwind into
// Rust (which aborts with "Rust cannot catch foreign exceptions").
#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <stdint.h>
#include <stdio.h>

int pomehle_objc_get_bytes_guarded(void *tex, void *out,
                                   NSUInteger bytes_per_row,
                                   const void *region_ptr, NSUInteger level,
                                   char *err, size_t err_len) {
  @try {
    MTLRegion region = *(const MTLRegion *)region_ptr;
    id<MTLTexture> texture = (__bridge id<MTLTexture>)tex;
    [texture getBytes:out
          bytesPerRow:bytes_per_row
           fromRegion:region
          mipmapLevel:level];
    return 0;
  } @catch (NSException *e) {
    snprintf(err, err_len, "%s: %s", e.name ? [e.name UTF8String] : "?",
             e.reason ? [e.reason UTF8String] : "?");
    return 1;
  }
}
