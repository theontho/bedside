;;;; proto.lisp: daemon wire protocol, read-only (port of zig/src/proto.zig;
;;;; docs/PROTOCOL.md).
;;;;
;;;; Frame: u32 LE length N, then N bytes: u8 type, payload. All integers LE.
;;;; Strings: u16 LE length + bytes.

(in-package :vitals)

(defconstant +proto-max-frame+ (ash 16 20))
(defconstant +proto-version+ 1)
(defconstant +proto-port-default+ 7788)
(defconstant +proto-none+ +min-i32+)

;;; Request types (Zig enum Req)
(defconstant +req-info+ (char-code #\i))
(defconstant +req-subscribe+ (char-code #\s))
(defconstant +req-query+ (char-code #\q))
(defconstant +req-jobs+ (char-code #\j))
(defconstant +req-job-series+ (char-code #\k))
(defconstant +req-procs+ (char-code #\p))
(defconstant +req-sensors+ (char-code #\n))

;;; Response types (Zig enum Resp)
(defconstant +resp-info+ (char-code #\I))
(defconstant +resp-directory+ (char-code #\D))
(defconstant +resp-live+ (char-code #\L))
(defconstant +resp-result+ (char-code #\R))
(defconstant +resp-jobs+ (char-code #\J))
(defconstant +resp-procs+ (char-code #\P))
(defconstant +resp-sensors+ (char-code #\N))
(defconstant +resp-err+ (char-code #\E))

(defun proto-begin (b ty)
  "Start a frame of TY in B; returns the offset to pass to PROTO-END."
  (let ((at (codec-buf-len b)))
    (codec-buf-int b 4 0)
    (codec-buf-byte b ty)
    at))

(defun proto-end (b at)
  (codec-buf-set-int b at 4 (- (codec-buf-len b) at 4)))

(defun proto-str16 (b s)
  (let ((n (min (length s) 65535)))
    (codec-buf-int b 2 n)
    (codec-buf-bytes b s 0 n)))

(defun proto-read-str16 (r)
  "A u16-length string as a byte string."
  (let ((n (codec-reader-int r 2)))
    (when (> n (codec-reader-rest r)) (zfail "Corrupt"))
    (let ((p (codec-reader-pos r)))
      (incf (codec-reader-pos r) n)
      (octets->bstr (codec-reader-data r) p (+ p n)))))

(defun proto-clamp32 (v)
  (max (1+ +min-i32+) (min +max-i32+ v)))

(defun proto-encode-result (b res)
  "Encode a query result ('R')."
  (let ((at (proto-begin b +resp-result+)))
    (codec-buf-int b 8 (store-result-start res))
    (codec-buf-int b 4 (store-result-step res))
    (codec-buf-int b 4 (store-result-nb res))
    (proto-str16 b (store-result-tier res))
    (codec-buf-int b 2 (length (store-result-series res)))
    (loop for s across (store-result-series res)
          do (proto-str16 b (store-series-result-name s))
             (codec-buf-int b 4 (if (zerop (store-series-result-scale s)) 1 (store-series-result-scale s)))
             (loop for a across (store-series-result-aggs s)
                   do (if (zerop (store-agg-n a))
                          (progn (codec-buf-int b 4 0)
                                 (codec-buf-int b 4 +proto-none+)
                                 (codec-buf-int b 4 +proto-none+)
                                 (codec-buf-int b 4 +proto-none+))
                          (progn (codec-buf-int b 4 (min (store-agg-n a) +max-i32+))
                                 (codec-buf-int b 4 (proto-clamp32 (store-agg-min a)))
                                 (codec-buf-int b 4 (proto-clamp32 (sys-sat-i64 (zround (store-agg-avg a)))))
                                 (codec-buf-int b 4 (proto-clamp32 (store-agg-max a)))))))
    (proto-end b at)))

;;; Decoded 'R' frame. Values are scaled integers; +proto-none+ where n = 0.
;;; Buckets are stored flat: B holds n, min, avg, max for each bucket in a
;;; (signed-byte 32) vector of 4*nb entries (Zig: []Bucket).
(defstruct proto-rseries
  (name "" :type simple-string)
  (scale 1 :type u32)
  (b (make-array 0 :element-type '(signed-byte 32)) :type (simple-array (signed-byte 32) (*))))

(declaim (inline proto-bucket-n proto-bucket-min proto-bucket-avg proto-bucket-max))
(defun proto-bucket-n (s i) (aref (proto-rseries-b s) (* 4 i)))
(defun proto-bucket-min (s i) (aref (proto-rseries-b s) (+ 1 (* 4 i))))
(defun proto-bucket-avg (s i) (aref (proto-rseries-b s) (+ 2 (* 4 i))))
(defun proto-bucket-max (s i) (aref (proto-rseries-b s) (+ 3 (* 4 i))))
(defun proto-rseries-nb (s) (floor (length (proto-rseries-b s)) 4))

(defstruct proto-rframe
  (start 0 :type i64)
  (step 0 :type u32)
  (nb 0 :type u32)
  (tier "" :type simple-string)
  (series #() :type simple-vector))     ; of proto-rseries

(defun proto-rframe-find (f name)
  (find name (proto-rframe-series f) :key #'proto-rseries-name :test #'string=))

(defun proto-decode-result (payload &optional (start 0) (end (length payload)))
  "Decode an 'R' payload (after the type byte)."
  (let* ((r (make-codec-reader payload start end))
         (fstart (codec-reader-int r 8 t))
         (step (codec-reader-int r 4))
         (nb (codec-reader-int r 4))
         (tier (proto-read-str16 r))
         (ns (codec-reader-int r 2))
         (series (make-array ns)))
    (dotimes (k ns)
      (let* ((name (proto-read-str16 r))
             (scale (codec-reader-int r 4)))
        (when (> (* nb 16) (codec-reader-rest r)) (zfail "Corrupt"))
        (let ((b (make-array (* 4 nb) :element-type '(signed-byte 32)))
              (d (codec-reader-data r))
              (p (codec-reader-pos r)))
          (dotimes (i (* 4 nb))
            (let ((o (+ p (* 4 i))))
              (setf (aref b i) (i32 (logior (aref d o) (ash (aref d (+ o 1)) 8)
                                            (ash (aref d (+ o 2)) 16) (ash (aref d (+ o 3)) 24))))))
          (incf (codec-reader-pos r) (* 16 nb))
          (setf (svref series k) (make-proto-rseries :name name :scale scale :b b)))))
    (make-proto-rframe :start fstart :step step :nb nb :tier tier :series series)))

(defun proto-encode-query (b start stop step names)
  (let ((at (proto-begin b +req-query+)))
    (codec-buf-int b 8 start)
    (codec-buf-int b 8 stop)
    (codec-buf-int b 4 step)
    (codec-buf-int b 2 (length names))
    (map nil (lambda (n) (proto-str16 b n)) names)
    (proto-end b at)))

(defun proto-check-query (start stop step names)
  "Validate a client's query before any arithmetic on it (BadRange, TooLarge)."
  (when (or (not (sys-sane-time start)) (not (sys-sane-time stop)) (<= stop start))
    (zfail "BadRange"))
  (let* ((span (- stop start))
         (st (max step 1)))
    (when (> (floor span st) 200000) (zfail "BadRange"))
    (let ((nb (ceiling span st))
          (size (+ 1 8 4 4 2 3 2)))
      (map nil (lambda (nm) (incf size (+ 2 (length nm) 4 (* nb 16)))) names)
      (when (> size +proto-max-frame+) (zfail "TooLarge"))))
  nil)

;;; ------------------------------------------------------------ connections

(defun proto-connect (addr)
  "Connect to \"unix:/path\", \"/path\", \"\\\\.\\pipe\\...\" or \"host:port\" (default port 7788);
a descriptor, or the errors Resolve, Connect, NameTooLong."
  (let ((path (if (starts-with addr "unix:") (subseq addr 5) addr)))
    (when #+win32 (win-local-addr-p path)
          #-win32 (and (plusp (length path)) (member (char path 0) '(#\/ #\.)))
      (return-from proto-connect (proto-connect-unix path)))
    (let* ((colon (position #\: addr :from-end t))
           (host (if colon (subseq addr 0 colon) addr))
           (port (if colon (subseq addr (1+ colon)) "7788"))
           (host (string-trim "[]" host)))
      (when (>= (length host) 256) (zfail "NameTooLong"))
      (when (>= (length port) 16) (zfail "NameTooLong"))
      (let ((ais (net-resolve host port)))
        (unless ais (zfail "Resolve"))
        (dolist (ai ais)
          (let ((fd (net-socket (net-addr-family ai))))
            (when fd
              (when (net-connect-timeout fd (net-addr-sa ai) 3000)
                (return-from proto-connect fd))
              (sys-close fd))))
        (zfail "Connect")))))

(defun proto-connect-unix (path)
  #+win32 (win-pipe-connect path)
  #-win32
  (let ((sa (net-sockaddr-un path))
        (fd (net-socket +af-unix+)))
    (unless fd (zfail "Connect"))
    (unless (zerop (net-connect-raw fd sa))
      (sys-close fd)
      (zfail "Connect"))
    fd))

;;; Blocking frame reader for clients.
(defstruct (proto-conn (:constructor make-proto-conn (fd)))
  (fd -1 :type fixnum)
  (in (make-octets 65536) :type octets)
  (len 0 :type index)                   ; bytes buffered in IN
  (start 0 :type index)                 ; start of the unread part
  ;; a write failed (EPIPE: the daemon closed first): the connection is
  ;; lost even if nothing has been read from it yet
  (broken nil))

(defun proto-conn-deinit (cn)
  (sys-close (proto-conn-fd cn)))

(defun proto-conn-send (cn data)
  "Send octets or a byte string; on failure mark the connection broken and
signal the error."
  (handler-case (sys-write-all (proto-conn-fd cn) data)
    (zig-error (c)
      (setf (proto-conn-broken cn) t)
      (error c))))

(defun proto-conn-poll (cn)
  "The next complete buffered frame as (values type payload-start
payload-end) into (proto-conn-in cn), or nil. Corrupt for a bad length."
  (let* ((in (proto-conn-in cn))
         (s (proto-conn-start cn))
         (avail (- (proto-conn-len cn) s)))
    (when (< avail 4) (return-from proto-conn-poll nil))
    (let ((n (logior (aref in s) (ash (aref in (+ s 1)) 8) (ash (aref in (+ s 2)) 16) (ash (aref in (+ s 3)) 24))))
      (when (or (zerop n) (> n +proto-max-frame+)) (zfail "Corrupt"))
      (when (< avail (+ 4 n)) (return-from proto-conn-poll nil))
      (setf (proto-conn-start cn) (+ s 4 n))
      (values (aref in (+ s 4)) (+ s 5) (+ s 4 n)))))

(defun proto-conn-fill (cn timeout-ms)
  "Read more bytes (call when PROTO-CONN-POLL returned nil). Invalidates
earlier payload offsets. False on EOF; Timeout or Interrupted errors."
  (let ((s (proto-conn-start cn)))
    (when (> s 0)
      (let ((rest (- (proto-conn-len cn) s)))
        (replace (proto-conn-in cn) (proto-conn-in cn) :start1 0 :start2 s :end2 (proto-conn-len cn))
        (setf (proto-conn-len cn) rest (proto-conn-start cn) 0))))
  (multiple-value-bind (pr rev) (net-poll1 (proto-conn-fd cn) +pollin+ timeout-ms)
    (declare (ignore rev))
    (when (zerop pr) (zfail "Timeout"))
    (when (< pr 0) (zfail "Interrupted")))
  (when (< (- (length (proto-conn-in cn)) (proto-conn-len cn)) 65536)
    (let ((nb (make-octets (+ (proto-conn-len cn) 65536 (length (proto-conn-in cn))))))
      (replace nb (proto-conn-in cn) :end2 (proto-conn-len cn))
      (setf (proto-conn-in cn) nb)))
  (let ((k (zcatch (sys-read (proto-conn-fd cn) (proto-conn-in cn) (proto-conn-len cn)) -1)))
    (when (<= k 0) (return-from proto-conn-fill nil))
    (incf (proto-conn-len cn) k)
    t))

(defun proto-conn-await (cn want timeout-ms)
  "Wait for a frame of type WANT (skipping others), returning a copy of its
payload as octets. ServerError (after printing it) for an 'E' frame,
Closed at EOF."
  (loop
    (loop
      (multiple-value-bind (ty ps pe) (proto-conn-poll cn)
        (unless ty (return))
        (when (= ty want) (return-from proto-conn-await (subseq (proto-conn-in cn) ps pe)))
        (when (= ty +resp-err+)
          (sys-eprint "vitals: server error: {s}\n" (octets->bstr (proto-conn-in cn) ps pe))
          (zfail "ServerError"))))
    (unless (proto-conn-fill cn timeout-ms) (zfail "Closed"))))
