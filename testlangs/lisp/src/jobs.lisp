;;;; jobs.lisp: per-job tracking for agent-coord leases (port of zig/src/jobs.zig).
;;;;
;;;; Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
;;;; user manager (`agent-coord-<lease>-<pid>.scope` and the leases'
;;;; `run_unit`/`unit` services), map them to lease id, label and requester
;;;; from agent-coord's state.json (read-only), and sample cpu.stat,
;;;; memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
;;;;
;;;; macOS (no cgroups), every 2 s: read state.json when it changed, take one
;;;; process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's
;;;; process tree from its `pid`, summing proc_pid_rusage: CPU time (own plus
;;;; reaped children), phys_footprint, disk bytes and ri_energy_nj. Pressure
;;;; and GPU fields are unavailable there (null in the JSON, series absent).
;;;;
;;;; Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
;;;; jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").

(in-package :vitals)

(defconstant +jobs-interval+ 2)
(defconstant +jobs-block-slots+ 150)    ; 5 minutes per block
(defconstant +jobs-gpu-every+ 10)
(defconstant +jobs-max-jobs+ 64)

(defparameter +jobs-series-names+
  #("cpu" "cpu.sys" "mem" "io.r" "io.w" "psi.cpu" "psi.mem" "psi.io" "vram" "sm" "w"))
(defparameter +jobs-series-scales+ #(100 100 1 1 1 1 1 1 1 1 10))
(defconstant +jobs-s-cpu+ 0)
(defconstant +jobs-s-cpu-sys+ 1)
(defconstant +jobs-s-mem+ 2)
(defconstant +jobs-s-io-r+ 3)
(defconstant +jobs-s-io-w+ 4)
(defconstant +jobs-s-psi-cpu+ 5)
(defconstant +jobs-s-vram+ 8)
(defconstant +jobs-s-sm+ 9)
(defconstant +jobs-s-w+ 10)
(defconstant +jobs-ns+ 11)

;;; Zig's Str: NAME_MAX bytes. A unit name always fits whole, so findJob
;;; matches it again (a cut name never matched and the job was added anew
;;; every 2 s). Longer values (labels, repos) are cut on a UTF-8 boundary so
;;; the JSON stays valid.
(defconstant +jobs-str-cap+ 255)
(defun jobs-str-fits (v) (<= (length v) +jobs-str-cap+))
(defun jobs-str-set (v) (coerce (sys-utf8-prefix v +jobs-str-cap+) 'simple-string))

;;; Zig's fixed 1024-byte path buffers: fmtz needs room for the NUL,
;;; bufPrint does not.
(defun jobs-z (p) (and (< (length p) 1024) p))
(defun jobs-dir-names (path)
  "sys.DirIter: nothing when the path does not fit Zig's buffer."
  (if (jobs-z path) (sys-dir-names path) '()))

(defstruct jobs-lease
  (id "" :type simple-string)
  (pid 0 :type i64)                     ; macOS: root of the job's process tree (0: none)
  (agent "" :type simple-string)
  (label "" :type simple-string)
  (repo "" :type simple-string)
  (run-unit "" :type simple-string)
  (unit "" :type simple-string)
  (cores 0d0 :type double-float)
  (mem 0d0 :type double-float)
  (gpu-lock nil)
  (locks "" :type simple-string)
  (granted 0d0 :type double-float))

;;; parse.CpuStat as used here (usage/user/system usec).
(defstruct jobs-cpu (usage 0 :type u64) (user 0 :type u64) (system 0 :type u64))

(defun jobs-cpu-of (cs)
  (make-jobs-cpu :usage (parse-cpu-stat-usage-us cs) :user (parse-cpu-stat-user-us cs)
                 :system (parse-cpu-stat-system-us cs)))

(defun jobs-make-block ()
  (make-array (list +jobs-ns+ +jobs-block-slots+) :element-type '(signed-byte 32)
                                                  :initial-element +min-i32+))

(defstruct jobs-job
  (lease (make-jobs-lease) :type jobs-lease)
  (unit "" :type simple-string)
  ;; cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
  (fds (make-array 8 :initial-element -1) :type simple-vector)
  (start 0 :type i64)
  (seen-start 0 :type i64)
  (last-seen 0 :type i64)
  ;; previous counters
  (prev-cpu nil)
  (prev-io nil)                         ; nil or (r . w)
  (prev-psi (vector nil nil nil) :type simple-vector)
  (prev-ns 0 :type u64)
  ;; last absolute readings (kept after the cgroup disappears)
  (cpu (make-jobs-cpu) :type jobs-cpu)
  (io (cons 0 0) :type cons)
  (psi-us (vector 0 0 0) :type simple-vector)
  (psi-base (vector nil nil nil) :type simple-vector)
  (cpu-base nil)
  (io-base nil)
  (mem-peak 0 :type u64)
  (mem-sum 0d0 :type double-float)
  (mem-n 0 :type u64)
  (cores-max 0d0 :type double-float)
  (hist (make-array 256 :element-type '(unsigned-byte 32) :initial-element 0)
   :type (simple-array (unsigned-byte 32) (256)))      ; cores in 0.25 steps
  (vram-peak 0 :type u64)
  (sm-sum 0d0 :type double-float)
  (sm-n 0 :type u64)
  (gpu-active-s 0d0 :type double-float)
  (e-cpu-j 0d0 :type double-float)
  (e-gpu-j 0d0 :type double-float)
  ;; GPU readings of the current tick
  (vram-now 0 :type u64)
  (sm-now 0d0 :type double-float)
  (sm-seen nil)
  (cpu-delta-us 0d0 :type double-float)
  ;; current block
  (block-start 0 :type i64)
  (block (jobs-make-block) :type (simple-array (signed-byte 32) (11 150)))
  (block-used nil)
  ;; last values for live view
  (last (make-array +jobs-ns+ :element-type '(signed-byte 64) :initial-element +missing+)
   :type (simple-array (signed-byte 64) (11)))
  (spark (make-array 60 :element-type 'single-float :initial-element +nan32+)
   :type (simple-array single-float (60)))     ; cores, last 2 minutes
  (spark-head 0 :type index)
  (alive t)
  ;; macOS: the lease's process tree
  (tree nil)
  (tree-root 0 :type i32)
  (tree-start 0 :type u64)              ; the root's start time (us), 0 until seen
  (life-base (cons 0 0) :type cons)     ; tree CPU (ns) from before the grant
  ;; energy counter (nJ) at the previous tick (macOS, measured)
  (prev-e nil))

(defun jobs-job-clear-block (j start)
  (setf (jobs-job-block-start j) start)
  (fill (sb-ext:array-storage-vector (jobs-job-block j)) +min-i32+)
  (setf (jobs-job-block-used j) nil))

;;; ---------------------------------------------------------------- macOS process trees

;;; One process of the system process table (macOS KERN_PROC_ALL).
(defstruct jobs-proc-entry (pid 0 :type i32) (ppid 0 :type i32) (start-us 0 :type u64))

;;; Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and
;;; of its reaped children), disk bytes, energy nJ, and its footprint now.
(defstruct jobs-usage
  (u 0 :type u64) (s 0 :type u64) (cu 0 :type u64) (cs 0 :type u64)
  (rd 0 :type u64) (wr 0 :type u64) (e 0 :type u64) (mem 0 :type u64) (has-e nil))

(defstruct jobs-member
  (pid 0 :type i32) (ppid 0 :type i32) (start-us 0 :type u64)
  (use (make-jobs-usage) :type jobs-usage)
  ;; CPU already counted for vanished children that the parent's reaped
  ;; child time has not absorbed yet
  (cred-u 0 :type u64) (cred-s 0 :type u64)
  (read-ok nil))

(defconstant +jobs-max-members+ 4096)

(defun jobs-new-vec () (make-array 0 :adjustable t :fill-pointer 0))

;;; A lease's process tree: its members at the last tick and monotonic totals.
;;;
;;; CPU is exact for processes reaped inside the tree: a vanished member's
;;; last counted time becomes a credit of its parent that offsets the jump of
;;; the parent's child time when it reaps it. Disk bytes and energy are own
;;; counters only: a child's activity after its last sample (and all of a
;;; child that lived less than one 2 s tick) is not counted. Processes that
;;; leave the tree (reparented to launchd) stop counting.
(defstruct jobs-tree
  (members (jobs-new-vec)) (next (jobs-new-vec))
  (u 0 :type u64) (s 0 :type u64) (rd 0 :type u64) (wr 0 :type u64)
  (e 0 :type u64) (mem 0 :type u64) (has-e nil))

(defun jobs-tree-by-pid (list pid)
  "The member with PID in LIST (sorted by pid)."
  (let ((lo 0) (hi (length list)))
    (loop while (< lo hi)
          do (let ((mid (floor (+ lo hi) 2)))
               (if (< (jobs-member-pid (aref list mid)) pid) (setf lo (1+ mid)) (setf hi mid))))
    (and (< lo (length list)) (= (jobs-member-pid (aref list lo)) pid) (aref list lo))))

(defun jobs-tree-find-in (list pid start-us)
  (let ((m (jobs-tree-by-pid list pid)))
    (and m (= (jobs-member-start-us m) start-us) m)))

(defun jobs-tree-sample (tr procs root root-start-us reader)
  "Walk the tree of ROOT in PROCS (a vector of jobs-proc-entry sorted by
ppid, then pid) and add what its members used since the last call.
(funcall READER pid) gives a process's jobs-usage or nil when it cannot be
read. Nil: the root is gone (or its pid now names another process)."
  (let ((re (find root procs :key #'jobs-proc-entry-pid))
        (next (jobs-tree-next tr))
        (members (jobs-tree-members tr)))
    (unless re (return-from jobs-tree-sample nil))
    (unless (= (jobs-proc-entry-start-us re) root-start-us) (return-from jobs-tree-sample nil))
    (setf (fill-pointer next) 0)
    (vector-push-extend (make-jobs-member :pid (jobs-proc-entry-pid re) :ppid (jobs-proc-entry-ppid re)
                                          :start-us (jobs-proc-entry-start-us re))
                        next)
    ;; breadth of the walk: members are appended in visit order
    (let ((k 0) (np (length procs)))
      (loop while (< k (length next))
            do (let ((pid (jobs-member-pid (aref next k))) (lo 0) (hi np))
                 ;; children: the run of entries whose ppid is pid
                 (loop while (< lo hi)
                       do (let ((mid (floor (+ lo hi) 2)))
                            (if (< (jobs-proc-entry-ppid (aref procs mid)) pid) (setf lo (1+ mid)) (setf hi mid))))
                 (loop for i from lo below np
                       for ch = (aref procs i)
                       while (= (jobs-proc-entry-ppid ch) pid)
                       do (unless (or (= (jobs-proc-entry-pid ch) pid) (<= (jobs-proc-entry-pid ch) 0))
                            (when (>= (length next) +jobs-max-members+) (return))
                            (vector-push-extend (make-jobs-member :pid (jobs-proc-entry-pid ch)
                                                                  :ppid (jobs-proc-entry-ppid ch)
                                                                  :start-us (jobs-proc-entry-start-us ch))
                                                next)))
                 (incf k))))
    (setf next (stable-sort next #'< :key #'jobs-member-pid))
    (setf (jobs-tree-next tr) next)
    (loop for m across next
          do (let ((u (funcall reader (jobs-member-pid m))))
               (if u
                   (setf (jobs-member-use m) (copy-jobs-usage u) (jobs-member-read-ok m) t)
                   (let ((o (jobs-tree-find-in members (jobs-member-pid m) (jobs-member-start-us m))))
                     (when o
                       ;; unreadable now: keep the last counters
                       (setf (jobs-member-use m) (copy-jobs-usage (jobs-member-use o)))
                       (setf (jobs-usage-mem (jobs-member-use m)) 0))))))
    ;; members that vanished: their counted CPU goes to the parent's credit
    (loop for o across members
          do (unless (jobs-tree-find-in next (jobs-member-pid o) (jobs-member-start-us o))
               (let ((p (jobs-tree-by-pid next (jobs-member-ppid o)))
                     (ou (jobs-member-use o)))
                 (when p
                   (setf (jobs-member-cred-u p)
                         (sat+u64 (jobs-member-cred-u p)
                                  (sat+u64 (sat+u64 (jobs-usage-u ou) (jobs-usage-cu ou)) (jobs-member-cred-u o))))
                   (setf (jobs-member-cred-s p)
                         (sat+u64 (jobs-member-cred-s p)
                                  (sat+u64 (sat+u64 (jobs-usage-s ou) (jobs-usage-cs ou)) (jobs-member-cred-s o))))))))
    (let ((mem 0) (has-e nil))
      (loop for m across next
            do (let* ((x (jobs-tree-find-in members (jobs-member-pid m) (jobs-member-start-us m)))
                      (ou (if x (jobs-member-use x) (make-jobs-usage)))
                      (ocu (if x (jobs-member-cred-u x) 0))
                      (ocs (if x (jobs-member-cred-s x) 0))
                      (mu (jobs-member-use m)))
                 (let* ((dcu (sat- (jobs-usage-cu mu) (jobs-usage-cu ou)))
                        (cred (sat+u64 ocu (jobs-member-cred-u m)))
                        (take (min dcu cred)))
                   (decf dcu take)
                   (setf (jobs-member-cred-u m) (- cred take))
                   (setf (jobs-tree-u tr) (sat+u64 (jobs-tree-u tr) (sat+u64 (sat- (jobs-usage-u mu) (jobs-usage-u ou)) dcu))))
                 (let* ((dcs (sat- (jobs-usage-cs mu) (jobs-usage-cs ou)))
                        (cred (sat+u64 ocs (jobs-member-cred-s m)))
                        (take (min dcs cred)))
                   (decf dcs take)
                   (setf (jobs-member-cred-s m) (- cred take))
                   (setf (jobs-tree-s tr) (sat+u64 (jobs-tree-s tr) (sat+u64 (sat- (jobs-usage-s mu) (jobs-usage-s ou)) dcs))))
                 (setf (jobs-tree-rd tr) (sat+u64 (jobs-tree-rd tr) (sat- (jobs-usage-rd mu) (jobs-usage-rd ou)))
                       (jobs-tree-wr tr) (sat+u64 (jobs-tree-wr tr) (sat- (jobs-usage-wr mu) (jobs-usage-wr ou)))
                       (jobs-tree-e tr) (sat+u64 (jobs-tree-e tr) (sat- (jobs-usage-e mu) (jobs-usage-e ou))))
                 (when (jobs-member-read-ok m) (setf mem (sat+u64 mem (jobs-usage-mem mu))))
                 (setf has-e (or has-e (jobs-usage-has-e mu)))))
      (setf (jobs-tree-mem tr) mem (jobs-tree-has-e tr) has-e))
    (rotatef (jobs-tree-members tr) (jobs-tree-next tr))
    t))

;;; macOS FFI used only here (darwin.lisp has its own names for the same
;;; functions; these take octets so the calls stay local and simple).
#+darwin
(progn
  (sb-alien:define-alien-routine ("sysctl" jobs-%sysctl) sb-alien:int
    (name sb-sys:system-area-pointer) (namelen sb-alien:unsigned-int)
    (oldp sb-sys:system-area-pointer) (oldlenp sb-sys:system-area-pointer)
    (newp sb-sys:system-area-pointer) (newlen sb-alien:unsigned-long))
  (sb-alien:define-alien-routine ("proc_pid_rusage" jobs-%proc-pid-rusage) sb-alien:int
    (pid sb-alien:int) (flavor sb-alien:int) (buf sb-sys:system-area-pointer))
  (sb-alien:define-alien-routine ("mach_timebase_info" jobs-%mach-timebase-info) sb-alien:int
    (info sb-sys:system-area-pointer)))

(defun jobs-sysctl (mib buf)
  "sysctl(MIB, BUF or nil): (values rc len); LEN is the size the kernel
wrote (or needs, when BUF is nil)."
  #-darwin (declare (ignore mib buf))
  #-darwin (values -1 0)
  #+darwin
  (let ((m (make-octets 12)) (lenb (make-octets 8)))
    (dotimes (i 3) (setf (sb-sys:sap-ref-32 (sb-sys:vector-sap m) (* 4 i)) (ldb (byte 32 0) (aref mib i))))
    (setf (sb-sys:sap-ref-64 (sb-sys:vector-sap lenb) 0) (if buf (length buf) 0))
    (let ((rc (sb-sys:with-pinned-objects (m lenb buf)
                (jobs-%sysctl (sb-sys:vector-sap m) 3
                              (if buf (sb-sys:vector-sap buf) (sb-sys:int-sap 0))
                              (sb-sys:vector-sap lenb) (sb-sys:int-sap 0) 0))))
      (values rc (read-u64le lenb 0)))))

;;; The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid.
(defstruct jobs-proc-table
  (raw (make-octets 0) :type octets)
  (procs (vector) :type simple-vector))

(defun jobs-proc-table-has (pt pid)
  (and (find pid (jobs-proc-table-procs pt) :key #'jobs-proc-entry-pid) t))

;;; struct kinfo_proc (LP64, arm64 and x86_64): 648 bytes; kp_proc.p_starttime
;;; (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560
(defconstant +jobs-kp-size+ 648)

(defun jobs-proc-table-load (pt)
  (unless +sys-is-macos+ (return-from jobs-proc-table-load nil))
  (setf (jobs-proc-table-procs pt) (vector))
  (let ((mib #(1 14 0)))                ; CTL_KERN, KERN_PROC, KERN_PROC_ALL
    (dotimes (tries 4 nil)
      (when (< (length (jobs-proc-table-raw pt)) (* 64 +jobs-kp-size+))
        (multiple-value-bind (rc need) (jobs-sysctl mib nil)
          (unless (zerop rc) (return-from jobs-proc-table-load nil))
          (setf (jobs-proc-table-raw pt) (make-octets (+ need (floor need 4) (* 16 +jobs-kp-size+))))))
      (let ((raw (jobs-proc-table-raw pt)))
        (multiple-value-bind (rc len) (jobs-sysctl mib raw)
          (if (/= rc 0)
              ;; ENOMEM: the table grew past the buffer
              (multiple-value-bind (rc2 need) (jobs-sysctl mib nil)
                (unless (zerop rc2) (return-from jobs-proc-table-load nil))
                (setf (jobs-proc-table-raw pt)
                      (make-octets (max (+ need (floor need 4)) (* 2 (length raw))))))
              (let* ((n (floor len +jobs-kp-size+))
                     (procs (make-array n)))
                (dotimes (i n)
                  (let* ((o (* i +jobs-kp-size+))
                         (sec (i64 (read-u64le raw o)))
                         (usec (i32 (ldb (byte 32 0) (read-u64le raw (+ o 8))))))
                    (setf (svref procs i)
                          (make-jobs-proc-entry
                           :pid (i32 (ldb (byte 32 0) (read-u64le raw (+ o 40))))
                           :ppid (i32 (ldb (byte 32 0) (read-u64le raw (+ o 560))))
                           :start-us (u64 (+ (* (max sec 0) 1000000) (max usec 0)))))))
                (setf (jobs-proc-table-procs pt)
                      (sort procs (lambda (a b)
                                    (if (/= (jobs-proc-entry-ppid a) (jobs-proc-entry-ppid b))
                                        (< (jobs-proc-entry-ppid a) (jobs-proc-entry-ppid b))
                                        (< (jobs-proc-entry-pid a) (jobs-proc-entry-pid b))))))
                (return-from jobs-proc-table-load t))))))))

;;; proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14.
(defstruct jobs-rusage-reader (tb-num 1 :type u64) (tb-den 1 :type u64) (v6-ok nil)
  (buf (make-octets (+ 16 (* 80 8))) :type octets))

(defun jobs-rusage-reader-read (r pid)
  #-darwin (declare (ignore r pid))
  #-darwin nil
  #+darwin
  (let ((buf (jobs-rusage-reader-buf r)) (v6 t))
    (flet ((call (flavor) (sb-sys:with-pinned-objects (buf)
                            (jobs-%proc-pid-rusage pid flavor (sb-sys:vector-sap buf)))))
      (unless (zerop (call 6))
        (setf v6 nil)
        (when (or (jobs-rusage-reader-v6-ok r) (/= 0 (call 4)))
          (return-from jobs-rusage-reader-read nil))))
    (when v6 (setf (jobs-rusage-reader-v6-ok r) t))
    (flet ((f (k) (read-u64le buf (+ 16 (* 8 k))))
           (tb (x) (floor (min +max-u64+ (* x (jobs-rusage-reader-tb-num r))) (jobs-rusage-reader-tb-den r))))
      (make-jobs-usage :u (tb (f 0)) :s (tb (f 1)) :cu (tb (f 10)) :cs (tb (f 11))
                       :rd (f 16) :wr (f 17) :e (if v6 (f 40) 0) :mem (f 7) :has-e v6))))

;;; Per-phase thread CPU time for `vitals bench-jobs`.
(defvar *jobs-prof-ns* (make-array 8 :initial-element 0))
(defparameter +jobs-prof-names+ #("leases" "discover" "cgroups" "nvml" "files" "other" "nv.procs" "nv.util"))
(defconstant +jobs-clock-thread-cputime+ #+darwin 16 #-darwin 3)

(defun jobs-cpu-ns ()
  #+win32 (win-thread-cpu-ns)
  #-win32
  (multiple-value-bind (sec nsec) (sb-unix:clock-gettime +jobs-clock-thread-cputime+)
    (+ (* sec 1000000000) nsec)))

(defun jobs-mark (slot pt)
  "Charge the CPU since PT to SLOT; the new PT."
  (let ((n (jobs-cpu-ns)))
    (setf (aref *jobs-prof-ns* slot) (u64 (+ (aref *jobs-prof-ns* slot) (- n pt))))
    n))

;;; Job tracking is off in the daemon's config.
(defparameter +jobs-msg-off+ "job tracking is off on this host (jobs = false in its vitals config)")
;;; The daemon predates job tracking on this OS (no `jobs` info key).
(defparameter +jobs-msg-old+ "this host's vitals daemon does not track agent-coord jobs (an older version)")
;;; No agent-coord state on the host: agent-coord is optional.
(defparameter +jobs-msg-no-agent-coord+ "agent-coord not found on this host (no state.json): no jobs to track")

(defstruct (jobs-tracker (:constructor %make-jobs-tracker))
  cfg
  (jobs (jobs-new-vec))
  (leases (jobs-new-vec))
  (state-mtime 0)
  (state-checked-ns 0)
  ;; accumulated machine energy since the last job tick
  (acc-busy-us 0d0 :type double-float)
  (acc-pkg-j 0d0 :type double-float)
  (acc-pkg-known nil)
  (acc-gpu-j (make-array 8 :element-type 'double-float :initial-element 0d0))
  (last-tick 0) (last-gpu-query 0) (last-persist 0) (last-retention 0)
  (jobs-dir "" :type string)
  (scratch (make-codec-scratch))
  (restored nil)
  ;; macOS process trees
  (table (make-jobs-proc-table))
  (reader (make-jobs-rusage-reader))
  (pt 0))                               ; profiling mark of the current tick

(defun jobs-tracker-init (cfg col)
  (declare (ignore col))
  (let ((dir (zfmt "{s}/jobs" (config-config-data-dir cfg)))
        (reader (make-jobs-rusage-reader)))
    (sys-mkdirp dir)
    #+darwin
    (let ((tb (make-octets 8)))
      (when (and (zerop (sb-sys:with-pinned-objects (tb) (jobs-%mach-timebase-info (sb-sys:vector-sap tb))))
                 (> (ldb (byte 32 32) (read-u64le tb 0)) 0))
        (setf (jobs-rusage-reader-tb-num reader) (ldb (byte 32 0) (read-u64le tb 0))
              (jobs-rusage-reader-tb-den reader) (ldb (byte 32 32) (read-u64le tb 0)))))
    (%make-jobs-tracker :cfg cfg :jobs-dir dir :reader reader)))

(defun jobs-tracker-deinit (tr)
  (jobs-tracker-persist tr (sys-now))
  (loop for j across (jobs-tracker-jobs tr)
        do (jobs-tracker-flush-block tr j)
           (jobs-tracker-close-job tr j))
  (setf (fill-pointer (jobs-tracker-jobs tr)) 0)
  nil)

;;; ------------------------------------------------------------ agent-coord state

(defun jobs-jstr (v) (if (stringp v) v ""))

(defun jobs-jnum (v)
  (cond ((integerp v) (f64 v))
        ((floatp v) v)
        ((and (consp v) (eq (car v) :number-string)) (zcatch (zparse-float (cdr v)) 0d0))
        (t 0d0)))

(defun jobs-jget (obj key)
  (and (consp obj) (eq (car obj) :object) (values (gethash key (cdr obj)))))

(defun jobs-tracker-refresh-leases (tr force)
  "Re-read the leases from state.json if it changed (rate-limited)."
  (let ((now-ns (sys-mono-ns)))
    (when (and (not force) (< (- now-ns (jobs-tracker-state-checked-ns tr)) (* 60 1000000000)))
      (return-from jobs-tracker-refresh-leases))
    (setf (jobs-tracker-state-checked-ns tr) now-ns)
    (let* ((path (or (jobs-z (zfmt "{s}/state.json" (config-config-agent-coord-dir (jobs-tracker-cfg tr))))
                     (return-from jobs-tracker-refresh-leases)))
           (mt (or (sys-mtime-ns path) (return-from jobs-tracker-refresh-leases))))
      (when (eql mt (jobs-tracker-state-mtime tr)) (return-from jobs-tracker-refresh-leases))
      (let* ((data (or (zcatch (sys-read-file path (ash 64 20)) nil) (return-from jobs-tracker-refresh-leases)))
             (slice (or (jobs-leases-slice data) (return-from jobs-tracker-refresh-leases)))
             (parsed (or (zcatch (jobs-json-parse slice) nil) (return-from jobs-tracker-refresh-leases)))
             (leases (jobs-tracker-leases tr)))
        (unless (and (consp parsed) (eq (car parsed) :array)) (return-from jobs-tracker-refresh-leases))
        (setf (fill-pointer leases) 0)
        (loop for x across (cdr parsed)
              do (when (and (consp x) (eq (car x) :object))
                   (let ((l (make-jobs-lease)) (pid (jobs-jnum (jobs-jget x "pid"))))
                     (setf (jobs-lease-id l) (jobs-str-set (jobs-jstr (jobs-jget x "id")))
                           (jobs-lease-agent l) (jobs-str-set (jobs-jstr (jobs-jget x "agent")))
                           (jobs-lease-label l) (jobs-str-set (jobs-jstr (jobs-jget x "label")))
                           (jobs-lease-pid l) (if (and (>= pid 1) (<= pid +max-i32+)) (float->int pid) 0)
                           (jobs-lease-repo l) (jobs-str-set (jobs-jstr (jobs-jget x "repo")))
                           (jobs-lease-run-unit l) (jobs-str-set (jobs-jstr (jobs-jget x "run_unit")))
                           (jobs-lease-unit l) (jobs-str-set (jobs-jstr (jobs-jget x "unit")))
                           (jobs-lease-cores l) (jobs-jnum (jobs-jget x "cores"))
                           (jobs-lease-mem l) (jobs-jnum (jobs-jget x "mem"))
                           (jobs-lease-granted l) (jobs-jnum (jobs-jget x "granted")))
                     (let ((lk (jobs-jget x "locks")))
                       (when (and (consp lk) (eq (car lk) :array))
                         ;; Zig formats into a 96-byte buffer and stops at the
                         ;; first item that does not fit
                         (let ((lb ""))
                           (loop for item across (cdr lk)
                                 do (when (stringp item)
                                      (when (string= item "gpu") (setf (jobs-lease-gpu-lock l) t))
                                      (let ((w (bstr-concat (if (> (length lb) 0) "," "") item)))
                                        (when (> (+ (length lb) (length w)) 96) (return))
                                        (setf lb (bstr-concat lb w)))))
                           (setf (jobs-lease-locks l) (jobs-str-set lb)))))
                     (when (> (length (jobs-lease-id l)) 0) (vector-push-extend l leases)))))
        (setf (jobs-tracker-state-mtime tr) mt)))))

(defun jobs-tracker-find-lease (tr id)
  (find id (jobs-tracker-leases tr) :key #'jobs-lease-id :test #'string=))

(defun jobs-tracker-find-lease-by-unit (tr unit)
  (find-if (lambda (l)
             (or (and (> (length (jobs-lease-run-unit l)) 0) (string= (jobs-lease-run-unit l) unit))
                 (and (> (length (jobs-lease-unit l)) 0) (string= (jobs-lease-unit l) unit))))
           (jobs-tracker-leases tr)))

;;; ------------------------------------------------------------ discovery

(defun jobs-tracker-find-job (tr unit)
  "The job of UNIT: the whole name, matched exactly."
  (find unit (jobs-tracker-jobs tr) :key #'jobs-job-unit :test #'string=))

(defun jobs-tracker-discover (tr now)
  (let ((root (config-config-cgroup-root (jobs-tracker-cfg tr))))
    (dolist (slice-name (jobs-dir-names root))
      (when (ends-with slice-name ".slice")
        (let ((sdir (bstr-concat root "/" slice-name)))
          (when (<= (length sdir) 1024)
            (dolist (unit (jobs-dir-names sdir))
              (block unit
                (let ((is-scope (and (starts-with unit "agent-coord-L") (ends-with unit ".scope")))
                      (is-service (and (ends-with unit ".service") (string/= unit "agent-coord.service")))
                      (lease nil))
                  (unless (or is-scope is-service) (return-from unit))
                  (unless (jobs-str-fits unit) (return-from unit))
                  (let ((j (jobs-tracker-find-job tr unit)))
                    (when j (setf (jobs-job-last-seen j) now) (return-from unit)))
                  (if is-scope
                      (let* ((rest (subseq unit (length "agent-coord-")))
                             (dash (or (position #\- rest) (length rest)))
                             (id (subseq rest 0 dash)))
                        (setf lease (or (jobs-tracker-find-lease tr id)
                                        (progn (jobs-tracker-refresh-leases tr t)
                                               (or (jobs-tracker-find-lease tr id)
                                                   (make-jobs-lease :id (jobs-str-set id)))))))
                      (setf lease (or (jobs-tracker-find-lease-by-unit tr unit) (return-from unit))))
                  (when (>= (length (jobs-tracker-jobs tr)) +jobs-max-jobs+)
                    (return-from jobs-tracker-discover))
                  (let ((cdir (bstr-concat sdir "/" unit)))
                    (when (<= (length cdir) 1024)
                      (jobs-tracker-add-job tr lease unit cdir now))))))))))))

(defun jobs-tracker-add-job (tr lease unit cdir now)
  ;; a restarted managed unit keeps its lease: reuse the finished entry
  (loop for j across (jobs-tracker-jobs tr)
        do (when (and (string= (jobs-lease-id (jobs-job-lease j)) (jobs-lease-id lease))
                      (> (length (jobs-lease-id lease)) 0))
             (jobs-tracker-close-job tr j)
             (setf (jobs-job-unit j) (jobs-str-set unit)
                   (jobs-job-alive j) t
                   (jobs-job-prev-cpu j) nil
                   (jobs-job-prev-io j) nil
                   (jobs-job-prev-psi j) (vector nil nil nil)
                   (jobs-job-cpu-base j) nil
                   (jobs-job-io-base j) nil
                   (jobs-job-psi-base j) (vector nil nil nil))
             (jobs-tracker-open-fds tr j cdir)
             (return-from jobs-tracker-add-job)))
  (let ((j (make-jobs-job :lease lease :start (jobs-grant-time (jobs-lease-granted lease) now)
                          :seen-start now :last-seen now :unit (jobs-str-set unit))))
    (jobs-job-clear-block j (- now (mod now +jobs-interval+)))
    (jobs-tracker-open-fds tr j cdir)
    (vector-push-extend j (jobs-tracker-jobs tr))
    (jobs-tracker-restore tr j)))

(defparameter +jobs-cgroup-files+
  #("cpu.stat" "memory.current" "memory.peak" "io.stat" "cpu.pressure" "memory.pressure" "io.pressure" "cgroup.procs"))

(defun jobs-tracker-open-fds (tr j cdir)
  (declare (ignore tr))
  (loop for f across +jobs-cgroup-files+
        for i from 0
        do (let ((p (jobs-z (bstr-concat cdir "/" f))))
             (when p (setf (svref (jobs-job-fds j) i) (zcatch (sys-open-read p) -1))))))

(defun jobs-tracker-close-job (tr j)
  (declare (ignore tr))
  (let ((fds (jobs-job-fds j)))
    (dotimes (i 8)
      (when (>= (svref fds i) 0)
        (sys-close (svref fds i))
        (setf (svref fds i) -1)))))

;;; ------------------------------------------------------------ sampling

(defun jobs-round-int (x)
  "@intFromFloat(@round(x)); Zig would panic on NaN or out-of-range values
(unreachable from real counters): saturate instead."
  (sys-sat-i64 (zround x)))

(defun jobs-tracker-tick (tr now col)
  "Called every daemon tick (1 s); samples jobs every 2 s."
  (let* ((sh (collect-collector-shared col))
         (dt-s (collect-shared-dt-s sh))
         (pkg-w (collect-shared-pkg-w sh))
         (gpu-w (collect-shared-gpu-w sh)))
    (incf (jobs-tracker-acc-busy-us tr) (collect-shared-busy-us sh))
    (when pkg-w
      (incf (jobs-tracker-acc-pkg-j tr) (* pkg-w dt-s))
      (setf (jobs-tracker-acc-pkg-known tr) t))
    (dotimes (i +nvml-max-devs+)
      (let ((w (aref gpu-w i)))
        (when w (incf (aref (jobs-tracker-acc-gpu-j tr) i) (* w dt-s))))))
  (unless (zerop (mod now +jobs-interval+)) (return-from jobs-tracker-tick))
  (setf (jobs-tracker-restored tr) t)
  (setf (jobs-tracker-pt tr) (jobs-cpu-ns))
  (flet ((mark (slot) (setf (jobs-tracker-pt tr) (jobs-mark slot (jobs-tracker-pt tr))))
         (reset-acc ()
           (setf (jobs-tracker-acc-busy-us tr) 0d0 (jobs-tracker-acc-pkg-j tr) 0d0
                 (jobs-tracker-acc-pkg-known tr) nil)
           (fill (jobs-tracker-acc-gpu-j tr) 0d0)))
    (when +sys-is-macos+
      (reset-acc)
      (jobs-tracker-tick-trees tr now)
      (jobs-tracker-end-tick tr now)
      (return-from jobs-tracker-tick))
    (jobs-tracker-refresh-leases tr nil)
    (mark 0)
    (jobs-tracker-discover tr now)
    (mark 1)
    (let ((now-ns (sys-mono-ns)) (total-job-cpu 0d0) (jobs (jobs-tracker-jobs tr)))
      ;; per-job cgroup counters
      (loop for j across jobs
            do (when (jobs-job-alive j)
                 (jobs-tracker-sample-job tr j now-ns)
                 (incf total-job-cpu (jobs-job-cpu-delta-us j))))
      (mark 2)
      (jobs-tracker-sample-gpu tr col now)
      (mark 3)
      ;; energy apportioning
      (let ((busy (zmax (jobs-tracker-acc-busy-us tr) total-job-cpu))
            (sm-total 0d0) (lock-holders 0) (gpu-j 0d0))
        (loop for j across jobs
              do (when (jobs-job-alive j)
                   (when (jobs-job-sm-seen j) (incf sm-total (jobs-job-sm-now j)))
                   (when (jobs-lease-gpu-lock (jobs-job-lease j)) (incf lock-holders))))
        (loop for x across (jobs-tracker-acc-gpu-j tr) do (incf gpu-j x))
        (loop for j across jobs
              do (when (jobs-job-alive j)
                   (let ((ej 0d0) (eg 0d0))
                     (when (and (jobs-tracker-acc-pkg-known tr) (> busy 0))
                       (setf ej (* (jobs-tracker-acc-pkg-j tr) (/ (jobs-job-cpu-delta-us j) busy))))
                     (cond ((> sm-total 0) (setf eg (* gpu-j (/ (jobs-job-sm-now j) sm-total))))
                           ((and (> lock-holders 0) (jobs-lease-gpu-lock (jobs-job-lease j)))
                            (setf eg (/ gpu-j (f64 lock-holders)))))
                     (incf (jobs-job-e-cpu-j j) ej)
                     (incf (jobs-job-e-gpu-j j) eg)
                     (let ((w (/ (+ ej eg) (f64 +jobs-interval+))))
                       (jobs-tracker-record tr j now +jobs-s-w+ (jobs-round-int (* w 10))))
                     (when (or (> (jobs-job-vram-now j) 0) (jobs-job-sm-seen j))
                       (jobs-tracker-record tr j now +jobs-s-vram+ (ash (jobs-job-vram-now j) -20))
                       (jobs-tracker-record tr j now +jobs-s-sm+ (jobs-round-int (jobs-job-sm-now j)))))))))
    (reset-acc)
    (jobs-tracker-end-tick tr now)))

(defun jobs-tracker-end-tick (tr now)
  "Drop finished jobs (summary line), persist and apply retention."
  (let ((jobs (jobs-tracker-jobs tr)) (i 0))
    ;; finished jobs: cgroup (or process tree) gone
    (loop while (< i (length jobs))
          do (let ((j (aref jobs i)))
               (if (and (not (jobs-job-alive j)) (> (- now (jobs-job-last-seen j)) 10))
                   (progn
                     (jobs-tracker-finish tr j now)
                     ;; swapRemove
                     (setf (aref jobs i) (aref jobs (1- (length jobs))))
                     (decf (fill-pointer jobs)))
                   (incf i)))))
  (setf (jobs-tracker-pt tr) (jobs-mark 5 (jobs-tracker-pt tr)))
  (when (>= (- now (jobs-tracker-last-persist tr)) 60)
    (jobs-tracker-persist tr now)
    (setf (jobs-tracker-last-persist tr) now))
  (when (>= (- now (jobs-tracker-last-retention tr)) 86400)
    (jobs-tracker-retention tr now)
    (setf (jobs-tracker-last-retention tr) now))
  (setf (jobs-tracker-pt tr) (jobs-mark 4 (jobs-tracker-pt tr))))

;;; ------------------------------------------------------------ macOS trees

(defun jobs-tracker-tick-trees (tr now)
  "Leases with a pid become jobs; each job's process tree is walked in one
process table snapshot."
  (jobs-tracker-refresh-leases tr t)
  (setf (jobs-tracker-pt tr) (jobs-mark 0 (jobs-tracker-pt tr)))
  (let ((jobs (jobs-tracker-jobs tr)) (want-new nil))
    (loop for j across jobs do (setf (jobs-job-alive j) nil))
    (loop for l across (jobs-tracker-leases tr)
          do (when (> (jobs-lease-pid l) 0)
               (let ((j (jobs-tracker-job-of-lease tr (jobs-lease-id l))))
                 (if (null j)
                     (setf want-new t)
                     (progn
                       (when (/= (jobs-job-tree-root j) (jobs-lease-pid l)) (jobs-tracker-restart-tree tr j l))
                       (setf (jobs-job-alive j) t))))))
    (unless (or want-new (some #'jobs-job-alive jobs)) (return-from jobs-tracker-tick-trees))
    (unless (jobs-proc-table-load (jobs-tracker-table tr)) (return-from jobs-tracker-tick-trees))
    (setf (jobs-tracker-pt tr) (jobs-mark 1 (jobs-tracker-pt tr)))
    ;; a lease becomes a job once its process is seen (a lease whose
    ;; process has ended is not tracked again)
    (when want-new
      (loop for l across (jobs-tracker-leases tr)
            do (unless (or (<= (jobs-lease-pid l) 0) (jobs-tracker-job-of-lease tr (jobs-lease-id l)))
                 (when (>= (length jobs) +jobs-max-jobs+) (return))
                 (when (jobs-proc-table-has (jobs-tracker-table tr) (jobs-lease-pid l))
                   (jobs-tracker-add-tree-job tr l now)))))
    (let ((now-ns (sys-mono-ns)))
      (loop for j across jobs
            do (when (jobs-job-alive j) (jobs-tracker-sample-tree tr j now now-ns))))
    (setf (jobs-tracker-pt tr) (jobs-mark 2 (jobs-tracker-pt tr)))))

(defun jobs-tracker-job-of-lease (tr id)
  (find id (jobs-tracker-jobs tr) :key (lambda (j) (jobs-lease-id (jobs-job-lease j))) :test #'string=))

(defun jobs-tree-unit (l)
  (cond ((> (length (jobs-lease-run-unit l)) 0) (jobs-lease-run-unit l))
        ((> (length (jobs-lease-unit l)) 0) (jobs-lease-unit l))
        (t (jobs-str-set (zfmt "pid-{d}" (jobs-lease-pid l))))))

(defun jobs-tracker-add-tree-job (tr l now)
  (let ((j (make-jobs-job :lease l :start (jobs-grant-time (jobs-lease-granted l) now)
                          :seen-start now :last-seen now :tree (make-jobs-tree)
                          :tree-root (jobs-lease-pid l) :unit (jobs-tree-unit l))))
    (jobs-job-clear-block j (- now (mod now +jobs-interval+)))
    (vector-push-extend j (jobs-tracker-jobs tr))
    (jobs-tracker-restore tr j)))

(defun jobs-tracker-restart-tree (tr j l)
  "The lease's pid changed (a restarted unit or pidfile): follow the new
tree; the job's totals keep counting."
  (declare (ignore tr))
  (setf (jobs-job-tree-root j) (jobs-lease-pid l)
        (jobs-job-tree-start j) 0)
  (setf (fill-pointer (jobs-tree-members (jobs-job-tree j))) 0)
  (setf (jobs-job-unit j) (jobs-tree-unit l)))

(defun jobs-tracker-sample-tree (tr j now now-ns)
  (let ((tree (jobs-job-tree j)) (procs (jobs-proc-table-procs (jobs-tracker-table tr))))
    (when (zerop (jobs-job-tree-start j))
      (loop for p across procs
            do (when (= (jobs-proc-entry-pid p) (jobs-job-tree-root j))
                 (setf (jobs-job-tree-start j) (jobs-proc-entry-start-us p))))
      (when (zerop (jobs-job-tree-start j))
        (setf (jobs-job-alive j) nil)
        (return-from jobs-tracker-sample-tree)))
    (let* ((reader (jobs-tracker-reader tr))
           (ok (jobs-tree-sample tree procs (jobs-job-tree-root j) (jobs-job-tree-start j)
                                 (lambda (pid) (jobs-rusage-reader-read reader pid)))))
      (unless ok
        (setf (jobs-job-alive j) nil)
        (return-from jobs-tracker-sample-tree)))
    (setf (jobs-job-last-seen j) now)
    (let ((dt (if (> (jobs-job-prev-ns j) 0) (/ (f64 (- now-ns (jobs-job-prev-ns j))) 1d9) 0d0)))
      (setf (jobs-job-cpu-delta-us j) 0d0)
      ;; a root older than the grant (hold --pid of a shell): its earlier
      ;; CPU time is not the job's
      (when (null (jobs-job-cpu-base j))
        (let ((root-s (/ (f64 (jobs-job-tree-start j)) 1d6))
              (g (jobs-lease-granted (jobs-job-lease j))))
          (when (and (> g 0) (< root-s (- g 2)))
            (setf (jobs-job-life-base j) (cons (jobs-tree-u tree) (jobs-tree-s tree))))))
      (let ((user-us (floor (sat- (jobs-tree-u tree) (car (jobs-job-life-base j))) 1000))
            (sys-us (floor (sat- (jobs-tree-s tree) (cdr (jobs-job-life-base j))) 1000)))
        (jobs-tracker-record-cpu tr j now dt (make-jobs-cpu :usage (+ user-us sys-us) :user user-us :system sys-us)))
      (jobs-tracker-record-mem tr j now (jobs-tree-mem tree))
      (jobs-tracker-record-io tr j now dt (cons (jobs-tree-rd tree) (jobs-tree-wr tree)))
      (when (jobs-tree-has-e tree)
        (let ((e0 (jobs-job-prev-e j)))
          (when (and e0 (> dt 0))
            (let ((ej (/ (f64 (sat- (jobs-tree-e tree) e0)) 1d9)))
              (incf (jobs-job-e-cpu-j j) ej)
              (jobs-tracker-record tr j now +jobs-s-w+ (jobs-round-int (* (/ ej dt) 10))))))
        (setf (jobs-job-prev-e j) (jobs-tree-e tree)))
      (setf (jobs-job-prev-ns j) now-ns))))

(defun jobs-read-fd (fd buf)
  "The bytes read from FD at offset 0 into BUF (their count), or nil."
  (and (>= fd 0) (zcatch (sys-pread-all fd buf) nil)))

(defun jobs-tracker-sample-job (tr j now-ns)
  (let* ((buf (make-octets 4096))
         (fds (jobs-job-fds j))
         (dt (if (> (jobs-job-prev-ns j) 0) (/ (f64 (- now-ns (jobs-job-prev-ns j))) 1d9) 0d0))
         (now (sys-now)))
    (setf (jobs-job-cpu-delta-us j) 0d0)
    (let ((n (jobs-read-fd (svref fds 0) buf)))
      (unless n
        (setf (jobs-job-alive j) nil)
        (return-from jobs-tracker-sample-job))
      (setf (jobs-job-last-seen j) now)
      (jobs-tracker-record-cpu tr j now dt (jobs-cpu-of (parse-parse-cpu-stat buf n))))
    (flet ((u64-of (n) (parse-parse-u64 (trim (octets->bstr buf 0 n) '(#\Space #\Newline)))))
      (let* ((n (jobs-read-fd (svref fds 1) buf)) (cur (and n (u64-of n))))
        (when cur (jobs-tracker-record-mem tr j now cur)))
      (let* ((n (jobs-read-fd (svref fds 2) buf)) (pk (and n (u64-of n))))
        (when pk (setf (jobs-job-mem-peak j) (max (jobs-job-mem-peak j) pk)))))
    (let ((n (jobs-read-fd (svref fds 3) buf)))
      (when n
        (multiple-value-bind (r w) (parse-parse-io-stat buf n)
          (jobs-tracker-record-io tr j now dt (cons r w)))))
    (dotimes (k 3)
      (let ((n (jobs-read-fd (svref fds (+ 4 k)) buf)))
        (when n
          (let ((v (parse-pressure-some-us (parse-parse-pressure buf n))))
            (when v
              (unless (svref (jobs-job-psi-base j) k) (setf (svref (jobs-job-psi-base j) k) v))
              (let ((p (svref (jobs-job-prev-psi j) k)))
                (when (and p (> dt 0))
                  (jobs-tracker-record tr j now (+ +jobs-s-psi-cpu+ k)
                                       (jobs-round-int (zmin 100d0 (/ (f64 (sat- v p)) (* dt 1d4)))))))
              (setf (svref (jobs-job-prev-psi j) k) v
                    (svref (jobs-job-psi-us j) k) v))))))
    (setf (jobs-job-prev-ns j) now-ns)))

(defun jobs-tracker-record-cpu (tr j now dt cs)
  "Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline."
  (unless (jobs-job-cpu-base j) (setf (jobs-job-cpu-base j) cs))
  (let ((p (jobs-job-prev-cpu j)))
    (when (and p (> dt 0))
      (let* ((du (f64 (sat- (jobs-cpu-usage cs) (jobs-cpu-usage p))))
             (cores (/ (/ du 1d6) dt)))
        (setf (jobs-job-cpu-delta-us j) du)
        (jobs-tracker-record tr j now +jobs-s-cpu+ (jobs-round-int (* cores 100)))
        (jobs-tracker-record tr j now +jobs-s-cpu-sys+
                             (jobs-round-int (* (/ (/ (f64 (sat- (jobs-cpu-system cs) (jobs-cpu-system p))) 1d6) dt) 100)))
        (setf (jobs-job-cores-max j) (zmax (jobs-job-cores-max j) cores))
        (let ((b (sys-clamp-usize (zmin 255d0 (zround (* cores 4))) 255)))
          (incf (aref (jobs-job-hist j) b)))
        (setf (aref (jobs-job-spark j) (jobs-job-spark-head j)) (f32 cores))
        (setf (jobs-job-spark-head j) (mod (1+ (jobs-job-spark-head j)) 60)))))
  (setf (jobs-job-prev-cpu j) cs
        (jobs-job-cpu j) cs))

(defun jobs-tracker-record-mem (tr j now cur)
  "Memory in use now (bytes): the mem series, average and peak."
  (jobs-tracker-record tr j now +jobs-s-mem+ (ash cur -20))
  (incf (jobs-job-mem-sum j) (f64 cur))
  (setf (jobs-job-mem-n j) (u64 (1+ (jobs-job-mem-n j))))
  (setf (jobs-job-mem-peak j) (max (jobs-job-mem-peak j) cur)))

(defun jobs-tracker-record-io (tr j now dt io)
  "Cumulative disk bytes read and written: the io.r and io.w series."
  (unless (jobs-job-io-base j) (setf (jobs-job-io-base j) io))
  (let ((p (jobs-job-prev-io j)))
    (when (and p (> dt 0))
      (jobs-tracker-record tr j now +jobs-s-io-r+
                           (sys-sat-i64 (parse-sig (/ (/ (f64 (sat- (car io) (car p))) 1024) dt) 2)))
      (jobs-tracker-record tr j now +jobs-s-io-w+
                           (sys-sat-i64 (parse-sig (/ (/ (f64 (sat- (cdr io) (cdr p))) 1024) dt) 2)))))
  (setf (jobs-job-prev-io j) io
        (jobs-job-io j) io))

(defun jobs-tracker-sample-gpu (tr col now)
  "Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup.
NVML per-process queries cost ~1.5 ms each, so they run every 10 s and the
values are held in between (also skipped when no job is running)."
  (unless +sys-is-linux+ (return-from jobs-tracker-sample-gpu))
  (let ((nv (or (collect-collector-nv col) (return-from jobs-tracker-sample-gpu)))
        (jobs (jobs-tracker-jobs tr)))
    (when (and (some #'jobs-job-alive jobs) (>= (- now (jobs-tracker-last-gpu-query tr)) +jobs-gpu-every+))
      (setf (jobs-tracker-last-gpu-query tr) now)
      (loop for j across jobs
            do (setf (jobs-job-vram-now j) 0 (jobs-job-sm-now j) 0d0 (jobs-job-sm-seen j) nil))
      (dotimes (d (nvml-nvml-n nv))
        (let ((pt (jobs-cpu-ns)))
          (let ((ps (nvml-nvml-processes nv d 256)))
            (setf pt (jobs-mark 6 pt))
            (loop for p across ps
                  do (let ((ji (jobs-tracker-job-of-pid tr (nvml-process-info-pid p))))
                       (when ji
                         (let ((j (aref jobs ji)) (m (nvml-process-info-used-gpu-memory p)))
                           (when (< m (ash 1 50))
                             (setf (jobs-job-vram-now j) (+ (jobs-job-vram-now j) m))))))))
          (setf pt (jobs-mark 6 pt))
          (let ((ps (nvml-nvml-process-util nv d 256)))
            (jobs-mark 7 pt)
            ;; several samples per pid are possible: average them per pid
            (loop for k from 0 below (length ps)
                  for u = (aref ps k)
                  do (unless (loop for e from 0 below k
                                   thereis (= (nvml-process-util-pid (aref ps e)) (nvml-process-util-pid u)))
                       (let ((sum 0d0) (cnt 0d0))
                         (loop for e from k below (length ps)
                               do (when (= (nvml-process-util-pid (aref ps e)) (nvml-process-util-pid u))
                                    (incf sum (f64 (nvml-process-util-sm-util (aref ps e))))
                                    (incf cnt 1d0)))
                         (let ((ji (jobs-tracker-job-of-pid tr (nvml-process-util-pid u))))
                           (when ji
                             (let ((j (aref jobs ji)))
                               (incf (jobs-job-sm-now j) (/ sum cnt))
                               (setf (jobs-job-sm-seen j) t))))))))))
      (loop for j across jobs do (setf (jobs-job-sm-now j) (zmin (jobs-job-sm-now j) 100d0))))
    (loop for j across jobs
          do (when (jobs-job-alive j)
               (setf (jobs-job-vram-peak j) (max (jobs-job-vram-peak j) (jobs-job-vram-now j)))
               (when (jobs-job-sm-seen j)
                 (incf (jobs-job-sm-sum j) (jobs-job-sm-now j))
                 (setf (jobs-job-sm-n j) (u64 (1+ (jobs-job-sm-n j))))
                 (when (> (jobs-job-sm-now j) 0) (incf (jobs-job-gpu-active-s j) (f64 +jobs-interval+))))))))

(defun jobs-tracker-job-of-pid (tr pid)
  "The index of the live job whose unit name occurs in PID's cgroup path.
Zig matches the unit as a substring of the path (so `a.service` also
claims `xa.service`); kept for parity."
  (let* ((text (or (sys-read-small (zfmt "/proc/{d}/cgroup" pid) 1024) (return-from jobs-tracker-job-of-pid nil)))
         (cg (or (parse-cgroup-v2-path text) (return-from jobs-tracker-job-of-pid nil))))
    (position-if (lambda (j) (and (jobs-job-alive j) (search (jobs-job-unit j) cg))) (jobs-tracker-jobs tr))))

(defun jobs-tracker-record (tr j now s v)
  (when (>= now (+ (jobs-job-block-start j) (* +jobs-block-slots+ +jobs-interval+)))
    (jobs-tracker-flush-block tr j)
    (jobs-job-clear-block j (- now (mod now +jobs-interval+))))
  (when (< now (jobs-job-block-start j)) (return-from jobs-tracker-record))
  (let ((slot (floor (- now (jobs-job-block-start j)) +jobs-interval+)))
    (setf (aref (jobs-job-block j) s slot) (max (1+ +min-i32+) (min +max-i32+ v))
          (jobs-job-block-used j) t
          (aref (jobs-job-last j) s) (clamp-i64 v))))

;;; ------------------------------------------------------------ files

(defun jobs-day-start (ts) (- ts (mod ts 86400)))

(defun jobs-append-file (path data)
  "Append DATA to PATH (created 0600) and fsync; nil when it cannot."
  (let ((fd (zcatch (sys-open-flags path (logior sb-posix:o-wronly sb-posix:o-creat sb-posix:o-append) #o600) nil)))
    (when fd
      (unwind-protect
           (when (zcatch (progn (sys-write-all fd data) t) nil)
             (sys-fsync fd)
             t)
        (sys-close fd)))))

(defun jobs-frame (payload-buf)
  "u32 length, u32 CRC-32, payload."
  (let ((p (codec-buf-items payload-buf)) (f (make-codec-buf)))
    (codec-buf-int f 4 (length p))
    (codec-buf-int f 4 (store-crc32 p))
    (codec-buf-bytes f p)
    (codec-buf-items f)))

(defun jobs-tracker-flush-block (tr j)
  "Append the job's current block to jobs/<day>.vjs (framed, CRC-checked)."
  (unless (jobs-job-block-used j) (return-from jobs-tracker-flush-block))
  (let ((p (make-codec-buf)))
    (unless (zcatch (progn (jobs-encode-block p (jobs-tracker-scratch tr) (jobs-lease-id (jobs-job-lease j))
                                              (jobs-job-unit j) (jobs-job-block-start j) (jobs-job-block j))
                           t)
                    nil)
      (return-from jobs-tracker-flush-block))
    (let ((path (or (jobs-z (zfmt "{s}/{d}.vjs" (jobs-tracker-jobs-dir tr) (jobs-day-start (jobs-job-block-start j))))
                    (return-from jobs-tracker-flush-block))))
      (when (jobs-append-file path (jobs-frame p))
        (setf (jobs-job-block-used j) nil)))))

(defun jobs-tracker-finish (tr j now)
  (jobs-tracker-flush-block tr j)
  (jobs-tracker-close-job tr j)
  (let ((b (make-codec-buf)))
    (jobs-summary-json b j now)
    (codec-buf-byte b 10)
    (let ((path (jobs-z (zfmt "{s}/{s}.jsonl" (jobs-tracker-jobs-dir tr) (jobs-month-name now)))))
      (when path (jobs-append-file path (codec-buf-items b))))))

(defun jobs-tracker-persist (tr now)
  "Persist live accumulators so a daemon restart keeps job energy and peaks."
  (declare (ignore now))
  (let ((b (make-codec-buf)))
    (loop for j across (jobs-tracker-jobs tr)
          do (when (jobs-job-alive j)
               (let ((line (zfmt "{s} {d} {d:.3} {d:.3} {d:.3} {d} {d} {d:.1} {d} {d:.1}\n"
                                 (jobs-job-unit j) (jobs-job-start j) (jobs-job-e-cpu-j j) (jobs-job-e-gpu-j j)
                                 (jobs-job-cores-max j) (jobs-job-mem-peak j) (jobs-job-vram-peak j)
                                 (jobs-job-sm-sum j) (jobs-job-sm-n j) (jobs-job-gpu-active-s j))))
                 ;; Zig formats into 512 bytes and skips a line that does not fit
                 (when (<= (length line) 512) (codec-buf-bytes b line)))))
    (zcatch (sys-write-atomic (jobs-tracker-jobs-dir tr) "live.state" (codec-buf-items b)) nil)))

(defun jobs-tracker-restore (tr j)
  (let* ((path (or (jobs-z (zfmt "{s}/live.state" (jobs-tracker-jobs-dir tr))) (return-from jobs-tracker-restore)))
         (data (or (zcatch (sys-read-file path (ash 1 20)) nil) (return-from jobs-tracker-restore))))
    (dolist (line (split-scalar data #\Newline))
      (let ((f (remove "" (split-scalar line #\Space) :test #'string=)))
        (when (and f (string= (first f) (jobs-job-unit j)))
          (pop f)
          (flet ((tok () (or (pop f) "0")))
            (let ((st (zcatch (zparse-int (tok) :i64) (jobs-job-start j))))
              (when (sys-sane-time st) (setf (jobs-job-start j) st)))
            (setf (jobs-job-e-cpu-j j) (zcatch (zparse-float (tok)) 0d0)
                  (jobs-job-e-gpu-j j) (zcatch (zparse-float (tok)) 0d0)
                  (jobs-job-cores-max j) (zcatch (zparse-float (tok)) 0d0)
                  (jobs-job-mem-peak j) (zcatch (zparse-int (tok) :u64) 0)
                  (jobs-job-vram-peak j) (zcatch (zparse-int (tok) :u64) 0)
                  (jobs-job-sm-sum j) (zcatch (zparse-float (tok)) 0d0)
                  (jobs-job-sm-n j) (zcatch (zparse-int (tok) :u64) 0)
                  (jobs-job-gpu-active-s j) (zcatch (zparse-float (tok)) 0d0)))
          (return))))))

(defun jobs-tracker-retention (tr now)
  (let* ((dir (jobs-tracker-jobs-dir tr))
         (cutoff (i64-sat now (config-config-jobs-retention (jobs-tracker-cfg tr))))
         (names '()))
    (dolist (name (jobs-dir-names dir))
      (block one
        (let ((old nil) (n (length name)))
          (cond ((ends-with name ".vjs")
                 (let ((s (zcatch (zparse-int (subseq name 0 (- n 4)) :i64) (return-from one))))
                   (setf old (< (i64+sat s 86400) cutoff))))
                ((and (ends-with name ".jsonl") (= n 13))
                 ;; YYYY-MM.jsonl: drop when the whole month is past the cutoff
                 (let* ((y (zcatch (zparse-int (subseq name 0 4) :i32) (return-from one)))
                        (m (zcatch (zparse-int (subseq name 5 7) :i32) (return-from one)))
                        (month-end (jobs-month-start (if (= m 12) (1+ y) y) (if (= m 12) 1 (1+ m)))))
                   (setf old (< month-end cutoff)))))
          (when (and old (< n 64)) (push name names)))))
    (dolist (name (nreverse names))
      (let ((p (jobs-z (bstr-concat dir "/" name))))
        (when p (sys-unlink p))))))

;;; ------------------------------------------------------------ API

(defun jobs-tracker-write-json (tr out since)
  "JSON for the 'j' request: live jobs plus summaries ended since SINCE."
  (let ((now (sys-now)) (first t))
    (codec-buf-bytes out "{\"live\":[")
    (loop for j across (jobs-tracker-jobs tr)
          do (when (jobs-job-alive j)
               (unless first (codec-buf-byte out 44))
               (setf first nil)
               (jobs-live-json out j now)))
    (codec-buf-bytes out "],\"done\":[")
    (when (> since 0) (jobs-append-summaries (jobs-tracker-jobs-dir tr) since out))
    ;; agent-coord is optional: say whether its state file exists
    (let* ((p (jobs-z (zfmt "{s}/state.json" (config-config-agent-coord-dir (jobs-tracker-cfg tr)))))
           (found (and p (sys-mtime-ns p) t)))
      (codec-buf-bytes out (if found "],\"agent_coord\":true}" "],\"agent_coord\":false}")))
    nil))

(defun jobs-tracker-series (tr key)
  "Series of one job (by lease id or unit) as a query result."
  (let ((live nil))
    (loop for j across (jobs-tracker-jobs tr)
          do (when (or (string= (jobs-lease-id (jobs-job-lease j)) key) (string= (jobs-job-unit j) key))
               (setf live j)))
    (let ((res (jobs-read-job-series (jobs-tracker-jobs-dir tr) key (if live (jobs-job-start live) 0))))
      (when (and live (jobs-job-block-used live))
        (dotimes (s +jobs-ns+)
          (store-result-add-raw-slots res s (jobs-job-block-start live) +jobs-interval+
                                      (jobs-block-column (jobs-job-block live) s)
                                      (aref +jobs-series-scales+ s))))
      res)))

;;; ---------------------------------------------------------------- encoding helpers

(defun jobs-block-column (block s)
  "Series S of BLOCK as i64 slots (+missing+ for empty ones)."
  (let ((v (make-array +jobs-block-slots+ :element-type '(signed-byte 64))))
    (dotimes (i +jobs-block-slots+ v)
      (let ((x (aref block s i)))
        (setf (aref v i) (if (= x +min-i32+) +missing+ x))))))

(defun jobs-encode-block (p scratch lease unit start block)
  (codec-buf-str p lease)
  (codec-buf-str p unit)
  (codec-buf-int p 8 start)
  (codec-buf-int p 4 +jobs-interval+)
  (codec-buf-int p 4 +jobs-block-slots+)
  (codec-buf-varint p +jobs-ns+)
  (dotimes (s +jobs-ns+)
    (codec-buf-str p (aref +jobs-series-names+ s))
    (codec-buf-varint p (aref +jobs-series-scales+ s))
    (encode-column scratch p (jobs-block-column block s))))

(defstruct jobs-frame-iter (data (make-octets 0) :type octets) (pos 0 :type index))

(defun jobs-frame-iter-next (f)
  "(values start end) of the next CRC-valid payload in the data, or nil."
  (let* ((d (jobs-frame-iter-data f)) (pos (jobs-frame-iter-pos f)) (n (length d)))
    (when (< (- n pos) 8) (return-from jobs-frame-iter-next nil))
    (let ((len (ldb (byte 32 0) (read-u64le-safe d pos)))
          (crc (ldb (byte 32 0) (read-u64le-safe d (+ pos 4)))))
      (when (> len (- n pos 8)) (return-from jobs-frame-iter-next nil))
      (let ((s (+ pos 8)))
        (unless (= (store-crc32 d s (+ s len)) crc) (return-from jobs-frame-iter-next nil))
        (setf (jobs-frame-iter-pos f) (+ s len))
        (values s (+ s len))))))

(defun read-u64le-safe (d p)
  "Up to 8 little-endian bytes at P (fewer near the end of D)."
  (let ((v 0))
    (loop for i from (min 7 (- (length d) p 1)) downto 0 do (setf v (logior (ash v 8) (aref d (+ p i)))))
    v))

;;; Block starts this far from 0 are always accepted; see jobs-read-job-series.
(defconstant +jobs-far-time+ (ash 1 40))

(defun jobs-read-job-series (dir key start-hint)
  "Read every block of job KEY from jobs/*.vjs into a store-result at 2 s steps."
  (let ((files '()) (blocks '()))
    (dolist (name (jobs-dir-names dir))
      (when (ends-with name ".vjs")
        (let ((d (zcatch (zparse-int (subseq name 0 (- (length name) 4)) :i64) nil)))
          (when (and d (sys-sane-time d) (not (and (> start-hint 0) (< (+ d 86400) start-hint))))
            (push d files)))))
    (setf files (sort files #'<))
    (dolist (d files)
      (let* ((path (or (jobs-z (zfmt "{s}/{d}.vjs" dir d)) (zfail "NameTooLong")))
             (data (zcatch (sys-read-file-octets path (ash 1 30)) nil)))
        (when data
          (let ((it (make-jobs-frame-iter :data data)))
            (loop
              (multiple-value-bind (s e) (jobs-frame-iter-next it)
                (unless s (return))
                (let ((r (make-codec-reader data s e)))
                  (block one
                    (let ((lease (zcatch (codec-reader-str r) (return-from one)))
                          (unit (zcatch (codec-reader-str r) (return-from one))))
                      (unless (or (string= lease key) (string= unit key)) (return-from one))
                      (let ((st (zcatch (codec-reader-int r 8 t) (return-from one))))
                        ;; a CRC-valid block with an absurd start would overflow below
                        (unless (sys-sane-time st) (return-from one))
                        (push (cons st (subseq data s e)) blocks)))))))))))
    (setf blocks (nreverse blocks))
    ;; time range, keeping at most ~4000 buckets
    (flet ((range (keep)
             (let ((lo +max-i64+) (hi +min-i64+))
               (dolist (b blocks)
                 (when (funcall keep (car b))
                   (setf lo (min lo (car b)) hi (max hi (+ (car b) (* +jobs-block-slots+ +jobs-interval+))))))
               (when (and (> start-hint 0) (sys-sane-time start-hint) (funcall keep start-hint))
                 (setf lo (min lo (- start-hint (mod start-hint +jobs-interval+)))
                       hi (max hi (+ (sys-now) +jobs-interval+))))
               (when (> lo hi) (setf lo 0 hi +jobs-interval+))
               (values lo hi (max +jobs-interval+ (floor (+ (- hi lo) 3999) 4000))))))
      (multiple-value-bind (lo hi step) (range (constantly t))
        ;; Zig's u32 step cast panics when the span passes ~2^44 s (a
        ;; CRC-valid block or restored start near 2^61): drop times beyond
        ;; 2^40 s then, as the Go port does
        (when (> step (- +max-u32+ 1))
          (multiple-value-setq (lo hi step)
            (range (lambda (x) (< (- +jobs-far-time+) x +jobs-far-time+))))
          (setf blocks (remove-if-not (lambda (b) (< (- +jobs-far-time+) (car b) +jobs-far-time+)) blocks)))
        (let* ((aligned (+ step (mod (- +jobs-interval+ (mod step +jobs-interval+)) +jobs-interval+)))
               (res (store-new-result +jobs-series-names+ lo hi aligned "job"))
               (col (make-array +jobs-block-slots+ :element-type '(signed-byte 64)))
               (scratch (make-codec-scratch)))
          (loop for s across (store-result-series res)
                for i from 0
                do (setf (store-series-result-scale s) (aref +jobs-series-scales+ i)))
          (dolist (b blocks)
            (let ((r (make-codec-reader (cdr b))))
              (block one
                (zcatch (codec-reader-str r) (return-from one))
                (zcatch (codec-reader-str r) (return-from one))
                (let ((st (zcatch (codec-reader-int r 8 t) (return-from one)))
                      (iv (zcatch (codec-reader-int r 4) (return-from one)))
                      (n (zcatch (codec-reader-int r 4) (return-from one))))
                  (unless (and (= n +jobs-block-slots+) (= iv +jobs-interval+)) (return-from one))
                  (let ((ns (zcatch (codec-reader-varint r) (return-from one))))
                    (dotimes (k ns)
                      (let* ((name (zcatch (codec-reader-str r) (return)))
                             (scale (zcatch (codec-reader-varint r) (return))))
                        (unless (zcatch (progn (decode-column r col +jobs-block-slots+ scratch) t) nil) (return))
                        (unless (or (zerop scale) (> scale +max-u32+))
                          (let ((si (position name +jobs-series-names+ :test #'string=)))
                            (when si (store-result-add-raw-slots res si st iv col scale)))))))))))
          res)))))

(defun jobs-leases-slice (data)
  "The text of the top-level \"leases\": [...] array of agent-coord's state.json."
  (let* ((key "\"leases\"")
         (at (or (search key data) (return-from jobs-leases-slice nil)))
         (i (+ at (length key)))
         (n (length data)))
    (loop while (and (< i n) (char/= (char data i) #\[))
          do (unless (member (char data i) '(#\Space #\: #\Newline #\Tab #\Return))
               (return-from jobs-leases-slice nil))
             (incf i))
    (let ((start i) (depth 0) (in-str nil))
      (loop while (< i n)
            do (let ((ch (char data i)))
                 (cond (in-str
                        (cond ((char= ch #\\) (incf i))
                              ((char= ch #\") (setf in-str nil))))
                       ((char= ch #\") (setf in-str t))
                       ((member ch '(#\[ #\{)) (incf depth))
                       ((member ch '(#\] #\}))
                        (decf depth)
                        (when (zerop depth) (return-from jobs-leases-slice (subseq data start (1+ i)))))))
               (incf i))
      nil)))

(defun jobs-out-bytes (b s)
  "Append byte string S to B: a codec-buf, or any zwrite target (a
fill-pointer string, a sys-out, a stream)."
  (if (codec-buf-p b) (codec-buf-bytes b s) (zwrite b s)))

(defun jobs-out-byte (b c)
  (if (codec-buf-p b) (codec-buf-byte b c) (zwrite b (string (code-char c)))))

(defun jobs-json-str (b s)
  "S as a JSON string onto B (a codec-buf or a zwrite target)."
  (jobs-out-byte b 34)
  (loop for ch across s
        for c = (char-code ch)
        do (case c
             (34 (jobs-out-bytes b "\\\""))
             (92 (jobs-out-bytes b "\\\\"))
             (10 (jobs-out-bytes b "\\n"))
             (13 (jobs-out-bytes b "\\r"))
             (9 (jobs-out-bytes b "\\t"))
             (t (if (< c 32)
                    (jobs-out-bytes b (zfmt "\\u{x:0>4}" c))
                    (jobs-out-byte b c)))))
  (jobs-out-byte b 34))

(defmacro jobs-kv (b key fmt v)
  "`,\"key\":value`; a value longer than Zig's 128-byte buffer is \"0\"."
  (let ((bb (gensym)) (s (gensym)))
    `(let* ((,bb ,b) (,s (zfmt ,fmt ,v)))
       (codec-buf-byte ,bb 44)
       (jobs-json-str ,bb ,key)
       (codec-buf-byte ,bb 58)
       (codec-buf-bytes ,bb (if (> (length ,s) 128) "0" ,s)))))

(defun jobs-cores-p95 (j)
  (let ((n 0) (acc 0) (h (jobs-job-hist j)))
    (loop for x across h do (incf n x))
    (when (zerop n) (return-from jobs-cores-p95 0d0))
    (let ((target (floor (+ (* n 95) 99) 100)))
      (dotimes (i 256 (jobs-job-cores-max j))
        (incf acc (aref h i))
        (when (>= acc target) (return (/ (f64 i) 4)))))))

(defun jobs-common-json (b j now)
  (let ((l (jobs-job-lease j)))
    (codec-buf-bytes b "{\"v\":1,\"lease\":")
    (jobs-json-str b (jobs-lease-id l))
    (codec-buf-bytes b ",\"unit\":")
    (jobs-json-str b (jobs-job-unit j))
    (codec-buf-bytes b ",\"label\":")
    (jobs-json-str b (jobs-lease-label l))
    (codec-buf-bytes b ",\"as\":")
    (jobs-json-str b (jobs-lease-agent l))
    (codec-buf-bytes b ",\"repo\":")
    (jobs-json-str b (jobs-lease-repo l))
    (codec-buf-bytes b ",\"locks\":")
    (jobs-json-str b (jobs-lease-locks l))
    (jobs-kv b "start" "{d}" (jobs-job-start j))
    (jobs-kv b "wall" "{d}" (- now (jobs-job-start j)))
    (jobs-kv b "res_cores" "{d:.2}" (jobs-lease-cores l))
    (jobs-kv b "res_mem" "{d:.0}" (jobs-lease-mem l))
    (let* ((cpu (jobs-job-cpu j))
           (base (or (jobs-job-cpu-base j) cpu))
           (user-s (/ (f64 (sat- (jobs-cpu-user cpu) (jobs-cpu-user base))) 1d6))
           (sys-s (/ (f64 (sat- (jobs-cpu-system cpu) (jobs-cpu-system base))) 1d6))
           ;; CPU time since the cgroup was created when we saw it from the start
           (total-user (/ (f64 (jobs-cpu-user cpu)) 1d6))
           (total-sys (/ (f64 (jobs-cpu-system cpu)) 1d6))
           (wall (f64 (max (- now (jobs-job-start j)) 1))))
      (jobs-kv b "cpu_user_s" "{d:.1}" total-user)
      (jobs-kv b "cpu_sys_s" "{d:.1}" total-sys)
      (jobs-kv b "cpu_seen_s" "{d:.1}" (+ user-s sys-s))
      ;; without a grant time the cgroup may predate what we saw: use observed CPU only
      (jobs-kv b "cores_avg" "{d:.2}"
               (if (> (jobs-lease-granted l) 0)
                   (/ (+ total-user total-sys) wall)
                   (/ (+ user-s sys-s) (f64 (max (- now (jobs-job-seen-start j)) 1))))))
    (jobs-kv b "cores_p95" "{d:.2}" (jobs-cores-p95 j))
    (jobs-kv b "cores_max" "{d:.2}" (jobs-job-cores-max j))
    (jobs-kv b "mem_peak" "{d}" (jobs-job-mem-peak j))
    (jobs-kv b "mem_avg" "{d:.0}" (if (> (jobs-job-mem-n j) 0) (/ (jobs-job-mem-sum j) (f64 (jobs-job-mem-n j))) 0d0))
    (jobs-kv b "io_r" "{d}" (car (jobs-job-io j)))
    (jobs-kv b "io_w" "{d}" (cdr (jobs-job-io j)))
    (if (jobs-job-tree j)
        ;; macOS process trees: no pressure, no per-process GPU
        (dolist (k '("psi_cpu_s" "psi_mem_s" "psi_io_s" "vram_peak" "sm_avg" "gpu_active_s"))
          (jobs-kv b k "{s}" "null"))
        (let ((psi (jobs-job-psi-us j)))
          (jobs-kv b "psi_cpu_s" "{d:.1}" (/ (f64 (svref psi 0)) 1d6))
          (jobs-kv b "psi_mem_s" "{d:.1}" (/ (f64 (svref psi 1)) 1d6))
          (jobs-kv b "psi_io_s" "{d:.1}" (/ (f64 (svref psi 2)) 1d6))
          (jobs-kv b "vram_peak" "{d}" (jobs-job-vram-peak j))
          (jobs-kv b "sm_avg" "{d:.1}" (if (> (jobs-job-sm-n j) 0) (/ (jobs-job-sm-sum j) (f64 (jobs-job-sm-n j))) 0d0))
          (jobs-kv b "gpu_active_s" "{d:.0}" (jobs-job-gpu-active-s j))))
    (jobs-kv b "e_cpu_wh" "{d:.3}" (/ (jobs-job-e-cpu-j j) 3600))
    (jobs-kv b "e_gpu_wh" "{d:.3}" (/ (jobs-job-e-gpu-j j) 3600))
    (jobs-kv b "e_wh" "{d:.3}" (/ (+ (jobs-job-e-cpu-j j) (jobs-job-e-gpu-j j)) 3600))))

(defun jobs-summary-json (b j now)
  (jobs-common-json b j now)
  (jobs-kv b "end" "{d}" now)
  (codec-buf-byte b 125))

(defun jobs-live-json (b j now)
  (jobs-common-json b j now)
  (codec-buf-bytes b ",\"now\":{")
  (let ((first t))
    (dotimes (s +jobs-ns+)
      (let ((v (aref (jobs-job-last j) s)))
        (unless (= v +missing+)
          (unless first (codec-buf-byte b 44))
          (setf first nil)
          (jobs-json-str b (aref +jobs-series-names+ s))
          (let ((txt (zfmt ":{d}" (/ (f64 v) (f64 (aref +jobs-series-scales+ s))))))
            (codec-buf-bytes b (if (> (length txt) 64) "0" txt)))))))
  (codec-buf-bytes b "},\"spark\":[")
  (dotimes (i 60)
    (when (> i 0) (codec-buf-byte b 44))
    (let ((x (aref (jobs-job-spark j) (mod (+ (jobs-job-spark-head j) i) 60))))
      (if (nanp x)
          (codec-buf-bytes b "null")
          ;; Zig formats into 32 bytes: a value that does not fit is null
          (let ((s (zfmt "{d:.2}" x)))
            (codec-buf-bytes b (if (> (length s) 32) "null" s))))))
  (codec-buf-bytes b "]}"))

(defun jobs-grant-time (granted now)
  "Unix time of a lease's grant (a float from state.json), or NOW when it is
missing or not a plausible time."
  (if (not (> granted 0))
      now
      (let ((tm (sys-sat-i64 granted)))
        (if (sys-sane-time tm) tm now))))

;;; Latest time monthName handles: the end of year 9999. Larger times (a
;;; client's `since`) would overflow the u16 year and loop for a long time.
(defconstant +jobs-max-month-ts+ 253402300799)

(defun jobs-month-name (ts)
  (let* ((days (floor (max 0 (min ts +jobs-max-month-ts+)) 86400))
         ;; civil from days (Howard Hinnant)
         (z (+ days 719468))
         (era (floor z 146097))
         (doe (- z (* era 146097)))
         (yoe (floor (- doe (floor doe 1460) (- (floor doe 36524)) (floor doe 146096)) 365))
         (doy (- doe (- (+ (* 365 yoe) (floor yoe 4)) (floor yoe 100))))
         (mp (floor (+ (* 5 doy) 2) 153))
         (m (if (< mp 10) (+ mp 3) (- mp 9)))
         (y (+ yoe (* era 400) (if (<= m 2) 1 0))))
    (zfmt "{d:0>4}-{d:0>2}" y m)))

(defun jobs-month-start (y m)
  ;; days from civil (Howard Hinnant)
  (let* ((yy (if (<= m 2) (1- y) y))
         (era (floor yy 400))
         (yoe (- yy (* era 400)))
         (mp (mod (+ m 9) 12))
         (doy (floor (+ (* 153 mp) 2) 5))
         (doe (+ (* yoe 365) (floor yoe 4) (- (floor yoe 100)) doy)))
    (* (+ (* era 146097) doe -719468) 86400)))

(defun jobs-append-summaries (dir since out)
  "Append summary objects (comma-separated) ended at or after SINCE to OUT
(a codec-buf or a zwrite target)."
  (let ((names (remove-if-not (lambda (n) (and (= (length n) 13) (ends-with n ".jsonl"))) (jobs-dir-names dir)))
        (since-month (jobs-month-name since))
        (first t))
    ;; directory order depends on the filesystem: sort for stable output
    (setf names (sort names #'string<))
    (dolist (name names)
      (unless (string< (subseq name 0 7) since-month)
        (let* ((path (or (jobs-z (bstr-concat dir "/" name)) (zfail "NameTooLong")))
               (data (zcatch (sys-read-file path (ash 256 20)) nil)))
          (when data
            (dolist (line (split-scalar data #\Newline))
              (let ((n (length line)))
                (when (and (>= n 2) (char= (char line 0) #\{) (char= (char line (1- n)) #\}))
                  (let ((e (search "\"end\":" line)))
                    (when e
                      (let ((k (+ e 6)))
                        (loop while (and (< k n) (or (ascii-digit-p (char line k)) (char= (char line k) #\-)))
                              do (incf k))
                        (let ((end (zcatch (zparse-int (subseq line (+ e 6) k) :i64) nil)))
                          (when (and end (>= end since))
                            (unless first (jobs-out-byte out 44))
                            (setf first nil)
                            (jobs-out-bytes out line)))))))))))))
    nil))

;;; ---------------------------------------------------------------- JSON

;;; std.json.parseFromSliceLeaky(std.json.Value, ...) with default options:
;;; strict RFC 8259 (UTF-8 validated, unpaired \u surrogates refused), a
;;; duplicate object key is DuplicateField. Iterative, so deep nesting
;;; cannot exhaust the stack. Values: :null, :true, :false, an integer
;;; (fits i64), a double (finite float form), (:number-string . text),
;;; a byte string, (:array . vector), (:object . equal hash table).

(defun jobs-json-parse (text)
  (declare (type string text))
  (let ((i 0) (n (length text)) (stack '()))
    (declare (type fixnum i n))
    (labels ((fail () (zfail "SyntaxError"))
             (c () (if (< i n) (char-code (char text i)) -1))
             (ws () (loop while (and (< i n) (member (char text i) '(#\Space #\Tab #\Newline #\Return)))
                          do (incf i)))
             (lit (s v)
               (let ((e (+ i (length s))))
                 (unless (and (<= e n) (string= text s :start1 i :end1 e)) (fail))
                 (setf i e) v))
             (hex4 ()
               (when (> (+ i 4) n) (fail))
               (let ((v 0))
                 (dotimes (k 4 v)
                   (let ((d (digit-char-p (char text (+ i k)) 16)))
                     (unless d (fail))
                     (setf v (+ (* v 16) d))))
                 (incf i 4)
                 v))
             (cont (lo hi)
               (let ((b (c)))
                 (unless (<= lo b hi) (fail))
                 (incf i)))
             (str ()
               (incf i)                 ; the quote
               (let ((out (make-array 16 :element-type 'character :adjustable t :fill-pointer 0)))
                 (loop
                   (let ((b (c)))
                     (cond ((< b 0) (fail))
                           ((= b 34) (incf i) (return (coerce out 'simple-string)))
                           ((< b 32) (fail))
                           ((= b 92)
                            (incf i)
                            (let ((e (c)))
                              (incf i)
                              (case e
                                (34 (vector-push-extend #\" out))
                                (92 (vector-push-extend #\\ out))
                                (47 (vector-push-extend #\/ out))
                                (98 (vector-push-extend (code-char 8) out))
                                (102 (vector-push-extend (code-char 12) out))
                                (110 (vector-push-extend (code-char 10) out))
                                (114 (vector-push-extend (code-char 13) out))
                                (116 (vector-push-extend (code-char 9) out))
                                (117
                                 (let ((cp (hex4)))
                                   (cond ((<= #xD800 cp #xDBFF)
                                          (unless (and (< (1+ i) n) (char= (char text i) #\\) (char= (char text (1+ i)) #\u))
                                            (fail))
                                          (incf i 2)
                                          (let ((lo (hex4)))
                                            (unless (<= #xDC00 lo #xDFFF) (fail))
                                            (setf cp (+ #x10000 (ash (- cp #xD800) 10) (- lo #xDC00)))))
                                         ((<= #xDC00 cp #xDFFF) (fail)))
                                   (loop for ch across (utf8-char cp) do (vector-push-extend ch out))))
                                (t (fail)))))
                           ((< b 128) (vector-push-extend (code-char b) out) (incf i))
                           (t
                            (let ((s i))
                              (incf i)
                              (cond ((<= #xC2 b #xDF) (cont #x80 #xBF))
                                    ((= b #xE0) (cont #xA0 #xBF) (cont #x80 #xBF))
                                    ((or (<= #xE1 b #xEC) (<= #xEE b #xEF)) (cont #x80 #xBF) (cont #x80 #xBF))
                                    ((= b #xED) (cont #x80 #x9F) (cont #x80 #xBF))
                                    ((= b #xF0) (cont #x90 #xBF) (cont #x80 #xBF) (cont #x80 #xBF))
                                    ((<= #xF1 b #xF3) (cont #x80 #xBF) (cont #x80 #xBF) (cont #x80 #xBF))
                                    ((= b #xF4) (cont #x80 #x8F) (cont #x80 #xBF) (cont #x80 #xBF))
                                    (t (fail)))
                              (loop for k from s below i do (vector-push-extend (char text k) out)))))))))
             (digits ()
               (let ((s i))
                 (loop while (and (< i n) (digit-char-p (char text i))) do (incf i))
                 (when (= s i) (fail))))
             (num ()
               (let ((s i))
                 (when (= (c) 45) (incf i))
                 (cond ((= (c) 48) (incf i))
                       ((<= 49 (c) 57) (digits))
                       (t (fail)))
                 (when (= (c) 46) (incf i) (digits))
                 (when (member (c) '(101 69))
                   (incf i)
                   (when (member (c) '(43 45)) (incf i))
                   (digits))
                 (let ((sl (subseq text s i)))
                   (if (or (string= sl "-0") (find-if (lambda (ch) (find ch ".eE")) sl))
                       (let ((f (zparse-float sl)))
                         (if (finitep f) f (cons :number-string sl)))
                       (let ((v (parse-integer sl)))
                         (if (typep v 'i64) v (cons :number-string sl)))))))
             (after-value ()
               ;; a value must be followed by a delimiter (Zig's scanner)
               (let ((b (c)))
                 (unless (or (< b 0) (member b '(32 9 10 13 44 93 125))) (fail)))))
      (let ((value nil))
        (loop
          ;; one value
          (ws)
          (let ((b (c)) (complete t))
            (cond ((= b 123)            ; {
                   (incf i) (ws)
                   (if (= (c) 125)
                       (progn (incf i) (setf value (cons :object (make-hash-table :test 'equal))))
                       (progn
                         (unless (= (c) 34) (fail))
                         (let ((k (str)))
                           (ws)
                           (unless (= (c) 58) (fail))
                           (incf i)
                           (push (list :object (make-hash-table :test 'equal) k) stack)
                           (setf complete nil)))))
                  ((= b 91)             ; [
                   (incf i) (ws)
                   (if (= (c) 93)
                       (progn (incf i) (setf value (cons :array (vector))))
                       (progn (push (list :array (jobs-new-vec)) stack) (setf complete nil))))
                  ((= b 34) (setf value (str)))
                  ((= b 116) (setf value (lit "true" :true)))
                  ((= b 102) (setf value (lit "false" :false)))
                  ((= b 110) (setf value (lit "null" :null)))
                  ((or (= b 45) (<= 48 b 57)) (setf value (num)))
                  (t (fail)))
            (when complete
              (after-value)
              ;; hand the value to its containers
              (loop
                (when (null stack)
                  (ws)
                  (unless (= i n) (fail))
                  (return-from jobs-json-parse value))
                (let ((top (first stack)))
                  (if (eq (first top) :array)
                      (vector-push-extend value (second top))
                      (let ((h (second top)))
                        (when (nth-value 1 (gethash (third top) h)) (zfail "DuplicateField"))
                        (setf (gethash (third top) h) value)))
                  (ws)
                  (let ((d (c)))
                    (cond ((= d 44)
                           (incf i)
                           (when (eq (first top) :object)
                             (ws)
                             (unless (= (c) 34) (fail))
                             (setf (third top) (str))
                             (ws)
                             (unless (= (c) 58) (fail))
                             (incf i))
                           (return))    ; parse the next value
                          ((and (= d 93) (eq (first top) :array))
                           (incf i) (pop stack)
                           (setf value (cons :array (coerce (second top) 'simple-vector)))
                           (after-value))
                          ((and (= d 125) (eq (first top) :object))
                           (incf i) (pop stack)
                           (setf value (cons :object (second top)))
                           (after-value))
                          (t (fail)))))))))))))
