;;;; jobs tests (zig/src/jobs.zig tests, plus port-specific regressions).

(in-package :vitals)

(defun test-jobs-frame-of (p)
  "Framed payload of codec-buf P."
  (jobs-frame p))

(defun test-jobs-block (fill-value)
  (let ((b (jobs-make-block)))
    (fill (sb-ext:array-storage-vector b) fill-value)
    b))

(deftest jobs-leases-slice-extracts-the-array ()
  (let* ((s "{\"leases\": [{\"id\": \"L1\", \"label\": \"a ] b\", \"locks\": [\"gpu\"], \"cores\": 4.0}, {\"id\": \"L2\", \"x\": {\"y\": [1]}}], \"queue\": [], \"messages\": [{\"text\": \"x\"}]}")
         (sl (jobs-leases-slice s)))
    (check (starts-with sl "[{\"id\": \"L1\""))
    (check (ends-with sl "}]"))
    (let ((v (jobs-json-parse sl)))
      (check= :array (car v))
      (check= 2 (length (cdr v))))))

(deftest jobs-block-encode-and-read-back ()
  (let ((dir (store-tmp-dir "jobs")))
    (unwind-protect
         (let ((block (test-jobs-block +min-i32+))
               (p (make-codec-buf))
               (start 1796600000))
           (dotimes (i +jobs-block-slots+) (setf (aref block +jobs-s-cpu+ i) (* i 10)))
           (setf (aref block +jobs-s-mem+ 3) 512)
           (jobs-encode-block p (make-codec-scratch) "L42" "agent-coord-L42-1.scope" start block)
           (let ((frame (concatenate 'octets (test-jobs-frame-of p) (coerce '(9 0 0) 'octets)))) ; torn tail
             (sys-write-atomic dir (zfmt "{d}.vjs" (- start (mod start 86400))) frame))
           (let* ((res (jobs-read-job-series dir "L42" 0))
                  (cpu (store-result-find res "cpu")))
             (check= 100 (store-series-result-scale cpu))
             (check= 1 (store-agg-n (svref (store-series-result-aggs cpu) 0)))
             (check= 10 (store-agg-max (svref (store-series-result-aggs cpu) 1)))
             (check= 512 (store-agg-min (svref (store-series-result-aggs (store-result-find res "mem")) 3)))))
      (store-rm-tree dir))))

(deftest jobs-month-name-and-month-start ()
  (check= "2026-12" (jobs-month-name 1796600000))
  (check= 1796083200 (jobs-month-start 2026 12))
  (check= "1970-01" (jobs-month-name 0))
  (check= "2000-02" (jobs-month-name 951782400)))

(deftest jobs-month-name-clamps-extreme-times ()
  (check= "1970-01" (jobs-month-name +min-i64+))
  (check= "9999-12" (jobs-month-name +max-i64+)))

(deftest jobs-append-summaries-in-order-extreme-since ()
  (let ((dir (store-tmp-dir "jobsum")))
    (unwind-protect
         (let ((out (make-codec-buf)))
           ;; created out of order; most filesystems list them in creation or hash order
           (sys-write-atomic dir "2026-11.jsonl" (format nil "{\"lease\":\"b\",\"end\":1793000000}~%"))
           (sys-write-atomic dir "2027-01.jsonl" (format nil "{\"lease\":\"c\",\"end\":1799000000}~%"))
           (sys-write-atomic dir "2026-10.jsonl" (format nil "{\"lease\":\"a\",\"end\":1790000000}~%"))
           (jobs-append-summaries dir 1 out)
           (check= "{\"lease\":\"a\",\"end\":1790000000},{\"lease\":\"b\",\"end\":1793000000},{\"lease\":\"c\",\"end\":1799000000}"
                   (octets->bstr (codec-buf-items out)))
           (codec-buf-clear out)
           (jobs-append-summaries dir +max-i64+ out)
           (check= 0 (codec-buf-len out))
           (jobs-append-summaries dir +min-i64+ out)
           (check (> (codec-buf-len out) 0)))
      (store-rm-tree dir))))

(deftest jobs-grant-time-rejects-implausible-grants ()
  (check= 5 (jobs-grant-time 0d0 5))
  (check= 5 (jobs-grant-time +nan+ 5))
  (check= 5 (jobs-grant-time 1d300 5))
  (check= 5 (jobs-grant-time +inf+ 5))
  (check= 1790000000 (jobs-grant-time 1790000000.5d0 5)))

(deftest jobs-str-keeps-whole-names-cuts-on-utf8 ()
  (let ((long (make-string 300 :initial-element #\u)))
    (check (and (jobs-str-fits (subseq long 0 255)) (not (jobs-str-fits long))))
    ;; a 3-byte character starting at the limit
    (setf (char long 254) (code-char #xe2) (char long 255) (code-char #x82) (char long 256) (code-char #xac))
    (check= 254 (length (jobs-str-set long)))))

(deftest jobs-read-series-skips-absurd-starts-and-scales ()
  (let ((dir (store-tmp-dir "jobsbad")))
    (unwind-protect
         (let ((block (test-jobs-block 7)) (scratch (make-codec-scratch))
               (frame (make-codec-buf)) (good 1796600000))
           (dolist (st (list (- +max-i64+ 100) (+ +min-i64+ 5) good))
             (let ((p (make-codec-buf)))
               (jobs-encode-block p scratch "L9" "u" st block)
               (codec-buf-bytes frame (test-jobs-frame-of p))))
           ;; a block whose cpu series claims a scale beyond u32
           (let ((p (make-codec-buf))
                 (v64 (make-array +jobs-block-slots+ :element-type '(signed-byte 64) :initial-element 1)))
             (codec-buf-str p "L9") (codec-buf-str p "u")
             (codec-buf-int p 8 (+ good 300)) (codec-buf-int p 4 +jobs-interval+)
             (codec-buf-int p 4 +jobs-block-slots+) (codec-buf-varint p 1)
             (codec-buf-str p "cpu") (codec-buf-varint p (ash 1 40))
             (encode-column scratch p v64)
             (codec-buf-bytes frame (test-jobs-frame-of p)))
           (sys-write-atomic dir (zfmt "{d}.vjs" (- good (mod good 86400))) (codec-buf-items frame))
           ;; a file name near the i64 limits
           (sys-write-atomic dir "9223372036854775807.vjs" (codec-buf-items frame))
           (let ((res (jobs-read-job-series dir "L9" 1796000000)))
             (check (> (length (store-series-result-aggs (store-result-find res "cpu"))) 0))))
      (store-rm-tree dir))))

(deftest jobs-read-series-block-start-near-2^61 ()
  ;; regression (Zig panics: the u32 step cast): a CRC-valid block at 2^61
  ;; next to a normal one gives a small result holding the normal one
  (let ((dir (store-tmp-dir "jobsfar")))
    (unwind-protect
         (let ((block (test-jobs-block 3)) (scratch (make-codec-scratch))
               (frame (make-codec-buf)) (good 1796600000))
           (dolist (st (list (ash 1 61) good))
             (let ((p (make-codec-buf)))
               (jobs-encode-block p scratch "L7" "u" st block)
               (codec-buf-bytes frame (test-jobs-frame-of p))))
           (sys-write-atomic dir (zfmt "{d}.vjs" (- good (mod good 86400))) (codec-buf-items frame))
           (let* ((res (jobs-read-job-series dir "L7" 0)))
             (check (<= (store-result-nb res) 4001))
             (check= 3 (store-agg-max (svref (store-series-result-aggs (store-result-find res "mem")) 0))))
           ;; only far blocks: Zig handles them (small span), so do we
           (let ((d2 (bstr-concat dir "/far")) (p (make-codec-buf)))
             (sys-mkdirp d2)
             (jobs-encode-block p scratch "L8" "u" (ash 1 50) block)
             (sys-write-atomic d2 "0.vjs" (test-jobs-frame-of p))
             (let ((res (jobs-read-job-series d2 "L8" 0)))
               (check= (ash 1 50) (store-result-start res))
               (check= 2 (store-result-step res)))))
      (store-rm-tree (bstr-concat dir "/far"))
      (store-rm-tree dir))))

(defun test-jobs-sort-procs (list)
  (sort (coerce list 'simple-vector)
        (lambda (a b) (if (/= (jobs-proc-entry-ppid a) (jobs-proc-entry-ppid b))
                          (< (jobs-proc-entry-ppid a) (jobs-proc-entry-ppid b))
                          (< (jobs-proc-entry-pid a) (jobs-proc-entry-pid b))))))

(defun test-jobs-pe (pid ppid start) (make-jobs-proc-entry :pid pid :ppid ppid :start-us start))

(deftest jobs-process-tree-reaped-children-counted-once ()
  (let* ((u (make-hash-table))
         (reader (lambda (pid) (gethash pid u)))
         (tr (make-jobs-tree)))
    ;; root 10 -> child 11 -> grandchild 12; 99 is unrelated
    (let ((p1 (test-jobs-sort-procs (list (test-jobs-pe 99 1 1) (test-jobs-pe 10 1 5) (test-jobs-pe 11 10 6) (test-jobs-pe 12 11 7)))))
      (setf (gethash 99 u) (make-jobs-usage :u 1000)
            (gethash 10 u) (make-jobs-usage :u 100 :mem 1)
            (gethash 11 u) (make-jobs-usage :u 200 :s 20 :rd 5 :mem 2)
            (gethash 12 u) (make-jobs-usage :u 300 :e 7 :has-e t :mem 4))
      (check (jobs-tree-sample tr p1 10 5 reader))
      (check= 600 (jobs-tree-u tr))
      (check= 7 (jobs-tree-mem tr))
      (check (jobs-tree-has-e tr)))
    ;; 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
    (let ((p2 (test-jobs-sort-procs (list (test-jobs-pe 99 1 1) (test-jobs-pe 10 1 5) (test-jobs-pe 11 10 6)))))
      (setf (gethash 11 u) (make-jobs-usage :u 210 :s 20 :cu 350 :rd 9 :mem 2))
      (check (jobs-tree-sample tr p2 10 5 reader))
      ;; 600 + 10 (11) + the 50 that 12 used after its last sample
      (check= 660 (jobs-tree-u tr))
      (check= 9 (jobs-tree-rd tr))
      (check= 7 (jobs-tree-e tr)))
    ;; 11 exits (reaped by 10 with child time 210+350), unseen child 13 of 10
    ;; lived and was reaped in between (child time +40)
    (let ((p3 (test-jobs-sort-procs (list (test-jobs-pe 10 1 5) (test-jobs-pe 14 1 9)))))
      (setf (gethash 10 u) (make-jobs-usage :u 100 :cu (+ 210 350 40) :mem 1))
      (check (jobs-tree-sample tr p3 10 5 reader))
      (check= 700 (jobs-tree-u tr))
      (check= 20 (jobs-tree-s tr)))
    ;; a pid reused by another process: the root is gone
    (let ((p4 (vector (test-jobs-pe 10 1 50))))
      (check (not (jobs-tree-sample tr p4 10 5 reader)))
      (check (not (jobs-tree-sample tr (vector) 10 5 reader))))))

(deftest jobs-json-of-tree-job-has-null-fields ()
  (let ((j (make-jobs-job :start 100 :last-seen 100 :tree (make-jobs-tree)))
        (b (make-codec-buf)))
    (jobs-summary-json b j 160)
    (check (search "\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\""
                   (octets->bstr (codec-buf-items b))))
    (setf (jobs-job-tree j) nil)
    (codec-buf-clear b)
    (jobs-summary-json b j 160)
    (check (search "\"psi_cpu_s\":0.0" (octets->bstr (codec-buf-items b))))))

;;; ------------------------------------------------------------ port regressions

(deftest jobs-json-parse-like-std-json ()
  (check= 5 (jobs-json-parse " 5 "))
  (check= 1.5d0 (jobs-json-parse "1.5"))
  (check= '(:number-string . "1e400") (jobs-json-parse "1e400"))
  (check= '(:number-string . "99999999999999999999") (jobs-json-parse "99999999999999999999"))
  (check= "a/\x0a\xe2\x82\xac\xf0\x9f\x98\x80" (jobs-json-parse "\"a\\/\\n\\u20ac\\ud83d\\ude00\""))
  (check= "\xc3\xa9" (jobs-json-parse "\"\xc3\xa9\""))
  (dolist (bad '("" "[1,]" "[,1]" "01" "1." "-" "{\"a\":1,\"a\":2}" "[1 2]" "\"\x01\"" "\"\xff\""
                 "\"\xc0\x80\"" "\"\xed\xa0\x80\"" "\"\\ud800\"" "\"\\udc00\"" "\"\\x\"" "truex" "nul" "[1]]"
                 "{\"a\" 1}" "{1:2}" "[\"a\" , ]"))
    (check (zcatch (progn (jobs-json-parse bad) nil) t)))
  (check-zig-error "DuplicateField" (jobs-json-parse "{\"a\":1,\"a\":2}"))
  ;; deep nesting does not exhaust the stack
  (let ((deep (concatenate 'string (make-string 100000 :initial-element #\[) (make-string 100000 :initial-element #\]))))
    (check= :array (car (jobs-json-parse deep))))
  (let ((v (jobs-json-parse "{\"id\":\"L1\",\"locks\":[\"gpu\",\"x\"],\"pid\":12.7,\"n\":null}")))
    (check= "L1" (jobs-jget v "id"))
    (check= 12.7d0 (jobs-jnum (jobs-jget v "pid")))
    (check= :null (jobs-jget v "n"))))

(deftest jobs-json-str-escapes ()
  (let ((b (make-codec-buf)))
    (jobs-json-str b (format nil "a\"b\\~C~C~C~C" (code-char 10) (code-char 1) (code-char 31) (code-char 127)))
    (check= (format nil "\"a\\\"b\\\\\\n\\u0001\\u001f~C\"" (code-char 127)) (octets->bstr (codec-buf-items b)))))

(deftest jobs-refresh-leases-from-state ()
  (let ((dir (store-tmp-dir "jobslease")) (cfg (make-config-config)))
    (unwind-protect
         (progn
           (setf (config-config-agent-coord-dir cfg) dir (config-config-data-dir cfg) dir)
           (sys-write-atomic dir "state.json"
                             (bstr-concat "{\"x\":1,\"leases\": [{\"id\":\"L1\",\"pid\":123.9,\"agent\":\"a\",\"label\":\"lab\",\"cores\":4,"
                                          "\"mem\":1e9,\"granted\":1796600000.25,\"locks\":[\"gpu\",\"nas\"]},"
                                          "{\"id\":\"\"},{\"id\":\"L2\",\"pid\":3e9,\"locks\":[\""
                                          (make-string 94 :initial-element #\a) "\",\"gpu\",\"b\"]}]}"))
           (let ((tr (jobs-tracker-init cfg nil)))
             (jobs-tracker-refresh-leases tr t)
             (let ((ls (jobs-tracker-leases tr)))
               (check= 2 (length ls))
               (let ((l (aref ls 0)))
                 (check= 123 (jobs-lease-pid l))
                 (check= "gpu,nas" (jobs-lease-locks l))
                 (check (jobs-lease-gpu-lock l))
                 (check= 4d0 (jobs-lease-cores l)))
               (let ((l (aref ls 1)))
                 (check= 0 (jobs-lease-pid l))
                 ;; the second item does not fit 96 bytes: it still sets gpu_lock
                 (check= 94 (length (jobs-lease-locks l)))
                 (check (jobs-lease-gpu-lock l))))
             ;; a duplicate key keeps the previous leases (the file is re-read)
             (sys-write-atomic dir "state.json" "{\"leases\":[{\"id\":\"L3\",\"id\":\"L4\"}]}")
             (setf (jobs-tracker-state-mtime tr) 0)
             (jobs-tracker-refresh-leases tr t)
             (check= 2 (length (jobs-tracker-leases tr)))
             (let ((out (make-codec-buf)))
               (jobs-tracker-write-json tr out 0)
               (check= "{\"live\":[],\"done\":[],\"agent_coord\":true}" (octets->bstr (codec-buf-items out))))))
      (store-rm-tree (bstr-concat dir "/jobs"))
      (store-rm-tree dir))))

(deftest jobs-live-json-spark-and-kv-caps ()
  (let ((j (make-jobs-job :start 100 :seen-start 100 :last-seen 100))
        (b (make-codec-buf)))
    (setf (aref (jobs-job-spark j) 0) 1.5f0
          (aref (jobs-job-spark j) 1) 3f38   ; 42 bytes with ".2": does not fit Zig's 32
          (jobs-lease-cores (jobs-job-lease j)) 1d300 ; over 128 bytes: "0"
          (aref (jobs-job-last j) 0) 250)
    (jobs-live-json b j 160)
    (let ((s (octets->bstr (codec-buf-items b))))
      (check (search "\"res_cores\":0," s))
      (check (search "\"now\":{\"cpu\":2.5}" s))
      (check (search "\"spark\":[1.50,null,null" s)))))

(deftest jobs-tracker-persist-restore ()
  (let ((dir (store-tmp-dir "jobspersist")) (cfg (make-config-config)))
    (unwind-protect
         (progn
           (setf (config-config-data-dir cfg) dir (config-config-agent-coord-dir cfg) dir)
           (let* ((tr (jobs-tracker-init cfg nil))
                  (j (make-jobs-job :unit "a.service" :start 1796600000 :e-cpu-j 1.25d0 :mem-peak 77 :sm-n 3)))
             (vector-push-extend j (jobs-tracker-jobs tr))
             (jobs-tracker-persist tr 0)
             (check= (format nil "a.service 1796600000 1.250 0.000 0.000 77 0 0.0 3 0.0~%")
                     (sys-read-file (bstr-concat dir "/jobs/live.state") 4096))
             (let ((k (make-jobs-job :unit "a.service" :start 5)))
               (jobs-tracker-restore tr k)
               (check= 1796600000 (jobs-job-start k))
               (check= 1.25d0 (jobs-job-e-cpu-j k))
               (check= 77 (jobs-job-mem-peak k))
               (check= 3 (jobs-job-sm-n k)))))
      (store-rm-tree (bstr-concat dir "/jobs"))
      (store-rm-tree dir))))

(deftest jobs-json-str-and-summaries-on-a-string-target ()
  ;; report.lisp may pass a fill-pointer string instead of a codec-buf
  (let ((s (make-sbuf)))
    (jobs-json-str s (format nil "x\"~C" (code-char 2)))
    (check= "\"x\\\"\\u0002\"" (sbuf-string s)))
  (let ((dir (store-tmp-dir "jobsumstr")) (s (make-sbuf)))
    (unwind-protect
         (progn
           (sys-write-atomic dir "2026-11.jsonl" (format nil "{\"end\":5}~%{\"end\":7}~%"))
           (jobs-append-summaries dir 1 s)
           (check= "{\"end\":5},{\"end\":7}" (sbuf-string s)))
      (store-rm-tree dir))))
