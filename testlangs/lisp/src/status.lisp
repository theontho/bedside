;;;; status.lisp: `vitals status`, `vitals fsck` and `chunk-stats`
;;;; (port of zig/src/status.zig).

(in-package :vitals)

(defstruct status-tier-use
  (files 0) (bytes 0) (oldest 0) (newest 0) (full-bytes 0) (full-files 0))

(defun status-tier-use (root tier now)
  (let* ((dir (store-tier-dir root (store-tier-name tier)))
         (starts (store-list-chunks dir))
         (u (make-status-tier-use :files (length starts))))
    (loop for s across starts
          for i from 0
          do (let ((size (or (sys-file-size (store-fmtz (zfmt "{s}/{d}.vch" dir s))) 0)))
               (incf (status-tier-use-bytes u) size)
               (when (zerop i) (setf (status-tier-use-oldest u) s))
               (setf (status-tier-use-newest u) s)
               ;; only complete, fully covered chunks count toward the per-day rate
               (when (and (<= (i64+sat s (store-tier-chunk-secs tier)) now) (> i 0))
                 (incf (status-tier-use-full-bytes u) size)
                 (incf (status-tier-use-full-files u)))))
    u))

(defun status-status (cfg args)
  (declare (ignore args))
  (let ((out (make-sys-out 1))
        (now (sys-now)))
    (unwind-protect
         (progn
           ;; daemon
           (let ((fd (zcatch (proto-connect (config-config-socket cfg)) nil)))
             (if fd
                 (let ((cn (make-proto-conn fd)))
                   (unwind-protect
                        (let ((b (make-codec-buf)))
                          (proto-end b (proto-begin b +req-info+))
                          (proto-conn-send cn (codec-buf-items b))
                          (let ((info (zcatch (octets->bstr (proto-conn-await cn +resp-info+ 3000)) "")))
                            (zprint out "daemon     running ({s})\n" (config-config-socket cfg))
                            (dolist (line (split-scalar info #\Newline))
                              (when (plusp (length line)) (zprint out "  {s}\n" line)))))
                     (proto-conn-deinit cn)))
                 (zprint out "daemon     not running (no answer on {s})\n" (config-config-socket cfg))))
           (zprint out "data       {s}\n" (config-config-data-dir cfg))
           (let ((w (sys-file-size (store-fmtz (bstr-concat (config-config-data-dir cfg) "/wal")))))
             (when w (zprint out "wal        {s}\n" (sys-human-bytes (f64 w)))))
           (let* ((ts (config-config-tiers cfg))
                  (projected 0d0))
             (zprint out "{s:<6} {s:>6} {s:>11} {s:>12} {s:>17}  {s}\n" "tier" "files" "size" "per day" "oldest" "retention")
             (dolist (tr (list (store-tiers-raw ts) (store-tiers-m1 ts) (store-tiers-m15 ts)))
               (let* ((u (status-tier-use (config-config-data-dir cfg) tr now))
                      (ff (status-tier-use-full-files u))
                      (per-day (if (> ff 0)
                                   (/ (* (/ (f64 (status-tier-use-full-bytes u)) (f64 ff)) 86400d0)
                                      (f64 (store-tier-chunk-secs tr)))
                                   0d0))
                      (rdays (floor (store-tier-retention tr) 86400)))
                 (setf projected (+ projected (* per-day (f64 rdays))))
                 (zprint out "{s:<6} {d:>6} {s:>11} {s:>12} {s:>17}  {d}d\n"
                         (store-tier-name tr) (status-tier-use-files u)
                         (sys-human-bytes (f64 (status-tier-use-bytes u)))
                         (if (> ff 0) (sys-human-bytes per-day) "-")
                         (if (> (status-tier-use-files u) 0) (sys-fmt-local (status-tier-use-oldest u)) "-")
                         rdays)))
             (zprint out "full-retention projection: {s} (from complete chunks so far)\n" (sys-human-bytes projected)))
           (let ((jdir (bstr-concat (config-config-data-dir cfg) "/jobs"))
                 (jbytes 0) (jfiles 0))
             (sys-do-dir (name jdir)
               (incf jbytes (or (sys-file-size (store-fmtz (bstr-concat jdir "/" name))) 0))
               (incf jfiles))
             (when (> jfiles 0)
               (zprint out "jobs       {d} files, {s}\n" jfiles (sys-human-bytes (f64 jbytes))))))
      (sys-out-flush out)))
  nil)

(defun status-fsck (cfg)
  "Verify every chunk file: CRC, header and every column decodes. Returns bad count."
  (let ((out (make-sys-out 1))
        (bad 0) (total 0)
        (scratch (make-codec-scratch)))
    (unwind-protect
         (let ((ts (config-config-tiers cfg)))
           (dolist (tr (list (store-tiers-raw ts) (store-tiers-m1 ts) (store-tiers-m15 ts)))
             (let* ((dir (store-tier-dir (config-config-data-dir cfg) (store-tier-name tr)))
                    (starts (store-list-chunks dir))
                    (nseries 0))
               (loop for s across starts
                     do (incf total)
                        (block one
                          (let ((data (zcatch (store-read-chunk dir s) nil)))
                            (unless data
                              (zprint out "{s}/{d}.vch: unreadable\n" dir s)
                              (incf bad)
                              (return-from one))
                            (let ((ok (block chk
                                        (let ((cr (zcatch (store-chunk-reader-open data) (return-from chk nil))))
                                          (when (or (/= (store-chunk-reader-start cr) s)
                                                    (/= (store-chunk-reader-interval cr) (store-tier-interval tr))
                                                    (/= (store-chunk-reader-slots cr) (store-tier-slots tr)))
                                            (zprint out "{s}/{d}.vch: header does not match tier (interval {d}, slots {d})\n"
                                                    dir s (store-chunk-reader-interval cr) (store-chunk-reader-slots cr)))
                                          (let ((cols (store-make-cols (store-chunk-reader-slots cr))))
                                            (loop
                                              (let ((e (zcatch (store-chunk-reader-next cr) (return-from chk nil))))
                                                (unless e (return))
                                                (unless (zcatch (progn (store-decode-entry
                                                                        e (if (= (store-entry-ncols e) 1) (vector (svref cols 0)) cols)
                                                                        scratch)
                                                                       t)
                                                                nil)
                                                  (return-from chk nil))
                                                (incf nseries))))
                                          (= (store-chunk-reader-seen cr) (store-chunk-reader-nseries cr))))))
                              (unless ok
                                (zprint out "{s}/{d}.vch: CORRUPT\n" dir s)
                                (incf bad))))))
               (zprint out "{s:<4} {d} chunks, {d} series columns checked\n" (store-tier-name tr) (length starts) nseries)))
           (zprint out "{d} of {d} chunk files OK\n" (- total bad) total))
      (sys-out-flush out))
    bad))

(defun status-chunk-stats (path)
  "Development: per-series encoded size of one chunk file (`vitals chunk-stats FILE`)."
  (let* ((data (sys-read-file-octets (store-fmtz path) (ash 256 20)))
         (cr (store-chunk-reader-open data))
         (out (make-sys-out 1))
         (scratch (make-codec-scratch))
         (cols (store-make-cols (store-chunk-reader-slots cr)))
         (total 0))
    (unwind-protect
         (progn
           (loop
             (let ((e (store-chunk-reader-next cr)))
               (unless e (return))
               (store-decode-entry e (if (= (store-entry-ncols e) 1) (vector (svref cols 0)) cols) scratch)
               (let ((present 0) (distinct-runs 0) (prev +missing+)
                     (blen (store-entry-body-len e)))
                 (loop for v across (the (simple-array (signed-byte 64) (*)) (svref cols 0))
                       do (unless (= v +missing+) (incf present))
                          (unless (= v prev) (incf distinct-runs))
                          (setf prev v))
                 ;; mode byte of the first column (see FORMAT.md)
                 (let ((mode (if (> blen 0) (aref (store-entry-data e) (store-entry-body-start e)) 0)))
                   (zprint out "{s:<20} {d:>6} B  {d:>5} present  {d:>5} changes  {d:.2} bits/value  mode {d}\n"
                           (store-entry-name e) blen present distinct-runs
                           (/ (f64 (* blen 8)) (f64 (max present 1))) mode))
                 (incf total blen))))
           (zprint out "total {d} B of {d} (header+names {d})\n" total (length data) (- (length data) total)))
      (sys-out-flush out)))
  nil)
