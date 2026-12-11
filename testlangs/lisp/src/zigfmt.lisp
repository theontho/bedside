;;;; zigfmt.lisp: Zig's "{d}" float formatting and a Zig-style format macro.
;;;;
;;;; ZIG-SHORTEST is a port of binaryToDecimal() from Zig 0.17's
;;;; lib/std/fmt/float.zig (MIT, Copyright (c) Zig contributors), itself a
;;;; port of Ulf Adams' Ryu (Apache-2.0 / Boost 1.0), by way of
;;;; testlangs/c/src/zigfmt.c. It is generic over f64 and f32 as Zig's is
;;;; (both use the 64-bit backend). Zig's tables FLOAT64_POW5_SPLIT and
;;;; FLOAT64_POW5_INV_SPLIT are computed here from their definition (5^i
;;;; and 1/5^i to 125 bits) with exact integers; tests/test-zigfmt.lisp
;;;; checks entries against Zig's literal tables. MUL-SHIFT works on the
;;;; whole 125-bit value: ((m*lo >> 64) + m*hi) >> (j-64) is exactly
;;;; (m*mul) >> j.

(in-package :vitals)

(defconstant +pow5-bitcount+ 125)
(defconstant +pow5-inv-bitcount+ 125)

(declaim (inline log10-pow2 log10-pow5 pow5-bits))
(defun log10-pow2 (e) (ash (* e 169464822037455) -49))
(defun log10-pow5 (e) (ash (* e 196742565691928) -48))
(defun pow5-bits (e) (1+ (ash (* e 163391164108059) -46)))

(defun make-pow5-split ()
  (let ((v (make-array 326)))
    (dotimes (i 326 v)
      (let* ((p (expt 5 i)) (len (integer-length p)))
        (setf (svref v i) (ash p (- +pow5-bitcount+ len)))))))

(defun make-pow5-inv-split ()
  (let ((v (make-array 342)))
    (dotimes (i 342 v)
      (let ((p (expt 5 i)))
        (setf (svref v i)
              (1+ (floor (ash 1 (+ (pow5-bits i) -1 +pow5-inv-bitcount+)) p)))))))

(defparameter *pow5-split* (make-pow5-split))
(defparameter *pow5-inv-split* (make-pow5-inv-split))
(declaim (type simple-vector *pow5-split* *pow5-inv-split*))

;;; The tables as Zig stores them: entry I is the u64 pair (lo, hi) at
;;; 2I and 2I+1, so MUL-SHIFT64 multiplies in typed 64x64->128 pieces.
(defun split->u64 (v)
  (let ((a (make-array (* 2 (length v)) :element-type '(unsigned-byte 64))))
    (dotimes (i (length v) a)
      (setf (aref a (* 2 i)) (ldb (cl:byte 64 0) (svref v i))
            (aref a (1+ (* 2 i))) (ash (svref v i) -64)))))

(sb-ext:define-load-time-global **pow5-split64** (split->u64 *pow5-split*))
(sb-ext:define-load-time-global **pow5-inv-split64** (split->u64 *pow5-inv-split*))
(declaim (type (simple-array (unsigned-byte 64) (*)) **pow5-split64** **pow5-inv-split64**))

(declaim (inline mul-shift64))
(defun mul-shift64 (m tab i j)
  "Zig's mulShift64: ((m*lo >> 64) + m*hi) >> (j-64), truncated to 64 bits,
for table entry I; 0 from j >= 128."
  (declare (type (unsigned-byte 64) m) (type (simple-array (unsigned-byte 64) (*)) tab)
           (type index i) (type (integer 64 2000) j)
           (optimize (speed 3) (safety 1)))
  (if (>= j 128)
      0
      (let* ((lo (aref tab (* 2 i)))
             (hi (aref tab (1+ (* 2 i))))
             (b0-hi (sb-kernel:%multiply-high m lo))
             (b2-lo (logand (* m hi) #xFFFFFFFFFFFFFFFF))
             (b2-hi (sb-kernel:%multiply-high m hi))
             (s-lo (logand (+ b0-hi b2-lo) #xFFFFFFFFFFFFFFFF))
             (s-hi (if (< s-lo b2-lo) (1+ b2-hi) b2-hi))
             (sh (- j 64)))
        (declare (type (unsigned-byte 64) lo hi b0-hi b2-lo b2-hi s-lo s-hi)
                 (type (integer 0 63) sh))
        (if (zerop sh)
            s-lo
            (logior (ash s-lo (- sh))
                    (logand (ash s-hi (- 64 sh)) #xFFFFFFFFFFFFFFFF))))))

(declaim (inline pow5-factor))
(defun pow5-factor (v)
  (declare (type (unsigned-byte 64) v))
  (let ((n 0))
    (declare (type (integer 0 64) n))
    (loop while (> v 0)
          do (multiple-value-bind (q r) (floor v 5)
               (unless (zerop r) (return-from pow5-factor n))
               (incf n) (setf v q)))
    0))

;; inline: a u64 argument above 2^62 would be passed as a bignum
(declaim (inline ryu))
(defun ryu (bits mantissa-bits exponent-bits)
  "binaryToDecimal for an IEEE value of BITS (no explicit leading bit):
returns (values mantissa exponent10). Zero gives 0, 0. Not for inf/NaN.
Typed u64 arithmetic throughout, as Zig's (no bignums)."
  (declare (type (unsigned-byte 64) bits) (type (integer 1 52) mantissa-bits)
           (type (integer 1 11) exponent-bits)
           (optimize (speed 3) (safety 1)))
  (let* ((bias (1- (ash 1 (1- exponent-bits))))
         (ieee-mantissa (logand bits (1- (ash 1 mantissa-bits))))
         (ieee-exponent (logand (ash bits (- mantissa-bits)) (1- (ash 1 exponent-bits)))))
    (declare (type (unsigned-byte 52) ieee-mantissa) (type (unsigned-byte 11) ieee-exponent)
             (type (integer 0 1023) bias))
    (when (and (zerop ieee-exponent) (zerop ieee-mantissa))
      (return-from ryu (values 0 0)))
    (let* ((e2 (if (zerop ieee-exponent)
                   (- 1 bias mantissa-bits 2)
                   (- ieee-exponent bias mantissa-bits 2)))
           (m2 (if (zerop ieee-exponent)
                   ieee-mantissa
                   (logior (ash 1 mantissa-bits) ieee-mantissa)))
           (accept-bounds (evenp m2))
           (mv (* 4 m2))
           (mm-shift (if (or (/= ieee-mantissa 0) (zerop ieee-exponent)) 1 0))
           (vr 0) (vp 0) (vm 0) (e10 0) (vm-tz nil) (vr-tz nil))
      (declare (type (integer -1200 1200) e2 e10) (type (unsigned-byte 53) m2)
               (type (unsigned-byte 55) mv) (type bit mm-shift)
               (type (unsigned-byte 64) vr vp vm))
      (if (>= e2 0)
          (let* ((q (- (log10-pow2 e2) (if (> e2 3) 1 0)))
                 (k (+ +pow5-inv-bitcount+ (pow5-bits q) -1))
                 (i (+ (- e2) q k))
                 (tab **pow5-inv-split64**))
            (declare (type (integer 0 800) q) (type fixnum k i))
            (setf e10 q
                  vr (mul-shift64 mv tab q i)
                  vp (mul-shift64 (+ mv 2) tab q i)
                  vm (mul-shift64 (- mv 1 mm-shift) tab q i))
            (when (<= q 21)
              (cond ((zerop (mod mv 5)) (setf vr-tz (>= (pow5-factor mv) q)))
                    (accept-bounds (setf vm-tz (>= (pow5-factor (- mv 1 mm-shift)) q)))
                    (t (when (>= (pow5-factor (+ mv 2)) q) (decf vp))))))
          (let* ((q (- (log10-pow5 (- e2)) (if (> (- e2) 1) 1 0)))
                 (i (- (- e2) q))
                 (k (- (pow5-bits i) +pow5-bitcount+))
                 (j (- q k))
                 (tab **pow5-split64**))
            (declare (type (integer 0 800) q) (type (integer 0 400) i) (type fixnum k j))
            (setf e10 (+ q e2)
                  vr (mul-shift64 mv tab i j)
                  vp (mul-shift64 (+ mv 2) tab i j)
                  vm (mul-shift64 (- mv 1 mm-shift) tab i j))
            (cond ((<= q 1)
                   (setf vr-tz t)
                   (if accept-bounds (setf vm-tz (= mm-shift 1)) (decf vp)))
                  ((< q 63)
                   (setf vr-tz (zerop (logand mv (1- (ash 1 q)))))))))
      (let ((removed 0) (last 0))
        (declare (type fixnum removed) (type (integer 0 9) last))
        (loop while (> (floor vp 10) (floor vm 10))
              do (setf vm-tz (and vm-tz (zerop (mod vm 10)))
                       vr-tz (and vr-tz (zerop last))
                       last (mod vr 10)
                       vr (floor vr 10) vp (floor vp 10) vm (floor vm 10))
                 (incf removed))
        (when vm-tz
          (loop while (zerop (mod vm 10))
                do (setf vr-tz (and vr-tz (zerop last))
                         last (mod vr 10)
                         vr (floor vr 10) vp (floor vp 10) vm (floor vm 10))
                   (incf removed)))
        (when (and vr-tz (= last 5) (evenp vr)) (setf last 4))
        (values (the (unsigned-byte 64)
                     (+ vr (if (or (and (= vr vm) (or (not accept-bounds) (not vm-tz)))
                                   (>= last 5))
                               1 0)))
                (+ e10 removed))))))

(declaim (inline double-bits))
(defun double-bits (v)
  (declare (type double-float v))
  (logior (ash (ldb (cl:byte 32 0) (sb-kernel:double-float-high-bits v)) 32)
          (sb-kernel:double-float-low-bits v)))

(defun zig-shortest (v)
  "Shortest digits of |V| as Zig picks them: (values mantissa exponent10)."
  (declare (optimize (speed 3) (safety 1)))
  (etypecase v
    (double-float
     (let ((a (abs v)))
       ;; whole numbers below 2^53 are their own shortest digits (zigfmt.c's
       ;; fast path; the layout prints m*10^0 and m'*10^z alike)
       (if (and (< a 9007199254740992d0)
                (= a (float (the (unsigned-byte 53) (truncate a)) 1d0)))
           (values (the (unsigned-byte 53) (truncate a)) 0)
           (ryu (logand (double-bits v) #x7FFFFFFFFFFFFFFF) 52 11))))
    (single-float
     (ryu (ldb (cl:byte 31 0) (sb-kernel:single-float-bits v)) 23 8))))

(defun float-sign-bit-p (v)
  (etypecase v
    (double-float (minusp (sb-kernel:double-float-high-bits v)))
    (single-float (minusp (sb-kernel:single-float-bits v)))))

(declaim (inline dec-len))
(defun dec-len (m)
  (declare (type (unsigned-byte 64) m))
  (let ((n 1))
    (declare (type (integer 1 20) n))
    (loop while (>= m 10) do (setf m (floor m 10)) (incf n))
    n))

(declaim (inline pow10ish))
(defun pow10ish (n)
  (declare (type (unsigned-byte 64) n))
  (loop while (/= n 0)
        do (unless (zerop (mod n 10)) (return-from pow10ish nil))
           (setf n (floor n 10)))
  t)

;;; Formatting writes straight into an octet buffer: the caller makes room
;;; for +ZF-FLOAT-MAX+ bytes (the longest float text: 1 sign, "0.", 323
;;; zeros, 17 digits, PREC <= 64 more) and gets the new end back.
(defconstant +zf-float-max+ 420)
(defconstant +zf-max-prec+ 64)

(declaim (inline zf-put-digits zf-put-fill))
(defun zf-put-digits (buf p m olen)
  "The OLEN decimal digits of M at BUF[p..p+olen); the new end."
  (declare (type octets buf) (type index p) (type (unsigned-byte 64) m) (type (integer 1 20) olen))
  (let ((q (+ p olen)))
    (loop while (> q p)
          do (multiple-value-bind (d r) (floor m 10)
               (decf q)
               (setf (aref buf q) (+ 48 r) m d)))
    (+ p olen)))
(defun zf-put-fill (buf p byte n)
  (declare (type octets buf) (type index p n) (type (unsigned-byte 8) byte))
  (fill buf byte :start p :end (+ p n))
  (+ p n))

(defun zf-put-ascii (buf p s)
  (declare (type octets buf) (type index p) (type simple-string s))
  (dotimes (i (length s) (+ p (length s)))
    (setf (aref buf (+ p i)) (char-code (schar s i)))))

(defun zf-put-int (buf p v)
  "Zig's {d} of the integer V (i64 or u64) at BUF[p..); the new end."
  (declare (type octets buf) (type index p) (type (or (signed-byte 64) (unsigned-byte 64)) v)
           (optimize (speed 3) (safety 1)))
  (let ((u (if (typep v '(unsigned-byte 64))
               v
               (progn (setf (aref buf p) 45) (incf p)
                      (logand (- (the (signed-byte 64) v)) #xFFFFFFFFFFFFFFFF)))))
    (declare (type (unsigned-byte 64) u))
    (zf-put-digits buf p u (dec-len u))))

(defun zf-put-decimal (buf p neg m e prec)
  "Zig's {d} / {d:.PREC} layout of (-1)^NEG * M * 10^E at BUF[p..); the new
end (zigfmt.c zig_fmt)."
  (declare (type octets buf) (type index p) (type (unsigned-byte 64) m) (type fixnum e)
           (type (or null (integer 0 #.+zf-max-prec+)) prec)
           (optimize (speed 3) (safety 1)))
  (let ((olen (dec-len m)))
    (declare (type (integer 1 20) olen))
    (when prec
      (let ((round-digit 0))
        (declare (type fixnum round-digit))
        (if (> e 0)
            (setf round-digit (+ (1- olen) prec e))
            (let ((min-exp (- e)))
              (when (> (+ prec olen) min-exp)
                (setf round-digit (- (+ prec olen) min-exp)))))
        (when (< round-digit olen)
          (loop repeat (- olen (1+ round-digit))
                do (setf m (floor m 10)) (incf e))
          (when (>= (mod m 10) 5)
            (setf m (1+ (floor m 10)))
            (incf e)
            (when (pow10ish m)
              (setf m (floor m 10))
              (incf e)))))
      (setf olen (dec-len m)))
    (when neg (setf (aref buf p) 45) (incf p))
    (let ((dp (+ e olen)))
      (declare (type fixnum dp))
      (cond
        ((<= dp 0)
         ;; 0.000001234
         (setf (aref buf p) 48 (aref buf (1+ p)) 46)
         (incf p 2)
         (let ((dpi p))
           (setf p (zf-put-fill buf p 48 (- dp)))
           (setf p (zf-put-digits buf p m olen))
           (when prec
             (let ((written (- p dpi)))
               (when (> prec written) (setf p (zf-put-fill buf p 48 (- prec written)))))
             (setf p (+ dpi prec (if (zerop prec) -1 0))))))
        ((>= dp olen)
         (setf p (zf-put-digits buf p m olen))
         (setf p (zf-put-fill buf p 48 (- dp olen)))
         (when (and prec (/= prec 0))
           (setf (aref buf p) 46)
           (setf p (zf-put-fill buf (1+ p) 48 prec))))
        (t
         ;; all digits, then the fraction moved one right for the point
         (let ((end (zf-put-digits buf p m olen)))
           (replace buf buf :start1 (+ p dp 1) :start2 (+ p dp) :end2 end)
           (setf (aref buf (+ p dp)) 46)
           (let ((dpi (+ p dp 1)))
             (setf p (1+ end))
             (when prec
               (let ((written (- olen dp)))
                 (when (> prec written) (setf p (zf-put-fill buf p 48 (- prec written)))))
               (setf p (+ dpi prec (if (zerop prec) -1 0)))))))))
    p))

(defun zf-put-float (buf p v prec)
  "Zig's {d} (PREC nil) or {d:.PREC} of the float V at BUF[p..); the new end."
  (declare (type octets buf) (type index p) (type float v)
           (type (or null (integer 0 #.+zf-max-prec+)) prec))
  (cond ((nanp v) (zf-put-ascii buf p (if (float-sign-bit-p v) "-nan" "nan")))
        ((infp v) (zf-put-ascii buf p (if (> v 0) "inf" "-inf")))
        (t (multiple-value-bind (m e) (zig-shortest v)
             (zf-put-decimal buf p (float-sign-bit-p v) m e prec)))))

(defun zf-pad (buf p0 p width align fill)
  "Pad BUF[p0..p) in place to WIDTH bytes (Zig's alignment, fill byte FILL);
the new end. The buffer has room for WIDTH bytes from P0."
  (declare (type octets buf) (type index p0 p) (type (or null index) width)
           (type character align fill) (optimize (speed 3) (safety 1)))
  (let ((pad (if width (- width (- p p0)) 0))
        (f (logand #xFF (char-code fill))))
    (if (<= pad 0)
        p
        (let ((left (case align (#\< 0) (#\> pad) (t (floor pad 2)))))
          (when (> left 0)
            (replace buf buf :start1 (+ p0 left) :start2 p0 :end2 p)
            (fill buf f :start p0 :end (+ p0 left)))
          (fill buf f :start (+ p left) :end (+ p pad))
          (+ p pad)))))

(declaim (inline zf-number-p))
(defun zf-number-p (v)
  "Whether {d} of V formats into octets directly (i64, u64, a float)."
  (or (typep v '(signed-byte 64)) (typep v '(unsigned-byte 64)) (floatp v)))

(defun zf-put-number (buf p v prec)
  (if (floatp v) (zf-put-float buf p v prec) (zf-put-int buf p v)))

(defun zf-number-string (v prec width align fill)
  "{d} of the number V (see ZF-NUMBER-P), padded, as one fresh string."
  (let ((buf (make-array (+ +zf-float-max+ 256) :element-type '(unsigned-byte 8))))
    (declare (dynamic-extent buf))
    (let ((end (zf-pad buf 0 (zf-put-number buf 0 v prec) (and width (min width 256)) align fill)))
      (octets->bstr buf 0 end))))

(defun zig-float (v &optional prec)
  "Zig's {d} (PREC nil) or {d:.PREC} rendering of the float V, as a string.
Integers are accepted and formatted as Zig formats an integer."
  (if (integerp v)
      (princ-to-string v)
      (zf-number-string v prec nil #\> #\Space)))

;;; ------------------------------------------------------- format macro
;;;
;;; (zfmt "{s} {d:.1}°C" name t) returns a new string; (zprint W "..." ...)
;;; appends to W (an OUT writer, an adjustable string with a fill pointer,
;;; or a Lisp stream). The format string uses Zig's syntax and is parsed at
;;; macro-expansion time: {}, {d}, {s}, {x}, {X}, {c}, {u}, {any} with
;;; options [[fill]align][width][.precision]; width counts bytes and the
;;; default alignment is right, as in Zig 0.17; {{ and }} are braces.

(defun parse-zig-format (fmt)
  "List of literal strings and (spec fill align width prec) lists."
  (let ((parts '()) (lit (make-string-output-stream)) (i 0) (n (length fmt)))
    (flet ((flush () (let ((s (get-output-stream-string lit))) (when (plusp (length s)) (push s parts)))))
      (loop while (< i n)
            do (let ((c (char fmt i)))
                 (cond
                   ((and (char= c #\{) (< (1+ i) n) (char= (char fmt (1+ i)) #\{))
                    (write-char #\{ lit) (incf i 2))
                   ((and (char= c #\}) (< (1+ i) n) (char= (char fmt (1+ i)) #\}))
                    (write-char #\} lit) (incf i 2))
                   ((char= c #\{)
                    (let* ((close (or (position #\} fmt :start i) (error "unclosed { in ~S" fmt)))
                           (body (subseq fmt (1+ i) close))
                           (colon (position #\: body))
                           (spec (if colon (subseq body 0 colon) body))
                           (opts (if colon (subseq body (1+ colon)) ""))
                           (fill #\Space) (align nil) (width nil) (prec nil) (k 0))
                      (when (and (>= (length opts) 2) (find (char opts 1) "<^>"))
                        (setf fill (char opts 0) align (char opts 1) k 2))
                      (when (and (null align) (>= (length opts) 1) (find (char opts 0) "<^>"))
                        (setf align (char opts 0) k 1))
                      (let ((j k))
                        (loop while (and (< j (length opts)) (digit-char-p (char opts j))) do (incf j))
                        (when (> j k) (setf width (parse-integer opts :start k :end j)))
                        (setf k j))
                      (when (and (< k (length opts)) (char= (char opts k) #\.))
                        (let ((j (1+ k)))
                          (loop while (and (< j (length opts)) (digit-char-p (char opts j))) do (incf j))
                          (setf prec (if (> j (1+ k)) (parse-integer opts :start (1+ k) :end j) 0))
                          (setf k j)))
                      (unless (= k (length opts)) (error "bad format options ~S in ~S" opts fmt))
                      (flush)
                      (push (list spec fill (or align #\>) width prec) parts)
                      (setf i (1+ close))))
                   (t (write-char c lit) (incf i)))))
      (flush))
    (nreverse parts)))

(defun zig-render (spec v prec)
  "Render one argument for format SPEC (a string such as \"d\")."
  (cond
    ((string= spec "s") (if (stringp v) v (error "{s} needs a string, got ~S" v)))
    ((or (string= spec "d") (string= spec "") (string= spec "any"))
     (cond ((integerp v) (princ-to-string v))
           ((floatp v) (zig-float v prec))
           ((eq v t) "true")
           ((stringp v) v)
           ((null v) "null")
           ((keywordp v) (string-downcase (symbol-name v)))
           (t (princ-to-string v))))
    ((string= spec "x") (string-downcase (format nil "~X" v)))
    ((string= spec "X") (format nil "~X" v))
    ((string= spec "c") (string (code-char (if (characterp v) (char-code v) v))))
    ((string= spec "u") (utf8-char (if (characterp v) (char-code v) v)))
    ((string= spec "t") (if (keywordp v) (substitute #\_ #\- (string-downcase (symbol-name v))) (princ-to-string v)))
    (t (error "unsupported format spec {~A}" spec))))

(defun zig-pad (s width align fill)
  (let ((pad (if width (max 0 (- width (length s))) 0)))
    (if (zerop pad)
        s
        (let ((f (string fill)))
          (flet ((rep (k) (if (zerop k) "" (make-string k :initial-element (char f 0)))))
            (ecase align
              (#\< (concatenate 'string s (rep pad)))
              (#\> (concatenate 'string (rep pad) s))
              (#\^ (concatenate 'string (rep (floor pad 2)) s (rep (ceiling pad 2))))))))))

(defun zig-render-s (v)
  (if (stringp v) v (error "{s} needs a string, got ~S" v)))

(defun zig-render-d (v prec width align fill)
  "{d} (also {} and {any}) of V, padded, as a string: numbers are
formatted into one fresh string, other values as ZIG-RENDER does."
  (if (and (zf-number-p v) (or (null width) (<= width 256))
           (or (null prec) (<= prec +zf-max-prec+)))
      (zf-number-string v prec width align fill)
      (zig-pad (zig-render "d" v prec) width align fill)))

(defun zfmt-d-spec-p (spec) (member spec '("d" "" "any") :test #'string=))

(defun zfmt-pieces (fmt args)
  "FMT parsed at expansion time: a list of literal strings and
(spec arg fill align width prec) lists, ARGS paired with their specs."
  (let ((rest args) (out '()))
    (dolist (p (parse-zig-format fmt))
      (if (stringp p)
          (push p out)
          (destructuring-bind (spec fill align width prec) p
            (when (null rest) (error "too few arguments for ~S" fmt))
            (when (and prec (> prec +zf-max-prec+)) (error "precision above ~D in ~S" +zf-max-prec+ fmt))
            (push (list spec (pop rest) fill align width prec) out))))
    (when rest (error "too many arguments for ~S" fmt))
    (nreverse out)))

(defun zfmt-expand (fmt args)
  "Forms producing the pieces of FMT applied to ARGS, as strings. The spec
of each piece is resolved here, at expansion time."
  (mapcar (lambda (p)
            (if (stringp p)
                p
                (destructuring-bind (spec arg fill align width prec) p
                  (cond ((string= spec "s")
                         (if width
                             `(zig-pad (zig-render-s ,arg) ,width ,align ,fill)
                             `(zig-render-s ,arg)))
                        ((zfmt-d-spec-p spec) `(zig-render-d ,arg ,prec ,width ,align ,fill))
                        (t `(zig-pad (zig-render ,spec ,arg ,prec) ,width ,align ,fill))))))
          (zfmt-pieces fmt args)))

(defmacro zfmt (fmt &rest args)
  "Zig std.fmt.allocPrint / bufPrint: the formatted text as a new string."
  (let ((forms (zfmt-expand fmt args)))
    (cond ((null forms) "")
          ((and (= 1 (length forms)) (stringp (first forms))) (first forms))
          (t `(concatenate 'simple-string ,@forms)))))

(defmacro zprint (writer fmt &rest args)
  "Zig's writer.print(fmt, args): append the formatted text to WRITER.
Numbers are formatted straight into a sys-out's buffer (ZW-D), strings and
literals copied (ZW-S, ZW-LIT); no intermediate strings for those."
  (let ((w (gensym)))
    `(let ((,w ,writer))
       ,@(mapcar (lambda (p)
                   (if (stringp p)
                       `(zw-lit ,w ,p)
                       (destructuring-bind (spec arg fill align width prec) p
                         (cond ((string= spec "s") `(zw-s ,w ,arg ,width ,align ,fill))
                               ((zfmt-d-spec-p spec) `(zw-d ,w ,arg ,prec ,width ,align ,fill))
                               (t `(zwrite ,w (zig-pad (zig-render ,spec ,arg ,prec) ,width ,align ,fill)))))))
                 (zfmt-pieces fmt args))
       nil)))

(defgeneric zwrite (writer string)
  (:documentation "Append STRING (bytes) to WRITER."))

(defmethod zwrite ((w string) s)
  (loop for c across s do (vector-push-extend c w))
  nil)

(defmethod zwrite ((w stream) s)
  (write-string s w)
  nil)

(defun make-sbuf (&optional (n 256))
  "A growable byte string (Zig ArrayList(u8) used as text)."
  (make-array n :element-type 'character :fill-pointer 0 :adjustable t))

(defun sbuf-string (b)
  (coerce b 'simple-string))

(defun human-float (v prec)
  "Shorthand for (zig-float v prec)."
  (zig-float v prec))
