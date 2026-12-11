;;;; Tests for parse.lisp (ports of zig/src/parse.zig's tests).

(in-package :vitals)

(defparameter *parse-stat-fixture*
  "cpu  1000 50 300 8000 100 10 20 0 0 0
cpu0 500 25 150 4000 50 5 10 0 0 0
cpu1 500 25 150 4000 50 5 10 0 0 0
intr 12345 1 2 3
ctxt 999
btime 1700000000
processes 4242
procs_running 3
procs_blocked 1
")

(defun test-parse-approx (a b) (< (abs (- a b)) 1d-9))

(deftest parse-stat-and-cpu-split ()
  (let* ((cores (let ((v (make-array 4))) (dotimes (i 4 v) (setf (svref v i) (parse-make-cpu-ticks)))))
         (st (parse-parse-stat *parse-stat-fixture* cores)))
    (check= 2 (parse-stat-ncores st))
    (check= 1000 (aref (parse-stat-total st) 0))
    (check= 4242 (parse-stat-forks st))
    (check= 3 (parse-stat-procs-running st))
    (check= 1 (parse-stat-procs-blocked st))
    (check= 4000 (aref (svref cores 1) 3))
    (let ((later (copy-seq (parse-stat-total st))))
      (incf (aref later 0) 60) (incf (aref later 2) 20)
      (incf (aref later 3) 100) (incf (aref later 4) 20)
      (let ((s (parse-cpu-split (parse-stat-total st) later)))
        (check (test-parse-approx 40d0 (parse-cpu-split-busy s)))
        (check (test-parse-approx 30d0 (parse-cpu-split-usr s)))
        (check (test-parse-approx 10d0 (parse-cpu-split-iow s)))
        (check= (parse-cpu-split-busy s) (parse-cpu-busy (parse-stat-total st) later)))
      (check (null (parse-cpu-split (parse-stat-total st) (parse-stat-total st))))
      (check (null (parse-cpu-busy (parse-stat-total st) (parse-stat-total st)))))
    ;; octets with an END (the collector's reused buffer) parse the same
    (let* ((o (make-octets 4096))
           (b (bstr->octets *parse-stat-fixture*)))
      (replace o b)
      (fill o 55 :start (length b))     ; junk past END must be ignored
      (let ((st2 (parse-parse-stat o cores (length b))))
        (check= 4242 (parse-stat-forks st2))
        (check= 2 (parse-stat-ncores st2))))))

(deftest parse-meminfo ()
  (let ((m (parse-parse-meminfo "MemTotal:       65000000 kB
MemFree:         1000000 kB
MemAvailable:   30000000 kB
Buffers:          100000 kB
Cached:         20000000 kB
SwapCached:            0 kB
SReclaimable:     500000 kB
SwapTotal:       8000000 kB
SwapFree:        7000000 kB
SUnreclaim:       300000 kB
KernelStack:       20000 kB
PageTables:        60000 kB
Percpu:            10000 kB
")))
    (check= 390000 (parse-mem-info-wired m))
    (check= 65000000 (parse-mem-info-total m))
    (check= 30000000 (parse-mem-info-available m))
    (check= 500000 (parse-mem-info-sreclaimable m))
    (check= 7000000 (parse-mem-info-swap-free m))))

(deftest parse-pressure-vmstat-arcstats-mmstat-load ()
  (let ((p (parse-parse-pressure "some avg10=1.50 avg60=0.80 avg300=0.10 total=123456
full avg10=0.00 avg60=0.00 avg300=0.00 total=789
")))
    (check= 123456 (parse-pressure-some-us p))
    (check= 789 (parse-pressure-full-us p))
    (check (test-parse-approx 1.5d0 (parse-pressure-some-avg10 p))))
  (check (null (parse-pressure-full-us (parse-parse-pressure "some avg10=0.00 avg60=0.00 avg300=0.00 total=5
"))))
  (check= 20 (parse-vm-stat-pswpout (parse-parse-vmstat "nr_free_pages 1
pswpin 10
pswpout 20
pgmajfault 30
")))
  (let ((a (parse-parse-arcstats "13 1 0x01 123 33456 1234 5678
name                            type data
hits                            4    1000
misses                          4    10
size                            4    2147483648
")))
    (check= 2147483648 (parse-arc-size a))
    (check= 10 (parse-arc-misses a)))
  (check= 4096 (parse-parse-mm-stat "4096 1024 2048 0 2048 0 0 0 0
"))
  (check (test-parse-approx 2.5d0 (parse-parse-load1 "2.50 1.00 0.50 2/300 1234
")))
  (check (test-parse-approx 0.5d0 (nth-value 2 (parse-parse-load "2.50 1.00 0.50 2/300 1234
"))))
  (check= 1700000000 (parse-parse-btime "cpu 1 2 3
btime 1700000000
processes 5
"))
  (check (test-parse-approx 3000d0 (parse-parse-cpuinfo-mhz "processor	: 0
cpu MHz		: 2000.000
processor	: 1
cpu MHz		: 4000.000
")))
  (check= 7 (parse-core-label "Core 7
"))
  (check (null (parse-core-label "Package id 0
"))))

(deftest parse-diskstats-and-netdev ()
  (let ((d (parse-diskstats " 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0
   8       0 sda 1 2 3
   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0
")))
    (let ((a (parse-disk-iter-next d)))
      (check= "nvme0n1" (parse-disk-name a))
      (check= 2048 (parse-disk-rd-sectors a))
      (check= 4096 (parse-disk-wr-sectors a))
      (check= 700 (parse-disk-io-ms a)))
    (check= "sdb" (parse-disk-name (parse-disk-iter-next d)))
    (check (null (parse-disk-iter-next d))))
  (let ((n (parse-netdev "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0
  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0
")))
    (check= "lo" (parse-net-name (parse-net-iter-next n)))
    (let ((e (parse-net-iter-next n)))
      (check= "eth0" (parse-net-name e))
      (check= 5000 (parse-net-rx e))
      (check= 7000 (parse-net-tx e)))
    (check (null (parse-net-iter-next n)))))

(deftest parse-cgroup-files ()
  (check= 1500 (parse-cpu-stat-usage-us (parse-parse-cpu-stat "usage_usec 1500
user_usec 1000
system_usec 500
nr_periods 0
")))
  (multiple-value-bind (r w) (parse-parse-io-stat "259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0
8:0 rbytes=1 wbytes=2
")
    (check= 101 r)
    (check= 202 w))
  (check= "/user.slice/x.scope" (parse-cgroup-v2-path "0::/user.slice/x.scope
")))

(deftest parse-sig-and-gpu-metrics ()
  (check= 1200d0 (parse-sig 1234d0 2))
  (check= 7d0 (parse-sig 7.2d0 2))
  (check= 0d0 (parse-sig -1d0 2))
  ;; exact powers of ten (log10, not log/log)
  (check= 1000d0 (parse-sig 1000d0 2))
  (check= 1000d0 (parse-sig 1004d0 2))
  (let ((b (make-octets 80)))
    (setf (aref b 2) 2)
    (flet ((put (o v) (setf (aref b o) (ldb (byte 8 0) v) (aref b (1+ o)) (ldb (byte 8 8) v))))
      (put 40 15) (put 42 6000) (put 44 4000) (put 46 #xFFFF))
    (let ((s (parse-parse-gpu-metrics-v2 b)))
      (check (test-parse-approx 6d0 (parse-apu-split-cpu s)))
      (check (null (parse-apu-split-gfx s)))
      (check= 15d0 (parse-apu-split-socket s)))))

(deftest parse-saturating-sums ()
  (multiple-value-bind (r w) (parse-parse-io-stat "8:0 rbytes=18446744073709551615 wbytes=1
8:16 rbytes=5 wbytes=2
")
    (check= +max-u64+ r)
    (check= 3 w))
  (let ((m (make-parse-mem-info)))
    (setf (parse-mem-info-sunreclaim m) +max-u64+ (parse-mem-info-percpu m) 10)
    (check= +max-u64+ (parse-mem-info-wired m))))

(deftest parse-wrap-delta ()
  (check= 5 (parse-wrap-delta 15 10 100))
  (check= 15 (parse-wrap-delta 5 90 100))
  (check= 0 (parse-wrap-delta 5 90 0))
  ;; previous reading above the stated maximum: unknown, not a panic
  (check= 0 (parse-wrap-delta 5 500 100)))

(deftest parse-numbers-like-zig ()
  (check= 42 (parse-parse-u64 "42"))
  (check= 42 (parse-parse-u64 "+42"))
  (check= 12 (parse-parse-u64 "1_2"))
  (check (null (parse-parse-u64 "")))
  (check (null (parse-parse-u64 "-1")))
  (check (null (parse-parse-u64 "18446744073709551616")))
  (check= +max-u64+ (parse-parse-u64 "18446744073709551615"))
  (check= -42500 (parse-parse-i64 " -42500
"))
  (check (null (parse-parse-i64 "4 2")))
  (let ((b (bstr->octets "x 1.25 1e3 3.")))
    (check= 1.25d0 (parse-f64-bytes b 2 6))
    (check= 1000d0 (parse-f64-bytes b 7 10))
    (check= 3d0 (parse-f64-bytes b 11 13))))

(deftest parse-read-cpu-topo-reads-both-files ()
  (let* ((base (string-right-trim "/" (or (sys-getenv "TMPDIR") "/tmp")))
         (root (zfmt "{s}/vitals-test-topo-{d}" base (sb-posix:getpid)))
         (dir (bstr-concat root "/cpu0/topology")))
    (sys-mkdirp dir)
    (unwind-protect
         (progn
           (sys-write-atomic dir "core_id" "3
")
           (sys-write-atomic dir "physical_package_id" "1
")
           (let ((tp (parse-read-cpu-topo root 0)))
             (check= 3 (parse-topo-core tp))
             (check= 1 (parse-topo-pkg tp)))
           (check (null (parse-read-cpu-topo root 1))))
      (sys-unlink (bstr-concat dir "/core_id"))
      (sys-unlink (bstr-concat dir "/physical_package_id"))
      (dolist (d (list dir (bstr-concat root "/cpu0") root))
        (ignore-errors (sb-posix:rmdir d))))))
