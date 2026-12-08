#+build darwin
// macOS part of the job tracker's state (jobs.odin): the process table
// snapshot and the proc_pid_rusage reader's settings.
package vitals

Tracker_Os :: struct {
	raw:            [dynamic]u8,
	procs:          [dynamic]Proc_Entry, // sorted by ppid, then pid
	tb_num, tb_den: u64,
	v6_ok:          bool,
}
