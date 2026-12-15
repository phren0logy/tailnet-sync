// C interface for the iPhone prototype. Every call blocks, so call it off
// the main thread. Every call returns a JSON object that the caller frees
// with tsp_free: {"ok": ...} on success or {"error": "...", "kind": "..."}.
#ifndef TSPROBE_H
#define TSPROBE_H

#include <stdint.h>

// Start the embedded node, keeping its state in `dir`. Once per process.
char *tsp_start(const char *dir, const char *hostname);
// {"ok": {"state": "...", "url": "..." or null, "running": bool}}
char *tsp_login(void);
// {"ok": {"me": {...}, "peers": [{"id","name","ip","online"}], "tailnet": "..."}}
char *tsp_discover(void);
// Connect to the named peer's `exchange` listener and echo four frames.
// {"ok": {"peer": "...", "ms": n}}
char *tsp_connect(const char *peer);
// Accept one session and echo its frames.
// {"ok": {"peer": "...", "frames": n, "ms": n}}
char *tsp_listen_once(void);
void tsp_free(char *p);

#endif
