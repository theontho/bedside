;;;; darwin.lisp: macOS FFI (port of zig/src/darwin.zig).
;;;;
;;;; Mach host statistics, sysctl, libproc, notify, CoreFoundation and IOKit
;;;; (linked: loaded with load-shared-object, which SBCL reopens at start-up),
;;;; plus private IOReport / IOHIDEventSystem / SystemConfiguration symbols
;;;; that are resolved with dlopen/dlsym at run time (the SDK ships no stubs
;;;; for them).
;;;;
;;;; Pointers (CF objects, buffers, function addresses) are plain integers
;;;; ((unsigned-byte 64), 0 = NULL): no SAP or alien-value boxing on the
;;;; sampling path. Note that CF tagged pointers can have the top bit set,
;;;; so they are not always fixnums; hot callers keep them in typed locals.
;;;; Routines are declared inline so calls from (speed 3) code do not cons.
;;;;
;;;; Struct layouts (arm64 macOS, checked against the SDK headers with a C
;;;; program, offsetof/sizeof): SMCKeyData_t 80 bytes (key 0, vers 4,
;;;; plimit 12, info_size 28, info_type 32, info_attr 36, result 40, status
;;;; 41, data8 42, data32 44, bytes 48); proc_bsdshortinfo 64 (comm 16,
;;;; uid 36); rusage_info_v6: u64 fields from offset 16 (f[7] phys_footprint
;;;; at 72, f[8] start 80, f[16]/f[17] diskio 144/152, f[31] billed_energy
;;;; 264, f[40] energy_nj 336); vm_statistics64 (free 0, active 4, inactive
;;;; 8, wire 12, pageins 32, purgeable 88, speculative 92, swapins 112,
;;;; swapouts 120, compressor 128, throttled 132, external 136, internal
;;;; 140); xsw_usage (total 0, avail 8, used 16); ifaddrs (next 0, name 8,
;;;; flags 16, addr 24); if_msghdr2 (type 3, flags 8, index 12, if_data64
;;;; at 32: ibytes +64, obytes +72).

(in-package :vitals)

(eval-when (:compile-toplevel :load-toplevel :execute)
  (sb-alien:load-shared-object "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
  (sb-alien:load-shared-object "/System/Library/Frameworks/IOKit.framework/IOKit"))

(deftype darwin-ptr () '(unsigned-byte 64))

(defmacro darwin-defc (name c-name ret &rest args)
  "An inline alien routine (pointers as unsigned 64)."
  `(progn (declaim (inline ,name))
          (sb-alien:define-alien-routine (,c-name ,name) ,ret ,@args)))

(defmacro darwin-ptr-of (alien)
  "Address of an alien (with-alien variable) as an integer."
  `(sb-sys:sap-int (sb-alien:alien-sap (sb-alien:addr ,alien))))

(defmacro darwin-with-pinned-ptr ((var vector) &body body)
  "Bind VAR to the address of the (pinned) data of VECTOR."
  (let ((v (gensym)))
    `(let ((,v ,vector))
       (sb-sys:with-pinned-objects (,v)
         (let ((,var (sb-sys:sap-int (sb-sys:vector-sap ,v))))
           (declare (type darwin-ptr ,var))
           ,@body)))))

(defmacro darwin-fcall (addr ret (&rest types) &rest args)
  "Call the C function at ADDR (an integer from dlsym)."
  `(sb-alien:alien-funcall
    (sb-alien:sap-alien (sb-sys:int-sap ,addr) (function ,ret ,@types))
    ,@args))

;;; ------------------------------------------------------------ libc / mach

(darwin-defc darwin-mach-host-self "mach_host_self" (sb-alien:unsigned 32))
(darwin-defc darwin-mach-task-self "mach_task_self" (sb-alien:unsigned 32))
(darwin-defc darwin-c-host-processor-info "host_processor_info" sb-alien:int
  (host (sb-alien:unsigned 32)) (flavor sb-alien:int) (out-count sb-alien:unsigned-long)
  (info sb-alien:unsigned-long) (info-count sb-alien:unsigned-long))
(darwin-defc darwin-host-statistics64 "host_statistics64" sb-alien:int
  (host (sb-alien:unsigned 32)) (flavor sb-alien:int) (info sb-alien:unsigned-long) (count sb-alien:unsigned-long))
(darwin-defc darwin-vm-deallocate "vm_deallocate" sb-alien:int
  (task (sb-alien:unsigned 32)) (addr sb-alien:unsigned-long) (size sb-alien:unsigned-long))
(darwin-defc darwin-mach-port-deallocate "mach_port_deallocate" sb-alien:int
  (task (sb-alien:unsigned 32)) (name (sb-alien:unsigned 32)))
(darwin-defc darwin-c-getloadavg "getloadavg" sb-alien:int (loads sb-alien:unsigned-long) (n sb-alien:int))
(darwin-defc darwin-c-sysctl "sysctl" sb-alien:int
  (name sb-alien:unsigned-long) (namelen (sb-alien:unsigned 32)) (oldp sb-alien:unsigned-long)
  (oldlenp sb-alien:unsigned-long) (newp sb-alien:unsigned-long) (newlen sb-alien:unsigned-long))
(darwin-defc darwin-c-sysctlbyname "sysctlbyname" sb-alien:int
  (name (sb-alien:c-string :external-format :latin-1)) (oldp sb-alien:unsigned-long)
  (oldlenp sb-alien:unsigned-long) (newp sb-alien:unsigned-long) (newlen sb-alien:unsigned-long))
(darwin-defc darwin-proc-listallpids "proc_listallpids" sb-alien:int (buf sb-alien:unsigned-long) (size sb-alien:int))
(darwin-defc darwin-c-proc-name "proc_name" sb-alien:int (pid sb-alien:int) (buf sb-alien:unsigned-long) (size (sb-alien:unsigned 32)))
(darwin-defc darwin-c-proc-pid-rusage "proc_pid_rusage" sb-alien:int (pid sb-alien:int) (flavor sb-alien:int) (buf sb-alien:unsigned-long))
(darwin-defc darwin-c-proc-pidinfo "proc_pidinfo" sb-alien:int
  (pid sb-alien:int) (flavor sb-alien:int) (arg (sb-alien:unsigned 64)) (buf sb-alien:unsigned-long) (size sb-alien:int))
(darwin-defc darwin-c-mach-timebase-info "mach_timebase_info" sb-alien:int (info sb-alien:unsigned-long))
(darwin-defc darwin-c-if-indextoname "if_indextoname" sb-alien:unsigned-long (index (sb-alien:unsigned 32)) (name sb-alien:unsigned-long))
(darwin-defc darwin-c-notify-register-check "notify_register_check" (sb-alien:unsigned 32)
  (name (sb-alien:c-string :external-format :latin-1)) (token sb-alien:unsigned-long))
(darwin-defc darwin-c-notify-get-state "notify_get_state" (sb-alien:unsigned 32) (token sb-alien:int) (state sb-alien:unsigned-long))
(darwin-defc darwin-notify-cancel "notify_cancel" (sb-alien:unsigned 32) (token sb-alien:int))
(darwin-defc darwin-c-dlopen "dlopen" sb-alien:unsigned-long (path (sb-alien:c-string :external-format :latin-1)) (mode sb-alien:int))
(darwin-defc darwin-c-dlsym "dlsym" sb-alien:unsigned-long (handle sb-alien:unsigned-long) (name (sb-alien:c-string :external-format :latin-1)))
(darwin-defc darwin-c-getifaddrs "getifaddrs" sb-alien:int (ifap sb-alien:unsigned-long))
(darwin-defc darwin-freeifaddrs "freeifaddrs" sb-alien:void (ifa sb-alien:unsigned-long))
(darwin-defc darwin-c-malloc "malloc" sb-alien:unsigned-long (n sb-alien:unsigned-long))
(darwin-defc darwin-c-free "free" sb-alien:void (p sb-alien:unsigned-long))

(defconstant +darwin-af-inet+ 2)
(defconstant +darwin-processor-cpu-load-info+ 2)
(defconstant +darwin-host-vm-info64+ 4)

(defun darwin-dlopen (path mode)
  "dlopen(3): the handle (an integer) or nil."
  (let ((h (darwin-c-dlopen path mode))) (if (zerop h) nil h)))

(defun darwin-dlsym (handle name)
  (let ((p (darwin-c-dlsym (or handle 0) name))) (if (zerop p) nil p)))

(defun darwin-host-processor-info (host flavor)
  "host_processor_info: (values kern-return ncpu info-address info-count)."
  (sb-alien:with-alien ((n (sb-alien:unsigned 32) 0) (info sb-alien:unsigned-long 0) (cnt (sb-alien:unsigned 32) 0))
    (let ((kr (darwin-c-host-processor-info host flavor (darwin-ptr-of n) (darwin-ptr-of info) (darwin-ptr-of cnt))))
      (values kr n info cnt))))

(defun darwin-getloadavg (loads n)
  "getloadavg(3) into LOADS (a vector of at least N doubles); the count."
  (sb-alien:with-alien ((la (sb-alien:array sb-alien:double 3)))
    (let ((k (darwin-c-getloadavg (sb-sys:sap-int (sb-alien:alien-sap la)) (min n 3))))
      (dotimes (i (max 0 (min k 3)) k)
        (setf (aref loads i) (sb-alien:deref la i))))))

(defun darwin-buf-ptr-call (buf fn)
  "Call FN with the address of BUF: nil (NULL), an integer address, or a
vector (pinned for the call)."
  (cond ((null buf) (funcall fn 0))
        ((integerp buf) (funcall fn buf))
        (t (darwin-with-pinned-ptr (p buf) (funcall fn p)))))

(defun darwin-sysctl (mib namelen oldp oldlenp &optional newp (newlen 0))
  "sysctl(3). MIB: a sequence of integers; OLDP: nil, an octets buffer or an
address; OLDLENP: the length passed in. The out-length is returned:
(values rc length)."
  (sb-alien:with-alien ((m (sb-alien:array sb-alien:int 24)) (len sb-alien:unsigned-long oldlenp))
    (dotimes (i (min namelen 24)) (setf (sb-alien:deref m i) (elt mib i)))
    (let ((rc (darwin-buf-ptr-call
               oldp (lambda (op)
                      (darwin-buf-ptr-call
                       newp (lambda (np)
                              (darwin-c-sysctl (sb-sys:sap-int (sb-alien:alien-sap m)) namelen op
                                               (darwin-ptr-of len) np newlen)))))))
      (values rc len))))

(defun darwin-sysctlbyname (name oldp oldlenp &optional newp (newlen 0))
  "sysctlbyname(3); see darwin-sysctl. (values rc length)."
  (sb-alien:with-alien ((len sb-alien:unsigned-long oldlenp))
    (let ((rc (darwin-buf-ptr-call
               oldp (lambda (op)
                      (darwin-buf-ptr-call
                       newp (lambda (np) (darwin-c-sysctlbyname name op (darwin-ptr-of len) np newlen)))))))
      (values rc len))))

(defun darwin-sysctl-int (type name)
  "sysctlbyname of an integer: TYPE is :u32 :i32 :u64 or :i64 (or a symbol of
that name). nil on failure."
  (let* ((tn (string-downcase (symbol-name type)))
         (size (if (search "32" tn) 4 8))
         (signed (char= (char tn 0) #\i)))
    (sb-alien:with-alien ((v (sb-alien:unsigned 64) 0) (len sb-alien:unsigned-long size))
      (if (/= 0 (darwin-c-sysctlbyname name (darwin-ptr-of v) (darwin-ptr-of len) 0 0))
          nil
          (let ((x (if (= size 4) (ldb (byte 32 0) v) v)))
            (cond ((not signed) x) ((= size 4) (i32 x)) (t (i64 x))))))))

(defun darwin-sysctl-str (name &optional (size 256))
  "sysctlbyname of a string, up to the first NUL; nil on failure or empty.
SIZE is Zig's buffer length."
  (let ((buf (make-octets size)))
    (multiple-value-bind (rc len) (darwin-sysctlbyname name buf size)
      (if (or (/= rc 0) (zerop len))
          nil
          (let ((end (or (position 0 buf :end (min len size)) (min len size))))
            (octets->bstr buf 0 end))))))

;;; ------------------------------------------------------------ libproc

(defun darwin-list-all-pids (&optional buf)
  "Every pid, as a fresh (simple-array (signed-byte 32)), in a buffer grown
to what the kernel reports (plus slack for processes started meanwhile; a
full buffer is grown and asked again). BUF (Zig's reused list) is ignored."
  (declare (ignore buf))
  (let ((arr (make-array 0 :element-type '(signed-byte 32))))
    (loop
      (let* ((need (darwin-proc-listallpids 0 0))
             (want (+ (max need 64) 64)))
        (when (< (length arr) want)
          (setf arr (make-array (+ want (floor want 4)) :element-type '(signed-byte 32))))
        (let ((n (darwin-with-pinned-ptr (p arr) (darwin-proc-listallpids p (* 4 (length arr))))))
          (when (<= n 0) (return (make-array 0 :element-type '(signed-byte 32))))
          (when (< n (length arr)) (return (subseq arr 0 n)))
          (setf arr (make-array (* 2 (length arr)) :element-type '(signed-byte 32))))))))

(defun darwin-proc-name (pid &optional buf (size (if buf (length buf) 64)))
  "proc_name(3). With BUF (octets) it is filled and the length returned, as
in C; without, the name is returned as a byte string, or nil when k <= 0."
  (if buf
      (darwin-with-pinned-ptr (p buf) (darwin-c-proc-name pid p (min size (length buf))))
      (let ((b (make-octets size)))
        (let ((k (darwin-with-pinned-ptr (p b) (darwin-c-proc-name pid p size))))
          (if (<= k 0) nil (octets->bstr b 0 (min k size)))))))

;;; struct rusage_info_v6 (sys/resource.h): a 16-byte UUID, then u64 fields.
;;; `f[k]` is the k-th u64: 0 user_time, 1 system_time (mach absolute
;;; units), 7 phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes
;;; read/written, 31 billed_energy, 40 energy_nj. Sized past every SDK's v6
;;; so a newer kernel's longer struct never overruns it.
(defstruct darwin-rusage-v6
  (uuid (make-octets 16) :type octets)
  (f (make-array 80 :element-type '(unsigned-byte 64) :initial-element 0)
   :type (simple-array (unsigned-byte 64) (80)))
  (raw (make-array 82 :element-type '(unsigned-byte 64) :initial-element 0)
   :type (simple-array (unsigned-byte 64) (82))))

(defun darwin-proc-pid-rusage (pid flavor &optional ri)
  "proc_pid_rusage into RI (a darwin-rusage-v6, made when nil):
(values rc ri)."
  (let* ((ri (or ri (make-darwin-rusage-v6)))
         (raw (darwin-rusage-v6-raw ri))
         (rc (darwin-with-pinned-ptr (p raw) (darwin-c-proc-pid-rusage pid flavor p))))
    (when (zerop rc)
      (replace (darwin-rusage-v6-f ri) raw :start2 2)
      (let ((u (darwin-rusage-v6-uuid ri)))
        (dotimes (i 16) (setf (aref u i) (ldb (byte 8 (* 8 (mod i 8))) (aref raw (floor i 8)))))))
    (values rc ri)))

;;; struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes. COMM is
;;; the name up to its first NUL (Zig keeps the [16]u8).
(defstruct darwin-bsd-short-info
  (pid 0) (ppid 0) (pgid 0) (status 0) (comm "" :type string) (flags 0)
  (uid 0) (gid 0) (ruid 0) (rgid 0) (svuid 0) (svgid 0) (rfu 0))

(defconstant +darwin-bsd-short-info-size+ 64)

(defun darwin-proc-pidinfo (pid flavor arg buf size)
  "proc_pidinfo(3). BUF: octets (filled raw) or a darwin-bsd-short-info
(decoded when the call returns 64 bytes). Returns the C result."
  (if (typep buf 'darwin-bsd-short-info)
      (let* ((raw (make-octets (max size 64)))
             (rc (darwin-with-pinned-ptr (p raw) (darwin-c-proc-pidinfo pid flavor arg p size))))
        (when (= rc 64)
          (flet ((u32@ (o) (logior (aref raw o) (ash (aref raw (+ o 1)) 8)
                                   (ash (aref raw (+ o 2)) 16) (ash (aref raw (+ o 3)) 24))))
            (setf (darwin-bsd-short-info-pid buf) (u32@ 0)
                  (darwin-bsd-short-info-ppid buf) (u32@ 4)
                  (darwin-bsd-short-info-pgid buf) (u32@ 8)
                  (darwin-bsd-short-info-status buf) (u32@ 12)
                  (darwin-bsd-short-info-comm buf)
                  (octets->bstr raw 16 (or (position 0 raw :start 16 :end 32) 32))
                  (darwin-bsd-short-info-flags buf) (u32@ 32)
                  (darwin-bsd-short-info-uid buf) (u32@ 36)
                  (darwin-bsd-short-info-gid buf) (u32@ 40)
                  (darwin-bsd-short-info-ruid buf) (u32@ 44)
                  (darwin-bsd-short-info-rgid buf) (u32@ 48)
                  (darwin-bsd-short-info-svuid buf) (u32@ 52)
                  (darwin-bsd-short-info-svgid buf) (u32@ 56)
                  (darwin-bsd-short-info-rfu buf) (u32@ 60))))
        rc)
      (darwin-with-pinned-ptr (p buf) (darwin-c-proc-pidinfo pid flavor arg p (min size (length buf))))))

(defstruct darwin-timebase-info (numer 0 :type u32) (denom 0 :type u32))

(defun darwin-mach-timebase-info (&optional info)
  "mach_timebase_info: (values kern-return info)."
  (let ((info (or info (make-darwin-timebase-info))))
    (sb-alien:with-alien ((tb (sb-alien:array (sb-alien:unsigned 32) 2)))
      (let ((kr (darwin-c-mach-timebase-info (sb-sys:sap-int (sb-alien:alien-sap tb)))))
        (when (zerop kr)
          (setf (darwin-timebase-info-numer info) (sb-alien:deref tb 0)
                (darwin-timebase-info-denom info) (sb-alien:deref tb 1)))
        (values kr info)))))

(defun darwin-if-indextoname (index &optional buf)
  "if_indextoname(3): the name, or nil."
  (declare (ignore buf))
  (let ((b (make-octets 32)))
    (let ((r (darwin-with-pinned-ptr (p b) (darwin-c-if-indextoname index p))))
      (if (zerop r) nil (octets->bstr b 0 (or (position 0 b) 32))))))

(defun darwin-notify-register-check (name)
  "(values status token)."
  (sb-alien:with-alien ((tok sb-alien:int 0))
    (values (darwin-c-notify-register-check name (darwin-ptr-of tok)) tok)))

(defun darwin-notify-get-state (token)
  "(values status state)."
  (sb-alien:with-alien ((st (sb-alien:unsigned 64) 0))
    (values (darwin-c-notify-get-state token (darwin-ptr-of st)) st)))

(defun darwin-getifaddrs ()
  "(values rc head-address); walk with darwin-ifa-* and free with darwin-freeifaddrs."
  (sb-alien:with-alien ((head sb-alien:unsigned-long 0))
    (values (darwin-c-getifaddrs (darwin-ptr-of head)) head)))

(declaim (inline darwin-ifa-next darwin-ifa-addr darwin-ifa-name))
(defun darwin-ifa-next (ifa) (sb-sys:sap-ref-64 (sb-sys:int-sap ifa) 0))
(defun darwin-ifa-addr (ifa) (sb-sys:sap-ref-64 (sb-sys:int-sap ifa) 24))
(defun darwin-ifa-name (ifa)
  "The interface name of an ifaddrs entry as a byte string."
  (let ((p (sb-sys:sap-ref-64 (sb-sys:int-sap ifa) 8)))
    (if (zerop p)
        ""
        (let ((n (loop for i from 0 while (/= 0 (sb-sys:sap-ref-8 (sb-sys:int-sap p) i)) finally (return i))))
          (let ((s (make-string n)))
            (dotimes (i n s) (setf (char s i) (code-char (sb-sys:sap-ref-8 (sb-sys:int-sap p) i)))))))))

;;; struct vm_statistics64 (the part Zig declares: 152 bytes, 38 ints).
(defconstant +darwin-vm-stats64-size+ 152)

(defstruct darwin-vm-stats64
  (free-count 0 :type u32) (active-count 0 :type u32) (inactive-count 0 :type u32) (wire-count 0 :type u32)
  (zero-fill-count 0 :type u64) (reactivations 0 :type u64) (pageins 0 :type u64) (pageouts 0 :type u64)
  (faults 0 :type u64) (cow-faults 0 :type u64) (lookups 0 :type u64) (hits 0 :type u64) (purges 0 :type u64)
  (purgeable-count 0 :type u32) (speculative-count 0 :type u32)
  (decompressions 0 :type u64) (compressions 0 :type u64) (swapins 0 :type u64) (swapouts 0 :type u64)
  (compressor-page-count 0 :type u32) (throttled-count 0 :type u32)
  (external-page-count 0 :type u32) (internal-page-count 0 :type u32)
  (total-uncompressed-pages-in-compressor 0 :type u64))

(defun darwin-vm-stats64-read (v addr)
  "Fill V from the vm_statistics64 at ADDR."
  (declare (optimize (speed 3) (safety 1)) (type darwin-vm-stats64 v) (type darwin-ptr addr))
  (let ((s (sb-sys:int-sap addr)))
    (macrolet ((r32 (slot o) `(setf (,slot v) (sb-sys:sap-ref-32 s ,o)))
               (r64 (slot o) `(setf (,slot v) (sb-sys:sap-ref-64 s ,o))))
      (r32 darwin-vm-stats64-free-count 0) (r32 darwin-vm-stats64-active-count 4)
      (r32 darwin-vm-stats64-inactive-count 8) (r32 darwin-vm-stats64-wire-count 12)
      (r64 darwin-vm-stats64-zero-fill-count 16) (r64 darwin-vm-stats64-reactivations 24)
      (r64 darwin-vm-stats64-pageins 32) (r64 darwin-vm-stats64-pageouts 40)
      (r64 darwin-vm-stats64-faults 48) (r64 darwin-vm-stats64-cow-faults 56)
      (r64 darwin-vm-stats64-lookups 64) (r64 darwin-vm-stats64-hits 72) (r64 darwin-vm-stats64-purges 80)
      (r32 darwin-vm-stats64-purgeable-count 88) (r32 darwin-vm-stats64-speculative-count 92)
      (r64 darwin-vm-stats64-decompressions 96) (r64 darwin-vm-stats64-compressions 104)
      (r64 darwin-vm-stats64-swapins 112) (r64 darwin-vm-stats64-swapouts 120)
      (r32 darwin-vm-stats64-compressor-page-count 128) (r32 darwin-vm-stats64-throttled-count 132)
      (r32 darwin-vm-stats64-external-page-count 136) (r32 darwin-vm-stats64-internal-page-count 140)
      (r64 darwin-vm-stats64-total-uncompressed-pages-in-compressor 144)))
  v)

;;; struct xsw_usage: total 0, avail 8, used 16, pagesize 24, encrypted 28.
(defconstant +darwin-xsw-usage-size+ 32)

;;; ------------------------------------------------------------ CoreFoundation

(darwin-defc darwin-cf-release "CFRelease" sb-alien:void (cf sb-alien:unsigned-long))
(darwin-defc darwin-cf-retain "CFRetain" sb-alien:unsigned-long (cf sb-alien:unsigned-long))
(darwin-defc darwin-cf-get-type-id "CFGetTypeID" sb-alien:unsigned-long (cf sb-alien:unsigned-long))
(darwin-defc darwin-cf-string-get-type-id "CFStringGetTypeID" sb-alien:unsigned-long)
(darwin-defc darwin-cf-number-get-type-id "CFNumberGetTypeID" sb-alien:unsigned-long)
(darwin-defc darwin-cf-dictionary-get-type-id "CFDictionaryGetTypeID" sb-alien:unsigned-long)
(darwin-defc darwin-cf-boolean-get-type-id "CFBooleanGetTypeID" sb-alien:unsigned-long)
(darwin-defc darwin-cf-boolean-get-value "CFBooleanGetValue" (sb-alien:unsigned 8) (b sb-alien:unsigned-long))
(darwin-defc darwin-cf-string-create-with-c-string "CFStringCreateWithCString" sb-alien:unsigned-long
  (alloc sb-alien:unsigned-long) (s (sb-alien:c-string :external-format :latin-1)) (enc (sb-alien:unsigned 32)))
(darwin-defc darwin-cf-string-get-c-string "CFStringGetCString" (sb-alien:unsigned 8)
  (s sb-alien:unsigned-long) (buf sb-alien:unsigned-long) (size sb-alien:long) (enc (sb-alien:unsigned 32)))
(darwin-defc darwin-cf-dictionary-get-value "CFDictionaryGetValue" sb-alien:unsigned-long
  (d sb-alien:unsigned-long) (key sb-alien:unsigned-long))
(darwin-defc darwin-cf-dictionary-get-count "CFDictionaryGetCount" sb-alien:long (d sb-alien:unsigned-long))
(darwin-defc darwin-cf-dictionary-create-mutable-copy "CFDictionaryCreateMutableCopy" sb-alien:unsigned-long
  (alloc sb-alien:unsigned-long) (cap sb-alien:long) (d sb-alien:unsigned-long))
(darwin-defc darwin-cf-dictionary-create-mutable "CFDictionaryCreateMutable" sb-alien:unsigned-long
  (alloc sb-alien:unsigned-long) (cap sb-alien:long) (kcb sb-alien:unsigned-long) (vcb sb-alien:unsigned-long))
(darwin-defc darwin-cf-dictionary-set-value "CFDictionarySetValue" sb-alien:void
  (d sb-alien:unsigned-long) (key sb-alien:unsigned-long) (value sb-alien:unsigned-long))
(darwin-defc darwin-cf-array-create-mutable "CFArrayCreateMutable" sb-alien:unsigned-long
  (alloc sb-alien:unsigned-long) (cap sb-alien:long) (cb sb-alien:unsigned-long))
(darwin-defc darwin-cf-array-append-value "CFArrayAppendValue" sb-alien:void (a sb-alien:unsigned-long) (v sb-alien:unsigned-long))
(darwin-defc darwin-cf-array-get-count "CFArrayGetCount" sb-alien:long (a sb-alien:unsigned-long))
(darwin-defc darwin-cf-array-get-value-at-index "CFArrayGetValueAtIndex" sb-alien:unsigned-long
  (a sb-alien:unsigned-long) (i sb-alien:long))
(darwin-defc darwin-cf-number-create "CFNumberCreate" sb-alien:unsigned-long
  (alloc sb-alien:unsigned-long) (ty sb-alien:long) (v sb-alien:unsigned-long))
(darwin-defc darwin-cf-number-get-value "CFNumberGetValue" (sb-alien:unsigned 8)
  (n sb-alien:unsigned-long) (ty sb-alien:long) (v sb-alien:unsigned-long))

(defun darwin-foreign-address (name)
  (or (sb-sys:find-foreign-symbol-address name) 0))
(defun darwin-k-cf-type-array-call-backs () (darwin-foreign-address "kCFTypeArrayCallBacks"))
(defun darwin-k-cf-type-dictionary-key-call-backs () (darwin-foreign-address "kCFTypeDictionaryKeyCallBacks"))
(defun darwin-k-cf-type-dictionary-value-call-backs () (darwin-foreign-address "kCFTypeDictionaryValueCallBacks"))

(defconstant +darwin-utf8+ #x08000100)
(defconstant +darwin-k-cf-number-s-int32-type+ 3)
(defconstant +darwin-k-cf-number-s-int64-type+ 4)
(defconstant +darwin-k-cf-number-double-type+ 13)

(defun darwin-cfstr (s)
  "A CFString made from the byte string S (the caller releases it)."
  (let ((r (darwin-cf-string-create-with-c-string 0 s +darwin-utf8+)))
    (when (zerop r) (error "CFStringCreateWithCString failed"))
    r))

(declaim (inline darwin-cf-to-buf))
(defun darwin-cf-to-buf (x buf size)
  "Zig cfToStr without the copy: the UTF-8 bytes of the CFString X into BUF
(octets, at least SIZE long, SIZE being Zig's buffer length), returning the
length (0 for \"\": not a string, null, or too long for SIZE)."
  (declare (type darwin-ptr x) (type octets buf) (type fixnum size))
  (cond ((zerop x) 0)
        ((/= (darwin-cf-get-type-id x) (darwin-cf-string-get-type-id)) 0)
        ((zerop (darwin-with-pinned-ptr (p buf) (darwin-cf-string-get-c-string x p size +darwin-utf8+))) 0)
        (t (or (position 0 buf :end size) size))))

(defun darwin-cf-to-str (x &optional (size 256))
  "The CFString X as a byte string (\"\" when X is null, not a string or
longer than SIZE - 1 bytes)."
  (let* ((buf (make-octets size))
         (n (darwin-cf-to-buf x buf size)))
    (octets->bstr buf 0 n)))

(declaim (inline darwin-cf-to-i64 darwin-dict-i64))
(defun darwin-cf-to-i64 (v)
  "A CFNumber or CFBoolean as an integer, or nil."
  (declare (type darwin-ptr v))
  (if (zerop v)
      nil
      (let ((ty (darwin-cf-get-type-id v)))
        (cond ((= ty (darwin-cf-boolean-get-type-id)) (darwin-cf-boolean-get-value v))
              ((/= ty (darwin-cf-number-get-type-id)) nil)
              (t (sb-alien:with-alien ((out (sb-alien:signed 64) 0))
                   (if (zerop (darwin-cf-number-get-value v +darwin-k-cf-number-s-int64-type+ (darwin-ptr-of out)))
                       nil
                       out)))))))

(defun darwin-dict-i64 (d key)
  (declare (type darwin-ptr d key))
  (darwin-cf-to-i64 (darwin-cf-dictionary-get-value d key)))

;;; ------------------------------------------------------------ IOKit

(darwin-defc darwin-io-service-matching "IOServiceMatching" sb-alien:unsigned-long
  (name (sb-alien:c-string :external-format :latin-1)))
(darwin-defc darwin-io-service-get-matching-service "IOServiceGetMatchingService" (sb-alien:unsigned 32)
  (main (sb-alien:unsigned 32)) (matching sb-alien:unsigned-long))
(darwin-defc darwin-c-io-service-get-matching-services "IOServiceGetMatchingServices" sb-alien:int
  (main (sb-alien:unsigned 32)) (matching sb-alien:unsigned-long) (it sb-alien:unsigned-long))
(darwin-defc darwin-io-iterator-next "IOIteratorNext" (sb-alien:unsigned 32) (it (sb-alien:unsigned 32)))
(darwin-defc darwin-io-object-release "IOObjectRelease" sb-alien:int (o (sb-alien:unsigned 32)))
(darwin-defc darwin-io-registry-entry-create-cf-property "IORegistryEntryCreateCFProperty" sb-alien:unsigned-long
  (e (sb-alien:unsigned 32)) (key sb-alien:unsigned-long) (alloc sb-alien:unsigned-long) (opts (sb-alien:unsigned 32)))
(darwin-defc darwin-io-registry-entry-search-cf-property "IORegistryEntrySearchCFProperty" sb-alien:unsigned-long
  (e (sb-alien:unsigned 32)) (plane (sb-alien:c-string :external-format :latin-1)) (key sb-alien:unsigned-long)
  (alloc sb-alien:unsigned-long) (opts (sb-alien:unsigned 32)))
(darwin-defc darwin-c-io-registry-entry-get-child-entry "IORegistryEntryGetChildEntry" sb-alien:int
  (e (sb-alien:unsigned 32)) (plane (sb-alien:c-string :external-format :latin-1)) (child sb-alien:unsigned-long))
(darwin-defc darwin-c-io-registry-entry-get-name "IORegistryEntryGetName" sb-alien:int
  (e (sb-alien:unsigned 32)) (name sb-alien:unsigned-long))
(darwin-defc darwin-c-io-service-open "IOServiceOpen" sb-alien:int
  (svc (sb-alien:unsigned 32)) (task (sb-alien:unsigned 32)) (ty (sb-alien:unsigned 32)) (conn sb-alien:unsigned-long))
(darwin-defc darwin-io-service-close "IOServiceClose" sb-alien:int (conn (sb-alien:unsigned 32)))
(darwin-defc darwin-io-connect-call-struct-method "IOConnectCallStructMethod" sb-alien:int
  (conn (sb-alien:unsigned 32)) (sel (sb-alien:unsigned 32)) (in sb-alien:unsigned-long) (in-size sb-alien:unsigned-long)
  (out sb-alien:unsigned-long) (out-size sb-alien:unsigned-long))

(defun darwin-io-service-get-matching-services (main matching)
  "(values kern-return iterator)."
  (sb-alien:with-alien ((it (sb-alien:unsigned 32) 0))
    (values (darwin-c-io-service-get-matching-services main matching (darwin-ptr-of it)) it)))

(defun darwin-io-registry-entry-get-child-entry (e plane)
  "(values kern-return child)."
  (sb-alien:with-alien ((c (sb-alien:unsigned 32) 0))
    (values (darwin-c-io-registry-entry-get-child-entry e plane (darwin-ptr-of c)) c)))

(defun darwin-io-registry-entry-get-name (e)
  "(values kern-return name)."
  (let ((b (make-octets 128)))
    (let ((kr (darwin-with-pinned-ptr (p b) (darwin-c-io-registry-entry-get-name e p))))
      (values kr (if (zerop kr) (octets->bstr b 0 (or (position 0 b) 128)) "")))))

(defun darwin-io-service-open (svc task ty)
  "(values kern-return connection)."
  (sb-alien:with-alien ((c (sb-alien:unsigned 32) 0))
    (values (darwin-c-io-service-open svc task ty (darwin-ptr-of c)) c)))

;;; ------------------------------------------------------------ SMC
;;; AppleSMC user client (no root needed), as used by macmon: open the
;;; "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t.

;;; SMCKeyData_t (80 bytes): key 0, vers 4 (major, minor, build, reserved,
;;; u16 release, 2 pad), plimit 12 (16 bytes), info_size 28, info_type 32,
;;; info_attr 36, 3 pad, result 40, status 41, data8 42, pad, data32 44,
;;; bytes 48 (32).
(defconstant +darwin-smc-key-data-size+ 80)

(defun darwin-fourcc (k)
  "The big-endian u32 of a 4-byte key string."
  (logior (ash (char-code (char k 0)) 24) (ash (char-code (char k 1)) 16)
          (ash (char-code (char k 2)) 8) (char-code (char k 3))))

(defun darwin-fourcc-str (key)
  "The 4-byte string of KEY (std.mem.writeInt big-endian)."
  (let ((s (make-string 4)))
    (dotimes (i 4 s) (setf (char s i) (code-char (ldb (byte 8 (* 8 (- 3 i))) key))))))

(defconstant +darwin-flt+ #x666c7420)   ; "flt "
(defconstant +darwin-sp78+ #x73703738)
(defconstant +darwin-fpe2+ #x66706532)
(defconstant +darwin-ui8+ #x75693820)   ; "ui8 "
(defconstant +darwin-ui16+ #x75693136)
(defconstant +darwin-ui32+ #x75693332)

;;; CONN is the user client; BUF is foreign memory: the input SMCKeyData at
;;; 0, the output at 80 and the out-size word at 160 (no consing per call).
(defstruct darwin-smc
  (conn 0 :type u32)
  (buf 0 :type darwin-ptr))

(defun darwin-smc-open ()
  "The SMC user client, or nil."
  (multiple-value-bind (kr it) (darwin-io-service-get-matching-services 0 (darwin-io-service-matching "AppleSMC"))
    (unless (zerop kr) (return-from darwin-smc-open nil))
    (unwind-protect
         (loop
           (let ((o (darwin-io-iterator-next it)))
             (when (zerop o) (return nil))
             (unwind-protect
                  (multiple-value-bind (nkr name) (darwin-io-registry-entry-get-name o)
                    (when (and (zerop nkr) (string= name "AppleSMCKeysEndpoint"))
                      (multiple-value-bind (okr conn) (darwin-io-service-open o (darwin-mach-task-self) 0)
                        (unless (zerop okr) (return nil))
                        (let ((buf (darwin-c-malloc 168)))
                          (when (zerop buf) (darwin-io-service-close conn) (return nil))
                          (return (make-darwin-smc :conn conn :buf buf))))))
               (darwin-io-object-release o))))
      (darwin-io-object-release it))))

(defun darwin-smc-close (s)
  (darwin-io-service-close (darwin-smc-conn s))
  (unless (zerop (darwin-smc-buf s))
    (darwin-c-free (darwin-smc-buf s))
    (setf (darwin-smc-buf s) 0))
  nil)

(defun darwin-smc-call (s key info-size info-type data8 data32)
  "One selector-2 call; true when it succeeded (the output is at buf+80)."
  (declare (optimize (speed 3) (safety 1)) (type darwin-smc s) (type u32 key info-size info-type data32) (type u8 data8))
  (let* ((b (darwin-smc-buf s))
         (sap (sb-sys:int-sap b)))
    (declare (type darwin-ptr b))
    (when (zerop b) (return-from darwin-smc-call nil))
    (loop for o of-type fixnum from 0 below 160 by 8 do (setf (sb-sys:sap-ref-64 sap o) 0))
    (setf (sb-sys:sap-ref-32 sap 0) key
          (sb-sys:sap-ref-32 sap 28) info-size
          (sb-sys:sap-ref-32 sap 32) info-type
          (sb-sys:sap-ref-8 sap 42) data8
          (sb-sys:sap-ref-32 sap 44) data32
          (sb-sys:sap-ref-64 sap 160) +darwin-smc-key-data-size+)
    (and (zerop (darwin-io-connect-call-struct-method (darwin-smc-conn s) 2 b +darwin-smc-key-data-size+
                                                      (+ b 80) (+ b 160)))
         (zerop (sb-sys:sap-ref-8 sap (+ 80 40))))))

(declaim (inline darwin-smc-out-32 darwin-smc-out-8))
(defun darwin-smc-out-32 (s off) (sb-sys:sap-ref-32 (sb-sys:int-sap (darwin-smc-buf s)) (+ 80 off)))
(defun darwin-smc-out-8 (s off) (sb-sys:sap-ref-8 (sb-sys:int-sap (darwin-smc-buf s)) (+ 80 off)))

(defun darwin-smc-key-info (s key)
  "Key info #(size type) for KEY, or nil if the key does not exist."
  (when (darwin-smc-call s key 0 0 9 0)
    (let ((v (make-array 2 :element-type '(unsigned-byte 32))))
      (setf (aref v 0) (darwin-smc-out-32 s 28) (aref v 1) (darwin-smc-out-32 s 32))
      v)))

(defun darwin-smc-key-at (s index)
  "The key at INDEX (0 .. keyCount), for enumeration."
  (when (darwin-smc-call s 0 0 0 8 index)
    (darwin-smc-out-32 s 0)))

(defun darwin-smc-out-be (s off n)
  (let ((v 0)) (dotimes (i n v) (setf v (logior (ash v 8) (darwin-smc-out-8 s (+ 48 off i)))))))

(defun darwin-smc-key-count (s)
  "Number of keys ('#KEY', big-endian ui32)."
  (let* ((k (darwin-fourcc "#KEY"))
         (inf (darwin-smc-key-info s k)))
    (if (and inf (darwin-smc-call s k (aref inf 0) (aref inf 1) 5 0))
        (darwin-smc-out-be s 0 4)
        0)))

(defun darwin-smc-numeric-type (info)
  (let ((size (aref info 0)))
    (case (aref info 1)
      (#.+darwin-flt+ (= size 4))
      ((#.+darwin-sp78+ #.+darwin-fpe2+ #.+darwin-ui16+) (= size 2))
      (#.+darwin-ui8+ (= size 1))
      (#.+darwin-ui32+ (= size 4))
      (t nil))))

(defun darwin-smc-read-float (s key info)
  "Read a 'flt ' key (little-endian f32) as a single-float, or nil. INFO
comes from darwin-smc-key-info."
  (declare (optimize (speed 3) (safety 1)) (type darwin-smc s) (type u32 key)
           (type (simple-array (unsigned-byte 32) (2)) info))
  (when (or (/= (aref info 0) 4) (/= (aref info 1) +darwin-flt+)) (return-from darwin-smc-read-float nil))
  (unless (darwin-smc-call s key (aref info 0) (aref info 1) 5 0) (return-from darwin-smc-read-float nil))
  (let ((v (sb-kernel:make-single-float (i32 (darwin-smc-out-32 s 48)))))
    (if (or (sb-ext:float-nan-p v) (sb-ext:float-infinity-p v)) nil v)))

(defun darwin-smc-read-value (s key info)
  "Read a numeric key of a known type as a double, or nil: 'flt ' (Apple
Silicon), 'sp78' (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'."
  (unless (darwin-smc-numeric-type info) (return-from darwin-smc-read-value nil))
  (when (= (aref info 1) +darwin-flt+)
    (let ((f (darwin-smc-read-float s key info))) (return-from darwin-smc-read-value (and f (f64 f)))))
  (unless (darwin-smc-call s key (aref info 0) (aref info 1) 5 0) (return-from darwin-smc-read-value nil))
  (case (aref info 1)
    (#.+darwin-sp78+ (/ (f64 (let ((u (darwin-smc-out-be s 0 2))) (if (>= u #x8000) (- u #x10000) u))) 256))
    (#.+darwin-fpe2+ (/ (f64 (darwin-smc-out-be s 0 2)) 4))
    (#.+darwin-ui8+ (f64 (darwin-smc-out-be s 0 1)))
    (#.+darwin-ui16+ (f64 (darwin-smc-out-be s 0 2)))
    (#.+darwin-ui32+ (f64 (darwin-smc-out-be s 0 4)))
    (t nil)))

;;; ------------------------------------------------------------ private (dlsym)

(defstruct darwin-io-report
  (copy-channels-in-group 0 :type darwin-ptr)
  (merge-channels 0 :type darwin-ptr)
  (create-subscription 0 :type darwin-ptr)
  (create-samples 0 :type darwin-ptr)
  (create-samples-delta 0 :type darwin-ptr)
  (channel-get-group 0 :type darwin-ptr)
  (channel-get-sub-group 0 :type darwin-ptr)
  (channel-get-channel-name 0 :type darwin-ptr)
  (channel-get-unit-label 0 :type darwin-ptr)
  (simple-get-integer-value 0 :type darwin-ptr)
  (state-get-count 0 :type darwin-ptr)
  (state-get-name-for-index 0 :type darwin-ptr)
  (state-get-residency 0 :type darwin-ptr))

(defmacro darwin-load-syms (handle obj &rest pairs)
  "Set each (accessor \"Symbol\") of OBJ from dlsym, or return nil from the
enclosing function's block named LOAD."
  `(progn
     ,@(loop for (acc sym) in pairs
             collect `(setf (,acc ,obj) (or (darwin-dlsym ,handle ,sym) (return-from darwin-load nil))))
     ,obj))

(defun darwin-io-report-load ()
  (block darwin-load
    (let ((h (or (darwin-dlopen "/usr/lib/libIOReport.dylib" 1) (return-from darwin-load nil)))
          (r (make-darwin-io-report)))
      (darwin-load-syms h r
        (darwin-io-report-copy-channels-in-group "IOReportCopyChannelsInGroup")
        (darwin-io-report-merge-channels "IOReportMergeChannels")
        (darwin-io-report-create-subscription "IOReportCreateSubscription")
        (darwin-io-report-create-samples "IOReportCreateSamples")
        (darwin-io-report-create-samples-delta "IOReportCreateSamplesDelta")
        (darwin-io-report-channel-get-group "IOReportChannelGetGroup")
        (darwin-io-report-channel-get-sub-group "IOReportChannelGetSubGroup")
        (darwin-io-report-channel-get-channel-name "IOReportChannelGetChannelName")
        (darwin-io-report-channel-get-unit-label "IOReportChannelGetUnitLabel")
        (darwin-io-report-simple-get-integer-value "IOReportSimpleGetIntegerValue")
        (darwin-io-report-state-get-count "IOReportStateGetCount")
        (darwin-io-report-state-get-name-for-index "IOReportStateGetNameForIndex")
        (darwin-io-report-state-get-residency "IOReportStateGetResidency")))))

(defmacro darwin-defcall (name slot ret (&rest params))
  "An inline wrapper calling the function pointer in SLOT of the first argument."
  (let ((obj (gensym "OBJ")))
    `(progn
       (declaim (inline ,name))
       (defun ,name (,obj ,@(mapcar #'first params))
         (darwin-fcall (,slot ,obj) ,ret ,(mapcar #'second params) ,@(mapcar #'first params))))))

(darwin-defcall darwin-io-report-copy-channels-in-group-call darwin-io-report-copy-channels-in-group sb-alien:unsigned-long
  ((g sb-alien:unsigned-long) (sg sb-alien:unsigned-long) (a (sb-alien:unsigned 64)) (b (sb-alien:unsigned 64)) (c (sb-alien:unsigned 64))))
(darwin-defcall darwin-io-report-merge-channels-call darwin-io-report-merge-channels sb-alien:void
  ((a sb-alien:unsigned-long) (b sb-alien:unsigned-long) (c sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-create-subscription-call darwin-io-report-create-subscription sb-alien:unsigned-long
  ((a sb-alien:unsigned-long) (ch sb-alien:unsigned-long) (out sb-alien:unsigned-long) (x (sb-alien:unsigned 64)) (y sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-create-samples-call darwin-io-report-create-samples sb-alien:unsigned-long
  ((sub sb-alien:unsigned-long) (ch sb-alien:unsigned-long) (x sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-create-samples-delta-call darwin-io-report-create-samples-delta sb-alien:unsigned-long
  ((a sb-alien:unsigned-long) (b sb-alien:unsigned-long) (x sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-channel-get-group-call darwin-io-report-channel-get-group sb-alien:unsigned-long
  ((ch sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-channel-get-sub-group-call darwin-io-report-channel-get-sub-group sb-alien:unsigned-long
  ((ch sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-channel-get-channel-name-call darwin-io-report-channel-get-channel-name sb-alien:unsigned-long
  ((ch sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-channel-get-unit-label-call darwin-io-report-channel-get-unit-label sb-alien:unsigned-long
  ((ch sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-simple-get-integer-value-call darwin-io-report-simple-get-integer-value (sb-alien:signed 64)
  ((ch sb-alien:unsigned-long) (i (sb-alien:signed 32))))
(darwin-defcall darwin-io-report-state-get-count-call darwin-io-report-state-get-count (sb-alien:signed 32)
  ((ch sb-alien:unsigned-long)))
(darwin-defcall darwin-io-report-state-get-name-for-index-call darwin-io-report-state-get-name-for-index sb-alien:unsigned-long
  ((ch sb-alien:unsigned-long) (i (sb-alien:signed 32))))
(darwin-defcall darwin-io-report-state-get-residency-call darwin-io-report-state-get-residency (sb-alien:signed 64)
  ((ch sb-alien:unsigned-long) (i (sb-alien:signed 32))))

(defstruct darwin-hid
  (client-create 0 :type darwin-ptr)
  (set-matching 0 :type darwin-ptr)
  (copy-services 0 :type darwin-ptr)
  (service-copy-property 0 :type darwin-ptr)
  (service-copy-event 0 :type darwin-ptr)
  (event-get-float-value 0 :type darwin-ptr))

(defun darwin-hid-load ()
  (block darwin-load
    (let ((h (or (darwin-dlopen "/System/Library/Frameworks/IOKit.framework/IOKit" 1) (return-from darwin-load nil)))
          (r (make-darwin-hid)))
      (darwin-load-syms h r
        (darwin-hid-client-create "IOHIDEventSystemClientCreate")
        (darwin-hid-set-matching "IOHIDEventSystemClientSetMatching")
        (darwin-hid-copy-services "IOHIDEventSystemClientCopyServices")
        (darwin-hid-service-copy-property "IOHIDServiceClientCopyProperty")
        (darwin-hid-service-copy-event "IOHIDServiceClientCopyEvent")
        (darwin-hid-event-get-float-value "IOHIDEventGetFloatValue")))))

(darwin-defcall darwin-hid-client-create-call darwin-hid-client-create sb-alien:unsigned-long
  ((a sb-alien:unsigned-long)))
(darwin-defcall darwin-hid-set-matching-call darwin-hid-set-matching sb-alien:int
  ((c sb-alien:unsigned-long) (d sb-alien:unsigned-long)))
(darwin-defcall darwin-hid-copy-services-call darwin-hid-copy-services sb-alien:unsigned-long
  ((c sb-alien:unsigned-long)))
(darwin-defcall darwin-hid-service-copy-property-call darwin-hid-service-copy-property sb-alien:unsigned-long
  ((s sb-alien:unsigned-long) (k sb-alien:unsigned-long)))
(darwin-defcall darwin-hid-service-copy-event-call darwin-hid-service-copy-event sb-alien:unsigned-long
  ((s sb-alien:unsigned-long) (ty (sb-alien:signed 64)) (a (sb-alien:signed 32)) (b (sb-alien:signed 64))))
(darwin-defcall darwin-hid-event-get-float-value-call darwin-hid-event-get-float-value sb-alien:double
  ((e sb-alien:unsigned-long) (f (sb-alien:signed 32))))

(defstruct darwin-sc
  (copy-all 0 :type darwin-ptr)
  (get-bsd-name 0 :type darwin-ptr)
  (get-type 0 :type darwin-ptr))

(defun darwin-sc-load ()
  (block darwin-load
    (let ((h (or (darwin-dlopen "/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration" 1)
                 (return-from darwin-load nil)))
          (r (make-darwin-sc)))
      (darwin-load-syms h r
        (darwin-sc-copy-all "SCNetworkInterfaceCopyAll")
        (darwin-sc-get-bsd-name "SCNetworkInterfaceGetBSDName")
        (darwin-sc-get-type "SCNetworkInterfaceGetInterfaceType")))))

(darwin-defcall darwin-sc-copy-all-call darwin-sc-copy-all sb-alien:unsigned-long ())
(darwin-defcall darwin-sc-get-bsd-name-call darwin-sc-get-bsd-name sb-alien:unsigned-long ((i sb-alien:unsigned-long)))
(darwin-defcall darwin-sc-get-type-call darwin-sc-get-type sb-alien:unsigned-long ((i sb-alien:unsigned-long)))
