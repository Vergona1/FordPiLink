//! What the Bluetooth radio itself says of the audio link of a call: who opened it, who
//! ended it and why, and whether sound arrives. Platform neutral; `linux/hci.rs` brings
//! the packets.
//!
//! Only the kinds of packet named here are looked at, and of the sound only its count.
//! Addresses, names, keys and voice are neither kept nor logged.

use std::collections::BTreeMap;

/// Seconds after the start of an audio link for which each one gets a line.
const EACH_SECOND: u32 = 10;
/// Later, one line stands for this many seconds.
const LATER: u32 = 5;

// Kinds of packet of the kernel's Bluetooth monitor (`include/net/bluetooth/hci_mon.h`).
const COMMAND: u16 = 2;
const EVENT: u16 = 3;
const SOUND_OUT: u16 = 6;
const SOUND_IN: u16 = 7;
/// Kind, adapter and length, two bytes each.
const HEADER: usize = 6;

/// Something that happened to a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AirNews {
    /// The phone asks for an audio link.
    PhoneOpens,
    /// The Pi asks for an audio link.
    PiOpens,
    /// The Pi turns down the audio link the phone asks for.
    PiRefuses {
        /// See [`reason_text`].
        reason: u8,
    },
    /// An audio link is up, or did not come up.
    Opened {
        /// 0 is good, else as for a link that ends.
        status: u8,
        /// Transparent carries mSBC, CVSD is made by the radio.
        transparent: bool,
    },
    /// The Pi ends a link.
    PiEnds {
        /// The audio link, not the whole of Bluetooth.
        audio: bool,
        reason: u8,
    },
    /// A link has ended.
    Closed {
        /// The audio link, not the whole of Bluetooth.
        audio: bool,
        reason: u8,
    },
}

/// The sound packets of an audio link in some seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Sound {
    /// Seconds this stands for.
    pub seconds: u32,
    /// From the phone.
    pub received: u32,
    /// Those of them the radio marks as damaged or lost.
    pub damaged: u32,
    /// To the phone.
    pub sent: u32,
}

#[derive(Debug, Default)]
struct AudioLink {
    age: u32,
    sound: Sound,
}

/// The audio links there are, by adapter and handle.
#[derive(Debug, Default)]
pub(crate) struct Air {
    links: BTreeMap<(u16, u16), AudioLink>,
}

/// A reason of the radio in words (Bluetooth Core, volume 1 part F).
pub(crate) fn reason_text(reason: u8) -> &'static str {
    match reason {
        0x00 => "none",
        0x08 => "the radio link was lost",
        0x0D..=0x0F => "refused",
        0x13 => "the phone ended it",
        0x14 => "the phone ended it, it is short of something",
        0x15 => "the phone ended it, it is switched off",
        0x16 => "the Pi ended it",
        _ => "another reason",
    }
}

/// Two bytes, low one first.
fn word(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?]))
}

/// A handle stands in the low 12 bits.
fn handle(bytes: &[u8], at: usize) -> Option<u16> {
    Some(word(bytes, at)? & 0x0FFF)
}

impl Air {
    /// Takes in one packet of the monitor; it may be cut short after what is read here.
    pub fn packet(&mut self, packet: &[u8]) -> Option<AirNews> {
        let (kind, adapter) = (word(packet, 0)?, word(packet, 2)?);
        let body = packet.get(HEADER..)?;
        match kind {
            COMMAND => self.command(adapter, body),
            EVENT => self.event(adapter, body),
            SOUND_IN | SOUND_OUT => {
                let first = word(body, 0)?;
                // One that was there before we looked is found by its sound.
                let link = self.links.entry((adapter, first & 0x0FFF)).or_default();
                if kind == SOUND_OUT {
                    link.sound.sent += 1;
                } else {
                    link.sound.received += 1;
                    link.sound.damaged += u32::from((first >> 12) & 0b11 != 0);
                }
                None
            }
            _ => None,
        }
    }

    /// Command code, length, parameters.
    fn command(&self, adapter: u16, body: &[u8]) -> Option<AirNews> {
        let rest = body.get(3..)?;
        Some(match word(body, 0)? {
            // Disconnect.
            0x0406 => AirNews::PiEnds {
                audio: self.links.contains_key(&(adapter, handle(rest, 0)?)),
                reason: *rest.get(2)?,
            },
            // Setup Synchronous Connection, and its enhanced form.
            0x0428 | 0x043D => AirNews::PiOpens,
            // Reject Synchronous Connection Request: address, reason.
            0x042A => AirNews::PiRefuses {
                reason: *rest.get(6)?,
            },
            _ => return None,
        })
    }

    /// Event code, length, parameters.
    fn event(&mut self, adapter: u16, body: &[u8]) -> Option<AirNews> {
        let rest = body.get(2..)?;
        match *body.first()? {
            // Connection Request: address, class, kind of link (1 is no audio).
            0x04 => (*rest.get(9)? != 1).then_some(AirNews::PhoneOpens),
            // Disconnection Complete: status, handle, reason.
            0x05 if *rest.first()? == 0 => {
                let reason = *rest.get(3)?;
                let audio = self.links.remove(&(adapter, handle(rest, 1)?)).is_some();
                Some(AirNews::Closed { audio, reason })
            }
            // Synchronous Connection Complete: status, handle, ..., air mode.
            0x2C => {
                let status = *rest.first()?;
                let transparent = *rest.get(16)? == 3;
                if status == 0 {
                    let key = (adapter, handle(rest, 1)?);
                    self.links.insert(key, AudioLink::default());
                }
                Some(AirNews::Opened {
                    status,
                    transparent,
                })
            }
            _ => None,
        }
    }

    /// Called once a second: what is to be said of the sound now.
    pub fn second(&mut self) -> Vec<Sound> {
        let due = self.links.values_mut().filter_map(|link| {
            link.age += 1;
            link.sound.seconds += 1;
            let due = link.age <= EACH_SECOND || link.sound.seconds >= LATER;
            due.then(|| std::mem::take(&mut link.sound))
        });
        due.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A packet of adapter 0 as the kernel gives it.
    fn mon(kind: u16, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for value in [kind, 0, u16::try_from(body.len()).unwrap()] {
            out.extend(value.to_le_bytes());
        }
        out.extend(body);
        out
    }

    fn opened(handle: u8, status: u8) -> Vec<u8> {
        let mut body = vec![0x2C, 17, status, handle, 0];
        body.extend([0xAA; 6]);
        body.extend([2, 0, 0, 60, 0, 60, 0, 3]);
        mon(EVENT, &body)
    }

    #[test]
    fn who_opened_and_who_ended_an_audio_link_is_told() {
        let mut air = Air::default();
        let mut asks = vec![0x04, 10];
        asks.extend([0xAA; 9]);
        asks.push(2);
        let news = air.packet(&mon(EVENT, &asks));
        assert_eq!(news, Some(AirNews::PhoneOpens));
        asks[11] = 1;
        assert_eq!(air.packet(&mon(EVENT, &asks)), None, "no audio link");
        assert_eq!(
            air.packet(&opened(6, 0)),
            Some(AirNews::Opened {
                status: 0,
                transparent: true
            })
        );
        // The phone ends the audio, then everything.
        let ends = |handle, reason| mon(EVENT, &[0x05, 4, 0, handle, 0, reason]);
        let closed = |audio, reason| Some(AirNews::Closed { audio, reason });
        assert_eq!(air.packet(&ends(6, 0x13)), closed(true, 0x13));
        assert_eq!(air.packet(&ends(11, 0x08)), closed(false, 0x08));
        // The Pi ends it: the command first, then the event.
        air.packet(&opened(7, 0));
        let ours = mon(COMMAND, &[0x06, 0x04, 3, 7, 0, 0x13]);
        assert_eq!(
            air.packet(&ours),
            Some(AirNews::PiEnds {
                audio: true,
                reason: 0x13
            })
        );
        assert_eq!(air.packet(&ends(7, 0x16)), closed(true, 0x16));
        assert_eq!(reason_text(0x16), "the Pi ended it");
        let mut refuses = vec![0x2A, 0x04, 7];
        refuses.extend([0xAA; 6]);
        refuses.push(0x0D);
        assert_eq!(
            air.packet(&mon(COMMAND, &refuses)),
            Some(AirNews::PiRefuses { reason: 0x0D })
        );
    }

    #[test]
    fn sound_is_counted_often_at_first_and_seldom_later() {
        let mut air = Air::default();
        assert_eq!(air.second(), []);
        air.packet(&opened(6, 0x0D));
        assert_eq!(air.second(), [], "it did not come up");
        air.packet(&opened(6, 0));
        for _ in 0..3 {
            air.packet(&mon(SOUND_IN, &[6, 0x00, 60]));
        }
        air.packet(&mon(SOUND_IN, &[6, 0x20, 60]));
        air.packet(&mon(SOUND_OUT, &[6, 0x00, 60]));
        let first = Sound {
            seconds: 1,
            received: 4,
            damaged: 1,
            sent: 1,
        };
        assert_eq!(air.second(), [first]);
        let lines = (1..30).map(|_| air.second().len()).sum::<usize>();
        assert_eq!(lines, 9 + 4);
        // A link from before is found by its sound.
        let mut air = Air::default();
        air.packet(&mon(SOUND_IN, &[6, 0x00, 60]));
        assert_eq!(air.second().len(), 1);
    }

    #[test]
    fn packets_cut_short_or_unknown_say_nothing() {
        let mut air = Air::default();
        let whole = opened(6, 0);
        for end in 0..whole.len() {
            assert_eq!(air.packet(&whole[..end]), None, "{end}");
        }
        for kind in 0..20 {
            assert_eq!(air.packet(&mon(kind, &[])), None);
            air.packet(&mon(kind, &[0xFF; 40]));
        }
    }
}
