// Post only inside this test process. No actual power or device changes.
#import "../platform/macos/mac_wake.m"
#include <assert.h>
int main(void) {
    @autoreleasepool {
        nightcap_watch();
        assert(!nightcap_take_wake());
        nightcap_running(1);
        id countdown = activity;
        assert(countdown);
        nightcap_running(1); // Finishing keeps the countdown's activity.
        assert(activity == countdown);
        NSNotificationCenter *center = NSWorkspace.sharedWorkspace.notificationCenter;
        [center postNotificationName:NSWorkspaceDidWakeNotification object:nil];
        assert(nightcap_take_wake());
        assert(!nightcap_take_wake());
        assert(activity == countdown);
        nightcap_running(0);
        assert(!activity);
        nightcap_unwatch();
        [center postNotificationName:NSWorkspaceDidWakeNotification object:nil];
        assert(!nightcap_take_wake());
        puts("PASS: process-local wake notification, consume once, activity and teardown");
    }
}
