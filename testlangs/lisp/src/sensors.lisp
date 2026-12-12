;;;; sensors.lisp: sensor list for the sensors panel (port of zig/src/sensors.zig).
;;;;
;;;; Every temperature, fan, voltage, current and power reading the host
;;;; exposes, grouped, plus battery details. Read on demand (an `n` request)
;;;; and throttled; a few readings are also stored as series by the
;;;; collectors (temperatures, fans and battery power; see docs/PROTOCOL.md).
;;;; The text format is in docs/PROTOCOL.md (`n` / `N`).

(in-package :vitals)

;;; Group order for display. Unknown groups sort last.
(defparameter +sensors-groups+
  #("cpu" "gpu" "soc" "memory" "drives" "battery" "fans" "board" "power" "other" "voltage" "current"))

(defun sensors-group-rank (g)
  (or (position g +sensors-groups+ :test #'string=) (length +sensors-groups+)))

(defstruct sensors-entry
  (group "" :type string)
  (label "" :type string)
  (unit "" :type string)          ; C rpm V A W % mAh min cycles, or "" (count or text)
  (value nil)                     ; double or nil
  ;; upper bound for a meter: fan max rpm, critical temperature, design capacity
  (max nil)
  ;; non-numeric value (battery state)
  (text "" :type string))

(defun sensors-field (out s)
  (declare (type codec-buf out) (type string s))
  (loop for ch across s
        do (codec-buf-byte out (if (member ch '(#\Tab #\Newline #\Return)) 32 (char-code ch)))))

(defun sensors-fmt-val (unit v)
  "Zig fmtVal into a 48-byte buffer (\"-\" when it does not fit)."
  (let ((s (cond ((or (string= unit "V") (string= unit "A")) (zfmt "{d:.3}" v))
                 ((or (string= unit "W") (string= unit "C")) (zfmt "{d:.2}" v))
                 (t (zfmt "{d:.0}" v)))))
    (if (> (length s) 48) "-" s)))

(defun sensors-write-row (out group label unit value max)
  "group TAB label TAB unit TAB value [TAB max]; nothing when VALUE is
missing or not finite."
  (when (and value (finitep value))
    (let ((v (f64 value)))
      (sensors-field out group)
      (codec-buf-byte out 9)
      (sensors-field out label)
      (codec-buf-byte out 9)
      (sensors-field out unit)
      (codec-buf-byte out 9)
      (codec-buf-bytes out (sensors-fmt-val unit v))
      (when (and max (finitep max) (> max 0))
        (codec-buf-byte out 9)
        (codec-buf-bytes out (sensors-fmt-val unit (f64 max))))
      (codec-buf-byte out 10)))
  nil)

(defun sensors-write-text (out group label text)
  "A text value (unit empty): \"battery TAB State TAB TAB charging\"."
  (sensors-field out group)
  (codec-buf-byte out 9)
  (sensors-field out label)
  (codec-buf-bytes out (coerce '(#\Tab #\Tab) 'string))
  (sensors-field out text)
  (codec-buf-byte out 10)
  nil)

(defun sensors-parse (text max-rows)
  "Parse an `N` payload: `key=value` header lines up to an empty line, then
rows. Returns (values n rows) with at most MAX-ROWS entries (Zig fills the
caller's `rows` slice and returns n)."
  (let* ((lines (split-scalar text #\Newline))
         (rows (make-array 0 :adjustable t :fill-pointer 0))
         (n 0))
    ;; the header
    (loop while lines
          do (let ((line (pop lines)))
               (when (zerop (length line)) (return))))
    (dolist (line lines)
      (when (= n max-rows) (return))
      (unless (zerop (length line))
        (let ((f (split-scalar line #\Tab)))
          (when (>= (length f) 4)
            (let* ((v (fourth f))
                   (x (zcatch (zparse-float v) nil))
                   (e (make-sensors-entry :group (first f) :label (second f) :unit (third f))))
              (setf (sensors-entry-value e) (and x (finitep x) x))
              (unless (sensors-entry-value e) (setf (sensors-entry-text e) v))
              (when (fifth f)
                (setf (sensors-entry-max e) (zcatch (zparse-float (fifth f)) nil)))
              (vector-push-extend e rows)
              (incf n))))))
    (values n rows)))

;;; ---------------------------------------------------------------- battery

;;; Battery details (macOS AppleSmartBattery, Linux power_supply). Numbers
;;; are doubles or nil.
(defstruct sensors-battery
  (pct nil)
  (state "" :type string)               ; charging, discharging, full, not charging, on AC
  (cycles nil)
  (design-cycles nil)
  (health nil)                          ; % of design capacity
  (full-mah nil)
  (design-mah nil)
  (full-wh nil)
  (design-wh nil)
  (watts nil)                           ; + charging, - discharging
  (volts nil)
  (amps nil)
  (temp nil)
  (minutes nil)                         ; to empty (discharging) or to full (charging)
  (adapter-w nil))

(defun sensors-battery-write (b out)
  (let ((g "battery"))
    (sensors-write-row out g "Charge" "%" (sensors-battery-pct b) 100d0)
    (when (plusp (length (sensors-battery-state b)))
      (sensors-write-text out g "State" (sensors-battery-state b)))
    (sensors-write-row out g "Health" "%" (sensors-battery-health b) 100d0)
    (sensors-write-row out g "Cycles" "cycles" (sensors-battery-cycles b) (sensors-battery-design-cycles b))
    (sensors-write-row out g "Full charge" "mAh" (sensors-battery-full-mah b) (sensors-battery-design-mah b))
    (sensors-write-row out g "Full charge" "Wh" (sensors-battery-full-wh b) (sensors-battery-design-wh b))
    (sensors-write-row out g "Power" "W" (sensors-battery-watts b) nil)
    (sensors-write-row out g "Voltage" "V" (sensors-battery-volts b) nil)
    (sensors-write-row out g "Current" "A" (sensors-battery-amps b) nil)
    (sensors-write-row out g "Temperature" "C" (sensors-battery-temp b) nil)
    (sensors-write-row out g (if (and (sensors-battery-watts b) (> (sensors-battery-watts b) 0)) "Time to full" "Time left")
                       "min" (sensors-battery-minutes b) nil)
    (sensors-write-row out g "Adapter" "W" (sensors-battery-adapter-w b) nil))
  nil)

(defun sensors-parse-uevent (text)
  "Linux /sys/class/power_supply/<BAT>/uevent (POWER_SUPPLY_* lines)."
  (let ((b (make-sensors-battery))
        (st "") (en-now nil) (ch-now nil) (cur nil) (pw nil))
    (dolist (line (split-scalar text #\Newline))
      (let ((eq (position #\= line)))
        (when (and eq (starts-with line "POWER_SUPPLY_") (>= eq 13))
          (let* ((k (subseq line 13 eq))
                 (v (subseq line (1+ eq)))
                 (x (zcatch (zparse-float v) nil)))
            (flet ((k (s) (string= k s))
                   (div (d) (and x (/ x d))))
              (cond ((k "STATUS") (setf st v))
                    ((k "CAPACITY") (setf (sensors-battery-pct b) x))
                    ((k "CYCLE_COUNT") (setf (sensors-battery-cycles b) x))
                    ((k "ENERGY_FULL") (setf (sensors-battery-full-wh b) (div 1d6)))
                    ((k "ENERGY_FULL_DESIGN") (setf (sensors-battery-design-wh b) (div 1d6)))
                    ((k "ENERGY_NOW") (setf en-now (div 1d6)))
                    ((k "CHARGE_FULL") (setf (sensors-battery-full-mah b) (div 1d3)))
                    ((k "CHARGE_FULL_DESIGN") (setf (sensors-battery-design-mah b) (div 1d3)))
                    ((k "CHARGE_NOW") (setf ch-now (div 1d3)))
                    ((k "POWER_NOW") (setf pw (div 1d6)))
                    ((k "CURRENT_NOW") (setf cur (div 1d6)))
                    ((k "VOLTAGE_NOW") (setf (sensors-battery-volts b) (div 1d6)))
                    ((k "TEMP") (setf (sensors-battery-temp b) (div 10d0)))))))))
    (setf (sensors-battery-state b)
          (cond ((string= st "Charging") "charging")
                ((string= st "Discharging") "discharging")
                ((string= st "Full") "full")
                ((string= st "Not charging") "not charging")
                (t "")))
    (let ((sign (if (string= (sensors-battery-state b) "discharging") -1d0 1d0)))
      (when (and (null pw) cur (sensors-battery-volts b))
        (setf pw (* cur (sensors-battery-volts b))))
      (when pw (setf (sensors-battery-watts b) (* sign (abs pw))))
      (when cur (setf (sensors-battery-amps b) (* sign (abs cur)))))
    (let ((fw (sensors-battery-full-wh b)) (dw (sensors-battery-design-wh b))
          (fm (sensors-battery-full-mah b)) (dm (sensors-battery-design-mah b)))
      (cond ((and fw dw (> dw 0)) (setf (sensors-battery-health b) (/ (* 100 fw) dw)))
            ((and fm dm (> dm 0)) (setf (sensors-battery-health b) (/ (* 100 fm) dm)))))
    ;; time left from energy (or charge) and the current draw
    (let ((w (sensors-battery-watts b)))
      (when (and w (> (abs w) 0.05d0))
        (cond (en-now
               (let ((full (or (sensors-battery-full-wh b) en-now)))
                 (setf (sensors-battery-minutes b)
                       (/ (* 60 (if (< w 0) en-now (zmax (- full en-now) 0d0))) (abs w)))))
              (ch-now
               (let ((a (sensors-battery-amps b)))
                 (when (and a (> (abs a) 0.001d0))
                   (let ((full (or (sensors-battery-full-mah b) ch-now)))
                     (setf (sensors-battery-minutes b)
                           (/ (/ (* 60 (if (< a 0) ch-now (zmax (- full ch-now) 0d0))) 1000) (abs a))))))))))
    (if (and (zerop (length (sensors-battery-state b))) (null (sensors-battery-pct b)))
        (make-sensors-battery)
        b)))

;;; ---------------------------------------------------------------- Linux hwmon

(defun sensors-chip-group (name)
  "Group of an hwmon chip by its driver name."
  (flet ((sw (p) (starts-with name p)) (eq* (p) (string= name p)))
    (cond ((or (eq* "k10temp") (eq* "zenpower") (eq* "coretemp") (eq* "cpu_thermal") (sw "x86_pkg")) "cpu")
          ((or (eq* "amdgpu") (eq* "radeon") (eq* "nouveau") (eq* "i915") (eq* "xe")) "gpu")
          ((or (eq* "nvme") (eq* "drivetemp")) "drives")
          ((or (eq* "spd5118") (eq* "jc42")) "memory")
          ((or (sw "BAT") (eq* "battery")) "battery")
          ((or (sw "nct") (sw "it8") (sw "w83") (sw "f71") (sw "asus")
               (eq* "gigabyte_wmi") (eq* "dell_smm") (eq* "thinkpad") (sw "applesmc"))
           "board")
          (t "other"))))

(defun sensors-is-board-chip (name)
  "Motherboard (Super I/O, WMI, EC) temperatures make up `t.board`."
  (string= (sensors-chip-group name) "board"))

;;; Kind: :temp :fan :in :curr :power (Zig enum order).
(defparameter +sensors-kinds+ #(:temp :fan :in :curr :power))
(defparameter +sensors-kind-prefix+ #("temp" "fan" "in" "curr" "power"))
(defparameter +sensors-kind-unit+ #("C" "rpm" "V" "A" "W"))
(defparameter +sensors-kind-div+ (vector 1000d0 1d0 1000d0 1000d0 1d6))

(declaim (inline sensors-kind-index))
(defun sensors-kind-index (k)
  (ecase k (:temp 0) (:fan 1) (:in 2) (:curr 3) (:power 4)))

(defun sensors-hwmon-file (name)
  "\"temp3_input\" -> (values :temp 3); also power1_average. Nil when NAME
is not a reading."
  (let ((us (position #\_ name)))
    (unless us (return-from sensors-hwmon-file nil))
    (let ((suffix (subseq name (1+ us))))
      (unless (or (string= suffix "input") (string= suffix "average"))
        (return-from sensors-hwmon-file nil))
      (loop for p across +sensors-kind-prefix+
            for k from 0
            do (when (starts-with name p)
                 (let ((digits (if (<= (length p) us) (subseq name (length p) us) "")))
                   (when (plusp (length digits))
                     (let ((n (zcatch (zparse-int digits :u32) nil)))
                       (when n
                         (let ((kind (svref +sensors-kinds+ k)))
                           ;; power: prefer *_input, *_average only when no
                           ;; input exists (checked by the caller)
                           (when (and (string/= suffix "input") (not (eq kind :power)))
                             (return-from sensors-hwmon-file nil))
                           (return-from sensors-hwmon-file (values kind n)))))))))
      nil)))

(defun sensors-plausible (kind v)
  "A plausible reading (absent sensors report 0, -273 or huge values)."
  (ecase kind
    (:temp (and (> v -40) (< v 200) (/= v 0)))
    (:fan (and (>= v 0) (< v 30000)))
    (:in (and (> v -100) (< v 1000)))
    (:curr (and (> v -1000) (< v 1000)))
    (:power (and (>= v 0) (< v 5000)))))

(defstruct sensors-item
  (fd -1 :type fixnum)
  (kind :temp :type keyword)
  (group "" :type string)
  (label "" :type string)
  (max nil)
  (slow nil)                            ; nvme / drivetemp: device commands, every 10 s
  (board nil)
  ;; read periodically by the collector (t.board, fan.N)
  (stored nil)
  (value nil))

(defun sensors-item-label-str (i) (sensors-item-label i))

;;; Every hwmon reading (Linux), re-scanned every 60 s, read on demand at
;;; most every 2 s (drive sensors every 10 s).
(defstruct (sensors-hwmon (:constructor sensors-hwmon-init ()))
  (root "/sys/class/hwmon" :type string)
  (items (make-array 0 :adjustable t :fill-pointer 0) :type vector)
  (scan-ns 0 :type integer)
  (read-ns 0 :type integer)
  (slow-ns 0 :type integer)
  ;; readItem's 32-byte buffer, reused (the collector reads every tick)
  (rbuf (make-octets 32) :type octets))

(defun sensors-hwmon-close-all (h)
  (loop for it across (sensors-hwmon-items h) do (sys-close (sensors-item-fd it)))
  (setf (fill-pointer (sensors-hwmon-items h)) 0))

(defun sensors-hwmon-deinit (h)
  (sensors-hwmon-close-all h))

(defun sensors-hwmon-scan (h)
  (sensors-hwmon-close-all h)
  (multiple-value-bind (all ok) (sys-dir-names (sensors-hwmon-root h))
    (unless ok (return-from sensors-hwmon-scan nil))
    ;; at most 64 chips, names cut to 15 bytes (Zig's fixed buffers)
    (let ((names (loop for hw in all
                       for i from 0 below 64
                       collect (subseq hw 0 (min (length hw) 15)))))
      ;; hwmonN in numeric order, so the list order is stable
      (setf names (stable-sort names (lambda (x y)
                                       (if (/= (length x) (length y))
                                           (< (length x) (length y))
                                           (and (string< x y) t)))))
      (dolist (nb names) (sensors-hwmon-scan-chip h nb))))
  nil)

(defun sensors-hwmon-scan-chip (h hw)
  (let* ((root (sensors-hwmon-root h))
         (chip-raw (sys-read-small (zfmt "{s}/{s}/name" root hw) 64)))
    (unless chip-raw (return-from sensors-hwmon-scan-chip nil))
    (let* ((chip chip-raw)
           (group (sensors-chip-group chip)))
      ;; a drive's sensors are named after the drive (nvme0, sda)
      (cond ((string= chip "nvme")
             (let ((tgt #-win32 (ignore-errors (sb-posix:readlink (zfmt "{s}/{s}/device" root hw)))
                        #+win32 nil))
               (when (and tgt (plusp (length tgt)))
                 (let* ((tt (subseq tgt 0 (min (length tgt) 256)))
                        (slash (position #\/ tt :from-end t))
                        (base (subseq tt (if slash (1+ slash) 0))))
                   (when (starts-with base "nvme")
                     (setf chip (subseq base 0 (min (length base) 64))))))))
            ((string= chip "drivetemp")
             (multiple-value-bind (ents ok) (sys-dir-names (zfmt "{s}/{s}/device/block" root hw))
               (when (and ok ents)
                 (let ((disk (first ents)))
                   (setf chip (subseq disk 0 (min (length disk) 64))))))))
      (let* ((dir (zfmt "{s}/{s}" root hw))
             (files '())
             (nf 0))
        (sys-do-dir (f dir)
          (unless (or (= nf 128) (>= (length f) 24) (null (sensors-hwmon-file f)))
            (push f files)
            (incf nf)))
        (setf files (stable-sort (nreverse files)
                                 (lambda (a b)
                                   (multiple-value-bind (ka na) (sensors-hwmon-file a)
                                     (multiple-value-bind (kb nb) (sensors-hwmon-file b)
                                       (cond ((not (eq ka kb)) (< (sensors-kind-index ka) (sensors-kind-index kb)))
                                             ((/= na nb) (< na nb))
                                             ;; *_input before *_average
                                             (t (and (ends-with a "_input") (not (ends-with b "_input"))))))))))
        (let ((prev nil))
          (dolist (f files)
            (block one
              (multiple-value-bind (kind n) (sensors-hwmon-file f)
                ;; power: skip *_average when *_input of the same sensor exists
                (when (and (eq kind :power) (ends-with f "_average") prev)
                  (multiple-value-bind (pk pn) (sensors-hwmon-file prev)
                    (when (and (eq pk :power) (= pn n)) (return-from one))))
                (let* ((path (zfmt "{s}/{s}" dir f))
                       (fd (and (< (length path) 512) (zcatch (sys-open-read path) nil))))
                  (unless fd (return-from one))
                  (let* ((gpu (string= group "gpu"))
                         (item (make-sensors-item
                                :fd fd :kind kind
                                :group (if (and (eq kind :fan) (not gpu))
                                           "fans"
                                           (case kind
                                             (:in (if gpu group "voltage"))
                                             (:curr (if gpu group "current"))
                                             (t group))))))
                    (setf (sensors-item-board item) (and (string= group "board") (eq kind :temp)))
                    (setf (sensors-item-slow item) (string= group "drives"))
                    (setf (sensors-item-stored item)
                          (or (sensors-item-board item)
                              (and (eq kind :fan) (string= (sensors-item-group item) "fans"))))
                    (let* ((ki (sensors-kind-index kind))
                           (pre (svref +sensors-kind-prefix+ ki))
                           (lpath (zfmt "{s}/{s}{d}_label" dir pre n))
                           (lab (and (< (length lpath) 512) (sys-read-small lpath 64)))
                           (text (if lab
                                     (if (plusp (length lab))
                                         (let ((s (zfmt "{s} {s}" chip lab))) (if (> (length s) 64) chip s))
                                         chip)
                                     (let ((s (zfmt "{s} {s}{d}" chip pre n))) (if (> (length s) 64) chip s)))))
                      (setf (sensors-item-label item) (sys-utf8-prefix text 64))
                      (let* ((div (svref +sensors-kind-div+ ki))
                             (max-name (ecase kind (:temp "crit") ((:fan :in :curr) "max") (:power "cap")))
                             (mpath (zfmt "{s}/{s}{d}_{s}" dir pre n max-name))
                             (ms (and (< (length mpath) 512) (sys-read-small mpath 32))))
                        (when ms
                          (let ((m (zcatch (zparse-float ms) nil)))
                            (when (and m (> m 0)) (setf (sensors-item-max item) (/ m div)))))))
                    (vector-push-extend item (sensors-hwmon-items h))))))
            (setf prev f))))))
  nil)

(defun sensors-hwmon-refresh-all (h now-ns)
  "Read every item for the panel (scan first if needed), at most every
2 s; drive sensors (device commands) at most every 10 s."
  (when (zerop (sensors-hwmon-scan-ns h))
    (sensors-hwmon-scan h)
    (setf (sensors-hwmon-scan-ns h) now-ns))
  (when (and (/= (sensors-hwmon-read-ns h) 0) (< (- now-ns (sensors-hwmon-read-ns h)) 2000000000))
    (return-from sensors-hwmon-refresh-all nil))
  (setf (sensors-hwmon-read-ns h) now-ns)
  (let ((slow (or (zerop (sensors-hwmon-slow-ns h)) (>= (- now-ns (sensors-hwmon-slow-ns h)) 10000000000))))
    (when slow (setf (sensors-hwmon-slow-ns h) now-ns))
    (loop for it across (sensors-hwmon-items h)
          do (unless (and (sensors-item-slow it) (not slow) (sensors-item-value it))
               (sensors-read-item h it))))
  nil)

(defun sensors-hwmon-refresh-stored (h now-ns)
  "Read only the items kept as series (board temperatures, fans)."
  (declare (ignore now-ns))
  (loop for it across (sensors-hwmon-items h)
        do (when (sensors-item-stored it) (sensors-read-item h it)))
  nil)

(defun sensors-hwmon-value-at (h i)
  (let ((items (sensors-hwmon-items h)))
    (if (< i (length items)) (sensors-item-value (aref items i)) nil)))

(defun sensors-parse-attr (buf n)
  "std.fmt.parseFloat of BUF[0..n) trimmed of spaces and newlines, or nil.
Plain integers (what sysfs gives) are parsed without consing; the value is
the same as parseFloat's (exact below 2^53)."
  (declare (type octets buf) (type fixnum n))
  (let ((s 0) (e n))
    (declare (type fixnum s e))
    (loop while (and (< s e) (member (aref buf s) '(32 10))) do (incf s))
    (loop while (and (> e s) (member (aref buf (1- e)) '(32 10))) do (decf e))
    (let ((neg (and (< s e) (= (aref buf s) 45)))
          (i s) (v 0))
      (declare (type fixnum i))
      (when neg (incf i))
      (if (and (< i e) (< (- e i) 16)
               (loop for k from i below e always (<= 48 (aref buf k) 57)))
          (progn
            (loop for k from i below e do (setf v (+ (* v 10) (- (aref buf k) 48))))
            (if neg (- (f64 v)) (f64 v)))
          (zcatch (zparse-float (octets->bstr buf s e)) nil)))))

(defun sensors-read-item (h it)
  ;; a sysfs attribute is one show(): a single read gets all of it
  (let* ((buf (sensors-hwmon-rbuf h))
         (n (zcatch (sys-pread-once (sensors-item-fd it) buf) nil)))
    (if (null n)
        (setf (sensors-item-value it) nil)
        (let ((x (sensors-parse-attr buf n)))
          (if (null x)
              (setf (sensors-item-value it) nil)
              (let ((v (/ x (svref +sensors-kind-div+ (sensors-kind-index (sensors-item-kind it))))))
                (setf (sensors-item-value it) (if (sensors-plausible (sensors-item-kind it) v) v nil)))))))
  nil)

(defun sensors-hwmon-write (h out)
  (loop for it across (sensors-hwmon-items h)
        do (sensors-write-row out (sensors-item-group it) (sensors-item-label it)
                              (svref +sensors-kind-unit+ (sensors-kind-index (sensors-item-kind it)))
                              (sensors-item-value it) (sensors-item-max it)))
  nil)

(defun sensors-hwmon-board-max (h)
  "Hottest motherboard temperature (t.board), from the last refresh."
  (let ((m nil))
    (loop for it across (sensors-hwmon-items h)
          do (when (and (sensors-item-board it) (sensors-item-value it))
               (let ((v (sensors-item-value it)))
                 (setf m (if m (zmax m v) v)))))
    m))

(defun sensors-linux-battery (&optional (cap 2048))
  "Linux batteries: the first power_supply of type Battery (uevent), or
nil. CAP is the size of Zig's caller buffer (the uevent text is cut there)."
  (let ((buf (make-octets cap)))
    (sys-do-dir (name "/sys/class/power_supply")
      (block one
        (let ((tpath (zfmt "/sys/class/power_supply/{s}/type" name)))
          (when (>= (length tpath) 256) (return-from one))
          (let ((ty (sys-read-small tpath 32)))
            (unless (and ty (string= ty "Battery")) (return-from one))
            (let* ((upath (zfmt "/sys/class/power_supply/{s}/uevent" name))
                   (fd (and (< (length upath) 256) (zcatch (sys-open-read upath) nil))))
              (unless fd (return-from one))
              (let ((n (unwind-protect (zcatch (sys-pread-all fd buf) nil) (sys-close fd))))
                (unless n (return-from one))
                (let ((b (sensors-parse-uevent (octets->bstr buf 0 n))))
                  (when (or (sensors-battery-pct b) (plusp (length (sensors-battery-state b))))
                    (return-from sensors-linux-battery b)))))))))
    nil))

;;; ---------------------------------------------------------------- macOS SMC keys

(defun sensors-smc-power-name (key)
  (let ((names '(("PSTR" . "System total") ("PDTR" . "DC in") ("PPBR" . "Battery")
                 ("PDBR" . "Display") ("PBwo" . "Display"))))
    (or (cdr (assoc key names :test #'string=)) "")))

(defun sensors-smc-group (key)
  "Group and descriptive label prefix of an Apple Silicon SMC key, as
(values group what), or nil. Key meanings beyond these prefixes are
model-specific and undocumented, so labels keep the raw key (\"P-core Tp01\")."
  (when (/= (length key) 4) (return-from sensors-smc-group nil))
  (let ((k1 (char key 1)))
    (case (char key 0)
      (#\T
       (when (and (string= (subseq key 2) "0P") (char= k1 #\s))
         (return-from sensors-smc-group (values "other" "Palm rest")))
       (case k1
         (#\p (values "cpu" "P-core"))
         (#\e (values "cpu" "E-core"))
         (#\C (values "cpu" "CPU"))
         ((#\g #\G) (values "gpu" "GPU"))
         (#\m (values "memory" "Memory"))
         ((#\s #\S) (values "soc" "SoC"))
         (#\B (values "battery" "Battery"))
         (#\H (values "drives" "SSD"))
         (#\a (values "other" "Airflow"))
         (#\W (values "other" "Wi-Fi"))
         (t (values "other" ""))))
      (#\P (values "power" (sensors-smc-power-name key)))
      (#\V (values "voltage" (if (string= key "VD0R") "DC in" "")))
      (#\I (values "current" (if (string= key "ID0R") "DC in" "")))
      (t nil))))
