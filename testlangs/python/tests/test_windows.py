"""Native Windows port tests: Win32 ctypes collector, Named Pipe IPC, procs, locking."""
from __future__ import annotations

import ctypes
import os
import sys
import tempfile
import time
import unittest

from vitals_py import daemon, procs, proto, util
from vitals_py.codec import MISSING
from vitals_py.series import Registry, Sample


@unittest.skipUnless(util.IS_WINDOWS, "Windows-only tests")
class WindowsPortTest(unittest.TestCase):
    def test_ffi_struct_sizes(self) -> None:
        from vitals_py.collect import windows as w
        if ctypes.sizeof(ctypes.c_void_p) == 8:
            self.assertEqual(ctypes.sizeof(w.SYSTEM_PROCESS_INFORMATION), 256)
            self.assertEqual(ctypes.sizeof(w.SYSTEM_THREAD_INFORMATION), 80)
            self.assertEqual(ctypes.sizeof(w.MIB_IF_ROW2), 1352)
            self.assertEqual(ctypes.sizeof(w.DISK_PERFORMANCE), 88)

    def test_net_name_and_damp(self) -> None:
        from vitals_py.collect import windows as w
        self.assertEqual(w.net_name("Ethernet 2"), "ethernet-2")
        self.assertEqual(w.net_name("Wi-Fi"), "wi-fi")
        self.assertEqual(w.net_name("vEthernet (WSL (Hyper-V firewall))"), "vethernet-wsl-hyper-v-firewall")
        load = [0.0, 0.0, 0.0]
        for _ in range(60):
            w.damp(load, 4.0, 1.0)
        import math
        self.assertAlmostEqual(load[0], 4.0 * (1.0 - math.exp(-1.0)), places=6)
        self.assertGreater(load[0], load[1])
        self.assertGreater(load[1], load[2])

    def test_collector_samples_twice(self) -> None:
        from vitals_py.collect import Collector
        reg = Registry()
        col = Collector(reg)
        try:
            s = Sample()
            for i in range(2):
                s.reset(reg.count(), util.now())
                col.sample(s)
                if i == 0:
                    time.sleep(0.15)
            def get(name: str) -> int | None:
                idx = reg.find(name)
                if idx is None:
                    return None
                v = s.get(idx)
                return None if v == MISSING else v

            self.assertIsNotNone(get("cpu"))
            mt = get("mem.total")
            self.assertIsNotNone(mt)
            self.assertGreater(mt or 0, 0)
            self.assertIsNotNone(get("load1"))
            info = bytearray()
            col.info(info)
            text = info.decode("utf-8", "replace")
            self.assertIn("os=windows\n", text)
            self.assertIn("cores=", text)
            self.assertIn("fs.", text)
        finally:
            col.close()

    def test_named_pipe_ipc_and_already_running(self) -> None:
        from vitals_py import win_ipc
        pipe = rf"\\.\pipe\vitals-py-test-{os.getpid()}-{int(time.time() * 1000)}"
        srv = daemon.Server()
        try:
            srv.listen_unix(pipe)
            with self.assertRaises(daemon.AlreadyRunning):
                srv2 = daemon.Server()
                srv2.listen_unix(pipe)
            cli = proto.connect(pipe, timeout_ms=2000)
            try:
                cli.sendall(b"ping")
                # Wait for bridge to accept on loopback
                deadline = time.monotonic() + 2.0
                accepted = None
                while time.monotonic() < deadline and accepted is None:
                    try:
                        accepted, _ = srv.listeners[0][0].accept()
                    except BlockingIOError:
                        time.sleep(0.01)
                self.assertIsNotNone(accepted)
                assert accepted is not None
                try:
                    accepted.settimeout(2.0)
                    self.assertEqual(accepted.recv(4), b"ping")
                    accepted.sendall(b"pong")
                    cli.settimeout(2.0)
                    self.assertEqual(cli.recv(4), b"pong")
                finally:
                    accepted.close()
            finally:
                cli.close()
        finally:
            srv.close()

    def test_procs_scanner_windows(self) -> None:
        sc = procs.Scanner()
        try:
            self.assertEqual(sc.keys_text(), "cpu,mem,disk")
            t0 = util.mono_ns()
            sc.scan(t0, None)
            self.assertGreater(len(sc.list), 5)
            time.sleep(0.05)
            sc.scan(util.mono_ns(), None)
            out = bytearray()
            sc.write(out, procs.MEM, 5, args=True)
            txt = out.decode("utf-8", "replace")
            self.assertIn("keys=cpu,mem,disk\n", txt)
            self.assertIn("procs=", txt)
        finally:
            sc.close()

    def test_file_lock_and_write_atomic(self) -> None:
        d = tempfile.mkdtemp(prefix="vt-win-")
        try:
            lock_path = os.path.join(d, "lock")
            fd1 = os.open(lock_path, os.O_RDWR | os.O_CREAT | util.O_BINARY, 0o600)
            fd2 = os.open(lock_path, os.O_RDWR | os.O_CREAT | util.O_BINARY, 0o600)
            try:
                util.file_lock_nb(fd1)
                with self.assertRaises(OSError):
                    util.file_lock_nb(fd2)
            finally:
                os.close(fd1)
                os.close(fd2)

            util.write_atomic(d, "f.bin", b"first")
            self.assertEqual(util.read_file(os.path.join(d, "f.bin")), b"first")
            util.write_atomic(d, "f.bin", b"second")
            self.assertEqual(util.read_file(os.path.join(d, "f.bin")), b"second")
        finally:
            for name in os.listdir(d):
                os.unlink(os.path.join(d, name))
            os.rmdir(d)


if __name__ == "__main__":
    unittest.main()
