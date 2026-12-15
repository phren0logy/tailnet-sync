package main

import "syscall"

// noSigPipe makes a write to a closed peer return EPIPE instead of raising
// SIGPIPE, which would end an iOS or macOS app that does not ignore it.
func noSigPipe(fd int) {
	syscall.SetsockoptInt(fd, syscall.SOL_SOCKET, syscall.SO_NOSIGPIPE, 1)
}
