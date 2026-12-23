#import <AppKit/AppKit.h>
#include <math.h>

// The toolkit sends both a close and an app quit as the same window event.
// Keep the two distinct so a close can hide Nightcap without swallowing Quit.
@interface NightcapDesktop : NSObject <NSApplicationDelegate>
@property (strong) id<NSApplicationDelegate> previous;
@property (strong) NSStatusItem *item;
@property (strong) NSMutableArray<NSNumber *> *actions;
@property (weak) NSWindow *root;
@property (strong) NSNumber *lastDisplayID;
@property (strong) NSPanel *shade;
@property (strong) NSMenuItem *quitItem;
@property (weak) id quitTarget;
@end

static NightcapDesktop *desktop;
static NSAppleEventManagerSuspensionID pendingQuit;

// Called after restoration and the settings flush, or by the timeout if a
// device or power helper is stuck. Apple allows resuming on either thread.
void nightcap_finish_quit(void) {
    @autoreleasepool {
        NSAppleEventManager *manager = NSAppleEventManager.sharedAppleEventManager;
        @synchronized (manager) {
            if (!pendingQuit) return;
            NSAppleEventManagerSuspensionID token = pendingQuit;
            pendingQuit = NULL;
            [manager resumeWithSuspensionID:token];
        }
    }
}

@implementation NightcapDesktop
- (void)enqueue:(NSInteger)tag {
    [self.actions addObject:@(tag)];
    // Wake the toolkit even for a Dock request while the timer window is hidden.
    [NSApp postEvent:[NSEvent otherEventWithType:NSEventTypeApplicationDefined
        location:NSZeroPoint modifierFlags:0 timestamp:0 windowNumber:0 context:nil
        subtype:0 data1:0 data2:0] atStart:NO];
}
- (void)choose:(NSMenuItem *)sender { [self enqueue:sender.tag]; }
- (void)cmdQuit:(id)sender { [self enqueue:-1]; }
// Handle the quit Apple event directly, including logout, restart and shutdown.
// Returning Cancel to those senders would veto logout. TerminateLater would
// block the toolkit's event pump, preventing the engine shutdown from running.
- (void)quitEvent:(NSAppleEventDescriptor *)event reply:(NSAppleEventDescriptor *)reply {
    [self enqueue:-1];
    NSAppleEventManager *manager = NSAppleEventManager.sharedAppleEventManager;
    @synchronized (manager) {
        if (pendingQuit) return;
        pendingQuit = [manager suspendCurrentAppleEvent];
        if (pendingQuit) {
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC),
                dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{ nightcap_finish_quit(); });
        }
    }
}
- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender {
    [self enqueue:-1];
    return NSTerminateCancel; // the engine restores before the main loop exits
}
- (BOOL)applicationShouldHandleReopen:(NSApplication *)sender hasVisibleWindows:(BOOL)flag {
    [self enqueue:-2];
    return NO;
}
- (void)placeShade:(NSNotification *)note {
    NSArray<NSScreen *> *screens = NSScreen.screens;
    NSScreen *screen = self.root.screen;
    if (!screen && self.lastDisplayID) {
        for (NSScreen *candidate in screens) {
            if ([candidate.deviceDescription[@"NSScreenNumber"] isEqual:self.lastDisplayID]) {
                screen = candidate;
                break;
            }
        }
    }
    screen = screen ?: screens.firstObject;
    if (screen) {
        self.lastDisplayID = screen.deviceDescription[@"NSScreenNumber"];
        [self.shade setFrame:screen.frame display:NO];
    }
}
@end

static NSWindow *namedWindow(NSString *title) {
    for (NSWindow *window in NSApp.windows)
        if ([window.title isEqualToString:title]) return window;
    return nil;
}

// Called only after the Blood host has initialized NSApplication and its main window.
uint32_t nightcap_desktop_open(void) {
    @autoreleasepool {
        desktop = [NightcapDesktop new];
        desktop.root = namedWindow(@"Nightcap");
        NSPanel *shade = [[NSPanel alloc] initWithContentRect:NSZeroRect
            styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
            backing:NSBackingStoreBuffered defer:YES];
        shade.releasedWhenClosed = NO;
        shade.backgroundColor = NSColor.blackColor;
        shade.opaque = NO;
        shade.alphaValue = 0;
        shade.hasShadow = NO;
        shade.ignoresMouseEvents = YES;
        shade.hidesOnDeactivate = NO;
        shade.canHide = NO;
        shade.excludedFromWindowsMenu = YES;
        shade.animationBehavior = NSWindowAnimationBehaviorNone;
        shade.level = NSStatusWindowLevel - 1;
        shade.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
            NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorStationary |
            NSWindowCollectionBehaviorIgnoresCycle;
        [shade setAccessibilityElement:NO];
        desktop.shade = shade;
        [desktop placeShade:nil];
        NSNotificationCenter *center = NSNotificationCenter.defaultCenter;
        if (desktop.root) {
            [center addObserver:desktop selector:@selector(placeShade:)
                name:NSWindowDidChangeScreenNotification object:desktop.root];
        }
        [center addObserver:desktop selector:@selector(placeShade:)
            name:NSApplicationDidChangeScreenParametersNotification object:nil];

        uint32_t result = shade ? 2 : 0;
        NSStatusItem *item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
        desktop.actions = [NSMutableArray array];
        desktop.previous = NSApp.delegate;
        NSMenu *appMenu = NSApp.mainMenu.itemArray.firstObject.submenu;
        for (NSMenuItem *entry in appMenu.itemArray) {
            if (entry.action == @selector(cmdQuit:)) {
                desktop.quitItem = entry;
                desktop.quitTarget = entry.target;
                entry.target = desktop;
                break;
            }
        }
        NSApp.delegate = desktop;
        [NSAppleEventManager.sharedAppleEventManager setEventHandler:desktop
            andSelector:@selector(quitEvent:reply:) forEventClass:kCoreEventClass andEventID:kAEQuitApplication];
        if (!item.button) {
            if (item) [NSStatusBar.systemStatusBar removeStatusItem:item];
            return result;
        }
        desktop.item = item;
        NSImage *moon = [NSImage imageWithSystemSymbolName:@"moon.fill" accessibilityDescription:@"Nightcap"];
        moon.template = YES;
        item.button.image = moon;
        item.button.imagePosition = NSImageLeft;
        item.button.font = [NSFont monospacedDigitSystemFontOfSize:13 weight:NSFontWeightRegular];
        [item.button setAccessibilityLabel:@"Nightcap"];
        item.menu = [[NSMenu alloc] initWithTitle:@"Nightcap"];
        item.menu.autoenablesItems = NO;
        return result | 1;
    }
}

void nightcap_desktop_close(void) {
    @autoreleasepool {
        if (!desktop) return;
        [NSAppleEventManager.sharedAppleEventManager removeEventHandlerForEventClass:kCoreEventClass andEventID:kAEQuitApplication];
        [NSNotificationCenter.defaultCenter removeObserver:desktop];
        if (NSApp.delegate == desktop) NSApp.delegate = desktop.previous;
        desktop.quitItem.target = desktop.quitTarget;
        if (desktop.item) [NSStatusBar.systemStatusBar removeStatusItem:desktop.item];
        [desktop.shade orderOut:nil];
        [desktop.shade close];
        desktop = nil;
    }
}

int32_t nightcap_menu_next(void) {
    NSNumber *tag = desktop.actions.firstObject;
    if (tag) [desktop.actions removeObjectAtIndex:0];
    return tag.intValue;
}

void nightcap_menu_title(const char *time, const char *status, uint32_t rebuild) {
    @autoreleasepool {
        NSStatusBarButton *button = desktop.item.button;
        NSString *text = [NSString stringWithUTF8String:time];
        button.title = button.image ? text : (text.length ? text : @"Nightcap");
        button.toolTip = [NSString stringWithUTF8String:status];
        if (rebuild) [desktop.item.menu removeAllItems];
    }
}

// Blood owns the rows and their IDs. A countdown tick changes labels in place.
void nightcap_menu_row(int32_t tag, const char *label, uint32_t enabled, const char *key) {
    @autoreleasepool {
        NSMenu *menu = desktop.item.menu;
        NSMenuItem *row = [menu itemWithTag:tag];
        NSString *title = [NSString stringWithUTF8String:label];
        if (row) {
            if (title.length && ![row.title isEqualToString:title]) row.title = title;
            return;
        }
        if (!title.length) {
            row = NSMenuItem.separatorItem;
        } else {
            row = [[NSMenuItem alloc] initWithTitle:title action:@selector(choose:)
                keyEquivalent:[NSString stringWithUTF8String:key]];
            row.target = desktop;
            row.enabled = enabled;
        }
        row.tag = tag;
        [menu addItem:row];
    }
}

void nightcap_front(uint32_t settings) {
    @autoreleasepool {
        NSWindow *window = settings ? namedWindow(@"Settings") : desktop.root;
        // The declarative runner reveals newly opened windows after their first paint.
        [NSApp unhide:nil];
        if (window.miniaturized) [window deminiaturize:nil];
        if (!window.visible) return;
        [window makeKeyAndOrderFront:nil];
        [NSApp activate];
    }
}

// Called by the engine. AppKit work must stay on the main thread, including
// during menu tracking. A queued block after teardown sees no desktop.
void nightcap_dim(float alpha) {
    CFRunLoopPerformBlock(CFRunLoopGetMain(), kCFRunLoopCommonModes, ^{
        @autoreleasepool {
            NSPanel *shade = desktop.shade;
            if (!shade) return;
            if (!isfinite(alpha) || alpha <= 0) {
                [shade orderOut:nil];
                shade.alphaValue = 0;
                return;
            }
            shade.alphaValue = fminf(alpha, 0.9f);
            if (!shade.visible) {
                [desktop placeShade:nil];
                [shade orderFrontRegardless];
            }
        }
    });
    CFRunLoopWakeUp(CFRunLoopGetMain());
}
