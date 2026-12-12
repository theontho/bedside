;;;; config.lisp: ~/.config/vitals-lisp/config.toml, a small TOML subset
;;;; (port of zig/src/config.zig). Supports [section], key = value with
;;;; numbers, "strings", true/false and ["string", ...] arrays, and #
;;;; comments.

(in-package :vitals)

(defparameter +config-impl+ "vitals-lisp"
  "Names this implementation's config dir, data dir and socket.")

(defstruct config-host (name "" :type string) (addr "" :type string))

(defstruct config-plug
  (kind "" :type string)
  (url "" :type string)
  (channel 0 :type u32)
  (interval 10 :type u32))

(defstruct (config-config (:constructor make-config-config ()))
  (data-dir "" :type string)
  (socket "" :type string)
  (interval (if +sys-is-macos+ 2 1) :type u32)
  (fsync-seconds 5 :type u32)
  (price-per-kwh nil :type (or null double-float))
  (currency "$" :type string)
  (baseline-watts 30d0 :type double-float)
  (psu-efficiency 0.9d0 :type double-float)
  (tiers (make-store-tiers) :type store-tiers)
  (jobs-retention (* 180 86400) :type i64)
  (listen '() :type list)                       ; of strings
  (hosts '() :type list)                        ; of config-host
  (plug (make-config-plug) :type config-plug)
  (agent-coord-dir "" :type string)
  (cgroup-root "" :type string)
  (jobs t)
  ;; TUI: mouse reporting (clicks, wheel, swipes)
  (mouse t)
  ;; TUI look: "classic" or "btop"
  (style "btop" :type string)
  ;; btop view memory box: "merged" or "split"
  (mem-graphs "merged" :type string)
  ;; btop view theme: a btop theme name or path ("" = what btop.conf says)
  (btop-theme "" :type string)
  ;; TUI: how long a host switched away from keeps its state ([cache] ttl)
  (cache-ttl 900 :type i64)
  ;; [api] proc_args: "local", "all" or "none"
  (proc-args "local" :type string))

(defun config-set-raw-interval (cfg iv)
  (setf (store-tier-interval (store-tiers-raw (config-config-tiers cfg))) iv))

(defun config-home-path (rel)
  (bstr-concat (or (sys-getenv "HOME")
                   #+win32 (sys-getenv "USERPROFILE")
                   #+win32 (sys-getenv "TEMP")
                   "/tmp")
               "/" rel))

(defun config-expand (p)
  (if (starts-with p "~/") (config-home-path (subseq p 2)) p))

(defun config-default-socket (data-dir)
  (declare (ignorable data-dir))
  #+win32 (win-default-pipe-name)
  #-win32
  (let ((x (sys-getenv "XDG_RUNTIME_DIR")))
    (if x (bstr-concat x "/" +config-impl+ ".sock") (bstr-concat data-dir "/sock"))))

(defun config-load (path)
  "Config from PATH (or the default location); a missing default file means defaults."
  (let* ((cfg (make-config-config))
         (p (or path
                #+win32
                (let ((la (sys-getenv "LOCALAPPDATA")))
                  (if la
                      (bstr-concat la "/" +config-impl+ "/config.toml")
                      (config-home-path (bstr-concat ".config/" +config-impl+ "/config.toml"))))
                #-win32
                (let ((x (sys-getenv "XDG_CONFIG_HOME")))
                  (if x
                      (bstr-concat x "/" +config-impl+ "/config.toml")
                      (config-home-path (bstr-concat ".config/" +config-impl+ "/config.toml"))))))
         (text (zcatch-err (e) (progn (when (> (length p) 1023) (zfail "NameTooLong"))
                                      (sys-read-file p (ash 1 20)))
                 (if (and (string= e "NotFound") (null path)) "" (zfail e)))))
    (config-apply cfg text)
    (when (zerop (length (config-config-data-dir cfg)))
      (setf (config-config-data-dir cfg)
            #+win32
            (let ((la (sys-getenv "LOCALAPPDATA")))
              (if la (bstr-concat la "/" +config-impl+) (config-home-path (bstr-concat ".local/state/" +config-impl+))))
            #-win32
            (let ((x (sys-getenv "XDG_STATE_HOME")))
              (if x (bstr-concat x "/" +config-impl+) (config-home-path (bstr-concat ".local/state/" +config-impl+))))))
    (when (zerop (length (config-config-socket cfg)))
      (setf (config-config-socket cfg) (config-default-socket (config-config-data-dir cfg))))
    (when (zerop (length (config-config-agent-coord-dir cfg)))
      (setf (config-config-agent-coord-dir cfg) (config-home-path ".local/state/agent-coord")))
    #-win32
    (when (zerop (length (config-config-cgroup-root cfg)))
      (let ((uid (sb-posix:getuid)))
        (setf (config-config-cgroup-root cfg)
              (zfmt "/sys/fs/cgroup/user.slice/user-{d}.slice/user@{d}.service" uid uid))))
    (config-set-raw-interval cfg (config-config-interval cfg))
    cfg))

(defun config-unquote (v)
  (if (and (>= (length v) 2) (member (char v 0) '(#\" #\')) (char= (char v (1- (length v))) (char v 0)))
      (subseq v 1 (1- (length v)))
      v))

(defun config-strip-comment (line)
  (let ((in-str nil))
    (loop for ch across line
          for i from 0
          do (cond (in-str (when (char= ch in-str) (setf in-str nil)))
                   ((member ch '(#\" #\')) (setf in-str ch))
                   ((char= ch #\#) (return-from config-strip-comment (subseq line 0 i)))))
    line))

(defun config-parse-array (v)
  (let ((inner (string-trim " []" v)))
    (loop for item in (tokenize-scalar inner #\,)
          for tt = (config-unquote (string-trim " " item))
          when (plusp (length tt)) collect tt)))

(defun config-duration (v)
  "A retention duration; a bare number means days. Clamped to 0..2^62."
  (let ((d (let ((n (zcatch (zparse-int v :i64) nil)))
             (if n
                 (let ((m (* n 86400))) (if (typep m 'i64) m (zfail "BadConfig")))
                 (or (sys-parse-duration v) (zfail "BadConfig"))))))
    (max 0 (min d +sys-sane-time+))))

(defun config-to-u32 (v lo hi)
  "A config number as u32 in [lo, hi]: NaN is lo, huge values saturate."
  (cond ((not (>= v lo)) lo)
        ((>= v hi) hi)
        (t (values (truncate v)))))

(defun config-num (v)
  (zcatch (zparse-float v) (zfail "BadConfig")))

(defun config-apply (cfg text)
  (let ((section "") (hosts '()) (lineno 0))
    (dolist (raw (split-scalar text #\Newline))
      (incf lineno)
      (let ((line (string-trim '(#\Space #\Tab #\Return) (config-strip-comment raw))))
        (cond
          ((zerop (length line)))
          ((char= (char line 0) #\[) (setf section (string-trim " []" line)))
          (t
           (let ((eq (position #\= line)))
             (unless eq
               (sys-eprint "vitals: config line {d}: expected key = value\n" lineno)
               (zfail "BadConfig"))
             (let* ((key (config-unquote (string-trim '(#\Space #\Tab) (subseq line 0 eq))))
                    (val-raw (string-trim '(#\Space #\Tab) (subseq line (1+ eq))))
                    (val (config-unquote val-raw))
                    (tiers (config-config-tiers cfg))
                    (plug (config-config-plug cfg)))
               (flet ((k (x) (string= key x)) (s (x) (string= section x)))
                 (cond
                   ((or (zerop (length section)) (s "power"))
                    (cond ((or (k "data_dir") (k "dir")) (setf (config-config-data-dir cfg) (config-expand val)))
                          ((k "interval") (setf (config-config-interval cfg) (config-to-u32 (config-num val) 1 3600)))
                          ((k "fsync_seconds") (setf (config-config-fsync-seconds cfg) (config-to-u32 (config-num val) 1 +max-u32+)))
                          ((k "price_per_kwh") (setf (config-config-price-per-kwh cfg) (config-num val)))
                          ((k "currency") (setf (config-config-currency cfg) val))
                          ((k "baseline_watts") (setf (config-config-baseline-watts cfg) (config-num val)))
                          ((k "psu_efficiency") (setf (config-config-psu-efficiency cfg) (config-num val)))
                          ((k "agent_coord_dir") (setf (config-config-agent-coord-dir cfg) (config-expand val)))
                          ((k "cgroup_root") (setf (config-config-cgroup-root cfg) val))
                          ((k "jobs") (setf (config-config-jobs cfg) (string/= val "false")))
                          ((k "style") (setf (config-config-style cfg) val))
                          ((k "mouse") (setf (config-config-mouse cfg) (string/= val "false")))
                          ((k "mem_graphs") (setf (config-config-mem-graphs cfg) val))
                          ((k "btop_theme") (setf (config-config-btop-theme cfg) (config-expand val)))))
                   ((s "retention")
                    (let ((d (config-duration val)))
                      (cond ((k "raw") (setf (store-tier-retention (store-tiers-raw tiers)) d))
                            ((k "1m") (setf (store-tier-retention (store-tiers-m1 tiers)) d))
                            ((k "15m") (setf (store-tier-retention (store-tiers-m15 tiers)) d))
                            ((k "jobs") (setf (config-config-jobs-retention cfg) d)))))
                   ((s "cache")
                    (when (k "ttl")
                      (setf (config-config-cache-ttl cfg) (or (sys-parse-duration val) (zfail "BadConfig")))))
                   ((s "api")
                    (cond ((k "socket") (setf (config-config-socket cfg) (config-expand val)))
                          ((k "listen") (setf (config-config-listen cfg) (config-parse-array val-raw)))
                          ((k "proc_args") (setf (config-config-proc-args cfg) val))))
                   ((s "hosts")
                    (push (make-config-host :name key :addr val) hosts))
                   ((or (s "plug") (s "power.plug"))
                    (cond ((k "type") (setf (config-plug-kind plug) val))
                          ((k "url") (setf (config-plug-url plug) val))
                          ((k "channel") (setf (config-plug-channel plug) (config-to-u32 (config-num val) 0 +max-u32+)))
                          ((k "interval") (setf (config-plug-interval plug) (config-to-u32 (config-num val) 1 +max-u32+))))))))))))
      )
    (when hosts (setf (config-config-hosts cfg) (nreverse hosts)))
    nil))
