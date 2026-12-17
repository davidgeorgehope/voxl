// VoxlHost: stable, signed host app that holds voxl's macOS privacy grants.
// Spawns the program given as argv[1] as a child (so macOS attributes the child's
// screen capture / accessibility use to this app, the responsible process), forwards
// SIGTERM/SIGINT/SIGHUP to it, reaps it and exits with its status.
// It is never rebuilt when voxl changes, so its code signature and TCC identity stay put.
#include <errno.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
static volatile sig_atomic_t child_pid = 0;
static volatile sig_atomic_t pending_sig = 0;

static void forward(int sig) {
    if (child_pid > 0) kill((pid_t)child_pid, sig);
    else pending_sig = sig;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: VoxlHost prog args...\n");
        return 2;
    }
    struct sigaction sa = {0};
    sa.sa_handler = forward;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    sigaction(SIGHUP, &sa, NULL);

    pid_t pid = 0;
    int rc = posix_spawn(&pid, argv[1], NULL, NULL, &argv[1], environ);
    if (rc != 0) {
        errno = rc;
        perror("VoxlHost: spawn");
        return 1;
    }
    child_pid = pid;
    if (pending_sig) kill(pid, pending_sig);

    int status = 0;
    while (waitpid(pid, &status, 0) < 0) {
        if (errno != EINTR) return 1;
    }
    if (WIFEXITED(status)) return WEXITSTATUS(status);
    if (WIFSIGNALED(status)) {
        signal(WTERMSIG(status), SIG_DFL);
        raise(WTERMSIG(status));
    }
    return 1;
}
