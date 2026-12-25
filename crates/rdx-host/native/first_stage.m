#import "first_stage.h"
#import <Foundation/Foundation.h>
#import <Security/Security.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <spawn.h>
#include <stdbool.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

/* libquarantine's responsibility_spawnattrs_setdisclaim, which macOS does not declare in its SDK. A process a host
   starts is otherwise the host's responsibility, so macOS would let it use the host's privacy grants. */
typedef int (*RDXDisclaim)(posix_spawnattr_t *attributes, int disclaim);

static RDXDisclaim disclaimer(void) {
    return (RDXDisclaim)dlsym(RTLD_DEFAULT, "responsibility_spawnattrs_setdisclaim");
}

static bool isTeam(const char *team) {
    if (!team || strlen(team) != 10) return false;
    for (const char *at = team; *at; at++) {
        if (!((*at >= 'A' && *at <= 'Z') || (*at >= '0' && *at <= '9'))) return false;
    }
    return true;
}

static void endAndReap(pid_t pid) {
    kill(pid, SIGKILL);
    int status = 0;
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
}

/* Whether the code of `pid`, a suspended child of this process (so its number cannot be reused), is validly signed by
   an Apple-issued certificate of `team`. The system judges the code the process holds now, not the file at its path,
   so a file swapped while nothing else touches the child is caught. It is not a boundary against a process of this
   user racing the start: that one may resume the child itself (SIGCONT) and have it exec a program of the Team with
   its own arguments before this check, which then accepts it. The disclaim keeps the host's grants from either. */
static bool isSignedByTeam(pid_t pid, const char *team) {
    NSString *text = [NSString stringWithFormat:@"anchor apple generic and certificate leaf[subject.OU] = \"%s\"", team];
    SecRequirementRef requirement = NULL;
    if (SecRequirementCreateWithString((__bridge CFStringRef)text, kSecCSDefaultFlags, &requirement) != errSecSuccess)
        return false;
    SecCodeRef code = NULL;
    NSDictionary *attributes = @{(__bridge NSString *)kSecGuestAttributePid : @(pid)};
    bool isSigned =
        SecCodeCopyGuestWithAttributes(NULL, (__bridge CFDictionaryRef)attributes, kSecCSDefaultFlags, &code) ==
            errSecSuccess &&
        SecCodeCheckValidity(code, kSecCSStrictValidate, requirement) == errSecSuccess;
    if (code) CFRelease(code);
    CFRelease(requirement);
    return isSigned;
}

static int32_t spawnWith(const char *path, char *const argv[], char *const envp[], int output, bool isSuspended,
    pid_t *child) {
    RDXDisclaim disclaim = disclaimer();
    if (!disclaim) return RDX_FIRST_STAGE_NO_DISCLAIM;
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions) != 0) return RDX_FIRST_STAGE_FAILED;
    posix_spawnattr_t attributes;
    if (posix_spawnattr_init(&attributes) != 0) {
        posix_spawn_file_actions_destroy(&actions);
        return RDX_FIRST_STAGE_FAILED;
    }
    sigset_t empty, all;
    sigemptyset(&empty);
    sigfillset(&all);
    short flags = POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETSIGMASK | POSIX_SPAWN_SETSIGDEF |
        (isSuspended ? POSIX_SPAWN_START_SUSPENDED : 0);
    /* Only the three descriptors below reach the program. */
    bool isReady = posix_spawn_file_actions_adddup2(&actions, output, STDOUT_FILENO) == 0 &&
        posix_spawn_file_actions_addopen(&actions, STDIN_FILENO, "/dev/null", O_RDONLY, 0) == 0 &&
        posix_spawn_file_actions_addopen(&actions, STDERR_FILENO, "/dev/null", O_WRONLY, 0) == 0 &&
        posix_spawnattr_setflags(&attributes, flags) == 0 && posix_spawnattr_setsigmask(&attributes, &empty) == 0 &&
        posix_spawnattr_setsigdefault(&attributes, &all) == 0 && disclaim(&attributes, 1) == 0;
    int spawned = isReady ? posix_spawn(child, path, &actions, &attributes, argv, envp) : -1;
    posix_spawnattr_destroy(&attributes);
    posix_spawn_file_actions_destroy(&actions);
    return spawned == 0 ? RDX_FIRST_STAGE_STARTED : RDX_FIRST_STAGE_FAILED;
}

int32_t rdx_first_stage_spawn(const char *path, char *const argv[], char *const envp[], int32_t output,
    const char *team, uint32_t check_ms, int32_t *pid) {
    if (!path || !argv || !envp || !pid || output < 0) return RDX_FIRST_STAGE_FAILED;
    if (team && !isTeam(team)) return RDX_FIRST_STAGE_FAILED;
    /* Kept off 0 to 2, so that opening /dev/null there cannot replace it before it is copied to the output. */
    int high = fcntl(output, F_DUPFD_CLOEXEC, STDERR_FILENO + 1);
    if (high < 0) return RDX_FIRST_STAGE_FAILED;
    pid_t child = 0;
    int32_t started;
    @autoreleasepool {
        started = spawnWith(path, argv, envp, high, team != NULL, &child);
        if (started == RDX_FIRST_STAGE_STARTED && team) {
            uint64_t began = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
            bool isSigned = isSignedByTeam(child, team);
            bool isLate = clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - began > (uint64_t)check_ms * NSEC_PER_MSEC;
            if (!isSigned) {
                endAndReap(child);
                started = RDX_FIRST_STAGE_UNSIGNED;
            } else if (isLate || kill(child, SIGCONT) != 0) {
                endAndReap(child);
                started = RDX_FIRST_STAGE_FAILED;
            }
        }
    }
    close(high);
    if (started == RDX_FIRST_STAGE_STARTED) *pid = child;
    return started;
}

int32_t rdx_first_stage_host_team(char *out, size_t capacity) {
    if (!out || capacity == 0) return -1;
    out[0] = 0;
    int32_t result = -1;
    @autoreleasepool {
        SecCodeRef code = NULL;
        CFDictionaryRef information = NULL;
        OSStatus copied = SecCodeCopySelf(kSecCSDefaultFlags, &code);
        if (copied == errSecSuccess) {
            copied = SecCodeCopySigningInformation((SecStaticCodeRef)code, kSecCSSigningInformation, &information);
        }
        if (copied == errSecCSUnsigned) {
            result = 0;
        } else if (copied == errSecSuccess && information) {
            CFTypeRef team = CFDictionaryGetValue(information, kSecCodeInfoTeamIdentifier);
            if (!team) {
                result = 0;
            } else if (CFGetTypeID(team) == CFStringGetTypeID() &&
                CFStringGetCString((CFStringRef)team, out, (CFIndex)capacity, kCFStringEncodingUTF8) && isTeam(out)) {
                result = 1;
            } else {
                out[0] = 0;
            }
        }
        if (information) CFRelease(information);
        if (code) CFRelease(code);
    }
    return result;
}
