;;;; fleet.lisp: the fleet view (port of zig/src/fleet.zig).
;;;;
;;;; Every host in the hosts table at once, one btop-style box each. The
;;;; view keeps its own connections (one per host, opened while it is shown,
;;;; separate from the main single-host connection) with the same reconnect
;;;; backoff as the main view, and a short in-memory history per host from
;;;; live frames.

(in-package :vitals)

;;; Hosts the fleet view connects to and shows (more are counted in the
;;; footer); the view scrolls when they do not fit.
(defconstant +fleet-max-hosts+ 256)
(defconstant +fleet-max-gpu-rows+ 2)
(defconstant +fleet-max-addrs+ 8)
(defconstant +fleet-ns-per-s+ 1000000000)
(defconstant +fleet-ns-per-ms+ 1000000)

;;; State: :idle :connecting :live :down

;;; ------------------------------------------------------------ resolver

;;; A name lookup on its own thread, so slow DNS never freezes the UI. The
;;; fleet abandons a lookup it no longer wants (state: running -> done or
;;; abandoned). Zig frees it on whichever side finishes last; here the GC
;;; does, so abandoning only tells the thread nobody reads its answer.
(defconstant +fleet-resolve-running+ 0)
(defconstant +fleet-resolve-done+ 1)
(defconstant +fleet-resolve-abandoned+ 2)

(defstruct (fleet-resolve (:constructor %make-fleet-resolve (host port)))
  (state +fleet-resolve-running+ :type t)  ; CAS slot (fixnums compared with eq)
  (host "" :type string)
  (port "" :type string)
  ;; the answer: a list of net-addr (at most max_addrs), written before
  ;; state becomes done
  (addrs '() :type list))

(defun fleet-resolve-lookup (r)
  (let ((ais (handler-case (net-resolve (fleet-resolve-host r) (fleet-resolve-port r))
               (error () nil)))
        (out '()) (n 0))
    (dolist (ai ais)
      (when (= n +fleet-max-addrs+) (return))
      ;; larger than a sockaddr_storage: skipped
      (unless (> (length (net-addr-sa ai)) 128)
        (push ai out)
        (incf n)))
    (setf (fleet-resolve-addrs r) (nreverse out))))

(defun fleet-resolve-run (r)
  (fleet-resolve-lookup r)
  ;; the fleet gave up on it meanwhile: nothing to do (the GC frees it)
  (sb-ext:compare-and-swap (fleet-resolve-state r) +fleet-resolve-running+ +fleet-resolve-done+)
  nil)

(defun fleet-resolve-start (host port)
  (let ((r (%make-fleet-resolve host port)))
    (handler-case (sys-spawn-thread (lambda () (fleet-resolve-run r)) "fleet-resolve")
      (error ()
        ;; no thread: resolve here (blocking, as before)
        (fleet-resolve-lookup r)
        (setf (fleet-resolve-state r) +fleet-resolve-done+)))
    r))

(defun fleet-resolve-abandon (r)
  "The fleet no longer wants the answer."
  (sb-ext:compare-and-swap (fleet-resolve-state r) +fleet-resolve-running+ +fleet-resolve-abandoned+)
  nil)

;;; ------------------------------------------------------------ hosts

(defstruct (fleet-host (:constructor %make-fleet-host (name addr idx)))
  (name "" :type string)
  (addr "" :type string)
  ;; App host index (the key that opens this host in the main view).
  (idx 0 :type fixnum)
  (conn nil)
  ;; name lookup in progress (TCP hosts)
  (res nil)
  ;; its addresses (net-addr), tried in order until one connects
  (addrs (vector) :type simple-vector)
  (n-addrs 0 :type fixnum)
  (addr-i 0 :type fixnum)
  ;; non-blocking connect in progress
  (pend-fd -1 :type fixnum)
  (pend-until-ns 0 :type integer)
  (state :idle :type keyword)
  (dir (make-tui-dir))
  (info (make-tui-info))
  (have nil)
  ;; a live frame arrived on the current connection (until then a
  ;; reconnected host is not "live", whatever it showed before)
  (live-seen nil)
  (last-t 0 :type integer)
  (last-frame-ns 0 :type integer)
  (reconnect-at-ns 0 :type integer)
  (backoff-ms 0 :type integer)
  (interval-s 1 :type integer)
  ;; Same machine as an earlier entry (e.g. "local" and its tailnet
  ;; address): hidden and not reconnected.
  (dup nil)
  ;; history asked for since the connection opened
  (prefilled nil)
  ;; ... and received
  (filled nil)
  (h-cpu (make-tui-hist))
  (h-gpu (vector (make-tui-hist) (make-tui-hist)) :type simple-vector)
  (h-ram (make-tui-hist))
  (h-watts (make-tui-hist))
  ;; busiest process (daemons with `procs=` in their info), every 5 s
  (top-name "" :type string)
  (top-len 0 :type fixnum)
  (top-cpu nil)
  (top-req-ns 0 :type integer))

(defun fleet-host-label (h)
  (tui-masked 1 "host " (1+ (fleet-host-idx h))
              (or (tui-info-get (fleet-host-info h) "host") (fleet-host-name h)) 24))

;;; Cards in a grid: `cols` per row, `rows` rows in all, `vis` of them on
;;; screen from row `first`; `avail` rows for the cards (the rest is the
;;; footer). Scrolls when every row does not fit at card_min.
(defstruct fleet-grid
  (cols 1 :type fixnum)
  (rows 0 :type fixnum)
  (vis 0 :type fixnum)
  (first 0 :type fixnum)
  (avail 0 :type fixnum)
  (footer nil))

(defun fleet-grid-scrolls (g) (< (fleet-grid-vis g) (fleet-grid-rows g)))
(defun fleet-grid-max-first (g) (- (fleet-grid-rows g) (fleet-grid-vis g)))
(defun fleet-grid-row-h (g ri)
  "Height of visible row RI (rows share the space, the first ones get the
remainder)."
  (let ((vis (fleet-grid-vis g)) (avail (fleet-grid-avail g)))
    (if (zerop vis)
        0
        (+ (floor avail vis) (if (< ri (mod avail vis)) 1 0)))))
(defun fleet-grid-above (g)
  "Hosts above the visible rows."
  (* (fleet-grid-first g) (fleet-grid-cols g)))
(defun fleet-grid-below (g n)
  "Hosts below the visible rows."
  (sat- n (* (+ (fleet-grid-first g) (fleet-grid-vis g)) (fleet-grid-cols g))))

(defstruct (fleet-fleet (:constructor %make-fleet-fleet))
  (hosts (vector) :type simple-vector)
  ;; pollfd index -> host index (and fd), as filled by fds()
  (fd-host (make-array +fleet-max-hosts+ :element-type 'fixnum :initial-element 0)
   :type (simple-array fixnum (*)))
  (fd-fd (make-array +fleet-max-hosts+ :element-type 'fixnum :initial-element -1)
   :type (simple-array fixnum (*)))
  (fd-n 0 :type fixnum)
  (open- nil)
  ;; hosts in the table beyond max_hosts (named in the footer)
  (extra 0 :type fixnum)
  ;; first card row shown (wheel, swipe, arrows, PgUp/PgDn, Home/End)
  (scroll 0 :type integer)
  ;; the grid of the last frame (scroll limits, drag step)
  (grid (make-fleet-grid)))

(defun fleet-fleet-init (hosts)
  "HOSTS: a sequence of config-host."
  (let* ((hv (coerce hosts 'simple-vector))
         (n (min (length hv) +fleet-max-hosts+))
         (hs (make-array n)))
    (dotimes (i n)
      (let ((h (svref hv i)))
        (setf (svref hs i) (%make-fleet-host (config-host-name h) (config-host-addr h) i))))
    (%make-fleet-fleet :hosts hs :extra (- (length hv) n))))

(defun fleet-fleet-deinit (f)
  (fleet-fleet-close f))

(defun fleet-fleet-open (f)
  "Start connecting to every host (non-blocking)."
  (setf (fleet-fleet-open- f) t)
  (loop for h across (fleet-fleet-hosts f)
        do (setf (fleet-host-backoff-ms h) 0
                 (fleet-host-reconnect-at-ns h) 0)
           (when (and (null (fleet-host-conn h)) (< (fleet-host-pend-fd h) 0) (not (fleet-host-dup h)))
             (fleet-fleet-start-connect f h))))

(defun fleet-fleet-close (f)
  "Close every connection (values and history stay for the next open)."
  (setf (fleet-fleet-open- f) nil)
  (loop for h across (fleet-fleet-hosts f)
        do (let ((cn (fleet-host-conn h))) (when cn (proto-conn-deinit cn)))
           (setf (fleet-host-conn h) nil)
           (when (>= (fleet-host-pend-fd h) 0) (sys-close (fleet-host-pend-fd h)))
           (setf (fleet-host-pend-fd h) -1)
           (let ((r (fleet-host-res h))) (when r (fleet-resolve-abandon r)))
           (setf (fleet-host-res h) nil
                 (fleet-host-reconnect-at-ns h) 0
                 (fleet-host-state h) :idle)))

;;; ------------------------------------------------------------ connections

(defun fleet-fleet-start-connect (f h)
  (setf (fleet-host-state h) :connecting)
  (let* ((addr (fleet-host-addr h))
         (path (if (starts-with addr "unix:") (subseq addr 5) addr)))
    (when (and (> (length path) 0) (member (char path 0) '(#\/ #\.)))
      (let ((fd (zcatch (proto-connect addr) nil)))
        (return-from fleet-fleet-start-connect
          (if fd (fleet-fleet-established f h fd) (fleet-fleet-failed f h)))))
    (let* ((colon (position #\: addr :from-end t))
           (host (if colon (subseq addr 0 colon) addr))
           (port (if colon (subseq addr (1+ colon)) "7788")))
      (setf host (string-trim "[]" host))
      ;; sys.z into 256- and 16-byte buffers (the NUL included)
      (when (or (>= (length host) 256) (>= (length port) 16))
        (return-from fleet-fleet-start-connect (fleet-fleet-failed f h)))
      ;; resolved again on every attempt (addresses change); the answer is
      ;; picked up by tick()
      (setf (fleet-host-res h) (fleet-resolve-start host port))
      (setf (fleet-host-pend-until-ns h) (+ (sys-mono-ns) (* 10 +fleet-ns-per-s+)))
      (fleet-fleet-take-resolve f h))))

(defun fleet-fleet-take-resolve (f h)
  "A finished lookup: connect to its first address."
  (let ((r (fleet-host-res h)))
    (unless r (return-from fleet-fleet-take-resolve nil))
    (unless (eql (fleet-resolve-state r) +fleet-resolve-done+) (return-from fleet-fleet-take-resolve nil))
    (setf (fleet-host-res h) nil)
    (let ((v (coerce (fleet-resolve-addrs r) 'simple-vector)))
      (setf (fleet-host-addrs h) v
            (fleet-host-n-addrs h) (length v)))
    (setf (fleet-host-addr-i h) 0)
    (fleet-fleet-connect-next f h)))

(defun fleet-fleet-connect-next (f h)
  "Non-blocking connect to the next address of the lookup; every address
failed: down (retried with backoff)."
  (loop while (< (fleet-host-addr-i h) (fleet-host-n-addrs h))
        do (block attempt
             (let* ((ai (svref (fleet-host-addrs h) (fleet-host-addr-i h)))
                    (fd (net-socket (net-addr-family ai))))
               (unless fd (return-from attempt))
               (let ((fl (handler-case (net-set-nonblock fd t) (error () nil))))
                 (declare (ignorable fl))
                 (when (zerop (net-connect-raw fd (net-addr-sa ai)))
                   #-win32 (when fl (ignore-errors (sb-posix:fcntl fd sb-posix:f-setfl fl)))
                   #+win32 (net-set-nonblock fd nil)
                   (return-from fleet-fleet-connect-next (fleet-fleet-established f h fd))))
               (unless #+win32 (let ((e (win-wsa-get-last-error)))
                                 (or (= e +win-wsaewouldblock+) (= e +win-wsaeinprogress+)))
                       #-win32 (= (sys-errno) +einprogress+)
                 (sys-close fd)
                 (return-from attempt))
               (setf (fleet-host-pend-fd h) fd
                     (fleet-host-pend-until-ns h) (+ (sys-mono-ns) (* 3 +fleet-ns-per-s+)))
               (return-from fleet-fleet-connect-next nil)))
           (incf (fleet-host-addr-i h)))
  (fleet-fleet-failed f h))

(defun fleet-fleet-pend-failed (f h)
  "The pending connect failed or timed out: the next address, if any."
  (when (>= (fleet-host-pend-fd h) 0) (sys-close (fleet-host-pend-fd h)))
  (setf (fleet-host-pend-fd h) -1)
  (incf (fleet-host-addr-i h))
  (fleet-fleet-connect-next f h))

(defun fleet-fleet-established (f h fd)
  (let ((cn (make-proto-conn fd)))
    (setf (fleet-host-conn h) cn)
    (let ((b (make-codec-buf)))
      (proto-end b (proto-begin b +req-info+))
      (proto-end b (proto-begin b +req-subscribe+))
      (unless (zcatch (progn (proto-conn-send cn (subseq (codec-buf-data b) 0 (codec-buf-len b))) t) nil)
        (return-from fleet-fleet-established (fleet-fleet-lost f h)))))
  (setf (fleet-host-state h) :live
        (fleet-host-live-seen h) nil
        (fleet-host-prefilled h) nil
        (fleet-host-filled h) nil
        (fleet-host-backoff-ms h) 0
        (fleet-host-reconnect-at-ns h) 0
        (fleet-host-last-frame-ns h) (sys-mono-ns))
  nil)

(defun fleet-schedule (h)
  (setf (fleet-host-backoff-ms h) (if (zerop (fleet-host-backoff-ms h)) 1000 (min (* 2 (fleet-host-backoff-ms h)) 10000)))
  (setf (fleet-host-reconnect-at-ns h) (+ (sys-mono-ns) (* (fleet-host-backoff-ms h) +fleet-ns-per-ms+)))
  (setf (fleet-host-state h) :down))

(defun fleet-fleet-failed (f h)
  (declare (ignore f))
  (when (>= (fleet-host-pend-fd h) 0) (sys-close (fleet-host-pend-fd h)))
  (setf (fleet-host-pend-fd h) -1)
  (let ((r (fleet-host-res h))) (when r (fleet-resolve-abandon r)))
  (setf (fleet-host-res h) nil)
  (fleet-schedule h)
  nil)

(defun fleet-fleet-lost (f h)
  (declare (ignore f))
  (let ((cn (fleet-host-conn h))) (when cn (proto-conn-deinit cn)))
  (setf (fleet-host-conn h) nil)
  (fleet-schedule h)
  nil)

(defun fleet-fleet-fds (f)
  "The descriptors to wait on (connections and pending connects): a list
of (fd . events). FLEET-FLEET-HANDLE takes their revents in this order."
  (setf (fleet-fleet-fd-n f) 0)
  (unless (fleet-fleet-open- f) (return-from fleet-fleet-fds nil))
  (let ((out '()))
    (loop for h across (fleet-fleet-hosts f) for i from 0
          do (when (= (fleet-fleet-fd-n f) +fleet-max-hosts+) (return))
             (let ((cn (fleet-host-conn h)) (fd nil) (ev 0))
               (cond (cn (setf fd (proto-conn-fd cn) ev +pollin+))
                     ((>= (fleet-host-pend-fd h) 0) (setf fd (fleet-host-pend-fd h) ev +pollout+)))
               (when fd
                 (push (cons fd ev) out)
                 (setf (aref (fleet-fleet-fd-host f) (fleet-fleet-fd-n f)) i
                       (aref (fleet-fleet-fd-fd f) (fleet-fleet-fd-n f)) fd)
                 (incf (fleet-fleet-fd-n f)))))
    (nreverse out)))

(defun fleet-fleet-handle (f revents)
  "Handle poll results for the fds() set (REVENTS in the same order); true
when something changed."
  (let ((changed nil))
    (dotimes (k (min (length revents) (fleet-fleet-fd-n f)))
      (let ((rev (elt revents k)))
        (unless (zerop rev)
          (let ((h (svref (fleet-fleet-hosts f) (aref (fleet-fleet-fd-host f) k)))
                (pfd (aref (fleet-fleet-fd-fd f) k)))
            (setf changed t)
            (block one
              (when (and (>= (fleet-host-pend-fd h) 0) (= pfd (fleet-host-pend-fd h)))
                (let ((err (handler-case (net-so-error (fleet-host-pend-fd h)) (error () 0))))
                  (when (or (/= err 0) (logtest rev (logior +pollerr+ +pollhup+ +pollnval+)))
                    (fleet-fleet-pend-failed f h)
                    (return-from one)))
                (let ((fd (fleet-host-pend-fd h)))
                  (setf (fleet-host-pend-fd h) -1)
                  (ignore-errors (net-set-nonblock fd nil))
                  (fleet-fleet-established f h fd)
                  (return-from one)))
              (let ((cn (fleet-host-conn h)))
                (when cn
                  (handler-case
                      (if (proto-conn-fill cn 0)
                          (progn
                            (setf (fleet-host-last-frame-ns h) (sys-mono-ns))
                            (fleet-fleet-drain f h))
                          (fleet-fleet-lost f h))
                    (zig-error () nil)))))))))
    changed))

(defun fleet-fleet-tick (f)
  "Timers: pending connects that took too long, silent connections,
reconnects that are due. True when something changed."
  (unless (fleet-fleet-open- f) (return-from fleet-fleet-tick nil))
  (let ((now (sys-mono-ns)) (changed nil))
    (loop for h across (fleet-fleet-hosts f)
          do (unless (fleet-host-dup h)
               (when (fleet-host-res h)
                 (fleet-fleet-take-resolve f h)
                 (cond ((null (fleet-host-res h)) (setf changed t))
                       ((>= now (fleet-host-pend-until-ns h))
                        (fleet-fleet-failed f h) ; a lookup that does not finish
                        (setf changed t))))
               (when (and (>= (fleet-host-pend-fd h) 0) (>= now (fleet-host-pend-until-ns h)))
                 (fleet-fleet-pend-failed f h)
                 (setf changed t))
               (let ((cn (fleet-host-conn h)))
                 (when (and cn (fleet-host-have h)
                            (> (length (or (tui-info-get (fleet-host-info h) "procs") "")) 0)
                            (>= (sat- now (fleet-host-top-req-ns h)) (* 5 +fleet-ns-per-s+)))
                   (setf (fleet-host-top-req-ns h) now)
                   ;; cpu, n = 1
                   (zcatch (proto-conn-send cn (make-array 8 :element-type '(unsigned-byte 8)
                                                             :initial-contents (list 4 0 0 0 (char-code #\p) 0 1 0))))))
               (when (fleet-host-conn h)
                 (let ((quiet (max (* 3 (fleet-host-interval-s h) +fleet-ns-per-s+) (* 10 +fleet-ns-per-s+))))
                   (when (> (sat- now (fleet-host-last-frame-ns h)) quiet)
                     (fleet-fleet-lost f h)
                     (setf changed t))))
               (when (and (null (fleet-host-conn h)) (< (fleet-host-pend-fd h) 0)
                          (/= (fleet-host-reconnect-at-ns h) 0) (>= now (fleet-host-reconnect-at-ns h)))
                 (setf (fleet-host-reconnect-at-ns h) 0)
                 (fleet-fleet-start-connect f h)
                 (setf changed t))))
    changed))

(defun fleet-fleet-timeout-ms (f)
  "Milliseconds until the next timer (capped at 1000)."
  (unless (fleet-fleet-open- f) (return-from fleet-fleet-timeout-ms 1000))
  (let ((now (sys-mono-ns)) (tt (* 1000 +fleet-ns-per-ms+)))
    (loop for h across (fleet-fleet-hosts f)
          do (when (/= (fleet-host-reconnect-at-ns h) 0)
               (setf tt (min tt (sat- (fleet-host-reconnect-at-ns h) now))))
             (when (>= (fleet-host-pend-fd h) 0)
               (setf tt (min tt (sat- (fleet-host-pend-until-ns h) now))))
             ;; a lookup is checked for its answer every 50 ms
             (when (fleet-host-res h)
               (setf tt (min tt (* 50 +fleet-ns-per-ms+)))))
    (1+ (floor tt +fleet-ns-per-ms+))))

(defun fleet-fleet-gather (f ms)
  "Headless: wait until every visible host has a live frame (or failed), at
most MS."
  (let ((until (+ (sys-mono-ns) (* ms +fleet-ns-per-ms+))))
    (loop while (< (sys-mono-ns) until)
          do (let ((done t) (resolving nil))
               (loop for h across (fleet-fleet-hosts f)
                     do (when (and (not (fleet-host-dup h))
                                   (not (and (fleet-host-live-seen h) (fleet-host-filled h)))
                                   (not (eq (fleet-host-state h) :down)))
                          (setf done nil))
                        (when (fleet-host-res h)
                          (fleet-fleet-take-resolve f h)
                          (setf resolving (or resolving (not (null (fleet-host-res h)))))))
               (when done (return))
               (let* ((pf (fleet-fleet-fds f))
                      (n (length pf)))
                 (when (and (zerop n) (not resolving)) (return))
                 (multiple-value-bind (r rev)
                     (net-poll (map 'vector #'car pf) (map 'vector #'cdr pf) (if resolving 20 100))
                   (declare (ignore r))
                   (fleet-fleet-handle f rev)))
               ;; only pending-connect timeouts here: no reconnects in a dump
               (let ((now (sys-mono-ns)))
                 (loop for h across (fleet-fleet-hosts f)
                       do (when (and (>= (fleet-host-pend-fd h) 0) (>= now (fleet-host-pend-until-ns h)))
                            (fleet-fleet-pend-failed f h))))))))

;;; ------------------------------------------------------------ frames

(defun fleet-fleet-drain (f h)
  (let ((cn (fleet-host-conn h)))
    (unless cn (return-from fleet-fleet-drain nil))
    (loop
      (multiple-value-bind (ty ps pe) (zcatch (proto-conn-poll cn) nil)
        (unless ty (return))
        (let ((p (subseq (proto-conn-in cn) ps pe)))
          (cond
            ((= ty +resp-directory+)
             (zcatch (fleet-fleet-on-directory h p))
             (unless (fleet-host-prefilled h) (fleet-fleet-prefill f h)))
            ((= ty +resp-live+) (zcatch (fleet-fleet-on-live h p)))
            ((= ty +resp-result+) (fleet-fleet-on-result f h p))
            ((= ty +resp-procs+) (fleet-fleet-on-top h p))
            ((= ty +resp-info+)
             (tui-info-set-octets (fleet-host-info h) p)
             (let ((iv (tui-info-num (fleet-host-info h) "interval")))
               (when iv (setf (fleet-host-interval-s h) (max 1 (sys-clamp-usize iv 3600)))))
             (fleet-fleet-mark-dups f)
             ;; a duplicate's connection is closed: `cn` is gone
             (unless (fleet-host-conn h) (return)))))))))

(defun fleet-fleet-on-top (h payload)
  (multiple-value-bind (n hdr rows) (procs-parse (octets->bstr payload 0 (length payload)) 1)
    (declare (ignore hdr))
    (when (zerop n)
      (setf (fleet-host-top-len h) 0)
      (return-from fleet-fleet-on-top nil))
    (let* ((row (aref rows 0))
           ;; 32 characters, then at most 32 bytes ending on a character
           ;; boundary (a daemon other than ours may send any name)
           (name (sys-utf8-prefix (tui-ucut (procs-row-name row) 32) 32)))
      (setf (fleet-host-top-name h) name
            (fleet-host-top-len h) (length name)
            (fleet-host-top-cpu h) (procs-row-cpu row)))))

(defparameter +fleet-prefill-samples+ 300)
(defparameter +fleet-prefill-names+
  '("cpu" "mem.used" "mem.total" "p.sys" "p.cpu" "p.gpu" "p.ane" "p.dram" "p.display" "p.apu"
    "p.apu.cpu" "p.apu.soc" "p.apu.gfx" "p.pkg"))

(defun fleet-fleet-prefill (f h)
  "Ask for the last few minutes so the histories start full (the answer
replaces the rings in on-result)."
  (declare (ignore f))
  (setf (fleet-host-prefilled h) t)
  (let ((cn (fleet-host-conn h)))
    (unless cn (return-from fleet-fleet-prefill nil))
    (let ((names (reverse +fleet-prefill-names+)) (n (length +fleet-prefill-names+)))
      (dolist (g (tui-app-gpus-of (fleet-host-info h)))
        (when (> (+ n 2) 24) (return))
        (push (tui-bfmt 16 "" "{s}.u" (tui-gpu-desc-prefix g)) names)
        (push (tui-bfmt 16 "" "{s}.pw" (tui-gpu-desc-prefix g)) names)
        (incf n 2))
      (let* ((step (fleet-host-interval-s h))
             (end (sys-now))
             (b (make-codec-buf)))
        (when (zcatch (progn (proto-encode-query b (- end (* +fleet-prefill-samples+ step)) end step (nreverse names)) t) nil)
          (zcatch (proto-conn-send cn (subseq (codec-buf-data b) 0 (codec-buf-len b)))))))))

(defun fleet-fleet-on-result (f h payload)
  (declare (ignore f))
  (let ((r (zcatch (proto-decode-result payload) nil)))
    (unless r (return-from fleet-fleet-on-result nil))
    (let* ((gd (tui-app-gpus-of (fleet-host-info h)))
           (ng (length gd))
           (gkeys (loop for gi below +fleet-max-gpu-rows+
                        collect (and (< gi ng) (tui-bfmt 16 "" "{s}.u" (tui-gpu-desc-prefix (nth gi gd))))))
           (nb (proto-rframe-nb r))
           ;; only the last +tui-hist+ buckets stay in the rings: start the
           ;; rings where Zig's pushes of the earlier ones would leave them
           (skip (max 0 (- nb +tui-hist+))))
      (dolist (hh (list* (fleet-host-h-cpu h) (fleet-host-h-ram h) (fleet-host-h-watts h)
                         (coerce (fleet-host-h-gpu h) 'list)))
        (tui-hist-clear hh)
        (setf (tui-hist-head hh) (mod skip +tui-hist+)))
      (loop for i from skip below nb
            do (let ((lk (let ((i i))
                           (lambda (name)
                             (let ((s (proto-rframe-find r name)))
                               (when (and s (/= (proto-bucket-n s i) 0))
                                 (/ (f64 (proto-bucket-avg s i))
                                    (f64 (if (zerop (proto-rseries-scale s)) 1 (proto-rseries-scale s))))))))))
                 (tui-hist-push (fleet-host-h-cpu h) (funcall lk "cpu"))
                 (loop for gi below +fleet-max-gpu-rows+ for key in gkeys
                       do (tui-hist-push (svref (fleet-host-h-gpu h) gi) (and key (funcall lk key))))
                 (tui-hist-push (fleet-host-h-ram h) (fleet-ram-pct lk))
                 (tui-hist-push (fleet-host-h-watts h) (tui-power-total (tui-app-power-of (fleet-host-info h) lk))))))
    ;; the newest live value, so the rings end where the meters are
    (when (fleet-host-have h) (fleet-push-hist h))
    (setf (fleet-host-filled h) t)))

(defun fleet-fleet-mark-dups (f)
  "Hide every host that reports the same name as an earlier, visible one.
Run over all hosts after each info frame, so the earlier entry wins
whichever host answers first."
  (let ((hosts (fleet-fleet-hosts f)))
    (loop for h across hosts for i from 0
          do (unless (fleet-host-dup h)
               (let ((name (tui-info-get (fleet-host-info h) "host")))
                 (when name
                   (loop for j below i
                         do (let ((o (svref hosts j)))
                              (unless (fleet-host-dup o)
                                (let ((on (tui-info-get (fleet-host-info o) "host")))
                                  (when (and on (string= on name))
                                    ;; hidden for good: drop its connection, and a
                                    ;; reconnect in progress (its info is kept from
                                    ;; the last connection)
                                    (setf (fleet-host-dup h) t)
                                    (let ((cn (fleet-host-conn h))) (when cn (proto-conn-deinit cn)))
                                    (setf (fleet-host-conn h) nil)
                                    (when (>= (fleet-host-pend-fd h) 0) (sys-close (fleet-host-pend-fd h)))
                                    (setf (fleet-host-pend-fd h) -1)
                                    (let ((r (fleet-host-res h))) (when r (fleet-resolve-abandon r)))
                                    (setf (fleet-host-res h) nil
                                          (fleet-host-reconnect-at-ns h) 0
                                          (fleet-host-state h) :idle)
                                    (return))))))))))))

(defun fleet-fleet-on-directory (h p)
  (let* ((r (make-codec-reader p))
         (d (fleet-host-dir h)))
    (codec-reader-int r 4)
    (let ((n (codec-reader-int r 2)))
      (tui-dir-reset d n)
      (dotimes (i n)
        (let ((ok nil))
          (unwind-protect
               (let* ((name (proto-read-str16 r))
                      (scale (codec-reader-int r 4)))
                 (tui-dir-set d i name scale)
                 (setf ok t))
            (unless ok (tui-dir-keep d i))))))))

(defun fleet-fleet-on-live (h p)
  (let* ((r (make-codec-reader p))
         (tm (codec-reader-int r 8 t))
         (n (codec-reader-int r 2))
         (vals (tui-dir-vals (fleet-host-dir h))))
    (dotimes (i n)
      (let ((v (codec-reader-int r 4 t)))
        (when (< i (length vals))
          (setf (aref vals i) (if (= v +proto-none+) +missing+ v)))))
    (setf (fleet-host-last-t h) tm
          (fleet-host-have h) t
          (fleet-host-live-seen h) t)
    (fleet-push-hist h)))

(defun fleet-push-hist (h)
  "Append the current values to the host's history rings."
  (let ((d (fleet-host-dir h)))
    (tui-hist-push (fleet-host-h-cpu h) (tui-dir-get d "cpu"))
    (let* ((gd (tui-app-gpus-of (fleet-host-info h))) (ng (length gd)))
      (dotimes (i +fleet-max-gpu-rows+)
        (tui-hist-push (svref (fleet-host-h-gpu h) i)
                       (if (< i ng)
                           (tui-dir-get d (tui-bfmt 32 "" "{s}.u" (tui-gpu-desc-prefix (nth i gd))))
                           nil))))
    (tui-hist-push (fleet-host-h-ram h) (fleet-ram-pct d))
    (tui-hist-push (fleet-host-h-watts h) (tui-power-total (tui-app-power-of (fleet-host-info h) d)))))

(defun fleet-ram-pct (look)
  (let ((u (tui-look-get look "mem.used")))
    (unless u (return-from fleet-ram-pct nil))
    (let ((tt (tui-look-get look "mem.total")))
      (unless tt (return-from fleet-ram-pct nil))
      (if (> tt 0) (/ (* 100 u) tt) nil))))

;;; ---------------------------------------------------------------- drawing

(declaim (inline fleet-th))
(defun fleet-th () *btheme-cur*)
(defun fleet-st (k) (term-style :fg k))
(defun fleet-title-st () (term-style :fg (btheme-theme-title (fleet-th)) :bold t))
(defun fleet-hi-st () (term-style :fg (btheme-theme-hi-fg (fleet-th)) :bold t))
(defun fleet-gtext () (fleet-st (btheme-theme-graph-text (fleet-th))))
(defun fleet-warn-st () (fleet-st (graph-grad-e (btheme-theme-available (fleet-th)))))
(defun fleet-pct-style (p)
  (if (null p)
      (fleet-st (btheme-theme-inactive-fg (fleet-th)))
      (fleet-st (graph-grad-at (btheme-theme-cpu (fleet-th)) (/ p 100)))))

(defstruct (fleet-rect (:constructor make-fleet-rect (x y w h)))
  (x 0 :type fixnum) (y 0 :type fixnum) (w 0 :type fixnum) (h 0 :type fixnum))

;;; Writes clipped to a rectangle; a write starting outside it counts in
;;; the screen's clipped count (the layout test requires none).
(defstruct (fleet-reg (:constructor make-fleet-reg (s r)))
  s r)

(defun fleet-reg-put (g x y ch sty)
  (let ((r (fleet-reg-r g)) (s (fleet-reg-s g)))
    (if (or (>= x (fleet-rect-w r)) (>= y (fleet-rect-h r)))
        (incf (term-screen-clipped s))
        (term-screen-put s (+ (fleet-rect-x r) x) (+ (fleet-rect-y r) y) ch sty))
    nil))

(defun fleet-reg-text (g x y str sty)
  (let ((r (fleet-reg-r g)) (s (fleet-reg-s g)))
    (cond ((zerop (length str)) 0)
          ((or (>= x (fleet-rect-w r)) (>= y (fleet-rect-h r)))
           (incf (term-screen-clipped s))
           0)
          (t (term-screen-text s (+ (fleet-rect-x r) x) (+ (fleet-rect-y r) y) str sty (- (fleet-rect-w r) x))))))

(defun fleet-reg-text-r (g end y str sty)
  (let ((n (tui-ulen str)))
    (unless (or (zerop n) (> n end))
      (fleet-reg-text g (- end n) y str sty))
    nil))

(defun fleet-reg-sub (g x y w h)
  (let* ((r (fleet-reg-r g))
         (cx (min x (fleet-rect-w r)))
         (cy (min y (fleet-rect-h r))))
    (make-fleet-reg (fleet-reg-s g)
                    (make-fleet-rect (+ (fleet-rect-x r) cx) (+ (fleet-rect-y r) cy)
                                     (min w (- (fleet-rect-w r) cx)) (min h (- (fleet-rect-h r) cy))))))

(defun fleet-reg-graph-at (g x y w h src o)
  (let ((r (fleet-reg-r g)) (s (fleet-reg-s g)))
    (cond ((or (zerop w) (zerop h)) nil)
          ((or (> (+ x w) (fleet-rect-w r)) (> (+ y h) (fleet-rect-h r)))
           (incf (term-screen-clipped s)))
          (t (graph-draw s (+ (fleet-rect-x r) x) (+ (fleet-rect-y r) y) w h src o)))
    nil))

(defun fleet-reg-meter (g x w pct grad)
  (let ((r (fleet-reg-r g)) (s (fleet-reg-s g)))
    (cond ((zerop w) nil)
          ((or (> (+ x w) (fleet-rect-w r)) (zerop (fleet-rect-h r)))
           (incf (term-screen-clipped s)))
          (t (graph-meter s (+ (fleet-rect-x r) x) (fleet-rect-y r) w pct
                          :grad grad :empty (btheme-theme-meter-bg (fleet-th)))))
    nil))

(defun fleet-frame (s r col)
  (let ((g (make-fleet-reg s r))
        (w (fleet-rect-w r)) (h (fleet-rect-h r)))
    (when (or (< w 2) (< h 2)) (return-from fleet-frame nil))
    (let ((b (fleet-st col))
          (rd (btheme-opts-rounded *btheme-opts*)))
      (fleet-reg-put g 0 0 (if rd #x256D #x250C) b)
      (fleet-reg-put g (1- w) 0 (if rd #x256E #x2510) b)
      (fleet-reg-put g 0 (1- h) (if rd #x2570 #x2514) b)
      (fleet-reg-put g (1- w) (1- h) (if rd #x256F #x2518) b)
      (loop for x from 1 below (1- w)
            do (fleet-reg-put g x 0 #x2500 b)
               (fleet-reg-put g x (1- h) #x2500 b))
      (loop for y from 1 below (1- h)
            do (fleet-reg-put g 0 y #x2502 b)
               (fleet-reg-put g (1- w) y #x2502 b)))))

;;; A tag's segments: a list of (text . style).
(defun fleet-tag-width (segs)
  (+ 2 (loop for sg in segs sum (tui-ulen (car sg)))))

(defun fleet-tag (s r x y col segs)
  "\"┐text┌\" in row y of r at column x; skipped when it does not fit."
  (let ((w (fleet-tag-width segs)))
    (when (or (< x 1) (> (+ x w 1) (fleet-rect-w r)) (= w 2)) (return-from fleet-tag 0))
    (let ((g (make-fleet-reg s r))
          (bottom (> y 0))
          (cx (1+ x)))
      (fleet-reg-put g x y (if bottom #x2518 #x2510) (fleet-st col))
      (dolist (sg segs) (incf cx (fleet-reg-text g cx y (car sg) (cdr sg))))
      (fleet-reg-put g cx y (if bottom #x2514 #x250C) (fleet-st col))
      w)))

(defun fleet-tag-r (s r end y col segs)
  (let ((w (fleet-tag-width segs)))
    (if (< end (1+ w)) 0 (fleet-tag s r (- end w) y col segs))))

(defun fleet-paint-theme (s)
  (let ((fg (btheme-theme-main-fg (fleet-th)))
        (bgk (btheme-theme-main-bg (fleet-th)))
        (bg-on (btheme-opts-background *btheme-opts*))
        (sts (term-screen-back-st s)))
    (dotimes (i (length sts))
      (let ((st (aref sts i)))
        (when (zerop (term-ink-kind (term-style-fg st))) (setf st (term-style-with-fg st fg)))
        (when (and bg-on (zerop (term-ink-kind (term-style-bg st)))) (setf st (term-style-with-bg st bgk)))
        (setf (aref sts i) st)))))

(defun fleet-box-ink (i)
  (let ((tt (fleet-th)))
    (case (mod i 4)
      (0 (btheme-theme-cpu-box tt))
      (1 (btheme-theme-mem-box tt))
      (2 (btheme-theme-net-box tt))
      (t (btheme-theme-proc-box tt)))))

(defparameter +fleet-superscript+ (vector "¹" "²" "³" "⁴" "⁵" "⁶" "⁷" "⁸" "⁹"))

;;; Smallest card that shows CPU, RAM and the info line (border included):
;;; below it the view scrolls instead of squeezing the cards.
(defconstant +fleet-card-min+ 5)

(defun fleet-grid-for (w h n scroll)
  ;; columns: in a short pane (under 24 rows) the hosts sit side by side,
  ;; as many as get 32 columns each, like the host view's strip; otherwise
  ;; two on wide screens, or when one column would leave boxes shorter
  ;; than their content
  (let ((g (make-fleet-grid :footer (>= h 12))))
    (setf (fleet-grid-avail g) (if (fleet-grid-footer g) (1- h) h))
    (setf (fleet-grid-cols g)
          (cond ((zerop n) 1)
                ((< h 24) (max 1 (min (floor w 32) n)))
                ((and (>= n 2) (or (>= w 160) (and (>= w 100) (< (floor (fleet-grid-avail g) n) 6)))) 2)
                (t 1)))
    (setf (fleet-grid-rows g) (ceiling n (fleet-grid-cols g)))
    (setf (fleet-grid-vis g) (fleet-grid-rows g))
    (when (and (> (fleet-grid-rows g) 0) (< (floor (fleet-grid-avail g) (fleet-grid-rows g)) +fleet-card-min+))
      ;; a short pane that scrolls gets a footer row for the "more" counts
      (when (and (not (fleet-grid-footer g)) (>= h 4))
        (setf (fleet-grid-footer g) t
              (fleet-grid-avail g) (1- h)))
      (setf (fleet-grid-vis g) (max 1 (min (floor (fleet-grid-avail g) +fleet-card-min+) (fleet-grid-rows g)))))
    (setf (fleet-grid-first g) (min scroll (- (fleet-grid-rows g) (fleet-grid-vis g))))
    g))

(defun fleet-draw (f s status hits)
  "The whole fleet view: boxes in a grid, then the footer (or STATUS).
Clickable things (cards, the footer's keys and \"more\" counts) go to HITS."
  (let* ((vis (remove-if #'fleet-host-dup (fleet-fleet-hosts f)))
         (nv (length vis))
         (sw (term-screen-w s)) (sh (term-screen-h s))
         (g (fleet-grid-for sw sh nv (fleet-fleet-scroll f)))
         (y 0))
    (setf (fleet-fleet-grid f) g
          (fleet-fleet-scroll f) (fleet-grid-first g))
    (dotimes (vi (fleet-grid-vis g))
      (let* ((ri (+ (fleet-grid-first g) vi))
             (bh (fleet-grid-row-h g vi))
             (first (* ri (fleet-grid-cols g)))
             (in-row (min (fleet-grid-cols g) (- nv first)))
             (x 0))
        (dotimes (ci in-row)
          (let ((bw (+ (floor sw in-row) (if (< ci (mod sw in-row)) 1 0)))
                (h (svref vis (+ first ci))))
            (fleet-host-box s (make-fleet-rect x y bw bh) h (+ first ci))
            (when hits (tui-hits-add hits x y bw bh (cons :host (fleet-host-idx h))))
            (incf x bw)))
        (incf y bh)))
    ;; footer
    (when (fleet-grid-footer g)
      (let* ((fy (1- sh))
             (up (fleet-grid-above g))
             (down (fleet-grid-below g nv))
             ;; only while there is something to scroll to; kept in view (the
             ;; other hints, or a status message, give way to them)
             (more (list (tui-hint (if (> up 0) (tui-bfmt 24 "" "▲ {d} more" up) "") :act (cons :nav :page-up))
                         (tui-hint (if (> down 0) (tui-bfmt 24 "" "▼ {d} more" down) "") :act (cons :nav :page-down)))))
        (if (> (length status) 0)
            (tui-hint-line s fy sw
                           (coerce (cons (tui-hint status :st (fleet-st (graph-grad-e (btheme-theme-available (fleet-th)))))
                                         more)
                                   'vector)
                           1 hits)
            (let ((segs (coerce (list* (tui-hint "q quits")
                                       (tui-hint "f host view" :act (tui-act-key #\f))
                                       (tui-hint (tui-bfmt 24 "" "1-{d} open a host"
                                                           (max (min (length (fleet-fleet-hosts f)) 9) 1)))
                                       (tui-hint (tui-bfmt 24 "" "{d} hosts" nv))
                                       ;; past the fleet's max_hosts: counted, never shown
                                       (tui-hint (if (> (fleet-fleet-extra f) 0)
                                                     (tui-bfmt 32 "" "+{d} not shown" (fleet-fleet-extra f))
                                                     ""))
                                       more)
                                'vector)))
              (tui-hint-line s fy sw segs (- (length segs) 2) hits)))))
    (fleet-paint-theme s)
    nil))

(defun fleet-state-label (h)
  "(values text warn)"
  (let ((now (sys-mono-ns)))
    (ecase (fleet-host-state h)
      (:live
       (cond ((and (fleet-host-have h) (fleet-host-live-seen h))
              (let ((age (floor (sat- now (fleet-host-last-frame-ns h)) +fleet-ns-per-s+)))
                (if (> age (* 2 (fleet-host-interval-s h)))
                    (values (tui-bfmt 64 "" "{d}s ago" age) t)
                    (values "live" nil))))
             ((fleet-host-have h) (values "reconnected · waiting…" t))
             (t (values "loading…" nil))))
      (:connecting (values "connecting…" nil))
      (:idle (values (if (fleet-host-have h) "paused" "") nil))
      (:down
       (let ((secs (max 1 (floor (- (+ (sat- (fleet-host-reconnect-at-ns h) now) +fleet-ns-per-s+) 1)
                                 +fleet-ns-per-s+))))
         (values (if (fleet-host-have h)
                     (tui-bfmt 64 "" "lost · retrying in {d}s" secs)
                     (tui-bfmt 64 "" "unreachable, retrying in {d}s" secs))
                 t))))))

(defun fleet-host-box (s r h i)
  (let ((rw (fleet-rect-w r)) (rh (fleet-rect-h r)))
    (when (or (< rw 4) (< rh 2)) (return-from fleet-host-box nil))
    (let* ((col (fleet-box-ink i))
           (num (if (< (fleet-host-idx h) (length +fleet-superscript+)) (svref +fleet-superscript+ (fleet-host-idx h)) ""))
           (name (fleet-host-label h))
           (x 2)
           (pw nil)
           (end (1- rw))
           (d (fleet-host-dir h)))
      (fleet-frame s r col)
      (incf x (fleet-tag s r x 0 col (list (cons num (fleet-hi-st))
                                           (cons (tui-ucut name (sat- rw 6)) (fleet-title-st)))))
      (multiple-value-bind (sl-t sl-warn) (fleet-state-label h)
        (when (fleet-host-have h)
          (setf pw (tui-power-total (tui-app-power-of (fleet-host-info h) d))))
        (when pw
          (let ((tt (tui-bfmt 24 "" "↯{s}" (tui-watts-str pw 16))))
            (when (> end (+ x (tui-ulen tt) 4))
              (setf end (sat- end (fleet-tag-r s r end 0 col (list (cons tt (fleet-st (graph-grad-e (btheme-theme-available (fleet-th))))))))))))
        ;; battery, as the host view shows it: BAT▼ 82% with a short meter
        (when (fleet-host-have h)
          (let ((bp (tui-dir-get d "batt")))
            (when bp
              (let* ((charging (> (or (tui-dir-get d "ac") 0d0) 0))
                     (sym (cond ((and (>= bp 99.5d0) charging) "■") (charging "▲") (t "▼")))
                     (bt (tui-bfmt 24 "" "BAT{s} {d:.0}%" sym bp))
                     (bst (if (and (< bp 20) (not charging)) (fleet-warn-st) (fleet-title-st)))
                     (mw 8))
                (cond
                  ((> end (+ x (tui-ulen bt) mw 3 12))
                   (let* ((w (+ (tui-ulen bt) 1 mw 2))
                          (bx (- end w)))
                     (fleet-tag s r bx 0 col (list (cons bt bst)))
                     (let ((mx (+ bx 1 (tui-ulen bt))))
                       ;; the meter sits inside the tag, before its closing corner
                       (term-screen-put s (+ (fleet-rect-x r) mx) (fleet-rect-y r) 32 +term-plain+)
                       (graph-meter s (+ (fleet-rect-x r) mx 1) (fleet-rect-y r) mw bp
                                    :grad (btheme-theme-cpu (fleet-th)) :empty (btheme-theme-meter-bg (fleet-th))
                                    :reverse t)
                       (term-screen-put s (+ (fleet-rect-x r) mx 1 mw) (fleet-rect-y r) #x250C (fleet-st col)))
                     (setf end bx)))
                  ((> end (+ x (tui-ulen bt) 4 12))
                   (setf end (sat- end (fleet-tag-r s r end 0 col (list (cons bt bst))))))))))
          )
        (when (and (> (length sl-t) 0) (> end (+ x (tui-ulen sl-t) 3)))
          (fleet-tag-r s r end 0 col (list (cons sl-t (if sl-warn (fleet-warn-st) (fleet-gtext))))))
        ;; bottom border: CPU model
        (let ((model (tui-info-get (fleet-host-info h) "cpu")))
          (when (and model (> rh 2) (< *tui-privacy* 2))
            (let ((mc (tui-ucut model (sat- rw 8))))
              (when (> (tui-ulen mc) 4)
                (fleet-tag s r 2 (1- rh) col (list (cons mc (fleet-gtext))))))))
        (let ((in (fleet-reg-sub (make-fleet-reg s r) 1 1 (- rw 2) (- rh 2))))
          (let ((ir (fleet-reg-r in)))
            (when (or (zerop (fleet-rect-w ir)) (zerop (fleet-rect-h ir))) (return-from fleet-host-box nil))
            (unless (fleet-host-have h)
              (let* ((msg (if (> (length sl-t) 0) sl-t "waiting…"))
                     (m (tui-ucut msg (fleet-rect-w ir))))
                (fleet-reg-text in (floor (sat- (fleet-rect-w ir) (tui-ulen m)) 2) (floor (fleet-rect-h ir) 2) m
                                (if sl-warn (fleet-warn-st) (fleet-gtext))))
              (return-from fleet-host-box nil))
            (fleet-body in h)))))))

(defun fleet-body (in h)
  (let* ((d (fleet-host-dir h))
         (gd (tui-app-gpus-of (fleet-host-info h)))
         (ng-all (length gd))
         (ir (fleet-reg-r in))
         (hh (fleet-rect-h ir))
         (iw (fleet-rect-w ir))
         ;; rows by priority: CPU, RAM, info, first GPU, more GPUs
         (has-ram (nth-value 1 (gethash "mem.total" (tui-dir-map d))))
         (want-gpu (min ng-all +fleet-max-gpu-rows+))
         (left hh)
         (y 0)
         (cpu-grad (btheme-theme-cpu (fleet-th))))
    (setf left (sat- left 1)) ; cpu
    (let* ((ram-on (and has-ram (> left 0))))
      (when ram-on (decf left))
      (let ((info-on (> left 0)))
        (when info-on (decf left))
        (setf want-gpu (min want-gpu left))
        (decf left want-gpu)
        ;; spare rows: CPU history above the meters, GPU mirrored below it
        (when (>= left 2)
          (let* ((gh left)
                 (mirror (and (> want-gpu 0) (>= gh 4)))
                 (up-h (if mirror (- gh (floor gh 2)) gh)))
            (fleet-reg-graph-at in 0 0 iw up-h (fleet-host-h-cpu h) (make-graph-opts :grad cpu-grad))
            (when mirror
              (fleet-reg-graph-at in 0 up-h iw (- gh up-h) (svref (fleet-host-h-gpu h) 0)
                                  (make-graph-opts :grad cpu-grad :dir :down)))
            ;; labels over the graph's left edge
            (fleet-reg-text in 0 0 "cpu" (fleet-gtext))
            (when mirror (fleet-reg-text in 0 (1- gh) "gpu" (fleet-gtext)))
            (setf y gh)))
        ;; CPU ■■■■■■ 42% ⣀⣤⣶ 66°C
        (let* ((tc (tui-dir-get d "t.cpu"))
               (right (if tc (tui-bfmt 16 "" "{d:.0}°C" tc) "")))
          (fleet-meter-row (fleet-reg-sub in 0 y iw 1) "CPU" (tui-dir-get d "cpu") (fleet-host-h-cpu h) right cpu-grad)
          (incf y))
        (dotimes (gi want-gpu)
          (let* ((g (nth gi gd))
                 (pre (tui-gpu-desc-prefix g))
                 (amd (eq (tui-gpu-desc-kind g) :amd))
                 (used (tui-dir-get d (tui-bfmt 32 "" "{s}.{s}" pre (if amd "vram" "mem"))))
                 (total (tui-dir-get d (tui-bfmt 32 "" "{s}.{s}" pre (if amd "vramt" "memt"))))
                 (right (if (and used total (> total 0))
                            (tui-bfmt 40 "" "{s}/{s}" (tui-human (* used 1048576) "") (tui-human (* total 1048576) ""))
                            ""))
                 (label (if (> ng-all 1) (tui-bfmt 8 "" "GPU{d}" gi) "GPU")))
            (fleet-meter-row (fleet-reg-sub in 0 y iw 1) label (tui-dir-get d (tui-bfmt 32 "" "{s}.u" pre))
                             (svref (fleet-host-h-gpu h) gi) right cpu-grad)
            (incf y)))
        (when ram-on
          (fleet-ram-row (fleet-reg-sub in 0 y iw 1) d)
          (incf y))
        (when info-on (fleet-info-row (fleet-reg-sub in 0 y iw 1) h))))))

(defun fleet-pct-str (pct)
  (if pct (tui-bfmt 8 "" "{d:.0}%" (f64 pct)) "n/a"))

(defun fleet-meter-row (g label pct hist right-in grad)
  "\"LBL ■■■■■■ 42% ⣀⣤⣶ right\": label, meter, %, optional history, right
text (dropped first when narrow)."
  (let* ((w (fleet-rect-w (fleet-reg-r g)))
         (lw (1+ (max (tui-ulen label) 3))))
    (when (< w (+ lw 5))
      (fleet-reg-text g 0 0 label +term-bold+)
      (fleet-reg-text-r g w 0 (fleet-pct-str pct) (fleet-pct-style pct))
      (return-from fleet-meter-row nil))
    (let* ((right (if (< w (+ lw 5 4 (tui-ulen right-in) 1)) "" right-in))
           (rw (if (> (length right) 0) (1+ (tui-ulen right)) 0))
           (room (- w lw 5 rw))
           (spark (if (>= room 24) (floor room 3) 0))
           (mw (sat- room (if (> spark 0) (1+ spark) 0))))
      (fleet-reg-text g 0 0 label +term-bold+)
      (when (> mw 0) (fleet-reg-meter g lw mw pct grad))
      (fleet-reg-text-r g (+ lw mw 5) 0 (fleet-pct-str pct) (fleet-pct-style pct))
      (when (> spark 0)
        (fleet-reg-graph-at g (+ lw mw 6) 0 spark 1 hist
                            (make-graph-opts :top 100d0 :color :value :grad grad
                                             :baseline (btheme-theme-inactive-fg (fleet-th)))))
      (when (> (length right) 0) (fleet-reg-text-r g w 0 right +term-plain+)))))

(defun fleet-mem-inks ()
  "vitals' four memory kinds in the theme's hues (as the btop mem box)."
  (let* ((tt (fleet-th))
         (u (graph-grad-e (btheme-theme-used tt)))
         (cc (graph-grad-e (btheme-theme-cached tt)))
         (comp (term-ink-rgb (floor (+ (term-ink-r8 u) (term-ink-r8 cc)) 2)
                             (floor (+ (term-ink-g8 u) (term-ink-g8 cc)) 2)
                             (floor (+ (term-ink-b8 u) (term-ink-b8 cc)) 2))))
    (vector u (graph-grad-e (btheme-theme-available tt)) comp (graph-grad-m (btheme-theme-cached tt)))))

(defun fleet-ram-row (g d)
  "RAM ■■■■■■■■ 33% 20.4G/62.7G with app / wired / comp / cache stacked."
  (let ((total (tui-dir-get d "mem.total")))
    (unless total (return-from fleet-ram-row nil))
    (let* ((map (tui-dir-map d))
           (comp-name (cond ((nth-value 1 (gethash "mem.comp" map)) "mem.comp")
                            ((nth-value 1 (gethash "zram.mem" map)) "zram.mem")
                            (t nil)))
           (v (vector (or (tui-dir-get d "mem.app") 0d0)
                      (or (tui-dir-get d "mem.wired") 0d0)
                      (if comp-name (or (tui-dir-get d comp-name) 0d0) 0d0)
                      0d0)))
      ;; hosts without the split: everything used is "app"
      (when (and (= (svref v 0) 0) (= (svref v 1) 0))
        (setf (svref v 0) (or (tui-dir-get d "mem.used") 0d0)))
      (let* ((free (or (tui-dir-get d "mem.free") 0d0))
             (rest (zmax 0d0 (- total (svref v 0) (svref v 1) (svref v 2) free))))
        (setf (svref v 3) (zmin (or (tui-dir-get d "mem.cache") rest) rest))
        (let* ((used (+ (svref v 0) (svref v 1) (svref v 2)))
               (pct (/ (* 100 used) (zmax total 1d0)))
               (w (fleet-rect-w (fleet-reg-r g)))
               (right (tui-bfmt 40 "" "{s}/{s}" (tui-human (* used 1048576) "") (tui-human (* total 1048576) ""))))
          (when (< w (+ 4 5 4 (tui-ulen right) 1)) (setf right ""))
          (let* ((rw (if (> (length right) 0) (1+ (tui-ulen right)) 0))
                 (bw (sat- w (+ 4 5 rw)))
                 (inks (fleet-mem-inks)))
            (fleet-reg-text g 0 0 "RAM" +term-bold+)
            (when (> bw 0)
              (let ((acc 0d0) (drawn 0))
                (dotimes (k 4)
                  (incf acc (svref v k))
                  (let ((upto (values (truncate (graph-round (* (graph-clamp01 (/ acc total)) (f64 bw)))))))
                    (loop while (< drawn upto)
                          do (fleet-reg-put g (+ 4 drawn) 0 #x25A0 (term-style :fg (svref inks k)))
                             (incf drawn))))
                (loop while (< drawn bw)
                      do (fleet-reg-put g (+ 4 drawn) 0 #x25A0 (term-style :fg (btheme-theme-meter-bg (fleet-th))))
                         (incf drawn))))
            (when (>= w (+ 4 bw 5))
              (fleet-reg-text-r g (+ 4 bw 5) 0 (tui-bfmt 8 "" "{d:.0}%" pct) (fleet-pct-style pct)))
            (when (> (length right) 0) (fleet-reg-text-r g w 0 right +term-plain+))))))))

(defun fleet-info-row (g h)
  "\"▼ 38K/s ▲ 14K/s · disk 12% · max 76°C · load 11.8\", parts that do not
fit are left out."
  (let ((d (fleet-host-dir h))
        (parts '())
        (rx 0d0) (tx 0d0) (any-net nil) (disk nil) (tmax nil))
    ;; network: physical interfaces only (as the main view's totals)
    (loop for name across (tui-dir-names d)
          do (block one
               (let ((len (length name)))
                 (cond
                   ((starts-with name "n.")
                    (let ((is-rx (ends-with name ".rx")))
                      (when (or (and (not is-rx) (not (ends-with name ".tx"))) (< len 5)) (return-from one))
                      (let ((kind (or (tui-info-get (fleet-host-info h)
                                                    (tui-bfmt 64 "" "if.{s}" (subseq name 2 (- len 3))))
                                      "")))
                        (unless (or (string= kind "ether") (string= kind "wifi")) (return-from one))
                        (let ((v (tui-dir-get d name)))
                          (unless v (return-from one))
                          (setf any-net t)
                          (if is-rx (incf rx (* v 1024)) (incf tx (* v 1024)))))))
                   ((and (starts-with name "d.") (ends-with name ".u"))
                    (let ((u (tui-dir-get d name)))
                      (when u (setf disk (zmax (or disk 0d0) u)))))
                   ((or (starts-with name "t.")
                        (and (> len 3) (ascii-digit-p (char name 1)) (ends-with name ".t")))
                    (let ((tv (tui-dir-get d name)))
                      (when (and tv (> tv 0) (< tv 150))
                        (setf tmax (zmax (or tmax 0d0) tv)))))))))
    (when any-net
      (push (tui-bfmt 48 "" "▼{s} ▲{s}" (tui-human rx "/s") (tui-human tx "/s")) parts))
    (when disk (push (tui-bfmt 48 "" "disk {d:.0}%" disk) parts))
    (when tmax (push (tui-bfmt 48 "" "max {d:.0}°C" tmax) parts))
    (let ((l (tui-dir-get d "load1")))
      (when l (push (tui-bfmt 48 "" "load {d:.1}" l) parts)))
    ;; the busiest process (its name hidden at privacy 2)
    (when (> (fleet-host-top-len h) 0)
      (let ((cpu (fleet-host-top-cpu h)))
        (when cpu
          (push (if (>= *tui-privacy* 2)
                    (tui-bfmt 48 "" "top {d:.0}%" cpu)
                    (tui-bfmt 48 "" "top {s} {d:.0}%" (fleet-host-top-name h) cpu))
                parts))))
    (let ((x 0) (w (fleet-rect-w (fleet-reg-r g))))
      (loop for tx in (nreverse parts) for i from 0
            do (let ((sep (if (> i 0) 3 0)))
                 (unless (> (+ x sep (tui-ulen tx)) w)
                   (when (and (> i 0) (> x 0)) (incf x (fleet-reg-text g x 0 " · " (fleet-gtext))))
                   (incf x (fleet-reg-text g x 0 tx +term-plain+))))))))
