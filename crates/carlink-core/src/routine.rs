//! Usual places: what the car screen shows of them, and who can be asked.
//!
//! The daemon learns on the Pi alone where drives usually go. Nothing here carries a
//! coordinate: the car screen gets names and numbers, the assistant gets names.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::nav::Destination;

/// Longest name of a place, characters.
pub const MAX_PLACE_NAME: usize = 40;

/// The two places that most drives have to do with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaceKind {
    /// Where he lives.
    Home,
    /// Where he works.
    Work,
}

impl PlaceKind {
    /// Its name on the screen and in speech.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Work => "Work",
        }
    }

    /// The kind that this word means.
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Home, Self::Work]
            .into_iter()
            .find(|kind| kind.name().eq_ignore_ascii_case(word.trim()))
    }
}

/// A learned place in the settings.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UsualPlace {
    /// Its number. It stays the same.
    pub id: u32,
    /// Its name; empty while nobody knows one.
    pub name: String,
    /// The owner has said that it is this.
    pub kind: Option<PlaceKind>,
    /// It looks like this, and nobody has said so.
    pub guess: Option<PlaceKind>,
    /// Drives that ended there.
    pub visits: u32,
    /// How far it is from the car, metres, in steps of 100.
    pub far_m: Option<u32>,
    /// It is never suggested.
    pub hidden: bool,
}

/// A place on the card.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Suggested {
    /// [`UsualPlace::id`].
    pub place: u32,
    /// Its name; empty while nobody knows one.
    pub name: String,
    /// The name is a guess, which a tap on Go confirms.
    pub guess: Option<PlaceKind>,
    /// How far it is, metres, in steps of 100.
    pub far_m: Option<u32>,
}

/// The card "Going to Work?" over the map.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaceCard {
    /// Its number, for the answer.
    pub id: u64,
    /// The likeliest place.
    pub first: Suggested,
    /// Others that are possible, two at most.
    pub others: Vec<Suggested>,
    /// The car is on the way it usually takes there.
    pub on_the_way: bool,
    /// Seconds the card stays.
    pub timeout_s: u32,
}

/// Names of places say where somebody lives. They do not get into a log.
macro_rules! quiet_debug {
    ($($name:ident),*) => {$(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }
    )*};
}
quiet_debug!(UsualPlace, Suggested, PlaceCard);

/// What the car screen asks about usual places.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RoutineCommand {
    /// The list for the settings; answered by `ShellEvent::UsualPlaces`, as is every
    /// change below.
    List,
    /// Drive to a place of the card.
    Go {
        /// [`PlaceCard::id`].
        card: u64,
        /// [`Suggested::place`].
        place: u32,
    },
    /// The card was closed.
    Close {
        /// [`PlaceCard::id`].
        card: u64,
    },
    /// It is Home, Work, or neither of them.
    SetKind {
        /// The place.
        place: u32,
        /// What it is.
        kind: Option<PlaceKind>,
    },
    /// Another name.
    Rename {
        /// The place.
        place: u32,
        /// The name. An empty one takes the old one away.
        name: String,
    },
    /// Never suggest it, or do so again.
    Hide {
        /// The place.
        place: u32,
        /// Never.
        hidden: bool,
    },
    /// Forget it, with every drive there.
    Delete {
        /// The place.
        place: u32,
    },
    /// Forget everything that was learned.
    DeleteAll,
}

impl fmt::Debug for RoutineCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::List => "List",
            Self::Go { .. } => "Go",
            Self::Close { .. } => "Close",
            Self::SetKind { .. } => "SetKind",
            Self::Rename { .. } => "Rename",
            Self::Hide { .. } => "Hide",
            Self::Delete { .. } => "Delete",
            Self::DeleteAll => "DeleteAll",
        })
    }
}

/// What a spoken or typed name of a place means.
#[derive(Clone, PartialEq)]
pub enum Named {
    /// No learned place has it.
    Nothing,
    /// This one.
    Place(Box<Destination>),
    /// There is a guess for it which the owner has not confirmed.
    OnlyGuessed(PlaceKind),
}

impl fmt::Debug for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Nothing => "Nothing",
            Self::Place(_) => "Place",
            Self::OnlyGuessed(_) => "OnlyGuessed",
        })
    }
}

/// Whoever knows the usual places.
pub trait LearnedPlaces: Send + Sync {
    /// The place that goes by `name`. `spoken`: the assistant asks, and may use a name
    /// that [`LearnedPlaces::usual_now`] has just told.
    fn named(&self, name: &str, spoken: bool) -> Named;
    /// Names of where a drive at this time usually goes, the likeliest first. `None`
    /// while this is turned off.
    fn usual_now(&self) -> Option<Vec<String>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_name_of_a_place_gets_into_a_log() {
        let first = Suggested {
            name: "Invented Street".into(),
            ..Suggested::default()
        };
        let card = PlaceCard {
            first: first.clone(),
            ..PlaceCard::default()
        };
        let place = UsualPlace {
            name: "Invented Street".into(),
            ..UsualPlace::default()
        };
        let rename = RoutineCommand::Rename {
            place: 1,
            name: "Invented Street".into(),
        };
        let text = format!("{card:?} {first:?} {place:?} {rename:?}");
        assert!(!text.contains("Invented"), "{text}");
    }

    #[test]
    fn home_and_work_are_known_words() {
        assert_eq!(PlaceKind::from_word(" home "), Some(PlaceKind::Home));
        assert_eq!(PlaceKind::from_word("WORK"), Some(PlaceKind::Work));
        assert_eq!(PlaceKind::from_word("workshop"), None);
    }
}
