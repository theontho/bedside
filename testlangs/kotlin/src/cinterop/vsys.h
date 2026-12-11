/* vitals-kt native: the parts that must run inside signal handlers.
 *
 * Kotlin/Native code must not run in a signal handler (the handler can
 * interrupt the runtime and the GC in any state), so the handlers and the
 * terminal state they restore live here, in C compiled by cinterop. Kotlin
 * calls vsys_term_* to enter and leave the TUI's terminal modes, so the
 * handlers and the TUI share one view of that state. Everything here is
 * async-signal-safe: write, tcsetattr, sigaction, raise, sigprocmask. */
#pragma once
#include <signal.h>
#include <string.h>
#include <termios.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include <errno.h>

static volatile sig_atomic_t vsys_stop_flag = 0;
static void vsys_on_stop(int sig) { (void)sig; vsys_stop_flag = 1; }

/* daemon: SIGTERM and SIGINT stop the loop; SIGPIPE is ignored */
static inline void vsys_install_stop(void) {
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = vsys_on_stop;
    sigaction(SIGTERM, &act, NULL);
    sigaction(SIGINT, &act, NULL);
    struct sigaction ign;
    memset(&ign, 0, sizeof ign);
    ign.sa_handler = SIG_IGN;
    sigaction(SIGPIPE, &ign, NULL);
}
static inline int vsys_stop_requested(void) { return vsys_stop_flag != 0; }

static inline void vsys_ignore_sigpipe(void) {
    struct sigaction ign;
    memset(&ign, 0, sizeof ign);
    ign.sa_handler = SIG_IGN;
    sigaction(SIGPIPE, &ign, NULL);
}

/* ---- the TUI's terminal (term.zig's Term, plus tui.zig's handlers) */
static struct termios vsys_saved;
static int vsys_have_saved = 0;
static volatile sig_atomic_t vsys_active = 0;
static int vsys_mouse = 0;
static volatile sig_atomic_t vsys_mouse_active = 0;
static volatile sig_atomic_t vsys_quit = 0;
static volatile sig_atomic_t vsys_redraw = 0;
static int vsys_wake_fd = -1;
static int vsys_installed = 0;

static const char vsys_mouse_on[] = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
static const char vsys_mouse_off[] = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
static const char vsys_screen_on[] = "\x1b[?1049h\x1b[?25l";
static const char vsys_screen_off[] = "\x1b[0m\x1b[?25h\x1b[?1049l";

static void vsys_write_all(int fd, const char *b, size_t n) {
    while (n > 0) {
        ssize_t r = write(fd, b, n);
        if (r < 0) {
            if (errno == EINTR) continue;
            return;
        }
        b += r;
        n -= (size_t)r;
    }
}

static void vsys_enter_tty(int out_tty) {
    if (vsys_have_saved) {
        struct termios tio = vsys_saved;
        tio.c_lflag &= ~(tcflag_t)(ICANON | ECHO);
        tio.c_cc[VMIN] = 1;
        tio.c_cc[VTIME] = 0;
        tcsetattr(0, TCSAFLUSH, &tio);
    }
    char b[64];
    size_t n = sizeof vsys_screen_on - 1;
    memcpy(b, vsys_screen_on, n);
    vsys_mouse_active = vsys_mouse && out_tty;
    if (vsys_mouse_active) {
        memcpy(b + n, vsys_mouse_on, sizeof vsys_mouse_on - 1);
        n += sizeof vsys_mouse_on - 1;
    }
    vsys_active = 1;
    vsys_write_all(1, b, n);
}

/* Term.enter: save the mode of fd 0 (a terminal), then raw mode, the
 * alternate screen, a hidden cursor and mouse reporting when wanted. */
static inline void vsys_term_enter(int mouse) {
    vsys_mouse = mouse;
    if (isatty(0)) {
        struct termios tio;
        if (tcgetattr(0, &tio) == 0) {
            vsys_saved = tio;
            vsys_have_saved = 1;
        }
    }
    vsys_enter_tty(isatty(1));
}

/* Term.leave: mouse reporting off first, then the main screen, the cursor
 * and the saved mode. */
static void vsys_term_leave(void) {
    if (!vsys_active) return;
    char b[64];
    size_t n = 0;
    if (vsys_mouse_active) {
        memcpy(b, vsys_mouse_off, sizeof vsys_mouse_off - 1);
        n = sizeof vsys_mouse_off - 1;
    }
    memcpy(b + n, vsys_screen_off, sizeof vsys_screen_off - 1);
    n += sizeof vsys_screen_off - 1;
    vsys_write_all(1, b, n);
    vsys_mouse_active = 0;
    vsys_active = 0;
    if (vsys_have_saved) tcsetattr(0, TCSAFLUSH, &vsys_saved);
}

static inline int vsys_term_active(void) { return vsys_active != 0; }
static inline int vsys_term_mouse_active(void) { return vsys_mouse_active != 0; }

/* columns << 16 | rows of fd 1, or 0 */
static inline int vsys_term_size(void) {
    struct winsize ws;
    if (ioctl(1, TIOCGWINSZ, &ws) == 0 && ws.ws_col > 0 && ws.ws_row > 0) return ((int)ws.ws_col << 16) | (int)ws.ws_row;
    return 0;
}

static void vsys_wake(void) {
    if (vsys_wake_fd >= 0) {
        ssize_t r = write(vsys_wake_fd, "x", 1);
        (void)r;
    }
}

static void vsys_on_winch(int sig) {
    if (sig != SIGWINCH) vsys_quit = 1; /* TERM, INT, HUP, QUIT */
    vsys_wake();
}

static void vsys_retake(void) {
    if (vsys_installed && !vsys_active) vsys_enter_tty(isatty(1));
    vsys_redraw = 1;
    vsys_wake();
}

static void vsys_on_tstp(int sig);

static void vsys_on_tstp(int sig) {
    (void)sig;
    vsys_term_leave();
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = SIG_DFL;
    sigaction(SIGTSTP, &act, NULL);
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGTSTP);
    sigprocmask(SIG_UNBLOCK, &set, NULL);
    raise(SIGTSTP);
    act.sa_handler = vsys_on_tstp;
    sigaction(SIGTSTP, &act, NULL);
    vsys_retake();
}

static void vsys_on_cont(int sig) {
    (void)sig;
    vsys_retake();
}

static void vsys_on_crash(int sig) {
    vsys_term_leave();
    struct sigaction dfl;
    memset(&dfl, 0, sizeof dfl);
    dfl.sa_handler = SIG_DFL;
    sigaction(sig, &dfl, NULL);
    raise(sig);
}

/* tui.zig installSignals; `wake_fd` is the write end of the wake pipe. */
static inline void vsys_tui_install(int wake_fd) {
    vsys_wake_fd = wake_fd;
    vsys_installed = 1;
    struct sigaction act;
    memset(&act, 0, sizeof act);
    act.sa_handler = vsys_on_winch;
    int s1[] = {SIGWINCH, SIGTERM, SIGINT, SIGHUP, SIGQUIT};
    for (unsigned i = 0; i < sizeof s1 / sizeof s1[0]; i++) sigaction(s1[i], &act, NULL);
    act.sa_handler = vsys_on_tstp;
    sigaction(SIGTSTP, &act, NULL);
    act.sa_handler = vsys_on_cont;
    sigaction(SIGCONT, &act, NULL);
    act.sa_handler = vsys_on_crash;
    int s2[] = {SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT, SIGTRAP};
    for (unsigned i = 0; i < sizeof s2 / sizeof s2[0]; i++) sigaction(s2[i], &act, NULL);
}

static inline void vsys_tui_uninstall(void) { vsys_installed = 0; }
static inline int vsys_tui_quit(void) { return vsys_quit != 0; }
static inline int vsys_tui_take_redraw(void) {
    int r = vsys_redraw != 0;
    vsys_redraw = 0;
    return r;
}

/* ---- child processes: posix_spawn with stdin and stdout as pipes (the
 * RAPL helper, nettop). Kotlin/Native must not run between fork and exec. */
#include <spawn.h>
#include <fcntl.h>
static inline int vsys_spawn(const char *path, char *const argv[], char *const envp[], int *in_fd, int *out_fd) {
    int pin[2], pout[2];
    if (pipe(pin) != 0) return -1;
    if (pipe(pout) != 0) {
        close(pin[0]);
        close(pin[1]);
        return -1;
    }
    fcntl(pin[1], F_SETFD, FD_CLOEXEC);
    fcntl(pout[0], F_SETFD, FD_CLOEXEC);
    posix_spawn_file_actions_t fa;
    posix_spawn_file_actions_init(&fa);
    posix_spawn_file_actions_adddup2(&fa, pin[0], 0);
    posix_spawn_file_actions_adddup2(&fa, pout[1], 1);
    posix_spawn_file_actions_addclose(&fa, pin[0]);
    posix_spawn_file_actions_addclose(&fa, pout[1]);
    pid_t pid = -1;
    int r = posix_spawn(&pid, path, &fa, NULL, argv, envp);
    posix_spawn_file_actions_destroy(&fa);
    close(pin[0]);
    close(pout[1]);
    if (r != 0) {
        close(pin[1]);
        close(pout[0]);
        return -1;
    }
    *in_fd = pin[1];
    *out_fd = pout[0];
    return (int)pid;
}

/* statvfs into six u64s (the struct's field types differ between systems) */
#include <sys/statvfs.h>
static inline int vsys_statvfs(const char *path, unsigned long long out[6]) {
    struct statvfs s;
    if (statvfs(path, &s) != 0) return -1;
    out[0] = s.f_frsize;
    out[1] = s.f_blocks;
    out[2] = s.f_bfree;
    out[3] = s.f_bavail;
    out[4] = s.f_files;
    out[5] = s.f_ffree;
    return 0;
}

/* Every IPv4 address as "name\tA.B.C.D\n" lines into buf (cut at cap);
 * returns the length, or -1. (struct ifaddrs and sockaddr differ by system.) */
#include <ifaddrs.h>
#include <netinet/in.h>
#include <stdio.h>
static inline int vsys_ipv4_addrs(char *buf, int cap) {
    struct ifaddrs *head = NULL;
    if (getifaddrs(&head) != 0) return -1;
    int n = 0;
    for (struct ifaddrs *it = head; it; it = it->ifa_next) {
        if (!it->ifa_addr || it->ifa_addr->sa_family != AF_INET) continue;
        const unsigned char *a = (const unsigned char *)&((struct sockaddr_in *)it->ifa_addr)->sin_addr;
        int k = snprintf(buf + n, (size_t)(cap - n), "%s\t%u.%u.%u.%u\n", it->ifa_name, a[0], a[1], a[2], a[3]);
        if (k < 0 || k >= cap - n) break;
        n += k;
    }
    freeifaddrs(head);
    return n;
}

/* getrusage(RUSAGE_SELF): user us, system us, max RSS in bytes */
#include <sys/resource.h>
static inline void vsys_rusage(long long out[3]) {
    struct rusage r;
    memset(&r, 0, sizeof r);
    getrusage(RUSAGE_SELF, &r);
    out[0] = (long long)r.ru_utime.tv_sec * 1000000 + r.ru_utime.tv_usec;
    out[1] = (long long)r.ru_stime.tv_sec * 1000000 + r.ru_stime.tv_usec;
#ifdef __APPLE__
    out[2] = r.ru_maxrss;
#else
    out[2] = (long long)r.ru_maxrss * 1024;
#endif
}

/* Raise RLIMIT_NOFILE's soft limit toward min(hard, cap); returns the soft
 * limit afterwards (capped at cap), or -1 when it cannot be read. */
static inline long long vsys_raise_nofile(long long cap) {
    struct rlimit rl;
    if (getrlimit(RLIMIT_NOFILE, &rl) != 0) return -1;
    rlim_t want = rl.rlim_max < (rlim_t)cap ? rl.rlim_max : (rlim_t)cap;
    if (rl.rlim_cur < want) {
        rl.rlim_cur = want;
        setrlimit(RLIMIT_NOFILE, &rl);
        getrlimit(RLIMIT_NOFILE, &rl);
    }
    return rl.rlim_cur < (rlim_t)cap ? (long long)rl.rlim_cur : cap;
}

#include <sys/file.h>
static inline int vsys_flock_ex_nb(int fd) { return flock(fd, LOCK_EX | LOCK_NB); }

/* openat(dirfd, path, O_RDONLY|O_CLOEXEC): /proc files relative to a kept /proc fd
 * (platform.posix does not expose openat on every target). */
static inline int vsys_openat_rd(int dirfd, const char *path) {
    return openat(dirfd, path, O_RDONLY | O_CLOEXEC);
}
