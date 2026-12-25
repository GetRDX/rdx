#ifndef RDX_FIRST_STAGE_H
#define RDX_FIRST_STAGE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* How starting a remote update's first stage ended (docs/superpowers/specs/2026-10-19-remote-update-design.md §4). */
enum {
    /* It runs, and *pid is its process, which the caller waits for and reaps. */
    RDX_FIRST_STAGE_STARTED = 0,
    /* This macOS offers no way to disclaim responsibility for a child: nothing was started. */
    RDX_FIRST_STAGE_NO_DISCLAIM = 1,
    /* It could not be started, or its signature could not be judged; nothing runs. */
    RDX_FIRST_STAGE_FAILED = 2,
    /* The program it started is not validly signed by the Team ID it was given: it was ended while still held at its
       suspended start, and reaped. */
    RDX_FIRST_STAGE_UNSIGNED = 3,
};

/* Starts `path` with `argv` and `envp` (each ends with NULL), its input and error output on /dev/null and its output
   on `output`, no other descriptor, no signal blocked and every signal at its default, with this host's
   responsibility for it disclaimed: macOS then judges the program's privacy access (Screen Recording, Accessibility)
   as its own, never as this host's, and the same for every process it starts. The disclaim is a private call looked
   up when it is needed; without it nothing is started. The disclaim is what keeps the host's grants from the program.
   Where `team` is not NULL the program is also started suspended and resumed only once the system says the code of
   that process is validly signed by an Apple-issued certificate of that Team ID (10 of A-Z and 0-9); otherwise it is
   ended and reaped. That is defence in depth against a file swapped while nothing of this user's is racing the start:
   any process of this user may resume a suspended child with SIGCONT, and one so resumed can exec a program of the
   Team with arguments of its own, which the check then accepts. A check that took longer than `check_ms` lets nothing
   run either (RDX_FIRST_STAGE_FAILED): the caller's time to hear the program's answer is going. The check itself is
   not interrupted, so a slow one holds the calling thread until it returns. Never called on the main thread. */
int32_t rdx_first_stage_spawn(const char *path, char *const argv[], char *const envp[], int32_t output,
    const char *team, uint32_t check_ms, int32_t *pid);

/* This process's Team ID, NUL-terminated in `out`: 1 where its signature names one, 0 where it names none (ad hoc,
   unsigned), -1 where its signature cannot be read or the Team ID does not fit. */
int32_t rdx_first_stage_host_team(char *out, size_t capacity);

#ifdef __cplusplus
}
#endif

#endif
