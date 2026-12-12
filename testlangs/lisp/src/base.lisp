;;;; base.lisp: types, byte strings, Zig error and arithmetic semantics.
;;;;
;;;; Conventions every module follows (README.md, "Conventions"):
;;;;
;;;; - Text is a Lisp string whose characters are BYTES (char-code 0..255):
;;;;   Zig's []const u8. Files, sockets and argv are read as Latin-1, so a
;;;;   UTF-8 name from /proc or a daemon keeps its bytes and `length` is
;;;;   Zig's `.len`. Every string literal in src/ is read through a reader
;;;;   (build.lisp) that encodes non-ASCII characters as their UTF-8 bytes,
;;;;   so "°C" in the source is the 3-byte string Zig has. Never write a
;;;;   non-ASCII character literal (#\x); use a one-character string.
;;;; - Binary data (chunks, frames, WAL) is OCTETS:
;;;;   (simple-array (unsigned-byte 8) (*)).
;;;; - A Zig error is the condition ZIG-ERROR carrying Zig's error name
;;;;   ("Corrupt"); ZFAIL signals one, ZCATCH is Zig's `catch`.
;;;; - Integers are exact; where Zig wraps (+%), use the I64/U64 helpers;
;;;;   where Zig saturates (-|, +|) the SAT helpers; where Zig's safe mode
;;;;   would panic, the code checks explicitly or lets a typed store fail.

(in-package :vitals)

;;; ------------------------------------------------------------------ types

(deftype octets () '(simple-array (unsigned-byte 8) (*)))
(deftype u8 () '(unsigned-byte 8))
(deftype u16 () '(unsigned-byte 16))
(deftype u32 () '(unsigned-byte 32))
(deftype u64 () '(unsigned-byte 64))
(deftype i8 () '(signed-byte 8))
(deftype i16 () '(signed-byte 16))
(deftype i32 () '(signed-byte 32))
(deftype i64 () '(signed-byte 64))
(deftype usize () '(unsigned-byte 64))
(deftype index () '(integer 0 #.array-dimension-limit))

(defconstant +max-u64+ #xFFFFFFFFFFFFFFFF)
(defconstant +max-i64+ #x7FFFFFFFFFFFFFFF)
(defconstant +min-i64+ (- #x8000000000000000))
(defconstant +max-u32+ #xFFFFFFFF)
(defconstant +max-i32+ #x7FFFFFFF)
(defconstant +min-i32+ (- #x80000000))

(defun make-octets (n)
  (make-array n :element-type '(unsigned-byte 8) :initial-element 0))

;;; ----------------------------------------------------------- byte strings

(defun octets->bstr (o &optional (start 0) (end (length o)))
  "Bytes to a byte string (one character per byte)."
  (declare (type (array (unsigned-byte 8) (*)) o) (type index start end))
  (let ((s (make-string (- end start))))
    (loop for i of-type index from start below end
          for j of-type index from 0
          do (setf (schar s j) (code-char (aref o i))))
    s))

(defun bstr->octets (s &optional (start 0) (end (length s)))
  "A byte string to octets. Characters above 255 are a bug (a literal that
skipped the UTF-8 reader); they are encoded as UTF-8 rather than lost."
  (declare (type string s) (type index start end))
  (let ((o (make-octets (- end start)))
        (wide nil))
    (loop for i of-type index from start below end
          for j of-type index from 0
          for c = (char-code (char s i))
          do (if (< c 256) (setf (aref o j) c) (setf wide t)))
    (if wide (bstr->octets (utf8 (subseq s start end))) o)))

(defun utf8 (s)
  "Encode a Unicode string as its UTF-8 bytes, one character per byte."
  (if (every (lambda (c) (< (char-code c) 128)) s)
      (coerce s 'simple-string)
      (octets->bstr (sb-ext:string-to-octets s :external-format :utf-8))))

(defun utf8-char (code)
  "The UTF-8 bytes of codepoint CODE as a byte string (Zig {u})."
  (utf8 (string (code-char code))))

(defun bstr-concat (&rest parts)
  (apply #'concatenate 'simple-string parts))

;;; ------------------------------------------------------------ Zig errors

(define-condition zig-error (error)
  ((name :initarg :name :reader zig-error-name))
  (:report (lambda (c s) (write-string (zig-error-name c) s))))

(defun zfail (name)
  "Zig's `return error.Name`: NAME is the error name as Zig prints it."
  (error 'zig-error :name name))

(defmacro zcatch (form &optional default)
  "Zig's `form catch default`: a ZIG-ERROR from FORM yields DEFAULT."
  `(handler-case ,form (zig-error () ,default)))

(defmacro zcatch-err ((var) form &body handler)
  "Zig's `form catch |e| handler`: VAR is bound to the error name."
  (let ((c (gensym)))
    `(handler-case ,form
       (zig-error (,c) (let ((,var (zig-error-name ,c))) ,@handler)))))

;;; ------------------------------------------- wrapping/saturating integers

(declaim (inline u64 i64 u32 i32 u8 u16 bitcast-u64 bitcast-i64
                 u64+% u64-% u64*% i64+% i64-% i64*% sat- sat+u64
                 i64+sat i64-sat i64*sat clamp-i64 sat-u64 sat-u32))

(defun u64 (x) "Truncate to u64 (Zig @truncate / @bitCast from i64)." (ldb (cl:byte 64 0) x))
(defun u32 (x) (ldb (cl:byte 32 0) x))
(defun u16 (x) (ldb (cl:byte 16 0) x))
(defun u8 (x) (ldb (cl:byte 8 0) x))
(defun i64 (x) "Wrap to i64." (let ((v (ldb (cl:byte 64 0) x))) (if (logbitp 63 v) (- v (ash 1 64)) v)))
(defun i32 (x) (let ((v (ldb (cl:byte 32 0) x))) (if (logbitp 31 v) (- v (ash 1 32)) v)))
(defun bitcast-u64 (x) (u64 x))
(defun bitcast-i64 (x) (i64 x))
(defun u64+% (a b) (u64 (+ a b)))
(defun u64-% (a b) (u64 (- a b)))
(defun u64*% (a b) (u64 (* a b)))
(defun i64+% (a b) (i64 (+ a b)))
(defun i64-% (a b) (i64 (- a b)))
(defun i64*% (a b) (i64 (* a b)))
(defun sat- (a b) "Unsigned a -| b." (max 0 (- a b)))
(defun sat+u64 (a b) (min +max-u64+ (+ a b)))
(defun sat-u64 (x) (max 0 (min +max-u64+ x)))
(defun sat-u32 (x) (max 0 (min +max-u32+ x)))
(defun clamp-i64 (x) (max +min-i64+ (min +max-i64+ x)))
(defun i64+sat (a b) (clamp-i64 (+ a b)))
(defun i64-sat (a b) (clamp-i64 (- a b)))
(defun i64*sat (a b) (clamp-i64 (* a b)))

(defun check-i64 (x)
  "Zig's checked i64 arithmetic: a value outside i64 is a panic."
  (if (typep x 'i64) x (error "integer overflow (~A)" x)))

(defun fits (x type)
  "std.math.cast: X when it fits TYPE (:u8 :u16 :u32 :u64 :i8 :i16 :i32 :i64), else nil."
  (and (typep x (ecase type
                  (:u8 'u8) (:u16 'u16) (:u32 'u32) ((:u64 :usize) 'u64)
                  (:i8 'i8) (:i16 'i16) (:i32 'i32) (:i64 'i64)))
       x))

;;; ------------------------------------------------------------ Zig floats

(defun disable-float-traps ()
  "Zig floats never trap: overflow gives inf, 0/0 NaN. Called by main, by
every thread and by the test runner."
  (sb-int:set-floating-point-modes :traps '()))

(sb-int:set-floating-point-modes :traps '())

(defconstant +inf+ sb-ext:double-float-positive-infinity)
(defconstant +-inf+ sb-ext:double-float-negative-infinity)
(defconstant +inf32+ sb-ext:single-float-positive-infinity)
(define-symbol-macro +nan+ (load-time-value (sb-kernel:make-double-float #x7FF80000 0) t))
(define-symbol-macro +nan32+ (load-time-value (sb-kernel:make-single-float #x7FC00000) t))

(declaim (inline nanp infp finitep f64 f32))
(defun nanp (x) (and (floatp x) (sb-ext:float-nan-p x)))
(defun infp (x) (and (floatp x) (sb-ext:float-infinity-p x)))
(defun finitep (x) (not (or (nanp x) (infp x))))
(defun f64 (x) "@floatFromInt / @floatCast to f64." (coerce x 'double-float))
(defun f32 (x)
  "@floatCast to f32 (round to nearest; out of range is inf)."
  (if (and (typep x 'double-float) (finitep x) (> (abs x) 3.4028235677973366d38))
      (if (> x 0) +inf32+ (- +inf32+))
      (coerce x 'single-float)))

(defun zmax (a b)
  "Zig @max: for floats a NaN operand yields the other one."
  (cond ((nanp a) b) ((nanp b) a) ((> b a) b) (t a)))
(defun zmin (a b)
  (cond ((nanp a) b) ((nanp b) a) ((< b a) b) (t a)))
(defun zclamp (x lo hi)
  "std.math.clamp."
  (zmax lo (zmin x hi)))

(defun zround (x)
  "Zig @round on a float: half away from zero, result a float of the same type."
  (if (or (nanp x) (infp x))
      x
      (let ((r (if (minusp x)
                   (- (ffloor (+ (- x) (float 1/2 x))))
                   (ffloor (+ x (float 1/2 x))))))
        ;; x + 0.5 can round up for the largest float below 0.5 and for odd
        ;; integers past 2^52; fall back to the exact rule there
        (let ((exact (if (minusp x)
                         (- (floor (+ (- (rational x)) 1/2)))
                         (floor (+ (rational x) 1/2)))))
          (if (= r exact) r (float exact x))))))

(defun zfloor (x) (if (finitep x) (ffloor x) x))
(defun zceil (x) (if (finitep x) (fceiling x) x))
(defun ztrunc (x) (if (finitep x) (ftruncate x) x))

(defun float->int (x)
  "Zig @intFromFloat: toward zero; NaN or infinity is a panic."
  (if (finitep x) (values (truncate x)) (error "integer part of floating point value out of bounds")))

(defun zsqrt (x) (if (or (nanp x) (< x 0)) +nan+ (sqrt x)))
(defun zlog (x) (cond ((nanp x) x) ((< x 0) +nan+) ((zerop x) +-inf+) (t (log x))))
(defun zlog10 (x) (cond ((nanp x) x) ((< x 0) +nan+) ((zerop x) +-inf+) (t (log x 10d0))))
(defun zabs (x) (abs x))

;;; ------------------------------------------------------- slices, strings

(declaim (inline starts-with ends-with))
(defun starts-with (s prefix)
  (let ((n (length prefix)))
    (and (>= (length s) n) (string= s prefix :end1 n))))
(defun ends-with (s suffix)
  (let ((n (length suffix)) (m (length s)))
    (and (>= m n) (string= s suffix :start1 (- m n)))))
(defun index-of (s needle &optional (start 0))
  "std.mem.indexOf / indexOfPos (strings or chars)."
  (if (characterp needle)
      (position needle s :start start)
      (search needle s :start2 start)))
(defun last-index-of (s needle)
  (if (characterp needle) (position needle s :from-end t) (search needle s :from-end t)))
(defun index-of-any (s chars &optional (start 0))
  (position-if (lambda (c) (find c chars)) s :start start))
(defun zeql (a b) (string= a b))
(defun trim (s &optional (chars '(#\Space #\Tab #\Return #\Newline)))
  "std.mem.trim."
  (string-trim chars s))
(defun trim-left (s chars) (string-left-trim chars s))
(defun trim-right (s chars) (string-right-trim chars s))
(defun split-scalar (s ch)
  "std.mem.splitScalar: every piece, empty ones included."
  (loop with start = 0
        for p = (position ch s :start start)
        collect (subseq s start (or p (length s)))
        while p do (setf start (1+ p))))
(defun tokenize-any (s chars)
  "std.mem.tokenizeAny: non-empty pieces between any of CHARS."
  (let ((out '()) (i 0) (n (length s)))
    (loop
      (loop while (and (< i n) (find (char s i) chars)) do (incf i))
      (when (>= i n) (return (nreverse out)))
      (let ((j (or (position-if (lambda (c) (find c chars)) s :start i) n)))
        (push (subseq s i j) out)
        (setf i j)))))
(defun tokenize-scalar (s ch) (tokenize-any s (string ch)))
(defun ascii-digit-p (c) (char<= #\0 c #\9))
(defun zdigit (c base)
  "The value of ASCII digit C in BASE (2..36), or nil (never a Unicode digit)."
  (let* ((k (char-code c))
         (d (cond ((<= 48 k 57) (- k 48))
                  ((<= 97 k 122) (- k 87))
                  ((<= 65 k 90) (- k 55)))))
    (and d (< d base) d)))
(defun ascii-lower (s) (map 'string (lambda (c) (if (char<= #\A c #\Z) (code-char (+ 32 (char-code c))) c)) s))
(defun ascii-upper-char (c) (if (char<= #\a c #\z) (code-char (- (char-code c) 32)) c))
(defun ascii-lower-char (c) (if (char<= #\A c #\Z) (code-char (+ (char-code c) 32)) c))
(defun eql-ignore-case (a b) (and (= (length a) (length b)) (string-equal a b)))

;;; --------------------------------------------------- Zig number parsing

(defun zparse-int (s type &optional (base 10))
  "std.fmt.parseInt(TYPE, S, BASE). TYPE is :u8 .. :i64 / :usize. Signals
ZIG-ERROR InvalidCharacter or Overflow like Zig. BASE 0 detects 0x/0o/0b."
  (let ((n (length s)) (i 0) (neg nil))
    (when (zerop n) (zfail "InvalidCharacter"))
    (case (char s 0)
      (#\+ (incf i))
      (#\- (incf i) (setf neg t)))
    (when (>= i n) (zfail "InvalidCharacter"))
    (when (zerop base)
      (setf base 10)
      (when (and (> (- n i) 2) (char= (char s i) #\0))
        (case (ascii-lower-char (char s (1+ i)))
          (#\b (setf base 2) (incf i 2))
          (#\o (setf base 8) (incf i 2))
          (#\x (setf base 16) (incf i 2)))))
    (when (or (>= i n) (char= (char s i) #\_) (char= (char s (1- n)) #\_))
      (zfail "InvalidCharacter"))
    (let ((acc 0)
          (lo (ecase type (:u8 0) (:u16 0) (:u32 0) ((:u64 :usize) 0) (:i8 -128) (:i16 -32768)
                (:i32 +min-i32+) (:i64 +min-i64+)))
          (hi (ecase type (:u8 255) (:u16 65535) (:u32 +max-u32+) ((:u64 :usize) +max-u64+)
                (:i8 127) (:i16 32767) (:i32 +max-i32+) (:i64 +max-i64+))))
      (loop for k from i below n
            for c = (char s k)
            unless (char= c #\_)
              do (let ((d (zdigit c base)))
                   (unless d (zfail "InvalidCharacter"))
                   (setf acc (if neg (- (* acc base) d) (+ (* acc base) d)))
                   ;; Zig accumulates in the type itself (at least 8 bits)
                   ;; and fails as soon as it leaves it
                   (when (or (< acc (min lo -128)) (> acc (max hi 255)))
                     (zfail "Overflow"))))
      (unless (<= lo acc hi) (zfail "Overflow"))
      acc)))

(defun zparse-int-or (s type default &optional (base 10))
  (zcatch (zparse-int s type base) default))

(defun zparse-float (s)
  "std.fmt.parseFloat(f64, S): decimal or hex with optional exponent,
underscores between digits, inf/infinity/nan; correctly rounded. Signals
InvalidCharacter."
  (let ((n (length s)) (i 0) (neg nil))
    (when (zerop n) (zfail "InvalidCharacter"))
    (when (member (char s 0) '(#\+ #\-))
      (setf neg (char= (char s 0) #\-)) (incf i))
    (when (= i n) (zfail "InvalidCharacter"))
    (let ((body (subseq s i)))
      (flet ((special ()
               (let ((l (ascii-lower body)))
                 (cond ((or (string= l "inf") (string= l "infinity")) (if neg +-inf+ +inf+))
                       ((string= l "nan") +nan+)
                       (t (zfail "InvalidCharacter"))))))
        (let* ((hex (and (>= (length body) 2) (char= (char body 0) #\0)
                         (char-equal (char body 1) #\x)))
               (base (if hex 16 10))
               (str (if hex (subseq body 2) body))
               (m (length str)) (j 0) (mant 0) (ndig 0) (frac 0) (exp 0))
          ;; underscores: only between two digits of the base
          (loop for k from 0 below m
                when (char= (char str k) #\_)
                  do (unless (and (> k 0) (< (1+ k) m)
                                  (zdigit (char str (1- k)) base)
                                  (zdigit (char str (1+ k)) base))
                       (return-from zparse-float (special))))
          (flet ((digits (count-frac)
                   (loop while (< j m)
                         do (let* ((c (char str j)) (d (zdigit c base)))
                              (cond (d (setf mant (+ (* mant base) d)) (incf ndig)
                                       (when count-frac (incf frac)) (incf j))
                                    ((char= c #\_) (incf j))
                                    (t (return)))))))
            (digits nil)
            (when (and (< j m) (char= (char str j) #\.))
              (incf j) (digits t))
            (when (zerop ndig) (return-from zparse-float (special)))
            (when (and (< j m) (char-equal (char str j) (if hex #\p #\e)))
              (incf j)
              (let ((eneg nil) (seen nil))
                (when (and (< j m) (member (char str j) '(#\+ #\-)))
                  (setf eneg (char= (char str j) #\-)) (incf j))
                (when (and (< j m) (zdigit (char str j) 10))
                  (loop while (< j m)
                        do (let ((d (zdigit (char str j) 10)))
                             (cond (d (setf seen t)
                                      (when (< exp #x10000000) (setf exp (+ (* exp 10) d))))
                                   ((char= (char str j) #\_))
                                   (t (return))))
                           (incf j)))
                (unless seen (return-from zparse-float (special)))
                (when eneg (setf exp (- exp)))))
            (unless (= j m) (return-from zparse-float (special)))
            (let ((v (cond ((zerop mant) 0d0)
                           (hex (let ((e2 (- exp (* 4 frac))))
                                  (cond ((> (+ e2 (integer-length mant)) 1100) +inf+)
                                        ((< (+ e2 (integer-length mant)) -1200) 0d0)
                                        (t (float-from-rational (* mant (expt 2 e2)))))))
                           (t (let ((e10 (- exp frac)))
                                (cond ((> (+ e10 ndig) 330) +inf+)
                                      ((< (+ e10 ndig) -400) 0d0)
                                      (t (float-from-rational (* mant (expt 10 e10))))))))))
              (if neg (- v) v))))))))

(defun float-from-rational (r)
  "Nearest double to the rational R (ties to even); inf past the range."
  (if (>= r (rational most-positive-double-float))
      (let ((half-ulp (expt 2 (- 1024 54))))
        ;; values that round to the largest double stay finite
        (if (< r (+ (rational most-positive-double-float) half-ulp)) most-positive-double-float +inf+))
      (coerce r 'double-float)))

;;; ----------------------------------------------------------------- misc

(defmacro while (test &body body) `(loop while ,test do (progn ,@body)))

(defun now-mono-ns ()
  #+win32 (win-mono-ns)
  #-win32
  (multiple-value-bind (sec nsec) (sb-unix:clock-gettime sb-unix:clock-monotonic)
    (+ (* sec 1000000000) nsec)))
