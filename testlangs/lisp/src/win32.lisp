;;;; win32.lisp: Win32 & Native API FFI bindings, socket fd table, Named Pipe
;;;; IPC bridge, VT console, and OS helpers for native Windows (x86_64).
;;;; Loaded only when :win32 is in *features*.

(in-package :vitals)

(eval-when (:compile-toplevel :load-toplevel :execute)
  (dolist (dll '("kernel32.dll" "ntdll.dll" "ws2_32.dll" "iphlpapi.dll" "powrprof.dll" "advapi32.dll"))
    (sb-alien:load-shared-object dll)))

;;; ------------------------------------------------------------ constants

(defconstant +win-invalid-handle+ #xFFFFFFFFFFFFFFFF)
(defconstant +win-invalid-socket+ #xFFFFFFFFFFFFFFFF)
(defconstant +win-filetime-epoch-diff+ 116444736000000000) ; 100ns ticks 1601->1970

(defconstant +win-generic-read+ #x80000000)
(defconstant +win-generic-write+ #x40000000)
(defconstant +win-file-share-read+ 1)
(defconstant +win-file-share-write+ 2)
(defconstant +win-file-share-delete+ 4)
(defconstant +win-open-existing+ 3)
(defconstant +win-create-always+ 2)
(defconstant +win-open-always+ 4)
(defconstant +win-file-flag-overlapped+ #x40000000)
(defconstant +win-file-flag-first-pipe-instance+ #x00080000)
(defconstant +win-pipe-access-duplex+ 3)
(defconstant +win-pipe-type-byte+ 0)
(defconstant +win-pipe-reject-remote-clients+ 8)
(defconstant +win-pipe-unlimited-instances+ 255)
(defconstant +win-security-sqos-present+ #x00100000)
(defconstant +win-security-identification+ #x00010000)
(defconstant +win-movefile-replace-existing+ 1)
(defconstant +win-lockfile-exclusive-lock+ 2)
(defconstant +win-lockfile-fail-immediately+ 1)

(defconstant +win-error-access-denied+ 5)
(defconstant +win-error-broken-pipe+ 109)
(defconstant +win-error-pipe-busy+ 231)
(defconstant +win-error-pipe-connected+ 535)
(defconstant +win-error-io-pending+ 997)
(defconstant +win-wait-object-0+ 0)
(defconstant +win-infinite+ #xFFFFFFFF)

(defconstant +win-std-input-handle+ #xFFFFFFF6)  ; -10 as u32
(defconstant +win-std-output-handle+ #xFFFFFFF5) ; -11 as u32
(defconstant +win-std-error-handle+ #xFFFFFFF4)  ; -12 as u32
(defconstant +win-enable-processed-input+ #x1)
(defconstant +win-enable-window-input+ #x8)
(defconstant +win-enable-extended-flags+ #x80)
(defconstant +win-enable-vt-input+ #x200)
(defconstant +win-enable-processed-output+ #x1)
(defconstant +win-enable-vt-processing+ #x4)
(defconstant +win-disable-newline-auto-return+ #x8)
(defconstant +win-cp-utf8+ 65001)

(defconstant +win-hkey-local-machine+ #x80000002)
(defconstant +win-rrf-rt-reg-sz+ 2)
(defconstant +win-drive-fixed+ 3)
(defconstant +win-ioctl-disk-performance+ #x00070020)
(defconstant +win-sys-process-info+ 5)
(defconstant +win-sys-proc-perf-info+ 8)
(defconstant +win-sys-pagefile-info+ 18)
(defconstant +win-processor-information+ 11)
(defconstant +win-status-info-length-mismatch+ #xC0000004)

(defconstant +win-fionbio+ #x8004667E)
(defconstant +win-wsaewouldblock+ 10035)
(defconstant +win-wsaeinprogress+ 10036)
(defconstant +win-wsaeintr+ 10004)
(defconstant +win-o-binary+ #x8000)

;;; ------------------------------------------------------------ alien routines

;; kernel32
(sb-alien:define-alien-routine ("GetLastError" win-get-last-error) (sb-alien:unsigned 32))
(sb-alien:define-alien-routine ("CloseHandle" win-close-handle) sb-alien:int (h (sb-alien:unsigned 64)))
(sb-alien:define-alien-routine ("GetCurrentProcessId" win-get-current-process-id) (sb-alien:unsigned 32))
(sb-alien:define-alien-routine ("GetCurrentProcess" win-get-current-process) (sb-alien:unsigned 64))
(sb-alien:define-alien-routine ("GetCurrentThread" win-get-current-thread) (sb-alien:unsigned 64))
(sb-alien:define-alien-routine ("GetTickCount64" win-get-tick-count64) (sb-alien:unsigned 64))
(sb-alien:define-alien-routine ("QueryPerformanceCounter" win-qpc) sb-alien:int (c sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("QueryPerformanceFrequency" win-qpf) sb-alien:int (f sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetSystemTimeAsFileTime" win-get-system-time-ft) sb-alien:void (ft sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetThreadTimes" win-get-thread-times) sb-alien:int
  (h (sb-alien:unsigned 64)) (c sb-sys:system-area-pointer) (e sb-sys:system-area-pointer)
  (k sb-sys:system-area-pointer) (u sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetProcessTimes" win-get-process-times) sb-alien:int
  (h (sb-alien:unsigned 64)) (c sb-sys:system-area-pointer) (e sb-sys:system-area-pointer)
  (k sb-sys:system-area-pointer) (u sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GlobalMemoryStatusEx" win-global-memory-status-ex) sb-alien:int
  (m sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("K32GetPerformanceInfo" win-k32-get-perf-info) sb-alien:int
  (p sb-sys:system-area-pointer) (cb (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("GetActiveProcessorCount" win-get-active-processor-count) (sb-alien:unsigned 32)
  (group (sb-alien:unsigned 16)))
(sb-alien:define-alien-routine ("GetComputerNameExA" win-get-computer-name-ex-a) sb-alien:int
  (kind (sb-alien:unsigned 32)) (buf sb-sys:system-area-pointer) (n sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetSystemPowerStatus" win-get-system-power-status) sb-alien:int
  (s sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetLogicalDriveStringsW" win-get-logical-drive-strings-w) (sb-alien:unsigned 32)
  (n (sb-alien:unsigned 32)) (buf sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetDriveTypeW" win-get-drive-type-w) (sb-alien:unsigned 32)
  (root sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetDiskFreeSpaceExW" win-get-disk-free-space-ex-w) sb-alien:int
  (root sb-sys:system-area-pointer) (avail sb-sys:system-area-pointer)
  (total sb-sys:system-area-pointer) (free sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetVolumeInformationW" win-get-volume-info-w) sb-alien:int
  (root sb-sys:system-area-pointer) (name sb-sys:system-area-pointer) (name-n (sb-alien:unsigned 32))
  (serial sb-sys:system-area-pointer) (max-comp sb-sys:system-area-pointer)
  (flags sb-sys:system-area-pointer) (fs sb-sys:system-area-pointer) (fs-n (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("CreateFileW" win-create-file-w) (sb-alien:unsigned 64)
  (name sb-sys:system-area-pointer) (access (sb-alien:unsigned 32)) (share (sb-alien:unsigned 32))
  (sa sb-sys:system-area-pointer) (disp (sb-alien:unsigned 32)) (flags (sb-alien:unsigned 32))
  (tmpl (sb-alien:unsigned 64)))
(sb-alien:define-alien-routine ("DeviceIoControl" win-device-io-control) sb-alien:int
  (h (sb-alien:unsigned 64)) (code (sb-alien:unsigned 32))
  (inb sb-sys:system-area-pointer) (in-n (sb-alien:unsigned 32))
  (outb sb-sys:system-area-pointer) (out-n (sb-alien:unsigned 32))
  (ret sb-sys:system-area-pointer) (ov sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("MoveFileExA" win-move-file-ex-a) sb-alien:int
  (from sb-alien:c-string) (to sb-alien:c-string) (flags (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("GetFileAttributesExA" win-get-file-attributes-ex-a) sb-alien:int
  (path sb-alien:c-string) (level (sb-alien:unsigned 32)) (info sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("LockFileEx" win-lock-file-ex) sb-alien:int
  (h (sb-alien:unsigned 64)) (flags (sb-alien:unsigned 32)) (reserved (sb-alien:unsigned 32))
  (lo (sb-alien:unsigned 32)) (hi (sb-alien:unsigned 32)) (ov sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("LoadLibraryA" win-load-library-a) sb-sys:system-area-pointer
  (path sb-alien:c-string))
(sb-alien:define-alien-routine ("GetProcAddress" win-get-proc-address) sb-sys:system-area-pointer
  (mod sb-sys:system-area-pointer) (name sb-alien:c-string))
(sb-alien:define-alien-routine ("FreeLibrary" win-free-library) sb-alien:int
  (mod sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("ReadFile" win-read-file) sb-alien:int
  (h (sb-alien:unsigned 64)) (buf sb-sys:system-area-pointer) (n (sb-alien:unsigned 32))
  (read sb-sys:system-area-pointer) (ov sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("WriteFile" win-write-file) sb-alien:int
  (h (sb-alien:unsigned 64)) (buf sb-sys:system-area-pointer) (n (sb-alien:unsigned 32))
  (written sb-sys:system-area-pointer) (ov sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("CreateNamedPipeW" win-create-named-pipe-w) (sb-alien:unsigned 64)
  (name sb-sys:system-area-pointer) (open-mode (sb-alien:unsigned 32)) (pipe-mode (sb-alien:unsigned 32))
  (max-inst (sb-alien:unsigned 32)) (out-n (sb-alien:unsigned 32)) (in-n (sb-alien:unsigned 32))
  (timeout (sb-alien:unsigned 32)) (sa sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("ConnectNamedPipe" win-connect-named-pipe) sb-alien:int
  (h (sb-alien:unsigned 64)) (ov sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("WaitNamedPipeW" win-wait-named-pipe-w) sb-alien:int
  (name sb-sys:system-area-pointer) (ms (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("GetOverlappedResult" win-get-overlapped-result) sb-alien:int
  (h (sb-alien:unsigned 64)) (ov sb-sys:system-area-pointer) (n sb-sys:system-area-pointer) (wait sb-alien:int))
(sb-alien:define-alien-routine ("CreateEventW" win-create-event-w) (sb-alien:unsigned 64)
  (sa sb-sys:system-area-pointer) (manual sb-alien:int) (initial sb-alien:int) (name sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("SetEvent" win-set-event) sb-alien:int (h (sb-alien:unsigned 64)))
(sb-alien:define-alien-routine ("WaitForSingleObject" win-wait-for-single-object) (sb-alien:unsigned 32)
  (h (sb-alien:unsigned 64)) (ms (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("WaitForMultipleObjects" win-wait-for-multiple-objects) (sb-alien:unsigned 32)
  (n (sb-alien:unsigned 32)) (hs sb-sys:system-area-pointer) (all sb-alien:int) (ms (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("CancelIoEx" win-cancel-io-ex) sb-alien:int
  (h (sb-alien:unsigned 64)) (ov sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetStdHandle" win-get-std-handle) (sb-alien:unsigned 64)
  (which (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("GetConsoleMode" win-get-console-mode) sb-alien:int
  (h (sb-alien:unsigned 64)) (mode sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("SetConsoleMode" win-set-console-mode) sb-alien:int
  (h (sb-alien:unsigned 64)) (mode (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("GetConsoleScreenBufferInfo" win-get-console-sbi) sb-alien:int
  (h (sb-alien:unsigned 64)) (info sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetConsoleOutputCP" win-get-console-output-cp) (sb-alien:unsigned 32))
(sb-alien:define-alien-routine ("SetConsoleOutputCP" win-set-console-output-cp) sb-alien:int
  (cp (sb-alien:unsigned 32)))

;; ntdll, powrprof, iphlpapi, advapi32
(sb-alien:define-alien-routine ("NtQuerySystemInformation" win-nt-query-system-info) (sb-alien:signed 32)
  (class (sb-alien:unsigned 32)) (buf sb-sys:system-area-pointer)
  (n (sb-alien:unsigned 32)) (ret sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("CallNtPowerInformation" win-call-nt-power-info) (sb-alien:signed 32)
  (level (sb-alien:unsigned 32)) (inb sb-sys:system-area-pointer) (in-n (sb-alien:unsigned 32))
  (outb sb-sys:system-area-pointer) (out-n (sb-alien:unsigned 32)))
(sb-alien:define-alien-routine ("GetIfTable2" win-get-if-table2) (sb-alien:unsigned 32)
  (table sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetIfEntry2" win-get-if-entry2) (sb-alien:unsigned 32)
  (row sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("FreeMibTable" win-free-mib-table) sb-alien:void
  (p sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("GetIpAddrTable" win-get-ip-addr-table) (sb-alien:unsigned 32)
  (table sb-sys:system-area-pointer) (size sb-sys:system-area-pointer) (order sb-alien:int))
(sb-alien:define-alien-routine ("RegGetValueW" win-reg-get-value-w) (sb-alien:signed 32)
  (key (sb-alien:unsigned 64)) (sub sb-sys:system-area-pointer) (val sb-sys:system-area-pointer)
  (flags (sb-alien:unsigned 32)) (ty sb-sys:system-area-pointer)
  (data sb-sys:system-area-pointer) (n sb-sys:system-area-pointer))

;; ws2_32
(sb-alien:define-alien-routine ("WSAStartup" win-wsa-startup) sb-alien:int
  (ver (sb-alien:unsigned 16)) (data sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("WSAGetLastError" win-wsa-get-last-error) sb-alien:int)
(sb-alien:define-alien-routine ("socket" win-wsa-socket) (sb-alien:unsigned 64)
  (af sb-alien:int) (ty sb-alien:int) (proto sb-alien:int))
(sb-alien:define-alien-routine ("connect" win-wsa-connect) sb-alien:int
  (s (sb-alien:unsigned 64)) (addr sb-sys:system-area-pointer) (len sb-alien:int))
(sb-alien:define-alien-routine ("bind" win-wsa-bind) sb-alien:int
  (s (sb-alien:unsigned 64)) (addr sb-sys:system-area-pointer) (len sb-alien:int))
(sb-alien:define-alien-routine ("listen" win-wsa-listen) sb-alien:int
  (s (sb-alien:unsigned 64)) (backlog sb-alien:int))
(sb-alien:define-alien-routine ("accept" win-wsa-accept) (sb-alien:unsigned 64)
  (s (sb-alien:unsigned 64)) (addr sb-sys:system-area-pointer) (len sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("closesocket" win-wsa-closesocket) sb-alien:int
  (s (sb-alien:unsigned 64)))
(sb-alien:define-alien-routine ("recv" win-wsa-recv) sb-alien:int
  (s (sb-alien:unsigned 64)) (buf sb-sys:system-area-pointer) (len sb-alien:int) (flags sb-alien:int))
(sb-alien:define-alien-routine ("send" win-wsa-send) sb-alien:int
  (s (sb-alien:unsigned 64)) (buf sb-sys:system-area-pointer) (len sb-alien:int) (flags sb-alien:int))
(sb-alien:define-alien-routine ("shutdown" win-wsa-shutdown) sb-alien:int
  (s (sb-alien:unsigned 64)) (how sb-alien:int))
(sb-alien:define-alien-routine ("setsockopt" win-wsa-setsockopt) sb-alien:int
  (s (sb-alien:unsigned 64)) (level sb-alien:int) (name sb-alien:int)
  (val sb-sys:system-area-pointer) (len sb-alien:int))
(sb-alien:define-alien-routine ("getsockopt" win-wsa-getsockopt) sb-alien:int
  (s (sb-alien:unsigned 64)) (level sb-alien:int) (name sb-alien:int)
  (val sb-sys:system-area-pointer) (len sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("getsockname" win-wsa-getsockname) sb-alien:int
  (s (sb-alien:unsigned 64)) (addr sb-sys:system-area-pointer) (len sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("ioctlsocket" win-wsa-ioctlsocket) sb-alien:int
  (s (sb-alien:unsigned 64)) (cmd (sb-alien:unsigned 32)) (arg sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("WSAPoll" win-wsa-poll) sb-alien:int
  (fds sb-sys:system-area-pointer) (n (sb-alien:unsigned 32)) (timeout sb-alien:int))
(sb-alien:define-alien-routine ("getaddrinfo" win-wsa-getaddrinfo) sb-alien:int
  (host sb-alien:c-string) (port sb-alien:c-string)
  (hints sb-sys:system-area-pointer) (res sb-sys:system-area-pointer))
(sb-alien:define-alien-routine ("freeaddrinfo" win-wsa-freeaddrinfo) sb-alien:void
  (ai sb-sys:system-area-pointer))

;; CRT helpers
(sb-alien:define-alien-routine ("_get_osfhandle" win-get-osfhandle) (sb-alien:unsigned 64)
  (fd sb-alien:int))
(sb-alien:define-alien-routine ("_commit" win-crt-commit) sb-alien:int
  (fd sb-alien:int))

;;; ------------------------------------------------------------ octet & UTF-16 helpers

(declaim (inline win-u16le win-u32le win-u64le win-i64le win-set-u32le win-set-u64le))

(defun win-u16le (buf off)
  (declare (type octets buf) (type fixnum off))
  (logior (aref buf off) (ash (aref buf (+ off 1)) 8)))

(defun win-u32le (buf off)
  (declare (type octets buf) (type fixnum off))
  (logior (aref buf off)
          (ash (aref buf (+ off 1)) 8)
          (ash (aref buf (+ off 2)) 16)
          (ash (aref buf (+ off 3)) 24)))

(defun win-u64le (buf off)
  (declare (type octets buf) (type fixnum off))
  (logior (win-u32le buf off) (ash (win-u32le buf (+ off 4)) 32)))

(defun win-i64le (buf off)
  (let ((u (win-u64le buf off)))
    (if (logbitp 63 u) (- u (ash 1 64)) u)))

(defun win-set-u32le (buf off v)
  (declare (type octets buf) (type fixnum off))
  (setf (aref buf off) (ldb (cl:byte 8 0) v)
        (aref buf (+ off 1)) (ldb (cl:byte 8 8) v)
        (aref buf (+ off 2)) (ldb (cl:byte 8 16) v)
        (aref buf (+ off 3)) (ldb (cl:byte 8 24) v)))

(defun win-set-u64le (buf off v)
  (win-set-u32le buf off (ldb (cl:byte 32 0) v))
  (win-set-u32le buf (+ off 4) (ldb (cl:byte 32 32) v)))

(defun win-to-wide (str)
  "Encode UTF-8 byte string STR as NUL-terminated UTF-16LE octets."
  (let* ((raw (bstr->octets str))
         (u (handler-case (sb-ext:octets-to-string raw :external-format :utf-8)
              (error () str)))
         (out (make-array (* 2 (1+ (length u))) :element-type '(unsigned-byte 8) :adjustable t :fill-pointer 0)))
    (loop for ch across u
          for cp = (char-code ch)
          do (if (< cp #x10000)
                 (progn
                   (vector-push-extend (logand cp #xFF) out)
                   (vector-push-extend (logand (ash cp -8) #xFF) out))
                 (let* ((v (- cp #x10000))
                        (hi (+ #xD800 (ash v -10)))
                        (lo (+ #xDC00 (logand v #x3FF))))
                   (vector-push-extend (logand hi #xFF) out)
                   (vector-push-extend (logand (ash hi -8) #xFF) out)
                   (vector-push-extend (logand lo #xFF) out)
                   (vector-push-extend (logand (ash lo -8) #xFF) out))))
    (vector-push-extend 0 out)
    (vector-push-extend 0 out)
    (let ((res (make-octets (length out))))
      (replace res out)
      res)))

(defun win-from-wide-units (buf off n-units)
  "Decode N-UNITS UTF-16LE code units from octets BUF at OFF (stopping at NUL) to a UTF-8 byte string."
  (let ((chars (make-array n-units :element-type 'character :adjustable t :fill-pointer 0))
        (i 0))
    (loop while (< i n-units)
          do (let ((u (win-u16le buf (+ off (* 2 i)))))
               (when (zerop u) (return))
               (cond
                 ((and (<= #xD800 u #xDBFF) (< (1+ i) n-units))
                  (let ((lo (win-u16le buf (+ off (* 2 (1+ i))))))
                    (if (<= #xDC00 lo #xDFFF)
                        (progn
                          (vector-push-extend (code-char (+ #x10000 (ash (- u #xD800) 10) (- lo #xDC00))) chars)
                          (incf i 2))
                        (progn
                          (vector-push-extend (code-char #xFFFD) chars)
                          (incf i)))))
                 (t
                  (vector-push-extend (code-char u) chars)
                  (incf i)))))
    (octets->bstr (sb-ext:string-to-octets (coerce chars 'string) :external-format :utf-8))))

(defun win-from-wide-sap (sap n-units)
  "Decode N-UNITS UTF-16LE code units from SAP (stopping at NUL) to a UTF-8 byte string."
  (if (or (zerop (sb-sys:sap-int sap)) (<= n-units 0))
      ""
      (let ((buf (make-octets (* 2 n-units))))
        (dotimes (i (* 2 n-units))
          (setf (aref buf i) (sb-sys:sap-ref-8 sap i)))
        (win-from-wide-units buf 0 n-units))))

;;; ------------------------------------------------------------ time, hostname, registry, ipv4

(defvar *win-qpf* 0)

(defun win-mono-ns ()
  (when (zerop *win-qpf*)
    (let ((fb (make-octets 8)))
      (sb-sys:with-pinned-objects (fb)
        (win-qpf (sb-sys:vector-sap fb)))
      (setf *win-qpf* (max 1 (win-i64le fb 0)))))
  (let ((cb (make-octets 8)))
    (sb-sys:with-pinned-objects (cb)
      (win-qpc (sb-sys:vector-sap cb)))
    (let* ((c (win-i64le cb 0))
           (f *win-qpf*)
           (sec (floor c f))
           (rem (mod c f)))
      (+ (* sec 1000000000) (floor (* rem 1000000000) f)))))

(defun win-now-ns ()
  (let ((ft (make-octets 8)))
    (sb-sys:with-pinned-objects (ft)
      (win-get-system-time-ft (sb-sys:vector-sap ft)))
    (* (- (win-u64le ft 0) +win-filetime-epoch-diff+) 100)))

(defun win-thread-cpu-ns ()
  (let ((c (make-octets 8)) (e (make-octets 8)) (k (make-octets 8)) (u (make-octets 8)))
    (sb-sys:with-pinned-objects (c e k u)
      (if (zerop (win-get-thread-times (win-get-current-thread)
                                       (sb-sys:vector-sap c) (sb-sys:vector-sap e)
                                       (sb-sys:vector-sap k) (sb-sys:vector-sap u)))
          0
          (* (+ (win-u64le k 0) (win-u64le u 0)) 100)))))

(defun win-process-cpu-us ()
  (let ((c (make-octets 8)) (e (make-octets 8)) (k (make-octets 8)) (u (make-octets 8)))
    (sb-sys:with-pinned-objects (c e k u)
      (if (zerop (win-get-process-times (win-get-current-process)
                                        (sb-sys:vector-sap c) (sb-sys:vector-sap e)
                                        (sb-sys:vector-sap k) (sb-sys:vector-sap u)))
          0
          (floor (+ (win-u64le k 0) (win-u64le u 0)) 10)))))

(defun win-hostname ()
  (let ((buf (make-octets 256))
        (nb (make-octets 4)))
    (win-set-u32le nb 0 255)
    (if (zerop (sb-sys:with-pinned-objects (buf nb)
                 (win-get-computer-name-ex-a 1 (sb-sys:vector-sap buf) (sb-sys:vector-sap nb))))
        "localhost"
        (let* ((len (win-u32le nb 0))
               (h (octets->bstr buf 0 len))
               (dot (position #\. h)))
          (if dot (subseq h 0 dot) h)))))

(defun win-reg-string (subkey value-name)
  "Read a REG_SZ string from HKEY_LOCAL_MACHINE\\SUBKEY\\VALUE-NAME, or nil."
  (let ((wsub (win-to-wide subkey))
        (wval (win-to-wide value-name))
        (buf (make-octets 512))
        (nb (make-octets 4)))
    (win-set-u32le nb 0 512)
    (let ((rc (sb-sys:with-pinned-objects (wsub wval buf nb)
                (win-reg-get-value-w +win-hkey-local-machine+
                                     (sb-sys:vector-sap wsub)
                                     (sb-sys:vector-sap wval)
                                     +win-rrf-rt-reg-sz+
                                     (sb-sys:int-sap 0)
                                     (sb-sys:vector-sap buf)
                                     (sb-sys:vector-sap nb)))))
      (when (zerop rc)
        (win-from-wide-units buf 0 (floor (win-u32le nb 0) 2))))))

(defun win-ipv4-list ()
  "Return ((interface-index-str . dotted-ipv4) ...) via GetIpAddrTable."
  (let ((sz (make-octets 4)))
    (win-set-u32le sz 0 0)
    (sb-sys:with-pinned-objects (sz)
      (win-get-ip-addr-table (sb-sys:int-sap 0) (sb-sys:vector-sap sz) 0))
    (let ((need (win-u32le sz 0)))
      (when (< need 4) (return-from win-ipv4-list nil))
      (let ((buf (make-octets (+ need 64))))
        (win-set-u32le sz 0 (length buf))
        (unless (zerop (sb-sys:with-pinned-objects (buf sz)
                         (win-get-ip-addr-table (sb-sys:vector-sap buf) (sb-sys:vector-sap sz) 0)))
          (return-from win-ipv4-list nil))
        (let ((n (win-u32le buf 0))
              (out '()))
          ;; MIB_IPADDRROW is 24 bytes starting at offset 4: dwAddr(0), dwIndex(4)
          (dotimes (i n)
            (let ((o (+ 4 (* i 24))))
              (when (<= (+ o 24) (length buf))
                (let ((idx (win-u32le buf (+ o 4))))
                  (push (cons (format nil "~D" idx)
                              (format nil "~D.~D.~D.~D"
                                      (aref buf o) (aref buf (+ o 1))
                                      (aref buf (+ o 2)) (aref buf (+ o 3))))
                        out)))))
          (nreverse out))))))

(defun win-flock-nb (fd)
  "Non-blocking exclusive lock on CRT file descriptor FD. Returns 0 on success, -1 on failure."
  (let ((h (win-get-osfhandle fd))
        (ov (make-octets 32)))
    (if (= h +win-invalid-handle+)
        -1
        (if (zerop (sb-sys:with-pinned-objects (ov)
                     (win-lock-file-ex h (logior +win-lockfile-exclusive-lock+ +win-lockfile-fail-immediately+)
                                       0 1 0 (sb-sys:vector-sap ov))))
            -1 0))))

;;; ------------------------------------------------------------ Winsock & socket fd table

(defvar *win-wsa-ready* nil)
(defvar *win-sock-lock* (sb-thread:make-mutex :name "win-sock-table"))
(defvar *win-sock-table* (make-hash-table :test #'eql))
(defvar *win-sock-next-fd* 100000)

(defun win-wsa-init ()
  (unless *win-wsa-ready*
    (let ((data (make-octets 512)))
      (sb-sys:with-pinned-objects (data)
        (when (zerop (win-wsa-startup #x0202 (sb-sys:vector-sap data)))
          (setf *win-wsa-ready* t)))))
  *win-wsa-ready*)

(declaim (inline win-sock-p))
(defun win-sock-p (fd)
  (and (integerp fd) (>= fd 100000)))

(defun win-sock-register (sock)
  (sb-thread:with-mutex (*win-sock-lock*)
    (let ((fd *win-sock-next-fd*))
      (incf *win-sock-next-fd*)
      (setf (gethash fd *win-sock-table*) sock)
      fd)))

(defun win-sock-handle (fd)
  (sb-thread:with-mutex (*win-sock-lock*)
    (gethash fd *win-sock-table*)))

(defun win-sock-unregister (fd)
  (sb-thread:with-mutex (*win-sock-lock*)
    (let ((sock (gethash fd *win-sock-table*)))
      (when sock
        (remhash fd *win-sock-table*)
        sock))))

(defun win-sock-close (fd)
  (let ((lst (win-pipe-unregister-listener fd)))
    (when lst
      (win-pipe-stop-listener lst)))
  (let ((sock (win-sock-unregister fd)))
    (when sock
      (win-wsa-closesocket sock)))
  nil)

(defun win-tcp-pair ()
  "Create a connected loopback TCP socket pair, returning (values sock-a sock-b) as raw SOCKET handles, or nil."
  (win-wsa-init)
  (let ((ls (win-wsa-socket 2 1 0))) ; AF_INET, SOCK_STREAM
    (when (= ls +win-invalid-socket+) (return-from win-tcp-pair nil))
    (let ((sa (make-octets 16))
          (slen (make-octets 4))
          (cs +win-invalid-socket+)
          (as +win-invalid-socket+))
      ;; 127.0.0.1:0
      (setf (aref sa 0) 2 (aref sa 1) 0
            (aref sa 4) 127 (aref sa 5) 0 (aref sa 6) 0 (aref sa 7) 1)
      (win-set-u32le slen 0 16)
      (unwind-protect
           (progn
             (unless (zerop (sb-sys:with-pinned-objects (sa) (win-wsa-bind ls (sb-sys:vector-sap sa) 16)))
               (return-from win-tcp-pair nil))
             (unless (zerop (win-wsa-listen ls 1))
               (return-from win-tcp-pair nil))
             (unless (zerop (sb-sys:with-pinned-objects (sa slen)
                              (win-wsa-getsockname ls (sb-sys:vector-sap sa) (sb-sys:vector-sap slen))))
               (return-from win-tcp-pair nil))
             (setf cs (win-wsa-socket 2 1 0))
             (when (= cs +win-invalid-socket+) (return-from win-tcp-pair nil))
             (unless (zerop (sb-sys:with-pinned-objects (sa) (win-wsa-connect cs (sb-sys:vector-sap sa) 16)))
               (win-wsa-closesocket cs)
               (setf cs +win-invalid-socket+)
               (return-from win-tcp-pair nil))
             (setf as (win-wsa-accept ls (sb-sys:int-sap 0) (sb-sys:int-sap 0)))
             (when (= as +win-invalid-socket+)
               (win-wsa-closesocket cs)
               (setf cs +win-invalid-socket+)
               (return-from win-tcp-pair nil))
             (let ((a cs) (b as))
               (setf cs +win-invalid-socket+ as +win-invalid-socket+)
               (values a b)))
        (win-wsa-closesocket ls)
        (unless (= cs +win-invalid-socket+) (win-wsa-closesocket cs))
        (unless (= as +win-invalid-socket+) (win-wsa-closesocket as))))))

;;; ------------------------------------------------------------ Named Pipe IPC bridge

(defparameter +win-pipe-prefix+ "\\\\.\\pipe\\")

(defun win-local-addr-p (addr)
  "True when ADDR is a Windows named pipe or filesystem path (not host:port)."
  (let ((n (length addr)))
    (or (and (>= n (length +win-pipe-prefix+))
             (string-equal addr +win-pipe-prefix+ :end1 (length +win-pipe-prefix+)))
        (and (> n 0) (member (char addr 0) '(#\/ #\. #\\)))
        (and (>= n 3)
             (alpha-char-p (char addr 0))
             (char= (char addr 1) #\:)
             (member (char addr 2) '(#\\ #\/))))))

(defun win-pipe-name (addr)
  "Convert a local address to a Windows named pipe name."
  (if (and (>= (length addr) (length +win-pipe-prefix+))
           (string-equal addr +win-pipe-prefix+ :end1 (length +win-pipe-prefix+)))
      addr
      (let* ((limit (min (length addr) 200))
             (san (make-string limit)))
        (dotimes (i limit)
          (let ((c (char addr i)))
            (setf (char san i) (if (member c '(#\\ #\/ #\:)) #\- c))))
        (bstr-concat +win-pipe-prefix+ "vitals-lisp-" san))))

(defun win-default-pipe-name ()
  (let ((user (or (sb-posix:getenv "USERNAME") "user")))
    (bstr-concat +win-pipe-prefix+ "vitals-lisp-" user)))

(defun win-pipe-io (pipe ev stop read-p buf len)
  "Overlapped ReadFile or WriteFile on PIPE, cancellable via STOP event. Returns bytes or nil."
  (let ((ov (make-octets 32))
        (n-out (make-octets 4))
        (hs (make-octets 16)))
    (win-set-u64le ov 24 ev)
    (win-set-u64le hs 0 ev)
    (win-set-u64le hs 8 stop)
    ;; Pin BUF and OV for the entire overlapped operation so GC cannot move them while the kernel writes.
    (sb-sys:with-pinned-objects (buf ov hs n-out)
      (let ((ok (if read-p
                    (win-read-file pipe (sb-sys:vector-sap buf) len (sb-sys:int-sap 0) (sb-sys:vector-sap ov))
                    (win-write-file pipe (sb-sys:vector-sap buf) len (sb-sys:int-sap 0) (sb-sys:vector-sap ov)))))
        (when (zerop ok)
          (let ((e (win-get-last-error)))
            (unless (= e +win-error-io-pending+)
              (return-from win-pipe-io nil))
            (let ((w (win-wait-for-multiple-objects 2 (sb-sys:vector-sap hs) 0 +win-infinite+)))
              (unless (= w +win-wait-object-0+)
                (win-cancel-io-ex pipe (sb-sys:vector-sap ov))))))
        (if (zerop (win-get-overlapped-result pipe (sb-sys:vector-sap ov) (sb-sys:vector-sap n-out) 1))
            nil
            (win-u32le n-out 0))))))

(defun win-pipe-bridge (pipe sock)
  "Bridge overlapped named pipe handle PIPE and raw Winsock handle SOCK in two threads."
  (let ((stop (win-create-event-w (sb-sys:int-sap 0) 1 0 (sb-sys:int-sap 0)))
        (ref-lock (sb-thread:make-mutex :name "pipe-bridge-ref"))
        (refs 2))
    (when (zerop stop)
      (win-close-handle pipe)
      (win-wsa-closesocket sock)
      (return-from win-pipe-bridge nil))
    (flet ((release ()
             (let ((last nil))
               (sb-thread:with-mutex (ref-lock)
                 (decf refs)
                 (when (zerop refs) (setf last t)))
               (when last
                 (win-close-handle pipe)
                 (win-wsa-closesocket sock)
                 (win-close-handle stop)))))
      ;; pipe -> socket
      (sb-thread:make-thread
       (lambda ()
         (let ((ev (win-create-event-w (sb-sys:int-sap 0) 1 0 (sb-sys:int-sap 0)))
               (buf (make-octets 32768)))
           (unwind-protect
                (when (/= ev 0)
                  (block copy
                    (loop
                      (let ((n (win-pipe-io pipe ev stop t buf (length buf))))
                        (when (or (null n) (zerop n)) (return-from copy))
                        (let ((off 0))
                          (loop while (< off n)
                                do (let ((w (sb-sys:with-pinned-objects (buf)
                                              (win-wsa-send sock (sb-sys:sap+ (sb-sys:vector-sap buf) off) (- n off) 0))))
                                     (when (<= w 0) (return-from copy))
                                     (incf off w))))))))
             (when (/= ev 0) (win-close-handle ev))
             (win-wsa-shutdown sock 1) ; SD_SEND
             (win-set-event stop)
             (release))))
       :name "pipe-in")
      ;; socket -> pipe
      (sb-thread:make-thread
       (lambda ()
         (let ((ev (win-create-event-w (sb-sys:int-sap 0) 1 0 (sb-sys:int-sap 0)))
               (buf (make-octets 32768))
               (pfd (make-octets 16)))
           (unwind-protect
                (when (/= ev 0)
                  (block copy
                    (loop
                      ;; poll socket with 1s timeout so we notice stop event
                      (win-set-u64le pfd 0 sock)
                      (setf (aref pfd 8) #x00 (aref pfd 9) #x01 ; POLLRDNORM = 0x0100
                            (aref pfd 10) 0 (aref pfd 11) 0)
                      (let ((pr (sb-sys:with-pinned-objects (pfd)
                                  (win-wsa-poll (sb-sys:vector-sap pfd) 1 1000))))
                        (cond
                          ((< pr 0) (return-from copy))
                          ((zerop pr)
                           (when (= (win-wait-for-single-object stop 0) +win-wait-object-0+)
                             (return-from copy)))
                          (t
                           (let ((n (sb-sys:with-pinned-objects (buf)
                                      (win-wsa-recv sock (sb-sys:vector-sap buf) (length buf) 0))))
                             (when (<= n 0) (return-from copy))
                             (let ((off 0))
                               (loop while (< off n)
                                     do (let* ((slice (if (zerop off) buf (subseq buf off n)))
                                               (k (win-pipe-io pipe ev stop nil slice (- n off))))
                                          (when (or (null k) (zerop k)) (return-from copy))
                                          (incf off k)))))))))))
             (when (/= ev 0) (win-close-handle ev))
             (win-set-event stop)
             (win-wsa-shutdown sock 2) ; SD_BOTH
             (release))))
       :name "pipe-out"))
    t))

(defun win-pipe-connect (addr)
  "Connect to named pipe for ADDR, bridge to a loopback TCP socket, and return its socket fd."
  (let* ((name (win-pipe-name addr))
         (wname (win-to-wide name))
         (h +win-invalid-handle+))
    (dotimes (tries 6)
      (setf h (sb-sys:with-pinned-objects (wname)
                (win-create-file-w (sb-sys:vector-sap wname)
                                   (logior +win-generic-read+ +win-generic-write+)
                                   0 (sb-sys:int-sap 0) +win-open-existing+
                                   (logior +win-file-flag-overlapped+ +win-security-sqos-present+ +win-security-identification+)
                                   0)))
      (unless (= h +win-invalid-handle+) (return))
      (if (= (win-get-last-error) +win-error-pipe-busy+)
          (sb-sys:with-pinned-objects (wname) (win-wait-named-pipe-w (sb-sys:vector-sap wname) 1000))
          (zfail "Connect")))
    (when (= h +win-invalid-handle+) (zfail "Connect"))
    (multiple-value-bind (a b) (win-tcp-pair)
      (unless a
        (win-close-handle h)
        (zfail "Connect"))
      (unless (win-pipe-bridge h b)
        (win-wsa-closesocket a)
        (zfail "Connect"))
      (win-sock-register a))))

(defstruct win-pipe-listener
  (name "" :type string)
  (notify-fd -1 :type fixnum)
  (poke-sock 0 :type integer)
  (stop-ev 0 :type integer)
  (lock (sb-thread:make-mutex :name "pipe-listener-q"))
  (queue '()))

(defvar *win-pipe-listeners-lock* (sb-thread:make-mutex :name "pipe-listeners"))
(defvar *win-pipe-listeners* (make-hash-table :test #'eql))

(defun win-pipe-listener-fd-p (fd)
  (sb-thread:with-mutex (*win-pipe-listeners-lock*)
    (not (null (gethash fd *win-pipe-listeners*)))))

(defun win-pipe-unregister-listener (fd)
  (sb-thread:with-mutex (*win-pipe-listeners-lock*)
    (let ((l (gethash fd *win-pipe-listeners*)))
      (when l (remhash fd *win-pipe-listeners*))
      l)))

(defun win-pipe-stop-listener (lst)
  (when (/= (win-pipe-listener-stop-ev lst) 0)
    (win-set-event (win-pipe-listener-stop-ev lst)))
  (when (/= (win-pipe-listener-poke-sock lst) 0)
    (win-wsa-closesocket (win-pipe-listener-poke-sock lst))
    (setf (win-pipe-listener-poke-sock lst) 0))
  nil)

(defun win-pipe-create-instance (wname first-p)
  (let ((open (logior +win-pipe-access-duplex+ +win-file-flag-overlapped+
                      (if first-p +win-file-flag-first-pipe-instance+ 0))))
    (sb-sys:with-pinned-objects (wname)
      (win-create-named-pipe-w (sb-sys:vector-sap wname) open
                               (logior +win-pipe-type-byte+ +win-pipe-reject-remote-clients+)
                               +win-pipe-unlimited-instances+ 65536 65536 0 (sb-sys:int-sap 0)))))

(defun win-pipe-listen (addr)
  "Create a named pipe listener for ADDR. Returns a pollable notify socket fd."
  (let* ((name (win-pipe-name addr))
         (wname (win-to-wide name))
         (first-h (win-pipe-create-instance wname t)))
    (when (= first-h +win-invalid-handle+)
      (if (= (win-get-last-error) +win-error-access-denied+)
          (zfail "AlreadyRunning")
          (zfail "Bind")))
    (multiple-value-bind (notify poke) (win-tcp-pair)
      (unless notify
        (win-close-handle first-h)
        (zfail "Socket"))
      (let* ((stop-ev (win-create-event-w (sb-sys:int-sap 0) 1 0 (sb-sys:int-sap 0)))
             (nfd (win-sock-register notify))
             (lst (make-win-pipe-listener :name name :notify-fd nfd :poke-sock poke :stop-ev stop-ev)))
        (sb-thread:with-mutex (*win-pipe-listeners-lock*)
          (setf (gethash nfd *win-pipe-listeners*) lst))
        (sb-thread:make-thread
         (lambda ()
           (let ((ev (win-create-event-w (sb-sys:int-sap 0) 1 0 (sb-sys:int-sap 0)))
                 (cur first-h)
                 (ov (make-octets 32))
                 (hs (make-octets 16))
                 (n-out (make-octets 4))
                 (one (make-octets 1)))
             (setf (aref one 0) 1)
             (win-set-u64le ov 24 ev)
             (win-set-u64le hs 0 ev)
             (win-set-u64le hs 8 stop-ev)
             (unwind-protect
                  (when (/= ev 0)
                    (loop
                      (fill ov 0)
                      (win-set-u64le ov 24 ev)
                      (let ((connected
                              (sb-sys:with-pinned-objects (ov hs n-out)
                                (let ((ok (win-connect-named-pipe cur (sb-sys:vector-sap ov))))
                                  (cond
                                    ((/= ok 0) t)
                                    (t (let ((e (win-get-last-error)))
                                         (cond
                                           ((= e +win-error-pipe-connected+) t)
                                           ((= e +win-error-io-pending+)
                                            (let ((w (win-wait-for-multiple-objects 2 (sb-sys:vector-sap hs) 0 +win-infinite+)))
                                              (if (/= w +win-wait-object-0+)
                                                  (progn
                                                    (win-cancel-io-ex cur (sb-sys:vector-sap ov))
                                                    (win-get-overlapped-result cur (sb-sys:vector-sap ov) (sb-sys:vector-sap n-out) 1)
                                                    :stop)
                                                  (/= 0 (win-get-overlapped-result cur (sb-sys:vector-sap ov) (sb-sys:vector-sap n-out) 1)))))
                                           (t nil)))))))))
                        (when (eq connected :stop) (return))
                        ;; create next instance before handling client
                        (let ((next (loop for h = (win-pipe-create-instance wname nil)
                                          when (/= h +win-invalid-handle+) return h
                                          when (= (win-wait-for-single-object stop-ev 1000) +win-wait-object-0+) return nil)))
                          (unless next (return))
                          (let ((client cur))
                            (setf cur next)
                            (if (not connected)
                                (win-close-handle client)
                                (multiple-value-bind (a b) (win-tcp-pair)
                                  (if (and a (win-pipe-bridge client b))
                                      (let ((cfd (win-sock-register a)))
                                        (sb-thread:with-mutex ((win-pipe-listener-lock lst))
                                          (setf (win-pipe-listener-queue lst)
                                                (nconc (win-pipe-listener-queue lst) (list cfd))))
                                        (when (<= (sb-sys:with-pinned-objects (one)
                                                    (win-wsa-send poke (sb-sys:vector-sap one) 1 0))
                                                  0)
                                          (return)))
                                      (progn
                                        (when a (win-wsa-closesocket a))
                                        (win-close-handle client))))))))))
               (when (/= cur +win-invalid-handle+) (win-close-handle cur))
               (when (/= ev 0) (win-close-handle ev))
               (when (/= stop-ev 0) (win-close-handle stop-ev)))))
         :name "pipe-listen")
        nfd))))

(defun win-pipe-accept (fd)
  "Pop the next connected client socket fd from pipe listener FD, or nil."
  (let ((lst (sb-thread:with-mutex (*win-pipe-listeners-lock*)
               (gethash fd *win-pipe-listeners*))))
    (unless lst (return-from win-pipe-accept nil))
    (let ((sock (win-sock-handle fd))
          (b (make-octets 1)))
      (unless sock (return-from win-pipe-accept nil))
      ;; drain one notify byte
      (let ((r (sb-sys:with-pinned-objects (b) (win-wsa-recv sock (sb-sys:vector-sap b) 1 0))))
        (when (<= r 0) (return-from win-pipe-accept nil)))
      (sb-thread:with-mutex ((win-pipe-listener-lock lst))
        (pop (win-pipe-listener-queue lst))))))

;;; ------------------------------------------------------------ VT console helpers

(defvar *win-saved-in-mode* nil)
(defvar *win-saved-out-mode* nil)
(defvar *win-saved-cp* nil)

(defun win-console-mode (h)
  (let ((b (make-octets 4)))
    (when (/= 0 (sb-sys:with-pinned-objects (b) (win-get-console-mode h (sb-sys:vector-sap b))))
      (win-u32le b 0))))

(defun win-console-isatty (fd)
  (let ((h (win-get-std-handle (case fd (0 +win-std-input-handle+) (1 +win-std-output-handle+) (t +win-std-error-handle+)))))
    (and (/= h 0) (/= h +win-invalid-handle+) (not (null (win-console-mode h))))))

(defun win-console-enable-vt ()
  (let* ((ho (win-get-std-handle +win-std-output-handle+))
         (m (win-console-mode ho)))
    (when m
      (win-set-console-mode ho (logior m +win-enable-processed-output+ +win-enable-vt-processing+))
      (win-set-console-output-cp +win-cp-utf8+))))

(defun win-console-enter ()
  (let* ((hi (win-get-std-handle +win-std-input-handle+))
         (ho (win-get-std-handle +win-std-output-handle+))
         (mi (win-console-mode hi))
         (mo (win-console-mode ho)))
    (when mi
      (unless *win-saved-in-mode* (setf *win-saved-in-mode* mi))
      (win-set-console-mode hi (logior +win-enable-vt-input+ +win-enable-window-input+
                                       +win-enable-processed-input+ +win-enable-extended-flags+)))
    (when mo
      (unless *win-saved-out-mode* (setf *win-saved-out-mode* mo))
      (win-set-console-mode ho (logior mo +win-enable-processed-output+ +win-enable-vt-processing+
                                       +win-disable-newline-auto-return+))
      (let ((cp (win-get-console-output-cp)))
        (when (and (/= cp +win-cp-utf8+) (null *win-saved-cp*))
          (setf *win-saved-cp* cp)
          (win-set-console-output-cp +win-cp-utf8+)))))
  nil)

(defun win-console-leave ()
  (when *win-saved-in-mode*
    (win-set-console-mode (win-get-std-handle +win-std-input-handle+) *win-saved-in-mode*)
    (setf *win-saved-in-mode* nil))
  (when *win-saved-out-mode*
    (win-set-console-mode (win-get-std-handle +win-std-output-handle+) *win-saved-out-mode*)
    (setf *win-saved-out-mode* nil))
  (when *win-saved-cp*
    (win-set-console-output-cp *win-saved-cp*)
    (setf *win-saved-cp* nil))
  nil)

(defun win-console-size ()
  (let ((ho (win-get-std-handle +win-std-output-handle+))
        (info (make-octets 24)))
    (if (/= 0 (sb-sys:with-pinned-objects (info) (win-get-console-sbi ho (sb-sys:vector-sap info))))
        (flet ((i16 (o) (let ((u (win-u16le info o))) (if (>= u #x8000) (- u #x10000) u))))
          (let ((w (1+ (- (i16 14) (i16 10))))
                (h (1+ (- (i16 16) (i16 12)))))
            (if (and (> w 0) (> h 0)) (values w h) (values 80 24))))
        (values 80 24))))

;;; ------------------------------------------------------------ SystemProcessInformation scan

(defstruct win-proc-info
  (pid 0 :type u32)
  (ppid 0 :type u32)
  (name "" :type string)
  (start 0 :type u64)
  (cpu-ns 0 :type u64)
  (mem 0 :type u64)
  (rd 0 :type u64)
  (wr 0 :type u64)
  (threads 0 :type u32)
  (handles 0 :type u32)
  (state #\S :type character)
  (runnable 0 :type u32))

(defun win-scan-procs (buf-cell fn)
  "Call FN with a WIN-PROC-INFO for each running Windows process.
BUF-CELL is a cons (buf) whose car is reused across calls. Returns T on success."
  (let ((buf (car buf-cell)))
    (when (or (null buf) (< (length buf) 262144))
      (setf buf (make-octets 524288) (car buf-cell) buf))
    (let ((ret (make-octets 4)) (ok nil))
      (dotimes (tries 5)
        (let ((st (sb-sys:with-pinned-objects (buf ret)
                    (win-nt-query-system-info +win-sys-process-info+
                                              (sb-sys:vector-sap buf)
                                              (length buf)
                                              (sb-sys:vector-sap ret)))))
          (cond
            ((zerop st) (setf ok t) (return))
            ((= (ldb (cl:byte 32 0) st) +win-status-info-length-mismatch+)
             (let* ((need (win-u32le ret 0))
                    (new-len (max (+ need (floor need 4)) (* 2 (length buf)))))
               (setf buf (make-octets new-len) (car buf-cell) buf)))
            (t (return)))))
      (unless ok (return-from win-scan-procs nil))
      (let ((total (length buf))
            (off 0))
        (loop
          (when (> (+ off 256) total) (return))
          (let ((next-off (win-u32le buf off))
                (nthreads (win-u32le buf (+ off 4)))
                (pid (ldb (cl:byte 32 0) (win-u64le buf (+ off 80)))))
            (when (/= pid 0)
              (let* ((img-len (win-u16le buf (+ off 56)))
                     (img-ptr (win-u64le buf (+ off 64)))
                     (name (if (and (> img-len 0) (/= img-ptr 0))
                               (win-from-wide-sap (sb-sys:int-sap img-ptr) (floor img-len 2))
                               ""))
                     (state #\S)
                     (runnable 0)
                     (t0 (+ off 256)))
                (when (and (> nthreads 0) (<= (+ t0 (* nthreads 80)) total))
                  (let ((suspended 0))
                    (dotimes (k nthreads)
                      (let* ((to (+ t0 (* k 80)))
                             (tst (win-u32le buf (+ to 68)))
                             (wrsn (win-u32le buf (+ to 72))))
                        (cond
                          ((member tst '(1 2 7))
                           (setf state #\R)
                           (incf runnable))
                          ((and (= tst 5) (= wrsn 5))
                           (incf suspended)))))
                    (when (and (char/= state #\R) (= suspended nthreads))
                      (setf state #\T))))
                (funcall fn
                         (make-win-proc-info
                          :pid pid
                          :ppid (ldb (cl:byte 32 0) (win-u64le buf (+ off 88)))
                          :name name
                          :start (u64 (win-u64le buf (+ off 32)))
                          :cpu-ns (u64 (* (+ (win-u64le buf (+ off 40)) (win-u64le buf (+ off 48))) 100))
                          :mem (u64 (max 0 (win-i64le buf (+ off 8))))
                          :rd (u64 (max 0 (win-i64le buf (+ off 232))))
                          :wr (u64 (max 0 (win-i64le buf (+ off 240))))
                          :threads nthreads
                          :handles (win-u32le buf (+ off 96))
                          :state state
                          :runnable runnable))))
            (when (zerop next-off) (return))
            (incf off next-off)))
        (when (> (length buf) (ash 32 20))
          (setf (car buf-cell) (make-octets 524288)))
        t))))
