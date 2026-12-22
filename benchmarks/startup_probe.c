/*
 * Minimal native startup probe for Axion Term benchmarks.
 * Records CLOCK_MONOTONIC immediately at entry, queries TIOCGWINSZ,
 * connects to the benchmark Unix domain control socket, sends one line:
 *   READY <monotonic_ns> <cols> <rows>\n
 * then waits until the runner closes the socket and exits 0.
 */

#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

static uint64_t monotonic_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        return 0;
    }
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

int main(int argc, char **argv) {
    const uint64_t ready_ns = monotonic_ns();
    if (argc < 2) {
        return 2;
    }

    int cols = 0;
    int rows = 0;
    struct winsize ws;
    if (ioctl(STDOUT_FILENO, TIOCGWINSZ, &ws) == 0) {
        cols = (int)ws.ws_col;
        rows = (int)ws.ws_row;
    }

    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        return 3;
    }

    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    const size_t path_len = strlen(argv[1]);
    if (path_len >= sizeof(addr.sun_path)) {
        close(fd);
        return 4;
    }
    memcpy(addr.sun_path, argv[1], path_len + 1);

    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return 5;
    }

    char msg[128];
    int n = snprintf(msg, sizeof(msg), "READY %llu %d %d\n",
                     (unsigned long long)ready_ns, cols, rows);
    if (n > 0) {
        size_t off = 0;
        const size_t total = (size_t)n;
        while (off < total) {
            ssize_t w = write(fd, msg + off, total - off);
            if (w < 0) {
                if (errno == EINTR) {
                    continue;
                }
                break;
            }
            off += (size_t)w;
        }
    }

    /* Wait until runner closes the control socket or sends EOF/byte. */
    char buf[16];
    for (;;) {
        ssize_t r = read(fd, buf, sizeof(buf));
        if (r < 0 && errno == EINTR) {
            continue;
        }
        break;
    }

    close(fd);
    return 0;
}
