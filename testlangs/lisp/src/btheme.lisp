;;;; btheme.lisp: colours and options for the btop-style view (port of
;;;; zig/src/btheme.zig).
;;;;
;;;; Read from the user's btop setup so the view matches their btop:
;;;; `btop.conf` names a theme (`color_theme`), and theme files hold
;;;; `theme[key]="#rrggbb"` lines. "Default" is btop's built-in palette (its
;;;; values, recorded as data). Only btop.conf options that change what this
;;;; view draws are read.

(in-package :vitals)

(defstruct btheme-theme
  (main-bg 0) (main-fg 0) (title 0) (hi-fg 0) (inactive-fg 0) (graph-text 0)
  (meter-bg 0) (div-line 0) (cpu-box 0) (mem-box 0) (net-box 0) (proc-box 0)
  temp cpu free cached available used download upload process)

(defun btheme-hex (s)
  (let ((v (parse-integer s :radix 16)))
    (term-ink-rgb (ash v -16) (logand (ash v -8) #xFF) (logand v #xFF))))

(defun btheme-g3 (a b c)
  (make-graph-grad :s (btheme-hex a) :m (btheme-hex b) :e (btheme-hex c)))

(defun btheme-default-theme ()
  "btop's built-in \"Default\" theme (a fresh copy)."
  (make-btheme-theme
   :main-bg (btheme-hex "000000") :main-fg (btheme-hex "cccccc") :title (btheme-hex "eeeeee")
   :hi-fg (btheme-hex "b54040") :inactive-fg (btheme-hex "404040") :graph-text (btheme-hex "606060")
   :meter-bg (btheme-hex "404040") :div-line (btheme-hex "303030") :cpu-box (btheme-hex "556d59")
   :mem-box (btheme-hex "6c6c4b") :net-box (btheme-hex "5c588d") :proc-box (btheme-hex "805252")
   :temp (btheme-g3 "4897d4" "5474e8" "ff40b6")
   :cpu (btheme-g3 "77ca9b" "cbc06c" "dc4c4c")
   :free (btheme-g3 "384f21" "b5e685" "dcff85")
   :cached (btheme-g3 "163350" "74e6fc" "26c5ff")
   :available (btheme-g3 "4e3f0e" "ffd77a" "ffb814")
   :used (btheme-g3 "592b26" "d9626d" "ff4769")
   :download (btheme-g3 "291f75" "4f43a3" "b0a9de")
   :upload (btheme-g3 "620665" "7d4180" "dcafde")
   :process (btheme-g3 "80d0a3" "dcd179" "d45454")))

(defparameter +btheme-default-theme+ (btheme-default-theme))

;;; btop.conf options this view follows.
(defstruct btheme-opts
  (background t)      ; theme_background: paint main_bg
  (rounded t)         ; rounded_corners
  (single-graph nil)  ; cpu_single_graph: no lower half
  (invert-lower t)    ; cpu_invert_lower
  (coretemp t)        ; show_coretemp
  (cpu-freq t)        ; show_cpu_freq
  (battery t)         ; show_battery
  (battery-watts t)   ; show_battery_watts
  (net-sync t)        ; net_sync (the initial state of the s toggle)
  (swap-disk t)       ; swap_disk
  (io-stat t)         ; show_io_stat
  (uptime t)          ; show_uptime
  (update-ms 2000))

(defvar *btheme-cur* (btheme-default-theme))
(defvar *btheme-opts* (make-btheme-opts))
;;; Where the theme came from ("Default", a theme file path), for --help/debug.
(defvar *btheme-source* "Default")

(defun btheme-parse-color (v)
  "\"#rrggbb\", \"#gg\" (grey) or \"r g b\" (decimal). Nil for anything
else, including \"\" (unset in the theme)."
  (let ((tt (trim v '(#\Space #\Tab))))
    (cond
      ((and (= (length tt) 7) (char= (char tt 0) #\#))
       (let ((x (zcatch (zparse-int (subseq tt 1) :u32 16) nil)))
         (and x (<= x #xFFFFFF) (term-ink-rgb (ash x -16) (logand (ash x -8) #xFF) (logand x #xFF)))))
      ((and (= (length tt) 3) (char= (char tt 0) #\#))
       (let ((x (zcatch (zparse-int (subseq tt 1) :u8 16) nil)))
         (and x (term-ink-rgb x x x))))
      (t
       (let ((toks (tokenize-any tt (coerce '(#\Space #\Tab) 'string))))
         (when (= (length toks) 3)
           (let ((c (mapcar (lambda (s) (zcatch (zparse-int s :u8 10) nil)) toks)))
             (and (every #'identity c) (term-ink-rgb (first c) (second c) (third c))))))))))

(defparameter +btheme-ink-keys+
  '(("main_bg" . btheme-theme-main-bg) ("main_fg" . btheme-theme-main-fg) ("title" . btheme-theme-title)
    ("hi_fg" . btheme-theme-hi-fg) ("inactive_fg" . btheme-theme-inactive-fg)
    ("graph_text" . btheme-theme-graph-text) ("meter_bg" . btheme-theme-meter-bg)
    ("div_line" . btheme-theme-div-line) ("cpu_box" . btheme-theme-cpu-box)
    ("mem_box" . btheme-theme-mem-box) ("net_box" . btheme-theme-net-box) ("proc_box" . btheme-theme-proc-box)))

(defparameter +btheme-grads+
  '(("temp" . btheme-theme-temp) ("cpu" . btheme-theme-cpu) ("free" . btheme-theme-free)
    ("cached" . btheme-theme-cached) ("available" . btheme-theme-available) ("used" . btheme-theme-used)
    ("download" . btheme-theme-download) ("upload" . btheme-theme-upload) ("process" . btheme-theme-process)))

(defun btheme-avg (a b) (floor (+ a b 1) 2))

(defun btheme-parse-theme (th text)
  "Apply a theme file over TH. Gradients follow btop: an unset mid makes a
two-stop gradient, an unset end a flat colour."
  (let ((stops (make-array (list (length +btheme-grads+) 3) :initial-element nil))
        (seen (make-array (length +btheme-grads+) :initial-element nil)))
    (dolist (raw (split-scalar text #\Newline))
      (let ((line (trim raw '(#\Space #\Tab #\Return))))
        (when (starts-with line "theme[")
          (let ((close (position #\] line)))
            (when close
              (let* ((key (if (>= close 6) (subseq line 6 close) ""))
                     (eq (position #\= line :start close)))
                (when (and (>= close 6) eq)
                  (let* ((val (trim (subseq line (1+ eq)) (list #\Space #\Tab #\" #\')))
                         (col (btheme-parse-color val)))
                    (loop for (f . acc) in +btheme-ink-keys+
                          do (when (and (string= key f) col)
                               (funcall (fdefinition (list 'setf acc)) col th)))
                    (loop for (g . nil) in +btheme-grads+
                          for gi from 0
                          do (when (and (starts-with key g) (> (length key) (length g))
                                        (char= (char key (length g)) #\_))
                               (let* ((part (subseq key (1+ (length g))))
                                      (k (cond ((string= part "start") 0) ((string= part "mid") 1)
                                               ((string= part "end") 2))))
                                 (when k
                                   (setf (aref stops gi k) col)
                                   (setf (aref seen gi) t)))))))))))))
    (loop for (nil . acc) in +btheme-grads+
          for gi from 0
          do (let ((s0 (aref stops gi 0)))
               (when (and (aref seen gi) s0)
                 (let* ((e (or (aref stops gi 2) s0))
                        (m (or (aref stops gi 1)
                               (term-ink-rgb (btheme-avg (term-ink-r8 s0) (term-ink-r8 e))
                                             (btheme-avg (term-ink-g8 s0) (term-ink-g8 e))
                                             (btheme-avg (term-ink-b8 s0) (term-ink-b8 e))))))
                   (funcall (fdefinition (list 'setf acc)) (make-graph-grad :s s0 :m m :e e) th)))))
    th))

(defun btheme-parse-conf (o text)
  "Read btop.conf: returns color_theme and fills the options."
  (let ((theme nil))
    (dolist (raw (split-scalar text #\Newline))
      (let ((line (trim raw '(#\Space #\Tab #\Return))))
        (unless (or (zerop (length line)) (char= (char line 0) #\#))
          (let ((eq (position #\= line)))
            (when eq
              (let* ((key (trim (subseq line 0 eq) '(#\Space #\Tab)))
                     (val (trim (subseq line (1+ eq)) (list #\Space #\Tab #\")))
                     (yes (or (string= val "true") (string= val "True"))))
                (flet ((is (k) (string= key k)))
                  (cond ((is "color_theme") (setf theme val))
                        ((is "theme_background") (setf (btheme-opts-background o) yes))
                        ((is "rounded_corners") (setf (btheme-opts-rounded o) yes))
                        ((is "cpu_single_graph") (setf (btheme-opts-single-graph o) yes))
                        ((is "cpu_invert_lower") (setf (btheme-opts-invert-lower o) yes))
                        ((is "show_coretemp") (setf (btheme-opts-coretemp o) yes))
                        ((is "show_cpu_freq") (setf (btheme-opts-cpu-freq o) yes))
                        ((is "show_battery") (setf (btheme-opts-battery o) yes))
                        ((is "show_battery_watts") (setf (btheme-opts-battery-watts o) yes))
                        ((is "net_sync") (setf (btheme-opts-net-sync o) yes))
                        ((is "swap_disk") (setf (btheme-opts-swap-disk o) yes))
                        ((is "show_io_stat") (setf (btheme-opts-io-stat o) yes))
                        ((is "show_uptime") (setf (btheme-opts-uptime o) yes))
                        ((is "update_ms")
                         (setf (btheme-opts-update-ms o)
                               (zcatch (zparse-int val :u32 10) (btheme-opts-update-ms o))))))))))))
    theme))

(defun btheme-read-small (path cap)
  "Up to CAP bytes of the file at PATH as a byte string, or nil."
  (let ((fd (zcatch (sys-open-read path) nil)))
    (when fd
      (unwind-protect
           (let ((buf (make-octets cap)) (n 0))
             (loop while (< n cap)
                   do (let ((r (zcatch (sys-read fd buf n cap) 0)))
                        (when (<= r 0) (return))
                        (incf n r)))
             (octets->bstr buf 0 n))
        (sys-close fd)))))

(defun btheme-config-dir ()
  (let ((x (sys-getenv "XDG_CONFIG_HOME")))
    (if (and x (> (length x) 0))
        (bstr-concat x "/btop")
        (let ((home (sys-getenv "HOME")))
          (and home (bstr-concat home "/.config/btop"))))))

(defun btheme-load (override)
  "Load options from btop.conf and the theme it names; OVERRIDE (vitals
config `btop_theme`) is a theme name or path that wins over btop.conf."
  (setf *btheme-cur* (btheme-default-theme)
        *btheme-opts* (make-btheme-opts)
        *btheme-source* "Default")
  (let* ((dir (or (btheme-config-dir) ""))
         (name "Default"))
    (when (> (length dir) 0)
      (let ((text (btheme-read-small (bstr-concat dir "/btop.conf") (* 64 1024))))
        (when text
          (let ((n (btheme-parse-conf *btheme-opts* text)))
            (when n (setf name (subseq n 0 (min (length n) 512))))))))
    (when (> (length override) 0) (setf name override))
    (when (or (zerop (length name)) (eql-ignore-case name "Default") (eql-ignore-case name "TTY"))
      (return-from btheme-load nil))
    (let ((text
            (if (position #\/ name)
                (let ((tx (btheme-read-small name (* 64 1024))))
                  (unless tx (return-from btheme-load nil))
                  (setf *btheme-source* name)
                  tx)
                (block found
                  (dolist (d (list dir "/usr/share/btop" "/usr/local/share/btop" "/opt/homebrew/share/btop"))
                    (when (> (length d) 0)
                      (let* ((p (bstr-concat d "/themes/" name ".theme"))
                             (tx (and (<= (length p) 600) (btheme-read-small p (* 64 1024)))))
                        (when tx
                          (setf *btheme-source* p)
                          (return-from found tx)))))
                  (return-from btheme-load nil)))))
      (btheme-parse-theme *btheme-cur* text))))
