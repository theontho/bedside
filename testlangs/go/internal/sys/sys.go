package sys

import (
	"bufio"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"sort"
	"strconv"
	"strings"
	"syscall"
	"time"
)

const (
	IsLinux = runtime.GOOS == "linux"
	IsMacOS = runtime.GOOS == "darwin"
)

// Now is the current Unix time in seconds.
func Now() int64 { return time.Now().Unix() }

var monoBase = time.Now()

// MonoNs is a monotonic clock in nanoseconds (never 0 after start).
func MonoNs() uint64 { return uint64(time.Since(monoBase).Nanoseconds()) + 1 }

// Hostname without the domain part ("localhost" when unknown).
func Hostname() string {
	h, err := os.Hostname()
	if err != nil || h == "" {
		return "localhost"
	}
	if i := strings.IndexByte(h, '.'); i >= 0 {
		h = h[:i]
	}
	return h
}

// Getenv returns the variable and whether it is set (Zig's getenv, which
// treats an empty value as set).
func Getenv(name string) (string, bool) { return os.LookupEnv(name) }

// Mkdirp creates path and its parents with mode 0700.
func Mkdirp(path string) error { return os.MkdirAll(path, 0o700) }

// FsyncDir fsyncs a directory so a rename in it is durable.
func FsyncDir(dir string) {
	f, err := os.Open(dir)
	if err != nil {
		return
	}
	_ = f.Sync()
	_ = f.Close()
}

// WriteAtomic writes dir/name via dir/.tmp-name, fsync, rename, fsync dir.
func WriteAtomic(dir, name string, data []byte) error {
	tmp := dir + "/.tmp-" + name
	final := dir + "/" + name
	f, err := os.OpenFile(tmp, os.O_WRONLY|os.O_CREATE|os.O_TRUNC, 0o600)
	if err != nil {
		return err
	}
	if _, err = f.Write(data); err == nil {
		err = f.Sync()
	}
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	if err != nil {
		_ = os.Remove(tmp)
		return err
	}
	if err := os.Rename(tmp, final); err != nil {
		_ = os.Remove(tmp)
		return err
	}
	FsyncDir(dir)
	return nil
}

// OpenRead opens path read-only like os.Open, but without offering the file
// to Go's network poller. os.Open on Linux makes four or five more system
// calls per file for that (fcntl O_NONBLOCK on, an epoll_ctl that fails for
// /proc and regular files, fcntl O_NONBLOCK off; for sysfs and cgroup files
// the epoll_ctl succeeds and Close adds another); os.NewFile makes one fcntl.
// For the daemon, which opens dozens of /proc, /sys and cgroup files a
// second, those were about half of its system calls.
func OpenRead(path string) (*os.File, error) {
	for {
		fd, err := syscall.Open(path, syscall.O_RDONLY|syscall.O_CLOEXEC, 0)
		if err == syscall.EINTR {
			continue
		}
		if err != nil {
			return nil, &fs.PathError{Op: "open", Path: path, Err: err}
		}
		return os.NewFile(uintptr(fd), path), nil
	}
}

func openRaw(path string) (int, bool) {
	for {
		fd, err := syscall.Open(path, syscall.O_RDONLY|syscall.O_CLOEXEC, 0)
		if err == syscall.EINTR {
			continue
		}
		return fd, err == nil
	}
}

// ReadOnce opens path, makes one read into buf and closes it, with plain
// system calls (no *os.File). The result aliases buf.
func ReadOnce(path string, buf []byte) ([]byte, bool) {
	fd, ok := openRaw(path)
	if !ok {
		return nil, false
	}
	defer syscall.Close(fd)
	for {
		k, err := syscall.Read(fd, buf)
		if err == syscall.EINTR {
			continue
		}
		if err != nil {
			return nil, false
		}
		return buf[:k], true
	}
}

// ReadInto reads path from the start into buf until buf is full or EOF, with
// plain system calls (no *os.File). The result aliases buf.
func ReadInto(path string, buf []byte) ([]byte, bool) {
	fd, ok := openRaw(path)
	if !ok {
		return nil, false
	}
	defer syscall.Close(fd)
	n := 0
	for n < len(buf) {
		k, err := syscall.Read(fd, buf[n:])
		if err == syscall.EINTR {
			continue
		}
		if err != nil {
			return nil, false
		}
		if k == 0 {
			break
		}
		n += k
	}
	return buf[:n], true
}

// ReadFile is os.ReadFile through OpenRead.
func ReadFile(path string) ([]byte, error) {
	f, err := OpenRead(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	var buf []byte
	chunk := make([]byte, 4096)
	for {
		n, err := f.Read(chunk)
		buf = append(buf, chunk[:n]...)
		if err != nil {
			if errors.Is(err, io.EOF) {
				return buf, nil
			}
			return nil, err
		}
	}
}

// ErrTooBig is returned by ReadFileMax for files above the limit.
var ErrTooBig = errors.New("Sys")

// ReadFileMax reads a whole file, failing when it exceeds max bytes. Plain
// system calls (no *os.File, no fstat), read straight into a buffer that
// grows geometrically, as Zig's readFileAlloc.
func ReadFileMax(path string, max int64) ([]byte, error) {
	fd, err := openFd(path)
	if err != nil {
		return nil, err
	}
	defer syscall.Close(fd)
	buf := make([]byte, 0, 65536)
	for {
		if cap(buf)-len(buf) < 65536 {
			buf = slices.Grow(buf, 65536)
		}
		n, err := syscall.Read(fd, buf[len(buf):cap(buf)])
		if err == syscall.EINTR {
			continue
		}
		if n <= 0 || err != nil {
			break
		}
		buf = buf[:len(buf)+n]
		if int64(len(buf)) > max {
			return nil, ErrTooBig
		}
	}
	return buf, nil
}

// openFd opens path read-only with a plain system call; errors are
// *fs.PathError like os.Open's.
func openFd(path string) (int, error) {
	for {
		fd, err := syscall.Open(path, syscall.O_RDONLY|syscall.O_CLOEXEC, 0)
		if err == syscall.EINTR {
			continue
		}
		if err != nil {
			return -1, &fs.PathError{Op: "open", Path: path, Err: err}
		}
		return fd, nil
	}
}

// ReadSmall reads a small file (sysfs attribute) and trims whitespace.
func ReadSmall(path string) (string, bool) {
	b, err := ReadFile(path)
	if err != nil {
		return "", false
	}
	return strings.Trim(string(b), " \t\r\n"), true
}

// Exists reports whether path exists (access(F_OK), as Zig's sys.exists).
func Exists(path string) bool {
	for {
		err := syscall.Access(path, 0)
		if err == syscall.EINTR {
			continue
		}
		return err == nil
	}
}

// FileSize of path, or -1.
func FileSize(path string) int64 {
	st, err := os.Stat(path)
	if err != nil {
		return -1
	}
	return st.Size()
}

// MtimeNs of path, or false.
func MtimeNs(path string) (int64, bool) {
	st, err := os.Stat(path)
	if err != nil {
		return 0, false
	}
	return st.ModTime().UnixNano(), true
}

// ListDir returns entry names of dir in directory order (nil when missing).
func ListDir(dir string) []string {
	f, err := OpenRead(dir)
	if err != nil {
		return nil
	}
	defer f.Close()
	names, _ := f.Readdirnames(-1)
	return names
}

// ListDirSorted is ListDir sorted by name.
func ListDirSorted(dir string) []string {
	n := ListDir(dir)
	sort.Strings(n)
	return n
}

// IsNotExist reports a missing file.
func IsNotExist(err error) bool { return errors.Is(err, fs.ErrNotExist) }

// Out is a buffered stdout writer for CLI output.
type Out struct{ w *bufio.Writer }

func NewOut() *Out { return &Out{w: bufio.NewWriterSize(os.Stdout, 65536)} }

func (o *Out) Write(s string)      { o.w.WriteString(s) }
func (o *Out) WriteBytes(b []byte) { o.w.Write(b) }

// ZF writes ZF(v, prec) straight into the buffer.
func (o *Out) ZF(v float64, prec int)         { o.w.Write(AppendZF(o.w.AvailableBuffer(), v, prec)) }
func (o *Out) Printf(format string, a ...any) { fmt.Fprintf(o.w, format, a...) }
func (o *Out) Flush()                         { o.w.Flush() }
func Eprintf(format string, a ...any)         { fmt.Fprintf(os.Stderr, format, a...) }
func Itoa(v int64) string                     { return strconv.FormatInt(v, 10) }
func Utoa(v uint64) string                    { return strconv.FormatUint(v, 10) }
func Join(dir, name string) string            { return filepath.Join(dir, name) }

// ParseDuration parses 30s, 15m, 12h, 7d, 2w, 3mo, 1y (a bare number is
// seconds) into seconds.
func ParseDuration(s string) (int64, bool) {
	if s == "" {
		return 0, false
	}
	i := 0
	for i < len(s) && s[i] >= '0' && s[i] <= '9' {
		i++
	}
	if i == 0 {
		return 0, false
	}
	n, err := strconv.ParseInt(s[:i], 10, 64)
	if err != nil {
		return 0, false
	}
	var mult int64
	switch s[i:] {
	case "", "s":
		mult = 1
	case "m", "min":
		mult = 60
	case "h":
		mult = 3600
	case "d":
		mult = 86400
	case "w":
		mult = 7 * 86400
	case "mo":
		mult = 30 * 86400
	case "y":
		mult = 365 * 86400
	default:
		return 0, false
	}
	if n > (1<<63-1)/mult {
		return 0, false // overflow, as Zig's std.math.mul
	}
	return n * mult, true
}

// LocalTm is the broken-down local time of t.
// Times come from other hosts or disk, so they are clamped to the years
// 0..9999 (as Zig does) to keep printed dates sane.
func LocalTm(t int64) time.Time {
	t = min(max(t, -62_167_219_200+86400), 253_402_300_799-86400)
	return time.Unix(t, 0).In(time.Local)
}

// SaneTime bounds times from disk or the network (±2^62 s).
const SaneTime = int64(1) << 62

// FmtLocal formats "2026-12-06 14:05" in local time.
func FmtLocal(t int64) string {
	tm := LocalTm(t)
	return fmt.Sprintf("%04d-%02d-%02d %02d:%02d", tm.Year(), int(tm.Month()), tm.Day(), tm.Hour(), tm.Minute())
}

func atoiStrict(s string) (int, bool) {
	// Zig's parseInt: optional sign, digits only
	if s == "" {
		return 0, false
	}
	v, err := strconv.ParseInt(s, 10, 32)
	if err != nil {
		return 0, false
	}
	return int(v), true
}

// ParseTime parses an absolute or relative time: a duration back from now,
// epoch seconds, "YYYY-MM-DD" or "YYYY-MM-DD[T ]HH:MM[:SS]" (local time).
func ParseTime(s string, now int64) (int64, bool) {
	if d, ok := ParseDuration(s); ok {
		if !strings.ContainsAny(s, "smhdwy") && d > 1_000_000_000 {
			return d, true
		}
		return now - d, true
	}
	if len(s) < 10 || s[4] != '-' || s[7] != '-' {
		return 0, false
	}
	y, ok1 := atoiStrict(s[0:4])
	mo, ok2 := atoiStrict(s[5:7])
	d, ok3 := atoiStrict(s[8:10])
	if !ok1 || !ok2 || !ok3 {
		return 0, false
	}
	h, mi, sec := 0, 0, 0
	if len(s) >= 16 && (s[10] == 'T' || s[10] == ' ') {
		var ok bool
		if h, ok = atoiStrict(s[11:13]); !ok {
			return 0, false
		}
		if mi, ok = atoiStrict(s[14:16]); !ok {
			return 0, false
		}
		if len(s) >= 19 {
			if v, ok := atoiStrict(s[17:19]); ok {
				sec = v
			}
		}
	}
	return time.Date(y, time.Month(mo), d, h, mi, sec, 0, time.Local).Unix(), true
}

// IPv4Of returns the first IPv4 address of interface name.
func IPv4Of(name string) (string, bool) {
	ifc, err := net.InterfaceByName(name)
	if err != nil {
		return "", false
	}
	addrs, err := ifc.Addrs()
	if err != nil {
		return "", false
	}
	for _, a := range addrs {
		if ipn, ok := a.(*net.IPNet); ok {
			if v4 := ipn.IP.To4(); v4 != nil {
				return v4.String(), true
			}
		}
	}
	return "", false
}

// IsLocalAddr reports whether addr ("host:port" or "host") names this
// machine: localhost, 127.x, or an IPv4 address of one of its interfaces.
func IsLocalAddr(addr string) bool {
	host := addr
	if i := strings.LastIndexByte(addr, ':'); i >= 0 {
		host = addr[:i]
	}
	if host == "localhost" || strings.HasPrefix(host, "127.") {
		return true
	}
	addrs, err := net.InterfaceAddrs()
	if err != nil {
		return false
	}
	for _, a := range addrs {
		if ipn, ok := a.(*net.IPNet); ok {
			if v4 := ipn.IP.To4(); v4 != nil && v4.String() == host {
				return true
			}
		}
	}
	return false
}

// Utf8Prefix is the longest prefix of s of at most max bytes that does not
// end inside a UTF-8 sequence (Zig sys.utf8Prefix).
func Utf8Prefix(s string, max int) string {
	if len(s) <= max {
		return s
	}
	n := max
	for n > 0 && s[n]&0xC0 == 0x80 {
		n--
	}
	return s[:n]
}

// FmtCut is Zig sys.fmtCut for a buffer of n bytes: s when it fits, else
// its first n-3 bytes (on a character boundary) and "…".
func FmtCut(s string, n int) string {
	if len(s) <= n {
		return s
	}
	if n < 3 {
		return Utf8Prefix(s[:n], n-1)
	}
	return Utf8Prefix(s[:n], n-3) + "…"
}
