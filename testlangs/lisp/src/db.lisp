;;;; db.lisp: live time-series database (port of zig/src/db.zig): the open
;;;; raw chunk in memory, an append-only WAL for crash safety, hourly
;;;; sealing into chunk files, rollups and retention.

(in-package :vitals)

(defconstant +db-none32+ +min-i32+)

(deftype i32vec () '(simple-array (signed-byte 32) (*)))

(defun db-default-log (msg)
  (sys-eprint "vitals: {s}\n" msg))

(defstruct (db-db (:constructor %make-db-db))
  (root "" :type string)
  (tiers nil :type store-tiers)
  (reg nil :type series-registry)
  (interval 1 :type u32)
  (open-start 0 :type i64)
  (slots 1 :type u32)
  ;; Per registry id: open-chunk column (lazily allocated), or nil.
  (cols (make-array 0 :adjustable t :fill-pointer 0) :type vector)
  (scratch (make-codec-scratch) :type codec-scratch)
  ;; WAL
  (wal-fd -1 :type fixnum)
  (wal-buf (make-codec-buf 4096) :type codec-buf)
  (pbuf (make-codec-buf 256) :type codec-buf) ; one record's payload
  (wal-defined 0 :type index)               ; ids defined in this WAL (Zig wal_defined.len)
  (wal-prev (make-array 0 :element-type '(signed-byte 64) :adjustable t :fill-pointer 0) :type vector)
  (last-sync-ns 0 :type u64)
  (sync-every-ns (* 5 1000000000) :type u64)
  (wal-bytes 0 :type u64)
  ;; Unix time of the last sample appended.
  (last-t 0 :type i64)
  ;; Stats for `status`.
  (sealed 0 :type u64)
  (log #'db-default-log :type function))

(defun db-db-init (root tiers reg)
  (sys-mkdirp root)
  (sys-mkdirp (store-tier-dir root "raw"))
  (let ((raw (store-tiers-raw tiers)))
    (%make-db-db :root root :tiers tiers :reg reg
                 :interval (store-tier-interval raw) :slots (store-tier-slots raw))))

(defun db-db-deinit (db)
  (when (>= (db-db-wal-fd db) 0)
    (sys-close (db-db-wal-fd db))
    (setf (db-db-wal-fd db) -1))
  nil)

(defun db-db-wal-path (db)
  (store-fmtz (bstr-concat (db-db-root db) "/wal")))

;;; ------------------------------------------------------------ open chunk

(defun db-db-col (db id)
  (let ((cols (db-db-cols db)))
    (loop while (<= (length cols) id) do (vector-push-extend nil cols))
    (aref cols id)))

(defun db-db-col-alloc (db id)
  (or (db-db-col db id)
      (setf (aref (db-db-cols db) id)
            (make-array (db-db-slots db) :element-type '(signed-byte 32) :initial-element +db-none32+))))

(defun db-db-clear-open (db)
  (fill (db-db-cols db) nil)
  nil)

(declaim (inline db-clamp32))
(defun db-clamp32 (v)
  (max (1+ +min-i32+) (min +max-i32+ v)))

(defun db-db-put (db id slot v)
  (let ((c (db-db-col-alloc db id)))
    (declare (type i32vec c))
    (setf (aref c slot) (db-clamp32 v))
    nil))

(defun db-db-value-at (db id tm)
  "Value of series ID at the slot for time TM, or +missing+."
  (let ((cols (db-db-cols db)))
    (when (>= id (length cols)) (return-from db-db-value-at +missing+))
    (let ((c (aref cols id)))
      (when (or (null c) (< tm (db-db-open-start db))) (return-from db-db-value-at +missing+))
      (let ((slot (floor (- tm (db-db-open-start db)) (db-db-interval db))))
        (when (>= slot (db-db-slots db)) (return-from db-db-value-at +missing+))
        (let ((v (aref c slot)))
          (if (= v +db-none32+) +missing+ v))))))

;;; ------------------------------------------------------------ WAL

(defun db-db-wal-record (db p)
  "Append a record whose payload is the codec-buf P."
  (let ((w (db-db-wal-buf db)) (n (codec-buf-len p)))
    (codec-buf-int w 4 n)
    (codec-buf-int w 4 (store-crc32 (codec-buf-data p) 0 n))
    (codec-buf-bytes w (codec-buf-data p) 0 n)))

(defun db-db-wal-header (db)
  (let ((p (db-db-pbuf db)))
    (codec-buf-clear p)
    (codec-buf-byte p (char-code #\H))
    (codec-buf-int p 8 (db-db-open-start db))
    (codec-buf-int p 4 (db-db-interval db))
    (db-db-wal-record db p))
  (setf (db-db-wal-defined db) 0)
  (setf (fill-pointer (db-db-wal-prev db)) 0)
  nil)

(defun db-db-wal-sample (db slot vals)
  (let ((p (db-db-pbuf db)) (prev (db-db-wal-prev db)) (n (length vals)))
    ;; definitions for new series first
    (loop while (< (db-db-wal-defined db) n)
          do (let* ((id (db-db-wal-defined db))
                    (s (series-registry-get (db-db-reg db) id)))
               (codec-buf-clear p)
               (codec-buf-byte p (char-code #\D))
               (codec-buf-varint p id)
               (codec-buf-varint p (series-series-scale s))
               (codec-buf-str p (series-series-name s))
               (db-db-wal-record db p)
               (incf (db-db-wal-defined db))
               (vector-push-extend 0 prev)))
    (codec-buf-clear p)
    (codec-buf-byte p (char-code #\S))
    (codec-buf-varint p slot)
    (codec-buf-varint p n)
    (dotimes (i n)
      (let ((v (aref vals i)))
        (if (= v +missing+)
            (codec-buf-varint p 0)
            (let ((cv (db-clamp32 v)))
              (codec-buf-varint p (1+ (zigzag (- cv (aref prev i)))))
              (setf (aref prev i) cv)))))
    (db-db-wal-record db p)))

(defun db-db-sync (db)
  "Write buffered WAL records and fsync."
  (let ((w (db-db-wal-buf db)))
    (when (or (zerop (codec-buf-len w)) (< (db-db-wal-fd db) 0)) (return-from db-db-sync nil))
    (zcatch-err (e) (sys-write-all (db-db-wal-fd db) (codec-buf-data w) 0 (codec-buf-len w))
      (sys-eprint "vitals: WAL write failed: {s}\n" e)
      (return-from db-db-sync nil))
    (incf (db-db-wal-bytes db) (codec-buf-len w))
    (sys-fsync (db-db-wal-fd db))
    (codec-buf-clear w)
    nil))

(defun db-db-wal-reset (db)
  (let ((p (db-db-wal-path db)))
    (when (>= (db-db-wal-fd db) 0)
      (sys-close (db-db-wal-fd db))
      (setf (db-db-wal-fd db) -1))
    (setf (db-db-wal-fd db)
          (sys-open-flags p (logior sb-posix:o-wronly sb-posix:o-creat sb-posix:o-trunc sb-posix:o-append) #o600))
    (codec-buf-clear (db-db-wal-buf db))
    (setf (db-db-wal-bytes db) 0)
    (db-db-wal-header db)))

(defun db-db-recover (db now)
  "Recover the open chunk from the WAL (tolerating a torn tail), then start
a fresh WAL. A stale chunk (not the current hour) is sealed right away."
  (let* ((raw (store-tiers-raw (db-db-tiers db)))
         (data (zcatch-err (e) (sys-read-file-octets (db-db-wal-path db) (ash 1 30))
                 (if (string= e "NotFound")
                     (progn (setf (db-db-open-start db) (store-tier-chunk-start raw now))
                            (return-from db-db-recover (db-db-wal-reset db)))
                     (zfail e)))))
    (multiple-value-bind (ok torn samples) (db-db-replay db data)
      (if ok
          (let ((already (sys-exists (store-fmtz (zfmt "{s}/{d}.vch" (store-tier-dir (db-db-root db) "raw")
                                                       (db-db-open-start db))))))
            (cond (already
                   ;; Sealed but not truncated before a crash: the chunk file is complete.
                   (db-db-clear-open db)
                   (setf (db-db-open-start db) (store-tier-chunk-start raw now)))
                  ((<= (+ (db-db-open-start db) (store-tier-chunk-secs raw)) now)
                   (db-db-seal-open db)
                   (setf (db-db-open-start db) (store-tier-chunk-start raw now))))
            (when torn
              (funcall (db-db-log db) (zfmt "WAL: dropped torn tail after {d} samples" samples))))
          (setf (db-db-open-start db) (store-tier-chunk-start raw now))))
    ;; Rewrite the WAL with the recovered open chunk under current ids.
    (db-db-wal-reset db)
    (db-db-rewrite-wal db)
    (db-db-sync db)))

(defun db-db-replay (db data)
  "Replay WAL bytes into the open chunk: (values ok torn samples)."
  (declare (type octets data))
  (let ((r (make-codec-reader data))
        (map (make-array 0 :adjustable t :fill-pointer 0)) ; wal id -> registry id
        (prev (make-array 0 :element-type '(signed-byte 64) :adjustable t :fill-pointer 0))
        (have-header nil)
        (samples 0))
    (loop while (> (codec-reader-rest r) 0)
          do (when (< (codec-reader-rest r) 8)
               (return-from db-db-replay (values have-header t samples)))
             (let ((len (codec-reader-int r 4))
                   (crc (codec-reader-int r 4)))
               (when (> len (codec-reader-rest r))
                 (return-from db-db-replay (values have-header t samples)))
               (let* ((ps (codec-reader-pos r))
                      (pe (+ ps len)))
                 (codec-reader-skip r len)
                 (when (or (/= (store-crc32 data ps pe) crc) (zerop len))
                   (return-from db-db-replay (values have-header t samples)))
                 (let* ((pr (make-codec-reader data ps pe))
                        (ty (codec-reader-byte pr)))
                   (macrolet ((or-break (form) `(handler-case ,form (zig-error () (return)))))
                     (case ty
                       (#.(char-code #\H)
                        (let ((st (zcatch (codec-reader-int pr 8 t)
                                    (return-from db-db-replay (values nil t 0))))
                              (iv (zcatch (codec-reader-int pr 4)
                                    (return-from db-db-replay (values nil t 0)))))
                          (when (/= iv (db-db-interval db))
                            (return-from db-db-replay (values nil nil 0)))
                          ;; a CRC-valid header with an absurd start would overflow
                          ;; slot times (start + slot * interval) and the seal check
                          (unless (sys-sane-time st)
                            (return-from db-db-replay (values nil nil 0)))
                          (setf (db-db-open-start db) st
                                have-header t)))
                       (#.(char-code #\D)
                        (let* ((id (or-break (codec-reader-varint pr)))
                               (scale (or-break (codec-reader-varint pr)))
                               (name (or-break (codec-reader-str pr))))
                          (when (/= id (length map)) (return))
                          (vector-push-extend (series-registry-add (db-db-reg db) name (max 1 (min (ash 1 30) scale)))
                                              map)
                          (vector-push-extend 0 prev)))
                       (#.(char-code #\S)
                        (unless have-header (return))
                        (let* ((slot (or-break (codec-reader-varint pr)))
                               (n (or-break (codec-reader-varint pr))))
                          (when (or (>= slot (db-db-slots db)) (> n (length map))) (return))
                          (dotimes (i n)
                            (let ((x (handler-case (codec-reader-varint pr) (zig-error () (return)))))
                              (unless (zerop x)
                                ;; wrapping: a CRC-valid record with wild deltas must
                                ;; not stop the daemon from starting (the WAL is input)
                                (setf (aref prev i) (i64+% (aref prev i) (unzigzag (1- x))))
                                (db-db-put db (aref map i) slot (aref prev i)))))
                          (incf samples)
                          (setf (db-db-last-t db) (+ (db-db-open-start db) (* slot (db-db-interval db))))))
                       (t (return)))))))
          finally (return-from db-db-replay (values have-header nil samples)))
    ;; a `break` out of the record loop
    (values have-header nil samples)))

(defun db-db-rewrite-wal (db)
  (let* ((nreg (series-registry-count (db-db-reg db)))
         (vals (make-array nreg :element-type '(signed-byte 64)))
         (cols (db-db-cols db)))
    (dotimes (slot (db-db-slots db))
      (let ((any nil))
        (dotimes (id nreg)
          (setf (aref vals id) +missing+)
          (when (< id (length cols))
            (let ((c (aref cols id)))
              (when (and c (/= (aref c slot) +db-none32+))
                (setf (aref vals id) (aref c slot) any t)))))
        (when any (db-db-wal-sample db slot vals))))))

;;; ------------------------------------------------------------ append / seal

(defun db-db-append (db tm vals)
  "Append a sample (values indexed by registry id) at unix time TM."
  (when (< (db-db-wal-fd db) 0) (db-db-recover db tm))
  (when (< tm (db-db-open-start db)) (return-from db-db-append nil)) ; clock went backwards; drop
  (let ((raw (store-tiers-raw (db-db-tiers db))))
    (when (>= tm (+ (db-db-open-start db) (store-tier-chunk-secs raw)))
      (db-db-seal-open db)
      (setf (db-db-open-start db) (store-tier-chunk-start raw tm))
      (db-db-wal-reset db)))
  (let ((slot (floor (- tm (db-db-open-start db)) (db-db-interval db))))
    (check-type slot u32)
    (dotimes (id (length vals))
      (let ((v (aref vals id)))
        (unless (= v +missing+) (db-db-put db id slot v))))
    (db-db-wal-sample db slot vals))
  (setf (db-db-last-t db) tm)
  (let ((mono (sys-mono-ns)))
    (when (>= (- mono (db-db-last-sync-ns db)) (db-db-sync-every-ns db))
      (db-db-sync db)
      (setf (db-db-last-sync-ns db) mono)))
  nil)

(defun db-db-seal-open (db)
  "Encode the open chunk to raw/<start>.vch, update rollups, apply retention."
  (unless (find-if #'identity (db-db-cols db)) (return-from db-db-seal-open nil))
  (let ((w (store-chunk-writer-init (db-db-scratch db) :raw (db-db-open-start db) (db-db-interval db) (db-db-slots db)))
        (raws '()))
    ;; i64 copies of every column, kept for the rollups
    (loop for c across (db-db-cols db)
          for id from 0
          do (when c
               (let ((v64 (make-array (db-db-slots db) :element-type '(signed-byte 64)))
                     (s (series-registry-get (db-db-reg db) id)))
                 (declare (type i32vec c))
                 (dotimes (i (length c))
                   (let ((x (aref c i))) (setf (aref v64 i) (if (= x +db-none32+) +missing+ x))))
                 (push (make-store-raw-series :name (series-series-name s) :scale (series-series-scale s) :vals v64) raws)
                 (store-chunk-writer-add-series w (series-series-name s) (series-series-scale s) (list v64)))))
    (setf raws (nreverse raws))
    (sys-write-atomic (store-tier-dir (db-db-root db) "raw") (store-chunk-name (db-db-open-start db))
                      (store-chunk-writer-finish w))
    (dolist (tier (store-tiers-rollups (db-db-tiers db)))
      (zcatch-err (e) (store-rollup-into (db-db-scratch db) (db-db-root db) tier (db-db-open-start db)
                                         (db-db-interval db) raws nil)
        (sys-eprint "vitals: rollup {s} failed: {s}\n" (store-tier-name tier) e))))
  (db-db-clear-open db)
  (incf (db-db-sealed db))
  (db-db-retention db (sys-now))
  nil)

(defun db-db-retention (db now)
  (let ((ts (db-db-tiers db)))
    (dolist (tr (list (store-tiers-raw ts) (store-tiers-m1 ts) (store-tiers-m15 ts)))
      (zcatch (store-apply-retention (db-db-root db) tr now) 0)))
  nil)

(defun db-db-close (db)
  "Flush and close (the open chunk stays in the WAL for the next start)."
  (db-db-sync db))

;;; ------------------------------------------------------------ queries

(defun db-db-query (db names start end step)
  "Range query across files of the chosen tier plus the open chunk."
  (let* ((tier (store-pick-tier (db-db-tiers db) start step (sys-now)))
         (res (store-new-result names start end step (store-tier-name tier)))
         (reg (db-db-reg db))
         (cols (db-db-cols db)))
    (store-query-files (db-db-root db) tier res)
    ;; Rollup tiers lack the open hour; raw tier files lack it too.
    (loop for s across (store-result-series res)
          for si from 0
          do (let ((id (series-registry-find reg (store-series-result-name s))))
               (when (and id (< id (length cols)) (aref cols id))
                 (store-result-add-raw-slots res si (db-db-open-start db) (db-db-interval db) (aref cols id)
                                             (series-series-scale (series-registry-get reg id))))))
    res))
