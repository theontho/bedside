;;;; import.lisp: `vitals import-host-telemetry DIR` (port of
;;;; zig/src/import.zig): import the archives of the older Python
;;;; host-telemetry collector (DIR = its state directory with raw/, 1m/ and
;;;; 15m/ holding YYYY-MM-DD.htz (xz) and .csv files).
;;;;
;;;; - raw rows become raw chunks (when within raw retention) and are rolled
;;;;   up into the 1m and 15m tiers exactly as live data would be;
;;;; - for days without raw files, 1m archives are merged into the 1m and 15m
;;;;   tiers, and 15m archives into the 15m tier (min is unknown there and is
;;;;   stored as the average);
;;;; - hours that vitals already has a raw chunk for, and the current hour,
;;;;   are skipped, so existing data always wins. The daemon must not be
;;;;   running (the data directory lock is taken).
;;;;
;;;; Metric names are mapped to vitals names (see `import-map-name`); unknown
;;;; metrics are kept under an `ht.` prefix.
;;;;
;;;; Text is parsed as octets (a day of raw CSV is ~15 MB; a Lisp string
;;;; would be four times that).

(in-package :vitals)

(sb-alien:define-alien-routine ("flock" import-%flock) sb-alien:int
  (fd sb-alien:int) (op sb-alien:int))

(deftype import-col () '(simple-array (signed-byte 64) (*)))

(defstruct import-segment
  (specs #() :type simple-vector)       ; of strings
  (cols #() :type simple-vector)        ; of import-col
  ;; CSV only, while parsing: the columns as growable vectors (cols is set
  ;; from them at the end)
  (grow nil))

(defun import-segment-rows (s)
  (if (> (length (import-segment-cols s)) 0) (length (svref (import-segment-cols s) 0)) 0))

(defstruct import-table
  (host "" :type string)
  (segments '() :type list))

(defun import-spec-name (spec)
  (subseq spec 0 (or (position #\/ spec) (length spec))))

(defun import-spec-scale (spec)
  (let ((i (position #\/ spec)))
    (if (null i)
        1
        ;; "x/0" would write chunks with scale 0
        (max 1 (zparse-int-or (subseq spec (1+ i)) :u32 1)))))

;;; Timestamps an archive may hold: 1970 to about 2514. Others cannot be
;;; real, and the hour and bucket loops over them would overflow or not end.
(defconstant +import-max-import-time+ (ash 1 34))

(defun import-parse-i64 (d s e)
  "std.fmt.parseInt(i64, D[s..e), 10): plain digits fast, else the general
parser (underscores, errors InvalidCharacter / Overflow)."
  (declare (type octets d) (type index s e) (optimize (speed 3) (safety 1)))
  (let ((i s) (neg nil))
    (declare (type index i))
    (when (and (< i e) (or (= (aref d i) 45) (= (aref d i) 43)))
      (setf neg (= (aref d i) 45))
      (incf i))
    (if (and (< i e) (<= (- e i) 18)
             (loop for k of-type index from i below e always (<= 48 (aref d k) 57)))
        (let ((v 0))
          (declare (type (unsigned-byte 62) v))
          (loop for k of-type index from i below e do (setf v (+ (* v 10) (- (aref d k) 48))))
          (if neg (- v) v))
        (zparse-int (octets->bstr d s e) :i64))))

(defun import-parse-table (text archive)
  "Parse decompressed .htz text or live .csv text (octets or a byte string)."
  (let* ((d (if (stringp text) (bstr->octets text) text))
         (n (length d))
         (pos 0)
         (t0 (make-import-table))
         (segs '())
         (cur nil))
    (declare (type octets d) (type index n pos))
    (labels ((next-line ()
               ;; (values start end) of the next line, or nil
               (when (> pos n) (return-from next-line nil))
               (let* ((s pos) (e (or (position 10 d :start s) n)))
                 (setf pos (1+ e))
                 (values s e)))
             (starts (s e prefix)
               (and (>= (- e s) (length prefix))
                    (loop for k from 0 below (length prefix)
                          always (= (aref d (+ s k)) (char-code (char prefix k)))))))
      (loop
        (multiple-value-bind (ls le) (next-line)
          (unless ls (return))
          (when (> le ls)
            (if (= (aref d ls) 35)      ; #
                (cond
                  ((starts ls le "#ht1")
                   (dolist (word (tokenize-scalar (octets->bstr d ls le) #\Space))
                     (when (starts-with word "host=")
                       (setf (import-table-host t0) (subseq word 5)))))
                  ((starts ls le "#cols ")
                   (let* ((specs (coerce (split-scalar (octets->bstr d (+ ls 6) le) #\,) 'simple-vector))
                          (seg (make-import-segment
                                :specs specs
                                :cols (make-array (length specs) :initial-element (make-array 0 :element-type '(signed-byte 64)))
                                :grow (unless archive
                                        (let ((g (make-array (length specs))))
                                          (dotimes (i (length g) g)
                                            (setf (svref g i) (make-array 64 :element-type '(signed-byte 64)
                                                                             :adjustable t :fill-pointer 0))))))))
                     (push seg segs)
                     (setf cur seg)
                     (when archive
                       (multiple-value-bind (rs re) (next-line)
                         (unless rs (zfail "Corrupt"))
                         (unless (starts rs re "#rows ") (zfail "Corrupt"))
                         (let* ((nrows (zparse-int (trim (octets->bstr d (+ rs 6) re) '(#\Space #\Return)) :usize))
                                (cols (import-segment-cols seg)))
                           (dotimes (ci (length cols))
                             (multiple-value-bind (cs ce) (next-line)
                               (unless cs (zfail "Corrupt"))
                               ;; Zig allocates nrows first; a column line
                               ;; holds at most its length + 1 fields, so
                               ;; more rows than that end Corrupt anyway
                               (when (> nrows (ash 1 40)) (zfail "OutOfMemory"))
                               (let ((col (make-array (min nrows (1+ (- ce cs))) :element-type '(signed-byte 64)))
                                     (prev 0) (k 0))
                                 (declare (type i64 prev) (type index k))
                                 (when (> nrows 0)
                                   (let ((fs cs))
                                     (loop
                                       (let ((fe (or (position 44 d :start fs :end ce) ce)))
                                         (when (>= k nrows) (zfail "Corrupt"))
                                         (setf (aref col k)
                                               (if (= fe fs)
                                                   +missing+
                                                   (let ((sum (+ prev (import-parse-i64 d fs fe))))
                                                     (unless (typep sum 'i64) (zfail "Corrupt"))
                                                     (setf prev sum))))
                                         (incf k)
                                         (when (= fe ce) (return))
                                         (setf fs (1+ fe))))))
                                 (unless (= k nrows) (zfail "Corrupt"))
                                 (setf (svref cols ci) col))))))))))
                ;; live CSV row; a torn last line has the wrong field count
                (when (and (not archive) cur)
                  (let ((vals (make-array 512 :element-type '(signed-byte 64)))
                        (cnt 0) (ok t) (fs ls))
                    (declare (dynamic-extent vals) (type index cnt fs))
                    (loop
                      (let ((fe (or (position 44 d :start fs :end le) le)))
                        (when (>= cnt 512) (setf ok nil) (return))
                        (let ((v (if (= fe fs) +missing+ (handler-case (import-parse-i64 d fs fe)
                                                           (zig-error () nil)))))
                          (unless v (setf ok nil) (return))
                          (setf (aref vals cnt) v))
                        (incf cnt)
                        (when (= fe le) (return))
                        (setf fs (1+ fe))))
                    (when (and ok (= cnt (length (import-segment-specs cur))) (/= (aref vals 0) +missing+))
                      (let ((g (import-segment-grow cur)))
                        (dotimes (i cnt) (vector-push-extend (aref vals i) (svref g i)))))))))))
      (setf segs (nreverse segs))
      (dolist (sg segs)
        (let ((g (import-segment-grow sg)))
          (when g
            (dotimes (i (length g))
              (setf (svref (import-segment-cols sg) i) (coerce (svref g i) 'import-col)))
            (setf (import-segment-grow sg) nil))))
      (dolist (sg segs)
        (when (> (length (import-segment-cols sg)) 0)
          (loop for ts across (svref (import-segment-cols sg) 0)
                do (when (or (< ts 0) (>= ts +import-max-import-time+)) (zfail "Corrupt")))))
      (setf (import-table-segments t0) segs)
      t0)))

(defstruct import-target
  (name "" :type string)
  (scale 1 :type u32)
  (mul 1d0 :type double-float))

(defparameter +import-fixed-names+
  '(("cpu" "cpu" 10) ("usr" "cpu.usr" 1) ("sys" "cpu.sys" 1)
    ("iow" "cpu.iow" 1) ("nic" "cpu.nice" 1) ("load1" "load1" 100)
    ("run" "procs.run" 1) ("blk" "procs.blk" 1) ("forks" "forks" 1)
    ("mused" "mem.used" 1) ("mavail" "mem.avail" 1) ("mcache" "mem.cache" 1)
    ("swap" "swap.used" 1) ("zorig" "zram.orig" 1) ("zmem" "zram.mem" 1)
    ("arc" "arc.size" 1) ("therm" "thermal" 1) ("batt" "batt" 1)
    ("ac" "ac" 1) ("procs" "procs" 1)))

(defun import-map-name (name)
  "host-telemetry metric -> vitals series (an import-target; nil = drop)."
  (let ((f (assoc name +import-fixed-names+ :test #'string=)))
    (when f (return-from import-map-name (make-import-target :name (second f) :scale (third f)))))
  (flet ((tg (n s) (make-import-target :name n :scale s)))
    (cond
      ;; exact stall time (ms per s) -> % of time stalled
      ((starts-with name "st.")
       (let* ((rest (subseq name 3))
              (full (ends-with rest "f"))
              (base (if full (subseq rest 0 (1- (length rest))) rest)))
         (make-import-target :name (zfmt "psi.{s}{s}" base (if full ".f" "")) :scale 1 :mul 0.1d0)))
      ((starts-with name "psi.") nil)  ; avg10 windows: vitals keeps exact totals
      ((starts-with name "ag.") (tg name 1))
      ((starts-with name "t.") (tg name 1))
      ((or (and (starts-with name "d.") (not (ends-with name ".io"))) (starts-with name "n.")) (tg name 1))
      ((or (string= name "p.in") (string= name "p.batt")) (tg (zfmt "ht.{s}" name) 10))
      ((starts-with name "p.") (tg name 10))
      ((and (> (length name) 3) (char= (char name 0) #\g) (ascii-digit-p (char name 1)))
       (tg name (if (ends-with name ".pw") 10 1)))
      (t (tg (zfmt "ht.{s}" name) 0)))))  ; 0 = keep source scale

(defun import-convert (v from-scale tgt)
  (let ((scale (if (zerop (import-target-scale tgt)) from-scale (import-target-scale tgt))))
    (if (and (= scale from-scale) (= (import-target-mul tgt) 1d0))
        v
        (let ((real (* (/ (f64 v) (f64 (max from-scale 1))) (import-target-mul tgt))))
          (sys-sat-i64 (zround (* real (f64 scale))))))))

(defstruct import-stats (hours 0) (skipped 0) (raw-chunks 0) (buckets-files 0) (rows 0))

(defun import-run (cfg src-dir)
  (let ((data-dir (config-config-data-dir cfg)))
    (sys-mkdirp data-dir)
    (let ((lock-fd (sys-open-flags (store-fmtz (zfmt "{s}/lock" data-dir))
                                   (logior sb-posix:o-rdwr sb-posix:o-creat) #o600)))
      (unwind-protect
           (progn
             (unless (zerop (import-%flock lock-fd 6)) ; LOCK_EX | LOCK_NB
               (sys-eprint "vitals: the daemon is using {s}; stop it first (or import into another --data directory)\n" data-dir)
               (zfail "BadArgs"))
             (import-run-locked cfg src-dir))
        (sys-close lock-fd)))))

(defun import-run-locked (cfg src-dir)
  (let* ((scratch (make-codec-scratch))
         ;; Files are written without syncs and made durable together (see
         ;; store-batch); on an error the unflushed ones are dropped.
         (batch (store-batch-init (config-config-data-dir cfg)))
         (st (make-import-stats))
         (out (make-sys-out 1))
         (raw-days '())
         (m1-days '())
         (now (sys-now))
         (me (sys-hostname))
         (tiers (config-config-tiers cfg)))
    (unwind-protect
         (progn
           (dolist (tier-name '("raw" "1m" "15m"))
             (let* ((dir (zfmt "{s}/{s}" src-dir tier-name))
                    (files (sort (remove-if-not (lambda (name)
                                                  (and (= (length name) 14)
                                                       (or (ends-with name ".htz") (ends-with name ".csv"))))
                                                (sys-dir-names dir))
                                 #'string<)))
               (dolist (name files)
                 (let ((day (subseq name 0 10)))
                   (unless (and (string/= tier-name "raw")
                                (or (member day raw-days :test #'string=)
                                    (and (string= tier-name "15m") (member day m1-days :test #'string=))))
                     (block one
                       (let* ((path (store-fmtz (zfmt "{s}/{s}" dir name)))
                              (blob (zcatch-err (e) (sys-read-file-octets path (ash 1 30))
                                      (zprint out "{s}: {s}\n" path e)
                                      (return-from one)))
                              (archive (ends-with name ".htz"))
                              (text (if archive
                                        (zcatch-err (e) (xz-decode blob)
                                          (zprint out "{s}: {s}\n" path e)
                                          (return-from one))
                                        blob))
                              (table (zcatch-err (e) (import-parse-table text archive)
                                       (zprint out "{s}: {s}\n" path e)
                                       (return-from one))))
                         (setf blob nil text nil)
                         (let ((host (import-table-host table)))
                           (when (and (> (length host) 0) (string/= host me))
                             (zprint out "note: {s} was recorded on host '{s}', importing into this host's data\n" name host)))
                         (let ((nrows 0))
                           (dolist (sg (import-table-segments table)) (incf nrows (import-segment-rows sg)))
                           (incf (import-stats-rows st) nrows)
                           (if (string= tier-name "raw")
                               (progn
                                 (push day raw-days)
                                 (import-raw cfg scratch table now st batch))
                               (progn
                                 (when (string= tier-name "1m") (push day m1-days))
                                 (import-buckets cfg scratch table
                                                 (if (string= tier-name "1m")
                                                     (list (store-tiers-m1 tiers) (store-tiers-m15 tiers))
                                                     (list (store-tiers-m15 tiers)))
                                                 now st batch)))
                           (when (>= (length (store-batch-pending batch)) +store-batch-limit+)
                             (store-batch-flush batch))
                           (zprint out "{s}/{s}: {d} rows\n" tier-name name nrows))))))))
             (sys-out-flush out))
           (store-batch-flush batch)
           (zprint out "imported {d} rows: {d} raw hours ({d} raw chunks written, {d} hours skipped because vitals already has them), {d} rollup-only files\n"
                   (import-stats-rows st) (import-stats-hours st) (import-stats-raw-chunks st)
                   (import-stats-skipped st) (import-stats-buckets-files st)))
      (sys-out-flush out)
      (store-batch-deinit batch))))

(defstruct import-mapped tgt (from-scale 1))

(defun import-map-segment (sg)
  (map 'simple-vector
       (lambda (sp i)
         (let ((name (import-spec-name sp)))
           (unless (or (= i 0) (string= name "n") (ends-with name "~max"))
             (let ((tgt (import-map-name name)))
               (and tgt (make-import-mapped :tgt tgt :from-scale (import-spec-scale sp)))))))
       (import-segment-specs sg)
       (let ((v (make-array (length (import-segment-specs sg))))) (dotimes (i (length v) v) (setf (svref v i) i)))))

(defun import-raw (cfg scratch tb now st batch)
  (let* ((tiers (config-config-tiers cfg))
         (raw-tier (store-tiers-raw tiers))
         (iv (store-tier-interval raw-tier))
         (slots (store-tier-slots raw-tier))
         (segs (coerce (import-table-segments tb) 'simple-vector))
         (lo +max-i64+) (hi +min-i64+))
    (loop for sg across segs
          do (let ((r (import-segment-rows sg)))
               (when (> r 0)
                 (let ((times (svref (import-segment-cols sg) 0)))
                   (setf lo (min lo (aref times 0))
                         hi (max hi (aref times (1- r))))))))
    (when (> lo hi) (return-from import-raw nil))
    (let* ((maps (map 'simple-vector #'import-map-segment segs))
           (cursor (make-array (length segs) :initial-element 0))
           (raw-dir (store-tier-dir (config-config-data-dir cfg) "raw"))
           (h (- lo (mod lo 3600))))
      (sys-mkdirp raw-dir)
      (loop while (<= h hi)
            do (block hour
                 (when (> (+ h 3600) (- now (mod now 3600))) (return-from import-raw nil)) ; never the current hour
                 (let ((exists (sys-exists (store-batch-path batch raw-dir (store-chunk-name h))))
                       (raws (make-array 0 :adjustable t :fill-pointer 0))
                       (any nil))
                   (loop for sg across segs
                         for m across maps
                         for si from 0
                         do (let* ((times (svref (import-segment-cols sg) 0))
                                   (r (svref cursor si))
                                   (nt (length times)))
                              (declare (type import-col times) (type index r))
                              (loop while (and (< r nt) (< (aref times r) h)) do (incf r))
                              (let ((first r))
                                (loop while (and (< r nt) (< (aref times r) (+ h 3600))) do (incf r))
                                (setf (svref cursor si) r)
                                (unless (or (= r first) exists)
                                  (loop for mp across m
                                        for ci from 0
                                        when mp
                                          do (let* ((tgt (import-mapped-tgt mp))
                                                    (from (import-mapped-from-scale mp))
                                                    (scale (if (zerop (import-target-scale tgt)) from (import-target-scale tgt)))
                                                    (rs (find (import-target-name tgt) raws :key #'store-raw-series-name :test #'string=))
                                                    (col (svref (import-segment-cols sg) ci)))
                                               (declare (type import-col col))
                                               (unless rs
                                                 (setf rs (make-store-raw-series
                                                           :name (import-target-name tgt) :scale scale
                                                           :vals (make-array slots :element-type '(signed-byte 64)
                                                                                   :initial-element +missing+)))
                                                 (vector-push-extend rs raws))
                                               (let ((vals (store-raw-series-vals rs)))
                                                 (loop for row from first below r
                                                       do (let ((v (aref col row)))
                                                            (unless (= v +missing+)
                                                              ;; rows out of time order can fall before the hour: skipped
                                                              (let ((slot (floor (- (aref times row) h) iv)))
                                                                (when (and (>= slot 0) (< slot slots))
                                                                  (setf (aref vals slot) (import-convert v from tgt))
                                                                  (setf any t)))))))))))))
                   (when exists
                     (incf (import-stats-skipped st))
                     (return-from hour))
                   (unless any (return-from hour))
                   (incf (import-stats-hours st))
                   (when (> (+ h 3600) (- now (store-tier-retention raw-tier)))
                     (let ((w (store-chunk-writer-init scratch :raw h iv slots)))
                       (loop for rs across raws
                             do (store-chunk-writer-add-series w (store-raw-series-name rs) (store-raw-series-scale rs)
                                                               (list (store-raw-series-vals rs))))
                       (store-batch-write batch raw-dir (store-chunk-name h) (store-chunk-writer-finish w))
                       (incf (import-stats-raw-chunks st))))
                   (dolist (tier (store-tiers-rollups tiers))
                     (unless (<= (+ h 3600) (- now (store-tier-retention tier)))
                       (store-rollup-into scratch (config-config-data-dir cfg) tier h iv raws batch)))
                   (when (>= (length (store-batch-pending batch)) +store-batch-limit+)
                     (store-batch-flush batch))))
               (incf h 3600)))))

(defun import-buckets (cfg scratch tb targets now st batch)
  (let ((list '()))
    (dolist (sg (import-table-segments tb))
      (block seg
        (let ((rows (import-segment-rows sg)))
          (when (zerop rows) (return-from seg))
          (let* ((cols (import-segment-cols sg))
                 (specs (import-segment-specs sg))
                 (times (svref cols 0))
                 (width 0))
            (declare (type import-col times))
            ;; bucket width from the timestamps (60 or 900)
            (loop for r from 1 below rows
                  do (let ((d (- (aref times r) (aref times (1- r)))))
                       (when (and (> d 0) (or (zerop width) (< d width))) (setf width d))))
            (when (<= width 0) (setf width (if (zerop (mod (aref times 0) 900)) 900 60)))
            ;; buckets wider than the 15m tier's chunk cannot be merged anywhere
            (when (> width (* 7 86400)) (return-from seg))
            (let* ((start (aref times 0))
                   ;; rows out of time order: those before the first row are
                   ;; skipped, and a segment whose last row is before its first
                   ;; has no span
                   (span (1+ (floor (- (aref times (1- rows)) start) width)))
                   (n-col nil))
              (when (<= span 0) (return-from seg))
              (loop for sp across specs for i from 0
                    do (when (string= (import-spec-name sp) "n") (setf n-col (svref cols i))))
              (loop for mp across (import-map-segment sg)
                    for ci from 0
                    when mp
                      do (let* ((base (import-spec-name (svref specs ci)))
                                (max-col nil)
                                (tgt (import-mapped-tgt mp))
                                (from (import-mapped-from-scale mp))
                                (col (svref cols ci)))
                           ;; matching ~max column
                           (loop for sp across specs for k from 0
                                 do (let ((nm (import-spec-name sp)))
                                      (when (and (= (length nm) (+ (length base) 4)) (starts-with nm base) (ends-with nm "~max"))
                                        (setf max-col (svref cols k)))))
                           (let ((n (make-array span :element-type '(signed-byte 64) :initial-element 0))
                                 (avg (make-array span :element-type '(signed-byte 64) :initial-element 0))
                                 (mx (make-array span :element-type '(signed-byte 64) :initial-element 0))
                                 (any nil))
                             (dotimes (r rows)
                               (let ((v (aref col r)))
                                 (unless (= v +missing+)
                                   (let ((b (floor (- (aref times r) start) width)))
                                     (when (and (>= b 0) (< b span))
                                       (let ((cnt (if n-col (let ((c (aref n-col r))) (if (= c +missing+) 1 c)) 1))
                                             (mv (if max-col (let ((c (aref max-col r))) (if (= c +missing+) v c)) v)))
                                         (setf (aref n b) (max cnt 1)
                                               (aref avg b) (import-convert v from tgt)
                                               (aref mx b) (import-convert mv from tgt)
                                               any t)))))))
                             (when any
                               (push (make-store-bucket-series
                                      :name (import-target-name tgt)
                                      :scale (if (zerop (import-target-scale tgt)) from (import-target-scale tgt))
                                      :start start :interval width :n n :min avg :avg avg :max mx)
                                     list))))))))))
    (setf list (coerce (nreverse list) 'simple-vector))
    (dolist (tier targets)
      ;; skip data past this tier's retention
      (when (zerop (length list)) (return))
      (let ((first (svref list 0)))
        (unless (or (<= (+ (store-bucket-series-start first) 86400) (- now (store-tier-retention tier)))
                    (/= 0 (mod (store-tier-interval tier) (store-bucket-series-interval first))))
          (store-merge-buckets scratch (config-config-data-dir cfg) tier list batch))))
    (incf (import-stats-buckets-files st))))
