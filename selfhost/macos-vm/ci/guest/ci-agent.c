// The program the LaunchAgent starts, inside an app bundle ("Apparition CI Agent.app"): it runs its arguments as a child and
// returns the child's status. It exists so that macOS has an app to attach the job's privacy permissions to (Screen Recording,
// Automation, ...): a permission asked for by a script run directly by launchd has no app to name, and a grant given to
// /bin/bash would cover every script on the machine. Run as `ci-agent /bin/bash agent.sh`, the child's requests are made on
// this bundle's behalf and its grant lives in the golden's disk, so every clone has it.
#include <spawn.h>
#include <stdio.h>
#include <sys/wait.h>

extern char **environ;

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: ci-agent program [arguments…]\n"); return 2; }
    pid_t child;
    if (posix_spawn(&child, argv[1], NULL, NULL, argv + 1, environ) != 0) { perror(argv[1]); return 127; }
    int status = 0;
    if (waitpid(child, &status, 0) < 0) return 126;
    return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}
