;;;; xz tests (zig/src/import.zig: the xzText tests; the comparisons with
;;;; std's own decoder are left out: there is none here).

(in-package :vitals)

(defun xz-test-unhex (h)
  (let ((o (make-octets (floor (length h) 2))))
    (dotimes (i (length o) o)
      (setf (aref o i) (parse-integer h :start (* 2 i) :end (+ 2 (* 2 i)) :radix 16)))))

(defun xz-test-text (blob)
  (octets->bstr (xz-decode blob)))

(defun xz-test-ok (blob)
  (handler-case (progn (xz-decode blob) t) (zig-error () nil)))

(deftest xz-checksums ()
  (let ((abc (bstr->octets "abc"))
        (nine (bstr->octets "123456789")))
    (check= #xCBF43926 (xz-crc32 nine 0 9))
    (check= #x995DC9BBDF1939FA (xz-crc64 nine))
    (check= (xz-test-unhex "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad") (xz-sha256 abc))
    (check= (xz-test-unhex "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855") (xz-sha256 (make-octets 0)))
    (check= (xz-test-unhex "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
            (xz-sha256 (bstr->octets "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")))))

(deftest xz-block-checks-index-and-footer-are-verified ()
  ;; regression: std's decoder does not verify block checks, and an archive
  ;; cut inside a block's check field decoded as a clean end, so a damaged
  ;; archive imported part of a day without an error
  (let* ((text (format nil "#ht1 host=t~%#cols t,cpu/10~%#rows 2~%1796600000,1~%1,2~%"))
         (crc32 (xz-test-unhex "fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a"))
         (crc64 (xz-test-unhex "fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a"))
         (sha (xz-test-unhex "fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a"))
         (none (xz-test-unhex "fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a"))
         (multi (xz-test-unhex "fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a"))
         (all (list crc32 crc64 sha none multi)))
    (dolist (x all)
      (check= text (xz-test-text x))
      ;; trailing bytes after the footer are ignored, as std does
      (check= text (xz-test-text (concatenate 'octets x (bstr->octets (format nil "~C~C~C~Cjunk" (code-char 0) (code-char 0) (code-char 0) (code-char 0))))))
      ;; every cut is an error
      (dotimes (n (length x))
        (when (xz-test-ok (subseq x 0 n)) (test-fail "cut at ~D of ~D decoded" n (length x)))))
    (check-zig-error "ReadFailed" (xz-decode (subseq crc32 0 (+ 12 12 3 52 1 2))))
    ;; a data byte changed ("1,2" -> "1,3"): the check rejects it
    (dolist (x (list crc32 crc64 sha multi))
      (let* ((bad (copy-seq x))
             (at (search (bstr->octets (format nil "1,2~%")) bad :from-end t)))
        (setf (aref bad (+ at 2)) (char-code #\3))
        (check-zig-error "ReadFailed" (xz-decode bad))))
    ;; a flipped bit anywhere after the stream header is caught (a block with
    ;; check none relies on the index's sizes and CRC)
    (loop for x in all for xi from 0
          do (loop for i from 12 below (length x)
                   do (let ((bad (copy-seq x)))
                        (setf (aref bad i) (logxor (aref bad i) #x10))
                        (let ((got (handler-case (xz-test-text bad) (zig-error () nil))))
                          (when (and got (string/= got text) (/= xi 3))
                            (test-fail "flip at ~D decoded wrong text" i))))))
    ;; the stream header keeps std's error names
    (check-zig-error "NotXzStream" (xz-decode (bstr->octets "not xz at all")))
    (check-zig-error "EndOfStream" (xz-decode (subseq crc32 0 8)))
    (let ((hb (copy-seq crc32)))
      (setf (aref hb 7) 4)
      (check-zig-error "WrongChecksum" (xz-decode hb)))))

(deftest xz-range-coder-must-end-at-code-0 ()
  ;; regression: std's LZMA decoder accepted a chunk whose last bytes were
  ;; damaged when the decoded bytes came out the same; liblzma, xz and Python
  ;; reject it, and so does the import (PATH: ReadFailed)
  (let ((text (format nil "#ht1 host=t~%#cols t,cpu/10~%#rows 4~%1796600000,1~%1,2~%1,2~%1,2~%"))
        (good (xz-test-unhex "fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a")))
    (check= text (xz-test-text good))
    (let ((bad (copy-seq good)))
      (setf (aref bad 84) (logxor (aref bad 84) 1))
      (check-zig-error "ReadFailed" (xz-decode bad)))
    ;; python rejects every one of the 440 single-bit flips of the LZMA data
    (loop for i from 30 below 85
          do (dotimes (bit 8)
               (let ((y (copy-seq good)))
                 (setf (aref y i) (logxor (aref y i) (ash 1 bit)))
                 (when (xz-test-ok y) (test-fail "flip ~D.~D decoded" i bit)))))))
