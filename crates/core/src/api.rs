//! The tuner's JSON API: short blocking requests with timeouts. Callers run them off the
//! GUI thread.
//!
//! Only reads plus the favorite flag are here. Channel scans are deliberately not (they
//! replace the lineup and are out of 0.1.0's scope).

use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::addr::{AddrError, Host, valid_guide_number};
use crate::model::{Channel, Discover, LineupStatus, TunerStatus};

/// Why an API request failed. The messages are written for the UI.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Addr(#[from] AddrError),
    #[error("Can't reach the tuner at {host} ({detail})")]
    Unreachable { host: String, detail: String },
    #[error("{host} answered, but isn't an HDHomeRun tuner")]
    NotATuner { host: String },
    #[error("The tuner answered {status} to {what}")]
    Status { what: String, status: u16 },
    #[error("\"{0}\" isn't a valid channel number")]
    InvalidGuideNumber(String),
}

/// A tuner reached over HTTP.
#[derive(Clone)]
pub struct Device {
    host: Host,
    agent: ureq::Agent,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device").field("host", &self.host).finish()
    }
}

/// Timeout for one JSON request. The tuner answers in a few ms on a LAN; 3 s keeps a
/// wrong address from looking like a hang.
const TIMEOUT: Duration = Duration::from_secs(3);

impl Device {
    pub fn new(host: Host) -> Self {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .build()
            .into();
        Self { host, agent }
    }

    /// Parse what the user typed and check a tuner answers there.
    ///
    /// Errors: [`Error::Addr`] for bad input, [`Error::Unreachable`] when nothing answers,
    /// [`Error::NotATuner`] when something answers without a valid `discover.json`.
    pub fn connect(input: &str) -> Result<(Device, Discover), Error> {
        let dev = Device::new(Host::parse(input)?);
        let d = dev.discover()?;
        Ok((dev, d))
    }

    pub fn host(&self) -> &Host {
        &self.host
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let url = format!("{}{}", self.host.base(), path);
        let mut resp = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| self.unreachable(e))?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(Error::NotATuner {
                host: self.host.to_string(),
            });
        }
        if status != 200 {
            return Err(Error::Status {
                what: path.to_string(),
                status,
            });
        }
        resp.body_mut()
            .read_json::<T>()
            .map_err(|_| Error::NotATuner {
                host: self.host.to_string(),
            })
    }

    fn unreachable(&self, e: ureq::Error) -> Error {
        let detail = match &e {
            ureq::Error::Timeout(_) => "no answer".to_string(),
            ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
                "connection refused".to_string()
            }
            other => other.to_string(),
        };
        Error::Unreachable {
            host: self.host.to_string(),
            detail,
        }
    }

    pub fn discover(&self) -> Result<Discover, Error> {
        self.get("/discover.json")
    }

    /// The channel lineup, with stream URLs rewritten onto the host the user typed.
    pub fn lineup(&self) -> Result<Vec<Channel>, Error> {
        let mut chans: Vec<Channel> = self.get("/lineup.json")?;
        for c in &mut chans {
            c.url = self.host.fix_url(&c.url);
        }
        Ok(chans)
    }

    pub fn status(&self) -> Result<Vec<TunerStatus>, Error> {
        self.get("/status.json")
    }

    pub fn lineup_status(&self) -> Result<LineupStatus, Error> {
        self.get("/lineup_status.json")
    }

    /// Star or un-star a channel on the tuner (`POST /lineup.post?favorite=+7.1` / `-7.1`).
    ///
    /// The `+` goes raw, exactly as the tuner's own web page sends it. Never sends `x`
    /// (hide). The guide number is validated first, since it goes into the URL.
    pub fn set_favorite(&self, guide_number: &str, on: bool) -> Result<(), Error> {
        if !valid_guide_number(guide_number) {
            return Err(Error::InvalidGuideNumber(guide_number.to_string()));
        }
        let sign = if on { '+' } else { '-' };
        let url = format!(
            "{}/lineup.post?favorite={sign}{guide_number}",
            self.host.base()
        );
        let resp = self
            .agent
            .post(&url)
            .send_empty()
            .map_err(|e| self.unreachable(e))?;
        match resp.status().as_u16() {
            200 => Ok(()),
            status => Err(Error::Status {
                what: "the favorite change".into(),
                status,
            }),
        }
    }
}
