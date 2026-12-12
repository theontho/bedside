;;;; fs.lisp: filesystem space (port of zig/src/fs.zig).
;;;;
;;;; `fs.<label>.used` and `fs.<label>.size` in MiB, where used = size -
;;;; available-to-users (so used + free = size, as `df` users expect on
;;;; btrfs, ZFS and APFS where "free" is shared).
;;;;
;;;; Only local, persistent filesystems at least 1 GiB in size are listed,
;;;; and each device (Linux), ZFS pool or APFS container (macOS) appears
;;;; once, under its shortest mount point. Labels: "/" -> "root", otherwise
;;;; the last path component (sanitised); a ZFS pool is labelled with the
;;;; pool name. When two filesystems would share a label (/mnt/a/data and
;;;; /mnt/b/data), both take more of their path ("a-data", "b-data"); a
;;;; label, once given to a filesystem, is kept while the daemon runs.
;;;;
;;;; The mount table and statfs are refreshed every 30 s; between refreshes
;;;; the cached values are written every sample so live views always have them.

(in-package :vitals)

(defconstant +fs-max-fs+ 32)
;;; Longest mount path kept (PATH_MAX on macOS; longer Linux paths are cut).
(defconstant +fs-path-max+ 1024)
(defconstant +fs-refresh-ns+ (* 30 1000000000))
(defconstant +fs-min-size+ (ash 1 30))
(defconstant +fs-max-mounts+ 512)
;;; Longest label (fs.<label>.used must stay a short series name).
(defconstant +fs-label-max+ 80)

(defun fs-cut (s cap)
  "Str.set / Lbl.set / keep: S cut to CAP bytes."
  (if (> (length s) cap) (subseq s 0 cap) s))

(defstruct fs-entry
  (label "" :type string)
  (mount "" :type string)
  (key "" :type string)   ; device / pool / container identity
  (devs "" :type string)  ; underlying block devices (Linux), comma-separated
  (used-id 0 :type fixnum)
  (size-id 0 :type fixnum)
  (used-mib nil)
  (size-mib nil)
  (seen nil))

;;; One mounted filesystem as listed by the OS.
(defstruct fs-mnt
  (key "" :type string)
  (mount "" :type string)
  (zfs-pool nil)
  (size 0 :type u64)
  (avail 0 :type u64)
  (used 0 :type u64)) ; size - free (for ZFS summing)

(defstruct fs-pick
  (key "" :type string)
  (mount "" :type string)
  (zfs nil)
  (size 0)
  (avail 0)
  (label "" :type string))

(defstruct fs-fs
  (entries (make-array +fs-max-fs+ :initial-element nil) :type simple-vector)
  (n 0 :type fixnum)
  (last-ns 0 :type u64))

(defun fs-fs-sample (f reg s now-ns)
  "Refresh if due, then write the cached values into the sample."
  (when (or (zerop (fs-fs-last-ns f)) (>= (- now-ns (fs-fs-last-ns f)) +fs-refresh-ns+))
    (setf (fs-fs-last-ns f) now-ns)
    (zcatch (fs-fs-refresh f reg)))
  (dotimes (i (fs-fs-n f))
    (let ((e (svref (fs-fs-entries f) i)))
      (when (fs-entry-seen e)
        (when (fs-entry-used-mib e) (series-sample-set s (fs-entry-used-id e) (fs-entry-used-mib e)))
        (when (fs-entry-size-mib e) (series-sample-set s (fs-entry-size-id e) (fs-entry-size-mib e))))))
  nil)

(defun fs-fs-info (f out)
  "`fs.<label>=<mount point>` lines for the host description."
  (dotimes (i (fs-fs-n f))
    (let ((e (svref (fs-fs-entries f) i)))
      (when (fs-entry-seen e)
        (codec-buf-bytes out (zfmt "fs.{s}={s}\n" (fs-entry-label e) (fs-entry-mount e)))
        (when (> (length (fs-entry-devs e)) 0)
          (codec-buf-bytes out (zfmt "fs.{s}.dev={s}\n" (fs-entry-label e) (fs-entry-devs e)))))))
  nil)

(defun fs-fs-refresh (f reg)
  (dotimes (i (fs-fs-n f)) (setf (fs-entry-seen (svref (fs-fs-entries f) i)) nil))
  (let* ((mnts (fs-list))
         ;; the filesystems this refresh will list (one per key) and their
         ;; labels, made unique among themselves before any is registered
         (picks (fs-pick-all mnts +fs-max-fs+)))
    (dolist (pk picks)
      (block pick
        (let ((e (fs-fs-find f (fs-pick-key pk))))
          (unless e
            (when (= (fs-fs-n f) +fs-max-fs+) (return-from pick))
            ;; a label taken by an earlier filesystem (one that went away or
            ;; was relabelled) gets a numeric suffix
            (let ((label (fs-pick-label pk)) (k 2))
              (loop while (fs-fs-label-used f label)
                    do (setf label (fs-suffixed (fs-pick-label pk) k))
                       (incf k))
              (setf e (make-fs-entry :key (fs-cut (fs-pick-key pk) +fs-path-max+)
                                     :label (fs-cut label +fs-path-max+)))
              (setf (fs-entry-used-id e) (series-registry-add-fmt reg 1 "fs.{s}.used" label))
              (setf (fs-entry-size-id e) (series-registry-add-fmt reg 1 "fs.{s}.size" label))
              (when +sys-is-linux+
                (setf (fs-entry-devs e) (fs-linux-devs (fs-pick-key pk) (fs-pick-zfs pk))))
              (setf (svref (fs-fs-entries f) (fs-fs-n f)) e)
              (incf (fs-fs-n f))))
          (setf (fs-entry-mount e) (fs-cut (fs-pick-mount pk) +fs-path-max+)
                (fs-entry-seen e) t
                (fs-entry-size-mib e) (ash (fs-pick-size pk) -20)
                (fs-entry-used-mib e) (ash (sat- (fs-pick-size pk) (fs-pick-avail pk)) -20))))))
  nil)

(defun fs-fs-label-used (f label)
  (loop for i below (fs-fs-n f)
        thereis (string= (fs-entry-label (svref (fs-fs-entries f) i)) label)))

(defun fs-fs-find (f key)
  (loop for i below (fs-fs-n f)
        for e = (svref (fs-fs-entries f) i)
        when (string= (fs-entry-key e) key) return e))

(defun fs-suffixed (base k)
  "BASE with \"-k\" appended, BASE cut so the whole fits in a label: the
suffix is never dropped, or two filesystems would write the same series."
  (let* ((suf (zfmt "-{d}" k))
         (keep-n (min (length base) (- +fs-label-max+ (length suf)))))
    (bstr-concat (subseq base 0 keep-n) suf)))

(defun fs-pick-all (mnts &optional (max +fs-max-fs+))
  "One pick per key (device, ZFS pool, APFS container): its size, its
shortest mount, and a label unique among the picks. A list of fs-pick."
  (let ((mv (coerce mnts 'simple-vector)) (out '()) (n 0))
    (dotimes (i (length mv))
      (block one
        (let ((m (svref mv i)))
          (dotimes (j i)
            (when (string= (fs-mnt-key (svref mv j)) (fs-mnt-key m)) (return-from one)))
          (let ((size (fs-mnt-size m)) (avail (fs-mnt-avail m)) (mount (fs-mnt-mount m)))
            (if (fs-mnt-zfs-pool m)
                ;; pool: size = avail + sum of used over its mounted datasets
                (let ((used 0))
                  (setf avail +max-u64+)
                  (loop for k from i below (length mv)
                        for o = (svref mv k)
                        when (string= (fs-mnt-key o) (fs-mnt-key m))
                          do (incf used (fs-mnt-used o))
                             (setf avail (min avail (fs-mnt-avail o)))
                             (when (< (length (fs-mnt-mount o)) (length mount)) (setf mount (fs-mnt-mount o))))
                  (setf size (+ used avail)))
                (loop for k from i below (length mv)
                      for o = (svref mv k)
                      when (and (string= (fs-mnt-key o) (fs-mnt-key m))
                                (< (length (fs-mnt-mount o)) (length mount)))
                        do (setf mount (fs-mnt-mount o))))
            (when (or (< size +fs-min-size+) (= n max)) (return-from one))
            (push (make-fs-pick :key (fs-mnt-key m) :mount mount :zfs (and (fs-mnt-zfs-pool m) t)
                                :size size :avail avail
                                :label (fs-cut (if (fs-mnt-zfs-pool m)
                                                   (fs-sanitize (fs-mnt-zfs-pool m))
                                                   (fs-label-for mount 1))
                                               +fs-label-max+))
                  out)
            (incf n)))))
    (let ((ps (nreverse out)))
      (fs-unique-labels ps)
      ps)))

(defun fs-unique-labels (ps)
  "Picks sharing a label take one more path component each round
(\"data\" -> \"a-data\"), up to the whole path; any left equal get \"-2\"..."
  (let ((pv (coerce ps 'simple-vector)))
    (loop for depth from 2 to 16
          do (let ((hit (make-array (length pv) :initial-element nil)) (clash nil))
               ;; find every clashing pick first, then lengthen them together
               (dotimes (i (length pv))
                 (dotimes (j (length pv))
                   (when (and (/= i j) (string= (fs-pick-label (svref pv i)) (fs-pick-label (svref pv j))))
                     (setf (svref hit i) (not (fs-pick-zfs (svref pv i))))
                     (setf clash (or clash (svref hit i))))))
               (unless clash (return-from fs-unique-labels nil))
               (dotimes (i (length pv))
                 (when (svref hit i)
                   (setf (fs-pick-label (svref pv i))
                         (fs-cut (fs-label-for (fs-pick-mount (svref pv i)) depth) +fs-label-max+))))))
    ;; still equal (the same path): the first keeps the label, the others
    ;; get -2, -3, ... in order ("data", "data-2", "data-3")
    (dotimes (i (length pv))
      (let* ((p (svref pv i)) (base (fs-pick-label p)) (k 2))
        (loop while (loop for j below i thereis (string= (fs-pick-label (svref pv j)) (fs-pick-label p)))
              do (setf (fs-pick-label p) (fs-suffixed base k))
                 (incf k))))
    nil))

(defun fs-label-for (mount parts &optional (cap +fs-label-max+))
  "The last PARTS path components joined with '-', sanitised; \"/\" is root."
  (when (string= mount "/") (return-from fs-label-for "root"))
  ;; a Windows drive, "C:\": its letter
  (when (and (<= 2 (length mount) 3)
             (alpha-char-p (char mount 0))
             (char= (char mount 1) #\:))
    (return-from fs-label-for (string-downcase (subseq mount 0 1))))
  (let* ((trimmed (string-right-trim "/" mount))
         (start (length trimmed)))
    (loop for k from 0
          while (and (< k parts) (> start 0))
          do (setf start (or (position #\/ trimmed :end start :from-end t) 0)))
    (let ((rest (string-left-trim "/" (subseq trimmed start)))
          (tb (make-sbuf)))
      (loop while (and (> (length rest) 0) (< (length tb) +fs-label-max+))
            do (let ((e (or (position #\/ rest) (length rest))))
                 (when (and (> (length tb) 0) (< (length tb) +fs-label-max+))
                   (vector-push-extend #\- tb))
                 (let ((l (min e (- +fs-label-max+ (length tb)))))
                   (loop for i below l do (vector-push-extend (char rest i) tb)))
                 (setf rest (if (< e (length rest)) (subseq rest (1+ e)) ""))))
      (fs-sanitize (coerce tb 'simple-string) cap))))

(defun fs-sanitize (s &optional (cap +fs-label-max+))
  (let ((n (min (length s) cap)))
    (if (zerop n)
        "fs"
        (let ((out (make-string n)))
          (dotimes (i n out)
            (let ((ch (char s i)))
              (setf (char out i)
                    (if (or (char<= #\a ch #\z) (char<= #\A ch #\Z) (char<= #\0 ch #\9)
                            (char= ch #\-) (char= ch #\_))
                        ch #\_))))))))

;;; ------------------------------------------------------------------ helpers

(sb-alien:define-alien-routine ("readlink" %fs-readlink) sb-alien:long
  (path sb-alien:c-string) (buf sb-sys:system-area-pointer) (n sb-alien:unsigned-long))
(sb-alien:define-alien-routine ("realpath" %fs-realpath) sb-sys:system-area-pointer
  (path sb-alien:c-string) (buf sb-sys:system-area-pointer))

(defun fs-readlink (path cap)
  "readlink(2) into a CAP-byte buffer: the target (cut to CAP, as C's is),
or nil when n <= 0."
  (let ((buf (make-octets cap)))
    (let ((n (sb-sys:with-pinned-objects (buf) (%fs-readlink path (sb-sys:vector-sap buf) cap))))
      (and (> n 0) (octets->bstr buf 0 n)))))

(defun fs-realpath (path)
  (let ((buf (make-octets 4097)))
    (let ((r (sb-sys:with-pinned-objects (buf) (%fs-realpath path (sb-sys:vector-sap buf)))))
      (and (/= 0 (sb-sys:sap-int r))
           (octets->bstr buf 0 (or (position 0 buf) 4096))))))

;;; ------------------------------------------------------------------ Linux

(defparameter *fs-linux-types*
  '("ext2" "ext3" "ext4" "xfs" "btrfs" "f2fs" "bcachefs" "zfs" "ntfs3" "ntfs" "exfat" "fuseblk" "vfat" "jfs" "reiserfs"))

;;; The fields of struct statfs the module uses.
(defstruct fs-linux-statfs (bsize 0) (blocks 0) (bfree 0) (bavail 0) (frsize 0))

(defun fs-unescape (s &optional (cap +fs-path-max+))
  "Undo the octal escapes /proc/self/mounts uses for space, tab, \\n and \\\\.
Null if the path does not fit in CAP bytes."
  (let ((out (make-sbuf (length s))) (i 0) (n (length s)))
    (loop while (< i n)
          do (when (= (length out) cap) (return-from fs-unescape nil))
             (if (and (char= (char s i) #\\) (< (+ i 3) n)
                      (zcatch (zparse-int (subseq s (1+ i) (+ i 4)) :u8 8) nil))
                 (progn (vector-push-extend (code-char (zparse-int (subseq s (1+ i) (+ i 4)) :u8 8)) out)
                        (incf i 4))
                 (progn (vector-push-extend (char s i) out) (incf i))))
    (coerce out 'simple-string)))

(defun fs-list-linux ()
  ;; the mount table can be large (containers, snaps): read it whole
  (let ((text (zcatch (sys-read-file "/proc/self/mounts" (ash 64 20)) nil)))
    (if text (fs-parse-mounts text #'fs-linux-statfs-call) '())))

(sb-alien:define-alien-routine ("statfs" %fs-statfs) sb-alien:int
  (path sb-alien:c-string) (buf sb-sys:system-area-pointer))

(defun fs-linux-statfs-call (path)
  "statfs(2) on Linux (x86_64/arm64 struct statfs layout), or nil."
  (if (not +sys-is-linux+)
      nil
      (let ((buf (make-octets 128)))
        (sb-sys:with-pinned-objects (buf)
          (unless (zerop (%fs-statfs path (sb-sys:vector-sap buf))) (return-from fs-linux-statfs-call nil)))
        (flet ((u (o) (let ((v 0)) (loop for i from 7 downto 0 do (setf v (logior (ash v 8) (aref buf (+ o i))))) v)))
          (make-fs-linux-statfs :bsize (i64 (u 8)) :blocks (u 16) :bfree (u 24) :bavail (u 32)
                                :frsize (i64 (u 72)))))))

(defun fs-parse-mounts (text statfs &optional (max +fs-max-mounts+))
  "The filesystems of a /proc/self/mounts text, measured with STATFS (a
function of the path returning an fs-linux-statfs or nil). A list of fs-mnt."
  (let ((out '()) (n 0))
    (dolist (line (split-scalar text #\Newline))
      (when (= n max) (return))
      (block one
        (let ((toks (tokenize-scalar line #\Space)))
          (when (< (length toks) 3) (return-from one))
          (destructuring-bind (dev mnt-esc ty &rest r) toks
            (declare (ignore r))
            (when (or (string= mnt-esc "/boot") (string= mnt-esc "/efi") (starts-with mnt-esc "/boot/"))
              (return-from one))
            (unless (member ty *fs-linux-types* :test #'string=) (return-from one))
            ;; a path too long to keep is skipped: cut, statfs would measure
            ;; another directory (or fail)
            (let* ((mnt (or (fs-unescape mnt-esc) (return-from one)))
                   (st (or (funcall statfs mnt) (return-from one)))
                   (bs (if (> (fs-linux-statfs-frsize st) 0) (fs-linux-statfs-frsize st) (fs-linux-statfs-bsize st)))
                   (is-zfs (string= ty "zfs"))
                   (pool (if is-zfs (subseq dev 0 (or (position #\/ dev) (length dev))) dev)))
              (when (> (length pool) +fs-path-max+) (return-from one))
              (let ((key (fs-cut (if is-zfs pool dev) +fs-path-max+)))
                (push (make-fs-mnt :key key :mount (fs-cut mnt +fs-path-max+)
                                   :zfs-pool (and is-zfs key)
                                   :size (* (fs-linux-statfs-blocks st) bs)
                                   :avail (* (fs-linux-statfs-bavail st) bs)
                                   :used (* (sat- (fs-linux-statfs-blocks st) (fs-linux-statfs-bfree st)) bs))
                      out)
                (incf n)))))))
    (nreverse out)))

(defun fs-linux-devs (key is-zfs)
  "Block devices (as in the `d.<d>` series) under a filesystem: partitions
map to their disk, device-mapper/md devices to their slaves, and a ZFS
pool to the disks whose udev record says zfs_member with the pool label."
  (let ((out (list "")))  ; a box holding the comma-separated list
    (cond
      (is-zfs
       (sys-do-dir (name "/sys/class/block")
         (block one
           (let* ((p (or (parse-z (zfmt "/sys/class/block/{s}/dev" name) 256) (return-from one)))
                  (dev (or (sys-read-small p 32) (return-from one)))
                  (up (or (parse-z (zfmt "/run/udev/data/b{s}" (trim dev '(#\Space #\Newline))) 256)
                          (return-from one)))
                  ;; a udev record lists every symlink: it can pass 4 KiB
                  (text (or (zcatch (sys-read-file up (ash 1 20)) nil) (return-from one))))
             (when (fs-zfs-member-of text key)
               (fs-add-disk out name))))))
      ((starts-with key "/dev/")
       (let ((real (and (parse-z key 256) (fs-realpath key))))
         (when real
           (fs-leaves out (subseq real (1+ (or (position #\/ real :from-end t) -1))) 0)))))
    (car out)))

(defun fs-leaves (out name depth)
  (when (> depth 4) (return-from fs-leaves))
  (let ((dir (zfmt "/sys/class/block/{s}/slaves" name))
        (any nil))
    (when (> (length dir) 256) (return-from fs-leaves))
    (sys-do-dir (sl dir)
      (setf any t)
      (when (<= (length sl) 64)
        (fs-leaves out sl (1+ depth))))
    (unless any (fs-add-disk out name))))

(defun fs-zfs-member-of (text pool)
  "Whether a udev record (/run/udev/data/bM:N) is a member of ZFS pool POOL."
  (let ((type-ok nil) (label-ok nil) (pre "E:ID_FS_LABEL="))
    (dolist (line (split-scalar text #\Newline))
      (when (string= line "E:ID_FS_TYPE=zfs_member") (setf type-ok t))
      (when (and (starts-with line pre) (string= (subseq line (length pre)) pool)) (setf label-ok t)))
    (and type-ok label-ok)))

(defun fs-add-disk (out name)
  "Append the whole disk of block device NAME (a partition's parent)."
  (let ((disk name)
        (pp (parse-z (zfmt "/sys/class/block/{s}/partition" name) 256)))
    (unless pp (return-from fs-add-disk))
    (when (sys-exists pp)
      (let ((t2 (fs-readlink (or (parse-z (zfmt "/sys/class/block/{s}" name) 256) (return-from fs-add-disk)) 512)))
        (when t2
          (let* ((last (or (position #\/ t2 :from-end t) (return-from fs-add-disk)))
                 (prev (or (position #\/ t2 :end last :from-end t) (return-from fs-add-disk))))
            (setf disk (subseq t2 (1+ prev) last))))))
    (fs-append-disk out disk)))

(defun fs-append-disk (out disk)
  "Add DISK to the comma-separated list in (car OUT) unless it is there (or
the list is full: path_max bytes, about 100 disk names)."
  (let ((cur (car out)))
    (when (member disk (split-scalar cur #\,) :test #'string=) (return-from fs-append-disk))
    (let ((sep (if (> (length cur) 0) 1 0)))
      (when (or (zerop (length disk)) (> (+ (length cur) sep (length disk)) +fs-path-max+))
        (return-from fs-append-disk))
      (setf (car out) (if (= sep 1) (bstr-concat cur "," disk) disk)))))

;;; ------------------------------------------------------------------ macOS

(defconstant +fs-mnt-local+ #x1000)
(defconstant +fs-mnt-dontbrowse+ #x100000)
(defconstant +fs-mnt-nowait+ 2)
(defconstant +fs-mac-statfs-size+ 2168)

(defun fs-list-mac ()
  #-darwin '()
  #+darwin
  (let ((getfsstat (sb-alien:extern-alien #+x86-64 "getfsstat$INODE64" #-x86-64 "getfsstat"
                                          (function sb-alien:int sb-sys:system-area-pointer sb-alien:int sb-alien:int))))
    ;; as many entries as are mounted (getfsstat with no buffer counts them)
    (let ((want (sb-alien:alien-funcall getfsstat (sb-sys:int-sap 0) 0 +fs-mnt-nowait+)))
      (when (<= want 0) (return-from fs-list-mac '()))
      (let* ((cap (+ want 16))
             (buf (make-octets (* cap +fs-mac-statfs-size+)))
             (cnt (sb-sys:with-pinned-objects (buf)
                    (sb-alien:alien-funcall getfsstat (sb-sys:vector-sap buf)
                                            (min (* cap +fs-mac-statfs-size+) +max-i32+) +fs-mnt-nowait+)))
             (out '()) (n 0))
        (when (<= cnt 0) (return-from fs-list-mac '()))
        (flet ((u32at (o) (logior (aref buf o) (ash (aref buf (+ o 1)) 8) (ash (aref buf (+ o 2)) 16) (ash (aref buf (+ o 3)) 24)))
               (u64at (o) (let ((v 0)) (loop for i from 7 downto 0 do (setf v (logior (ash v 8) (aref buf (+ o i))))) v))
               (cstr (o len) (octets->bstr buf o (or (position 0 buf :start o :end (+ o len)) (+ o len)))))
          (dotimes (k (min cnt cap))
            (when (= n +fs-max-mounts+) (return))
            (block one
              (let* ((o (* k +fs-mac-statfs-size+))
                     (flags (u32at (+ o 64))))
                (when (zerop (logand flags +fs-mnt-local+)) (return-from one))
                (let ((mnt (cstr (+ o 88) 1024))
                      (from (cstr (+ o 1112) 1024))
                      (ty (cstr (+ o 72) 16)))
                  (when (or (string= ty "devfs") (string= ty "autofs")) (return-from one))
                  ;; the sealed system volume and its siblings live under
                  ;; /System/Volumes; "/" stands for the whole boot container.
                  (when (starts-with mnt "/System/Volumes/") (return-from one))
                  (when (and (/= 0 (logand flags +fs-mnt-dontbrowse+)) (string/= mnt "/")) (return-from one))
                  (unless (starts-with from "/dev/disk") (return-from one))
                  ;; APFS container identity: /dev/diskNsM[sK] -> diskN
                  (let* ((dn (subseq from 5))
                         (e 4))
                    (loop while (and (< e (length dn)) (ascii-digit-p (char dn e))) do (incf e))
                    (let ((key (if (string= ty "apfs") (subseq dn 0 e) dn))
                          (bs (u32at o))
                          (blocks (u64at (+ o 8))) (bfree (u64at (+ o 16))) (bavail (u64at (+ o 24))))
                      (push (make-fs-mnt :key (fs-cut key +fs-path-max+) :mount (fs-cut mnt +fs-path-max+)
                                         :size (* blocks bs) :avail (* bavail bs)
                                         :used (* (sat- blocks bfree) bs))
                            out)
                      (incf n))))))))
        (nreverse out)))))

(defun fs-list-win ()
  #-win32 '()
  #+win32
  (let* ((buf (make-octets 1024))
         (n (sb-sys:with-pinned-objects (buf)
              (win-get-logical-drive-strings-w 512 (sb-sys:vector-sap buf))))
         (out '())
         (i 0))
    (loop while (and (< i n) (< (length out) +fs-max-mounts+))
          do (let ((end i))
               (loop while (and (< end n) (/= 0 (win-u16le buf (* 2 end)))) do (incf end))
               (when (> end i)
                 (let* ((root (win-from-wide-units buf (* 2 i) (- end i)))
                        (wroot (win-to-wide root))
                        (dtype (sb-sys:with-pinned-objects (wroot)
                                 (win-get-drive-type-w (sb-sys:vector-sap wroot)))))
                   (when (= dtype +win-drive-fixed+)
                     (let ((avail-b (make-octets 8))
                           (total-b (make-octets 8))
                           (free-b (make-octets 8)))
                       (when (/= 0 (sb-sys:with-pinned-objects (wroot avail-b total-b free-b)
                                     (win-get-disk-free-space-ex-w (sb-sys:vector-sap wroot)
                                                                   (sb-sys:vector-sap avail-b)
                                                                   (sb-sys:vector-sap total-b)
                                                                   (sb-sys:vector-sap free-b))))
                         (let* ((total (win-u64le total-b 0))
                                (avail (win-u64le avail-b 0))
                                (free (win-u64le free-b 0))
                                (used (sat- total free))
                                (letter (if (plusp (length root))
                                            (string-downcase (subseq root 0 1))
                                            "c"))
                                (mnt (bstr-concat (string-upcase letter) ":\\")))
                           (push (make-fs-mnt :key (fs-cut letter +fs-path-max+)
                                              :mount (fs-cut mnt +fs-path-max+)
                                              :size total :avail avail :used used)
                                 out)))))))
               (setf i (1+ end))))
    (nreverse out)))

(defun fs-list ()
  (cond (+sys-is-linux+ (fs-list-linux))
        (+sys-is-macos+ (fs-list-mac))
        (+sys-is-windows+ (fs-list-win))
        (t '())))
