;;;; Tests for Windows collector, Win32 helpers, named-pipe IPC, and Windows process scan.

(in-package :vitals)

#+win32
(deftest collect-windows-sanitize-net-name-basic ()
  (check= "ethernet" (collect-windows-sanitize-net-name "Ethernet"))
  (check= "wi-fi" (collect-windows-sanitize-net-name "Wi-Fi"))
  (check= "vethernet-wsl" (collect-windows-sanitize-net-name "vEthernet (WSL)")))

#+win32
(deftest win-pipe-name-normalization ()
  (check= "\\\\.\\pipe\\my-vitals" (win-pipe-name "\\\\.\\pipe\\my-vitals"))
  (check (starts-with (win-pipe-name "C:\\temp\\vitals.sock") "\\\\.\\pipe\\vitals-"))
  (check (starts-with (win-pipe-name "/tmp/vitals.sock") "\\\\.\\pipe\\vitals-"))
  (check (win-local-addr-p "\\\\.\\pipe\\vitals"))
  (check (win-local-addr-p "C:\\temp\\vitals.sock"))
  (check (not (win-local-addr-p "127.0.0.1:9000"))))

#+win32
(deftest win-pipe-ipc-roundtrip ()
  (let* ((addr (zfmt "\\\\.\\pipe\\vitals-lisp-test-{d}-{d}" (sb-posix:getpid) (mod (sys-mono-ns) 1000000)))
         (lfd (win-pipe-listen addr))
         (cfd nil)
         (sfd nil))
    (check (and lfd (win-pipe-listener-fd-p lfd)))
    (unwind-protect
         (progn
           (let ((th (sys-spawn-thread
                      (lambda ()
                        (setf cfd (zcatch (win-pipe-connect addr) nil)))
                      "test-pipe-client")))
             ;; Wait up to 2s for listener poll to become readable
             (multiple-value-bind (rc rev) (net-poll1 lfd +pollin+ 2000)
               (check (> rc 0))
               (check (/= 0 (logand rev +pollin+)))
               (setf sfd (win-pipe-accept lfd))
               (check (and sfd (>= sfd 0))))
             (sb-thread:join-thread th))
           (check (and cfd (>= cfd 0)))
           ;; Client -> Server
           (sys-write-all cfd "hello-pipe")
           (let ((buf (make-octets 64)))
             (let ((n (sys-read sfd buf)))
               (check= "hello-pipe" (octets->bstr buf 0 n))))
           ;; Server -> Client
           (sys-write-all sfd "pong-pipe")
           (let ((buf (make-octets 64)))
             (let ((n (sys-read cfd buf)))
               (check= "pong-pipe" (octets->bstr buf 0 n)))))
      (when cfd (sys-close cfd))
      (when sfd (sys-close sfd))
      (when lfd (sys-close lfd)))))

#+win32
(deftest collect-windows-live-samples ()
  (let* ((reg (make-series-registry))
         (s (make-series-sample))
         (col (collect-collector-init reg)))
    (unwind-protect
         (progn
           (series-sample-reset s (series-registry-count reg) (sys-now))
           (collect-collector-sample col s)
           (sys-sleep-ms 120)
           (series-sample-reset s (series-registry-count reg) (sys-now))
           (collect-collector-sample col s)
           (check (series-registry-find reg "cpu"))
           (check (series-registry-find reg "mem.used"))
           (check (series-registry-find reg "mem.total"))
           (let ((mem-tot-id (series-registry-find reg "mem.total")))
             (check (> (series-sample-get s mem-tot-id) 0)))
           (let ((info (make-codec-buf)))
             (collect-collector-info col info)
             (let ((txt (octets->bstr (codec-buf-items info))))
               (check (search "os=windows" txt))
               (check (search "cores=" txt)))))
      (collect-collector-deinit col))))

#+win32
(deftest procs-windows-live-scan ()
  (let ((sc (procs-scanner-init)))
    (unwind-protect
         (let ((now (sys-mono-ns)))
           (procs-scanner-scan sc now nil)
           (sys-sleep-ms 50)
           (procs-scanner-scan sc (sys-mono-ns) 5.0d0)
           (check (> (length (procs-scanner-list sc)) 0)))
      (procs-scanner-deinit sc))))
