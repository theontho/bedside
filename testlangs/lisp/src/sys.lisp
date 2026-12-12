;;;; sys.lisp: thin libc wrappers (port of zig/src/sys.zig).
;;;;
;;;; File descriptors are integers; paths are byte strings, passed to libc
;;;; as Latin-1 so every byte goes through unchanged. Calls that sb-posix
;;;; lacks (pread, localtime_r, getifaddrs, dlopen) go through sb-alien.
;;;; Every blocking call retries on EINTR: SBCL's own signals (GC stop and
;;;; thread interrupts) can interrupt them.

(in-package :vitals)

(defconstant +sys-is-linux+ #+linux t #-linux nil)
(defconstant +sys-is-macos+ #+darwin t #-darwin nil)
(defconstant +sys-is-windows+ #+win32 t #-win32 nil)

(defun sys-init-encodings ()
  "Byte strings in and out of libc unchanged. Called at load and by main."
  (setf sb-alien::*default-c-string-external-format* :latin-1)
  (setf sb-impl::*default-external-format* :latin-1))

(sys-init-encodings)

;;; ------------------------------------------------------------ errors

(defun sys-errno () (sb-alien:get-errno))

(defun sys-errno-name (errno)
  "Zig's errnoErr: the error name for ERRNO."
  (cond ((= errno sb-posix:enoent) "NotFound")
        ((= errno sb-posix:eexist) "Exists")
        ((or (= errno sb-posix:eacces) (= errno sb-posix:eperm)) "Access")
        (t "Sys")))

(defun sys-fail-errno (&optional (errno (sys-errno)))
  (zfail (sys-errno-name errno)))

(defmacro sys-posix ((&optional (errno-var (gensym))) form &body on-error)
  "Run an sb-posix FORM; on syscall-error bind ERRNO-VAR and run ON-ERROR
(default: signal Zig's error for the errno)."
  (let ((c (gensym)))
    `(handler-case ,form
       (sb-posix:syscall-error (,c)
         (let ((,errno-var (sb-posix:syscall-errno ,c)))
           (declare (ignorable ,errno-var))
           ,@(or on-error `((sys-fail-errno ,errno-var))))))))

;;; ------------------------------------------------------------ alien calls

#-win32
(progn
  (declaim (inline %pread %read %write))
  (sb-alien:define-alien-routine ("pread" %pread) sb-alien:long
    (fd sb-alien:int) (buf sb-sys:system-area-pointer) (n sb-alien:unsigned-long) (off sb-alien:long))
  (sb-alien:define-alien-routine ("read" %read) sb-alien:long
    (fd sb-alien:int) (buf sb-sys:system-area-pointer) (n sb-alien:unsigned-long))
  (sb-alien:define-alien-routine ("write" %write) sb-alien:long
    (fd sb-alien:int) (buf sb-sys:system-area-pointer) (n sb-alien:unsigned-long))
  (sb-alien:define-alien-routine ("isatty" %isatty) sb-alien:int (fd sb-alien:int)))

#+win32
(progn
  (declaim (inline %read %write))
  (sb-alien:define-alien-routine ("_read" %read) sb-alien:int
    (fd sb-alien:int) (buf sb-sys:system-area-pointer) (n (sb-alien:unsigned 32)))
  (sb-alien:define-alien-routine ("_write" %write) sb-alien:int
    (fd sb-alien:int) (buf sb-sys:system-area-pointer) (n (sb-alien:unsigned 32)))
  (sb-alien:define-alien-routine ("_isatty" %isatty) sb-alien:int (fd sb-alien:int)))

;; sb-posix in SBCL 2.6.11 does not export O_CLOEXEC (on Windows, OR in _O_BINARY)
(defconstant +sys-o-cloexec+ #+darwin #x1000000 #+linux #o2000000 #+win32 #x8000)
(defconstant +eintr+ sb-posix:eintr)
(defconstant +eagain+ sb-posix:eagain)

;;; ------------------------------------------------------------ files

(defun sys-open-read (path)
  "open(path, O_RDONLY|O_CLOEXEC) or a Zig error."
  (loop
    (handler-case
        (return (sb-posix:open path (logior sb-posix:o-rdonly +sys-o-cloexec+)))
      (sb-posix:syscall-error (c)
        (unless (= (sb-posix:syscall-errno c) +eintr+)
          (sys-fail-errno (sb-posix:syscall-errno c)))))))

(defun sys-open-flags (path flags mode)
  (loop
    (handler-case
        (return (sb-posix:open path (logior flags +sys-o-cloexec+) mode))
      (sb-posix:syscall-error (c)
        (unless (= (sb-posix:syscall-errno c) +eintr+)
          (sys-fail-errno (sb-posix:syscall-errno c)))))))

(defun sys-close (fd)
  #+win32 (when (win-sock-p fd) (return-from sys-close (win-sock-close fd)))
  (ignore-errors (sb-posix:close fd))
  nil)

(defun sys-read-at (fd buf off &optional (start 0) (end (length buf)))
  "pread into BUF[start..end) at file offset OFF; bytes read (0 at EOF)."
  (declare (type octets buf) (type index start end))
  #+win32
  (let ((cur (ignore-errors (sb-posix:lseek fd 0 sb-posix:seek-cur))))
    (sys-posix () (sb-posix:lseek fd off sb-posix:seek-set))
    (unwind-protect
         (let ((r (sb-sys:with-pinned-objects (buf)
                    (%read fd (sb-sys:sap+ (sb-sys:vector-sap buf) start) (- end start)))))
           (if (>= r 0) r (sys-fail-errno)))
      (when cur (ignore-errors (sb-posix:lseek fd cur sb-posix:seek-set)))))
  #-win32
  (loop
    (let ((r (sb-sys:with-pinned-objects (buf)
               (%pread fd (sb-sys:sap+ (sb-sys:vector-sap buf) start) (- end start) off))))
      (cond ((>= r 0) (return r))
            ((= (sys-errno) +eintr+))
            (t (sys-fail-errno))))))

(defun sys-pread-once (fd buf)
  "One pread at offset 0 (whole-record /proc and sysfs files)."
  (sys-read-at fd buf 0))

(defun sys-pread-all (fd buf)
  "pread from offset 0 until BUF is full or EOF; the byte count."
  (declare (type octets buf))
  (let ((n 0))
    (loop while (< n (length buf))
          do (let ((r (sys-read-at fd buf n n)))
               (when (zerop r) (return))
               (incf n r)))
    n))

(defun sys-read (fd buf &optional (start 0) (end (length buf)))
  "read(2) into BUF[start..end); EAGAIN is the Zig error Sys."
  (declare (type octets buf) (type index start end))
  #+win32 (when (win-sock-p fd) (return-from sys-read (net-sock-read fd buf start end)))
  (loop
    (let ((r (sb-sys:with-pinned-objects (buf)
               (%read fd (sb-sys:sap+ (sb-sys:vector-sap buf) start) (- end start)))))
      (cond ((>= r 0) (return r))
            ((= (sys-errno) +eintr+))
            ((= (sys-errno) +eagain+) (zfail "Sys"))
            (t (sys-fail-errno))))))

(defun sys-write-some (fd buf start end)
  "One write(2) of BUF[start..end); bytes written, or nil with errno on error."
  (declare (type octets buf) (type index start end))
  #+win32 (when (win-sock-p fd) (return-from sys-write-some (net-sock-write-some fd buf start end)))
  (loop
    (let ((r (sb-sys:with-pinned-objects (buf)
               (%write fd (sb-sys:sap+ (sb-sys:vector-sap buf) start) (- end start)))))
      (cond ((>= r 0) (return r))
            ((= (sys-errno) +eintr+))
            (t (return nil))))))

(defun sys-write-all (fd data &optional (start 0) (end (length data)))
  "Write all of DATA (octets or a byte string) or signal Zig's error."
  (let ((buf (if (stringp data) (bstr->octets data start end) data))
        (off (if (stringp data) 0 start))
        (lim (if (stringp data) (- end start) end)))
    (loop while (< off lim)
          do (let ((r (sys-write-some fd buf off lim)))
               (unless r (sys-fail-errno))
               (incf off r)))
    nil))

(defun sys-isatty (fd)
  #+win32 (win-console-isatty fd)
  #-win32 (= 1 (%isatty fd)))

(defun sys-ignore-sigpipe ()
  "A peer that closes first must not kill us with SIGPIPE: writes fail
with EPIPE and the connection counts as lost."
  #-win32 (sb-sys:enable-interrupt sb-unix:sigpipe :ignore)
  #+win32 nil)

(defun sys-read-small (path &optional (cap 4096))
  "A small file (sysfs attribute) trimmed of whitespace, or nil."
  (let ((fd (zcatch (sys-open-read path) nil)))
    (when fd
      (unwind-protect
           (let* ((buf (make-octets cap))
                  (n (zcatch (sys-pread-all fd buf) nil)))
             (and n (trim (octets->bstr buf 0 n) '(#\Space #\Tab #\Return #\Newline))))
        (sys-close fd)))))

(defun sys-read-file-octets (path max)
  "Whole file as octets; more than MAX bytes is the error Sys."
  (let ((fd (sys-open-read path)))
    (unwind-protect
         (let* ((size (ignore-errors (sb-posix:lseek fd 0 sb-posix:seek-end)))
                ;; regular files: one buffer of the file's size (+1 to see EOF);
                ;; /proc and pipes report 0 and grow by doubling
                (cap (if (and size (> size 0) (<= size max)) (+ size 1) 65536))
                (buf (make-octets cap)) (off 0))
           (when size (ignore-errors (sb-posix:lseek fd 0 sb-posix:seek-set)))
           (loop
             (when (zerop (- (length buf) off))
               (let ((nb (make-octets (* 2 (length buf)))))
                 (replace nb buf :end2 off)
                 (setf buf nb)))
             (let ((r (sys-read fd buf off)))
               (when (zerop r) (return))
               (incf off r)
               (when (> off max) (zfail "Sys"))))
           (if (= off (length buf)) buf (subseq buf 0 off)))
      (sys-close fd))))

(defun sys-read-file (path max)
  "Whole file as a byte string (Zig readFileAlloc)."
  (octets->bstr (sys-read-file-octets path max)))

(defun sys-fsync (fd)
  "Make a file's data and metadata durable; 0 or -1 like fsync. macOS uses
F_FULLFSYNC (flushes the drive's cache) and falls back to fsync."
  #+win32 (win-crt-commit fd)
  #+darwin
  (when (ignore-errors (sb-posix:fcntl fd 51) t) ; F_FULLFSYNC
    (return-from sys-fsync 0))
  #-win32
  (if (ignore-errors (sb-posix:fsync fd) t) 0 -1))

(defun sys-mkdirp (path)
  (when (>= (length path) 1024) (zfail "NameTooLong"))
  (loop for i from 1 to (length path)
        when (or (= i (length path))
                 (char= (char path i) #\/)
                 #+win32 (char= (char path i) #\\))
          do (let ((p (subseq path 0 i)))
               #+win32
               (unless (and (= i 2) (char= (char p 1) #\:))
                 (handler-case (sb-posix:mkdir p #o700)
                   (sb-posix:syscall-error (c)
                     (unless (= (sb-posix:syscall-errno c) sb-posix:eexist)
                       (sys-fail-errno (sb-posix:syscall-errno c))))))
               #-win32
               (handler-case (sb-posix:mkdir p #o700)
                 (sb-posix:syscall-error (c)
                   (unless (= (sb-posix:syscall-errno c) sb-posix:eexist)
                     (sys-fail-errno (sb-posix:syscall-errno c))))))))

(defun sys-fsync-dir (dir)
  #+win32 (declare (ignore dir))
  #+win32 nil
  #-win32
  (let ((fd (ignore-errors (sb-posix:open dir (logior sb-posix:o-rdonly +sys-o-cloexec+ sb-posix:o-directory)))))
    (when fd
      (sys-fsync fd)
      (sys-close fd))))

(defun sys-rename (from to)
  "Atomically replace TO with FROM."
  #+win32
  (when (zerop (win-move-file-ex-a from to +win-movefile-replace-existing+))
    (zfail "Sys"))
  #-win32
  (sys-posix () (sb-posix:rename from to)))

(defun sys-fsync-path (path)
  (let ((fd #+win32 (sys-open-flags path sb-posix:o-rdwr 0)
            #-win32 (sys-open-read path)))
    (unwind-protect
         (unless (zerop (sys-fsync fd)) (sys-fail-errno))
      (sys-close fd))))

(defun sys-unlink (path)
  (ignore-errors (sb-posix:unlink path))
  nil)

(defun sys-write-atomic (dir name data)
  "Write DATA to dir/name atomically: temp file, fsync, rename, fsync dir."
  (let ((tmp (bstr-concat dir "/.tmp-" name))
        (final (bstr-concat dir "/" name)))
    (when (or (>= (length tmp) 1023) (>= (length final) 1023)) (zfail "NameTooLong"))
    (let ((fd (sys-open-flags tmp (logior sb-posix:o-wronly sb-posix:o-creat sb-posix:o-trunc) #o600))
          (ok nil))
      (unwind-protect
           (progn
             (unwind-protect
                  (progn
                    (sys-write-all fd data)
                    (unless (zerop (sys-fsync fd)) (sys-fail-errno)))
               (sys-close fd))
             (sys-rename tmp final)
             (setf ok t))
        (unless ok (sys-unlink tmp))))
    (sys-fsync-dir dir)))

(defun sys-exists (path)
  (handler-case (progn (sb-posix:access path sb-posix:f-ok) t)
    (sb-posix:syscall-error () nil)))

(defun sys-file-size (path)
  (let ((fd (zcatch (sys-open-read path) nil)))
    (when fd
      (unwind-protect
           (let ((end (ignore-errors (sb-posix:lseek fd 0 sb-posix:seek-end))))
             (and end (>= end 0) end))
        (sys-close fd)))))

#-win32
(sb-alien:define-alien-routine ("stat" %stat) sb-alien:int
  (path sb-alien:c-string) (buf sb-sys:system-area-pointer))

(defun sys-mtime-ns (path)
  "Modification time in ns, or nil (struct stat read at the platform's
st_mtim offset: 48 on macOS arm64/x86_64, 88 on Linux glibc x86_64 and arm64;
arm64's struct stat is laid out differently, but st_mtim lands at 88 on both)."
  #+win32
  (let ((info (make-octets 36)))
    ;; WIN32_FILE_ATTRIBUTE_DATA: attr(0), creation(4..12), access(12..20), write(20..28)
    (when (zerop (sb-sys:with-pinned-objects (info)
                   (win-get-file-attributes-ex-a path 0 (sb-sys:vector-sap info))))
      (return-from sys-mtime-ns nil))
    (let ((ft (win-u64le info 20)))
      (* (- ft +win-filetime-epoch-diff+) 100)))
  #-win32
  (let ((buf (make-octets 256))
        (off #+darwin 48 #+linux 88))
    (sb-sys:with-pinned-objects (buf)
      (unless (zerop (%stat path (sb-sys:vector-sap buf))) (return-from sys-mtime-ns nil)))
    (flet ((rd (o) (let ((v 0)) (loop for i from 7 downto 0 do (setf v (logior (ash v 8) (aref buf (+ o i))))) (i64 v))))
      (+ (* (rd off) 1000000000) (rd (+ off 8))))))

(defun sys-dir-names (path)
  "Entry names of directory PATH (without . and ..), or nil if it cannot be opened.
Returns a second value T when the directory opened."
  (let ((d (handler-case (sb-posix:opendir path) (sb-posix:syscall-error () nil))))
    (if (or (null d) (sb-alien:null-alien d))
        (values nil nil)
        (unwind-protect
             (let ((out '()))
               (loop
                 (let ((ent (handler-case (sb-posix:readdir d) (sb-posix:syscall-error () nil))))
                   (when (or (null ent) (sb-alien:null-alien ent)) (return))
                   (let ((name (sb-posix:dirent-name ent)))
                     (unless (or (string= name ".") (string= name ".."))
                       (push name out)))))
               (values (nreverse out) t))
          (sb-posix:closedir d)))))

(defmacro sys-do-dir ((name path) &body body)
  "Iterate the entry names of PATH (Zig DirIter); nothing if it cannot be opened."
  `(dolist (,name (sys-dir-names ,path)) ,@body))

;;; ------------------------------------------------------------ time

(defun sys-now-ns ()
  #+win32 (win-now-ns)
  #-win32
  (multiple-value-bind (sec nsec) (sb-unix:clock-gettime sb-unix:clock-realtime)
    (+ (* sec 1000000000) nsec)))

(defun sys-now ()
  #+win32 (floor (win-now-ns) 1000000000)
  #-win32
  (values (sb-unix:clock-gettime sb-unix:clock-realtime)))

(defun sys-mono-ns ()
  #+win32 (win-mono-ns)
  #-win32
  (multiple-value-bind (sec nsec) (sb-unix:clock-gettime sb-unix:clock-monotonic)
    (+ (* sec 1000000000) nsec)))

(defun sys-getenv (name)
  (sb-posix:getenv name))

(defun sys-sleep-ms (ms)
  (when (> ms 0) (sleep (/ ms 1000))))

(defun sys-hostname ()
  "gethostname up to the first dot, or \"localhost\"."
  #+win32 (win-hostname)
  #-win32
  (let ((h (ignore-errors (sb-unix:unix-gethostname))))
    (if (null h)
        "localhost"
        (let ((dot (position #\. h))) (if dot (subseq h 0 dot) h)))))

;;; ------------------------------------------------------------ interfaces

#-win32
(progn
  (sb-alien:define-alien-type nil
    (sb-alien:struct ifaddrs
      (next (* (sb-alien:struct ifaddrs)))
      (name sb-alien:c-string)
      (flags sb-alien:unsigned-int)
      (addr (* (sb-alien:array (sb-alien:unsigned 8) 16)))
      (netmask sb-sys:system-area-pointer)
      (ifu sb-sys:system-area-pointer)
      (data sb-sys:system-area-pointer)))

  (sb-alien:define-alien-routine ("getifaddrs" %getifaddrs) sb-alien:int
    (out (* (* (sb-alien:struct ifaddrs)))))
  (sb-alien:define-alien-routine ("freeifaddrs" %freeifaddrs) sb-alien:void
    (p (* (sb-alien:struct ifaddrs)))))

(defun sys-ipv4-list ()
  "(name . dotted-ipv4) for every interface address of family AF_INET."
  #+win32 (win-ipv4-list)
  #-win32
  (sb-alien:with-alien ((head (* (sb-alien:struct ifaddrs))))
    (unless (zerop (%getifaddrs (sb-alien:addr head))) (return-from sys-ipv4-list nil))
    (unwind-protect
         (let ((out '()) (it head))
           (loop until (sb-alien:null-alien it)
                 do (let ((a (sb-alien:slot it 'addr)))
                      (unless (sb-alien:null-alien a)
                        (let* ((arr (sb-alien:deref a))
                               (fam (if +sys-is-macos+ (sb-alien:deref arr 1) (sb-alien:deref arr 0))))
                          (when (= fam 2)
                            (push (cons (sb-alien:slot it 'name)
                                        (format nil "~D.~D.~D.~D" (sb-alien:deref arr 4) (sb-alien:deref arr 5)
                                                (sb-alien:deref arr 6) (sb-alien:deref arr 7)))
                                  out)))))
                    (setf it (sb-alien:slot it 'next)))
           (nreverse out))
      (%freeifaddrs head))))

(defun sys-ipv4-of (name)
  "First IPv4 address of interface NAME as dotted text, or nil."
  (cdr (assoc name (sys-ipv4-list) :test #'string=)))

(defun sys-is-local-addr (addr)
  "True when ADDR (host:port or host) names this machine."
  (let* ((i (position #\: addr :from-end t))
         (host (if i (subseq addr 0 i) addr)))
    (or (string= host "localhost") (starts-with host "127.")
        (and (find host (sys-ipv4-list) :key #'cdr :test #'string=) t))))

;;; ------------------------------------------------------------ numbers

(defun sys-sat-i64 (v)
  "Float to i64 that cannot panic: NaN is 0, out of range saturates."
  (cond ((nanp v) 0)
        ((>= v 9.223372036854775808d18) +max-i64+)
        ((<= v -9.223372036854775808d18) +min-i64+)
        (t (values (truncate v)))))

(defun sys-clamp-usize (v max)
  "Float to usize clamped to [0, max] (NaN is 0)."
  (cond ((or (nanp v) (<= v 0)) 0)
        ((>= v max) max)
        (t (values (truncate v)))))

(defconstant +sys-sane-time+ (ash 1 62))
(defun sys-sane-time (tm)
  (and (> tm (- +sys-sane-time+)) (< tm +sys-sane-time+)))

(defun sys-utf8-prefix (s max)
  "The longest prefix of S of at most MAX bytes that does not end inside a
UTF-8 sequence."
  (if (<= (length s) max)
      s
      (let ((n max))
        (loop while (and (> n 0) (= (logand (char-code (char s n)) #xC0) #x80)) do (decf n))
        (subseq s 0 n))))

(defun sys-fmt-cut (cap s)
  "Zig fmtCut into a CAP-byte buffer: S if it fits, else the longest UTF-8
prefix leaving room for an ellipsis, then the ellipsis."
  (if (<= (length s) cap)
      s
      (let ((ell "…"))
        (if (< cap (length ell))
            (sys-utf8-prefix (subseq s 0 cap) (max 0 (1- cap)))
            (bstr-concat (sys-utf8-prefix (subseq s 0 cap) (- cap (length ell))) ell)))))

;;; ------------------------------------------------------------ output

(defconstant +sys-out-size+ 65536 "CLI output buffer: 64 KiB in every port.")

(defstruct (sys-out (:constructor %make-sys-out))
  (fd 1 :type fixnum)
  (buf (make-array +sys-out-size+ :element-type '(unsigned-byte 8)) :type octets)
  (n 0 :type index))

(defun make-sys-out (&optional (fd 1)) (%make-sys-out :fd fd))

(defun sys-out-flush (o)
  (when (> (sys-out-n o) 0)
    (zcatch (sys-write-all (sys-out-fd o) (sys-out-buf o) 0 (sys-out-n o)))
    (setf (sys-out-n o) 0))
  nil)

(defun sys-out-write (o s)
  "Append the byte string S."
  (declare (type sys-out o) (type string s) (optimize (speed 3) (safety 1)))
  (let ((len (length s)) (buf (sys-out-buf o)))
    (when (> len (- (length buf) (sys-out-n o))) (sys-out-flush o))
    (if (> len (length buf))
        (zcatch (sys-write-all (sys-out-fd o) s))
        (let ((n (sys-out-n o)))
          (declare (type index n))
          (macrolet ((copy (type)
                       `(let ((s s))
                          (declare (type ,type s))
                          (dotimes (i len)
                            (setf (aref buf (+ n i)) (logand #xFF (char-code (aref s i))))))))
            (typecase s
              ((simple-array character (*)) (copy (simple-array character (*))))
              (simple-base-string (copy simple-base-string))
              (t (copy string))))
          (setf (sys-out-n o) (+ n len)))))
  nil)

(defmethod zwrite ((w sys-out) s) (sys-out-write w s))

(defun sys-out-room (o need)
  "Make NEED bytes of room at the end of O's buffer (flushing); its start."
  (declare (type sys-out o) (type index need))
  (when (> need (- (length (sys-out-buf o)) (sys-out-n o))) (sys-out-flush o))
  (sys-out-n o))

;;; zprint's pieces (zigfmt.lisp). On a sys-out they write into its buffer;
;;; other writers get the same text through zwrite.

(defun zw-lit (w s)
  (if (sys-out-p w) (sys-out-write w s) (zwrite w s)))

(defun zw-fill (w ch n)
  (declare (type index n))
  (if (sys-out-p w)
      (loop while (> n 0)
            do (let* ((k (min n 4096)) (p (sys-out-room w k)))
                 (fill (sys-out-buf w) (logand #xFF (char-code ch)) :start p :end (+ p k))
                 (setf (sys-out-n w) (+ p k))
                 (decf n k)))
      (when (> n 0) (zwrite w (make-string n :initial-element ch)))))

(defun zw-s (w v width align fill)
  "{s} of the string V onto W, padded to WIDTH bytes."
  (unless (stringp v) (error "{s} needs a string, got ~S" v))
  (let ((pad (if width (- width (length v)) 0)))
    (if (<= pad 0)
        (zw-lit w v)
        (let ((left (case align (#\< 0) (#\> pad) (t (floor pad 2)))))
          (zw-fill w fill left)
          (zw-lit w v)
          (zw-fill w fill (- pad left))))))

(defun zw-d (w v prec width align fill)
  "{d} of V onto W, padded: an integer or float is formatted straight into
a sys-out's buffer; other values and writers go through strings."
  (if (and (sys-out-p w) (zf-number-p v)
           (or (null width) (<= width 4096))
           (or (null prec) (<= prec +zf-max-prec+)))
      (let* ((p0 (sys-out-room w (+ +zf-float-max+ (or width 0))))
             (buf (sys-out-buf w)))
        (setf (sys-out-n w) (zf-pad buf p0 (zf-put-number buf p0 v prec) width align fill)))
      (zwrite w (zig-render-d v prec width align fill))))

(defmacro sys-eprint (fmt &rest args)
  "Formatted text straight to stderr."
  `(zcatch (sys-write-all 2 (zfmt ,fmt ,@args))))

;;; ------------------------------------------------------------ durations, times

(defun sys-parse-duration (s)
  "30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds; nil when invalid or overflowing."
  (when (zerop (length s)) (return-from sys-parse-duration nil))
  (let ((i 0))
    (loop while (and (< i (length s)) (ascii-digit-p (char s i))) do (incf i))
    (when (zerop i) (return-from sys-parse-duration nil))
    (let* ((n (zcatch (zparse-int (subseq s 0 i) :i64) nil))
           (unit (subseq s i))
           (mult (cond ((or (string= unit "") (string= unit "s")) 1)
                       ((or (string= unit "m") (string= unit "min")) 60)
                       ((string= unit "h") 3600)
                       ((string= unit "d") 86400)
                       ((string= unit "w") (* 7 86400))
                       ((string= unit "mo") (* 30 86400))
                       ((string= unit "y") (* 365 86400)))))
      (when (and n mult)
        (let ((v (* n mult))) (and (typep v 'i64) v))))))

#-win32
(progn
  (sb-alien:define-alien-type nil
    (sb-alien:struct tm
      (sec sb-alien:int) (min sb-alien:int) (hour sb-alien:int) (mday sb-alien:int)
      (mon sb-alien:int) (year sb-alien:int) (wday sb-alien:int) (yday sb-alien:int)
      (isdst sb-alien:int) (gmtoff sb-alien:long) (zone sb-sys:system-area-pointer)))

  (sb-alien:define-alien-routine ("localtime_r" %localtime-r) sb-sys:system-area-pointer
    (tt (* sb-alien:long)) (out (* (sb-alien:struct tm))))
  (sb-alien:define-alien-routine ("mktime" %mktime) sb-alien:long
    (tm (* (sb-alien:struct tm)))))

#+win32
(progn
  (sb-alien:define-alien-routine ("_localtime64_s" %win-localtime64-s) sb-alien:int
    (out sb-sys:system-area-pointer) (tt sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("_mktime64" %win-mktime64) (sb-alien:signed 64)
    (tm sb-sys:system-area-pointer)))

(defstruct sys-tm (sec 0) (min 0) (hour 0) (mday 0) (mon 0) (year 0) (wday 0) (yday 0) (isdst 0) (gmtoff 0))

(defun sys-local-tm (tm)
  "localtime_r of TM clamped to years 0..9999."
  #+win32
  ;; Windows _localtime64_s supports 1970-01-01..3000-12-31; clamp safely
  (let* ((tt (max 0 (min tm 32535215999)))
         (tb (make-octets 8))
         (out (make-octets 36)))
    (win-set-u64le tb 0 (ldb (cl:byte 64 0) tt))
    (sb-sys:with-pinned-objects (tb out)
      (%win-localtime64-s (sb-sys:vector-sap out) (sb-sys:vector-sap tb)))
    (flet ((i32at (o) (i32 (win-u32le out o))))
      (make-sys-tm :sec (i32at 0) :min (i32at 4) :hour (i32at 8) :mday (i32at 12)
                   :mon (i32at 16) :year (i32at 20) :wday (i32at 24) :yday (i32at 28)
                   :isdst (i32at 32) :gmtoff 0)))
  #-win32
  (let ((tt (max (+ -62167219200 86400) (min tm (- 253402300799 86400)))))
    (sb-alien:with-alien ((tv sb-alien:long tt) (out (sb-alien:struct tm)))
      (%localtime-r (sb-alien:addr tv) (sb-alien:addr out))
      (make-sys-tm :sec (sb-alien:slot out 'sec) :min (sb-alien:slot out 'min)
                   :hour (sb-alien:slot out 'hour) :mday (sb-alien:slot out 'mday)
                   :mon (sb-alien:slot out 'mon) :year (sb-alien:slot out 'year)
                   :wday (sb-alien:slot out 'wday) :yday (sb-alien:slot out 'yday)
                   :isdst (sb-alien:slot out 'isdst) :gmtoff (sb-alien:slot out 'gmtoff)))))

(defun sys-mktime (year mon mday hour min sec &optional (isdst -1))
  "mktime of a local time (YEAR is years since 1900, MON 0-based)."
  #+win32
  (let ((tm (make-octets 36)))
    (win-set-u32le tm 0 (ldb (cl:byte 32 0) sec))
    (win-set-u32le tm 4 (ldb (cl:byte 32 0) min))
    (win-set-u32le tm 8 (ldb (cl:byte 32 0) hour))
    (win-set-u32le tm 12 (ldb (cl:byte 32 0) mday))
    (win-set-u32le tm 16 (ldb (cl:byte 32 0) mon))
    (win-set-u32le tm 20 (ldb (cl:byte 32 0) year))
    (win-set-u32le tm 32 (ldb (cl:byte 32 0) isdst))
    (sb-sys:with-pinned-objects (tm)
      (%win-mktime64 (sb-sys:vector-sap tm))))
  #-win32
  (sb-alien:with-alien ((tm (sb-alien:struct tm)))
    (setf (sb-alien:slot tm 'sec) sec (sb-alien:slot tm 'min) min (sb-alien:slot tm 'hour) hour
          (sb-alien:slot tm 'mday) mday (sb-alien:slot tm 'mon) mon (sb-alien:slot tm 'year) year
          (sb-alien:slot tm 'wday) 0 (sb-alien:slot tm 'yday) 0 (sb-alien:slot tm 'isdst) isdst
          (sb-alien:slot tm 'gmtoff) 0 (sb-alien:slot tm 'zone) (sb-sys:int-sap 0))
    (%mktime (sb-alien:addr tm))))

(defun sys-fmt-local (tm)
  "\"2026-12-06 14:05\" in local time."
  (let ((x (sys-local-tm tm)))
    (format nil "~4,'0D-~2,'0D-~2,'0D ~2,'0D:~2,'0D" (+ (sys-tm-year x) 1900) (1+ (sys-tm-mon x))
            (sys-tm-mday x) (sys-tm-hour x) (sys-tm-min x))))

(defun sys-parse-time (s now-s)
  "Epoch seconds, a duration back from NOW-S, YYYY-MM-DD or YYYY-MM-DDTHH:MM[:SS] (local)."
  (let ((d (sys-parse-duration s)))
    (when d
      (return-from sys-parse-time
        (if (and (null (index-of-any s "smhdwy")) (> d 1000000000)) d (- now-s d)))))
  (when (or (< (length s) 10) (char/= (char s 4) #\-) (char/= (char s 7) #\-))
    (return-from sys-parse-time nil))
  (flet ((num (a b) (zcatch (zparse-int (subseq s a b) :i32) (return-from sys-parse-time nil))))
    (let ((year (- (num 0 4) 1900)) (mon (1- (num 5 7))) (mday (num 8 10)) (hour 0) (min 0) (sec 0))
      (when (and (>= (length s) 16) (member (char s 10) '(#\T #\Space)))
        (setf hour (num 11 13) min (num 14 16))
        (when (>= (length s) 19)
          (setf sec (zcatch (zparse-int (subseq s 17 19) :i32) 0))))
      (sys-mktime year mon mday hour min sec))))

(defun sys-human-bytes (n)
  (let ((units #("B" "KiB" "MiB" "GiB" "TiB")) (v n) (i 0))
    (loop while (and (>= (abs v) 1024) (< (1+ i) (length units)))
          do (setf v (/ v 1024)) (incf i))
    (if (zerop i)
        (zfmt "{d:.0} B" v)
        (zfmt "{d:.1} {s}" v (svref units i)))))

;;; ------------------------------------------------------------ dlopen

#-win32
(progn
  (sb-alien:define-alien-routine ("dlopen" %dlopen) sb-sys:system-area-pointer
    (path sb-alien:c-string) (mode sb-alien:int))
  (sb-alien:define-alien-routine ("dlsym" %dlsym) sb-sys:system-area-pointer
    (handle sb-sys:system-area-pointer) (name sb-alien:c-string))
  (sb-alien:define-alien-routine ("dlclose" %dlclose) sb-alien:int
    (handle sb-sys:system-area-pointer)))

(defun sys-dlopen (path)
  "dlopen(path, RTLD_NOW|RTLD_LOCAL) as a SAP, or nil."
  (let ((h #+win32 (win-load-library-a path) #-win32 (%dlopen path 2)))
    (if (zerop (sb-sys:sap-int h)) nil h)))

(defun sys-dlsym (handle name)
  "Symbol address as a SAP, or nil."
  (let ((p #+win32 (win-get-proc-address handle name) #-win32 (%dlsym handle name)))
    (if (zerop (sb-sys:sap-int p)) nil p)))

(defun sys-dlclose (handle)
  #+win32 (win-free-library handle)
  #-win32 (%dlclose handle))

;;; ------------------------------------------------------------ threads

(defun sys-spawn-thread (fn name)
  "Start a thread running FN with Zig's float semantics and byte-string
encodings (SBCL threads start with default float traps)."
  (sb-thread:make-thread (lambda ()
                           (disable-float-traps)
                           (funcall fn))
                         :name name))
