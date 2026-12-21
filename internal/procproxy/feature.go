package procproxy

import "singctl/internal/feature"

// FeatureDescriptor describes per-process proxying for the CLI.
func FeatureDescriptor() feature.Descriptor {
	return feature.Descriptor{
		Name:    "procproxy",
		Title:   "Process proxying",
		Summary: "by PID / launch / restart",
		Doc: "On macOS — per-app capture by bundle ID via the system extension. " +
			"On other platforms — launch a command with proxy-env forwarded; " +
			"per-PID routing of existing processes is unsupported. " +
			"--restart-pid restarts an already-running process in proxy mode.",
		Flags: []feature.FlagSpec{
			{Names: []string{"route-pid"}, Placeholder: "<pid>", Repeatable: true,
				Usage: "route a process by PID through the proxy (macOS system extension)"},
			{Names: []string{"restart-pid"}, Placeholder: "<pid>", Repeatable: true,
				Usage: "restart a process in proxy mode"},
			{Names: []string{"launch"}, Placeholder: "-- <cmd>",
				Usage: "launch a command through the proxy"},
		},
	}
}
