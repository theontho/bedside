;;;; tui.lisp: the `vitals` TUI, part 1 (port of zig/src/tui.zig): helpers,
;;;; the data model (histories, directory, info, derived values, power),
;;;; layout, click targets, hints and key parsing. The App, the run loop,
;;;; the classic view and --dump are in tui-app.lisp.
;;;;
;;;; A port of the Python vitals layout (one column on a narrow terminal,
;;;; two on a wide one, graphs that grow with the space) plus history zoom
;;;; and scrollback from the daemon's rollups, a jobs view, host switching
;;;; and a power/cost line. Falls back to sampling locally when no daemon
;;;; runs.

(in-package :vitals)

(defconstant +tui-hist+ 600)

(sb-ext:defglobal +tui-blocks+
    (make-array 9 :element-type '(unsigned-byte 32)
                  :initial-contents '(32 #x2581 #x2582 #x2583 #x2584 #x2585 #x2586 #x2587 #x2588)))
(declaim (type (simple-array (unsigned-byte 32) (9)) +tui-blocks+))

;;; ------------------------------------------------------------ helpers

(defmacro tui-bfmt (cap default fmt &rest args)
  "Zig `std.fmt.bufPrint(&buf, fmt, args) catch default` with a CAP-byte
buffer: the formatted text, or DEFAULT when it does not fit."
  (let ((s (gensym)))
    `(let ((,s (zfmt ,fmt ,@args)))
       (if (<= (length ,s) ,cap) ,s ,default))))

(defun tui-pct-color (p)
  (cond ((null p) +term-dim+)
        ((>= p 85) (term-style-fgc +term-red+))
        ((>= p 60) (term-style-fgc +term-yellow+))
        (t (term-style-fgc +term-green+))))

(defun tui-human (n-in suffix &optional (cap 16))
  "Compact binary size: 7.1G, 512M, 660B (\"?\" when it does not fit CAP bytes)."
  (let ((n (f64 n-in))
        (units #("B" "K" "M" "G" "T")))
    (dotimes (i 5 "?")
      (when (or (< (abs n) 1000) (= i 4))
        (return
          (cond ((= i 0) (tui-bfmt cap "?" "{d:.0}B{s}" n suffix))
                ((< (abs n) 100) (tui-bfmt cap "?" "{d:.1}{s}{s}" n (svref units i) suffix))
                (t (tui-bfmt cap "?" "{d:.0}{s}{s}" n (svref units i) suffix)))))
      (setf n (/ n 1024)))))

(defun tui-watts-str (w &optional (cap 16))
  (if (< w 10)
      (tui-bfmt cap "?" "{d:.1}W" (f64 w))
      (tui-bfmt cap "?" "{d:.0}W" (f64 w))))

(defun tui-utf8-count (s)
  "std.unicode.utf8CountCodepoints: the count, or nil for invalid UTF-8."
  (declare (type string s))
  (let ((i 0) (n 0) (len (length s)))
    (declare (type fixnum i n len))
    (loop while (< i len)
          do (let ((b (char-code (char s i))))
               (if (< b #x80)
                   (incf i)
                   (let ((l (term-utf8-seq-len b)))
                     (when (or (null l) (> (+ i l) len)) (return-from tui-utf8-count nil))
                     (unless (term-utf8-decode s i l) (return-from tui-utf8-count nil))
                     (incf i l)))
               (incf n)))
    n))

(defun tui-ulen (s)
  (or (tui-utf8-count s) (length s)))

;;; Bytes kept of a status line message: a longer one keeps its first
;;; status_max - 3 bytes (cut on a character boundary) and "…" (setStatus).
(defconstant +tui-status-max+ 512)

(defun tui-ucut (s n)
  "The first N codepoints of S (labels cut to a column width without
splitting a UTF-8 sequence; invalid UTF-8 counts bytes)."
  (let ((k 0) (i 0) (len (length s)))
    (loop while (and (< i len) (< k n))
          do (let ((l (or (term-utf8-seq-len (char-code (char s i))) 1)))
               (when (> (+ i l) len) (return))
               (incf i l))
             (incf k))
    (if (= i len) s (subseq s 0 i))))

;;; ------------------------------------------------------------ histories

(defstruct (tui-hist (:constructor make-tui-hist ()))
  (v (make-array +tui-hist+ :element-type 'single-float :initial-element 0f0)
   :type (simple-array single-float (600)))
  (head 0 :type fixnum)
  (len 0 :type fixnum))

(defun tui-hist-copy (h)
  (let ((c (copy-tui-hist h)))
    (setf (tui-hist-v c) (copy-seq (tui-hist-v h)))
    c))

(defun tui-hist-push (h x)
  (setf (aref (tui-hist-v h) (tui-hist-head h)) (if x (f32 x) +nan32+))
  (setf (tui-hist-head h) (mod (1+ (tui-hist-head h)) +tui-hist+))
  (setf (tui-hist-len h) (min (1+ (tui-hist-len h)) +tui-hist+))
  nil)

(defun tui-hist-clear (h)
  (setf (tui-hist-len h) 0 (tui-hist-head h) 0))

(defun tui-hist-at (h n i)
  "i-th of the last n values (0 = oldest); nil if missing."
  (declare (type tui-hist h) (type fixnum n i))
  (let ((len (tui-hist-len h)))
    (if (> n len)
        (let ((pad (- n len)))
          (if (< i pad) nil (tui-hist-at h len (- i pad))))
        (let ((x (aref (tui-hist-v h) (mod (+ (tui-hist-head h) (- +tui-hist+ n) i) +tui-hist+))))
          (if (sb-ext:float-nan-p x) nil x)))))

(defmethod graph-src-at ((src tui-hist) n i) (tui-hist-at src n i))

(defun tui-hist-max (h n)
  (let ((m 0f0) (k (min n (tui-hist-len h))))
    (dotimes (i k m)
      (let ((x (tui-hist-at h k i)))
        (when x (setf m (zmax m x)))))))

;;; A prefix of a zoom bucket array as a graph source (Zig: a slice
;;; app.z.cpu[0..n] in a ZSrc or graph.Slice).
(defstruct (tui-zsrc (:constructor make-tui-zsrc (v len)))
  (v (make-array 0 :element-type 'single-float) :type (simple-array single-float (*)))
  (len 0 :type fixnum))

(defun tui-zsrc-at (z n i)
  (let ((len (tui-zsrc-len z)))
    (if (> n len)
        (if (< i (- n len)) nil (tui-zsrc-at z len (- i (- n len))))
        (let ((x (aref (tui-zsrc-v z) (+ (- len n) i))))
          (if (sb-ext:float-nan-p x) nil x)))))

(defmethod graph-src-at ((src tui-zsrc) n i) (tui-zsrc-at src n i))

(defun tui-zsrc-max (z n)
  (let* ((m 0f0) (len (tui-zsrc-len z)) (k (min n len)) (v (tui-zsrc-v z)))
    (loop for j from (- len k) below len
          do (let ((x (aref v j))) (unless (sb-ext:float-nan-p x) (setf m (zmax m x)))))
    m))

;;; Lookups (Zig: `look: anytype` with get(name) ?f64): a tui-dir or a
;;; function of the name.
(defgeneric tui-look-get (look name))
(defmethod tui-look-get ((look function) name) (funcall look name))

;;; Per-series history for the btop view (cores, memory parts, disk busy):
;;; a live ring and zoom buckets for each wanted directory name. The
;;; directory only grows, so tracks are only appended (cleared on host switch).
(defstruct (tui-tracks (:constructor make-tui-tracks ()))
  (names (make-array 0 :adjustable t :fill-pointer 0))
  (hist (make-array 0 :adjustable t :fill-pointer 0))
  ;; zoom buckets per track: single-float arrays (empty when absent)
  (z (make-array 0 :adjustable t :fill-pointer 0))
  (map (make-hash-table :test 'equal)))

(defun tui-tracks-init () (make-tui-tracks))

(defun tui-tracks-clear (tr)
  (setf (fill-pointer (tui-tracks-names tr)) 0
        (fill-pointer (tui-tracks-hist tr)) 0
        (fill-pointer (tui-tracks-z tr)) 0)
  (clrhash (tui-tracks-map tr)))

(defun tui-tracks-wanted (name)
  (let ((len (length name)))
    (flet ((sw (p) (starts-with name p)) (ew (p) (ends-with name p)))
      (cond
        ((and (sw "c.") (> len 2) (ascii-digit-p (char name 2))) t)
        ((and (sw "d.") (ew ".u")) t)
        ;; temperatures (btop sparklines): CPU, per core, GPU
        ((or (sw "t.c.") (string= name "t.cpu")) t)
        ((and (> len 2) (member (char name 0) '(#\g #\m)) (ascii-digit-p (char name 1)) (ew ".t")) t)
        ;; GPU memory in use (VRAM/GMEM/SHRD history in the btop GPU box)
        ((and (> len 2) (member (char name 0) '(#\g #\a #\m)) (ascii-digit-p (char name 1))
              (or (ew ".mem") (ew ".vram") (ew ".gtt"))) t)
        (t (and (member name '("mem.used" "mem.avail" "mem.cache" "mem.free" "mem.app" "mem.wired"
                               "mem.comp" "zram.mem" "swap.used") :test #'string=)
                t))))))

(defun tui-tracks-sync (tr names)
  "Add tracks for wanted names new in the directory."
  (loop for name across names
        do (when (and (tui-tracks-wanted name) (not (nth-value 1 (gethash name (tui-tracks-map tr)))))
             (vector-push-extend name (tui-tracks-names tr))
             (vector-push-extend (make-tui-hist) (tui-tracks-hist tr))
             (vector-push-extend (make-array 0 :element-type 'single-float) (tui-tracks-z tr))
             (setf (gethash name (tui-tracks-map tr)) (1- (length (tui-tracks-names tr)))))))

(defun tui-tracks-push (tr look)
  (loop for n across (tui-tracks-names tr)
        for h across (tui-tracks-hist tr)
        do (tui-hist-push h (tui-look-get look n))))

(defun tui-tracks-find (tr name)
  (values (gethash name (tui-tracks-map tr))))

;;; ------------------------------------------------------------ data model

(defconstant +tui-max-gpus+ 4)

;;; Name -> index for the current series directory.
(defstruct (tui-dir (:constructor make-tui-dir ()))
  (names (vector) :type simple-vector)
  (scales (make-array 0 :element-type '(unsigned-byte 32)) :type (simple-array (unsigned-byte 32) (*)))
  (vals (make-array 0 :element-type '(signed-byte 64)) :type (simple-array (signed-byte 64) (*)))
  (map (make-hash-table :test 'equal)))

(defun tui-dir-init () (make-tui-dir))

(defun tui-dir-reset (d n)
  (setf (tui-dir-names d) (make-array n :initial-element "")
        (tui-dir-scales d) (make-array n :element-type '(unsigned-byte 32) :initial-element 1)
        (tui-dir-vals d) (make-array n :element-type '(signed-byte 64) :initial-element +missing+)
        (tui-dir-map d) (make-hash-table :test 'equal :size (max 16 n)))
  nil)

(defun tui-dir-keep (d n)
  "Keep only the first N entries (a directory frame cut short: the names
after it were never set)."
  (setf (tui-dir-names d) (subseq (tui-dir-names d) 0 n)
        (tui-dir-scales d) (subseq (tui-dir-scales d) 0 n)
        (tui-dir-vals d) (subseq (tui-dir-vals d) 0 n)))

(defun tui-dir-set (d i name scale)
  (setf (svref (tui-dir-names d) i) name)
  (setf (aref (tui-dir-scales d) i) (if (zerop scale) 1 scale))
  (setf (gethash name (tui-dir-map d)) i))

(defun tui-dir-get (d name)
  (let ((i (gethash name (tui-dir-map d))))
    (when i
      (let ((v (aref (tui-dir-vals d) i)))
        (if (= v +missing+)
            nil
            (/ (f64 v) (f64 (aref (tui-dir-scales d) i))))))))

(defmethod tui-look-get ((look tui-dir) name) (tui-dir-get look name))

(defun tui-dir-copy (d)
  (let ((c (copy-tui-dir d)))
    (setf (tui-dir-vals c) (copy-seq (tui-dir-vals d)))
    c))

;;; Info text from the daemon or local collector (key=value lines), at most
;;; 8192 bytes.
(defstruct (tui-info (:constructor make-tui-info ()))
  (text "" :type simple-string))

(defun tui-info-set (i text)
  (let ((n (min (length text) 8192)))
    (setf (tui-info-text i) (coerce (subseq text 0 n) 'simple-string))))

(defun tui-info-set-octets (i payload)
  (tui-info-set i (octets->bstr payload 0 (min (length payload) 8192))))

(defun tui-info-get (i key)
  (let* ((s (tui-info-text i)) (len (length s)) (kl (length key)) (start 0))
    (loop
      (when (> start len) (return nil))
      (let* ((nl (or (position #\Newline s :start start) len))
             (eq (position #\= s :start start :end nl)))
        (when (and eq (= (- eq start) kl) (string= s key :start1 start :end1 eq))
          (return (subseq s (1+ eq) nl)))
        (setf start (1+ nl))))))

(defun tui-info-num (i key)
  ;; remote text: non-finite values are treated as absent
  (let ((s (tui-info-get i key)))
    (when s
      (let ((v (zcatch (zparse-float s) nil)))
        (and v (finitep v) v)))))

(defun tui-info-lines (i)
  (split-scalar (tui-info-text i) #\Newline))

;;; Derived values used by panels and graphs, computed from any name lookup.
(defstruct tui-derived
  (cpu nil)
  (gpu (make-array +tui-max-gpus+ :initial-element nil))
  (watts nil)
  (ram nil)     ; % of memory used
  (rx nil)      ; bytes/s, physical interfaces
  (tx nil))

(defstruct tui-power-part (label "") (w nil) (limit nil))
(defstruct tui-power
  (total nil)
  (label "")
  (parts (make-array 8 :initial-element nil))
  (n 0)
  (note ""))

(defun tui-power-add (p label w limit)
  (when (< (tui-power-n p) 8)
    (setf (svref (tui-power-parts p) (tui-power-n p)) (make-tui-power-part :label label :w w :limit limit))
    (incf (tui-power-n p))))

(defun tui-power-part-list (p)
  (loop for k below (tui-power-n p) collect (svref (tui-power-parts p) k)))

;;; GpuKind: :nvidia :amd :apple. prefix holds at most 8 bytes.
(defstruct tui-gpu-desc (prefix "") (kind :apple) (name ""))

;;; Mode: an index into +tui-mode-span+ (0 live, 1 1h, 2 1d, 3 1w, 4 1mo).
(defconstant +tui-mode-live+ 0)
(defparameter +tui-mode-span+ (vector 0 3600 86400 (* 7 86400) (* 30 86400)))
(defparameter +tui-mode-name+ (vector "live" "1h" "1d" "1w" "1mo"))

(defun tui-zoom-mode (n)
  "`--zoom N` as a mode; nil when N names none."
  (and (integerp n) (<= 0 n 4) n))

;;; ------------------------------------------------------------ layout

;;; What a cached layout depends on; any change re-plans from scratch:
;;; a list (w h host np ng style).

;;; Sticky panel layout: graph height `gh` and the column of each panel are
;;; chosen once per key (size, host, panel set, style). A panel whose height
;;; changes by a line (a power part crossing its threshold, an n/a value)
;;; never moves to the other column: when the cached layout no longer fits,
;;; `gh` shrinks first, and only if even gh = 0 does not fit are panels
;;; reassigned.
(defstruct (tui-layout (:constructor make-tui-layout ()))
  (valid nil)
  (key nil)
  (gh 0 :type fixnum)
  (side (make-array 16 :element-type 'bit :initial-element 0) :type simple-bit-vector))

(defun tui-sum (h n) (loop for k below n sum (aref h k)))

(defun tui-two-col-height (h n)
  (let ((hl 0) (hr 0))
    (dotimes (k n) (if (<= hl hr) (incf hl (aref h k)) (incf hr (aref h k))))
    (max hl hr)))

(defun tui-layout-body (l h n ncol)
  (let ((tt (list 0 0)))
    (dotimes (i n)
      (incf (nth (if (= ncol 1) 0 (aref (tui-layout-side l) i)) tt) (aref h i)))
    (max (first tt) (second tt))))

(defun tui-layout-plan (l key rows ncol measure heights)
  "MEASURE (gh heights) fills panel heights for a graph height and returns
the panel count. Returns the panel count; HEIGHTS are left for the chosen gh."
  (when (and (tui-layout-valid l) (equal (tui-layout-key l) key))
    (let ((gh (tui-layout-gh l)))
      (loop
        (let ((np (funcall measure gh heights)))
          (unless (= np (fourth key)) (return))
          (when (<= (+ (tui-layout-body l heights np ncol) 2) rows)
            (setf (tui-layout-gh l) gh)
            (return-from tui-layout-plan np))
          (when (zerop gh) (return))
          (decf gh)))))
  (let ((gh (max 8 (min 30 (floor rows 3)))) (np 0))
    (loop
      (setf np (funcall measure gh heights))
      (let ((b (if (= ncol 1) (tui-sum heights np) (tui-two-col-height heights np))))
        (when (or (<= (+ b 2) rows) (zerop gh)) (return)))
      (decf gh))
    (let ((hl 0) (hr 0))
      (dotimes (i np)
        (let ((x (aref heights i)))
          (if (or (= ncol 1) (<= hl hr))
              (progn (setf (aref (tui-layout-side l) i) 0) (incf hl x))
              (progn (setf (aref (tui-layout-side l) i) 1) (incf hr x))))))
    (setf (tui-layout-gh l) gh
          (tui-layout-key l) key
          (tui-layout-valid l) t)
    np))

;;; ------------------------------------------------------------ clicks

;;; Nav: :up :down :page-up :page-down :home :end (scrolling that keys, the
;;; wheel, swipes and the "more" counts share).
;;;
;;; Act (what a click does): (:key . code), (:host . index), (:nav . nav) or
;;; :procs (the process list: the wheel scrolls it; a click does nothing).
;;; Compare with EQUAL.

(defun tui-act-key (c) (cons :key (if (characterp c) (char-code c) c)))

(defconstant +tui-hits-max+ 320)

;;; The clickable areas of the last frame, in screen cells. A page taller
;;; than the window is drawn with `dy` rows scrolled away and `clip_h` rows
;;; shown: areas are moved and cut to what is on screen.
(defstruct (tui-hits (:constructor make-tui-hits ()))
  (x (make-array +tui-hits-max+ :element-type 'fixnum :initial-element 0) :type (simple-array fixnum (*)))
  (y (make-array +tui-hits-max+ :element-type 'fixnum :initial-element 0) :type (simple-array fixnum (*)))
  (w (make-array +tui-hits-max+ :element-type 'fixnum :initial-element 0) :type (simple-array fixnum (*)))
  (h (make-array +tui-hits-max+ :element-type 'fixnum :initial-element 0) :type (simple-array fixnum (*)))
  (act (make-array +tui-hits-max+ :initial-element nil) :type simple-vector)
  (n 0 :type fixnum)
  (dy 0 :type fixnum)
  (clip-h most-positive-fixnum :type fixnum))

(defun tui-hits-clear (h)
  (setf (tui-hits-n h) 0 (tui-hits-dy h) 0 (tui-hits-clip-h h) most-positive-fixnum))

(defun tui-hits-add (h x y w hh act)
  "Returns whether any of it is on screen."
  (when (or (zerop w) (zerop hh) (= (tui-hits-n h) +tui-hits-max+)) (return-from tui-hits-add nil))
  (let* ((top (max y (tui-hits-dy h)))
         (bot (min (+ y hh) (min most-positive-fixnum (+ (tui-hits-dy h) (tui-hits-clip-h h))))))
    (when (<= bot top) (return-from tui-hits-add nil))
    (let ((n (tui-hits-n h)))
      (setf (aref (tui-hits-x h) n) x
            (aref (tui-hits-y h) n) (- top (tui-hits-dy h))
            (aref (tui-hits-w h) n) w
            (aref (tui-hits-h h) n) (- bot top)
            (svref (tui-hits-act h) n) act)
      (setf (tui-hits-n h) (1+ n))
      t)))

(defun tui-hits-at (h x y)
  "The topmost area at (x, y): later areas (tags in a border) are on top of
earlier ones (the box)."
  (loop for i from (1- (tui-hits-n h)) downto 0
        do (let ((tx (aref (tui-hits-x h) i)) (ty (aref (tui-hits-y h) i)))
             (when (and (>= x tx) (< x (+ tx (aref (tui-hits-w h) i)))
                        (>= y ty) (< y (+ ty (aref (tui-hits-h h) i))))
               (return (svref (tui-hits-act h) i))))))

(defun tui-hits-has (h act)
  (loop for i below (tui-hits-n h) thereis (equal (svref (tui-hits-act h) i) act)))

;;; A footer hint ("b classic"); with an action it is clickable. `join`: no
;;; " · " before it ("+/- zoom" is "+", "/", "-", " zoom").
(defstruct (tui-hint (:constructor tui-hint (tx &key act join (st +term-dim+))))
  (tx "") (act nil) (join nil) (st +term-dim+))

(defun tui-hint-line (s y w segs pin hits)
  "Hints joined by \" · \" on row y. Hints from PIN on (scroll counts) are
kept in view: when the line is too long they are right-aligned and the
others are cut before them. SEGS is a vector of tui-hint."
  (when (or (>= y (term-screen-h s)) (zerop w)) (return-from tui-hint-line nil))
  (let ((sep " · ") (total 0) (pinned 0) (any nil))
    (loop for sg across segs for i from 0
          do (let ((tx (tui-hint-tx sg)))
               (unless (zerop (length tx))
                 (incf total (+ (tui-ulen tx) (if (and any (not (tui-hint-join sg))) 3 0)))
                 (when (>= i pin) (incf pinned (+ (tui-ulen tx) 3)))
                 (setf any t))))
    (let ((split (and (> total w) (> pinned 0) (< pinned w)))
          (x 0) (first t)
          ;; out of room: nothing more before the pinned part (no hint
          ;; after a gap, no "→" without its "←")
          (full nil))
      (loop for sg across segs for i from 0
            do (block seg
                 (let ((tx (tui-hint-tx sg)))
                   (when (zerop (length tx)) (return-from seg))
                   (when (and split (>= i pin) (< x (+ (- w pinned) 3)))
                     ;; the pinned part starts at its right-aligned place
                     (setf x (+ (- w pinned) 3) first t full nil))
                   (when full (return-from seg))
                   (let ((lim (if (and split (< i pin)) (- w pinned) w)))
                     (when (and (not first) (not (tui-hint-join sg)))
                       ;; no separator without some of the hint after it
                       (when (>= (+ x 3) lim)
                         (setf full t)
                         (return-from seg))
                       (incf x (term-screen-text s x y sep +term-dim+ (- lim x))))
                     (setf first nil)
                     (when (>= x lim)
                       (setf full t)
                       (return-from seg))
                     (let ((n (term-screen-text s x y tx (tui-hint-st sg) (- lim x)))
                           (ul (tui-ulen tx)))
                       (when (and (tui-hint-act sg) hits (= n ul))
                         (tui-hits-add hits x y n 1 (tui-hint-act sg)))
                       (incf x n)
                       (when (< n ul) (setf full t))))))))))

;;; ------------------------------------------------------------ keys

(defconstant +tui-key-pend-max+ 32)
;;; bytes per read of the terminal (a burst of wheel reports is ~16 each)
(defconstant +tui-read-max+ 1024)
;;; lines a wheel step (or a phone swipe's step) scrolls the host view
(defconstant +tui-wheel-lines+ 3)
;;; a lone ESC and the read after it are one sequence within this time
(defconstant +tui-esc-join-ns+ (* 50 1000000))

;;; A mouse report. Coordinates are 0-based cells; wheel events (and the
;;; swipes of phone terminals, which arrive as wheel events) have no
;;; release. ev: :press :release :drag :move :wheel-up :wheel-down :other.
;;; button: 0 left, 1 middle, 2 right (press, release, drag).
(defstruct tui-mouse (ev :other) (button 0) (x 0) (y 0))

(defun tui-mouse-decode (cb x1 y1 released)
  "From the button byte (CB, already minus 32 in legacy reports), 1-based
coordinates and, for SGR, whether the final was 'm'."
  (let ((x (max 0 (1- x1))) (y (max 0 (1- y1))) (btn (logand cb 3)))
    (cond
      ((and (logtest cb 64) (not (logtest cb 128)))
       (make-tui-mouse :ev (case btn (0 :wheel-up) (1 :wheel-down) (t :other)) :x x :y y))
      ((logtest cb 128) (make-tui-mouse :ev :other :x x :y y)) ; buttons 8-11
      ((logtest cb 32) (make-tui-mouse :ev (if (= btn 3) :move :drag) :button btn :x x :y y))
      (released (make-tui-mouse :ev :release :button btn :x x :y y))
      ;; legacy reports say "released" with button 3, not which one
      ((= btn 3) (make-tui-mouse :ev :release :button 0 :x x :y y))
      (t (make-tui-mouse :ev :press :button btn :x x :y y)))))

(defun tui-parse-sgr-mouse (params final)
  "\"<b;x;y\" with final M (press, drag, wheel) or m (release)."
  (when (or (< (length params) 2) (char/= (char params 0) #\<)) (return-from tui-parse-sgr-mouse nil))
  (let ((parts (split-scalar (subseq params 1) #\;)))
    (when (/= (length parts) 3) (return-from tui-parse-sgr-mouse nil))
    (let ((v (mapcar (lambda (p) (zcatch (zparse-int p :u32 10) nil)) parts)))
      (when (some #'null v) (return-from tui-parse-sgr-mouse nil))
      (tui-mouse-decode (first v) (second v) (third v) (char= final #\m)))))

(defun tui-parse-key (b &optional (start 0) (end (length b)))
  "The next key in B[start..end) (non-empty) and its length in bytes:
(values kind data len). KIND :byte (data: the code), :csi (data: (params
. final-code)), :ss3 (data: the final code), :mouse (data: a tui-mouse),
:ignored or :incomplete. Complete CSI and SS3 sequences are one key, so F2
(ESC O Q) is not ESC, O, Q; mouse reports are one key, so their
coordinates are never read as keys."
  (let ((n (- end start)))
    (flet ((at (k) (char-code (char b (+ start k)))))
      (when (/= (at 0) 27) (return-from tui-parse-key (values :byte (at 0) 1)))
      (when (= n 1) (return-from tui-parse-key (values :ignored nil 1)))
      (case (at 1)
        (#.(char-code #\[)
         ;; legacy (X10) mouse: ESC [ M and three bytes, each value + 32
         (when (and (>= n 3) (= (at 2) (char-code #\M)))
           (when (< n 6) (return-from tui-parse-key (values :incomplete nil n)))
           (when (or (< (at 3) 32) (<= (at 4) 32) (<= (at 5) 32))
             (return-from tui-parse-key (values :ignored nil 6)))
           (return-from tui-parse-key
             (values :mouse (tui-mouse-decode (- (at 3) 32) (- (at 4) 32) (- (at 5) 32) nil) 6)))
         (let ((i 2))
           (loop while (and (< i n) (<= #x30 (at i) #x3f)) do (incf i)) ; parameters
           (let ((pend i))
             (loop while (and (< i n) (<= #x20 (at i) #x2f)) do (incf i)) ; intermediates
             (when (= i n) (return-from tui-parse-key (values :incomplete nil n)))
             (if (<= #x40 (at i) #x7e)
                 (let ((params (subseq b (+ start 2) (+ start pend)))
                       (final (at i)))
                   (if (and (> (length params) 0) (char= (char params 0) #\<)
                            (or (= final (char-code #\M)) (= final (char-code #\m))))
                       ;; a malformed report is dropped whole, never typed
                       (let ((m (tui-parse-sgr-mouse params (code-char final))))
                         (if m (values :mouse m (1+ i)) (values :ignored nil (1+ i))))
                       (values :csi (cons params final) (1+ i))))
                 (values :ignored nil i))))) ; broken: drop what was read
        (#.(char-code #\O)
         (let ((i 2))
           (loop while (and (< i n) (or (<= 48 (at i) 57) (= (at i) (char-code #\;)))) do (incf i)) ; modifiers
           (cond ((= i n) (values :incomplete nil n))
                 ((<= #x40 (at i) #x7e) (values :ss3 (if (= i 2) (at i) 0) (1+ i)))
                 (t (values :ignored nil i)))))
        ;; ESC ESC [ C (alt+arrow): the second ESC starts the sequence
        (27 (values :ignored nil 1))
        (t (values :ignored nil 2)))))) ; alt+key

;;; ------------------------------------------------------------ globals

(defvar *tui-dump-spec* nil)
(defvar *tui-dump-zoom* 0)
(defvar *tui-dump-jobs* nil)
;;; --keys STR: keys applied before a --dump screenshot ("\e[B" style
;;; escapes are given literally by the shell)
(defvar *tui-dump-keys* nil)
;;; --scroll N: a --dump screenshot scrolled N card rows (fleet view) or N
;;; rows (a host view page taller than the window)
(defvar *tui-dump-scroll* 0)
;;; --no-mouse or config `mouse = false`: no mouse reporting (the terminal
;;; keeps its own selection and wheel scrollback)
(defvar *tui-no-mouse* nil)
;;; --dump-ansi: the dump keeps its colours (truecolor SGR per style change)
(defvar *tui-dump-ansi* nil)
(defvar *tui-style-override* nil)
;;; Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names
;;; and IP addresses ("host 2", tab number); 2 also hides hardware and OS
;;; identity: CPU/GPU models, interface, disk and volume names.
(defvar *tui-privacy* 0)
;;; --fleet: start in the fleet view
(defvar *tui-fleet-start* nil)

(defun tui-vpn-label ()
  "The label of the tailnet interface's traffic: \"vpn\" at privacy 2,
which hides interface names (and so the VPN product)."
  (if (>= *tui-privacy* 2) "vpn" "tailscale"))

(defun tui-masked (level prefix n real &optional (cap 16))
  "REAL, or \"prefix N\" when privacy is at least LEVEL (CAP: the Zig buffer)."
  (if (< *tui-privacy* level)
      real
      (tui-bfmt cap prefix "{s}{d}" prefix n)))

(defun tui-parse-dump-size (spec)
  "`WxH` for --dump as (w h): at most 900x1000; 0x0 is an empty frame."
  (let ((x (position #\x spec)))
    (when x
      (let ((w (zcatch (zparse-int (subseq spec 0 x) :usize 10) nil))
            (h (zcatch (zparse-int (subseq spec (1+ x)) :usize 10) nil)))
        (when (and w h (<= w 900) (<= h 1000))
          (list w h))))))
