//! Whether the draft's spelling is checked, and by which dictionaries.

/// What a file says of spelling.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spell {
    pub on: bool,
    /// The dictionaries to check by, each by its name, such as `en_US`. With
    /// none named they are chosen from what the machine has.
    pub dictionaries: Vec<String>,
}

impl Default for Spell {
    fn default() -> Self {
        Self {
            on: true,
            dictionaries: Vec::new(),
        }
    }
}
