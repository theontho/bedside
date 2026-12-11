;;;; graph.lisp: braille graphs and gradient meters (port of zig/src/graph.zig).
;;;;
;;;; A braille cell holds 2x4 dots, so a graph of w x h cells shows 2w
;;;; samples at 4h levels. Graphs fill the area under the curve (up) or above
;;;; it (down, for mirrored graphs) and colour each cell from a green ->
;;;; yellow -> red gradient, either by its height in the graph or by the
;;;; value in its column.
;;;;
;;;; A graph source (Zig: anything with `at(n, i) ?f32`) is any object with
;;;; a GRAPH-SRC-AT method: (graph-src-at src n i) -> single-float or nil,
;;;; i = 0 oldest of the last n. Functions are sources too.

(in-package :vitals)

(declaim (inline graph-round))
(defun graph-round (x)
  "Zig @round on a double (half away from zero), exact and without consing."
  (declare (type double-float x))
  (if (or (sb-ext:float-nan-p x) (> (abs x) 4.5d15))
      x
      (let* ((tr (ftruncate x)) (d (- x tr)))
        (cond ((>= d 0.5d0) (+ tr 1d0))
              ((<= d -0.5d0) (- tr 1d0))
              (t tr)))))

(declaim (inline graph-clamp01))
(defun graph-clamp01 (x)
  "std.math.clamp(x, 0, 1) on a double (NaN gives 1, as Zig's @min/@max)."
  (declare (type double-float x))
  (cond ((sb-ext:float-nan-p x) 1d0) ((< x 0d0) 0d0) ((> x 1d0) 1d0) (t x)))

(defgeneric graph-src-at (src n i)
  (:documentation "The i-th of the last n values of SRC (0 = oldest), a single-float or nil."))

(defmethod graph-src-at ((src function) n i) (funcall src n i))

;;; Dir enum: :up :down. ColorBy: :height :value.

;;; A three-stop colour gradient (start -> mid -> end), as in btop themes.
(defstruct graph-grad
  (s 0 :type fixnum)
  (m 0 :type fixnum)
  (e 0 :type fixnum))

(defun graph-grad-mix (a b k)
  (declare (type (unsigned-byte 8) a b) (type double-float k))
  (let ((v (+ (f64 a) (* (- (f64 b) (f64 a)) k))))
    (values (truncate (graph-round (cond ((< v 0d0) 0d0) ((> v 255d0) 255d0) (t v)))))))

(defun graph-grad-at (g frac-in)
  "Colour at frac (0..1), quantized to 1/200 steps so neighbouring cells
usually share a style and the diffed output stays small."
  (declare (type graph-grad g))
  (let* ((f (/ (graph-round (* (graph-clamp01 (f64 frac-in)) 200d0)) 200d0))
         (lo (< f 0.5d0))
         (a (if lo (graph-grad-s g) (graph-grad-m g)))
         (b (if lo (graph-grad-m g) (graph-grad-e g)))
         (k (if lo (* f 2) (* (- f 0.5d0) 2))))
    (term-ink-rgb (graph-grad-mix (term-ink-r8 a) (term-ink-r8 b) k)
                  (graph-grad-mix (term-ink-g8 a) (term-ink-g8 b) k)
                  (graph-grad-mix (term-ink-b8 a) (term-ink-b8 b) k))))

;;; btop's default cpu gradient: green -> yellow -> red.
(defparameter +graph-default-grad+
  (make-graph-grad :s (term-ink-rgb #x77 #xca #x9b) :m (term-ink-rgb #xcb #xc0 #x6c) :e (term-ink-rgb #xdc #x4c #x4c)))

(defun graph-gradient (frac) (graph-grad-at +graph-default-grad+ frac))

;;; Background of graph areas (opt-in): a dim grey.
(defconstant +graph-bg+ (logior (ash 3 24) #x24262b))
;;; Unfilled meter cells (btop's default meter_bg).
(defconstant +graph-meter-bg+ (logior (ash 3 24) #x404040))

(declaim (type (simple-array (unsigned-byte 8) (4)) +graph-up-left+ +graph-up-right+))
(sb-ext:defglobal +graph-up-left+ (make-array 4 :element-type '(unsigned-byte 8) :initial-contents '(6 2 1 0)))
(sb-ext:defglobal +graph-up-right+ (make-array 4 :element-type '(unsigned-byte 8) :initial-contents '(7 5 4 3)))

(defun graph-cell (l r dir)
  "Braille cell with the bottom L dots of the left column and R of the right
one filled (:up), or the top ones (:down). l, r in 0..4."
  (declare (type fixnum l r))
  (let ((bits 0))
    (declare (type fixnum bits))
    (dotimes (k (min l 4))
      (setf bits (logior bits (ash 1 (if (eq dir :up) (aref +graph-up-left+ k) (aref +graph-up-left+ (- 3 k)))))))
    (dotimes (k (min r 4))
      (setf bits (logior bits (ash 1 (if (eq dir :up) (aref +graph-up-right+ k) (aref +graph-up-right+ (- 3 k)))))))
    (+ #x2800 bits)))

(defun graph-level (v top h)
  "Dots (0 .. 4h) for value v on a scale of TOP; any positive value shows."
  (if (null v)
      0
      (let ((x v) (top (f64 top)))
        (if (or (not (> top 0d0)) (not (> x 0)))
            0
            (let* ((dots (f64 (* h 4)))
                   (q (/ (f64 x) top))
                   (lv (values (truncate (graph-round (* (graph-clamp01 q) dots))))))
              (max lv 1))))))

(defstruct (graph-opts (:constructor make-graph-opts
                           (&key (top 100d0) (dir :up) (color :height) (grad +graph-default-grad+)
                                 (background nil) (baseline nil))))
  (top 100d0)
  (dir :up)
  ;; :height: each row takes the gradient at its height (btop's main
  ;; graphs); :value: each column takes it at its value (mini graphs).
  (color :height)
  (grad +graph-default-grad+)
  ;; Fill empty cells with the dim background.
  (background nil)
  ;; Draw empty columns of a one-row graph as a dim baseline (an ink or nil).
  (baseline nil))

(defun graph-draw (s x y w h src o)
  "Draw the last 2w samples of SRC into the w x h cells at (x, y)."
  (declare (type term-screen s) (type fixnum x y w h) (type graph-opts o))
  (when (or (zerop w) (zerop h)) (return-from graph-draw nil))
  (let* ((n (* 2 w))
         (top (f64 (graph-opts-top o)))
         (dir (graph-opts-dir o))
         (grad (graph-opts-grad o))
         (bl (graph-opts-baseline o))
         (value-color (eq (graph-opts-color o) :value))
         (st0 (if (graph-opts-background o) (term-style :bg +graph-bg+) 0)))
    (declare (type fixnum n))
    (dotimes (cx w)
      (let* ((vl (graph-src-at src n (* 2 cx)))
             (vr (graph-src-at src n (1+ (* 2 cx))))
             (ll (graph-level vl top h))
             (lr (graph-level vr top h))
             (vmax (zmax (if vl (f64 vl) 0d0) (if vr (f64 vr) 0d0))))
        (declare (type fixnum ll lr))
        (dotimes (r h)
          (let* ((base (if (eq dir :up) (* (- h 1 r) 4) (* r 4)))
                 (fl (min 4 (max 0 (- ll base))))
                 (fr (min 4 (max 0 (- lr base)))))
            (if (and (zerop fl) (zerop fr))
                (let ((base-row (if (eq dir :up) (= r (1- h)) (zerop r))))
                  (if (and bl base-row)
                      (term-screen-put s (+ x cx) (+ y r) (graph-cell 1 1 dir) (term-style :fg bl))
                      (term-screen-put s (+ x cx) (+ y r) 32 st0)))
                (let ((frac (if value-color
                                (if (> top 0) (/ vmax top) 0d0)
                                (/ (f64 (if (eq dir :up) (- h r) (1+ r))) (f64 h)))))
                  (term-screen-put s (+ x cx) (+ y r) (graph-cell fl fr dir)
                                   (term-style-with-fg st0 (graph-grad-at grad frac)))))))))))

(defun graph-meter (s x y w pct &key (grad +graph-default-grad+) (empty +graph-meter-bg+) reverse)
  "A one-row gradient meter of w cells for pct (0..100): filled cell i takes
the gradient colour at (i+1)/w along its length, the rest are EMPTY."
  (if (null pct)
      (term-screen-repeat s x y #x25A0 w (term-style :fg empty))
      (let* ((fw (f64 w))
             (v (f64 pct))
             (cv (cond ((sb-ext:float-nan-p v) 100d0) ((< v 0) 0d0) ((> v 100) 100d0) (t v)))
             (n (values (truncate (graph-round (* (/ cv 100) fw))))))
        (dotimes (i w)
          (let ((pos (/ (+ (f64 i) 1) fw)))
            (if (< i n)
                (term-screen-put s (+ x i) y #x25A0
                                 (term-style :fg (graph-grad-at grad (if reverse (+ (- 1 pos) (/ 1 fw)) pos))))
                (term-screen-put s (+ x i) y #x25A0 (term-style :fg empty))))))))

(defun graph-nice-top (max)
  "Round a positive maximum up to 1, 2 or 5 x 10^k (scales of auto-scaled
graphs, so the labels stay readable and the scale changes rarely)."
  (let ((max (f64 max)))
    (if (not (> max 0))
        1d0
        (let* ((e (zfloor (zlog10 max)))
               (p (graph-pow10 e)))
          (dolist (m '(1d0 2d0 5d0 10d0) (* 10 p))
            (when (>= (* m p) (* max (- 1 1d-12))) (return (* m p))))))))

(defun graph-pow10 (e)
  "std.math.pow(f64, 10, e) for an integral float e."
  (if (infp e)
      (if (> e 0) +inf+ 0d0)
      (let ((k (truncate e)))
        (cond ((> k 308) +inf+)
              ((< k -340) 0d0)
              (t (f64 (expt 10 k)))))))

;;; A slice of samples as a graph source (NaN = missing).
(defstruct (graph-slice (:constructor make-graph-slice (v)))
  (v (make-array 0 :element-type 'single-float) :type (simple-array single-float (*))))

(defun graph-slice-at (z n i)
  (let* ((v (graph-slice-v z)) (len (length v)))
    (if (> n len)
        (if (< i (- n len)) nil (graph-slice-at z len (- i (- n len))))
        (let ((x (aref v (+ (- len n) i))))
          (if (sb-ext:float-nan-p x) nil x)))))

(defmethod graph-src-at ((src graph-slice) n i) (graph-slice-at src n i))
