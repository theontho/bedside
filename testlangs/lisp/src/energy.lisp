;;;; energy.lisp: whole-machine ("wall") power from the recorded series
;;;; (port of zig/src/energy.zig), shared by the TUI cost line, `summary`
;;;; and `export`. Rules, in order:
;;;;   1. p.wall (smart plug)                       -> measured at the wall
;;;;   2. p.sys  (macOS battery controller)         -> whole machine, DC side
;;;;   3. measured parts, estimated wall = (parts + baseline_watts) / psu_efficiency
;;;;      parts = p.apu, or p.cpu + p.gpu + p.ane + p.dram (Apple without
;;;;      battery telemetry), or p.pkg + every gN.pw / aN.pw.

(in-package :vitals)

;;; Method: :plug, :system or :estimate.

(defstruct energy-wall
  (w 0d0 :type double-float)
  (method :estimate :type keyword))

(defstruct energy-params
  (baseline-watts 30d0 :type double-float)
  (psu-efficiency 0.9d0 :type double-float))

(defun energy-wall (look names &optional (p (make-energy-params)))
  "LOOK is a function of a series name giving its real value (a double) or
nil (Zig: `look.get(name) ?f64`); NAMES lists the series present (to find
GPU power series). An ENERGY-WALL or nil."
  (let ((w (funcall look "p.wall")))
    (when w (return-from energy-wall (make-energy-wall :w w :method :plug))))
  (let ((w (funcall look "p.sys")))
    (when w (return-from energy-wall (make-energy-wall :w w :method :system))))
  (let ((parts nil))
    (let ((apu (funcall look "p.apu"))
          (cpu nil))
      (cond (apu (setf parts apu))
            ((setf cpu (funcall look "p.cpu"))
             (setf parts (+ cpu (or (funcall look "p.gpu") 0d0) (or (funcall look "p.ane") 0d0)
                            (or (funcall look "p.dram") 0d0))))
            (t
             (let ((pkg (funcall look "p.pkg")))
               (when pkg (setf parts pkg)))
             (map nil (lambda (n)
                        (when (energy-is-gpu-power n)
                          (let ((w (funcall look n)))
                            (when w (setf parts (+ (or parts 0d0) w))))))
                  names))))
    (when parts
      (make-energy-wall :w (/ (+ parts (energy-params-baseline-watts p))
                              (zmax (energy-params-psu-efficiency p) 0.1d0))
                        :method :estimate))))

(defun energy-is-gpu-power (n)
  "gN.pw (NVIDIA) and aN.pw (discrete AMD)."
  (and (>= (length n) 5)
       (or (char= (char n 0) #\g) (char= (char n 0) #\a))
       (ascii-digit-p (char n 1))
       (ends-with n ".pw")))

(defun energy-inputs (names)
  "The series `energy-wall` may read, for a query (Zig appends them to an
out list; here a fresh list in NAMES order)."
  (let ((fixed '("p.wall" "p.sys" "p.apu" "p.cpu" "p.gpu" "p.ane" "p.dram" "p.pkg")))
    (remove-if-not (lambda (n) (or (energy-is-gpu-power n) (member n fixed :test #'string=)))
                   (coerce names 'list))))

(defun energy-method-text (m)
  (ecase m
    (:plug "measured at the wall (smart plug)")
    (:system "whole machine (battery controller)")
    (:estimate "estimated: (measured parts + baseline) / PSU efficiency")))
