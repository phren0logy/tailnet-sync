// Package main is a C-callable shim around Tailscale's embedded node
// (tsnet), for platforms where the system Tailscale daemon cannot be asked
// about peers, such as phones. It is built with -buildmode=c-archive and
// linked into tailnet-sync's `embedded` feature.
//
// The shim does as little as possible:
//
//   - status and whois return exactly the JSON that `tailscale status
//     --json` and `tailscale whois --json` print, so the Rust side runs its
//     unchanged identity checks;
//   - connections are bridged to one end of a Unix socket pair, so the Rust
//     side uses ordinary file descriptors with read and write deadlines.
//
// Every function returns 0 or a valid result on success. On failure it
// returns -1 (or NULL) and writes the error text to the caller's errbuf, so
// concurrent calls never see each other's errors.
//
// tsn_interrupt ends everything in flight at once: pending dials and
// accepts, open connections and listeners. Apps call it before the system
// suspends them.
package main

/*
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"strconv"
	"sync"
	"syscall"
	"time"
	"unsafe"

	"tailscale.com/tsnet"
)

var (
	mu         sync.Mutex
	server     *tsnet.Server
	listeners  = map[int]net.Listener{}
	nextID     = 1
	generation C.ulonglong
	// Open bridges, tailnet side to local side, closed by tsn_interrupt.
	conns = map[net.Conn]net.Conn{}
	// The parent of all operations; tsn_interrupt cancels it and makes a new one.
	root, cancelRoot = context.WithCancel(context.Background())
)

// How long one status or whois call may take, like the CLI's 4 s limit.
const localLimit = 4 * time.Second

// fail writes err's text to the caller's buffer, truncated to fit.
func fail(err error, buf *C.char, size C.int) {
	if buf == nil || size <= 0 {
		return
	}
	out := unsafe.Slice((*byte)(unsafe.Pointer(buf)), int(size))
	n := copy(out[:len(out)-1], err.Error())
	out[n] = 0
}

//export tsn_free
func tsn_free(p *C.char) {
	C.free(unsafe.Pointer(p))
}

// tsn_start starts the node with its state in dir. It returns at once; the
// node logs in in the background. A new node needs an interactive login:
// poll tsn_status and show BackendState and AuthURL to the user.
//
//export tsn_start
func tsn_start(dir, hostname *C.char, ephemeral C.int, errbuf *C.char, errsize C.int) C.int {
	mu.Lock()
	defer mu.Unlock()
	if server != nil {
		fail(errors.New("the node is already started"), errbuf, errsize)
		return -1
	}
	s := &tsnet.Server{
		Dir:       C.GoString(dir),
		Hostname:  C.GoString(hostname),
		Ephemeral: ephemeral != 0,
		// Keep Tailscale's own logs out of the app's output.
		Logf:     func(string, ...any) {},
		UserLogf: func(string, ...any) {},
	}
	if err := s.Start(); err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	server = s
	return 0
}

func node() (*tsnet.Server, error) {
	mu.Lock()
	defer mu.Unlock()
	if server == nil {
		return nil, errors.New("the node is not started")
	}
	return server, nil
}

func reply(v any, err error, errbuf *C.char, errsize C.int) *C.char {
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	bytes, err := json.Marshal(v)
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	return C.CString(string(bytes))
}

//export tsn_generation
func tsn_generation() C.ulonglong {
	mu.Lock()
	defer mu.Unlock()
	return generation
}

func operation(g C.ulonglong) (context.Context, error) {
	mu.Lock()
	defer mu.Unlock()
	if g != generation {
		return nil, context.Canceled
	}
	return root, nil
}

// tsn_status returns the node's status as JSON, as `tailscale status --json`.
//
//export tsn_status
func tsn_status(g C.ulonglong, errbuf *C.char, errsize C.int) *C.char {
	parent, err := operation(g)
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	s, err := node()
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	client, err := s.LocalClient()
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	ctx, cancel := context.WithTimeout(parent, localLimit)
	defer cancel()
	status, err := client.Status(ctx)
	return reply(status, err, errbuf, errsize)
}

// tsn_whois returns who owns addr as JSON, as `tailscale whois --json`.
//
//export tsn_whois
func tsn_whois(g C.ulonglong, addr *C.char, errbuf *C.char, errsize C.int) *C.char {
	parent, err := operation(g)
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	s, err := node()
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	client, err := s.LocalClient()
	if err != nil {
		fail(err, errbuf, errsize)
		return nil
	}
	ctx, cancel := context.WithTimeout(parent, localLimit)
	defer cancel()
	who, err := client.WhoIs(ctx, C.GoString(addr))
	return reply(who, err, errbuf, errsize)
}

// bridge connects a tailnet connection to one end of a new Unix socket pair
// and returns the other end, which the caller owns. Closing either side
// closes both.
func bridge(conn net.Conn, parent context.Context) (C.int, error) {
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		conn.Close()
		return -1, err
	}
	syscall.CloseOnExec(fds[0])
	syscall.CloseOnExec(fds[1])
	noSigPipe(fds[0])
	file := os.NewFile(uintptr(fds[1]), "tailnet-bridge")
	local, err := net.FileConn(file)
	// FileConn duplicates the descriptor; the original is no longer needed.
	file.Close()
	if err != nil {
		conn.Close()
		syscall.Close(fds[0])
		return -1, err
	}
	mu.Lock()
	if parent.Err() != nil {
		// Interrupted after the dial or accept returned.
		mu.Unlock()
		local.Close()
		conn.Close()
		syscall.Close(fds[0])
		return -1, errors.New("interrupted")
	}
	conns[conn] = local
	mu.Unlock()
	go func() {
		io.Copy(conn, local)
		closeWrite(conn)
	}()
	go func() {
		io.Copy(local, conn)
		closeWrite(local)
		// Both directions are done once the peer has finished sending and
		// the app has closed its end. An interrupt closes both sides, so
		// the app's reads and writes fail at once.
		io.Copy(io.Discard, local)
		local.Close()
		conn.Close()
		mu.Lock()
		delete(conns, conn)
		mu.Unlock()
	}()
	return C.int(fds[0]), nil
}

func closeWrite(c net.Conn) {
	if cw, ok := c.(interface{ CloseWrite() error }); ok {
		cw.CloseWrite()
	} else {
		c.Close()
	}
}

// address writes a's "ip:port" form as a C string.
func address(a net.Addr, out *C.char, size C.int) {
	text := a.String()
	buf := unsafe.Slice((*byte)(unsafe.Pointer(out)), int(size))
	n := copy(buf[:len(buf)-1], text)
	buf[n] = 0
}

// tsn_dial connects to addr ("100.x.y.z:port") over the tailnet with a
// timeout in milliseconds. It writes this node's local address to local and
// returns a file descriptor the caller owns.
//
//export tsn_dial
func tsn_dial(g C.ulonglong, addr *C.char, timeoutMs C.int, local *C.char, size C.int, errbuf *C.char, errsize C.int) C.int {
	parent, err := operation(g)
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	s, err := node()
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	ctx, cancel := context.WithTimeout(parent, time.Duration(timeoutMs)*time.Millisecond)
	defer cancel()
	conn, err := s.Dial(ctx, "tcp", C.GoString(addr))
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	address(conn.LocalAddr(), local, size)
	fd, err := bridge(conn, parent)
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	return fd
}

// tsn_listen listens on port on this node's tailnet addresses and returns a
// listener ID for tsn_accept and tsn_close_listener.
//
//export tsn_listen
func tsn_listen(g C.ulonglong, port C.int, errbuf *C.char, errsize C.int) C.int {
	parent, err := operation(g)
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	s, err := node()
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	ln, err := s.Listen("tcp", net.JoinHostPort("", strconv.Itoa(int(port))))
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	mu.Lock()
	if parent.Err() != nil {
		mu.Unlock()
		ln.Close()
		fail(context.Canceled, errbuf, errsize)
		return -1
	}
	defer mu.Unlock()
	id := nextID
	nextID++
	listeners[id] = ln
	return C.int(id)
}

// tsn_accept waits for the next connection. It writes the peer's and this
// node's addresses and returns a file descriptor the caller owns.
//
//export tsn_accept
func tsn_accept(id C.int, remote *C.char, local *C.char, size C.int, errbuf *C.char, errsize C.int) C.int {
	mu.Lock()
	ln := listeners[int(id)]
	parent := root
	mu.Unlock()
	if ln == nil {
		fail(errors.New("the listener is closed"), errbuf, errsize)
		return -1
	}
	conn, err := ln.Accept()
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	address(conn.RemoteAddr(), remote, size)
	address(conn.LocalAddr(), local, size)
	fd, err := bridge(conn, parent)
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	return fd
}

//export tsn_close_listener
func tsn_close_listener(id C.int) {
	mu.Lock()
	ln := listeners[int(id)]
	delete(listeners, int(id))
	mu.Unlock()
	if ln != nil {
		ln.Close()
	}
}

// tsn_interrupt cancels pending dials, closes every listener (waking
// pending accepts) and closes every open connection. The node itself keeps
// running; listen again afterwards.
//
//export tsn_interrupt
func tsn_interrupt() {
	mu.Lock()
	generation++
	cancelRoot()
	root, cancelRoot = context.WithCancel(context.Background())
	closing := make([]io.Closer, 0, len(listeners)+len(conns))
	for id, ln := range listeners {
		closing = append(closing, ln)
		delete(listeners, id)
	}
	for c, local := range conns {
		closing = append(closing, c, local)
	}
	mu.Unlock()
	for _, c := range closing {
		c.Close()
	}
}

func main() {}
