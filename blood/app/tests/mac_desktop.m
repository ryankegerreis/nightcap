// Standalone AppKit test for the same targets used by the native menu.
// It creates its own status item and briefly shows a 1% shade, without device writes.
#import "../platform/macos/mac_desktop.m"
#include <assert.h>

static void apply(float alpha) {
    nightcap_dim(alpha);
    CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, false);
}

// Dispatch only to this test process. The event is a request to quit this app,
// never a request for the computer to log out, restart or shut down.
static void testQuit(AEEventID reason) {
    NSAppleEventDescriptor *event = [NSAppleEventDescriptor appleEventWithEventClass:kCoreEventClass
        eventID:kAEQuitApplication targetDescriptor:NSAppleEventDescriptor.currentProcessDescriptor
        returnID:kAutoGenerateReturnID transactionID:kAnyTransactionID];
    if (reason) [event setParamDescriptor:[NSAppleEventDescriptor descriptorWithEnumCode:reason] forKeyword:kAEQuitReason];
    AppleEvent reply = {typeNull, NULL};
    OSErr status = [NSAppleEventManager.sharedAppleEventManager dispatchRawAppleEvent:event.aeDesc
        withRawReply:&reply handlerRefCon:(SRefCon)&reply];
    assert(status == noErr && nightcap_menu_next() == -1 && pendingQuit);
    nightcap_finish_quit();
    assert(!pendingQuit);
    AEDisposeDesc(&reply);
}

int main(void) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        NSWindow *root = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 340, 560)
            styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
        root.title = @"Nightcap";
        id prior = NSApp.delegate;
        assert(nightcap_desktop_open() == 3);
        assert(desktop.root == root);
        NSMenu *menu = desktop.item.menu;
        nightcap_menu_title("1:00", "Sleeping in 1:00", 1);
        nightcap_menu_row(5, "Sleeping in 1:00", 0, "");
        nightcap_menu_row(6, "Pause", 1, "");
        nightcap_menu_row(7, "", 1, "");
        nightcap_menu_row(8, "Settings…", 1, ",");
        assert(menu.numberOfItems == 4 && ![menu itemWithTag:5].enabled);
        assert([menu itemAtIndex:2].separatorItem);
        assert([[menu itemWithTag:8].keyEquivalent isEqualToString:@","]);
        assert([desktop.item.button.title isEqualToString:@"1:00"]);
        assert(desktop.item.button.image.isTemplate);
        [menu performActionForItemAtIndex:1];
        [menu performActionForItemAtIndex:3];
        assert(nightcap_menu_next() == 6 && nightcap_menu_next() == 8 && !nightcap_menu_next());
        nightcap_menu_title("", "Sleeping in 0:59", 0);
        nightcap_menu_row(5, "Sleeping in 0:59", 0, "");
        assert(menu.numberOfItems == 4 && [[menu itemWithTag:5].title hasSuffix:@"0:59"]);
        assert(!desktop.item.button.title.length);
        nightcap_menu_title("", "Nightcap", 1);
        assert(menu.numberOfItems == 0);
        assert(![desktop applicationShouldHandleReopen:NSApp hasVisibleWindows:NO]);
        assert([desktop applicationShouldTerminate:NSApp] == NSTerminateCancel);
        assert(nightcap_menu_next() == -2 && nightcap_menu_next() == -1);
        testQuit(0);
        testQuit(kAEQuitAll);
        testQuit(kAELogOut);
        testQuit(kAEReallyLogOut);
        testQuit(kAERestart);
        testQuit(kAEShutDown);

        NSPanel *shade = desktop.shade;
        assert(shade.ignoresMouseEvents && !shade.canBecomeKeyWindow && !shade.canBecomeMainWindow);
        assert(!shade.hidesOnDeactivate && !shade.canHide && !shade.visible);
        apply(0.01f);
        assert(shade.visible && !root.visible && !shade.keyWindow);
        assert(NSEqualRects(shade.frame, (root.screen ?: NSScreen.screens.firstObject).frame));
        assert(fabs(shade.alphaValue - 0.01) < 0.001);
        apply(NAN);
        assert(!shade.visible);
        apply(0.01f);
        apply(0);
        assert(!shade.visible);
        apply(0.01f);
        nightcap_dim(0.01f);
        nightcap_desktop_close();
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, false);
        assert(!shade.visible && NSApp.delegate == prior && !desktop);
        puts("PASS: status item, menu IDs, Dock, Quit, system quit events, passive overlay and cleanup");
    }
}
