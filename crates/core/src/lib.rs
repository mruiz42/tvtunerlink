//! tvtunerlink-core: talks to an HDHomeRun tuner over its HTTP API.
//!
//! - [`addr`]: what the user typed (IP, host:port, URL, `[v6]`) → a validated [`Host`],
//!   and the rewrite of the lineup's stream URLs onto that host.
//! - [`model`]: the JSON shapes (`discover.json`, `lineup.json`, `status.json`,
//!   `lineup_status.json`), with every optional field optional.
//! - [`api`]: the short JSON requests (blocking, with timeouts).
//! - [`stream`]: the live MPEG-TS stream over a raw HTTP/1.1 socket, so a channel change
//!   can close it at once (freeing the tuner) and the `X-HDHomeRun-Error` code is visible.
//!
//! No GUI and no FFmpeg here, so this crate builds fast and is fully testable against the
//! in-repo `fake-tuner`.

pub mod addr;
pub mod api;
pub mod model;
pub mod stream;

pub use addr::{AddrError, Host};
pub use api::{Device, Error};
pub use model::{Channel, Discover, LineupStatus, TunerStatus, truthy};
pub use stream::{CancelToken, StreamOpts, TuneError, TunerStream};
