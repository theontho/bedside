;;;; net.lisp: sockets and poll through libc (the C calls the Zig code makes).
;;;;
;;;; Raw file descriptors rather than sb-bsd-sockets streams, so that the
;;;; daemon, the TUI and the fleet view poll exactly the descriptors Zig
;;;; polls (poll(2), never select: descriptors above 1024 work).

(in-package :vitals)

(defconstant +af-unix+ 1)
(defconstant +af-inet+ 2)
(defconstant +af-inet6+ #+darwin 30 #+linux 10 #+win32 23)
(defconstant +sock-stream+ 1)
(defconstant +sol-socket+ #+darwin #xFFFF #+linux 1 #+win32 #xFFFF)
(defconstant +so-reuseaddr+ #+darwin 4 #+linux 2 #+win32 4)
(defconstant +so-error+ #+darwin #x1007 #+linux 4 #+win32 #x1007)
(defconstant +so-rcvtimeo+ #+darwin #x1006 #+linux 20 #+win32 #x1006)
(defconstant +so-sndtimeo+ #+darwin #x1005 #+linux 21 #+win32 #x1005)
(defconstant +pollin+ #-win32 1 #+win32 #x0100)
(defconstant +pollpri+ #-win32 2 #+win32 #x0400)
(defconstant +pollout+ #-win32 4 #+win32 #x0010)
(defconstant +pollerr+ #-win32 8 #+win32 #x0001)
(defconstant +pollhup+ #-win32 16 #+win32 #x0002)
(defconstant +pollnval+ #-win32 32 #+win32 #x0004)
(defconstant +einprogress+ #-win32 sb-posix:einprogress #+win32 10035)

#-win32
(progn
  (sb-alien:define-alien-routine ("socket" %socket) sb-alien:int
    (domain sb-alien:int) (type sb-alien:int) (protocol sb-alien:int))
  (sb-alien:define-alien-routine ("connect" %connect) sb-alien:int
    (fd sb-alien:int) (addr sb-sys:system-area-pointer) (len sb-alien:unsigned-int))
  (sb-alien:define-alien-routine ("bind" %bind) sb-alien:int
    (fd sb-alien:int) (addr sb-sys:system-area-pointer) (len sb-alien:unsigned-int))
  (sb-alien:define-alien-routine ("listen" %listen) sb-alien:int
    (fd sb-alien:int) (backlog sb-alien:int))
  (sb-alien:define-alien-routine ("accept" %accept) sb-alien:int
    (fd sb-alien:int) (addr sb-sys:system-area-pointer) (len sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("setsockopt" %setsockopt) sb-alien:int
    (fd sb-alien:int) (level sb-alien:int) (name sb-alien:int) (val sb-sys:system-area-pointer) (len sb-alien:unsigned-int))
  (sb-alien:define-alien-routine ("getsockopt" %getsockopt) sb-alien:int
    (fd sb-alien:int) (level sb-alien:int) (name sb-alien:int) (val sb-sys:system-area-pointer) (len sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("poll" %poll) sb-alien:int
    (fds sb-sys:system-area-pointer) (n sb-alien:unsigned-int) (timeout sb-alien:int))
  (sb-alien:define-alien-routine ("socketpair" %socketpair) sb-alien:int
    (domain sb-alien:int) (type sb-alien:int) (protocol sb-alien:int) (fds sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("pipe" %pipe) sb-alien:int (fds sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("getaddrinfo" %getaddrinfo) sb-alien:int
    (host sb-alien:c-string) (port sb-alien:c-string) (hints sb-sys:system-area-pointer) (res sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("freeaddrinfo" %freeaddrinfo) sb-alien:void (ai sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("shutdown" %shutdown) sb-alien:int (fd sb-alien:int) (how sb-alien:int)))

#+win32
(defun %shutdown (fd how)
  (let ((s (win-sock-handle fd)))
    (if s (win-wsa-shutdown s how) -1)))

#+win32
(defun net-sock-read (fd buf start end)
  (declare (type octets buf) (type index start end))
  (let ((s (win-sock-handle fd)))
    (unless s (zfail "Sys"))
    (let ((r (sb-sys:with-pinned-objects (buf)
               (win-wsa-recv s (sb-sys:sap+ (sb-sys:vector-sap buf) start) (- end start) 0))))
      (if (>= r 0) r (zfail "Sys")))))

#+win32
(defun net-sock-write-some (fd buf start end)
  (declare (type octets buf) (type index start end))
  (let ((s (win-sock-handle fd)))
    (unless s (return-from net-sock-write-some nil))
    (let ((r (sb-sys:with-pinned-objects (buf)
               (win-wsa-send s (sb-sys:sap+ (sb-sys:vector-sap buf) start) (- end start) 0))))
      (if (>= r 0) r nil))))

#+win32
(defun net-sock-read-nb (fd buf start len)
  "Non-blocking read on socket FD: >=0 bytes, -1 on wouldblock, -2 on error."
  (declare (type octets buf) (type fixnum start len))
  (let ((s (win-sock-handle fd)))
    (unless s (return-from net-sock-read-nb -2))
    (let ((r (sb-sys:with-pinned-objects (buf)
               (win-wsa-recv s (sb-sys:sap+ (sb-sys:vector-sap buf) start) len 0))))
      (if (>= r 0)
          r
          (let ((e (win-wsa-get-last-error)))
            (if (or (= e +win-wsaewouldblock+) (= e +win-wsaeintr+)) -1 -2))))))

#+win32
(defun net-sock-write-nb (fd buf start len)
  "Non-blocking write on socket FD: >=0 bytes, -1 on wouldblock, -2 on error."
  (declare (type octets buf) (type fixnum start len))
  (let ((s (win-sock-handle fd)))
    (unless s (return-from net-sock-write-nb -2))
    ;; Cap each Winsock send to 64 KiB so AFD.sys does not buffer an entire
    ;; multi-megabyte write past SO_SNDBUF and defeat non-blocking backpressure.
    (let* ((chunk (min len 65536))
           (r (sb-sys:with-pinned-objects (buf)
                (win-wsa-send s (sb-sys:sap+ (sb-sys:vector-sap buf) start) chunk 0))))
      (if (>= r 0)
          r
          (let ((e (win-wsa-get-last-error)))
            (if (or (= e +win-wsaewouldblock+) (= e +win-wsaeintr+)) -1 -2))))))

;;; ------------------------------------------------------------ addresses

(defun net-sockaddr-un (path)
  "A struct sockaddr_un for PATH as octets (NameTooLong when it does not fit)."
  (let ((sa (make-octets 110)))
    (when (>= (length path) (if +sys-is-macos+ 104 108)) (zfail "NameTooLong"))
    ;; macOS: sun_len u8, sun_family u8 (104 path bytes); Linux: family u16 (108)
    (if +sys-is-macos+
        (setf (aref sa 0) 106 (aref sa 1) +af-unix+)
        (setf (aref sa 0) +af-unix+ (aref sa 1) 0))
    (loop for i from 0 below (length path)
          do (setf (aref sa (+ 2 i)) (logand #xFF (char-code (char path i)))))
    (subseq sa 0 (if +sys-is-macos+ 106 110))))

(defun net-sockaddr-in (ip4 port)
  "sockaddr_in for IP4 (list of 4 bytes) and PORT."
  (let ((sa (make-octets 16)))
    (if +sys-is-macos+
        (setf (aref sa 0) 16 (aref sa 1) +af-inet+)
        (setf (aref sa 0) +af-inet+ (aref sa 1) 0))
    (setf (aref sa 2) (ldb (cl:byte 8 8) port) (aref sa 3) (ldb (cl:byte 8 0) port))
    (loop for b in ip4 for i from 4 do (setf (aref sa i) b))
    sa))

(defmacro with-octets-sap ((sap octets) &body body)
  (let ((o (gensym)))
    `(let ((,o ,octets))
       (sb-sys:with-pinned-objects (,o)
         (let ((,sap (sb-sys:vector-sap ,o))) ,@body)))))

;;; ------------------------------------------------------------ sockets

(defun net-socket (family &optional (type +sock-stream+))
  "A new socket (close-on-exec), or nil."
  #+win32
  (progn
    (win-wsa-init)
    (let ((s (win-wsa-socket family type 0)))
      (unless (= s +win-invalid-socket+)
        (win-sock-register s))))
  #-win32
  (let ((fd (%socket family type 0)))
    (when (>= fd 0)
      (ignore-errors (sb-posix:fcntl fd sb-posix:f-setfd 1))
      fd)))

(defun net-connect-raw (fd sa)
  "connect(2) with SA octets; 0 or -1 with errno."
  #+win32
  (let ((s (win-sock-handle fd)))
    (if s (with-octets-sap (p sa) (win-wsa-connect s p (length sa))) -1))
  #-win32
  (loop
    (let ((r (with-octets-sap (p sa) (%connect fd p (length sa)))))
      (unless (and (< r 0) (= (sys-errno) +eintr+)) (return r)))))

(defun net-bind (fd sa)
  #+win32
  (let ((s (win-sock-handle fd)))
    (if s (with-octets-sap (p sa) (win-wsa-bind s p (length sa))) -1))
  #-win32
  (with-octets-sap (p sa) (%bind fd p (length sa))))

(defun net-listen (fd backlog)
  #+win32
  (let ((s (win-sock-handle fd)))
    (if s (win-wsa-listen s backlog) -1))
  #-win32
  (%listen fd backlog))

(defun net-accept (fd)
  "accept(2): a new descriptor (close-on-exec) or nil."
  #+win32
  (if (win-pipe-listener-fd-p fd)
      (win-pipe-accept fd)
      (let ((s (win-sock-handle fd)))
        (when s
          (let ((cs (win-wsa-accept s (sb-sys:int-sap 0) (sb-sys:int-sap 0))))
            (unless (= cs +win-invalid-socket+)
              (win-sock-register cs))))))
  #-win32
  (loop
    (let ((r (%accept fd (sb-sys:int-sap 0) (sb-sys:int-sap 0))))
      (cond ((>= r 0)
             (ignore-errors (sb-posix:fcntl r sb-posix:f-setfd 1))
             (return r))
            ((/= (sys-errno) +eintr+) (return nil))))))

(defun net-setsockopt-int (fd level name v)
  (let ((b (make-octets 4)))
    (dotimes (i 4) (setf (aref b i) (ldb (cl:byte 8 (* 8 i)) v)))
    #+win32
    (let ((s (win-sock-handle fd)))
      (if s (with-octets-sap (p b) (win-wsa-setsockopt s level name p 4)) -1))
    #-win32
    (with-octets-sap (p b) (%setsockopt fd level name p 4))))

(defun net-setsockopt-timeval (fd name ms)
  "SO_RCVTIMEO / SO_SNDTIMEO of MS milliseconds."
  #+win32
  (net-setsockopt-int fd +sol-socket+ name ms)
  #-win32
  (let ((b (make-octets 16)) (sec (floor ms 1000)) (usec (* 1000 (mod ms 1000))))
    (dotimes (i 8) (setf (aref b i) (ldb (cl:byte 8 (* 8 i)) sec)))
    ;; struct timeval: tv_usec is 4 bytes on macOS (suseconds_t int32), 8 on Linux
    (dotimes (i 4) (setf (aref b (+ 8 i)) (ldb (cl:byte 8 (* 8 i)) usec)))
    (with-octets-sap (p b) (%setsockopt fd +sol-socket+ name p 16))))

(defun net-so-error (fd)
  "getsockopt SO_ERROR."
  (let ((b (make-octets 4)) (l (make-octets 4)))
    (setf (aref l 0) 4)
    #+win32
    (let ((s (win-sock-handle fd)))
      (unless s (return-from net-so-error -1))
      (sb-sys:with-pinned-objects (b l)
        (win-wsa-getsockopt s +sol-socket+ +so-error+ (sb-sys:vector-sap b) (sb-sys:vector-sap l))))
    #-win32
    (sb-sys:with-pinned-objects (b l)
      (%getsockopt fd +sol-socket+ +so-error+ (sb-sys:vector-sap b) (sb-sys:vector-sap l)))
    (logior (aref b 0) (ash (aref b 1) 8) (ash (aref b 2) 16) (ash (aref b 3) 24))))

(defun net-set-nonblock (fd on)
  "Set or clear O_NONBLOCK; returns the previous flags."
  #+win32
  (let ((s (win-sock-handle fd))
        (arg (make-octets 4)))
    (when s
      (win-set-u32le arg 0 (if on 1 0))
      (sb-sys:with-pinned-objects (arg)
        (win-wsa-ioctlsocket s +win-fionbio+ (sb-sys:vector-sap arg))))
    nil)
  #-win32
  (let ((fl (sb-posix:fcntl fd sb-posix:f-getfl)))
    (sb-posix:fcntl fd sb-posix:f-setfl (if on (logior fl sb-posix:o-nonblock) (logandc2 fl sb-posix:o-nonblock)))
    fl))

(defun net-socketpair ()
  "Two connected stream sockets, or nil."
  #+win32
  (multiple-value-bind (a b) (win-tcp-pair)
    (when a
      ;; Keep loopback socketpair buffers modest (64 KiB) to match POSIX socketpair backpressure.
      (let ((sz (make-octets 4)))
        (win-set-u32le sz 0 65536)
        (sb-sys:with-pinned-objects (sz)
          (win-wsa-setsockopt a +sol-socket+ #x1001 (sb-sys:vector-sap sz) 4) ; SO_SNDBUF
          (win-wsa-setsockopt a +sol-socket+ #x1002 (sb-sys:vector-sap sz) 4) ; SO_RCVBUF
          (win-wsa-setsockopt b +sol-socket+ #x1001 (sb-sys:vector-sap sz) 4)
          (win-wsa-setsockopt b +sol-socket+ #x1002 (sb-sys:vector-sap sz) 4)))
      (list (win-sock-register a) (win-sock-register b))))
  #-win32
  (let ((b (make-octets 8)))
    (when (zerop (with-octets-sap (p b) (%socketpair +af-unix+ +sock-stream+ 0 p)))
      (flet ((rd (o) (logior (aref b o) (ash (aref b (+ o 1)) 8) (ash (aref b (+ o 2)) 16) (ash (aref b (+ o 3)) 24))))
        (list (rd 0) (rd 4))))))

(defun net-pipe ()
  "A pipe (read-fd write-fd), both close-on-exec, or nil."
  #+win32 (net-socketpair)
  #-win32
  (let ((b (make-octets 8)))
    (when (zerop (with-octets-sap (p b) (%pipe p)))
      (flet ((rd (o) (logior (aref b o) (ash (aref b (+ o 1)) 8) (ash (aref b (+ o 2)) 16) (ash (aref b (+ o 3)) 24))))
        (let ((fds (list (rd 0) (rd 4))))
          (dolist (fd fds) (ignore-errors (sb-posix:fcntl fd sb-posix:f-setfd 1)))
          fds)))))

;;; ------------------------------------------------------------ poll

(defun net-poll (fds events timeout-ms)
  "poll(2) on the descriptors in the vector FDS with the matching EVENTS;
returns (values count revents-vector). A descriptor of -1 is ignored by
the kernel, as in C. EINTR counts as 0 ready (Zig retries in its loop)."
  #+win32
  (let* ((n (length fds))
         (rev (make-array n :element-type 'fixnum :initial-element 0))
         (valid 0)
         (buf (make-octets (* 16 (max n 1)))))
    (dotimes (i n)
      (let* ((fd (elt fds i))
             (ev (elt events i))
             (s (and (win-sock-p fd) (win-sock-handle fd)))
             (o (* 16 i)))
        (if s
            (progn
              (incf valid)
              (win-set-u64le buf o s)
              (setf (aref buf (+ o 8)) (ldb (cl:byte 8 0) ev)
                    (aref buf (+ o 9)) (ldb (cl:byte 8 8) ev)))
            (win-set-u64le buf o +win-invalid-socket+))))
    (when (zerop valid)
      (when (> timeout-ms 0) (sys-sleep-ms timeout-ms))
      (return-from net-poll (values 0 rev)))
    (let ((r (with-octets-sap (p buf) (win-wsa-poll p n timeout-ms))))
      (when (< r 0) (setf r 0))
      (dotimes (i n)
        (let ((o (* 16 i)))
          (setf (aref rev i) (logior (aref buf (+ o 10)) (ash (aref buf (+ o 11)) 8)))))
      (values r rev)))
  #-win32
  (let* ((n (length fds))
         (buf (make-octets (* 8 (max n 1)))))
    (dotimes (i n)
      (let ((fd (elt fds i)) (ev (elt events i)) (o (* 8 i)))
        (let ((u (ldb (cl:byte 32 0) fd)))
          (dotimes (k 4) (setf (aref buf (+ o k)) (ldb (cl:byte 8 (* 8 k)) u))))
        (setf (aref buf (+ o 4)) (ldb (cl:byte 8 0) ev) (aref buf (+ o 5)) (ldb (cl:byte 8 8) ev))))
    (let ((r (with-octets-sap (p buf) (%poll p n timeout-ms)))
          (rev (make-array n :element-type 'fixnum :initial-element 0)))
      (when (< r 0) (setf r (if (= (sys-errno) +eintr+) 0 -1)))
      (dotimes (i n)
        (setf (aref rev i) (logior (aref buf (+ (* 8 i) 6)) (ash (aref buf (+ (* 8 i) 7)) 8))))
      (values r rev))))

(defun net-poll1 (fd events timeout-ms)
  "poll one descriptor; (values count revents)."
  (multiple-value-bind (r rev) (net-poll (vector fd) (vector events) timeout-ms)
    (values r (aref rev 0))))

;;; ------------------------------------------------------------ getaddrinfo

(defstruct net-addr
  (family 0 :type fixnum)
  (sa (make-octets 0) :type octets))

(defun net-resolve (host port &key passive)
  "getaddrinfo(HOST, PORT) for stream sockets: a list of net-addr, or nil
when the name does not resolve. HOST nil means any (with PASSIVE)."
  #+win32 (win-wsa-init)
  (let ((hints (make-octets 64)) (res (make-octets 8)))
    ;; struct addrinfo: flags, family, socktype, protocol (ints), then
    ;; addrlen (socklen_t), and on macOS/Windows canonname before addr; on Linux addr first
    (setf (aref hints 8) +sock-stream+)
    (when passive (setf (aref hints 0) 1))
    (let ((rc (sb-sys:with-pinned-objects (hints res)
                (#+win32 win-wsa-getaddrinfo #-win32 %getaddrinfo
                 host port (sb-sys:vector-sap hints) (sb-sys:vector-sap res)))))
      (unless (zerop rc) (return-from net-resolve nil))
      (let* ((head (sb-sys:sap-ref-sap (sb-sys:vector-sap res) 0))
             (out '()))
        (unwind-protect
             (loop with ai = head
                   until (zerop (sb-sys:sap-int ai))
                   do (let* ((family (sb-sys:signed-sap-ref-32 ai 4))
                             (addrlen (sb-sys:sap-ref-32 ai 16))
                             (addr (sb-sys:sap-ref-sap ai (if (or +sys-is-macos+ +sys-is-windows+) 32 24)))
                             (next (sb-sys:sap-ref-sap ai 40))
                             (sa (make-octets addrlen)))
                        (dotimes (i addrlen) (setf (aref sa i) (sb-sys:sap-ref-8 addr i)))
                        (push (make-net-addr :family family :sa sa) out)
                        (setf ai next)))
          (#+win32 win-wsa-freeaddrinfo #-win32 %freeaddrinfo head))
        (nreverse out)))))

(defun net-connect-timeout (fd sa ms)
  "Non-blocking connect with a poll timeout; true when connected."
  #+win32
  (progn
    (net-set-nonblock fd t)
    (unwind-protect
         (if (zerop (net-connect-raw fd sa))
             t
             (let ((e (win-wsa-get-last-error)))
               (and (or (= e +win-wsaewouldblock+) (= e +win-wsaeinprogress+))
                    (> (net-poll1 fd +pollout+ ms) 0)
                    (zerop (net-so-error fd)))))
      (net-set-nonblock fd nil)))
  #-win32
  (let ((fl (sb-posix:fcntl fd sb-posix:f-getfl)))
    (sb-posix:fcntl fd sb-posix:f-setfl (logior fl sb-posix:o-nonblock))
    (unwind-protect
         (if (zerop (net-connect-raw fd sa))
             t
             (and (= (sys-errno) +einprogress+)
                  (> (net-poll1 fd +pollout+ ms) 0)
                  (zerop (net-so-error fd))))
      (sb-posix:fcntl fd sb-posix:f-setfl fl))))
