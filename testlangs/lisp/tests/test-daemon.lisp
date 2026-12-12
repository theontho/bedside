;;;; daemon tests (zig/src/daemon.zig tests, plus request handling through
;;;; socketpairs).

(in-package :vitals)

(deftest daemon-check-query-rejects-extreme-or-oversized-ranges ()
  (let ((names #("cpu" "mem.used")))
    (check= nil (daemon-check-query 1800000000 1800003600 1 names))
    ;; regression: stop - start overflowed i64 and stopped the daemon
    (check-zig-error "BadRange" (daemon-check-query +min-i64+ +max-i64+ 1 names))
    (check-zig-error "BadRange" (daemon-check-query +min-i64+ 0 +max-u32+ names))
    (check-zig-error "BadRange" (daemon-check-query 0 +max-i64+ +max-u32+ names))
    (check-zig-error "BadRange" (daemon-check-query 5 5 1 names))
    (check-zig-error "BadRange" (daemon-check-query 0 200001 1 names))
    (check= nil (daemon-check-query 0 200000 1 #("cpu")))
    ;; 80 series of 200 000 buckets would be a 256 MB answer
    (let ((many (make-array 80 :initial-element "x")))
      (check-zig-error "TooLarge" (daemon-check-query 0 200000 1 many))
      (check= nil (daemon-check-query 0 3600 1 many)))))

(defun test-daemon-pair ()
  (or (net-socketpair) (error "socketpair")))

(deftest daemon-idle-clients-closed-and-evicted ()
  ;; regression: 64 idle connections locked every other client out
  (sys-ignore-sigpipe)
  (let ((s (make-daemon-server)) (peers '()))
    (unwind-protect
         (progn
           (dotimes (i +daemon-max-clients+)
             (destructuring-bind (a b) (test-daemon-pair)
               (push b peers)
               (daemon-server-add-client s a t (+ 1000 i))))
           ;; the TUI keeps its subscription however long it is quiet
           (let* ((clients (daemon-server-clients s))
                  (sub-fd (daemon-client-fd (aref clients 0)))
                  (oldest-idle-fd (daemon-client-fd (aref clients 1))))
             (setf (daemon-client-subscribed (aref clients 0)) t)
             (destructuring-bind (a b) (test-daemon-pair)
               (push b peers)
               (daemon-server-add-client s a t 5000))
             (check= +daemon-max-clients+ (length clients))
             (check (notany (lambda (cl) (= (daemon-client-fd cl) oldest-idle-fd)) clients))
             (check (find sub-fd clients :key #'daemon-client-fd))
             ;; every slot subscribed: the newcomer is refused, nobody is evicted
             (loop for cl across clients do (setf (daemon-client-subscribed cl) t))
             (destructuring-bind (a b) (test-daemon-pair)
               (push b peers)
               (check-zig-error "Full" (daemon-server-add-client s a t 6000)))
             (check= +daemon-max-clients+ (length clients))
             ;; idle sweep: only clients without a subscription
             (loop for i from 1 below (length clients) do (setf (daemon-client-subscribed (aref clients i)) nil))
             (daemon-server-sweep-idle s (+ 5000 +daemon-idle-ns+ -1))
             (daemon-server-reap s)
             ;; left: the subscriber and the newest client (active at 5000)
             (check= 2 (length clients))
             (daemon-server-sweep-idle s (+ 5000 +daemon-idle-ns+))
             (daemon-server-reap s)
             (check= 1 (length clients))
             (check= sub-fd (daemon-client-fd (aref clients 0)))
             (daemon-server-sweep-idle s +max-u64+)
             (daemon-server-reap s)
             (check= 1 (length clients))))
      (daemon-server-deinit s)
      (mapc #'sys-close peers))))

(deftest daemon-request-of-exactly-1mib-served-larger-drops ()
  ;; regression: the buffered frame, header included, was compared to 1 MiB
  (let ((s (make-daemon-server)))
    (unwind-protect
         (dolist (len (list +daemon-max-req+ (1+ +daemon-max-req+)))
           (destructuring-bind (a b) (test-daemon-pair)
             (unwind-protect
                  (progn
                    (net-set-nonblock b t)
                    (daemon-server-add-client s a nil 0)
                    (let* ((clients (daemon-server-clients s))
                           (cl (aref clients (1- (length clients))))
                           (frame (make-octets (+ 4 len)))
                           (sent 0) (got nil) (ps 0) (pe 0) (size 0))
                      (codec-buf-set-int (%make-codec-buf :data frame) 0 4 len)
                      (setf (aref frame 4) (char-code #\i))
                      (loop while (and (not (daemon-client-dead cl)) (null got))
                            do (when (< sent (length frame))
                                 (let ((n (sys-write-some b frame sent (length frame))))
                                   (when (and n (> n 0)) (incf sent n))))
                               (daemon-server-read-input s cl)
                               (multiple-value-setq (got ps pe size) (daemon-server-next-frame cl)))
                      (if (= len +daemon-max-req+)
                          (progn
                            (check (not (daemon-client-dead cl)))
                            (check= (char-code #\i) got)
                            (check= (1- +daemon-max-req+) (- pe ps))
                            (daemon-server-consume cl size)
                            (check= 0 (daemon-client-in-len cl)))
                          (check (daemon-client-dead cl)))))
               (sys-close b))))
      (daemon-server-deinit s))))

(deftest daemon-answer-over-8mib-backlog-delivered ()
  ;; regression: an 8-16 MiB answer the socket could not take at once
  ;; dropped the client without an R or E frame
  (sys-ignore-sigpipe)
  (let ((s (make-daemon-server)))
    (destructuring-bind (a b) (test-daemon-pair)
      (unwind-protect
           (progn
             (daemon-server-add-client s a nil 0)
             (let* ((cl (aref (daemon-server-clients s) 0))
                    (answer-len (ash 11 20))
                    (out (daemon-client-out cl)))
               ;; an 11 MB answer (65 535 one-letter names over 10 buckets) passes checkQuery
               (check= nil (daemon-check-query 0 10 1 (make-array 65535 :initial-element "x")))
               (codec-buf-ensure out answer-len)
               (fill (codec-buf-data out) (char-code #\R) :end answer-len)
               (setf (codec-buf-len out) answer-len)
               ;; a second request is already buffered
               (check= 5 (sys-write-some b (bstr->octets (coerce (list (code-char 1) (code-char 0) (code-char 0) (code-char 0) #\i) 'string)) 0 5))
               (daemon-server-read-input s cl)
               (daemon-server-flush-client cl)
               (check (not (daemon-client-dead cl)))
               (check (> (daemon-client-pending cl) +daemon-max-out+))
               (check (null (daemon-server-next-frame cl)))
               ;; the client reads its answer; then the next request is answered
               (net-set-nonblock b t)
               (let ((buf (make-octets 65536)) (got 0))
                 (loop while (< got answer-len)
                       do (let ((n (zcatch (sys-read b buf) 0)))
                            (incf got n))
                          (daemon-server-flush-client cl)
                          (check (not (daemon-client-dead cl)))))
               (daemon-server-read-input s cl)
               (check= (char-code #\i) (daemon-server-next-frame cl))
               ;; past the hard cap (a client that never reads) it is dropped
               (let ((extra (+ +daemon-max-out-hard+ (ash 4 20))))
                 (codec-buf-ensure out extra)
                 (fill (codec-buf-data out) (char-code #\L) :start (codec-buf-len out) :end (+ (codec-buf-len out) extra))
                 (incf (codec-buf-len out) extra))
               (daemon-server-flush-client cl)
               (check (daemon-client-dead cl))))
        (daemon-server-deinit s)
        (sys-close b)))))

(deftest daemon-write-to-closed-peer-does-not-kill ()
  ;; SIGPIPE regression: a peer that closed first must not kill the
  ;; daemon; the write fails with EPIPE and the client is dropped
  (sys-ignore-sigpipe)
  (let ((s (make-daemon-server)))
    (destructuring-bind (a b) (test-daemon-pair)
      (unwind-protect
           (progn
             (daemon-server-add-client s a nil 0)
             (sys-close b)
             (let ((cl (aref (daemon-server-clients s) 0)))
               (codec-buf-bytes (daemon-client-out cl) (make-string 100000 :initial-element #\x))
               (daemon-server-flush-client cl)
               #+win32
               (loop repeat 10
                     while (not (daemon-client-dead cl))
                     do (sys-sleep-ms 10)
                        (codec-buf-bytes (daemon-client-out cl) (make-string 100000 :initial-element #\x))
                        (daemon-server-flush-client cl))
               (check (daemon-client-dead cl))
               (daemon-server-reap s)
               (check= 0 (length (daemon-server-clients s)))))
        (daemon-server-deinit s)))))

;;; Request handling without a store or collector: a daemon with an empty
;;; registry answers through a socketpair.

(defun test-daemon-stub ()
  (let ((d (%make-daemon-daemon :cfg (make-config-config))))
    (setf (daemon-daemon-procs d) (procs-scanner-init))
    (series-registry-add (daemon-daemon-reg d) "cpu" 10)
    (series-registry-add (daemon-daemon-reg d) "mem.used" 1)
    (series-sample-reset (daemon-daemon-sample d) 2 1800000000)
    (series-sample-set (daemon-daemon-sample d) 0 123)
    (codec-buf-bytes (daemon-daemon-info d) "host=x\n")
    d))

(defun test-daemon-frames (fd)
  "Every frame readable from FD within ~200 ms as (type-char . payload-string)."
  (let ((buf (make-octets (ash 1 20))) (n 0) (out '()))
    (net-set-nonblock fd t)
    (loop repeat 20
          do (let ((k (zcatch (sys-read fd buf n) 0)))
               (if (> k 0) (incf n k) (sys-sleep-ms 10))))
    (let ((i 0))
      (loop while (>= (- n i) 5)
            do (let ((len (logior (aref buf i) (ash (aref buf (+ i 1)) 8) (ash (aref buf (+ i 2)) 16) (ash (aref buf (+ i 3)) 24))))
                 (when (> (+ i 4 len) n) (return))
                 (push (cons (code-char (aref buf (+ i 4))) (octets->bstr buf (+ i 5) (+ i 4 len))) out)
                 (incf i (+ 4 len)))))
    (nreverse out)))

(defun test-daemon-send (fd ty payload)
  (let ((b (make-codec-buf)))
    (let ((at (proto-begin b (char-code ty))))
      (codec-buf-bytes b payload)
      (proto-end b at))
    (sys-write-all fd (codec-buf-data b) 0 (codec-buf-len b))))

(deftest daemon-handles-requests-through-a-socketpair ()
  (sys-ignore-sigpipe)
  (let ((d (test-daemon-stub)))
    (destructuring-bind (a b) (test-daemon-pair)
      (unwind-protect
           (let ((s (daemon-daemon-server d)))
             (daemon-server-add-client s a nil 0)
             (let ((cl (aref (daemon-server-clients s) 0)))
               (test-daemon-send b #\i "x")
               (test-daemon-send b #\Z "abc")
               (test-daemon-send b #\q "")
               ;; q-i64-full
               (let ((q (make-codec-buf)))
                 (proto-encode-query q +min-i64+ +max-i64+ 1 '("cpu"))
                 (sys-write-all b (codec-buf-data q) 0 (codec-buf-len q)))
               (test-daemon-send b #\j "\x01")
               (test-daemon-send b #\k "\xff")
               (test-daemon-send b #\k (coerce (list (code-char 0) (code-char 0)) 'string))
               (test-daemon-send b #\s "")
               (daemon-daemon-read-client d cl)
               (let ((fr (test-daemon-frames b)))
                 (check= '((#\I . "host=x\n") (#\E . "UnknownRequest") (#\E . "Corrupt") (#\E . "BadRange")
                           (#\J . "{\"live\":[],\"done\":[]}") (#\E . "Corrupt") (#\E . "NoJobs"))
                         (subseq fr 0 (min 7 (length fr))))
                 (check= 9 (length fr))
                 (let ((dir (nth 7 fr)) (live (nth 8 fr)))
                   (check= #\D (car dir))
                   ;; gen 2, 2 series: "cpu" scale 10, "mem.used" scale 1
                   (check= (bstr-concat (coerce (mapcar #'code-char '(2 0 0 0 2 0 3 0)) 'string) "cpu"
                                        (coerce (mapcar #'code-char '(10 0 0 0 8 0)) 'string) "mem.used"
                                        (coerce (mapcar #'code-char '(1 0 0 0)) 'string))
                           (cdr dir))
                   (check= #\L (car live))
                   ;; t, n=2, 123, NONE
                   (check= 18 (length (cdr live)))
                   (check= 123 (char-code (char (cdr live) 10)))
                   (check= (coerce (mapcar #'code-char '(0 0 0 128)) 'string) (subseq (cdr live) 14))))
               (check (daemon-client-subscribed cl))
               (check (not (daemon-client-dead cl)))
               ;; a zero-length frame drops the client
               (sys-write-all b (make-octets 4))
               (daemon-daemon-read-client d cl)
               (check (daemon-client-dead cl))))
        (daemon-server-deinit (daemon-daemon-server d))
        (procs-scanner-deinit (daemon-daemon-procs d))
        (sys-close b)))))

(deftest daemon-procs-request-answers-a-p-frame ()
  (let ((d (test-daemon-stub)))
    (destructuring-bind (a b) (test-daemon-pair)
      (unwind-protect
           (let ((s (daemon-daemon-server d)))
             (daemon-server-add-client s a nil 0)
             (test-daemon-send b #\p (coerce (list (code-char 9) (code-char 3) (code-char 0)) 'string))
             (daemon-daemon-read-client d (aref (daemon-server-clients s) 0))
             (let ((fr (first (test-daemon-frames b))))
               (check= #\P (car fr))
               ;; an unknown key is cpu; a cold start has no rates
               (check (starts-with (cdr fr) "sort=cpu\n"))
               (check (search "\nwindow=0.00\n" (cdr fr)))
               (multiple-value-bind (n) (procs-parse (cdr fr) 10)
                 (check= 3 n))))
        (daemon-server-deinit (daemon-daemon-server d))
        (procs-scanner-deinit (daemon-daemon-procs d))
        (sys-close b)))))
