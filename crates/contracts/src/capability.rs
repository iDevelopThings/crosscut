//! Which operations a provider offers, with a reason for each one it does not.

/// The public operations a provider can back.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
    SearchSymbols,
    FileOutline,
    GraphNeighbors,
    TracePaths,
    IndexCoverage,
    ChangeImpact,
    Architecture,
    Fan,
    Unreferenced,
    SymbolSource,
    SearchText,
    RankSymbols,
    Definition,
    References,
    Diagnostics,
    PrepareRename,
    Hover,
    Implementations,
    CallHierarchy,
}

impl Operation {
    pub const ALL: [Operation; 19] = [
        Operation::SearchSymbols,
        Operation::FileOutline,
        Operation::GraphNeighbors,
        Operation::TracePaths,
        Operation::IndexCoverage,
        Operation::ChangeImpact,
        Operation::Architecture,
        Operation::Fan,
        Operation::Unreferenced,
        Operation::SymbolSource,
        Operation::SearchText,
        Operation::RankSymbols,
        Operation::Definition,
        Operation::References,
        Operation::Diagnostics,
        Operation::PrepareRename,
        Operation::Hover,
        Operation::Implementations,
        Operation::CallHierarchy,
    ];
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Availability {
    Available,
    Unavailable { reason: String },
}

/// An operation absent from the set is unavailable because nothing declared it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CapabilitySet {
    entries: Vec<(Operation, Availability)>,
}

impl CapabilitySet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares every operation unavailable for the same reason.
    pub fn all_unavailable(reason: &str) -> Self {
        let mut set = Self::new();
        for operation in Operation::ALL {
            set.set(
                operation,
                Availability::Unavailable {
                    reason: reason.to_owned(),
                },
            );
        }
        set
    }

    pub fn set(&mut self, operation: Operation, availability: Availability) {
        match self.entries.iter_mut().find(|(op, _)| *op == operation) {
            Some(entry) => entry.1 = availability,
            None => self.entries.push((operation, availability)),
        }
    }

    pub fn get(&self, operation: Operation) -> Availability {
        self.entries
            .iter()
            .find(|(op, _)| *op == operation)
            .map_or_else(
                || Availability::Unavailable {
                    reason: "not declared by the provider".to_owned(),
                },
                |(_, availability)| availability.clone(),
            )
    }

    pub fn iter(&self) -> impl Iterator<Item = &(Operation, Availability)> {
        self.entries.iter()
    }
}
