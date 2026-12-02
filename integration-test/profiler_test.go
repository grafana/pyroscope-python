package integrationtest

import (
	"flag"
	"fmt"
	"os"
	"slices"
	"testing"
)

var profiler = flag.String("profiler", "all", "CPU implementation to test: all, py-spy, signal")

func TestMain(m *testing.M) {
	flag.Parse()
	if !slices.Contains([]string{"all", "py-spy", "signal"}, *profiler) {
		fmt.Fprintf(os.Stderr, "invalid -profiler=%q; want all, py-spy, or signal\n", *profiler)
		os.Exit(2)
	}
	os.Exit(m.Run())
}

func skipUnlessProfiler(t *testing.T, implementations ...string) {
	t.Helper()
	if *profiler != "all" && !slices.Contains(implementations, *profiler) {
		t.Skipf("not part of the %s profiler suite", *profiler)
	}
}

func (c profileConfig) profilerName() string {
	if c.signalTimer != "" {
		return "signal"
	}
	return "py-spy"
}
