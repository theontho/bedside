;;;; Tests for fs.lisp (ports of zig/src/fs.zig's tests).

(in-package :vitals)

(defun test-fs-mnt (key mount)
  (make-fs-mnt :key key :mount mount :size (ash 2 30) :avail (ash 1 30) :used (ash 1 30)))

(deftest fs-labels ()
  (check= "root" (fs-label-for "/" 1 64))
  (check= "models" (fs-label-for "/mnt/models" 1 64))
  (check= "My_Disk" (fs-label-for "/Volumes/My Disk" 1 64))
  (check= "a-data" (fs-label-for "/mnt/a/data" 2 64))
  (check= "mnt-a-data" (fs-label-for "/mnt/a/data" 5 64))
  (check= "fs" (fs-label-for "///" 1))
  (check= "/mnt/a b" (fs-unescape "/mnt/a\\040b")))

(deftest fs-same-last-component-gets-distinct-labels ()
  (let ((p (fs-pick-all (list (test-fs-mnt "/dev/sda1" "/mnt/a/data") (test-fs-mnt "/dev/sdb1" "/mnt/b/data")
                              (test-fs-mnt "/dev/sdc1" "/srv/models") (test-fs-mnt "/dev/sdd1" "/x/data")
                              (test-fs-mnt "/dev/sde1" "/y/data"))
                        8)))
    (check= 5 (length p))
    (check= '("a-data" "b-data" "models" "x-data" "y-data") (mapcar #'fs-pick-label p))))

(deftest fs-long-mount-paths-are-kept ()
  (let* ((long (bstr-concat "/Volumes/" (make-string 200 :initial-element #\a)))
         (e (make-fs-entry :mount (fs-cut long +fs-path-max+))))
    (check= long (fs-entry-mount e))))

(deftest fs-disk-lists-hold-more-than-a-dozen-disks ()
  ;; regression: the list was joined in 96 bytes; disks after ~12 were dropped
  (let ((s (list "")))
    (dotimes (i 40) (fs-append-disk s (zfmt "nvme{d}n1" i)))
    (fs-append-disk s "nvme3n1")
    (check= 40 (length (split-scalar (car s) #\,)))
    (check (ends-with (car s) ",nvme39n1"))))

(deftest fs-udev-records-past-4k-and-long-pool-names ()
  ;; regression: records were read into 4 KiB and the wanted line built in 128 bytes
  (let ((rec (make-sbuf)) (pool (make-string 200 :initial-element #\p)))
    (dotimes (i 120) (zprint rec "S:disk/by-id/wwn-0x5000c500{d:0>8}-part1\n" i))
    (zprint rec "E:ID_FS_TYPE=zfs_member\n")
    (zprint rec "E:ID_FS_LABEL={s}\n" pool)
    (check (> (length rec) 4096))
    (check (fs-zfs-member-of (coerce rec 'simple-string) pool))
    (check (not (fs-zfs-member-of (coerce rec 'simple-string) "p")))
    (check (not (fs-zfs-member-of "E:ID_FS_LABEL=tank\n" "tank")))
    (check (fs-zfs-member-of "E:ID_FS_TYPE=zfs_member\nE:ID_FS_LABEL=tank" "tank"))))

(deftest fs-mounts-longer-than-1024-are-skipped ()
  ;; regression: the path was cut to 1024 bytes before statfs, measuring
  ;; (and labelling) a different directory
  (let* ((seen '())
         (fake (lambda (path)
                 (push (length path) seen)
                 (make-fs-linux-statfs :bsize 4096 :blocks (ash 1 20) :bfree (ash 1 19) :bavail (ash 1 19))))
         (text (bstr-concat "/dev/nvme0n1p2 / ext4 rw 0 0\n"
                            "proc /proc proc rw 0 0\n"
                            "/dev/sda1 /mnt/" (make-string 1100 :initial-element #\x) " xfs rw 0 0\n"
                            ;; 1020 bytes, of which one escape: fits after unescaping
                            "/dev/sdb1 /mnt/a\\040b" (make-string (- 1020 (length "/mnt/a b")) :initial-element #\y)
                            " ext4 rw 0 0\n"
                            "tank/home /home zfs rw 0 0\n"))
         (m (fs-parse-mounts text fake)))
    (check= 3 (length m))
    (check= 3 (length seen))
    (check= "/" (fs-mnt-mount (first m)))
    (check= 1020 (length (fs-mnt-mount (second m))))
    (check (starts-with (fs-mnt-mount (second m)) "/mnt/a b"))
    (check= "tank" (fs-mnt-key (third m)))
    (check= "tank" (fs-mnt-zfs-pool (third m)))
    (check (every (lambda (l) (< l 1100)) seen))))

(deftest fs-label-suffixes-near-the-limit ()
  ;; regression: "{label}-2" did not fit in 80 bytes and the suffix was
  ;; dropped, so two filesystems wrote the same series
  (let* ((long (make-string +fs-label-max+ :initial-element #\L))
         (sfx (fs-suffixed long 2)))
    (check= +fs-label-max+ (length sfx))
    (check (ends-with sfx "L-2"))
    (check= "data-12" (fs-suffixed "data" 12)))
  ;; two filesystems at the same 80-character path (a 79-byte label)
  (let* ((path (bstr-concat "/" (make-string 79 :initial-element #\m)))
         (p (fs-pick-all (list (test-fs-mnt "/dev/sda1" path) (test-fs-mnt "/dev/sdb1" path)) 4)))
    (check= 2 (length p))
    (check (string/= (fs-pick-label (first p)) (fs-pick-label (second p))))
    (check (ends-with (fs-pick-label (second p)) "-2"))))

(deftest fs-three-filesystems-at-the-same-path ()
  ;; regression: the third was labelled data-2-3
  (let ((p (fs-pick-all (list (test-fs-mnt "/dev/sda1" "/data") (test-fs-mnt "/dev/sdb1" "/data")
                              (test-fs-mnt "/dev/sdc1" "/data") (test-fs-mnt "/dev/sdd1" "/data"))
                        4)))
    (check= '("data" "data-2" "data-3" "data-4") (mapcar #'fs-pick-label p))))

(deftest fs-zfs-pool-sums-datasets ()
  (let ((p (fs-pick-all (list (make-fs-mnt :key "tank" :mount "/tank/home" :zfs-pool "tank"
                                           :size (ash 3 30) :avail (ash 2 30) :used (ash 1 30))
                              (make-fs-mnt :key "tank" :mount "/tank" :zfs-pool "tank"
                                           :size (ash 4 30) :avail (ash 3 30) :used (ash 1 30))))))
    (check= 1 (length p))
    (check= "tank" (fs-pick-label (first p)))
    (check= "/tank" (fs-pick-mount (first p)))
    (check= (ash 4 30) (fs-pick-size (first p)))))

(deftest fs-refresh-lists-this-machine ()
  ;; the real mount table: / is always listed and gets fs.root.* (on Windows: fixed drives like C:\ -> fs.c.*)
  (let ((f (make-fs-fs)) (reg (make-series-registry)) (s (make-series-sample)))
    (series-sample-reset s 0 0)
    (fs-fs-sample f reg s 1)
    #+win32
    (progn
      (check (plusp (fs-fs-n f)))
      (let* ((e (svref (fs-fs-entries f) 0))
             (lbl (fs-entry-label e))
             (out (make-codec-buf)))
        (check (series-registry-find reg (bstr-concat "fs." lbl ".size")))
        (fs-fs-info f out)
        (check (search (bstr-concat "fs." lbl "=") (octets->bstr (codec-buf-items out))))))
    #-win32
    (progn
      (check (series-registry-find reg "fs.root.size"))
      (let ((out (make-codec-buf)))
        (fs-fs-info f out)
        (check (search "fs.root=/" (octets->bstr (codec-buf-items out))))))))
