;;;; dev.lisp: development commands, not in the usage text. bench-jobs,
;;;; bench-sample and bench-procs are zig/src/main.zig's; recode,
;;;; rebuild-rollups, fuzz-chunks and fuzz-wal are vitals-c's (c/src/dev.c),
;;;; with the same behaviour and output.

(in-package :vitals)

;;; ------------------------------------------------------------ recode

(defun dev-split-path (path)
  "(values dir name) of PATH, \".\" when it has no slash."
  (let ((slash (position #\/ path :from-end t)))
    (if slash
        (values (subseq path 0 slash) (subseq path (1+ slash)))
        (values "." path))))

(defun dev-recode (in out)
  "Decode IN and re-encode it to OUT; report whether the bytes are identical.
Exit code: 0 identical, 3 different, 1 unreadable or corrupt."
  (let ((data (zcatch (sys-read-file-octets (store-fmtz in) (ash 256 20)) nil)))
    (unless data
      (sys-eprint "vitals: cannot read {s}\n" in)
      (return-from dev-recode 1))
    (let* ((scratch (make-codec-scratch))
           (w nil)
           (ok (zcatch
                (let* ((cr (store-chunk-reader-open data))
                       (cols (store-make-cols (store-chunk-reader-slots cr))))
                  (setf w (store-chunk-writer-init scratch (store-chunk-reader-kind cr) (store-chunk-reader-start cr)
                                                   (store-chunk-reader-interval cr) (store-chunk-reader-slots cr)))
                  (loop
                    (let ((e (store-chunk-reader-next cr)))
                      (unless e (return t))
                      (let ((outs (if (= (store-entry-ncols e) 1) (vector (svref cols 0)) cols)))
                        (store-decode-entry e outs scratch)
                        (store-chunk-writer-add-series w (store-entry-name e) (store-entry-scale e) outs)))))
                nil)))
      (unless ok
        (sys-eprint "vitals: {s}: Corrupt\n" in)
        (return-from dev-recode 1))
      (let ((bytes (store-chunk-writer-finish w))
            (o (make-sys-out 1)))
        (multiple-value-bind (dir name) (dev-split-path out)
          (zcatch (sys-write-atomic dir name bytes)))
        (let ((same (equalp bytes data)))
          (zprint o "{s}: {d} -> {d} bytes, {s}\n" in (length data) (length bytes) (if same "identical" "DIFFERENT"))
          (sys-out-flush o)
          (if same 0 3))))))

;;; ------------------------------------------------------------ rebuild-rollups

(defun dev-rebuild-rollups (cfg src dst)
  "Re-derive the 1m and 15m tiers of SRC from its raw chunks into DST."
  (let* ((rdir (store-tier-dir src "raw"))
         (scratch (make-codec-scratch))
         (done 0)
         (ts (config-config-tiers cfg)))
    (loop for s across (store-list-chunks rdir)
          do (let* ((data (zcatch (store-read-chunk rdir s) nil))
                    (cr (and data (zcatch (store-chunk-reader-open data) nil))))
               (when (and cr (eq (store-chunk-reader-kind cr) :raw))
                 (let ((raws '()))
                   (loop
                     (let ((e (zcatch (store-chunk-reader-next cr) nil)))
                       (unless e (return))
                       (let ((v (make-array (store-chunk-reader-slots cr) :element-type '(signed-byte 64))))
                         (when (zcatch (progn (store-decode-entry e (list v) scratch) t) nil)
                           (push (make-store-raw-series :name (store-entry-name e) :scale (store-entry-scale e) :vals v)
                                 raws)))))
                   (setf raws (nreverse raws))
                   (dolist (tier (list (store-tiers-m1 ts) (store-tiers-m15 ts)))
                     (zcatch (store-rollup-into scratch dst tier (store-chunk-reader-start cr)
                                                (store-chunk-reader-interval cr) raws nil)))
                   (incf done)))))
    (let ((o (make-sys-out 1)))
      (zprint o "rolled up {d} raw chunks into {s}\n" done dst)
      (sys-out-flush o))
    0))

;;; ------------------------------------------------------------ fuzzing

(defvar *dev-rng-state* 0)
(declaim (type (unsigned-byte 64) *dev-rng-state*))

(defun dev-rnd ()
  "splitmix64, as vitals-c's rnd()."
  (let ((z (setf *dev-rng-state* (u64 (+ *dev-rng-state* #x9E3779B97F4A7C15)))))
    (setf z (u64 (* (logxor z (ash z -30)) #xBF58476D1CE4E5B9)))
    (setf z (u64 (* (logxor z (ash z -27)) #x94D049BB133111EB)))
    (logxor z (ash z -31))))

(defun dev-rnd-below (n)
  (if (zerop n) 0 (mod (dev-rnd) n)))

(defun dev-mutate (b keep-prefix)
  "1..8 random edits of the adjustable octet vector B: bit flips,
random/boundary bytes, insertions, deletions and runs of bytes >= 0x80
(long varints, huge counts)."
  (let ((edits (1+ (dev-rnd-below 8))))
    (dotimes (k edits)
      (when (<= (length b) (1+ keep-prefix)) (return))
      (let ((pos (+ keep-prefix (dev-rnd-below (- (length b) keep-prefix)))))
        (case (dev-rnd-below 6)
          (0 (setf (aref b pos) (logxor (aref b pos) (ash 1 (dev-rnd-below 8)))))
          (1 (setf (aref b pos) (u8 (dev-rnd))))
          (2 (setf (aref b pos) (aref #(0 1 #x7f #x80 #xff #xfe) (dev-rnd-below 6))))
          (3 (let* ((n (1+ (dev-rnd-below 8)))
                    (len (length b)))
               (dotimes (i n) (vector-push-extend 0 b))
               (replace b b :start1 (+ pos n) :start2 pos :end2 len)
               (dotimes (i n) (setf (aref b (+ pos i)) (u8 (dev-rnd))))))
          (4 (let ((n (min (1+ (dev-rnd-below 8)) (- (length b) pos))))
               (replace b b :start1 pos :start2 (+ pos n))
               (decf (fill-pointer b) n)))
          (t (let ((n (1+ (dev-rnd-below 10))))
               (loop for i from 0 below n
                     while (< (+ pos i) (length b))
                     do (setf (aref b (+ pos i)) (logior #x80 (u8 (dev-rnd)))))))))))
  nil)

(defun dev-make-bytes (&optional (n 0))
  (make-array n :element-type '(unsigned-byte 8) :adjustable t :fill-pointer n))

(defun dev-push-u32 (b v)
  (dotimes (i 4) (vector-push-extend (ldb (cl:byte 8 (* 8 i)) v) b)))

(defun dev-simple (b)
  (coerce b 'octets))

(defun dev-fuzz-chunks (from out iters seed)
  (unless from
    (sys-eprint "usage: vitals fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]\n")
    (return-from dev-fuzz-chunks 2))
  (setf *dev-rng-state* seed)
  (let ((seeds (make-array 0 :adjustable t :fill-pointer 0))
        (tiers '("raw" "1m" "15m")))
    (dolist (tn tiers)
      (let* ((dir (store-tier-dir from tn))
             (starts (store-list-chunks dir))
             (n (length starts)))
        (loop for i from (if (> n 4) (- n 4) 0) below n
              while (< (length seeds) 64)
              do (let ((d (zcatch (store-read-chunk dir (aref starts i)) nil)))
                   (when d (vector-push-extend (cons d tn) seeds))))))
    (when (zerop (length seeds))
      (sys-eprint "vitals: no chunks under {s}\n" from)
      (return-from dev-fuzz-chunks 1))
    (when out
      (dolist (tn tiers) (zcatch (sys-mkdirp (store-tier-dir out tn)))))
    (let ((decoded 0) (rejected 0)
          (scratch (make-codec-scratch))
          (o (make-sys-out 1)))
      (dotimes (it iters)
        (let* ((sd (aref seeds (dev-rnd-below (length seeds))))
               (src (car sd)))
          (when (>= (length src) 8)
            (let ((b (dev-make-bytes (- (length src) 4))))
              (replace b src)
              (dev-mutate b (if (zerop (dev-rnd-below 4)) 0 4))
              (let ((data (dev-simple b)))
                (dev-push-u32 b (store-crc32 data))
                (setf data (dev-simple b))
                (if (zcatch
                     (let* ((cr (store-chunk-reader-open data))
                            (cols (store-make-cols (store-chunk-reader-slots cr))))
                       (loop
                         (let ((e (store-chunk-reader-next cr)))
                           (unless e (return t))
                           (store-decode-entry e (if (= (store-entry-ncols e) 1) (vector (svref cols 0)) cols)
                                               scratch))))
                     nil)
                    (incf decoded)
                    (incf rejected))
                (when out
                  ;; unique names near the seed data's time, so range queries that
                  ;; filter by file name still reach the (header-timed) slots
                  (zcatch (sys-write-atomic (store-tier-dir out (cdr sd))
                                            (zfmt "{d}.vch" (+ 1796000000 (* it 60))) data))))))))
      (zprint o "{d} mutations: {d} decoded, {d} rejected, 0 crashes\n" iters decoded rejected)
      (when out
        ;; query every tier of the corpus in-process too
        (let ((tt (make-store-tiers)))
          (dolist (tr (list (store-tiers-raw tt) (store-tiers-m1 tt) (store-tiers-m15 tt)))
            (let ((res (store-new-result '("cpu" "mem.used" "load1") 1796000000
                                         (+ 1796000000 (* (min iters 1000000) 60) (* 30 86400)) 600
                                         (store-tier-name tr))))
              (store-query-files out tr res))))
        (zprint o "queried the corpus: ok\n"))
      (sys-out-flush o))
    0))

(defun dev-wal-rec (w p)
  (dev-push-u32 w (length p))
  (dev-push-u32 w (store-crc32 (dev-simple p)))
  (loop for x across p do (vector-push-extend x w)))

(defun dev-push-varint (b v)
  (loop while (>= v #x80)
        do (vector-push-extend (logior #x80 (logand v #x7f)) b)
           (setf v (ash v -7)))
  (vector-push-extend v b))

(defun dev-fuzz-wal (iters seed)
  "WAL replay with CRC-valid mutated records (wild deltas, bad ids, huge counts)."
  (setf *dev-rng-state* seed)
  (let ((root (zfmt "{s}/vitals-lisp-fuzzwal-{d}"
                    (string-right-trim "/\\" (or (sys-getenv "TMPDIR")
                                                 #+win32 (sys-getenv "TEMP")
                                                 "/tmp"))
                    (sb-posix:getpid)))
        (recovered 0)
        (hour 1796594400))
    (dotimes (it iters)
      (sys-mkdirp root)
      (let ((w (dev-make-bytes)) (p (dev-make-bytes)))
        (vector-push-extend (char-code #\H) p)
        (dotimes (i 8) (vector-push-extend (ldb (cl:byte 8 (* 8 i)) hour) p))
        (dev-push-u32 p 1)
        (dev-wal-rec w p)
        (let ((nser (1+ (dev-rnd-below 6))))
          (dotimes (i nser)
            (setf (fill-pointer p) 0)
            (vector-push-extend (char-code #\D) p)
            (dev-push-varint p i)
            (dev-push-varint p (1+ (dev-rnd-below 100)))
            (let ((nm (zfmt "s{d}" i)))
              (dev-push-varint p (length nm))
              (loop for c across nm do (vector-push-extend (char-code c) p)))
            (dev-wal-rec w p))
          (let ((nsamp (1+ (dev-rnd-below 20))))
            (dotimes (k nsamp)
              (setf (fill-pointer p) 0)
              (vector-push-extend (char-code #\S) p)
              (dev-push-varint p (dev-rnd-below 4000))
              (dev-push-varint p nser)
              (dotimes (i nser)
                (case (dev-rnd-below 4)
                  (0 (dev-push-varint p 0))
                  (1 (dev-push-varint p (1+ (dev-rnd-below 100))))
                  (t (dev-push-varint p (dev-rnd))))) ; wild deltas
              ;; sometimes mutate the payload itself (CRC recomputed below)
              (when (zerop (dev-rnd-below 3)) (dev-mutate p 1))
              (dev-wal-rec w p))))
        (when (zerop (dev-rnd-below 4))
          ;; a torn tail
          (dev-push-u32 w 50)
          (vector-push-extend 1 w))
        (sys-write-atomic root "wal" (dev-simple w))
        (let* ((reg (make-series-registry))
               (db (db-db-init root (make-store-tiers) reg)))
          (setf (db-db-log db) (lambda (msg) (declare (ignore msg))))
          (when (zcatch (progn (db-db-recover db (+ hour (* 4 3600))) t) nil)
            (incf recovered))
          (db-db-deinit db))
        ;; clean the temp data dir
        (store-rm-tree root)))
    (let ((o (make-sys-out 1)))
      (zprint o "{d} WAL replays: {d} recovered, 0 crashes\n" iters recovered)
      (sys-out-flush o))
    0))

;;; ------------------------------------------------------------ benchmarks (zig/src/main.zig)

(defun dev-thread-cpu-ns ()
  #+win32 (win-thread-cpu-ns)
  #-win32
  (multiple-value-bind (sec nsec) (sb-unix:clock-gettime #+darwin 16 #-darwin 3) ; CLOCK_THREAD_CPUTIME_ID
    (+ (* sec 1000000000) nsec)))

(defun dev-rusage-us ()
  "User plus system CPU of this process, in microseconds."
  #+win32 (win-process-cpu-us)
  #-win32
  (multiple-value-bind (ok utime stime) (sb-unix:unix-getrusage sb-unix:rusage_self)
    (declare (ignore ok))
    (+ utime stime)))

(defun dev-bench-procs (args)
  "Development: CPU per process scan and per `p` answer (the daemon's
process panel), scans --sleep-ms apart (default 2000, as the daemon)."
  (let* ((n (zcatch (zparse-int (or (main-args-opt args "-n") "10") :usize) 10))
         (pause (zcatch (zparse-int (or (main-args-opt args "--sleep-ms") "2000") :u32) 2000))
         (s (procs-scanner-init))
         (scan-ns 0) (write-ns 0)
         (b (make-codec-buf)))
    (procs-scanner-scan s (sys-mono-ns) 50d0)
    (dotimes (i n)
      (sys-sleep-ms pause)
      (let ((t0 (dev-thread-cpu-ns)))
        (procs-scanner-scan s (sys-mono-ns) 50d0)
        (let ((t1 (dev-thread-cpu-ns)))
          (codec-buf-clear b)
          (procs-scanner-write s b :key :cpu :n 70)
          (incf scan-ns (- t1 t0))
          (incf write-ns (- (dev-thread-cpu-ns) t1)))))
    (let ((out (make-sys-out 1)))
      (zprint out "{d} processes ({d} unreadable): scan {d} us CPU, answer (70 rows) {d} us CPU\n"
              (length (procs-scanner-list s)) (procs-scanner-unreadable s)
              (floor (floor scan-ns n) 1000) (floor (floor write-ns n) 1000))
      (sys-out-flush out))
    nil))

(defun dev-bench-jobs (cfg args)
  "Development: CPU per job-tracker tick, by phase (uses --data for job files)."
  (let* ((n (zcatch (zparse-int (or (main-args-opt args "-n") "20") :usize) 20))
         (reg (make-series-registry))
         (col (collect-collector-init reg))
         (s (make-series-sample))
         (tr (jobs-tracker-init cfg col))
         (tm (sys-now)))
    (decf tm (mod tm 2))
    (dotimes (i 2)
      (series-sample-reset s (series-registry-count reg) (sys-now))
      (collect-collector-sample col s)
      (jobs-tracker-tick tr tm col)
      (incf tm 2)
      (sys-sleep-ms 1000))
    (fill *jobs-prof-ns* 0)
    (dotimes (i n)
      (sys-sleep-ms 2000)
      (series-sample-reset s (series-registry-count reg) (sys-now))
      (collect-collector-sample col s)
      (jobs-tracker-tick tr tm col)
      (incf tm 2))
    (let ((out (make-sys-out 1)) (total 0))
      (loop for ns across *jobs-prof-ns*
            for name across +jobs-prof-names+
            do (zprint out "{s}: {d} us/tick\n" name (floor (floor ns n) 1000))
               (incf total ns))
      (zprint out "total: {d} us/tick ({d} jobs)\n" (floor (floor total n) 1000) (length (jobs-tracker-jobs tr)))
      (sys-out-flush out))
    nil))

(defun dev-bench-sample (args)
  (let* ((n (zcatch (zparse-int (or (main-args-opt args "-n") "20") :usize) 20))
         (pause (zcatch (zparse-int (or (main-args-opt args "--sleep-ms") "100") :u32) 100))
         (reg (make-series-registry))
         (col (collect-collector-init reg))
         (s (make-series-sample)))
    (series-sample-reset s (series-registry-count reg) (sys-now))
    (collect-collector-sample col s)
    #+linux (setf *collect-linux-linux-profile* t)
    (let ((t0 (sys-mono-ns))
          (r0 (dev-rusage-us)))
      (dotimes (i n)
        (sys-sleep-ms pause)
        (series-sample-reset s (series-registry-count reg) (sys-now))
        (collect-collector-sample col s))
      (let ((el (- (sys-mono-ns) t0 (* n pause 1000000)))
            (out (make-sys-out 1))
            (cpu-us (- (dev-rusage-us) r0)))
        (zprint out "{d} series, {d} samples, avg {d} us/sample wall, {d} us/sample CPU\n"
                (series-registry-count reg) n (floor (floor el n) 1000) (floor cpu-us n))
        #+darwin
        (loop for ns across *collect-macos-prof-ns*
              for name across +collect-macos-prof-names+
              do (zprint out "  {s}: {d} us\n" name (floor (floor ns (1+ n)) 1000)))
        #+linux
        (loop for nm in '("temps" "rapl" "nvml" "amd" "procs" "stat" "psi" "mem" "disk+net")
              for i from 0
              do (zprint out "  {s:<9} {d} us\n" nm (floor (floor (aref *collect-linux-linux-prof-ns* i) n) 1000)))
        (loop for sr across (series-registry-list reg)
              for i from 0
              do (let ((v (series-sample-get s i)))
                   (if (= v +missing+)
                       (zprint out "{s}=-  " (series-series-name sr))
                       (zprint out "{s}={d}/{d}  " (series-series-name sr) v (series-series-scale sr)))))
        (zprint out "\n")
        (sys-out-flush out)))
    nil))
