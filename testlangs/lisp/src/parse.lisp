;;;; parse.lisp: allocation-free parsers for /proc and /sys text (port of
;;;; zig/src/parse.zig). Fixture-tested in tests/test-parse.lisp.
;;;;
;;;; Every parser takes TEXT as a byte string or as OCTETS, with an optional
;;;; END (the filled length of a reused buffer). The collector's hot path
;;;; passes the octets it pread into, so a sample parses /proc in place: no
;;;; string per line or per field, integers read straight from the bytes.
;;;; A byte string (tests, the job tracker) is converted once on entry.

(in-package :vitals)

;;; ------------------------------------------------------------ byte helpers

(declaim (inline parse-octets parse-ws-p parse-skip-ws parse-tok-end parse-line-end))

(defun parse-octets (text)
  "TEXT as octets: octets as they are, a byte string converted."
  (if (typep text 'octets) text (bstr->octets text)))

(defun parse-ws-p (b)
  (declare (type u8 b))
  (or (= b 32) (= b 9)))

(defun parse-skip-ws (buf i end)
  "First index at or after I that is not a space or tab (std.mem.tokenizeAny \" \\t\")."
  (declare (type octets buf) (type index i end) (optimize (speed 3) (safety 1)))
  (loop while (and (< i end) (parse-ws-p (aref buf i))) do (incf i))
  i)

(defun parse-tok-end (buf i end)
  (declare (type octets buf) (type index i end) (optimize (speed 3) (safety 1)))
  (loop while (and (< i end) (not (parse-ws-p (aref buf i)))) do (incf i))
  i)

(defun parse-line-end (buf i end)
  "Index of the next newline at or after I, or END."
  (declare (type octets buf) (type index i end) (optimize (speed 3) (safety 1)))
  (loop while (and (< i end) (/= (aref buf i) 10)) do (incf i))
  i)

(defmacro parse-do-lines ((buf start end text-end) &body body)
  "std.mem.splitScalar(text, '\\n'): run BODY with START/END bound to each
line (the piece after a final newline included, as Zig yields it)."
  (let ((pos (gensym "POS")) (te (gensym "TE")))
    `(let ((,pos 0) (,te ,text-end))
       (declare (type index ,pos ,te))
       (loop
         (let* ((,start ,pos)
                (,end (parse-line-end ,buf ,pos ,te)))
           (declare (type index ,start ,end) (ignorable ,start))
           (block line ,@body)
           (when (>= ,end ,te) (return))
           (setf ,pos (1+ ,end)))))))

(defmacro parse-next-field ((s e) (buf pos end) &body on-none)
  "Zig `fields(...).next() orelse ...`: bind S/E to the next token after
POS (a place, advanced past it); with no token left run ON-NONE."
  `(progn
     (setf ,s (parse-skip-ws ,buf ,pos ,end))
     (when (>= ,s ,end) ,@on-none)
     (setf ,e (parse-tok-end ,buf ,s ,end)
           ,pos ,e)))

(declaim (inline parse-bytes= parse-bytes-prefix-p))
(defun parse-bytes= (buf s e str)
  "BUF[s..e) equals the byte string STR."
  (declare (type octets buf) (type index s e) (type simple-string str)
           (optimize (speed 3) (safety 1)))
  (and (= (- e s) (length str))
       (loop for i of-type index from s below e
             for j of-type index from 0
             always (= (aref buf i) (char-code (schar str j))))))

(defun parse-bytes-prefix-p (buf s e str)
  "BUF[s..e) starts with STR."
  (declare (type octets buf) (type index s e) (type simple-string str)
           (optimize (speed 3) (safety 1)))
  (and (>= (- e s) (length str))
       (loop for j of-type index from 0 below (length str)
             always (= (aref buf (+ s j)) (char-code (schar str j))))))

(defun parse-u64-bytes (buf s e)
  "parseU64 of BUF[s..e): std.fmt.parseInt(u64, _, 10), or nil. Plain
digits are read in place; anything else (sign, underscores, overflow)
goes through the exact Zig parser."
  (declare (type octets buf) (type index s e) (optimize (speed 3) (safety 1)))
  (cond ((>= s e) nil)
        ((and (<= (- e s) 19)
              (loop for i of-type index from s below e
                    always (<= 48 (aref buf i) 57)))
         (let ((v 0))
           (declare (type (unsigned-byte 64) v))
           (loop for i of-type index from s below e
                 do (setf v (+ (* v 10) (- (aref buf i) 48))))
           v))
        (t (zcatch (zparse-int (octets->bstr buf s e) :u64) nil))))

(defun parse-trim-bounds (buf s e chars)
  "std.mem.trim of BUF[s..e) by the bytes in CHARS: (values s e)."
  (declare (type octets buf) (type index s e) (type simple-string chars))
  (loop while (and (< s e) (find (code-char (aref buf s)) chars)) do (incf s))
  (loop while (and (> e s) (find (code-char (aref buf (1- e))) chars)) do (decf e))
  (values s e))

(defun parse-i64-bytes (buf s e)
  "parseI64 of BUF[s..e): trimmed of \" \\n\\t\", std.fmt.parseInt(i64), or nil."
  (declare (type octets buf) (type index s e) (optimize (speed 3) (safety 1)))
  (multiple-value-bind (s e) (parse-trim-bounds buf s e (coerce '(#\Space #\Newline #\Tab) 'simple-string))
    (declare (type index s e))
    (let ((neg (and (< s e) (= (aref buf s) 45))))
      (if (and (< s e) (<= (- e s) 19)
               (loop for i of-type index from (if neg (1+ s) s) below e
                     always (<= 48 (aref buf i) 57))
               (< (if neg (1+ s) s) e))
          (let ((v 0))
            (declare (type (unsigned-byte 64) v))
            (loop for i of-type index from (if neg (1+ s) s) below e
                  do (setf v (+ (* v 10) (- (aref buf i) 48))))
            (if neg (- v) v))
          (zcatch (zparse-int (octets->bstr buf s e) :i64) nil)))))

(defun parse-f64-bytes (buf s e)
  "std.fmt.parseFloat(f64) of BUF[s..e), or nil. \"d+.d+\" (load averages,
MHz, PSI averages) is computed exactly in place; the rest through the
exact Zig parser."
  (declare (type octets buf) (type index s e) (optimize (speed 3) (safety 1)))
  (let ((mant 0) (frac 0) (dot nil) (ok (< s e)) (ndig 0))
    (declare (type (unsigned-byte 62) mant) (type fixnum frac ndig))
    (loop for i of-type index from s below e
          for c = (aref buf i)
          do (cond ((<= 48 c 57)
                    (when (>= ndig 15) (setf ok nil) (return))
                    (setf mant (+ (* mant 10) (- c 48)))
                    (incf ndig)
                    (when dot (incf frac)))
                   ((and (= c 46) (not dot)) (setf dot t))
                   (t (setf ok nil) (return))))
    (if (and ok (> ndig 0) (<= frac 15))
        ;; both exact (mant < 2^53, 10^frac <= 10^22): the quotient is
        ;; correctly rounded, as the full parser's result is
        (/ (coerce mant 'double-float)
           (the double-float (svref #.(coerce (loop for k from 0 to 22 collect (coerce (expt 10 k) 'double-float)) 'simple-vector) frac)))
        (zcatch (zparse-float (octets->bstr buf s e)) nil))))

;;; ------------------------------------------------------------ numbers

(declaim (inline parse-z))
(defun parse-z (s cap)
  "Zig sys.fmtz/sys.z into a CAP-byte buffer: S when it fits with its NUL
terminator, else nil (the Zig caller's `catch continue/return`)."
  (and (< (length s) cap) s))

(defun parse-parse-u64 (s)
  "std.fmt.parseInt(u64, s, 10) or nil."
  (if (typep s 'octets)
      (parse-u64-bytes s 0 (length s))
      (let ((n (length s)))
        (if (and (< 0 n 20) (every #'ascii-digit-p s))
            (parse-integer s)
            (zcatch (zparse-int s :u64) nil)))))

(defun parse-parse-i64 (s)
  "Trimmed of \" \\n\\t\", std.fmt.parseInt(i64) or nil."
  (let ((b (parse-octets s))) (parse-i64-bytes b 0 (length b))))

(sb-alien:define-alien-routine ("log10" %parse-log10) sb-alien:double (x sb-alien:double))

(defun parse-sig (v digits)
  "Round to DIGITS significant figures (rates rarely need more; it compresses)."
  (declare (type double-float v))
  (if (not (> v 0d0))
      0d0
      (let* ((mag (+ (zfloor (%parse-log10 v)) 1d0))
             (p (parse-pow10 (- mag (f64 digits)))))
        (if (<= p 1d0)
            (zround v)
            (* (zround (/ v p)) p)))))

(defun parse-pow10 (e)
  "std.math.pow(f64, 10, E) for an integral E (exact up to 10^22)."
  (declare (type double-float e))
  (cond ((not (finitep e)) (if (> e 0) +inf+ 0d0))
        ((> e 400d0) +inf+)
        ((< e -400d0) 0d0)
        (t (float-from-rational (expt 10 (truncate e))))))

;;; ------------------------------------------------------------ lines/fields

(defun parse-lines (text)
  "std.mem.splitScalar(text, '\\n') as a list of strings (not for hot paths)."
  (split-scalar (if (stringp text) text (octets->bstr text)) #\Newline))

(defun parse-fields (line)
  "std.mem.tokenizeAny(line, \" \\t\") as a list of strings (not for hot paths)."
  (tokenize-any (if (stringp line) line (octets->bstr line)) (coerce '(#\Space #\Tab) 'string)))

;;; ---------------------------------------------------------------- /proc/stat

(deftype parse-cpu-ticks () '(simple-array (unsigned-byte 64) (8)))

(defun parse-make-cpu-ticks ()
  "CpuTicks: user nice system idle iowait irq softirq steal."
  (make-array 8 :element-type '(unsigned-byte 64) :initial-element 0))

(defstruct (parse-stat (:constructor make-parse-stat ()))
  (total (parse-make-cpu-ticks) :type parse-cpu-ticks)
  (ncores 0 :type index)
  (procs-running 0 :type u64)
  (procs-blocked 0 :type u64)
  (forks 0 :type u64))

(defun parse-parse-stat (text cores &optional end out)
  "Parse /proc/stat; per-core ticks go into CORES (a vector of CpuTicks,
up to its length). OUT, when given, is a parse-stat to fill (reused)."
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (st (or out (make-parse-stat))))
    (declare (type octets buf) (type index end) (type parse-stat st) (type simple-vector cores))
    (fill (parse-stat-total st) 0)
    (setf (parse-stat-ncores st) 0 (parse-stat-procs-running st) 0
          (parse-stat-procs-blocked st) 0 (parse-stat-forks st) 0)
    (parse-do-lines (buf ls le end)
      (cond
        ((parse-bytes-prefix-p buf ls le "cpu")
         (let ((pos ls) (s 0) (e 0))
           (declare (type index pos s e))
           (parse-next-field (s e) (buf pos le) (return-from line))
           (let* ((name-len (- e s))
                  (ticks (cond ((= name-len 3) (parse-stat-total st))
                               ((< (parse-stat-ncores st) (length cores))
                                (svref cores (parse-stat-ncores st)))
                               (t nil))))
             (when ticks
               (let ((ticks ticks))
                 (declare (type parse-cpu-ticks ticks))
                 (dotimes (k 8)
                   (setf s (parse-skip-ws buf pos le))
                   (if (>= s le)
                       (setf (aref ticks k) 0)
                       (progn (setf e (parse-tok-end buf s le) pos e)
                              (setf (aref ticks k) (or (parse-u64-bytes buf s e) 0))))))
               (unless (= name-len 3) (incf (parse-stat-ncores st)))))))
        ((parse-bytes-prefix-p buf ls le "procs_running ")
         (setf (parse-stat-procs-running st) (or (parse-u64-bytes buf (+ ls 14) le) 0)))
        ((parse-bytes-prefix-p buf ls le "procs_blocked ")
         (setf (parse-stat-procs-blocked st) (or (parse-u64-bytes buf (+ ls 14) le) 0)))
        ((parse-bytes-prefix-p buf ls le "processes ")
         (setf (parse-stat-forks st) (or (parse-u64-bytes buf (+ ls 10) le) 0)))))
    st))

(defstruct parse-cpu-split
  (busy 0d0 :type double-float) (usr 0d0 :type double-float) (sys 0d0 :type double-float)
  (iow 0d0 :type double-float) (nice 0d0 :type double-float) (steal 0d0 :type double-float))

(defun parse-cpu-busy (prev cur)
  "cpuSplit's busy figure alone, or nil (no struct: the per-core hot path)."
  (declare (type parse-cpu-ticks prev cur) (optimize (speed 3) (safety 1)))
  (let ((total 0d0) (d3 0d0) (d4 0d0))
    (declare (type double-float total d3 d4))
    (dotimes (i 8)
      (let ((d (if (>= (aref cur i) (aref prev i))
                   (coerce (- (aref cur i) (aref prev i)) 'double-float)
                   0d0)))
        (declare (type double-float d))
        (when (= i 3) (setf d3 d))
        (when (= i 4) (setf d4 d))
        (setf total (+ total d))))
    (if (<= total 0d0)
        nil
        (* (- total d3 d4) (/ 100d0 total)))))

(defun parse-cpu-split (prev cur)
  (declare (type parse-cpu-ticks prev cur) (optimize (speed 3) (safety 1)))
  (let ((d (make-array 8 :element-type 'double-float :initial-element 0d0))
        (total 0d0))
    (declare (type double-float total) (dynamic-extent d))
    (dotimes (i 8)
      (setf (aref d i) (if (>= (aref cur i) (aref prev i))
                           (coerce (- (aref cur i) (aref prev i)) 'double-float)
                           0d0))
      (setf total (+ total (aref d i))))
    (if (<= total 0d0)
        nil
        (let ((k (/ 100d0 total)))
          (make-parse-cpu-split
           :busy (* (- total (aref d 3) (aref d 4)) k)
           :usr (* (aref d 0) k)
           :sys (* (+ (aref d 2) (aref d 5) (aref d 6)) k)
           :iow (* (aref d 4) k)
           :nice (* (aref d 1) k)
           :steal (* (aref d 7) k))))))

;;; ---------------------------------------------------------------- meminfo

(defstruct (parse-mem-info (:constructor make-parse-mem-info ()))
  (total 0 :type u64) (free 0 :type u64) (available 0 :type u64) (buffers 0 :type u64)
  (cached 0 :type u64) (sreclaimable 0 :type u64) (swap-total 0 :type u64)
  (swap-free 0 :type u64) (sunreclaim 0 :type u64) (kernel-stack 0 :type u64)
  (page-tables 0 :type u64) (percpu 0 :type u64))

(defun parse-mem-info-wired (m)
  "Kernel memory that cannot be reclaimed (kB): the Linux \"wired\"."
  (sat+u64 (sat+u64 (sat+u64 (parse-mem-info-sunreclaim m) (parse-mem-info-kernel-stack m))
                    (parse-mem-info-page-tables m))
           (parse-mem-info-percpu m)))

(defun parse-parse-meminfo (text &optional end out)
  "Values in kB."
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (m (or out (make-parse-mem-info))))
    (declare (type octets buf) (type index end) (type parse-mem-info m))
    (when out
      (setf (parse-mem-info-total m) 0 (parse-mem-info-free m) 0 (parse-mem-info-available m) 0
            (parse-mem-info-buffers m) 0 (parse-mem-info-cached m) 0 (parse-mem-info-sreclaimable m) 0
            (parse-mem-info-swap-total m) 0 (parse-mem-info-swap-free m) 0 (parse-mem-info-sunreclaim m) 0
            (parse-mem-info-kernel-stack m) 0 (parse-mem-info-page-tables m) 0 (parse-mem-info-percpu m) 0))
    (parse-do-lines (buf ls le end)
      (let ((colon (loop for i of-type index from ls below le
                         when (= (aref buf i) 58) return i)))
        (unless colon (return-from line))
        (let ((pos (1+ colon)) (s 0) (e 0))
          (declare (type index pos s e))
          (parse-next-field (s e) (buf pos le) (return-from line))
          (let ((v (parse-u64-bytes buf s e)))
            (unless v (return-from line))
            (macrolet ((key (&rest pairs)
                         `(cond ,@(loop for (k acc) on pairs by #'cddr
                                        collect `((parse-bytes= buf ls colon ,k) (setf (,acc m) v))))))
              (key "MemTotal" parse-mem-info-total "MemFree" parse-mem-info-free
                   "MemAvailable" parse-mem-info-available "Buffers" parse-mem-info-buffers
                   "Cached" parse-mem-info-cached "SReclaimable" parse-mem-info-sreclaimable
                   "SwapTotal" parse-mem-info-swap-total "SwapFree" parse-mem-info-swap-free
                   "SUnreclaim" parse-mem-info-sunreclaim "KernelStack" parse-mem-info-kernel-stack
                   "PageTables" parse-mem-info-page-tables "Percpu" parse-mem-info-percpu))))))
    m))

;;; ---------------------------------------------------------------- vmstat

(defstruct (parse-vm-stat (:constructor make-parse-vm-stat ()))
  (pswpin 0 :type u64) (pswpout 0 :type u64) (pgmajfault 0 :type u64))

(defun parse-parse-vmstat (text &optional end out)
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (v (or out (make-parse-vm-stat))))
    (declare (type octets buf) (type index end) (type parse-vm-stat v))
    (setf (parse-vm-stat-pswpin v) 0 (parse-vm-stat-pswpout v) 0 (parse-vm-stat-pgmajfault v) 0)
    (parse-do-lines (buf ls le end)
      (let ((pos ls) (ks 0) (ke 0) (s 0) (e 0))
        (declare (type index pos ks ke s e))
        (parse-next-field (ks ke) (buf pos le) (return-from line))
        ;; only the three keys matter: look at the key before the number
        (let ((which (cond ((parse-bytes= buf ks ke "pswpin") 0)
                           ((parse-bytes= buf ks ke "pswpout") 1)
                           ((parse-bytes= buf ks ke "pgmajfault") 2))))
          (when which
            (parse-next-field (s e) (buf pos le) (return-from line))
            (let ((n (parse-u64-bytes buf s e)))
              (when n
                (case which
                  (0 (setf (parse-vm-stat-pswpin v) n))
                  (1 (setf (parse-vm-stat-pswpout v) n))
                  (t (setf (parse-vm-stat-pgmajfault v) n)))))))))
    v))

;;; ---------------------------------------------------------------- pressure

(defstruct (parse-pressure (:constructor make-parse-pressure ()))
  (some-us nil :type (or null u64))
  (full-us nil :type (or null u64))
  (some-avg10 nil :type (or null double-float)))

(defun parse-parse-pressure (text &optional end out)
  "/proc/pressure/* or a cgroup's *.pressure."
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (p (or out (make-parse-pressure))))
    (declare (type octets buf) (type index end) (type parse-pressure p))
    (setf (parse-pressure-some-us p) nil (parse-pressure-full-us p) nil (parse-pressure-some-avg10 p) nil)
    (parse-do-lines (buf ls le end)
      (let ((pos ls) (ks 0) (ke 0) (s 0) (e 0) (total nil) (avg10 nil))
        (declare (type index pos ks ke s e))
        (parse-next-field (ks ke) (buf pos le) (return-from line))
        (loop
          (parse-next-field (s e) (buf pos le) (return))
          (when (parse-bytes-prefix-p buf s e "total=")
            (setf total (parse-u64-bytes buf (+ s 6) e)))
          (when (parse-bytes-prefix-p buf s e "avg10=")
            (setf avg10 (parse-f64-bytes buf (+ s 6) e))))
        (cond ((parse-bytes= buf ks ke "some")
               (setf (parse-pressure-some-us p) total (parse-pressure-some-avg10 p) avg10))
              ((parse-bytes= buf ks ke "full")
               (setf (parse-pressure-full-us p) total)))))
    p))

;;; ---------------------------------------------------------------- diskstats / net

(defstruct parse-disk (name "" :type simple-string) (rd-sectors 0 :type u64)
  (wr-sectors 0 :type u64) (io-ms 0 :type u64))

(defstruct (parse-disk-iter (:constructor %make-parse-disk-iter))
  (buf (make-octets 0) :type octets)
  (pos 0 :type index)
  (end 0 :type index)
  (done nil))

(defun parse-diskstats (text &optional end)
  (let ((buf (parse-octets text)))
    (%make-parse-disk-iter :buf buf :end (or end (length buf)))))

(defun parse-iter-reset (it buf end)
  "Point a disk or net iterator at a new text (reused across samples)."
  (if (parse-disk-iter-p it)
      (setf (parse-disk-iter-buf it) buf (parse-disk-iter-pos it) 0
            (parse-disk-iter-end it) end (parse-disk-iter-done it) nil)
      (setf (parse-net-iter-buf it) buf (parse-net-iter-pos it) 0
            (parse-net-iter-end it) end (parse-net-iter-done it) nil))
  it)

(defun parse-disk-iter-next-raw (d)
  "The next disk line: (values name-start name-end rd-sectors wr-sectors
io-ms) with the name in the iterator's buffer, or nil."
  (declare (type parse-disk-iter d) (optimize (speed 3) (safety 1)))
  (let ((buf (parse-disk-iter-buf d)) (end (parse-disk-iter-end d)))
    (declare (type octets buf) (type index end))
    (loop
      (when (parse-disk-iter-done d) (return nil))
      (let* ((ls (parse-disk-iter-pos d))
             (le (parse-line-end buf ls end)))
        (declare (type index ls le))
        (if (>= le end)
            (setf (parse-disk-iter-done d) t)
            (setf (parse-disk-iter-pos d) (1+ le)))
        ;; columns 2 (name), 5, 9 and 12 of at least 14
        (let ((pos ls) (s 0) (e 0) (n 0) (ns 0) (ne 0) (c5s 0) (c5e 0) (c9s 0) (c9e 0) (c12s 0) (c12e 0))
          (declare (type index pos s e n ns ne c5s c5e c9s c9e c12s c12e))
          (loop while (< n 14)
                do (setf s (parse-skip-ws buf pos le))
                   (when (>= s le) (return))
                   (setf e (parse-tok-end buf s le) pos e)
                   (case n
                     (2 (setf ns s ne e))
                     (5 (setf c5s s c5e e))
                     (9 (setf c9s s c9e e))
                     (12 (setf c12s s c12e e)))
                   (incf n))
          (when (= n 14)
            (return (values ns ne
                            (or (parse-u64-bytes buf c5s c5e) 0)
                            (or (parse-u64-bytes buf c9s c9e) 0)
                            (or (parse-u64-bytes buf c12s c12e) 0)))))))))

(defun parse-disk-iter-next (d)
  "The next parse-disk, or nil."
  (multiple-value-bind (ns ne rd wr io) (parse-disk-iter-next-raw d)
    (and ns (make-parse-disk :name (octets->bstr (parse-disk-iter-buf d) ns ne)
                             :rd-sectors rd :wr-sectors wr :io-ms io))))

(defstruct parse-net (name "" :type simple-string) (rx 0 :type u64) (tx 0 :type u64))

(defstruct (parse-net-iter (:constructor %make-parse-net-iter))
  (buf (make-octets 0) :type octets)
  (pos 0 :type index)
  (end 0 :type index)
  (done nil))

(defun parse-netdev (text &optional end)
  (let ((buf (parse-octets text)))
    (%make-parse-net-iter :buf buf :end (or end (length buf)))))

(defun parse-net-iter-next-raw (d)
  "The next interface line: (values name-start name-end rx tx), or nil."
  (declare (type parse-net-iter d) (optimize (speed 3) (safety 1)))
  (let ((buf (parse-net-iter-buf d)) (end (parse-net-iter-end d)))
    (declare (type octets buf) (type index end))
    (loop
      (when (parse-net-iter-done d) (return nil))
      (let* ((ls (parse-net-iter-pos d))
             (le (parse-line-end buf ls end)))
        (declare (type index ls le))
        (if (>= le end)
            (setf (parse-net-iter-done d) t)
            (setf (parse-net-iter-pos d) (1+ le)))
        (let ((colon (loop for i of-type index from ls below le
                           when (= (aref buf i) 58) return i)))
          (when colon
            ;; the name: trimmed of spaces only
            (let ((ns ls) (ne colon))
              (declare (type index ns ne))
              (loop while (and (< ns ne) (= (aref buf ns) 32)) do (incf ns))
              (loop while (and (> ne ns) (= (aref buf (1- ne)) 32)) do (decf ne))
              (let ((pos (1+ colon)) (s 0) (e 0) (n 0) (rx 0) (tx 0))
                (declare (type index pos s e n) (type u64 rx tx))
                (loop while (< n 9)
                      do (setf s (parse-skip-ws buf pos le))
                         (when (>= s le) (return))
                         (setf e (parse-tok-end buf s le) pos e)
                         (let ((v (or (parse-u64-bytes buf s e) 0)))
                           (case n (0 (setf rx v)) (8 (setf tx v))))
                         (incf n))
                (when (= n 9)
                  (return (values ns ne rx tx)))))))))))

(defun parse-net-iter-next (d)
  (multiple-value-bind (ns ne rx tx) (parse-net-iter-next-raw d)
    (and ns (make-parse-net :name (octets->bstr (parse-net-iter-buf d) ns ne) :rx rx :tx tx))))

;;; ---------------------------------------------------------------- zfs / zram / misc

(defstruct (parse-arc (:constructor make-parse-arc ()))
  (size 0 :type u64) (hits 0 :type u64) (misses 0 :type u64))

(defun parse-parse-arcstats (text &optional end out)
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (a (or out (make-parse-arc))))
    (declare (type octets buf) (type index end) (type parse-arc a))
    (setf (parse-arc-size a) 0 (parse-arc-hits a) 0 (parse-arc-misses a) 0)
    (parse-do-lines (buf ls le end)
      (let ((pos ls) (ks 0) (ke 0) (s 0) (e 0))
        (declare (type index pos ks ke s e))
        (parse-next-field (ks ke) (buf pos le) (return-from line))
        (parse-next-field (s e) (buf pos le) (return-from line))
        (let ((which (cond ((parse-bytes= buf ks ke "size") 0)
                           ((parse-bytes= buf ks ke "hits") 1)
                           ((parse-bytes= buf ks ke "misses") 2))))
          (when which
            (parse-next-field (s e) (buf pos le) (return-from line))
            (let ((v (parse-u64-bytes buf s e)))
              (when v
                (case which
                  (0 (setf (parse-arc-size a) v))
                  (1 (setf (parse-arc-hits a) v))
                  (t (setf (parse-arc-misses a) v)))))))))
    a))

(defun parse-parse-mm-stat (text &optional end)
  "zram mm_stat: (values orig_data_size compr_data_size mem_used_total) bytes, or nil."
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (pos 0) (s 0) (e 0))
    (declare (type octets buf) (type index end pos s e))
    (flet ((next ()
             (parse-next-field (s e) (buf pos end) (return-from parse-parse-mm-stat nil))
             (or (parse-u64-bytes buf s e) (return-from parse-parse-mm-stat nil))))
      (let* ((a (next)) (b (next)) (c (next)))
        (values a b c)))))

(defun parse-parse-load (text &optional end)
  "1, 5 and 15-minute load averages from /proc/loadavg: (values l1 l5 l15), or nil."
  (declare (optimize (speed 3) (safety 1)))
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (pos 0) (s 0) (e 0))
    (declare (type octets buf) (type index end pos s e))
    (flet ((next ()
             (parse-next-field (s e) (buf pos end) (return-from parse-parse-load nil))
             (or (parse-f64-bytes buf s e) (return-from parse-parse-load nil))))
      (let* ((a (next)) (b (next)) (c (next)))
        (values a b c)))))

(defun parse-parse-load1 (text)
  (values (parse-parse-load text)))

(defun parse-parse-btime (text &optional end)
  "\"btime N\" from /proc/stat: boot time in Unix seconds."
  (let* ((buf (parse-octets text))
         (end (or end (length buf))))
    (parse-do-lines (buf ls le end)
      (when (parse-bytes-prefix-p buf ls le "btime ")
        (return-from parse-parse-btime (parse-i64-bytes buf (+ ls 6) le))))
    nil))

(defun parse-parse-cpuinfo-mhz (text &optional end)
  "Average \"cpu MHz\" over the processors listed in /proc/cpuinfo."
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (sum 0d0) (n 0))
    (declare (type double-float sum) (type fixnum n))
    (parse-do-lines (buf ls le end)
      (when (parse-bytes-prefix-p buf ls le "cpu MHz")
        (let ((colon (loop for i from ls below le when (= (aref buf i) 58) return i)))
          (when colon
            (multiple-value-bind (s e) (parse-trim-bounds buf (1+ colon) le (coerce '(#\Space #\Tab) 'simple-string))
              (let ((v (parse-f64-bytes buf s e)))
                (when v (setf sum (+ sum v)) (incf n))))))))
    (if (> n 0) (/ sum (f64 n)) nil)))

(defun parse-core-label (label)
  "coretemp label \"Core 7\" -> 7."
  (let ((l (trim label '(#\Space #\Newline))))
    (and (starts-with l "Core ")
         (zcatch (zparse-int (subseq l 5) :u32) nil))))

;;; APU power split from an amdgpu gpu_metrics v2.x table (watts).
(defstruct parse-apu-split
  (socket nil :type (or null double-float))
  (cpu 0d0 :type double-float)
  (soc 0d0 :type double-float)
  (gfx nil :type (or null double-float)))

(defun parse-parse-gpu-metrics-v2 (b &optional (end (length b)))
  (declare (type octets b) (type index end))
  (when (or (< end 64) (/= (aref b 2) 2)) (return-from parse-parse-gpu-metrics-v2 nil))
  (flet ((rd (off) (logior (aref b off) (ash (aref b (1+ off)) 8))))
    (let ((sock (rd 40)) (cpu (rd 42)) (soc (rd 44)) (gfx (rd 46)))
      (when (or (= cpu #xFFFF) (= soc #xFFFF)) (return-from parse-parse-gpu-metrics-v2 nil))
      (let ((socket (if (and (> sock 0) (< sock 1000)) (f64 sock) nil))
            (cpu-w (/ (f64 cpu) 1000d0))
            (soc-w (/ (f64 soc) 1000d0)))
        (when (and socket (> cpu-w (+ (* socket 1.5d0) 5d0))) (return-from parse-parse-gpu-metrics-v2 nil))
        (make-parse-apu-split :socket socket :cpu cpu-w :soc soc-w
                              :gfx (if (= gfx #xFFFF) nil (/ (f64 gfx) 1000d0)))))))

;;; cgroup cpu.stat: usage/user/system usec.
(defstruct (parse-cpu-stat (:constructor make-parse-cpu-stat (&key (usage-us 0) (user-us 0) (system-us 0))))
  (usage-us 0 :type u64) (user-us 0 :type u64) (system-us 0 :type u64))

(defun parse-parse-cpu-stat (text &optional end)
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (c (make-parse-cpu-stat)))
    (parse-do-lines (buf ls le end)
      (let ((pos ls) (ks 0) (ke 0) (s 0) (e 0))
        (declare (type index pos ks ke s e))
        (parse-next-field (ks ke) (buf pos le) (return-from line))
        (parse-next-field (s e) (buf pos le) (return-from line))
        (let ((v (parse-u64-bytes buf s e)))
          (when v
            (cond ((parse-bytes= buf ks ke "usage_usec") (setf (parse-cpu-stat-usage-us c) v))
                  ((parse-bytes= buf ks ke "user_usec") (setf (parse-cpu-stat-user-us c) v))
                  ((parse-bytes= buf ks ke "system_usec") (setf (parse-cpu-stat-system-us c) v)))))))
    c))

(defun parse-parse-io-stat (text &optional end)
  "cgroup io.stat summed over devices: (values rbytes wbytes)."
  (let* ((buf (parse-octets text))
         (end (or end (length buf)))
         (r 0) (w 0))
    (parse-do-lines (buf ls le end)
      (let ((pos ls) (s 0) (e 0))
        (declare (type index pos s e))
        (parse-next-field (s e) (buf pos le) (return-from line))
        (loop
          (parse-next-field (s e) (buf pos le) (return))
          (when (parse-bytes-prefix-p buf s e "rbytes=")
            (setf r (sat+u64 r (or (parse-u64-bytes buf (+ s 7) e) 0))))
          (when (parse-bytes-prefix-p buf s e "wbytes=")
            (setf w (sat+u64 w (or (parse-u64-bytes buf (+ s 7) e) 0)))))))
    (values r w)))

(defun parse-cgroup-v2-path (text)
  "The unified (v2) cgroup path from /proc/PID/cgroup (\"0::/path\")."
  (let ((s (if (stringp text) text (octets->bstr text))))
    (dolist (line (split-scalar s #\Newline) nil)
      (when (starts-with line "0::") (return (subseq line 3))))))

(defun parse-wrap-delta (cur prev max)
  "Increase of a counter that wraps at MAX (RAPL energy_uj): a counter
that went down wrapped once, unless the range is unknown or the previous
value lies above the stated maximum (then the delta is unknown: 0)."
  (cond ((>= cur prev) (- cur prev))
        ((or (zerop max) (> prev max)) 0)
        (t (sat+u64 cur (- max prev)))))

;;; Topology of logical CPU `cpu` under `root` (normally
;;; /sys/devices/system/cpu): core_id and physical_package_id (0 if absent).
(defstruct parse-topo (core 0 :type u64) (pkg 0 :type u64))

(defun parse-read-cpu-topo (root cpu)
  "Null when the CPU has no core_id (past the last CPU)."
  (let ((cid (sys-read-small (zfmt "{s}/cpu{d}/topology/core_id" root cpu) 16)))
    (when cid
      (let ((pid (or (sys-read-small (zfmt "{s}/cpu{d}/topology/physical_package_id" root cpu) 16) "0")))
        (make-parse-topo :core (or (parse-parse-u64 cid) 999999)
                         :pkg (or (parse-parse-u64 pid) 0))))))
