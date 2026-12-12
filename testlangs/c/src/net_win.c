/* Windows Winsock2 + Named Pipe IPC bridge (modeled on src/win/pipe.rs & net.rs). */
#ifdef _WIN32

#include "net.h"

#include <ctype.h>
#include <process.h>
#include <stdlib.h>
#include <string.h>

static volatile LONG wsa_started;

void sock_init(void) {
    if (InterlockedCompareExchange(&wsa_started, 1, 0) == 0) {
        WSADATA wsa;
        WSAStartup(MAKEWORD(2, 2), &wsa);
        InterlockedExchange(&wsa_started, 2);
    } else {
        while (InterlockedCompareExchange(&wsa_started, 2, 2) != 2) Sleep(0);
    }
}

void sock_close(vsock_t s) {
    if (s != VSOCK_INVALID) closesocket((SOCKET)s);
}

ssize_t sock_read(vsock_t s, void *buf, size_t n) {
    int chunk = n > 0x40000000u ? 0x40000000 : (int)n;
    int r = recv((SOCKET)s, (char *)buf, chunk, 0);
    return r;
}

ssize_t sock_write(vsock_t s, const void *buf, size_t n) {
    /* Cap per-send chunk to 64 KiB so Windows AFD enforces SO_SNDBUF
     * back-pressure instead of accepting a multi-MiB buffer in one shot. */
    int chunk = n > 65536u ? 65536 : (int)n;
    int r = send((SOCKET)s, (const char *)buf, chunk, 0);
    return r;
}

int sock_write_all(vsock_t s, const void *buf, size_t n) {
    const uint8_t *p = (const uint8_t *)buf;
    while (n > 0) {
        int chunk = n > 0x40000000u ? 0x40000000 : (int)n;
        int r = send((SOCKET)s, (const char *)p, chunk, 0);
        if (r <= 0) {
            int e = WSAGetLastError();
            if (e == WSAEINTR) continue;
            if (e == WSAEWOULDBLOCK) {
                vpollfd_t pfd = {(SOCKET)s, POLLOUT, 0};
                if (WSAPoll(&pfd, 1, 5000) <= 0) return -1;
                continue;
            }
            return -1;
        }
        p += r;
        n -= (size_t)r;
    }
    return 0;
}

void sock_set_nonblock(vsock_t s, bool nb) {
    u_long v = nb ? 1 : 0;
    ioctlsocket((SOCKET)s, FIONBIO, &v);
}

void sock_set_cloexec(vsock_t s) {
    SetHandleInformation((HANDLE)(SOCKET)s, HANDLE_FLAG_INHERIT, 0);
}

int sock_poll(vpollfd_t *fds, size_t n, int timeout_ms) {
    sock_init();
    bool any = false;
    for (size_t i = 0; i < n; i++) {
        if ((intptr_t)fds[i].fd >= 0 && fds[i].fd != INVALID_SOCKET) {
            any = true;
            break;
        }
    }
    if (!any) {
        if (timeout_ms > 0) Sleep((DWORD)timeout_ms);
        for (size_t i = 0; i < n; i++) fds[i].revents = 0;
        return 0;
    }
    return WSAPoll(fds, (ULONG)n, timeout_ms);
}

int sock_pair(vsock_t sv[2]) {
    sock_init();
    SOCKET l = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (l == INVALID_SOCKET) return -1;
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    if (bind(l, (struct sockaddr *)&sa, sizeof sa) != 0 || listen(l, 1) != 0) {
        closesocket(l);
        return -1;
    }
    int slen = sizeof sa;
    if (getsockname(l, (struct sockaddr *)&sa, &slen) != 0) {
        closesocket(l);
        return -1;
    }
    SOCKET a = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (a == INVALID_SOCKET) {
        closesocket(l);
        return -1;
    }
    if (connect(a, (struct sockaddr *)&sa, sizeof sa) != 0) {
        closesocket(a);
        closesocket(l);
        return -1;
    }
    struct sockaddr_in me, peer;
    int mlen = sizeof me;
    getsockname(a, (struct sockaddr *)&me, &mlen);
    SOCKET b = INVALID_SOCKET;
    for (;;) {
        int plen = sizeof peer;
        b = accept(l, (struct sockaddr *)&peer, &plen);
        if (b == INVALID_SOCKET) {
            closesocket(a);
            closesocket(l);
            return -1;
        }
        if (peer.sin_addr.s_addr == me.sin_addr.s_addr && peer.sin_port == me.sin_port) break;
        closesocket(b);
    }
    closesocket(l);
    int one = 1;
    setsockopt(a, IPPROTO_TCP, TCP_NODELAY, (const char *)&one, sizeof one);
    setsockopt(b, IPPROTO_TCP, TCP_NODELAY, (const char *)&one, sizeof one);
    sock_set_cloexec((vsock_t)a);
    sock_set_cloexec((vsock_t)b);
    sv[0] = (vsock_t)a;
    sv[1] = (vsock_t)b;
    return 0;
}

bool sock_wouldblock(void) {
    int e = WSAGetLastError();
    return e == WSAEWOULDBLOCK || e == WSAEINTR;
}

bool sock_inprogress(void) {
    int e = WSAGetLastError();
    return e == WSAEWOULDBLOCK || e == WSAEINPROGRESS;
}

int sock_get_error(vsock_t s) {
    int err = 0;
    int el = sizeof err;
    getsockopt((SOCKET)s, SOL_SOCKET, SO_ERROR, (char *)&err, &el);
    return err;
}

void sock_set_timeout_ms(vsock_t s, int ms) {
    DWORD tv = ms > 0 ? (DWORD)ms : 0;
    setsockopt((SOCKET)s, SOL_SOCKET, SO_RCVTIMEO, (const char *)&tv, sizeof tv);
    setsockopt((SOCKET)s, SOL_SOCKET, SO_SNDTIMEO, (const char *)&tv, sizeof tv);
}

/* ------------------------------------------------------------ Named Pipes */

#define PIPE_BUF_SZ 65536u
#define BRIDGE_BUF_SZ 32768u

bool win_is_local_addr(const char *addr) {
    if (!addr || !*addr) return false;
    if (starts_with(addr, "unix:")) return true;
    if (strlen(addr) >= 9 && _strnicmp(addr, "\\\\.\\pipe\\", 9) == 0) return true;
    if (addr[0] == '/' || addr[0] == '\\' || addr[0] == '.') return true;
    if (isalpha((unsigned char)addr[0]) && addr[1] == ':' && (addr[2] == '\\' || addr[2] == '/')) return true;
    return false;
}

void win_pipe_name(const char *addr, char *out, size_t cap) {
    if (starts_with(addr, "unix:")) addr += 5;
    if (strlen(addr) >= 9 && _strnicmp(addr, "\\\\.\\pipe\\", 9) == 0) {
        snprintf(out, cap, "%s", addr);
        return;
    }
    size_t pos = (size_t)snprintf(out, cap, "\\\\.\\pipe\\vitals-c-");
    for (size_t i = 0; addr[i] && pos + 1 < cap && i < 200; i++) {
        char c = addr[i];
        out[pos++] = (c == '\\' || c == '/' || c == ':') ? '-' : c;
    }
    if (pos < cap) out[pos] = 0;
}

static bool pipe_io(HANDLE pipe, HANDLE ev, HANDLE stop, bool is_read, uint8_t *buf, DWORD len, DWORD *out_n) {
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    ov.hEvent = ev;
    BOOL ok = is_read ? ReadFile(pipe, buf, len, NULL, &ov) : WriteFile(pipe, buf, len, NULL, &ov);
    if (!ok) {
        DWORD e = GetLastError();
        if (e != ERROR_IO_PENDING) return false;
        HANDLE hs[2] = {ev, stop};
        if (WaitForMultipleObjects(2, hs, FALSE, INFINITE) != WAIT_OBJECT_0) {
            CancelIoEx(pipe, &ov);
        }
    }
    DWORD n = 0;
    if (!GetOverlappedResult(pipe, &ov, &n, TRUE)) return false;
    *out_n = n;
    return true;
}

typedef struct {
    HANDLE pipe;
    HANDLE stop;
    SOCKET sock;
    volatile LONG refs;
} pipe_bridge_t;

static void bridge_release(pipe_bridge_t *b) {
    if (InterlockedDecrement(&b->refs) == 0) {
        CloseHandle(b->pipe);
        CloseHandle(b->stop);
        closesocket(b->sock);
        free(b);
    }
}

static unsigned __stdcall pipe_to_sock_thread(void *arg) {
    pipe_bridge_t *b = (pipe_bridge_t *)arg;
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    uint8_t *buf = xmalloc(BRIDGE_BUF_SZ);
    if (ev) {
        DWORD n = 0;
        while (pipe_io(b->pipe, ev, b->stop, true, buf, BRIDGE_BUF_SZ, &n) && n > 0) {
            if (sock_write_all((vsock_t)b->sock, buf, n) != 0) break;
        }
        CloseHandle(ev);
    }
    free(buf);
    shutdown(b->sock, SD_SEND);
    SetEvent(b->stop);
    bridge_release(b);
    return 0;
}

static unsigned __stdcall sock_to_pipe_thread(void *arg) {
    pipe_bridge_t *b = (pipe_bridge_t *)arg;
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    uint8_t *buf = xmalloc(BRIDGE_BUF_SZ);
    if (ev) {
        for (;;) {
            if (WaitForSingleObject(b->stop, 0) == WAIT_OBJECT_0) break;
            vpollfd_t pfd = {b->sock, POLLIN, 0};
            int pr = WSAPoll(&pfd, 1, 250);
            if (pr == 0) continue;
            if (pr < 0) break;
            int n = recv(b->sock, (char *)buf, BRIDGE_BUF_SZ, 0);
            if (n <= 0) break;
            DWORD off = 0;
            bool ok = true;
            while (off < (DWORD)n) {
                DWORD k = 0;
                if (!pipe_io(b->pipe, ev, b->stop, false, buf + off, (DWORD)n - off, &k) || k == 0) {
                    ok = false;
                    break;
                }
                off += k;
            }
            if (!ok) break;
        }
        CloseHandle(ev);
    }
    free(buf);
    SetEvent(b->stop);
    shutdown(b->sock, SD_BOTH);
    bridge_release(b);
    return 0;
}

static bool bridge_start(HANDLE pipe, SOCKET sock) {
    HANDLE stop = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!stop) return false;
    pipe_bridge_t *b = xcalloc(1, sizeof *b);
    b->pipe = pipe;
    b->stop = stop;
    b->sock = sock;
    b->refs = 2;
    uintptr_t t1 = _beginthreadex(NULL, 65536, pipe_to_sock_thread, b, 0, NULL);
    if (!t1) {
        CloseHandle(stop);
        free(b);
        return false;
    }
    CloseHandle((HANDLE)t1);
    uintptr_t t2 = _beginthreadex(NULL, 65536, sock_to_pipe_thread, b, 0, NULL);
    if (!t2) {
        SetEvent(stop);
        bridge_release(b);
        return false;
    }
    CloseHandle((HANDLE)t2);
    return true;
}

vsock_t win_pipe_connect(const char *addr) {
    char pname[256];
    win_pipe_name(addr, pname, sizeof pname);
    wchar_t wname[256];
    if (MultiByteToWideChar(CP_UTF8, 0, pname, -1, wname, (int)ARRAY_LEN(wname)) <= 0) return VSOCK_INVALID;
    HANDLE h = INVALID_HANDLE_VALUE;
    for (int tries = 0; tries < 6; tries++) {
        h = CreateFileW(wname, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
        if (h != INVALID_HANDLE_VALUE) break;
        if (GetLastError() == ERROR_PIPE_BUSY) {
            WaitNamedPipeW(wname, 1000);
            continue;
        }
        return VSOCK_INVALID;
    }
    if (h == INVALID_HANDLE_VALUE) return VSOCK_INVALID;
    vsock_t sv[2];
    if (sock_pair(sv) != 0) {
        CloseHandle(h);
        return VSOCK_INVALID;
    }
    if (!bridge_start(h, (SOCKET)sv[1])) {
        CloseHandle(h);
        sock_close(sv[0]);
        sock_close(sv[1]);
        return VSOCK_INVALID;
    }
    return sv[0];
}

struct win_pipe_server {
    wchar_t wname[256];
    HANDLE stop;
    HANDLE thread;
    vsock_t notify;
    vsock_t poke;
    CRITICAL_SECTION cs;
    vsock_t queue[128];
    size_t qhead, qtail, qlen;
    HANDLE first_pipe;
};

static HANDLE create_pipe_inst(const wchar_t *wname, bool first, DWORD *out_err) {
    DWORD open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | (first ? FILE_FLAG_FIRST_PIPE_INSTANCE : 0);
    HANDLE h = CreateNamedPipeW(wname, open, PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES,
                                PIPE_BUF_SZ, PIPE_BUF_SZ, 0, NULL);
    if (h == INVALID_HANDLE_VALUE && out_err) *out_err = GetLastError();
    return h;
}

static unsigned __stdcall pipe_server_thread(void *arg) {
    win_pipe_server_t *srv = (win_pipe_server_t *)arg;
    HANDLE ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE cur = srv->first_pipe;
    srv->first_pipe = INVALID_HANDLE_VALUE;
    if (!ev) {
        if (cur != INVALID_HANDLE_VALUE) CloseHandle(cur);
        return 0;
    }
    for (;;) {
        OVERLAPPED ov;
        memset(&ov, 0, sizeof ov);
        ov.hEvent = ev;
        bool connected = false;
        if (ConnectNamedPipe(cur, &ov)) {
            connected = true;
        } else {
            DWORD e = GetLastError();
            if (e == ERROR_PIPE_CONNECTED) {
                connected = true;
            } else if (e == ERROR_IO_PENDING) {
                HANDLE hs[2] = {ev, srv->stop};
                if (WaitForMultipleObjects(2, hs, FALSE, INFINITE) != WAIT_OBJECT_0) {
                    CancelIoEx(cur, &ov);
                    DWORD dummy = 0;
                    GetOverlappedResult(cur, &ov, &dummy, TRUE);
                    CloseHandle(cur);
                    break;
                }
                DWORD dummy = 0;
                connected = GetOverlappedResult(cur, &ov, &dummy, TRUE) != 0;
            }
        }
        HANDLE next = INVALID_HANDLE_VALUE;
        for (;;) {
            next = create_pipe_inst(srv->wname, false, NULL);
            if (next != INVALID_HANDLE_VALUE) break;
            if (WaitForSingleObject(srv->stop, 500) == WAIT_OBJECT_0) {
                CloseHandle(cur);
                CloseHandle(ev);
                return 0;
            }
        }
        HANDLE client = cur;
        cur = next;
        if (!connected) {
            CloseHandle(client);
            continue;
        }
        vsock_t sv[2];
        if (sock_pair(sv) != 0) {
            CloseHandle(client);
            continue;
        }
        if (!bridge_start(client, (SOCKET)sv[1])) {
            CloseHandle(client);
            sock_close(sv[0]);
            sock_close(sv[1]);
            continue;
        }
        bool queued = false;
        EnterCriticalSection(&srv->cs);
        if (srv->qlen < ARRAY_LEN(srv->queue)) {
            srv->queue[srv->qtail] = sv[0];
            srv->qtail = (srv->qtail + 1) % ARRAY_LEN(srv->queue);
            srv->qlen++;
            queued = true;
        }
        LeaveCriticalSection(&srv->cs);
        if (!queued) {
            sock_close(sv[0]);
            continue;
        }
        uint8_t one = 1;
        if (sock_write(srv->poke, &one, 1) <= 0) {
            CloseHandle(cur);
            break;
        }
    }
    CloseHandle(ev);
    return 0;
}

int win_pipe_listen(const char *addr, win_pipe_server_t **out, vsock_t *notify_sock) {
    char pname[256];
    win_pipe_name(addr, pname, sizeof pname);
    win_pipe_server_t *srv = xcalloc(1, sizeof *srv);
    srv->notify = srv->poke = VSOCK_INVALID;
    srv->first_pipe = INVALID_HANDLE_VALUE;
    if (MultiByteToWideChar(CP_UTF8, 0, pname, -1, srv->wname, (int)ARRAY_LEN(srv->wname)) <= 0) {
        free(srv);
        return -1;
    }
    DWORD err = 0;
    srv->first_pipe = create_pipe_inst(srv->wname, true, &err);
    if (srv->first_pipe == INVALID_HANDLE_VALUE) {
        free(srv);
        return err == ERROR_ACCESS_DENIED ? -2 : -1;
    }
    vsock_t sv[2];
    if (sock_pair(sv) != 0) {
        CloseHandle(srv->first_pipe);
        free(srv);
        return -1;
    }
    srv->notify = sv[0];
    srv->poke = sv[1];
    srv->stop = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!srv->stop) {
        CloseHandle(srv->first_pipe);
        sock_close(srv->notify);
        sock_close(srv->poke);
        free(srv);
        return -1;
    }
    InitializeCriticalSection(&srv->cs);
    uintptr_t th = _beginthreadex(NULL, 65536, pipe_server_thread, srv, 0, NULL);
    if (!th) {
        DeleteCriticalSection(&srv->cs);
        CloseHandle(srv->stop);
        CloseHandle(srv->first_pipe);
        sock_close(srv->notify);
        sock_close(srv->poke);
        free(srv);
        return -1;
    }
    srv->thread = (HANDLE)th;
    *out = srv;
    *notify_sock = srv->notify;
    return 0;
}

vsock_t win_pipe_accept(win_pipe_server_t *srv) {
    if (!srv) return VSOCK_INVALID;
    uint8_t b;
    if (sock_read(srv->notify, &b, 1) <= 0) return VSOCK_INVALID;
    vsock_t c = VSOCK_INVALID;
    EnterCriticalSection(&srv->cs);
    if (srv->qlen > 0) {
        c = srv->queue[srv->qhead];
        srv->qhead = (srv->qhead + 1) % ARRAY_LEN(srv->queue);
        srv->qlen--;
    }
    LeaveCriticalSection(&srv->cs);
    return c;
}

void win_pipe_server_free(win_pipe_server_t *srv) {
    if (!srv) return;
    SetEvent(srv->stop);
    if (srv->thread) {
        WaitForSingleObject(srv->thread, 3000);
        CloseHandle(srv->thread);
    }
    EnterCriticalSection(&srv->cs);
    while (srv->qlen > 0) {
        sock_close(srv->queue[srv->qhead]);
        srv->qhead = (srv->qhead + 1) % ARRAY_LEN(srv->queue);
        srv->qlen--;
    }
    LeaveCriticalSection(&srv->cs);
    DeleteCriticalSection(&srv->cs);
    CloseHandle(srv->stop);
    sock_close(srv->poke);
    /* srv->notify is closed by server_free() as one of server.fds[] */
    free(srv);
}

#endif /* _WIN32 */
