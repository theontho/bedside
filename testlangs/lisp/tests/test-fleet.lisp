;;;; test-fleet.lisp: unit tests of fleet.lisp (port of the tests in
;;;; zig/src/fleet.zig).

(in-package :vitals)

(defun test-fleet-hosts (&rest pairs)
  (loop for (name addr) on pairs by #'cddr collect (make-config-host :name name :addr addr)))

(defun test-fleet-fake-host (f i kind)
  (let ((h (svref (fleet-fleet-hosts f) i)))
    (when (eql kind #\x)
      (setf (fleet-host-state h) :down
            (fleet-host-reconnect-at-ns h) (+ (sys-mono-ns) (* 4 1000000000)))
      (return-from test-fleet-fake-host nil))
    (let ((names #("cpu" "load1" "t.cpu" "mem.total" "mem.used" "mem.free" "mem.app" "mem.wired" "mem.comp"
                   "mem.cache" "g0.u" "g0.mem" "g0.memt" "g0.t" "g0.pw" "g0.pl" "p.pkg" "d.nvme0n1.u"
                   "n.eno1.rx" "n.eno1.tx"))
          (d (fleet-host-dir h)))
      (tui-dir-reset d (length names))
      (loop for nm across names for k from 0
            do (tui-dir-set d k nm 1)
               (setf (aref (tui-dir-vals d) k) (+ 5 (mod (* k 37) 90))))
      (setf (aref (tui-dir-vals d) 3) 64000)
      (tui-info-set (fleet-host-info h)
                    (if (eql kind #\g)
                        "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
                        "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n"))
      (setf (fleet-host-have h) t
            (fleet-host-live-seen h) t
            (fleet-host-state h) :live
            (fleet-host-last-frame-ns h) (sys-mono-ns))
      (dotimes (k 300) (fleet-push-hist h)))))

(defun test-fleet-screen (w h)
  (let ((s (make-term-screen)))
    (term-screen-resize s w h)
    s))

(deftest fleet-layout-writes-stay-inside-the-screen ()
  (let ((f (fleet-fleet-init (test-fleet-hosts "local" "/nonexistent" "gpu-box" "127.0.0.1:1"
                                               "nas" "127.0.0.1:2" "away" "127.0.0.1:3"))))
    (test-fleet-fake-host f 0 #\g)
    (test-fleet-fake-host f 1 #\g)
    (tui-info-set (fleet-host-info (svref (fleet-fleet-hosts f) 1)) "host=gpu-box2\ngpu.g0=RTX 3090\n")
    (test-fleet-fake-host f 2 #\n)
    (test-fleet-fake-host f 3 #\x)
    (dolist (sz '((200 55) (120 40) (80 24) (40 60) (60 40) (30 20) (20 5) (160 12) (100 10)))
      (let ((s (test-fleet-screen (first sz) (second sz))))
        (setf (term-screen-clipped s) 0)
        (fleet-draw f s "" nil)
        (check= (list sz 0) (list sz (term-screen-clipped s)))))
    (fleet-fleet-deinit f)))

(defun test-fleet-feed (f h frames)
  "Append FRAMES ((type . payload) ...) to the host's connection buffer
(fd -1 when it has none) and drain them."
  (unless (fleet-host-conn h) (setf (fleet-host-conn h) (make-proto-conn -1)))
  (let ((b (make-codec-buf)))
    (loop for (ty . p) in frames
          do (codec-buf-int b 4 (1+ (length p)))
             (codec-buf-byte b (if (characterp ty) (char-code ty) ty))
             (codec-buf-bytes b p))
    (let ((cn (fleet-host-conn h)))
      (replace (proto-conn-in cn) (codec-buf-items b) :start1 (proto-conn-len cn))
      (incf (proto-conn-len cn) (codec-buf-len b))))
  (fleet-fleet-drain f h)
  (let ((c2 (fleet-host-conn h)))
    (when c2 (setf (proto-conn-len c2) 0 (proto-conn-start c2) 0))))

(defun test-fleet-drop-conns (f)
  ;; fd -1: nothing to close
  (loop for h across (fleet-fleet-hosts f) do (setf (fleet-host-conn h) nil)))

(defun test-fleet-live-payload ()
  (let ((b (make-codec-buf)))
    (codec-buf-int b 8 1)
    (codec-buf-int b 2 0)
    (codec-buf-items b)))

(deftest fleet-duplicate-mid-drain-stops-reading ()
  (let ((f (fleet-fleet-init (test-fleet-hosts "local" "/x" "mac" "/y")))
        (live (test-fleet-live-payload)))
    (tui-info-set (fleet-host-info (svref (fleet-fleet-hosts f) 0)) "host=mac\n")
    ;; the info frame closes the connection; the live frames behind it must
    ;; not be read
    (setf (fleet-host-conn (svref (fleet-fleet-hosts f) 1)) (make-proto-conn -100))
    (test-fleet-feed f (svref (fleet-fleet-hosts f) 1) (list (cons #\I "host=mac\n") (cons #\L live) (cons #\L live)))
    (let ((h (svref (fleet-fleet-hosts f) 1)))
      (check (and (fleet-host-dup h) (null (fleet-host-conn h)) (not (fleet-host-have h)))))
    (test-fleet-drop-conns f)))

(deftest fleet-survives-hostile-and-truncated-frames ()
  (let* ((f (fleet-fleet-init (test-fleet-hosts "local" "/x"
                                                "h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9h\xc3\xa9" "/y")))
         (h (svref (fleet-fleet-hosts f) 0))
         (names '("cpu" "n.rx" "n.tx" "d.u" "g0.u" "g0.pw" "t.cpu" "mem.total" "mem.used" "load1"))
         (d (make-codec-buf))
         (l (make-codec-buf)))
    (codec-buf-int d 4 1)
    (codec-buf-int d 2 (length names))
    (dolist (n names) (proto-str16 d n) (codec-buf-int d 4 1))
    (codec-buf-int l 8 +max-i64+)
    (codec-buf-int l 2 (length names))
    (dotimes (i (length names)) (codec-buf-int l 4 (if (evenp i) +max-i32+ (1+ +min-i32+))))
    (let ((info "host=\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\nint=1\ninterval=1e300\ngpu.=x\ngpu.g0=G\nif.=ether\ncpu=\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\xe2\x82\xac\n"))
      (test-fleet-feed f h (list (cons #\I info) (cons #\D (codec-buf-items d)) (cons #\L (codec-buf-items l)))))
    (dolist (sz '((120 40) (50 20) (23 9)))
      (fleet-draw f (test-fleet-screen (first sz) (second sz)) "" nil))
    ;; a cut directory keeps only whole entries
    (let ((s (test-fleet-screen 23 9)))
      (loop for cut from 1 below (codec-buf-len d)
            do (test-fleet-feed f h (list (cons #\D (subseq (codec-buf-items d) 0 cut)) (cons #\L (codec-buf-items l))))
               (loop for n across (tui-dir-names (fleet-host-dir h)) do (check (stringp n)))
               (term-screen-clear s)
               (fleet-draw f s "" nil)))
    (test-fleet-drop-conns f)))

(defun test-fleet-rep (s n)
  (apply #'bstr-concat (make-list n :initial-element s)))

(deftest fleet-top-process-name-cut-on-a-character-boundary ()
  ;; regression: ucut counted characters, so 20 x "Ä" (40 bytes) overran
  ;; the 32-byte top_name
  (let* ((f (fleet-fleet-init (test-fleet-hosts "local" "/x")))
         (h (svref (fleet-fleet-hosts f) 0)))
    (loop for (name want) in (list (list (test-fleet-rep "\u{c4}" 20) (test-fleet-rep "\u{c4}" 16))
                                   (list (test-fleet-rep "\u{20ac}" 20) (test-fleet-rep "\u{20ac}" 10))
                                   (list (test-fleet-rep "\u{1f600}" 9) (test-fleet-rep "\u{1f600}" 8))
                                   (list (test-fleet-rep "a" 40) (test-fleet-rep "a" 32))
                                   (list (bstr-concat (test-fleet-rep "x" 31) "\u{c4}") (test-fleet-rep "x" 31))
                                   (list "short \u{c4}" "short \u{c4}"))
          do (let ((p (zfmt "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t{s}\t\n" name)))
               (test-fleet-feed f h (list (cons #\P p)))
               (check= want (subseq (fleet-host-top-name h) 0 (fleet-host-top-len h)))))
    (test-fleet-drop-conns f)))

(deftest fleet-duplicates-do-not-depend-on-info-order ()
  ;; regression (RC3): the later entry's info arriving first left both shown
  (dolist (order '((0 1 2) (1 0 2) (2 1 0) (1 2 0)))
    (let ((f (fleet-fleet-init (test-fleet-hosts "local" "/x" "mac" "/y" "other" "/z")))
          (names #("host=mac\n" "host=mac\n" "host=gpu-box\n")))
      (dolist (i order)
        (test-fleet-feed f (svref (fleet-fleet-hosts f) i) (list (cons #\I (svref names i)))))
      (let ((hs (fleet-fleet-hosts f)))
        (check (and (not (fleet-host-dup (svref hs 0))) (fleet-host-dup (svref hs 1)) (not (fleet-host-dup (svref hs 2)))))
        (check (null (fleet-host-conn (svref hs 1)))))
      (test-fleet-drop-conns f))))

(deftest fleet-hides-a-host-with-the-name-of-an-earlier-one ()
  (let ((f (fleet-fleet-init (test-fleet-hosts "local" "/x" "mac" "/y"))))
    (tui-info-set (fleet-host-info (svref (fleet-fleet-hosts f) 0)) "host=mac\n")
    (tui-info-set (fleet-host-info (svref (fleet-fleet-hosts f) 1)) "host=mac\n")
    (fleet-fleet-mark-dups f)
    (check (and (not (fleet-host-dup (svref (fleet-fleet-hosts f) 0))) (fleet-host-dup (svref (fleet-fleet-hosts f) 1))))))

(deftest fleet-reconnected-host-not-live-before-its-first-live-frame ()
  ;; regression: established() marked the host live with the old values
  (sys-ignore-sigpipe)
  (let* ((f (fleet-fleet-init (test-fleet-hosts "gpu-box" "127.0.0.1:1")))
         (h (svref (fleet-fleet-hosts f) 0)))
    (test-fleet-fake-host f 0 #\g)
    (check= "live" (fleet-state-label h))
    (let ((fds (net-socketpair)))
      (check fds)
      (unwind-protect
           (progn
             (fleet-fleet-lost f h)
             (fleet-fleet-established f h (first fds))
             (multiple-value-bind (tx warn) (fleet-state-label h)
               (check (string/= tx "live"))
               (check warn))
             (fleet-fleet-on-live h (test-fleet-live-payload))
             (check= "live" (fleet-state-label h)))
        (sys-close (second fds))
        (fleet-fleet-deinit f)))))

(defun test-fleet-sockaddr-in6-loopback (port)
  (let ((sa (make-octets 28)))
    (if +sys-is-macos+
        (setf (aref sa 0) 28 (aref sa 1) +af-inet6+)
        (setf (aref sa 0) +af-inet6+ (aref sa 1) 0))
    (setf (aref sa 2) (ldb (cl:byte 8 8) port) (aref sa 3) (ldb (cl:byte 8 0) port))
    (setf (aref sa 23) 1)
    sa))

(deftest fleet-tries-every-address-of-a-host ()
  ;; regression: fleet used the first getaddrinfo result only; a name
  ;; resolving to ::1 first failed while the daemon listened on 127.0.0.1
  (let ((ls (make-instance 'sb-bsd-sockets:inet-socket :type :stream :protocol :tcp)))
    (unwind-protect
         (progn
           (sb-bsd-sockets:socket-bind ls #(127 0 0 1) 0)
           (sb-bsd-sockets:socket-listen ls 4)
           (let* ((port (nth-value 1 (sb-bsd-sockets:socket-name ls)))
                  (f (fleet-fleet-init (test-fleet-hosts "x" "localhost:1")))
                  (h (svref (fleet-fleet-hosts f) 0)))
             ;; a closed port on ::1 (or no IPv6 at all), then the listener
             (setf (fleet-fleet-open- f) t
                   (fleet-host-addrs h) (vector (make-net-addr :family +af-inet6+ :sa (test-fleet-sockaddr-in6-loopback port))
                                                (make-net-addr :family +af-inet+ :sa (net-sockaddr-in '(127 0 0 1) port)))
                   (fleet-host-n-addrs h) 2
                   (fleet-host-addr-i h) 0
                   (fleet-host-state h) :connecting)
             (fleet-fleet-connect-next f h)
             (let ((until (+ (sys-mono-ns) (* 3 1000000000))))
               (loop while (and (null (fleet-host-conn h)) (not (eq (fleet-host-state h) :down))
                                (< (sys-mono-ns) until))
                     do (let ((pf (fleet-fleet-fds f)))
                          (when (null pf) (return))
                          (fleet-fleet-handle f (nth-value 1 (net-poll (map 'vector #'car pf) (map 'vector #'cdr pf) 100))))))
             (check (fleet-host-conn h))
             (check= :live (fleet-host-state h))
             (check= 1 (fleet-host-addr-i h))
             (fleet-fleet-deinit f)))
      (sb-bsd-sockets:socket-close ls))))

(deftest fleet-lookups-run-off-the-ui-thread ()
  (let ((f (fleet-fleet-init (test-fleet-hosts "a" "127.0.0.1:1" "b" "127.0.0.1:2"))))
    (fleet-fleet-open f)
    (let ((until (+ (sys-mono-ns) (* 5 1000000000)))
          (hs (fleet-fleet-hosts f)))
      (loop while (and (or (not (eq (fleet-host-state (svref hs 0)) :down))
                           (not (eq (fleet-host-state (svref hs 1)) :down)))
                       (< (sys-mono-ns) until))
            do (let ((pf (fleet-fleet-fds f)))
                 (fleet-fleet-handle f (nth-value 1 (net-poll (map 'vector #'car pf) (map 'vector #'cdr pf) 20)))
                 (fleet-fleet-tick f)))
      ;; port 1 and 2 on localhost refuse: both down, lookups taken
      (check= :down (fleet-host-state (svref hs 0)))
      (check (null (fleet-host-res (svref hs 0))))
      ;; closing with a lookup in flight abandons it
      (setf (fleet-host-reconnect-at-ns (svref hs 1)) 1)
      (fleet-fleet-tick f)
      (fleet-fleet-close f)
      (check (null (fleet-host-res (svref hs 1)))))))

(defun test-fleet-screen-line (s y)
  (let* ((w (term-screen-w s)) (buf (make-octets (* 4 (max w 1)))) (n 0))
    (dotimes (x w)
      (let ((np (term-utf8-encode (aref (term-screen-back-ch s) (+ (* y w) x)) buf n)))
        (when np (setf n np))))
    (octets->bstr buf 0 n)))

(deftest fleet-scroll-math ()
  ;; every host reachable, cards never squeezed
  (let ((sizes '((40 80) (80 24) (120 40) (200 60) (50 100) (60 40) (100 10) (30 5))))
    (dolist (n '(1 16 40 100))
      (dolist (sz sizes)
        (let ((g0 (fleet-grid-for (first sz) (second sz) n 0)))
          (check (and (>= (fleet-grid-vis g0) 1) (<= (fleet-grid-vis g0) (fleet-grid-rows g0))))
          (check (and (>= (* (fleet-grid-rows g0) (fleet-grid-cols g0)) n)
                      (< (* (1- (fleet-grid-rows g0)) (fleet-grid-cols g0)) n)))
          ;; the rows shown share the space exactly
          (check= (fleet-grid-avail g0) (loop for r below (fleet-grid-vis g0) sum (fleet-grid-row-h g0 r)))
          (if (fleet-grid-scrolls g0)
              (progn
                ;; scrolling instead of squeezing: every card gets card_min
                (when (>= (fleet-grid-avail g0) +fleet-card-min+)
                  (check (>= (fleet-grid-row-h g0 (1- (fleet-grid-vis g0))) +fleet-card-min+)))
                (check (fleet-grid-footer g0))
                (check= 0 (fleet-grid-above g0))
                (check (> (fleet-grid-below g0 n) 0))
                ;; scrolled to the end: the last host is shown, nothing below
                (let ((ge (fleet-grid-for (first sz) (second sz) n (ash 1 20))))
                  (check= (- (fleet-grid-rows ge) (fleet-grid-vis ge)) (fleet-grid-first ge))
                  (check= 0 (fleet-grid-below ge n))
                  (check (> (fleet-grid-above ge) 0))
                  ;; above + shown + below = every host, at every offset
                  (loop for sc from 0 to (fleet-grid-first ge)
                        do (let* ((g (fleet-grid-for (first sz) (second sz) n sc))
                                  (shown (- (min n (* (+ (fleet-grid-first g) (fleet-grid-vis g)) (fleet-grid-cols g)))
                                            (* (fleet-grid-first g) (fleet-grid-cols g)))))
                             (check= n (+ (fleet-grid-above g) shown (fleet-grid-below g n)))))))
              (progn
                (check= 0 (fleet-grid-below g0 n))
                (when (>= (fleet-grid-avail g0) (* +fleet-card-min+ (fleet-grid-rows g0)))
                  (check (>= (fleet-grid-row-h g0 (1- (fleet-grid-vis g0))) +fleet-card-min+)))))))))
  ;; one host never scrolls; a hundred do where one column holds few
  (check (not (fleet-grid-scrolls (fleet-grid-for 80 24 1 0))))
  (check (not (fleet-grid-scrolls (fleet-grid-for 200 60 16 0))))
  (let ((g (fleet-grid-for 80 24 100 0)))
    (check= 1 (fleet-grid-cols g))
    (check= 4 (fleet-grid-vis g))) ; 23 rows / 5
  (check= 96 (fleet-grid-first (fleet-grid-for 80 24 100 99)))
  (check= 2 (fleet-grid-cols (fleet-grid-for 200 60 100 0))))

(deftest fleet-scrolls-past-16-hosts ()
  ;; counts only when there is more, cards clickable
  (let ((hosts (loop for i below 100 collect (make-config-host :name (zfmt "h{d}" i) :addr "/nonexistent"))))
    (dolist (n '(1 16 40 100))
      (let ((f (fleet-fleet-init (subseq hosts 0 n))))
        (check= 0 (fleet-fleet-extra f))
        (dotimes (i n) (test-fleet-fake-host f i (case (mod i 3) (0 #\g) (1 #\n) (t #\x))))
        (dolist (sz '((40 80) (80 24) (120 40) (200 60)))
          (let ((s (test-fleet-screen (first sz) (second sz))))
            (setf (fleet-fleet-scroll f) 0)
            (loop for sc from 0
                  do (setf (fleet-fleet-scroll f) sc)
                     (term-screen-clear s)
                     (setf (term-screen-clipped s) 0)
                     (let ((hits (make-tui-hits)))
                       (fleet-draw f s "" hits)
                       (check= 0 (term-screen-clipped s))
                       (let* ((g (fleet-fleet-grid f))
                              (foot (test-fleet-screen-line s (1- (term-screen-h s)))))
                         ;; no misleading UI: a count only when it scrolls somewhere
                         (check= (> (fleet-grid-above g) 0) (not (null (search "▲" foot))))
                         (check= (> (fleet-grid-below g n) 0) (not (null (search "▼" foot))))
                         (check (null (search "not shown" foot)))
                         ;; the top-left card is the first host of the first row shown
                         (check= (cons :host (* (fleet-grid-first g) (fleet-grid-cols g))) (tui-hits-at hits 1 1))
                         (when (> (fleet-grid-below g n) 0) (check (tui-hits-has hits (cons :nav :page-down))))
                         (when (> (fleet-grid-above g) 0) (check (tui-hits-has hits (cons :nav :page-up))))
                         ;; a hint is clickable exactly when it is shown whole
                         (check= (not (null (search "f host view" foot))) (tui-hits-has hits (tui-act-key #\f)))
                         (when (or (and (>= sc (fleet-grid-first g)) (> sc 0)) (not (fleet-grid-scrolls g)))
                           (return)))))
            (when (= n 100) (check (fleet-grid-scrolls (fleet-fleet-grid f))))))))))

(deftest fleet-footer-counts-hosts-past-the-cap ()
  ;; regression: hosts past the cap were dropped without a word
  (let* ((n (+ +fleet-max-hosts+ 4))
         (f (fleet-fleet-init (loop repeat n collect (make-config-host :name "h" :addr "/nonexistent"))))
         (s (test-fleet-screen 200 60)))
    (check= 4 (fleet-fleet-extra f))
    (fleet-draw f s "" nil)
    (check (search "+4 not shown" (test-fleet-screen-line s (1- (term-screen-h s)))))))
