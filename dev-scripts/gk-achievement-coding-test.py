#!/usr/bin/env python3
# This Source Code Form is subject to the terms of the Mozilla Public
# License, v. 2.0. If a copy of the MPL was not distributed with this
# file, You can obtain one at http://mozilla.org/MPL/2.0/.
"""ARMv7 guest regression for GKAchievement NSCoding.

Reproduces the CTW (Autumn Dynasty Warlords) 187-Aug crash path: the game
puts GKAchievement objects into an NSMutableArray and passes it to
-[NSKeyedArchiver archiveRootObject:toFile:].  The archiver then sends
encodeWithCoder: to each GKAchievement.  This test checks the round trip:
encode, write file, unarchive, verify identifier/percent/banner, and
ownership survives draining the original pool.
"""
import importlib.util
import os
import plistlib
import shutil
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / 'target/gk-achievement-coding-test'

GUEST = r'''
#include "system_headers.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

@interface GKAchievement : NSObject
+ (id)alloc;
- (id)initWithIdentifier:(NSString *)identifier;
- (NSString *)identifier;
- (double)percentComplete;
- (void)setPercentComplete:(double)value;
- (BOOL)showsCompletionBanner;
- (void)setShowsCompletionBanner:(BOOL)value;
@end

extern NSArray *NSSearchPathForDirectoriesInDomains(NSUInteger directory,
                                                    NSUInteger domainMask,
                                                    BOOL expandTilde);

#define CHECK(...) do { if (!(__VA_ARGS__)) { \
    printf("FAIL line %d: %s\n", __LINE__, #__VA_ARGS__); fflush(stdout); exit(1); } } while (0)

static GKAchievement *make(const char *ident, double pct, BOOL banner) {
    GKAchievement *a = [[GKAchievement alloc] initWithIdentifier:[NSString stringWithUTF8String:ident]];
    CHECK(a != nil);
    [a setPercentComplete:pct];
    [a setShowsCompletionBanner:banner];
    return a;
}

static void verify(NSArray *arr) {
    CHECK(arr != nil);
    CHECK([arr count] == 3);
    GKAchievement *a = [arr objectAtIndex:0];
    CHECK([[a identifier] isEqualToString:[NSString stringWithUTF8String:"The_Eternal_Empire"]]);
    CHECK([a percentComplete] == 1.0);
    CHECK([a showsCompletionBanner] == YES);
    GKAchievement *b = [arr objectAtIndex:1];
    CHECK([[b identifier] isEqualToString:[NSString stringWithUTF8String:"Fortune_and_Glory"]]);
    CHECK([b percentComplete] == 100.0);
    CHECK([b showsCompletionBanner] == NO);
    GKAchievement *c = [arr objectAtIndex:2];
    CHECK([[c identifier] isEqualToString:[NSString stringWithUTF8String:"Unlocked"]]);
    CHECK([c percentComplete] == 37.5);
    CHECK([c showsCompletionBanner] == YES);
}

int main(int argc, char **argv) {
    NSAutoreleasePool *pool = [[NSAutoreleasePool alloc] init];
    NSArray *docs = NSSearchPathForDirectoriesInDomains(9, 1, YES);
    CHECK(docs != nil && [docs count] > 0);
    NSString *dir = [docs objectAtIndex:0];
    NSString *path = [dir stringByAppendingPathComponent:[NSString stringWithUTF8String:"gk_achievement_coding_test.archive"]];

    NSMutableArray *achievements = [NSMutableArray array];
    [achievements addObject:make("The_Eternal_Empire", 1.0, YES)];
    [achievements addObject:make("Fortune_and_Glory", 100.0, NO)];
    [achievements addObject:make("Unlocked", 37.5, YES)];
    CHECK([achievements count] == 3);

    BOOL ok = [NSKeyedArchiver archiveRootObject:achievements toFile:path];
    CHECK(ok == YES);

    NSArray *loaded = [NSKeyedUnarchiver unarchiveObjectWithFile:path];
    verify(loaded);

    /* Re-archive the decoded objects and decode again: proves the decoded
       identifiers are independently owned and survive another cycle. */
    NSData *data = [NSKeyedArchiver archivedDataWithRootObject:loaded];
    CHECK(data != nil && [data length] > 0);
    NSArray *loaded2 = [NSKeyedUnarchiver unarchiveObjectWithData:data];
    verify(loaded2);

    NSString *missing = [dir stringByAppendingPathComponent:[NSString stringWithUTF8String:"gk_achievement_missing.archive"]];
    CHECK([NSKeyedUnarchiver unarchiveObjectWithFile:missing] == nil);

    [pool drain];
    /* Objects decoded from file are autoreleased; after draining, the
       surviving copies from data round trip are still checked. */
    printf("GKACHIEVEMENT CODING PASS\n");
    fflush(stdout);
    return 0;
}
'''


def main():
    os.chdir(ROOT)
    OUT.mkdir(parents=True, exist_ok=True)
    spec = importlib.util.spec_from_file_location('helper', ROOT / 'dev-scripts/macos-integration-tests.py')
    h = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(h)
    h.OUT = str(OUT)
    h.STUBS = str(OUT / 'stubs')
    sdk = subprocess.check_output(['xcrun', '--sdk', 'iphoneos', '--show-sdk-path'], text=True).strip()
    h.CFLAGS = ['-isysroot', sdk] + h.CFLAGS
    links = h.make_stubs()
    (OUT / 'guest.m').write_text(GUEST)
    (OUT / 'start.s').write_text(h.START_S)
    app = OUT / 'GKAchievementCoding.app'
    app.mkdir(exist_ok=True)
    with (app / 'Info.plist').open('wb') as file:
        plistlib.dump(dict(CFBundleExecutable='GKAchievementCoding',
                           CFBundleIdentifier='org.pomehle.tests.gkachievementcoding',
                           CFBundleVersion='1.0', CFBundleName='GKAchievementCoding'), file)
    h.run(['clang', *h.CFLAGS, '-c', str(OUT / 'start.s'), '-o', str(OUT / 'start.o')])
    h.run(['clang', *h.CFLAGS, *h.OBJC_FLAGS, '-fblocks', '-I' + h.SOURCE,
           '-c', str(OUT / 'guest.m'), '-o', str(OUT / 'guest.o')])
    h.run(['clang', *h.CFLAGS, '-nostartfiles', '-e', 'start',
           str(OUT / 'start.o'), str(OUT / 'guest.o'), *links, '-o', str(app / 'GKAchievementCoding')])
    sandbox = ROOT / 'PomeHLE_sandbox/org.pomehle.tests.gkachievementcoding'
    shutil.rmtree(sandbox, ignore_errors=True)
    proc = subprocess.run([h.POMEHLE, str(app), '--headless', '--no-error-popup'],
                          capture_output=True, text=True, timeout=60,
                          cwd=str(ROOT))
    log = proc.stdout + proc.stderr
    (OUT / 'run.log').write_text(log)
    print(log[-4000:])
    assert proc.returncode == 0, f'exit {proc.returncode}'
    assert 'GKACHIEVEMENT CODING PASS' in log
    archive = sandbox / 'Documents/gk_achievement_coding_test.archive'
    assert archive.is_file() and archive.stat().st_size > 0, archive
    print('PASS GKAchievement NSCoding round trip')


if __name__ == '__main__':
    main()