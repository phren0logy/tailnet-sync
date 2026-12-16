// Package main embeds Tailscale tsnet. Rust owns opaque connection IDs.
// Go owns the streams and their deadlines. No borrowed buffer is retained.
// Setup and identity calls use per-call error buffers. Reads and writes
// return a byte count, -1 for a failed connection or -2 for a timeout.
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
	conns      = map[int]net.Conn{}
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

// Register under the interrupt lock so a late dial cannot outlive cancellation.
func register(conn net.Conn, parent context.Context) (C.int, error) {
	mu.Lock()
	if err := parent.Err(); err != nil {
		mu.Unlock()
		conn.Close()
		return -1, err
	}
	id := nextID
	nextID++
	conns[id] = conn
	mu.Unlock()
	return C.int(id), nil
}

// The slice borrows the caller's buffer only for the synchronous Read/Write.
// A timeout is distinct from EOF. Return progress first even on a short read.
func transfer(id int, data []byte, write bool, limit time.Duration) int {
	mu.Lock()
	c := conns[id]
	mu.Unlock()
	if c == nil {
		return -1
	}
	deadline := time.Now().Add(limit)
	var n int
	var err error
	if write {
		if c.SetWriteDeadline(deadline) != nil {
			return -1
		}
		n, err = c.Write(data)
	} else {
		if c.SetReadDeadline(deadline) != nil {
			return -1
		}
		n, err = c.Read(data)
	}
	if n > 0 || err == nil || errors.Is(err, io.EOF) {
		return n
	}
	if errors.Is(err, os.ErrDeadlineExceeded) {
		return -2
	}
	return -1
}

//export tsn_read
func tsn_read(id C.int, buf *C.char, size C.int, nanos C.longlong) C.int {
	return C.int(transfer(int(id), unsafe.Slice((*byte)(unsafe.Pointer(buf)), int(size)), false, time.Duration(nanos)))
}

//export tsn_write
func tsn_write(id C.int, buf *C.char, size C.int, nanos C.longlong) C.int {
	return C.int(transfer(int(id), unsafe.Slice((*byte)(unsafe.Pointer(buf)), int(size)), true, time.Duration(nanos)))
}

//export tsn_close
func tsn_close(id C.int) {
	mu.Lock()
	c := conns[int(id)]
	delete(conns, int(id))
	mu.Unlock()
	if c != nil {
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
// returns a connection ID the caller owns.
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
	idConn, err := register(conn, parent)
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	return idConn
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
// node's addresses and returns a connection ID the caller owns.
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
	idConn, err := register(conn, parent)
	if err != nil {
		fail(err, errbuf, errsize)
		return -1
	}
	return idConn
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
	for id, c := range conns {
		delete(conns, id)
		closing = append(closing, c)
	}
	mu.Unlock()
	for _, c := range closing {
		c.Close()
	}
}

func main() {}
