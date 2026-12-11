;;;; import tests (zig/src/import.zig; the xz ones are in test-xz.lisp).

(in-package :vitals)

(defun import-test-col (tb seg col)
  (svref (import-segment-cols (nth seg (import-table-segments tb))) col))

(deftest import-parse-archive-and-csv-text ()
  (let* ((archive (format nil "#ht1 host=gpu-box os=Linux interval=1~%#meta {\"if\":{\"eth0\":\"ether\"}}~%#cols t,cpu/10,mused~%#rows 3~%1796600000,1,1~%455,,5~%20000,0,-100~%"))
         (tb (import-parse-table archive t)))
    (check= "gpu-box" (import-table-host tb))
    (check= 3 (import-segment-rows (first (import-table-segments tb))))
    (check= 1796600002 (aref (import-test-col tb 0 0) 2))
    (check= +missing+ (aref (import-test-col tb 0 1) 1))
    (check= 460 (aref (import-test-col tb 0 1) 2))
    (check= 19900 (aref (import-test-col tb 0 2) 2)))
  (let* ((csv (format nil "#ht1 host=gpu-box os=Linux interval=1~%#cols t,cpu/10,load1/100~%1796600000,455,120~%1796600001,,130~%1796600002,44"))
         (c (import-parse-table csv nil)))
    (check= 2 (import-segment-rows (first (import-table-segments c)))) ; torn last line dropped
    (check= +missing+ (aref (import-test-col c 0 1) 1))))

(deftest import-metric-name-mapping-and-conversion ()
  (let ((io (import-map-name "st.iof")))
    (check= "psi.io.f" (import-target-name io))
    (check= 25 (import-convert 250 1 io)))   ; 250 ms/s stalled = 25%
  (check= 73 (import-convert 731 10 (import-map-name "t.cpu")))
  (let ((u (import-map-name "cbusy")))
    (check= "ht.cbusy" (import-target-name u))
    (check= 7 (import-convert 7 1 u)))
  (check (null (import-map-name "psi.cpu")))
  (check= "cpu.nice" (import-target-name (import-map-name "nic")))
  ;; regression: 9e18 in a cpu/1 column (scale 10) panicked @intFromFloat
  (let ((cpu (import-map-name "cpu")))
    (check= +max-i64+ (import-convert 9000000000000000000 1 cpu))
    (check= +min-i64+ (import-convert -9000000000000000000 1 cpu)))
  (check= 1 (import-spec-scale "cpu/0")))

(deftest import-archives-with-impossible-timestamps-are-corrupt ()
  (check-zig-error "Corrupt" (import-parse-table (format nil "#cols t,cpu/10~%#rows 2~%-9000000000000000000,1~%9000000000000000000,1~%") t))
  (check-zig-error "Corrupt" (import-parse-table (format nil "#cols t,cpu/10~%#rows 2~%,1~%1,1~%") t))
  (check-zig-error "Corrupt" (import-parse-table (format nil "#cols t,cpu/10~%9000000000000000000,5~%") nil)))

(deftest import-rows-out-of-time-order-are-skipped ()
  ;; regression: raw rows 3700,100,7300 and 1m rows 1000,100 panicked on a
  ;; negative slot / span cast
  (let* ((root (store-tmp-dir "import"))
         (cfg (make-config-config))
         (scratch (make-codec-scratch))
         (st (make-import-stats))
         (batch (store-batch-init root))
         (base 1796594400))                ; an hour boundary
    (unwind-protect
         (progn
           (setf (config-config-data-dir cfg) root)
           (config-set-raw-interval cfg 1)
           (import-raw cfg scratch (import-parse-table (format nil "#cols t,cpu/10~%~D,5~%~D,6~%~D,7~%" (+ base 3700) (+ base 100) (+ base 7300)) nil)
                       (+ base (* 30 86400)) st batch)
           (check= 2 (import-stats-hours st))
           (let ((tiers (config-config-tiers cfg)))
             (import-buckets cfg scratch (import-parse-table (format nil "#cols t,cpu/10~%~D,5~%~D,6~%" (+ base 1000) (+ base 100)) nil)
                             (list (store-tiers-m1 tiers) (store-tiers-m15 tiers)) (+ base 86400) st batch)
             (import-buckets cfg scratch (import-parse-table (format nil "#cols t,cpu/10~%~D,5~%~D,6~%~D,7~%" (+ base 120) (+ base 60) (+ base 240)) nil)
                             (list (store-tiers-m1 tiers) (store-tiers-m15 tiers)) (+ base 86400) st batch))
           (store-batch-flush batch))
      (store-batch-deinit batch)
      (store-rm-tree root))))

(deftest import-csv-rows-memory-grows-linearly ()
  ;; regression: every row copied each column (quadratic memory); here the
  ;; columns grow by doubling: check the parse of many rows is correct and
  ;; that 4x the rows costs about 4x the time, not 16x
  (let ((times '()))
    (dolist (rows '(5000 20000))
      (let ((text (with-output-to-string (s)
                    (format s "#ht1 host=t~%#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10~%")
                    (dotimes (i rows)
                      (format s "~D,~D,~D,~D,~D,~D~%" (+ 1796600000 i) (mod i 1000) (mod i 300) i (* i 2) (+ 400 (mod i 90))))))
            (t0 (get-internal-real-time)))
        (let ((tb (import-parse-table text nil)))
          (push (- (get-internal-real-time) t0) times)
          (check= rows (import-segment-rows (first (import-table-segments tb))))
          (check= (+ 1796600000 rows -1) (aref (import-test-col tb 0 0) (1- rows)))
          (check= (1- rows) (aref (import-test-col tb 0 3) (1- rows))))))
    (check (< (first times) (+ (* 10 (second times)) (floor internal-time-units-per-second 10))))))
