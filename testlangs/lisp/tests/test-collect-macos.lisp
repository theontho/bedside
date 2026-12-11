;;;; Tests for collect-macos.lisp (port of the tests in zig/src/collect_macos.zig).

(in-package :vitals)

#+darwin
(progn
  (deftest collect-macos-classify-temp ()
    (check= :cpu (collect-macos-classify-temp "PMU tdie3"))
    (check= :gpu (collect-macos-classify-temp "PMU TP2g"))
    (check= nil (collect-macos-classify-temp "PMU TP2s"))
    (check= :cpu (collect-macos-classify-temp "pACC MTR Temp Sensor4"))
    (check= :gpu (collect-macos-classify-temp "GPU MTR Temp Sensor1"))
    (check= :batt (collect-macos-classify-temp "gas gauge battery"))
    (check= :ssd (collect-macos-classify-temp "NAND CH0 temp")))

  (deftest collect-macos-nan-temperatures-are-not-plausible ()
    ;; regression: NaN passed `v <= 0 or v > 150` and reached @intFromFloat
    (check (not (collect-macos-mac-plausible-temp +nan+)))
    (check (not (collect-macos-mac-plausible-temp +inf+)))
    (check (not (collect-macos-mac-plausible-temp 0d0)))
    (check (collect-macos-mac-plausible-temp 45.5d0))
    ;; and a NaN that still got through is not stored
    (let ((smp (make-series-sample)))
      (series-sample-reset smp 1 0)
      (series-sample-set-f smp 0 1 +nan+)
      (check= +missing+ (series-sample-get smp 0))))

  (deftest collect-macos-smc-plausible ()
    (check (collect-macos-smc-plausible #\T 45d0))
    (check (not (collect-macos-smc-plausible #\T 5d0)))
    (check (not (collect-macos-smc-plausible #\T +nan+)))
    (check (collect-macos-smc-plausible #\P 12.5d0))
    (check (not (collect-macos-smc-plausible #\P 100d0)))  ; a round limit
    (check (collect-macos-smc-plausible #\P 100.5d0))
    (check (not (collect-macos-smc-plausible #\P 0d0)))
    (check (collect-macos-smc-plausible #\V 12.4d0))
    (check (not (collect-macos-smc-plausible #\V 61d0)))
    (check (collect-macos-smc-plausible #\I 4d0))
    (check (not (collect-macos-smc-plausible #\I 41d0))))

  (deftest collect-macos-channels-and-energy ()
    (check (collect-macos-want-channel "CPU Energy"))
    (check (collect-macos-want-channel "GPU0"))
    (check (collect-macos-want-channel "ANE0"))
    (check (collect-macos-want-channel "DRAM0"))
    (check (not (collect-macos-want-channel "DRAM0 DTL")))
    (check (not (collect-macos-want-channel "EACC_CPU0")))
    (check= 1.5d0 (collect-macos-energy-j 1500d0 "mJ"))
    (check= 2d0 (collect-macos-energy-j 2d6 "uJ"))
    (check= 3d0 (collect-macos-energy-j 3d9 "nJ"))
    (check= 1d0 (collect-macos-energy-j 1d3 "")))

  (deftest collect-macos-buf-compare ()
    (let ((b (make-octets 16)))
      (replace b (bstr->octets "GPU SRAM"))
      (check (collect-macos-buf= b 8 "GPU SRAM"))
      (check (not (collect-macos-buf= b 3 "GPU SRAM")))
      (check (collect-macos-buf-starts b 8 "GPU"))
      (check (collect-macos-buf-contains b 8 "SRAM"))
      (check (not (collect-macos-buf-contains b 8 "DTL")))
      (check (not (collect-macos-buf-contains b 0 "D")))))

  (deftest collect-macos-rt-iter ()
    ;; a synthetic NET_RT_IFLIST2 buffer: a short non-IFINFO2 message, an
    ;; RTM_IFINFO2 (0x12) of 160 bytes, then a truncated message
    (let ((b (make-octets 300)))
      (setf (aref b 0) 8 (aref b 3) #x0e)
      (let ((o 8))
        (setf (aref b o) 160 (aref b (+ o 3)) #x12 (aref b (+ o 8)) 1 (aref b (+ o 12)) 7)
        (dotimes (i 8)
          (setf (aref b (+ o 32 64 i)) (ldb (byte 8 (* 8 i)) 123456789012)
                (aref b (+ o 32 72 i)) (ldb (byte 8 (* 8 i)) 42))))
      (setf (aref b 168) 200)           ; longer than what is left: stop
      (let ((it (make-collect-macos-rt-iter :buf b :len 300)))
        (multiple-value-bind (ok index flags ib ob) (collect-macos-rt-iter-next it)
          (check ok) (check= 7 index) (check= 1 flags) (check= 123456789012 ib) (check= 42 ob))
        (check (null (collect-macos-rt-iter-next it))))))

  (deftest collect-macos-sample ()
    ;; one real collector: init, two samples, info and the sensor list
    (let* ((reg (make-series-registry))
           (m (collect-macos-mac-init reg))
           (s (make-series-sample)))
      (unwind-protect
           (progn
             (dotimes (i 2)
               (series-sample-reset s (series-registry-count reg) 0)
               (collect-macos-mac-sample m s)
               (sys-sleep-ms 50))
             (flet ((v (name) (series-sample-get s (series-registry-find reg name))))
               (check (/= +missing+ (v "cpu")))
               (check (<= 0 (v "cpu") 1000))
               (check (> (v "mem.total") 0))
               (check (> (v "mem.used") 0))
               (check (/= +missing+ (v "load1"))))
             (let ((b (make-codec-buf)))
               (collect-macos-mac-info m b)
               (check (starts-with (octets->bstr (codec-buf-items b)) "os=macos\n")))
             (check (series-registry-find reg "c.0")))
        (collect-macos-mac-deinit m)))))
