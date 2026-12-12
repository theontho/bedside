;;;; main.lisp: command-line entry point (port of zig/src/main.zig).

(in-package :vitals)

(defparameter +main-usage+
  "vitals: compact system stats daemon and TUI

usage: vitals [--host NAME|ADDR] [--config PATH]         TUI (default)
       vitals --version | --help
              [--style btop|classic]                   TUI look (b toggles it; config: style)
              [--privacy 1|2]                          for screenshots: 1 hides host names and
                                                       IPs, 2 also CPU/GPU, disk and NIC names (p)
              [--fleet]                                every host at once (f toggles it)
              [--no-mouse]                             no clicks/wheel; the terminal keeps its
                                                       own selection (config: mouse = false)
       vitals daemon [--data DIR] [--socket PATH]        collector + read-only API
       vitals status                                     daemon and storage status
       vitals summary --since 7d [--json]                metric statistics, power and cost
       vitals jobs [--since 7d] [--by label] [--json]    agent-coord job efficiency
       vitals export --since 2h [--until T] [--step S] [--metrics a,b] --csv
       vitals fsck                                       verify stored chunks
       vitals import-host-telemetry DIR                  import host-telemetry archives
")

;;; Options that take a value. Zig's list plus this port's extensions (as
;;; in vitals-c): --listen, and --out/--seed/--from for the fuzz commands.
(defparameter +main-with-value+
  '("--by" "--config" "--data" "--dump" "--dump-ansi" "--host" "--interval" "--keys" "--listen"
    "--metrics" "--since" "--sleep-ms" "--socket" "--step" "--style" "--privacy" "--scroll"
    "--until" "--zoom" "-n" "--out" "--seed" "--from"))
(defparameter +main-flags+ '("--jobs" "--json" "--wall" "--csv" "--fleet" "--no-mouse"))

(defstruct main-args
  (list #() :type simple-vector))

(defun main-args-opt (a name)
  "Value of --name (or --name=value) anywhere in the arguments, or nil."
  (let ((l (main-args-list a)))
    (loop for i from 0 below (length l)
          for x = (svref l i)
          do (when (and (string= x name) (< (1+ i) (length l)))
               (return (svref l (1+ i))))
             (when (and (starts-with x name) (> (length x) (length name))
                        (char= (char x (length name)) #\=))
               (return (subseq x (1+ (length name))))))))

(defun main-args-flag (a name)
  (and (find name (main-args-list a) :test #'string=) t))

(defun main-split-args (list)
  "The positional words of LIST (command, then its arguments), skipping
options and their values; at most 8. Signals UnknownOption with the index."
  (let ((out '()) (n 0) (i 0) (len (length list)))
    (loop while (< i len)
          do (let ((x (svref list i)))
               (if (or (< (length x) 2) (char/= (char x 0) #\-))
                   (when (< n 8) (push x out) (incf n))
                   (let* ((e (position #\= x))
                          (name (if e (subseq x 0 e) x))
                          (known nil))
                     (when (member name +main-with-value+ :test #'string=)
                       (setf known t)
                       (when (= (length name) (length x)) (incf i)))
                     (when (member x +main-flags+ :test #'string=) (setf known t))
                     (unless known (return-from main-split-args (values nil i))))))
             (incf i))
    (values (nreverse out) nil)))

(defun main-exit (code)
  (sb-ext:exit :code code :abort t))

(defun main-fail (name)
  "Zig's fail(): print the error name (except BadArgs and Connect), exit 1."
  (unless (member name '("BadArgs" "Connect") :test #'string=)
    (sys-eprint "vitals: {s}\n" name))
  (main-exit 1))

(defmacro main-or-fail (form)
  `(zcatch-err (e) ,form (main-fail e)))

(defun main-parse-u (s type default)
  (zcatch (zparse-int s type) default))

(defun main (argv)
  "Run vitals with ARGV (without the program name). Returns the exit code."
  #+win32 (progn (win-wsa-init) (win-console-enable-vt))
  (sys-ignore-sigpipe)
  (let* ((args (make-main-args :list (coerce argv 'simple-vector))))
    (when (or (main-args-flag args "-h") (main-args-flag args "--help"))
      (zcatch (sys-write-all 1 +main-usage+))
      (return-from main 0))
    (when (or (main-args-flag args "-V") (main-args-flag args "--version"))
      (zcatch (sys-write-all 1 (bstr-concat "vitals " +daemon-version-string+ (string #\Newline))))
      (return-from main 0))
    (multiple-value-bind (pos bad) (main-split-args (main-args-list args))
      (when bad
        (sys-eprint "vitals: unknown option {s}\n\n{s}" (svref (main-args-list args) bad) +main-usage+)
        (return-from main 2))
      (let ((cfg (zcatch-err (e) (config-load (main-args-opt args "--config"))
                   (sys-eprint "vitals: config: {s}\n" e)
                   (return-from main 2))))
        (let ((d (main-args-opt args "--data"))) (when d (setf (config-config-data-dir cfg) d)))
        (let ((s (main-args-opt args "--socket"))) (when s (setf (config-config-socket cfg) s)))
        (let ((l (main-args-opt args "--listen")))
          ;; vitals-c extension: a second daemon can use its own port
          ;; without touching the shared config; "none" turns TCP off
          (when l
            (setf (config-config-listen cfg)
                  (remove-if (lambda (x) (or (string= x "") (string= x "none"))) (split-scalar l #\,)))))
        (let ((s (main-args-opt args "--interval")))
          (when s
            ;; 0 would divide by zero (slots per chunk); as in config.toml, 1..3600
            (let ((iv (max 1 (min 3600 (main-parse-u s :u32 (config-config-interval cfg))))))
              (setf (config-config-interval cfg) iv)
              (config-set-raw-interval cfg iv))))
        (let ((cmd (if pos (first pos) "tui")))
          (main-dispatch cmd pos args cfg))))))

(defun main-dispatch (cmd pos args cfg)
  (flet ((is (x) (string= cmd x)))
    (cond
      ((is "tui")
       (when (and (null (main-args-opt args "--dump")) (null (main-args-opt args "--dump-ansi"))
                  (or (not (sys-isatty 0)) (not (sys-isatty 1))))
         (sys-eprint "vitals: the TUI needs a terminal (use --dump WxH for text output)\n")
         (return-from main-dispatch 2))
       (setf *tui-dump-ansi* (and (main-args-opt args "--dump-ansi") t))
       (setf *tui-dump-spec* (or (main-args-opt args "--dump") (main-args-opt args "--dump-ansi")))
       (when (and *tui-dump-spec* (null (tui-parse-dump-size *tui-dump-spec*)))
         (sys-eprint "vitals: bad --dump size '{s}' (want WxH)\n" *tui-dump-spec*)
         (return-from main-dispatch 2))
       (let ((z (main-args-opt args "--zoom")))
         (when z
           (setf *tui-dump-zoom* (main-parse-u z :u8 0))
           (unless (tui-zoom-mode *tui-dump-zoom*)
             (sys-eprint "vitals: --zoom takes 0 to {d}\n" (1- (length +tui-mode-span+)))
             (return-from main-dispatch 2))))
       (setf *tui-dump-jobs* (main-args-flag args "--jobs"))
       (setf *tui-dump-keys* (main-args-opt args "--keys"))
       (setf *tui-style-override* (main-args-opt args "--style"))
       (let ((pv (main-args-opt args "--privacy")))
         (when pv (setf *tui-privacy* (min 2 (main-parse-u pv :u8 1)))))
       (setf *tui-fleet-start* (main-args-flag args "--fleet"))
       (setf *tui-no-mouse* (main-args-flag args "--no-mouse"))
       (let ((sc (main-args-opt args "--scroll")))
         (when sc
           (setf *tui-dump-scroll*
                 (zcatch (zparse-int sc :usize)
                   (progn (sys-eprint "vitals: --scroll takes a number of rows\n")
                          (return-from main-dispatch 2))))))
       (tui-main cfg (main-args-opt args "--host"))
       0)
      ((is "daemon")
       (if (zcatch (progn (daemon-main cfg) t) nil) 0 1))
      ((is "summary")
       (main-or-fail (report-summary cfg (main-args-opt args "--host") (main-args-opt args "--since")
                                     (main-args-flag args "--json")))
       0)
      ((is "jobs")
       (main-or-fail (report-jobs cfg (main-args-opt args "--host") (main-args-opt args "--since")
                                  (main-args-opt args "--by") (main-args-flag args "--json")))
       0)
      ((is "export")
       (main-or-fail (report-export-csv cfg (main-args-opt args "--host") (main-args-opt args "--since")
                                        (main-args-opt args "--until") (main-args-opt args "--step")
                                        (main-args-opt args "--metrics") (main-args-flag args "--wall")))
       0)
      ((is "import-host-telemetry")
       (when (< (length pos) 2)
         (sys-eprint "usage: vitals import-host-telemetry DIR [--data DIR]\n")
         (return-from main-dispatch 2))
       (main-or-fail (import-run cfg (second pos)))
       0)
      ((is "chunk-stats") (status-chunk-stats (if (> (length pos) 1) (second pos) "")) 0)
      ((is "bench-jobs") (dev-bench-jobs cfg args) 0)
      ((is "bench-sample") (dev-bench-sample args) 0)
      ((is "bench-procs") (dev-bench-procs args) 0)
      ((is "status") (status-status cfg args) 0)
      ((is "fsck") (if (> (status-fsck cfg) 0) 1 0))
      ;; development commands of this port (as vitals-c and vitals-nim)
      ((is "recode") (if (> (length pos) 2) (dev-recode (second pos) (third pos)) 2))
      ((is "rebuild-rollups") (if (> (length pos) 2) (dev-rebuild-rollups cfg (second pos) (third pos)) 2))
      ((is "fuzz-chunks")
       (dev-fuzz-chunks (main-args-opt args "--from") (main-args-opt args "--out")
                        (main-parse-u (or (main-args-opt args "-n") "10000") :u64 10000)
                        (main-parse-u (or (main-args-opt args "--seed") "1") :u64 1)))
      ((is "fuzz-wal")
       (dev-fuzz-wal (main-parse-u (or (main-args-opt args "-n") "2000") :u64 2000)
                     (main-parse-u (or (main-args-opt args "--seed") "7") :u64 7)))
      (t
       (sys-eprint "vitals: unknown command '{s}'\n\n{s}" cmd +main-usage+)
       2))))

(defun main-argv ()
  "The command-line arguments after the program name, as byte strings.
SBCL decodes argv with the locale's encoding at start-up; re-encode each
argument so non-ASCII arguments keep their exact bytes."
  (mapcar (lambda (a)
            (if (every (lambda (c) (< (char-code c) 128)) a)
                a
                (octets->bstr (sb-ext:string-to-octets a :external-format :utf-8))))
          (rest sb-ext:*posix-argv*)))

(defvar *main-stdout* (make-sys-out 1) "Buffered stdout shared by CLI commands.")

(defun toplevel ()
  "save-lisp-and-die entry point."
  (disable-float-traps)
  (sys-init-encodings)
  (main-init-runtime)
  (let ((code (handler-case (main (main-argv))
                (sb-sys:interactive-interrupt () 130)
                (zig-error (c)
                  ;; an error returned from Zig's main: "error: Name", exit 1
                  (tui-emergency-restore)
                  (ignore-errors (sys-write-all 2 (zfmt "error: {s}\n" (zig-error-name c))))
                  1)
                (error (c)
                  ;; Zig's ReleaseSafe panic: message, then abort
                  (tui-emergency-restore)
                  (ignore-errors (sys-write-all 2 (format nil "panic: ~A~%" c)))
                  134))))
    (zcatch (sys-out-flush *main-stdout*))
    (main-exit code)))


(defun main-init-runtime ()
  "Runtime knobs for a small daemon footprint (README.md, \"Runtime knobs\")."
  (setf *main-stdout* (make-sys-out 1))
  (setf *read-default-float-format* (quote double-float))
  ;; VITALS_LISP_GC_BYTES overrides the nursery size (0 = SBCL default).
  (let* ((env (sys-getenv "VITALS_LISP_GC_BYTES"))
         (n (if env (zparse-int-or env :i64 -1) -1)))
    (cond ((< n 0) (setf (sb-ext:bytes-consed-between-gcs) (* 1024 1024)))
          ((> n 0) (setf (sb-ext:bytes-consed-between-gcs) n)))))
