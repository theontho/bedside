/* vitals-kt native (mingwX64): Win32 C helpers for console/signals, files,
 * WinSock2 AF_UNIX/TCP/WSAPoll, and Windows system telemetry. */
#pragma once
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0A00
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <winioctl.h>
#include <iphlpapi.h>
#include <netioapi.h>
#include <psapi.h>
#include <io.h>
#include <fcntl.h>
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>

#ifndef AF_UNIX
#define AF_UNIX 1
#endif
typedef struct vsys_sockaddr_un {
    unsigned short sun_family;
    char sun_path[108];
} vsys_sockaddr_un;

/* ---- UTF-8 <-> UTF-16 helpers ---- */
static inline int vsys_u8_to_w(const char *s, wchar_t *w, int wcap) {
    int n = MultiByteToWideChar(CP_UTF8, 0, s, -1, w, wcap);
    if (n <= 0 && wcap > 0) w[0] = 0;
    return n;
}
static inline int vsys_w_to_u8(const wchar_t *w, int wlen, char *s, int scap) {
    int n = WideCharToMultiByte(CP_UTF8, 0, w, wlen, s, scap - 1, NULL, NULL);
    if (n < 0) n = 0;
    if (n >= scap) n = scap - 1;
    if (wlen < 0 && n > 0 && s[n - 1] == 0) n--;
    s[n] = 0;
    return n;
}

/* ---- Stop signal & TUI console ---- */
static volatile LONG vsys_win_stop_flag = 0;
static volatile LONG vsys_win_tui_quit_flag = 0;
static volatile LONG vsys_win_term_is_active = 0;
static volatile LONG vsys_win_term_is_mouse = 0;
static int vsys_win_want_mouse = 0;
static int vsys_win_have_in = 0;
static int vsys_win_have_out = 0;
static DWORD vsys_win_saved_in = 0;
static DWORD vsys_win_saved_out = 0;

static const char vsys_win_mouse_on[] = "\x1b[?1000h\x1b[?1002h\x1b[?1006h";
static const char vsys_win_mouse_off[] = "\x1b[?1006l\x1b[?1002l\x1b[?1000l";
static const char vsys_win_screen_on[] = "\x1b[?1049h\x1b[?25l";
static const char vsys_win_screen_off[] = "\x1b[0m\x1b[?25h\x1b[?1049l";

static void vsys_win_write_fd(int fd, const char *b, int n) {
    HANDLE h = GetStdHandle(fd == 2 ? STD_ERROR_HANDLE : STD_OUTPUT_HANDLE);
    if (h == INVALID_HANDLE_VALUE || h == NULL) return;
    while (n > 0) {
        DWORD w = 0;
        if (!WriteFile(h, b, (DWORD)n, &w, NULL) || w == 0) break;
        b += w;
        n -= (int)w;
    }
}

static inline int vsys_win_read_stdin(void *buf, int len) {
    if (len <= 0) return 0;
    HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
    if (h == INVALID_HANDLE_VALUE || h == NULL) return -1;
    DWORD got = 0;
    if (!ReadFile(h, buf, (DWORD)len, &got, NULL)) {
        DWORD err = GetLastError();
        if (err == ERROR_HANDLE_EOF || err == ERROR_BROKEN_PIPE) return 0;
        return -1;
    }
    return (int)got;
}

static BOOL WINAPI vsys_win_ctrl_handler(DWORD ctrl) {
    if (ctrl == CTRL_C_EVENT || ctrl == CTRL_BREAK_EVENT || ctrl == CTRL_CLOSE_EVENT || ctrl == CTRL_SHUTDOWN_EVENT) {
        InterlockedExchange(&vsys_win_stop_flag, 1);
        InterlockedExchange(&vsys_win_tui_quit_flag, 1);
        return TRUE;
    }
    return FALSE;
}

static inline void vsys_win_install_stop(void) {
    SetConsoleCtrlHandler(vsys_win_ctrl_handler, TRUE);
}
static inline int vsys_win_stop_requested(void) {
    return InterlockedCompareExchange(&vsys_win_stop_flag, 0, 0) != 0;
}

static inline int vsys_win_isatty(int fd) {
    DWORD id = fd == 0 ? STD_INPUT_HANDLE : (fd == 2 ? STD_ERROR_HANDLE : STD_OUTPUT_HANDLE);
    HANDLE h = GetStdHandle(id);
    if (h == INVALID_HANDLE_VALUE || h == NULL) return 0;
    DWORD mode = 0;
    return GetConsoleMode(h, &mode) ? 1 : 0;
}

static inline void vsys_win_term_enter(int mouse) {
    vsys_win_want_mouse = mouse;
    HANDLE hi = GetStdHandle(STD_INPUT_HANDLE);
    HANDLE ho = GetStdHandle(STD_OUTPUT_HANDLE);
    DWORD m = 0;
    if (hi != INVALID_HANDLE_VALUE && hi != NULL && GetConsoleMode(hi, &m)) {
        vsys_win_saved_in = m;
        vsys_win_have_in = 1;
        DWORD raw = (m & ~(ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT)) | 0x0200 | ENABLE_WINDOW_INPUT;
        SetConsoleMode(hi, raw);
    }
    if (ho != INVALID_HANDLE_VALUE && ho != NULL && GetConsoleMode(ho, &m)) {
        vsys_win_saved_out = m;
        vsys_win_have_out = 1;
        SetConsoleMode(ho, m | ENABLE_PROCESSED_OUTPUT | 0x0004);
    }
    SetConsoleOutputCP(65001);
    SetConsoleCP(65001);
    char b[64];
    int n = (int)(sizeof vsys_win_screen_on - 1);
    memcpy(b, vsys_win_screen_on, (size_t)n);
    int ma = (mouse && vsys_win_isatty(1)) ? 1 : 0;
    InterlockedExchange(&vsys_win_term_is_mouse, ma);
    if (ma) {
        int mn = (int)(sizeof vsys_win_mouse_on - 1);
        memcpy(b + n, vsys_win_mouse_on, (size_t)mn);
        n += mn;
    }
    InterlockedExchange(&vsys_win_term_is_active, 1);
    vsys_win_write_fd(1, b, n);
}

static inline void vsys_win_term_leave(void) {
    if (InterlockedCompareExchange(&vsys_win_term_is_active, 0, 1) == 0) return;
    char b[64];
    int n = 0;
    if (InterlockedExchange(&vsys_win_term_is_mouse, 0)) {
        int mn = (int)(sizeof vsys_win_mouse_off - 1);
        memcpy(b, vsys_win_mouse_off, (size_t)mn);
        n = mn;
    }
    int sn = (int)(sizeof vsys_win_screen_off - 1);
    memcpy(b + n, vsys_win_screen_off, (size_t)sn);
    n += sn;
    vsys_win_write_fd(1, b, n);
    if (vsys_win_have_in) SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), vsys_win_saved_in);
    if (vsys_win_have_out) SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), vsys_win_saved_out);
}

static inline int vsys_win_term_active(void) { return InterlockedCompareExchange(&vsys_win_term_is_active, 0, 0) != 0; }
static inline int vsys_win_term_mouse_active(void) { return InterlockedCompareExchange(&vsys_win_term_is_mouse, 0, 0) != 0; }

static inline int vsys_win_term_size(void) {
    HANDLE ho = GetStdHandle(STD_OUTPUT_HANDLE);
    if (ho == INVALID_HANDLE_VALUE || ho == NULL) return 0;
    CONSOLE_SCREEN_BUFFER_INFO csbi;
    if (!GetConsoleScreenBufferInfo(ho, &csbi)) return 0;
    int cols = csbi.srWindow.Right - csbi.srWindow.Left + 1;
    int rows = csbi.srWindow.Bottom - csbi.srWindow.Top + 1;
    if (cols > 0 && rows > 0) return (cols << 16) | (rows & 0xffff);
    return 0;
}

static inline void vsys_win_tui_install(void) {
    InterlockedExchange(&vsys_win_tui_quit_flag, 0);
    SetConsoleCtrlHandler(vsys_win_ctrl_handler, TRUE);
}
static inline void vsys_win_tui_uninstall(void) {}
static inline int vsys_win_tui_quit(void) { return InterlockedCompareExchange(&vsys_win_tui_quit_flag, 0, 0) != 0; }

/* ---- Clocks & process info ---- */
static inline long long vsys_win_mono_ns(void) {
    static LARGE_INTEGER freq = {0};
    if (freq.QuadPart == 0) QueryPerformanceFrequency(&freq);
    LARGE_INTEGER cnt;
    QueryPerformanceCounter(&cnt);
    long long s = cnt.QuadPart / freq.QuadPart;
    long long r = cnt.QuadPart % freq.QuadPart;
    return s * 1000000000LL + (r * 1000000000LL) / freq.QuadPart;
}

static inline long long vsys_win_now_ns(void) {
    FILETIME ft;
    GetSystemTimeAsFileTime(&ft);
    unsigned long long t = ((unsigned long long)ft.dwHighDateTime << 32) | ft.dwLowDateTime;
    return (long long)(t - 116444736000000000ULL) * 100LL;
}

static inline long long vsys_win_thread_cpu_ns(void) {
    FILETIME c, e, k, u;
    if (!GetThreadTimes(GetCurrentThread(), &c, &e, &k, &u)) return 0;
    unsigned long long kt = ((unsigned long long)k.dwHighDateTime << 32) | k.dwLowDateTime;
    unsigned long long ut = ((unsigned long long)u.dwHighDateTime << 32) | u.dwLowDateTime;
    return (long long)((kt + ut) * 100ULL);
}

static inline void vsys_win_rusage(long long out[3]) {
    out[0] = 0; out[1] = 0; out[2] = 0;
    HANDLE h = GetCurrentProcess();
    FILETIME c, e, k, u;
    if (GetProcessTimes(h, &c, &e, &k, &u)) {
        unsigned long long kt = ((unsigned long long)k.dwHighDateTime << 32) | k.dwLowDateTime;
        unsigned long long ut = ((unsigned long long)u.dwHighDateTime << 32) | u.dwLowDateTime;
        out[0] = (long long)(ut / 10ULL);
        out[1] = (long long)(kt / 10ULL);
    }
    PROCESS_MEMORY_COUNTERS_EX pmc;
    memset(&pmc, 0, sizeof pmc);
    pmc.cb = sizeof pmc;
    if (K32GetProcessMemoryInfo(h, (PROCESS_MEMORY_COUNTERS *)&pmc, sizeof pmc)) {
        out[2] = (long long)pmc.PeakWorkingSetSize;
    }
}

static inline long long vsys_win_tick_ms(void) { return (long long)GetTickCount64(); }
static inline int vsys_win_getpid(void) { return (int)GetCurrentProcessId(); }
static inline void vsys_win_sleep_ms(long long ms) { if (ms > 0) Sleep((DWORD)ms); }

static inline int vsys_win_hostname(char *out, int cap) {
    DWORD n = (DWORD)cap;
    wchar_t w[256];
    DWORD wn = 256;
    if (!GetComputerNameW(w, &wn)) return -1;
    (void)n;
    return vsys_w_to_u8(w, (int)wn, out, cap);
}

static inline int vsys_win_username(char *out, int cap) {
    wchar_t w[256];
    DWORD wn = 256;
    if (!GetUserNameW(w, &wn)) return -1;
    return vsys_w_to_u8(w, -1, out, cap);
}

static inline int vsys_win_getenv(const char *name, char *out, int cap) {
    wchar_t wn[256];
    if (vsys_u8_to_w(name, wn, 256) <= 0) return -1;
    wchar_t wv[4096];
    DWORD r = GetEnvironmentVariableW(wn, wv, 4096);
    if (r == 0 || r >= 4096) return -1;
    return vsys_w_to_u8(wv, (int)r, out, cap);
}

/* ---- Localtime / mktime ---- */
static inline int vsys_win_localtime(long long t, int out[10]) {
    time_t tt = (time_t)t;
    struct tm tm_buf;
    if (localtime_s(&tm_buf, &tt) != 0) return -1;
    out[0] = tm_buf.tm_sec;
    out[1] = tm_buf.tm_min;
    out[2] = tm_buf.tm_hour;
    out[3] = tm_buf.tm_mday;
    out[4] = tm_buf.tm_mon;
    out[5] = tm_buf.tm_year;
    out[6] = tm_buf.tm_wday;
    out[7] = tm_buf.tm_yday;
    out[8] = tm_buf.tm_isdst;
    TIME_ZONE_INFORMATION tzi;
    DWORD tzr = GetTimeZoneInformation(&tzi);
    LONG bias = tzi.Bias;
    if (tzr == TIME_ZONE_ID_DAYLIGHT && tm_buf.tm_isdst > 0) bias += tzi.DaylightBias;
    else if (tzr == TIME_ZONE_ID_STANDARD) bias += tzi.StandardBias;
    out[9] = (int)(-bias * 60);
    return 0;
}

static inline long long vsys_win_mktime(int sec, int min, int hour, int mday, int mon, int year, int isdst) {
    struct tm tm_buf;
    memset(&tm_buf, 0, sizeof tm_buf);
    tm_buf.tm_sec = sec;
    tm_buf.tm_min = min;
    tm_buf.tm_hour = hour;
    tm_buf.tm_mday = mday;
    tm_buf.tm_mon = mon;
    tm_buf.tm_year = year;
    tm_buf.tm_isdst = isdst;
    return (long long)mktime(&tm_buf);
}

/* ---- Files (Win32 HANDLEs so pread/fsync/locking work identically) ---- */
static inline long long vsys_win_open(const char *path, int rw, int creat, int trunc, int excl, int *err_out) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) { *err_out = 4; return -1; }
    DWORD access = 0;
    if (rw == 0) access = GENERIC_READ;
    else if (rw == 1) access = GENERIC_WRITE;
    else access = GENERIC_READ | GENERIC_WRITE;
    DWORD disp = OPEN_EXISTING;
    if (creat && excl) disp = CREATE_NEW;
    else if (creat && trunc) disp = CREATE_ALWAYS;
    else if (creat) disp = OPEN_ALWAYS;
    else if (trunc) disp = TRUNCATE_EXISTING;
    HANDLE h = CreateFileW(wp, access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, disp, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) {
        DWORD e = GetLastError();
        if (e == ERROR_FILE_NOT_FOUND || e == ERROR_PATH_NOT_FOUND) *err_out = 1;
        else if (e == ERROR_FILE_EXISTS || e == ERROR_ALREADY_EXISTS) *err_out = 2;
        else if (e == ERROR_ACCESS_DENIED) *err_out = 3;
        else if (e == ERROR_FILENAME_EXCED_RANGE) *err_out = 4;
        else *err_out = 5;
        return -1;
    }
    *err_out = 0;
    return (long long)(intptr_t)h;
}

static inline int vsys_win_pread(long long h, void *buf, int len, long long pos) {
    if (len <= 0) return 0;
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    ov.Offset = (DWORD)(pos & 0xffffffffULL);
    ov.OffsetHigh = (DWORD)((unsigned long long)pos >> 32);
    DWORD got = 0;
    if (!ReadFile((HANDLE)(intptr_t)h, buf, (DWORD)len, &got, &ov)) {
        if (GetLastError() == ERROR_HANDLE_EOF) return 0;
        return -1;
    }
    return (int)got;
}

static inline int vsys_win_read(long long h, void *buf, int len) {
    if (len <= 0) return 0;
    DWORD got = 0;
    if (!ReadFile((HANDLE)(intptr_t)h, buf, (DWORD)len, &got, NULL)) {
        if (GetLastError() == ERROR_HANDLE_EOF) return 0;
        return -1;
    }
    return (int)got;
}

static inline int vsys_win_write(long long h, const void *buf, int len, int append) {
    if (len <= 0) return 0;
    HANDLE hh = (HANDLE)(intptr_t)h;
    if (append) {
        LARGE_INTEGER z = {0};
        SetFilePointerEx(hh, z, NULL, FILE_END);
    }
    DWORD wrote = 0;
    if (!WriteFile(hh, buf, (DWORD)len, &wrote, NULL)) return -1;
    return (int)wrote;
}

static inline int vsys_win_fsync(long long h) {
    return FlushFileBuffers((HANDLE)(intptr_t)h) ? 1 : 0;
}

static inline long long vsys_win_fsize(long long h) {
    LARGE_INTEGER sz;
    if (!GetFileSizeEx((HANDLE)(intptr_t)h, &sz)) return -1;
    return sz.QuadPart;
}

static inline int vsys_win_ftruncate(long long h, long long n) {
    HANDLE hh = (HANDLE)(intptr_t)h;
    LARGE_INTEGER pos;
    pos.QuadPart = n;
    if (!SetFilePointerEx(hh, pos, NULL, FILE_BEGIN)) return -1;
    return SetEndOfFile(hh) ? 0 : -1;
}

static inline int vsys_win_fseek(long long h, long long pos) {
    LARGE_INTEGER p;
    p.QuadPart = pos;
    return SetFilePointerEx((HANDLE)(intptr_t)h, p, NULL, FILE_BEGIN) ? 0 : -1;
}

static inline void vsys_win_close(long long h) {
    if (h != -1 && h != 0) CloseHandle((HANDLE)(intptr_t)h);
}

static inline int vsys_win_mkdir(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return 4;
    if (CreateDirectoryW(wp, NULL)) return 0;
    DWORD e = GetLastError();
    if (e == ERROR_ALREADY_EXISTS) return 2;
    if (e == ERROR_PATH_NOT_FOUND) return 1;
    if (e == ERROR_ACCESS_DENIED) return 3;
    return 5;
}

static inline int vsys_win_unlink(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return 0;
    return DeleteFileW(wp) ? 1 : 0;
}

static inline int vsys_win_rmdir(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return 0;
    return RemoveDirectoryW(wp) ? 1 : 0;
}

static inline int vsys_win_rename(const char *from, const char *to) {
    wchar_t wf[1024], wt[1024];
    if (vsys_u8_to_w(from, wf, 1024) <= 0 || vsys_u8_to_w(to, wt, 1024) <= 0) return 4;
    if (MoveFileExW(wf, wt, MOVEFILE_REPLACE_EXISTING)) return 0;
    DWORD e = GetLastError();
    if (e == ERROR_FILE_NOT_FOUND || e == ERROR_PATH_NOT_FOUND) return 1;
    if (e == ERROR_ACCESS_DENIED) return 3;
    return 5;
}

static inline int vsys_win_exists(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return 0;
    return GetFileAttributesW(wp) != INVALID_FILE_ATTRIBUTES ? 1 : 0;
}

static inline int vsys_win_is_dir(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return 0;
    DWORD a = GetFileAttributesW(wp);
    return (a != INVALID_FILE_ATTRIBUTES && (a & FILE_ATTRIBUTE_DIRECTORY)) ? 1 : 0;
}

static inline long long vsys_win_file_size(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return -1;
    WIN32_FILE_ATTRIBUTE_DATA d;
    if (!GetFileAttributesExW(wp, GetFileExInfoStandard, &d)) return -1;
    return ((long long)d.nFileSizeHigh << 32) | d.nFileSizeLow;
}

static inline int vsys_win_mtime_ns(const char *path, long long *out) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return -1;
    WIN32_FILE_ATTRIBUTE_DATA d;
    if (!GetFileAttributesExW(wp, GetFileExInfoStandard, &d)) return -1;
    unsigned long long t = ((unsigned long long)d.ftLastWriteTime.dwHighDateTime << 32) | d.ftLastWriteTime.dwLowDateTime;
    *out = (long long)(t - 116444736000000000ULL) * 100LL;
    return 0;
}

static inline int vsys_win_realpath(const char *path, char *out, int cap) {
    wchar_t wp[1024], wout[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return -1;
    if (GetFileAttributesW(wp) == INVALID_FILE_ATTRIBUTES) return -1;
    DWORD n = GetFullPathNameW(wp, 1024, wout, NULL);
    if (n == 0 || n >= 1024) return -1;
    return vsys_w_to_u8(wout, (int)n, out, cap);
}

static inline int vsys_win_list_dir(const char *path, char *out, int cap) {
    wchar_t wp[1024];
    int wn = vsys_u8_to_w(path, wp, 1020);
    if (wn <= 0) return -1;
    int len = wn - 1;
    if (len > 0 && wp[len - 1] != L'\\' && wp[len - 1] != L'/') wp[len++] = L'\\';
    wp[len++] = L'*';
    wp[len] = 0;
    WIN32_FIND_DATAW fd;
    HANDLE h = FindFirstFileW(wp, &fd);
    if (h == INVALID_HANDLE_VALUE) return -1;
    int pos = 0;
    do {
        if (wcscmp(fd.cFileName, L".") == 0 || wcscmp(fd.cFileName, L"..") == 0) continue;
        char u8[512];
        int k = vsys_w_to_u8(fd.cFileName, -1, u8, 512);
        if (pos + k + 1 >= cap) break;
        memcpy(out + pos, u8, (size_t)k);
        pos += k;
        out[pos++] = '\n';
    } while (FindNextFileW(h, &fd));
    FindClose(h);
    return pos;
}

static inline int vsys_win_statvfs(const char *path, unsigned long long out[6]) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return -1;
    ULARGE_INTEGER avail, total, freeb;
    if (!GetDiskFreeSpaceExW(wp, &avail, &total, &freeb)) return -1;
    out[0] = 4096ULL;
    out[1] = total.QuadPart / 4096ULL;
    out[2] = freeb.QuadPart / 4096ULL;
    out[3] = avail.QuadPart / 4096ULL;
    out[4] = 0;
    out[5] = 0;
    return 0;
}

static inline long long vsys_win_lock_file(const char *path) {
    wchar_t wp[1024];
    if (vsys_u8_to_w(path, wp, 1024) <= 0) return -1;
    HANDLE h = CreateFileW(wp, GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, NULL);
    if (h == INVALID_HANDLE_VALUE) return -1;
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    if (!LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &ov)) {
        CloseHandle(h);
        return 0;
    }
    return (long long)(intptr_t)h;
}

/* ---- WinSock2 ---- */
static inline void vsys_win_wsa_init(void) {
    static int done = 0;
    if (!done) {
        WSADATA d;
        WSAStartup(MAKEWORD(2, 2), &d);
        done = 1;
    }
}

static inline int vsys_win_sock_nonblock(long long s, int on) {
    u_long mode = on ? 1UL : 0UL;
    return ioctlsocket((SOCKET)s, (long)FIONBIO, &mode);
}

static inline long long vsys_win_listen_unix(const char *path, int backlog) {
    vsys_win_wsa_init();
    size_t plen = strlen(path);
    if (plen >= 108) return -3;
    SOCKET s = socket(AF_UNIX, SOCK_STREAM, 0);
    if (s == INVALID_SOCKET) return -1;
    vsys_sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, path, plen);
    if (bind(s, (struct sockaddr *)&sa, (int)sizeof sa) != 0) { closesocket(s); return -2; }
    if (listen(s, backlog) != 0) { closesocket(s); return -4; }
    vsys_win_sock_nonblock((long long)s, 1);
    return (long long)s;
}

static inline long long vsys_win_connect_unix(const char *path) {
    vsys_win_wsa_init();
    size_t plen = strlen(path);
    if (plen >= 108) return -3;
    SOCKET s = socket(AF_UNIX, SOCK_STREAM, 0);
    if (s == INVALID_SOCKET) return -1;
    vsys_sockaddr_un sa;
    memset(&sa, 0, sizeof sa);
    sa.sun_family = AF_UNIX;
    memcpy(sa.sun_path, path, plen);
    if (connect(s, (struct sockaddr *)&sa, (int)sizeof sa) != 0) { closesocket(s); return -1; }
    return (long long)s;
}

static inline long long vsys_win_listen_tcp(const char *host, const char *port, int backlog) {
    vsys_win_wsa_init();
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_NUMERICHOST | AI_NUMERICSERV;
    if (getaddrinfo(host, port, &hints, &res) != 0 || !res) return -5;
    SOCKET s = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
    if (s == INVALID_SOCKET) { freeaddrinfo(res); return -1; }
    int one = 1;
    setsockopt(s, SOL_SOCKET, SO_REUSEADDR, (const char *)&one, sizeof one);
    if (bind(s, res->ai_addr, (int)res->ai_addrlen) != 0) { freeaddrinfo(res); closesocket(s); return -2; }
    freeaddrinfo(res);
    if (listen(s, backlog) != 0) { closesocket(s); return -4; }
    vsys_win_sock_nonblock((long long)s, 1);
    return (long long)s;
}

static inline long long vsys_win_accept(long long s) {
    SOCKET c = accept((SOCKET)s, NULL, NULL);
    return c == INVALID_SOCKET ? -1 : (long long)c;
}

static inline int vsys_win_sock_port(long long s) {
    struct sockaddr_storage ss;
    int len = sizeof ss;
    if (getsockname((SOCKET)s, (struct sockaddr *)&ss, &len) != 0) return 0;
    if (ss.ss_family == AF_INET) return ntohs(((struct sockaddr_in *)&ss)->sin_port);
    if (ss.ss_family == AF_INET6) return ntohs(((struct sockaddr_in6 *)&ss)->sin6_port);
    return 0;
}

static inline int vsys_win_sock_read(long long s, void *buf, int len) {
    int r = recv((SOCKET)s, (char *)buf, len, 0);
    if (r < 0) {
        int e = WSAGetLastError();
        if (e == WSAEWOULDBLOCK) return -1;
        return -2;
    }
    return r;
}

static inline int vsys_win_sock_write(long long s, const void *buf, int len) {
    if (len > 65536) len = 65536;
    int r = send((SOCKET)s, (const char *)buf, len, 0);
    if (r < 0) {
        int e = WSAGetLastError();
        if (e == WSAEWOULDBLOCK) return -1;
        return -2;
    }
    return r;
}

static inline void vsys_win_sock_timeouts(long long s, int ms) {
    DWORD t = ms > 0 ? (DWORD)ms : 0;
    setsockopt((SOCKET)s, SOL_SOCKET, SO_RCVTIMEO, (const char *)&t, sizeof t);
    setsockopt((SOCKET)s, SOL_SOCKET, SO_SNDTIMEO, (const char *)&t, sizeof t);
}

static inline int vsys_win_finish_connect(long long s) {
    int err = 0;
    int l = sizeof err;
    getsockopt((SOCKET)s, SOL_SOCKET, SO_ERROR, (char *)&err, &l);
    return err == 0 ? 1 : 0;
}

static inline void vsys_win_sock_close(long long s) {
    if (s != -1) closesocket((SOCKET)s);
}

static inline int vsys_win_socketpair(long long out[2]) {
    vsys_win_wsa_init();
    SOCKET srv = socket(AF_INET, SOCK_STREAM, 0);
    if (srv == INVALID_SOCKET) return -1;
    int bsz = 65536;
    setsockopt(srv, SOL_SOCKET, SO_SNDBUF, (const char *)&bsz, sizeof bsz);
    setsockopt(srv, SOL_SOCKET, SO_RCVBUF, (const char *)&bsz, sizeof bsz);
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    if (bind(srv, (struct sockaddr *)&sa, sizeof sa) != 0 || listen(srv, 1) != 0) { closesocket(srv); return -1; }
    int slen = sizeof sa;
    if (getsockname(srv, (struct sockaddr *)&sa, &slen) != 0) { closesocket(srv); return -1; }
    SOCKET c = socket(AF_INET, SOCK_STREAM, 0);
    if (c == INVALID_SOCKET) { closesocket(srv); return -1; }
    setsockopt(c, SOL_SOCKET, SO_SNDBUF, (const char *)&bsz, sizeof bsz);
    setsockopt(c, SOL_SOCKET, SO_RCVBUF, (const char *)&bsz, sizeof bsz);
    if (connect(c, (struct sockaddr *)&sa, sizeof sa) != 0) { closesocket(c); closesocket(srv); return -1; }
    SOCKET a = accept(srv, NULL, NULL);
    closesocket(srv);
    if (a == INVALID_SOCKET) { closesocket(c); return -1; }
    out[0] = (long long)c;
    out[1] = (long long)a;
    return 0;
}

static inline int vsys_win_poll(long long *fds, short *events, short *revents, int count, int timeout_ms) {
    if (count <= 0) {
        if (timeout_ms > 0) Sleep((DWORD)timeout_ms);
        return 0;
    }
    WSAPOLLFD stack_p[64];
    WSAPOLLFD *p = count <= 64 ? stack_p : (WSAPOLLFD *)malloc((size_t)count * sizeof(WSAPOLLFD));
    if (!p) return -1;
    for (int i = 0; i < count; i++) {
        p[i].fd = (SOCKET)fds[i];
        p[i].events = events[i];
        p[i].revents = 0;
    }
    int r = WSAPoll(p, (ULONG)count, timeout_ms);
    for (int i = 0; i < count; i++) revents[i] = p[i].revents;
    if (p != stack_p) free(p);
    return r;
}

static inline int vsys_win_resolve(const char *host, const char *port, int *families, unsigned char *addrs, int *lens, int max_n) {
    vsys_win_wsa_init();
    struct addrinfo hints, *res = NULL;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    if (getaddrinfo(host, port, &hints, &res) != 0 || !res) return -1;
    int n = 0;
    for (struct addrinfo *it = res; it && n < max_n; it = it->ai_next) {
        if (it->ai_addrlen > 128) continue;
        families[n] = it->ai_family;
        lens[n] = (int)it->ai_addrlen;
        memcpy(addrs + n * 128, it->ai_addr, it->ai_addrlen);
        n++;
    }
    freeaddrinfo(res);
    return n;
}

static inline long long vsys_win_connect_start(int family, const unsigned char *addr, int len, int *connecting_out) {
    vsys_win_wsa_init();
    SOCKET s = socket(family, SOCK_STREAM, 0);
    if (s == INVALID_SOCKET) return -1;
    vsys_win_sock_nonblock((long long)s, 1);
    int r = connect(s, (const struct sockaddr *)addr, len);
    if (r == 0) { *connecting_out = 0; return (long long)s; }
    if (WSAGetLastError() == WSAEWOULDBLOCK) { *connecting_out = 1; return (long long)s; }
    closesocket(s);
    return -1;
}

/* ---- System collectors (WinApi) ---- */
typedef LONG (WINAPI *vsys_ntqsi_fn)(ULONG, PVOID, ULONG, PULONG);
static inline vsys_ntqsi_fn vsys_get_ntqsi(void) {
    static vsys_ntqsi_fn fn = NULL;
    if (!fn) {
        HMODULE h = GetModuleHandleA("ntdll.dll");
        if (h) fn = (vsys_ntqsi_fn)(void *)GetProcAddress(h, "NtQuerySystemInformation");
    }
    return fn;
}

static inline int vsys_win_cpu_name(char *out, int cap) {
    wchar_t w[512];
    DWORD sz = sizeof w;
    if (RegGetValueW(HKEY_LOCAL_MACHINE, L"HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", L"ProcessorNameString", RRF_RT_REG_SZ, NULL, w, &sz) != 0) return -1;
    return vsys_w_to_u8(w, -1, out, cap);
}

static inline int vsys_win_cpu_count(void) {
    DWORD n = GetActiveProcessorCount(ALL_PROCESSOR_GROUPS);
    return n > 0 ? (int)n : 1;
}

static inline int vsys_win_cpu_times(long long *out, int max_cores) {
    vsys_ntqsi_fn fn = vsys_get_ntqsi();
    if (!fn) return -1;
    int n = vsys_win_cpu_count();
    if (n > max_cores) n = max_cores;
    unsigned char *buf = (unsigned char *)calloc((size_t)n, 48);
    if (!buf) return -1;
    ULONG ret = 0;
    LONG st = fn(8, buf, (ULONG)(n * 48), &ret);
    if (st != 0) { free(buf); return -1; }
    int got = (int)(ret / 48);
    if (got > n) got = n;
    for (int i = 0; i < got; i++) {
        const long long *p = (const long long *)(buf + i * 48);
        out[i * 3] = p[0];
        out[i * 3 + 1] = p[1];
        out[i * 3 + 2] = p[2];
    }
    free(buf);
    return got;
}

typedef LONG (WINAPI *vsys_powr_fn)(int, PVOID, ULONG, PVOID, ULONG);
static inline int vsys_win_cpu_mhz(int n_cores, double *out) {
    static vsys_powr_fn fn = NULL;
    if (!fn) {
        HMODULE h = LoadLibraryA("powrprof.dll");
        if (h) fn = (vsys_powr_fn)(void *)GetProcAddress(h, "CallNtPowerInformation");
    }
    if (!fn) return -1;
    if (n_cores < 1) n_cores = 1;
    unsigned int *buf = (unsigned int *)calloc((size_t)n_cores, 24);
    if (!buf) return -1;
    LONG st = fn(11, NULL, 0, buf, (ULONG)(n_cores * 24));
    if (st != 0) { free(buf); return -1; }
    double sum = 0;
    int k = 0;
    for (int i = 0; i < n_cores; i++) {
        unsigned int mhz = buf[i * 6 + 2];
        if (mhz > 0) { sum += (double)mhz; k++; }
    }
    free(buf);
    if (k <= 0) return -1;
    *out = sum / k;
    return 0;
}

static inline int vsys_win_mem_info(long long out[7]) {
    memset(out, 0, 7 * sizeof(long long));
    out[5] = -1;
    MEMORYSTATUSEX ms;
    ms.dwLength = sizeof ms;
    int ok = GlobalMemoryStatusEx(&ms) ? 1 : 0;
    if (ok) {
        out[0] = (long long)ms.ullTotalPhys;
        out[1] = (long long)ms.ullAvailPhys;
    }
    PERFORMANCE_INFORMATION pi;
    pi.cb = sizeof pi;
    if (K32GetPerformanceInfo(&pi, sizeof pi)) {
        out[2] = (long long)pi.PageSize;
        out[3] = (long long)pi.KernelNonpaged;
        out[4] = (long long)pi.SystemCache;
    }
    vsys_ntqsi_fn fn = vsys_get_ntqsi();
    if (fn) {
        unsigned char pf[4096];
        ULONG ret = 0;
        if (fn(18, pf, sizeof pf, &ret) == 0) {
            long long tot = 0, used = 0;
            ULONG off = 0;
            while (off + 16 <= ret) {
                const unsigned int *f = (const unsigned int *)(pf + off);
                tot += (long long)f[1] * 4096LL;
                used += (long long)f[2] * 4096LL;
                if (f[0] == 0) break;
                off += f[0];
            }
            out[5] = tot;
            out[6] = used;
        }
    }
    return (ok || out[5] >= 0) ? 0 : -1;
}

static inline int vsys_win_battery(int out[4]) {
    SYSTEM_POWER_STATUS ps;
    if (!GetSystemPowerStatus(&ps)) return -1;
    out[0] = ps.ACLineStatus;
    out[1] = ps.BatteryFlag;
    out[2] = ps.BatteryLifePercent;
    out[3] = (int)ps.BatteryLifeTime;
    return 0;
}

static inline long long vsys_win_disk_open(int idx) {
    wchar_t path[64];
    swprintf(path, 64, L"\\\\.\\PhysicalDrive%d", idx);
    HANDLE h = CreateFileW(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    return h == INVALID_HANDLE_VALUE ? 0 : (long long)(intptr_t)h;
}

static inline void vsys_win_disk_close(long long h) {
    if (h != 0 && h != -1) CloseHandle((HANDLE)(intptr_t)h);
}

static inline int vsys_win_disk_perf(long long h, long long out[4]) {
    DISK_PERFORMANCE dp;
    DWORD ret = 0;
    if (!DeviceIoControl((HANDLE)(intptr_t)h, IOCTL_DISK_PERFORMANCE, NULL, 0, &dp, sizeof dp, &ret, NULL)) return 0;
    out[0] = dp.BytesRead.QuadPart;
    out[1] = dp.BytesWritten.QuadPart;
    out[2] = dp.IdleTime.QuadPart;
    out[3] = dp.QueryTime.QuadPart;
    return 1;
}

static inline int vsys_win_net_table(char *out, int cap) {
    PMIB_IF_TABLE2 tbl = NULL;
    if (GetIfTable2(&tbl) != 0 || !tbl) return -1;
    int pos = 0;
    for (ULONG i = 0; i < tbl->NumEntries; i++) {
        MIB_IF_ROW2 *r = &tbl->Table[i];
        char alias[512];
        vsys_w_to_u8(r->Alias, -1, alias, sizeof alias);
        int flags = (r->InterfaceAndOperStatusFlags.HardwareInterface ? 1 : 0) | (r->InterfaceAndOperStatusFlags.FilterInterface ? 2 : 0);
        int k = snprintf(out + pos, (size_t)(cap - pos), "%llu\t%lu\t%lu\t%d\t%s\n",
            (unsigned long long)r->InterfaceLuid.Value, (unsigned long)r->InterfaceIndex,
            (unsigned long)r->Type, flags, alias);
        if (k < 0 || k >= cap - pos) break;
        pos += k;
    }
    FreeMibTable(tbl);
    return pos;
}

static inline int vsys_win_net_entry(unsigned long long luid, unsigned long long out[2]) {
    MIB_IF_ROW2 row;
    memset(&row, 0, sizeof row);
    row.InterfaceLuid.Value = luid;
    if (GetIfEntry2(&row) != 0) return 0;
    out[0] = row.InOctets;
    out[1] = row.OutOctets;
    return 1;
}

static inline int vsys_win_ipv4_addrs(char *out, int cap) {
    ULONG sz = 0;
    GetIpAddrTable(NULL, &sz, FALSE);
    if (sz <= 4) return 0;
    MIB_IPADDRTABLE *t = (MIB_IPADDRTABLE *)malloc(sz);
    if (!t) return -1;
    int pos = 0;
    if (GetIpAddrTable(t, &sz, FALSE) == NO_ERROR) {
        for (DWORD i = 0; i < t->dwNumEntries; i++) {
            DWORD a = t->table[i].dwAddr;
            int k = snprintf(out + pos, (size_t)(cap - pos), "%lu\t%u.%u.%u.%u\n",
                (unsigned long)t->table[i].dwIndex,
                (unsigned)(a & 0xff), (unsigned)((a >> 8) & 0xff),
                (unsigned)((a >> 16) & 0xff), (unsigned)((a >> 24) & 0xff));
            if (k < 0 || k >= cap - pos) break;
            pos += k;
        }
    }
    free(t);
    return pos;
}

static inline int vsys_win_fixed_drives(char *out, int cap) {
    wchar_t buf[256];
    DWORD n = GetLogicalDriveStringsW(255, buf);
    if (n == 0) return 0;
    int pos = 0;
    for (DWORD i = 0; i < n; ) {
        wchar_t *s = buf + i;
        size_t sl = wcslen(s);
        if (sl == 0) break;
        i += (DWORD)(sl + 1);
        if (sl >= 2 && s[1] == L':' && GetDriveTypeW(s) == DRIVE_FIXED) {
            ULARGE_INTEGER avail, total, freeb;
            if (GetDiskFreeSpaceExW(s, &avail, &total, &freeb)) {
                int k = snprintf(out + pos, (size_t)(cap - pos), "%c\t%llu\t%llu\t%llu\n",
                    (char)s[0], (unsigned long long)total.QuadPart,
                    (unsigned long long)freeb.QuadPart, (unsigned long long)avail.QuadPart);
                if (k < 0 || k >= cap - pos) break;
                pos += k;
            }
        }
    }
    return pos;
}

static inline int vsys_win_scan_procs(char *out, int cap) {
    vsys_ntqsi_fn fn = vsys_get_ntqsi();
    if (!fn) return -1;
    ULONG sz = 256 * 1024;
    unsigned char *buf = NULL;
    ULONG ret = 0;
    for (;;) {
        buf = (unsigned char *)malloc(sz);
        if (!buf) return -1;
        LONG st = fn(5, buf, sz, &ret);
        if (st == 0) break;
        free(buf);
        if ((unsigned long)st != 0xC0000004UL) return -1;
        sz = (sz * 2 > ret + 65536) ? sz * 2 : ret + 65536;
        if (sz > (64U << 20)) return -1;
    }
    int pos = 0;
    ULONG off = 0;
    while (off + 256 <= ret) {
        const unsigned char *b = buf + off;
        ULONG next = *(const ULONG *)(b + 0);
        ULONG nthreads = *(const ULONG *)(b + 4);
        long long ut = *(const long long *)(b + 40);
        long long kt = *(const long long *)(b + 48);
        unsigned short nlen = *(const unsigned short *)(b + 56);
        const wchar_t *nptr = *(const wchar_t *const *)(b + 64);
        int pid = (int)(*(const uintptr_t *)(b + 80));
        long long ws = (long long)(*(const size_t *)(b + 144));
        long long rd = *(const long long *)(b + 232);
        long long wr = *(const long long *)(b + 240);
        char name[256];
        if (nlen > 0 && nptr) vsys_w_to_u8(nptr, nlen / 2, name, sizeof name);
        else if (pid == 0) strcpy(name, "System Idle Process");
        else name[0] = 0;
        int run = 0;
        ULONG entry_sz = next > 0 ? next : (ret - off);
        ULONG max_t = entry_sz > 256 ? (entry_sz - 256) / 80 : 0;
        if (nthreads < max_t) max_t = nthreads;
        for (ULONG t = 0; t < max_t; t++) {
            ULONG tst = *(const ULONG *)(b + 256 + t * 80 + 68);
            if (tst == 1 || tst == 2) run++;
        }
        int k = snprintf(out + pos, (size_t)(cap - pos), "%d\t%d\t%lld\t%lld\t%lld\t%lld\t%s\n",
            pid, run, ut + kt, ws, rd, wr, name);
        if (k < 0 || k >= cap - pos) break;
        pos += k;
        if (next == 0) break;
        off += next;
    }
    free(buf);
    return pos;
}
