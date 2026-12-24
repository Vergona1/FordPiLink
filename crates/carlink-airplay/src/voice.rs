//! Steering-wheel voice button gesture decoder (spec 07 §7.2).
//!
//! Pure: the car's `requestSiri` actions go in with a monotonic timestamp, and
//! [`VoiceTrigger`]s come out. Timers are driven by [`VoiceButton::tick`], so the
//! decoder never sleeps and tests can script any arrival order.

use carlink_core::config::link::VoiceButtonConfig;
use carlink_core::input::{SiriAction, VoiceTrigger};

/// Gesture state (spec 07 §7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gesture {
    Idle,
    /// Prewarm seen; waiting for a press until `deadline`.
    Armed {
        deadline: u64,
    },
    /// Button held since `since`; released by ButtonUp or `deadline`.
    Down {
        since: u64,
        deadline: u64,
    },
}

/// Decodes `requestSiri` actions (or HID voice edges) into voice triggers.
#[derive(Debug)]
pub struct VoiceButton {
    cfg: VoiceButtonConfig,
    state: Gesture,
    last_activate: Option<u64>,
}

impl VoiceButton {
    /// A decoder with the `[carplay.voice]` timers.
    pub fn new(cfg: VoiceButtonConfig) -> Self {
        Self {
            cfg,
            state: Gesture::Idle,
            last_activate: None,
        }
    }

    /// Feeds one `siriAction`. Returns the triggers it produced, in order.
    pub fn on_action(&mut self, action: SiriAction, now_ms: u64) -> Vec<VoiceTrigger> {
        match action {
            SiriAction::Prewarm => self.prewarm(now_ms),
            SiriAction::ButtonDown => self.down(now_ms),
            SiriAction::ButtonUp => self.up(now_ms),
        }
    }

    /// Feeds a HID voice-usage edge (spec 03 §3.4 defensive rule). Ignored
    /// unless `accept_hid_voice_usage` is set.
    pub fn on_hid_edge(&mut self, pressed: bool, now_ms: u64) -> Vec<VoiceTrigger> {
        if !self.cfg.accept_hid_voice_usage {
            return Vec::new();
        }
        if pressed {
            self.down(now_ms)
        } else {
            self.up(now_ms)
        }
    }

    /// Advances timers to `now_ms`. Call after `next_deadline` passes.
    pub fn tick(&mut self, now_ms: u64) -> Vec<VoiceTrigger> {
        match self.state {
            Gesture::Armed { deadline } if now_ms >= deadline => {
                self.state = Gesture::Idle;
                vec![VoiceTrigger::PrewarmExpired]
            }
            Gesture::Down { since, deadline } if now_ms >= deadline => {
                self.state = Gesture::Idle;
                let held = deadline.saturating_sub(since);
                vec![VoiceTrigger::Release {
                    held_ms: clamp_ms(held),
                }]
            }
            _ => Vec::new(),
        }
    }

    /// Ends a gesture that can no longer finish, because the car is gone: a
    /// held button is released now, a prewarm expires.
    pub fn cancel(&mut self, now_ms: u64) -> Vec<VoiceTrigger> {
        match std::mem::replace(&mut self.state, Gesture::Idle) {
            Gesture::Idle => Vec::new(),
            Gesture::Armed { .. } => vec![VoiceTrigger::PrewarmExpired],
            Gesture::Down { since, .. } => vec![VoiceTrigger::Release {
                held_ms: clamp_ms(now_ms.saturating_sub(since)),
            }],
        }
    }

    /// The next time `tick` has work to do, if any.
    pub fn next_deadline(&self) -> Option<u64> {
        match self.state {
            Gesture::Idle => None,
            Gesture::Armed { deadline } | Gesture::Down { deadline, .. } => Some(deadline),
        }
    }

    fn prewarm(&mut self, now_ms: u64) -> Vec<VoiceTrigger> {
        let deadline = now_ms.saturating_add(self.cfg.arm_timeout_ms);
        match self.state {
            Gesture::Idle => {
                self.state = Gesture::Armed { deadline };
                vec![VoiceTrigger::Prewarm]
            }
            // A repeated prewarm only restarts the arm timer (spec 07 §7.2).
            Gesture::Armed { .. } => {
                self.state = Gesture::Armed { deadline };
                Vec::new()
            }
            // A prewarm while the button is held is noise.
            Gesture::Down { .. } => Vec::new(),
        }
    }

    fn down(&mut self, now_ms: u64) -> Vec<VoiceTrigger> {
        match self.state {
            Gesture::Down { .. } => Vec::new(),
            Gesture::Idle | Gesture::Armed { .. } => {
                let out = self.activate(now_ms);
                // A debounced press changes nothing: no `Release` may follow an
                // `Activate` that was never emitted.
                if !out.is_empty() {
                    self.state = Gesture::Down {
                        since: now_ms,
                        deadline: now_ms.saturating_add(self.cfg.down_timeout_ms),
                    };
                }
                out
            }
        }
    }

    fn up(&mut self, now_ms: u64) -> Vec<VoiceTrigger> {
        match self.state {
            Gesture::Down { since, .. } => {
                self.state = Gesture::Idle;
                vec![VoiceTrigger::Release {
                    held_ms: clamp_ms(now_ms.saturating_sub(since)),
                }]
            }
            Gesture::Idle | Gesture::Armed { .. } => {
                // The car sent only a release: a tap with no measured hold. A
                // debounced tap is dropped whole and the state stays as it was.
                let mut out = self.activate(now_ms);
                if !out.is_empty() {
                    self.state = Gesture::Idle;
                    out.push(VoiceTrigger::Release { held_ms: 0 });
                }
                out
            }
        }
    }

    /// `Activate`, unless it follows the previous one within the debounce window.
    fn activate(&mut self, now_ms: u64) -> Vec<VoiceTrigger> {
        if let Some(prev) = self.last_activate
            && now_ms.saturating_sub(prev) < self.cfg.debounce_ms
        {
            return Vec::new();
        }
        self.last_activate = Some(now_ms);
        vec![VoiceTrigger::Activate]
    }
}

fn clamp_ms(ms: u64) -> u32 {
    u32::try_from(ms).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoder() -> VoiceButton {
        VoiceButton::new(VoiceButtonConfig::default())
    }

    fn run(v: &mut VoiceButton, steps: &[(SiriAction, u64)]) -> Vec<VoiceTrigger> {
        steps
            .iter()
            .flat_map(|(a, t)| v.on_action(*a, *t))
            .collect()
    }

    use SiriAction::{ButtonDown as Down, ButtonUp as Up, Prewarm as Pre};

    #[test]
    fn cancel_ends_a_held_button_and_a_prewarm_once() {
        let mut v = decoder();
        v.on_action(Down, 1_000);
        assert_eq!(v.cancel(1_250), [VoiceTrigger::Release { held_ms: 250 }]);
        assert!(v.cancel(1_300).is_empty());
        v.on_action(Pre, 5_000);
        assert_eq!(v.cancel(5_010), [VoiceTrigger::PrewarmExpired]);
        assert_eq!(v.next_deadline(), None);
    }

    #[test]
    fn prewarm_then_down_then_up() {
        let mut v = decoder();
        let out = run(&mut v, &[(Pre, 0), (Down, 100), (Up, 1_000)]);
        assert_eq!(
            out,
            vec![
                VoiceTrigger::Prewarm,
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 900 },
            ]
        );
    }

    #[test]
    fn prewarm_then_up_only() {
        let mut v = decoder();
        let out = run(&mut v, &[(Pre, 0), (Up, 500)]);
        assert_eq!(
            out,
            vec![
                VoiceTrigger::Prewarm,
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 0 },
            ]
        );
    }

    #[test]
    fn down_then_up_without_prewarm() {
        let mut v = decoder();
        assert_eq!(
            run(&mut v, &[(Down, 0), (Up, 700)]),
            vec![
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 700 }
            ]
        );
    }

    #[test]
    fn up_only_is_a_tap() {
        let mut v = decoder();
        assert_eq!(
            run(&mut v, &[(Up, 0)]),
            vec![VoiceTrigger::Activate, VoiceTrigger::Release { held_ms: 0 }]
        );
    }

    #[test]
    fn prewarm_expires_without_press() {
        let mut v = decoder();
        assert_eq!(run(&mut v, &[(Pre, 0)]), vec![VoiceTrigger::Prewarm]);
        assert_eq!(v.next_deadline(), Some(3_000));
        assert!(v.tick(2_999).is_empty());
        assert_eq!(v.tick(3_000), vec![VoiceTrigger::PrewarmExpired]);
        assert_eq!(v.next_deadline(), None);
    }

    #[test]
    fn repeated_prewarm_restarts_the_arm_timer() {
        let mut v = decoder();
        run(&mut v, &[(Pre, 0), (Pre, 2_000)]);
        assert_eq!(v.next_deadline(), Some(5_000));
    }

    #[test]
    fn repeated_down_is_auto_repeat_and_ignored() {
        let mut v = decoder();
        let out = run(&mut v, &[(Down, 0), (Down, 400), (Down, 800), (Up, 1_200)]);
        assert_eq!(
            out,
            vec![
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 1_200 }
            ]
        );
    }

    #[test]
    fn lost_button_up_is_released_at_the_down_timeout() {
        let mut v = decoder();
        assert_eq!(run(&mut v, &[(Down, 0)]), vec![VoiceTrigger::Activate]);
        assert!(v.tick(14_999).is_empty());
        assert_eq!(
            v.tick(15_000),
            vec![VoiceTrigger::Release { held_ms: 15_000 }]
        );
        assert_eq!(v.next_deadline(), None);
    }

    #[test]
    fn debounce_swallows_a_fast_second_activation() {
        let mut v = decoder();
        assert_eq!(run(&mut v, &[(Up, 0)]).len(), 2);
        // Second tap 200 ms later: debounced whole, so no Release without an Activate.
        assert!(run(&mut v, &[(Up, 200)]).is_empty());
        // After the window, activation is allowed again.
        assert_eq!(run(&mut v, &[(Down, 1_000)]), vec![VoiceTrigger::Activate]);
    }

    #[test]
    fn debounced_press_emits_no_release() {
        let mut v = decoder();
        assert_eq!(
            run(&mut v, &[(Down, 0), (Up, 100)]),
            vec![
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 100 }
            ]
        );
        // Down 150 ms after the first Activate is debounced: the decoder stays
        // idle, so the matching Up is a tap that is debounced as well.
        assert!(run(&mut v, &[(Down, 150)]).is_empty());
        assert_eq!(v.next_deadline(), None, "no Down state without an Activate");
        assert!(run(&mut v, &[(Up, 250)]).is_empty());
        // A debounced press while armed keeps the arm timer.
        let mut v = decoder();
        run(&mut v, &[(Up, 0), (Pre, 50)]);
        assert!(run(&mut v, &[(Down, 100)]).is_empty());
        assert_eq!(v.next_deadline(), Some(3_050));
    }

    #[test]
    fn scripted_orders_from_spec() {
        // [2,2,2,3]: one Activate, one Release.
        let mut v = decoder();
        assert_eq!(
            run(&mut v, &[(Down, 0), (Down, 100), (Down, 200), (Up, 300)]),
            vec![
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 300 }
            ]
        );
        // [1,1,2,3]: a second prewarm restarts the timer but emits nothing.
        let mut v = decoder();
        assert_eq!(
            run(&mut v, &[(Pre, 0), (Pre, 10), (Down, 20), (Up, 620)]),
            vec![
                VoiceTrigger::Prewarm,
                VoiceTrigger::Activate,
                VoiceTrigger::Release { held_ms: 600 },
            ]
        );
    }

    #[test]
    fn hid_voice_edges_follow_the_same_rules() {
        let mut v = decoder();
        assert_eq!(v.on_hid_edge(true, 0), vec![VoiceTrigger::Activate]);
        assert_eq!(
            v.on_hid_edge(false, 500),
            vec![VoiceTrigger::Release { held_ms: 500 }]
        );
        let mut off = VoiceButton::new(VoiceButtonConfig {
            accept_hid_voice_usage: false,
            ..VoiceButtonConfig::default()
        });
        assert!(off.on_hid_edge(true, 0).is_empty());
    }
}
