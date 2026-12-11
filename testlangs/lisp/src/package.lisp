;;;; vitals-lisp: package definition.
;;;;
;;;; One package for the whole program, like the Zig source's flat module
;;;; set. Names follow one mechanical rule so that modules written in
;;;; parallel can refer to each other before they exist (see README.md,
;;;; "Naming"): a Zig declaration `module.zig: fooBar` becomes
;;;; `module-foo-bar`, a struct `module.zig: Foo` becomes the defstruct
;;;; `module-foo` with accessors `module-foo-slot`, a method `Foo.bar`
;;;; becomes `module-foo-bar`, a constant `+module-name+`, a global
;;;; variable `*module-name*`. The build fails when two files define the
;;;; same function.

(defpackage :vitals
  (:use :common-lisp)
  (:export #:main))

(in-package :vitals)
