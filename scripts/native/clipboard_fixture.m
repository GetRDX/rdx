#import <AppKit/AppKit.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef NS_ENUM(NSUInteger, FixtureState) {
    OriginalCaptured, Staged, ObservedDestination, Conflict, Restored
};

static NSString *const MarkerType = @"dev.panicisreal.rdx.clipboard-fixture";
static const NSUInteger ItemLimit = 32, TypeLimit = 128, ByteLimit = 4 * 1024 * 1024;
static const uint64_t LifetimeNS = 360000000000ULL, CleanupNS = 5000000000ULL;
static volatile sig_atomic_t stopSignal;
static atomic_bool timedOut, outputFailed, mutationStarted;

static uint64_t nowNS(void) { return clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW); }
static void receiveSignal(int value) { stopSignal = value; }
static BOOL stopping(void) {
    return stopSignal != 0 || atomic_load(&timedOut) || atomic_load(&outputFailed);
}
static void emit(NSString *event, NSString *state, NSString *result) {
    NSDictionary *record = @{@"schema_version": @1, @"event": event, @"state": state,
        @"result": result, @"mutation_may_have_started": @(atomic_load(&mutationStarted))};
    NSMutableData *encoded = [[NSJSONSerialization dataWithJSONObject:record options:0 error:NULL] mutableCopy];
    [encoded appendBytes:"\n" length:1];
    if (encoded == nil || write(STDOUT_FILENO, encoded.bytes, encoded.length) != (ssize_t)encoded.length)
        atomic_store(&outputFailed, true);
}

@interface Representation : NSObject
@property(nonatomic, copy) NSString *type;
@property(nonatomic, copy) NSData *data;
@end
@implementation Representation
@end

@interface ItemSnapshot : NSObject
@property(nonatomic, copy) NSArray<Representation *> *representations;
@end
@implementation ItemSnapshot
@end

static NSArray<ItemSnapshot *> *snapshot(NSPasteboard *board, NSInteger expectedCount) {
    if (board.changeCount != expectedCount) return nil;
    NSArray<NSPasteboardItem *> *items = board.pasteboardItems;
    if (items == nil || items.count > ItemLimit) return nil;
    NSMutableArray<ItemSnapshot *> *result = [NSMutableArray array];
    NSUInteger types = 0, bytes = 0;
    for (NSPasteboardItem *item in items) {
        NSArray<NSPasteboardType> *itemTypes = item.types;
        if (itemTypes.count == 0 || itemTypes.count > TypeLimit - types) return nil;
        types += itemTypes.count;
        NSMutableArray<Representation *> *representations = [NSMutableArray array];
        for (NSPasteboardType type in itemTypes) {
            if ([NSFilePromiseReceiver.readableDraggedTypes containsObject:type]) return nil;
            NSData *data = [item dataForType:type];
            if (data == nil || data.length > ByteLimit - bytes) return nil;
            bytes += data.length;
            Representation *representation = [Representation new];
            representation.type = type;
            representation.data = data;
            [representations addObject:representation];
        }
        ItemSnapshot *copy = [ItemSnapshot new];
        copy.representations = representations;
        [result addObject:copy];
    }
    return board.changeCount == expectedCount ? result : nil;
}

static NSArray<NSPasteboardItem *> *materialize(NSArray<ItemSnapshot *> *snapshotItems) {
    NSMutableArray<NSPasteboardItem *> *items = [NSMutableArray array];
    for (ItemSnapshot *copy in snapshotItems) {
        NSPasteboardItem *item = [NSPasteboardItem new];
        for (Representation *representation in copy.representations) {
            if (![item setData:representation.data forType:representation.type]) return nil;
        }
        [items addObject:item];
    }
    return items;
}

static BOOL sameSnapshot(NSArray<ItemSnapshot *> *left, NSArray<ItemSnapshot *> *right) {
    if (left == nil || right == nil || left.count != right.count) return NO;
    for (NSUInteger item = 0; item < left.count; item++) {
        NSArray<Representation *> *a = left[item].representations, *b = right[item].representations;
        if (a.count != b.count) return NO;
        for (NSUInteger type = 0; type < a.count; type++) {
            if (![a[type].type isEqualToString:b[type].type] || ![a[type].data isEqualToData:b[type].data]) return NO;
        }
    }
    return YES;
}

static NSData *representationData(NSArray<ItemSnapshot *> *items, NSString *type) {
    if (items.count != 1) return nil;
    for (Representation *representation in items.firstObject.representations) {
        if ([representation.type isEqualToString:type]) return representation.data;
    }
    return nil;
}

@interface Fixture : NSObject
@property(nonatomic) FixtureState state;
@property(nonatomic, strong) NSPasteboard *board;
@property(nonatomic, copy) NSArray<ItemSnapshot *> *original;
@property(nonatomic, copy) NSArray<ItemSnapshot *> *owned;
@property(nonatomic) NSInteger ownedCount;
@property(nonatomic, copy) NSDictionary<NSString *, NSData *> *payloads;
@property(nonatomic, copy) NSData *marker;
@property(nonatomic) BOOL restorationDeferred;
- (NSString *)stateName;
- (NSString *)stage:(NSString *)payload;
- (NSString *)check:(NSString *)payload;
- (NSString *)reconcile;
- (NSString *)restore;
@end

@implementation Fixture
- (NSString *)stateName {
    switch (self.state) {
        case OriginalCaptured: return @"original_captured";
        case Staged: return @"staged";
        case ObservedDestination: return @"observed_destination";
        case Conflict: return @"conflict";
        case Restored: return @"restored";
    }
}
- (BOOL)stillOwns {
    return sameSnapshot(self.owned, snapshot(self.board, self.ownedCount));
}
- (NSString *)syntheticPayload:(NSArray<ItemSnapshot *> *)items {
    if (items.count != 1) return nil;
    NSArray<Representation *> *representations = items.firstObject.representations;
    if (representations.count < 1 || representations.count > 2) return nil;
    NSData *text = nil, *marker = nil;
    for (Representation *representation in representations) {
        if ([representation.type isEqualToString:NSPasteboardTypeString] && text == nil)
            text = representation.data;
        else if ([representation.type isEqualToString:MarkerType] && marker == nil)
            marker = representation.data;
        else return nil;
    }
    if (marker != nil && ![marker isEqualToData:self.marker]) return nil;
    for (NSString *name in @[@"A", @"B"])
        if ([text isEqualToData:self.payloads[name]]) return name;
    return nil;
}
- (NSString *)reconcile {
    if (self.state == Conflict || self.state == Restored) return @"invalid_state";
    NSInteger count = self.board.changeCount;
    NSArray<ItemSnapshot *> *current = snapshot(self.board, count);
    if (current == nil) { self.state = Conflict; return @"ownership_conflict"; }
    if (count == self.ownedCount && sameSnapshot(self.owned, current)) return @"ownership_unchanged";
    if ([self syntheticPayload:current] == nil) {
        self.state = Conflict; return @"ownership_conflict";
    }
    self.owned = current;
    self.ownedCount = count;
    self.state = ObservedDestination;
    return @"synthetic_reconciled";
}
- (NSString *)stage:(NSString *)payload {
    if (self.state == Conflict || self.state == Restored) return @"invalid_state";
    NSPasteboardItem *item = [NSPasteboardItem new];
    if (![item setData:self.payloads[payload] forType:NSPasteboardTypeString] ||
        ![item setData:self.marker forType:MarkerType]) return @"prepare_failed";
    if (![self stillOwns]) { self.state = Conflict; return @"ownership_conflict"; }
    if (stopping()) return @"stopping_before_mutation";
    atomic_store(&mutationStarted, true);
    NSInteger cleared = [self.board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
    if (self.board.changeCount != cleared || ![self.board writeObjects:@[item]]) {
        self.state = Conflict; return @"write_unknown";
    }
    NSInteger count = self.board.changeCount;
    NSArray<ItemSnapshot *> *written = snapshot(self.board, count);
    if (![representationData(written, NSPasteboardTypeString) isEqualToData:self.payloads[payload]] ||
        ![representationData(written, MarkerType) isEqualToData:self.marker]) {
        self.state = Conflict; return @"write_unknown";
    }
    self.owned = written;
    self.ownedCount = count;
    self.state = Staged;
    return @"staged";
}
- (NSString *)check:(NSString *)payload {
    if (self.state != Staged && self.state != ObservedDestination) return @"invalid_state";
    NSInteger count = self.board.changeCount;
    NSArray<ItemSnapshot *> *current = snapshot(self.board, count);
    if (count == self.ownedCount && sameSnapshot(self.owned, current)) {
        if (self.state == ObservedDestination &&
            [representationData(current, NSPasteboardTypeString) isEqualToData:self.payloads[payload]])
            return @"destination_observed";
        return @"destination_pending";
    }
    if (current == nil || ![[self syntheticPayload:current] isEqualToString:payload]) {
        self.state = Conflict; return @"destination_mismatch";
    }
    self.owned = current;
    self.ownedCount = count;
    self.state = ObservedDestination;
    return @"destination_observed";
}
- (NSString *)restore {
    if (self.state == Restored) return @"restored";
    if (self.state == Conflict) return @"ownership_conflict_no_restore";
    if (self.restorationDeferred) return @"restore_deferred";
    NSArray<NSPasteboardItem *> *items = materialize(self.original);
    if (items == nil || ![self stillOwns]) {
        self.state = Conflict; return @"ownership_conflict_no_restore";
    }
    if (self.state == OriginalCaptured) { self.state = Restored; return @"original_unchanged"; }
    atomic_store(&mutationStarted, true);
    NSInteger cleared = [self.board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
    if (self.board.changeCount != cleared || (items.count != 0 && ![self.board writeObjects:items])) {
        self.state = Conflict; return @"restore_unknown";
    }
    NSInteger count = self.board.changeCount;
    if (!sameSnapshot(self.original, snapshot(self.board, count))) {
        self.state = Conflict; return @"restore_unknown";
    }
    self.owned = self.original;
    self.ownedCount = count;
    self.state = Restored;
    return @"restored";
}
@end

static NSDictionary *readCommand(void) {
    NSMutableData *line = [NSMutableData data];
    while (!stopping()) {
        struct pollfd descriptor = {.fd = STDIN_FILENO, .events = POLLIN};
        int ready = poll(&descriptor, 1, 100);
        if (ready < 0 && errno == EINTR) continue;
        if (ready < 0 || (descriptor.revents & (POLLERR | POLLNVAL))) return nil;
        if (ready == 0) continue;
        unsigned char byte;
        ssize_t count = read(STDIN_FILENO, &byte, 1);
        if (count < 0 && (errno == EINTR || errno == EAGAIN)) continue;
        if (count <= 0 || line.length >= 1024) return nil;
        if (byte == '\n') {
            id value = [NSJSONSerialization JSONObjectWithData:line options:0 error:NULL];
            return [value isKindOfClass:NSDictionary.class] ? value : nil;
        }
        [line appendBytes:&byte length:1];
    }
    return nil;
}

static BOOL fields(NSDictionary *command, NSArray<NSString *> *keys) {
    return command != nil && [[NSSet setWithArray:command.allKeys] isEqualToSet:[NSSet setWithArray:keys]];
}

static BOOL validNonce(id value) {
    if (![value isKindOfClass:NSString.class] || [value length] != 64) return NO;
    NSCharacterSet *invalid = [[NSCharacterSet characterSetWithCharactersInString:@"0123456789abcdef"] invertedSet];
    return [value rangeOfCharacterFromSet:invalid].location == NSNotFound;
}

static BOOL seedUnique(NSPasteboard *board, NSString *nonce) {
    NSPasteboardItem *first = [NSPasteboardItem new], *second = [NSPasteboardItem new];
    const unsigned char binary[] = {0, 1, 127, 255};
    if (![first setString:[@"fixture original " stringByAppendingString:nonce] forType:NSPasteboardTypeString] ||
        ![first setData:[NSData dataWithBytes:binary length:sizeof(binary)] forType:@"dev.panicisreal.rdx.fixture-original"] ||
        ![second setString:@"second original item" forType:NSPasteboardTypeString]) return NO;
    atomic_store(&mutationStarted, true);
    [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
    return [board writeObjects:@[first, second]];
}

static BOOL mayRead(NSPasteboard *board) {
    if (@available(macOS 15.4, *)) return board.accessBehavior == NSPasteboardAccessBehaviorAlwaysAllow;
    return YES;
}

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        BOOL unique = argc == 2 && strcmp(argv[1], "--unique") == 0;
        if (!unique && !(argc == 2 && strcmp(argv[1], "--general") == 0)) return 2;
        if (isatty(STDIN_FILENO) || isatty(STDOUT_FILENO)) return 2;
        signal(SIGTERM, receiveSignal);
        signal(SIGINT, receiveSignal);
        signal(SIGPIPE, SIG_IGN);
        int flags = fcntl(STDOUT_FILENO, F_GETFL);
        if (flags < 0 || fcntl(STDOUT_FILENO, F_SETFL, flags | O_NONBLOCK) < 0) return 2;
        uint64_t started = nowNS();
        dispatch_source_t watchdog = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0,
            dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0));
        dispatch_source_set_timer(watchdog, dispatch_time(DISPATCH_TIME_NOW, 100000000), 100000000, 10000000);
        dispatch_source_set_event_handler(watchdog, ^{
            uint64_t elapsed = nowNS() - started;
            if (elapsed >= LifetimeNS) atomic_store(&timedOut, true);
            if (elapsed >= LifetimeNS + CleanupNS) {
                @autoreleasepool { emit(@"exited", @"unknown", @"watchdog_cleanup_unknown"); }
                _exit(4);
            }
        });
        dispatch_resume(watchdog);
        Fixture *fixture = nil;
        NSPasteboard *board = nil;
        int status = 1;
        @try {
            NSDictionary *start = readCommand();
            if (!fields(start, @[@"command", @"nonce"]) ||
                ![start[@"command"] isEqual:@"start"] || !validNonce(start[@"nonce"])) {
                emit(@"start", @"not_captured", @"invalid_request");
            } else {
                NSString *nonce = start[@"nonce"];
                board = unique ? [NSPasteboard pasteboardWithUniqueName] : [NSPasteboard generalPasteboard];
                if (board == nil || (unique && !seedUnique(board, nonce))) {
                    emit(@"start", @"not_captured", @"pasteboard_unavailable");
                } else if (!unique && !mayRead(board)) {
                    emit(@"start", @"not_captured", @"permission_setup_required");
                } else {
                    NSInteger count = board.changeCount;
                    NSArray<ItemSnapshot *> *original = snapshot(board, count);
                    if (original == nil || materialize(original) == nil || stopping()) {
                        emit(@"start", @"not_captured", @"snapshot_unavailable_or_changed");
                    } else {
                        fixture = [Fixture new];
                        fixture.board = board;
                        fixture.original = original;
                        fixture.owned = original;
                        fixture.ownedCount = count;
                        fixture.state = OriginalCaptured;
                        NSMutableDictionary *payloads = [NSMutableDictionary dictionary];
                        for (NSString *name in @[@"A", @"B"])
                            payloads[name] = [[NSString stringWithFormat:@"RDX clipboard %@ %@\n\u03bb\U0001f642", nonce, name]
                                dataUsingEncoding:NSUTF8StringEncoding];
                        fixture.payloads = payloads;
                        fixture.marker = [nonce dataUsingEncoding:NSUTF8StringEncoding];
                        emit(@"start", fixture.stateName, @"captured");
                        for (NSUInteger sequence = 0; sequence < 128 && !stopping(); sequence++) {
                            @autoreleasepool {
                            NSDictionary *command = readCommand();
                            if (command == nil) break;
                            id action = command[@"command"];
                            if (fields(command, @[@"command"]) && [action isEqual:@"restore"]) {
                                NSString *result = [fixture restore];
                                emit(@"restore", fixture.stateName, result);
                                break;
                            }
                            if (fields(command, @[@"command"]) &&
                                ([action isEqual:@"defer_restore"] || [action isEqual:@"allow_restore"])) {
                                fixture.restorationDeferred = [action isEqual:@"defer_restore"];
                                emit(action, fixture.stateName,
                                    fixture.restorationDeferred ? @"restore_deferred" : @"restore_allowed");
                                continue;
                            }
                            if (fields(command, @[@"command"]) && [action isEqual:@"reconcile"]) {
                                NSString *result = [fixture reconcile];
                                emit(@"reconcile", fixture.stateName, result);
                                if (fixture.state == Conflict) break;
                                continue;
                            }
                            if (unique && fields(command, @[@"command", @"payload", @"marker"]) &&
                                [action isEqual:@"simulate"] &&
                                ([fixture.payloads.allKeys containsObject:command[@"payload"]] ||
                                 [command[@"payload"] isEqual:@"unrelated"]) &&
                                (CFGetTypeID((__bridge CFTypeRef)command[@"marker"]) == CFBooleanGetTypeID() ||
                                 [command[@"marker"] isEqual:@"wrong"])) {
                                NSPasteboardItem *item = [NSPasteboardItem new];
                                NSData *text = fixture.payloads[command[@"payload"]] ?:
                                    [@"unrelated user content" dataUsingEncoding:NSUTF8StringEncoding];
                                BOOL prepared = [item setData:text forType:NSPasteboardTypeString];
                                if ([command[@"marker"] isEqual:@"wrong"])
                                    prepared = prepared && [item setData:[@"wrong marker" dataUsingEncoding:NSUTF8StringEncoding]
                                                                      forType:MarkerType];
                                else if ([command[@"marker"] boolValue])
                                    prepared = prepared && [item setData:fixture.marker forType:MarkerType];
                                if (!prepared || stopping()) {
                                    emit(@"simulate", fixture.stateName, @"prepare_failed");
                                    break;
                                }
                                atomic_store(&mutationStarted, true);
                                NSInteger cleared = [board prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
                                BOOL written = board.changeCount == cleared && [board writeObjects:@[item]];
                                if (!written) fixture.state = Conflict;
                                emit(@"simulate", fixture.stateName, written ? @"simulated" : @"write_unknown");
                                if (!written) break;
                                continue;
                            }
                            if (!fields(command, @[@"command", @"payload"]) ||
                                ![command[@"payload"] isKindOfClass:NSString.class] ||
                                fixture.payloads[command[@"payload"]] == nil ||
                                !([action isEqual:@"stage"] || [action isEqual:@"check"])) {
                                emit(@"command", fixture.stateName, @"invalid_request");
                                break;
                            }
                            NSString *result = [action isEqual:@"stage"] ?
                                [fixture stage:command[@"payload"]] : [fixture check:command[@"payload"]];
                            emit(action, fixture.stateName, result);
                            if (fixture.state == Conflict) break;
                            }
                        }
                    }
                }
            }
        } @catch (NSException *exception) {
            (void)exception;
            if (atomic_load(&mutationStarted)) fixture.state = Conflict;
            emit(@"operation", fixture == nil ? @"not_captured" : fixture.stateName, @"native_exception");
        } @finally {
            @try {
                if (fixture != nil) {
                    NSString *result = [fixture restore];
                    emit(@"cleanup", fixture.stateName, result);
                    status = fixture.state == Restored && !atomic_load(&outputFailed) ? 0 : 1;
                }
                if (unique && board != nil) [board releaseGlobally];
            } @catch (NSException *exception) {
                (void)exception;
                emit(@"cleanup", @"unknown", @"cleanup_exception");
                status = 1;
            }
            dispatch_source_cancel(watchdog);
        }
        emit(@"exited", fixture == nil ? @"not_captured" : fixture.stateName,
            status == 0 ? @"clean" : @"incomplete");
        return status;
    }
}
