//go:build !windows

package proto

import (
	"net"
	"os"
	"strings"
	"time"

	"vitals/internal/sys"
)

// DialLocal connects to a local Unix domain socket.
func DialLocal(path string, timeout time.Duration) (net.Conn, error) {
	return net.DialTimeout("unix", path, timeout)
}

// ListenLocal binds a local Unix domain socket at path and returns the
// listener and the path to remove on shutdown.
func ListenLocal(path string) (net.Listener, string, error) {
	os.Remove(path)
	if i := strings.LastIndexByte(path, '/'); i > 0 {
		sys.Mkdirp(path[:i])
	}
	l, err := net.Listen("unix", path)
	if err != nil {
		return nil, "", err
	}
	l.(*net.UnixListener).SetUnlinkOnClose(false)
	os.Chmod(path, 0o600)
	return l, path, nil
}
