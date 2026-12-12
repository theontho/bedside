;;;; series, config and proto tests (zig/src/{series,config,proto}.zig tests).

(in-package :vitals)

(deftest series-registry-and-units ()
  (let* ((r (make-series-registry))
         (a (series-registry-add r "cpu" 10))
         (b (series-registry-add-fmt r 1 "c.{d}" 3)))
    (check= a (series-registry-add r "cpu" 10))
    (check (/= a b))
    (check= "c.3" (series-series-name (series-registry-get r b)))
    (check= 2 (series-registry-generation r)))
  (check= :pct (series-unit-of "c.3"))
  (check= :watts (series-unit-of "p.pkg"))
  (check= :watts (series-unit-of "batt.w"))
  (check= :rpm (series-unit-of "fan.0"))
  (check= :celsius (series-unit-of "t.board"))
  (check= :kibps (series-unit-of "n.eth0.rx"))
  (check= :mib (series-unit-of "n.eth0.rxtot"))
  (check= :mhz (series-unit-of "cpu.mhz"))
  (check= :celsius (series-unit-of "t.c.3"))
  (check= :mib (series-unit-of "g0.mem"))
  (check= :watts (series-unit-of "g0.pw")))

(deftest sample-set-f-rounds-and-clamps ()
  (let ((s (make-series-sample)))
    (series-sample-reset s 3 100)
    (series-sample-set-f s 0 10 2.25d0)
    (series-sample-set-f s 1 1 1d300)
    (series-sample-set-f s 2 1 +nan+)
    (check= 23 (series-sample-get s 0))
    (check= 2000000000 (series-sample-get s 1))
    (check= +missing+ (series-sample-get s 2))
    (check= +missing+ (series-sample-get s 7))))

(deftest config-parse ()
  (let ((cfg (make-config-config)))
    (config-apply cfg "# vitals config
price_per_kwh = 0.55   # USD
baseline_watts = 25
style = \"btop\"
mem_graphs = \"split\"
[retention]
raw = \"14d\"
1m = 365
[cache]
ttl = \"10m\"
[api]
listen = [\"100.64.0.1:7777\", \"127.0.0.1:7778\"]
[hosts]
gpu-box = \"100.64.0.1:7777\"
nas = \"nas.example:7777\"
[plug]
type = \"shelly\"
url = \"http://192.0.2.10\"
")
    (check= 0.55d0 (config-config-price-per-kwh cfg))
    (check= 25d0 (config-config-baseline-watts cfg))
    (check= "split" (config-config-mem-graphs cfg))
    (check= 600 (config-config-cache-ttl cfg))
    (check= (* 14 86400) (store-tier-retention (store-tiers-raw (config-config-tiers cfg))))
    (check= (* 365 86400) (store-tier-retention (store-tiers-m1 (config-config-tiers cfg))))
    (check= '("100.64.0.1:7777" "127.0.0.1:7778") (config-config-listen cfg))
    (check= "nas" (config-host-name (second (config-config-hosts cfg))))
    (check= "shelly" (config-plug-kind (config-config-plug cfg)))))

(deftest config-numbers-out-of-range-saturate ()
  (let ((cfg (make-config-config)))
    (config-apply cfg "interval = 1e30
fsync_seconds = nan
[retention]
raw = 999999999y
1m = -106751991167300
[plug]
channel = -3
interval = inf
")
    (check= 3600 (config-config-interval cfg))
    (check= 1 (config-config-fsync-seconds cfg))
    (check= 0 (config-plug-channel (config-config-plug cfg)))
    (check= +max-u32+ (config-plug-interval (config-config-plug cfg)))
    (check= 0 (store-tier-retention (store-tiers-m1 (config-config-tiers cfg))))
    (check-zig-error "BadConfig" (config-apply cfg (format nil "[retention]~%raw = 999999999999999999")))
    (config-apply cfg (format nil "interval = 2.5~%fsync_seconds = 1e10"))
    (check= 2 (config-config-interval cfg))
    (check= +max-u32+ (config-config-fsync-seconds cfg))))

(deftest proto-result-frame-round-trip ()
  (let ((res (store-new-result '("cpu" "mem.used") 1000 1060 10 "raw"))
        (b (make-codec-buf)))
    (setf (store-series-result-scale (svref (store-result-series res) 0)) 10)
    (store-agg-add-raw (svref (store-series-result-aggs (svref (store-result-series res) 0)) 0) 55)
    (store-agg-add-raw (svref (store-series-result-aggs (svref (store-result-series res) 0)) 0) 65)
    (proto-encode-result b res)
    (let* ((items (codec-buf-items b))
           (n (codec-reader-int (make-codec-reader items) 4)))
      (check= (+ n 4) (length items))
      (check= (char-code #\R) (aref items 4))
      (let* ((f (proto-decode-result items 5))
             (cpu (proto-rframe-find f "cpu")))
        (check= 6 (proto-rframe-nb f))
        (check= "raw" (proto-rframe-tier f))
        (check= 10 (proto-rseries-scale cpu))
        (check= 2 (proto-bucket-n cpu 0))
        (check= 60 (proto-bucket-avg cpu 0))
        (check= +proto-none+ (proto-bucket-avg cpu 1))))))

(deftest proto-result-saturates-extreme-averages ()
  (let ((res (store-new-result '("x") 0 60 60 "1m"))
        (b (make-codec-buf)))
    (let ((a (svref (store-series-result-aggs (svref (store-result-series res) 0)) 0)))
      (store-agg-add-rollup a +max-i64+ +max-i64+ +max-i64+ +max-i64+)
      (store-agg-add-rollup a +max-i64+ +max-i64+ +max-i64+ +max-i64+))
    (proto-encode-result b res)
    (let ((f (proto-decode-result (codec-buf-items b) 5)))
      (check= +max-i32+ (proto-bucket-avg (svref (proto-rframe-series f) 0) 0))
      (check= +max-i32+ (proto-bucket-n (svref (proto-rframe-series f) 0) 0)))))

(deftest proto-send-to-closed-peer-marks-broken ()
  (sys-ignore-sigpipe)
  (let ((fds (net-socketpair)))
    (check fds)
    (sys-close (second fds))
    (let ((cn (make-proto-conn (first fds)))
          (frame (format nil "~C~C~C~Ci" (code-char 1) (code-char 0) (code-char 0) (code-char 0))))
      (check (handler-case
                 (progn
                   #+win32
                   ;; Loopback TCP buffers the first small send before the closed peer sends RST.
                   (dotimes (i 10 nil)
                     (proto-conn-send cn frame)
                     (sys-sleep-ms 10))
                   #-win32
                   (progn (proto-conn-send cn frame) nil))
               (zig-error () t)))
      (check (proto-conn-broken cn))
      (proto-conn-deinit cn))))

(deftest proto-check-query-limits ()
  (check-zig-error "BadRange" (proto-check-query +min-i64+ 0 1 '("x")))
  (check-zig-error "BadRange" (proto-check-query 0 1000000 1 '("x")))
  (check-zig-error "TooLarge" (proto-check-query 0 200000 1 (loop repeat 10 collect "x")))
  (check= nil (proto-check-query 0 3600 1 '("cpu"))))
