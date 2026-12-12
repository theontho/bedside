;;;; nvml.lisp: NVIDIA Management Library through dlopen("libnvidia-ml.so.1")
;;;; (port of zig/src/nvml.zig). No process is ever spawned. Every symbol is
;;;; optional except init/count/handle. Functions are called through their
;;;; dlsym pointers with alien-funcall; out-parameters go through one small
;;;; foreign scratch block per loaded library.

(in-package :vitals)

(defconstant +nvml-max-devs+ 8)

;;; nvmlProcessInfo_t (v2/v3 layout): pid u32, used_gpu_memory u64,
;;; gpu_instance_id u32, compute_instance_id u32 (24 bytes).
(defstruct nvml-process-info
  (pid 0 :type u32) (used-gpu-memory 0 :type u64)
  (gpu-instance-id 0 :type u32) (compute-instance-id 0 :type u32))

;;; nvmlProcessUtilizationSample_t: pid u32, timestamp u64, sm/mem/enc/dec
;;; util u32 (32 bytes).
(defstruct nvml-process-util
  (pid 0 :type u32) (timestamp 0 :type u64) (sm-util 0 :type u32)
  (mem-util 0 :type u32) (enc-util 0 :type u32) (dec-util 0 :type u32))

(defstruct nvml-stats
  (util nil) (mem-util nil) (mem-used nil) (mem-total nil) (power-w nil) (limit-w nil)
  (temp nil) (sm-mhz nil) (mem-mhz nil) (reasons nil) (fan nil) (pstate nil) (energy-mj nil))

(defstruct (nvml-nvml (:constructor %make-nvml-nvml))
  lib
  ;; the F struct of Zig, flattened: function pointers (SAPs) or nil
  f-init f-shutdown f-count f-handle f-name f-util f-mem f-power f-limit f-temp
  f-clock f-reasons f-fan f-pstate f-energy f-compute f-graphics f-putil
  (devs (make-array +nvml-max-devs+ :initial-element nil) :type simple-vector)
  (names (make-array +nvml-max-devs+ :initial-element "") :type simple-vector)
  (n 0 :type fixnum)
  (last-putil-ts (make-array +nvml-max-devs+ :element-type '(unsigned-byte 64) :initial-element 0)
   :type (simple-array (unsigned-byte 64) (*)))
  ;; 64 bytes of foreign memory for out-parameters (never freed while loaded)
  (scratch nil))

#-win32
(sb-alien:define-alien-routine ("madvise" %nvml-madvise) sb-alien:int
  (addr sb-alien:unsigned-long) (len sb-alien:unsigned-long) (advice sb-alien:int))

;;; Calls through a function pointer. TYPE is the alien function type.
(defmacro nvml-call (fptr (&rest arg-types) &rest args)
  `(sb-alien:alien-funcall
    (sb-alien:sap-alien ,fptr (function sb-alien:int ,@arg-types))
    ,@args))

(defun nvml-nvml-sym (lib name)
  (sys-dlsym lib name))

(defun nvml-nvml-load ()
  "Load NVML and list its devices. Without a usable device (the library is
installed but there is no NVIDIA GPU, or init fails) NVML is shut down
and unloaded again: its init leaves ~18 MiB resident."
  ;; no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
  ;; first, which stays mapped after dlclose
  (unless (nvml-nvml-driver-loaded "/proc/driver/nvidia/version")
    (return-from nvml-nvml-load nil))
  (let ((lib #+win32 (win-load-library-a "nvml.dll")
             #-win32 (%dlopen "libnvidia-ml.so.1" 1))) ; RTLD_LAZY
    (when (zerop (sb-sys:sap-int lib)) (return-from nvml-nvml-load nil))
    (let ((nv (%make-nvml-nvml :lib lib))
          (inited nil))
      (or (zcatch (nvml-nvml-load-from nv (lambda () (setf inited t))) nil)
          (progn
            (when (and inited (nvml-nvml-f-shutdown nv))
              (nvml-call (nvml-nvml-f-shutdown nv) ()))
            (when (nvml-nvml-scratch nv)
              (sb-alien:free-alien (nvml-nvml-scratch nv))
              (setf (nvml-nvml-scratch nv) nil))
            (sys-dlclose lib)
            nil)))))

(defun nvml-nvml-load-from (nv on-init)
  (let ((lib (nvml-nvml-lib nv)))
    (macrolet ((req (slot name) `(setf (,slot nv) (or (nvml-nvml-sym lib ,name) (zfail "NoNvml"))))
               (opt (slot name &optional alt)
                 `(setf (,slot nv) (or (nvml-nvml-sym lib ,name) ,(and alt `(nvml-nvml-sym lib ,alt))))))
      (req nvml-nvml-f-init "nvmlInit_v2")
      (req nvml-nvml-f-count "nvmlDeviceGetCount_v2")
      (req nvml-nvml-f-handle "nvmlDeviceGetHandleByIndex_v2")
      (opt nvml-nvml-f-shutdown "nvmlShutdown")
      (opt nvml-nvml-f-name "nvmlDeviceGetName")
      (opt nvml-nvml-f-util "nvmlDeviceGetUtilizationRates")
      (opt nvml-nvml-f-mem "nvmlDeviceGetMemoryInfo")
      (opt nvml-nvml-f-power "nvmlDeviceGetPowerUsage")
      (opt nvml-nvml-f-limit "nvmlDeviceGetEnforcedPowerLimit")
      (opt nvml-nvml-f-temp "nvmlDeviceGetTemperature")
      (opt nvml-nvml-f-clock "nvmlDeviceGetClockInfo")
      (opt nvml-nvml-f-reasons "nvmlDeviceGetCurrentClocksEventReasons" "nvmlDeviceGetCurrentClocksThrottleReasons")
      (opt nvml-nvml-f-fan "nvmlDeviceGetFanSpeed")
      (opt nvml-nvml-f-pstate "nvmlDeviceGetPerformanceState")
      (opt nvml-nvml-f-energy "nvmlDeviceGetTotalEnergyConsumption")
      (opt nvml-nvml-f-compute "nvmlDeviceGetComputeRunningProcesses_v3" "nvmlDeviceGetComputeRunningProcesses_v2")
      (opt nvml-nvml-f-graphics "nvmlDeviceGetGraphicsRunningProcesses_v3" "nvmlDeviceGetGraphicsRunningProcesses_v2")
      (opt nvml-nvml-f-putil "nvmlDeviceGetProcessUtilization"))
    (unless (zerop (nvml-call (nvml-nvml-f-init nv) ())) (zfail "NoNvml"))
    (funcall on-init)
    (setf (nvml-nvml-scratch nv) (sb-alien:make-alien (sb-alien:unsigned 8) 128))
    (let ((sc (sb-alien:alien-sap (nvml-nvml-scratch nv))))
      (setf (sb-sys:sap-ref-32 sc 0) 0)
      (unless (zerop (nvml-call (nvml-nvml-f-count nv) (sb-sys:system-area-pointer) sc)) (zfail "NoNvml"))
      (let ((count (sb-sys:sap-ref-32 sc 0)))
        (loop for i from 0 below count
              while (< (nvml-nvml-n nv) +nvml-max-devs+)
              do (setf (sb-sys:sap-ref-64 sc 0) 0)
                 (when (zerop (nvml-call (nvml-nvml-f-handle nv) (sb-alien:unsigned-int sb-sys:system-area-pointer) i sc))
                   (let ((h (sb-sys:sap-ref-sap sc 0))
                         (name "NVIDIA GPU"))
                     (setf (svref (nvml-nvml-devs nv) (nvml-nvml-n nv)) h)
                     (when (nvml-nvml-f-name nv)
                       (let ((buf (make-octets 96)))
                         (when (zerop (sb-sys:with-pinned-objects (buf)
                                        (nvml-call (nvml-nvml-f-name nv)
                                                   (sb-sys:system-area-pointer sb-sys:system-area-pointer sb-alien:unsigned-int)
                                                   h (sb-sys:vector-sap buf) 96)))
                           (setf name (octets->bstr buf 0 (or (position 0 buf) 96))))))
                     (setf name (nvml-nvml-strip (nvml-nvml-strip name "NVIDIA ") "GeForce "))
                     (setf (svref (nvml-nvml-names nv) (nvml-nvml-n nv)) (sys-utf8-prefix name 63))
                     (incf (nvml-nvml-n nv)))))))
    (when (zerop (nvml-nvml-n nv)) (zfail "NoNvml"))
    nv))

(defun nvml-nvml-page-out-init-memory ()
  "nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
again. Ask the kernel to page those anonymous mappings out (MADV_PAGEOUT,
Linux 5.4+): contents are preserved in swap/zram, where zero pages cost
nothing. Without swap this is a no-op."
  (unless +sys-is-linux+ (return-from nvml-nvml-page-out-init-memory 0))
  ;; read the whole map: a cut table could end in the middle of the NVIDIA
  ;; mappings
  (let ((maps (zcatch (sys-read-file "/proc/self/maps" (ash 64 20)) nil))
        (prev-nv nil)
        (total 0))
    (unless maps (return-from nvml-nvml-page-out-init-memory 0))
    (dolist (l (split-scalar maps #\Newline))
      (block line
        (let* ((range (subseq l 0 (or (position #\Space l) (length l))))
               (path (nvml-nvml-maps-path l))
               (dash (position #\- range)))
          (when dash
            (let ((lo (zcatch (zparse-int (subseq range 0 dash) :u64 16) nil))
                  (hi (zcatch (zparse-int (subseq range (1+ dash)) :u64 16) nil)))
              (unless (and lo hi) (return-from line))
              (when (and (zerop (length path)) prev-nv (>= (- hi lo) (ash 1 20)))
                #-win32
                (when (zerop (%nvml-madvise lo (- hi lo) 21))
                  (incf total (- hi lo))))
              (setf prev-nv (or (search "libnvidia-ml" path) (search "libcuda" path))))))))
    total))

(defun nvml-nvml-driver-loaded (path)
  (if (not +sys-is-linux+) t (sys-exists path)))

(defun nvml-nvml-maps-path (line)
  "The path of a /proc/self/maps line: everything after the five fields
(address, perms, offset, dev, inode), spaces included."
  (let ((i 0) (n (length line)))
    (dotimes (k 5)
      (loop while (and (< i n) (char= (char line i) #\Space)) do (incf i))
      (loop while (and (< i n) (char/= (char line i) #\Space)) do (incf i)))
    (loop while (and (< i n) (char= (char line i) #\Space)) do (incf i))
    (subseq line i)))

(defun nvml-nvml-strip (s prefix)
  (if (starts-with s prefix) (subseq s (length prefix)) s))

(defun nvml-nvml-dev-name (nv i)
  (svref (nvml-nvml-names nv) i))

(defun nvml-nvml-read (nv i slow)
  "Read device I. SLOW also reads the rarely changing, expensive fields
(fan: ~0.5 ms CPU; limit, pstate); the energy counter is never read per
sample because it costs ~4 ms of CPU per call on recent drivers."
  (let ((h (svref (nvml-nvml-devs nv) i))
        (sc (sb-alien:alien-sap (nvml-nvml-scratch nv)))
        (s (make-nvml-stats)))
    (macrolet ((call1 (slot) ; f(dev, *out) == 0
                 `(zerop (nvml-call (,slot nv) (sb-sys:system-area-pointer sb-sys:system-area-pointer) h sc))))
      (when (nvml-nvml-f-util nv)
        (when (call1 nvml-nvml-f-util)
          (setf (nvml-stats-util s) (sb-sys:sap-ref-32 sc 0)
                (nvml-stats-mem-util s) (sb-sys:sap-ref-32 sc 4))))
      (when (nvml-nvml-f-mem nv)
        (when (call1 nvml-nvml-f-mem)
          ;; total free used
          (setf (nvml-stats-mem-used s) (sb-sys:sap-ref-64 sc 16)
                (nvml-stats-mem-total s) (sb-sys:sap-ref-64 sc 0))))
      (when (and (nvml-nvml-f-power nv) (call1 nvml-nvml-f-power))
        (setf (nvml-stats-power-w s) (/ (f64 (sb-sys:sap-ref-32 sc 0)) 1000d0)))
      (when (and slow (nvml-nvml-f-limit nv) (call1 nvml-nvml-f-limit))
        (setf (nvml-stats-limit-w s) (/ (f64 (sb-sys:sap-ref-32 sc 0)) 1000d0)))
      (when (and (nvml-nvml-f-temp nv)
                 (zerop (nvml-call (nvml-nvml-f-temp nv) (sb-sys:system-area-pointer sb-alien:int sb-sys:system-area-pointer) h 0 sc)))
        (setf (nvml-stats-temp s) (sb-sys:sap-ref-32 sc 0)))
      (when (nvml-nvml-f-clock nv)
        (when (zerop (nvml-call (nvml-nvml-f-clock nv) (sb-sys:system-area-pointer sb-alien:int sb-sys:system-area-pointer) h 1 sc))
          (setf (nvml-stats-sm-mhz s) (sb-sys:sap-ref-32 sc 0))) ; NVML_CLOCK_SM
        (when (zerop (nvml-call (nvml-nvml-f-clock nv) (sb-sys:system-area-pointer sb-alien:int sb-sys:system-area-pointer) h 2 sc))
          (setf (nvml-stats-mem-mhz s) (sb-sys:sap-ref-32 sc 0)))) ; NVML_CLOCK_MEM
      (when (nvml-nvml-f-reasons nv)
        (setf (sb-sys:sap-ref-64 sc 0) 0)
        (when (call1 nvml-nvml-f-reasons)
          (setf (nvml-stats-reasons s) (sb-sys:sap-ref-64 sc 0))))
      (when slow
        (when (and (nvml-nvml-f-fan nv) (call1 nvml-nvml-f-fan))
          (setf (nvml-stats-fan s) (sb-sys:sap-ref-32 sc 0)))
        (when (nvml-nvml-f-pstate nv)
          (setf (sb-sys:sap-ref-32 sc 0) 0)
          (when (call1 nvml-nvml-f-pstate)
            (setf (nvml-stats-pstate s) (sb-sys:signed-sap-ref-32 sc 0))))))
    s))

(defun nvml-nvml-processes (nv i &optional (cap 256))
  "Processes using device I (compute and graphics), VRAM in bytes: a
vector of nvml-process-info (Zig fills a caller's buffer of CAP entries)."
  (let ((n 0)
        (buf (sb-alien:make-alien (sb-alien:unsigned 8) (* 24 (max cap 1))))
        (sc (sb-alien:alien-sap (nvml-nvml-scratch nv))))
    (unwind-protect
         (let ((p (sb-alien:alien-sap buf)))
           (dolist (f (list (nvml-nvml-f-compute nv) (nvml-nvml-f-graphics nv)))
             (when f
               (let ((cnt (- cap n)))
                 (setf (sb-sys:sap-ref-32 sc 0) cnt)
                 ;; trust the driver's count only up to the room it was given
                 (when (and (> cnt 0)
                            (zerop (nvml-call f (sb-sys:system-area-pointer sb-sys:system-area-pointer sb-sys:system-area-pointer)
                                              (svref (nvml-nvml-devs nv) i) sc (sb-sys:sap+ p (* 24 n)))))
                   (incf n (min (sb-sys:sap-ref-32 sc 0) (- cap n)))))))
           (let ((out (make-array n)))
             (dotimes (k n out)
               (let ((o (* 24 k)))
                 (setf (svref out k)
                       (make-nvml-process-info :pid (sb-sys:sap-ref-32 p o)
                                               :used-gpu-memory (sb-sys:sap-ref-64 p (+ o 8))
                                               :gpu-instance-id (sb-sys:sap-ref-32 p (+ o 16))
                                               :compute-instance-id (sb-sys:sap-ref-32 p (+ o 20))))))))
      (sb-alien:free-alien buf))))

(defun nvml-nvml-process-util (nv i &optional (cap 256))
  "Per-process SM utilization samples since the previous call: a vector of
nvml-process-util."
  (let ((f (nvml-nvml-f-putil nv)))
    (unless f (return-from nvml-nvml-process-util (vector)))
    (let ((buf (sb-alien:make-alien (sb-alien:unsigned 8) (* 32 (max cap 1))))
          (sc (sb-alien:alien-sap (nvml-nvml-scratch nv))))
      (unwind-protect
           (let ((p (sb-alien:alien-sap buf)))
             (setf (sb-sys:sap-ref-32 sc 0) cap)
             (unless (zerop (nvml-call f (sb-sys:system-area-pointer sb-sys:system-area-pointer sb-sys:system-area-pointer
                                                                     (sb-alien:unsigned 64))
                                       (svref (nvml-nvml-devs nv) i) p sc (aref (nvml-nvml-last-putil-ts nv) i)))
               (return-from nvml-nvml-process-util (vector)))
             (let* ((cnt (min (sb-sys:sap-ref-32 sc 0) cap))
                    (out (make-array cnt))
                    (newest (aref (nvml-nvml-last-putil-ts nv) i)))
               (dotimes (k cnt)
                 (let* ((o (* 32 k))
                        (u (make-nvml-process-util :pid (sb-sys:sap-ref-32 p o)
                                                   :timestamp (sb-sys:sap-ref-64 p (+ o 8))
                                                   :sm-util (sb-sys:sap-ref-32 p (+ o 16))
                                                   :mem-util (sb-sys:sap-ref-32 p (+ o 20))
                                                   :enc-util (sb-sys:sap-ref-32 p (+ o 24))
                                                   :dec-util (sb-sys:sap-ref-32 p (+ o 28)))))
                   (setf newest (max newest (nvml-process-util-timestamp u)))
                   (setf (svref out k) u)))
               (setf (aref (nvml-nvml-last-putil-ts nv) i) newest)
               out))
        (sb-alien:free-alien buf)))))
