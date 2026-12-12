;;;; Tests for nvml.lisp (ports of zig/src/nvml.zig's tests).

(in-package :vitals)

(deftest nvml-maps-path-keeps-spaces ()
  ;; regression: the path was the sixth space-separated token, so
  ;; "/opt/my libs/libnvidia-ml.so.1" was cut to "/opt/my"
  (check= "/opt/my libs/libnvidia-ml.so.1"
          (nvml-nvml-maps-path "7f0000000000-7f0000100000 r-xp 00000000 08:01 1234                       /opt/my libs/libnvidia-ml.so.1"))
  (check= "" (nvml-nvml-maps-path "7f0000100000-7f0001300000 rw-p 00000000 00:00 0 "))
  (check= "" (nvml-nvml-maps-path "7f0000100000-7f0001300000 rw-p 00000000 00:00 0"))
  (check= "[heap]" (nvml-nvml-maps-path "55d0-55e0 rw-p 00000000 00:00 0      [heap]")))

(deftest nvml-load-without-driver-is-nil ()
  ;; macOS has no libnvidia-ml; a Linux box without the driver neither;
  ;; on Windows nvml.dll may be present if an NVIDIA GPU is installed.
  #+win32
  (let ((nv (nvml-nvml-load)))
    (when nv
      (check (> (nvml-nvml-n nv) 0))
      (when (nvml-nvml-f-shutdown nv)
        (nvml-call (nvml-nvml-f-shutdown nv) ()))
      (when (nvml-nvml-scratch nv)
        (sb-alien:free-alien (nvml-nvml-scratch nv)))
      (sys-dlclose (nvml-nvml-lib nv))))
  #-win32
  (unless (and +sys-is-linux+ (sys-exists "/proc/driver/nvidia/version"))
    (check (null (nvml-nvml-load)))))
