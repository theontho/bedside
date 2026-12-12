;;;; Tests for collect-linux.lisp (ports of zig/src/collect_linux.zig's tests).

(in-package :vitals)

(deftest collect-linux-agent-kind-and-clean-cpu-name ()
  (check= 0 (collect-linux-agent-kind "2.1.30"))
  (check= 0 (collect-linux-agent-kind "claude"))
  (check= 1 (collect-linux-agent-kind "codex"))
  (check= 2 (collect-linux-agent-kind "node-MainThread"))
  (check (null (collect-linux-agent-kind "bash")))
  (check (null (collect-linux-agent-kind "")))
  (check= "Ryzen 5 5600X 6-Core" (collect-linux-clean-cpu-name "AMD Ryzen 5 5600X 6-Core Processor" 48))
  (check= "i7-8700 @ 3.20GHz" (collect-linux-clean-cpu-name "Intel(R) Core(TM) i7-8700 CPU @ 3.20GHz" 48)))

(deftest collect-linux-clean-cpu-name-cuts-on-utf8-boundary ()
  ;; one byte left after "Ryzen ": the 2-byte e-acute must not be split
  (check= "Ryzen " (collect-linux-clean-cpu-name "AMD Ryzen \u{00e9}\u{00e9}" 7))
  (let ((long (make-string 256 :initial-element #\a)))
    (check (and (collect-linux-name-fits (subseq long 0 255)) (not (collect-linux-name-fits long))))
    (setf (char long 254) (code-char #xc3) (char long 255) (code-char #xa9))
    (check= 254 (length (collect-linux-name-set long)))))

(deftest collect-linux-rapl-helper-reply-core-max ()
  ;; regression: once pkg max was known its token was not consumed, so the
  ;; next reply set core max (still 0, no core domain) to the pkg max
  (let ((max (vector 0 0)))
    (multiple-value-bind (p c) (collect-linux-rapl-parse-helper-reply "100 - 262143328850 -" nil max)
      (check= 100 p) (check (null c)))
    (check= #(262143328850 0) max)
    (multiple-value-bind (p c) (collect-linux-rapl-parse-helper-reply "200 - 262143328850 -" nil max)
      (declare (ignore c))
      (check= 200 p))
    (check= #(262143328850 0) max)
    (setf max (vector 0 0))
    (check= 7 (nth-value 1 (collect-linux-rapl-parse-helper-reply "5 7 1000 2000" nil max)))
    (check= #(1000 2000) max)
    (setf max (vector 0 0))
    (check= 5 (collect-linux-rapl-parse-helper-reply "5" t max))
    (check= #(0 0) max)))

(deftest collect-linux-sval ()
  (let ((reg (make-series-registry)) (s (make-series-sample)))
    (let ((a (series-registry-add reg "p.pkg" 10)))
      (series-sample-reset s 1 0)
      (check (null (collect-linux-sval reg s a)))
      (series-sample-set s a 125)
      (check= 12.5d0 (collect-linux-sval reg s a))
      (check (null (collect-linux-sval reg s 5))))))

(deftest collect-linux-rapl-helper-protocol ()
  ;; a stand-in helper speaking the extended protocol, then a legacy one
  (when +sys-is-linux+
    (let* ((dir (zfmt "{s}/vitals-test-rapl-{d}" (string-right-trim "/" (or (sys-getenv "TMPDIR") "/tmp")) (sb-posix:getpid)))
           (ext (bstr-concat dir "/ext"))
           (leg (bstr-concat dir "/leg")))
      (sys-mkdirp dir)
      (sys-write-atomic dir "ext" "#!/bin/sh
echo 1000
n=1000
while read l; do n=$((n+500000)); echo \"$n - 262143328850 -\"; done
")
      (sys-write-atomic dir "leg" "#!/bin/sh
echo 5
while read l; do echo 7; done
")
      (sb-posix:chmod ext #o755)
      (sb-posix:chmod leg #o755)
      (unwind-protect
           (progn
             (let ((r (make-collect-linux-rapl)))
               (check (collect-linux-rapl-try-helper r ext))
               (check (eq :helper (collect-linux-rapl-mode r)))
               (check (not (collect-linux-rapl-legacy r)))
               (collect-linux-rapl-watts r 1000000000)
               (multiple-value-bind (pkg core) (collect-linux-rapl-watts r 2000000000)
                 (check= 0.5d0 pkg)
                 (check (null core)))
               (check= #(262143328850 0) (collect-linux-rapl-max r))
               (collect-linux-rapl-deinit r)
               (check (eq :none (collect-linux-rapl-mode r))))
             (let ((r (make-collect-linux-rapl)))
               (check (collect-linux-rapl-try-helper r leg))
               (check (collect-linux-rapl-legacy r))
               (collect-linux-rapl-deinit r))
             (let ((r (make-collect-linux-rapl)))
               (check (not (collect-linux-rapl-try-helper r "/bin/false")))
               (check (eq :none (collect-linux-rapl-mode r)))))
        (sys-unlink ext) (sys-unlink leg)
        (ignore-errors (sb-posix:rmdir dir))))))
