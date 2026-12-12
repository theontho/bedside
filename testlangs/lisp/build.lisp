;;;; build.lisp: compile, test and save vitals-lisp. Driven by build.sh.
;;;;
;;;; Every file in modules.sexp is compiled (when it or an earlier file
;;;; changed) and loaded in order into one fresh image. The build fails on
;;;; a full WARNING, on a function defined in two places, and (strict mode)
;;;; on a call to a function that no file defines.

(require :sb-posix)
(require :sb-bsd-sockets)

(defpackage :vitals-build
  (:use :common-lisp)
  (:export #:build #:save #:run-tests))

(in-package :vitals-build)

(defparameter *root* (make-pathname :name nil :type nil :defaults *load-truename*))
(defparameter *build-dir*
  (let ((b (sb-posix:getenv "BUILD_DIR")))
    (if (and b (plusp (length b)))
        (pathname (if (member (char b (1- (length b))) '(#\/ #\\)) b (concatenate 'string b "/")))
        (merge-pathnames "build/" *root*))))

;;; Safety never below 1 anywhere: bounds checks, declared-type checks and
;;; argument-count checks stay in every function, including (speed 3) ones.
(sb-ext:restrict-compiler-policy 'safety 1)
(proclaim '(optimize (speed 1) (safety 1) (debug 1)))
;;; Optimisation notes from (speed 3) functions are not problems.
(proclaim '(sb-ext:muffle-conditions sb-ext:compiler-note))

;;; ------------------------------------------------------------ reader

(defun utf8-bytes-string (s)
  (if (every (lambda (c) (< (char-code c) 128)) s)
      s
      (let* ((o (sb-ext:string-to-octets s :external-format :utf-8))
             (r (make-string (length o))))
        (dotimes (i (length o) r) (setf (char r i) (code-char (aref o i)))))))

(defun byte-string-reader (stream char)
  "Read a string literal with Zig's escapes (\\n \\t \\r \\\\ \\\" \\' \\xNN
\\u{N...}) as UTF-8 bytes, one character per byte. Any other escape is a
read error, so a Lisp-style \\x that means x cannot slip through."
  (declare (ignore char))
  (let ((bytes (make-array 16 :element-type '(unsigned-byte 8) :adjustable t :fill-pointer 0)))
    (labels ((rd () (let ((c (read-char stream nil nil)))
                      (unless c (error "end of file inside a string literal"))
                      c))
             (put-byte (b) (vector-push-extend b bytes))
             (put-char (c)
               ;; a source character becomes its UTF-8 bytes
               (loop for b across (sb-ext:string-to-octets (string c) :external-format :utf-8)
                     do (put-byte b))))
      (loop
        (let ((c (rd)))
          (cond
            ((char= c #\") (return))
            ((char= c #\\)
             (let ((e (rd)))
               (case e
                 (#\n (put-byte 10))
                 (#\t (put-byte 9))
                 (#\r (put-byte 13))
                 ((#\\ #\" #\') (put-char e))
                 ;; \xNN is one byte, even above 127 (as in Zig)
                 (#\x (put-byte (parse-integer (coerce (list (rd) (rd)) 'string) :radix 16)))
                 (#\u (unless (char= (rd) #\{) (error "\\u needs {"))
                  (let ((digits (loop for d = (rd) until (char= d #\}) collect d)))
                    (put-char (code-char (parse-integer (coerce digits 'string) :radix 16)))))
                 (t (error "unknown escape \\~C in a string literal (use Zig escapes)" e)))))
            (t (put-char c))))))
    (let ((r (make-string (length bytes))))
      (dotimes (i (length bytes) r) (setf (char r i) (code-char (aref bytes i)))))))

(defparameter *vitals-readtable*
  (let ((rt (copy-readtable nil)))
    (set-macro-character #\" #'byte-string-reader nil rt)
    rt))

;;; ------------------------------------------------------------ modules

(defun read-modules ()
  "Module names for this platform, in load order."
  (with-open-file (in (merge-pathnames "modules.sexp" *root*))
    (loop for m = (read in nil :eof)
          until (eq m :eof)
          when (or (stringp m)
                   (and (consp m) (every (lambda (f) (member f *features*)) (rest m))))
            collect (if (consp m) (first m) m))))

(defun src-path (name) (merge-pathnames (concatenate 'string "src/" name ".lisp") *root*))
(defun fasl-path (name dir) (merge-pathnames (concatenate 'string name ".fasl") dir))

(defvar *problems* '())

(defun note (fmt &rest args)
  (let ((s (apply #'format nil fmt args)))
    (push s *problems*)
    (format *error-output* "~&*** ~A~%" s)))

(defun compile-and-load (names &key (strict t) (dir (merge-pathnames "fasl/" *build-dir*)) (force nil))
  "Compile (if stale) and load NAMES from src/. Returns true when clean."
  (ensure-directories-exist dir)
  (setf *problems* '())
  (let ((*readtable* *vitals-readtable*)
        (*read-default-float-format* 'double-float)
        (*package* (find-package :cl-user))
        (stale force)
        (undefined '()))
    (handler-bind
        ((sb-kernel:redefinition-with-defun
           (lambda (c)
             (note "function defined twice: ~A" c)))
         (sb-int:duplicate-definition
           (lambda (c) (note "~A" c)))
         ;; full warnings, including the ones SBCL defers to the end of the
         ;; compilation unit (undefined variables)
         (warning
           (lambda (c)
             (unless (typep c 'style-warning)
               (note "WARNING: ~A" c))))
         (style-warning
           (lambda (c)
             (let ((msg (princ-to-string c)))
               (when (search "undefined function" msg)
                 (push msg undefined)
                 (muffle-warning c))))))
      (with-compilation-unit ()
        (dolist (name names)
         (block next
          (let* ((src (src-path name))
                 (fasl (fasl-path name dir)))
            (unless (probe-file src)
              (if strict
                  (note "missing module ~A" name)
                  (format *error-output* "~&;; skipping missing module ~A~%" name))
              (return-from next))
            (when (or stale (not (probe-file fasl))
                      (> (file-write-date src) (file-write-date fasl)))
              (setf stale t)
              (multiple-value-bind (out warnings-p failure-p)
                  (compile-file src :output-file fasl :external-format :utf-8)
                (declare (ignore warnings-p))
                (unless out (note "~A did not compile" name))
                (when failure-p (note "~A: compiler WARNING(s), see above" name))))
            (when (probe-file fasl)
              (load fasl)))))))
    (when undefined
      (dolist (u (remove-duplicates undefined :test #'string=))
        (if strict (note "~A" u) (format *error-output* "~&;; ~A~%" u))))
    (null *problems*)))

(defun build (&key (strict t) only force)
  "Compile and load every module (or ONLY, a list of names). True when clean."
  (let ((names (if only (remove-if-not (lambda (n) (member n only :test #'string=)) (read-modules)) (read-modules))))
    (compile-and-load names :strict strict :force force)))

(defun run-tests (&optional filter)
  "Load tests/*.lisp and run every test (or those whose name contains FILTER)."
  (let ((*readtable* *vitals-readtable*)
        (*read-default-float-format* 'double-float)
        (dir (merge-pathnames "fasl-tests/" *build-dir*)))
    (ensure-directories-exist dir)
    (dolist (f (sort (directory (merge-pathnames "tests/*.lisp" *root*)) #'string< :key #'namestring))
      (let ((fasl (merge-pathnames (concatenate 'string (pathname-name f) ".fasl") dir)))
        (load (compile-file f :output-file fasl :external-format :utf-8))))
    (funcall (intern "RUN-ALL-TESTS" :vitals) filter)))

(defun save (path &key compress)
  "Save the loaded image as a standalone executable."
  (sb-ext:save-lisp-and-die path
                            :executable t
                            :toplevel (intern "TOPLEVEL" :vitals)
                            :save-runtime-options t
                            :compression (and compress (member :sb-core-compression *features*) compress)))
