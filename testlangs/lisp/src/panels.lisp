;;;; panels.lisp: the btop view's process and sensors boxes (port of
;;;; zig/src/panels.zig).
;;;;
;;;; Request state (answers from the daemon's `p` / `n` requests, or the
;;;; local collector), key handling and drawing. Requests are sent only while
;;;; a box is on screen and only to daemons that advertise them (`procs=` /
;;;; `sensors=1` info keys), so older daemons never see an unknown request.

(in-package :vitals)

(defconstant +panels-max-rows+ 500)
(defconstant +panels-max-sensors+ 1024)

;;; Hotkeys of the sort keys, in procs key order (cpu mem disk net energy).
(defparameter +panels-sort-keys+ "cmdne")

(defstruct panels-state
  (key :cpu :type keyword)
  (scroll 0 :type fixnum)
  (hdr (make-procs-header) :type procs-header)
  (rows (vector) :type vector)          ; of procs-row
  (nrows 0 :type fixnum)
  (have-procs nil)
  (ents (vector) :type vector)          ; of sensors-entry
  (nents 0 :type fixnum)
  (have-sensors nil)
  (p-req-ns 0 :type integer)
  (s-req-ns 0 :type integer)
  ;; set while drawing: the boxes are on screen (requests are made only then)
  (want-procs nil)
  (want-sensors nil)
  ;; process rows that fit in the box (scroll paging, request size)
  (visible 20 :type fixnum))

(defun panels-state-reset (p)
  "Another host: nothing of the previous one stays."
  (setf (panels-state-nrows p) 0
        (panels-state-nents p) 0
        (panels-state-have-procs p) nil
        (panels-state-have-sensors p) nil
        (panels-state-p-req-ns p) 0
        (panels-state-s-req-ns p) 0
        (panels-state-scroll p) 0
        (panels-state-hdr p) (make-procs-header))
  nil)

(defun panels-text-of (payload)
  (if (stringp payload) (copy-seq payload) (octets->bstr payload)))

(defun panels-state-on-procs (p payload)
  (multiple-value-bind (n hdr rows) (procs-parse (panels-text-of payload) +panels-max-rows+)
    (setf (panels-state-nrows p) n
          (panels-state-hdr p) hdr
          (panels-state-rows p) rows
          (panels-state-have-procs p) t))
  nil)

(defun panels-state-on-sensors (p payload)
  (multiple-value-bind (n ents) (sensors-parse (panels-text-of payload) +panels-max-sensors+)
    (setf (panels-state-nents p) n
          (panels-state-ents p) ents
          (panels-state-have-sensors p) t))
  nil)

(defun panels-state-want-rows (p)
  (min +panels-max-rows+ (max 40 (+ (panels-state-scroll p) (panels-state-visible p) 20))))

(defun panels-state-maybe-request (p cn info interval-s)
  "Ask the daemon for what the visible boxes show: processes every sampling
interval, at least 2 s and at least the daemon's scan interval (`interval=`
in the P header: 4 s on hosts with many processes), sensors every 5 s. Old
daemons (no info key) are never asked."
  (let* ((now (sys-mono-ns))
         (hdr (panels-state-hdr p))
         (iv (procs-header-interval hdr))
         ;; the first answer after a pause has no rates (window=0): ask again
         ;; in 1 s (the daemon rescans at most every `interval` s, so asking
         ;; faster gains nothing)
         (scan-s (if (and (>= iv 1) (<= iv 60)) (values (truncate iv)) 0))
         (every (if (and (panels-state-have-procs p) (= (procs-header-window hdr) 0))
                    1000000000
                    (* (max interval-s 2 scan-s) 1000000000))))
    (when (and (panels-state-want-procs p) (panels-supports-procs info)
               (or (zerop (panels-state-p-req-ns p)) (>= (sat- now (panels-state-p-req-ns p)) every)))
      (setf (panels-state-p-req-ns p) now)
      (let ((b (make-octets 8)) (n (panels-state-want-rows p)))
        (setf (aref b 0) 4
              (aref b 4) (char-code #\p)
              (aref b 5) (procs-key-index (panels-state-key p))
              (aref b 6) (ldb (byte 8 0) n)
              (aref b 7) (ldb (byte 8 8) n))
        (handler-case (proto-conn-send cn b) (error () nil))))
    (when (and (panels-state-want-sensors p) (panels-supports-sensors info)
               (or (zerop (panels-state-s-req-ns p)) (>= (sat- now (panels-state-s-req-ns p)) (* 5 1000000000))))
      (setf (panels-state-s-req-ns p) now)
      (let ((b (make-octets 5)))
        (setf (aref b 0) 1 (aref b 4) (char-code #\n))
        (handler-case (proto-conn-send cn b) (error () nil))))
    nil))

(defun panels-state-local-refresh (p sc pw col sample cpu-w)
  "Standalone TUI: the same answers from an in-process scanner and collector."
  (let ((b (make-codec-buf)))
    (when (panels-state-want-procs p)
      (when (eq (panels-state-key p) :net) (procs-scanner-want-net sc (sys-mono-ns)))
      ;; every refresh on small hosts (as before); at the long period on
      ;; hosts with many processes, re-sorting the last scan in between when
      ;; the key or the scroll position changed
      (let* ((now0 (sys-mono-ns))
             (scan (or (<= (procs-scanner-period-ns sc) +procs-period-small-ns+)
                       (= (procs-scanner-window-s sc) 0)
                       (procs-scanner-due sc now0 (* 100 1000000)))))
        (when scan (procs-scanner-scan sc now0 (procs-power-mean-take pw cpu-w)))
        (when (or scan (zerop (panels-state-p-req-ns p)))
          (setf (panels-state-p-req-ns p) now0)
          (handler-case (procs-scanner-write sc b :key (panels-state-key p) :n (panels-state-want-rows p))
            (zig-error () (return-from panels-state-local-refresh nil)))
          (panels-state-on-procs p (codec-buf-items b)))))
    (let ((now (sys-mono-ns)))
      (when (and (panels-state-want-sensors p)
                 (or (zerop (panels-state-s-req-ns p)) (>= (sat- now (panels-state-s-req-ns p)) (* 5 1000000000))))
        (setf (panels-state-s-req-ns p) now)
        (codec-buf-clear b)
        (codec-buf-bytes b "t=0\n\n")
        (handler-case (collect-collector-sensor-list col b sample)
          (zig-error () (return-from panels-state-local-refresh nil)))
        (panels-state-on-sensors p (codec-buf-items b))))
    nil))

(defun panels-state-on-key (p k info)
  "A key for the boxes; true when handled. Sort keys the host does not offer
do nothing (they are not shown either)."
  (let ((i (and (integerp k) (< k 256) (position (code-char k) +panels-sort-keys+))))
    (when i
      (let ((key (procs-key-of-index i)))
        (unless (panels-has-key info key) (return-from panels-state-on-key nil))
        (setf (panels-state-key p) key
              (panels-state-scroll p) 0
              (panels-state-p-req-ns p) 0)
        t))))

(defun panels-state-scroll-by (p n)
  "Scroll the process list by N rows (negative: up)."
  (let ((max (panels-state-max-scroll p)))
    (setf (panels-state-scroll p) (max 0 (min (+ (panels-state-scroll p) n) max))
          (panels-state-p-req-ns p) 0))
  nil)

(defun panels-state-max-scroll (p)
  (let* ((hdr (panels-state-hdr p))
         (total (max (sat- (procs-header-procs hdr) (procs-header-unreadable hdr)) (panels-state-nrows p))))
    (sat- (min total +panels-max-rows+) (panels-state-visible p))))

(defun panels-supports-procs (info)
  (let ((v (tui-info-get info "procs")))
    (and v (> (length v) 0))))

(defun panels-supports-sensors (info)
  (and (tui-info-get info "sensors") t))

(defun panels-has-key (info k)
  (let ((name (procs-key-name k)))
    (and (member name (split-scalar (or (tui-info-get info "procs") "") #\,) :test #'string=) t)))

;;; ---------------------------------------------------------------- drawing

(defun panels-rate (v)
  "A byte rate for a column headed \"/s\": \"1.2M\", \"0\" (24-byte buffer)."
  (cond ((null v) "-")
        ((< v 0.5d0) "0")
        (t (tui-human v "" 24))))

(defun panels-trim-start (s)
  (let ((i (position #\Space s :test-not #'char=)))
    (if i (subseq s i) "")))

(defun panels-args-tail (name args)
  "The command line without what the name already says: arguments after
argv[0] when argv[0] is the program itself, else argv[0]'s base name and the
arguments."
  ;; a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
  (when (and (> (length args) 0) (char= (char args 0) #\/) (> (length name) 0))
    (let ((pos 0))
      (loop
        (let ((at (search name args :start2 pos)))
          (unless at (return))
          (let ((end (+ at (length name))))
            (when (and (> at 0) (char= (char args (1- at)) #\/)
                       (or (= end (length args)) (char= (char args end) #\Space)))
              (when (or (null (position #\Space args :end at))
                        (search ".app/" args :end2 at))
                (return-from panels-args-tail (panels-trim-start (subseq args end))))))
          (setf pos (1+ at))))))
  (let* ((sp (or (position #\Space args) (length args)))
         (argv0 (subseq args 0 sp))
         (slash (position #\/ argv0 :from-end t)))
    (unless slash (return-from panels-args-tail args))
    (let ((base (subseq argv0 (1+ slash)))
          (rest (panels-trim-start (subseq args sp))))
      ;; macOS truncates p_comm to 16 bytes
      (if (or (string= base name) (and (>= (length name) 15) (starts-with base name)))
          rest
          (subseq args (- (length argv0) (length base)))))))

(defun panels-is-sort-col (c k)
  (case k
    (:cpu (eq c :cpu))
    (:mem (eq c :mem))
    (:disk (eq c :disk))
    (:net (eq c :net))
    (:energy (eq c :energy))
    (t nil)))

(defun panels-proc-box (app r)
  "The process box: a header row and one row per process, sorted by the
chosen key; the sort keys the host offers are tags in the top border, the
scroll position in the bottom one."
  (let* ((s (tui-app-scr app))
         (pv (tui-app-pv app))
         (info (tui-app-info app))
         (rx (btop-rect-x r)) (ry (btop-rect-y r)) (rw (btop-rect-w r)) (rh (btop-rect-h r)))
    (setf (panels-state-want-procs pv) t)
    ;; the wheel over the box scrolls the list
    (setf (tui-app-procs-on-screen app) (tui-hits-add (tui-app-hits app) rx ry rw rh :procs))
    (let* ((col (btheme-theme-proc-box *btheme-cur*))
           (in (btop-box s r col "" "proc")))
      ;; sort keys, right-aligned in the top border: "c cpu" with the hotkey
      ;; lit; narrower: "c▼ m d"; narrower still: only the active key. The
      ;; title ("proc", 8 columns with its corner) is never overwritten.
      (let ((full-w 0) (short-w 0))
        (dotimes (i 5)
          (let ((k (procs-key-of-index i)))
            (when (panels-has-key info k)
              (let ((act (if (eq (panels-state-key pv) k) 1 0)))
                (incf full-w (+ 2 2 (length (svref +procs-key-names+ i)) act))
                (incf short-w (+ 2 1 act))))))
        (let* ((title-w 9)
               (mode (cond ((<= (+ full-w title-w) rw) 2) ((<= (+ short-w title-w) rw) 1) (t 0)))
               (end (sat- rw 1)))
          (loop for i from 4 downto 0
                do (let ((k (procs-key-of-index i)))
                     (when (panels-has-key info k)
                       (let ((active (eq (panels-state-key pv) k)))
                         (unless (and (= mode 0) (not active))
                           (let* ((kb (string (char +panels-sort-keys+ i)))
                                  (segs (list (btop-seg kb (btop-hi-st))
                                              (btop-seg (cond ((= mode 2)
                                                                 (tui-bfmt 16 "" " {s}{s}" (svref +procs-key-names+ i)
                                                                           (if active "▼" "")))
                                                                (active "▼")
                                                                (t ""))
                                                          (if active (btop-title-st) (btop-inactive))))))
                             (when (< end (+ title-w (btop-tag-width segs))) (return))
                             (let ((w (btop-tag-r s r end 0 col segs nil)))
                               (when (zerop w) (return))
                               ;; a click on the tag sorts as its key does
                               (tui-hits-add (tui-app-hits app) (- (+ rx end) w) ry w 1
                                             (tui-act-key (char +panels-sort-keys+ i)))
                               (decf end w))))))))))
      (let* ((inr (btop-reg-r in))
             (iw (btop-rect-w inr))
             (ih (btop-rect-h inr)))
        (when (or (< iw 14) (< ih 2)) (return-from panels-proc-box nil))
        (unless (panels-state-have-procs pv)
          (let ((m (or (tui-app-loading-msg app) "loading…")))
            (btop-reg-text in (floor (sat- iw (tui-ulen m)) 2) (floor ih 2) (tui-ucut m iw) +term-plain+))
          (return-from panels-proc-box nil))
        (setf (panels-state-visible pv) (- ih 1))
        (when (> (panels-state-scroll pv) (panels-state-max-scroll pv))
          (setf (panels-state-scroll pv) (panels-state-max-scroll pv)))
        (let* ((hdr (panels-state-hdr pv))
               (rows (panels-state-rows pv))
               (nrows (panels-state-nrows pv))
               (key (panels-state-key pv))
               (keys (procs-header-keys hdr))
               ;; command lines come only over the Unix socket (proc_args = "local")
               (any-args (loop for i below nrows thereis (> (length (procs-row-args (aref rows i))) 0)))
               (net-data (loop for i below nrows
                               thereis (let ((row (aref rows i))) (or (procs-row-rx row) (procs-row-tx row)))))
               ;; columns (right to left priority: what is dropped first when narrow)
               (want (vector (list :pid 8 t) ; Linux pids reach 7 digits
                             (list :user 9 (and (= *tui-privacy* 0) (>= iw 66)))
                             (list :cpu 6 t)
                             (list :mem 7 t)
                             (list :disk 8 (svref keys 2))
                             (list :net 8 (and (svref keys 3) (or net-data (eq key :net))))
                             (list :energy 7 (svref keys 4))))
               (on (map 'vector (lambda (x) (and (third x) t)) want))
               (name-min 14))
          (loop
            (let ((used 0) (dropped nil))
              (dotimes (i 7) (when (svref on i) (incf used (second (svref want i)))))
              (when (<= (+ used name-min) iw) (return))
              (dolist (dc '(:user :net :disk :energy :pid :mem))
                (dotimes (i 7)
                  (let ((x (svref want i)))
                    (when (and (eq (first x) dc) (svref on i) (not (panels-is-sort-col dc key)))
                      (setf (svref on i) nil dropped t)
                      (return))))
                (when dropped (return)))
              (unless dropped (return))))
          (let* ((fixed (loop for i below 7 when (svref on i) sum (second (svref want i))))
                 (name-w (sat- iw fixed)))
            ;; header row, laid out as the rows are: without the pid column
            ;; the name comes first
            (let ((x 0)
                  (hs (btop-title-st))
                  (prog (if (and (= *tui-privacy* 0) any-args (>= name-w 18)) "Program  Command" "Program")))
              (unless (svref on 0)
                (btop-reg-text in 0 0 prog hs)
                (setf x name-w))
              (dotimes (i 7)
                (when (svref on i)
                  (destructuring-bind (c w on*) (svref want i)
                    (declare (ignore on*))
                    (if (eq c :pid)
                        (progn
                          (btop-reg-text-r in (+ x w -1) 0 "Pid" hs)
                          (incf x w)
                          (btop-reg-text in x 0 prog hs)
                          (incf x name-w))
                        (let ((label (case c
                                       (:user "User") (:cpu "Cpu%") (:mem "Mem") (:disk "Disk/s") (:net "Net/s")
                                       (:energy (if (procs-header-energy-est hdr) "W est" "Watts"))
                                       (t ""))))
                          (if (eq c :user)
                              (btop-reg-text in x 0 label hs)
                              (btop-reg-text-r in (+ x w) 0 label (if (panels-is-sort-col c key) (btop-hi-st) hs)))
                          (incf x w)))))))
            ;; rows
            (let ((y 1) (ri (panels-state-scroll pv)))
              (loop while (and (< y ih) (< ri nrows))
                    do (let ((row (aref rows ri)) (x 0))
                         (unless (svref on 0)
                           (panels-proc-name in 0 y name-w row ri)
                           (setf x name-w))
                         (dotimes (i 7)
                           (when (svref on i)
                             (destructuring-bind (c w on*) (svref want i)
                               (declare (ignore on*))
                               (case c
                                 (:pid
                                  (btop-reg-text-r in (+ x w -1) y (tui-bfmt 24 "" "{d}" (procs-row-pid row)) (btop-gtext))
                                  (incf x w)
                                  (panels-proc-name in x y name-w row ri)
                                  (incf x name-w))
                                 (t
                                  (case c
                                    (:user (btop-reg-text in x y (tui-ucut (procs-row-user row) (- w 1)) (btop-inactive)))
                                    (:cpu (let ((v (procs-row-cpu row)))
                                            (btop-reg-text-r in (+ x w) y
                                                             (cond ((null v) "-")
                                                                   ((>= v 100) (tui-bfmt 24 "" "{d:.0}" v))
                                                                   (t (tui-bfmt 24 "" "{d:.1}" v)))
                                                             (btop-pct-style (and v (zmin v 100d0))))))
                                    (:mem (let ((v (procs-row-mem row)))
                                            (btop-reg-text-r in (+ x w) y (if v (tui-human v "" 24) "-") +term-plain+)))
                                    (:disk (btop-reg-text-r in (+ x w) y
                                                            (if (and (null (procs-row-rd row)) (null (procs-row-wr row)))
                                                                "-"
                                                                (panels-rate (+ (or (procs-row-rd row) 0d0) (or (procs-row-wr row) 0d0))))
                                                            +term-plain+))
                                    (:net (btop-reg-text-r in (+ x w) y
                                                           (if (and (null (procs-row-rx row)) (null (procs-row-tx row)))
                                                               "-"
                                                               (panels-rate (+ (or (procs-row-rx row) 0d0) (or (procs-row-tx row) 0d0))))
                                                           +term-plain+))
                                    (:energy (let ((v (procs-row-watts row)))
                                               (btop-reg-text-r in (+ x w) y
                                                                (cond ((null v) "-")
                                                                      ((>= v 10) (tui-bfmt 24 "" "{d:.1}" v))
                                                                      (t (tui-bfmt 24 "" "{d:.2}" v)))
                                                                +term-plain+))))
                                  (incf x w)))))))
                       (incf y) (incf ri)))
            (when (zerop nrows) (btop-reg-text in 0 1 "no readable processes" (btop-inactive)))
            ;; bottom border: position and what was not readable
            (when (and (not *btop-bare*) (>= rh 3))
              (let* ((total (max (sat- (procs-header-procs hdr) (procs-header-unreadable hdr)) nrows))
                     (first (min (1+ (panels-state-scroll pv)) nrows))
                     (last (min (+ (panels-state-scroll pv) ih -1) nrows))
                     (scrollable (> total (- ih 1)))
                     (pos (if scrollable
                              (tui-bfmt 48 "" "↑↓ {d}-{d}/{d}" first last total)
                              (tui-bfmt 48 "" "{d} processes" total)))
                     (w1 (btop-tag s r 2 (- rh 1) col (list (btop-seg pos (btop-gtext))) t)))
                (when (> (procs-header-unreadable hdr) 0)
                  (let ((tt (tui-bfmt 48 "" "{d} other users' not readable" (procs-header-unreadable hdr))))
                    (when (<= (+ 2 w1 (tui-ulen tt) 6) rw)
                      (btop-tag-r s r (sat- rw 1) (- rh 1) col (list (btop-seg tt (btop-inactive))) t))))))))))
    nil))

(defun panels-proc-name (in x y w row i)
  "Program name, then (privacy off, room left) its command line dimmed.
Privacy 1 hides command lines and users, 2 also program names."
  (when (< w 2) (return-from panels-proc-name nil))
  (let* ((name (cond ((>= *tui-privacy* 2) (tui-bfmt 32 "" "process {d}" (1+ i)))
                     ((> (length (procs-row-name row)) 0) (procs-row-name row))
                     (t "?")))
         (nw (min (tui-ulen name) (- w 1))))
    (btop-reg-text in x y (tui-ucut name nw) +term-plain+)
    (when (or (> *tui-privacy* 0) (zerop (length (procs-row-args row))))
      (return-from panels-proc-name nil))
    (let ((room (sat- w (+ nw 2))))
      (when (< room 6) (return-from panels-proc-name nil))
      (let ((tail (panels-args-tail (procs-row-name row) (procs-row-args row))))
        (when (> (length tail) 0)
          (btop-reg-text in (+ x nw 1) y (tui-ucut tail room) (btop-inactive))))))
  nil)

;;; ---------------------------------------------------------------- sensors

(defun panels-unit-text (e)
  "A reading with its unit, formatted into a 24-byte buffer (\"\" when it
does not fit)."
  (let ((v (sensors-entry-value e))
        (u (sensors-entry-unit e)))
    (cond ((null v) (if (> (length (sensors-entry-text e)) 0) (sensors-entry-text e) "-"))
          ((string= u "C") (tui-bfmt 24 "" "{d:.0}°C" v))
          ((string= u "rpm") (tui-bfmt 24 "" "{d:.0}rpm" v))
          ((string= u "V") (tui-bfmt 24 "" "{d:.2}V" v))
          ((string= u "A") (tui-bfmt 24 "" "{d:.2}A" v))
          ((string= u "W") (if (< (abs v) 10) (tui-bfmt 24 "" "{d:.2}W" v) (tui-bfmt 24 "" "{d:.1}W" v)))
          ((string= u "%") (tui-bfmt 24 "" "{d:.0}%" v))
          ((string= u "min")
           (let ((m (values (truncate (zmax v 0d0)))))
             (tui-bfmt 24 "" "{d}h{d:0>2}m" (floor m 60) (mod m 60))))
          ((string= u "mAh") (tui-bfmt 24 "" "{d:.0}mAh" v))
          ((string= u "Wh") (tui-bfmt 24 "" "{d:.1}Wh" v))
          (t (tui-bfmt 24 "" "{d:.0}" v)))))

(defun panels-value-style (e)
  (let ((v (sensors-entry-value e)))
    (cond ((null v) (btop-inactive))
          ((string= (sensors-entry-unit e) "C") (btop-temp-style v))
          ((let ((m (sensors-entry-max e))) (and m (> m 0)))
           (btop-pct-style (/ (* 100 v) (sensors-entry-max e))))
          (t +term-plain+))))

(defstruct panels-group-span
  (name "" :type string) (first 0 :type fixnum) (n 0 :type fixnum)
  (shown 0 :type fixnum) (max nil) (temps nil))

(defun panels-group-order (pv idx)
  "Sort IDX (entry indices) by group rank, unknown groups by name, then index."
  (let ((ents (panels-state-ents pv))
        (ng (length +sensors-groups+)))
    (sort idx (lambda (a b)
                (let* ((ea (aref ents a)) (eb (aref ents b))
                       (ga (sensors-group-rank (sensors-entry-group ea)))
                       (gb (sensors-group-rank (sensors-entry-group eb))))
                  (cond ((/= ga gb) (< ga gb))
                        ((and (= ga ng) (string/= (sensors-entry-group ea) (sensors-entry-group eb)))
                         (and (string< (sensors-entry-group ea) (sensors-entry-group eb)) t))
                        (t (< a b))))))))

(defun panels-sensors-box (app r)
  "The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
board, power, other, voltage, current) flowing down columns. When not every
reading fits, each group shows its hottest (largest) readings and how many
more it has."
  (let* ((s (tui-app-scr app))
         (pv (tui-app-pv app))
         (col (btheme-theme-cpu-box *btheme-cur*)))
    (setf (panels-state-want-sensors pv) t)
    (let* ((in (btop-box s r col "" "sensors"))
           (inr (btop-reg-r in))
           (iw (btop-rect-w inr))
           (ih (btop-rect-h inr)))
      (when (or (< iw 12) (< ih 1)) (return-from panels-sensors-box nil))
      (unless (panels-state-have-sensors pv)
        (let ((m (or (tui-app-loading-msg app) "loading…")))
          (btop-reg-text in (floor (sat- iw (tui-ulen m)) 2) (floor ih 2) (tui-ucut m iw) +term-plain+))
        (return-from panels-sensors-box nil))
      (when (zerop (panels-state-nents pv))
        (btop-reg-text in 0 0 "no sensors readable on this host" (btop-inactive))
        (return-from panels-sensors-box nil))
      (let* ((ents (panels-state-ents pv))
             (n (panels-state-nents pv))
             (idx (let ((v (make-array n)))
                    (dotimes (i n v) (setf (svref v i) i))))
             (spans (make-array 0 :adjustable t :fill-pointer 0)))
        (setf idx (panels-group-order pv idx))
        (loop for e across idx
              for i from 0
              do (let ((g (sensors-entry-group (aref ents e))))
                   (when (or (zerop (length spans))
                             (string/= (panels-group-span-name (aref spans (1- (length spans)))) g))
                     (when (= (length spans) 32) (return))
                     (vector-push-extend (make-panels-group-span :name g :first i :n 0) spans))
                   (let ((sp (aref spans (1- (length spans))))
                         (ent (aref ents e)))
                     (incf (panels-group-span-n sp))
                     (let ((v (sensors-entry-value ent)))
                       (when (and v (string= (sensors-entry-unit ent) "C"))
                         (setf (panels-group-span-temps sp) t
                               (panels-group-span-max sp) (if (panels-group-span-max sp)
                                                              (zmax (panels-group-span-max sp) v)
                                                              v)))))))
        (let* ((ns (length spans))
               (cw-min 24)
               (ncols (max 1 (min (floor iw cw-min) 6)))
               (cw (floor iw ncols))
               (budget (* ncols ih)))
          ;; too little room for a header and a reading per group: one
          ;; summary line per group (its hottest or largest reading)
          (when (< budget (* 2 ns))
            (loop for sp across spans
                  for gi from 0
                  do (let ((cx (floor gi ih)))
                       (when (>= cx ncols) (return))
                       (let* ((g (btop-reg-sub in (* cx cw) 0 (- cw 1) ih))
                              (gw (btop-rect-w (btop-reg-r g)))
                              (y (mod gi ih))
                              (best nil)
                              (name (panels-group-span-name sp)))
                         (loop for k from (panels-group-span-first sp)
                                 below (+ (panels-group-span-first sp) (panels-group-span-n sp))
                               do (let* ((e (svref idx k)) (ent (aref ents e)) (v (sensors-entry-value ent)))
                                    (when (and v (not (and (panels-group-span-temps sp)
                                                           (string/= (sensors-entry-unit ent) "C"))))
                                      (when (or (null best) (> v (sensors-entry-value (aref ents best))))
                                        (setf best e)))))
                         (btop-reg-text g 0 y name (btop-title-st))
                         (let ((cnt (tui-bfmt 16 "" " {d}" (panels-group-span-n sp))))
                           (when (<= (+ (tui-ulen name) (tui-ulen cnt) 10) gw)
                             (btop-reg-text g (tui-ulen name) y cnt (btop-inactive))))
                         (when best
                           (let ((ent (aref ents best)))
                             (btop-reg-text-r g gw y (panels-unit-text ent) (panels-value-style ent)))))))
            (return-from panels-sensors-box nil))
          ;; one header line per group, then entries round-robin across groups
          (let ((left (sat- budget ns)) (progress t))
            (loop while (and (> left 0) progress)
                  do (setf progress nil)
                     (loop for sp across spans
                           do (when (zerop left) (return))
                              (when (< (panels-group-span-shown sp) (panels-group-span-n sp))
                                (incf (panels-group-span-shown sp))
                                (decf left)
                                (setf progress t)))))
          ;; a group whose header alone would end a column moves to the next one
          (let ((cx 0) (cy 0))
            (loop for sp across spans
                  do (when (>= cx ncols) (return))
                     (when (and (>= (+ cy 1) ih) (> (panels-group-span-shown sp) 0) (> cy 0))
                       (incf cx)
                       (setf cy 0)
                       (when (>= cx ncols) (return)))
                     (let* ((g (btop-reg-sub in (* cx cw) 0 (- cw 1) ih))
                            (gw (btop-rect-w (btop-reg-r g)))
                            (name (panels-group-span-name sp))
                            (sn (panels-group-span-n sp))
                            (shown-max (panels-group-span-shown sp)))
                       ;; header: name, and "+N" / max temperature when entries are hidden
                       (btop-reg-text g 0 cy name (btop-title-st))
                       (when (< shown-max sn)
                         (let ((more (if (and (panels-group-span-temps sp) (panels-group-span-max sp))
                                         (tui-bfmt 32 "" "+{d} max {d:.0}°C" (- sn shown-max) (panels-group-span-max sp))
                                         (tui-bfmt 32 "" "+{d}" (- sn shown-max)))))
                           (when (<= (+ (tui-ulen name) 1 (tui-ulen more)) gw)
                             (btop-reg-text-r g gw cy more (btop-inactive)))))
                       (incf cy)
                       ;; the shown entries: all in order, or the largest values first
                       (let ((pick (subseq idx (panels-group-span-first sp) (+ (panels-group-span-first sp) sn)))
                             (shown 0))
                         (when (< shown-max sn)
                           (setf pick (stable-sort pick #'>
                                                   :key (lambda (e) (or (sensors-entry-value (aref ents e)) -1d9)))))
                         (loop for e across pick
                               for k from 0
                               do (when (= shown shown-max) (return))
                                  (when (>= cy ih)
                                    (incf cx)
                                    (setf cy 0)
                                    (when (>= cx ncols) (return)))
                                  (let* ((gg (btop-reg-sub in (* cx cw) 0 (- cw 1) ih))
                                         (ggw (btop-rect-w (btop-reg-r gg)))
                                         (ent (aref ents e))
                                         (val (panels-unit-text ent))
                                         (label (if (>= *tui-privacy* 2)
                                                    (sys-fmt-cut 32 (zfmt "{s} {d}" name (1+ k)))
                                                    (sensors-entry-label ent)))
                                         (room (sat- ggw (+ (tui-ulen val) 1))))
                                    (btop-reg-text gg 0 cy (tui-ucut label room) +term-plain+)
                                    (btop-reg-text-r gg ggw cy val (panels-value-style ent))
                                    (incf cy)
                                    (incf shown))))))))))
    nil))
