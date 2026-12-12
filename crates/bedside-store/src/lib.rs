//! bedside-store: the time-series store. Chunk files, rollup tiers,
//! retention and the query cache (`store`), `[budget]` (`budget`), and the
//! daemon's history: on disk with a WAL (`db`, the `storage` feature) or the
//! last hour in memory (`live`, without it). See docs/FORMAT.md.
pub mod budget;
#[cfg(feature = "storage")]
pub mod db;
#[cfg(not(feature = "storage"))]
pub mod live;
pub mod store;

// bedside-core's modules, under the paths these modules have always used
use bedside_core::{codec, elog, series, sys, timeutil};
