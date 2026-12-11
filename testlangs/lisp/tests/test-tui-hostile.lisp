;;;; The TUI against a hostile or broken daemon (port of tui_hostile_test.zig):
;;;; truncated and mutated frames and extreme values must never signal an
;;;; error in the frame handlers or in any view's drawing. Uses btop-fake-app
;;;; from test-btop.lisp.

(in-package :vitals)

(defun hostile-dir-frame (names)
  (let ((b (make-codec-buf)))
    (codec-buf-int b 4 1)
    (codec-buf-int b 2 (length names))
    (map nil (lambda (n) (proto-str16 b n) (codec-buf-int b 4 1)) names)
    (subseq (codec-buf-data b) 0 (codec-buf-len b))))

(defun hostile-live-frame (tm vals)
  (let ((b (make-codec-buf)))
    (codec-buf-int b 8 tm)
    (codec-buf-int b 2 (length vals))
    (map nil (lambda (v) (codec-buf-int b 4 v)) vals)
    (subseq (codec-buf-data b) 0 (codec-buf-len b))))

(defun hostile-result-frame (names start nb step v)
  "An 'R' payload (without the frame header and type byte)."
  (let ((res (store-new-result (coerce names 'list) 0 (* nb step) step "raw"))
        (b (make-codec-buf)))
    (setf (store-result-start res) start)
    (loop for s across (store-result-series res)
          do (loop for a across (store-series-result-aggs s) do (store-agg-add-raw a v)))
    (proto-encode-result b res)
    (subseq (codec-buf-data b) 5 (codec-buf-len b))))

(defun hostile-octets (x) (if (stringp x) (bstr->octets x) x))

(defun hostile-feed (app frames)
  "Deliver (type . payload) frames through the client's own path."
  (let ((cn (tui-app-conn app)))
    (setf (proto-conn-len cn) 0 (proto-conn-start cn) 0)
    (let ((b (make-codec-buf)))
      (dolist (f frames)
        (let ((p (hostile-octets (cdr f))))
          (codec-buf-int b 4 (1+ (length p)))
          (codec-buf-byte b (char-code (car f)))
          (codec-buf-bytes b p)))
      (setf (proto-conn-in cn) (let ((o (make-octets (+ 65536 (codec-buf-len b)))))
                                 (replace o (codec-buf-data b) :end2 (codec-buf-len b))
                                 o)
            (proto-conn-len cn) (codec-buf-len b)))
    (tui-app-drain-frames app)
    (setf (proto-conn-len cn) 0 (proto-conn-start cn) 0)))

(defun hostile-draw-all (app sizes)
  (dolist (sz sizes)
    (term-screen-resize (tui-app-scr app) (first sz) (second sz))
    (dolist (sty '(:btop :classic))
      (dolist (jobs '(nil t))
        (dolist (m '(0 1 4))
          (setf (tui-app-style app) sty (tui-app-show-jobs app) jobs (tui-app-mode app) m)
          (term-screen-clear (tui-app-scr app))
          (tui-app-draw app)))))
  (setf (tui-app-mode app) 0))

(defparameter *hostile-names*
  (vector "cpu" "mem.used" "mem.total" "n.rx" "n.tx" "n.rxtot" "n.txtot" "d.u" "d.r" "d.w"
          "fs.size" "fs.used" "fs..size" "g0.thr" "g0.u" "g0.pw" "g0.t" "c." "c.0" "c.99999999999"
          "" "n." "d." "p.sys" "p.cpu" "load1" "swap.total" "swap.used" "t.cpu" "\xc3"
          "cpu.mhz" "n.e\xc3\xa9.rx" "d.\xe2\x82.u" "fs.\xc3.size" "a0.u" "m0.u" "mem.avail"))

(defparameter *hostile-info*
  (bstr-concat "host=h" (apply #'bstr-concat (loop repeat 22 collect "\xc3\xa9")) "\n"
               "os=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0="
               (apply #'bstr-concat (loop repeat 24 collect "\xe2\x82\xac")) "\n"
               "cpu=" (apply #'bstr-concat (loop repeat 23 collect "\xe2\x82\xac")) "\n"
               "if.=ether\nif.e\xc3\xa9=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n"))

(defparameter *hostile-jobs*
  "{\"live\":[{\"label\":\"a\",\"lease\":\"L\",\"wall\":1e300,\"res_cores\":-5,\"spark\":[-1,-1e30,1e30,0,5,-0.5],\"now\":{\"cpu\":-1e300,\"mem\":1e300,\"vram\":-1,\"sm\":1e300,\"w\":-1e300}},
 {\"label\":\"b\",\"wall\":-1e300,\"res_cores\":1e-300,\"spark\":[1e300,-1e300]}],
 \"done\":[{\"label\":\"c\",\"end\":1e300,\"wall\":1e300},{\"label\":\"d\",\"end\":-1e300},{\"end\":9.3e18},{\"end\":-9.3e18},{\"end\":1e999}]}")

(defun hostile-app ()
  (let ((app (btop-fake-app nil)))
    (setf (tui-app-conn app) (make-proto-conn -1))
    app))

(deftest tui-hostile-handpicked-extremes ()
  (let* ((app (hostile-app))
         (bd (hostile-dir-frame *hostile-names*))
         (vals (loop for i below (length *hostile-names*)
                     collect (case (mod i 4) (0 +max-i32+) (1 (1+ +min-i32+)) (2 -1) (t 0))))
         (bl (hostile-live-frame +max-i64+ vals))
         (bl2 (hostile-live-frame +min-i64+ vals))
         (sizes '((200 55) (120 40) (80 24) (40 12))))
    (hostile-feed app (list (cons #\I *hostile-info*) (cons #\D bd) (cons #\L bl) (cons #\J *hostile-jobs*)))
    (hostile-draw-all app sizes)
    (hostile-feed app (list (cons #\L bl2)))
    ;; results with extreme starts, steps and values (zoomed views)
    (dolist (st (list (- +max-i64+ 100) +min-i64+ (- (ash 1 61)) (ash 1 61) 0))
      (dolist (step (list 1 +max-u32+))
        (hostile-feed app (list (cons #\R (hostile-result-frame *hostile-names* st 8 step +max-i32+))))
        (hostile-draw-all app (subseq sizes 1 3))))
    ;; a truncated directory keeps only the names that arrived whole
    (loop for cut from 1 below (length bd)
          do (hostile-feed app (list (cons #\D (subseq bd 0 cut))))
             (loop for n across (tui-dir-names (tui-app-dir app)) do (length n)))
    (hostile-draw-all app (subseq sizes 2 3))
    (check t)))

(deftest tui-hostile-truncated-and-mutated-frames ()
  (let* ((app (hostile-app))
         (names (tui-dir-names (tui-app-dir app)))
         (bd (hostile-dir-frame names))
         (bd2 (hostile-dir-frame *hostile-names*))
         (bl (hostile-live-frame 1800000000 (coerce (tui-dir-vals (tui-app-dir app)) 'list)))
         (br (hostile-result-frame (subseq names 0 12) 1800000000 16 60 50))
         (info "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n")
         (jobs "{\"live\":[{\"label\":\"a\",\"lease\":\"L\",\"wall\":100,\"res_cores\":4,\"spark\":[1,2,3],\"now\":{\"cpu\":2,\"mem\":100,\"w\":50}}],\"done\":[{\"label\":\"c\",\"end\":1800000000,\"wall\":60}]}")
         (base (vector (cons #\D bd) (cons #\D bd2) (cons #\L bl) (cons #\R br) (cons #\I info)
                       (cons #\I *hostile-info*) (cons #\J jobs) (cons #\J *hostile-jobs*)))
         (exts (vector 0 +max-u64+ (ash 1 63) (1- (ash 1 63)) #x80000000 #x7fffffff #xffff))
         (sizes #((160 50) (100 30) (60 20) (30 10)))
         (modes #(0 1 2))
         (*random-state* (sb-ext:seed-random-state #x5eed)))
    (dotimes (it 2500)
      (let* ((f (svref base (random (length base))))
             (p (copy-seq (hostile-octets (cdr f))))
             (n (length p)))
        (case (random 4)
          (0 (setf p (subseq p 0 (random (1+ n)))))
          (1 (dotimes (k (1+ (random 8)))
               (when (zerop n) (return))
               (let ((i (random n))) (setf (aref p i) (logxor (aref p i) (ash 1 (random 8)))))))
          (2 (when (>= n 8)
               (let ((at (random (- n 7))) (v (svref exts (random (length exts)))))
                 (dotimes (k 8) (setf (aref p (+ at k)) (ldb (cl:byte 8 (* 8 k)) v))))))
          (t (dotimes (k (1+ (random 4)))
               (when (zerop n) (return))
               (setf (aref p (random n)) (random 256)))))
        (hostile-feed app (list (cons (car f) p)))
        (when (zerop (mod it 5))
          (let ((sz (svref sizes (random (length sizes)))))
            (term-screen-resize (tui-app-scr app) (first sz) (second sz))
            (setf (tui-app-style app) (if (zerop (random 2)) :btop :classic)
                  (tui-app-show-jobs app) (zerop (random 4))
                  (tui-app-mode app) (svref modes (random (length modes))))
            (term-screen-clear (tui-app-scr app))
            (tui-app-draw app)))))
    (setf (tui-app-mode app) 0)
    (check t)))
