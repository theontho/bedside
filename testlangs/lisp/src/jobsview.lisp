;;;; jobsview.lisp: TUI jobs view (port of zig/src/jobsview.zig).
;;;;
;;;; Live agent-coord jobs (reserved vs used cores, memory, GPU, power,
;;;; energy) plus jobs that ended in the last 24 h. Data comes from the
;;;; daemon's 'j' request every 2 s. The JSON answer is parsed with
;;;; jobs-json-parse (jobs.lisp), which mirrors std.json's Value parsing
;;;; (integers that fit i64, finite floats, everything else a number_string).

(in-package :vitals)

(defconstant +jobsview-max-rows+ 48)

(defstruct jobsview-row
  (lease "" :type string)
  (label "" :type string)
  (as "" :type string)
  (locks "" :type string)
  (wall 0d0 :type double-float)
  (res-cores 0d0 :type double-float)
  (res-mem 0d0 :type double-float)      ; bytes (agent-coord "mem")
  (cores-now nil)                       ; doubles or nil
  (cores-avg 0d0 :type double-float)
  (cores-p95 0d0 :type double-float)
  (mem-now nil)                         ; MiB
  (mem-peak 0d0 :type double-float)     ; bytes
  (vram nil)                            ; MiB
  (vram-peak 0d0 :type double-float)
  (sm nil)
  (sm-avg 0d0 :type double-float)
  (watts nil)
  (e-wh 0d0 :type double-float)
  (end 0d0 :type double-float)
  ;; Zig [60]?f32: single-floats or nil
  (spark (make-array 60 :initial-element nil) :type simple-vector))

(defstruct (jobsview-view (:constructor jobsview-view-init ()))
  (last-req-ns 0 :type integer)
  (live (make-array +jobsview-max-rows+ :initial-element nil) :type simple-vector)
  (n-live 0 :type fixnum)
  (done (make-array +jobsview-max-rows+ :initial-element nil) :type simple-vector)
  (n-done 0 :type fixnum)
  (have nil)
  ;; Last jobs answer as received (the per-host cache keeps a copy).
  (raw (make-octets 0) :type octets)
  ;; When the shown list was cached (restored from the host cache), or 0
  ;; when it is fresh from the daemon.
  (cached-at 0 :type integer)
  (price nil)
  (currency "$" :type string)
  ;; The host is macOS: jobs are process trees (measured energy, no
  ;; pressure or per-process GPU).
  (macos nil)
  ;; The daemon's config turns job tracking off (info `jobs=0`).
  (off nil)
  ;; agent-coord's state.json exists on the host (the jobs answer's
  ;; `agent_coord`; an older daemon does not say, and counts as found).
  (agent-coord t))

(defun jobsview-view-maybe-request (v cn)
  (let ((now (sys-mono-ns)))
    (when (and (< (- now (jobsview-view-last-req-ns v)) (* 2 1000000000))
               (/= (jobsview-view-last-req-ns v) 0))
      (return-from jobsview-view-maybe-request nil))
    (setf (jobsview-view-last-req-ns v) now)
    (let ((b (make-octets 13))
          (since (ldb (byte 64 0) (- (sys-now) 86400))))
      (setf (aref b 0) 9 (aref b 4) (char-code #\j))
      (dotimes (k 8) (setf (aref b (+ 5 k)) (ldb (byte 8 (* 8 k)) since)))
      (handler-case (proto-conn-send cn b) (error () nil)))
    nil))

(defun jobsview-copy-octets (payload)
  (if (stringp payload) (bstr->octets payload) (copy-seq payload)))

(defun jobsview-view-on-jobs (v payload)
  "A jobs answer from the daemon: fresh."
  (setf (jobsview-view-raw v) (jobsview-copy-octets payload)
        (jobsview-view-cached-at v) 0)
  (jobsview-view-parse v payload))

(defun jobsview-view-restore (v payload saved)
  "Show a cached answer saved at SAVED (marked with its age)."
  (setf (jobsview-view-raw v) (jobsview-copy-octets payload))
  (jobsview-view-parse v payload)
  (setf (jobsview-view-cached-at v) (if (jobsview-view-have v) saved 0)))

(defun jobsview-view-reset (v)
  "Forget the shown list (host switch): loading until an answer comes."
  (setf (jobsview-view-have v) nil
        (jobsview-view-n-live v) 0
        (jobsview-view-n-done v) 0
        (jobsview-view-cached-at v) 0
        (jobsview-view-raw v) (make-octets 0)
        (jobsview-view-last-req-ns v) 0))

(defun jobsview-get (obj key)
  (and (consp obj) (eq (car obj) :object) (values (gethash key (cdr obj)))))

(defun jobsview-view-parse (v payload)
  (let* ((text (if (stringp payload) payload (octets->bstr payload)))
         (val (handler-case (jobs-json-parse text) (zig-error () (return-from jobsview-view-parse nil)))))
    (unless (and (consp val) (eq (car val) :object)) (return-from jobsview-view-parse nil))
    (let ((ac (jobsview-get val "agent_coord")))
      (setf (jobsview-view-agent-coord v) (not (eq ac :false))))
    (setf (jobsview-view-n-live v) (jobsview-view-fill (jobsview-view-live v) (jobsview-get val "live"))
          (jobsview-view-n-done v) (jobsview-view-fill (jobsview-view-done v) (jobsview-get val "done")))
    ;; most recent first (std.mem.sort is stable)
    (let ((d (stable-sort (subseq (jobsview-view-done v) 0 (jobsview-view-n-done v))
                          (lambda (x y) (> (jobsview-row-end x) (jobsview-row-end y))))))
      (replace (jobsview-view-done v) d))
    (let ((l (stable-sort (subseq (jobsview-view-live v) 0 (jobsview-view-n-live v))
                          (lambda (x y) (> (or (jobsview-row-watts x) 0d0) (or (jobsview-row-watts y) 0d0))))))
      (replace (jobsview-view-live v) l))
    (setf (jobsview-view-have v) t)
    nil))

(defun jobsview-str (x) (if (stringp x) x ""))

(defun jobsview-num (x)
  "std.json number -> ?f64: integer, float, or number_string parsed
(1e999 is inf, as Zig's parseFloat gives)."
  (cond ((integerp x) (f64 x))
        ((floatp x) x)
        ((and (consp x) (eq (car x) :number-string)) (zcatch (zparse-float (cdr x)) nil))
        (t nil)))

(defun jobsview-view-fill (rows arr)
  (unless (and (consp arr) (eq (car arr) :array)) (return-from jobsview-view-fill 0))
  (let ((n 0))
    (loop for o across (cdr arr)
          do (when (and (consp o) (eq (car o) :object) (/= n +jobsview-max-rows+))
               (flet ((g (k) (jobsview-get o k)))
                 (let ((r (make-jobsview-row
                           :lease (jobsview-str (g "lease"))
                           :label (jobsview-str (g "label"))
                           :as (jobsview-str (g "as"))
                           :locks (jobsview-str (g "locks"))
                           :wall (or (jobsview-num (g "wall")) 0d0)
                           :res-cores (or (jobsview-num (g "res_cores")) 0d0)
                           :res-mem (or (jobsview-num (g "res_mem")) 0d0)
                           :cores-avg (or (jobsview-num (g "cores_avg")) 0d0)
                           :cores-p95 (or (jobsview-num (g "cores_p95")) 0d0)
                           :mem-peak (or (jobsview-num (g "mem_peak")) 0d0)
                           :vram-peak (or (jobsview-num (g "vram_peak")) 0d0)
                           :sm-avg (or (jobsview-num (g "sm_avg")) 0d0)
                           :e-wh (or (jobsview-num (g "e_wh")) 0d0)
                           :end (or (jobsview-num (g "end")) 0d0)))
                       (nw (g "now")) (sp (g "spark")))
                   (when (and (consp nw) (eq (car nw) :object))
                     (setf (jobsview-row-cores-now r) (jobsview-num (jobsview-get nw "cpu"))
                           (jobsview-row-mem-now r) (jobsview-num (jobsview-get nw "mem"))
                           (jobsview-row-vram r) (jobsview-num (jobsview-get nw "vram"))
                           (jobsview-row-sm r) (jobsview-num (jobsview-get nw "sm"))
                           (jobsview-row-watts r) (jobsview-num (jobsview-get nw "w"))))
                   (when (and (consp sp) (eq (car sp) :array))
                     (loop for e across (cdr sp)
                           for i from 0
                           do (when (>= i 60) (return))
                              (setf (svref (jobsview-row-spark r) i)
                                    (let ((f (jobsview-num e))) (and f (f32 f))))))
                   (setf (svref rows n) r)
                   (incf n)))))
    n))

(defun jobsview-dur (s-in)
  "Duration into a 32-byte buffer (\"?\" when it does not fit)."
  (let ((s (sys-clamp-usize s-in +max-u64+)))
    (cond ((< s 3600) (tui-bfmt 32 "?" "{d}m{d:0>2}s" (floor s 60) (mod s 60)))
          ((< s 86400) (tui-bfmt 32 "?" "{d}h{d:0>2}m" (floor s 3600) (floor (mod s 3600) 60)))
          (t (tui-bfmt 32 "?" "{d}d{d:0>2}h" (floor s 86400) (floor (mod s 86400) 3600))))))

(defun jobsview-name (r)
  (if (> (length (jobsview-row-label r)) 0) (jobsview-row-label r) (jobsview-row-lease r)))

(defun jobsview-view-cost-str (v wh)
  (let ((p (jobsview-view-price v)))
    (if (null p)
        ""
        (tui-bfmt 32 "" " {s}{d:.2}" (jobsview-view-currency v) (* (/ wh 1000) (f64 p))))))

(defun jobsview-view-draw (v s host connected tracked)
  "TRACKED: nil while the host's info is unknown, :no when its daemon does
not track agent-coord jobs (`jobs = false`: `off`, or an older daemon), :yes."
  (let ((y 0) (sw* (term-screen-w s)))
    (term-screen-text s 0 y host +term-bold+ sw*)
    (let* ((hw (tui-ulen host))         ; columns, not bytes
           (tx (+ hw (term-screen-text s hw y " · jobs" +term-dim+ (sat- sw* hw)))))
      (when (and (/= (jobsview-view-cached-at v) 0) (jobsview-view-have v))
        (let ((age (max 0 (- (sys-now) (jobsview-view-cached-at v)))))
          (term-screen-text s tx y (tui-bfmt 48 "" " · cached {d}s ago" age) +term-dim+ (sat- sw* tx)))))
    (incf y)
    (flet ((msg (m) (term-screen-text s 0 (1+ y) m +term-dim+ sw*)))
      (cond ((not connected) (return-from jobsview-view-draw (msg "jobs need a daemon (vitals daemon)")))
            ((null tracked) (return-from jobsview-view-draw (msg "loading…")))
            ((eq tracked :no)
             (return-from jobsview-view-draw (msg (if (jobsview-view-off v) +jobs-msg-off+ +jobs-msg-old+))))
            ((not (jobsview-view-have v)) (return-from jobsview-view-draw (msg "loading…")))))
    (let* ((w (term-screen-w s)) (sh (term-screen-h s))
           (name-w (min 28 (floor w 4))))
      ;; live jobs: two lines each
      (term-screen-repeat s 0 y #x2500 w +term-dim+)
      (term-screen-text s 2 y (tui-bfmt 64 "" " running {d} " (jobsview-view-n-live v)) +term-bold+ w)
      (incf y)
      (when (zerop (jobsview-view-n-live v))
        (term-screen-text s 0 y (if (jobsview-view-agent-coord v) "no agent-coord jobs running" +jobs-msg-no-agent-coord+)
                          +term-dim+ w)
        (incf y))
      (dotimes (ri (jobsview-view-n-live v))
        (let ((r (svref (jobsview-view-live v) ri)) (x 0))
          (when (>= (+ y 2) sh) (return))
          (term-screen-text s 0 y (jobsview-name r) +term-bold+ name-w)
          (setf x (1+ name-w))
          (let ((who (sys-fmt-cut 256 (zfmt "{s} {s}" (jobsview-row-as r) (jobsview-row-lease r)))))
            (term-screen-text s x y who +term-dim+ (sat- w x)))
          (let ((wall (jobsview-dur (jobsview-row-wall r))))
            (when (> w (length wall))
              (term-screen-text s (- w (length wall)) y wall +term-dim+ (length wall))))
          (incf y)
          ;; cores: used/reserved bar + sparkline
          (let* ((cn (or (jobsview-row-cores-now r) 0d0))
                 (res (jobsview-row-res-cores r))
                 (pct (if (> res 0) (* (/ cn res) 100) nil))
                 (head (tui-bfmt 256 "" "CPU {d:>5.2}/{d:<4.1}" cn res))
                 (spark (jobsview-row-spark r)))
            (setf x (term-screen-text s 0 y head (tui-pct-color pct) w))
            (incf x)
            (let ((sw (min 30 (floor w 4)))
                  (top (f32 (zmax res 1d0))))
              (loop for p across spark do (when p (setf top (zmax top p))))
              (dotimes (i sw)
                (let ((val (svref spark (+ (- 60 sw) i))))
                  (when val
                    (let* ((lvl (sys-clamp-usize (graph-round (f64 (* (/ val top) 8f0))) 8))
                           (sty (if (and (> res 0) (> (f64 val) (* res 1.05d0)))
                                    (term-style-fgc +term-red+)
                                    (term-style-fgc +term-cyan+))))
                      (term-screen-put s (+ x i) y (aref +tui-blocks+ lvl) sty)))))
              (incf x (+ sw 2))))
          (let ((mem (tui-bfmt 256 "" "mem {s} pk {s}/{s}"
                               (tui-human (* (or (jobsview-row-mem-now r) 0d0) 1024 1024) "")
                               (tui-human (jobsview-row-mem-peak r) "")
                               (if (> (jobsview-row-res-mem r) 0) (tui-human (jobsview-row-res-mem r) "") "-"))))
            (incf x (+ (term-screen-text s x y mem +term-plain+ (sat- w x)) 2)))
          (when (or (jobsview-row-vram r) (> (jobsview-row-vram-peak r) 0))
            (let ((g (tui-bfmt 256 "" "GPU {d:.0}% {s}" (or (jobsview-row-sm r) 0d0)
                               (tui-human (* (or (jobsview-row-vram r) 0d0) 1024 1024) ""))))
              (incf x (+ (term-screen-text s x y g (tui-pct-color (jobsview-row-sm r)) (sat- w x)) 2))))
          (let* ((cost (jobsview-view-cost-str v (jobsview-row-e-wh r)))
                 (pw (tui-bfmt 256 "" "{s} {d:.1}Wh{s}"
                               (if (jobsview-row-watts r) (tui-watts-str (jobsview-row-watts r)) "n/a")
                               (jobsview-row-e-wh r) cost))
                 (yel (term-style-fgc +term-yellow+)))
            (if (> w (+ x (length pw)))
                (term-screen-text s (- w (length pw)) y pw yel (length pw))
                (term-screen-text s x y pw yel (sat- w x))))
          (incf y)))
      ;; finished jobs: one line each
      (when (< (+ y 2) sh)
        (term-screen-repeat s 0 y #x2500 w +term-dim+)
        (term-screen-text s 2 y (tui-bfmt 64 "" " ended in 24h: {d} " (jobsview-view-n-done v)) +term-bold+ w)
        (incf y))
      (dotimes (ri (jobsview-view-n-done v))
        (let ((r (svref (jobsview-view-done v) ri)))
          (when (>= (+ y 1) sh) (return))
          (term-screen-text s 0 y (jobsview-name r) +term-plain+ name-w)
          (let* ((tm (sys-local-tm (sys-sat-i64 (jobsview-row-end r))))
                 (cost (jobsview-view-cost-str v (jobsview-row-e-wh r)))
                 (line (tui-bfmt 256 "" "{d:0>2}:{d:0>2} {s:>7} cores {d:.1}/{d:.1} p95 {d:.1}  pk {s}  {d:.1}Wh{s}"
                                 (sys-tm-hour tm) (sys-tm-min tm)
                                 (jobsview-dur (jobsview-row-wall r)) (jobsview-row-cores-avg r)
                                 (jobsview-row-res-cores r) (jobsview-row-cores-p95 r)
                                 (tui-human (jobsview-row-mem-peak r) "") (jobsview-row-e-wh r)
                                 cost))
                 (over (and (> (jobsview-row-res-cores r) 0)
                            (> (jobsview-row-cores-p95 r) (* (jobsview-row-res-cores r) 1.1d0)))))
            (term-screen-text s (1+ name-w) y line (if over (term-style-fgc +term-yellow+) +term-dim+)
                              (sat- w (1+ name-w))))
          (incf y)))
      (term-screen-text s 0 (1- sh)
                        (if (jobsview-view-macos v)
                            "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
                            "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM")
                        +term-dim+ w)
      nil)))
