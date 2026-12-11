;;;; btop.lisp: btop-style view of the TUI (port of zig/src/btop.zig).
;;;;
;;;; `b` toggles it, `--style btop`, config `style = "btop"`: rounded boxes
;;;; with titles in the border, a large braille CPU graph beside per-core
;;;; rows, memory parts with their own graphs, disks with I/O sparklines and
;;;; used bars, and a mirrored network graph. The look follows btop's; the
;;;; code is written from scratch for vitals' data.
;;;;
;;;; Layout depends on the terminal size only (never on content), so boxes do
;;;; not move between frames: wide (CPU on top, mem | disks | net below),
;;;; medium (CPU on top, mem over disks beside net) and narrow (stacked).

(in-package :vitals)

(defstruct (btop-rect (:constructor make-btop-rect (&key (x 0) (y 0) (w 0) (h 0))))
  (x 0 :type fixnum)
  (y 0 :type fixnum)
  (w 0 :type fixnum)
  (h 0 :type fixnum))

(defun btop-rect-inner (r)
  (if (or (< (btop-rect-w r) 2) (< (btop-rect-h r) 2))
      (make-btop-rect :x (btop-rect-x r) :y (btop-rect-y r))
      (make-btop-rect :x (1+ (btop-rect-x r)) :y (1+ (btop-rect-y r))
                      :w (- (btop-rect-w r) 2) :h (- (btop-rect-h r) 2))))

;;; Kind: :wide :medium :narrow :strip :ticker. wide/medium: cpu on top,
;;; boxes below. narrow: stacked (also the thin sidebar, down to 16
;;; columns). strip: short and wide, the boxes side by side in one row (a
;;; bottom pane). ticker: under 6 rows, unboxed lines.

(defstruct (btop-plan (:constructor make-btop-plan
                          (&key kind (cpu (make-btop-rect)) (mem (make-btop-rect)) (disks (make-btop-rect))
                                (net (make-btop-rect)) (gpu (make-btop-rect)) (power (make-btop-rect))
                                (procs (make-btop-rect)) (sensors (make-btop-rect)) (footer-y 0))))
  kind cpu mem disks net
  ;; h = 0 when absent (no GPU / no power data, or no room when narrow)
  gpu power
  ;; process and sensors boxes (h = 0 when absent or toggled off)
  procs sensors
  (footer-y 0 :type fixnum))

;;; Which boxes exist. `flip` is the `o` key: it turns the process and
;;; sensors boxes off where they are on by default (wide, narrow, strip) and
;;; on where they are off (medium, where they take the net and disks areas).
(defstruct btop-opts has-gpu has-power procs sensors flip)

(defun btop-fits (w h)
  "Smallest terminal the btop view draws on; smaller ones use classic."
  (and (>= w 16) (>= h 2)))

(defun btop-plan (w h has-gpu has-power)
  "Box placement from the terminal size and which boxes exist, never from
their content: a value that adds or drops a line moves nothing, so the
layout is sticky by construction."
  (btop-plan-with w h (make-btop-opts :has-gpu has-gpu :has-power has-power)))

(defun btop-kind-of (w h)
  "The kind of layout a size gets (the `o` key's meaning depends on it)."
  (cond ((< h 6) :ticker)
        ((and (< h 24) (>= w 48)) :strip)
        ((>= w 150) :wide)
        ((>= w 100) :medium)
        ((< h 12) :strip)
        (t :narrow)))

(defun btop-plan-with (w h o)
  (let* ((has-gpu (btop-opts-has-gpu o))
         (has-power (btop-opts-has-power o))
         (flip (btop-opts-flip o))
         (panels (and (or (btop-opts-procs o) (btop-opts-sensors o)) (not has-gpu))))
    (when (< h 6) (return-from btop-plan-with (make-btop-plan :kind :ticker :footer-y h)))
    ;; short panes give the footer row to the boxes
    (let ((avail (if (>= h 12) (- h 1) h)))
      (when (and (< h 24) (>= w 48))
        (return-from btop-plan-with
          (btop-strip-plan w avail has-power (if (and panels (not flip)) o (make-btop-opts)))))
      (when (and (>= w 150) panels (not flip))
        (return-from btop-plan-with (btop-wide-panels w avail o)))
      (let ((bottom (or has-gpu has-power)))
        (when (>= w 100)
          (let* ((wide (>= w 150))
                 (ch (if bottom
                         (max 10 (floor (* avail (if wide 34 32)) 100))
                         (max 10 (min (floor (* avail 45) 100) (- avail 10)))))
                 (rest (- avail ch))
                 (mh (if bottom (floor (* rest 52) 100) rest))
                 (bh (- rest mh))
                 (p (make-btop-plan :kind (if wide :wide :medium) :cpu (make-btop-rect :w w :h ch) :footer-y avail)))
            (if wide
                (let ((mw (floor (* w 27) 100))
                      (dw (floor (* w 30) 100)))
                  (setf (btop-plan-mem p) (make-btop-rect :y ch :w mw :h mh)
                        (btop-plan-disks p) (make-btop-rect :x mw :y ch :w dw :h mh)
                        (btop-plan-net p) (make-btop-rect :x (+ mw dw) :y ch :w (- w mw dw) :h mh)))
                (let ((lw (floor (* w 45) 100))
                      (dh (floor mh 2)))
                  (setf (btop-plan-mem p) (make-btop-rect :y ch :w lw :h (- mh dh))
                        (btop-plan-disks p) (make-btop-rect :y (- (+ ch mh) dh) :w lw :h dh)
                        (btop-plan-net p) (make-btop-rect :x lw :y ch :w (- w lw) :h mh))))
            (let ((by (+ ch mh)))
              (cond ((and has-gpu has-power)
                     (let ((gw (floor (* w 55) 100)))
                       (setf (btop-plan-gpu p) (make-btop-rect :y by :w gw :h bh)
                             (btop-plan-power p) (make-btop-rect :x gw :y by :w (- w gw) :h bh))))
                    (has-gpu (setf (btop-plan-gpu p) (make-btop-rect :y by :w w :h bh)))
                    (has-power (setf (btop-plan-power p) (make-btop-rect :y by :w w :h bh)))))
            ;; medium with `o`: processes in the net area, sensors in the disks one
            (when (and (not wide) panels flip)
              (if (btop-opts-procs o)
                  (progn
                    (setf (btop-plan-procs p) (btop-plan-net p)
                          (btop-plan-net p) (make-btop-rect))
                    (when (btop-opts-sensors o)
                      (setf (btop-plan-sensors p) (btop-plan-disks p)
                            (btop-plan-disks p) (make-btop-rect))))
                  (setf (btop-plan-sensors p) (btop-plan-net p)
                        (btop-plan-net p) (make-btop-rect))))
            (return-from btop-plan-with p))))
      (when (< h 12)
        (return-from btop-plan-with
          (btop-strip-plan w avail has-power (if (and panels (not flip)) o (make-btop-opts)))))
      ;; narrow: stacked; boxes join in priority order while their minimum
      ;; heights fit, then the rest is shared by weight
      (let* ((order #(0 1 3 4 5 2 6 7)) ; cpu mem net gpu power disks procs sensors
             (mins #(8 4 4 5 5 5 6 5))   ; cpu mem disks net gpu power procs sensors
             (weights #(30 14 12 14 15 15 24 14))
             (on-p (and panels (not flip)))
             (present (vector t t t t has-gpu has-power (and on-p (btop-opts-procs o)) (and on-p (btop-opts-sensors o))))
             (on (make-array 8 :initial-element nil))
             (used 0) (wsum 0)
             (hs (make-array 8 :initial-element 0)))
        (loop for i across order
              do (when (and (svref present i) (<= (+ used (svref mins i)) avail))
                   (setf (svref on i) t)
                   (incf used (svref mins i))))
        (dotimes (i 8) (when (svref on i) (incf wsum (svref weights i))))
        (let ((left (- avail used)))
          (dotimes (i 8)
            (when (svref on i)
              (setf (svref hs i) (+ (svref mins i) (floor (* (- avail used) (svref weights i)) wsum)))
              (decf left (- (svref hs i) (svref mins i)))))
          (incf (svref hs 0) left)) ; rounding goes to the CPU box
        (let ((rects (make-array 8)) (y 0))
          (dotimes (i 8)
            (setf (svref rects i) (make-btop-rect :y y :w (if (svref on i) w 0) :h (svref hs i)))
            (incf y (svref hs i)))
          (make-btop-plan :kind :narrow :cpu (svref rects 0) :mem (svref rects 1) :disks (svref rects 2)
                          :net (svref rects 3) :gpu (svref rects 4) :power (svref rects 5)
                          :procs (svref rects 6) :sensors (svref rects 7) :footer-y avail))))))

(defun btop-wide-panels (w avail o)
  "Wide with the process and sensors boxes: cpu on top; on the left a row
of mem | disks | net and a row of power | sensors; processes take the
right 36% at full height."
  (let* ((ch (max 10 (floor (* avail 34) 100)))
         (rest (- avail ch))
         (pw (if (btop-opts-procs o) (floor (* w 36) 100) 0))
         (lw (- w pw))
         (row2 (or (btop-opts-has-power o) (btop-opts-sensors o)))
         (mh (if row2 (floor (* rest 48) 100) rest))
         (bh (- rest mh))
         (p (make-btop-plan :kind :wide :cpu (make-btop-rect :w w :h ch) :footer-y avail))
         (mw (floor (* lw 32) 100))
         (dw (floor (* lw 32) 100)))
    (setf (btop-plan-mem p) (make-btop-rect :y ch :w mw :h mh)
          (btop-plan-disks p) (make-btop-rect :x mw :y ch :w dw :h mh)
          (btop-plan-net p) (make-btop-rect :x (+ mw dw) :y ch :w (- lw mw dw) :h mh))
    (let ((by (+ ch mh)))
      (cond ((and (btop-opts-has-power o) (btop-opts-sensors o))
             (let ((ww (floor (* lw 38) 100)))
               (setf (btop-plan-power p) (make-btop-rect :y by :w ww :h bh)
                     (btop-plan-sensors p) (make-btop-rect :x ww :y by :w (- lw ww) :h bh))))
            ((btop-opts-has-power o) (setf (btop-plan-power p) (make-btop-rect :y by :w lw :h bh)))
            ((btop-opts-sensors o) (setf (btop-plan-sensors p) (make-btop-rect :y by :w lw :h bh)))))
    (when (btop-opts-procs o) (setf (btop-plan-procs p) (make-btop-rect :x lw :y ch :w pw :h rest)))
    p))

(defun btop-strip-plan (w avail has-power o)
  "One row of boxes, full height: cpu, mem, disks, net, power from the left.
Boxes join in priority order (cpu mem net power disks) while their minimum
widths fit; the spare width is shared by weight."
  (let* ((mins #(30 22 22 22 24 44 28)) ; cpu mem disks net power procs sensors
         (weights #(60 16 12 14 14 40 18))
         (order #(0 1 3 4 2 5 6))
         (present (vector t t t t has-power (btop-opts-procs o) (btop-opts-sensors o)))
         (on (make-array 7 :initial-element nil))
         (used 0) (wsum 0)
         (ws (make-array 7 :initial-element 0)))
    (loop for i across order
          do (unless (or (not (svref present i)) (and (/= i 0) (> (+ used (svref mins i)) w)))
               (setf (svref on i) t)
               (incf used (min (svref mins i) w))))
    (dotimes (i 7) (when (svref on i) (incf wsum (svref weights i))))
    (let* ((spare (sat- w used))
           (left spare))
      (dotimes (i 7)
        (when (svref on i)
          (let ((extra (floor (* spare (svref weights i)) wsum)))
            (setf (svref ws i) (+ (min (svref mins i) w) extra))
            (decf left extra))))
      (incf (svref ws 0) left))
    (let ((rects (make-array 7)) (x 0))
      (dotimes (i 7)
        (setf (svref rects i) (make-btop-rect :x x :w (svref ws i) :h (if (svref on i) avail 0)))
        (incf x (svref ws i)))
      (make-btop-plan :kind :strip :cpu (svref rects 0) :mem (svref rects 1) :disks (svref rects 2)
                      :net (svref rects 3) :power (svref rects 4) :procs (svref rects 5)
                      :sensors (svref rects 6) :footer-y avail))))

;;; ---------------------------------------------------------------- colours

(declaim (inline btop-t btop-st))
(defun btop-t ()
  "The theme in use (btheme-load reads the user's btop.conf and theme)."
  *btheme-cur*)
(defun btop-st (k) (term-style :fg k))

;;; Text styles. Default fg/bg are painted with main_fg/main_bg after the
;;; frame is drawn, so `plain` is the theme's main text colour.
(defconstant +btop-plain+ 0)
(defconstant +btop-bold+ (ash 1 52))

(defun btop-title-st () (term-style :fg (btheme-theme-title (btop-t)) :bold t))
(defun btop-hi-st () (term-style :fg (btheme-theme-hi-fg (btop-t)) :bold t))
(defun btop-gtext () (btop-st (btheme-theme-graph-text (btop-t))))
(defun btop-div-st () (btop-st (btheme-theme-div-line (btop-t))))
(defun btop-inactive () (btop-st (btheme-theme-inactive-fg (btop-t))))
(defun btop-warn-st () (btop-st (graph-grad-e (btheme-theme-available (btop-t)))))

(defun btop-pct-style (p)
  "Number coloured by value on the cpu gradient (btop colours percentages so)."
  (if (null p)
      (btop-inactive)
      (btop-st (graph-grad-at (btheme-theme-cpu (btop-t)) (/ p 100)))))

(defun btop-temp-style (tv)
  (btop-st (graph-grad-at (btheme-theme-temp (btop-t)) (/ tv 100))))

;;; GPU and power boxes have no btop theme key: proc_box for the GPU, and a
;;; blend of mem_box and proc_box for power.
(defun btop-gpu-box-ink () (btheme-theme-proc-box (btop-t)))
(defun btop-pwr-box-ink ()
  (let ((a (btheme-theme-mem-box (btop-t)))
        (b (btheme-theme-proc-box (btop-t))))
    (term-ink-rgb (floor (+ (term-ink-r8 a) (term-ink-r8 b)) 2)
                  (floor (+ (term-ink-g8 a) (term-ink-g8 b)) 2)
                  (floor (+ (term-ink-b8 a) (term-ink-b8 b)) 2))))

(defun btop-paint-theme (s)
  "Fill default colours with the theme's: main_fg for text, main_bg for the
background when theme_background is on."
  (declare (optimize (speed 3) (safety 1)) (type term-screen s))
  (let* ((fg (btheme-theme-main-fg (btop-t)))
         (bgk (btheme-theme-main-bg (btop-t)))
         (paint-bg (btheme-opts-background *btheme-opts*))
         (sts (term-screen-back-st s)))
    (declare (type term-ink fg bgk))
    (dotimes (i (length sts))
      (let ((c (aref sts i)))
        (declare (type (unsigned-byte 64) c))
        (when (zerop (ldb (byte 2 24) c)) (setf c (dpb fg (byte 26 0) c)))
        (when (and paint-bg (zerop (ldb (byte 2 50) c))) (setf c (dpb bgk (byte 26 26) c)))
        (setf (aref sts i) c)))))

;;; ---------------------------------------------------------------- region writer

;;; Writes clipped to a rectangle; a write that starts outside it counts in
;;; term-screen-clipped (layout tests require none).
(defstruct (btop-reg (:constructor btop-reg (s r))
                     (:constructor make-btop-reg (&key s r)))
  s
  (r nil :type btop-rect))

(defun btop-reg-put (g x y ch sty)
  (let ((r (btop-reg-r g)))
    (if (or (>= x (btop-rect-w r)) (>= y (btop-rect-h r)))
        (incf (term-screen-clipped (btop-reg-s g)))
        (term-screen-put (btop-reg-s g) (+ (btop-rect-x r) x) (+ (btop-rect-y r) y) ch sty))
    nil))

(defun btop-reg-text (g x y str sty)
  "Text at (x, y), cut at the region's right edge; returns cells used."
  (when (zerop (length str)) (return-from btop-reg-text 0))
  (let ((r (btop-reg-r g)))
    (if (or (>= x (btop-rect-w r)) (>= y (btop-rect-h r)))
        (progn (incf (term-screen-clipped (btop-reg-s g))) 0)
        (term-screen-text (btop-reg-s g) (+ (btop-rect-x r) x) (+ (btop-rect-y r) y) str sty
                          (- (btop-rect-w r) x)))))

(defun btop-reg-text-r (g end y str sty)
  "Right-aligned text ending at column END (exclusive)."
  (let ((n (tui-ulen str)))
    (unless (> n end)
      (btop-reg-text g (- end n) y str sty))
    nil))

(defun btop-reg-sub (g x y w h)
  (let* ((r (btop-reg-r g))
         (cx (min x (btop-rect-w r)))
         (cy (min y (btop-rect-h r))))
    (btop-reg (btop-reg-s g)
              (make-btop-rect :x (+ (btop-rect-x r) cx) :y (+ (btop-rect-y r) cy)
                              :w (min w (- (btop-rect-w r) cx)) :h (min h (- (btop-rect-h r) cy))))))

(defun btop-reg-graph-at (g x y w h src o)
  (when (or (zerop w) (zerop h)) (return-from btop-reg-graph-at nil))
  (let ((r (btop-reg-r g)))
    (if (or (> (+ x w) (btop-rect-w r)) (> (+ y h) (btop-rect-h r)))
        (incf (term-screen-clipped (btop-reg-s g)))
        (graph-draw (btop-reg-s g) (+ (btop-rect-x r) x) (+ (btop-rect-y r) y) w h src o))
    nil))

(defun btop-reg-meter-g (g x y w pct grad)
  (when (zerop w) (return-from btop-reg-meter-g nil))
  (let ((r (btop-reg-r g)))
    (if (or (> (+ x w) (btop-rect-w r)) (>= y (btop-rect-h r)))
        (incf (term-screen-clipped (btop-reg-s g)))
        (graph-meter (btop-reg-s g) (+ (btop-rect-x r) x) (+ (btop-rect-y r) y) w pct
                     :grad grad :empty (btheme-theme-meter-bg (btop-t))))
    nil))

(defun btop-reg-meter-at (g x y w pct)
  (btop-reg-meter-g g x y w pct (btheme-theme-cpu (btop-t))))

;;; Box frame in `col` (rounded corners unless btop.conf says otherwise).
;;; Skinny terminals (under 40 columns): boxes keep only their top rule with
;;; its tags ("──┐cpu┌──── ↯15W ──"); no sides or bottom, so the content gets
;;; the full width and one more row.
(defvar *btop-bare* nil)
(defconstant +btop-bare-below+ 40)

(defun btop-frame (s r col)
  (let ((g (btop-reg s r))
        (w (btop-rect-w r)) (h (btop-rect-h r)))
    (when (or (< w 2) (< h 2)) (return-from btop-frame nil))
    (when *btop-bare*
      (dotimes (x w) (btop-reg-put g x 0 #x2500 (btop-st col)))
      (return-from btop-frame nil))
    (let ((b (btop-st col))
          (rd (btheme-opts-rounded *btheme-opts*)))
      (btop-reg-put g 0 0 (if rd #x256D #x250C) b)
      (btop-reg-put g (- w 1) 0 (if rd #x256E #x2510) b)
      (btop-reg-put g 0 (- h 1) (if rd #x2570 #x2514) b)
      (btop-reg-put g (- w 1) (- h 1) (if rd #x256F #x2518) b)
      (loop for x from 1 below (- w 1)
            do (btop-reg-put g x 0 #x2500 b)
               (btop-reg-put g x (- h 1) #x2500 b))
      (loop for y from 1 below (- h 1)
            do (btop-reg-put g 0 y #x2502 b)
               (btop-reg-put g (- w 1) y #x2502 b)))
    nil))

;;; A piece of a border tag: text and its style (hotkey letters in hi_fg).
;;; (Zig's field `t` is `time`, by the naming rule.)
(defstruct (btop-seg (:constructor btop-seg (time st))
                     (:constructor make-btop-seg (&key (time "") (st 0))))
  (time "")
  (st 0))

(defun btop-box (s r col num title)
  "btop's box: frame plus \"─┐cpu┌─\" (title bold); returns the inner region."
  (let ((g (btop-reg s r)))
    (when (or (< (btop-rect-w r) 4) (< (btop-rect-h r) 2))
      (return-from btop-box (btop-reg-sub g 0 0 0 0)))
    (btop-frame s r col)
    (btop-tag s r 2 0 col (list (btop-seg num (btop-hi-st)) (btop-seg title (btop-title-st))) nil)
    (if *btop-bare*
        (btop-reg-sub g 0 1 (btop-rect-w r) (- (btop-rect-h r) 1))
        (btop-reg-sub g 1 1 (- (btop-rect-w r) 2) (- (btop-rect-h r) 2)))))

(defun btop-tag-width (segs)
  (let ((n 2))
    (map nil (lambda (sg) (incf n (tui-ulen (btop-seg-time sg)))) segs)
    n))

(defun btop-tag (s r x y col segs bottom)
  "\"┐text┌\" set into the top border (or \"┘text└\" into the bottom one) of
R at column X; skipped when it does not fit. Returns its width (0 if not)."
  (let ((w (btop-tag-width segs)))
    (when (or (< x 1) (> (+ x w 1) (btop-rect-w r)) (= w 2)) (return-from btop-tag 0))
    (let ((g (btop-reg s r))
          (cx (1+ x)))
      (btop-reg-put g x y (if bottom #x2518 #x2510) (btop-st col))
      (map nil (lambda (sg) (incf cx (btop-reg-text g cx y (btop-seg-time sg) (btop-seg-st sg)))) segs)
      (btop-reg-put g cx y (if bottom #x2514 #x250C) (btop-st col))
      w)))

(defun btop-tag-r (s r end y col segs bottom)
  "A tag right-aligned to end before column END."
  (let ((w (btop-tag-width segs)))
    (if (< end (1+ w))
        0
        (btop-tag s r (- end w) y col segs bottom))))

(defun btop-border-text (s r x y str sty)
  "Text set into a border row of R at column X (skipped if it won't fit)."
  (let ((n (tui-ulen str)))
    (unless (or (< x 1) (> (+ x n 1) (btop-rect-w r)))
      (btop-reg-text (btop-reg s r) x y str sty))
    nil))

;;; ---------------------------------------------------------------- sources

;;; A graph source (Zig's Src union): a tui-hist (the live ring), a
;;; btop-zsrc (zoom buckets resampled to the graph width so every graph
;;; spans the whole zoom window), or nil (.none).

(defmethod graph-src-at ((src null) n i)
  (declare (ignore n i))
  nil)

(defstruct (btop-zsrc (:constructor btop-zsrc (v len)))
  (v (make-array 0 :element-type 'single-float) :type (simple-array single-float (*)))
  (len 0 :type fixnum))

(defun btop-zsrc-at (s n i)
  (declare (optimize (speed 3) (safety 1)) (type btop-zsrc s) (type fixnum n i))
  (let ((len (btop-zsrc-len s)) (z (btop-zsrc-v s)))
    (when (or (zerop len) (zerop n)) (return-from btop-zsrc-at nil))
    (let* ((lo (floor (* i len) n))
           (hi (max (1+ lo) (floor (* (1+ i) len) n)))
           (m nil))
      (declare (type fixnum lo hi))
      (loop for k of-type fixnum from lo below (min hi len)
            do (let ((x (aref z k)))
                 (unless (sb-ext:float-nan-p x)
                   (setf m (if m (zmax x m) x)))))
      m)))

(defmethod graph-src-at ((src btop-zsrc) n i) (btop-zsrc-at src n i))

(defun btop-src-max (s n)
  (let ((m 0d0))
    (dotimes (i n m)
      (let ((x (graph-src-at s n i)))
        (when x (setf m (zmax m (f64 x))))))))

;;; Max over several sources (a filesystem on several disks).
(defstruct (btop-max-src (:constructor make-btop-max-src ()))
  (srcs (make-array 8 :initial-element nil) :type simple-vector)
  (n 0 :type fixnum))

(defun btop-max-src-add (m src)
  (setf (svref (btop-max-src-srcs m) (btop-max-src-n m)) src)
  (incf (btop-max-src-n m)))

(defmethod graph-src-at ((m btop-max-src) n i)
  (let ((out nil))
    (dotimes (k (btop-max-src-n m) out)
      (let ((x (graph-src-at (svref (btop-max-src-srcs m) k) n i)))
        (when x (setf out (if out (zmax x out) x)))))))

(defun btop-pick (app h z)
  (if (tui-app-zoomed app) (btop-zsrc z (tui-zoom-n (tui-app-z app))) h))

(defun btop-track (app name)
  (let ((i (tui-tracks-find (tui-app-tracks app) name)))
    (cond ((null i) nil)
          ((tui-app-zoomed app)
           (let ((z (aref (tui-tracks-z (tui-app-tracks app)) i)))
             (btop-zsrc z (length z))))
          (t (aref (tui-tracks-hist (tui-app-tracks app)) i)))))

;;; ---------------------------------------------------------------- formatting

(defmacro btop-fmt (cap fmt &rest args)
  "Zig `fmt(&buf, ...)`: bufPrint into a CAP-byte buffer, \"\" when it does
not fit."
  `(tui-bfmt ,cap "" ,fmt ,@args))

(defun btop-rate-str (bps &optional (cap 24))
  "Byte rate with binary units: \"1.21 MiB/s\"."
  (let ((units #("B/s" "KiB/s" "MiB/s" "GiB/s"))
        (v (f64 bps))
        (i 0))
    (loop while (and (>= v 1024) (< i 3)) do (setf v (/ v 1024)) (incf i))
    (cond ((= i 0) (btop-fmt cap "{d:.0} {s}" v (svref units 0)))
          ((< v 10) (btop-fmt cap "{d:.2} {s}" v (svref units i)))
          ((< v 100) (btop-fmt cap "{d:.1} {s}" v (svref units i)))
          (t (btop-fmt cap "{d:.0} {s}" v (svref units i))))))

(defun btop-nice-rate (max)
  "Graph scale for a byte rate: 1, 2 or 5 x 10^k of the unit it is shown in."
  (let ((unit 1024d0) (max (f64 max)))
    (loop while (and (>= max (* unit 512)) (< unit (f64 (ash 1 40)))) do (setf unit (* unit 1024)))
    (* (graph-nice-top (/ (zmax max 1024d0) unit)) unit)))

(defun btop-mbps (bps &optional (cap 24))
  (let ((m (/ (* bps 8) 1d6)))
    (cond ((< m 10) (btop-fmt cap "{d:.2} Mbps" m))
          ((< m 1000) (btop-fmt cap "{d:.1} Mbps" m))
          (t (btop-fmt cap "{d:.2} Gbps" (/ m 1000))))))

(defun btop-mib (v &optional (cap 16))
  (tui-human (* v 1048576) "" cap))

(defun btop-uptime-str (secs &optional (cap 32))
  (if (< secs 0)
      ""
      (let ((d (floor secs 86400))
            (h (floor (mod secs 86400) 3600))
            (m (floor (mod secs 3600) 60)))
        (if (> d 0)
            (btop-fmt cap "up {d}d {d:0>2}:{d:0>2}" d h m)
            (btop-fmt cap "up {d:0>2}:{d:0>2}" h m)))))

(defun btop-name-idx (prefix i)
  "Zig nameIdx(buf, \"c.{d}\", i): the series name of index I (always fits)."
  (bstr-concat prefix (zfmt "{d}" i)))

(defun btop-dir-has (app name)
  (nth-value 1 (gethash name (tui-dir-map (tui-app-dir app)))))

;;; ---------------------------------------------------------------- frame

(defun btop-draw (app)
  (let ((s (tui-app-scr app)))
    ;; a page taller than the window only where drawPaged says so
    (setf (tui-app-vmax app) 0 (tui-app-vpage app) 0)
    (let ((lm (tui-app-loading-msg app)))
      (when lm (return-from btop-draw (btop-draw-loading app lm))))
    (let* ((pw (tui-app-power app (tui-app-dir app)))
           ;; presence from the series directory, not from this sample's values
           (has-power (loop for name across (tui-dir-names (tui-app-dir app))
                            thereis (or (starts-with name "p.")
                                        (and (> (length name) 3) (ascii-digit-p (char name 1))
                                             (ends-with name ".pw")))))
           ;; the GPU lives in the CPU box (mirrored graph, GPU row and detail line)
           (o (tui-app-box-opts app has-power))
           (w (term-screen-w s))
           (p (btop-plan-with w (term-screen-h s) o)))
      (let ((pv (tui-app-pv app)))
        (setf (panels-state-want-procs pv) nil
              (panels-state-want-sensors pv) nil))
      (setf *btop-bare* (and (< w +btop-bare-below+) (eq (btop-plan-kind p) :narrow)))
      (when (eq (btop-plan-kind p) :ticker) (return-from btop-draw (btop-draw-ticker app)))
      (when (eq (btop-plan-kind p) :narrow)
        (let ((tp (btop-tall-plan w (btop-plan-footer-y p) o)))
          (when (and tp (btop-draw-paged app tp (btop-plan-footer-y p) pw))
            (return-from btop-draw nil))))
      (setf (tui-app-vscroll app) 0)
      (btop-draw-boxes app p pw)
      (tui-app-footer app (btop-plan-footer-y p) w)
      (btop-paint-theme s))))

(defun btop-draw-boxes (app p pw)
  (btop-cpu-box app (btop-plan-cpu p) (or (eq (btop-plan-kind p) :narrow)
                                          (and (eq (btop-plan-kind p) :strip) (< (btop-rect-w (btop-plan-cpu p)) 90))))
  (when (> (btop-rect-h (btop-plan-mem p)) 0) (btop-mem-box app (btop-plan-mem p)))
  (when (> (btop-rect-h (btop-plan-disks p)) 0) (btop-disk-box app (btop-plan-disks p)))
  (when (> (btop-rect-h (btop-plan-net p)) 0) (btop-net-box app (btop-plan-net p)))
  (when (> (btop-rect-h (btop-plan-power p)) 0) (btop-power-box app (btop-plan-power p) pw))
  (when (> (btop-rect-h (btop-plan-procs p)) 0) (panels-proc-box app (btop-plan-procs p)))
  (when (> (btop-rect-h (btop-plan-sensors p)) 0) (panels-sensors-box app (btop-plan-sensors p))))

;;; Heights a stacked box needs to be readable (cpu mem disks net gpu power
;;; procs sensors). A narrow window that cannot give every present box this
;;; much gets a page this tall that scrolls, instead of dropping or
;;; squeezing boxes.
(defparameter +btop-tall-h+ #(14 8 7 8 9 9 14 9))

(defun btop-tall-plan (w avail o)
  "The narrow plan as a page taller than AVAIL rows, or nil when the boxes
fit (the normal narrow plan is used)."
  (let* ((panels (and (or (btop-opts-procs o) (btop-opts-sensors o)) (not (btop-opts-has-gpu o)) (not (btop-opts-flip o))))
         (present (vector t t t t (btop-opts-has-gpu o) (btop-opts-has-power o)
                          (and panels (btop-opts-procs o)) (and panels (btop-opts-sensors o))))
         (total 0))
    (dotimes (i 8) (when (svref present i) (incf total (svref +btop-tall-h+ i))))
    (when (<= total avail) (return-from btop-tall-plan nil))
    (let ((rects (make-array 8)) (y 0))
      (dotimes (i 8)
        (let ((hh (if (svref present i) (svref +btop-tall-h+ i) 0)))
          (setf (svref rects i) (make-btop-rect :y y :w (if (svref present i) w 0) :h hh))
          (incf y hh)))
      (make-btop-plan :kind :narrow :cpu (svref rects 0) :mem (svref rects 1) :disks (svref rects 2)
                      :net (svref rects 3) :gpu (svref rects 4) :power (svref rects 5)
                      :procs (svref rects 6) :sensors (svref rects 7) :footer-y total))))

(defun btop-draw-paged (app tp avail pw)
  "Draw the tall page off screen, then show its rows from vscroll."
  (let* ((w (term-screen-w (tui-app-scr app)))
         (total (btop-plan-footer-y tp))
         (hits (tui-app-hits app)))
    (term-screen-resize-grid (tui-app-vscr app) w total)
    (setf (tui-app-vmax app) (- total avail)
          (tui-app-vpage app) avail
          (tui-app-vscroll app) (min (tui-app-vscroll app) (tui-app-vmax app)))
    (term-screen-clear (tui-app-vscr app))
    (setf (term-screen-clipped (tui-app-vscr app)) 0)
    (rotatef (tui-app-scr app) (tui-app-vscr app))
    (setf (tui-hits-dy hits) (tui-app-vscroll app)
          (tui-hits-clip-h hits) avail)
    (btop-draw-boxes app tp pw)
    (btop-paint-theme (tui-app-scr app))
    (rotatef (tui-app-scr app) (tui-app-vscr app))
    (setf (tui-hits-dy hits) 0
          (tui-hits-clip-h hits) most-positive-fixnum)
    (let* ((s (tui-app-scr app))
           (vs (tui-app-vscr app))
           (n (* avail w))
           (off (* (tui-app-vscroll app) w)))
      (incf (term-screen-clipped s) (term-screen-clipped vs))
      (replace (term-screen-back-ch s) (term-screen-back-ch vs) :start1 0 :end1 n :start2 off)
      (replace (term-screen-back-st s) (term-screen-back-st vs) :start1 0 :end1 n :start2 off)
      (tui-app-footer app avail w)
      (btop-paint-theme s))
    t))

(defun btop-draw-loading (app msg)
  "Box frames with the message in each body until the host's data arrives
(GPU and power boxes appear once the directory says they exist)."
  (let* ((s (tui-app-scr app))
         (w (term-screen-w s))
         (p (btop-plan w (term-screen-h s) nil nil)))
    (setf *btop-bare* (and (< w +btop-bare-below+) (eq (btop-plan-kind p) :narrow)))
    (when (eq (btop-plan-kind p) :ticker)
      (term-screen-text s 0 0 (tui-app-host-name app) (btop-title-st) w)
      (when (> (term-screen-h s) 1) (term-screen-text s 0 1 msg +btop-plain+ w))
      (return-from btop-draw-loading (btop-paint-theme s)))
    (let ((th (btop-t)))
      (dolist (b (list (list (btop-plan-cpu p) (btheme-theme-cpu-box th) "" "cpu")
                       (list (btop-plan-mem p) (btheme-theme-mem-box th) "" "mem")
                       (list (btop-plan-disks p) (btheme-theme-mem-box th) "" "disks")
                       (list (btop-plan-net p) (btheme-theme-net-box th) "" "net")))
        (destructuring-bind (r col num title) b
          (unless (zerop (btop-rect-h r))
            (let* ((in (btop-box s r col num title))
                   (ir (btop-reg-r in)))
              (unless (or (zerop (btop-rect-w ir)) (zerop (btop-rect-h ir)))
                (let ((m (tui-ucut msg (btop-rect-w ir))))
                  (btop-reg-text in (floor (sat- (btop-rect-w ir) (tui-ulen m)) 2) (floor (btop-rect-h ir) 2)
                                 m +btop-plain+))))))))
    (btop-tag s (btop-plan-cpu p) 8 0 (btheme-theme-cpu-box (btop-t))
              (list (btop-seg (tui-app-host-name app) (btop-title-st))) nil)
    (tui-app-footer app (btop-plan-footer-y p) w)
    (btop-paint-theme s)))

;;; ---------------------------------------------------------------- ticker

(defun btop-draw-ticker (app)
  "Under 6 rows: no boxes, one line each for CPU, GPUs, RAM and net/power,
as many as fit."
  (let* ((s (tui-app-scr app))
         (sw (term-screen-w s))
         (sh (term-screen-h s))
         (g (btop-reg s (make-btop-rect :w sw :h sh)))
         (y 0)
         (dv (tui-app-derive app (tui-app-dir app))))
    ;; line 0: host (cache age) and the totals the other lines may not reach
    (let* ((cl (tui-app-cached-label app))
           (x (btop-reg-text g 0 0 (tui-app-host-name app) (btop-title-st))))
      (when (> (length cl) 0) (incf x (btop-reg-text g x 0 cl (btop-gtext))))
      (let* ((pw (tui-app-power app (tui-app-dir app)))
             (tot (tui-power-total pw))
             (rx (tui-derived-rx dv))
             (tx (tui-derived-tx dv))
             (right (btop-fmt 64 "{s}▼{s} ▲{s}"
                              (if tot (btop-fmt 48 "↯{s} " (tui-watts-str tot 16)) "")
                              (if rx (btop-mbps rx 24) "-")
                              (if tx (btop-mbps tx 24) "-"))))
        (when (<= (+ x 2 (tui-ulen right)) sw) (btop-reg-text-r g sw 0 right +btop-plain+)))
      (setf y 1))
    (when (< y sh)
      (btop-cpu-line app (btop-reg-sub g 0 y sw 1))
      (incf y))
    (let ((gr (btop-gpu-rows app)))
      (when (and (< y sh) (tui-derived-ram dv))
        (let* ((tot (or (tui-dir-get (tui-app-dir app) "mem.total") 0d0))
               (ram (tui-derived-ram dv))
               (right (btop-fmt 40 "{s}/{s}" (btop-mib (/ (* tot ram) 100)) (btop-mib tot))))
          (btop-meter-line (btop-reg-sub g 0 y sw 1) "RAM" ram nil 100d0 right)
          (incf y)))
      (dolist (r gr)
        (when (>= y sh) (return))
        (btop-gpu-line app (btop-reg-sub g 0 y sw 1) r)
        (incf y)))
    (when (and (< y sh) (> (tui-app-status-len app) 0))
      (btop-reg-text g 0 y (tui-app-status-msg app) (btop-warn-st)))
    (btop-paint-theme s)))

;;; ---------------------------------------------------------------- GPU

(defun btop-meter-line (g label pct hist top right)
  "\"LBL ■■■■■■ 31% ⣀⣤⣶ right\": meter, % and an optional history (top = TOP)."
  (let* ((w (btop-rect-w (btop-reg-r g)))
         (lw (progn (btop-reg-text g 0 0 label +btop-bold+) (1+ (tui-ulen label))))
         (rw (tui-ulen right))
         (room (sat- w (+ lw 5 1 rw)))
         (spark (if (and hist (>= room 20)) (floor room 3) 0))
         (mw (sat- room (if (> spark 0) (1+ spark) 0))))
    (when (> mw 0) (btop-reg-meter-g g lw 0 mw pct (btheme-theme-used (btop-t))))
    (btop-reg-text-r g (+ lw mw 5) 0 (if pct (btop-fmt 8 "{d:.0}%" pct) "n/a") (btop-pct-style pct))
    (when (> spark 0)
      (btop-reg-graph-at g (+ lw mw 6) 0 spark 1 hist
                         (make-graph-opts :top top :color :value :grad (btheme-theme-used (btop-t))
                                          :baseline (btheme-theme-inactive-fg (btop-t)))))
    (btop-reg-text-r g w 0 right +btop-plain+)))

;;; ---------------------------------------------------------------- power

(defun btop-power-box (app r pw)
  "Total watts and its source, battery, a braille history, the per-part
bars, the cost line (or the zoom window's kWh and cost) and any note."
  (let* ((s (tui-app-scr app))
         (in (btop-box s r (btop-pwr-box-ink) "" "power"))
         (iw (btop-rect-w (btop-reg-r in)))
         (ih (btop-rect-h (btop-reg-r in))))
    (when (or (< iw 12) (< ih 1)) (return-from btop-power-box nil))
    (let* ((d (tui-app-dir app))
           (total (tui-power-total pw))
           (x (btop-reg-text in 0 0 "↯ " (btop-warn-st))))
      (if total
          (progn
            (incf x (btop-reg-text in x 0 (tui-watts-str total 16) +btop-bold+))
            (incf x (btop-reg-text in x 0 (btop-fmt 96 " total · {s}" (tui-power-label pw)) +btop-plain+)))
          (incf x (btop-reg-text in x 0 "total n/a" +btop-plain+)))
      (let ((b (tui-dir-get d "batt")))
        (when b
          (let ((e (btop-fmt 32 "batt {d:.0}%{s}" b (if (> (or (tui-dir-get d "ac") 0d0) 0) " AC" ""))))
            (when (<= (+ x 2 (tui-ulen e)) iw) (btop-reg-text-r in iw 0 e +btop-plain+)))))
      ;; bottom-up: note, cost, parts; the graph takes what is left
      (let* ((price (tui-info-num (tui-app-info app) "price_per_kwh"))
             (zoomed (tui-app-zoomed app))
             (has-cost (and price (or zoomed total)))
             (note (tui-power-note pw))
             (has-note (> (length note) 0))
             (tail (+ (if has-cost 1 0) (if has-note 1 0)))
             (np (tui-power-n pw))
             (parts (tui-power-parts pw))
             (parts-rows (min np (sat- ih (1+ tail))))
             (gh (sat- ih (+ 1 parts-rows tail)))
             (y 1))
        (when (> gh 0)
          (let* ((src (btop-pick app (tui-app-h-watts app) (tui-zoom-watts (tui-app-z app))))
                 (limits 0d0))
            (dotimes (k np) (incf limits (or (tui-power-part-limit (svref parts k)) 0d0)))
            (let ((top (graph-nice-top (zmax (zmax (btop-src-max src (* 2 iw)) limits) 1d0))))
              (btop-reg-graph-at in 0 y iw gh src (make-graph-opts :top top :grad (btheme-theme-cpu (btop-t))))
              (when (> iw 10) (btop-reg-text in 0 y (tui-watts-str top 16) +btop-plain+))
              (incf y gh))))
        (let ((ref (or total 1d0)) (lw 4))
          (dotimes (k np)
            (let ((pt (svref parts k)))
              (setf ref (zmax ref (or (tui-power-part-w pt) 0d0)))
              (setf lw (max lw (length (tui-power-part-label pt))))))
          (dotimes (k parts-rows)
            (block part
              (let* ((pt (svref parts k))
                     (g (btop-reg-sub in 0 y iw 1))
                     (gw (btop-rect-w (btop-reg-r g))))
                (incf y)
                (btop-reg-text g 0 0 (tui-power-part-label pt) +btop-bold+)
                (let ((w (tui-power-part-w pt))
                      (l (tui-power-part-limit pt)))
                  (unless w
                    (btop-reg-text-r g gw 0 "n/a" +btop-plain+)
                    (return-from part))
                  (let* ((share (cond (l (btop-fmt 40 "{s} of {d:.0}W" (tui-watts-str w 16) l))
                                      (total (btop-fmt 40 "{s} {d:3.0}%" (tui-watts-str w 16) (/ (* 100 w) ref)))
                                      (t (tui-watts-str w 16))))
                         (rw (tui-ulen share)))
                    (when (> gw (+ lw 1 rw 2))
                      (btop-reg-meter-at g (1+ lw) 0 (- gw lw 1 rw 1) (/ (* 100 w) (or l ref))))
                    (btop-reg-text-r g gw 0 share +btop-plain+)))))))
        (when (and has-cost (< y ih))
          (let* ((info (tui-app-info app))
                 (cur (or (tui-info-get info "currency") "$"))
                 (line (if zoomed
                           (let ((kwh (tui-zoom-kwh (tui-app-z app))))
                             (btop-fmt 128 "{s} window: {d:.2} kWh = {s}{d:.2} ({s}{d:.2}/kWh)"
                                       (svref +tui-mode-name+ (tui-app-mode app)) kwh cur (* kwh price) cur price))
                           (let* ((tt total)
                                  (wall-known (string= (tui-power-label pw) "whole Mac"))
                                  (base (or (tui-info-num info "baseline_watts") 30d0))
                                  (eff (or (tui-info-num info "psu_efficiency") 0.9d0))
                                  (plug (tui-dir-get d "p.wall"))
                                  (wall (cond (plug plug) (wall-known tt) (t (/ (+ tt base) eff)))))
                             (btop-fmt 128 "{s}{d:.3}/h · {s}{d:.2}/day at {s}{d:.0}W{s}"
                                       cur (* (/ wall 1000) price) cur (* (/ (* wall 24) 1000) price)
                                       (if (or plug wall-known) "" "≈") wall
                                       (cond (plug " wall") (wall-known "") (t " wall est.")))))))
            (btop-reg-text in 0 y line +btop-plain+)
            (incf y)))
        (when (and has-note (< y ih)) (btop-reg-text in 0 y note +btop-plain+))))))

;;; ---------------------------------------------------------------- CPU

(defun btop-core-summary (app nc)
  "\"E 36% P 27% · max c2 57% · 3 of 12 ≥90%\" (the classic CPU detail line)."
  (when (zerop nc) (return-from btop-core-summary ""))
  (let ((d (tui-app-dir app)) (top 0) (topv -1d0) (hot 0))
    (dotimes (i nc)
      (let ((v (or (tui-dir-get d (btop-name-idx "c." i)) 0d0)))
        (when (> v topv) (setf topv v top i))
        (when (>= v 90) (incf hot))))
    (let* ((e (tui-dir-get d "cpu.e"))
           (ep (if e
                   (let ((pp (tui-dir-get d "cpu.p")))
                     (if pp (btop-fmt 40 "E {d:.0}% P {d:.0}% · " e pp) ""))
                   ""))
           (hots (if (> hot 0) (btop-fmt 32 " · {d} of {d} ≥90%" hot nc) "")))
      (btop-fmt 128 "{s}max c{d} {d:.0}%{s}" ep top topv hots))))

(defun btop-count-cores (app)
  (let ((n 0))
    (loop while (< n 512)
          do (unless (btop-dir-has app (btop-name-idx "c." n)) (return))
             (incf n))
    n))

(defun btop-cpu-watts (app)
  (let ((d (tui-app-dir app)))
    (or (tui-dir-get d "p.pkg") (tui-dir-get d "p.apu.cpu")
        (if (or (tui-dir-get d "p.sys") (tui-dir-get d "p.gpu")) (tui-dir-get d "p.cpu") nil))))

(defstruct btop-gpu-row
  (label "")
  (pfx "")
  util used total temp watts
  (gi 0)
  (kind :nvidia))

(defun btop-gpu-rows (app)
  "A list of btop-gpu-row, one per GPU the info names."
  (let* ((gd (tui-app-gpus app))
         (ng (length gd))
         (d (tui-app-dir app))
         (out '())
         (n 0))
    (loop for g in gd for gi from 0
          do (when (= n +tui-max-gpus+) (return))
             (let* ((pre (tui-gpu-desc-prefix g))
                    (row (make-btop-gpu-row :label (if (> ng 1) (btop-fmt 8 "GPU{d}" gi) "GPU") :gi gi)))
               (flet ((k (suffix) (btop-fmt 32 "{s}{s}" pre suffix)))
                 (setf (btop-gpu-row-util row) (tui-dir-get d (k ".u")))
                 (ecase (tui-gpu-desc-kind g)
                   (:nvidia
                    (setf (btop-gpu-row-used row) (tui-dir-get d (k ".mem"))
                          (btop-gpu-row-total row) (tui-dir-get d (k ".memt"))
                          (btop-gpu-row-temp row) (tui-dir-get d (k ".t"))
                          (btop-gpu-row-watts row) (tui-dir-get d (k ".pw"))))
                   (:amd
                    (setf (btop-gpu-row-used row) (tui-dir-get d (k ".vram"))
                          (btop-gpu-row-total row) (tui-dir-get d (k ".vramt"))
                          (btop-gpu-row-temp row) (or (tui-dir-get d "t.agpu") (tui-dir-get d (k ".t")))
                          (btop-gpu-row-watts row) (or (tui-dir-get d "p.apu.gfx") (tui-dir-get d (k ".pw")))))
                   (:apple
                    (setf (btop-gpu-row-used row) (tui-dir-get d (k ".mem"))
                          (btop-gpu-row-total row) (tui-dir-get d (k ".memt"))
                          (btop-gpu-row-temp row) (tui-dir-get d (k ".t"))
                          (btop-gpu-row-watts row) (tui-dir-get d "p.gpu")))))
               (setf (btop-gpu-row-kind row) (tui-gpu-desc-kind g)
                     (btop-gpu-row-pfx row) (subseq pre 0 (min (length pre) 8)))
               (push row out)
               (incf n)))
    (nreverse out)))

(defun btop-cpu-box (app r narrow)
  (let* ((s (tui-app-scr app))
         (d (tui-app-dir app))
         (col (btheme-theme-cpu-box (btop-t)))
         (in (btop-box s r col "" "cpu"))
         (iw (btop-rect-w (btop-reg-r in)))
         (ih (btop-rect-h (btop-reg-r in)))
         (rw (btop-rect-w r)))
    (when (or (zerop iw) (zerop ih)) (return-from btop-cpu-box nil))
    ;; top border: host (and cache age), clock, then from the right the
    ;; interval/zoom control, battery and total power
    (let* ((hx 9)
           (cl (tui-app-cached-label app))
           (host (tui-app-host-name app))
           (host-w (btop-tag-width (list (btop-seg host 0) (btop-seg cl 0))))
           ;; the right-hand tags may squeeze the host name down to 6 columns
           (x (+ hx (min host-w 6)))
           (zl (if (tui-app-zoomed app)
                   (btop-fmt 24 "zoom {s}" (svref +tui-mode-name+ (tui-app-mode app)))
                   (btop-fmt 24 "{d}s" (tui-app-interval-s app))))
           (end (- rw 1)))
      ;; right to left by priority: interval, battery (its meter goes first
      ;; when short of room), power; the centred clock only takes what is
      ;; left, so narrow windows keep the battery
      (setf end (sat- end (btop-tag-r s r end 0 col (list (btop-seg zl (btop-title-st))) nil)))
      (when (btheme-opts-battery *btheme-opts*)
        (let ((b (tui-dir-get d "batt")))
          (when b
            (let* ((charging (> (or (tui-dir-get d "ac") 0d0) 0))
                   (sym (cond ((and (>= b 99.5d0) charging) "■") (charging "▲") (t "▼")))
                   (bt (btop-fmt 24 "BAT{s} {d:.0}% " sym b))
                   (bt-short (subseq bt 0 (1- (length bt))))
                   (mw 10)
                   (full (+ (btop-tag-width (list (btop-seg bt 0))) mw))
                   (short (btop-tag-width (list (btop-seg bt-short 0)))))
              (cond
                ((> end (+ x full 1))
                 (let ((bx (- end full)))
                   (btop-tag s r bx 0 col (list (btop-seg bt (btop-title-st))) nil)
                   ;; the meter sits inside the tag, before its closing corner
                   (let ((g (btop-reg s r))
                         (mx (+ bx 1 (tui-ulen bt))))
                     (btop-reg-put g (+ mx mw) 0 #x250C (btop-st col))
                     (graph-meter s (+ (btop-rect-x r) mx) (btop-rect-y r) mw b
                                  :grad (btheme-theme-cpu (btop-t)) :empty (btheme-theme-meter-bg (btop-t)) :reverse t))
                   (setf end bx)))
                ((> end (+ x short 1))
                 (setf end (sat- end (btop-tag-r s r end 0 col (list (btop-seg bt-short (btop-title-st))) nil))))
                (t
                 ;; skinny: "■100%"
                 (let ((tiny (btop-fmt 16 "{s}{d:.0}%" sym b)))
                   (when (> end (+ x (tui-ulen tiny) 3))
                     (setf end (sat- end (btop-tag-r s r end 0 col (list (btop-seg tiny (btop-title-st))) nil)))))))))))
      (let ((w (tui-power-total (tui-app-power app (tui-app-dir app)))))
        (when w
          (let ((tt (btop-fmt 24 "↯{s}" (tui-watts-str w 16))))
            ;; power does not squeeze the host name (only the battery may)
            (when (> end (+ hx host-w (tui-ulen tt) 3))
              (setf end (sat- end (btop-tag-r s r end 0 col (list (btop-seg tt (btop-warn-st))) nil)))))))
      ;; host, truncated to the room the right-hand tags left
      (let ((room (sat- end (1+ hx))))
        (setf x hx)
        (cond ((<= host-w room)
               (incf x (btop-tag s r hx 0 col (list (btop-seg host (btop-title-st)) (btop-seg cl (btop-gtext))) nil)))
              ((>= room 5)
               (incf x (btop-tag s r hx 0 col (list (btop-seg (tui-ucut host (- room 2)) (btop-title-st))) nil)))))
      (let* ((lt (tui-app-last-t app))
             (tm (sys-local-tm (if (> lt 0) lt (sys-now))))
             (clock (btop-fmt 16 "{d:0>2}:{d:0>2}:{d:0>2}" (sys-tm-hour tm) (sys-tm-min tm) (sys-tm-sec tm)))
             (cw (+ (tui-ulen clock) 2))
             (cx (floor (sat- rw cw) 2)))
        (when (and (> cx (1+ x)) (< (+ cx cw 1) end))
          (btop-tag s r cx 0 col (list (btop-seg clock (btop-title-st))) nil))))
    (when (tui-app-zoomed app)
      (let* ((z (tui-app-z app))
             (zl (btop-fmt 80 "{s} → {s} ({s})" (subseq (sys-fmt-local (tui-zoom-start z)) 5)
                           (subseq (sys-fmt-local (tui-zoom-end z)) 5) (tui-zoom-tier z))))
        (unless *btop-bare*
          (btop-tag s r 2 (- (btop-rect-h r) 1) col (list (btop-seg zl (btop-warn-st))) t))))
    (let* ((nc (btop-count-cores app))
           (gr (btop-gpu-rows app))
           (ng (length gr))
           (has-load (btop-dir-has app "load1")))
      (when narrow
        ;; graph on top, then the CPU line, compact per-core numbers, GPUs, load
        (let* ((w iw)
               (num-rows (btop-core-number-rows app nc w))
               (nd (count-if (lambda (g) (btop-has-detail app g)) gr))
               (ndet (if (and (> nd 0) (>= ih (+ 1 num-rows ng nd (if has-load 1 0) 4))) 1 0))
               (lines (+ 1 num-rows ng (* ndet nd) (if has-load 1 0)))
               (summary-on (and (> nc 0) (>= ih (+ lines 4)))))
          (when summary-on (incf lines))
          (let* ((gh (if (> ih (1+ lines)) (- ih lines) 1))
                 (y gh))
            (btop-cpu-graph app (btop-reg-sub in 0 0 w gh) ng)
            (when (< y ih)
              (btop-cpu-line app (btop-reg-sub in 0 y w 1))
              (incf y))
            (when (< y ih) (incf y (btop-core-numbers app (btop-reg-sub in 0 y w (- ih y)) nc)))
            (when (and summary-on (< y ih))
              (btop-reg-text in 0 y (btop-core-summary app nc) (btop-gtext))
              (incf y))
            (dolist (g gr)
              (when (>= y ih) (return))
              (btop-gpu-line app (btop-reg-sub in 0 y w 1) g)
              (incf y)
              (when (and (= ndet 1) (< y ih) (btop-gpu-detail app (btop-reg-sub in 0 y w 1) g)) (incf y)))
            (when (and has-load (< y ih)) (btop-load-line app (btop-reg-sub in 0 y w 1) nil))
            (return-from btop-cpu-box nil))))
      ;; inner info box on the right, sized to its content and centred
      (let* ((lw (max 3 (tui-ulen (btop-fmt 8 "C{d}" (sat- nc 1)))))
             ;; the GPU detail line is optional: only when the cores still
             ;; fit in two columns with it
             (base-rows (+ 1 ng (if has-load 1 0)))
             (ndet-rows (count-if (lambda (g) (btop-has-detail app g)) gr))
             (det (if (and (> ndet-rows 0) (>= ih (+ 2 base-rows ndet-rows (floor (1+ nc) 2)))) 1 0))
             (fixed-rows (+ base-rows (* det ndet-rows)))
             (avail-rows (sat- ih (+ 2 fixed-rows)))
             (cols (if (>= nc 4) 2 1)))
        (loop while (and (> avail-rows 0) (< (* cols avail-rows) nc)) do (incf cols))
        (let* ((core-rows (if (zerop nc) 0 (min avail-rows (floor (+ nc cols -1) cols))))
               ;; per-core temperatures only where the host reports them
               (temp-on (and (btheme-opts-coretemp *btheme-opts*) (btop-dir-has app "t.c.0")))
               (max-panel (floor (* iw 48) 100))
               ;; entry: "C0  ⣀⣀⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣀⣤  56°C"
               (temp-w (if temp-on (+ 1 5 6) 0))
               (gw (if temp-on 10 16))
               (ew 0)
               (panel-w 0))
          (loop
            (setf ew (+ lw 1 gw 5 temp-w))
            (setf panel-w (+ (* cols ew) (- cols 1) 2))
            (when (or (<= panel-w max-panel) (zerop gw)) (return))
            (decf gw))
          (setf panel-w (min max-panel (max panel-w 44)))
          (setf ew (floor (- panel-w 2 (- cols 1)) cols))
          (setf gw (sat- ew (+ lw 1 5 temp-w)))
          (let* ((panel-h (min ih (+ 2 core-rows fixed-rows)))
                 (graph-w (- iw panel-w))
                 (ir (btop-reg-r in))
                 (pr (make-btop-rect :x (+ (btop-rect-x ir) graph-w)
                                     :y (+ (btop-rect-y ir) (floor (- ih panel-h) 2))
                                     :w panel-w :h panel-h))
                 (div (btheme-theme-div-line (btop-t))))
            (btop-cpu-graph app (btop-reg-sub in 0 0 graph-w ih) ng)
            (btop-frame s pr div)
            (let ((pin (btop-reg-sub (btop-reg s pr) 1 1 (sat- panel-w 2) (sat- panel-h 2))))
              (let* ((model (tui-app-cpu-model app))
                     (m (tui-dir-get d "cpu.mhz"))
                     (freq (cond ((not (btheme-opts-cpu-freq *btheme-opts*)) "")
                                 (m (if (>= m 1000)
                                        (btop-fmt 24 "{d:.1} GHz" (/ m 1000))
                                        (btop-fmt 24 "{d:.0} MHz" m)))
                                 (t "")))
                     (fw (if (> (length freq) 0) (+ (tui-ulen freq) 3) 0)))
                (btop-tag s pr 2 0 div (list (btop-seg (tui-ucut model (sat- panel-w (+ fw 6))) (btop-title-st))) nil)
                (when (> (length freq) 0)
                  (btop-tag-r s pr (- panel-w 1) 0 div (list (btop-seg freq (btop-title-st))) nil))
                (let ((sum (btop-core-summary app nc)))
                  (when (and (> (length sum) 0) (> panel-h 2))
                    (btop-tag s pr 2 (- panel-h 1) div (list (btop-seg sum (btop-gtext))) t))))
              (let ((pw (btop-rect-w (btop-reg-r pin)))
                    (ph (btop-rect-h (btop-reg-r pin)))
                    (y 0))
                (when (or (zerop pw) (zerop ph)) (return-from btop-cpu-box nil))
                (btop-cpu-line app (btop-reg-sub pin 0 y pw 1))
                (incf y)
                (when (> core-rows 0)
                  (dotimes (i nc)
                    (let ((c (floor i core-rows))
                          (row (mod i core-rows)))
                      (unless (or (>= c cols) (>= (+ y row) ph))
                        (let ((x0 (* c (1+ ew))))
                          (when (> c 0) (btop-reg-put pin (- x0 1) (+ y row) #x2502 (btop-div-st)))
                          (btop-core-entry app (btop-reg-sub pin x0 (+ y row) ew 1) i lw gw temp-on)))))
                  (incf y core-rows))
                (when (and has-load (< y ph))
                  (btop-load-line app (btop-reg-sub pin 0 y pw 1) t)
                  (incf y))
                (dolist (g gr)
                  (when (>= y ph) (return))
                  (btop-gpu-line app (btop-reg-sub pin 0 y pw 1) g)
                  (incf y)
                  (when (and (= det 1) (< y ph) (btop-gpu-detail app (btop-reg-sub pin 0 y pw 1) g))
                    (incf y)))))))))))

(defun btop-has-detail (app row)
  "The GPU details that used to have their own box, as one dim line under
the GPU row: SM clock and throttle reason (NVIDIA), power against its
limit, and the shared-memory pool (AMD GTT). False when there is nothing."
  (let ((pre (btop-gpu-row-pfx row)))
    (flet ((has (suffix) (btop-dir-has app (btop-fmt 32 "{s}{s}" pre suffix))))
      (ecase (btop-gpu-row-kind row)
        (:nvidia (or (has ".sm") (has ".pl")))
        (:amd (or (has ".gttt") (has ".pl")))
        (:apple (has ".pl"))))))

(defun btop-gpu-detail (app g row)
  (let* ((d (tui-app-dir app))
         (pre (btop-gpu-row-pfx row))
         (parts '())
         (warn nil))
    (flet ((k (suffix) (btop-fmt 32 "{s}{s}" pre suffix)))
      (when (eq (btop-gpu-row-kind row) :nvidia)
        (let ((clk (tui-dir-get d (k ".sm"))))
          (when clk
            (let* ((thr (let ((v (tui-dir-get d (k ".thr")))) (if v (sys-clamp-usize v #xFFFFFFFF) 0)))
                   (why (cond ((or (logtest thr #x20) (logtest thr #x40)) " · thermal throttle")
                              ((logtest thr #x4) " · power cap")
                              (t ""))))
              (when (> (length why) 0) (setf warn t))
              (push (btop-fmt 48 "{d:.0} MHz{s}" clk why) parts)))))
      (let ((w (btop-gpu-row-watts row)))
        (when w
          (let ((l (tui-dir-get d (k ".pl"))))
            (when (and l (> l 0))
              (push (btop-fmt 40 "{s} of {d:.0}W ({d:.0}%)" (tui-watts-str w 16) l (/ (* 100 w) l)) parts)))))
      (when (eq (btop-gpu-row-kind row) :amd)
        (let ((u (tui-dir-get d (k ".gtt"))))
          (when u
            (let ((tt (tui-dir-get d (k ".gttt"))))
              (when (and tt (> tt 0))
                (push (btop-fmt 40 "shared {s}/{s}" (btop-mib u) (btop-mib tt)) parts)))))))
    (when (null parts) (return-from btop-gpu-detail nil))
    (setf parts (nreverse parts))
    (let ((x 4) (gw (btop-rect-w (btop-reg-r g))))
      (loop for tx in parts for i from 0
            do (let ((sep (if (> i 0) 3 0)))
                 (when (> (+ x sep (tui-ulen tx)) gw) (return))
                 (when (> i 0) (incf x (btop-reg-text g x 0 " · " (btop-gtext))))
                 (incf x (btop-reg-text g x 0 tx (if (and warn (= i 0)) (btop-warn-st) (btop-gtext)))))))
    t))

(defun btop-cpu-graph (app g ng)
  "btop's CPU graph: total CPU upward; the lower half shows the GPU total
downward on GPU hosts (labelled \"total ▲▼ gpu-totals\"), or the CPU again
inverted (cpu_invert_lower), or nothing with cpu_single_graph."
  (let ((w (btop-rect-w (btop-reg-r g)))
        (h (btop-rect-h (btop-reg-r g))))
    (when (or (zerop w) (zerop h)) (return-from btop-cpu-graph nil))
    (let ((cpu-src (btop-pick app (tui-app-h-cpu app) (tui-zoom-cpu (tui-app-z app))))
          (grad (btheme-theme-cpu (btop-t)))
          (lower-dir (if (btheme-opts-invert-lower *btheme-opts*) :down :up)))
      (block body
        (when (or (btheme-opts-single-graph *btheme-opts*) (< h 4))
          (btop-reg-graph-at g 0 0 w h cpu-src (make-graph-opts :grad grad))
          (return-from body))
        ;; GPU totals below whenever the host has any GPU (discrete, Apple or
        ;; an APU's integrated Radeon), so every GPU host reads the same way;
        ;; the CPU is mirrored only on hosts without a GPU
        (let ((ms (make-btop-max-src))
              (z (tui-app-z app)))
          (dotimes (gi (min ng (length (tui-app-gpus app))))
            (when (< (btop-max-src-n ms) 8)
              (btop-max-src-add ms (btop-pick app (svref (tui-app-h-gpu app) gi) (svref (tui-zoom-gpu z) gi)))))
          (when (> (btop-max-src-n ms) 0)
            (let* ((up (floor (- h 1) 2))
                   (dn (- h 1 up))
                   (lbl "total ▲▼ gpu-totals")
                   (ll (tui-ulen lbl)))
              (btop-reg-graph-at g 0 0 w up cpu-src (make-graph-opts :grad grad))
              ;; separator: "────total─▲▼─gpu-totals────"
              (dotimes (x w) (btop-reg-put g x up #x2500 (btop-div-st)))
              (when (> w (+ ll 2)) (btop-reg-text g (floor (sat- w ll) 2) up lbl (btop-gtext)))
              (btop-reg-graph-at g 0 (1+ up) w dn ms (make-graph-opts :grad grad :dir lower-dir))
              (return-from body))))
        (let ((up (floor (1+ h) 2)))
          (btop-reg-graph-at g 0 0 w up cpu-src (make-graph-opts :grad grad))
          (btop-reg-graph-at g 0 up w (- h up) cpu-src (make-graph-opts :grad grad :dir lower-dir)))))
    ;; (Zig: a defer) the uptime in the bottom-left corner
    (when (btheme-opts-uptime *btheme-opts*)
      (let ((boot (tui-info-num (tui-app-info app) "boot")))
        (when boot
          (let* ((lt (tui-app-last-t app))
                 (now (if (> lt 0) lt (sys-now)))
                 (u (btop-fmt 40 " {s}" (btop-uptime-str (i64-sat now (sys-sat-i64 boot)) 32))))
            (when (and (>= h 3) (> w (+ (tui-ulen u) 2)))
              (btop-reg-text g 0 (- h 1) u (btop-gtext)))))))))

(defun btop-cpu-line (app g)
  "\"CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W\": meter, %, temperature history and
temperature, package power; the history goes first when narrow."
  (let* ((d (tui-app-dir app))
         (w (btop-rect-w (btop-reg-r g)))
         (cpu (tui-dir-get d "cpu"))
         (temp (tui-dir-get d "t.cpu"))
         (ttxt (if temp (btop-fmt 16 "{d:.0}°C" temp) ""))
         (cw (btop-cpu-watts app))
         (watts (if cw (tui-watts-str cw 16) ""))
         (right 5)) ; " 100%"
    (when (> (length ttxt) 0) (incf right (1+ (tui-ulen ttxt))))
    (when (> (length watts) 0) (incf right (1+ (tui-ulen watts))))
    (let* ((spark (if (and temp (>= w (+ 4 right 16))) 5 0))
           (mw (sat- w (+ 4 right (if (> spark 0) (1+ spark) 0))))
           (x 0))
      (btop-reg-text g 0 0 "CPU" +btop-bold+)
      (when (> mw 0) (btop-reg-meter-at g 4 0 mw cpu))
      (setf x (+ 4 mw))
      (btop-reg-text-r g (+ x 5) 0 (if cpu (btop-fmt 8 "{d:.0}%" cpu) "") (btop-pct-style cpu))
      (incf x 5)
      (when (> spark 0)
        (btop-reg-graph-at g (1+ x) 0 spark 1 (btop-track app "t.cpu")
                           (make-graph-opts :grad (btheme-theme-temp (btop-t)) :color :value
                                            :baseline (btheme-theme-inactive-fg (btop-t))))
        (incf x (1+ spark)))
      (when (> (length ttxt) 0)
        (incf x)
        (incf x (btop-reg-text g x 0 ttxt (btop-temp-style temp))))
      (when (and (> (length watts) 0) (<= (+ x 1 (tui-ulen watts)) w))
        (btop-reg-text g (1+ x) 0 watts +btop-plain+)))))

(defun btop-core-entry (app g i lw gw temp-on)
  "\"C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C\""
  (btop-reg-text g 0 0 (btop-fmt 8 "C{d}" i) +btop-bold+)
  (let ((x (1+ lw))
        (name (btop-name-idx "c." i)))
    (when (> gw 0)
      (btop-reg-graph-at g x 0 gw 1 (btop-track app name)
                         (make-graph-opts :grad (btheme-theme-cpu (btop-t)) :color :value
                                          :baseline (btheme-theme-inactive-fg (btop-t))))
      (incf x gw))
    (let ((v (tui-dir-get (tui-app-dir app) name)))
      (btop-reg-text-r g (+ x 5) 0 (if v (btop-fmt 8 "{d:.0}%" v) "") (btop-pct-style v)))
    (incf x 5)
    (when temp-on
      (let ((tname (btop-name-idx "t.c." i))
            (gwr (btop-rect-w (btop-reg-r g))))
        (when (<= (+ x 6) gwr)
          (btop-reg-graph-at g (1+ x) 0 5 1 (btop-track app tname)
                             (make-graph-opts :grad (btheme-theme-temp (btop-t)) :color :value
                                              :baseline (btheme-theme-inactive-fg (btop-t)))))
        (incf x 6)
        (let ((tv (tui-dir-get (tui-app-dir app) tname)))
          (when tv
            (btop-reg-text-r g (min gwr (+ x 6)) 0 (btop-fmt 16 "{d:.0}°C" tv) (btop-temp-style tv))))))))

(defun btop-core-brk (app nc)
  (let ((e (tui-info-num (tui-app-info app) "cores.e")))
    (and e (sys-clamp-usize e nc))))

(defun btop-core-number-rows (app nc w)
  "Rows of the per-core percentages as compact numbers (\"51 50 │ 72 53 ...\")."
  (let ((rows 1) (x 0) (brk (btop-core-brk app nc)))
    (dotimes (i nc)
      (let* ((v (or (tui-dir-get (tui-app-dir app) (btop-name-idx "c." i)) 0d0))
             (len (cond ((>= v 99.5d0) 3) ((>= v 9.5d0) 2) (t 1)))
             (need (+ (if (> x 0) 1 0) (if (and brk (= brk i) (> i 0)) 2 0) len)))
        (when (and (> x 0) (> (+ x need) w))
          (incf rows)
          (setf x 0))
        (incf x need)))
    (if (zerop nc) 0 rows)))

(defun btop-core-numbers (app g nc)
  (when (zerop nc) (return-from btop-core-numbers 0))
  (let ((x 0) (y 0) (brk (btop-core-brk app nc))
        (gw (btop-rect-w (btop-reg-r g)))
        (gh (btop-rect-h (btop-reg-r g))))
    (dotimes (i nc)
      (let* ((v (tui-dir-get (tui-app-dir app) (btop-name-idx "c." i)))
             (tx (btop-fmt 8 "{d:.0}" (zclamp (or v 0d0) 0d0 100d0)))
             (sep (and brk (= brk i) (> i 0)))
             (need (+ (if (> x 0) 1 0) (if sep 2 0) (length tx))))
        (when (and (> x 0) (> (+ x need) gw))
          (incf y)
          (setf x 0))
        (when (>= y gh) (return-from btop-core-numbers y))
        (when (> x 0) (incf x))
        (when sep
          (btop-reg-put g x y #x2502 +btop-plain+)
          (incf x 2))
        (incf x (btop-reg-text g x y tx (btop-pct-style v)))))
    (1+ y)))

(defun btop-gpu-line (app g row)
  "\"GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W\": meter, %, utilization
history, memory, temperature history and temperature, power; fields go from
the right when narrow."
  (let* ((w (btop-rect-w (btop-reg-r g)))
         (u (btop-gpu-row-used row))
         (tot (btop-gpu-row-total row))
         (mem (if (and u tot) (btop-fmt 32 "{s}/{s}" (btop-mib u) (btop-mib tot)) ""))
         (tv (btop-gpu-row-temp row))
         (temp (if tv (btop-fmt 16 "{d:.0}°C" tv) ""))
         (wv (btop-gpu-row-watts row))
         (watts (if wv (tui-watts-str wv 16) ""))
         (label (btop-gpu-row-label row))
         (lw (max 4 (1+ (tui-ulen label))))
         ;; optional parts, dropped from the right: watts, temp, temp
         ;; history, memory, util history
         (lens (vector 6 (tui-ulen mem) 6 (tui-ulen temp) (tui-ulen watts)))
         (right 5))
    (when (zerop (length mem)) (setf (svref lens 1) 0))
    (when (null tv) (setf (svref lens 2) 0))
    (loop for l across lens do (when (> l 0) (incf right (1+ l))))
    (let ((k 5))
      (loop while (and (> k 0) (> (+ lw 8 right) w))
            do (decf k)
               (when (> (svref lens k) 0) (decf right (1+ (svref lens k))))
               (setf (svref lens k) 0)))
    (let* ((mw (sat- w (+ lw right)))
           (x (+ lw mw))
           (util (btop-gpu-row-util row))
           (gi (btop-gpu-row-gi row)))
      (btop-reg-text g 0 0 label +btop-bold+)
      (when (> mw 0) (btop-reg-meter-at g lw 0 mw util))
      (btop-reg-text-r g (+ x 5) 0 (if util (btop-fmt 8 "{d:.0}%" util) "") (btop-pct-style util))
      (incf x 5)
      (when (> (svref lens 0) 0)
        (btop-reg-graph-at g (1+ x) 0 5 1
                           (btop-pick app (svref (tui-app-h-gpu app) gi) (svref (tui-zoom-gpu (tui-app-z app)) gi))
                           (make-graph-opts :grad (btheme-theme-cpu (btop-t)) :color :value
                                            :baseline (btheme-theme-inactive-fg (btop-t))))
        (incf x 6))
      (when (> (svref lens 1) 0)
        (incf x)
        (incf x (btop-reg-text g x 0 mem +btop-plain+)))
      (when (> (svref lens 2) 0)
        (btop-reg-graph-at g (1+ x) 0 5 1 (btop-track app (btop-fmt 32 "{s}.t" (btop-gpu-row-pfx row)))
                           (make-graph-opts :grad (btheme-theme-temp (btop-t)) :color :value
                                            :baseline (btheme-theme-inactive-fg (btop-t))))
        (incf x 6))
      (when (> (svref lens 3) 0)
        (incf x)
        (incf x (btop-reg-text g x 0 temp (btop-temp-style tv))))
      (when (> (svref lens 4) 0)
        (incf x)
        (incf x (btop-reg-text g x 0 watts +btop-plain+))))))

(defun btop-load-line (app g right)
  "\"Load avg: 9.32 9.42 9.36\", right-aligned in the info box."
  (let* ((d (tui-app-dir app))
         (l1 (or (tui-dir-get d "load1") (return-from btop-load-line nil)))
         (l5 (tui-dir-get d "load5"))
         (tx (if l5
                 (btop-fmt 64 "{d:.2} {d:.2} {d:.2}" l1 l5 (or (tui-dir-get d "load15") 0d0))
                 (btop-fmt 64 "{d:.2}" l1)))
         (nc (or (tui-info-num (tui-app-info app) "cores") 1d0))
         (x0 (if right (sat- (btop-rect-w (btop-reg-r g)) (+ 10 (tui-ulen tx))) 0))
         (x (+ x0 (btop-reg-text g x0 0 "Load avg: " +btop-plain+))))
    (btop-reg-text g x 0 tx (btop-pct-style (/ (* 100 l1) (zmax nc 1d0))))))

;;; ---------------------------------------------------------------- memory

(defun btop-mem-inks ()
  "vitals' four memory kinds in the theme's hues: app = used, wired =
available, comp = a blend of used and cached, cache = cached."
  (let* ((th (btop-t))
         (u (graph-grad-e (btheme-theme-used th)))
         (c (graph-grad-e (btheme-theme-cached th)))
         (comp (term-ink-rgb (floor (+ (term-ink-r8 u) (term-ink-r8 c)) 2)
                             (floor (+ (term-ink-g8 u) (term-ink-g8 c)) 2)
                             (floor (+ (term-ink-b8 u) (term-ink-b8 c)) 2))))
    (vector u (graph-grad-e (btheme-theme-available th)) comp (graph-grad-m (btheme-theme-cached th)))))

;;; Segment names as each OS reports them: macOS's Activity Monitor terms,
;;; and on Linux used (anonymous/app), kernel (unreclaimable slab, stacks,
;;; page tables), zram and buffers/cache.
(defparameter +btop-mem-names-mac+ #("app" "wired" "comp" "cache"))
(defparameter +btop-mem-names-linux+ #("used" "kernel" "zram" "cache"))

(defun btop-mem-names (app)
  (if (string= (or (tui-info-get (tui-app-info app) "os") "") "linux")
      +btop-mem-names-linux+
      +btop-mem-names-mac+))

(defun btop-mem-box (app r)
  (let* ((s (tui-app-scr app))
         (d (tui-app-dir app))
         (in (btop-box s r (btheme-theme-mem-box (btop-t)) "" "mem"))
         (iw (btop-rect-w (btop-reg-r in)))
         (ih (btop-rect-h (btop-reg-r in))))
    (when (or (< iw 8) (zerop ih)) (return-from btop-mem-box nil))
    (let ((pm (tui-dir-get d "psi.mem")))
      (when (and pm (>= pm 1))
        (unless *btop-bare*
          (btop-border-text s r 2 (- (btop-rect-h r) 1)
                            (btop-fmt 64 " memory pressure {d:.0}% stalled · io {d:.0}% " pm
                                      (or (tui-dir-get d "psi.io") 0d0))
                            (btop-warn-st)))))
    (let ((total (tui-dir-get d "mem.total")))
      (unless total
        (btop-reg-text in 0 0 "no memory data" +btop-plain+)
        (return-from btop-mem-box nil))
      (when (tui-app-mem-split app) (return-from btop-mem-box (btop-mem-split app in total)))
      (let* ((mem-inks (btop-mem-inks))
             ;; segment values: app, wired, comp (mem.comp or zram), cache (capped)
             (comp-name (cond ((btop-dir-has app "mem.comp") "mem.comp")
                              ((btop-dir-has app "zram.mem") "zram.mem")
                              (t nil)))
             (v (vector (or (tui-dir-get d "mem.app") 0d0) (or (tui-dir-get d "mem.wired") 0d0)
                        (if comp-name (or (tui-dir-get d comp-name) 0d0) 0d0) 0d0))
             (free (or (tui-dir-get d "mem.free") 0d0))
             (rest (zmax 0d0 (- total (svref v 0) (svref v 1) (svref v 2) free))))
        (setf (svref v 3) (zmin (or (tui-dir-get d "mem.cache") rest) rest))
        (let* ((used (+ (svref v 0) (svref v 1) (svref v 2)))
               (pct (/ (* 100 used) (zmax total 1d0)))
               ;; row 0: RAM ■■■■■■■■■■ 38% 23.5G/62.7G
               ;; narrow boxes: used only, so the meter keeps at least 6 cells
               (full (btop-fmt 40 "{s}/{s}" (btop-mib used) (btop-mib total)))
               (right (if (>= iw (+ 4 6 5 (tui-ulen full) 1)) full (btop-mib used)))
               (bw (sat- iw (+ 4 5 (tui-ulen right) 1))))
          (btop-reg-text in 0 0 "RAM" +btop-bold+)
          (when (> bw 0)
            (let ((acc 0d0) (drawn 0))
              (dotimes (k 4)
                (unless (and (= k 2) (null comp-name))
                  (incf acc (svref v k))
                  (let ((upto (truncate (graph-round (* (graph-clamp01 (/ acc total)) (f64 bw))))))
                    (loop while (< drawn upto)
                          do (btop-reg-put in (+ 4 drawn) 0 #x25A0 (term-style :fg (svref mem-inks k)))
                             (incf drawn)))))
              (loop while (< drawn bw)
                    do (btop-reg-put in (+ 4 drawn) 0 #x25A0 (term-style :fg (btheme-theme-meter-bg (btop-t))))
                       (incf drawn))))
          (btop-reg-text-r in (+ 4 bw 5) 0 (btop-fmt 8 "{d:.0}%" pct) (btop-pct-style pct))
          (btop-reg-text-r in iw 0 right +btop-plain+)
          (when (< ih 2) (return-from btop-mem-box nil))
          ;; legend, wrapped onto a second row when the box is narrow:
          ;; ■app 18.6G ■wired 1.5G ■comp 3.4G ■cache 37.6G free 1.5G
          (let* ((x 0) (ly 1)
                 (names (btop-mem-names app))
                 (avail (tui-dir-get d "mem.avail"))
                 (linux (eq names +btop-mem-names-linux+)))
            (dotimes (k 6)
              (block item
                (when (and (= k 2) (null comp-name)) (return-from item))
                (when (and (= k 5) (or (not linux) (null avail))) (return-from item))
                (let* ((tx (cond ((< k 4) (btop-fmt 32 "{s} {s}" (svref names k) (btop-mib (svref v k))))
                                 ((= k 4) (btop-fmt 32 "free {s}" (btop-mib free)))
                                 (t (btop-fmt 32 "avail {s}" (btop-mib avail)))))
                       (tst (if (< k 4) +btop-plain+ (btop-st (graph-grad-m (btheme-theme-free (btop-t))))))
                       (need (+ (tui-ulen tx) (if (< k 4) 1 0))))
                  (when (and (> x 0) (> (+ x need) iw))
                    (when (>= (1+ ly) (sat- ih 1)) (return))
                    (incf ly)
                    (setf x 0))
                  (when (< k 4) (incf x (btop-reg-text in x ly "■" (term-style :fg (svref mem-inks k)))))
                  (incf x (1+ (btop-reg-text in x ly tx tst))))))
            (when (< ih (+ ly 2)) (return-from btop-mem-box nil))
            ;; the rest: the same stack over time, as a braille area chart
            (let ((srcs (vector (btop-track app "mem.app") (btop-track app "mem.wired")
                                (if comp-name (btop-track app comp-name) nil) (btop-track app "mem.cache"))))
              (btop-stacked-graph (btop-reg-sub in 0 (1+ ly) iw (- ih ly 1)) srcs mem-inks total))))))))

(defun btop-stacked-graph (g srcs inks top)
  "Braille stacked area chart: each sample stacks SRCS[0..] from the bottom;
a cell takes the colour of the segment covering most of its dots."
  (let ((w (btop-rect-w (btop-reg-r g)))
        (h (btop-rect-h (btop-reg-r g))))
    (when (or (zerop w) (zerop h) (not (> top 0))) (return-from btop-stacked-graph nil))
    (let* ((n (* 2 w))
           (dots (f64 (* h 4)))
           (ns (length srcs))
           (cum (vector (make-array 5 :element-type 'fixnum :initial-element 0)
                        (make-array 5 :element-type 'fixnum :initial-element 0))))
      (dotimes (cx w)
        (dotimes (sub 2)
          (let ((acc 0d0) (c (svref cum sub)))
            (setf (aref c 0) 0)
            (dotimes (k ns)
              (let ((x (graph-src-at (svref srcs k) n (+ (* 2 cx) sub))))
                (incf acc (if x (f64 x) 0d0)))
              (setf (aref c (1+ k)) (truncate (graph-round (* (graph-clamp01 (/ acc top)) dots)))))))
        (let ((c0 (svref cum 0)) (c1 (svref cum 1)))
          (dotimes (row h)
            (let* ((base (* (- h 1 row) 4)) ; dots below this row
                   (fl (min 4 (sat- (aref c0 ns) base)))
                   (fr (min 4 (sat- (aref c1 ns) base))))
              (if (and (zerop fl) (zerop fr))
                  (btop-reg-put g cx row 32 +btop-plain+)
                  (let ((best 0) (best-n 0))
                    (dotimes (k ns)
                      (let ((cnt 0))
                        (dolist (c (list c0 c1))
                          (let ((lo (max (aref c k) base))
                                (hi (min (aref c (1+ k)) (+ base 4))))
                            (incf cnt (sat- hi lo))))
                        (when (> cnt best-n) (setf best-n cnt best k))))
                    (btop-reg-put g cx row (graph-cell fl fr :up) (term-style :fg (svref inks best))))))))))))

(defun btop-mem-grad (series)
  "btop's gradient for a memory kind (split view)."
  (let ((th (btop-t)))
    (cond ((ends-with series ".avail") (btheme-theme-available th))
          ((ends-with series ".cache") (btheme-theme-cached th))
          ((ends-with series ".free") (btheme-theme-free th))
          (t (btheme-theme-used th)))))

(defun btop-mem-split (app in total)
  "mem_graphs = \"split\": one labelled history per kind."
  (let* ((d (tui-app-dir app))
         (mac (string= (or (tui-info-get (tui-app-info app) "os") "") "macos"))
         (items (if mac
                    '(("App" . "mem.app") ("Wired" . "mem.wired") ("Compressed" . "mem.comp")
                      ("Cached" . "mem.cache") ("Free" . "mem.free"))
                    '(("Used" . "mem.app") ("Kernel" . "mem.wired") ("Zram" . "zram.mem")
                      ("Cached" . "mem.cache") ("Free" . "mem.free") ("Available" . "mem.avail"))))
         (iw (btop-rect-w (btop-reg-r in)))
         (ih (btop-rect-h (btop-reg-r in))))
    (btop-reg-text in 0 0 "Total:" +btop-bold+)
    (btop-reg-text-r in iw 0 (btop-mib total) +btop-bold+)
    (let* ((rows (- ih 1))
           (k (length items))
           (per (floor rows k)))
      (loop for (label . series) in items for i from 0
            do (let* ((v (tui-dir-get d series))
                      (pct (and v (/ (* 100 v) (zmax total 1d0))))
                      (val (if v (btop-mib v) "-"))
                      (ptxt (if pct (btop-fmt 8 "{d:.0}%" pct) ""))
                      (src (btop-track app series)))
                 (if (>= per 2)
                     ;; "Used:      42%      13.3G" then its history below
                     (let* ((y (+ 1 (* i per)))
                            (x (btop-reg-text in 0 y (btop-fmt 16 "{s}:" label) +btop-plain+)))
                       (btop-reg-text-r in (max (+ x 5) 16) y ptxt (btop-pct-style pct))
                       (btop-reg-text-r in iw y val +btop-plain+)
                       (btop-reg-graph-at in 0 (1+ y) iw (- per 1) src
                                          (make-graph-opts :top total :grad (btop-mem-grad series))))
                     (let ((y (1+ i)))
                       (when (>= y ih) (return))
                       (let* ((lw (if (>= iw 30) 12 6))
                              (lab (btop-fmt 16 "{s}:" (tui-ucut label (- lw 1))))
                              (vw (tui-ulen val))
                              (gx (+ lw 5)))
                         (btop-reg-text in 0 y lab +btop-plain+)
                         (btop-reg-text-r in (+ lw 4) y ptxt (btop-pct-style pct))
                         (when (> iw (+ gx vw 2))
                           (btop-reg-graph-at in gx y (- iw gx vw 1) 1 src
                                              (make-graph-opts :top total :color :value :grad (btop-mem-grad series))))
                         (btop-reg-text-r in iw y val +btop-plain+)))))))))

;;; ---------------------------------------------------------------- disks

(defstruct (btop-disk-ent (:copier copy-btop-disk-ent))
  (label "")
  (kind :fs) ; :fs :swap :bare
  (size 0d0)
  (used 0d0)
  (ms (make-btop-max-src))
  (has-io nil)
  (rd 0d0)
  (wr 0d0)
  (util nil))

(defun btop-disk-ent-rows (e m)
  "Rows this entry takes in layout mode M (4: name, IO, Used, Free; 3: no
Free; 2: name with rates, Used; 1: one line)."
  (ecase (btop-disk-ent-kind e)
    (:fs m)
    (:swap (cond ((= m 4) 3) ((>= m 2) 2) (t 1)))
    (:bare (if (>= m 2) 2 1))))

(defun btop-disk-box (app r)
  (let* ((s (tui-app-scr app))
         (d (tui-app-dir app))
         (info (tui-app-info app))
         (in (btop-box s r (btheme-theme-mem-box (btop-t)) "" "disks"))
         (iw (btop-rect-w (btop-reg-r in)))
         (ih (btop-rect-h (btop-reg-r in)))
         (names (tui-dir-names d))
         (ents (make-array 24 :initial-element nil))
         (n 0)
         ;; the only disk, when filesystems do not name theirs (macOS)
         (only-disk nil)
         (ndisk 0))
    (when (or (< iw 12) (zerop ih)) (return-from btop-disk-box nil))
    (loop for name across names
          do (when (and (starts-with name "d.") (ends-with name ".u") (>= (length name) 4))
               (incf ndisk)
               (setf only-disk (subseq name 2 (- (length name) 2)))))
    (unless (= ndisk 1) (setf only-disk nil))
    (loop for name across names
          do (block one
               (when (>= (+ n 2) 24) (return))
               (unless (and (starts-with name "fs.") (ends-with name ".size") (>= (length name) 8))
                 (return-from one))
               (let* ((label (subseq name 3 (- (length name) 5)))
                      (e (make-btop-disk-ent :label label :kind :fs)))
                 (setf (btop-disk-ent-size e) (or (tui-dir-get d name) 0d0))
                 (setf (btop-disk-ent-used e) (or (tui-dir-get d (btop-fmt 96 "fs.{s}.used" label)) 0d0))
                 (dolist (dev (split-scalar (or (tui-info-get info (btop-fmt 96 "fs.{s}.dev" label)) (or only-disk "")) #\,))
                   (block dv
                     (when (zerop (length dev)) (return-from dv))
                     (let ((src (btop-track app (btop-fmt 96 "d.{s}.u" dev))))
                       (when (null src) (return-from dv))
                       (when (< (btop-max-src-n (btop-disk-ent-ms e)) 8)
                         (btop-max-src-add (btop-disk-ent-ms e) src))
                       (setf (btop-disk-ent-has-io e) t)
                       (incf (btop-disk-ent-rd e) (or (tui-dir-get d (btop-fmt 96 "d.{s}.r" dev)) 0d0))
                       (incf (btop-disk-ent-wr e) (or (tui-dir-get d (btop-fmt 96 "d.{s}.w" dev)) 0d0)))))
                 (setf (svref ents n) e)
                 (incf n))))
    (let ((swap-total (or (tui-dir-get d "swap.total") 0d0)))
      (when (and (btheme-opts-swap-disk *btheme-opts*) (> swap-total 0))
        (setf (svref ents n) (make-btop-disk-ent :label "swap" :kind :swap :size swap-total
                                                 :used (or (tui-dir-get d "swap.used") 0d0)))
        (incf n)))
    ;; disks under no listed filesystem get an I/O entry (as classic shows)
    (unless only-disk
      (loop for name across names
            do (block one
                 (when (= n 24) (return))
                 (unless (and (starts-with name "d.") (ends-with name ".u") (>= (length name) 4))
                   (return-from one))
                 (let ((dev (subseq name 2 (- (length name) 2)))
                       (claimed nil))
                   (dotimes (j n)
                     (let ((e (svref ents j)))
                       (when (eq (btop-disk-ent-kind e) :fs)
                         (dolist (x (split-scalar (or (tui-info-get info (btop-fmt 96 "fs.{s}.dev" (btop-disk-ent-label e))) "") #\,))
                           (when (string= x dev) (setf claimed t))))))
                   (when claimed (return-from one))
                   (let ((e (make-btop-disk-ent :label dev :kind :bare :has-io t)))
                     (btop-max-src-add (btop-disk-ent-ms e) (btop-track app name))
                     (setf (btop-disk-ent-rd e) (or (tui-dir-get d (btop-fmt 96 "d.{s}.r" dev)) 0d0)
                           (btop-disk-ent-wr e) (or (tui-dir-get d (btop-fmt 96 "d.{s}.w" dev)) 0d0)
                           (btop-disk-ent-util e) (tui-dir-get d name))
                     (setf (svref ents n) e)
                     (incf n))))))
    (when (zerop n)
      (btop-reg-text in 0 0 "no filesystems" +btop-plain+)
      (return-from btop-disk-box nil))
    ;; the most detailed mode that fits every entry
    (let ((mode 4))
      (loop while (> mode 1)
            do (let ((need 0))
                 (dotimes (j n) (incf need (btop-disk-ent-rows (svref ents j) mode)))
                 (when (<= need ih) (return))
                 (decf mode)))
      (let ((y 0))
        (dotimes (ei n)
          (when (>= y ih) (return))
          (let* ((e (svref ents ei))
                 (rows (btop-disk-ent-rows e mode))
                 (g (btop-reg-sub in 0 y iw rows))
                 (ec (copy-btop-disk-ent e)))
            (incf y rows)
            (unless (eq (btop-disk-ent-kind e) :swap)
              (setf (btop-disk-ent-label ec) (tui-masked 2 "disk" (1+ ei) (btop-disk-ent-label e) 16)))
            (btop-disk-entry app g ec mode)))))))

(defun btop-disk-entry (app g e mode)
  (declare (ignore app))
  (let* ((w (btop-rect-w (btop-reg-r g)))
         (label (btop-disk-ent-label e))
         (size (btop-disk-ent-size e))
         (used (btop-disk-ent-used e))
         (lw (min (max (tui-ulen label) 4) 12))
         (pct (if (> size 0) (/ (* 100 used) size) nil)))
    (when (= mode 1)
      ;; name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
      (btop-reg-text g 0 0 (tui-ucut label lw) (btop-title-st))
      (when (eq (btop-disk-ent-kind e) :bare)
        (return-from btop-disk-entry (btop-io-line g (1+ lw) e t)))
      (let* ((tail (btop-fmt 40 "{s}/{s}" (btop-mib used) (btop-mib size)))
             (mx (1+ lw))
             (room (sat- w (+ mx 5 (tui-ulen tail) 1))))
        (when (> room 0) (btop-reg-meter-g g mx 0 room pct (btheme-theme-used (btop-t))))
        (btop-reg-text-r g (+ mx room 5) 0 (if pct (btop-fmt 8 "{d:.0}%" pct) "") (btop-pct-style pct))
        (btop-reg-text-r g w 0 tail +btop-plain+)
        (return-from btop-disk-entry nil)))
    ;; header: "name ───── ▼1.2M ▲300K ── 1.81T"
    (btop-reg-text g 0 0 (tui-ucut label lw) (btop-title-st))
    (let* ((bare (eq (btop-disk-ent-kind e) :bare))
           (size-s (if bare "" (btop-mib size)))
           (x (min (length label) lw))
           (end (sat- w (1+ (tui-ulen size-s))))
           (rates (if (and (btop-disk-ent-has-io e) (btheme-opts-io-stat *btheme-opts*))
                      (btop-fmt 48 " ▼{s} ▲{s} " (tui-human (* (btop-disk-ent-rd e) 1024) "" 16)
                                (tui-human (* (btop-disk-ent-wr e) 1024) "" 16))
                      ""))
           (rx (sat- end (tui-ulen rates)))
           (y 1))
      (loop while (< x (sat- w (tui-ulen size-s)))
            do (btop-reg-put g x 0 #x2500 (btop-div-st))
               (incf x))
      (when (and (> (length rates) 0) (> rx (+ lw 2))) (btop-reg-text g rx 0 rates +btop-plain+))
      (when (> (length size-s) 0) (btop-reg-text-r g w 0 size-s +btop-plain+))
      ;; IO row (modes 3 and 4)
      (when (or (>= mode 3) bare)
        (when (and (btop-disk-ent-has-io e) (< y (btop-rect-h (btop-reg-r g))))
          (btop-io-line (btop-reg-sub g 0 y w 1) 0 e nil)
          (incf y)))
      (when bare (return-from btop-disk-entry nil))
      ;; Used / Free
      (let ((rows-left (sat- (btop-rect-h (btop-reg-r g)) y))
            (fields (list (list "Used:" used (btheme-theme-used (btop-t)))
                          (list "Free:" (zmax 0d0 (- size used)) (btheme-theme-free (btop-t))))))
        (loop for (l v grad) in fields for k from 0 below (min rows-left 2)
              do (let* ((fp (if (> size 0) (/ (* 100 v) size) nil))
                        (vs (btop-mib v))
                        (mx 12))
                   (btop-reg-text g 1 y l +btop-plain+)
                   (btop-reg-text-r g 11 y (if fp (btop-fmt 8 "{d:.0}%" fp) "") (btop-pct-style fp))
                   (when (> w (+ mx (tui-ulen vs) 2))
                     (btop-reg-meter-g g mx y (- w mx (tui-ulen vs) 1) fp grad))
                   (btop-reg-text-r g w y vs +btop-plain+)
                   (incf y)))))))

(defun btop-io-line (g x0 e rates)
  "\" IO% ⣀⣀⣤⣶\" (and with RATES: \"▼1M ▲2M 12%\" at the end)."
  (let* ((w (btop-rect-w (btop-reg-r g)))
         (util (btop-disk-ent-util e))
         (tail (if rates
                   (btop-fmt 48 "▼{s} ▲{s} {s}" (tui-human (* (btop-disk-ent-rd e) 1024) "" 16)
                             (tui-human (* (btop-disk-ent-wr e) 1024) "" 16)
                             (if util (btop-fmt 8 "{d:3.0}%" util) ""))
                   ""))
         (tx (sat- w (tui-ulen tail))))
    (when (and (> (length tail) 0) (> tx (1+ x0))) (btop-reg-text-r g w 0 tail +btop-plain+))
    (btop-reg-text g (1+ x0) 0 "IO%" +btop-plain+)
    (let ((gx (+ x0 5))
          (gend (if (> (length tail) 0) (sat- tx 1) (sat- w 1))))
      (when (> gend (+ gx 2))
        (btop-reg-graph-at g gx 0 (- gend gx) 1 (btop-disk-ent-ms e)
                           (make-graph-opts :grad (btheme-theme-cpu (btop-t)) :color :value
                                            :baseline (btheme-theme-inactive-fg (btop-t))))))))

;;; ---------------------------------------------------------------- network

(defun btop-net-box (app r)
  (let* ((s (tui-app-scr app))
         (d (tui-app-dir app))
         (col (btheme-theme-net-box (btop-t)))
         (in (btop-box s r col "" "net"))
         (iw (btop-rect-w (btop-reg-r in)))
         (ih (btop-rect-h (btop-reg-r in)))
         (names (tui-dir-names d))
         (best "")
         (best-tot -1d0)
         (rx-tot nil)
         (tx-tot nil))
    (when (or (< iw 10) (< ih 2)) (return-from btop-net-box nil))
    ;; physical interfaces: the busiest names the box, totals are summed
    (loop for name across names
          do (when (and (starts-with name "n.") (ends-with name ".rxtot") (>= (length name) 8))
               (let* ((ifn (subseq name 2 (- (length name) 6)))
                      (kind (tui-app-iface-kind app ifn)))
                 (when (or (string= kind "ether") (string= kind "wifi"))
                   (let ((rt (or (tui-dir-get d name) 0d0))
                         (tt (or (tui-dir-get d (btop-fmt 96 "n.{s}.txtot" ifn)) 0d0)))
                     (setf rx-tot (+ (or rx-tot 0d0) rt)
                           tx-tot (+ (or tx-tot 0d0) tt))
                     (when (> (+ rt tt) best-tot)
                       (setf best-tot (+ rt tt) best ifn)))))))
    (when (zerop (length best))
      ;; no totals yet (older daemon): first physical interface with a rate
      (loop for name across names
            do (when (and (starts-with name "n.") (ends-with name ".rx") (>= (length name) 5))
                 (let* ((ifn (subseq name 2 (- (length name) 3)))
                        (kind (tui-app-iface-kind app ifn)))
                   (when (or (string= kind "ether") (string= kind "wifi"))
                     (setf best ifn)
                     (return))))))
    ;; title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐auto┌┐en0┌"
    (let* ((x (+ 2 (btop-tag-width (list (btop-seg "net" 0)))))
           (ip (if (and (> (length best) 0) (= *tui-privacy* 0))
                   (or (tui-info-get (tui-app-info app) (btop-fmt 64 "addr.{s}" best)) "")
                   ""))
           (end (- (btop-rect-w r) 1)))
      (incf x (btop-tag s r x 0 col (list (btop-seg ip (btop-title-st))) nil))
      (when (< *tui-privacy* 2)
        (setf end (sat- end (btop-tag-r s r end 0 col (list (btop-seg best (btop-title-st))) nil))))
      (let ((sync-st (if (tui-app-net-sync app) (btop-title-st) (btop-inactive))))
        (when (> end (+ x 8))
          (btop-tag-r s r end 0 col (list (btop-seg "s" (btop-hi-st)) (btop-seg "ync" sync-st)) nil))))
    (let ((ts-rx nil) (ts-tx nil))
      (loop for name across names
            do (when (and (starts-with name "n.") (>= (length name) 6))
                 (let ((is-rx (ends-with name ".rx")))
                   (when (and (or is-rx (ends-with name ".tx"))
                              (string= (tui-app-iface-kind app (subseq name 2 (- (length name) 3))) "tailscale"))
                     (let ((v (* (or (tui-dir-get d name) 0d0) 1024)))
                       (if is-rx
                           (setf ts-rx (+ (or ts-rx 0d0) v))
                           (setf ts-tx (+ (or ts-tx 0d0) v))))))))
      (when (or ts-rx ts-tx)
        (let ((tx (btop-fmt 80 "{s} ▼{s} ▲{s}" (tui-vpn-label) (btop-rate-str (or ts-rx 0d0) 24)
                            (btop-rate-str (or ts-tx 0d0) 24))))
          (unless *btop-bare*
            (btop-tag-r s r (- (btop-rect-w r) 1) (- (btop-rect-h r) 1) col (list (btop-seg tx (btop-gtext))) t)))))
    (let* ((der (tui-app-derive app (tui-app-dir app)))
           (zoomed (tui-app-zoomed app))
           (z (tui-app-z app))
           (rx-src (btop-pick app (tui-app-h-rx app) (tui-zoom-rx z)))
           (tx-src (btop-pick app (tui-app-h-tx app) (tui-zoom-tx z)))
           ;; rates box on the right when there is room, else two lines below
           (ib-w 27)
           (side (and (>= iw (+ ib-w 20)) (>= ih 6)))
           (info-rows (if side 0 (min 2 (sat- ih 2))))
           (gw (if side (- iw ib-w) iw))
           (gh-total (- ih info-rows))
           (up-h (floor (1+ gh-total) 2))
           (dn-h (- gh-total up-h))
           (n (* 2 gw))
           (rx-max (btop-src-max rx-src n))
           (tx-max (btop-src-max tx-src n))
           (rtop (btop-nice-rate rx-max))
           (ttop (btop-nice-rate tx-max)))
      (when (tui-app-net-sync app)
        (setf rtop (zmax rtop ttop)
              ttop rtop))
      (btop-reg-graph-at in 0 0 gw up-h rx-src
                         (make-graph-opts :top rtop :dir :up :grad (btheme-theme-download (btop-t))))
      (btop-reg-graph-at in 0 up-h gw dn-h tx-src
                         (make-graph-opts :top ttop :dir :down :grad (btheme-theme-upload (btop-t))))
      ;; scale labels: top-left and bottom-left
      (when (> gw 8)
        (btop-reg-text in 0 0 (tui-human rtop "" 24) (btop-gtext))
        (when (> dn-h 0) (btop-reg-text in 0 (- gh-total 1) (tui-human ttop "" 24) (btop-gtext))))
      (let ((rx (or (tui-derived-rx der) 0d0))
            (tx (or (tui-derived-tx der) 0d0)))
        (cond
          (side
           ;; "▼ 5.97 KiB/s (0.05 Mbps)" / "▼ Top: …" / "▼ Total: …", then ▲
           (let* ((per (cond ((>= ih 10) 3) ((>= ih 8) 2) (t 1)))
                  (gap (if (>= ih (+ (* 2 per) 3)) 1 0))
                  (bh (+ (* 2 per) gap 2))
                  (ir (btop-reg-r in))
                  (br (make-btop-rect :x (+ (btop-rect-x ir) gw) :y (+ (btop-rect-y ir) (floor (sat- ih bh) 2))
                                      :w ib-w :h (min bh ih)))
                  (div (btheme-theme-div-line (btop-t))))
             (btop-frame s br div)
             (btop-tag s br 2 0 div (list (btop-seg "download" (btop-title-st))) nil)
             (btop-tag s br 2 (- (btop-rect-h br) 1) div (list (btop-seg "upload" (btop-title-st))) t)
             (let ((g (btop-reg-sub (btop-reg s br) 1 1 (- (btop-rect-w br) 2) (sat- (btop-rect-h br) 2))))
               (btop-net-info g 0 per "▼" (graph-grad-e (btheme-theme-download (btop-t))) rx rx-max rx-tot zoomed)
               (btop-net-info g (+ per gap) per "▲" (graph-grad-e (btheme-theme-upload (btop-t))) tx tx-max tx-tot zoomed))))
          ((> info-rows 0)
           (let ((y0 gh-total))
             (btop-reg-text in 0 y0 (btop-fmt 96 "▼ {s}  ▲ {s}" (btop-rate-str rx 24) (btop-rate-str tx 24)) +btop-plain+)
             (when (> info-rows 1)
               (let ((t2 (if rx-tot
                             (btop-fmt 96 "Total ▼ {s} ▲ {s}" (btop-mib rx-tot 24) (btop-mib (or tx-tot 0d0) 24))
                             (btop-fmt 96 "Top ▼ {s} ▲ {s}" (btop-rate-str rx-max 24) (btop-rate-str tx-max 24)))))
                 (btop-reg-text in 0 (1+ y0) t2 +btop-plain+))))))))))

(defun btop-net-info (g y rows arrow col now top total zoomed)
  (let ((gh (btop-rect-h (btop-reg-r g)))
        (gw (btop-rect-w (btop-reg-r g))))
    (when (or (zerop rows) (>= y gh)) (return-from btop-net-info nil))
    (btop-reg-text g 0 y arrow (btop-st col))
    (btop-reg-text g 2 y (btop-fmt 64 "{s} ({s})" (btop-rate-str now 24) (btop-mbps now 24)) +btop-plain+)
    (when (and (> rows 1) (< (1+ y) gh))
      (btop-reg-text g 0 (1+ y) arrow (btop-st col))
      (btop-reg-text g 2 (1+ y) (if zoomed "Peak:" "Top:") +btop-plain+)
      (btop-reg-text-r g gw (1+ y) (btop-rate-str top 24) +btop-plain+))
    (when (and (> rows 2) (< (+ y 2) gh) total)
      (btop-reg-text g 0 (+ y 2) arrow (btop-st col))
      (btop-reg-text g 2 (+ y 2) "Total:" +btop-plain+)
      (btop-reg-text-r g gw (+ y 2) (btop-mib total 24) +btop-plain+))))
