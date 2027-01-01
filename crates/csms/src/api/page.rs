//! Lists, read page by page from the newest record to the oldest.

use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

/// Which page of a list to read.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct Paging {
    /// The `next` of the page before. Without it the list starts with the newest record.
    #[serde(default = "Uuid::max")]
    #[param(value_type = Option<Uuid>, required = false)]
    pub before: Uuid,
    /// How many records the page holds.
    #[serde(default)]
    #[param(value_type = Option<i64>, required = false, minimum = 1, maximum = 200, default = 50)]
    limit: Limit,
}

impl Paging {
    /// How many rows to read: one more than the page holds, which shows whether another one follows.
    pub const fn rows(&self) -> i64 {
        self.limit.rows()
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(try_from = "i64")]
pub struct Limit(i64);

impl Limit {
    /// See [`Paging::rows`].
    pub const fn rows(self) -> i64 {
        self.0 + 1
    }
}

impl Default for Limit {
    fn default() -> Self {
        Self(50)
    }
}

impl TryFrom<i64> for Limit {
    type Error = &'static str;

    fn try_from(limit: i64) -> Result<Self, Self::Error> {
        if (1..=200).contains(&limit) {
            Ok(Self(limit))
        } else {
            Err("a page holds 1 to 200 records")
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Page<T> {
    items: Vec<T>,
    /// The `before` of the next page. `null` on the last one.
    #[schema(required = true)]
    next: Option<Uuid>,
}

impl<T> Page<T> {
    /// Makes a page of the [`Paging::rows`] that were read.
    pub fn new(mut rows: Vec<T>, paging: &Paging, id: impl Fn(&T) -> Uuid) -> Self {
        let more = rows.len() as i64 == paging.rows();
        if more {
            rows.pop();
        }
        Self {
            next: rows.last().filter(|_| more).map(id),
            items: rows,
        }
    }
}
