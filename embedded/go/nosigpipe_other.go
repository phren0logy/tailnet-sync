//go:build !darwin && !ios

package main

// noSigPipe is only needed on Apple platforms. Rust programs ignore
// SIGPIPE on Linux, and Linux apps embedding this choose for themselves.
func noSigPipe(int) {}
