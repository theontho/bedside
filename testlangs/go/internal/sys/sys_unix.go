//go:build !windows

package sys

import (
	"io/fs"
	"os"
	"slices"
	"syscall"
)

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

// LockFile takes a non-blocking exclusive lock on f.
func LockFile(f *os.File) error {
	return syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
}
