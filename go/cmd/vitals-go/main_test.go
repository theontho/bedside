package main

import "testing"

func TestCommandAfterOptions(t *testing.T) {
	// Zig regression: `vitals --data D daemon` started the TUI
	cases := []struct {
		in   []string
		want []string
	}{
		{[]string{"--data", "D", "daemon"}, []string{"daemon"}},
		{[]string{"--config=X", "status"}, []string{"status"}},
		{[]string{"import-host-telemetry", "--data", "D", "DIR"}, []string{"import-host-telemetry", "DIR"}},
		{[]string{"--data", "D", "import-host-telemetry", "DIR"}, []string{"import-host-telemetry", "DIR"}},
		{[]string{"--dump", "80x24", "--host", "h"}, nil},
	}
	for _, c := range cases {
		got, bad := splitArgs(c.in)
		if bad >= 0 || len(got) != len(c.want) {
			t.Fatal(c.in, got)
		}
		for i := range got {
			if got[i] != c.want[i] {
				t.Fatal(c.in, got)
			}
		}
	}
	if _, bad := splitArgs([]string{"status", "--nope"}); bad != 1 {
		t.Fatal(bad)
	}
}
