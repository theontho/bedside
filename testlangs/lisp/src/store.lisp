;;;; store.lisp: chunk files, rollup tiers, retention and range queries
;;;; (port of zig/src/store.zig; docs/FORMAT.md).
;;;;
;;;; The tier and query-result types come first: config.lisp and proto.lisp
;;;; use them.

(in-package :vitals)

(defparameter +store-magic+ "VTLC")
(defconstant +store-version+ 1)
(defconstant +store-header-len+ 28)

;;; Rollup columns per series.
(defconstant +store-col-n+ 0)
(defconstant +store-col-min+ 1)
(defconstant +store-col-avg+ 2)
(defconstant +store-col-max+ 3)

(defstruct store-tier
  (name "" :type simple-string)
  (interval 1 :type u32)                ; seconds per slot (raw tier: sampling interval)
  (chunk-secs 3600 :type u32)
  (retention 0 :type i64))              ; seconds

(defun store-tier-slots (tr)
  (floor (store-tier-chunk-secs tr) (store-tier-interval tr)))

(defun store-tier-chunk-start (tr ts)
  (- ts (mod ts (store-tier-chunk-secs tr))))

(defstruct (store-tiers (:constructor make-store-tiers ()))
  (raw (make-store-tier :name "raw" :interval 1 :chunk-secs 3600 :retention (* 30 86400)) :type store-tier)
  (m1 (make-store-tier :name "1m" :interval 60 :chunk-secs 86400 :retention (* 2 365 86400)) :type store-tier)
  (m15 (make-store-tier :name "15m" :interval 900 :chunk-secs (* 7 86400) :retention (* 10 365 86400)) :type store-tier))

(defun store-tiers-rollups (ts)
  (list (store-tiers-m1 ts) (store-tiers-m15 ts)))

;;; ------------------------------------------------------------ query results

(defstruct store-agg
  (n 0 :type i64)
  (min +max-i64+ :type i64)
  (max +min-i64+ :type i64)
  (sum 0d0 :type double-float))

(defun store-agg-add-raw (a v)
  (incf (store-agg-n a))
  (setf (store-agg-min a) (min (store-agg-min a) v)
        (store-agg-max a) (max (store-agg-max a) v))
  (incf (store-agg-sum a) (f64 v))
  nil)

(defun store-agg-add-rollup (a n lo mean hi)
  (setf (store-agg-n a) (i64+sat (store-agg-n a) n)) ; n comes from disk
  (setf (store-agg-min a) (min (store-agg-min a) lo)
        (store-agg-max a) (max (store-agg-max a) hi))
  (incf (store-agg-sum a) (* (f64 mean) (f64 n)))
  nil)

(defun store-agg-avg (a)
  (if (zerop (store-agg-n a)) nil (/ (store-agg-sum a) (f64 (store-agg-n a)))))

(defstruct store-series-result
  (name "" :type simple-string)
  (scale 1 :type u32)
  (aggs #() :type simple-vector))       ; of store-agg

(defstruct store-result
  (start 0 :type i64)
  (step 1 :type u32)
  (nb 0 :type index)
  (series #() :type simple-vector)      ; of store-series-result
  (tier "" :type simple-string))

(defun store-result-find (r name)
  (find name (store-result-series r) :key #'store-series-result-name :test #'string=))

(defun store-new-result (names start end step-in tier)
  (let* ((step (max step-in 1))
         ;; saturating: start and end may come from a client or the command line
         (span (max (i64-sat end start) 0))
         (nb (+ (floor span step) (if (/= (mod span step) 0) 1 0))))
    (make-store-result
     :start start :step step :nb nb :tier (coerce tier 'simple-string)
     :series (map 'simple-vector
                  (lambda (n)
                    (make-store-series-result
                     :name (coerce n 'simple-string) :scale 0
                     :aggs (let ((v (make-array nb)))
                             (dotimes (i nb v) (setf (svref v i) (make-store-agg))))))
                  names))))

;;; ------------------------------------------------------------ CRC-32

;;; std.hash.Crc32: IEEE, reflected polynomial 0xEDB88320, init and xorout
;;; 0xFFFFFFFF. Chunk files, WAL records and xz streams use it. Slicing-by-8
;;; (eight 256-entry tables, 8 bytes per step), the hand-written CRC every
;;; port without a standard-library CRC-32 uses; the tail goes byte by byte.
(declaim (type (simple-array (unsigned-byte 32) (2048)) *store-crc-table*))
(defparameter *store-crc-table*
  (let ((tb (make-array 2048 :element-type '(unsigned-byte 32))))
    (dotimes (i 256)
      (let ((c i))
        (dotimes (k 8) (setf c (if (logbitp 0 c) (logxor #xEDB88320 (ash c -1)) (ash c -1))))
        (setf (aref tb i) c)))
    (loop for k from 1 below 8
          do (dotimes (i 256)
               (let ((c (aref tb (+ (* 256 (1- k)) i))))
                 (setf (aref tb (+ (* 256 k) i)) (logxor (ash c -8) (aref tb (logand c #xFF)))))))
    tb))

(defun store-crc32-update (crc octets &optional (start 0) end)
  "Continue a CRC-32 over OCTETS[start..end). CRC is the running state
(start with #xFFFFFFFF; the final value is (logxor state #xFFFFFFFF))."
  (declare (type (unsigned-byte 32) crc) (type octets octets) (type index start)
           (optimize (speed 3) (safety 1)))
  (let ((end (or end (length octets))) (tb *store-crc-table*) (i start))
    (declare (type index end i))
    ;; the 8-byte loads below are not bounds checked: check the range once
    (when (or (> end (length octets)) (> start end)) (error "store-crc32-update: bad range"))
    (sb-sys:with-pinned-objects (octets)
      (let ((sap (sb-sys:vector-sap octets)))
        (loop while (>= (- end i) 8)
              do (let ((one (logxor crc (sb-sys:sap-ref-32 sap i)))
                       (two (sb-sys:sap-ref-32 sap (+ i 4))))
                   (declare (type (unsigned-byte 32) one two))
                   (setf crc (logxor (aref tb (+ 1792 (logand one #xFF)))
                                     (aref tb (+ 1536 (logand (ash one -8) #xFF)))
                                     (aref tb (+ 1280 (logand (ash one -16) #xFF)))
                                     (aref tb (+ 1024 (ash one -24)))
                                     (aref tb (+ 768 (logand two #xFF)))
                                     (aref tb (+ 512 (logand (ash two -8) #xFF)))
                                     (aref tb (+ 256 (logand (ash two -16) #xFF)))
                                     (aref tb (ash two -24))))
                   (incf i 8)))))
    (loop while (< i end)
          do (setf crc (logxor (aref tb (logand #xFF (logxor crc (aref octets i))))
                               (ash crc -8)))
             (incf i))
    crc))

(defun store-crc32 (octets &optional (start 0) end)
  "std.hash.Crc32.hash of OCTETS[start..end)."
  (logxor #xFFFFFFFF (store-crc32-update #xFFFFFFFF octets start end)))

;;; ------------------------------------------------------------ rescale

(declaim (inline store-rescale))
(defun store-rescale (v from to)
  "Convert a scaled value between scales. Scales come from disk, so a
corrupt one (0, or a huge ratio) saturates instead of panicking."
  (if (= from to)
      v
      (store-rescale-slow v from to)))

(defun store-rescale-slow (v from to)
  (sys-sat-i64 (zround (/ (* (f64 v) (f64 to)) (f64 from)))))

;;; ------------------------------------------------------------ entries

;;; An entry's name is DATA[name-start..name-end) and its body
;;; DATA[body-start..body-end) (no copies, as Zig's slices);
;;; STORE-ENTRY-NAME and STORE-ENTRY-BODY return copies, STORE-ENTRY-NAME=
;;; compares the name in place, STORE-ENTRY-BODY-LEN is the body's length.
(defstruct store-entry
  (scale 0 :type u32)
  (ncols 1 :type u8)
  (data (make-octets 0) :type octets)
  (name-start 0 :type index)
  (name-end 0 :type index)
  (body-start 0 :type index)
  (body-end 0 :type index))

(defun store-entry-name (e)
  (octets->bstr (store-entry-data e) (store-entry-name-start e) (store-entry-name-end e)))

(defun store-entry-name= (e name)
  "Whether the entry's name is the byte string NAME, compared in place."
  (declare (type store-entry e) (type string name) (optimize (speed 3) (safety 1)))
  (let ((d (store-entry-data e)) (s (store-entry-name-start e)) (n (length name)))
    (and (= n (- (store-entry-name-end e) s))
         (if (typep name '(simple-array character (*)))
             (dotimes (i n t)
               (unless (= (aref d (+ s i)) (char-code (schar name i))) (return nil)))
             (dotimes (i n t)
               (unless (= (aref d (+ s i)) (char-code (char name i))) (return nil)))))))

(defun store-entry-body (e)
  (subseq (store-entry-data e) (store-entry-body-start e) (store-entry-body-end e)))
(defun store-entry-body-len (e)
  (- (store-entry-body-end e) (store-entry-body-start e)))

;;; ------------------------------------------------------------ writer

(defun store-kind-byte (kind) (ecase kind (:raw 0) (:rollup 1)))

(defstruct (store-chunk-writer (:constructor %make-store-chunk-writer))
  (out (make-codec-buf 4096) :type codec-buf)
  (body (make-codec-buf 1024) :type codec-buf)
  (scratch nil :type codec-scratch)
  (nseries 0 :type u32)
  (ncols 1 :type u8))

(defun store-chunk-writer-init (scratch kind start interval slots)
  (let* ((w (%make-store-chunk-writer :scratch scratch :ncols (if (eq kind :raw) 1 4)))
         (o (store-chunk-writer-out w)))
    (codec-buf-bytes o +store-magic+)
    (codec-buf-int o 2 +store-version+)
    (codec-buf-byte o (store-kind-byte kind))
    (codec-buf-byte o 0)
    (codec-buf-int o 8 start)
    (codec-buf-int o 4 interval)
    (codec-buf-int o 4 slots)
    (codec-buf-int o 4 0)                 ; nseries, patched in finish
    w))

(defun store-chunk-writer-add-series (w name scale cols &optional nslots)
  "COLS: a sequence of ncols (signed-byte 64) arrays; NSLOTS defaults to
their length. NAME is a byte string or a store-entry (its name bytes are
copied in place)."
  (assert (= (length cols) (store-chunk-writer-ncols w)))
  (let ((body (store-chunk-writer-body w)) (o (store-chunk-writer-out w)))
    (codec-buf-clear body)
    (map nil (lambda (col)
               (encode-column (store-chunk-writer-scratch w) body col (or nslots (length col))))
         cols)
    (if (store-entry-p name)
        (let ((ns (store-entry-name-start name)) (ne (store-entry-name-end name)))
          (codec-buf-varint o (- ne ns))
          (codec-buf-bytes o (store-entry-data name) ns ne))
        (codec-buf-str o name))
    (codec-buf-varint o scale)
    (codec-buf-byte o (store-chunk-writer-ncols w))
    (codec-buf-varint o (codec-buf-len body))
    (codec-buf-bytes o (codec-buf-data body) 0 (codec-buf-len body))
    (incf (store-chunk-writer-nseries w))
    nil))

(defun store-chunk-writer-finish (w)
  "Patch the series count, append the CRC; returns the encoded file (octets)."
  (let ((o (store-chunk-writer-out w)))
    (codec-buf-set-int o 24 4 (store-chunk-writer-nseries w))
    (codec-buf-int o 4 (store-crc32 (codec-buf-data o) 0 (codec-buf-len o)))
    (codec-buf-items o)))

;;; ------------------------------------------------------------ reader

(defstruct store-chunk-reader
  (data (make-octets 0) :type octets)
  (kind :raw :type keyword)
  (start 0 :type i64)
  (interval 1 :type u32)
  (slots 1 :type u32)
  (nseries 0 :type u32)
  (r nil :type (or null codec-reader))
  (seen 0 :type u32)
  ;; the one entry NEXT refills (Zig returns Entry by value)
  (entry nil :type (or null store-entry)))

(defun store-chunk-reader-open (data)
  "Check magic, CRC and header of a chunk file (octets); Corrupt otherwise."
  (declare (type octets data))
  (let ((len (length data)))
    (when (< len (+ +store-header-len+ 4)) (zfail "Corrupt"))
    (unless (and (= (aref data 0) 86) (= (aref data 1) 84) (= (aref data 2) 76) (= (aref data 3) 67))
      (zfail "Corrupt"))
    (let ((crc (logior (aref data (- len 4)) (ash (aref data (- len 3)) 8)
                       (ash (aref data (- len 2)) 16) (ash (aref data (- len 1)) 24))))
      (unless (= crc (store-crc32 data 0 (- len 4))) (zfail "Corrupt")))
    (let ((r (make-codec-reader data 0 (- len 4))))
      (codec-reader-skip r 4)
      (unless (= (codec-reader-int r 2) +store-version+) (zfail "Corrupt"))
      (let ((kind (case (codec-reader-byte r) (0 :raw) (1 :rollup) (t (zfail "Corrupt")))))
        (codec-reader-byte r)
        (let* ((start (codec-reader-int r 8 t))
               (interval (codec-reader-int r 4))
               (slots (codec-reader-int r 4))
               (nseries (codec-reader-int r 4)))
          (when (or (zerop interval) (zerop slots) (> slots (ash 1 20))) (zfail "Corrupt"))
          (make-store-chunk-reader :data data :kind kind :start start :interval interval
                                   :slots slots :nseries nseries :r r))))))

(defun store-chunk-reader-next (cr)
  "The next entry, or nil after the last; Corrupt on bad data. The entry
is the reader's own and is refilled by the next call (copy what outlives it)."
  (declare (type store-chunk-reader cr))
  (when (>= (store-chunk-reader-seen cr) (store-chunk-reader-nseries cr))
    (return-from store-chunk-reader-next nil))
  (let* ((r (store-chunk-reader-r cr))
         (nlen (codec-reader-varint r)))
    (when (> nlen (codec-reader-rest r)) (zfail "Corrupt"))
    (let ((ns (codec-reader-pos r)))
      (incf (codec-reader-pos r) nlen)
      (let* ((scale (codec-reader-varint r))
             (ncols (codec-reader-byte r))
             (blen (codec-reader-varint r)))
        (when (> blen (codec-reader-rest r)) (zfail "Corrupt"))
        (let ((bs (codec-reader-pos r))
              (e (or (store-chunk-reader-entry cr)
                     (setf (store-chunk-reader-entry cr) (make-store-entry :data (store-chunk-reader-data cr))))))
          (codec-reader-skip r blen)
          (incf (store-chunk-reader-seen cr))
          (unless (= ncols (if (eq (store-chunk-reader-kind cr) :raw) 1 4)) (zfail "Corrupt"))
          (setf (store-entry-scale e) (min scale +max-u32+)
                (store-entry-ncols e) ncols
                (store-entry-name-start e) ns
                (store-entry-name-end e) (+ ns nlen)
                (store-entry-body-start e) bs
                (store-entry-body-end e) (+ bs blen))
          e)))))

(defun store-chunk-reader-end (cr)
  (+ (store-chunk-reader-start cr) (* (store-chunk-reader-slots cr) (store-chunk-reader-interval cr))))

(defun store-decode-entry (e outs &optional u nslots)
  "Decode all columns of an entry into OUTS (a sequence of e.ncols
(signed-byte 64) arrays) over NSLOTS slots (default: the first array's
length). U, a codec-scratch, lends decoding space."
  (let ((r (make-codec-reader (store-entry-data e) (store-entry-body-start e) (store-entry-body-end e)))
        (n (or nslots (length (elt outs 0)))))
    (map nil (lambda (o) (decode-column r o n u)) outs)
    nil))

;;; ------------------------------------------------------------ paths

(defun store-tier-dir (root tier)
  (bstr-concat root "/" tier))

(defun store-chunk-name (start)
  (zfmt "{d}.vch" start))

(defun store-parse-chunk-name (name)
  "Parse \"<start>.vch\"."
  (and (ends-with name ".vch")
       (zcatch (zparse-int (subseq name 0 (- (length name) 4)) :i64) nil)))

(defun store-list-chunks (dir)
  "Sorted chunk start times in a tier directory, a (signed-byte 64) vector."
  (let ((l '()))
    (sys-do-dir (name dir)
      (let ((s (store-parse-chunk-name name))) (when s (push s l))))
    (sort (coerce l '(simple-array (signed-byte 64) (*))) #'<)))

(defun store-fmtz (s)
  "sys.fmtz into a 1024-byte buffer: NameTooLong past 1023 bytes."
  (when (> (length s) 1023) (zfail "NameTooLong"))
  s)

(defun store-read-chunk (dir start)
  (when (> (length (zfmt "{s}/{d}.vch" dir start)) 1023) (zfail "NameTooLong"))
  (sys-read-file-octets (zfmt "{s}/{d}.vch" dir start) (ash 256 20)))

;;; ------------------------------------------------------------ batch

;;; Deferred durable writes, for `import-host-telemetry` (see "Durability" in
;;; docs/FORMAT.md). A chunk written through a batch goes to its temp file
;;; `.tmp-<name>` with no sync and is not renamed; reads of it through the
;;; batch (`path`) see the temp file. `flush` full-syncs every pending temp
;;; file once, then renames the rollup-tier files and full-syncs their
;;; directories, then renames the raw chunks and full-syncs the raw
;;; directory. So until a flush the store is unchanged, a crash in a flush
;;; can leave rollups updated for raw hours that are still missing (an
;;; import run again writes those hours and the same buckets again) but
;;; never a raw chunk whose rollups were not written, and no rename can
;;; become durable ahead of its file's data. `deinit` without a flush
;;; deletes the pending temp files.
(defstruct store-batch
  (root "" :type string)
  ;; of (dir . name)
  (pending (make-array 0 :adjustable t :fill-pointer 0) :type vector))

;;; Import flushes, at a whole raw hour or a whole source file, once this
;;; many files are pending: about ten days of raw hours with their
;;; rollups. Bounds the temp files, the batch's memory and the imported
;;; data a crash can lose.
(defconstant +store-batch-limit+ 256)

(defun store-batch-init (root) (make-store-batch :root root))

(defun store-batch-deinit (b)
  (loop for (dir . name) across (store-batch-pending b)
        do (let ((tp (bstr-concat dir "/.tmp-" name)))
             (when (<= (length tp) 1023) (sys-unlink tp))))
  (setf (fill-pointer (store-batch-pending b)) 0)
  nil)

(defun store-batch-find (b dir name)
  (and (find-if (lambda (p) (and (string= (car p) dir) (string= (cdr p) name)))
                (store-batch-pending b))
       t))

(defun store-batch-path (b dir name)
  "The file to read for dir/name: its pending temp file, or itself."
  (store-fmtz (if (store-batch-find b dir name)
                  (bstr-concat dir "/.tmp-" name)
                  (bstr-concat dir "/" name))))

(defun store-batch-write (b dir name data)
  (let ((tmp (store-fmtz (bstr-concat dir "/.tmp-" name))))
    (unless (store-batch-find b dir name)
      (vector-push-extend (cons (copy-seq dir) (copy-seq name)) (store-batch-pending b)))
    (let ((fd (sys-open-flags tmp (logior sb-posix:o-wronly sb-posix:o-creat sb-posix:o-trunc) #o600)))
      (unwind-protect (sys-write-all fd data)
        (sys-close fd)))))

(defun store-batch-flush (b)
  (let ((pending (store-batch-pending b)))
    (when (zerop (length pending)) (return-from store-batch-flush nil))
    (let ((raw-dir (store-tier-dir (store-batch-root b) "raw")))
      (loop for (dir . name) across pending
            do (sys-fsync-path (store-fmtz (bstr-concat dir "/.tmp-" name))))
      (sys-fsync-dir (store-batch-root b)) ; tier directories this import created
      (dolist (raw '(nil t))
        (loop for (dir . name) across pending
              do (unless (eq (string= dir raw-dir) raw)
                   (let ((tmp (store-fmtz (bstr-concat dir "/.tmp-" name)))
                         (final (store-fmtz (bstr-concat dir "/" name))))
                     (sys-rename tmp final))))
        (loop for i from 0 below (length pending)
              for dir = (car (aref pending i))
              do (unless (eq (string= dir raw-dir) raw)
                   (unless (loop for k from 0 below i thereis (string= (car (aref pending k)) dir))
                     (sys-fsync-dir dir))))))
    (setf (fill-pointer pending) 0)
    nil))

(defun store-write-chunk (batch dir name data)
  (if batch
      (store-batch-write batch dir name data)
      (sys-write-atomic dir name data)))

(defun store-read-chunk-in (batch dir start)
  (if batch
      (sys-read-file-octets (store-batch-path batch dir (store-chunk-name start)) (ash 256 20))
      (store-read-chunk dir start)))

;;; ------------------------------------------------------------ rollups

;;; One raw series as input to rollups (slots at raw interval).
(defstruct store-raw-series
  (name "" :type string)
  (scale 1 :type u32)
  (vals (make-array 0 :element-type '(signed-byte 64)) :type (simple-array (signed-byte 64) (*))))

(deftype i64vec () '(simple-array (signed-byte 64) (*)))

(defun store-make-cols (slots)
  (vector (make-array slots :element-type '(signed-byte 64))
          (make-array slots :element-type '(signed-byte 64))
          (make-array slots :element-type '(signed-byte 64))
          (make-array slots :element-type '(signed-byte 64))))

(defun store-open-old (data dir cstart tier slots)
  "Zig's `old` chunk reader of a rollup merge: nil (after moving the file
aside) when unreadable or not this tier's chunk."
  (when data
    (let ((o (zcatch (store-chunk-reader-open data) nil)))
      (cond ((null o) (store-preserve-corrupt dir cstart) nil)
            ((or (/= (store-chunk-reader-slots o) slots)
                 (/= (store-chunk-reader-interval o) (store-tier-interval tier))
                 (/= (store-chunk-reader-start o) cstart)
                 (not (eq (store-chunk-reader-kind o) :rollup)))
             (store-preserve-corrupt dir cstart) nil)
            (t o)))))

(defun store-rollup-into (scratch root tier raw-start raw-interval raw batch)
  "Merge buckets computed from a raw window into the rollup chunk for TIER.
The raw window starts at RAW-START with RAW-INTERVAL seconds per slot. RAW
is a sequence of store-raw-series. Rewrites the tier chunk atomically.
Streams one series at a time."
  (let* ((dir (store-tier-dir root (store-tier-name tier)))
         (raw (coerce raw 'simple-vector)))
    (sys-mkdirp dir)
    (let* ((cstart (store-tier-chunk-start tier raw-start))
           (slots (store-tier-slots tier))
           (old (store-open-old (zcatch (store-read-chunk-in batch dir cstart) nil) dir cstart tier slots))
           (w (store-chunk-writer-init scratch :rollup cstart (store-tier-interval tier) slots))
           (cols (store-make-cols slots))
           (used (make-array (length raw) :initial-element nil)))
      (when old
        (loop
          (let ((e (zcatch (store-chunk-reader-next old) nil)))
            (unless e (return))
            (when (zcatch (progn (store-decode-entry e cols scratch slots) t) nil)
              (let ((scale (store-entry-scale e)))
                (loop for i from 0 below (length raw)
                      for rs = (svref raw i)
                      do (when (and (not (svref used i)) (store-entry-name= e (store-raw-series-name rs)))
                           (setf (svref used i) t)
                           (store-bucketize cols cstart (store-tier-interval tier) (store-raw-series-vals rs)
                                            raw-start raw-interval (store-entry-scale e) (store-raw-series-scale rs))
                           (setf scale (store-entry-scale e))
                           (return)))
                (store-chunk-writer-add-series w e scale cols))))))
      (loop for i from 0 below (length raw)
            for rs = (svref raw i)
            do (unless (or (svref used i)
                           (every (lambda (v) (= v +missing+)) (store-raw-series-vals rs)))
                 (loop for c across cols do (fill c +missing+))
                 (store-bucketize cols cstart (store-tier-interval tier) (store-raw-series-vals rs)
                                  raw-start raw-interval (store-raw-series-scale rs) (store-raw-series-scale rs))
                 (store-chunk-writer-add-series w (store-raw-series-name rs) (store-raw-series-scale rs) cols)))
      (store-write-chunk batch dir (store-chunk-name cstart) (store-chunk-writer-finish w)))))

;;; Pre-aggregated buckets for one series (e.g. imported rollups): `n`, `min`,
;;; `avg`, `max` at `interval` seconds per bucket starting at `start`; buckets
;;; with n <= 0 are absent.
(defstruct store-bucket-series
  (name "" :type string)
  (scale 1 :type u32)
  (start 0 :type i64)
  (interval 60 :type u32)
  (n (make-array 0 :element-type '(signed-byte 64)) :type i64vec)
  (min (make-array 0 :element-type '(signed-byte 64)) :type i64vec)
  (avg (make-array 0 :element-type '(signed-byte 64)) :type i64vec)
  (max (make-array 0 :element-type '(signed-byte 64)) :type i64vec))

(defun store-merge-buckets (scratch root tier in batch)
  "Merge pre-aggregated buckets into the TIER chunk(s) they fall in.
Input buckets are combined into tier buckets (n summed, n-weighted avg,
min of mins, max of maxes); tier buckets that receive input are replaced,
others are kept. `in.interval` must divide `tier.interval`."
  (let ((in (coerce in 'simple-vector)))
    (when (zerop (length in)) (return-from store-merge-buckets nil))
    (let ((dir (store-tier-dir root (store-tier-name tier)))
          (lo +max-i64+) (hi +min-i64+))
      (sys-mkdirp dir)
      ;; chunk range covered by the input
      (loop for bs across in
            for n = (length (store-bucket-series-n bs))
            do (unless (or (zerop n) (not (sys-sane-time (store-bucket-series-start bs))))
                 (setf lo (min lo (store-tier-chunk-start tier (store-bucket-series-start bs))))
                 (setf hi (max hi (store-tier-chunk-start
                                   tier (i64+sat (store-bucket-series-start bs)
                                                 (i64*sat (1- n) (store-bucket-series-interval bs))))))))
      (when (> lo hi) (return-from store-merge-buckets nil))
      (let* ((slots (store-tier-slots tier))
             (cols (store-make-cols slots))
             (sums (make-array slots :element-type 'double-float))
             (hit (make-array slots :element-type 'bit))
             (used (make-array (length in)))
             (cstart lo))
        (loop while (<= cstart hi)
              do (let ((old (store-open-old (zcatch (store-read-chunk-in batch dir cstart) nil) dir cstart tier slots))
                       (w (store-chunk-writer-init scratch :rollup cstart (store-tier-interval tier) slots))
                       (any nil))
                   (fill used nil)
                   (when old
                     (loop
                       (let ((e (zcatch (store-chunk-reader-next old) nil)))
                         (unless e (return))
                         (when (zcatch (progn (store-decode-entry e cols scratch slots) t) nil)
                           (loop for i from 0 below (length in)
                                 for bs = (svref in i)
                                 do (when (and (not (svref used i)) (store-entry-name= e (store-bucket-series-name bs)))
                                      (setf (svref used i) t)
                                      (store-combine cols sums hit cstart (store-tier-interval tier) bs (store-entry-scale e))))
                           (store-chunk-writer-add-series w e (store-entry-scale e) cols)
                           (setf any t)))))
                   (loop for i from 0 below (length in)
                         for bs = (svref in i)
                         do (unless (svref used i)
                              (loop for c across cols do (fill c +missing+))
                              (when (store-combine cols sums hit cstart (store-tier-interval tier) bs (store-bucket-series-scale bs))
                                (store-chunk-writer-add-series w (store-bucket-series-name bs) (store-bucket-series-scale bs) cols)
                                (setf any t))))
                   (when any
                     (store-write-chunk batch dir (store-chunk-name cstart) (store-chunk-writer-finish w))))
                 (incf cstart (store-tier-chunk-secs tier)))))))

(defun store-combine (cols sums hit cstart interval bs to-scale)
  "Fold BS into rollup columns of the chunk at CSTART, replacing every
bucket it has data for; returns whether any bucket received data. SUMS and
HIT are scratch of slot length."
  (declare (type simple-vector cols) (type (simple-array double-float (*)) sums)
           (type simple-bit-vector hit))
  (let* ((cn (svref cols +store-col-n+)) (cmin (svref cols +store-col-min+))
         (cavg (svref cols +store-col-avg+)) (cmax (svref cols +store-col-max+))
         (slots (length cn))
         (cend (+ cstart (* slots interval)))
         (touched nil)
         (start (store-bucket-series-start bs)) (bint (store-bucket-series-interval bs))
         (from (store-bucket-series-scale bs))
         (ns (store-bucket-series-n bs)) (mins (store-bucket-series-min bs))
         (avgs (store-bucket-series-avg bs)) (maxs (store-bucket-series-max bs)))
    (declare (type i64vec cn cmin cavg cmax))
    (fill sums 0d0)
    (fill hit 0)
    (unless (sys-sane-time start) (return-from store-combine nil))
    (loop for i from 0 below (length ns)
          for n = (aref ns i)
          do (when (> n 0)
               (let ((tm (+ start (* i bint))))
                 (unless (or (< tm cstart) (>= tm cend))
                   (let ((b (floor (- tm cstart) interval)))
                     (when (zerop (sbit hit b))
                       (setf (sbit hit b) 1
                             (aref cn b) 0
                             (aref cmin b) +max-i64+
                             (aref cmax b) +min-i64+))
                     (setf (aref cn b) (i64+sat (aref cn b) n))
                     (setf (aref cmin b) (min (aref cmin b) (store-rescale (aref mins i) from to-scale)))
                     (setf (aref cmax b) (max (aref cmax b) (store-rescale (aref maxs i) from to-scale)))
                     (incf (aref sums b) (* (f64 (store-rescale (aref avgs i) from to-scale)) (f64 n)))
                     (setf touched t))))))
    (dotimes (b slots)
      (when (= 1 (sbit hit b))
        (setf (aref cavg b) (sys-sat-i64 (zround (/ (aref sums b) (f64 (aref cn b))))))))
    touched))

(defun store-bucketize (cols cstart interval vals raw-start raw-interval to-scale from-scale)
  "Overwrite the buckets covered by the raw window with n/min/avg/max of raw values."
  (declare (type simple-vector cols) (type i64vec vals) (type i64 cstart raw-start)
           (type u32 interval raw-interval)
           (optimize (speed 3) (safety 1)))
  (let* ((cn (svref cols +store-col-n+)) (cmin (svref cols +store-col-min+))
         (cavg (svref cols +store-col-avg+)) (cmax (svref cols +store-col-max+))
         (slots (length cn))
         (len (length vals))
         (i 0))
    (declare (type i64vec cn cmin cavg cmax) (type index i len slots))
    (loop while (< i len)
          do (let* ((tm (+ raw-start (* i raw-interval)))
                    (b-i (floor (- tm cstart) interval))
                    (b-end-t (+ cstart (* (1+ b-i) interval)))
                    (n 0) (lo +max-i64+) (hi +min-i64+) (sum 0))
               (declare (type i64 tm b-i b-end-t lo hi) (type fixnum n) (type integer sum))
               (loop while (and (< i len) (< (the i64 (+ raw-start (* i raw-interval))) b-end-t))
                     do (let ((v (aref vals i)))
                          (unless (= v +missing+)
                            (incf n)
                            (setf lo (min lo v) hi (max hi v))
                            (setf sum (+ sum v))))
                        (incf i))
               (when (and (>= b-i 0) (< b-i slots) (/= n 0))
                 ;; (n == 0: keep whatever an earlier merge stored for this bucket)
                 (let ((avg (floor (+ (* sum 2) n) (* 2 n))))
                   (setf (aref cn b-i) n
                         (aref cmin b-i) (store-rescale lo from-scale to-scale)
                         (aref cavg b-i) (store-rescale avg from-scale to-scale)
                         (aref cmax b-i) (store-rescale hi from-scale to-scale))))))
    nil))

(defun store-preserve-corrupt (dir start)
  "Move an unreadable chunk aside (name.bad) instead of overwriting it."
  (let ((from (zfmt "{s}/{d}.vch" dir start))
        (to (zfmt "{s}/{d}.vch.bad" dir start)))
    (when (and (<= (length from) 1023) (<= (length to) 1023))
      (zcatch (sys-rename from to) nil)))
  nil)

;;; ------------------------------------------------------------ retention

(defun store-apply-retention (root tier now)
  "Delete chunks whose whole span is older than now - retention. Returns count removed."
  (let ((dir (store-tier-dir root (store-tier-name tier)))
        (removed 0))
    (loop for s across (store-list-chunks dir)
          do (when (<= (i64+sat s (store-tier-chunk-secs tier)) (- now (store-tier-retention tier)))
               (sys-unlink (store-fmtz (zfmt "{s}/{d}.vch" dir s)))
               (incf removed)))
    removed))

;;; ------------------------------------------------------------ queries

(defun store-result-add-raw-slots (r si start interval vals scale)
  "Add raw slots (e.g. from the in-memory open chunk) into the buckets.
VALS is any vector of integers (i32 or i64)."
  (declare (type store-result r) (type vector vals))
  (let* ((s (svref (store-result-series r) si))
         (aggs (store-series-result-aggs s))
         (rstart (store-result-start r)) (step (store-result-step r)) (nb (store-result-nb r)))
    (when (zerop (store-series-result-scale s)) (setf (store-series-result-scale s) scale))
    (let ((to (store-series-result-scale s)))
      (dotimes (i (length vals))
        (let ((v (aref vals i)))
          (unless (or (= v +missing+) (= v +min-i32+))
            (let ((tm (i64+sat start (i64*sat i interval))))
              (when (>= tm rstart)
                (let ((off (- tm rstart)))
                  (when (typep off 'i64)
                    (let ((b (floor off step)))
                      (when (< b nb)
                        (store-agg-add-raw (svref aggs b) (store-rescale v scale to)))))))))))))
  nil)

(defun store-pick-tier (tiers start step now)
  "Choose the coarsest tier with slot interval <= step that still retains START."
  (let ((all (list (store-tiers-raw tiers) (store-tiers-m1 tiers) (store-tiers-m15 tiers))))
    (dolist (tr (reverse all))
      (when (and (<= (store-tier-interval tr) step) (>= start (- now (store-tier-retention tr))))
        (return-from store-pick-tier tr)))
    ;; Step finer than any tier that still holds the data: use the finest that does.
    (dolist (tr all)
      (when (>= start (- now (store-tier-retention tr)))
        (return-from store-pick-tier tr)))
    (store-tiers-m15 tiers)))

(defun store-query-files (root tier res)
  "Fill RES from chunk files of TIER under ROOT."
  (declare (type store-result res))
  (let* ((dir (store-tier-dir root (store-tier-name tier)))
         (starts (store-list-chunks dir))
         (rstart (store-result-start res))
         (step (store-result-step res))
         (nb (store-result-nb res))
         (end (i64+sat rstart (i64*sat nb step)))
         (cap 0)
         (cols (vector (make-array 0 :element-type '(signed-byte 64))))
         (scratch (make-codec-scratch))
         (series (store-result-series res)))
    (declare (type i64vec starts) (type i64 rstart end) (type index cap))
    (loop for s across starts
          do (unless (or (>= s end) (<= (i64+sat s (store-tier-chunk-secs tier)) rstart))
               (let* ((data (zcatch (store-read-chunk dir s) nil))
                      (cr (and data (zcatch (store-chunk-reader-open data) nil))))
                 ;; A CRC-valid header with an absurd start (far from the file name)
                 ;; would overflow the slot times below; it cannot hold real data.
                 (when (and cr (sys-sane-time (store-chunk-reader-start cr)))
                   (loop
                     (let ((e (zcatch (store-chunk-reader-next cr) nil)))
                       (unless e (return))
                       (let ((si (position-if (lambda (sr) (store-entry-name= e (store-series-result-name sr)))
                                              series)))
                         (when si
                           (let ((slots (store-chunk-reader-slots cr)))
                             (when (> slots cap)
                               (setf cap slots
                                     cols (store-make-cols slots)))
                             (let ((outs (if (= (store-entry-ncols e) 1) (vector (svref cols 0)) cols)))
                               (when (zcatch (progn (store-decode-entry e outs scratch slots) t) nil)
                                 (let ((sr (svref series si)))
                                   (when (zerop (store-series-result-scale sr))
                                     (setf (store-series-result-scale sr) (store-entry-scale e)))
                                   (store-query-fold cols (eq (store-chunk-reader-kind cr) :raw)
                                                     (store-chunk-reader-start cr) (store-chunk-reader-interval cr)
                                                     slots rstart end step nb
                                                     (store-series-result-aggs sr)
                                                     (store-entry-scale e) (store-series-result-scale sr))))))))))))))
    nil))

(defun store-query-fold (cols raw cstart interval slots rstart end step nb aggs from to)
  "The hot loop of queryFiles: fold one decoded entry into the buckets."
  (declare (type simple-vector cols aggs) (type i64 cstart rstart end) (type u32 interval step from to)
           (type index slots nb)
           (optimize (speed 3) (safety 1)))
  (let ((c0 (svref cols 0)) (c1 (svref cols 1)) (c2 (svref cols 2)) (c3 (svref cols 3)))
    (declare (type i64vec c0 c1 c2 c3))
    (dotimes (i slots)
      (let ((tm (+ cstart (* i interval))))
        (declare (type i64 tm))
        (unless (or (< tm rstart) (>= tm end))
          (let ((b (floor (the i64 (- tm rstart)) step)))
            (when (< b nb)
              (let ((a (svref aggs b)))
                (declare (type store-agg a))
                (if raw
                    (let ((v (aref c0 i)))
                      (unless (= v +missing+)
                        (let ((v (store-rescale v from to)))
                          (declare (type i64 v))
                          (incf (store-agg-n a))
                          (when (< v (store-agg-min a)) (setf (store-agg-min a) v))
                          (when (> v (store-agg-max a)) (setf (store-agg-max a) v))
                          (incf (store-agg-sum a) (coerce v 'double-float)))))
                    (let ((n (aref c0 i)))
                      (unless (or (= n +missing+) (<= n 0))
                        (let ((lo (store-rescale (aref c1 i) from to))
                              (mean (store-rescale (aref c2 i) from to))
                              (hi (store-rescale (aref c3 i) from to)))
                          (declare (type i64 lo mean hi))
                          (setf (store-agg-n a) (let ((x (+ (store-agg-n a) n)))
                                                  (if (> x +max-i64+) +max-i64+ x)))
                          (when (< lo (store-agg-min a)) (setf (store-agg-min a) lo))
                          (when (> hi (store-agg-max a)) (setf (store-agg-max a) hi))
                          (incf (store-agg-sum a) (* (coerce mean 'double-float) (coerce n 'double-float)))))))))))))
    nil))

;;; ------------------------------------------------------------ test helpers

(defun store-tmp-dir (tag)
  (let* ((base (or (sys-getenv "TMPDIR")
                   #+win32 (sys-getenv "TEMP")
                   #+win32 (sys-getenv "TMP")
                   "/tmp"))
         (p (zfmt "{s}/vitals-test-{s}-{d}-{d}" (string-right-trim "/\\" base) tag
                  (sb-posix:getpid) (u64 (sys-mono-ns)))))
    (sys-mkdirp p)
    p))

(defun store-rm-tree (path)
  (let ((names (sys-dir-names path)))
    (loop for name in names
          for i from 0 below 256
          do (let ((p (bstr-concat path "/" name)))
               (when (<= (length p) 1023)
                 (unless (ignore-errors (sb-posix:unlink p) t)
                   (store-rm-tree p)))))
    (when (<= (length path) 1023)
      (ignore-errors (sb-posix:rmdir path)))
    nil))
