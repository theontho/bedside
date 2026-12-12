;;;; tui-app.lisp: the `vitals` TUI, part 2 (port of zig/src/tui.zig): the
;;;; App, its daemon connection and frames, local sampling, keys and mouse,
;;;; the run loop with raw mode and signals, --dump and the entry point.
;;;; The drawing of the classic view is in tui-classic.lisp.

(in-package :vitals)

(defconstant +tui-max-cached+ 10)

;;; Zoom data (bucketed).
(defstruct (tui-zoom (:constructor make-tui-zoom ()))
  (n 0 :type fixnum)
  (cpu (make-array 2048 :element-type 'single-float :initial-element 0f0) :type (simple-array single-float (*)))
  (gpu (vector (make-array 2048 :element-type 'single-float :initial-element 0f0)
               (make-array 2048 :element-type 'single-float :initial-element 0f0)
               (make-array 2048 :element-type 'single-float :initial-element 0f0)
               (make-array 2048 :element-type 'single-float :initial-element 0f0))
   :type simple-vector)
  (watts (make-array 2048 :element-type 'single-float :initial-element 0f0) :type (simple-array single-float (*)))
  (ram (make-array 2048 :element-type 'single-float :initial-element 0f0) :type (simple-array single-float (*)))
  (rx (make-array 2048 :element-type 'single-float :initial-element 0f0) :type (simple-array single-float (*)))
  (tx (make-array 2048 :element-type 'single-float :initial-element 0f0) :type (simple-array single-float (*)))
  (kwh 0d0 :type double-float)
  (start 0 :type i64)
  (end 0 :type i64)
  (tier "" :type string))

;;; State of a host switched away from, restored on return within the TTL.
(defstruct tui-host-cache
  saved last-t interval-s dir info tracks h-cpu h-gpu h-watts h-ram h-rx h-tx jobs)

;;; A left-button press: a click on release if it did not move, a drag
;;; (touch scrolling) if it did.
(defstruct tui-press (x 0) (y 0) (last-y 0) (moved nil) (acc 0) (target nil))

;;; Standalone sampling (no daemon).
(defstruct tui-local reg col sample procs procs-w)

(defun tui-new-hists () (let ((v (make-array +tui-max-gpus+))) (dotimes (i +tui-max-gpus+ v) (setf (svref v i) (make-tui-hist)))))

(defstruct (tui-app (:constructor %make-tui-app))
  cfg
  (scr (make-term-screen))
  (tm (make-term-term))
  (dir (make-tui-dir))
  (info (make-tui-info))
  (local nil)
  (conn nil)
  (hosts (make-array 0 :adjustable t :fill-pointer 0))
  (host-i 0 :type fixnum)
  ;; history rings
  (h-cpu (make-tui-hist))
  (h-gpu (tui-new-hists))
  (h-watts (make-tui-hist))
  (h-ram (make-tui-hist))
  (h-rx (make-tui-hist))
  (h-tx (make-tui-hist))
  ;; zoom data (bucketed); mode: index into +tui-mode-span+
  (mode 0 :type fixnum)
  (offset 0 :type i64)                  ; seconds back from now (scrollback)
  (z (make-tui-zoom))
  (z-dirty t)
  (z-last-ns 0)
  (z-width 0)
  (last-t 0)
  (status-msg "" :type string)
  (show-jobs nil)
  ;; btop memory box: one graph per kind instead of the stacked one
  (mem-split nil)
  (jobs nil)
  (interval-s 1)
  (wake (list -1 -1))
  (frames 0)
  (bytes-out 0)
  (layout (make-tui-layout))
  (style :btop)
  (tracks (make-tui-tracks))
  ;; btop net graph: one scale for download and upload ("sync").
  (net-sync nil)
  ;; Single-column (narrow) layout this frame: compact per-core numbers.
  (narrow nil)
  (cache (make-array +tui-max-cached+ :initial-element nil))
  ;; Host whose state is loaded (nil before the first connect).
  (loaded nil)
  (cache-ttl 900)
  ;; Values for the loaded host have arrived (live frame, prefill, cache or
  ;; local sample). Until then panels say loading, never n/a or 0.
  (have-data nil)
  ;; an escape sequence cut at the end of a read
  (key-pend "" :type string)
  ;; The status line says "reconnected; waiting for data" until a live
  ;; frame arrives.
  (await-live nil)
  ;; Shown values come from the host cache, saved at this time (0: fresh).
  (cached-at 0)
  ;; A connection attempt is in progress (painted as "connecting to …").
  (connecting nil)
  (connect-ns 0)
  ;; automatic reconnection: when the daemon connection drops, goes silent
  ;; or cannot be made, retry with backoff (1 s doubling to 10 s); while the
  ;; local daemon is down, sample locally and keep retrying
  (reconnect-at-ns 0)
  (backoff-ms 0)
  (last-frame-ns 0)
  ;; The terminal is set up (connect progress can be painted).
  (tty nil)
  (slow-painted nil)
  ;; Live frame received while waiting for the prefill result; applied
  ;; after the history so it stays in time order.
  (pend-live nil)
  ;; Fleet view (f): every host at once over its own connections.
  (fleet nil)
  (show-fleet nil)
  ;; process and sensors boxes (btop view): answers and key state
  (pv nil)
  ;; `o`: the process/sensors boxes off where they are on by default
  ;; (wide, narrow, strip) and on where they are off (medium)
  (panels-flip nil)
  ;; clickable areas of the last frame
  (hits (make-tui-hits))
  ;; host view page taller than the window: first row shown, the largest
  ;; first row (0: the page fits), rows shown
  (vscroll 0)
  (vmax 0)
  (vpage 0)
  ;; the tall page is drawn here, then its visible rows are copied
  (vscr (make-term-screen))
  ;; the process box has rows on screen this frame
  (procs-on-screen nil)
  (press nil)
  ;; when a lone ESC at the end of a read was held back
  (key-pend-ns 0))

(defun tui-app-status-len (app) (length (tui-app-status-msg app)))

(defun tui-app-host (app &optional (i (tui-app-host-i app)))
  (aref (tui-app-hosts app) i))

(defvar *tui-quit-flag* nil)
(defvar *tui-wake-fd* -1)
;;; the terminal set up by run (restored by the signal and panic paths)
(defvar *tui-active-term* nil)
;;; set on SIGCONT: repaint every cell
(defvar *tui-redraw-all* nil)

;;; ------------------------------------------------------------ host cache

(defun tui-app-free-cached (app i)
  (setf (svref (tui-app-cache app) i) nil))

(defun tui-app-save-host (app)
  "Move the loaded host's state (directory, values, info, histories) into
the cache, leaving the app empty."
  (let ((i (tui-app-loaded app)))
    (unless i (return-from tui-app-save-host nil))
    (setf (tui-app-loaded app) nil)
    (when (or (>= i +tui-max-cached+) (zerop (length (tui-dir-names (tui-app-dir app)))))
      (return-from tui-app-save-host nil))
    (tui-app-free-cached app i)
    (let ((jobs (tui-app-jobs app)))
      (setf (svref (tui-app-cache app) i)
            (make-tui-host-cache
             :saved (sys-now) :last-t (tui-app-last-t app) :interval-s (tui-app-interval-s app)
             :dir (tui-app-dir app) :info (tui-app-info app) :tracks (tui-app-tracks app)
             :h-cpu (tui-hist-copy (tui-app-h-cpu app))
             :h-gpu (map 'vector #'tui-hist-copy (tui-app-h-gpu app))
             :h-watts (tui-hist-copy (tui-app-h-watts app)) :h-ram (tui-hist-copy (tui-app-h-ram app))
             :h-rx (tui-hist-copy (tui-app-h-rx app)) :h-tx (tui-hist-copy (tui-app-h-tx app))
             :jobs (jobsview-view-raw jobs)))
      (setf (jobsview-view-raw jobs) (make-octets 0))
      (setf (tui-app-dir app) (make-tui-dir)
            (tui-app-info app) (let ((n (make-tui-info))) (tui-info-set n (tui-info-text (tui-app-info app))) n)
            (tui-app-tracks app) (make-tui-tracks)))))

(defun tui-app-restore-host (app i)
  "Restore host I from the cache if it is younger than the TTL; returns when
it was saved (the start of the gap to prefill)."
  (when (>= i +tui-max-cached+) (return-from tui-app-restore-host nil))
  (let ((hc (svref (tui-app-cache app) i)))
    (unless hc (return-from tui-app-restore-host nil))
    (when (> (- (sys-now) (tui-host-cache-saved hc)) (tui-app-cache-ttl app))
      (tui-app-free-cached app i)
      (return-from tui-app-restore-host nil))
    (setf (tui-app-dir app) (tui-host-cache-dir hc)
          (tui-app-tracks app) (tui-host-cache-tracks hc)
          (tui-app-info app) (tui-host-cache-info hc)
          (tui-app-last-t app) (tui-host-cache-last-t hc)
          (tui-app-interval-s app) (tui-host-cache-interval-s hc)
          (tui-app-h-cpu app) (tui-host-cache-h-cpu hc)
          (tui-app-h-gpu app) (tui-host-cache-h-gpu hc)
          (tui-app-h-watts app) (tui-host-cache-h-watts hc)
          (tui-app-h-ram app) (tui-host-cache-h-ram hc)
          (tui-app-h-rx app) (tui-host-cache-h-rx hc)
          (tui-app-h-tx app) (tui-host-cache-h-tx hc))
    (let ((saved (tui-host-cache-saved hc))
          (jobs (tui-host-cache-jobs hc)))
      (when (and jobs (> (length jobs) 0)) (jobsview-view-restore (tui-app-jobs app) jobs saved))
      (setf (svref (tui-app-cache app) i) nil)
      saved)))

(defmacro tui-app-set-status (app fmt &rest args)
  ;; cut, not dropped: "cannot connect to …" must show for a long address
  `(setf (tui-app-status-msg ,app) (sys-fmt-cut +tui-status-max+ (zfmt ,fmt ,@args))))

;;; ------------------------------------------------------------ connection

(defun tui-app-switch-state (app)
  "Swap the shown state to host_i: save the old host's, then restore the new
one's from the cache (marked cached) or start empty (loading). Nothing of
the previous host stays on screen. Returns the restored snapshot's time."
  (tui-app-save-host app)
  (jobsview-view-reset (tui-app-jobs app))
  (panels-state-reset (tui-app-pv app))
  (let ((since (tui-app-restore-host app (tui-app-host-i app))))
    (setf (tui-app-cached-at app) (or since 0))
    (unless since
      (tui-hist-clear (tui-app-h-cpu app))
      (loop for h across (tui-app-h-gpu app) do (tui-hist-clear h))
      (tui-hist-clear (tui-app-h-watts app))
      (tui-hist-clear (tui-app-h-rx app))
      (tui-hist-clear (tui-app-h-tx app))
      (tui-hist-clear (tui-app-h-ram app))
      (tui-tracks-clear (tui-app-tracks app))
      ;; a fresh directory comes with the subscription
      (tui-dir-reset (tui-app-dir app) 0)
      (tui-info-set (tui-app-info app) "")
      (setf (tui-app-last-t app) 0))
    (setf (tui-app-loaded app) (tui-app-host-i app)
          (tui-app-z-dirty app) t
          (tui-app-have-data app) (and since t)
          (tui-app-connect-ns app) (sys-mono-ns)
          (tui-app-slow-painted app) nil
          (tui-app-status-msg app) "")
    since))

(defun tui-app-connect-host (app)
  (let ((cn (tui-app-conn app))) (when cn (proto-conn-deinit cn)))
  (setf (tui-app-conn app) nil)
  ;; a retry after a lost or failed connection (the status line says so):
  ;; keep saying it until data arrives, not a plain "loading…"
  (let* ((retry (and (> (tui-app-status-len app) 0) (tui-app-loaded app)
                     (= (tui-app-loaded app) (tui-app-host-i app))))
         (since (tui-app-switch-state app)))
    (setf (tui-app-connecting app) t)
    (tui-app-paint-now app)
    (unwind-protect
         (let* ((h (tui-app-host app))
                (fd (zcatch (proto-connect (config-host-addr h)) nil)))
           (unless fd
             (let ((wait (tui-app-schedule-reconnect app)))
               (if (zerop (tui-app-host-i app))
                   (progn
                     (zcatch (tui-app-start-local app))
                     (tui-app-set-status app "no daemon on {s}: sampling locally, retrying in {d}s"
                                         (if (>= *tui-privacy* 1) "this host" (config-host-addr h)) wait))
                   (progn
                     (if (>= *tui-privacy* 1)
                         (tui-app-set-status app "cannot connect to {s}; retrying in {d}s (r now)"
                                             (tui-app-host-name app) wait)
                         (tui-app-set-status app "cannot connect to {s} ({s}); retrying in {d}s (r now)"
                                             (config-host-name h) (config-host-addr h) wait))
                     (unless (tui-app-have-data app)
                       (tui-info-set (tui-app-info app) "")
                       (tui-dir-reset (tui-app-dir app) 0)))))
             (return-from tui-app-connect-host nil))
           (setf (tui-app-reconnect-at-ns app) 0
                 (tui-app-backoff-ms app) 0
                 (tui-app-last-frame-ns app) (sys-mono-ns))
           (tui-app-stop-local app)
           (setf (tui-app-conn app) (make-proto-conn fd))
           (let ((b (make-codec-buf)))
             (proto-end b (proto-begin b +req-info+))
             (proto-end b (proto-begin b +req-subscribe+))
             (zcatch (proto-conn-send (tui-app-conn app) (subseq (codec-buf-data b) 0 (codec-buf-len b)))))
           (setf (tui-app-status-msg app) "")
           (setf (tui-app-await-live app) retry)
           (when retry
             (tui-app-set-status app "reconnected; waiting for data from {s}…" (tui-app-host-name app)))
           (setf (tui-app-pend-live app) nil)
           (setf (tui-app-connecting app) nil)
           (tui-app-paint-now app)
           (tui-app-prefill app since)
           (when (tui-app-pend-live app)
             (zcatch (tui-app-on-live app (tui-app-pend-live app)))
             (setf (tui-app-pend-live app) nil))
           ;; deviation: frames the prefill reads already sit in the buffer,
           ;; where a poll on the socket would not see them; Zig leaves them
           ;; until the next bytes arrive (it races the daemon and usually
           ;; wins), which can show "waiting for data" until then
           (tui-app-drain-frames app))
      (setf (tui-app-connecting app) nil))))

(defun tui-app-schedule-reconnect (app)
  "Arm the next reconnection attempt; returns the wait in seconds."
  (setf (tui-app-backoff-ms app)
        (if (zerop (tui-app-backoff-ms app)) 1000 (min (* 2 (tui-app-backoff-ms app)) 10000)))
  (setf (tui-app-reconnect-at-ns app) (+ (sys-mono-ns) (* (tui-app-backoff-ms app) 1000000)))
  (floor (tui-app-backoff-ms app) 1000))

(defun tui-app-conn-lost (app why)
  (let ((cn (tui-app-conn app))) (when cn (proto-conn-deinit cn)))
  (setf (tui-app-conn app) nil)
  (let ((wait (tui-app-schedule-reconnect app)))
    (tui-app-set-status app "daemon connection {s}; reconnecting in {d}s (r now)" why wait)))

(defun tui-app-start-local (app)
  (when (tui-app-local app) (return-from tui-app-start-local nil))
  (let* ((cfg (tui-app-cfg app))
         (reg (make-series-registry))
         (col (collect-collector-init reg))
         (l (make-tui-local :reg reg :col col :sample (make-series-sample)
                            :procs (procs-scanner-init) :procs-w (make-procs-power-mean))))
    (setf (tui-app-local app) l)
    (setf (tui-app-interval-s app) (config-config-interval cfg))
    (let ((ib (make-codec-buf)))
      (codec-buf-bytes ib (zfmt "host={s}\nsource=local\n" (sys-hostname)))
      (series-sample-reset (tui-local-sample l) (series-registry-count reg) (sys-now))
      (collect-collector-sample col (tui-local-sample l))
      (collect-collector-info col ib)
      (codec-buf-bytes ib (zfmt "procs={s}\n" (procs-scanner-keys-text (tui-local-procs l))))
      (let ((p (config-config-price-per-kwh cfg)))
        (when p (codec-buf-bytes ib (zfmt "price_per_kwh={d}\ncurrency={s}\n" p (config-config-currency cfg)))))
      (codec-buf-bytes ib (zfmt "baseline_watts={d}\npsu_efficiency={d}\n"
                                (config-config-baseline-watts cfg) (config-config-psu-efficiency cfg)))
      (tui-info-set-octets (tui-app-info app) (subseq (codec-buf-data ib) 0 (codec-buf-len ib))))))

(defun tui-app-stop-local (app)
  (let ((l (tui-app-local app)))
    (when l
      (zcatch (collect-collector-deinit (tui-local-col l)))
      (zcatch (procs-scanner-deinit (tui-local-procs l)))
      (setf (tui-app-local app) nil))))

(defun tui-app-local-sample (app)
  (let ((l (tui-app-local app)))
    (unless l (return-from tui-app-local-sample nil))
    (let ((reg (tui-local-reg l)) (smp (tui-local-sample l)) (dir (tui-app-dir app)))
      (series-sample-reset smp (series-registry-count reg) (sys-now))
      (unless (zcatch (progn (collect-collector-sample (tui-local-col l) smp) t) nil)
        (return-from tui-app-local-sample nil))
      (when (/= (length (tui-dir-names dir)) (series-registry-count reg))
        (tui-dir-reset dir (series-registry-count reg))
        (loop for s across (series-registry-list reg) for i from 0
              do (tui-dir-set dir i (series-series-name s) (series-series-scale s)))
        (tui-tracks-sync (tui-app-tracks app) (tui-dir-names dir)))
      (let ((vals (series-sample-vals smp)) (dv (tui-dir-vals dir)))
        (dotimes (i (min (length vals) (length dv))) (setf (aref dv i) (aref vals i))))
      (setf (tui-app-have-data app) t
            (tui-app-last-t app) (series-sample-time smp))
      (tui-app-push-hist app)
      (tui-app-local-panels app))))

(defun tui-app-local-panels (app)
  "Standalone mode: the process and sensors boxes from in-process readers."
  (let ((l (tui-app-local app)) (pv (tui-app-pv app)))
    (unless l (return-from tui-app-local-panels nil))
    (unless (or (panels-state-want-procs pv) (panels-state-want-sensors pv)) (return-from tui-app-local-panels nil))
    (let ((cpu-w (or (tui-dir-get (tui-app-dir app) "p.pkg") (tui-dir-get (tui-app-dir app) "p.apu.cpu"))))
      (when (panels-state-want-procs pv) (procs-power-mean-add (tui-local-procs-w l) cpu-w))
      (panels-state-local-refresh pv (tui-local-procs l) (tui-local-procs-w l) (tui-local-col l)
                                  (tui-local-sample l) cpu-w))))

(defun tui-app-box-opts (app has-power)
  "Which boxes the btop layout has for this host."
  (make-btop-opts :has-power has-power :procs (panels-supports-procs (tui-app-info app))
                  :sensors (panels-supports-sensors (tui-app-info app)) :flip (tui-app-panels-flip app)))

(defun tui-bucket-look (f i)
  "A lookup of bucket I of result frame F (avg / scale; nil when empty)."
  (lambda (name)
    (let ((s (proto-rframe-find f name)))
      (when s
        (unless (zerop (proto-bucket-n s i))
          (/ (f64 (proto-bucket-avg s i)) (f64 (proto-rseries-scale s))))))))

(defun tui-app-prefill (app since)
  "Fill the live rings from the daemon's recent raw history: the whole ring,
or only the gap since SINCE for a host restored from the cache, then seed
values still missing from the newest bucket so bars show numbers at once."
  (let ((cn (tui-app-conn app)))
    (unless cn (return-from tui-app-prefill nil))
    (let ((info (zcatch (tui-app-await-frame app +resp-info+ 3000) nil)))
      (unless info (return-from tui-app-prefill nil))
      (tui-info-set-octets (tui-app-info app) info))
    (setf (tui-app-interval-s app) (sys-clamp-usize (or (tui-info-num (tui-app-info app) "interval") 1d0) 3600))
    (when (zerop (tui-app-interval-s app)) (setf (tui-app-interval-s app) 1))
    (when (zerop (length (tui-dir-names (tui-app-dir app))))
      (let ((dir (zcatch (tui-app-await-frame app +resp-directory+ 3000) nil)))
        (unless dir (return-from tui-app-prefill nil))
        (unless (zcatch (progn (tui-app-on-directory app dir) t) nil) (return-from tui-app-prefill nil))))
    (let* ((names (tui-app-graph-names app))
           (now (sys-now))
           (iv (tui-app-interval-s app))
           (start (- now (* +tui-hist+ iv))))
      (when since
        (when (< (- now since) iv) (return-from tui-app-prefill nil))
        (setf start (max start since)))
      (let ((b (make-codec-buf)))
        (unless (zcatch (progn (proto-encode-query b start now iv names) t) nil)
          (return-from tui-app-prefill nil))
        (unless (zcatch (progn (proto-conn-send cn (subseq (codec-buf-data b) 0 (codec-buf-len b))) t) nil)
          (return-from tui-app-prefill nil)))
      (let* ((payload (or (zcatch (tui-app-await-frame app +resp-result+ 5000) nil)
                          (return-from tui-app-prefill nil)))
             (f (or (zcatch (proto-decode-result payload) nil) (return-from tui-app-prefill nil)))
             (nb (proto-rframe-nb f)))
        (dotimes (i nb)
          (let* ((look (tui-bucket-look f i))
                 (d (tui-app-derive app look)))
            (tui-app-push-derived app d)
            (tui-tracks-push (tui-app-tracks app) look)))
        (let ((dir (tui-app-dir app)))
          (loop for name across (tui-dir-names dir) for di from 0
                do (when (= (aref (tui-dir-vals dir) di) +missing+)
                     (let ((sr (proto-rframe-find f name)))
                       (when sr
                         (loop for k from (1- nb) downto 0
                               do (unless (zerop (proto-bucket-n sr k))
                                    (let ((v (/ (f64 (proto-bucket-avg sr k)) (f64 (proto-rseries-scale sr)))))
                                      (setf (aref (tui-dir-vals dir) di)
                                            (sys-sat-i64 (zround (* v (f64 (aref (tui-dir-scales dir) di))))))
                                      (setf (tui-app-have-data app) t)
                                      (return)))))))))))))

(defun tui-conn-payload (cn ps pe) (subseq (proto-conn-in cn) ps pe))

(defun tui-app-await-frame (app want timeout-ms)
  "Wait for one frame of type WANT and return a copy of its payload.
Directory, info and jobs frames received meanwhile are applied; live
samples are kept for later so history pushed afterwards stays in order."
  (let ((cn (or (tui-app-conn app) (zfail "Closed"))))
    (loop
      (loop
        (multiple-value-bind (ty ps pe) (proto-conn-poll cn)
          (unless ty (return))
          (let ((p (tui-conn-payload cn ps pe)))
            (when (= ty want) (return-from tui-app-await-frame p))
            (cond ((= ty +resp-directory+) (zcatch (tui-app-on-directory app p)))
                  ((= ty +resp-info+) (tui-info-set-octets (tui-app-info app) p))
                  ((= ty +resp-jobs+) (jobsview-view-on-jobs (tui-app-jobs app) p))
                  ((= ty +resp-live+) (setf (tui-app-pend-live app) p))
                  ((= ty +resp-err+) (zfail "ServerError"))))))
      (unless (proto-conn-fill cn timeout-ms) (zfail "Closed")))))

(defun tui-app-drain-frames (app)
  "Process every buffered frame from the daemon (directory, live, results)."
  (let ((cn (tui-app-conn app)))
    (unless cn (return-from tui-app-drain-frames nil))
    (loop
      (multiple-value-bind (ty ps pe) (zcatch (proto-conn-poll cn) nil)
        (unless ty (return))
        (let ((p (tui-conn-payload cn ps pe)))
          (cond ((= ty +resp-directory+) (zcatch (tui-app-on-directory app p)))
                ((= ty +resp-live+) (zcatch (tui-app-on-live app p)))
                ((= ty +resp-info+) (tui-info-set-octets (tui-app-info app) p))
                ((= ty +resp-jobs+) (jobsview-view-on-jobs (tui-app-jobs app) p))
                ((= ty +resp-result+) (tui-app-on-result app p))
                ((= ty +resp-procs+) (panels-state-on-procs (tui-app-pv app) p))
                ((= ty +resp-sensors+) (panels-state-on-sensors (tui-app-pv app) p))))))))

(defun tui-app-on-directory (app p)
  (let ((r (make-codec-reader p))
        (dir (tui-app-dir app)))
    (codec-reader-int r 4)
    (let ((n (codec-reader-int r 2)))
      ;; the same directory again (resubscribe, restored host): keep values
      (when (and (= n (length (tui-dir-names dir))) (> n 0))
        (let ((r2 (copy-codec-reader r)))
          (when (block same
                  (dotimes (i n t)
                    (let* ((name (zcatch (proto-read-str16 r2) (return-from same nil)))
                           (scale (zcatch (codec-reader-int r2 4) (return-from same nil))))
                      (unless (and (string= name (svref (tui-dir-names dir) i))
                                   (= (if (zerop scale) 1 scale) (aref (tui-dir-scales dir) i)))
                        (return-from same nil)))))
            (return-from tui-app-on-directory (tui-tracks-sync (tui-app-tracks app) (tui-dir-names dir))))))
      (tui-dir-reset dir n)
      (dotimes (i n)
        (let ((ok nil))
          (unwind-protect
               (let* ((name (proto-read-str16 r))
                      (scale (codec-reader-int r 4)))
                 (tui-dir-set dir i name scale)
                 (setf ok t))
            (unless ok (tui-dir-keep dir i)))))
      (tui-tracks-sync (tui-app-tracks app) (tui-dir-names dir)))))

(defun tui-app-on-live (app p)
  (let* ((r (make-codec-reader p))
         (tm (codec-reader-int r 8 t))
         (n (codec-reader-int r 2))
         (vals (tui-dir-vals (tui-app-dir app))))
    (dotimes (i n)
      (let ((v (codec-reader-int r 4 t)))
        (when (< i (length vals))
          (setf (aref vals i) (if (= v +proto-none+) +missing+ v)))))
    (setf (tui-app-last-t app) tm
          (tui-app-have-data app) t
          (tui-app-cached-at app) 0)
    (when (tui-app-await-live app)
      (setf (tui-app-await-live app) nil
            (tui-app-status-msg app) ""))
    (tui-app-push-hist app)))

(defun tui-app-push-hist (app)
  (let ((d (tui-app-derive app (tui-app-dir app))))
    (tui-app-push-derived app d)
    (tui-tracks-push (tui-app-tracks app) (tui-app-dir app))))

(defun tui-app-push-derived (app d)
  (tui-hist-push (tui-app-h-cpu app) (tui-derived-cpu d))
  (dotimes (i +tui-max-gpus+) (tui-hist-push (svref (tui-app-h-gpu app) i) (svref (tui-derived-gpu d) i)))
  (tui-hist-push (tui-app-h-watts app) (tui-derived-watts d))
  (tui-hist-push (tui-app-h-ram app) (tui-derived-ram d))
  (tui-hist-push (tui-app-h-rx app) (tui-derived-rx d))
  (tui-hist-push (tui-app-h-tx app) (tui-derived-tx d)))

;;; ------------------------------------------------------------ derivations

(defun tui-app-gpus (app &optional (max +tui-max-gpus+))
  (tui-app-gpus-of (tui-app-info app) max))

(defun tui-app-gpus-of (info &optional (max +tui-max-gpus+))
  "The GPUs an info text names (gpu.PREFIX=name lines), at most MAX: a list
of tui-gpu-desc."
  (let ((out '()) (n 0))
    (dolist (line (tui-info-lines info) (nreverse out))
      (when (starts-with line "gpu.")
        (let ((eq (position #\= line)))
          (when eq
            (when (= n max) (return (nreverse out)))
            (when (> eq 4) ; "gpu.=x": no prefix
              (let ((pre (subseq line 4 eq)))
                (push (make-tui-gpu-desc :prefix (subseq pre 0 (min (length pre) 8))
                                         :kind (case (char pre 0) (#\g :nvidia) (#\a :amd) (t :apple))
                                         :name (subseq line (1+ eq)))
                      out)
                (incf n)))))))))

(defun tui-app-iface-kind (app name)
  (if (> (+ 3 (length name)) 64)
      ""
      (or (tui-info-get (tui-app-info app) (bstr-concat "if." name)) "")))

(defun tui-app-graph-names (app)
  "Names of the underlying series needed for graphs (for history queries)."
  (let ((buf (make-array 0 :adjustable t :fill-pointer 0)) (cap 512))
    (dolist (f '("cpu" "mem.used" "mem.total" "p.pkg" "p.core" "p.apu" "p.apu.cpu" "p.apu.soc" "p.apu.gfx"
                 "p.sys" "p.cpu" "p.gpu" "p.ane" "p.dram" "p.display" "p.wall"))
      (vector-push-extend f buf))
    (loop for name across (tui-dir-names (tui-app-dir app))
          do (when (>= (1+ (length buf)) cap) (return))
             (let* ((len (length name))
                    (is-gpu (and (> len 2) (member (char name 0) '(#\g #\a #\m)) (ascii-digit-p (char name 1))
                                 (or (ends-with name ".u") (ends-with name ".pw"))))
                    (is-net (and (starts-with name "n.") (or (ends-with name ".rx") (ends-with name ".tx")))))
               (when (or is-gpu is-net) (vector-push-extend name buf))))
    (loop for name across (tui-tracks-names (tui-app-tracks app))
          do (when (>= (length buf) cap) (return))
             (vector-push-extend name buf))
    (coerce buf 'list)))

(defun tui-app-derive (app look)
  "Compute Derived from a lookup (current values or one history bucket)."
  (let ((d (make-tui-derived :cpu (tui-look-get look "cpu"))))
    (let ((u (tui-look-get look "mem.used")) (tt (tui-look-get look "mem.total")))
      (when (and u tt (> tt 0)) (setf (tui-derived-ram d) (/ (* 100 u) tt))))
    (loop for g in (tui-app-gpus app) for i from 0
          do (setf (svref (tui-derived-gpu d) i)
                   (tui-look-get look (bstr-concat (tui-gpu-desc-prefix g) ".u"))))
    (setf (tui-derived-watts d) (tui-power-total (tui-app-power app look)))
    (let ((rx 0d0) (tx 0d0) (any nil))
      (loop for name across (tui-dir-names (tui-app-dir app))
            do (when (starts-with name "n.")
                 (let ((is-rx (ends-with name ".rx")))
                   (when (and (or is-rx (ends-with name ".tx")) (>= (length name) 5))
                     (let ((kind (tui-app-iface-kind app (subseq name 2 (- (length name) 3)))))
                       (when (or (string= kind "ether") (string= kind "wifi"))
                         (let ((v (tui-look-get look name)))
                           (when v
                             (setf any t)
                             (if is-rx (incf rx (* v 1024)) (incf tx (* v 1024)))))))))))
      (when any (setf (tui-derived-rx d) rx (tui-derived-tx d) tx)))
    d))

(defun tui-app-power (app look) (tui-app-power-of (tui-app-info app) look))

(defun tui-app-power-of (info look)
  "Power breakdown from a host's info and a value lookup (the fleet view
keeps one Info and Dir per host)."
  (let ((p (make-tui-power)))
    (flet ((lk (n) (tui-look-get look n)))
      (let ((sysw (lk "p.sys")))
        (when sysw
          ;; macOS: whole-machine from the battery controller
          (tui-power-add p "CPU" (lk "p.cpu") nil)
          (tui-power-add p "GPU" (lk "p.gpu") nil)
          (let ((a (lk "p.ane"))) (when (and a (> a 0.05d0)) (tui-power-add p "ANE" a nil)))
          (let ((a (lk "p.dram"))) (when a (tui-power-add p "DRAM" a nil)))
          (let ((a (lk "p.display"))) (when (and a (> a 0.05d0)) (tui-power-add p "Display" a nil)))
          (let ((known 0d0))
            (dolist (pt (tui-power-part-list p)) (incf known (or (tui-power-part-w pt) 0d0)))
            (when (> (- sysw known) 0.05d0) (tui-power-add p "Other" (- sysw known) nil)))
          (setf (tui-power-total p) sysw (tui-power-label p) "whole Mac")
          (return-from tui-app-power-of p)))
      (let ((apu (lk "p.apu")))
        (when apu
          (let ((gfx (lk "p.apu.gfx")))
            (tui-power-add p "CPU" (lk "p.apu.cpu") nil)
            (if gfx
                (progn (tui-power-add p "GPU" gfx nil)
                       (tui-power-add p "SoC" (lk "p.apu.soc") nil))
                (tui-power-add p "GPU+SoC" (lk "p.apu.soc") nil)))
          (setf (tui-power-total p) apu (tui-power-label p) "chip")
          (return-from tui-app-power-of p)))
      (let ((cpuw (lk "p.cpu")))
        (when cpuw
          (tui-power-add p "CPU" cpuw nil)
          (tui-power-add p "GPU" (lk "p.gpu") nil)
          (setf (tui-power-total p) (+ cpuw (or (lk "p.gpu") 0d0) (or (lk "p.ane") 0d0))
                (tui-power-label p) "chip")
          (return-from tui-app-power-of p)))
      (let ((pkg (lk "p.pkg")) (gsum 0d0) (ng 0))
        (tui-power-add p "CPU" pkg nil)
        (dolist (g (tui-app-gpus-of info))
          (let ((pre (tui-gpu-desc-prefix g)))
            (let ((w (lk (bstr-concat pre ".pw")))
                  (lim (lk (bstr-concat pre ".pl"))))
              (tui-power-add p "GPU" w lim)
              (when w (incf gsum w) (incf ng)))))
        (cond ((and pkg (> ng 0))
               (setf (tui-power-total p) (+ pkg gsum) (tui-power-label p) "CPU+GPU"))
              ((> ng 0)
               (setf (tui-power-total p) gsum (tui-power-label p) "GPU only"
                     (tui-power-note p) (or (tui-info-get info "note.rapl")
                                            "CPU power: RAPL is root-only (install vitals-rapl)")))
              (pkg (setf (tui-power-total p) pkg (tui-power-label p) "CPU")))
        p))))

;;; ------------------------------------------------------------ zoom queries

(defun tui-app-refresh-zoom (app width)
  (setf (tui-app-z-dirty app) nil
        (tui-app-z-last-ns app) (sys-mono-ns)
        (tui-app-z-width app) width)
  (let ((cn (tui-app-conn app)))
    (unless cn
      (setf (tui-zoom-n (tui-app-z app)) 0)
      (tui-app-set-status app "history needs the daemon (vitals daemon)")
      (return-from tui-app-refresh-zoom nil))
    (let* ((span (svref +tui-mode-span+ (tui-app-mode app)))
           (end (- (sys-now) (tui-app-offset app)))
           (start (- end span))
           ;; braille graphs show two samples per cell
           (want (if (eq (tui-app-style app) :btop) (* 2 (term-screen-w (tui-app-scr app))) width))
           (nb (max (min want 2048) 8))
           (step (max (floor span nb) 1))
           (names (tui-app-graph-names app))
           (b (make-codec-buf)))
      (when (zcatch (progn (proto-encode-query b start end step names) t) nil)
        (zcatch (proto-conn-send cn (subseq (codec-buf-data b) 0 (codec-buf-len b))))))))

(defun tui-app-on-result (app payload)
  (let ((f (zcatch (proto-decode-result payload) nil))
        (z (tui-app-z app)))
    (unless f (return-from tui-app-on-result nil))
    (let ((n (min (proto-rframe-nb f) 2048)) (kwh 0d0) (nan +nan32+))
      (setf (tui-zoom-n z) n
            (tui-zoom-start z) (proto-rframe-start f)
            (tui-zoom-end z) (i64+sat (proto-rframe-start f) (i64*sat (proto-rframe-nb f) (proto-rframe-step f)))
            (tui-zoom-tier z) (let ((tr (proto-rframe-tier f))) (subseq tr 0 (min (length tr) 8))))
      (flet ((f32o (x) (if x (f32 x) nan)))
        (dotimes (i n)
          (let ((d (tui-app-derive app (tui-bucket-look f i))))
            (setf (aref (tui-zoom-cpu z) i) (f32o (tui-derived-cpu d)))
            (dotimes (g +tui-max-gpus+)
              (setf (aref (svref (tui-zoom-gpu z) g) i) (f32o (svref (tui-derived-gpu d) g))))
            (setf (aref (tui-zoom-watts z) i) (f32o (tui-derived-watts d))
                  (aref (tui-zoom-rx z) i) (f32o (tui-derived-rx d))
                  (aref (tui-zoom-tx z) i) (f32o (tui-derived-tx d))
                  (aref (tui-zoom-ram z) i) (f32o (tui-derived-ram d)))
            (let ((w (tui-derived-watts d)))
              (when w (incf kwh (/ (* w (f64 (proto-rframe-step f))) 3.6d6)))))))
      (setf (tui-zoom-kwh z) kwh)
      (let ((tr (tui-app-tracks app)))
        (loop for name across (tui-tracks-names tr) for k from 0
              do (setf (aref (tui-tracks-z tr) k) (make-array 0 :element-type 'single-float))
                 (let ((sr (proto-rframe-find f name)))
                   (when sr
                     (let ((out (make-array n :element-type 'single-float))
                           (scale (if (zerop (proto-rseries-scale sr)) 1 (proto-rseries-scale sr))))
                       (dotimes (i n)
                         (setf (aref out i)
                               (if (zerop (proto-bucket-n sr i))
                                   nan
                                   (f32 (/ (f64 (proto-bucket-avg sr i)) (f64 scale))))))
                       (setf (aref (tui-tracks-z tr) k) out)))))))))

;;; ------------------------------------------------------------ main loop

(defun tui-app-paint-now (app)
  "Draw and flush now (connect progress, before the event loop runs)."
  (unless (tui-app-tty app) (return-from tui-app-paint-now nil))
  (multiple-value-bind (cw ch) (term-term-size (tui-app-tm app))
    (let ((s (tui-app-scr app)))
      (unless (and (= cw (term-screen-w s)) (= ch (term-screen-h s))) (term-screen-resize s cw ch))))
  (tui-app-draw app)
  (incf (tui-app-bytes-out app) (term-screen-flush (tui-app-scr app) (term-term-fd-out (tui-app-tm app)))))

(defun tui-app-loading-msg (app)
  "What panels show while the loaded host has no data yet, or nil."
  (when (or (tui-app-have-data app) (tui-app-local app)) (return-from tui-app-loading-msg nil))
  (let ((host (tui-masked 1 "host " (1+ (tui-app-host-i app)) (config-host-name (tui-app-host app)) 24)))
    (cond ((tui-app-connecting app) (tui-bfmt 96 "connecting…" "connecting to {s}…" host))
          ((null (tui-app-conn app)) nil) ; failed: the status line explains
          ((> (sat- (sys-mono-ns) (tui-app-connect-ns app)) (* 10 1000000000))
           (tui-bfmt 96 "still waiting…" "still waiting for data from {s}…" host))
          (t "loading…"))))

(defun tui-app-graph-width (app)
  (let ((cols (term-screen-w (tui-app-scr app))))
    (if (< cols 84) (min cols 72) (floor (- cols 3) 2))))

(defun tui-wake ()
  (when (>= *tui-wake-fd* 0)
    (ignore-errors (sys-write-some *tui-wake-fd* (make-octets 1) 0 1))))

(defun tui-retake ()
  (let ((tm *tui-active-term*))
    (when (and tm (not (term-term-active tm)))
      (term-term-enter-tty tm (sys-isatty (term-term-fd-out tm)))))
  (setf *tui-redraw-all* t)
  (tui-wake))

(defun tui-on-tstp (sig info ctx)
  "^Z: give the terminal back (mouse reporting off, main screen, the saved
mode), then stop as the default action would; SIGCONT takes it again."
  (declare (ignore sig info ctx))
  (let ((tm *tui-active-term*)) (when tm (term-term-leave tm)))
  #-win32
  (progn
    (sb-sys:enable-interrupt sb-unix:sigtstp :default)
    (sb-unix:unix-kill (sb-unix:unix-getpid) sb-unix:sigtstp)))

(defun tui-on-cont (sig info ctx)
  "fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
terminal again if it was given back."
  (declare (ignore sig info ctx))
  #-win32 (sb-sys:enable-interrupt sb-unix:sigtstp #'tui-on-tstp)
  (tui-retake))

(defun tui-install-signals ()
  #-win32
  (progn
    (sb-sys:enable-interrupt sb-unix:sigwinch (lambda (sig info ctx) (declare (ignore sig info ctx)) (tui-wake)))
    (dolist (sg (list sb-unix:sigterm sb-unix:sigint sb-unix:sighup sb-unix:sigquit))
      (sb-sys:enable-interrupt sg (lambda (sig info ctx) (declare (ignore sig info ctx))
                                    (setf *tui-quit-flag* t) (tui-wake))))
    (sb-sys:enable-interrupt sb-unix:sigtstp #'tui-on-tstp)
    (sb-sys:enable-interrupt sb-unix:sigcont #'tui-on-cont))
  #+win32 nil)

(defun tui-emergency-restore ()
  "Leave the TUI's terminal modes (mouse reporting first) from a signal or
panic path; nothing when the TUI is not running."
  (let ((tm *tui-active-term*)) (when tm (term-term-leave tm))))

(defun tui-app-run (app)
  (let ((tm (tui-app-tm app)))
    (term-term-enter tm)
    (setf (tui-app-tty app) t
          *tui-active-term* tm)
    (unwind-protect
         (tui-app-run-loop app)
      (setf *tui-active-term* nil)
      (term-term-leave tm))))

(defun tui-app-run-loop (app)
  (let ((w (net-pipe)))
    (when w
      (setf (tui-app-wake app) w
            *tui-wake-fd* (second w))
      (net-set-nonblock (second w) t)))
  (tui-install-signals)
  (tui-app-connect-host app)
  (let ((next-local-ns (+ (sys-mono-ns) (* 300 1000000)))
        (dirty t)
        (last-age-s 0)
        (kb (make-octets +tui-read-max+))
        (wb (make-octets 64))
        (s (tui-app-scr app)))
    (loop until *tui-quit-flag*
          do (block iter
               (multiple-value-bind (cw ch) (term-term-size (tui-app-tm app))
                 (unless (and (= cw (term-screen-w s)) (= ch (term-screen-h s)))
                   (term-screen-resize s cw ch)
                   (setf dirty t)
                   (unless (= (tui-app-mode app) 0) (setf (tui-app-z-dirty app) t))))
               (when (and (/= (tui-app-mode app) 0)
                          (or (tui-app-z-dirty app) (> (- (sys-mono-ns) (tui-app-z-last-ns app)) (* 30 1000000000))))
                 (tui-app-refresh-zoom app (tui-app-graph-width app)))
               (when (and (not (tui-app-have-data app)) (tui-app-conn app) (not (tui-app-slow-painted app))
                          (> (sat- (sys-mono-ns) (tui-app-connect-ns app)) (* 10 1000000000)))
                 (setf (tui-app-slow-painted app) t dirty t)) ; "still waiting for data from …"
               (when (and (or (/= (tui-app-cached-at app) 0) (/= (jobsview-view-cached-at (tui-app-jobs app)) 0)
                              (tui-app-show-fleet app))
                          (/= (sys-now) last-age-s))
                 (setf last-age-s (sys-now) dirty t)) ; the "cached Ns ago" label ticks
               (when *tui-redraw-all*
                 ;; back from ^Z: the terminal was in another state meanwhile
                 (setf *tui-redraw-all* nil (term-screen-full s) t dirty t))
               (when dirty
                 (tui-app-draw app)
                 (incf (tui-app-bytes-out app) (term-screen-flush s (term-term-fd-out (tui-app-tm app))))
                 (incf (tui-app-frames app))
                 (setf dirty nil))
               ;; ask for what the frame just drawn shows before waiting
               (when (and (tui-app-show-jobs app) (tui-app-conn app))
                 (jobsview-view-maybe-request (tui-app-jobs app) (tui-app-conn app)))
               (when (and (not (tui-app-show-jobs app)) (not (tui-app-show-fleet app)) (tui-app-conn app))
                 (panels-state-maybe-request (tui-app-pv app) (tui-app-conn app) (tui-app-info app)
                                             (tui-app-interval-s app)))
               ;; stdin, wake pipe, the main connection (fd -1 when there is
               ;; none: poll skips it), then the fleet view's connections
               (let* ((ffds (and (tui-app-fleet app) (fleet-fleet-fds (tui-app-fleet app))))
                      (fds (concatenate 'vector
                                        (list 0 (first (tui-app-wake app))
                                              (let ((cn (tui-app-conn app))) (if cn (proto-conn-fd cn) -1)))
                                        (mapcar #'car ffds)))
                      (evs (concatenate 'vector (list +pollin+ +pollin+ +pollin+) (mapcar #'cdr ffds)))
                      (timeout 1000))
                 (when (tui-app-fleet app) (setf timeout (min timeout (fleet-fleet-timeout-ms (tui-app-fleet app)))))
                 (when (tui-app-local app)
                   (let ((now (sys-mono-ns)))
                     (setf timeout (if (> next-local-ns now) (1+ (floor (- next-local-ns now) 1000000)) 0))))
                 (when (/= (tui-app-reconnect-at-ns app) 0)
                   (let* ((now (sys-mono-ns))
                          (until (if (> (tui-app-reconnect-at-ns app) now)
                                     (1+ (floor (- (tui-app-reconnect-at-ns app) now) 1000000)) 0)))
                     (setf timeout (min timeout until))))
                 (multiple-value-bind (pr rev) (net-poll fds evs timeout)
                   (declare (ignore pr))
                   ;; the terminal went away (hangup, closed or invalid fd):
                   ;; leave instead of spinning on a poll that returns at once
                   (when (and (logtest (aref rev 0) (logior +pollhup+ +pollerr+ +pollnval+))
                              (not (logtest (aref rev 0) +pollin+)))
                     (return))
                   (when (logtest (aref rev 0) +pollin+)
                     (let ((n (handler-case (sys-read 0 kb) (zig-error () -1))))
                       (when (<= n 0) (return))
                       (when (tui-app-on-keys app (octets->bstr kb 0 n)) (setf dirty t))))
                   (when (logtest (aref rev 1) +pollin+)
                     (ignore-errors (sys-read (first (tui-app-wake app)) wb))
                     (setf dirty t))
                   (let ((f (tui-app-fleet app)))
                     (when f
                       (when (and (fleet-fleet-handle f (subseq rev 3)) (tui-app-show-fleet app)) (setf dirty t))
                       (when (and (fleet-fleet-tick f) (tui-app-show-fleet app)) (setf dirty t))))
                   (when (and (tui-app-conn app) (proto-conn-broken (tui-app-conn app)))
                     (tui-app-conn-lost app "closed")
                     (setf dirty t))
                   (when (and (tui-app-conn app) (logtest (aref rev 2) (logior +pollin+ +pollhup+)))
                     (let ((cn (tui-app-conn app)))
                       ;; timeout/interrupt: nothing new yet, the liveness check decides
                       (handler-case
                           (if (proto-conn-fill cn 0)
                               (progn (setf (tui-app-last-frame-ns app) (sys-mono-ns))
                                      (tui-app-drain-frames app))
                               (tui-app-conn-lost app "closed"))
                         (zig-error () nil)))
                     (setf dirty t))))
               ;; a connection that silently died (network change, sleep)
               ;; sends nothing: give up after 3 intervals or 10 s
               (when (tui-app-conn app)
                 (let ((quiet (max (* 3 (tui-app-interval-s app) 1000000000) (* 10 1000000000))))
                   (when (> (sat- (sys-mono-ns) (tui-app-last-frame-ns app)) quiet)
                     (tui-app-conn-lost app "went silent")
                     (setf dirty t))))
               (when (and (/= (tui-app-reconnect-at-ns app) 0) (>= (sys-mono-ns) (tui-app-reconnect-at-ns app)))
                 (setf (tui-app-reconnect-at-ns app) 0)
                 (tui-app-connect-host app)
                 (setf dirty t))
               (when (and (tui-app-local app) (>= (sys-mono-ns) next-local-ns))
                 (tui-app-local-sample app)
                 (setf next-local-ns (+ (sys-mono-ns) (* (tui-app-interval-s app) 1000000000)))
                 (setf dirty t))))))

;;; ------------------------------------------------------------ keys

(defun tui-app-on-keys (app keys-in)
  "Returns true when the screen needs a redraw. KEYS-IN is a byte string."
  (let ((keys keys-in))
    ;; a lone ESC held from a read long ago was typed: drop it, so the next
    ;; key is not read as alt+key
    (when (and (= (length (tui-app-key-pend app)) 1)
               (> (sat- (sys-mono-ns) (tui-app-key-pend-ns app)) +tui-esc-join-ns+))
      (setf (tui-app-key-pend app) ""))
    (when (> (length (tui-app-key-pend app)) 0)
      (let* ((pend (tui-app-key-pend app))
             (n (min (length keys-in) (- (+ +tui-key-pend-max+ +tui-read-max+) (length pend)))))
        (setf keys (bstr-concat pend (subseq keys-in 0 n)))
        (setf (tui-app-key-pend app) "")))
    (let ((i 0) (changed nil) (len (length keys)))
      (loop while (< i len)
            do (block one
                 ;; a read that ends in ESC may have cut a sequence (a burst
                 ;; of wheel reports): keep the ESC for the next read
                 (when (and (= (char-code (char keys i)) 27) (= (1+ i) len))
                   (setf (tui-app-key-pend app) (string (code-char 27))
                         (tui-app-key-pend-ns app) (sys-mono-ns))
                   (return))
                 (multiple-value-bind (kind data klen) (tui-parse-key keys i len)
                   (case kind
                     (:mouse (incf i klen)
                      (when (tui-app-on-mouse app data) (setf changed t))
                      (return-from one))
                     (:incomplete
                      ;; wait for the rest (terminals write a sequence at
                      ;; once, so this is a read boundary, not a typed ESC)
                      (when (<= klen +tui-key-pend-max+)
                        (setf (tui-app-key-pend app) (subseq keys i (+ i klen))))
                      (return))
                     (:ignored (incf i klen) (return-from one))
                     ((:csi :ss3) (incf i klen)
                      (when (tui-app-on-sequence app kind data) (setf changed t))
                      (return-from one)))
                   (incf i klen)
                   (when (tui-app-on-key app data) (setf changed t)))))
      changed)))

(defun tui-app-on-key (app k)
  "One plain key byte; true when something changed."
  (let ((pv (tui-app-pv app)))
    ;; process box sort keys (only those the host offers, only while shown)
    (when (and (panels-state-want-procs pv) (not (tui-app-show-jobs app)) (not (tui-app-show-fleet app))
               (panels-state-on-key pv k (tui-app-info app)))
      (return-from tui-app-on-key t))
    (case (code-char k)
      ((#\q #\Q #.(code-char 3)) (setf *tui-quit-flag* t))
      (#\Tab (tui-app-next-host app))
      ;; + zooms in (shorter span), - zooms out (longer span)
      ((#\+ #\= #\z) (tui-app-zoom app -1))
      ((#\- #\_ #\Z) (tui-app-zoom app 1))
      (#\h (tui-app-scroll app 1))
      (#\l (tui-app-scroll app -1))
      ((#\L #\g) (setf (tui-app-mode app) 0 (tui-app-offset app) 0))
      ((#\j #\J)
       (setf (tui-app-show-jobs app) (not (tui-app-show-jobs app)))
       (setf (jobsview-view-last-req-ns (tui-app-jobs app)) 0))
      (#\r (setf (tui-app-backoff-ms app) 0 (tui-app-reconnect-at-ns app) 0)
       (tui-app-connect-host app))
      ((#\b #\B)
       (setf (tui-app-style app) (if (eq (tui-app-style app) :classic) :btop :classic))
       (setf (tui-layout-valid (tui-app-layout app)) nil)
       (unless (= (tui-app-mode app) 0) (setf (tui-app-z-dirty app) t)))
      ((#\s #\S) (setf (tui-app-net-sync app) (not (tui-app-net-sync app))))
      ((#\o #\O)
       (unless (and (eq (tui-app-style app) :btop) (tui-app-panels-avail app))
         (return-from tui-app-on-key nil))
       (setf (tui-app-panels-flip app) (not (tui-app-panels-flip app)))
       (setf (panels-state-scroll pv) 0))
      ((#\f #\F) (tui-app-toggle-fleet app))
      ((#\p #\P)
       (setf *tui-privacy* (mod (1+ *tui-privacy*) 3))
       (setf (tui-layout-valid (tui-app-layout app)) nil))
      ((#\1 #\2 #\3 #\4 #\5 #\6 #\7 #\8 #\9)
       (let ((idx (- k (char-code #\1))) (nh (length (tui-app-hosts app))))
         ;; in the fleet view a number opens that host
         (when (and (tui-app-show-fleet app) (< idx nh)) (tui-app-toggle-fleet app))
         (when (and (< idx nh) (/= idx (tui-app-host-i app)))
           (setf (tui-app-host-i app) idx)
           (tui-app-connect-host app))))
      (t (return-from tui-app-on-key nil)))
    t))

(defun tui-app-on-sequence (app kind data)
  "Arrows, shift-tab, page keys and Home/End; every other complete sequence
(F1, F2, modified arrows, ...) is ignored rather than read as its bytes."
  (let ((a (if (eq kind :csi) (cdr data) data))
        (params (if (eq kind :csi) (car data) "")))
    (when (zerop (length params))
      (case (code-char a)
        (#\D (tui-app-scroll app 1))
        (#\C (tui-app-scroll app -1))
        (#\Z (if (eq kind :csi) (tui-app-prev-host app) (return-from tui-app-on-sequence nil)))
        (#\A (return-from tui-app-on-sequence (tui-app-nav app :up nil)))
        (#\B (return-from tui-app-on-sequence (tui-app-nav app :down nil)))
        (#\H (return-from tui-app-on-sequence (tui-app-nav app :home t)))
        (#\F (return-from tui-app-on-sequence (tui-app-nav app :end t)))
        (t (return-from tui-app-on-sequence nil)))
      (return-from tui-app-on-sequence t))
    (unless (eq kind :csi) (return-from tui-app-on-sequence nil))
    (flet ((is (p) (string= params p)))
      ;; shift+arrows and shift+PgUp/PgDn: the page, never the process list
      (when (and (is "1;2") (or (= a (char-code #\A)) (= a (char-code #\B))))
        (return-from tui-app-on-sequence (tui-app-nav app (if (= a (char-code #\A)) :up :down) t)))
      (unless (= a (char-code #\~)) (return-from tui-app-on-sequence nil))
      (cond ((is "5") (tui-app-nav app :page-up nil))
            ((is "6") (tui-app-nav app :page-down nil))
            ((is "5;2") (tui-app-nav app :page-up t))
            ((is "6;2") (tui-app-nav app :page-down t))
            ((or (is "1") (is "7")) (tui-app-nav app :home t))
            ((or (is "4") (is "8")) (tui-app-nav app :end t))
            (t nil)))))

(defun tui-app-nav (app n page)
  "Scrolling by keys, wheel, swipe or a \"more\" count. The fleet view
scrolls by card rows. The host view: the process list when its box is on
screen (unless PAGE), else the page when it is taller than the window; at
either end of the list, the page goes on. True when something moved."
  (when (tui-app-show-jobs app) (return-from tui-app-nav nil))
  (let ((up (member n '(:up :page-up :home))))
    (when (tui-app-show-fleet app)
      (let ((f (tui-app-fleet app)))
        (unless f (return-from tui-app-nav nil))
        (let ((g (fleet-fleet-grid f)))
          (unless (fleet-grid-scrolls g) (return-from tui-app-nav nil))
          (let ((step (case n ((:up :down) 1) ((:page-up :page-down) (1- (max (fleet-grid-vis g) 2)))
                        (t (fleet-grid-rows g))))
                (old (fleet-fleet-scroll f)))
            (setf (fleet-fleet-scroll f)
                  (if up (sat- old step) (min (+ old step) (fleet-grid-max-first g))))
            (return-from tui-app-nav (/= (fleet-fleet-scroll f) old))))))
    (let ((pv (tui-app-pv app)))
      (when (and (not page) (panels-state-want-procs pv) (tui-app-procs-on-screen app) (not (member n '(:home :end))))
        (let ((before (panels-state-scroll pv))
              (pstep (if (member n '(:up :down)) 1 (1- (max (panels-state-visible pv) 2)))))
          (panels-state-scroll-by pv (if (member n '(:up :page-up)) (- pstep) pstep))
          (when (or (/= (panels-state-scroll pv) before) (zerop (tui-app-vmax app)))
            (return-from tui-app-nav t)))))
    (when (zerop (tui-app-vmax app)) (return-from tui-app-nav nil))
    (let ((step (case n ((:up :down) 1) ((:page-up :page-down) (1- (max (tui-app-vpage app) 2)))
                  (t (tui-app-vmax app))))
          (old (tui-app-vscroll app)))
      (setf (tui-app-vscroll app) (if up (sat- old step) (min (+ old step) (tui-app-vmax app))))
      (/= (tui-app-vscroll app) old))))

(defun tui-app-on-mouse (app m)
  "Wheel (and phone swipes): over the process list it scrolls the list,
elsewhere the page or the fleet. A left click acts on release where it was
pressed; a press that moves is a drag, which scrolls like a swipe."
  (case (tui-mouse-ev m)
    ((:wheel-up :wheel-down)
     (let ((up (eq (tui-mouse-ev m) :wheel-up)))
       (when (tui-app-show-fleet app) (return-from tui-app-on-mouse (tui-app-nav app (if up :up :down) nil)))
       (let* ((over (tui-hits-at (tui-app-hits app) (tui-mouse-x m) (tui-mouse-y m)))
              (on-procs (eq over :procs))
              (moved nil))
         (dotimes (k +tui-wheel-lines+ moved)
           (when (tui-app-nav app (if up :up :down) (not on-procs)) (setf moved t))))))
    (:press
     (unless (zerop (tui-mouse-button m)) (return-from tui-app-on-mouse nil))
     (setf (tui-app-press app)
           (make-tui-press :x (tui-mouse-x m) :y (tui-mouse-y m) :last-y (tui-mouse-y m)
                           :target (tui-hits-at (tui-app-hits app) (tui-mouse-x m) (tui-mouse-y m))))
     nil)
    (:drag
     (let ((p (tui-app-press app)))
       (when (or (null p) (/= (tui-mouse-button m) 0) (= (tui-mouse-y m) (tui-press-last-y p)))
         (return-from tui-app-on-mouse nil))
       (let ((d (- (tui-press-last-y p) (tui-mouse-y m))))
         (setf (tui-press-last-y p) (tui-mouse-y m)
               (tui-press-moved p) t)
         (tui-app-drag-by app d p))))
    (:release
     (let ((p (tui-app-press app)))
       (unless p (return-from tui-app-on-mouse nil))
       (setf (tui-app-press app) nil)
       (when (tui-press-moved p) (return-from tui-app-on-mouse nil))
       ;; a click: pressed and released on the same target
       (let ((tg (tui-press-target p))
             (r (tui-hits-at (tui-app-hits app) (tui-mouse-x m) (tui-mouse-y m))))
         (and tg r (equal tg r) (tui-app-act app tg)))))
    (t nil)))

(defun tui-app-drag-by (app d p)
  "Drag scrolling: the fleet by whole card rows, the page or the process
list (when the drag started on it) by lines."
  (when (tui-app-show-fleet app)
    (let ((f (tui-app-fleet app)) (moved nil))
      (unless f (return-from tui-app-drag-by nil))
      (incf (tui-press-acc p) d)
      (let ((rh (max (fleet-grid-row-h (fleet-fleet-grid f) 0) 1)))
        (loop while (>= (tui-press-acc p) rh)
              do (setf moved (or (tui-app-nav app :down nil) moved))
                 (decf (tui-press-acc p) rh))
        (loop while (<= (tui-press-acc p) (- rh))
              do (setf moved (or (tui-app-nav app :up nil) moved))
                 (incf (tui-press-acc p) rh)))
      (return-from tui-app-drag-by moved)))
  (let ((on-procs (eq (tui-press-target p) :procs)) (moved nil))
    (dotimes (k (abs d) moved)
      (setf moved (or (tui-app-nav app (if (> d 0) :down :up) (not on-procs)) moved)))))

(defun tui-app-act (app a)
  "A click on a target: the key it stands for, the host, or scrolling."
  (cond
    ((eq a :procs) nil)
    ((eq (car a) :key) (tui-app-on-keys app (string (code-char (cdr a)))))
    ((eq (car a) :host)
     (let ((idx (cdr a)))
       (when (>= idx (length (tui-app-hosts app))) (return-from tui-app-act nil))
       ;; as its number key does in the fleet view
       (when (tui-app-show-fleet app) (tui-app-toggle-fleet app))
       (when (/= idx (tui-app-host-i app))
         (setf (tui-app-host-i app) idx)
         (tui-app-connect-host app))
       t))
    ((eq (car a) :nav) (tui-app-nav app (cdr a) t))
    (t nil)))

(defun tui-app-toggle-fleet (app)
  "Show or leave the fleet view; its connections are open only while it is shown."
  (when (tui-app-show-fleet app)
    (setf (tui-app-show-fleet app) nil)
    (let ((f (tui-app-fleet app))) (when f (fleet-fleet-close f)))
    (setf (tui-layout-valid (tui-app-layout app)) nil)
    (return-from tui-app-toggle-fleet nil))
  (unless (tui-app-fleet app)
    (setf (tui-app-fleet app) (zcatch (fleet-fleet-init (tui-app-hosts app)) nil))
    (unless (tui-app-fleet app) (return-from tui-app-toggle-fleet nil)))
  (fleet-fleet-open (tui-app-fleet app))
  (setf (tui-app-show-fleet app) t))

(defun tui-app-panels-avail (app)
  "The host offers process or sensor lists and the btop layout at this size
can show them."
  (and (or (panels-supports-procs (tui-app-info app)) (panels-supports-sensors (tui-app-info app)))
       (not (eq (btop-kind-of (term-screen-w (tui-app-scr app)) (term-screen-h (tui-app-scr app))) :ticker))))

(defun tui-app-next-host (app)
  (let ((n (length (tui-app-hosts app))))
    (when (>= n 2)
      (setf (tui-app-host-i app) (mod (1+ (tui-app-host-i app)) n))
      (tui-app-connect-host app))))

(defun tui-app-prev-host (app)
  (let ((n (length (tui-app-hosts app))))
    (when (>= n 2)
      (setf (tui-app-host-i app) (mod (+ (tui-app-host-i app) n -1) n))
      (tui-app-connect-host app))))

(defun tui-app-zoom (app dir)
  (setf (tui-app-mode app) (max 0 (min 4 (+ (tui-app-mode app) dir))))
  (when (= (tui-app-mode app) 0) (setf (tui-app-offset app) 0))
  (setf (tui-app-z-dirty app) t))

(defun tui-app-scroll (app dir)
  (when (= (tui-app-mode app) 0)
    (when (> dir 0)
      (setf (tui-app-mode app) 1 (tui-app-offset app) 0 (tui-app-z-dirty app) t))
    (return-from tui-app-scroll nil))
  (let* ((span (svref +tui-mode-span+ (tui-app-mode app)))
         (tiers (config-config-tiers (tui-app-cfg app)))
         ;; no further back than the longest retention (the 15m tier: 10
         ;; years by default): beyond it there is never data
         (oldest (max (store-tier-retention (store-tiers-m15 tiers)) (store-tier-retention (store-tiers-m1 tiers))
                      (store-tier-retention (store-tiers-raw tiers)))))
    (setf (tui-app-offset app)
          (max 0 (min (max oldest 0) (i64+sat (tui-app-offset app) (* (floor span 2) dir)))))
    (setf (tui-app-z-dirty app) t)))

;;; ------------------------------------------------------------ dump

(defun tui-dump (app spec frames)
  "Render frames as plain text (testing/screenshots): `vitals --dump 120x40`."
  (let ((wh (or (tui-parse-dump-size spec) (zfail "BadSize"))))
    (destructuring-bind (w h) wh
      (term-screen-resize (tui-app-scr app) w h)
      (unless (tui-app-show-fleet app) (tui-app-connect-host app))
      (let ((out (make-sys-out 1)))
        (unwind-protect
             (dotimes (fr frames)
               (tui-dump-gather app)
               (tui-app-draw app)
               ;; --scroll N: card rows (fleet) or page rows (host view) scrolled
               (when (> *tui-dump-scroll* 0)
                 (if (tui-app-show-fleet app)
                     (let ((f (tui-app-fleet app))) (when f (setf (fleet-fleet-scroll f) *tui-dump-scroll*)))
                     (setf (tui-app-vscroll app) *tui-dump-scroll*))
                 (tui-app-draw app))
               ;; --keys: keys pressed before the screenshot
               (let ((ks *tui-dump-keys*))
                 (when ks
                   (let ((i 0))
                     (loop while (< i (length ks))
                           do (let ((n (nth-value 2 (tui-parse-key ks i (length ks)))))
                                (tui-app-on-keys app (subseq ks i (+ i n)))
                                (tui-app-draw app)
                                (incf i n))))))
               (tui-dump-panels app)
               (tui-dump-write app out))
          (sys-out-flush out))))))

(defun tui-dump-gather (app)
  ;; fleet: one live frame from every host, at most 3 s
  (when (and (tui-app-show-fleet app) (tui-app-fleet app)) (fleet-fleet-gather (tui-app-fleet app) 3000))
  ;; gather ~2 samples
  (let ((until (+ (sys-mono-ns) (* 2500 1000000))))
    (loop while (and (not (tui-app-show-fleet app)) (< (sys-mono-ns) until))
          do (cond ((tui-app-local app)
                    (tui-app-local-sample app)
                    (sys-sleep-ms (* (tui-app-interval-s app) 1000)))
                   ((tui-app-conn app)
                    (let ((cn (tui-app-conn app)))
                      (when (tui-app-show-jobs app) (jobsview-view-maybe-request (tui-app-jobs app) cn))
                      (zcatch (proto-conn-fill cn 200))
                      (tui-app-drain-frames app)))
                   (t (sys-sleep-ms 50))))) ; no daemon: wait out the window, do not spin
  (unless (= (tui-app-mode app) 0)
    (tui-app-refresh-zoom app (tui-app-graph-width app))
    (let ((cn (tui-app-conn app)))
      (when cn
        (let ((t-end (+ (sys-mono-ns) (* 3000 1000000))))
          (loop while (and (zerop (tui-zoom-n (tui-app-z app))) (< (sys-mono-ns) t-end))
                do (zcatch (proto-conn-fill cn 200))
                   (tui-app-drain-frames app)))))))

(defun tui-dump-panels (app)
  ;; the process and sensors boxes ask once they are on screen
  (let ((pv (tui-app-pv app)) (info (tui-app-info app)))
    (when (and (not (tui-app-show-fleet app)) (not (tui-app-show-jobs app))
               (or (panels-state-want-procs pv) (panels-state-want-sensors pv)))
      (cond ((tui-app-local app)
             (tui-app-local-panels app)
             (when (panels-state-want-procs pv)
               (sys-sleep-ms 1000) ; a second scan: rates
               (tui-app-local-panels app)))
            ((tui-app-conn app)
             (let ((cn (tui-app-conn app))
                   (t-end (+ (sys-mono-ns) (* 4000 1000000))))
               (panels-state-maybe-request pv cn info (tui-app-interval-s app))
               (loop while (and (< (sys-mono-ns) t-end)
                                (or (and (panels-state-want-procs pv) (panels-supports-procs info)
                                         (or (not (panels-state-have-procs pv))
                                             (zerop (procs-header-window (panels-state-hdr pv)))))
                                    (and (panels-state-want-sensors pv) (panels-supports-sensors info)
                                         (not (panels-state-have-sensors pv)))))
                     do (let ((alive (handler-case (proto-conn-fill cn 200) (zig-error () t)))) ; timeout: keep waiting
                          (unless alive (return))
                          (tui-app-drain-frames app)
                          (panels-state-maybe-request pv cn info (tui-app-interval-s app)))))))
      (tui-app-draw app))))

(defun tui-dump-write (app out)
  (let* ((s (tui-app-scr app))
         (w (term-screen-w s)) (h (term-screen-h s))
         (line (make-octets (+ 64 (* (max w 1) (+ 4 64)))))
         (ch (term-screen-back-ch s)) (st (term-screen-back-st s)))
    (dotimes (y h)
      (let ((n 0) (cur -1))
        (dotimes (x w)
          (let ((i (+ (* y w) x)))
            (when (and *tui-dump-ansi* (/= cur (aref st i)))
              (setf n (term-screen-sgr line n (aref st i)))
              (setf cur (aref st i)))
            (let ((np (term-utf8-encode (aref ch i) line n)))
              (when np (setf n np)))))
        (if *tui-dump-ansi*
            (setf n (term-add line n "\x1b[0m"))
            (loop while (and (> n 0) (= (aref line (1- n)) 32)) do (decf n)))
        (sys-out-write out (octets->bstr line 0 n))
        (sys-out-write out (string #\Newline))))
    (sys-out-write out (bstr-concat "----" (string #\Newline)))))

;;; ------------------------------------------------------------ entry point

(defun tui-main (cfg host-arg)
  (setf *term-color-mode* (if *tui-dump-ansi* :truecolor (term-detect-color-mode)))
  (setf *tui-quit-flag* nil)
  (let ((app (%make-tui-app :cfg cfg)))
    (setf (tui-app-jobs app) (jobsview-view-init)
          (tui-app-pv app) (make-panels-state))
    (setf (tui-app-style app) (if (string= (config-config-style cfg) "classic") :classic :btop))
    (setf (term-term-mouse (tui-app-tm app)) (and (config-config-mouse cfg) (not *tui-no-mouse*)))
    (setf (tui-app-mem-split app) (string= (config-config-mem-graphs cfg) "split"))
    (setf (tui-app-cache-ttl app) (config-config-cache-ttl cfg))
    (btheme-load (config-config-btop-theme cfg))
    (setf (tui-app-net-sync app) (btheme-opts-net-sync *btheme-opts*))
    (when *tui-style-override*
      (setf (tui-app-style app) (if (string= *tui-style-override* "classic") :classic :btop)))
    (unwind-protect
         (progn
           (vector-push-extend (make-config-host :name "local" :addr (config-config-socket cfg)) (tui-app-hosts app))
           ;; a hosts entry for this machine (its tailnet address) would be a
           ;; second tab of the same host: the local socket already is it
           (let ((self-name nil))
             (dolist (h (config-config-hosts cfg))
               (if (sys-is-local-addr (config-host-addr h))
                   (setf self-name (config-host-name h))
                   (vector-push-extend h (tui-app-hosts app))))
             (when host-arg
               (let ((found (and self-name (string= self-name host-arg))))
                 (loop for x across (tui-app-hosts app) for i from 0
                       do (when (string= (config-host-name x) host-arg)
                            (setf (tui-app-host-i app) i found t)))
                 (unless found
                   (vector-push-extend (make-config-host :name host-arg :addr host-arg) (tui-app-hosts app))
                   (setf (tui-app-host-i app) (1- (length (tui-app-hosts app))))))))
           (when *tui-fleet-start* (tui-app-toggle-fleet app))
           (when *tui-dump-spec*
             (when (> *tui-dump-zoom* 0) (setf (tui-app-mode app) (or (tui-zoom-mode *tui-dump-zoom*) 4)))
             (when *tui-dump-jobs* (setf (tui-app-show-jobs app) t))
             (return-from tui-main (tui-dump app *tui-dump-spec* 1)))
           (let ((t0 (sys-mono-ns)))
             (tui-app-run app)
             (when (sys-getenv "VITALS_STATS")
               #-win32
               (let* ((ru (multiple-value-list (sb-unix:unix-getrusage sb-unix:rusage_self)))
                      (cpu-us (+ (nth 1 ru) (nth 2 ru)))
                      (wall-s (/ (f64 (- (sys-mono-ns) t0)) 1d9))
                      (rss (nth 3 ru))
                      (rss-kib (if +sys-is-macos+ (floor rss 1024) rss)))
                 (sys-eprint "tui: {d:.1}s wall, {d} ms CPU ({d:.3}% of a core), max RSS {d} KiB, {d} frames, {d} bytes out\n"
                             wall-s (floor cpu-us 1000) (/ (/ (f64 cpu-us) 1d4) wall-s) rss-kib
                             (tui-app-frames app) (tui-app-bytes-out app)))
               #+win32
               (let* ((cpu-us (win-process-cpu-us))
                      (wall-s (/ (f64 (- (sys-mono-ns) t0)) 1d9)))
                 (sys-eprint "tui: {d:.1}s wall, {d} ms CPU ({d:.3}% of a core), {d} frames, {d} bytes out\n"
                             wall-s (floor cpu-us 1000) (/ (/ (f64 cpu-us) 1d4) (max wall-s 1d-6))
                             (tui-app-frames app) (tui-app-bytes-out app))))))
      (tui-app-stop-local app)
      (let ((cn (tui-app-conn app))) (when cn (proto-conn-deinit cn)))
      (let ((f (tui-app-fleet app))) (when f (zcatch (fleet-fleet-deinit f)))))))
