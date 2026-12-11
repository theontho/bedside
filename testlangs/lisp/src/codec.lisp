;;;; codec.lisp: column codec, integer series -> compact bytes
;;;; (port of zig/src/codec.zig; docs/FORMAT.md "Column encoding").
;;;;
;;;;   presence   varint run count, then run lengths (present, missing, ...)
;;;;   mode       u8: 0 empty, 1 const, 2 frame-of-reference, 3 delta, 4 dod
;;;;   payload    mode-specific header varints + Simple-8b words
;;;;
;;;; The encoder tries every mode on the present values and keeps the smallest.

(in-package :vitals)

(defconstant +missing+ +min-i64+ "Missing value marker inside i64 columns.")

(defconstant +mode-empty+ 0)
(defconstant +mode-constant+ 1)
(defconstant +mode-frame+ 2)
(defconstant +mode-delta+ 3)
(defconstant +mode-dod+ 4)

(declaim (inline zigzag unzigzag))
(defun zigzag (v)
  (declare (type i64 v))
  (logand +max-u64+ (logxor (ash v 1) (ash v -63))))
(defun unzigzag (u)
  (declare (type u64 u))
  (logxor (ash u -1) (- (logand u 1))))

;;; ------------------------------------------------------------ Buf

(defstruct (codec-buf (:constructor %make-codec-buf))
  (data (make-octets 64) :type octets)
  (len 0 :type index))

(defun make-codec-buf (&optional (cap 64))
  (%make-codec-buf :data (make-octets (max 1 cap))))

(declaim (inline codec-buf-ensure))
(defun codec-buf-ensure (b extra)
  (declare (type codec-buf b) (type index extra))
  (let ((need (+ (codec-buf-len b) extra)))
    (when (> need (length (codec-buf-data b)))
      (let ((nd (make-octets (max need (* 2 (length (codec-buf-data b)))))))
        (replace nd (codec-buf-data b) :end2 (codec-buf-len b))
        (setf (codec-buf-data b) nd)))))

(defun codec-buf-items (b)
  "A fresh copy of the bytes (Zig items())."
  (subseq (codec-buf-data b) 0 (codec-buf-len b)))

(defun codec-buf-clear (b) (setf (codec-buf-len b) 0) nil)

(defun codec-buf-byte (b v)
  (declare (type codec-buf b))
  (codec-buf-ensure b 1)
  (setf (aref (codec-buf-data b) (codec-buf-len b)) (logand v #xFF))
  (incf (codec-buf-len b))
  nil)

(defun codec-buf-bytes (b v &optional (start 0) (end (length v)))
  "Append octets or a byte string."
  (declare (type codec-buf b))
  (let ((n (- end start)))
    (codec-buf-ensure b n)
    (if (stringp v)
        (loop for i from start below end
              for j from (codec-buf-len b)
              do (setf (aref (codec-buf-data b) j) (logand #xFF (char-code (char v i)))))
        (replace (codec-buf-data b) v :start1 (codec-buf-len b) :start2 start :end2 end))
    (incf (codec-buf-len b) n))
  nil)

(defun codec-buf-varint (b v)
  "LEB128 varint, stored straight into the buffer (room for 10 bytes made once)."
  (declare (type codec-buf b) (type u64 v) (optimize (speed 3) (safety 1)))
  (codec-buf-ensure b 10)
  (let ((d (codec-buf-data b)) (p (codec-buf-len b)))
    (declare (type index p))
    (loop while (>= v #x80)
          do (setf (aref d p) (logior (logand v #x7F) #x80))
             (incf p)
             (setf v (ash v -7)))
    (setf (aref d p) v)
    (setf (codec-buf-len b) (1+ p)))
  nil)

(defun codec-buf-svarint (b v)
  (codec-buf-varint b (zigzag v)))

;;; Words are stored and loaded with one 64-bit (or 32/16-bit) access, as
;;; Zig's writeInt/readInt do; SBCL runs little-endian here (x86-64, arm64).
#-little-endian (error "codec.lisp assumes a little-endian target")

(declaim (inline codec-buf-u64))
(defun codec-buf-u64 (b v)
  "Append the u64 V, little-endian (one unboxed 8-byte store)."
  (declare (type codec-buf b) (type u64 v))
  (codec-buf-ensure b 8)
  (let ((d (codec-buf-data b)) (p (codec-buf-len b)))
    (declare (type index p))
    (when (> (+ p 8) (length d)) (error "codec-buf-u64: out of room"))
    (sb-sys:with-pinned-objects (d)
      (setf (sb-sys:sap-ref-64 (sb-sys:vector-sap d) p) v))
    (setf (codec-buf-len b) (+ p 8)))
  nil)

(defun codec-buf-int (b nbytes v)
  "Little-endian integer of NBYTES bytes (two's complement for negatives)."
  (declare (type codec-buf b) (type (integer 1 8) nbytes) (type (or i64 u64) v)
           (optimize (speed 3) (safety 1)))
  (let ((w (if (typep v 'u64) v (logand (the i64 v) +max-u64+))))
    (declare (type u64 w))
    (codec-buf-ensure b nbytes)
    (let ((d (codec-buf-data b)) (p (codec-buf-len b)))
      (declare (type index p))
      (when (> (+ p nbytes) (length d)) (error "codec-buf-int: out of room"))
      (sb-sys:with-pinned-objects (d)
        (let ((sap (sb-sys:vector-sap d)))
          (case nbytes
            (8 (setf (sb-sys:sap-ref-64 sap p) w))
            (4 (setf (sb-sys:sap-ref-32 sap p) (logand w #xFFFFFFFF)))
            (2 (setf (sb-sys:sap-ref-16 sap p) (logand w #xFFFF)))
            (t (dotimes (i nbytes) (setf (aref d (+ p i)) (logand (ash w (* -8 i)) #xFF)))))))
      (setf (codec-buf-len b) (+ p nbytes))))
  nil)

(defun codec-buf-str (b s)
  "Length-prefixed (varint) string."
  (codec-buf-varint b (length s))
  (codec-buf-bytes b s))

(defun codec-buf-set-int (b pos nbytes v)
  "Overwrite NBYTES little-endian bytes at POS (patching a length field)."
  (dotimes (i nbytes) (setf (aref (codec-buf-data b) (+ pos i)) (ldb (cl:byte 8 (* 8 i)) v))))

;;; ------------------------------------------------------------ Reader

(defstruct (codec-reader (:constructor %make-codec-reader))
  (data (make-octets 0) :type octets)
  (pos 0 :type index)
  (end 0 :type index))

(defun make-codec-reader (data &optional (start 0) (end (length data)))
  "A bounds-checked reader over DATA[start..end); POS is absolute."
  (%make-codec-reader :data data :pos start :end end))

(declaim (inline codec-reader-rest))
(defun codec-reader-rest (r) (- (codec-reader-end r) (codec-reader-pos r)))

(defun codec-reader-byte (r)
  (declare (type codec-reader r))
  (when (>= (codec-reader-pos r) (codec-reader-end r)) (zfail "Corrupt"))
  (prog1 (aref (codec-reader-data r) (codec-reader-pos r))
    (incf (codec-reader-pos r))))

(defun codec-reader-take (r n)
  "Fresh octets of the next N bytes."
  (when (> n (codec-reader-rest r)) (zfail "Corrupt"))
  (let ((p (codec-reader-pos r)))
    (incf (codec-reader-pos r) n)
    (subseq (codec-reader-data r) p (+ p n))))

(defun codec-reader-skip (r n)
  (when (> n (codec-reader-rest r)) (zfail "Corrupt"))
  (incf (codec-reader-pos r) n)
  nil)

(defun codec-reader-varint (r)
  (declare (type codec-reader r))
  (let ((v 0) (shift 0))
    (declare (type u64 v) (type (integer 0 70) shift))
    (loop
      (let ((b (codec-reader-byte r)))
        (when (and (= shift 63) (> b 1)) (zfail "Corrupt"))
        (setf v (logior v (ldb (cl:byte 64 0) (ash (logand b #x7F) shift))))
        (when (zerop (logand b #x80)) (return v))
        (incf shift 7)
        (when (> shift 63) (zfail "Corrupt"))))))

(defun codec-reader-svarint (r) (unzigzag (codec-reader-varint r)))

(defun codec-reader-int (r nbytes &optional signed)
  "Little-endian integer of NBYTES; SIGNED gives two's complement."
  (when (> nbytes (codec-reader-rest r)) (zfail "Corrupt"))
  (let ((v 0) (d (codec-reader-data r)) (p (codec-reader-pos r)))
    (loop for i from (1- nbytes) downto 0 do (setf v (logior (ash v 8) (aref d (+ p i)))))
    (incf (codec-reader-pos r) nbytes)
    (if (and signed (logbitp (1- (* 8 nbytes)) v)) (- v (ash 1 (* 8 nbytes))) v)))

(defun codec-reader-str (r)
  "Length-prefixed string, as a byte string."
  (let ((n (codec-reader-varint r)))
    (when (> n (codec-reader-rest r)) (zfail "Corrupt"))
    (let ((p (codec-reader-pos r)))
      (incf (codec-reader-pos r) n)
      (octets->bstr (codec-reader-data r) p (+ p n)))))

(declaim (inline read-u64le))
(defun read-u64le (d p)
  "The u64 at D[p..p+8), little-endian (one unboxed 8-byte load)."
  (declare (type octets d) (type index p))
  (when (> (+ p 8) (length d)) (error "read-u64le: out of bounds"))
  (sb-sys:with-pinned-objects (d)
    (the u64 (sb-sys:sap-ref-64 (sb-sys:vector-sap d) p))))

;;; ------------------------------------------------------------ Simple-8b

(defparameter *sel-count* (coerce '(240 120 60 30 20 15 12 10 8 7 6 5 4 3 2 1) '(simple-array fixnum (16))))
(defparameter *sel-bits* (coerce '(0 0 1 2 3 4 5 6 7 8 10 12 15 20 30 60) '(simple-array fixnum (16))))
(declaim (type (simple-array fixnum (16)) *sel-count* *sel-bits*))

(defconstant +max-simple8b+ (1- (ash 1 60)))

(defun simple8b-encode (out vals &optional (start 0) (end (length vals)))
  "Append Simple-8b words for VALS[start..end) (each <= +max-simple8b+);
the number of words written."
  (declare (type codec-buf out) (type (simple-array (unsigned-byte 64) (*)) vals)
           (type index start end)
           (optimize (speed 3) (safety 1)))
  (let ((i start) (words 0) (sc *sel-count*) (sb *sel-bits*))
    (declare (type index i words))
    (loop while (< i end)
          do (let* ((remaining (- end i))
                    (sel (loop for sel of-type fixnum from 0 below 16
                               do (let ((n (min (aref sc sel) remaining))
                                        (bits (aref sb sel)))
                                    (unless (and (< sel 2) (< remaining (aref sc sel)))
                                      (when (loop for k of-type index from i below (+ i n)
                                                  always (<= (integer-length (aref vals k)) bits))
                                        (return sel))))
                               finally (error "simple8b: value too large")))
                    (n (min (aref sc sel) remaining))
                    (word (ash sel 60)))
               (declare (type fixnum sel) (type index n) (type u64 word))
               (when (>= sel 2)
                 (let ((bits (aref sb sel)))
                   (declare (type (integer 0 60) bits))
                   ;; bits * n <= 60, so every shift is below 64
                   (loop for k of-type index from 0 below n
                         do (setf word (logior word (ldb (cl:byte 64 0)
                                                         (ash (aref vals (+ i k)) (the (integer 0 63) (* bits k)))))))))
               (codec-buf-u64 out word)
               (incf words)
               (incf i n)))
    words))

(defun simple8b-decode (r nwords out &optional (start 0) (end (length out)))
  "Decode exactly end-start values into OUT[start..end) from NWORDS words."
  (declare (type codec-reader r) (type (simple-array (unsigned-byte 64) (*)) out)
           (type index start end nwords)
           (optimize (speed 3) (safety 1)))
  (let ((i start) (sc *sel-count*) (sb *sel-bits*))
    (declare (type index i))
    (dotimes (w nwords)
      (when (> 8 (codec-reader-rest r)) (zfail "Corrupt"))
      (let* ((word (read-u64le (codec-reader-data r) (codec-reader-pos r)))
             (sel (ash word -60))
             (n (aref sc sel))
             (bits (aref sb sel))
             (take (min n (- end i))))
        (declare (type u64 word) (type (integer 0 15) sel) (type index n take) (type (integer 0 60) bits))
        (incf (codec-reader-pos r) 8)
        (when (zerop take) (zfail "Corrupt"))
        (if (< sel 2)
            (progn
              (when (> n (- end i)) (zfail "Corrupt"))
              (fill out 0 :start i :end (+ i n)))
            (let ((mask (1- (ash 1 bits))))
              (declare (type u64 mask))
              (dotimes (k take)
                (setf (aref out (+ i k)) (logand (ash word (- (the (integer 0 63) (* bits k)))) mask)))))
        (incf i take)))
    (unless (= i end) (zfail "Corrupt"))
    nil))

;;; ------------------------------------------------------------ columns

(defstruct (codec-scratch (:constructor make-codec-scratch))
  "Scratch space reused across columns so steady-state encoding doesn't allocate."
  (vals (make-array 0 :element-type '(signed-byte 64)) :type (simple-array (signed-byte 64) (*)))
  (u (make-array 0 :element-type '(unsigned-byte 64)) :type (simple-array (unsigned-byte 64) (*)))
  (tmp (vector (make-codec-buf) (make-codec-buf) (make-codec-buf) (make-codec-buf)) :type simple-vector))

(defun scratch-u (s n)
  (when (< (length (codec-scratch-u s)) n)
    (setf (codec-scratch-u s) (make-array (max n 64) :element-type '(unsigned-byte 64))))
  (codec-scratch-u s))

(defun encode-mode (s out mode vals nvals)
  "Encode the NVALS present values in VALS with MODE onto OUT; nil when a
value does not fit Simple-8b (Zig's error.Overflow)."
  (declare (type (simple-array (signed-byte 64) (*)) vals) (type index nvals)
           (optimize (speed 3) (safety 1)))
  (let ((u (scratch-u s nvals)) (nu 0))
    (declare (type (simple-array (unsigned-byte 64) (*)) u) (type index nu))
    (flet ((push-u (x) (setf (aref u nu) x) (incf nu)))
      (ecase mode
        (#.+mode-empty+)
        (#.+mode-constant+ (codec-buf-svarint out (aref vals 0)))
        (#.+mode-frame+
         (let ((lo (aref vals 0)))
           (dotimes (i nvals) (setf lo (min lo (aref vals i))))
           (codec-buf-svarint out lo)
           (dotimes (i nvals) (push-u (u64 (- (aref vals i) lo))))))
        (#.+mode-delta+
         (codec-buf-svarint out (aref vals 0))
         (let ((prev (aref vals 0)))
           (loop for i from 1 below nvals
                 do (let ((v (aref vals i)))
                      (push-u (zigzag (i64 (- v prev))))
                      (setf prev v)))))
        (#.+mode-dod+
         (codec-buf-svarint out (aref vals 0))
         (when (>= nvals 2)
           (let ((pd (i64 (- (aref vals 1) (aref vals 0)))) (prev (aref vals 1)))
             (codec-buf-svarint out pd)
             (loop for i from 2 below nvals
                   do (let* ((v (aref vals i)) (d (i64 (- v prev))))
                        (push-u (zigzag (i64 (- d pd))))
                        (setf pd d prev v)))))))
      (when (or (= mode +mode-empty+) (= mode +mode-constant+)) (return-from encode-mode t))
      (dotimes (i nu) (when (> (aref u i) +max-simple8b+) (return-from encode-mode nil)))
      (let ((words (svref (codec-scratch-tmp s) 3)))
        (codec-buf-clear words)
        (let ((n (simple8b-encode words u 0 nu)))
          (codec-buf-varint out n)
          (codec-buf-bytes out (codec-buf-data words) 0 (codec-buf-len words))))
      t)))

(defun encode-column (s out slots &optional (nslots (length slots)))
  "Encode one column of NSLOTS slots (+missing+ = absent) onto OUT."
  (declare (type codec-scratch s) (type codec-buf out)
           (type (simple-array (signed-byte 64) (*)) slots) (type index nslots)
           (optimize (speed 3) (safety 1)))
  (when (< (length (codec-scratch-vals s)) nslots)
    (setf (codec-scratch-vals s) (make-array (max nslots 64) :element-type '(signed-byte 64))))
  (let ((vals (codec-scratch-vals s)) (nvals 0))
    (declare (type index nvals))
    ;; presence runs
    (let ((nruns 0) (present t) (run 0) (tmp (svref (codec-scratch-tmp s) 0)))
      (declare (type index nruns run))
      (codec-buf-clear tmp)
      (dotimes (i nslots)
        (let* ((v (aref slots i)) (p (/= v +missing+)))
          (unless (eq p present)
            (codec-buf-varint tmp run)
            (incf nruns)
            (setf run 0 present p))
          (incf run)
          (when p (setf (aref vals nvals) v) (incf nvals))))
      (codec-buf-varint tmp run)
      (incf nruns)
      (codec-buf-varint out nruns)
      (codec-buf-bytes out (codec-buf-data tmp) 0 (codec-buf-len tmp)))
    (when (zerop nvals) (return-from encode-column (codec-buf-byte out +mode-empty+)))
    (when (loop for i from 1 below nvals always (= (aref vals i) (aref vals 0)))
      (codec-buf-byte out +mode-constant+)
      (return-from encode-column (codec-buf-svarint out (aref vals 0))))
    (let ((best nil) (best-len most-positive-fixnum) (tmp (codec-scratch-tmp s)))
      (dolist (m (list +mode-frame+ +mode-delta+ +mode-dod+))
        (let ((cand (svref tmp 1)))
          (codec-buf-clear cand)
          (when (encode-mode s cand m vals nvals)
            (when (< (codec-buf-len cand) best-len)
              (setf best-len (codec-buf-len cand) best m)
              (rotatef (svref tmp 1) (svref tmp 2))))))
      (unless best (zfail "Overflow")) ; values span > 2^60
      (codec-buf-byte out best)
      (let ((b (svref tmp 2)))
        (codec-buf-bytes out (codec-buf-data b) 0 (codec-buf-len b))))))

(defun read-words (r out start end)
  (let ((nw (codec-reader-varint r)))
    (when (> nw (floor (codec-reader-rest r) 8)) (zfail "Corrupt"))
    (simple8b-decode r nw out start end)))

(defun decode-column (r out &optional (nout (length out)) scratch)
  "Decode a column into OUT[0..nout) (the slot count). SCRATCH, a
codec-scratch, lends its u64 vector so steady-state decoding does not allocate."
  (declare (type codec-reader r) (type (simple-array (signed-byte 64) (*)) out)
           (type index nout) (optimize (speed 3) (safety 1)))
  (let ((nruns (codec-reader-varint r)))
    (when (or (zerop nruns) (> nruns (1+ nout))) (zfail "Corrupt"))
    (let ((pos 0) (present t) (npresent 0))
      (declare (type index pos npresent))
      (dotimes (k nruns)
        (let ((run (codec-reader-varint r)))
          (when (> run (- nout pos)) (zfail "Corrupt"))
          (fill out (if present 0 +missing+) :start pos :end (+ pos run))
          (when present (incf npresent run))
          (incf pos run)
          (setf present (not present))))
      (unless (= pos nout) (zfail "Corrupt"))
      (let ((mode (codec-reader-byte r)))
        (when (> mode 4) (zfail "Corrupt"))
        (when (= mode +mode-empty+)
          (unless (zerop npresent) (zfail "Corrupt"))
          (return-from decode-column nil))
        (when (zerop npresent) (zfail "Corrupt"))
        (let ((vals (if scratch
                        (scratch-u scratch npresent)
                        (make-array npresent :element-type '(unsigned-byte 64)))))
          (declare (type (simple-array (unsigned-byte 64) (*)) vals))
          (ecase mode
            (#.+mode-constant+
             (let ((c (u64 (codec-reader-svarint r))))
               (fill vals c :end npresent)))
            (#.+mode-frame+
             (let ((lo (codec-reader-svarint r)))
               (read-words r vals 0 npresent)
               (dotimes (i npresent) (setf (aref vals i) (u64 (+ lo (i64 (aref vals i))))))))
            (#.+mode-delta+
             (let ((prev (codec-reader-svarint r)))
               (declare (type i64 prev))
               (read-words r vals 1 npresent)
               (setf (aref vals 0) (u64 prev))
               (loop for i from 1 below npresent
                     do (setf prev (i64 (+ prev (unzigzag (aref vals i)))))
                        (setf (aref vals i) (u64 prev)))))
            (#.+mode-dod+
             (let ((prev (codec-reader-svarint r)))
               (declare (type i64 prev))
               (setf (aref vals 0) (u64 prev))
               (if (>= npresent 2)
                   (let ((d (codec-reader-svarint r)))
                     (declare (type i64 d))
                     (setf prev (i64 (+ prev d)))
                     (setf (aref vals 1) (u64 prev))
                     (read-words r vals 2 npresent)
                     (loop for i from 2 below npresent
                           do (setf d (i64 (+ d (unzigzag (aref vals i)))))
                              (setf prev (i64 (+ prev d)))
                              (setf (aref vals i) (u64 prev))))
                   (read-words r vals 0 0)))))
          (let ((j 0))
            (declare (type index j))
            (dotimes (i nout)
              (unless (= (aref out i) +missing+)
                (setf (aref out i) (i64 (aref vals j)))
                (incf j)))))))))
