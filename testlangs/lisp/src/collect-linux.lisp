;;;; collect-linux.lisp: Linux sampler (port of zig/src/collect_linux.zig).
;;;;
;;;; /proc and /sys through file descriptors kept open and re-read with
;;;; pread, NVML through dlopen, RAPL through the vitals-rapl helper. No
;;;; process is spawned per sample. The per-sample path reads into one
;;;; reused octet buffer and parses it in place (parse.lisp); per-device
;;;; state lives in structs and typed arrays.
;;;;
;;;; This file also builds on macOS: collect-macos uses its exported helpers
;;;; (sval, agentKind, cleanCpuName), and nothing Linux-only runs at load.

(in-package :vitals)

(defconstant +collect-linux-max-cores+ 256)
(defconstant +collect-linux-max-items+ 32)
(defconstant +collect-linux-rescan-ns+ (* 60 1000000000))
(defconstant +collect-linux-slow-ns+ (* 30 1000000000))
(defconstant +collect-linux-user-hz+ 100)
;;; CPU frequency and per-core temperatures change slowly and some of their
;;; reads cost an IPI per CPU, so they are read every 5 s and held.
(defconstant +collect-linux-medium-ns+ (* 5 1000000000))
(defconstant +collect-linux-max-coretemps+ 128)

;;; Name: NAME_MAX. Any directory entry fits, so a stored name always
;;; compares equal to the name it came from (a cut name never matched
;;; again, and the entry was added anew on every rescan).
(declaim (inline collect-linux-name-fits))
(defun collect-linux-name-fits (s) (<= (length s) 255))
(defun collect-linux-name-set (s)
  (coerce (sys-utf8-prefix s 255) 'simple-string))

(defstruct collect-linux-disk-state
  (name "" :type simple-string)
  (r 0 :type fixnum) (w 0 :type fixnum) (u 0 :type fixnum)
  (has-prev nil)
  (prev (make-array 3 :element-type '(unsigned-byte 64) :initial-element 0)
   :type (simple-array (unsigned-byte 64) (3)))
  (seen nil))

(defstruct collect-linux-net-state
  (name "" :type simple-string)
  (kind "" :type simple-string)
  (rx 0 :type fixnum) (tx 0 :type fixnum) (rxt 0 :type fixnum) (txt 0 :type fixnum)
  (has-prev nil)
  (prev-rx 0 :type u64) (prev-tx 0 :type u64)
  (seen nil))

(defstruct collect-linux-temp-state
  (name "" :type simple-string)
  (fd -1 :type fixnum)
  (id 0 :type fixnum)
  (last nil))

(defstruct collect-linux-amd-state
  (dev "" :type simple-string)
  (apu nil)
  (busy -1 :type fixnum) (vram -1 :type fixnum) (gtt -1 :type fixnum)
  (power -1 :type fixnum) (metrics -1 :type fixnum)
  (vram-total 0 :type u64) (gtt-total 0 :type u64)
  ;; u vram vramt gtt gttt pw cpu soc gfx t
  (ids (make-array 10 :initial-element 0) :type simple-vector)
  (temp -1 :type fixnum))

;;; Latest whole-machine readings for the job tracker.
(defstruct collect-linux-shared
  (dt-s 0d0 :type double-float)
  (busy-us 0d0 :type double-float) ; all-CPU busy time during the last interval
  (pkg-w nil)
  (gpu-w (make-array +nvml-max-devs+ :initial-element nil) :type simple-vector))

;;; ------------------------------------------------------------ RAPL

(defparameter *collect-linux-rapl-zone-e*
  #("/sys/class/powercap/intel-rapl:0/energy_uj" "/sys/class/powercap/intel-rapl:0:0/energy_uj"))
(defparameter *collect-linux-rapl-zone-m*
  #("/sys/class/powercap/intel-rapl:0/max_energy_range_uj" "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj"))
(defparameter *collect-linux-z-request* (bstr->octets "z\n"))

(defstruct collect-linux-rapl
  (mode :none :type (member :none :direct :helper))
  (fds (make-array 2 :initial-element -1) :type simple-vector)
  (max (make-array 2 :initial-element 0) :type simple-vector)
  (pid -1 :type fixnum)
  (to -1 :type fixnum)
  (from -1 :type fixnum)
  (proc nil)                            ; the sb-ext process of the helper
  (legacy nil)
  (prev (make-array 2 :initial-element nil) :type simple-vector)
  (prev-ns 0 :type u64)
  (problem "" :type string)
  (line (make-octets 128) :type octets)
  (pollbuf (make-octets 8) :type octets)
  (rbuf (make-octets 32) :type octets))

(defun collect-linux-rapl-init (r)
  (unless (sys-exists (svref *collect-linux-rapl-zone-e* 0))
    (setf (collect-linux-rapl-problem r) "no RAPL powercap zone")
    (return-from collect-linux-rapl-init nil))
  (dotimes (i 2)
    (let ((s (sys-read-small (svref *collect-linux-rapl-zone-m* i) 32)))
      (when s (setf (svref (collect-linux-rapl-max r) i) (or (parse-parse-u64 s) 0)))))
  (let ((fd (zcatch (sys-open-read (svref *collect-linux-rapl-zone-e* 0)) nil)))
    (when fd
      (if (zcatch (sys-pread-all fd (make-octets 32)) nil)
          (progn
            (setf (svref (collect-linux-rapl-fds r) 0) fd
                  (svref (collect-linux-rapl-fds r) 1)
                  (or (zcatch (sys-open-read (svref *collect-linux-rapl-zone-e* 1)) nil) -1)
                  (collect-linux-rapl-mode r) :direct)
            (return-from collect-linux-rapl-init nil))
          (sys-close fd))))
  (collect-linux-rapl-spawn-helper r))

(defun collect-linux-rapl-spawn-helper (r)
  (let ((paths '()))
    (let ((exe (fs-readlink "/proc/self/exe" 1023)))
      (when exe
        (let ((slash (position #\/ exe :from-end t)))
          (when slash
            (push (parse-z (zfmt "{s}/vitals-rapl" (subseq exe 0 slash)) 1024) paths)))))
    (setf paths (append (nreverse paths) (list "/usr/local/bin/vitals-rapl")))
    (dolist (p paths)
      (when (and p (handler-case (progn (sb-posix:access p sb-posix:x-ok) t)
                     (sb-posix:syscall-error () nil)))
        (when (collect-linux-rapl-try-helper r p) (return-from collect-linux-rapl-spawn-helper nil))))
    (setf (collect-linux-rapl-problem r)
          "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)")))

(defun collect-linux-rapl-try-helper (r path)
  "Start the helper at PATH with stdin/stdout on pipes, stderr on
/dev/null and an empty environment (run-program: SBCL may have threads, so
no bare fork)."
  (let ((p (ignore-errors
            (sb-ext:run-program path '() :input :stream :output :stream :error nil
                                         :wait nil :environment '() :search nil))))
    (unless (and p (sb-ext:process-input p) (sb-ext:process-output p))
      (when p (ignore-errors (sb-ext:process-close p)))
      (return-from collect-linux-rapl-try-helper nil))
    (setf (collect-linux-rapl-proc r) p
          (collect-linux-rapl-pid r) (sb-ext:process-pid p)
          (collect-linux-rapl-to r) (sb-sys:fd-stream-fd (sb-ext:process-input p))
          (collect-linux-rapl-from r) (sb-sys:fd-stream-fd (sb-ext:process-output p)))
    #-win32
    (dolist (fd (list (collect-linux-rapl-to r) (collect-linux-rapl-from r)))
      (ignore-errors (sb-posix:fcntl fd sb-posix:f-setfd 1)))
    (multiple-value-bind (s e) (collect-linux-rapl-read-line r)
      (unless (and s (parse-u64-bytes (collect-linux-rapl-line r) s e))
        (collect-linux-rapl-stop-helper r)
        (return-from collect-linux-rapl-try-helper nil)))
    ;; probe the extended request; a legacy helper answers with one number
    (multiple-value-bind (s e) (collect-linux-rapl-request r)
      (unless s
        (collect-linux-rapl-stop-helper r)
        (return-from collect-linux-rapl-try-helper nil))
      (let ((buf (collect-linux-rapl-line r)) (pos s) (count 0) (ts 0) (te 0))
        (loop (parse-next-field (ts te) (buf pos e) (return)) (incf count))
        (setf (collect-linux-rapl-legacy r) (< count 4))))
    (setf (collect-linux-rapl-mode r) :helper)
    t))

(defun collect-linux-rapl-read-line (r)
  "A line from the helper (500 ms per read): (values start end) of the
line trimmed of \" \\r\" in the rapl line buffer, or nil."
  (let ((buf (collect-linux-rapl-line r)) (pb (collect-linux-rapl-pollbuf r))
        (fd (collect-linux-rapl-from r)) (n 0))
    (declare (type octets buf pb) (type fixnum n))
    (loop while (< n (length buf))
          do (fill pb 0)
             (setf (aref pb 0) (ldb (byte 8 0) fd) (aref pb 1) (ldb (byte 8 8) fd)
                   (aref pb 2) (ldb (byte 8 16) fd) (aref pb 3) (ldb (byte 8 24) fd)
                   (aref pb 4) (ldb (byte 8 0) +pollin+))
             #-win32
             (when (<= (with-octets-sap (p pb) (%poll p 1 500)) 0) (return-from collect-linux-rapl-read-line nil))
             (let ((k (zcatch (sys-read fd buf n) -1)))
               (when (<= k 0) (return-from collect-linux-rapl-read-line nil))
               (let ((from n))
                 (incf n k)
                 (let ((nl (position 10 buf :start from :end n)))
                   (when nl
                     (return-from collect-linux-rapl-read-line
                       (parse-trim-bounds buf 0 nl (coerce '(#\Space #\Return) 'simple-string))))))))
    nil))

(defun collect-linux-rapl-request (r)
  (unless (zcatch (progn (sys-write-all (collect-linux-rapl-to r) *collect-linux-z-request*) t) nil)
    (return-from collect-linux-rapl-request nil))
  (collect-linux-rapl-read-line r))

(defun collect-linux-rapl-stop-helper (r)
  (let ((p (collect-linux-rapl-proc r)))
    (when p
      ;; close through the streams, so no finalizer closes a reused fd later
      (ignore-errors (close (sb-ext:process-input p)))
      (ignore-errors (close (sb-ext:process-output p))))
    (setf (collect-linux-rapl-to r) -1 (collect-linux-rapl-from r) -1)
    (when (> (collect-linux-rapl-pid r) 0)
      #-win32 (ignore-errors (sb-posix:kill (collect-linux-rapl-pid r) sb-posix:sigterm))
      (when p (ignore-errors (sb-ext:process-wait p)) (ignore-errors (sb-ext:process-close p))))
    (setf (collect-linux-rapl-proc r) nil (collect-linux-rapl-pid r) -1 (collect-linux-rapl-mode r) :none)))

(defun collect-linux-rapl-deinit (r)
  (when (eq (collect-linux-rapl-mode r) :helper) (collect-linux-rapl-stop-helper r))
  (loop for fd across (collect-linux-rapl-fds r) when (>= fd 0) do (sys-close fd)))

(defun collect-linux-rapl-read (r)
  "Current (pkg, core) energy counters in microjoules: (values pkg core)."
  (ecase (collect-linux-rapl-mode r)
    (:none (values nil nil))
    (:direct
     (let ((out (list nil nil)) (buf (collect-linux-rapl-rbuf r)))
       (dotimes (i 2)
         (let ((fd (svref (collect-linux-rapl-fds r) i)))
           (when (>= fd 0)
             (let ((n (zcatch (sys-pread-all fd buf) nil)))
               (when n
                 (multiple-value-bind (s e) (parse-trim-bounds buf 0 n (coerce '(#\Space #\Newline) 'simple-string))
                   (setf (nth i out) (parse-u64-bytes buf s e))))))))
       (values (first out) (second out))))
    (:helper
     (multiple-value-bind (s e) (collect-linux-rapl-request r)
       (if (null s)
           (progn (collect-linux-rapl-stop-helper r)
                  (setf (collect-linux-rapl-problem r) "vitals-rapl helper stopped answering")
                  (values nil nil))
           (collect-linux-rapl-parse-helper-reply (collect-linux-rapl-line r) (collect-linux-rapl-legacy r)
                                                  (collect-linux-rapl-max r) s e))))))

(defun collect-linux-rapl-parse-helper-reply (resp legacy max &optional (start 0) end)
  "\"<pkg_uj> <core_uj> <pkg_max> <core_max>\" (\"-\" if absent; a legacy
helper sends only pkg): (values pkg core), MAX (a 2-vector) filled where
still 0. Each token is read in place, so a missing core max never takes
the package's."
  (let* ((buf (parse-octets resp)) (end (or end (length buf))) (pos start) (s 0) (e 0))
    (flet ((next ()
             (setf s (parse-skip-ws buf pos end))
             (if (>= s end)
                 nil
                 (progn (setf e (parse-tok-end buf s end) pos e)
                        (parse-u64-bytes buf s e)))))
      (let ((pkg (next)))
        (when legacy (return-from collect-linux-rapl-parse-helper-reply (values pkg nil)))
        (let ((core (next)))
          (dotimes (i 2)
            (let ((v (next)))
              (when (zerop (svref max i)) (setf (svref max i) (or v 0)))))
          (values pkg core))))))

(defun collect-linux-rapl-watts (r now-ns)
  "Watts for (pkg, core) since the previous call: (values pkg core)."
  (multiple-value-bind (e0 e1) (collect-linux-rapl-read r)
    (let ((out (list nil nil))
          (dt (/ (f64 (u64-% now-ns (collect-linux-rapl-prev-ns r))) 1d9)))
      (loop for i from 0 for cur in (list e0 e1)
            do (let ((p (svref (collect-linux-rapl-prev r) i)))
                 (when (and cur p (> dt 0.05d0))
                   (let ((d (parse-wrap-delta cur p (svref (collect-linux-rapl-max r) i))))
                     (setf (nth i out) (/ (/ (f64 d) 1d6) dt)))))
               (setf (svref (collect-linux-rapl-prev r) i) cur))
      (setf (collect-linux-rapl-prev-ns r) now-ns)
      (values (first out) (second out)))))

;;; ------------------------------------------------------------ Linux

(defstruct (collect-linux-linux (:constructor %make-collect-linux-linux))
  reg
  (buf (make-octets (* 256 1024)) :type octets)
  (sbuf (make-octets 64) :type octets)  ; readNum/readSigned's 64 bytes
  (mbuf (make-octets 512) :type octets) ; gpu_metrics
  (cores-prev (collect-linux-make-cores) :type simple-vector)
  (cores-cur (collect-linux-make-cores) :type simple-vector)
  (stat (make-parse-stat) :type parse-stat)
  (ncores 0 :type fixnum)
  (have-total-prev nil)
  (total-prev (parse-make-cpu-ticks) :type parse-cpu-ticks)
  (forks-prev nil)
  (prev-ns 0 :type u64)
  (fd-stat -1 :type fixnum) (fd-load -1 :type fixnum) (fd-mem -1 :type fixnum)
  (fd-vm -1 :type fixnum) (fd-disk -1 :type fixnum) (fd-net -1 :type fixnum)
  (fd-psi (make-array 3 :initial-element -1) :type simple-vector)
  (psi (make-parse-pressure) :type parse-pressure)
  (psi-prev (make-array 6 :initial-element nil) :type simple-vector) ; [k*2+j]
  (meminfo (make-parse-mem-info) :type parse-mem-info)
  (vm-cur (make-parse-vm-stat) :type parse-vm-stat)
  (vm-prev nil)
  (fd-arc -1 :type fixnum)
  (arc-cur (make-parse-arc) :type parse-arc)
  (arc-prev nil)
  (zram (make-array 8 :initial-element -1) :type simple-vector)
  (nzram 0 :type fixnum)
  (disks (make-array +collect-linux-max-items+ :initial-element nil) :type simple-vector)
  (ndisks 0 :type fixnum)
  (disk-iter (parse-diskstats (make-octets 0)))
  (nets (make-array +collect-linux-max-items+ :initial-element nil) :type simple-vector)
  (nnets 0 :type fixnum)
  (net-iter (parse-netdev (make-octets 0)))
  (temps (make-array +collect-linux-max-items+ :initial-element nil) :type simple-vector)
  (ntemps 0 :type fixnum)
  (amd (make-array 4 :initial-element nil) :type simple-vector)
  (namd 0 :type fixnum)
  (nv nil)
  (nv-ids (make-array +nvml-max-devs+ :initial-element nil) :type simple-vector)
  (nv-slow (let ((v (make-array +nvml-max-devs+)))
             (dotimes (i +nvml-max-devs+ v) (setf (svref v i) (vector nil nil nil))))
   :type simple-vector)
  (last-slow-dev 0 :type u64)
  (nv-paged 0)
  (rapl (make-collect-linux-rapl) :type collect-linux-rapl)
  (last-scan 0 :type u64)
  (last-slow 0 :type u64)
  (fs (make-fs-fs))
  (cpu-name "" :type simple-string)
  (boot-time nil)
  ;; CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
  (freq-fds (make-array +collect-linux-max-cores+ :initial-element -1) :type simple-vector)
  (nfreq 0 :type fixnum)
  (fd-cpuinfo -1 :type fixnum)
  (mhz-last nil)
  (last-medium 0 :type u64)
  ;; Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N)
  (ct-fds (make-array +collect-linux-max-coretemps+ :initial-element -1) :type simple-vector)
  (nct 0 :type fixnum)
  (ct-last (make-array +collect-linux-max-coretemps+ :initial-element nil) :type simple-vector)
  (ct-of-cpu (make-array +collect-linux-max-cores+ :element-type 'fixnum :initial-element -1)
   :type (simple-array fixnum (*)))
  (ct-ids (make-array +collect-linux-max-cores+ :initial-element 0) :type simple-vector)
  (ct-scanned nil)
  (shared (make-collect-linux-shared) :type collect-linux-shared)
  ;; every hwmon reading: the sensors panel (on demand), t.board and fan.N
  (hw (sensors-hwmon-init))
  (board-id nil)
  (fan-ids (make-array 16 :initial-element 0) :type simple-vector)
  (fan-items (make-array 16 :initial-element 0) :type simple-vector)
  (nfans 0 :type fixnum)
  (batt-id nil)
  ;; fixed ids (Zig's `id` struct)
  (id (make-hash-table :test 'eq) :type hash-table)
  (psi-ids (make-array 6 :initial-element 0) :type simple-vector)
  (ag-ids (make-array 3 :initial-element 0) :type simple-vector)
  (core-ids (make-array +collect-linux-max-cores+ :initial-element 0) :type simple-vector))

(defun collect-linux-make-cores ()
  (let ((v (make-array +collect-linux-max-cores+)))
    (dotimes (i +collect-linux-max-cores+ v) (setf (svref v i) (parse-make-cpu-ticks)))))

(declaim (inline collect-linux-id))
(defun collect-linux-id (l key)
  (gethash key (collect-linux-linux-id l)))
(defun (setf collect-linux-id) (v l key)
  (setf (gethash key (collect-linux-linux-id l)) v))

(defun collect-linux-open (path)
  (or (zcatch (sys-open-read path) nil) -1))

(defun collect-linux-linux-init (reg)
  (let ((l (%make-collect-linux-linux :reg reg)))
    (setf (collect-linux-linux-fd-stat l) (collect-linux-open "/proc/stat")
          (collect-linux-linux-fd-load l) (collect-linux-open "/proc/loadavg")
          (collect-linux-linux-fd-mem l) (collect-linux-open "/proc/meminfo")
          (collect-linux-linux-fd-vm l) (collect-linux-open "/proc/vmstat")
          (collect-linux-linux-fd-disk l) (collect-linux-open "/proc/diskstats")
          (collect-linux-linux-fd-net l) (collect-linux-open "/proc/net/dev")
          (svref (collect-linux-linux-fd-psi l) 0) (collect-linux-open "/proc/pressure/cpu")
          (svref (collect-linux-linux-fd-psi l) 1) (collect-linux-open "/proc/pressure/memory")
          (svref (collect-linux-linux-fd-psi l) 2) (collect-linux-open "/proc/pressure/io")
          (collect-linux-linux-fd-arc l) (collect-linux-open "/proc/spl/kstat/zfs/arcstats"))
    (collect-linux-linux-register-fixed l)
    (collect-linux-linux-read-cpu-name l)
    (collect-linux-linux-open-freq l)
    (setf (collect-linux-linux-nv l) (nvml-nvml-load))
    (let ((nv (collect-linux-linux-nv l)))
      (when nv
        (nvml-nvml-read nv 0 t)
        (setf (collect-linux-linux-nv-paged l) (nvml-nvml-page-out-init-memory))
        (dotimes (i (nvml-nvml-n nv))
          (let ((ids (make-array 12 :initial-element 0)))
            (loop for n in '("u" "mu" "mem" "memt" "pw" "pl" "t" "sm" "mclk" "thr" "fan" "ps")
                  for sc in '(1 1 1 1 10 1 1 1 1 1 1 1)
                  for k from 0
                  do (setf (svref ids k) (series-registry-add-fmt reg sc "g{d}.{s}" i n)))
            (setf (svref (collect-linux-linux-nv-ids l) i) ids)))))
    (collect-linux-rapl-init (collect-linux-linux-rapl l))
    (unless (eq (collect-linux-rapl-mode (collect-linux-linux-rapl l)) :none)
      (setf (collect-linux-id l :pkg) (series-registry-add reg "p.pkg" 10)
            (collect-linux-id l :core) (series-registry-add reg "p.core" 10)))
    (collect-linux-linux-rescan l)
    (setf (collect-linux-linux-last-scan l) (sys-mono-ns))
    l))

(defun collect-linux-linux-deinit (l)
  (collect-linux-rapl-deinit (collect-linux-linux-rapl l))
  (sensors-hwmon-deinit (collect-linux-linux-hw l))
  nil)

(defun collect-linux-linux-register-fixed (l)
  (let ((r (collect-linux-linux-reg l)))
    (loop for (key name scale) in '((:cpu "cpu" 10) (:usr "cpu.usr" 1) (:sys "cpu.sys" 1)
                                    (:iow "cpu.iow" 1) (:nice "cpu.nice" 1) (:load1 "load1" 100)
                                    (:load5 "load5" 100) (:load15 "load15" 100) (:run "procs.run" 1)
                                    (:blk "procs.blk" 1) (:forks "forks" 1))
          do (setf (collect-linux-id l key) (series-registry-add r name scale)))
    (loop for n in '("psi.cpu" "psi.cpu.f" "psi.mem" "psi.mem.f" "psi.io" "psi.io.f")
          for i from 0
          do (setf (svref (collect-linux-linux-psi-ids l) i) (series-registry-add r n 1)))
    (loop for (key name) in '((:mtotal "mem.total") (:mavail "mem.avail") (:mused "mem.used")
                              (:mcache "mem.cache") (:mfree "mem.free") (:mwired "mem.wired")
                              (:mapp "mem.app") (:swused "swap.used") (:swtotal "swap.total")
                              (:swin "swap.in") (:swout "swap.out") (:majflt "majflt") (:procs "procs"))
          do (setf (collect-linux-id l key) (series-registry-add r name 1)))
    (setf (svref (collect-linux-linux-ag-ids l) 0) (series-registry-add r "ag.claude" 1)
          (svref (collect-linux-linux-ag-ids l) 1) (series-registry-add r "ag.codex" 1)
          (svref (collect-linux-linux-ag-ids l) 2) (series-registry-add r "ag.node" 1))
    (when (>= (collect-linux-linux-fd-arc l) 0)
      (setf (collect-linux-id l :arc) (series-registry-add r "arc.size" 1)
            (collect-linux-id l :archit) (series-registry-add r "arc.hit" 1)))))

(defun collect-linux-linux-open-freq (l)
  (loop for i from 0 below +collect-linux-max-cores+
        do (let ((fd (zcatch (sys-open-read (zfmt "/sys/devices/system/cpu/cpu{d}/cpufreq/scaling_cur_freq" i)) nil)))
             (unless fd (return))
             (setf (svref (collect-linux-linux-freq-fds l) i) fd)
             (incf (collect-linux-linux-nfreq l))))
  (when (zerop (collect-linux-linux-nfreq l))
    (setf (collect-linux-linux-fd-cpuinfo l) (collect-linux-open "/proc/cpuinfo"))
    (when (< (collect-linux-linux-fd-cpuinfo l) 0) (return-from collect-linux-linux-open-freq nil)))
  (setf (collect-linux-id l :mhz) (series-registry-add (collect-linux-linux-reg l) "cpu.mhz" 1)))

(defun collect-linux-linux-read-mhz (l)
  (if (> (collect-linux-linux-nfreq l) 0)
      (let ((sum 0d0) (n 0))
        (dotimes (i (collect-linux-linux-nfreq l))
          (let ((v (collect-linux-read-num l (svref (collect-linux-linux-freq-fds l) i))))
            (when v (setf sum (+ sum (f64 v))) (incf n))))
        (if (> n 0) (/ (/ sum (f64 n)) 1000d0) nil))
      (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-cpuinfo l))))
        (and n (parse-parse-cpuinfo-mhz (collect-linux-linux-buf l) n)))))

(defun collect-linux-linux-scan-core-temps (l hw)
  "Map coretemp \"Core K\" inputs of package P to the logical CPUs whose
topology says (package P, core K). AMD k10temp has no per-core value."
  (let ((pkg 0))
    ;; package index from the device name "coretemp.P"
    (let* ((p (or (parse-z (zfmt "/sys/class/hwmon/{s}/device" hw) 256)
                  (return-from collect-linux-linux-scan-core-temps nil)))
           (target (fs-readlink p 128)))
      (when target
        (let* ((base (subseq target (1+ (or (position #\/ target :from-end t) -1))))
               (dot (position #\. base :from-end t)))
          (when dot (setf pkg (zcatch (zparse-int (subseq base (1+ dot)) :u32) 0))))))
    (loop for k from 1 below 256
          do (block one
               (let* ((lp (or (parse-z (zfmt "/sys/class/hwmon/{s}/temp{d}_label" hw k) 256) (return)))
                      (label (sys-read-small lp 32)))
                 (unless label
                   (when (> k 2) (return))
                   (return-from one))
                 (let ((core (or (parse-core-label label) (return-from one))))
                   (when (= (collect-linux-linux-nct l) +collect-linux-max-coretemps+)
                     (return-from collect-linux-linux-scan-core-temps nil))
                   (let* ((ip (or (parse-z (zfmt "/sys/class/hwmon/{s}/temp{d}_input" hw k) 256) (return-from one)))
                          (fd (or (zcatch (sys-open-read ip) nil) (return-from one)))
                          (slot (collect-linux-linux-nct l)))
                     (setf (svref (collect-linux-linux-ct-fds l) slot) fd)
                     (incf (collect-linux-linux-nct l))
                     (loop for cpu from 0 below +collect-linux-max-cores+
                           do (let ((topo (parse-read-cpu-topo "/sys/devices/system/cpu" cpu)))
                                (unless topo (return))
                                (when (and (= (parse-topo-core topo) core) (= (parse-topo-pkg topo) pkg))
                                  (setf (aref (collect-linux-linux-ct-of-cpu l) cpu) slot)
                                  (setf (svref (collect-linux-linux-ct-ids l) cpu)
                                        (series-registry-add-fmt (collect-linux-linux-reg l) 1 "t.c.{d}" cpu))))))))))))

(defun collect-linux-linux-read-cpu-name (l)
  (let ((fd (zcatch (sys-open-read "/proc/stat") nil)))
    (when fd
      ;; btime comes after the per-CPU and intr lines: read it whole
      (unwind-protect
           (let ((n (collect-linux-linux-read-fd l fd)))
             (when n (setf (collect-linux-linux-boot-time l) (parse-parse-btime (collect-linux-linux-buf l) n))))
        (sys-close fd))))
  (let ((fd (zcatch (sys-open-read "/proc/cpuinfo") nil)))
    (unless fd (return-from collect-linux-linux-read-cpu-name nil))
    (unwind-protect
         (let* ((head (make-octets 16384))
                (n (zcatch (sys-pread-all fd head) nil)))
           (unless n (return-from collect-linux-linux-read-cpu-name nil))
           (dolist (line (split-scalar (octets->bstr head 0 n) #\Newline))
             (when (starts-with line "model name")
               (let ((colon (position #\: line)))
                 (when colon
                   (setf (collect-linux-linux-cpu-name l)
                         (collect-linux-name-set (collect-linux-clean-cpu-name (trim (subseq line (1+ colon)) '(#\Space)) 48)))
                   (return-from collect-linux-linux-read-cpu-name nil)))))
           (setf (collect-linux-linux-cpu-name l) "CPU"))
      (sys-close fd))))

;;; ------------------------------------------------------------ discovery

(defun collect-linux-linux-rescan (l)
  (collect-linux-linux-scan-disks l)
  (collect-linux-linux-scan-nets l)
  (collect-linux-linux-scan-temps l)
  (setf (collect-linux-linux-ct-scanned l) t) ; coretemp inputs are fixed; map them once
  (collect-linux-linux-scan-zram l)
  (collect-linux-linux-scan-amd l)
  (collect-linux-linux-scan-sensors l))

(defun collect-linux-linux-scan-sensors (l)
  "Board temperatures and chassis fans become series (t.board, fan.N); a
battery gives batt.w. The rest of hwmon is read only for the panel."
  (let ((hw (collect-linux-linux-hw l)) (reg (collect-linux-linux-reg l)))
    (sensors-hwmon-scan hw)
    (setf (sensors-hwmon-scan-ns hw) (sys-mono-ns))
    (setf (collect-linux-linux-nfans l) 0)
    (loop for it across (sensors-hwmon-items hw)
          for i from 0
          do (when (and (sensors-item-board it) (null (collect-linux-linux-board-id l)))
               (setf (collect-linux-linux-board-id l) (zcatch (series-registry-add reg "t.board" 1) nil)))
             (when (and (eq (sensors-item-kind it) :fan) (string= (sensors-item-group it) "fans")
                        (< (collect-linux-linux-nfans l) 16))
               (let ((id (zcatch (series-registry-add-fmt reg 1 "fan.{d}" (collect-linux-linux-nfans l)) nil)))
                 (when id
                   (setf (svref (collect-linux-linux-fan-ids l) (collect-linux-linux-nfans l)) id
                         (svref (collect-linux-linux-fan-items l) (collect-linux-linux-nfans l)) i)
                   (incf (collect-linux-linux-nfans l))))))
    (when (and (null (collect-linux-linux-batt-id l)) (sensors-linux-battery))
      (setf (collect-linux-linux-batt-id l) (zcatch (series-registry-add reg "batt.w" 10) nil)))))

(defun collect-linux-linux-sensor-list (l out s)
  "Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`)."
  (let ((hw (collect-linux-linux-hw l)) (reg (collect-linux-linux-reg l)))
    (sensors-hwmon-refresh-all hw (sys-mono-ns))
    (sensors-hwmon-write hw out)
    (unless (eq (collect-linux-rapl-mode (collect-linux-linux-rapl l)) :none)
      (sensors-write-row out "cpu" "CPU package" "W" (collect-linux-sval reg s (collect-linux-id l :pkg)) nil)
      (sensors-write-row out "cpu" "CPU cores" "W" (collect-linux-sval reg s (collect-linux-id l :core)) nil))
    (let ((nv (collect-linux-linux-nv l)))
      (when nv
        (dotimes (i (nvml-nvml-n nv))
          (let ((ids (svref (collect-linux-linux-nv-ids l) i))
                (name (nvml-nvml-dev-name nv i)))
            (sensors-write-row out "gpu" (zfmt "{s} temperature" name) "C" (collect-linux-sval reg s (svref ids 6)) nil)
            (sensors-write-row out "gpu" (zfmt "{s} fan" name) "%" (collect-linux-sval reg s (svref ids 10)) 100d0)
            (sensors-write-row out "gpu" (zfmt "{s} power" name) "W" (collect-linux-sval reg s (svref ids 4))
                               (collect-linux-sval reg s (svref ids 5)))))))
    (dotimes (k (collect-linux-linux-namd l))
      (let ((a (svref (collect-linux-linux-amd l) k)))
        (when (collect-linux-amd-state-apu a)
          (let ((ids (collect-linux-amd-state-ids a)))
            (sensors-write-row out "power" "APU package" "W" (collect-linux-sval reg s (svref ids 5)) nil)
            (sensors-write-row out "power" "APU CPU" "W" (collect-linux-sval reg s (svref ids 6)) nil)
            (sensors-write-row out "power" "APU SoC" "W" (collect-linux-sval reg s (svref ids 7)) nil)
            (sensors-write-row out "power" "APU GFX" "W" (collect-linux-sval reg s (svref ids 8)) nil)))))
    (let ((b (sensors-linux-battery)))
      (when b (sensors-battery-write b out)))
    nil))

(defparameter *collect-linux-disk-skip* '("loop" "ram" "zram" "dm-" "md" "sr" "fd" "nbd"))

(defun collect-linux-linux-scan-disks (l)
  (multiple-value-bind (names ok) (sys-dir-names "/sys/block")
    (unless ok (return-from collect-linux-linux-scan-disks nil))
    (dotimes (i (collect-linux-linux-ndisks l))
      (setf (collect-linux-disk-state-seen (svref (collect-linux-linux-disks l) i)) nil))
    (dolist (name names)
      (block one
        (when (or (some (lambda (p) (starts-with name p)) *collect-linux-disk-skip*)
                  (not (collect-linux-name-fits name)))
          (return-from one))
        (let ((dev (or (parse-z (zfmt "/sys/block/{s}/device" name) 256) (return-from one))))
          (unless (sys-exists dev) (return-from one))
          (let ((d (collect-linux-linux-find-disk l name)))
            (unless d
              (when (= (collect-linux-linux-ndisks l) +collect-linux-max-items+) (return-from one))
              (let ((reg (collect-linux-linux-reg l)))
                (setf d (make-collect-linux-disk-state
                         :name (collect-linux-name-set name)
                         :r (series-registry-add-fmt reg 1 "d.{s}.r" name)
                         :w (series-registry-add-fmt reg 1 "d.{s}.w" name)
                         :u (series-registry-add-fmt reg 1 "d.{s}.u" name))))
              (setf (svref (collect-linux-linux-disks l) (collect-linux-linux-ndisks l)) d)
              (incf (collect-linux-linux-ndisks l)))
            (setf (collect-linux-disk-state-seen d) t)))))))

(defun collect-linux-linux-find-disk (l name)
  (loop for i below (collect-linux-linux-ndisks l)
        for d = (svref (collect-linux-linux-disks l) i)
        when (string= (collect-linux-disk-state-name d) name) return d))

(defun collect-linux-linux-scan-nets (l)
  (multiple-value-bind (names ok) (sys-dir-names "/sys/class/net")
    (unless ok (return-from collect-linux-linux-scan-nets nil))
    (dotimes (i (collect-linux-linux-nnets l))
      (setf (collect-linux-net-state-seen (svref (collect-linux-linux-nets l) i)) nil))
    (dolist (name names)
      (block one
        (unless (collect-linux-name-fits name) (return-from one))
        (let ((kind ""))
          (flet ((path (fmt-suffix)
                   (or (parse-z (bstr-concat "/sys/class/net/" name fmt-suffix) 256) (return-from one))))
            (cond ((starts-with name "tailscale") (setf kind "tailscale"))
                  ((starts-with name "wg") (setf kind "vpn"))
                  ((sys-exists (path "/device"))
                   (let ((wireless (or (sys-exists (path "/wireless")) (sys-exists (path "/phy80211")))))
                     (setf kind (if wireless "wifi" "ether"))))
                  (t (return-from one))))
          (let ((n (collect-linux-linux-find-net l name)))
            (unless n
              (when (= (collect-linux-linux-nnets l) +collect-linux-max-items+) (return-from one))
              (let ((reg (collect-linux-linux-reg l)))
                (setf n (make-collect-linux-net-state
                         :name (collect-linux-name-set name) :kind (collect-linux-name-set kind)
                         :rx (series-registry-add-fmt reg 1 "n.{s}.rx" name)
                         :tx (series-registry-add-fmt reg 1 "n.{s}.tx" name)
                         :rxt (series-registry-add-fmt reg 1 "n.{s}.rxtot" name)
                         :txt (series-registry-add-fmt reg 1 "n.{s}.txtot" name))))
              (setf (svref (collect-linux-linux-nets l) (collect-linux-linux-nnets l)) n)
              (incf (collect-linux-linux-nnets l)))
            (setf (collect-linux-net-state-seen n) t)))))))

(defun collect-linux-linux-find-net (l name)
  (loop for i below (collect-linux-linux-nnets l)
        for n = (svref (collect-linux-linux-nets l) i)
        when (string= (collect-linux-net-state-name n) name) return n))

(defun collect-linux-linux-add-temp (l name path)
  (unless (collect-linux-name-fits name) (return-from collect-linux-linux-add-temp nil))
  (dotimes (i (collect-linux-linux-ntemps l))
    (when (string= (collect-linux-temp-state-name (svref (collect-linux-linux-temps l) i)) name)
      (return-from collect-linux-linux-add-temp nil)))
  (when (= (collect-linux-linux-ntemps l) +collect-linux-max-items+) (return-from collect-linux-linux-add-temp nil))
  (let ((fd (or (zcatch (sys-open-read path) nil) (return-from collect-linux-linux-add-temp nil))))
    (let ((tt (make-collect-linux-temp-state :fd fd :name (collect-linux-name-set name))))
      (setf (collect-linux-temp-state-id tt) (series-registry-add-fmt (collect-linux-linux-reg l) 1 "t.{s}" name))
      (setf (svref (collect-linux-linux-temps l) (collect-linux-linux-ntemps l)) tt)
      (incf (collect-linux-linux-ntemps l)))))

(defun collect-linux-linux-scan-temps (l)
  (multiple-value-bind (hws ok) (sys-dir-names "/sys/class/hwmon")
    (unless ok (return-from collect-linux-linux-scan-temps nil))
    (let ((nvme-n 0))
      (dolist (hw hws)
        (block one
          (let* ((np (or (parse-z (zfmt "/sys/class/hwmon/{s}/name" hw) 256) (return-from one)))
                 (name (or (sys-read-small np 64) (return-from one))))
            (flet ((input () (or (parse-z (zfmt "/sys/class/hwmon/{s}/temp1_input" hw) 256) (return-from one))))
              (cond
                ((or (string= name "k10temp") (string= name "zenpower"))
                 (collect-linux-linux-add-temp l "cpu" (input)))
                ((string= name "coretemp")
                 (collect-linux-linux-add-temp l "cpu" (input))
                 (unless (collect-linux-linux-ct-scanned l) (collect-linux-linux-scan-core-temps l hw)))
                ((string= name "nvme")
                 (let* ((link (or (parse-z (zfmt "/sys/class/hwmon/{s}/device" hw) 256) (return-from one)))
                        (target (fs-readlink link 256))
                        (dev-name (if target (subseq target (1+ (or (position #\/ target :from-end t) -1))) ""))
                        (key (if (starts-with dev-name "nvme") dev-name (zfmt "nvme{d}" nvme-n))))
                   (when (> (length key) 32) (return-from one))
                   (incf nvme-n)
                   (collect-linux-linux-add-temp l key (input))))
                ((string= name "drivetemp")
                 (let ((bdir (zfmt "/sys/class/hwmon/{s}/device/block" hw)))
                   (when (> (length bdir) 256) (return-from one))
                   (let ((disk (first (sys-dir-names bdir))))
                     (unless disk (return-from one))
                     (when (> (length disk) 48) (return-from one))
                     (collect-linux-linux-add-temp l disk (input))))))))))))
  nil)

(defun collect-linux-linux-scan-zram (l)
  (when (> (collect-linux-linux-nzram l) 0) (return-from collect-linux-linux-scan-zram nil))
  (multiple-value-bind (names ok) (sys-dir-names "/sys/block")
    (unless ok (return-from collect-linux-linux-scan-zram nil))
    (dolist (name names)
      (block one
        (when (or (not (starts-with name "zram")) (= (collect-linux-linux-nzram l) 8)) (return-from one))
        (let* ((p (or (parse-z (zfmt "/sys/block/{s}/mm_stat" name) 256) (return-from one)))
               (fd (or (zcatch (sys-open-read p) nil) (return-from one))))
          (setf (svref (collect-linux-linux-zram l) (collect-linux-linux-nzram l)) fd)
          (incf (collect-linux-linux-nzram l)))))
    (when (> (collect-linux-linux-nzram l) 0)
      (setf (collect-linux-id l :zorig) (series-registry-add (collect-linux-linux-reg l) "zram.orig" 1)
            (collect-linux-id l :zmem) (series-registry-add (collect-linux-linux-reg l) "zram.mem" 1)))))

(defun collect-linux-linux-scan-amd (l)
  (when (> (collect-linux-linux-namd l) 0) (return-from collect-linux-linux-scan-amd nil))
  (multiple-value-bind (cards ok) (sys-dir-names "/sys/class/drm")
    (unless ok (return-from collect-linux-linux-scan-amd nil))
    (dolist (card cards)
      (block one
        (when (or (not (starts-with card "card")) (position #\- card)) (return-from one))
        (when (= (collect-linux-linux-namd l) 4) (return))
        (let* ((vp (or (parse-z (zfmt "/sys/class/drm/{s}/device/vendor" card) 256) (return-from one)))
               (vendor (or (sys-read-small vp 64) (return-from one))))
          (unless (string= vendor "0x1002") (return-from one))
          (let ((a (make-collect-linux-amd-state))
                (dev (zfmt "/sys/class/drm/{s}/device" card)))
            (when (> (length dev) 128) (return-from one))
            (setf (collect-linux-amd-state-dev a) (collect-linux-name-set dev))
            (flet ((p (suffix) (or (parse-z (bstr-concat dev suffix) 256) (return-from one))))
              (setf (collect-linux-amd-state-busy a) (collect-linux-open (p "/gpu_busy_percent"))
                    (collect-linux-amd-state-vram a) (collect-linux-open (p "/mem_info_vram_used"))
                    (collect-linux-amd-state-gtt a) (collect-linux-open (p "/mem_info_gtt_used"))
                    (collect-linux-amd-state-metrics a) (collect-linux-open (p "/gpu_metrics")))
              (let ((s (sys-read-small (p "/mem_info_vram_total") 64)))
                (when s (setf (collect-linux-amd-state-vram-total a) (or (parse-parse-u64 s) 0))))
              (let ((s (sys-read-small (p "/mem_info_gtt_total") 64)))
                (when s (setf (collect-linux-amd-state-gtt-total a) (or (parse-parse-u64 s) 0)))))
            (setf (collect-linux-amd-state-apu a) (<= (collect-linux-amd-state-vram-total a) (ash 2 30)))
            ;; hwmon power + temp
            (let ((hdir (bstr-concat dev "/hwmon")))
              (when (> (length hdir) 160) (return-from one))
              (multiple-value-bind (hs hok) (sys-dir-names hdir)
                (when (and hok hs)
                  (let ((h (first hs)))
                    (flet ((p (file) (or (parse-z (zfmt "{s}/{s}/{s}" hdir h file) 256) (return-from one))))
                      (setf (collect-linux-amd-state-power a)
                            (or (zcatch (sys-open-read (p "power1_average")) nil)
                                (collect-linux-open (p "power1_input"))))
                      (setf (collect-linux-amd-state-temp a) (collect-linux-open (p "temp1_input"))))))))
            (let ((i (collect-linux-linux-namd l)) (reg (collect-linux-linux-reg l))
                  (ids (collect-linux-amd-state-ids a)))
              (loop for n in '("u" "vram" "vramt" "gtt" "gttt" "pw" "" "" "" "t")
                    for k from 0
                    unless (zerop (length n))
                      do (setf (svref ids k) (series-registry-add-fmt reg (if (= k 5) 10 1) "a{d}.{s}" i n)))
              (when (collect-linux-amd-state-apu a)
                (setf (svref ids 5) (series-registry-add reg "p.apu" 10)
                      (svref ids 6) (series-registry-add reg "p.apu.cpu" 10)
                      (svref ids 7) (series-registry-add reg "p.apu.soc" 10)
                      (svref ids 8) (series-registry-add reg "p.apu.gfx" 10)))
              (setf (svref (collect-linux-linux-amd l) i) a)
              (incf (collect-linux-linux-namd l)))))))))

;;; ------------------------------------------------------------ sampling

(defun collect-linux-linux-read-fd (l fd)
  "Read a whole /proc or /sys file into the collector's buffer: the byte
count, or nil. The buffer grows (up to 64 MiB) rather than cutting a long
file such as /proc/stat on many cores."
  (declare (type fixnum fd))
  (when (< fd 0) (return-from collect-linux-linux-read-fd nil))
  (loop
    (let* ((buf (collect-linux-linux-buf l))
           (n (zcatch (sys-pread-all fd buf) nil)))
      (unless n (return nil))
      (when (or (< n (length buf)) (>= (length buf) (ash 64 20))) (return n))
      (setf (collect-linux-linux-buf l) (make-octets (* 2 (length buf)))))))

(defun collect-linux-read-num (l fd)
  "readNum: a sysfs number trimmed of \" \\n\", or nil."
  (declare (type fixnum fd))
  (when (< fd 0) (return-from collect-linux-read-num nil))
  (let* ((b (collect-linux-linux-sbuf l))
         (n (zcatch (sys-pread-all fd b) nil)))
    (and n (multiple-value-bind (s e) (parse-trim-bounds b 0 n (coerce '(#\Space #\Newline) 'simple-string))
             (parse-u64-bytes b s e)))))

(defun collect-linux-read-signed (l fd)
  (declare (type fixnum fd))
  (when (< fd 0) (return-from collect-linux-read-signed nil))
  (let* ((b (collect-linux-linux-sbuf l))
         (n (zcatch (sys-pread-all fd b) nil)))
    (and n (parse-i64-bytes b 0 n))))

(defvar *collect-linux-linux-profile* nil)
(defvar *collect-linux-linux-prof-ns* (make-array 12 :initial-element 0))

(defmacro collect-linux-mark (slot pt)
  `(when *collect-linux-linux-profile*
     (let ((tm (sys-mono-ns)))
       (incf (svref *collect-linux-linux-prof-ns* ,slot) (- tm ,pt))
       (setf ,pt tm))))

(declaim (inline collect-linux-to-i64 collect-linux-milli))
(defun collect-linux-to-i64 (v) (min v +max-i64+))
(defun collect-linux-milli (v)
  "Millidegrees to degrees: @divFloor(v +| 500, 1000)."
  (values (floor (i64+sat v 500) 1000)))

(defun collect-linux-linux-sample (l s)
  (declare (optimize (speed 1) (safety 1)))
  (let* ((now-ns (sys-mono-ns))
         (pt now-ns)
         (reg (collect-linux-linux-reg l))
         (buf nil))
    (when (>= (- now-ns (collect-linux-linux-last-scan l)) +collect-linux-rescan-ns+)
      (zcatch (collect-linux-linux-rescan l))
      (setf (collect-linux-linux-last-scan l) now-ns))
    (let* ((have-prev (/= (collect-linux-linux-prev-ns l) 0))
           (dt (if have-prev (/ (f64 (- now-ns (collect-linux-linux-prev-ns l))) 1d9) 0d0))
           (sh (collect-linux-linux-shared l)))
      (declare (type double-float dt))
      (setf (collect-linux-shared-dt-s sh) dt)
      ;; a failed /proc/stat read must not leave the last busy figure to be
      ;; counted again in job energy
      (setf (collect-linux-shared-busy-us sh) 0d0)

      ;; CPU
      (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-stat l))))
        (when n
          (setf buf (collect-linux-linux-buf l))
          (let* ((st (parse-parse-stat buf (collect-linux-linux-cores-cur l) n (collect-linux-linux-stat l)))
                 (ncores (parse-stat-ncores st))
                 (total (parse-stat-total st)))
            (when (/= ncores (collect-linux-linux-ncores l))
              (loop for i from (collect-linux-linux-ncores l) below ncores
                    do (setf (svref (collect-linux-linux-core-ids l) i) (series-registry-add-fmt reg 1 "c.{d}" i))))
            (when (collect-linux-linux-have-total-prev l)
              (let* ((p (collect-linux-linux-total-prev l))
                     (sp (parse-cpu-split p total)))
                (when sp
                  (series-sample-set-f s (collect-linux-id l :cpu) 10 (parse-cpu-split-busy sp))
                  (series-sample-set-f s (collect-linux-id l :usr) 1 (parse-cpu-split-usr sp))
                  (series-sample-set-f s (collect-linux-id l :sys) 1 (parse-cpu-split-sys sp))
                  (series-sample-set-f s (collect-linux-id l :iow) 1 (parse-cpu-split-iow sp))
                  (series-sample-set-f s (collect-linux-id l :nice) 1 (parse-cpu-split-nice sp))
                  (let ((busy-ticks 0d0))
                    (dotimes (k 8)
                      (unless (or (= k 3) (= k 4))
                        (setf busy-ticks (+ busy-ticks (f64 (sat- (aref total k) (aref p k)))))))
                    (setf (collect-linux-shared-busy-us sh)
                          (* busy-ticks (/ 1d6 (f64 +collect-linux-user-hz+))))))))
            (when (= ncores (collect-linux-linux-ncores l))
              (let ((prev (collect-linux-linux-cores-prev l)) (cur (collect-linux-linux-cores-cur l))
                    (ids (collect-linux-linux-core-ids l)))
                (dotimes (i ncores)
                  (let ((b (parse-cpu-busy (svref prev i) (svref cur i))))
                    (when b (series-sample-set-f s (svref ids i) 1 b))))))
            (replace (collect-linux-linux-total-prev l) total)
            (setf (collect-linux-linux-have-total-prev l) t)
            (setf (collect-linux-linux-ncores l) ncores)
            (rotatef (collect-linux-linux-cores-prev l) (collect-linux-linux-cores-cur l))
            (series-sample-set s (collect-linux-id l :run) (collect-linux-to-i64 (parse-stat-procs-running st)))
            (series-sample-set s (collect-linux-id l :blk) (collect-linux-to-i64 (parse-stat-procs-blocked st)))
            (let ((fp (collect-linux-linux-forks-prev l)))
              (when (and fp (> dt 0))
                (series-sample-set-f s (collect-linux-id l :forks) 1
                                     (parse-sig (/ (f64 (sat- (parse-stat-forks st) fp)) dt) 2))))
            (setf (collect-linux-linux-forks-prev l) (parse-stat-forks st)))))
      (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-load l))))
        (when n
          (multiple-value-bind (l1 l5 l15) (parse-parse-load (collect-linux-linux-buf l) n)
            (when l1
              (series-sample-set-f s (collect-linux-id l :load1) 100 l1)
              (series-sample-set-f s (collect-linux-id l :load5) 100 l5)
              (series-sample-set-f s (collect-linux-id l :load15) 100 l15)))))
      (collect-linux-mark 5 pt)

      ;; PSI: % of the interval stalled (exact, from the total= counters)
      (dotimes (k 3)
        (let ((n (collect-linux-linux-read-fd l (svref (collect-linux-linux-fd-psi l) k))))
          (when n
            (let* ((p (parse-parse-pressure (collect-linux-linux-buf l) n (collect-linux-linux-psi l)))
                   (prev (collect-linux-linux-psi-prev l)))
              (loop for j from 0 below 2
                    for v in (list (parse-pressure-some-us p) (parse-pressure-full-us p))
                    do (let ((pv (svref prev (+ (* k 2) j))))
                         (when (and v pv (> dt 0))
                           (series-sample-set-f s (svref (collect-linux-linux-psi-ids l) (+ (* k 2) j)) 1
                                                (zmin 100d0 (/ (f64 (sat- v pv)) (* dt 1d4))))))
                       (setf (svref prev (+ (* k 2) j)) v))))))

      (collect-linux-mark 6 pt)
      ;; memory
      (let ((meminfo nil))
        (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-mem l))))
          (when n
            (let ((m (parse-parse-meminfo (collect-linux-linux-buf l) n (collect-linux-linux-meminfo l))))
              (setf meminfo m)
              (flet ((mib (kb) (values (floor (sat+u64 kb 512) 1024))))
                (series-sample-set s (collect-linux-id l :mtotal) (mib (parse-mem-info-total m)))
                (series-sample-set s (collect-linux-id l :mavail) (mib (parse-mem-info-available m)))
                (series-sample-set s (collect-linux-id l :mused) (mib (sat- (parse-mem-info-total m) (parse-mem-info-available m))))
                (series-sample-set s (collect-linux-id l :mcache)
                                   (mib (sat+u64 (sat+u64 (parse-mem-info-buffers m) (parse-mem-info-cached m))
                                                 (parse-mem-info-sreclaimable m))))
                (series-sample-set s (collect-linux-id l :swtotal) (mib (parse-mem-info-swap-total m)))
                (series-sample-set s (collect-linux-id l :swused) (mib (sat- (parse-mem-info-swap-total m) (parse-mem-info-swap-free m))))
                (series-sample-set s (collect-linux-id l :mfree) (mib (parse-mem-info-free m)))
                (series-sample-set s (collect-linux-id l :mwired) (mib (parse-mem-info-wired m)))))))
        (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-vm l))))
          (when n
            (let ((v (parse-parse-vmstat (collect-linux-linux-buf l) n (collect-linux-linux-vm-cur l)))
                  (p (collect-linux-linux-vm-prev l)))
              (when (and p (> dt 0))
                (series-sample-set-f s (collect-linux-id l :swin) 1
                                     (parse-sig (/ (f64 (sat- (parse-vm-stat-pswpin v) (parse-vm-stat-pswpin p))) dt) 2))
                (series-sample-set-f s (collect-linux-id l :swout) 1
                                     (parse-sig (/ (f64 (sat- (parse-vm-stat-pswpout v) (parse-vm-stat-pswpout p))) dt) 2))
                (series-sample-set-f s (collect-linux-id l :majflt) 1
                                     (parse-sig (/ (f64 (sat- (parse-vm-stat-pgmajfault v) (parse-vm-stat-pgmajfault p))) dt) 2)))
              ;; the parsed struct becomes prev; the old prev is parsed into next time
              (setf (collect-linux-linux-vm-cur l) (or p (make-parse-vm-stat))
                    (collect-linux-linux-vm-prev l) v))))
        (let ((zram-kb 0))
          (when (> (collect-linux-linux-nzram l) 0)
            (let ((orig 0) (used 0))
              (dotimes (k (collect-linux-linux-nzram l))
                (let ((n (collect-linux-linux-read-fd l (svref (collect-linux-linux-zram l) k))))
                  (when n
                    (multiple-value-bind (a b c) (parse-parse-mm-stat (collect-linux-linux-buf l) n)
                      (declare (ignore b))
                      (when a
                        (setf orig (sat+u64 orig a) used (sat+u64 used c)))))))
              (series-sample-set s (collect-linux-id l :zorig) (ash orig -20))
              (series-sample-set s (collect-linux-id l :zmem) (ash used -20))
              (setf zram-kb (ash used -10))))
          ;; app = used - wired - compressed (zram), as macOS splits it
          (when meminfo
            (series-sample-set s (collect-linux-id l :mapp)
                               (values (floor (sat+u64 (sat- (sat- (sat- (parse-mem-info-total meminfo)
                                                                         (parse-mem-info-available meminfo))
                                                                   (parse-mem-info-wired meminfo))
                                                             zram-kb)
                                                       512)
                                              1024))))))
      (when (>= (collect-linux-linux-fd-arc l) 0)
        (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-arc l))))
          (when n
            (let ((a (parse-parse-arcstats (collect-linux-linux-buf l) n (collect-linux-linux-arc-cur l)))
                  (p (collect-linux-linux-arc-prev l)))
              (series-sample-set s (collect-linux-id l :arc) (ash (parse-arc-size a) -20))
              (when p
                (let ((h (sat- (parse-arc-hits a) (parse-arc-hits p)))
                      (m (sat- (parse-arc-misses a) (parse-arc-misses p))))
                  (when (> (sat+u64 h m) 0)
                    (series-sample-set-f s (collect-linux-id l :archit) 1
                                         (/ (* 100d0 (f64 h)) (f64 (sat+u64 h m)))))))
              (setf (collect-linux-linux-arc-cur l) (or p (make-parse-arc))
                    (collect-linux-linux-arc-prev l) a)))))

      (collect-linux-mark 7 pt)
      ;; disks
      (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-disk l))))
        (when n
          (let ((it (parse-iter-reset (collect-linux-linux-disk-iter l) (collect-linux-linux-buf l) n))
                (b (collect-linux-linux-buf l)))
            (loop
              (multiple-value-bind (ns ne rd wr io) (parse-disk-iter-next-raw it)
                (unless ns (return))
                (let ((ds (loop for i below (collect-linux-linux-ndisks l)
                                for d = (svref (collect-linux-linux-disks l) i)
                                when (parse-bytes= b ns ne (collect-linux-disk-state-name d)) return d)))
                  (when (and ds (collect-linux-disk-state-seen ds))
                    (let ((p (collect-linux-disk-state-prev ds)))
                      (when (and (collect-linux-disk-state-has-prev ds) (> dt 0))
                        (series-sample-set-f s (collect-linux-disk-state-r ds) 1
                                             (parse-sig (/ (* (f64 (sat- rd (aref p 0))) 0.5d0) dt) 2))
                        (series-sample-set-f s (collect-linux-disk-state-w ds) 1
                                             (parse-sig (/ (* (f64 (sat- wr (aref p 1))) 0.5d0) dt) 2))
                        (series-sample-set-f s (collect-linux-disk-state-u ds) 1
                                             (zmin 100d0 (/ (/ (f64 (sat- io (aref p 2))) 10d0) dt))))
                      (setf (aref p 0) rd (aref p 1) wr (aref p 2) io
                            (collect-linux-disk-state-has-prev ds) t)))))))))
      ;; network
      (let ((n (collect-linux-linux-read-fd l (collect-linux-linux-fd-net l))))
        (when n
          (let ((it (parse-iter-reset (collect-linux-linux-net-iter l) (collect-linux-linux-buf l) n))
                (b (collect-linux-linux-buf l)))
            (loop
              (multiple-value-bind (ns ne rx tx) (parse-net-iter-next-raw it)
                (unless ns (return))
                (let ((st (loop for i below (collect-linux-linux-nnets l)
                                for d = (svref (collect-linux-linux-nets l) i)
                                when (parse-bytes= b ns ne (collect-linux-net-state-name d)) return d)))
                  (when (and st (collect-linux-net-state-seen st))
                    (when (and (collect-linux-net-state-has-prev st) (> dt 0)
                               (>= rx (collect-linux-net-state-prev-rx st)) (>= tx (collect-linux-net-state-prev-tx st)))
                      (series-sample-set-f s (collect-linux-net-state-rx st) 1
                                           (parse-sig (/ (/ (f64 (- rx (collect-linux-net-state-prev-rx st))) 1024d0) dt) 2))
                      (series-sample-set-f s (collect-linux-net-state-tx st) 1
                                           (parse-sig (/ (/ (f64 (- tx (collect-linux-net-state-prev-tx st))) 1024d0) dt) 2)))
                    (setf (collect-linux-net-state-prev-rx st) rx (collect-linux-net-state-prev-tx st) tx
                          (collect-linux-net-state-has-prev st) t)
                    (series-sample-set s (collect-linux-net-state-rxt st) (ash rx -20))
                    (series-sample-set s (collect-linux-net-state-txt st) (ash tx -20)))))))))
      (collect-linux-mark 8 pt)
      ;; temperatures (millidegrees)
      ;; Only the CPU sensor every sample: NVMe and drive sensors issue device
      ;; commands (milliseconds of blocking), so they refresh every 10 s.
      (let ((slow-tick (>= (- now-ns (collect-linux-linux-last-slow-dev l)) (* 10 1000000000))))
        (dotimes (i (collect-linux-linux-ntemps l))
          (let ((tt (svref (collect-linux-linux-temps l) i)))
            (when (or slow-tick (null (collect-linux-temp-state-last tt))
                      (string= (collect-linux-temp-state-name tt) "cpu"))
              (let ((v (collect-linux-read-signed l (collect-linux-temp-state-fd tt))))
                (when v (setf (collect-linux-temp-state-last tt) (collect-linux-milli v)))))
            (when (collect-linux-temp-state-last tt)
              (series-sample-set s (collect-linux-temp-state-id tt) (collect-linux-temp-state-last tt)))))
        (when (>= (- now-ns (collect-linux-linux-last-medium l)) +collect-linux-medium-ns+)
          (setf (collect-linux-linux-last-medium l) now-ns)
          (dotimes (k (collect-linux-linux-nct l))
            (let ((v (collect-linux-read-signed l (svref (collect-linux-linux-ct-fds l) k))))
              (setf (svref (collect-linux-linux-ct-last l) k) (and v (collect-linux-milli v)))))
          (when (or (> (collect-linux-linux-nfreq l) 0) (>= (collect-linux-linux-fd-cpuinfo l) 0))
            (setf (collect-linux-linux-mhz-last l) (collect-linux-linux-read-mhz l))))
        (when (> (collect-linux-linux-nct l) 0)
          (dotimes (cpu (min (collect-linux-linux-ncores l) +collect-linux-max-cores+))
            (let ((slot (aref (collect-linux-linux-ct-of-cpu l) cpu)))
              (when (>= slot 0)
                (let ((v (svref (collect-linux-linux-ct-last l) slot)))
                  (when v (series-sample-set s (svref (collect-linux-linux-ct-ids l) cpu) v)))))))
        (when (collect-linux-linux-mhz-last l)
          (series-sample-set-f s (collect-linux-id l :mhz) 1 (collect-linux-linux-mhz-last l)))

        (let ((hw (collect-linux-linux-hw l)))
          (when slow-tick (sensors-hwmon-refresh-stored hw now-ns))
          (let ((bid (collect-linux-linux-board-id l)))
            (when bid
              (let ((v (sensors-hwmon-board-max hw)))
                (when v (series-sample-set s bid (float->int (zround v)))))))
          (dotimes (k (collect-linux-linux-nfans l))
            (let ((v (sensors-hwmon-value-at hw (svref (collect-linux-linux-fan-items l) k))))
              (when v (series-sample-set s (svref (collect-linux-linux-fan-ids l) k) (float->int (zround v)))))))
        (let ((bid (collect-linux-linux-batt-id l)))
          (when bid
            (let ((b (sensors-linux-battery)))
              (when (and b (sensors-battery-watts b))
                (series-sample-set-f s bid 10 (sensors-battery-watts b))))))
        (collect-linux-mark 0 pt)
        ;; RAPL
        (let ((r (collect-linux-linux-rapl l)))
          (unless (eq (collect-linux-rapl-mode r) :none)
            (multiple-value-bind (w0 w1) (collect-linux-rapl-watts r now-ns)
              (when w0 (series-sample-set-f s (collect-linux-id l :pkg) 10 w0))
              (when w1 (series-sample-set-f s (collect-linux-id l :core) 10 w1))
              (setf (collect-linux-shared-pkg-w sh) w0))))

        (collect-linux-mark 1 pt)
        ;; NVIDIA
        (let ((nv (collect-linux-linux-nv l)))
          (when nv
            (dotimes (i (nvml-nvml-n nv))
              (let ((g (nvml-nvml-read nv i slow-tick))
                    (ids (svref (collect-linux-linux-nv-ids l) i))
                    (held (svref (collect-linux-linux-nv-slow l) i)))
                ;; hold the slow fields between refreshes
                (if slow-tick
                    (setf (svref held 0) (nvml-stats-limit-w g)
                          (svref held 1) (and (nvml-stats-fan g) (f64 (nvml-stats-fan g)))
                          (svref held 2) (and (nvml-stats-pstate g) (f64 (nvml-stats-pstate g))))
                    (progn
                      (setf (nvml-stats-limit-w g) (svref held 0))
                      (when (svref held 1) (setf (nvml-stats-fan g) (float->int (svref held 1))))
                      (when (svref held 2) (setf (nvml-stats-pstate g) (float->int (svref held 2))))))
                (macrolet ((put (acc k &optional (xf 'v))
                             `(let ((v (,acc g))) (when v (series-sample-set s (svref ids ,k) ,xf)))))
                  (put nvml-stats-util 0)
                  (put nvml-stats-mem-util 1)
                  (put nvml-stats-mem-used 2 (ash v -20))
                  (put nvml-stats-mem-total 3 (ash v -20))
                  (let ((pw (nvml-stats-power-w g)))
                    (when pw (series-sample-set-f s (svref ids 4) 10 pw))
                    (setf (svref (collect-linux-shared-gpu-w sh) i) pw))
                  (let ((v (nvml-stats-limit-w g))) (when v (series-sample-set-f s (svref ids 5) 1 v)))
                  (put nvml-stats-temp 6)
                  (put nvml-stats-sm-mhz 7)
                  (put nvml-stats-mem-mhz 8)
                  (put nvml-stats-reasons 9 (logand v #x7fffffff))
                  (put nvml-stats-fan 10)
                  (put nvml-stats-pstate 11))))))

        (collect-linux-mark 2 pt)
        ;; AMD
        (dotimes (k (collect-linux-linux-namd l))
          (let* ((a (svref (collect-linux-linux-amd l) k))
                 (ids (collect-linux-amd-state-ids a)))
            (let ((v (collect-linux-read-num l (collect-linux-amd-state-busy a))))
              (when v (series-sample-set s (svref ids 0) (collect-linux-to-i64 v))))
            (let ((v (collect-linux-read-num l (collect-linux-amd-state-vram a))))
              (when v (series-sample-set s (svref ids 1) (ash v -20))))
            (series-sample-set s (svref ids 2) (ash (collect-linux-amd-state-vram-total a) -20))
            (let ((v (collect-linux-read-num l (collect-linux-amd-state-gtt a))))
              (when v (series-sample-set s (svref ids 3) (ash v -20))))
            (series-sample-set s (svref ids 4) (ash (collect-linux-amd-state-gtt-total a) -20))
            (let ((v (collect-linux-read-signed l (collect-linux-amd-state-temp a))))
              (when v (series-sample-set s (svref ids 9) (collect-linux-milli v))))
            (let ((pw nil))
              (let ((v (collect-linux-read-num l (collect-linux-amd-state-power a))))
                (when v (setf pw (/ (f64 v) 1d6))))
              (when (and (collect-linux-amd-state-apu a) (>= (collect-linux-amd-state-metrics a) 0))
                (let* ((mb (collect-linux-linux-mbuf l))
                       (mn (or (zcatch (sys-pread-all (collect-linux-amd-state-metrics a) mb) nil) 0))
                       (sp (parse-parse-gpu-metrics-v2 mb mn)))
                  (when sp
                    (when (parse-apu-split-socket sp) (setf pw (parse-apu-split-socket sp)))
                    (series-sample-set-f s (svref ids 6) 10 (parse-apu-split-cpu sp))
                    (let ((gfx (parse-apu-split-gfx sp)))
                      (if gfx
                          (progn
                            (series-sample-set-f s (svref ids 8) 10 gfx)
                            (series-sample-set-f s (svref ids 7) 10 (zmax 0d0 (- (parse-apu-split-soc sp) gfx))))
                          (series-sample-set-f s (svref ids 7) 10 (parse-apu-split-soc sp)))))))
              (when pw (series-sample-set-f s (svref ids 5) 10 pw)))))

        (collect-linux-mark 3 pt)
        (when slow-tick (setf (collect-linux-linux-last-slow-dev l) now-ns)))
      (fs-fs-sample (collect-linux-linux-fs l) reg s now-ns)
      ;; sparse: process and agent counts
      (when (>= (- now-ns (collect-linux-linux-last-slow l)) +collect-linux-slow-ns+)
        (setf (collect-linux-linux-last-slow l) now-ns)
        (collect-linux-linux-scan-procs l s))
      (collect-linux-mark 4 pt)
      (setf (collect-linux-linux-prev-ns l) now-ns)))
  nil)

(defun collect-linux-linux-scan-procs (l s)
  (multiple-value-bind (names ok) (sys-dir-names "/proc")
    (unless ok (return-from collect-linux-linux-scan-procs nil))
    (let ((total 0) (ag (vector 0 0 0)))
      (dolist (name names)
        (block one
          (when (or (zerop (length name)) (not (ascii-digit-p (char name 0)))) (return-from one))
          (incf total)
          (let* ((p (or (parse-z (zfmt "/proc/{s}/comm" name) 64) (return-from one)))
                 (comm (or (sys-read-small p 32) (return-from one)))
                 (k (collect-linux-agent-kind comm)))
            (when k (incf (svref ag k))))))
      (series-sample-set s (collect-linux-id l :procs) total)
      (dotimes (k 3) (series-sample-set s (svref (collect-linux-linux-ag-ids l) k) (svref ag k))))))

(defun collect-linux-linux-info (l out)
  "Host description for clients (key=value lines; see docs/PROTOCOL.md)."
  (codec-buf-bytes out "os=linux\n")
  (fs-fs-info (collect-linux-linux-fs l) out)
  (codec-buf-bytes out (zfmt "cpu={s}\ncores={d}\n" (collect-linux-linux-cpu-name l) (collect-linux-linux-ncores l)))
  (when (collect-linux-linux-boot-time l)
    (codec-buf-bytes out (zfmt "boot={d}\n" (collect-linux-linux-boot-time l))))
  (let ((nv (collect-linux-linux-nv l)))
    (when nv
      (dotimes (i (nvml-nvml-n nv))
        (codec-buf-bytes out (zfmt "gpu.g{d}={s}\n" i (nvml-nvml-dev-name nv i))))))
  (dotimes (i (collect-linux-linux-namd l))
    (codec-buf-bytes out (zfmt "gpu.a{d}={s}\n" i (if (collect-linux-amd-state-apu (svref (collect-linux-linux-amd l) i))
                                                      "Radeon (integrated)" "Radeon"))))
  (let ((addrs (sys-ipv4-list)))
    (dotimes (i (collect-linux-linux-nnets l))
      (let ((n (svref (collect-linux-linux-nets l) i)))
        (codec-buf-bytes out (zfmt "if.{s}={s}\n" (collect-linux-net-state-name n) (collect-linux-net-state-kind n)))
        (let ((a (cdr (assoc (collect-linux-net-state-name n) addrs :test #'string=))))
          (when a (codec-buf-bytes out (zfmt "addr.{s}={s}\n" (collect-linux-net-state-name n) a)))))))
  (let ((r (collect-linux-linux-rapl l)))
    (when (and (> (length (collect-linux-rapl-problem r)) 0) (eq (collect-linux-rapl-mode r) :none))
      (codec-buf-bytes out (zfmt "note.rapl={s}\n" (collect-linux-rapl-problem r))))
    (when (eq (collect-linux-rapl-mode r) :helper)
      (codec-buf-bytes out (if (collect-linux-rapl-legacy r) "rapl=helper-legacy\n" "rapl=helper\n")))
    (when (eq (collect-linux-rapl-mode r) :direct)
      (codec-buf-bytes out "rapl=direct\n")))
  (let ((items (sensors-hwmon-items (collect-linux-linux-hw l))))
    (dotimes (k (collect-linux-linux-nfans l))
      (let ((it (aref items (svref (collect-linux-linux-fan-items l) k))))
        (codec-buf-bytes out (zfmt "fan.{d}={s}\n" k (sensors-item-label-str it)))
        (when (sensors-item-max it)
          (codec-buf-bytes out (zfmt "fan.{d}.max={d:.0}\n" k (sensors-item-max it)))))))
  (codec-buf-bytes out "sensors=1\n")
  (when (> (collect-linux-linux-nv-paged l) 0)
    (codec-buf-bytes out (zfmt "nvml_paged_kib={d}\n" (floor (collect-linux-linux-nv-paged l) 1024))))
  nil)

;;; ------------------------------------------------------------ shared helpers

(defun collect-linux-sval (reg s id)
  "A sample value in real units, or nil."
  (when (or (null id) (>= id (series-registry-count reg))) (return-from collect-linux-sval nil))
  (let ((v (series-sample-get s id)))
    (if (= v +missing+)
        nil
        (/ (f64 v) (f64 (series-series-scale (series-registry-get reg id)))))))

(defun collect-linux-agent-kind (comm)
  "Agent process classification from comm: 0 claude, 1 codex, 2 node."
  (when (string= comm "claude") (return-from collect-linux-agent-kind 0))
  ;; Claude Code's native binary is named after its version (e.g. 2.1.3)
  (let ((dots 0) (ok (> (length comm) 0)))
    (loop for ch across comm
          do (cond ((char= ch #\.) (incf dots))
                   ((not (ascii-digit-p ch)) (setf ok nil))))
    (when (and ok (= dots 2)) (return-from collect-linux-agent-kind 0)))
  (when (string= comm "codex") (return-from collect-linux-agent-kind 1))
  (when (or (string= comm "node") (starts-with comm "node-")) (return-from collect-linux-agent-kind 2))
  nil)

(defparameter *collect-linux-cpu-junk*
  '("AMD " "Intel(R) " "Core(TM) " "(R)" "(TM)" " Processor" " CPU" " with Radeon Graphics"))

(defun collect-linux-clean-cpu-name (raw &optional (cap 48))
  "\"AMD Ryzen 5 5600X 6-Core Processor\" -> \"Ryzen 5 5600X 6-Core\" (CAP: the
size of Zig's output buffer)."
  (let ((tmp (make-string 256)) (n 0) (i 0) (len (length raw)))
    (loop while (< i len)
          do (let ((j (find-if (lambda (j) (string= j raw :start2 i :end2 (min len (+ i (length j)))))
                               *collect-linux-cpu-junk*)))
               (if j
                   (incf i (length j))
                   (progn
                     (when (< n 256) (setf (char tmp n) (char raw i)) (incf n))
                     (incf i)))))
    ;; keep the first four words
    (when (= n 256)
      ;; cut at tmp's end: drop a trailing partial UTF-8 sequence
      (loop while (and (> n 0) (= (logand (char-code (char tmp (1- n))) #xC0) #x80)) do (decf n))
      (when (and (> n 0) (>= (char-code (char tmp (1- n))) #xC0)) (decf n)))
    (let ((out (make-sbuf cap)) (words 0))
      (dolist (w (tokenize-scalar (subseq tmp 0 n) #\Space))
        (when (= words 4) (return))
        (when (and (> (length out) 0) (< (length out) cap)) (vector-push-extend #\Space out))
        (loop for c across (sys-utf8-prefix w (- cap (length out))) do (vector-push-extend c out))
        (incf words))
      (coerce out 'simple-string))))
