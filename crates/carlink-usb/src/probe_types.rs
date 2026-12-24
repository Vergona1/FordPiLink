//! Result and mode types of the `carlink-probe` run. Platform neutral, so the
//! binary's summary code compiles everywhere; the run itself is in `probe`, its
//! conclusions are in `probe_log`.

/// What the probe does after the ACK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeMode {
    /// Stay a device after the ACK; sample the window; exit.
    NoSwitch,
    /// Flip to host, list the car's interfaces, sample across the flip, revert.
    Switch,
}

/// What the probe found, for the caller to print.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeReport {
    /// ACK time since probe start, ms (`None`: the car never sent `40 51`).
    pub ack_ms: Option<u128>,
    /// Lowest EXT5V_V reading in the window, when readable.
    pub min_ext5v: Option<f64>,
    /// `true` when the reading fell below 4.7 V. `false` proves nothing when
    /// `min_ext5v` is `None`.
    pub dip: bool,
    /// Mean time between two power samples, ms (`None`: fewer than two).
    pub mean_interval_ms: Option<f64>,
    /// Verdict about the previous run, read from the log before this run.
    pub previous_run: String,
    /// The car's device, when the flip happened and the car was found.
    pub car: Option<String>,
}
