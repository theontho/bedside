#+build darwin
// Per-job tracking needs cgroups: Linux only.
package vitals

Tracker :: struct {}

tracker_destroy :: proc(t: ^Tracker) {}
