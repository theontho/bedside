;;;; term.lisp: terminal output (port of zig/src/term.zig).
;;;;
;;;; A cell grid with front/back buffers; each frame writes only changed
;;;; cells (cursor moves + SGR + UTF-8) in one write(). Buffers are sized on
;;;; resize only, so steady-state rendering does not allocate.
;;;;
;;;; Representation: Zig's packed structs become integers with the same bit
;;;; layout. An Ink (u26) is (kind << 24) | v, kind 0 default, 1 ansi,
;;;; 2 x256, 3 rgb. A Style (u64) is fg | bg << 26 | bold << 52 | dim << 53,
;;;; a fixnum, so a cell comparison stays one integer compare. A Screen
;;;; keeps codepoints and styles in two typed arrays.

(in-package :vitals)

;;; Color enum: default red green yellow blue magenta cyan white -> 0..7
(defconstant +term-default+ 0)
(defconstant +term-red+ 1)
(defconstant +term-green+ 2)
(defconstant +term-yellow+ 3)
(defconstant +term-blue+ 4)
(defconstant +term-magenta+ 5)
(defconstant +term-cyan+ 6)
(defconstant +term-white+ 7)

(defconstant +term-ink-default+ 0)
(defconstant +term-ink-ansi+ 1)
(defconstant +term-ink-x256+ 2)
(defconstant +term-ink-rgb+ 3)

(deftype term-ink () '(unsigned-byte 26))
(deftype term-style () '(unsigned-byte 54))

(defconstant +term-ink-none+ 0)

(declaim (inline term-ink-ansi term-ink-idx term-ink-rgb term-ink-r8 term-ink-g8 term-ink-b8
                 term-ink-kind term-ink-v term-style term-style-fgc term-style-ink term-style-fg
                 term-style-bg term-style-bold term-style-dim term-style-with-fg term-style-with-bg))

(defun term-ink-ansi (col)
  (if (= col +term-default+) 0 (logior (ash +term-ink-ansi+ 24) col)))
(defun term-ink-idx (i) (logior (ash +term-ink-x256+ 24) (logand i #xFF)))
(defun term-ink-rgb (r g b)
  (logior (ash +term-ink-rgb+ 24) (ash (logand r #xFF) 16) (ash (logand g #xFF) 8) (logand b #xFF)))
(defun term-ink-kind (k) (ldb (byte 2 24) k))
(defun term-ink-v (k) (ldb (byte 24 0) k))
(defun term-ink-r8 (k) (ldb (byte 8 16) k))
(defun term-ink-g8 (k) (ldb (byte 8 8) k))
(defun term-ink-b8 (k) (ldb (byte 8 0) k))

(defun term-style (&key (fg 0) (bg 0) bold dim)
  "Zig Style{ .fg, .bg, .bold, .dim } as its integer."
  (logior fg (ash bg 26) (if bold (ash 1 52) 0) (if dim (ash 1 53) 0)))
(defun term-style-fg (st) (ldb (byte 26 0) st))
(defun term-style-bg (st) (ldb (byte 26 26) st))
(defun term-style-bold (st) (logbitp 52 st))
(defun term-style-dim (st) (logbitp 53 st))
(defun term-style-with-fg (st fg) (dpb fg (byte 26 0) st))
(defun term-style-with-bg (st bg) (dpb bg (byte 26 26) st))
(defun term-style-fgc (col) (term-ink-ansi col))
(defun term-style-ink (k) k)

(defconstant +term-plain+ 0)
(defconstant +term-dim+ (ash 1 53))
(defconstant +term-bold+ (ash 1 52))

;;; How RGB inks are written: as 24-bit SGR when the terminal says it can
;;; (COLORTERM=truecolor or 24bit), else mapped to the 256-colour cube.
(defvar *term-color-mode* :x256)

(defun term-detect-color-mode ()
  (let ((ct (sys-getenv "COLORTERM")))
    (if (and ct (or (string= ct "truecolor") (string= ct "24bit"))) :truecolor :x256)))

(defun term-to256 (r g b)
  "Nearest xterm-256 index for an RGB colour (6x6x6 cube or the grey ramp)."
  (declare (type (unsigned-byte 8) r g b))
  (flet ((f (x) (cond ((< x 48) 0) ((< x 115) 1) (t (floor (- x 35) 40))))
         (lvl (i) (if (zerop i) 0 (+ 55 (* i 40))))
         (d (ar ag ab br bg bb) (+ (* (- ar br) (- ar br)) (* (- ag bg) (- ag bg)) (* (- ab bb) (- ab bb)))))
    (let* ((qr (f r)) (qg (f g)) (qb (f b))
           (cube (+ 16 (* 36 qr) (* 6 qg) qb))
           (avg (floor (+ r g b) 3))
           (gi (if (> avg 238) 23 (max 0 (floor (- avg 3) 10))))
           (gv (+ 8 (* gi 10)))
           (dc (d r g b (lvl qr) (lvl qg) (lvl qb)))
           (dg (d r g b gv gv gv)))
      (if (< dg dc) (+ 232 gi) cube))))

;;; ------------------------------------------------------------ UTF-8

(declaim (inline term-utf8-seq-len))
(defun term-utf8-seq-len (b)
  "std.unicode.utf8ByteSequenceLength: 1..4, or nil for an invalid lead byte."
  (declare (type (unsigned-byte 8) b))
  (cond ((< b #x80) 1)
        ((= (logand b #xE0) #xC0) 2)
        ((= (logand b #xF0) #xE0) 3)
        ((= (logand b #xF8) #xF0) 4)
        (t nil)))

(defun term-utf8-decode (s i l)
  "std.unicode.utf8Decode of S[i..i+l) (l from term-utf8-seq-len): the
codepoint, or nil (bad continuation, overlong, surrogate, > U+10FFFF)."
  (declare (type string s) (type fixnum i l))
  (let ((b0 (char-code (char s i))))
    (if (= l 1)
        b0
        (let ((cp (logand b0 (case l (2 #x1F) (3 #x0F) (t #x07)))))
          (loop for k from 1 below l
                do (let ((b (char-code (char s (+ i k)))))
                     (unless (= (logand b #xC0) #x80) (return-from term-utf8-decode nil))
                     (setf cp (logior (ash cp 6) (logand b #x3F)))))
          (case l
            (2 (if (< cp #x80) nil cp))
            (3 (if (or (< cp #x800) (<= #xD800 cp #xDFFF)) nil cp))
            (t (if (or (< cp #x10000) (> cp #x10FFFF)) nil cp)))))))

(defun term-utf8-encode (cp buf pos)
  "Encode CP into octets BUF at POS; the new position, or nil (surrogate or
out of range: Zig's utf8Encode error)."
  (declare (type (unsigned-byte 32) cp) (type octets buf) (type fixnum pos))
  (cond ((< cp #x80) (setf (aref buf pos) cp) (+ pos 1))
        ((< cp #x800)
         (setf (aref buf pos) (logior #xC0 (ash cp -6))
               (aref buf (+ pos 1)) (logior #x80 (logand cp #x3F)))
         (+ pos 2))
        ((< cp #x10000)
         (when (<= #xD800 cp #xDFFF) (return-from term-utf8-encode nil))
         (setf (aref buf pos) (logior #xE0 (ash cp -12))
               (aref buf (+ pos 1)) (logior #x80 (logand (ash cp -6) #x3F))
               (aref buf (+ pos 2)) (logior #x80 (logand cp #x3F)))
         (+ pos 3))
        ((<= cp #x10FFFF)
         (setf (aref buf pos) (logior #xF0 (ash cp -18))
               (aref buf (+ pos 1)) (logior #x80 (logand (ash cp -12) #x3F))
               (aref buf (+ pos 2)) (logior #x80 (logand (ash cp -6) #x3F))
               (aref buf (+ pos 3)) (logior #x80 (logand cp #x3F)))
         (+ pos 4))
        (t nil)))

;;; ------------------------------------------------------------ screen

(deftype term-cells () '(simple-array (unsigned-byte 32) (*)))
(deftype term-styles () '(simple-array (unsigned-byte 64) (*)))

(defstruct (term-screen (:constructor make-term-screen ()))
  (w 0 :type fixnum)
  (h 0 :type fixnum)
  (back-ch (make-array 0 :element-type '(unsigned-byte 32)) :type term-cells)
  (back-st (make-array 0 :element-type '(unsigned-byte 64)) :type term-styles)
  (front-ch (make-array 0 :element-type '(unsigned-byte 32)) :type term-cells)
  (front-st (make-array 0 :element-type '(unsigned-byte 64)) :type term-styles)
  (out (make-octets 0) :type octets)
  (full t)
  ;; Writes that fell outside the screen (clipped); layout tests expect 0.
  (clipped 0 :type fixnum))

;;; Longest SGR sequence: "\x1b[0;1;2;38;2;255;255;255;48;2;255;255;255m".
(defconstant +term-screen-max-sgr+ 48)

(defun term-screen-resize (s w h)
  (unless (and (= w (term-screen-w s)) (= h (term-screen-h s)))
    (let ((n (* w h)))
      (setf (term-screen-back-ch s) (make-array n :element-type '(unsigned-byte 32) :initial-element 32)
            (term-screen-back-st s) (make-array n :element-type '(unsigned-byte 64) :initial-element 0)
            (term-screen-front-ch s) (make-array n :element-type '(unsigned-byte 32) :initial-element 32)
            (term-screen-front-st s) (make-array n :element-type '(unsigned-byte 64) :initial-element 0)
            ;; worst case per cell: cursor move (12) + SGR (max_sgr) + 4 bytes UTF-8
            (term-screen-out s) (make-octets (+ (* n (+ 12 +term-screen-max-sgr+ 4)) 64))
            (term-screen-w s) w
            (term-screen-h s) h
            (term-screen-full s) t))))

(defun term-screen-resize-grid (s w h)
  "A grid that is drawn into but never flushed (the host view's page taller
than the window): no front buffer, no output buffer."
  (unless (and (= w (term-screen-w s)) (= h (term-screen-h s)))
    (let ((n (* w h)))
      (setf (term-screen-back-ch s) (make-array n :element-type '(unsigned-byte 32) :initial-element 32)
            (term-screen-back-st s) (make-array n :element-type '(unsigned-byte 64) :initial-element 0)
            (term-screen-w s) w
            (term-screen-h s) h))))

(defun term-screen-clear (s)
  (fill (term-screen-back-ch s) 32)
  (fill (term-screen-back-st s) 0)
  nil)

(declaim (inline term-screen-put))
(defun term-screen-put (s x y ch st)
  (declare (type term-screen s) (type fixnum x y) (type (unsigned-byte 32) ch) (type (unsigned-byte 64) st))
  (if (or (>= x (term-screen-w s)) (>= y (term-screen-h s)) (< x 0) (< y 0))
      (incf (term-screen-clipped s))
      (let ((i (+ (* y (term-screen-w s)) x)))
        (setf (aref (term-screen-back-ch s) i) ch
              (aref (term-screen-back-st s) i) st)))
  nil)

(defun term-screen-text (s x y str st maxw)
  "Write text at (x, y), clipped at MAXW cells; returns cells used. Text
from other hosts may be invalid UTF-8: each bad byte is U+FFFD."
  (declare (optimize (speed 3) (safety 1))
           (type term-screen s) (type fixnum x y maxw) (type string str) (type (unsigned-byte 64) st))
  (let ((n 0) (i 0) (len (length str)))
    (declare (type fixnum n i len))
    (loop while (< i len)
          do (when (>= n maxw) (return))
             (let ((cp #xFFFD) (l 1)
                   (sl (term-utf8-seq-len (char-code (char str i)))))
               (declare (type fixnum l))
               (when (and sl (<= (+ i sl) len))
                 (let ((d (term-utf8-decode str i sl)))
                   (when d (setf cp d l sl))))
               (term-screen-put s (+ x n) y cp st)
               (incf n)
               (incf i l)))
    n))

(defun term-screen-repeat (s x y ch n st)
  (dotimes (i n) (term-screen-put s (+ x i) y ch st)))

(declaim (inline term-add))
(defun term-add (buf pos str)
  "Copy the byte string STR into BUF at POS; the new position."
  (declare (type octets buf) (type fixnum pos) (type simple-string str))
  (dotimes (i (length str) (+ pos (length str)))
    (setf (aref buf (+ pos i)) (char-code (char str i)))))

(defun term-add-dec (buf pos n)
  "Decimal digits of the non-negative integer N into BUF at POS."
  (declare (type octets buf) (type fixnum pos) (type (integer 0) n))
  (if (< n 10)
      (progn (setf (aref buf pos) (+ 48 n)) (1+ pos))
      (let ((p (term-add-dec buf pos (floor n 10))))
        (setf (aref buf p) (+ 48 (mod n 10)))
        (1+ p))))

(defun term-ink-sgr (buf pos ink bg)
  (declare (type octets buf) (type fixnum pos) (type (unsigned-byte 26) ink))
  (ecase (term-ink-kind ink)
    (0 pos)
    (1 (let ((c (logand (term-ink-v ink) 7)))
         (if (zerop c)
             pos
             (progn
               (setf (aref buf pos) (char-code #\;)
                     (aref buf (+ pos 1)) (char-code (if bg #\4 #\3))
                     (aref buf (+ pos 2)) (+ 48 c))
               (+ pos 3)))))
    (2 (let ((p (term-add buf pos (if bg ";48;5;" ";38;5;"))))
         (term-add-dec buf p (logand (term-ink-v ink) #xFF))))
    (3 (if (eq *term-color-mode* :truecolor)
           (let ((p (term-add buf pos (if bg ";48;2;" ";38;2;"))))
             (setf p (term-add-dec buf p (term-ink-r8 ink)))
             (setf (aref buf p) (char-code #\;))
             (setf p (term-add-dec buf (1+ p) (term-ink-g8 ink)))
             (setf (aref buf p) (char-code #\;))
             (term-add-dec buf (1+ p) (term-ink-b8 ink)))
           (let ((p (term-add buf pos (if bg ";48;5;" ";38;5;"))))
             (term-add-dec buf p (term-to256 (term-ink-r8 ink) (term-ink-g8 ink) (term-ink-b8 ink))))))))

(defun term-screen-sgr (buf pos st)
  "The SGR sequence for style ST into octets BUF at POS; the new position."
  (declare (type octets buf) (type fixnum pos) (type (unsigned-byte 64) st))
  (let ((p (term-add buf pos "\x1b[0")))
    (when (term-style-bold st) (setf p (term-add buf p ";1")))
    (when (term-style-dim st) (setf p (term-add buf p ";2")))
    (setf p (term-ink-sgr buf p (term-style-fg st) nil))
    (setf p (term-ink-sgr buf p (term-style-bg st) t))
    (setf (aref buf p) (char-code #\m))
    (1+ p)))

(defun term-screen-flush (s fd)
  "Emit changed cells and swap. Returns bytes written."
  (declare (optimize (speed 3) (safety 1)) (type term-screen s))
  (let* ((p 0)
         (o (term-screen-out s))
         (w (term-screen-w s))
         (h (term-screen-h s))
         (bch (term-screen-back-ch s)) (bst (term-screen-back-st s))
         (fch (term-screen-front-ch s)) (fst (term-screen-front-st s))
         (full (term-screen-full s))
         (cur-st -1) (cx -1) (cy -1))
    (declare (type fixnum p w h cur-st cx cy) (type octets o))
    (when full (setf p (term-add o 0 "\x1b[0m\x1b[2J")))
    (dotimes (y h)
      (dotimes (x w)
        (let* ((i (+ (* y w) x))
               (ch (aref bch i))
               (st (aref bst i)))
          (unless (and (not full) (= ch (aref fch i)) (= st (aref fst i)))
            (unless (and (= cy y) (= cx x))
              (setf (aref o p) 27 (aref o (+ p 1)) (char-code #\[))
              (setf p (term-add-dec o (+ p 2) (1+ y)))
              (setf (aref o p) (char-code #\;))
              (setf p (term-add-dec o (1+ p) (1+ x)))
              (setf (aref o p) (char-code #\H))
              (incf p))
            (unless (= cur-st st)
              (setf p (term-screen-sgr o p st))
              (setf cur-st st))
            (let ((np (term-utf8-encode ch o p)))
              (if np
                  (setf p np)
                  (progn (setf (aref o p) (char-code #\?)) (incf p))))
            (setf cx (1+ x) cy y)))))
    (when (> p 0)
      (setf p (term-add o p "\x1b[0m"))
      (zcatch (sys-write-all fd o 0 p)))
    (replace fch bch)
    (replace fst bst)
    (setf (term-screen-full s) nil)
    p))

;;; ------------------------------------------------------------ terminal mode

;;; Mouse reporting: button presses and releases (1000), motion while a
;;; button is held (1002, touch drags), SGR coordinates (1006: no 223-column
;;; limit, releases say which button). Wheel and swipe arrive as buttons 64/65.
(defparameter +term-mouse-on+ "\x1b[?1000h\x1b[?1002h\x1b[?1006h")
(defparameter +term-mouse-off+ "\x1b[?1006l\x1b[?1002l\x1b[?1000l")
(defparameter +term-screen-on+ "\x1b[?1049h\x1b[?25l")
(defparameter +term-screen-off+ "\x1b[0m\x1b[?25h\x1b[?1049l")

(defstruct term-term
  (fd-in 0 :type fixnum)
  (fd-out 1 :type fixnum)
  ;; the terminal's mode before enter (restored by leave): raw termios bytes
  (saved nil)
  ;; mouse reporting wanted (the TUI: on unless --no-mouse or `mouse = false`)
  (mouse nil)
  ;; mouse reporting is on now (leave turns it off)
  (mouse-active nil)
  ;; in the alternate screen with the raw mode set
  (active nil))

#-win32
(progn
  (sb-alien:define-alien-routine ("tcgetattr" %term-tcgetattr) sb-alien:int
    (fd sb-alien:int) (tio sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("tcsetattr" %term-tcsetattr) sb-alien:int
    (fd sb-alien:int) (act sb-alien:int) (tio sb-sys:system-area-pointer))

  ;;; struct termios as raw bytes (macOS: 8-byte tcflag_t, cc[20]; Linux:
  ;;; 4-byte tcflag_t, c_line, cc[32]): only lflag and cc are changed.
  (defconstant +term-termios-size+ #+darwin 72 #+linux 60)
  (defconstant +term-lflag-off+ #+darwin 24 #+linux 12)
  (defconstant +term-cc-off+ #+darwin 32 #+linux 17)
  (defconstant +term-icanon+ #+darwin #x100 #+linux 2)
  (defconstant +term-echo+ 8)
  (defconstant +term-vmin+ #+darwin 16 #+linux 6)
  (defconstant +term-vtime+ #+darwin 17 #+linux 5)
  (defconstant +term-tcsaflush+ 2)

  (defun term-tcgetattr (fd)
    (let ((b (make-octets 128)))
      (when (zerop (sb-sys:with-pinned-objects (b) (%term-tcgetattr fd (sb-sys:vector-sap b))))
        b)))

  (defun term-tcsetattr (fd tio)
    (sb-sys:with-pinned-objects (tio) (%term-tcsetattr fd +term-tcsaflush+ (sb-sys:vector-sap tio)))))

(defun term-term-enter (tm)
  #-win32
  (when (sys-isatty (term-term-fd-in tm))
    (let ((tio (term-tcgetattr (term-term-fd-in tm))))
      (when tio (setf (term-term-saved tm) tio))))
  (term-term-enter-tty tm (sys-isatty (term-term-fd-out tm))))

(defun term-term-enter-tty (tm out-tty)
  "Raw mode, alternate screen, hidden cursor and (on a terminal, when
wanted) mouse reporting. Also used on SIGCONT: the saved mode stays the
one from before the first enter."
  #+win32 (win-console-enter)
  #-win32
  (let ((s0 (term-term-saved tm)))
    (when s0
      (let ((tio (copy-seq s0)))
        ;; lflag &= ~(ICANON|ECHO) (both in the low byte or two)
        (let ((lf (logior (aref tio +term-lflag-off+) (ash (aref tio (+ 1 +term-lflag-off+)) 8))))
          (setf lf (logandc2 lf (logior +term-icanon+ +term-echo+)))
          (setf (aref tio +term-lflag-off+) (logand lf #xFF)
                (aref tio (+ 1 +term-lflag-off+)) (logand (ash lf -8) #xFF)))
        (setf (aref tio (+ +term-cc-off+ +term-vmin+)) 1
              (aref tio (+ +term-cc-off+ +term-vtime+)) 0)
        (term-tcsetattr (term-term-fd-in tm) tio))))
  (setf (term-term-mouse-active tm) (and (term-term-mouse tm) out-tty))
  (setf (term-term-active tm) t)
  (zcatch (sys-write-all (term-term-fd-out tm)
                         (if (term-term-mouse-active tm)
                             (bstr-concat +term-screen-on+ +term-mouse-on+)
                             +term-screen-on+))))

(defun term-term-leave (tm)
  "Undo enter: mouse reporting off first (so a terminal never stays in
mouse mode), then the main screen, the cursor and the saved mode. Also used
from the signal and panic paths."
  (when (term-term-active tm)
    (zcatch (sys-write-all (term-term-fd-out tm)
                           (if (term-term-mouse-active tm)
                               (bstr-concat +term-mouse-off+ +term-screen-off+)
                               +term-screen-off+)))
    (setf (term-term-mouse-active tm) nil
          (term-term-active tm) nil)
    #+win32 (win-console-leave)
    #-win32
    (let ((tio (term-term-saved tm)))
      (when tio (term-tcsetattr (term-term-fd-in tm) tio)))))

#-win32
(defconstant +term-tiocgwinsz+ #+darwin #x40087468 #+linux #x5413)

(defun term-term-size (tm)
  "(values cols rows) of the output terminal, 80x24 when unknown."
  (declare (ignorable tm))
  #+win32 (win-console-size)
  #-win32
  (let ((ws (make-octets 8)))
    (let ((r (ignore-errors
              (sb-sys:with-pinned-objects (ws)
                (sb-posix:ioctl (term-term-fd-out tm) +term-tiocgwinsz+ (sb-alien:sap-alien (sb-sys:vector-sap ws) (* t)))))))
      (let ((row (logior (aref ws 0) (ash (aref ws 1) 8)))
            (col (logior (aref ws 2) (ash (aref ws 3) 8))))
        (if (and r (> col 0) (> row 0))
            (values col row)
            (values 80 24))))))
