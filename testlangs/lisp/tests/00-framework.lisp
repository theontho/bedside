;;;; A small self-contained test runner (no third-party test library).
;;;; (deftest name () body...) registers a test; CHECK, CHECK= and
;;;; CHECK-ERROR record failures without stopping the test; an unexpected
;;;; error fails the test. ./build.sh test [FILTER] runs them.

(in-package :vitals)

(defvar *tests* '() "Registered tests, (name . function), newest first.")
(defvar *test-failures* 0)
(defvar *current-test* nil)

(defmacro deftest (name () &body body)
  `(progn
     (setf *tests* (cons (cons ',name (lambda () ,@body))
                         (remove ',name *tests* :key #'car)))
     ',name))

(defun test-fail (fmt &rest args)
  (incf *test-failures*)
  (format t "~&  FAIL ~(~A~): ~A~%" *current-test* (apply #'format nil fmt args)))

(defmacro check (form)
  `(unless ,form (test-fail "~S" ',form)))

(defmacro check= (expected form &key (test '#'equalp))
  (let ((e (gensym)) (v (gensym)))
    `(let ((,e ,expected) (,v ,form))
       (unless (funcall ,test ,e ,v)
         (test-fail "~S~%       expected ~S~%       got      ~S" ',form ,e ,v)))))

(defmacro check-error (form &optional (type 'error))
  `(unless (handler-case (progn ,form nil) (,type () t))
     (test-fail "no ~S from ~S" ',type ',form)))

(defmacro check-zig-error (name form)
  `(let ((got (handler-case (progn ,form :none) (zig-error (c) (zig-error-name c)))))
     (unless (equal got ,name)
       (test-fail "~S: expected error ~A, got ~S" ',form ,name got))))

(defun run-all-tests (&optional filter)
  (disable-float-traps)
  (sys-init-encodings)
  #+win32 (win-wsa-init)
  (let ((ran 0) (failed-tests 0))
    (dolist (entry (reverse *tests*))
      (when (or (null filter) (search (string-downcase filter) (string-downcase (symbol-name (car entry)))))
        (let ((*current-test* (car entry))
              (before *test-failures*))
          (incf ran)
          (handler-case (funcall (cdr entry))
            (error (c) (test-fail "error: ~A" c)))
          (when (> *test-failures* before) (incf failed-tests)))))
    (format t "~&~D tests, ~D failed (~D failed checks)~%" ran failed-tests *test-failures*)
    (zerop failed-tests)))
