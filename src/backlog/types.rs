//! Backlog data shapes. All `Serialize` for WS broadcast.

use serde::{Deserialize, Serialize};

/// One backlog item. `id` is the stable `B<N>` index, monotonic across
/// the whole file (does not reset when items move to Dropped).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BacklogItem {
    pub id: String,
    pub item: String,
    /// Where the idea came from (free-form: "diagnostic from 02_baseline",
    /// "user suggestion", "literature: <paper title>", …). Optional.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// RFC3339, set when the item was added.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub added: String,
    /// RFC3339, set when the item was dropped. Empty for open items.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dropped: String,
    /// Required when `dropped` is set: why the item was tombstoned.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

impl BacklogItem {
    pub fn is_open(&self) -> bool {
        self.dropped.is_empty()
    }
}

/// The full backlog as the agent and UI see it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Backlog {
    pub items: Vec<BacklogItem>,
}

impl Backlog {
    pub fn open(&self) -> impl Iterator<Item = &BacklogItem> {
        self.items.iter().filter(|i| i.is_open())
    }

    pub fn dropped(&self) -> impl Iterator<Item = &BacklogItem> {
        self.items.iter().filter(|i| !i.is_open())
    }

    pub fn item(&self, id: &str) -> Option<&BacklogItem> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn item_mut(&mut self, id: &str) -> Option<&mut BacklogItem> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    /// Next free `B<N>` index. Stable: does not renumber on drop.
    pub fn next_id(&self) -> String {
        let max = self
            .items
            .iter()
            .filter_map(|i| i.id.strip_prefix('B').and_then(|n| n.parse::<u32>().ok()))
            .max()
            .unwrap_or(0);
        format!("B{}", max + 1)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BacklogWarning {
    /// `item:<id>` / `section` / `header` / etc.
    pub scope: String,
    pub message: String,
}

impl BacklogWarning {
    pub fn new(scope: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            message: message.into(),
        }
    }
}
