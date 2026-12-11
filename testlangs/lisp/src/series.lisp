;;;; series.lisp: series registry and naming conventions (port of zig/src/series.zig).

(in-package :vitals)

(defstruct series-series
  (name "" :type simple-string)
  (scale 1 :type u32))

(defstruct (series-registry (:constructor make-series-registry ()))
  (list (make-array 0 :adjustable t :fill-pointer 0) :type vector)
  ;; bumped whenever a series is added (clients resend the directory)
  (generation 0 :type u32))

(defun series-registry-count (r) (length (series-registry-list r)))

(defun series-registry-find (r name)
  (position name (series-registry-list r) :key #'series-series-name :test #'string=))

(defun series-registry-add (r name scale)
  "The id for NAME, adding it when new."
  (or (series-registry-find r name)
      (progn
        (vector-push-extend (make-series-series :name (coerce name 'simple-string) :scale scale)
                            (series-registry-list r))
        (setf (series-registry-generation r) (u32 (1+ (series-registry-generation r))))
        (1- (length (series-registry-list r))))))

(defmacro series-registry-add-fmt (r scale fmt &rest args)
  "Zig addFmt: the name is formatted into 128 bytes (NameTooLong past that)."
  (let ((name (gensym)))
    `(let ((,name (zfmt ,fmt ,@args)))
       (when (> (length ,name) 128) (zfail "NameTooLong"))
       (series-registry-add ,r ,name ,scale))))

(defun series-registry-get (r id) (aref (series-registry-list r) id))

;;; A sample: one value per registry id (+missing+ when not measured).
(defstruct (series-sample (:constructor make-series-sample ()))
  (time 0 :type i64)
  (vals (make-array 0 :element-type '(signed-byte 64) :adjustable t :fill-pointer 0) :type vector))

(defun series-sample-reset (s n tm)
  (let ((v (series-sample-vals s)))
    (when (< (array-dimension v 0) n) (adjust-array v n))
    (setf (fill-pointer v) n)
    (fill v +missing+))
  (setf (series-sample-time s) tm)
  nil)

(defun series-sample-set (s id v)
  (let ((vals (series-sample-vals s)))
    (loop while (>= id (length vals)) do (vector-push-extend +missing+ vals))
    (setf (aref vals id) v))
  nil)

(defun series-sample-set-f (s id scale v)
  "Store a real value: stored = round(v * scale), clamped to +-2e9."
  (let ((v (if (typep v 'double-float) v (f64 v))))
    (declare (type double-float v))
    (when (finitep v)
      (let ((x (* v (f64 scale))))
        (declare (type double-float x))
        (setf x (cond ((> x 2d9) 2d9) ((< x -2d9) -2d9) (t x)))
        ;; half away from zero, exactly: x - floor(x) is exact for |x| <= 2e9
        (let* ((a (abs x)) (r (floor a)))
          (declare (type fixnum r))
          (when (>= (- a r) 0.5d0) (incf r))
          (series-sample-set s id (if (minusp x) (- r) r)))))))

(defun series-sample-get (s id)
  (let ((vals (series-sample-vals s)))
    (if (< id (length vals)) (aref vals id) +missing+)))

;;; Units: :pct :mib :kibps :watts :celsius :count :mhz :load :ratio :mbytes :rpm :none

(defun series-unit-of (name)
  "Infer a display unit from a series name (docs/FORMAT.md, \"Series names\")."
  (flet ((sw (p) (starts-with name p)) (ew (p) (ends-with name p)) (eq* (p) (string= name p)))
    (cond ((or (sw "p.") (eq* "batt.w")) :watts)
          ((sw "fan.") :rpm)
          ((or (sw "t.") (ew ".temp")) :celsius)
          ((and (sw "n.") (or (ew ".rxtot") (ew ".txtot"))) :mib)
          ((eq* "cpu.mhz") :mhz)
          ((or (sw "n.") (and (sw "d.") (or (ew ".r") (ew ".w")))) :kibps)
          ((and (sw "d.") (ew ".u")) :pct)
          ((or (sw "mem.") (sw "swap.used") (sw "swap.total") (sw "zram.") (eq* "arc.size")) :mib)
          ((and (sw "g") (or (ew ".mem") (ew ".memt"))) :mib)
          ((and (sw "g") (or (ew ".pw") (ew ".pl"))) :watts)
          ((and (sw "g") (ew ".t")) :celsius)
          ((and (sw "g") (or (ew ".sm") (ew ".mclk"))) :mhz)
          ((or (eq* "load1") (eq* "load5") (eq* "load15")) :load)
          ((or (sw "cpu") (sw "c.") (sw "psi.") (eq* "arc.hit") (ew ".u") (ew ".mu") (eq* "batt")) :pct)
          (t :count))))

(defun series-unit-suffix (u)
  (case u
    (:pct "%") (:mib "MiB") (:kibps "KiB/s") (:watts "W") (:celsius "C")
    (:mhz "MHz") (:mbytes "MB") (:rpm "rpm") (t "")))

(defun series-default-threshold (name)
  "Default \"% time at or above\" thresholds for summary, or nil."
  (flet ((sw (p) (starts-with name p)) (ew (p) (ends-with name p)))
    (cond ((string= name "cpu") 90d0)
          ((string= name "t.cpu") 85d0)
          ((and (sw "g") (ew ".t")) 80d0)
          ((and (sw "g") (ew ".u")) 90d0)
          ((sw "psi.mem") 10d0)
          ((sw "psi.io") 20d0)
          ((and (sw "d.") (ew ".u")) 90d0))))
