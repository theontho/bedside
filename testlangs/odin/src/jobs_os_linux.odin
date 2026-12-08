#+build linux
// Linux part of the job tracker's state (jobs.odin): machine energy to
// apportion and NVML per-process buffers.
package vitals

Tracker_Os :: struct {
	acc_busy_us:    f64,
	acc_pkg_j:      f64,
	acc_pkg_known:  bool,
	acc_gpu_j:      [NV_MAX_DEVS]f64,
	last_gpu_query: i64,
	procs_buf:      []Nv_Process_Info,
	putil_buf:      []Nv_Process_Util,
}
