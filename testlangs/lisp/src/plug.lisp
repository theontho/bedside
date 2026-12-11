;;;; plug.lisp: optional smart plug, whole-machine power at the wall,
;;;; recorded as `p.wall` (port of zig/src/plug.zig).
;;;;
;;;; A background thread polls the plug's local HTTP API (plain HTTP on the LAN
;;;; or tailnet; no auth) every `interval` seconds and publishes the last
;;;; reading; readings older than 3 intervals are dropped.
;;;;
;;;; [plug]
;;;; type = "shelly"     # shelly (Gen2+/Plus RPC, falls back to Gen1) | tasmota
;;;; url = "http://192.0.2.10"
;;;; channel = 0
;;;; interval = 2
;;;;
;;;; Endpoints: Shelly Gen2+ `GET /rpc/Switch.GetStatus?id=N` ("apower"),
;;;; Shelly Gen1 `GET /meter/N` ("power"), Tasmota `GET /cm?cmnd=Status%208`
;;;; ("Power" in StatusSNS.ENERGY).

(in-package :vitals)

;;; Shared between the daemon and the poll thread. WATTS and STAMP-NS are
;;; written by the thread and read by the daemon: a slot write of a fixnum
;;; or a boxed double is atomic in SBCL (Zig uses atomics).
(defstruct plug-state
  (host "" :type string)                ; "host:port"
  (hostname "" :type string)
  (kind :shelly :type keyword)          ; :shelly :shelly1 :tasmota
  (channel 0 :type u32)
  (interval-s 2 :type u32)
  (watts 0d0 :type double-float)
  (stamp-ns 0 :type integer)
  (stop nil))

(defstruct plug-plug
  (st nil :type (or null plug-state))
  (id 0 :type fixnum)
  (thread nil))

(defun plug-plug-init (cfg reg)
  "A plug for the [plug] config CFG; HttpsUnsupported or BadUrl."
  (let ((st (make-plug-state))
        (url (config-plug-url cfg)))
    (when (starts-with url "http://") (setf url (subseq url 7)))
    (when (starts-with url "https://") (zfail "HttpsUnsupported"))
    (let ((i (position #\/ url))) (when i (setf url (subseq url 0 i))))
    (when (or (zerop (length url)) (> (length url) 200)) (zfail "BadUrl"))
    (let* ((colon (position #\: url :from-end t))
           (has-port (and colon (char/= (char url 0) #\[))))
      (setf (plug-state-host st) (bstr-concat url (if has-port "" ":80"))
            (plug-state-hostname st) (if has-port (subseq url 0 colon) url)))
    (let ((kind (config-plug-kind cfg)))
      (setf (plug-state-kind st) (cond ((string= kind "tasmota") :tasmota)
                                       ((string= kind "shelly1") :shelly1)
                                       (t :shelly))))
    (setf (plug-state-channel st) (config-plug-channel cfg)
          (plug-state-interval-s st) (max (config-plug-interval cfg) 1))
    (make-plug-plug :st st :id (series-registry-add reg "p.wall" 10))))

(defun plug-plug-deinit (p)
  (setf (plug-state-stop (plug-plug-st p)) t)
  (when (plug-plug-thread p)
    (ignore-errors (sb-thread:join-thread (plug-plug-thread p) :default nil))
    (setf (plug-plug-thread p) nil))
  nil)

(defun plug-plug-sample (p s)
  (let ((st (plug-plug-st p)))
    (unless (plug-plug-thread p)
      (setf (plug-plug-thread p)
            (ignore-errors (sys-spawn-thread (lambda () (plug-poll st)) "vitals plug"))))
    (let ((stamp (plug-state-stamp-ns st)))
      (unless (or (zerop stamp)
                  (> (- (sys-mono-ns) stamp) (* 3 (plug-state-interval-s st) 1000000000)))
        (series-sample-set-f s (plug-plug-id p) 10 (plug-state-watts st)))))
  nil)

(defun plug-poll (st)
  (let ((buf (make-octets (* 16 1024)))
        (fails 0))
    (loop until (plug-state-stop st)
          do (let ((t0 (sys-mono-ns))
                   (w (ignore-errors (plug-read-once st buf))))
               (if w
                   (setf (plug-state-watts st) w
                         (plug-state-stamp-ns st) (sys-mono-ns)
                         fails 0)
                   (progn
                     (incf fails)
                     ;; Shelly Gen1 has no RPC endpoint: switch after a few failures
                     (when (and (eq (plug-state-kind st) :shelly) (>= fails 3))
                       (setf (plug-state-kind st) :shelly1))))
               ;; sleep in small steps so shutdown is quick; back off when failing
               (let ((period-ms (* (plug-state-interval-s st) 1000 (min (+ fails 1) 15))))
                 (loop while (and (not (plug-state-stop st))
                                  (< (floor (- (sys-mono-ns) t0) 1000000) period-ms))
                       do (sys-sleep-ms 100)))))))

(defun plug-read-once (st buf)
  (let ((path (ecase (plug-state-kind st)
                (:shelly (zfmt "/rpc/Switch.GetStatus?id={d}" (plug-state-channel st)))
                (:shelly1 (zfmt "/meter/{d}" (plug-state-channel st)))
                (:tasmota "/cm?cmnd=Status%208"))))
    (let ((body (plug-http-get (plug-state-host st) (plug-state-hostname st) path buf)))
      (and body (plug-parse-power (plug-state-kind st) body)))))

(defun plug-http-get (hostport hostname path buf)
  "Minimal HTTP/1.0 GET with 3 s timeouts; the body as a byte string, or nil."
  (let ((fd (zcatch (proto-connect hostport) nil)))
    (unless fd (return-from plug-http-get nil))
    (unwind-protect
         (progn
           (net-setsockopt-timeval fd +so-rcvtimeo+ 3000)
           (net-setsockopt-timeval fd +so-sndtimeo+ 3000)
           (let ((req (zfmt "GET {s} HTTP/1.0\r\nHost: {s}\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n" path hostname)))
             (when (> (length req) 512) (return-from plug-http-get nil))
             (unless (zcatch (progn (sys-write-all fd req) t) nil) (return-from plug-http-get nil)))
           (let ((n 0))
             (loop while (< n (length buf))
                   do (let ((k (zcatch (sys-read fd buf n) -1)))
                        (when (<= k 0) (return))
                        (incf n k)))
             (let ((resp (octets->bstr buf 0 n)))
               (unless (and (starts-with resp "HTTP/1.") (>= (length resp) 12) (char= (char resp 9) #\2))
                 (return-from plug-http-get nil))
               (let ((hdr-end (search (coerce '(#\Return #\Newline #\Return #\Newline) 'string) resp)))
                 (and hdr-end (subseq resp (+ hdr-end 4)))))))
      (sys-close fd))))

(defun plug-parse-power (kind body)
  "Power in watts from the plug's JSON (number after the kind's key)."
  (let* ((key (ecase kind (:shelly "\"apower\"") (:shelly1 "\"power\"") (:tasmota "\"Power\"")))
         (at (search key body)))
    (unless at (return-from plug-parse-power nil))
    (let ((i (+ at (length key))))
      (loop while (and (< i (length body)) (member (char body i) '(#\Space #\:))) do (incf i))
      (let ((j i))
        (loop while (and (< j (length body))
                         (let ((c (char body j))) (or (ascii-digit-p c) (find c ".-eE+"))))
              do (incf j))
        (let ((v (zcatch (zparse-float (subseq body i j)) nil)))
          (and v (finitep v) (>= v 0) (<= v 100000) v))))))
