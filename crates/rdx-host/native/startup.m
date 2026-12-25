#import "startup.h"

#import <Foundation/Foundation.h>
#import <ServiceManagement/ServiceManagement.h>
#import <bsm/audit.h>
#import <errno.h>
#import <fcntl.h>
#import <sys/stat.h>
#import <sys/sysctl.h>
#import <time.h>
#import <unistd.h>

static BOOL stableInstallation(void) {
    NSBundle *bundle = NSBundle.mainBundle;
    NSDictionary<NSString *, NSString *> *names = @{
        @"dev.panicisreal.rdx.host.adhoc": @"RDX Host Ad Hoc.app",
        @"dev.panicisreal.rdx.host.development": @"RDX Host Development.app",
        @"dev.panicisreal.rdx.host.release": @"RDX Host.app",
    };
    NSString *identifier = bundle.bundleIdentifier ?: @"";
    NSString *name = names[identifier];
    NSString *expectedExecutable = [bundle.bundlePath stringByAppendingPathComponent:@"Contents/MacOS/rdx-host"];
    if (name == nil || ![bundle.bundlePath.pathExtension isEqualToString:@"app"] ||
        ![bundle.executablePath isEqualToString:expectedExecutable]) return NO;
    NSString *expected = [[NSHomeDirectory() stringByAppendingPathComponent:@"Applications"]
        stringByAppendingPathComponent:name];
    return [bundle.bundlePath isEqualToString:expected] &&
        [bundle.bundlePath.stringByResolvingSymlinksInPath isEqualToString:expected];
}

static int32_t mappedStatus(SMAppServiceStatus status) {
    switch (status) {
        case SMAppServiceStatusNotRegistered: return RDX_STARTUP_NOT_REGISTERED;
        case SMAppServiceStatusEnabled: return RDX_STARTUP_ENABLED;
        case SMAppServiceStatusRequiresApproval: return RDX_STARTUP_REQUIRES_APPROVAL;
        case SMAppServiceStatusNotFound: return RDX_STARTUP_NOT_FOUND;
    }
    return RDX_STARTUP_UNAVAILABLE;
}

static void setError(rdx_startup_service_result *result, int32_t category, NSError *error) {
    result->error_category = category;
    result->error_code = error == nil ? 0 : error.code;
}

static NSData *boundedResourceData(NSURL *resource) {
    if (!resource.isFileURL) return nil;
    int descriptor = open(resource.fileSystemRepresentation, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (descriptor < 0) return nil;
    struct stat attributes = {0};
    if (fstat(descriptor, &attributes) != 0 || !S_ISREG(attributes.st_mode) ||
        attributes.st_size <= 0 || attributes.st_size > 16 * 1024) {
        close(descriptor);
        return nil;
    }
    NSMutableData *data = [NSMutableData dataWithLength:(NSUInteger)attributes.st_size];
    size_t offset = 0;
    while (offset < data.length) {
        ssize_t count = read(descriptor, (uint8_t *)data.mutableBytes + offset, data.length - offset);
        if (count < 0 && errno == EINTR) continue;
        if (count <= 0) {
            close(descriptor);
            return nil;
        }
        offset += (size_t)count;
    }
    uint8_t extra = 0;
    ssize_t extraCount = read(descriptor, &extra, 1);
    close(descriptor);
    return extraCount == 0 ? data : nil;
}

static BOOL exactIntegerOne(id value) {
    if (value == nil || CFGetTypeID((__bridge CFTypeRef)value) != CFNumberGetTypeID() ||
        CFNumberIsFloatType((__bridge CFNumberRef)value)) return NO;
    int64_t parsed = 0;
    return CFNumberGetValue((__bridge CFNumberRef)value, kCFNumberSInt64Type, &parsed) && parsed == 1;
}

static NSString *agentPlistName(void) {
    NSBundle *bundle = NSBundle.mainBundle;
    NSString *identifier = bundle.bundleIdentifier;
    NSURL *resource = [bundle URLForResource:@"rdx-startup" withExtension:@"json"];
    NSData *data = resource == nil ? nil : boundedResourceData(resource);
    NSDictionary *capability = data == nil ? nil : [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    NSString *expected = [identifier stringByAppendingString:@".startup.plist"];
    NSSet *keys = [NSSet setWithArray:@[@"schema_version", @"startup_api", @"agent_plist",
        @"lifetime_transfer", @"minimum_os"]];
    if (![capability isKindOfClass:NSDictionary.class] ||
        ![[NSSet setWithArray:capability.allKeys] isEqualToSet:keys] ||
        !exactIntegerOne(capability[@"schema_version"]) || !exactIntegerOne(capability[@"startup_api"]) ||
        ![capability[@"agent_plist"] isEqual:expected] ||
        CFGetTypeID((__bridge CFTypeRef)capability[@"lifetime_transfer"]) != CFBooleanGetTypeID() ||
        ![capability[@"lifetime_transfer"] isEqual:@YES] ||
        ![capability[@"minimum_os"] isEqual:@"13.0"]) return nil;
    return expected;
}

static SMAppService *agentService(rdx_startup_service_result *result) {
    result->status = RDX_STARTUP_UNAVAILABLE;
    result->error_category = RDX_STARTUP_ERROR_NONE;
    result->error_code = 0;
    if (![NSThread isMainThread]) {
        setError(result, RDX_STARTUP_ERROR_WRONG_THREAD, nil);
        return nil;
    }
    if (!stableInstallation()) {
        setError(result, RDX_STARTUP_ERROR_INVALID_BUNDLE, nil);
        return nil;
    }
    NSString *plistName = agentPlistName();
    if (plistName == nil) {
        setError(result, RDX_STARTUP_ERROR_INVALID_BUNDLE, nil);
        return nil;
    }
    return [SMAppService agentServiceWithPlistName:plistName];
}

int32_t rdx_startup_status(rdx_startup_service_result *result) {
    if (result == NULL) return RDX_STARTUP_ERROR_INVALID_ARGUMENT;
    @autoreleasepool {
        SMAppService *service = agentService(result);
        if (service == nil) return result->error_category;
        result->status = mappedStatus(service.status);
        return RDX_STARTUP_ERROR_NONE;
    }
}

int32_t rdx_startup_register(rdx_startup_service_result *result) {
    if (result == NULL) return RDX_STARTUP_ERROR_INVALID_ARGUMENT;
    @autoreleasepool {
        SMAppService *service = agentService(result);
        if (service == nil) return result->error_category;
        NSError *error = nil;
        if (![service registerAndReturnError:&error]) {
            setError(result, RDX_STARTUP_ERROR_SERVICE_MANAGEMENT, error);
        }
        result->status = mappedStatus(service.status);
        return result->error_category;
    }
}

int32_t rdx_startup_unregister(rdx_startup_service_result *result) {
    if (result == NULL) return RDX_STARTUP_ERROR_INVALID_ARGUMENT;
    @autoreleasepool {
        SMAppService *service = agentService(result);
        if (service == nil) return result->error_category;
        __block BOOL completed = NO;
        __block NSError *operationError = nil;
        [service unregisterWithCompletionHandler:^(NSError *error) {
            dispatch_async(dispatch_get_main_queue(), ^{
                operationError = error;
                completed = YES;
            });
        }];
        struct timespec started = {0};
        if (clock_gettime(CLOCK_MONOTONIC, &started) != 0) {
            setError(result, RDX_STARTUP_ERROR_SYSTEM, nil);
        } else {
            while (!completed && result->error_category == RDX_STARTUP_ERROR_NONE) {
                struct timespec now = {0};
                if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
                    setError(result, RDX_STARTUP_ERROR_SYSTEM, nil);
                    break;
                }
                double elapsed = (double)(now.tv_sec - started.tv_sec) +
                    (double)(now.tv_nsec - started.tv_nsec) / 1000000000.0;
                if (elapsed >= 10.0) {
                    setError(result, RDX_STARTUP_ERROR_TIMEOUT, nil);
                    break;
                }
                [[NSRunLoop currentRunLoop] runMode:NSDefaultRunLoopMode
                    beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.05]];
            }
        }
        if (completed && operationError != nil) {
            setError(result, RDX_STARTUP_ERROR_SERVICE_MANAGEMENT, operationError);
        }
        result->status = mappedStatus(service.status);
        return result->error_category;
    }
}

int32_t rdx_startup_gui_session_key(rdx_gui_session_key *key) {
    if (key == NULL) return RDX_STARTUP_ERROR_INVALID_ARGUMENT;
    @autoreleasepool {
        auditinfo_addr_t audit = {0};
        if (getaudit_addr(&audit, sizeof(audit)) != 0 || audit.ai_asid == AU_DEFAUDITSID || audit.ai_asid == 0) {
            return RDX_STARTUP_ERROR_SYSTEM;
        }
        struct timeval boot = {0};
        size_t size = sizeof(boot);
        int mib[] = {CTL_KERN, KERN_BOOTTIME};
        if (sysctl(mib, 2, &boot, &size, NULL, 0) != 0 || size != sizeof(boot) ||
            boot.tv_sec < 0 || boot.tv_usec < 0 || boot.tv_usec >= 1000000) {
            return RDX_STARTUP_ERROR_SYSTEM;
        }
        key->boot_seconds = (uint64_t)boot.tv_sec;
        key->boot_microseconds = (uint32_t)boot.tv_usec;
        key->audit_session = (uint32_t)audit.ai_asid;
        return RDX_STARTUP_ERROR_NONE;
    }
}
