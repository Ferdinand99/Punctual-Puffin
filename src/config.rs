//! Process configuration: command-line flags, each with a `PUFFIN_`
//! environment variable. Everything else lives in the database.
//! `PUFFIN_TRUST_PROXY` and `PUFFIN_SETUP_TOKEN` are read by vole-kit itself.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use clap::{CommandFactory, FromArgMatches, Parser};

/// Punctual Puffin: a self-hosted time tracker with location-based entries.
#[derive(Debug, Clone, Parser)]
#[command(name = "punctual-puffin", version, about, long_about = None)]
pub struct Config {
    /// Directory for the database (puffin.sqlite), the session key and
    /// pre-migration backups.
    #[arg(long, env = "PUFFIN_DATA_DIR", default_value = "./data")]
    pub data_dir: PathBuf,

    /// Address to listen on.
    #[arg(long, env = "PUFFIN_HOST", default_value_t = IpAddr::V4(Ipv4Addr::UNSPECIFIED))]
    pub host: IpAddr,

    /// Port to listen on.
    #[arg(long, env = "PUFFIN_PORT", default_value_t = 3020)]
    pub port: u16,

    /// The address people use to reach this instance, like
    /// https://time.example.com. Used in links, the Home Assistant recipes and
    /// the same-origin checks; without it, the address of each request is
    /// used.
    #[arg(long, env = "PUFFIN_PUBLIC_URL", value_parser = parse_public_url)]
    pub public_url: Option<String>,
}

impl Config {
    /// Parses `args` without reading the `PUFFIN_*` environment variables, so
    /// that tests of the defaults give the same answer on every machine.
    ///
    /// # Errors
    /// If `args` are not valid flags.
    pub fn try_parse_from_ignoring_env<I, T>(args: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let mut command = Self::command();
        for id in ["data_dir", "host", "port", "public_url"] {
            command = command.mut_arg(id, |arg| arg.env(clap::builder::Resettable::Reset));
        }
        let matches = command.try_get_matches_from(args)?;
        Self::from_arg_matches(&matches)
    }

    pub fn bind_addr(&self) -> SocketAddr {
        SocketAddr::new(self.host, self.port)
    }
}

/// An http(s) URL without query or fragment, returned without a trailing slash.
pub fn parse_public_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let url = url::Url::parse(raw).map_err(|e| format!("not a URL ({e})"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("use an http:// or https:// address, like https://time.example.com".into());
    }
    if url.query().is_some() || url.fragment().is_some() || !url.username().is_empty() {
        return Err("leave out user names, queries and fragments".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_and_defaults() {
        let c = Config::try_parse_from_ignoring_env(["punctual-puffin"]).unwrap();
        assert_eq!(c.port, 3020);
        assert_eq!(c.data_dir, PathBuf::from("./data"));
        assert_eq!(c.bind_addr().to_string(), "0.0.0.0:3020");
        assert_eq!(c.public_url, None);
        let c = Config::try_parse_from_ignoring_env([
            "punctual-puffin",
            "--port",
            "8080",
            "--public-url",
            "https://time.example.com/",
        ])
        .unwrap();
        assert_eq!(c.port, 8080);
        assert_eq!(c.public_url.as_deref(), Some("https://time.example.com"));
    }

    #[test]
    fn public_urls_are_checked() {
        assert!(parse_public_url("https://example.com/puffin/").is_ok());
        for bad in ["example.com", "ftp://x", "https://x?y=1", "https://u@x"] {
            assert!(parse_public_url(bad).is_err(), "{bad}");
        }
    }
}
