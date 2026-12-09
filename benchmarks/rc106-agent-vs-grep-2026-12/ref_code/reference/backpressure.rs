//! Per-keyspace write backpressure, ported from fjall (the current release
//! line, as checked out in the peer workspace).
//!
//! The peer spins, sleeps and loops inside its write path; here the same
//! decision is returned as data so it can be tested.

/// A blocking wait: loop `sleep(sleep_ms)` while the watched count is still
/// `>= until_below`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Halt {
    pub until_below: usize,
    pub sleep_ms: u64,
}

/// What one write does to slow itself down.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BackpressurePlan {
    /// Busy-loop iterations of the write stall (0 = no stall).
    pub spin_iterations: usize,
    /// Halt on the number of L0 runs, if any.
    pub l0_halt: Option<Halt>,
    /// Halt on the number of sealed (immutable, not yet flushed) memtables.
    pub sealed_memtable_halt: Option<Halt>,
    /// Whether the peer reports this write as throttled.
    pub throttled: bool,
}

/// The backpressure the peer applies to a write in a keyspace whose tree has
/// `l0_runs` runs in level 0 and `sealed_memtables` sealed memtables, when
/// write stalls are (or are not) disabled in the database config.
pub fn plan(l0_runs: usize, sealed_memtables: usize, write_stalls_disabled: bool) -> BackpressurePlan {
    // fjall src/keyspace/mod.rs:844-872, src/keyspace/write_delay.rs
    let mut p = BackpressurePlan { spin_iterations: 0, l0_halt: None, sealed_memtable_halt: None, throttled: false };
    if write_stalls_disabled {
        return p;
    }
    if l0_runs >= 20 {
        if (20..30).contains(&l0_runs) {
            p.spin_iterations = (l0_runs - 20) * 10_000;
        }
        if l0_runs >= 30 {
            p.l0_halt = Some(Halt { until_below: 30, sleep_ms: 10 });
        }
        p.throttled = true;
    }
    if sealed_memtables >= 4 {
        p.sealed_memtable_halt = Some(Halt { until_below: 4, sleep_ms: 100 });
        p.throttled = true;
    }
    p
}

/// The peer's default per-keyspace max memtable size, in bytes.
pub fn default_max_memtable_size() -> u64 {
    64 * 1_024 * 1_024
}

/// Whether a write that leaves the active memtable at `memtable_size` bytes
/// requests a memtable rotation.
pub fn should_rotate_memtable(memtable_size: u64, max_memtable_size: u64) -> bool {
    memtable_size > max_memtable_size
}
