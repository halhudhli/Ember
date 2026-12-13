package app.ember.bench

// Removed: the OkHttp HTTP/2 shim was reverted after Claude's
// diagnosis (slowness was architectural, not the HTTP client).
// Networking is pooled ureq in Rust with per-request timeouts and
// a 6-per-host poster scheduler; HTTP/2 is re-decided only from
// perf-lab measurements. File kept as an empty stub so the
// selected-files push can retire it without a delete approval.
internal object NetRemoved
