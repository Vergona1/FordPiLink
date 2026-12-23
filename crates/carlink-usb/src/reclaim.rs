//! Bookkeeping of the host-phase supervisor that needs no USB (spec 01 section
//! 5.2): which attachment of the car a pump's end-of-life report belongs to.
//!
//! Every claim of the car (the first one and each re-claim) gets a generation
//! number. A pump sends its generation with its report. When the supervisor
//! drops an attachment it moves to the next generation, so a report that a
//! pump of the old attachment sent late is recognised and ignored instead of
//! tearing down the freshly re-claimed one.

/// What a pump sends when it ends: `(generation, pump name, why it ended)`.
pub type PumpReport = (u32, &'static str, String);

/// The generation of the current attachment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Generation(u32);

impl Generation {
    /// The generation of the first attachment.
    pub fn first() -> Self {
        Self(0)
    }

    /// The number pumps of the current attachment report with.
    pub fn current(self) -> u32 {
        self.0
    }

    /// Moves to the next generation: every report of the attachment that is
    /// being replaced becomes stale. Wraps around; only equality matters.
    pub fn bump(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }

    /// `true` when `report` comes from a pump of the current attachment.
    pub fn accepts(self, report: &PumpReport) -> bool {
        report.0 == self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_of_the_current_generation_are_accepted() {
        let g = Generation::first();
        assert!(g.accepts(&(g.current(), "iap2-in", "gone".into())));
    }

    #[test]
    fn late_reports_of_a_replaced_attachment_are_ignored() {
        let mut g = Generation::first();
        let old_in: PumpReport = (g.current(), "iap2-in", "ENODEV".into());
        let old_out: PumpReport = (g.current(), "iap2-out", "ENODEV".into());
        // The first report ends the attachment; the supervisor bumps and re-claims.
        assert!(g.accepts(&old_in));
        g.bump();
        // The second pump of the old attachment reports after the re-claim.
        assert!(!g.accepts(&old_out));
        assert!(!g.accepts(&old_in));
        // A pump of the new attachment is heard.
        assert!(g.accepts(&(g.current(), "ncm-rx", "stall".into())));
    }

    #[test]
    fn every_bump_makes_the_previous_generation_stale() {
        let mut g = Generation::first();
        for _ in 0..5 {
            let before = g.current();
            g.bump();
            assert_ne!(g.current(), before);
            assert!(!g.accepts(&(before, "x", String::new())));
        }
    }

    #[test]
    fn the_counter_wraps_without_panicking() {
        let mut g = Generation(u32::MAX);
        g.bump();
        assert_eq!(g.current(), 0);
        assert!(!g.accepts(&(u32::MAX, "x", String::new())));
    }
}
