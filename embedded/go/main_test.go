package main

import (
	"context"
	"net"
	"testing"
	"time"
)

func TestInterruptedOperationsCannotJoinNewGeneration(t *testing.T) {
	old := tsn_generation()
	parent, err := operation(old)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(parent, localLimit)
	defer cancel()
	tsn_interrupt()
	select {
	case <-ctx.Done():
		if ctx.Err() != context.Canceled {
			t.Fatal(ctx.Err())
		}
	case <-time.After(time.Second):
		t.Fatal("lookup not canceled")
	}
	if _, err := operation(old); err != context.Canceled {
		t.Fatal("stale operation accepted")
	}
	if next, err := operation(tsn_generation()); err != nil || next.Err() != nil {
		t.Fatal("new operation canceled")
	}
}

func TestTransferDeadlineAndInterrupt(t *testing.T) {
	parent, err := operation(tsn_generation())
	if err != nil {
		t.Fatal(err)
	}
	a, b := net.Pipe()
	defer b.Close()
	id, err := register(a, parent)
	if err != nil {
		t.Fatal(err)
	}
	defer tsn_close(id)
	buf := make([]byte, 4)
	if transfer(int(id), buf, false, 10*time.Millisecond) != -2 {
		t.Fatal("missing read timeout")
	}
	if transfer(int(id), buf, true, 10*time.Millisecond) != -2 {
		t.Fatal("missing write timeout")
	}
	go b.Write([]byte("test"))
	if transfer(int(id), buf, false, time.Second) != 4 || string(buf) != "test" {
		t.Fatal("bad payload")
	}
	done := make(chan int, 1)
	go func() { done <- transfer(int(id), buf, false, time.Minute) }()
	tsn_interrupt()
	select {
	case n := <-done:
		if n > 0 || n == -2 {
			t.Fatalf("unexpected read result %d", n)
		}
	case <-time.After(time.Second):
		t.Fatal("read still blocked")
	}
	if transfer(int(id), buf, true, time.Second) != -1 {
		t.Fatal("interrupted ID reused")
	}
	c, d := net.Pipe()
	defer d.Close()
	if _, err = register(c, parent); err == nil {
		t.Fatal("stale connection accepted")
	}
}
