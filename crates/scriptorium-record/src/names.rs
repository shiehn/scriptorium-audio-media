//! File names: `Song.<take>.<origin>.wavpart`, both numbers as 16 hex digits.
#![forbid(unsafe_code)]

const PART: &str = ".wavpart";
const LOG: &str = ".wavlog";

/// Room for the numbers and the ending within 255 bytes.
const LONGEST: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Id {
    pub name: String,
    pub take: u64,
    pub origin: u64,
}

impl Id {
    pub(crate) fn part(&self) -> String {
        format!(
            "{}.{:016x}.{:016x}{PART}",
            self.name, self.take, self.origin
        )
    }

    pub(crate) fn log(&self) -> String {
        format!("{}.{:016x}.{:016x}{LOG}", self.name, self.take, self.origin)
    }

    pub(crate) fn from_part(file: &str) -> Option<Self> {
        Self::parse(file.strip_suffix(PART)?).filter(|id| id.part() == file)
    }

    pub(crate) fn from_log(file: &str) -> Option<Self> {
        Self::parse(file.strip_suffix(LOG)?).filter(|id| id.log() == file)
    }

    fn parse(stem: &str) -> Option<Self> {
        let (rest, origin) = stem.rsplit_once('.')?;
        let (name, take) = rest.rsplit_once('.')?;
        Some(Self {
            name: is_good(name).then(|| name.to_owned())?,
            take: u64::from_str_radix(take, 16).ok()?,
            origin: u64::from_str_radix(origin, 16).ok()?,
        })
    }
}

/// `Song.wav`, then `Song (2).wav` and so on.
pub(crate) fn final_name(name: &str, number: u32) -> String {
    if number <= 1 {
        format!("{name}.wav")
    } else {
        format!("{name} ({number}).wav")
    }
}

/// A plain file name that every supported system accepts.
pub(crate) fn is_good(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let upper = stem.to_ascii_uppercase();
    let port = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|n| n.chars().count() == 1 && n != "0");
    let reserved = port || matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL");
    !name.is_empty()
        && name.len() <= LONGEST
        && !reserved
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn names_survive_a_round_trip() {
        let id = Id {
            name: "My.song (2)".into(),
            take: 7,
            origin: u64::MAX,
        };
        assert_eq!(Id::from_part(&id.part()), Some(id.clone()));
        assert_eq!(Id::from_log(&id.log()), Some(id));
        assert_eq!(Id::from_part("Song.7.8.wavpart"), None);
        assert_eq!(Id::from_part("Song.wav"), None);
    }

    #[test]
    fn bad_names_are_refused() {
        for name in ["", "a/b", "..", "nul", "COM1.x", "end.", "a\n", "a:b"] {
            assert!(!is_good(name), "{name:?}");
        }
        for name in ["Song", "Überprüfung", "a.b", "Comet", ".hidden"] {
            assert!(is_good(name), "{name:?}");
        }
    }
}
