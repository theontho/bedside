;;;; procs.lisp: per-process statistics for the process panel, live only,
;;;; never stored (port of zig/src/procs.zig).
;;;;
;;;; The daemon scans processes only while a client asks for them (a `p`
;;;; request in the last 10 s); otherwise this costs nothing. A scan reads, per
;;;; process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
;;;; against the previous scan, over the time between the two scans. Hosts
;;;; with many processes scan less often (see `procs-next-period`). Names,
;;;; users and command lines are looked up only for the rows sent. See
;;;; docs/PROTOCOL.md (`p` / `P`) for the text format.
;;;;
;;;; What each OS gives without root:
;;;; - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
;;;;   (disk) only for processes of the daemon's user; per-process network
;;;;   needs eBPF or netlink sock_diag with root, so it is not offered; energy
;;;;   is an estimate: CPU package power split by CPU time share ("est").
;;;; - macOS: proc_pid_rusage for processes of the daemon's user only (others
;;;;   are counted as unreadable): CPU time, phys_footprint, disk bytes and
;;;;   ri_energy_nj (measured energy). Network per process comes from
;;;;   /usr/bin/nettop, run once per refresh while a client sorts by network
;;;;   (NetworkStatistics.framework needs the com.apple.private.network.statistics
;;;;   entitlement that only nettop has).
;;;;
;;;; Keys (Zig enum Key) are keywords :cpu :mem :disk :net :energy; on the
;;;; wire they are their index (procs-key-index / procs-key-of-index).

(in-package :vitals)

(defparameter +procs-key-names+ #("cpu" "mem" "disk" "net" "energy"))
(defparameter +procs-keys+ #(:cpu :mem :disk :net :energy))

(defun procs-key-index (k)
  (case k (:mem 1) (:disk 2) (:net 3) (:energy 4) (t 0)))

(defun procs-key-of-index (i)
  "@enumFromInt for a known index (0..4); other values are :cpu."
  (if (and (integerp i) (<= 0 i 4)) (svref +procs-keys+ i) :cpu))

(defun procs-key-name (k)
  (svref +procs-key-names+ (procs-key-index (if (integerp k) (procs-key-of-index k) k))))

(defun procs-key-from-name (s)
  (let ((i (position s +procs-key-names+ :test #'string=)))
    (and i (svref +procs-keys+ i))))

;;; One process in a scan. Rates are nil when unknown (first scan, or not
;;; readable for this process). CPU and watts are single-floats (Zig f32).
(defstruct procs-proc
  (pid 0 :type i32)
  (cpu nil)                             ; % of one core (f32)
  (mem nil)                             ; bytes (Linux RSS, macOS phys_footprint)
  (rd nil)                              ; disk bytes/s (f64)
  (wr nil)
  (rx nil)                              ; network bytes/s
  (tx nil)
  (watts nil)                           ; f32
  (name "" :type string))

(defun procs-proc-name-str (p) (procs-proc-name p))

(defun procs-proc-set-name (p s)
  (setf (procs-proc-name p) (sys-utf8-prefix s 32)))

(defun procs-proc-rank (p k)
  "The value a sort key ranks by (higher first); -1 when unknown."
  (case k
    (:mem (if (procs-proc-mem p) (f64 (procs-proc-mem p)) -1d0))
    (:disk (if (and (null (procs-proc-rd p)) (null (procs-proc-wr p)))
               -1d0
               (+ (or (procs-proc-rd p) 0d0) (or (procs-proc-wr p) 0d0))))
    (:net (if (and (null (procs-proc-rx p)) (null (procs-proc-tx p)))
              -1d0
              (+ (or (procs-proc-rx p) 0d0) (or (procs-proc-tx p) 0d0))))
    (:energy (if (procs-proc-watts p) (f64 (procs-proc-watts p)) -1d0))
    (t (if (procs-proc-cpu p) (f64 (procs-proc-cpu p)) -1d0))))

(defun procs-top-n (list k n)
  "Indices (a vector) of the N highest-ranked processes of LIST for K
(ties: lower pid)."
  (let* ((len (length list))
         (ranks (make-array len :element-type 'double-float))
         (idx (make-array len)))
    (dotimes (i len)
      (setf (svref idx i) i
            (aref ranks i) (procs-proc-rank (aref list i) k)))
    (setf idx (stable-sort idx (lambda (a b)
                                 (let ((ra (aref ranks a)) (rb (aref ranks b)))
                                   (if (/= ra rb)
                                       (> ra rb)
                                       (< (procs-proc-pid (aref list a)) (procs-proc-pid (aref list b))))))))
    (subseq idx 0 (min n len))))

;;; ---------------------------------------------------------------- Linux parsers

(defstruct procs-stat-fields
  (comm "" :type string)
  (state 63 :type u8)
  (ppid 0 :type i32)
  (ticks 0 :type u64)                   ; utime + stime
  (threads 0 :type u32)
  (start 0 :type u64)                   ; starttime, clock ticks after boot
  (rss-pages 0 :type u64))

(defun procs-stat-u64 (buf s e)
  "A decimal field of /proc/<pid>/stat; 0 when it is not a number or
overflows (as std.fmt.parseInt(u64, s, 10) catch 0, which also takes a
leading '+' and '_' separators: kept for identical results)."
  (declare (type octets buf) (type fixnum s e))
  (let ((v 0))
    (declare (type (unsigned-byte 64) v))
    (loop for i from s below e
          for ch = (aref buf i)
          do (when (or (< ch 48) (> ch 57))
               (return-from procs-stat-u64 (zparse-int-or (octets->bstr buf s e) :u64 0)))
             (let ((nv (+ (* v 10) (- ch 48))))
               (when (> nv +max-u64+) (return-from procs-stat-u64 0))
               (setf v nv)))
    (if (= s e) 0 v)))

(defun procs-parse-stat-octets (buf start end)
  "Parse /proc/<pid>/stat in BUF[start..end). The command name may hold
spaces and parentheses, so the fields start after the last ')'."
  (declare (type octets buf) (type fixnum start end))
  (let ((open (position 40 buf :start start :end end))
        (close (position 41 buf :start start :end end :from-end t)))
    (when (or (null open) (null close) (< close open) (> (+ close 2) end))
      (return-from procs-parse-stat-octets nil))
    ;; the first 22 fields after the name, split on spaces and newlines
    ;; (runs of them count as one)
    (let ((fs (make-array 22 :element-type 'fixnum))
          (fe (make-array 22 :element-type 'fixnum))
          (n 0) (i (1+ close)))
      (declare (dynamic-extent fs fe) (type fixnum n i))
      (loop while (< n 22)
            do (loop while (and (< i end) (or (= (aref buf i) 32) (= (aref buf i) 10))) do (incf i))
               (when (= i end) (return))
               (setf (aref fs n) i)
               (loop while (and (< i end) (/= (aref buf i) 32) (/= (aref buf i) 10)) do (incf i))
               (setf (aref fe n) i)
               (incf n))
      (when (< n 22) (return-from procs-parse-stat-octets nil))
      (flet ((u (k) (procs-stat-u64 buf (aref fs k) (aref fe k))))
        (make-procs-stat-fields
         :comm (octets->bstr buf (1+ open) close)
         :state (if (> (aref fe 0) (aref fs 0)) (aref buf (aref fs 0)) 63)
         :ppid (zparse-int-or (octets->bstr buf (aref fs 1) (aref fe 1)) :i32 0)
         :ticks (sat+u64 (u 11) (u 12))
         :threads (min (u 17) +max-u32+)
         :start (u 19)
         :rss-pages (u 21))))))

(defun procs-parse-stat (text)
  "Parse /proc/<pid>/stat text (a byte string); nil when malformed."
  (let ((o (bstr->octets text)))
    (procs-parse-stat-octets o 0 (length o))))

(defun procs-io-u64 (buf s e)
  "std.fmt.parseInt(u64, trim(BUF[s..e), \" \\t\"), 10) catch null, parsed in
place; anything but plain digits (a sign, '_') takes zparse-int's path."
  (declare (type octets buf) (type index s e) (optimize (speed 3) (safety 1)))
  (loop while (and (< s e) (let ((c (aref buf s))) (or (= c 32) (= c 9)))) do (incf s))
  (loop while (and (> e s) (let ((c (aref buf (1- e)))) (or (= c 32) (= c 9)))) do (decf e))
  (when (= s e) (return-from procs-io-u64 nil))
  (let ((v 0))
    (declare (type u64 v))
    (loop for i of-type index from s below e
          for ch = (aref buf i)
          do (when (or (< ch 48) (> ch 57))
               (return-from procs-io-u64 (zcatch (zparse-int (octets->bstr buf s e) :u64) nil)))
             (when (> v (floor (- +max-u64+ (- ch 48)) 10)) (return-from procs-io-u64 nil))
             (setf v (logand (+ (* v 10) (- ch 48)) +max-u64+)))  ; no overflow: checked above
    v))

(defun procs-parse-io-octets (buf start end)
  "read_bytes and write_bytes from /proc/<pid>/io in BUF[start..end)
(storage I/O, not cache), as (values read write), or nil. Lines are
scanned in place."
  (declare (type octets buf) (type index start end) (optimize (speed 3) (safety 1)))
  (let ((r nil) (w nil) (i start))
    (declare (type index i))
    (flet ((key-p (ls le key)
             (declare (type index ls le) (type simple-string key))
             (and (>= (- le ls) (length key))
                  (dotimes (k (length key) t)
                    (unless (= (aref buf (+ ls k)) (char-code (schar key k))) (return nil))))))
      (loop
        (let ((le (or (position 10 buf :start i :end end) end)))
          (declare (type index le))
          (cond ((key-p i le "read_bytes:") (setf r (procs-io-u64 buf (+ i 11) le)))
                ((key-p i le "write_bytes:") (setf w (procs-io-u64 buf (+ i 12) le))))
          (when (>= le end) (return))
          (setf i (1+ le)))))
    (if (and r w) (values r w) nil)))

(defun procs-parse-io (text)
  "PROCS-PARSE-IO-OCTETS of a byte string, as a list (read write), or nil."
  (let ((o (bstr->octets text)))
    (multiple-value-bind (r w) (procs-parse-io-octets o 0 (length o))
      (and r (list r w)))))

(defun procs-parse-status-uid (text)
  "Real uid from /proc/<pid>/status (\"Uid:\\treal\\teffective...\")."
  (dolist (line (split-scalar text #\Newline) nil)
    (when (starts-with line "Uid:")
      (let ((f (tokenize-any (subseq line 4) (coerce '(#\Space #\Tab) 'string))))
        (return (and f (zcatch (zparse-int (first f) :u32) nil)))))))

(defun procs-ctl-space (code)
  (if (or (< code 32) (= code 127)) #\Space (code-char code)))

(defun procs-cmdline (raw &optional (cap 512))
  "/proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
replaced, cut at CAP bytes (Zig's buffer)."
  (let ((e (length raw)))
    (loop while (and (> e 0) (char= (char raw (1- e)) (code-char 0))) do (decf e))
    (let* ((n (min e cap)) (s (make-string n)))
      (dotimes (i n s) (setf (char s i) (procs-ctl-space (char-code (char raw i))))))))

(defun procs-proc-args2 (raw &optional (cap 512))
  "macOS KERN_PROCARGS2 buffer (octets): i32 argc, exec path, NULs, argc
strings. Returns the arguments joined by spaces, cut at CAP bytes."
  (declare (type octets raw))
  (let ((len (length raw)))
    (when (< len 4) (return-from procs-proc-args2 ""))
    (let ((argc (i32 (logior (aref raw 0) (ash (aref raw 1) 8) (ash (aref raw 2) 16) (ash (aref raw 3) 24))))
          (i 4) (out (make-sbuf 64)) (o 0) (k 0))
      (loop while (and (< i len) (/= (aref raw i) 0)) do (incf i)) ; exec path
      (loop while (and (< i len) (= (aref raw i) 0)) do (incf i))  ; padding
      (loop while (and (< k argc) (< i len) (< o cap))
            do (when (> k 0) (vector-push-extend #\Space out) (incf o))
               (loop while (and (< i len) (/= (aref raw i) 0) (< o cap))
                     do (vector-push-extend (procs-ctl-space (aref raw i)) out)
                        (incf o) (incf i))
               (incf i)
               (incf k))
      (coerce out 'simple-string))))

(defun procs-parse-nettop-line (line)
  "One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: \"name.pid,in,out,\".
Returns (values pid rx tx), or nil."
  (let* ((f (split-scalar line #\,))
         (who (first f))
         (dot (position #\. who :from-end t)))
    (unless (and dot (>= (length f) 3)) (return-from procs-parse-nettop-line nil))
    (let ((pid (zcatch (zparse-int (subseq who (1+ dot)) :i32) nil))
          (rx (zcatch (zparse-int (second f) :u64) nil))
          (tx (zcatch (zparse-int (third f) :u64) nil)))
      (if (and pid rx tx) (values pid rx tx) nil))))

;;; ---------------------------------------------------------------- wire format

;;; Header fields of a `P` answer.
(defstruct procs-header
  (sort :cpu :type keyword)
  (keys (make-array 5 :initial-element nil) :type simple-vector) ; by key index
  (energy-est nil)
  (procs 0 :type integer)
  (unreadable 0 :type integer)
  (window 0d0 :type double-float)
  ;; seconds between the daemon's scans (0: not sent, an older daemon)
  (interval 0d0 :type double-float))

(defstruct procs-row
  (pid 0 :type i32)
  (user "" :type string)
  (cpu nil) (mem nil) (rd nil) (wr nil) (rx nil) (tx nil) (watts nil) ; doubles or nil
  (name "" :type string)
  (args "" :type string))

(defun procs-row-rank (r k)
  (case k
    (:mem (or (procs-row-mem r) -1d0))
    (:disk (if (and (null (procs-row-rd r)) (null (procs-row-wr r)))
               -1d0
               (+ (or (procs-row-rd r) 0d0) (or (procs-row-wr r) 0d0))))
    (:net (if (and (null (procs-row-rx r)) (null (procs-row-tx r)))
              -1d0
              (+ (or (procs-row-rx r) 0d0) (or (procs-row-tx r) 0d0))))
    (:energy (or (procs-row-watts r) -1d0))
    (t (or (procs-row-cpu r) -1d0))))

(defun procs-opt-num (s)
  (if (or (zerop (length s)) (string= s "-"))
      nil
      (let ((v (zcatch (zparse-float s) nil)))
        (and v (finitep v) v))))

(defun procs-parse (text max-rows)
  "Parse a `P` payload: header lines (key=value) up to an empty line, then
one tab-separated row per process. Unknown header keys and extra columns
are ignored. Returns (values n header rows) with at most MAX-ROWS rows
(Zig fills the caller's header and rows and returns n)."
  (let ((hdr (make-procs-header))
        (lines (split-scalar text #\Newline))
        (rows (make-array 0 :adjustable t :fill-pointer 0))
        (n 0))
    (loop while lines
          do (let ((line (pop lines)))
               (when (zerop (length line)) (return))
               (let ((eq (position #\= line)))
                 (when eq
                   (let ((k (subseq line 0 eq)) (v (subseq line (1+ eq))))
                     (cond ((string= k "sort") (setf (procs-header-sort hdr) (or (procs-key-from-name v) :cpu)))
                           ((string= k "keys")
                            (dolist (name (split-scalar v #\,))
                              (let ((kk (procs-key-from-name name)))
                                (when kk (setf (svref (procs-header-keys hdr) (procs-key-index kk)) t)))))
                           ((string= k "energy") (setf (procs-header-energy-est hdr) (string= v "est")))
                           ((string= k "procs") (setf (procs-header-procs hdr) (zparse-int-or v :usize 0)))
                           ((string= k "unreadable") (setf (procs-header-unreadable hdr) (zparse-int-or v :usize 0)))
                           ((string= k "window") (setf (procs-header-window hdr) (or (procs-opt-num v) 0d0)))
                           ((string= k "interval") (setf (procs-header-interval hdr) (or (procs-opt-num v) 0d0)))))))))
    (dolist (line lines)
      (when (= n max-rows) (return))
      (unless (zerop (length line))
        (let* ((f (split-scalar line #\Tab))
               (pid (zcatch (zparse-int (first f) :i32) nil)))
          (when pid
            (flet ((nx () (pop f)))
              (nx)
              (let ((r (make-procs-row :pid pid)))
                (setf (procs-row-user r) (or (nx) ""))
                (setf (procs-row-cpu r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-mem r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-rd r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-wr r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-rx r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-tx r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-watts r) (procs-opt-num (or (nx) "")))
                (setf (procs-row-name r) (or (nx) ""))
                (setf (procs-row-args r) (or (nx) ""))
                (vector-push-extend r rows)
                (incf n)))))))
    (values n hdr rows)))

(defun procs-field (out s)
  "Text field with tabs and line breaks replaced (they delimit the format)."
  (loop for ch across s
        do (codec-buf-byte out (if (member ch '(#\Tab #\Newline #\Return)) 32 (char-code ch)))))

(defmacro procs-num (out v f)
  (let ((x (gensym)) (s (gensym)))
    `(let ((,x ,v))
       (if (or (null ,x) (not (finitep ,x)))
           (codec-buf-bytes ,out "-")
           (let ((,s (zfmt ,f ,x)))
             ;; Zig prints into a 48-byte buffer
             (codec-buf-bytes ,out (if (> (length ,s) 48) "-" ,s)))))))

(defun procs-write-row (out p user args)
  "Write one row (see procs-parse for the column order)."
  (codec-buf-bytes out (zfmt "{d}" (procs-proc-pid p)))
  (codec-buf-byte out 9)
  (procs-field out user)
  (codec-buf-byte out 9)
  (procs-num out (and (procs-proc-cpu p) (f64 (procs-proc-cpu p))) "{d:.1}")
  (codec-buf-byte out 9)
  (procs-num out (and (procs-proc-mem p) (f64 (procs-proc-mem p))) "{d:.0}")
  (codec-buf-byte out 9)
  (procs-num out (procs-proc-rd p) "{d:.0}")
  (codec-buf-byte out 9)
  (procs-num out (procs-proc-wr p) "{d:.0}")
  (codec-buf-byte out 9)
  (procs-num out (procs-proc-rx p) "{d:.0}")
  (codec-buf-byte out 9)
  (procs-num out (procs-proc-tx p) "{d:.0}")
  (codec-buf-byte out 9)
  (procs-num out (and (procs-proc-watts p) (f64 (procs-proc-watts p))) "{d:.3}")
  (codec-buf-byte out 9)
  (procs-field out (procs-proc-name p))
  (codec-buf-byte out 9)
  (procs-field out args)
  (codec-buf-byte out 10)
  nil)

;;; ---------------------------------------------------------------- users

;;; uid -> user name, cached (getpwuid once per uid).
(defstruct procs-users
  (map (make-hash-table) :type hash-table))

(defun procs-users-name (u uid)
  (or (gethash uid (procs-users-map u))
      (setf (gethash uid (procs-users-map u))
            (let ((pw #-win32 (ignore-errors (sb-posix:getpwuid uid)) #+win32 nil))
              (if pw
                  #-win32 (sys-utf8-prefix (sb-posix:passwd-name pw) 23)
                  #+win32 (zfmt "{d}" uid)
                  (zfmt "{d}" uid))))))

;;; ---------------------------------------------------------------- scan period

;;; How often to scan while a client wants process data. A scan costs about
;;; the same per process (mostly the kernel generating /proc/<pid>/stat), so
;;; a host with many processes scans half as often: every 2 s up to about
;;; 1,000 processes, every 4 s above (gpu-box, ~2,200 processes, spent
;;; 1.1 to 1.3% of a core at 2 s). The choice is made from the last scan's
;;; count (processes seen, unreadable ones included) with hysteresis so it
;;; does not flap: 2 s -> 4 s above `large_above`, 4 s -> 2 s below
;;; `small_below`. Rates are always computed over the actual time between
;;; the two scans, so they stay right at either period.
(defconstant +procs-period-small-ns+ 2000000000)
(defconstant +procs-period-large-ns+ 4000000000)
(defconstant +procs-large-above+ 1100)
(defconstant +procs-small-below+ 900)

(defun procs-next-period (cur procs)
  "The period after a scan that saw PROCS processes, from the current one."
  (if (= cur +procs-period-large-ns+)
      (if (< procs +procs-small-below+) +procs-period-small-ns+ +procs-period-large-ns+)
      (if (> procs +procs-large-above+) +procs-period-large-ns+ +procs-period-small-ns+)))

;;; The mean CPU package power over a scan window, for the Linux energy
;;; split: the caller adds each sample taken since the last scan and takes
;;; the mean at the next one, so a 4 s window splits 4 s of power, not the
;;; last second's.
(defstruct procs-power-mean
  (sum 0d0 :type double-float)
  (n 0 :type u32))

(defun procs-power-mean-add (m w)
  (when (and w (finitep w))
    (incf (procs-power-mean-sum m) (f64 w))
    (incf (procs-power-mean-n m)))
  nil)

(defun procs-power-mean-take (m fallback)
  "The mean since the last take (FALLBACK when nothing was added); clears."
  (let ((r (if (> (procs-power-mean-n m) 0)
               (/ (procs-power-mean-sum m) (f64 (procs-power-mean-n m)))
               fallback)))
    (setf (procs-power-mean-sum m) 0d0 (procs-power-mean-n m) 0)
    r))

;;; ---------------------------------------------------------------- scanner

(defstruct procs-prev
  (start 0 :type u64)
  (cpu 0 :type u64)                     ; Linux clock ticks; macOS ns
  (rd nil) (wr nil)
  (energy nil)                          ; nJ
  (io-denied nil)
  ;; Linux: /proc/<pid>/stat and /proc/<pid>/io kept open (pread is ~2.5x
  ;; cheaper than openat + read + close); owned by whichever map holds
  ;; the entry
  (stat-fd -1 :type fixnum)
  (io-fd -1 :type fixnum))

(defconstant +procs-no-dticks+ +max-u64+)

(defstruct (procs-scanner (:constructor %make-procs-scanner))
  (list (make-array 0 :adjustable t :fill-pointer 0) :type vector) ; of procs-proc
  ;; Linux: per list entry, CPU ticks since the previous scan of the same
  ;; process (+procs-no-dticks+: none), for the energy split
  (dticks (make-array 0 :adjustable t :fill-pointer 0) :type vector)
  (prev (make-hash-table) :type hash-table)
  (next (make-hash-table) :type hash-table)
  (last-ns 0 :type integer)
  (window-s 0d0 :type double-float)
  (unreadable 0 :type integer)
  ;; scan period chosen from the last scan's process count (next-period)
  (period-ns +procs-period-small-ns+ :type integer)
  (users (make-procs-users) :type procs-users)
  (energy-est +sys-is-linux+)
  ;; Linux
  (root "/proc" :type string)
  (proc-fd -1 :type fixnum)
  (page 4096 :type integer)
  ;; stat files kept open, and how many may be (below RLIMIT_NOFILE)
  (open-fds 0 :type integer)
  (fd-budget 0 :type integer)
  (sbuf (make-octets 1024) :type octets)
  (ibuf (make-octets 512) :type octets)
  ;; macOS
  (pids (make-array 0 :element-type '(signed-byte 32)) :type (simple-array (signed-byte 32) (*)))
  (ri (make-octets 656) :type octets)
  (tb-num 1 :type integer)
  (tb-den 1 :type integer)
  ;; network (macOS nettop), on demand
  (net-until-ns 0 :type integer)
  (net-last-ns 0 :type integer)
  (net-prev (make-hash-table) :type hash-table)
  (net-rates (make-hash-table) :type hash-table)
  (net-ok nil)
  (args-buf nil)
  ;; proc_pid_rusage v6 works on this kernel
  (v6-ok nil))

;;; ------------------------------------------------------------ libc

#+linux
(progn
  (sb-alien:define-alien-routine ("openat" procs-%openat) sb-alien:int
    (dirfd sb-alien:int) (path sb-alien:c-string) (flags sb-alien:int))
  (sb-alien:define-alien-routine ("getrlimit" procs-%getrlimit) sb-alien:int
    (res sb-alien:int) (rl sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("setrlimit" procs-%setrlimit) sb-alien:int
    (res sb-alien:int) (rl sb-sys:system-area-pointer)))

#+darwin
(progn
  (sb-alien:define-alien-routine ("proc_listallpids" procs-%proc-listallpids) sb-alien:int
    (buf sb-sys:system-area-pointer) (size sb-alien:int))
  (sb-alien:define-alien-routine ("proc_pid_rusage" procs-%proc-pid-rusage) sb-alien:int
    (pid sb-alien:int) (flavor sb-alien:int) (buf sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("proc_name" procs-%proc-name) sb-alien:int
    (pid sb-alien:int) (buf sb-sys:system-area-pointer) (size sb-alien:unsigned-int))
  (sb-alien:define-alien-routine ("proc_pidinfo" procs-%proc-pidinfo) sb-alien:int
    (pid sb-alien:int) (flavor sb-alien:int) (arg sb-alien:unsigned-long)
    (buf sb-sys:system-area-pointer) (size sb-alien:int))
  (sb-alien:define-alien-routine ("sysctl" procs-%sysctl) sb-alien:int
    (name sb-sys:system-area-pointer) (namelen sb-alien:unsigned-int)
    (oldp sb-sys:system-area-pointer) (oldlenp sb-sys:system-area-pointer)
    (newp sb-sys:system-area-pointer) (newlen sb-alien:unsigned-long))
  (sb-alien:define-alien-routine ("mach_timebase_info" procs-%mach-timebase-info) sb-alien:int
    (info sb-sys:system-area-pointer)))

(defun procs-u64le (buf off)
  (declare (type octets buf) (type fixnum off))
  (let ((v 0))
    (loop for i from 7 downto 0 do (setf v (logior (ash v 8) (aref buf (+ off i)))))
    v))

(defun procs-u32le (buf off)
  (logior (aref buf off) (ash (aref buf (+ off 1)) 8) (ash (aref buf (+ off 2)) 16) (ash (aref buf (+ off 3)) 24)))

(defun procs-scanner-init ()
  (procs-scanner-init-at "/proc"))

(defun procs-scanner-init-at (root)
  "A scanner of another proc root (tests use a fake one; Linux only)."
  (let ((s (%make-procs-scanner :root root)))
    #+linux
    (progn
      (setf (procs-scanner-proc-fd s)
            (or (ignore-errors (sb-posix:open root (logior sb-posix:o-rdonly sb-posix:o-directory +sys-o-cloexec+)))
                -1))
      (let ((ps (ignore-errors (sb-posix:getpagesize))))
        (when (and ps (> ps 0)) (setf (procs-scanner-page s) ps)))
      ;; room for a stat fd per process: raise the soft limit toward
      ;; the hard one, and leave 512 for clients and collectors
      (let ((rl (make-octets 16)))
        (sb-sys:with-pinned-objects (rl)
          (when (zerop (procs-%getrlimit 7 (sb-sys:vector-sap rl)))
            (let* ((cur (procs-u64le rl 0)) (mx (procs-u64le rl 8)) (want (min mx 16384)))
              (when (< cur want)
                (dotimes (i 8) (setf (aref rl i) (ldb (cl:byte 8 (* 8 i)) want)))
                (procs-%setrlimit 7 (sb-sys:vector-sap rl))
                (procs-%getrlimit 7 (sb-sys:vector-sap rl))
                (setf cur (procs-u64le rl 0)))
              (setf (procs-scanner-fd-budget s) (sat- (min cur 16384) 512)))))))
    #+darwin
    (progn
      (let ((tb (make-octets 8)))
        (when (and (sb-sys:with-pinned-objects (tb) (zerop (procs-%mach-timebase-info (sb-sys:vector-sap tb))))
                   (> (procs-u32le tb 4) 0))
          (setf (procs-scanner-tb-num s) (procs-u32le tb 0)
                (procs-scanner-tb-den s) (procs-u32le tb 4))))
      (setf (procs-scanner-net-ok s)
            (handler-case (progn (sb-posix:access "/usr/bin/nettop" 1) t) ; X_OK
              (sb-posix:syscall-error () nil))))
    s))

(defun procs-scanner-drop-fd (s prev slot)
  (let ((fd (if (eq slot :stat) (procs-prev-stat-fd prev) (procs-prev-io-fd prev))))
    (when (>= fd 0)
      (sys-close fd)
      (if (eq slot :stat) (setf (procs-prev-stat-fd prev) -1) (setf (procs-prev-io-fd prev) -1))
      (setf (procs-scanner-open-fds s) (sat- (procs-scanner-open-fds s) 1)))))

(defun procs-scanner-close-fds (s m)
  (maphash (lambda (k v) (declare (ignore k))
             (procs-scanner-drop-fd s v :stat)
             (procs-scanner-drop-fd s v :io))
           m))

(defun procs-scanner-deinit (s)
  (procs-scanner-close-fds s (procs-scanner-prev s))
  (procs-scanner-close-fds s (procs-scanner-next s))
  (when (>= (procs-scanner-proc-fd s) 0)
    (sys-close (procs-scanner-proc-fd s))
    (setf (procs-scanner-proc-fd s) -1))
  nil)

(defun procs-scanner-reset (s)
  "Forget previous readings (a scan after a long pause would average
rates over the whole pause). The period is kept: it follows the host's
process count, not the client."
  (procs-scanner-close-fds s (procs-scanner-prev s))
  (clrhash (procs-scanner-prev s))
  (setf (procs-scanner-last-ns s) 0
        (procs-scanner-window-s s) 0d0)
  nil)

(defun procs-scanner-period-now (s)
  "Time from the last scan to the next one. A scan without rates (the
first after a pause) is followed by one at the short period, so a client
that just opened the box sees rates as soon as on a small host."
  (if (zerop (procs-scanner-window-s s)) +procs-period-small-ns+ (procs-scanner-period-ns s)))

(defun procs-scanner-due (s now-ns slack-ns)
  "A scan is due at NOW-NS (SLACK-NS: how early a periodic caller may be)."
  (or (zerop (procs-scanner-last-ns s))
      (>= (+ (sat- now-ns (procs-scanner-last-ns s)) slack-ns) (procs-scanner-period-now s))))

(defun procs-scanner-keys (s)
  "Sort keys this host can answer: a vector of 5 booleans by key index."
  (let ((k (make-array 5 :initial-element t)))
    (setf (svref k 3) (and +sys-is-macos+ (procs-scanner-net-ok s) t))
    k))

(defun procs-scanner-keys-text (s)
  (let ((parts '()))
    (loop for on across (procs-scanner-keys s)
          for i from 0
          do (when on (push (svref +procs-key-names+ i) parts)))
    (format nil "~{~A~^,~}" (nreverse parts))))

(defun procs-scanner-scan (s now-ns cpu-w)
  "Read every process; rates are against the previous scan. CPU-W is the
CPU package power for the Linux energy estimate (nil: none)."
  (declare (ignorable cpu-w))
  (let ((dt (if (and (> (procs-scanner-last-ns s) 0) (> now-ns (procs-scanner-last-ns s)))
                (/ (f64 (- now-ns (procs-scanner-last-ns s))) 1d9)
                0d0)))
    (setf (fill-pointer (procs-scanner-list s)) 0)
    (clrhash (procs-scanner-next s))
    (setf (procs-scanner-unreadable s) 0)
    #+linux (procs-scanner-scan-linux s dt cpu-w)
    #+darwin (procs-scanner-scan-mac s dt)
    #+win32 (procs-scanner-scan-win s dt)
    (procs-scanner-close-fds s (procs-scanner-prev s)) ; processes that are gone
    (rotatef (procs-scanner-prev s) (procs-scanner-next s))
    (setf (procs-scanner-window-s s) dt
          (procs-scanner-last-ns s) now-ns
          (procs-scanner-period-ns s) (procs-next-period (procs-scanner-period-ns s)
                                                         (+ (length (procs-scanner-list s)) (procs-scanner-unreadable s))))
    (when (and +sys-is-macos+ (< now-ns (procs-scanner-net-until-ns s))
               (>= (sat- now-ns (procs-scanner-net-last-ns s)) 4900000000))
      (procs-scanner-sample-net s now-ns))
    (when (and +sys-is-macos+ (> (hash-table-count (procs-scanner-net-rates s)) 0)
               (< now-ns (procs-scanner-net-until-ns s)))
      (loop for p across (procs-scanner-list s)
            do (let ((r (gethash (procs-proc-pid p) (procs-scanner-net-rates s))))
                 (when r
                   (setf (procs-proc-rx p) (car r) (procs-proc-tx p) (cdr r)))))))
  nil)

#+win32
(defvar *procs-win-buf* (cons nil nil))

#+win32
(defun procs-scanner-scan-win (s dt)
  (let ((prev-map (procs-scanner-prev s))
        (next-map (procs-scanner-next s))
        (list (procs-scanner-list s)))
    (win-scan-procs *procs-win-buf*
                    (lambda (wp)
                      (let* ((pid (win-proc-info-pid wp))
                             (start (win-proc-info-start wp))
                             (cpu-ns (win-proc-info-cpu-ns wp))
                             (rd (win-proc-info-rd wp))
                             (wr (win-proc-info-wr wp))
                             (old (gethash pid prev-map))
                             (same (and old (= (procs-prev-start old) start)))
                             (cpu-pct (when (and same (> dt 0d0) (>= cpu-ns (procs-prev-cpu old)))
                                        (coerce (* 100d0 (/ (f64 (- cpu-ns (procs-prev-cpu old))) (* dt 1d9))) 'single-float)))
                             (rd-s (when (and same (> dt 0d0) (procs-prev-rd old) (>= rd (procs-prev-rd old)))
                                     (/ (f64 (- rd (procs-prev-rd old))) dt)))
                             (wr-s (when (and same (> dt 0d0) (procs-prev-wr old) (>= wr (procs-prev-wr old)))
                                     (/ (f64 (- wr (procs-prev-wr old))) dt))))
                        (setf (gethash pid next-map)
                              (make-procs-prev :start start :cpu cpu-ns :rd rd :wr wr))
                        (vector-push-extend
                         (make-procs-proc :pid pid :cpu cpu-pct :mem (win-proc-info-mem wp)
                                          :rd rd-s :wr wr-s
                                          :name (sys-utf8-prefix (win-proc-info-name wp) 32))
                         list)))))
  nil)

#+linux
(defun procs-scanner-openat (s path)
  (loop
    (let ((fd (procs-%openat (procs-scanner-proc-fd s) path (logior sb-posix:o-rdonly +sys-o-cloexec+))))
      (unless (and (< fd 0) (= (sys-errno) +eintr+)) (return fd)))))

#+linux
(defun procs-scanner-scan-linux (s dt cpu-w)
  (when (< (procs-scanner-proc-fd s) 0) (return-from procs-scanner-scan-linux nil))
  (multiple-value-bind (names ok) (sys-dir-names (procs-scanner-root s))
    (unless ok (return-from procs-scanner-scan-linux nil))
    (let ((dticks (procs-scanner-dticks s))
          (total-dticks 0)
          (buf (procs-scanner-sbuf s))
          (prev (procs-scanner-prev s))
          (next (procs-scanner-next s)))
      (setf (fill-pointer dticks) 0)
      (dolist (name names)
        (block one
          (unless (and (plusp (length name)) (ascii-digit-p (char name 0))) (return-from one))
          (let ((pid (zcatch (zparse-int name :i32) nil)))
            (unless pid (return-from one))
            ;; the previous reading; its fds move to the new one or stay for
            ;; close-fds (a process that is gone)
            (let ((oldp (gethash pid prev))
                  (fd -1) (n nil))
              ;; the stat fd kept from the last scan (a read fails once its
              ;; process is gone, even if the pid was reused), else open it
              (when (and oldp (>= (procs-prev-stat-fd oldp) 0))
                (setf fd (procs-prev-stat-fd oldp))
                (setf (procs-prev-stat-fd oldp) -1)
                (setf n (zcatch (sys-pread-once fd buf) nil))
                (unless n
                  (sys-close fd)
                  (setf (procs-scanner-open-fds s) (sat- (procs-scanner-open-fds s) 1))
                  (setf fd -1)))
              (unless n
                (when (> (+ (length name) 5) 47) (return-from one))
                (setf fd (procs-scanner-openat s (zfmt "{s}/stat" name)))
                (when (< fd 0) (return-from one))
                (setf n (zcatch (sys-pread-once fd buf) nil))
                (if (or (null n) (>= (procs-scanner-open-fds s) (procs-scanner-fd-budget s)))
                    (progn (sys-close fd) (setf fd -1))
                    (incf (procs-scanner-open-fds s))))
              (unless n (return-from one))
              (let ((st (procs-parse-stat-octets buf 0 n)))
                (unless st
                  (when (>= fd 0)
                    (sys-close fd)
                    (setf (procs-scanner-open-fds s) (sat- (procs-scanner-open-fds s) 1)))
                  (return-from one))
                (let* ((p (make-procs-proc :pid pid :mem (* (procs-stat-fields-rss-pages st) (procs-scanner-page s))))
                       (same (and oldp (= (procs-prev-start oldp) (procs-stat-fields-start st))))
                       (old-cpu (if same (procs-prev-cpu oldp) 0))
                       (old-denied (and same (procs-prev-io-denied oldp)))
                       (ticks (procs-stat-fields-ticks st))
                       (np (make-procs-prev :start (procs-stat-fields-start st) :cpu ticks :stat-fd fd))
                       (dtk +procs-no-dticks+))
                  (procs-proc-set-name p (procs-stat-fields-comm st))
                  (when same
                    (setf dtk (sat- ticks old-cpu))
                    (when (> dt 0)
                      (incf total-dticks dtk)
                      (setf (procs-proc-cpu p) (f32 (* (/ (/ (f64 dtk) 100d0) dt) 100)))))
                  ;; storage I/O: readable for our own processes only; a denied
                  ;; process is not retried. /proc/<pid>/io sums every thread and
                  ;; costs as much as stat, so a process that used no CPU since the
                  ;; last scan (it cannot have issued I/O) keeps its counters. Its
                  ;; fd is kept like stat's (only for the same process: a reused
                  ;; pid opens afresh)
                  (cond ((and same (= ticks old-cpu) (not old-denied))
                         (setf (procs-prev-rd np) (procs-prev-rd oldp)
                               (procs-prev-wr np) (procs-prev-wr oldp)
                               (procs-prev-io-denied np) (procs-prev-io-denied oldp)
                               (procs-prev-io-fd np) (procs-prev-io-fd oldp))
                         (setf (procs-prev-io-fd oldp) -1)
                         (when (and (> dt 0) (procs-prev-rd np))
                           (setf (procs-proc-rd p) 0d0 (procs-proc-wr p) 0d0)))
                        ((not old-denied)
                         (let ((io-n (procs-scanner-read-io s (if same oldp nil) name np)))
                           (if io-n
                               (multiple-value-bind (rd wr) (procs-parse-io-octets (procs-scanner-ibuf s) 0 io-n)
                                 (when rd
                                   (setf (procs-prev-rd np) rd (procs-prev-wr np) wr)
                                   (when (and same (> dt 0) (procs-prev-rd oldp) (procs-prev-wr oldp))
                                     (setf (procs-proc-rd p) (/ (f64 (sat- rd (procs-prev-rd oldp))) dt)
                                           (procs-proc-wr p) (/ (f64 (sat- wr (procs-prev-wr oldp))) dt)))))
                               (setf (procs-prev-io-denied np) t))))
                        (t (setf (procs-prev-io-denied np) t)))
                  (setf (gethash pid next) np)
                  (vector-push-extend p (procs-scanner-list s))
                  (vector-push-extend dtk dticks)))))))
      ;; energy estimate: package power split by each process's CPU time
      (when (and cpu-w (> total-dticks 0) (> dt 0))
        (loop for p across (procs-scanner-list s)
              for dtk across dticks
              do (unless (= dtk +procs-no-dticks+)
                   (let ((share (/ (f64 dtk) (f64 total-dticks))))
                     (setf (procs-proc-watts p) (f32 (* share cpu-w))))))))))

#+linux
(defun procs-scanner-read-io (s old name np)
  "/proc/<pid>/io through the fd kept for the same process (OLD), else a
fresh open; the byte count read into the scanner's ibuf, or nil. The fd is kept in NP (within the fd budget)
only for a process seen before that used CPU: a process's first read does
not keep one, so idle processes do not each pin an open file and its
page-sized kernel buffer. A kept fd that fails (the process changed its
credentials) is retried by a fresh open, as without kept fds."
  (let ((buf (procs-scanner-ibuf s)))
    (when (and old (>= (procs-prev-io-fd old) 0))
      (let ((fd (procs-prev-io-fd old)))
        (setf (procs-prev-io-fd old) -1)
        (let ((n (zcatch (sys-pread-once fd buf) nil)))
          (when n
            (setf (procs-prev-io-fd np) fd)
            (return-from procs-scanner-read-io n))
          (sys-close fd)
          (setf (procs-scanner-open-fds s) (sat- (procs-scanner-open-fds s) 1)))))
    (when (> (+ (length name) 3) 47) (return-from procs-scanner-read-io nil))
    (let ((fd (procs-scanner-openat s (zfmt "{s}/io" name))))
      (when (< fd 0) (return-from procs-scanner-read-io nil))
      (let ((n (zcatch (sys-pread-once fd buf) nil)))
        (unless n
          (sys-close fd)
          (return-from procs-scanner-read-io nil))
        (if (and old (< (procs-scanner-open-fds s) (procs-scanner-fd-budget s)))
            (progn (setf (procs-prev-io-fd np) fd)
                   (incf (procs-scanner-open-fds s)))
            (sys-close fd))
        n))))

#+darwin
(defun procs-list-all-pids (s)
  "Every pid (Zig darwin.listAllPids), in the scanner's buffer grown to
what the kernel reports; returns the count."
  (loop
    (let* ((need (procs-%proc-listallpids (sb-sys:int-sap 0) 0))
           (want (+ (max need 64) 64)))
      (when (< (length (procs-scanner-pids s)) want)
        (setf (procs-scanner-pids s) (make-array (+ want (floor want 4)) :element-type '(signed-byte 32))))
      (let* ((buf (procs-scanner-pids s))
             (n (sb-sys:with-pinned-objects (buf)
                  (procs-%proc-listallpids (sb-sys:vector-sap buf) (* 4 (length buf))))))
        (when (<= n 0) (return 0))
        (when (< n (length buf)) (return n))
        (setf (procs-scanner-pids s) (make-array (* 2 (length buf)) :element-type '(signed-byte 32)))))))

#+darwin
(defun procs-scanner-scan-mac (s dt)
  (let* ((n (procs-list-all-pids s))
         (pids (procs-scanner-pids s))
         (ri (procs-scanner-ri s)))
    (dotimes (i n)
      (let ((pid (aref pids i)) (energy-ok t))
        (block one
          (when (<= pid 0) (return-from one))
          (flet ((rusage (flavor)
                   (sb-sys:with-pinned-objects (ri)
                     (procs-%proc-pid-rusage pid flavor (sb-sys:vector-sap ri)))))
            (unless (zerop (rusage 6))
              (setf energy-ok nil)
              ;; macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
              ;; worked, a failure means no access: skip the second call.
              (when (or (procs-scanner-v6-ok s) (/= 0 (rusage 4)))
                (incf (procs-scanner-unreadable s))
                (return-from one))))
          (when energy-ok (setf (procs-scanner-v6-ok s) t))
          (flet ((f (k) (procs-u64le ri (+ 16 (* 8 k)))))
            (let* ((cpu-ns (floor (* (sat+u64 (f 0) (f 1)) (procs-scanner-tb-num s)) (procs-scanner-tb-den s)))
                   (energy (cond ((and energy-ok (> (f 40) 0)) (f 40))
                                 ((> (f 31) 0) (f 31))))
                   (p (make-procs-proc :pid pid :mem (f 7)))
                   (np (make-procs-prev :start (f 8) :cpu (u64 cpu-ns) :rd (f 16) :wr (f 17) :energy energy))
                   (old (gethash pid (procs-scanner-prev s))))
              (when (and old (= (procs-prev-start old) (procs-prev-start np)) (> dt 0))
                (setf (procs-proc-cpu p) (f32 (* (/ (/ (f64 (sat- (procs-prev-cpu np) (procs-prev-cpu old))) 1d9) dt) 100)))
                (setf (procs-proc-rd p) (/ (f64 (sat- (procs-prev-rd np) (or (procs-prev-rd old) 0))) dt))
                (setf (procs-proc-wr p) (/ (f64 (sat- (procs-prev-wr np) (or (procs-prev-wr old) 0))) dt))
                (when (and energy (procs-prev-energy old))
                  (setf (procs-proc-watts p) (f32 (/ (/ (f64 (sat- energy (procs-prev-energy old))) 1d9) dt)))))
              (setf (gethash pid (procs-scanner-next s)) np)
              (vector-push-extend p (procs-scanner-list s)))))))))

(defun procs-scanner-sample-net (s now-ns)
  "Per-process network bytes from one run of nettop (macOS). Its counters
are per open socket, so a closed socket lowers a total: such deltas count
as 0."
  (unless (and +sys-is-macos+ (procs-scanner-net-ok s)) (return-from procs-scanner-sample-net nil))
  (let ((dt (if (> (procs-scanner-net-last-ns s) 0)
                (/ (f64 (- now-ns (procs-scanner-net-last-ns s))) 1d9)
                0d0)))
    (setf (procs-scanner-net-last-ns s) now-ns)
    (let ((out (procs-run-capture '("/usr/bin/nettop" "-P" "-L" "1" "-x" "-n" "-J" "bytes_in,bytes_out") 1500))
          (cur (make-hash-table)))
      (unless out (return-from procs-scanner-sample-net nil))
      (clrhash (procs-scanner-net-rates s))
      (dolist (line (split-scalar out #\Newline))
        (multiple-value-bind (pid rx tx) (procs-parse-nettop-line line)
          (when pid
            (setf (gethash pid cur) (cons rx tx))
            (when (> dt 0)
              (let ((p (gethash pid (procs-scanner-net-prev s))))
                (when p
                  (setf (gethash pid (procs-scanner-net-rates s))
                        (cons (/ (f64 (sat- rx (car p))) dt) (/ (f64 (sat- tx (cdr p))) dt)))))))))
      (setf (procs-scanner-net-prev s) cur)))
  nil)

(defun procs-scanner-want-net (s now-ns)
  "Keep network sampling on while a client sorts by network."
  (unless (and +sys-is-macos+ (procs-scanner-net-ok s)) (return-from procs-scanner-want-net nil))
  (let ((was (< now-ns (procs-scanner-net-until-ns s))))
    (setf (procs-scanner-net-until-ns s) (+ now-ns 10000000000))
    (unless was
      (setf (procs-scanner-net-last-ns s) 0)
      (procs-scanner-sample-net s now-ns)))
  nil)

(defun procs-read-at (dirfd path cap how)
  "Read a file under /proc (relative to DIRFD) into CAP bytes: :once for
files generated whole on each read; cmdline is read from the process's
memory and keeps :all. A byte string or nil."
  #-linux (declare (ignore dirfd path cap how))
  #-linux nil
  #+linux
  (when (and (>= dirfd 0) (plusp (length path)))
    (let ((fd (loop (let ((r (procs-%openat dirfd path (logior sb-posix:o-rdonly +sys-o-cloexec+))))
                      (unless (and (< r 0) (= (sys-errno) +eintr+)) (return r))))))
      (when (>= fd 0)
        (unwind-protect
             (let* ((buf (make-octets cap))
                    (n (zcatch (if (eq how :once) (sys-pread-once fd buf) (sys-pread-all fd buf)) nil)))
               (and n (octets->bstr buf 0 n)))
          (sys-close fd))))))

(defun procs-scanner-write (s out &key (key :cpu) (n 20) (args t))
  "Answer: header, then the top N rows for KEY. ARGS: send command lines
(the Unix socket); TCP clients get names only by default."
  (codec-buf-bytes out (zfmt "sort={s}\nkeys={s}\nenergy={s}\nprocs={d}\nunreadable={d}\nwindow={d:.2}\ninterval={d}\n\n"
                             (procs-key-name key) (procs-scanner-keys-text s)
                             (if (procs-scanner-energy-est s) "est" "measured")
                             (+ (length (procs-scanner-list s)) (procs-scanner-unreadable s))
                             (procs-scanner-unreadable s) (procs-scanner-window-s s)
                             (floor (procs-scanner-period-ns s) 1000000000)))
  (let ((top (procs-top-n (procs-scanner-list s) key (min n 500))))
    (loop for i across top
          do (let ((p (aref (procs-scanner-list s) i))
                   (user "") (argv ""))
               #+linux
               (progn
                 (let ((tx (procs-read-at (procs-scanner-proc-fd s) (zfmt "{d}/status" (procs-proc-pid p)) 2048 :once)))
                   (when tx
                     (let ((uid (procs-parse-status-uid tx)))
                       (when uid (setf user (procs-users-name (procs-scanner-users s) uid))))))
                 (when args
                   (let ((tx (procs-read-at (procs-scanner-proc-fd s) (zfmt "{d}/cmdline" (procs-proc-pid p)) 512 :all)))
                     (when tx (setf argv (procs-cmdline tx 512))))))
               #+darwin
               (let ((pid (procs-proc-pid p)))
                 (let* ((nb (make-octets 64))
                        (k (sb-sys:with-pinned-objects (nb) (procs-%proc-name pid (sb-sys:vector-sap nb) 64))))
                   (when (> k 0) (procs-proc-set-name p (octets->bstr nb 0 (min k 64)))))
                 (let ((si (make-octets 64)))
                   (when (= 64 (sb-sys:with-pinned-objects (si)
                                 (procs-%proc-pidinfo pid 13 0 (sb-sys:vector-sap si) 64)))
                     (setf user (procs-users-name (procs-scanner-users s) (procs-u32le si 36)))
                     (when (zerop (length (procs-proc-name p)))
                       (procs-proc-set-name p (octets->bstr si 16 (or (position 0 si :start 16 :end 32) 32))))))
                 (when args
                   ;; the argument area includes the environment: it can be
                   ;; far over a page, and a short buffer fails the call
                   (unless (procs-scanner-args-buf s)
                     (setf (procs-scanner-args-buf s) (make-octets (* 256 1024))))
                   (let* ((ab (procs-scanner-args-buf s))
                          (mib (make-array 3 :element-type '(signed-byte 32) :initial-contents (list 1 49 pid)))
                          (lenb (make-octets 8)))
                     (let ((len (length ab)))
                       (dotimes (b 8) (setf (aref lenb b) (ldb (cl:byte 8 (* 8 b)) len))))
                     (when (zerop (sb-sys:with-pinned-objects (ab mib lenb)
                                    (procs-%sysctl (sb-sys:vector-sap mib) 3 (sb-sys:vector-sap ab)
                                                   (sb-sys:vector-sap lenb) (sb-sys:int-sap 0) 0)))
                       (let ((len (min (procs-u64le lenb 0) (length ab))))
                         (setf argv (procs-proc-args2 (subseq ab 0 len) 512)))))))
               (procs-write-row out p user argv))))
  nil)

(defun procs-run-capture (argv ms)
  "Run a program (no shell, empty environment) and collect its stdout as a
byte string, waiting at most MS milliseconds; nil when it cannot start."
  (let ((proc (ignore-errors
               (sb-ext:run-program (first argv) (rest argv) :search nil :environment '()
                                                             :input nil :error nil :output :stream :wait nil
                                                             :external-format :latin-1))))
    (unless proc (return-from procs-run-capture nil))
    (unwind-protect
         (let* ((fd (sb-sys:fd-stream-fd (sb-ext:process-output proc)))
                (deadline (+ (sys-mono-ns) (* ms 1000000)))
                (buf (make-octets 8192))
                (out (make-codec-buf 8192)))
           (loop
             (let ((now (sys-mono-ns)))
               (when (>= now deadline) (return))
               (when (<= (net-poll1 fd +pollin+ (1+ (floor (- deadline now) 1000000))) 0) (return))
               (let ((n (zcatch (sys-read fd buf) -1)))
                 (when (<= n 0) (return))
                 (codec-buf-bytes out buf 0 n)
                 (when (> (codec-buf-len out) (ash 4 20)) (return)))))
           (octets->bstr (codec-buf-data out) 0 (codec-buf-len out)))
      (when (sb-ext:process-alive-p proc)
        (ignore-errors (sb-ext:process-kill proc 9))
        (ignore-errors (sb-ext:process-wait proc)))
      (ignore-errors (sb-ext:process-close proc)))))
