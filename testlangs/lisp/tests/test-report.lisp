;;;; report and energy tests (zig/src/report.zig, zig/src/energy.zig).

(in-package :vitals)

(deftest energy-wall-rules ()
  (flet ((look (alist) (lambda (n) (cdr (assoc n alist :test #'string=)))))
    (let ((names '("p.pkg" "g0.pw" "g0.pl" "cpu")))
      (let ((a (energy-wall (look '(("p.pkg" . 70d0) ("g0.pw" . 200d0))) names
                            (make-energy-params :baseline-watts 30d0 :psu-efficiency 0.75d0))))
        (check (< (abs (- 400d0 (energy-wall-w a))) 1d-9))
        (check= :estimate (energy-wall-method a)))
      (check= :system (energy-wall-method (energy-wall (look '(("p.sys" . 20d0) ("p.cpu" . 5d0))) names)))
      (check (null (energy-wall (look '()) names)))
      (check (and (not (energy-is-gpu-power "g0.pl")) (energy-is-gpu-power "a1.pw"))))))

(deftest report-remote-interval ()
  (check= 1 (report-remote-interval nil))
  (check= 1 (report-remote-interval 0d0))
  (check= 1 (report-remote-interval -5d0))
  (check= 1 (report-remote-interval +nan+))
  (check= 86400 (report-remote-interval 1d30))
  (check= 86400 (report-remote-interval +inf+))
  (check= 2 (report-remote-interval 2d0)))

(deftest report-dur-saturates-remote-values ()
  (check= "1m05s" (report-dur 65d0 32))
  (check= "0m00s" (report-dur -1d300 32))
  (check= "0m00s" (report-dur +nan+ 32))
  (check= "106751991167300d15h" (report-dur 1d300 32))
  (check= "106751991167300d15h" (report-dur +inf+ 32))
  ;; the jobs table's 16-byte buffer
  (check= "?" (report-dur 1d300 16)))

(deftest report-pick-step ()
  (check= (* 365 86400) (report-pick-step 1 +max-i64+ 50000))
  (check= 1 (report-pick-step 1 3600 50000))
  (check= 13 (report-pick-step 1 (* 7 86400) 50000))
  (check= 120 (report-pick-step 1 (* 60 86400) 50000))
  (check= 4 (report-pick-step 2 (* 3 86400) 100000)))

(deftest report-file-mode-queries-refuse-a-huge-since ()
  ;; regression: export --since 999999999999d without a daemon allocated
  ;; ~22 GB (2.7e9 one-year buckets per column)
  (let* ((root (store-tmp-dir "report"))
         (cfg (make-config-config)))
    (unwind-protect
         (progn
           (setf (config-config-data-dir cfg) root)
           (let* ((src (make-report-source :cfg cfg))
                  (now (sys-now))
                  (start-raw (- now (* 999999999999 86400)))
                  (step (report-pick-step 1 (- now start-raw) 200000)))
             (check-zig-error "BadRange" (report-source-query src '("cpu") (- start-raw (mod start-raw step)) now step))
             ;; an ordinary range still reads the (empty) files
             (check= 60 (proto-rframe-nb (report-source-query src '("cpu") (- now 3600) now 60)))))
      (store-rm-tree root))))

(deftest report-jobs-reply-that-is-not-an-object-is-corrupt ()
  ;; regression: an array or scalar J reply panicked on `.object`
  (dolist (text '("[1,2]" "3" "\"x\"" "null" "{" ""))
    (check-zig-error "Corrupt" (report-job-rows text nil)))
  (let ((rows (report-job-rows "{\"live\":[],\"done\":[{\"lease\":\"L1\",\"label\":\"b\",\"wall\":10,\"e_wh\":2},3,[]]}" nil)))
    (check= 1 (length rows))
    (check= "b" (report-job-row-key (first rows))))
  (report-job-rows "{\"live\":5,\"done\":{}}" "label"))

(deftest report-json-parse-like-std-json ()
  (check= '(:object ("a" :array 1d0 -2.5d0 :true :false :null) ("b" . "x\"y"))
          (report-json-parse " {\"a\":[1,-2.5,true,false,null],\"b\":\"x\\\"y\"} "))
  (check= (utf8-char #x1F600) (report-json-parse "\"\\ud83d\\ude00\""))
  (check= '(:array (:array (:array)) (:object)) (report-json-parse "[[[]],{}]"))
  (check= 1d300 (report-json-parse "1e300"))
  (dolist (bad '("{\"a\":1,\"a\":2}" "01" "1." "-" "[1,]" "{\"a\"}" "\"\\ud800\"" "\"\\udc00\""
                 "tru" "[1] x" "{,}" "\"a" "nan"))
    (check-error (report-json-parse bad) zig-error))
  (check-zig-error "DuplicateField" (report-json-parse "{\"a\":1,\"a\":2}"))
  ;; raw bytes: invalid UTF-8 and control characters are refused
  (check-error (report-json-parse (coerce (list #\" (code-char #xC0) (code-char #x80) #\") 'string)) zig-error)
  (check-error (report-json-parse (coerce (list #\" (code-char 1) #\") 'string)) zig-error)
  (check= (coerce (list (code-char #xC3) (code-char #xA9)) 'string)
          (report-json-parse (coerce (list #\" (code-char #xC3) (code-char #xA9) #\") 'string)))
  ;; deep nesting does not exhaust the stack
  (check (consp (report-json-parse (concatenate 'string (make-string 100000 :initial-element #\[)
                                                (make-string 100000 :initial-element #\]))))))
