// Reject the target receipt page, then all writes to that file until recovery.
// Background checkpoints, output updates and lease renewals cannot trigger it.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static ssize_t (*real_pwrite64)(int, const void *, size_t, off64_t);

__attribute__((constructor)) static void init(void) {
    unsetenv("LD_PRELOAD"); // Do not pass this fixture on to ACP or other children.
    real_pwrite64 = dlsym(RTLD_NEXT, "pwrite64");
    if (!real_pwrite64) abort();
}

static int hit(int fd, const void *buf, size_t len, const char *db,
               const char *armed, const char *failed) {
    struct stat file, target;
    if (stat(db, &target) || fstat(fd, &file) || file.st_dev != target.st_dev ||
        file.st_ino != target.st_ino) return 0;
    if (access(failed, F_OK) == 0) return 1;
    int flag = open(armed, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (flag < 0) return 0;
    char key[96];
    ssize_t n = read(flag, key, sizeof key);
    close(flag);
    return n > 0 && memmem(buf, len, key, n) && rename(armed, failed) == 0;
}

ssize_t pwrite64(int fd, const void *buf, size_t len, off64_t offset) {
    int saved = errno;
    if (hit(fd, buf, len, "scheduler/store.db-wal", "wal.arm", "wal.hit") ||
        hit(fd, buf, len, "state/sheepcote/worker_sessions.redb", "redb.arm", "redb.hit")) {
        errno = ENOSPC;
        return -1;
    }
    errno = saved;
    return real_pwrite64(fd, buf, len, offset);
}
