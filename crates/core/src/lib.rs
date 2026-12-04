//! tvtunerlink-core: talks to an HDHomeRun tuner over its HTTP API.
//!
//! - [`addr`]: what the user typed (IP, host:port, URL, `[v6]`) → a validated [`Host`],
//!   and the rewrite of the lineup's stream URLs onto that host.
//! - [`model`]: the JSON shapes (`discover.json`, `lineup.json`, `status.json`,
//!   `lineup_status.json`), with every optional field optional.
//! - [`api`]: the short JSON requests (blocking, with timeouts).
//! - [`stream`]: the live MPEG-TS stream over a raw HTTP/1.1 socket, so a channel change
//!   can close it at once (freeing the tuner) and the `X-HDHomeRun-Error` code is visible.
//! - [`ring`]: the on-disk MPEG-TS segment ring (live rewind / pause).
//! - [`schedule`]: recording slots, padding, and whether a tuner is free.
//! - [`guide`]: SiliconDust XMLTV (parse, cache age, fetch).
//!
//! No GUI and no FFmpeg here, so this crate builds fast and is fully testable against the
//! in-repo `fake-tuner`.

pub mod addr;
pub mod api;
pub mod guide;
pub mod model;
pub mod ring;
pub mod schedule;
pub mod stream;
pub mod tsindex;

pub use addr::{AddrError, Host};
pub use api::{Device, Error};
pub use guide::{
    Guide, GuideChannel, GuideError, Program, cache_is_stale, fetch_xmltv, parse_xmltv, store_cache,
};
pub use model::{Channel, Discover, LineupStatus, TunerStatus, truthy};
pub use ring::{RingOpts, RingStatus, SharedRing, WriteStatus};
pub use schedule::{
    EARLY_SECS, LATE_SECS, RecState, Recording, can_start, due, mark_missed, next_week, overlaps,
    pad_window,
};
pub use stream::{CancelToken, StreamOpts, TuneError, TunerStream, with_duration};
pub use tsindex::{Access, FileIndex, KeyIndexer};
