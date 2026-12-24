//! What the probe concludes from its log and its power samples. Platform
//! neutral and free of USB, so the conclusions the owner acts on (is the
//! single cable good enough?) are tested everywhere; the run is in `probe`.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Below this external 5 V reading the probe calls it a dip (spec 01 section 9).
pub const DIP_THRESHOLD_V: f64 = 4.7;
/// Bytes of the previous log read for the verdict.
const VERDICT_TAIL_BYTES: u64 = 64 * 1024;
/// End of the ep0 line of a role-switch request. `ffs` writes that line, and
/// the probe fsyncs it, before the ACK goes out.
pub const ROLE_SWITCH_SUFFIX: &str = "ROLE SWITCH";
/// Text of the ep0 line that takes a role-switch request back: the car
/// cancelled it, so the ACK never went out.
pub const ROLE_SWITCH_CANCELLED: &str = "ROLE SWITCH CANCELLED by the car before the ACK";

/// Parses `vcgencmd pmic_read_adc EXT5V_V` output, e.g.
/// `EXT5V_V volt(24)=5.09870000V` (a Pi 5) or `EXT5V_V volt=4.9871V`.
pub fn parse_ext5v(text: &str) -> Option<f64> {
    let (_, after) = text.split_once("volt")?.1.split_once('=')?;
    let number: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    number.parse().ok()
}

/// The kind field of a probe log line (`t=5ms ack ...` gives `ack`).
fn line_kind(line: &str) -> Option<&str> {
    line.split_whitespace().nth(1)
}

/// What a line says about the role switch: `Some(true)` when it was, or was
/// about to be, ACKed, `Some(false)` when the request was cancelled. The `ack`
/// line is written after the ACK and may never reach the disk; the ep0 line of
/// the request is there before it.
fn role_switch(line: &str) -> Option<bool> {
    let line = line.trim_end();
    match line_kind(line) {
        Some("ack") => Some(true),
        Some("ep0") if line.ends_with(ROLE_SWITCH_SUFFIX) => Some(true),
        Some("ep0") if line.ends_with(ROLE_SWITCH_CANCELLED) => Some(false),
        _ => None,
    }
}

/// Ends a last line that a power cut left incomplete, so that the next line
/// does not become a part of it (a lost `start` would merge two runs).
pub fn end_cut_line(log: &Path) -> std::io::Result<()> {
    let mut f = match OpenOptions::new().read(true).append(true).open(log) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        opened => opened?,
    };
    if f.metadata()?.len() == 0 {
        return Ok(());
    }
    let mut last = [0u8];
    f.seek(SeekFrom::End(-1))?;
    f.read_exact(&mut last)?;
    if last != *b"\n" {
        f.write_all(b"\n")?;
    }
    Ok(())
}

/// The last [`VERDICT_TAIL_BYTES`] of a file, without its first (cut) line
/// when the file was longer than that.
fn read_tail(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(VERDICT_TAIL_BYTES);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start == 0 {
        return Some(text);
    }
    Some(
        text.split_once('\n')
            .map_or(String::new(), |(_, rest)| rest.to_owned()),
    )
}

/// The previous run's verdict, from the tail of its log. Only the lines after
/// the last `start` count: an older run says nothing about the previous one.
pub fn previous_run_verdict(log: &Path) -> String {
    let Some(text) = read_tail(log) else {
        return "no previous probe log".into();
    };
    let all: Vec<&str> = text.lines().collect();
    let first = all
        .iter()
        .rposition(|l| line_kind(l) == Some("start"))
        .unwrap_or(0);
    let run = &all[first..];
    let has = |kind: &str| run.iter().any(|l| line_kind(l) == Some(kind));
    let verdict = if has("window-complete") {
        if has("verdict") {
            "previous run completed its power window"
        } else {
            "previous run completed its power window, but stopped before it finished: power was lost or the probe was killed after the window"
        }
    } else if run.iter().rev().find_map(|l| role_switch(l)) == Some(true) {
        "previous run ended INSIDE the power window: the car cut power at or after the role switch (VBUS dip)"
    } else {
        "previous run never reached the role switch"
    };
    verdict.into()
}

/// The conclusion about the 5 V supply from the lowest reading of this run.
/// `None` is no measurement, which is not the same as no dip.
pub fn power_verdict(min_ext5v: Option<f64>) -> &'static str {
    match min_ext5v {
        Some(v) if v < DIP_THRESHOLD_V => {
            "DIP below 4.7 V: use hold-up hardware or a separate 5 V feed"
        }
        Some(_) => "no reading below 4.7 V during the window",
        None => "UNKNOWN: EXT5V_V was not measured",
    }
}

/// The warning for a run that sampled much more slowly than configured: a dip
/// shorter than the real interval can fall between two readings.
pub fn interval_warning(mean_interval_ms: Option<f64>, sample_ms: u64) -> Option<String> {
    match mean_interval_ms {
        Some(mean) if mean > sample_ms as f64 * 3.0 => Some(format!(
            "power was sampled every {mean:.1} ms, not every {sample_ms} ms (usb.power.probe_sample_ms); a dip shorter than {mean:.1} ms can be missed"
        )),
        Some(_) => None,
        None => Some("fewer than two power samples in the window; a dip can be missed".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verdict(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("probe.log");
        std::fs::write(&p, text).unwrap();
        previous_run_verdict(&p)
    }

    #[test]
    fn parses_pmic_output() {
        assert_eq!(parse_ext5v("EXT5V_V volt=4.9871V\n"), Some(4.9871));
        assert_eq!(parse_ext5v(" EXT5V_V volt(24)=5.09870000V\n"), Some(5.0987));
        assert_eq!(parse_ext5v("garbage"), None);
    }

    #[test]
    fn verdict_reads_the_log_tail() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            previous_run_verdict(&dir.path().join("probe.log")),
            "no previous probe log"
        );
        assert!(verdict("t=1ms start x\nt=5ms ack 40 51\nt=9ms sample y\n").contains("INSIDE"));
        assert_eq!(
            verdict("t=5ms ack a\nt=9ms window-complete \nt=9ms verdict x\n"),
            "previous run completed its power window"
        );
        assert!(verdict("t=1ms start x\n").contains("never reached"));
    }

    #[test]
    fn a_cut_right_after_the_ack_is_inside_the_window() {
        // Power went before the `ack` line reached the disk: only the ep0 line,
        // fsynced before the ACK, is left.
        assert!(
            verdict(
                "t=1ms start x\nt=5ms ep0 c1 bm=40 req=51 wValue=0001 wIndex=0000 wLength=0 -> ack (role_switch_request) ROLE SWITCH\n"
            )
            .contains("INSIDE the power window")
        );
    }

    #[test]
    fn other_ep0_requests_do_not_count_as_the_role_switch() {
        assert!(
            verdict("t=1ms start x\nt=2ms ep0 c1 -> ack (power_offer)\n").contains("never reached")
        );
        assert!(verdict("t=1ms ack 40 51\nt=2ms ep0 c1 -> ack (power_offer)\n").contains("INSIDE"));
    }

    #[test]
    fn an_older_run_does_not_speak_for_the_previous_one() {
        let died = "t=1ms start x\nt=5ms ack 40 51\n";
        let quiet =
            "t=1ms start mode=Switch previous=\"previous run ended INSIDE\"\nt=2ms presented y\n";
        assert!(verdict(&format!("{died}{quiet}")).contains("never reached"));
        let done = "t=1ms start x\nt=5ms ack a\nt=9ms window-complete \nt=9ms verdict z\n";
        assert!(verdict(&format!("{done}{died}")).contains("INSIDE"));
    }

    #[test]
    fn a_line_cut_by_the_power_loss_does_not_swallow_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("probe.log");
        end_cut_line(&p).unwrap();
        assert!(!p.exists(), "a missing log stays missing");
        std::fs::write(&p, "t=1ms start x\nt=5ms ack 40 51\nt=9ms sampl").unwrap();
        assert!(previous_run_verdict(&p).contains("INSIDE"));
        // The next run starts, sees no role switch and ends.
        end_cut_line(&p).unwrap();
        carlink_core::fsutil::append_line_synced(&p, "t=0ms start y").unwrap();
        end_cut_line(&p).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.ends_with("sampl\nt=0ms start y\n"));
        assert!(previous_run_verdict(&p).contains("never reached"));
    }

    #[test]
    fn a_cancelled_request_is_not_a_role_switch_unless_it_is_repeated() {
        let asked = "t=5ms ep0 c1 -> ack (role_switch_request) ROLE SWITCH\n";
        let cancelled = format!("t=9ms ep0 {ROLE_SWITCH_CANCELLED}\n");
        let log = format!("t=1ms start x\n{asked}{cancelled}");
        assert!(verdict(&log).contains("never reached"));
        assert!(verdict(&format!("{log}{asked}")).contains("INSIDE"));
    }

    #[test]
    fn a_run_that_stops_after_the_window_is_reported() {
        assert!(
            verdict("t=1ms start x\nt=5ms ack a\nt=9ms window-complete \n")
                .contains("stopped before it finished")
        );
    }

    #[test]
    fn verdict_only_reads_the_tail_of_a_large_log() {
        let filler = "t=1ms filler x\n".repeat(10_000);
        // The role switch is outside the tail.
        assert_eq!(
            verdict(&format!("t=0ms ack old\n{filler}")),
            "previous run never reached the role switch"
        );
        // A completed window proves the role switch even when its line is cut.
        assert_eq!(
            verdict(&format!(
                "t=0ms ack old\n{filler}t=9ms window-complete \nt=9ms verdict x\n"
            )),
            "previous run completed its power window"
        );
    }

    #[test]
    fn an_unreadable_supply_is_not_reported_as_good() {
        assert!(power_verdict(Some(4.69)).starts_with("DIP"));
        assert!(power_verdict(Some(4.98)).starts_with("no reading below"));
        assert!(power_verdict(None).starts_with("UNKNOWN"));
    }

    #[test]
    fn slow_sampling_is_reported() {
        assert_eq!(interval_warning(Some(12.0), 10), None);
        assert_eq!(interval_warning(Some(30.0), 10), None);
        let slow = interval_warning(Some(48.25), 10).unwrap();
        assert!(slow.contains("48.2") && slow.contains("every 10 ms"));
        assert!(interval_warning(None, 10).is_some());
    }
}
