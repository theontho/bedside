;;;; collect.lisp: platform collector selection (port of zig/src/collect.zig).
;;;;
;;;; Zig's `Collector` is a type alias for collect_linux.Linux or
;;;; collect_macos.Mac; here every method dispatches at read time to the
;;;; platform's functions. The Shared readings for the job tracker are
;;;; reached through collect-collector-shared and the collect-shared-*
;;;; accessors (each platform has its own struct).

(in-package :vitals)

(defun collect-collector-init (reg)
  #+linux (collect-linux-linux-init reg)
  #+darwin (collect-macos-mac-init reg)
  #+win32 (collect-windows-win-init reg)
  #-(or linux darwin win32) (progn reg (error "vitals supports Linux, macOS and Windows")))

(defun collect-collector-deinit (col)
  #+linux (collect-linux-linux-deinit col)
  #+darwin (collect-macos-mac-deinit col)
  #+win32 (collect-windows-win-deinit col))

(defun collect-collector-sample (col s)
  #+linux (collect-linux-linux-sample col s)
  #+darwin (collect-macos-mac-sample col s)
  #+win32 (collect-windows-win-sample col s))

(defun collect-collector-info (col out)
  #+linux (collect-linux-linux-info col out)
  #+darwin (collect-macos-mac-info col out)
  #+win32 (collect-windows-win-info col out))

(defun collect-collector-sensor-list (col out s)
  #+linux (collect-linux-linux-sensor-list col out s)
  #+darwin (collect-macos-mac-sensor-list col out s)
  #+win32 (collect-windows-win-sensor-list col out s))

(defun collect-collector-shared (col)
  #+linux (collect-linux-linux-shared col)
  #+darwin (collect-macos-mac-shared col)
  #+win32 (collect-windows-win-shared col))

(defun collect-collector-nv (col)
  "The loaded NVML (Linux), or nil."
  #+linux (collect-linux-linux-nv col)
  #+(or darwin win32) (progn col nil))

(defun collect-shared-dt-s (sh)
  #+linux (collect-linux-shared-dt-s sh) #+darwin (collect-macos-shared-dt-s sh) #+win32 (collect-windows-shared-dt-s sh))
(defun collect-shared-busy-us (sh)
  #+linux (collect-linux-shared-busy-us sh) #+darwin (collect-macos-shared-busy-us sh) #+win32 (collect-windows-shared-busy-us sh))
(defun collect-shared-pkg-w (sh)
  #+linux (collect-linux-shared-pkg-w sh) #+darwin (collect-macos-shared-pkg-w sh) #+win32 (collect-windows-shared-pkg-w sh))
(defun collect-shared-gpu-w (sh)
  "A vector of +nvml-max-devs+ watts or nil."
  #+linux (collect-linux-shared-gpu-w sh) #+darwin (collect-macos-shared-gpu-w sh) #+win32 (collect-windows-shared-gpu-w sh))
