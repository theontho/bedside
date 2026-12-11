;;;; xz.lisp: a small .xz decoder (LZMA2 filter only, which is what Python's
;;;; lzma module and the xz tool write by default) for
;;;; `import-host-telemetry`. Zig's import.zig walks the xz container itself
;;;; (xzText/xzBody) and uses std's LZMA2 decoder for the data; SBCL has no
;;;; decoder, so this is ported from testlangs/nim/src/xz.nim (verified
;;;; identical to Zig on a 440-archive bit-flip set). The container is
;;;; checked as Zig's xzText does:
;;;; - each block header's CRC32, its reserved flag bits, and the sizes it
;;;;   declares;
;;;; - each block's check (CRC32, CRC64 or SHA-256 of its uncompressed data);
;;;; - the index: one record per block whose unpadded and uncompressed sizes
;;;;   match the blocks read, zero padding, CRC32;
;;;; - the footer: CRC32, backward size, the header's stream flags, "YZ".
;;;; Bytes after the footer are ignored (std does the same). Errors are named
;;;; as std's are: EndOfStream, NotXzStream or WrongChecksum for the 12-byte
;;;; stream header, ReadFailed for anything after it.
;;;;
;;;; At the end of each LZMA chunk the range coder must end with code 0, as
;;;; liblzma, xz and Python require (Zig's own check: std accepted a chunk
;;;; whose last bytes were damaged when the decoded bytes came out the same).
;;;; Whole buffer only: the output doubles as the LZMA dictionary.

(in-package :vitals)

;;; Decompressed output above this is ReadFailed (Zig has no limit but
;;; memory; a day of host-telemetry text is a few MB).
(defconstant +xz-max-out+ (ash 1 29))

;;; ------------------------------------------------------------ checksums

(declaim (type (simple-array (unsigned-byte 64) (256)) *xz-crc64-table*))

(defparameter *xz-crc64-table*
  (let ((tb (make-array 256 :element-type '(unsigned-byte 64))))
    (dotimes (i 256 tb)
      (let ((c i))
        (dotimes (k 8) (setf c (if (logbitp 0 c) (logxor #xC96C5795D7870F42 (ash c -1)) (ash c -1))))
        (setf (aref tb i) c)))))

(declaim (inline xz-crc32))
(defun xz-crc32 (d start end)
  "CRC-32/ISO-HDLC (store.lisp's)."
  (store-crc32 d start end))

(defun xz-crc64 (d &optional (start 0) (end (length d)))
  "CRC-64/XZ (ECMA-182 reflected) of D[start..end)."
  (declare (type octets d) (type index start end) (optimize (speed 3) (safety 1)))
  (let ((c #xFFFFFFFFFFFFFFFF) (tb *xz-crc64-table*))
    (declare (type (unsigned-byte 64) c))
    (loop for i of-type index from start below end
          do (setf c (logxor (aref tb (logand (logxor c (aref d i)) #xFF)) (ash c -8))))
    (logxor c #xFFFFFFFFFFFFFFFF)))

(declaim (type (simple-array (unsigned-byte 32) (64)) *xz-sha256-k*))
(defparameter *xz-sha256-k*
  (make-array 64 :element-type '(unsigned-byte 32) :initial-contents
              '(#x428a2f98 #x71374491 #xb5c0fbcf #xe9b5dba5 #x3956c25b #x59f111f1 #x923f82a4 #xab1c5ed5
                #xd807aa98 #x12835b01 #x243185be #x550c7dc3 #x72be5d74 #x80deb1fe #x9bdc06a7 #xc19bf174
                #xe49b69c1 #xefbe4786 #x0fc19dc6 #x240ca1cc #x2de92c6f #x4a7484aa #x5cb0a9dc #x76f988da
                #x983e5152 #xa831c66d #xb00327c8 #xbf597fc7 #xc6e00bf3 #xd5a79147 #x06ca6351 #x14292967
                #x27b70a85 #x2e1b2138 #x4d2c6dfc #x53380d13 #x650a7354 #x766a0abb #x81c2c92e #x92722c85
                #xa2bfe8a1 #xa81a664b #xc24b8b70 #xc76c51a3 #xd192e819 #xd6990624 #xf40e3585 #x106aa070
                #x19a4c116 #x1e376c08 #x2748774c #x34b0bcb5 #x391c0cb3 #x4ed8aa4a #x5b9cca4f #x682e6ff3
                #x748f82ee #x78a5636f #x84c87814 #x8cc70208 #x90befffa #xa4506ceb #xbef9a3f7 #xc67178f2)))

(defun xz-sha256-block (h p off)
  (declare (type (simple-array (unsigned-byte 32) (8)) h) (type octets p) (type index off)
           (optimize (speed 3) (safety 1)))
  (let ((w (make-array 64 :element-type '(unsigned-byte 32)))
        (k *xz-sha256-k*))
    (declare (dynamic-extent w))
    (macrolet ((rotr (x n) `(logior (ash ,x (- ,n)) (ldb (byte 32 0) (ash ,x (- 32 ,n)))))
               (u32+ (&rest xs) `(ldb (byte 32 0) (+ ,@xs))))
      (dotimes (i 16)
        (let ((o (+ off (* 4 i))))
          (setf (aref w i) (logior (ash (aref p o) 24) (ash (aref p (+ o 1)) 16)
                                   (ash (aref p (+ o 2)) 8) (aref p (+ o 3))))))
      (loop for i of-type fixnum from 16 below 64
            do (let* ((w15 (aref w (- i 15))) (w2 (aref w (- i 2)))
                      (s0 (logxor (rotr w15 7) (rotr w15 18) (ash w15 -3)))
                      (s1 (logxor (rotr w2 17) (rotr w2 19) (ash w2 -10))))
                 (setf (aref w i) (u32+ (aref w (- i 16)) s0 (aref w (- i 7)) s1))))
      (let ((a (aref h 0)) (b (aref h 1)) (c (aref h 2)) (d (aref h 3))
            (e (aref h 4)) (f (aref h 5)) (g (aref h 6)) (hh (aref h 7)))
        (declare (type (unsigned-byte 32) a b c d e f g hh))
        (dotimes (i 64)
          (let* ((t1 (u32+ hh (logxor (rotr e 6) (rotr e 11) (rotr e 25))
                           (logxor (logand e f) (logand (logxor e #xFFFFFFFF) g))
                           (aref k i) (aref w i)))
                 (t2 (u32+ (logxor (rotr a 2) (rotr a 13) (rotr a 22))
                           (logxor (logand a b) (logand a c) (logand b c)))))
            (setf hh g g f f e e (u32+ d t1) d c c b b a a (u32+ t1 t2))))
        (setf (aref h 0) (u32+ (aref h 0) a) (aref h 1) (u32+ (aref h 1) b)
              (aref h 2) (u32+ (aref h 2) c) (aref h 3) (u32+ (aref h 3) d)
              (aref h 4) (u32+ (aref h 4) e) (aref h 5) (u32+ (aref h 5) f)
              (aref h 6) (u32+ (aref h 6) g) (aref h 7) (u32+ (aref h 7) hh)))))
  nil)

(defun xz-sha256 (d &optional (start 0) (end (length d)))
  "SHA-256 (FIPS 180-4) of D[start..end), the xz SHA-256 check: 32 octets."
  (declare (type octets d) (type index start end))
  (let ((h (make-array 8 :element-type '(unsigned-byte 32) :initial-contents
                       '(#x6a09e667 #xbb67ae85 #x3c6ef372 #xa54ff53a #x510e527f #x9b05688c #x1f83d9ab #x5be0cd19)))
        (i start))
    (loop while (>= (- end i) 64)
          do (xz-sha256-block h d i) (incf i 64))
    (let* ((n (- end i))
           (buf (make-octets 128))
           (tl (if (<= (+ n 9) 64) 64 128))
           (bits (* 8 (- end start))))
      (replace buf d :start2 i :end2 end)
      (setf (aref buf n) #x80)
      (dotimes (k 8) (setf (aref buf (- tl 1 k)) (ldb (byte 8 (* 8 k)) bits)))
      (xz-sha256-block h buf 0)
      (when (= tl 128) (xz-sha256-block h buf 64)))
    (let ((out (make-octets 32)))
      (dotimes (k 8 out)
        (dotimes (j 4) (setf (aref out (+ (* 4 k) j)) (ldb (byte 8 (- 24 (* 8 j))) (aref h k))))))))

;;; ------------------------------------------------------------ output

(defstruct (xz-out (:constructor make-xz-out ()))
  (buf (make-octets 65536) :type octets)
  (len 0 :type index))

(defun xz-ensure (o n)
  (declare (type xz-out o) (type index n))
  (let ((need (+ (xz-out-len o) n)))
    (when (> need (length (xz-out-buf o)))
      (when (> need +xz-max-out+) (zfail "TooLarge"))
      (let ((cap (length (xz-out-buf o))))
        (loop while (< cap need) do (setf cap (* 2 cap)))
        (let ((nb (make-octets (min cap +xz-max-out+))))
          (replace nb (xz-out-buf o) :end2 (xz-out-len o))
          (setf (xz-out-buf o) nb))))))

;;; ------------------------------------------------------------ LZMA

;;; Range decoder over D[pos..stop).
(defstruct (xz-rc (:constructor %make-xz-rc))
  (rng 0 :type (unsigned-byte 32))
  (code 0 :type (unsigned-byte 32))
  (pos 0 :type index)
  (stop 0 :type index))

(defun xz-fail () (zfail "Corrupt"))

(defun xz-rc-init (d pos stop)
  (declare (type octets d) (type index pos stop))
  (when (or (< (- stop pos) 5) (/= (aref d pos) 0)) (xz-fail))
  (let ((code 0))
    (loop for i from 1 below 5 do (setf code (logior (ash code 8) (aref d (+ pos i)))))
    (%make-xz-rc :rng #xFFFFFFFF :code code :pos (+ pos 5) :stop stop)))

(declaim (inline xz-normalize xz-bit))
(defun xz-normalize (rc d)
  (declare (type xz-rc rc) (type octets d) (optimize (speed 3) (safety 1)))
  (when (< (xz-rc-rng rc) #x1000000)
    (let ((p (xz-rc-pos rc)))
      (when (>= p (xz-rc-stop rc)) (xz-fail))
      (setf (xz-rc-rng rc) (ldb (byte 32 0) (ash (xz-rc-rng rc) 8))
            (xz-rc-code rc) (logior (ldb (byte 32 0) (ash (xz-rc-code rc) 8)) (aref d p))
            (xz-rc-pos rc) (1+ p)))))

(defun xz-bit (rc d probs i)
  (declare (type xz-rc rc) (type octets d) (type (simple-array (unsigned-byte 16) (*)) probs)
           (type index i) (optimize (speed 3) (safety 1)))
  (xz-normalize rc d)
  (let* ((pr (aref probs i))
         (bound (* (ash (xz-rc-rng rc) -11) pr)))
    (declare (type (unsigned-byte 32) bound))
    (if (< (xz-rc-code rc) bound)
        (progn (setf (xz-rc-rng rc) bound
                     (aref probs i) (+ pr (ash (- 2048 pr) -5)))
               0)
        (progn (setf (xz-rc-rng rc) (- (xz-rc-rng rc) bound)
                     (xz-rc-code rc) (- (xz-rc-code rc) bound)
                     (aref probs i) (- pr (ash pr -5)))
               1))))

(defun xz-direct (rc d count)
  (declare (type xz-rc rc) (type octets d) (type fixnum count) (optimize (speed 3) (safety 1)))
  (let ((r 0))
    (declare (type (unsigned-byte 40) r))
    (dotimes (k count r)
      (xz-normalize rc d)
      (setf (xz-rc-rng rc) (ash (xz-rc-rng rc) -1))
      (if (>= (xz-rc-code rc) (xz-rc-rng rc))
          (progn (setf (xz-rc-code rc) (- (xz-rc-code rc) (xz-rc-rng rc)))
                 (setf r (logior (ash r 1) 1)))
          (setf r (ash r 1))))))

(declaim (inline xz-tree xz-reverse-tree))
(defun xz-tree (rc d probs base bits)
  (declare (type index base) (type (integer 0 8) bits) (optimize (speed 3) (safety 1)))
  (let ((m 1))
    (declare (type (unsigned-byte 10) m))
    (dotimes (k bits) (setf m (logior (ash m 1) (xz-bit rc d probs (+ base m)))))
    (- m (ash 1 bits))))

(defun xz-reverse-tree (rc d probs base bits)
  (declare (type fixnum base) (type (integer 0 8) bits) (optimize (speed 3) (safety 1)))
  (let ((m 1) (r 0))
    (declare (type (unsigned-byte 10) m) (type (unsigned-byte 8) r))
    (dotimes (k bits r)
      (let ((b (xz-bit rc d probs (+ base m))))
        (setf m (logior (ash m 1) b)
              r (logior r (ash b k)))))))

;;; Probability layout in one array (offsets in liblzma's order).
(defconstant +xz-is-match+ 0)
(defconstant +xz-is-rep+ 192)
(defconstant +xz-is-rep-g0+ 204)
(defconstant +xz-is-rep-g1+ 216)
(defconstant +xz-is-rep-g2+ 228)
(defconstant +xz-is-rep0-long+ 240)
(defconstant +xz-pos-slot+ 432)
(defconstant +xz-pos-special+ 688)
(defconstant +xz-align+ 803)
(defconstant +xz-len+ 819)                ; 2 + 16*8 + 16*8 + 256 = 514
(defconstant +xz-rep-len+ 1333)
(defconstant +xz-literal+ 1847)
(defconstant +xz-probs+ (+ 1847 (ash #x300 4)))

(defstruct (xz-lzma (:constructor make-xz-lzma ()))
  (lc 0 :type (integer 0 8))
  (lp 0 :type (integer 0 4))
  (pb 0 :type (integer 0 4))
  (state 0 :type (integer 0 11))
  (reps (make-array 4 :element-type 'fixnum :initial-element 0) :type (simple-array fixnum (4)))
  (probs (make-array +xz-probs+ :element-type '(unsigned-byte 16) :initial-element 1024)
   :type (simple-array (unsigned-byte 16) (*))))

(defun xz-set-props (lz b)
  (when (>= b 225) (xz-fail))
  (let* ((lc (mod b 9)) (v (floor b 9)) (lp (mod v 5)) (pb (floor v 5)))
    (when (> (+ lc lp) 4) (xz-fail))
    (setf (xz-lzma-lc lz) lc (xz-lzma-lp lz) lp (xz-lzma-pb lz) pb)))

(defun xz-reset-state (lz)
  (setf (xz-lzma-state lz) 0)
  (fill (xz-lzma-reps lz) 0)
  (fill (xz-lzma-probs lz) 1024 :end (+ +xz-literal+ (ash #x300 (+ (xz-lzma-lc lz) (xz-lzma-lp lz))))))

(declaim (inline xz-len-decode))
(defun xz-len-decode (rc d probs base pos-state)
  (declare (type index base) (type (integer 0 15) pos-state) (optimize (speed 3) (safety 1)))
  (cond ((zerop (xz-bit rc d probs base)) (xz-tree rc d probs (+ base 2 (* pos-state 8)) 3))
        ((zerop (xz-bit rc d probs (1+ base))) (+ 8 (xz-tree rc d probs (+ base 2 128 (* pos-state 8)) 3)))
        (t (+ 16 (xz-tree rc d probs (+ base 2 256) 8)))))

(defun xz-decode-chunk (lz rc d o unpacked dict-start)
  (declare (type xz-lzma lz) (type xz-rc rc) (type octets d) (type xz-out o)
           (type index unpacked dict-start) (optimize (speed 3) (safety 1)))
  (xz-ensure o unpacked)
  (let* ((buf (xz-out-buf o))
         (len (xz-out-len o))
         (target (+ len unpacked))
         (probs (xz-lzma-probs lz))
         (reps (xz-lzma-reps lz))
         (state (xz-lzma-state lz))
         (lc (xz-lzma-lc lz))
         (pb-mask (1- (ash 1 (xz-lzma-pb lz))))
         (lp-mask (1- (ash 1 (xz-lzma-lp lz)))))
    (declare (type octets buf) (type index len target) (type (integer 0 11) state)
             (type fixnum pb-mask lp-mask) (type (integer 0 8) lc))
    (unwind-protect
         (loop while (< len target)
               do (let* ((pos len)
                         (pos-state (logand pos pb-mask)))
                    (declare (type index pos) (type (integer 0 15) pos-state))
                    (if (zerop (xz-bit rc d probs (+ +xz-is-match+ (* state 16) pos-state)))
                        ;; literal
                        (let* ((prev (if (> pos dict-start) (aref buf (1- pos)) 0))
                               (base (+ +xz-literal+
                                        (* #x300 (+ (ash (logand pos lp-mask) lc) (ash prev (- lc 8))))))
                               (sym 1))
                          (declare (type index base) (type (unsigned-byte 10) sym))
                          (when (>= state 7)
                            (let ((dd (- pos (aref reps 0) 1)))
                              (when (< dd dict-start) (xz-fail))
                              (let ((match-byte (aref buf dd)))
                                (declare (type (unsigned-byte 8) match-byte))
                                (loop while (< sym #x100)
                                      do (let* ((match-bit (logand (ash match-byte -7) 1))
                                                (b (progn (setf match-byte (logand (ash match-byte 1) #xFF))
                                                          (xz-bit rc d probs (+ base (ash (+ 1 match-bit) 8) sym)))))
                                           (setf sym (logior (ash sym 1) b))
                                           (when (/= match-bit b) (return)))))))
                          (loop while (< sym #x100)
                                do (setf sym (logior (ash sym 1) (xz-bit rc d probs (+ base sym)))))
                          (setf (aref buf len) (logand sym #xFF))
                          (incf len)
                          (setf state (cond ((< state 4) 0) ((< state 10) (- state 3)) (t (- state 6)))))
                        (let ((length 0))
                          (declare (type fixnum length))
                          (block match
                            (if (= 1 (xz-bit rc d probs (+ +xz-is-rep+ state)))
                                (progn
                                  (when (<= pos dict-start) (xz-fail))
                                  (if (zerop (xz-bit rc d probs (+ +xz-is-rep-g0+ state)))
                                      (when (zerop (xz-bit rc d probs (+ +xz-is-rep0-long+ (* state 16) pos-state)))
                                        (setf state (if (< state 7) 9 11))
                                        (let ((dd (- pos (aref reps 0) 1)))
                                          (when (< dd dict-start) (xz-fail))
                                          (setf (aref buf len) (aref buf dd))
                                          (incf len))
                                        (return-from match))
                                      (let ((dist 0))
                                        (declare (type fixnum dist))
                                        (if (zerop (xz-bit rc d probs (+ +xz-is-rep-g1+ state)))
                                            (setf dist (aref reps 1))
                                            (progn
                                              (if (zerop (xz-bit rc d probs (+ +xz-is-rep-g2+ state)))
                                                  (setf dist (aref reps 2))
                                                  (setf dist (aref reps 3)
                                                        (aref reps 3) (aref reps 2)))
                                              (setf (aref reps 2) (aref reps 1))))
                                        (setf (aref reps 1) (aref reps 0)
                                              (aref reps 0) dist)))
                                  (setf length (xz-len-decode rc d probs +xz-rep-len+ pos-state))
                                  (setf state (if (< state 7) 8 11)))
                                (progn
                                  (setf (aref reps 3) (aref reps 2)
                                        (aref reps 2) (aref reps 1)
                                        (aref reps 1) (aref reps 0))
                                  (setf length (xz-len-decode rc d probs +xz-len+ pos-state))
                                  (setf state (if (< state 7) 7 10))
                                  (let* ((len-state (min length 3))
                                         (slot (xz-tree rc d probs (+ +xz-pos-slot+ (* len-state 64)) 6))
                                         (dist 0))
                                    (declare (type fixnum dist) (type (integer 0 63) slot))
                                    (if (< slot 4)
                                        (setf dist slot)
                                        (let ((nbits (1- (ash slot -1))))
                                          (setf dist (ash (logior 2 (logand slot 1)) nbits))
                                          (if (< slot 14)
                                              (incf dist (xz-reverse-tree rc d probs (+ +xz-pos-special+ (- dist slot)) nbits))
                                              (progn
                                                (incf dist (* 16 (xz-direct rc d (- nbits 4))))
                                                (incf dist (xz-reverse-tree rc d probs +xz-align+ 4))))))
                                    (setf (aref reps 0) dist))))
                            (incf length 2)
                            (let ((dd (- pos (aref reps 0) 1)))
                              (when (or (< dd dict-start) (> length (- target pos))) (xz-fail))
                              (dotimes (k length)
                                (setf (aref buf len) (aref buf (+ dd k)))
                                (incf len))))))))
      (setf (xz-out-len o) len
            (xz-lzma-state lz) state))))

(defun xz-lzma2 (d start stop o)
  "Decode one LZMA2 stream; the position after its end marker."
  (declare (type octets d) (type index start stop) (type xz-out o))
  (let ((pos start)
        ;; Zig's decoder starts with lc = lp = pb = 0 and fresh state, so a
        ;; first LZMA chunk without properties is decoded rather than refused
        (lz (make-xz-lzma))
        (dict-start (xz-out-len o)))
    (loop
      (when (>= pos stop) (xz-fail))
      (let ((ctl (aref d pos)))
        (incf pos)
        (when (zerop ctl) (return pos))
        (cond
          ((or (= ctl 1) (= ctl 2))
           ;; uncompressed chunk (1: with a dictionary reset)
           (when (< (- stop pos) 2) (xz-fail))
           (let ((size (+ (ash (aref d pos) 8) (aref d (1+ pos)) 1)))
             (incf pos 2)
             (when (< (- stop pos) size) (xz-fail))
             (when (= ctl 1) (setf dict-start (xz-out-len o)))
             (xz-ensure o size)
             (replace (xz-out-buf o) d :start1 (xz-out-len o) :start2 pos :end2 (+ pos size))
             (incf (xz-out-len o) size)
             (incf pos size)))
          (t
           (when (or (< ctl #x80) (< (- stop pos) 4)) (xz-fail))
           (let ((unpacked (+ (ash (logand ctl #x1f) 16) (ash (aref d pos) 8) (aref d (+ pos 1)) 1))
                 (packed (+ (ash (aref d (+ pos 2)) 8) (aref d (+ pos 3)) 1))
                 (mode (logand (ash ctl -5) 3)))
             (incf pos 4)
             (when (= mode 3) (setf dict-start (xz-out-len o)))
             (when (>= mode 2)
               (when (>= pos stop) (xz-fail))
               (xz-set-props lz (aref d pos))
               (incf pos))
             (when (>= mode 1) (xz-reset-state lz))
             (when (< (- stop pos) packed) (xz-fail))
             (let ((rc (xz-rc-init d pos (+ pos packed))))
               (xz-decode-chunk lz rc d o unpacked dict-start)
               ;; the range coder reads ahead after the last bit (as Zig's
               ;; does): the chunk must use exactly its packed size
               (xz-normalize rc d)
               (when (/= (xz-rc-pos rc) (xz-rc-stop rc)) (xz-fail))
               ;; liblzma's rc_is_finished: damage in the chunk's last bytes
               ;; that decodes to the same bytes is still corrupt
               (when (/= (xz-rc-code rc) 0) (xz-fail)))
             (incf pos packed))))))))

;;; ------------------------------------------------------------ container

(defun xz-leb128 (d pos stop)
  "Unsigned LEB128 into 64 bits, as Zig's takeLeb128(u64): an error when
the value needs more bits; continuation bytes after the 10th must be 0.
Returns (values value new-pos)."
  (declare (type octets d) (type index pos stop))
  (let ((v 0))
    (dotimes (i 10)
      (when (>= pos stop) (xz-fail))
      (let* ((b (aref d pos))
             (bits (logand b #x7f))
             (more (logbitp 7 b)))
        (incf pos)
        (setf v (ldb (byte 64 0) (logior v (ash bits (* 7 i)))))
        (when (= i 9)
          (let ((fits (zerop (ash bits -1))))
            (loop while more
                  do (when (>= pos stop) (xz-fail))
                     (let ((nb (aref d pos)))
                       (incf pos)
                       (when (/= (logand nb #x7f) 0) (setf fits nil))
                       (setf more (logbitp 7 nb))))
            (unless fits (xz-fail))
            (return-from xz-leb128 (values v pos))))
        (unless more (return-from xz-leb128 (values v pos)))))
    (values v pos)))

(defun xz-le32 (d p)
  (logior (aref d p) (ash (aref d (+ p 1)) 8) (ash (aref d (+ p 2)) 16) (ash (aref d (+ p 3)) 24)))

(defun xz-le64 (d p)
  (let ((v 0)) (dotimes (k 8 v) (setf v (logior v (ash (aref d (+ p k)) (* 8 k)))))))

(defun xz-decode-stream (d o)
  "The blocks, index and footer of the stream whose 12-byte header was
checked; trailing bytes after the footer are ignored (as Zig does)."
  (declare (type octets d) (type xz-out o))
  (let ((n (length d)))
    ;; stream flags: a zero byte, then the check type in the low 4 bits
    (when (or (/= (aref d 6) 0) (/= (logand (aref d 7) #xf0) 0)) (xz-fail))
    (let* ((check (aref d 7))
           (check-size (case check (0 0) (1 4) (4 8) (10 32) (t (zfail "Unsupported"))))
           (pos 12)
           ;; per block: unpadded size (header + data + check), uncompressed size
           (records '()))
      (loop
        (when (>= pos n) (xz-fail))
        (when (zerop (aref d pos)) (return)) ; the index
        (let* ((hsize (* 4 (1+ (aref d pos))))
               (hend (+ pos hsize -4)))
          (when (< (- n pos) hsize) (xz-fail))
          (when (/= (xz-crc32 d pos hend) (xz-le32 d hend)) (zfail "WrongChecksum"))
          (let ((flags (aref d (1+ pos)))
                (hp (+ pos 2))
                (packed-size nil) (unpacked-size nil))
            (when (/= (logand flags #x3c) 0) (xz-fail)) ; reserved bits
            (when (/= (logand flags #x03) 0) (zfail "Unsupported")) ; more than one filter
            (when (logbitp 6 flags)
              (multiple-value-setq (packed-size hp) (xz-leb128 d hp hend)))
            (when (logbitp 7 flags)
              (multiple-value-setq (unpacked-size hp) (xz-leb128 d hp hend)))
            (multiple-value-bind (id p2) (xz-leb128 d hp hend)
              (unless (= id #x21) (zfail "Unsupported")) ; LZMA2 only
              (setf hp p2))
            (multiple-value-bind (sz p2) (xz-leb128 d hp hend)
              (unless (= sz 1) (xz-fail))
              (setf hp p2))
            (when (>= hp hend) (xz-fail))
            (incf hp)                   ; dictionary size (the whole block is the window)
            (loop for k from hp below hend unless (zerop (aref d k)) do (xz-fail))
            (incf pos hsize)
            (let* ((block-start (xz-out-len o))
                   (p (xz-lzma2 d pos n o))
                   (packed-n (- p pos))
                   (size (- (xz-out-len o) block-start))
                   (q p))
              (when (and packed-size (/= packed-size packed-n)) (xz-fail))
              (when (and unpacked-size (/= unpacked-size size)) (xz-fail))
              (dotimes (k (mod (- 4 (mod (+ hsize packed-n) 4)) 4))
                (when (or (>= q n) (/= (aref d q) 0)) (xz-fail))
                (incf q))
              (when (< (- n q) check-size) (xz-fail))
              (let* ((buf (xz-out-buf o))
                     (ok (case check
                           (1 (= (xz-crc32 buf block-start (xz-out-len o)) (xz-le32 d q)))
                           (4 (= (xz-crc64 buf block-start (xz-out-len o)) (xz-le64 d q)))
                           (10 (equalp (xz-sha256 buf block-start (xz-out-len o)) (subseq d q (+ q 32))))
                           (t t))))
                (unless ok (zfail "WrongChecksum")))
              (setf pos (+ q check-size))
              (push (cons (+ hsize packed-n check-size) size) records)))))
      (setf records (nreverse records))
      ;; index
      (let ((index-start pos)
            (ip (1+ pos)))
        (flet ((leb () (multiple-value-bind (v p2) (xz-leb128 d ip n) (setf ip p2) v)))
          (unless (= (leb) (length records)) (xz-fail))
          (dolist (r records)
            (unless (= (leb) (car r)) (xz-fail))
            (unless (= (leb) (cdr r)) (xz-fail))))
        (setf pos ip)
        (loop while (/= (mod (- pos index-start) 4) 0)
              do (when (or (>= pos n) (/= (aref d pos) 0)) (xz-fail))
                 (incf pos))
        (let ((index-size (- pos index-start)))
          (when (or (< (- n pos) 4) (/= (xz-crc32 d index-start pos) (xz-le32 d pos)))
            (zfail "WrongChecksum"))
          (incf pos 4)
          ;; footer: CRC32 of (backward size, flags), backward size, flags, "YZ"
          (when (< (- n pos) 12) (xz-fail))
          (when (/= (xz-crc32 d (+ pos 4) (+ pos 10)) (xz-le32 d pos)) (zfail "WrongChecksum"))
          (when (/= (* 4 (1+ (xz-le32 d (+ pos 4)))) (+ index-size 4)) (xz-fail))
          (when (or (/= (aref d (+ pos 8)) (aref d 6)) (/= (aref d (+ pos 9)) (aref d 7))
                    (/= (aref d (+ pos 10)) (char-code #\Y)) (/= (aref d (+ pos 11)) (char-code #\Z)))
            (xz-fail)))))))

(defun xz-decode (d)
  "Decompress the first stream of an .xz file (LZMA2 blocks) to octets.
Zig error names: EndOfStream, NotXzStream or WrongChecksum for the stream
header, ReadFailed for anything after it."
  (declare (type octets d))
  (when (< (length d) 6) (zfail "EndOfStream"))
  (unless (and (= (aref d 0) #xFD) (= (aref d 1) (char-code #\7)) (= (aref d 2) (char-code #\z))
               (= (aref d 3) (char-code #\X)) (= (aref d 4) (char-code #\Z)) (= (aref d 5) 0))
    (zfail "NotXzStream"))
  (when (< (length d) 12) (zfail "EndOfStream"))
  (when (/= (xz-crc32 d 6 8) (xz-le32 d 8)) (zfail "WrongChecksum"))
  (let ((o (make-xz-out)))
    (handler-case (xz-decode-stream d o)
      (zig-error () (zfail "ReadFailed")))
    (subseq (xz-out-buf o) 0 (xz-out-len o))))
