package main

import (
	"context"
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
