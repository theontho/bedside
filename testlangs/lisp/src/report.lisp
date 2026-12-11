;;;; report.lisp: `vitals summary`, `vitals jobs` and `vitals export`
;;;; (port of zig/src/report.zig).
;;;;
;;;; Data comes from the daemon (local socket, or `--host` name/address),
;;;; which includes the open hour; without a daemon the local chunk files are
;;;; read directly (the last, unsealed hour is then missing).

(in-package :vitals)

;;; Max buckets per series fetched for statistics (percentiles use bucket
;;; averages, so they are exact while one bucket holds one sample).
(defconstant +report-max-buckets+ 50000)

(defstruct report-source
  cfg
  (conn nil)                            ; a proto-conn, or nil (files)
  (info-text "" :type string)
  (names #() :type simple-vector)
  (interval 1 :type u32)
  (label "" :type string))

(defun report-source-open (cfg host-arg)
  (let ((s (make-report-source :cfg cfg))
        (addr (config-config-socket cfg)))
    (when host-arg
      (setf addr host-arg)
      (dolist (ho (config-config-hosts cfg))
        (when (string= (config-host-name ho) host-arg) (setf addr (config-host-addr ho)))))
    (let ((fd (zcatch (proto-connect addr) nil)))
      (if fd
          (let ((cn (make-proto-conn fd))
                (b (make-codec-buf)))
            (setf (report-source-conn s) cn)
            (proto-end b (proto-begin b +req-info+))
            (proto-end b (proto-begin b +req-subscribe+))
            (proto-conn-send cn (codec-buf-items b))
            (setf (report-source-info-text s) (octets->bstr (proto-conn-await cn +resp-info+ 5000)))
            (let ((dir (proto-conn-await cn +resp-directory+ 5000)))
              ;; close and reconnect without the live subscription
              (proto-conn-deinit cn)
              (setf (report-source-conn s) nil)
              (setf (report-source-conn s) (make-proto-conn (proto-connect addr)))
              (let* ((r (make-codec-reader dir))
                     (n (progn (codec-reader-int r 4) (codec-reader-int r 2)))
                     (names (make-array n)))
                (dotimes (i n)
                  (setf (svref names i) (proto-read-str16 r))
                  (codec-reader-int r 4))
                (setf (report-source-names s) names)))
            (setf (report-source-interval s) (report-remote-interval (report-source-num s "interval")))
            (setf (report-source-label s) (or (report-source-get s "host") addr)))
          (progn
            (when host-arg
              (sys-eprint "vitals: cannot connect to {s}\n" addr)
              (zfail "Connect"))
            (setf (report-source-names s) (report-local-names (config-config-data-dir cfg)))
            (setf (report-source-interval s) (config-config-interval cfg))
            (setf (report-source-label s) (zfmt "{s} (files; open hour not included)" (sys-hostname)))
            ;; Zig formats each line into a 256-byte buffer
            (flet ((cap256 (txt) (if (> (length txt) 256) (zfail "NoSpaceLeft") txt)))
              (let ((info (cap256 (zfmt "baseline_watts={d}\npsu_efficiency={d}\ncurrency={s}\n"
                                        (config-config-baseline-watts cfg) (config-config-psu-efficiency cfg)
                                        (config-config-currency cfg)))))
                (let ((p (config-config-price-per-kwh cfg)))
                  (when p (setf info (bstr-concat info (cap256 (zfmt "price_per_kwh={d}\n" p))))))
                (setf (report-source-info-text s) info))))))
    s))

(defun report-source-deinit (s)
  (let ((cn (report-source-conn s)))
    (when cn (proto-conn-deinit cn) (setf (report-source-conn s) nil))))

(defmacro report-with-source ((var cfg host) &body body)
  `(let ((,var (report-source-open ,cfg ,host)))
     (unwind-protect (progn ,@body) (report-source-deinit ,var))))

(defun report-source-get (s key)
  (dolist (line (split-scalar (report-source-info-text s) #\Newline) nil)
    (let ((eq (position #\= line)))
      (when (and eq (string= line key :end1 eq))
        (return (subseq line (1+ eq)))))))

(defun report-source-num (s key)
  (let ((v (report-source-get s key)))
    (and v (zcatch (zparse-float v) nil))))

(defun report-source-params (s)
  (make-energy-params :baseline-watts (or (report-source-num s "baseline_watts") 30d0)
                      :psu-efficiency (or (report-source-num s "psu_efficiency") 0.9d0)))

(defun report-source-query (s names start end step)
  "Query buckets: a proto-rframe."
  (let ((cn (report-source-conn s)))
    (when cn
      (let ((b (make-codec-buf)))
        (proto-encode-query b start end step names)
        (proto-conn-send cn (codec-buf-items b))
        (let ((f (proto-decode-result (proto-conn-await cn +resp-result+ 60000))))
          ;; callers index series by position: a daemon must answer every name
          (unless (= (length (proto-rframe-series f)) (length names)) (zfail "Corrupt"))
          (return-from report-source-query f)))))
  ;; the daemon's limits: a huge --since must not allocate gigabytes
  (proto-check-query start end step names)
  (let* ((cfg (report-source-cfg s))
         (tier (store-pick-tier (config-config-tiers cfg) start step (sys-now)))
         (res (store-new-result names start end step (store-tier-name tier))))
    (store-query-files (config-config-data-dir cfg) tier res)
    (report-to-frame res)))

(defun report-source-jobs-json (s since)
  (let ((cn (report-source-conn s)))
    (when cn
      (let ((b (make-codec-buf)))
        (codec-buf-int b 4 9)
        (codec-buf-byte b (char-code #\j))
        (codec-buf-int b 8 since)
        (proto-conn-send cn (codec-buf-items b))
        (return-from report-source-jobs-json (octets->bstr (proto-conn-await cn +resp-jobs+ 30000))))))
  (let ((out (make-codec-buf)))
    (codec-buf-bytes out "{\"live\":[],\"done\":[")
    (jobs-append-summaries (zfmt "{s}/jobs" (config-config-data-dir (report-source-cfg s))) since out)
    (codec-buf-bytes out "]}")
    (octets->bstr (codec-buf-data out) 0 (codec-buf-len out))))

(defun report-to-frame (res)
  (let* ((nb (store-result-nb res))
         (f (make-proto-rframe :start (store-result-start res) :step (store-result-step res) :nb nb
                               :tier (store-result-tier res)
                               :series (make-array (length (store-result-series res))))))
    (loop for sr across (store-result-series res)
          for k from 0
          do (let ((b (make-array (* 4 nb) :element-type '(signed-byte 32))))
               (loop for ag across (store-series-result-aggs sr)
                     for i from 0
                     do (let ((o (* 4 i)) (n (store-agg-n ag)))
                          (if (zerop n)
                              (setf (aref b o) 0 (aref b (+ o 1)) +proto-none+
                                    (aref b (+ o 2)) +proto-none+ (aref b (+ o 3)) +proto-none+)
                              (setf (aref b o) (min n +max-i32+)
                                    (aref b (+ o 1)) (proto-clamp32 (store-agg-min ag))
                                    (aref b (+ o 2)) (proto-clamp32 (sys-sat-i64 (zround (/ (store-agg-sum ag) (f64 n)))))
                                    (aref b (+ o 3)) (proto-clamp32 (store-agg-max ag))))))
               (setf (svref (proto-rframe-series f) k)
                     (make-proto-rseries :name (store-series-result-name sr)
                                         :scale (if (zerop (store-series-result-scale sr)) 1 (store-series-result-scale sr))
                                         :b b))))
    f))

(defun report-local-names (root)
  "Series names from the newest raw chunks (no daemon running)."
  (let* ((dir (store-tier-dir root "raw"))
         (starts (coerce (store-list-chunks dir) 'simple-vector))
         (list (make-array 0 :adjustable t :fill-pointer 0))
         (i (length starts))
         (seen 0))
    (loop while (and (> i 0) (< seen 3))
          do (block one
               (decf i)
               (let* ((data (zcatch (store-read-chunk dir (svref starts i)) (return-from one)))
                      (cr (zcatch (store-chunk-reader-open data) (return-from one))))
                 (loop for e = (zcatch (store-chunk-reader-next cr) nil)
                       while e
                       do (let ((name (store-entry-name e)))
                            (unless (find name list :test #'string=)
                              (vector-push-extend name list))))))
             (incf seen))
    (coerce list 'simple-vector)))

(defun report-remote-interval (v)
  "The daemon's sampling interval, clamped to 1 s .. 1 day: 0 divided by
zero in `summary`, and a huge value panicked the float-to-int cast."
  (max 1 (sys-clamp-usize (or v 1d0) 86400)))

(declaim (inline report-real))
(defun report-real (v scale)
  (/ (f64 v) (f64 (max scale 1))))

(defun report-pick-step (interval span cap)
  (let* ((per (floor (- (i64+sat span cap) 1) cap))
         ;; at most a year per bucket (a span of thousands of years is not data)
         (step (max interval (min per (* 365 86400)))))
    ;; round to a whole multiple of the interval (and of a minute past an hour)
    (if (> step 60)
        (* (floor (+ step 59) 60) 60)
        (* (floor (+ step interval -1) interval) interval))))

(defun report-fmt-time (tm)
  (let ((x (sys-local-tm tm)))
    (zfmt "{d:0>4}-{d:0>2}-{d:0>2} {d:0>2}:{d:0>2}" (+ (sys-tm-year x) 1900) (1+ (sys-tm-mon x))
          (sys-tm-mday x) (sys-tm-hour x) (sys-tm-min x))))

(defun report-parse-since (args-since default)
  (let* ((txt (or args-since default))
         (tm (sys-parse-time txt (sys-now))))
    (when tm (return-from report-parse-since tm))
    (let ((d (sys-parse-duration txt)))
      (unless d
        (sys-eprint "vitals: bad --since '{s}' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n" txt)
        (zfail "BadArgs"))
      (- (sys-now) d))))

(defun report-json-num (out v)
  (if (and v (finitep v)) (zprint out "{d:.3}" v) (sys-out-write out "null")))

(defun report-json-str (out s)
  (let ((b (make-codec-buf)))
    (jobs-json-str b s)
    (sys-out-write out (octets->bstr (codec-buf-data b) 0 (codec-buf-len b)))))

(defun report-cap (cap s fallback)
  "Zig bufPrint into a CAP-byte buffer: S, or FALLBACK when it does not fit."
  (if (> (length s) cap) fallback s))

;;; ---------------------------------------------------------------- summary

(defstruct report-stats name unit avg p5 p50 p95 max thr above)

(defun report-quantile (v p)
  (aref v (float->int (zround (* p (f64 (1- (length v))))))))

(defun report-compute-stats (s interval)
  (declare (ignore interval))
  (let ((vals (make-array 0 :element-type 'double-float :adjustable t :fill-pointer 0))
        (sum 0d0) (n 0d0) (mx +-inf+)
        (thr (series-default-threshold (proto-rseries-name s)))
        (above 0d0)
        (scale (proto-rseries-scale s)))
    (dotimes (i (proto-rseries-nb s))
      (when (> (proto-bucket-n s i) 0)
        (let ((v (report-real (proto-bucket-avg s i) scale))
              (w (f64 (proto-bucket-n s i))))
          (vector-push-extend v vals)
          (incf sum (* v w))
          (incf n w)
          (setf mx (zmax mx (report-real (proto-bucket-max s i) scale)))
          (when (and thr (> v thr)) (incf above w)))))
    (when (zerop (length vals)) (return-from report-compute-stats nil))
    (let ((v (sort (coerce vals '(simple-array double-float (*))) #'<)))
      (make-report-stats :name (proto-rseries-name s)
                         :unit (series-unit-suffix (series-unit-of (proto-rseries-name s)))
                         :avg (/ sum n)
                         :p5 (report-quantile v 0.05d0) :p50 (report-quantile v 0.5d0)
                         :p95 (report-quantile v 0.95d0) :max mx
                         :thr thr :above (and thr (/ (* 100 above) n))))))

(defun report-summary-wanted (name)
  (not (starts-with name "c."))) ; per-core: see cpu

(defstruct report-energy-stats
  (kwh 0d0) (covered-s 0d0) (avg-w 0d0) (idle-w nil) (method nil))

(defun report-frame-look (f i)
  "energy-wall's LOOK over bucket I of frame F."
  (lambda (name)
    (let ((s (proto-rframe-find f name)))
      (when (and s (> (proto-bucket-n s i) 0))
        (report-real (proto-bucket-avg s i) (proto-rseries-scale s))))))

(defun report-compute-energy (src start end step)
  (let ((inputs (energy-inputs (report-source-names src)))
        (es (make-report-energy-stats)))
    (unless inputs (return-from report-compute-energy es))
    (let ((f (report-source-query src inputs start end step))
          (ws (make-array 0 :element-type 'double-float :adjustable t :fill-pointer 0))
          (p (report-source-params src))
          (j 0d0))
      (dotimes (i (proto-rframe-nb f))
        ;; samples in this bucket: the most-covered input
        (let ((n 0))
          (loop for s across (proto-rframe-series f) do (setf n (max n (proto-bucket-n s i))))
          (when (> n 0)
            (let ((wl (energy-wall (report-frame-look f i) (report-source-names src) p)))
              (when wl
                (setf (report-energy-stats-method es) (energy-wall-method wl))
                (let* ((secs (* (f64 n) (f64 (report-source-interval src))))
                       ;; rollup buckets count samples of the underlying interval
                       (covered (min secs (f64 step))))
                  (incf j (* (energy-wall-w wl) covered))
                  (incf (report-energy-stats-covered-s es) covered)
                  (vector-push-extend (energy-wall-w wl) ws)))))))
      (setf (report-energy-stats-kwh es) (/ j 3.6d6))
      (when (> (report-energy-stats-covered-s es) 0)
        (setf (report-energy-stats-avg-w es) (/ j (report-energy-stats-covered-s es))))
      (when (> (length ws) 0)
        (let ((v (sort (coerce ws '(simple-array double-float (*))) #'<)))
          (setf (report-energy-stats-idle-w es) (report-quantile v 0.05d0))))
      es)))

(defun report-summary (cfg host since-arg as-json)
  (report-with-source (src cfg host)
    (let* ((now (sys-now))
           (start-raw (report-parse-since since-arg "7d"))
           (span (- now start-raw))
           (step (report-pick-step (report-source-interval src) span +report-max-buckets+))
           (start (- start-raw (mod start-raw step)))
           (stats '())
           (tier "")
           (coverage 0d0))
      (loop for name across (report-source-names src)
            when (report-summary-wanted name)
              do (let ((f (report-source-query src (list name) start now step)))
                   (setf tier (proto-rframe-tier f))
                   (when (string= name "cpu")
                     (let ((n 0d0) (s0 (svref (proto-rframe-series f) 0)))
                       (dotimes (i (proto-rseries-nb s0))
                         (when (> (proto-bucket-n s0 i) 0) (incf n (f64 (proto-bucket-n s0 i)))))
                       (let ((per-bucket (/ (f64 step) (f64 (report-source-interval src)))))
                         (setf coverage (/ (* 100 n) (* per-bucket (f64 (proto-rframe-nb f))))))))
                   (let ((st (report-compute-stats (svref (proto-rframe-series f) 0) (report-source-interval src))))
                     (when st (push st stats)))))
      (setf stats (nreverse stats))
      (let* ((es (report-compute-energy src start now step))
             (price (report-source-num src "price_per_kwh"))
             (cur (or (report-source-get src "currency") "$"))
             (out (make-sys-out 1)))
        (unwind-protect
             (if as-json
                 (progn
                   (sys-out-write out "{\"host\":")
                   (report-json-str out (report-source-label src))
                   (zprint out ",\"start\":{d},\"end\":{d},\"step\":{d},\"tier\":" start now step)
                   (report-json-str out tier)
                   (sys-out-write out ",\"coverage_pct\":")
                   (report-json-num out coverage)
                   (sys-out-write out ",\"series\":[")
                   (loop for s in stats for i from 0
                         do (when (> i 0) (sys-out-write out ","))
                            (sys-out-write out "{\"name\":")
                            (report-json-str out (report-stats-name s))
                            (sys-out-write out ",\"unit\":")
                            (report-json-str out (report-stats-unit s))
                            (loop for (k v) in `(("avg" ,(report-stats-avg s)) ("p5" ,(report-stats-p5 s))
                                                 ("p50" ,(report-stats-p50 s)) ("p95" ,(report-stats-p95 s))
                                                 ("max" ,(report-stats-max s)))
                                  do (sys-out-write out (bstr-concat ",\"" k "\":"))
                                     (report-json-num out v))
                            (sys-out-write out ",\"threshold\":")
                            (report-json-num out (report-stats-thr s))
                            (sys-out-write out ",\"above_pct\":")
                            (report-json-num out (report-stats-above s))
                            (sys-out-write out "}"))
                   (let ((idle (report-energy-stats-idle-w es))
                         (kwh (report-energy-stats-kwh es)))
                     (sys-out-write out "],\"energy\":{\"kwh\":")
                     (report-json-num out kwh)
                     (sys-out-write out ",\"avg_w\":")
                     (report-json-num out (report-energy-stats-avg-w es))
                     (sys-out-write out ",\"covered_s\":")
                     (report-json-num out (report-energy-stats-covered-s es))
                     (sys-out-write out ",\"cost\":")
                     (report-json-num out (and price (* kwh price)))
                     (sys-out-write out ",\"currency\":")
                     (report-json-str out cur)
                     (sys-out-write out ",\"idle_w\":")
                     (report-json-num out idle)
                     (sys-out-write out ",\"idle_kwh_year\":")
                     (report-json-num out (and idle (* idle 8.766d0)))
                     (sys-out-write out ",\"idle_cost_year\":")
                     (report-json-num out (and idle price (* idle 8.766d0 price)))
                     (sys-out-write out ",\"method\":")
                     (report-json-str out (let ((m (report-energy-stats-method es)))
                                            (if m (string-downcase (symbol-name m)) "none")))
                     (sys-out-write out "}}\n")))
                 (progn
                   (zprint out "{s}  ·  {s} → {s}  ·  coverage {d:.1}%  ·  {s} tier, {d}s buckets\n\n"
                           (report-source-label src) (report-fmt-time start) (report-fmt-time now) coverage tier step)
                   (zprint out "{s:<18} {s:>6} {s:>9} {s:>9} {s:>9} {s:>9} {s:>9}  {s}\n"
                           "series" "unit" "avg" "p5" "p50" "p95" "max" "time above")
                   (dolist (s stats)
                     (let ((above (if (report-stats-above s)
                                      (report-cap 48 (zfmt "{d:>5.1}% >{d}" (report-stats-above s) (report-stats-thr s)) "")
                                      "")))
                       (zprint out "{s:<18} {s:>6} {d:>9.1} {d:>9.1} {d:>9.1} {d:>9.1} {d:>9.1}  {s}\n"
                               (report-stats-name s) (report-stats-unit s) (report-stats-avg s) (report-stats-p5 s)
                               (report-stats-p50 s) (report-stats-p95 s) (report-stats-max s) above)))
                   (sys-out-write out "\n")
                   (let ((m (report-energy-stats-method es))
                         (kwh (report-energy-stats-kwh es)))
                     (if m
                         (progn
                           (zprint out "energy   {d:.2} kWh over {d:.1} h  ·  avg {d:.0} W  ·  {s}\n"
                                   kwh (/ (report-energy-stats-covered-s es) 3600) (report-energy-stats-avg-w es)
                                   (energy-method-text m))
                           (when price (zprint out "cost     {s}{d:.2} at {s}{d}/kWh\n" cur (* kwh price) cur price))
                           (let ((w (report-energy-stats-idle-w es)))
                             (when w
                               (zprint out "idle     floor (p5) {d:.0} W  ·  {d:.0} kWh/year" w (* w 8.766d0))
                               (when price (zprint out "  ·  {s}{d:.0}/year" cur (* w 8.766d0 price)))
                               (sys-out-write out "\n"))))
                         (sys-out-write out "energy   no power series recorded\n")))))
          (sys-out-flush out))))))

;;; ---------------------------------------------------------------- JSON
;;;
;;; std.json.parseFromSliceLeaky(std.json.Value, ...) with default options,
;;; for the daemon's `J` reply: strict RFC 8259 (UTF-8 validated, unpaired
;;; \u surrogates refused), a duplicate object key is an error, numbers are
;;; kept as their double value (report only reads them through jnum, which
;;; gives every number form the same double). Iterative, so a deeply nested
;;; reply cannot exhaust the stack. Values: :null, :true, :false, a double,
;;; a byte string, (:array . list) or (:object . alist in document order).
;;; Any error is the Zig error SyntaxError (DuplicateField for a repeated key).

(defun report-json-parse (text)
  (declare (type string text))
  (let ((i 0) (n (length text))
        (stack '()))                    ; frames: (:array items) / (:object alist key table)
    (declare (type index i n))
    (labels ((fail () (zfail "SyntaxError"))
             (peek () (if (< i n) (char-code (char text i)) -1))
             (ws () (loop while (and (< i n) (member (char text i) '(#\Space #\Tab #\Newline #\Return)))
                          do (incf i)))
             (expect-lit (lit val)
               (let ((e (+ i (length lit))))
                 (unless (and (<= e n) (string= text lit :start1 i :end1 e)) (fail))
                 (setf i e)
                 val))
             (hex4 ()
               (when (> (+ i 4) n) (fail))
               (let ((v 0))
                 (dotimes (k 4 v)
                   (let ((d (zdigit (char text (+ i k)) 16)))
                     (unless d (fail))
                     (setf v (+ (* v 16) d))))
                 (incf i 4)
                 v))
             (cont (k)
               ;; a UTF-8 continuation byte within [lo, hi]
               (let ((c (peek)))
                 (unless (and (>= c (car k)) (<= c (cdr k))) (fail))
                 (incf i)))
             (str ()
               ;; at the opening quote
               (incf i)
               (let ((out (make-sbuf 16)))
                 (loop
                   (when (>= i n) (fail))
                   (let ((c (char-code (char text i))))
                     (cond
                       ((= c 34) (incf i) (return (coerce out 'simple-string)))
                       ((= c 92)
                        (incf i)
                        (when (>= i n) (fail))
                        (let ((e (char text i)))
                          (incf i)
                          (case e
                            (#\" (vector-push-extend #\" out))
                            (#\\ (vector-push-extend #\\ out))
                            (#\/ (vector-push-extend #\/ out))
                            (#\b (vector-push-extend (code-char 8) out))
                            (#\f (vector-push-extend (code-char 12) out))
                            (#\n (vector-push-extend (code-char 10) out))
                            (#\r (vector-push-extend (code-char 13) out))
                            (#\t (vector-push-extend (code-char 9) out))
                            (#\u
                             (let ((cp (hex4)))
                               (cond
                                 ((<= #xD800 cp #xDBFF)
                                  (unless (and (< (1+ i) n) (char= (char text i) #\\) (char= (char text (1+ i)) #\u))
                                    (fail))
                                  (incf i 2)
                                  (let ((lo (hex4)))
                                    (unless (<= #xDC00 lo #xDFFF) (fail))
                                    (setf cp (+ #x10000 (ash (- cp #xD800) 10) (- lo #xDC00)))))
                                 ((<= #xDC00 cp #xDFFF) (fail)))
                               (loop for ch across (utf8-char cp) do (vector-push-extend ch out))))
                            (t (fail)))))
                       ((< c #x20) (fail))
                       ((< c #x80) (vector-push-extend (char text i) out) (incf i))
                       (t
                        (let ((start i))
                          (incf i)
                          (cond
                            ((<= #xC2 c #xDF) (cont '(#x80 . #xBF)))
                            ((= c #xE0) (cont '(#xA0 . #xBF)) (cont '(#x80 . #xBF)))
                            ((or (<= #xE1 c #xEC) (<= #xEE c #xEF)) (cont '(#x80 . #xBF)) (cont '(#x80 . #xBF)))
                            ((= c #xED) (cont '(#x80 . #x9F)) (cont '(#x80 . #xBF)))
                            ((= c #xF0) (cont '(#x90 . #xBF)) (cont '(#x80 . #xBF)) (cont '(#x80 . #xBF)))
                            ((<= #xF1 c #xF3) (cont '(#x80 . #xBF)) (cont '(#x80 . #xBF)) (cont '(#x80 . #xBF)))
                            ((= c #xF4) (cont '(#x80 . #x8F)) (cont '(#x80 . #xBF)) (cont '(#x80 . #xBF)))
                            (t (fail)))
                          (loop for k from start below i do (vector-push-extend (char text k) out)))))))))
             (digits ()
               (let ((s i))
                 (loop while (and (< i n) (ascii-digit-p (char text i))) do (incf i))
                 (when (= s i) (fail))))
             (num ()
               (let ((s i))
                 (when (= (peek) 45) (incf i))
                 (cond ((= (peek) 48) (incf i))
                       ((and (< i n) (char<= #\1 (char text i) #\9)) (digits))
                       (t (fail)))
                 (when (= (peek) 46) (incf i) (digits))
                 (when (or (= (peek) 101) (= (peek) 69))
                   (incf i)
                   (when (or (= (peek) 43) (= (peek) 45)) (incf i))
                   (digits))
                 (zparse-float (subseq text s i))))
             (add (v)
               ;; a complete value: the document, or into the open container
               (if (null stack)
                   (progn (ws) (unless (= i n) (fail)) (return-from report-json-parse v))
                   (let ((top (car stack)))
                     (if (eq (car top) :array)
                         (push v (second top))
                         (progn
                           (push (cons (fourth top) v) (second top))
                           (setf (fourth top) nil))))))
             (key ()
               ;; after { or , in an object: a string key and its colon
               (ws)
               (unless (= (peek) 34) (fail))
               (let* ((k (str)) (top (car stack)) (tbl (third top)))
                 (when (gethash k tbl) (zfail "DuplicateField"))
                 (setf (gethash k tbl) t (fourth top) k)
                 (ws)
                 (unless (= (peek) 58) (fail))
                 (incf i))))
      (let ((need-value t))
        (loop
          (ws)
          (let ((c (peek)))
            (if need-value
                ;; a value is expected; an opened container keeps expecting
                (cond
                  ((= c 123)
                   (incf i) (ws)
                   (if (= (peek) 125)
                       (progn (incf i) (add (list :object)) (setf need-value nil))
                       (progn (push (list :object '() (make-hash-table :test 'equal) nil) stack)
                              (key))))
                  ((= c 91)
                   (incf i) (ws)
                   (if (= (peek) 93)
                       (progn (incf i) (add (list :array)) (setf need-value nil))
                       (push (list :array '()) stack)))
                  (t
                   (add (cond ((= c 34) (str))
                              ((= c 116) (expect-lit "true" :true))
                              ((= c 102) (expect-lit "false" :false))
                              ((= c 110) (expect-lit "null" :null))
                              ((or (= c 45) (and (>= c 48) (<= c 57))) (num))
                              (t (fail))))
                   (setf need-value nil)))
                ;; after a value inside a container: , or the closer
                (let ((top (car stack)))
                  (cond
                    ((= c 44)
                     (incf i)
                     (when (eq (car top) :object) (key))
                     (setf need-value t))
                    ((and (= c 93) (eq (car top) :array))
                     (incf i) (pop stack)
                     (add (cons :array (nreverse (second top)))))
                    ((and (= c 125) (eq (car top) :object))
                     (incf i) (pop stack)
                     (add (cons :object (nreverse (second top)))))
                    (t (fail)))))))))))

(defun report-json-get (obj key)
  "Member KEY of an :object value, or nil."
  (and (consp obj) (eq (car obj) :object)
       (cdr (assoc key (cdr obj) :test #'string=))))

;;; ---------------------------------------------------------------- jobs

(defstruct report-job-row
  (key "") (count 0) (live 0) (wall 0d0) (res-core-s 0d0) (used-core-s 0d0) (p95-max 0d0)
  (mem-peak 0d0) (res-mem 0d0) (vram-peak 0d0) (gpu-s 0d0) (wh 0d0) (last-end 0d0))

(defun report-jstr (v) (if (stringp v) v ""))
(defun report-jnum (v) (if (floatp v) v 0d0))

(defun report-job-rows (text key-field)
  "Group the daemon's `J` reply into rows (a list). The reply comes from the
socket or the network: anything but an object is `Corrupt`."
  (let ((v (zcatch (report-json-parse text) (zfail "Corrupt")))
        (rows (make-array 0 :adjustable t :fill-pointer 0)))
    (unless (and (consp v) (eq (car v) :object)) (zfail "Corrupt"))
    (dolist (part '("live" "done"))
      (let ((arr (report-json-get v part)))
        (when (and (consp arr) (eq (car arr) :array))
          (dolist (o (cdr arr))
            (when (and (consp o) (eq (car o) :object))
              (let* ((key (report-jstr (report-json-get o (or key-field "lease"))))
                     (row (and key-field (find key rows :key #'report-job-row-key :test #'string=))))
                (unless row
                  (let ((label (report-jstr (report-json-get o "label"))))
                    (setf row (make-report-job-row :key (if (and (null key-field) (> (length label) 0)) label key)))
                    (vector-push-extend row rows)))
                (let ((wall (report-jnum (report-json-get o "wall"))))
                  (incf (report-job-row-count row))
                  (when (string= part "live") (incf (report-job-row-live row)))
                  (incf (report-job-row-wall row) wall)
                  (incf (report-job-row-res-core-s row) (* (report-jnum (report-json-get o "res_cores")) wall))
                  (incf (report-job-row-used-core-s row) (* (report-jnum (report-json-get o "cores_avg")) wall))
                  (setf (report-job-row-p95-max row) (zmax (report-job-row-p95-max row) (report-jnum (report-json-get o "cores_p95"))))
                  (setf (report-job-row-mem-peak row) (zmax (report-job-row-mem-peak row) (report-jnum (report-json-get o "mem_peak"))))
                  (setf (report-job-row-res-mem row) (zmax (report-job-row-res-mem row) (report-jnum (report-json-get o "res_mem"))))
                  (setf (report-job-row-vram-peak row) (zmax (report-job-row-vram-peak row) (report-jnum (report-json-get o "vram_peak"))))
                  (incf (report-job-row-gpu-s row) (report-jnum (report-json-get o "gpu_active_s")))
                  (incf (report-job-row-wh row) (report-jnum (report-json-get o "e_wh")))
                  (setf (report-job-row-last-end row)
                        (zmax (report-job-row-last-end row)
                              (if (assoc "end" (cdr o) :test #'string=)
                                  (report-jnum (report-json-get o "end"))
                                  (f64 (sys-now))))))))))))
    (coerce rows 'list)))

(defun report-jobs (cfg host since-arg by as-json)
  (report-with-source (src cfg host)
    (let* ((since (report-parse-since since-arg "7d"))
           (text (report-source-jobs-json src since))
           (out (make-sys-out 1)))
      (unwind-protect
           (block body
             (when (and as-json (null by))
               (sys-out-write out text)
               (sys-out-write out "\n")
               (return-from body))
             (let* ((key-field (when by
                                 (cond ((member by '("label" "as" "repo") :test #'string=) by)
                                       ((member by '("agent" "requester") :test #'string=) "as")
                                       (t (sys-eprint "vitals: --by takes label, as (requester) or repo\n")
                                          (zfail "BadArgs")))))
                    (rows (stable-sort (report-job-rows text key-field) #'> :key #'report-job-row-wh))
                    (price (report-source-num src "price_per_kwh"))
                    (cur (or (report-source-get src "currency") "$")))
               (when as-json
                 (sys-out-write out "[")
                 (loop for r in rows for i from 0
                       do (when (> i 0) (sys-out-write out ","))
                          (sys-out-write out "{\"key\":")
                          (report-json-str out (report-job-row-key r))
                          (zprint out ",\"jobs\":{d},\"live\":{d},\"wall_s\":{d:.0},\"reserved_core_h\":{d:.2},\"used_core_h\":{d:.2},\"cores_p95_max\":{d:.2},\"mem_peak\":{d:.0},\"res_mem\":{d:.0},\"vram_peak\":{d:.0},\"gpu_active_s\":{d:.0},\"wh\":{d:.2},\"cost\":"
                                  (report-job-row-count r) (report-job-row-live r) (report-job-row-wall r)
                                  (/ (report-job-row-res-core-s r) 3600) (/ (report-job-row-used-core-s r) 3600)
                                  (report-job-row-p95-max r) (report-job-row-mem-peak r) (report-job-row-res-mem r)
                                  (report-job-row-vram-peak r) (report-job-row-gpu-s r) (report-job-row-wh r))
                          (report-json-num out (and price (* (/ (report-job-row-wh r) 1000) price)))
                          (sys-out-write out "}"))
                 (sys-out-write out "]\n")
                 (return-from body))
               (zprint out "{s}  ·  jobs since {s}{s}\n\n" (report-source-label src) (report-fmt-time since)
                       (if (report-source-conn src) "" " (finished jobs only)"))
               (zprint out "{s:<30} {s:>4} {s:>8} {s:>13} {s:>5} {s:>15} {s:>7} {s:>6} {s:>9} {s:>8}\n"
                       (or key-field "job") "n" "wall" "core-h used/res" "p95" "mem peak/res" "vram" "gpu-h" "energy" "cost")
               (dolist (r rows)
                 (let ((key (if (zerop (length (report-job-row-key r))) "(none)" (sys-utf8-prefix (report-job-row-key r) 30))))
                   (zprint out "{s:<30} {d:>4} {s:>8} {s:>13} {d:>5.1} {s:>15} {s:>7} {d:>6.1} {s:>9} {s:>8}{s}\n"
                           key
                           (report-job-row-count r)
                           (report-dur (report-job-row-wall r) 16)
                           (report-cap 24 (zfmt "{d:.1}/{d:.1}" (/ (report-job-row-used-core-s r) 3600) (/ (report-job-row-res-core-s r) 3600)) "")
                           (report-job-row-p95-max r)
                           (report-cap 24 (zfmt "{s}/{s}" (report-bytes (report-job-row-mem-peak r))
                                                (if (> (report-job-row-res-mem r) 0) (report-bytes (report-job-row-res-mem r)) "-"))
                                       "")
                           (if (> (report-job-row-vram-peak r) 0) (report-bytes (report-job-row-vram-peak r)) "-")
                           (/ (report-job-row-gpu-s r) 3600)
                           (report-cap 16 (zfmt "{d:.1}Wh" (report-job-row-wh r)) "")
                           (if price (report-cap 16 (zfmt "{s}{d:.2}" cur (* (/ (report-job-row-wh r) 1000) price)) "") "-")
                           (if (> (report-job-row-live r) 0) "  (running)" ""))))
               (unless rows
                 (zprint out "{s}\n" (report-no-jobs-note text (report-source-get src "jobs"))))))
        (sys-out-flush out)))))

(defun report-no-jobs-note (text jobs-info)
  "Why `vitals jobs` lists nothing: tracking off (info `jobs=0`), agent-coord
not installed (the answer's `agent_coord` is false), or no jobs."
  (when (and jobs-info (string= jobs-info "0")) (return-from report-no-jobs-note +jobs-msg-off+))
  (let ((val (zcatch (report-json-parse text) (return-from report-no-jobs-note "no agent-coord jobs in this period"))))
    (when (eq (report-json-get val "agent_coord") :false)
      (return-from report-no-jobs-note +jobs-msg-no-agent-coord+))
    "no agent-coord jobs in this period"))

(defun report-dur (s-in cap)
  "Zig dur() into a CAP-byte buffer (\"?\" when it does not fit). Wall times
come from the daemon's JSON: NaN, inf or 1e300 must not panic."
  (let* ((s (sys-sat-i64 (zmax s-in 0d0)))
         (txt (cond ((< s 3600) (zfmt "{d}m{d:0>2}s" (floor s 60) (mod s 60)))
                    ((< s (* 86400 2)) (zfmt "{d}h{d:0>2}m" (floor s 3600) (floor (mod s 3600) 60)))
                    (t (zfmt "{d}d{d:0>2}h" (floor s 86400) (floor (mod s 86400) 3600))))))
    (report-cap cap txt "?")))

(defun report-bytes (n)
  "sys.humanBytes into a 16-byte buffer (\"?\" when it does not fit)."
  (report-cap 16 (sys-human-bytes (zmax n 0d0)) "?"))

;;; ---------------------------------------------------------------- export

(defun report-export-csv (cfg host since-arg until-arg step-arg series-arg with-wall)
  (report-with-source (src cfg host)
    (let* ((start-raw (report-parse-since since-arg "1d"))
           (end (if until-arg
                    (or (sys-parse-time until-arg (sys-now)) (zfail "BadArgs"))
                    (sys-now)))
           (interval (report-source-interval src)))
      (when (<= end start-raw) (zfail "BadArgs"))
      ;; the store cannot hold times outside ±2^62 s; refusing them here keeps
      ;; the bucket arithmetic below from overflowing
      (when (or (not (sys-sane-time start-raw)) (not (sys-sane-time end))) (zfail "BadArgs"))
      (let* ((span (- end start-raw))
             (step (if step-arg
                       (let ((d (or (sys-parse-duration step-arg) (zfail "BadArgs"))))
                         (or (fits d :u32) (zfail "BadArgs")))
                       (report-pick-step interval span 200000))))
        (setf step (max step interval))
        (when (> (floor span step) 200000) (setf step (report-pick-step interval span 200000)))
        (let ((start (- start-raw (mod start-raw step))))
          ;; before the columns are allocated (daemon or not)
          (proto-check-query start end step '())
          (let* ((names (if series-arg
                            (tokenize-scalar series-arg #\,)
                            (remove-if-not #'report-summary-wanted (coerce (report-source-names src) 'list))))
                 (nb (floor (+ (- end start) step -1) step))
                 (cols (make-array (length names)))
                 (wall-col nil))
            ;; one column at a time keeps frames small
            (loop for n in names for k from 0
                  do (let ((col (make-array nb :element-type 'double-float :initial-element +nan+))
                           (f (report-source-query src (list n) start end step)))
                       (let ((s (svref (proto-rframe-series f) 0)))
                         (dotimes (i (min nb (proto-rseries-nb s)))
                           (when (> (proto-bucket-n s i) 0)
                             (setf (aref col i) (report-real (proto-bucket-avg s i) (proto-rseries-scale s))))))
                       (setf (svref cols k) col)))
            (when with-wall
              (let ((inputs (energy-inputs (report-source-names src))))
                (when inputs
                  (let ((f (report-source-query src inputs start end step))
                        (wc (make-array nb :element-type 'double-float :initial-element +nan+))
                        (p (report-source-params src)))
                    (dotimes (i (min nb (proto-rframe-nb f)))
                      (let ((w (energy-wall (report-frame-look f i) (report-source-names src) p)))
                        (when w (setf (aref wc i) (energy-wall-w w)))))
                    (setf wall-col wc)))))
            (report-write-csv names cols wall-col nb start step)))))))

(defun report-write-csv (names cols wall-col nb start step)
  (let ((out (make-sys-out 1)))
    (unwind-protect
         (progn
           (sys-out-write out "time,unix")
           (dolist (n names) (zprint out ",{s}" n))
           (when wall-col (sys-out-write out ",wall_w"))
           (sys-out-write out "\n")
           (dotimes (i nb)
             (when (some (lambda (col) (not (nanp (aref col i)))) cols)
               (let* ((tm (+ start (* i step)))
                      (x (sys-local-tm tm)))
                 (zprint out "{d:0>4}-{d:0>2}-{d:0>2}T{d:0>2}:{d:0>2}:{d:0>2}" (+ (sys-tm-year x) 1900)
                         (1+ (sys-tm-mon x)) (sys-tm-mday x) (sys-tm-hour x) (sys-tm-min x) (sys-tm-sec x))
                 (zprint out ",{d}" tm)
                 (loop for col across cols
                       do (let ((v (aref col i)))
                            (if (nanp v) (sys-out-write out ",") (zprint out ",{d}" v))))
                 (when wall-col
                   (let ((v (aref wall-col i)))
                     (if (nanp v) (sys-out-write out ",") (zprint out ",{d:.1}" v))))
                 (sys-out-write out "\n")))))
      (sys-out-flush out))))
