#import <AppKit/AppKit.h>
#include <stdatomic.h>

// Observe on the app thread. The callback can run on any thread and never
// touches Blood state. Active timers consume the flag at least once per tick.
static id observer;
static id activity;
static atomic_bool woke;

void nightcap_watch(void) {
    @autoreleasepool {
        observer = [NSWorkspace.sharedWorkspace.notificationCenter
            addObserverForName:NSWorkspaceDidWakeNotification object:nil queue:nil
            usingBlock:^(NSNotification *note) { atomic_store(&woke, true); }];
    }
}

uint32_t nightcap_take_wake(void) {
    return atomic_exchange(&woke, false);
}

// Keep App Nap from delaying the countdown or the first restore after wake.
// Allow idle sleep and end the activity when paused, idle or exiting.
void nightcap_running(uint32_t running) {
    @autoreleasepool {
        if (running && !activity) {
            activity = [NSProcessInfo.processInfo
                beginActivityWithOptions:NSActivityUserInitiatedAllowingIdleSystemSleep
                reason:@"Nightcap sleep timer"];
        } else if (!running && activity) {
            [NSProcessInfo.processInfo endActivity:activity];
            activity = nil;
        }
    }
}

void nightcap_unwatch(void) {
    @autoreleasepool {
        nightcap_running(0);
        if (observer) {
            [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:observer];
            observer = nil;
        }
    }
}
