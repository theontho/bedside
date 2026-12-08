package jobs

// Why there are no jobs, as the TUI jobs view and `vitals jobs` say it.
const (
	// MsgOff: job tracking is off in the daemon's config.
	MsgOff = "job tracking is off on this host (jobs = false in its vitals config)"
	// MsgOld: the daemon predates job tracking on this OS (no `jobs` info key).
	MsgOld = "this host's vitals daemon does not track agent-coord jobs (an older version)"
	// MsgNoAgentCoord: no agent-coord state on the host (agent-coord is optional).
	MsgNoAgentCoord = "agent-coord not found on this host (no state.json): no jobs to track"
)
